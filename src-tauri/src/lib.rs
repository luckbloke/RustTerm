mod hostkey;
mod menu;
mod portscan;
mod pty;
mod secret;
mod sftp;
mod ssh;
mod vnc;
mod rdp;
mod spice;
mod xserver;
// 自研进程内 X server（设计见 docs/x11-server.md）。M0 只有握手与请求骨架，
// 还没接到 UI 上，所以先关掉 dead_code 提示；M7 接 SSH 通道后去掉。
#[allow(dead_code)]
mod xsrv;
mod ai;
mod storage;
mod rdp_clipboard;
mod terminal_config;

use hostkey::{HostKeyPolicy, X11Channel};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, Mutex as StdMutex};
use tauri::Emitter;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{Manager, LogicalPosition, LogicalSize, WebviewUrl, WebviewWindowBuilder};
use tauri::Url;
use tokio::sync::mpsc;

#[tauri::command]
async fn ai_chat(
    config: ai::AiConfig,
    history: Vec<ai::AiMessage>,
) -> Result<String, String> {
    ai::chat(&config, &history).await.map_err(|e| e.to_string())
}

#[tauri::command]
fn ai_extract_commands(reply: String) -> Vec<String> {
    ai::extract_commands(&reply)
}

#[tauri::command]
fn ai_is_dangerous(cmd: String) -> bool {
    ai::is_dangerous(&cmd)
}

#[tauri::command]
fn ai_is_write_command(cmd: String) -> bool {
    ai::is_write_command(&cmd)
}

#[tauri::command]
fn ai_is_task_done(reply: String) -> bool {
    ai::is_task_done(&reply)
}

/// 截取屏幕上一个矩形区域，返回 PNG 的 data URL（base64）。
/// 前端把当前标签页的屏幕物理坐标传进来，GDI 直接抓合成结果，
/// 不依赖 xterm（Jumpserver Luna 这类自绘组件也能截到）。
#[tauri::command]
async fn ai_capture_tab_region(
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<String, String> {
    let base64_png = capture_region_blocking(x, y, width, height).map_err(|e| e.to_string())?;
    Ok(format!("data:image/png;base64,{base64_png}"))
}

#[cfg(windows)]
fn capture_region_blocking(x: i32, y: i32, w: i32, h: i32) -> anyhow::Result<String> {
    use base64::Engine;
    use windows_sys::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, SRCCOPY, CAPTUREBLT, BITMAPINFO, BITMAPINFOHEADER,
        DIB_RGB_COLORS,
    };
    use std::io::Cursor;

    anyhow::ensure!(w >= 1 && h >= 1, "截屏区域无效");
    anyhow::ensure!(w <= 8192 && h <= 8192, "截屏区域过大");

    unsafe {
        let hdc_screen = GetDC(std::ptr::null_mut());
        if hdc_screen.is_null() {
            anyhow::bail!("GetDC 失败");
        }
        let hdc_mem = CreateCompatibleDC(hdc_screen);
        let hbmp = CreateCompatibleBitmap(hdc_screen, w, h);
        let old_bmp = SelectObject(hdc_mem, hbmp);
        let ok = BitBlt(
            hdc_mem, 0, 0, w, h,
            hdc_screen, x, y,
            SRCCOPY | CAPTUREBLT,
        );
        if ok == 0 {
            SelectObject(hdc_mem, old_bmp);
            DeleteObject(hbmp);
            DeleteDC(hdc_mem);
            ReleaseDC(std::ptr::null_mut(), hdc_screen);
            anyhow::bail!("BitBlt 截屏失败");
        }

        // 32bpp 顶行在前的 BGRA
        let mut bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // 负数 = 从上到下
                biPlanes: 1,
                biBitCount: 32,
                biCompression: 0, // BI_RGB
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
        let rows = GetDIBits(
            hdc_mem, hbmp, 0,
            h as u32,
            buf.as_mut_ptr() as *mut std::ffi::c_void,
            &mut bi,
            DIB_RGB_COLORS,
        );

        SelectObject(hdc_mem, old_bmp);
        DeleteObject(hbmp);
        DeleteDC(hdc_mem);
        ReleaseDC(std::ptr::null_mut(), hdc_screen);

        anyhow::ensure!(rows == h, "读取像素失败（{rows}/{h}）");

        // BGRA → RGBA，并补上不透明 alpha
        for px in buf.chunks_exact_mut(4) {
            let b = px[0];
            px[0] = px[2];
            px[2] = b;
            px[3] = 255;
        }

        let img = image::RgbaImage::from_raw(w as u32, h as u32, buf).ok_or_else(|| {
            anyhow::anyhow!("构造图像失败")
        })?;
        let mut png = Cursor::new(Vec::new());
        img.write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| anyhow::anyhow!("PNG 编码失败: {e}"))?;

        Ok(base64::engine::general_purpose::STANDARD.encode(png.get_ref()))
    }
}

#[cfg(not(windows))]
fn capture_region_blocking(_x: i32, _y: i32, _w: i32, _h: i32) -> anyhow::Result<String> {
    anyhow::bail!("标签页截屏目前仅支持 Windows")
}

/// 端口扫描的取消标志表。前端点"停止"时按 scanId 找到对应标志置位。
static SCAN_CANCELS: std::sync::OnceLock<Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>> =
    std::sync::OnceLock::new();

fn scan_cancels() -> &'static Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>> {
    SCAN_CANCELS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn scan_cancel_register(id: &str, flag: Arc<std::sync::atomic::AtomicBool>) {
    scan_cancels().lock().unwrap().insert(id.to_string(), flag);
}

pub(crate) fn scan_cancel_unregister(id: &str) {
    scan_cancels().lock().unwrap().remove(id);
}

pub(crate) fn scan_cancel_fire(id: &str) {
    if let Some(flag) = scan_cancels().lock().unwrap().get(id) {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 在 Windows 上以不弹控制台窗口的方式启动子进程。
///
/// 默认情况下 `Command` 启动控制台程序会分配一个新的控制台窗口，
/// 于是 `powershell`/`reg`/`ping` 每次调用都闪一下黑框。
/// `CREATE_NO_WINDOW`（0x08000000）让子进程从一开始就不分配控制台。
///
/// 非 Windows 平台是空操作——那里的进程启动本来就不会弹窗。
#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

pub struct AppState {
    pub sessions: Mutex<HashMap<String, pty::PtyHandle>>,
    pub ssh_sessions: Mutex<HashMap<String, ssh::SshHandle>>,
    pub vnc_manager: Arc<vnc::VncSessionManager>,
    pub rdp_sessions: Mutex<HashMap<String, rdp::RdpHandle>>,
    pub spice_manager: Arc<spice::SpiceSessionManager>,
    pub cancel_flags: Mutex<HashMap<String, Arc<sftp::TransferCancel>>>,
    pub host_key_policy: Mutex<HostKeyPolicy>,
    pub rdp_pending_certificates: rdp::RdpCertificatePendingMap,
    /// 浏览器 Webview 推送的页面文本缓存。key 是 webview label。
    pub browser_texts: Mutex<HashMap<String, String>>,
}

#[tauri::command]
async fn vnc_connect(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    password: String,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<String, String> {
    let config = vnc::load_saved_vnc_config(host, port, password);
    let id = config.session_id.clone();
    state.vnc_manager.create_session(app, config).await.map_err(|e| e.to_string())?;
    state.vnc_manager.attach_frame_channel(&id, frame_channel).await.map_err(|e| e.to_string())?;
    Ok(id)
}

#[tauri::command]
async fn vnc_send_input(
    state: tauri::State<'_, AppState>,
    session_id: String,
    events: Vec<vnc::VncInputEvent>,
) -> Result<(), String> {
    state.vnc_manager.send_input(&session_id, events).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn vnc_set_clipboard_text(
    state: tauri::State<'_, AppState>,
    session_id: String,
    text: String,
) -> Result<(), String> {
    state.vnc_manager.set_clipboard_text(&session_id, text).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn vnc_respond_server_key(
    state: tauri::State<'_, AppState>,
    request_id: String,
    accepted: bool,
) -> Result<(), String> {
    state.vnc_manager.respond_server_key(&request_id, accepted).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn vnc_attach_frame_channel(
    state: tauri::State<'_, AppState>,
    session_id: String,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    state.vnc_manager.attach_frame_channel(&session_id, frame_channel).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn vnc_detach_frame_channel(
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    state.vnc_manager.detach_frame_channel(&session_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn vnc_close(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    state.vnc_manager.close(&app, &session_id).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn rdp_connect(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    username: String,
    password: String,
    width: u16,
    height: u16,
    display_mode: Option<String>,
    color_depth: Option<u8>,
    certificate_policy: Option<String>,
    clipboard_mode: Option<String>,
    security_mode: Option<String>,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<String, String> {
    let id = format!("rdp-{}", uuid_like());
    eprintln!("[rdp_connect] 开始: host={host} port={port} sid={id}");

    let handle = rdp::connect(
        app,
        id.clone(),
        host,
        port,
        String::new(),
        username,
        password,
        width,
        height,
        display_mode.unwrap_or_else(|| "fit-window".to_string()),
        color_depth.unwrap_or(32),
        certificate_policy.unwrap_or_else(|| "prompt".to_string()),
        clipboard_mode.unwrap_or_else(|| "text-and-files".to_string()),
        security_mode.unwrap_or_else(|| "auto".to_string()),
        frame_channel,
        state.rdp_pending_certificates.clone(),
    )
    .await
    .map_err(|e| e.to_string())?;

    state.rdp_sessions.lock().unwrap().insert(id.clone(), handle);
    Ok(id)
}

#[tauri::command]
async fn rdp_respond_certificate(
    state: tauri::State<'_, AppState>,
    request_id: String,
    accepted: bool,
    remember: bool,
) -> Result<(), String> {
    rdp::respond_certificate(
        &state.rdp_pending_certificates,
        &request_id,
        accepted,
        remember,
    )
    .await
}

#[tauri::command]
fn rdp_list_known_hosts() -> Result<Vec<storage::RdpKnownHost>, String> {
    storage::list_rdp_known_hosts()
}

#[tauri::command]
fn rdp_remove_known_host(host: String, port: u16) -> Result<(), String> {
    storage::remove_rdp_known_host(&host, port)
}

#[tauri::command]
fn rdp_known_hosts_file() -> Option<String> {
    storage::rdp_known_hosts_path()
}

#[tauri::command]
fn rdp_resize(
    state: tauri::State<AppState>,
    session_id: String,
    width: u16,
    height: u16,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle.resize(width, height).map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_set_clipboard_text(
    state: tauri::State<AppState>,
    session_id: String,
    text: String,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle.set_clipboard_text(text).map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_send_pointer(
    state: tauri::State<AppState>,
    session_id: String,
    x: u16,
    y: u16,
    button: String,
    down: bool,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle.send_pointer_by_name(x, y, &button, down).map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_send_key(
    state: tauri::State<AppState>,
    session_id: String,
    code: u16,
    down: bool,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle.send_key(code, down).map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_send_input_batch(
    state: tauri::State<AppState>,
    session_id: String,
    events: Vec<rdp::RdpInputEvent>,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle.send_input_batch(events).map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_set_streaming(
    state: tauri::State<AppState>,
    session_id: String,
    paused: bool,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle.set_streaming(paused).map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_attach_frame_channel(
    state: tauri::State<AppState>,
    session_id: String,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle
        .attach_frame_channel(Some(frame_channel))
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_detach_frame_channel(
    state: tauri::State<AppState>,
    session_id: String,
) -> Result<(), String> {
    let map = state.rdp_sessions.lock().unwrap();
    let handle = map.get(&session_id).ok_or("rdp session not found")?;
    handle
        .attach_frame_channel(None)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn rdp_close(state: tauri::State<AppState>, session_id: String) -> Result<(), String> {
    if let Some(handle) = state.rdp_sessions.lock().unwrap().remove(&session_id) {
        handle.close();
    }
    Ok(())
}

#[tauri::command]
async fn spice_connect(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    host: String,
    port: u16,
    password: Option<String>,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<String, String> {
    let config = spice::SpiceConnectConfig {
        session_id: format!("spice-{}", uuid_like()),
        host,
        port,
        password: password.filter(|p| !p.is_empty()),
        view_only: false,
        reconnect_enabled: true,
        reconnect_max_attempts: 5,
        cursor_enabled: true,
    };
    let id = config.session_id.clone();
    state
        .spice_manager
        .create_session(app, config)
        .await
        .map_err(|e| e.to_string())?;
    state
        .spice_manager
        .attach_frame_channel(&id, frame_channel)
        .await
        .map_err(|e| e.to_string())?;
    Ok(id)
}

#[tauri::command]
async fn spice_send_input(
    state: tauri::State<'_, AppState>,
    session_id: String,
    events: Vec<spice::SpiceInputEvent>,
) -> Result<(), String> {
    state
        .spice_manager
        .send_input(&session_id, events)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn spice_attach_frame_channel(
    state: tauri::State<'_, AppState>,
    session_id: String,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    state
        .spice_manager
        .attach_frame_channel(&session_id, frame_channel)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn spice_detach_frame_channel(
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    state
        .spice_manager
        .detach_frame_channel(&session_id)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn spice_close(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> Result<(), String> {
    state
        .spice_manager
        .close(&app, &session_id)
        .await
        .map_err(|e| e.to_string())
}

/// X 服务的实际后端。
///
/// 两种后端对外暴露同一个契约：拿到一个能连的 display，`setup_x11` 负责把它写进
/// 远端 shell。区别在实现——外部是 VcXsrv/Xming 进程（依赖用户预装、只能靠 TCP
/// 端口），内建是 `xsrv`（进程内、画面直接进 canvas、能收键盘鼠标）。
pub enum XBackend {
    External(xserver::XServer),
    Internal(Arc<xsrv::HostServer>),
}

impl XBackend {
    fn display(&self) -> u32 {
        match self {
            Self::External(server) => server.display,
            Self::Internal(server) => server.display,
        }
    }

    fn display_name(&self) -> String {
        match self {
            Self::External(server) => xserver::display_name(server.display),
            Self::Internal(server) => server.display_name(),
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::External(_) => "external",
            Self::Internal(_) => "internal",
        }
    }
}

pub struct XServerState(pub StdMutex<Option<XBackend>>);

/// SSH X11 通道的去向。
enum X11Route {
    /// 进程内 X server：通道字节流直接交给 `xsrv`。
    Internal(Arc<xsrv::HostServer>),
    /// 外部 X server：通道字节流转发到它监听的 TCP 端口。
    External(u16),
}

/// 读取当前后端的通道路由。未启动时返回 `None`。
fn x11_route(state: &XServerState) -> Option<X11Route> {
    let guard = state.0.lock().unwrap();
    match guard.as_ref() {
        Some(XBackend::Internal(server)) => Some(X11Route::Internal(Arc::clone(server))),
        Some(XBackend::External(server)) => {
            Some(X11Route::External(xserver::x11_port(server.display)))
        }
        None => None,
    }
}

/// SSH 连接启用 X11 时，先把 X server 起好并算出路由。
async fn prepare_x11_for_ssh(
    state: &XServerState,
    x11: bool,
) -> Result<Option<X11Route>, String> {
    if !x11 {
        return Ok(None);
    }
    ensure_xserver(state, None, None, None).await?;
    x11_route(state)
        .map(Some)
        .ok_or_else(|| "xserver-not-running".to_string())
}

/// 把 SSH 收到的 X11 通道接到 X server 上。
fn attach_x11_route(route: Option<X11Route>, handle: &mut ssh::SshHandle) {
    let Some(route) = route else { return };
    let Some(rx) = handle.take_x11_channels() else { return };
    spawn_x11_router(rx, route);
}

/// 持续消费 SSH 的 X11 通道。
///
/// 每条通道是一次独立的 X11 客户端连接：内建后端按连接分配资源 ID 区间，
/// 外部后端原样转发字节流。通道关闭时任务自然结束。
fn spawn_x11_router(mut rx: mpsc::UnboundedReceiver<X11Channel>, route: X11Route) {
    tokio::spawn(async move {
        while let Some(channel) = rx.recv().await {
            match &route {
                X11Route::Internal(server) => {
                    let index = server.next_client_index();
                    server.serve_channel(channel.into_stream(), index);
                }
                X11Route::External(port) => {
                    let port = *port;
                    tokio::spawn(async move {
                        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                            Ok(mut socket) => {
                                let mut stream = channel.into_stream();
                                if let Err(e) =
                                    tokio::io::copy_bidirectional(&mut stream, &mut socket).await
                                {
                                    eprintln!("[x11] 转发到外部 X server 失败：{e}");
                                }
                            }
                            Err(e) => {
                                eprintln!("[x11] 连接外部 X server 127.0.0.1:{port} 失败：{e}");
                            }
                        }
                    });
                }
            }
        }
    });
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TunnelRecord {
    pub id: String,
    pub session_id: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

/// 隧道记录连同它的监听任务句柄。
/// 只保留记录会让转发器一直运行，删除后本地端口永远不会释放。
pub struct Tunnel {
    pub record: TunnelRecord,
    pub task: tokio::task::JoinHandle<()>,
}

pub struct TunnelState(pub Mutex<Vec<Tunnel>>);

// ---------- PTY ----------
#[tauri::command]
fn pty_spawn(app: tauri::AppHandle, state: tauri::State<AppState>, cols: u16, rows: u16) -> Result<String, String> {
    let id = format!("pty-{}", uuid_like());
    let handle = pty::spawn_local(app.clone(), id.clone(), cols, rows).map_err(|e| e.to_string())?;
    state.sessions.lock().unwrap().insert(id.clone(), handle);
    Ok(id)
}

#[tauri::command]
fn pty_write(state: tauri::State<AppState>, session_id: String, data: Vec<u8>) -> Result<(), String> {
    {
        let map = state.sessions.lock().unwrap();
        if let Some(handle) = map.get(&session_id) {
            return handle.write(&data).map_err(|e| e.to_string());
        }
    }
    let map = state.ssh_sessions.lock().unwrap();
    match map.get(&session_id) {
        Some(handle) => handle.write(&data).map_err(|e| e.to_string()),
        // 会话在写入的瞬间被关闭属于正常竞态，静默忽略。
        None => Ok(()),
    }
}

/// PTY 与 SSH 会话共用同一个 resize 入口：前端不需要区分会话类型。
#[tauri::command]
fn pty_resize(state: tauri::State<AppState>, session_id: String, cols: u16, rows: u16) -> Result<(), String> {
    {
        let map = state.sessions.lock().unwrap();
        if let Some(handle) = map.get(&session_id) {
            return handle.resize(cols, rows).map_err(|e| e.to_string());
        }
    }
    let map = state.ssh_sessions.lock().unwrap();
    match map.get(&session_id) {
        Some(handle) => handle.resize(cols, rows).map_err(|e| e.to_string()),
        // 会话在调整尺寸的瞬间被关闭属于正常竞态，静默忽略。
        None => Ok(()),
    }
}

#[tauri::command]
fn pty_close(state: tauri::State<AppState>, session_id: String) -> Result<(), String> {
    state.sessions.lock().unwrap().remove(&session_id);
    state.ssh_sessions.lock().unwrap().remove(&session_id);
    Ok(())
}

// ---------- SSH ----------
#[tauri::command]
async fn ssh_connect(
    app: tauri::AppHandle, state: tauri::State<'_, AppState>,
    xstate: tauri::State<'_, XServerState>,
    host: String, port: u16, user: String, password: String, cols: u16, rows: u16,
    x11: Option<bool>,
) -> Result<String, String> {
    let x11 = x11.unwrap_or(false);
    let route = prepare_x11_for_ssh(&xstate, x11).await?;
    let id = format!("ssh-{}", uuid_like());
    let policy = *state.host_key_policy.lock().unwrap();
    let mut handle = ssh::connect(app.clone(), id.clone(), policy, &host, port, &user, &password, cols, rows, x11)
        .await.map_err(|e| e.to_string())?;
    attach_x11_route(route, &mut handle);
    state.ssh_sessions.lock().unwrap().insert(id.clone(), handle);
    Ok(id)
}

#[tauri::command]
async fn ssh_connect_key(
    app: tauri::AppHandle, state: tauri::State<'_, AppState>,
    xstate: tauri::State<'_, XServerState>,
    host: String, port: u16, user: String,
    key_path: String, passphrase: Option<String>, cols: u16, rows: u16,
    x11: Option<bool>,
) -> Result<String, String> {
    let x11 = x11.unwrap_or(false);
    let route = prepare_x11_for_ssh(&xstate, x11).await?;
    let id = format!("ssh-{}", uuid_like());
    let policy = *state.host_key_policy.lock().unwrap();
    let mut handle = ssh::connect_key(app.clone(), id.clone(), policy, &host, port, &user, &key_path, passphrase.as_deref(), cols, rows, x11)
        .await.map_err(|e| e.to_string())?;
    attach_x11_route(route, &mut handle);
    state.ssh_sessions.lock().unwrap().insert(id.clone(), handle);
    Ok(id)
}

#[tauri::command]
async fn ssh_connect_jump(
    app: tauri::AppHandle, state: tauri::State<'_, AppState>,
    xstate: tauri::State<'_, XServerState>,
    jump_host: String, jump_port: u16, jump_user: String, jump_password: String,
    host: String, port: u16, user: String, password: String,
    cols: u16, rows: u16,
    x11: Option<bool>,
) -> Result<String, String> {
    let x11 = x11.unwrap_or(false);
    let route = prepare_x11_for_ssh(&xstate, x11).await?;
    let id = format!("ssh-{}", uuid_like());
    let policy = *state.host_key_policy.lock().unwrap();
    let mut handle = ssh::connect_jump(
        app.clone(), id.clone(), policy,
        &jump_host, jump_port, &jump_user, &jump_password,
        &host, port, &user, &password,
        cols, rows, x11,
    ).await.map_err(|e| e.to_string())?;
    attach_x11_route(route, &mut handle);
    state.ssh_sessions.lock().unwrap().insert(id.clone(), handle);
    Ok(id)
}

// ---------- 主机密钥校验 ----------
#[tauri::command]
fn set_host_key_policy(state: tauri::State<'_, AppState>, policy: HostKeyPolicy) {
    *state.host_key_policy.lock().unwrap() = policy;
}

#[tauri::command]
fn get_host_key_policy(state: tauri::State<'_, AppState>) -> HostKeyPolicy {
    *state.host_key_policy.lock().unwrap()
}

/// 供界面展示：当前使用的 known_hosts 文件路径。
#[tauri::command]
fn known_hosts_file() -> Option<String> {
    hostkey::known_hosts_path().map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
fn terminal_get_config() -> terminal_config::TerminalConfig {
    terminal_config::load()
}

#[tauri::command]
fn terminal_save_config(cfg: terminal_config::TerminalConfig) -> Result<(), String> {
    terminal_config::save(&cfg)
}

// ---------- 本地文件浏览器 ----------

#[derive(serde::Serialize)]
struct LocalEntry {
    name: String,
    path: String,
    is_dir: bool,
    size: u64,
    /// Unix 时间戳（秒）
    modified: Option<u64>,
    hidden: bool,
}

/// 列出本地目录内容。`path` 为空时返回用户主目录。
#[tauri::command]
fn local_list_dir(path: String) -> Result<Vec<LocalEntry>, String> {
    use std::fs;
    use std::time::UNIX_EPOCH;

    let target = if path.is_empty() {
        directories::UserDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .ok_or("无法定位用户主目录")?
    } else {
        std::path::PathBuf::from(&path)
    };

    let mut entries = Vec::new();
    let iter = fs::read_dir(&target).map_err(|e| format!("读取目录失败: {e}"))?;
    for entry in iter {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_dir = meta.is_dir();
        let size = if is_dir { 0 } else { meta.len() };
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        // 隐藏文件：
        // - Unix/macOS：以 "." 开头
        // - Windows：带 FILE_ATTRIBUTE_HIDDEN 属性，或 "." 开头
        let hidden = name.starts_with('.') || is_hidden(&meta);

        entries.push(LocalEntry {
            name,
            path: entry.path().to_string_lossy().to_string(),
            is_dir,
            size,
            modified,
            hidden,
        });
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });

    Ok(entries)
}

/// 判断文件是否带 Windows 隐藏属性。
#[cfg(windows)]
fn is_hidden(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_HIDDEN = 0x2
    meta.file_attributes() & 0x2 != 0
}

#[cfg(not(windows))]
fn is_hidden(_meta: &std::fs::Metadata) -> bool {
    false
}

/// 返回用户主目录路径。
#[tauri::command]
fn local_home_dir() -> Result<String, String> {
    directories::UserDirs::new()
        .map(|d| d.home_dir().to_string_lossy().to_string())
        .ok_or("无法定位用户主目录".to_string())
}

/// 用系统默认程序打开文件或文件夹。
#[tauri::command]
fn local_open(path: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        // explorer.exe 打开文件会调用默认关联程序；
        // 打开文件夹会打开资源管理器。不会解释 shell 元字符。
        std::process::Command::new("explorer.exe")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        std::process::Command::new("xdg-open")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 在系统文件管理器中定位文件（高亮显示）。
#[tauri::command]
fn local_reveal(path: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        // explorer /select,<path> 会在资源管理器中高亮该文件
        std::process::Command::new("explorer.exe")
            .arg(format!("/select,{path}"))
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(&path)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        // Linux 没有统一的 "reveal"，退化为打开父目录
        let parent = std::path::Path::new(&path)
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|| "/".to_string());
        std::process::Command::new("xdg-open")
            .arg(&parent)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 重命名文件或目录。
#[tauri::command]
fn local_rename(old_path: String, new_name: String) -> Result<(), String> {
    let old = std::path::Path::new(&old_path);
    let parent = old.parent().ok_or("无法定位父目录")?;
    let new = parent.join(&new_name);
    if new.exists() {
        return Err(format!("{new_name} 已存在"));
    }
    std::fs::rename(old, &new).map_err(|e| format!("重命名失败: {e}"))
}

/// 删除文件或目录（目录递归删除）。
#[tauri::command]
fn local_delete(path: String, is_dir: bool) -> Result<(), String> {
    let p = std::path::Path::new(&path);
    if is_dir {
        std::fs::remove_dir_all(p).map_err(|e| format!("删除目录失败: {e}"))
    } else {
        std::fs::remove_file(p).map_err(|e| format!("删除文件失败: {e}"))
    }
}

/// 移动文件或目录。
#[tauri::command]
fn local_move(from: String, to_dir: String) -> Result<(), String> {
    let src = std::path::Path::new(&from);
    let name = src.file_name().ok_or("源路径无文件名")?;
    let dst = std::path::Path::new(&to_dir).join(name);
    if dst.exists() {
        return Err(format!("目标已存在: {}", dst.display()));
    }
    std::fs::rename(src, &dst).map_err(|e| format!("移动失败: {e}"))
}

/// 新建文件夹。
#[tauri::command]
fn local_mkdir(parent: String, name: String) -> Result<(), String> {
    let target = std::path::Path::new(&parent).join(&name);
    if target.exists() {
        return Err(format!("{name} 已存在"));
    }
    std::fs::create_dir(&target).map_err(|e| format!("创建失败: {e}"))
}

/// 复制文件或目录（递归）。
#[tauri::command]
fn local_copy(from: String, to_dir: String) -> Result<(), String> {
    let src = std::path::Path::new(&from);
    let name = src.file_name().ok_or("源路径无文件名")?;
    let dst = std::path::Path::new(&to_dir).join(name);
    if dst.exists() {
        return Err(format!("目标已存在: {}", dst.display()));
    }
    copy_recursive(src, &dst).map_err(|e| format!("复制失败: {e}"))
}

fn copy_recursive(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

// ---------- 内置浏览器（Webview 定位）----------
/// 注入到每个浏览器 Webview 的初始化脚本。
///
/// 目标：
/// 1. 探测页面里的 xterm.js 终端
/// 2. 定期把终端文本推给 Rust 侧缓存
/// 3. 兜底：如果没找到 xterm，就推 document.body.innerText
///
/// 探测顺序：
/// - window.term（xterm 全局实例，部分站点会挂）
/// - .xterm-rows（xterm 渲染后的 DOM 行）
/// - document.body.innerText（兜底，拿整页文本）
const BROWSER_CAPTURE_SCRIPT: &str = r#"
(function () {
  'use strict';

  const PUSH_INTERVAL_MS = 2000;
  const DETECT_INTERVAL_MS = 500;
  const MAX_TEXT_LENGTH = 64 * 1024;   // 单次推送最多 64KB

  // 从 Tauri 注入的元数据里拿当前 Webview 的 label
  function currentLabel() {
    try {
      return window.__TAURI_INTERNALS__.metadata.currentWebview.label;
    } catch (e) {
      return null;
    }
  }

  // 推给 Rust 侧
  function pushText(text) {
    if (!text) return;
    if (text.length > MAX_TEXT_LENGTH) {
      text = text.slice(text.length - MAX_TEXT_LENGTH);
    }
    const label = currentLabel();
    if (!label) return;
    try {
      window.__TAURI_INTERNALS__.invoke('browser_text_update', {
        label: label,
        text: text,
      }).catch(function () { /* 忽略推送失败 */ });
    } catch (e) { /* 忽略 */ }
  }

  // 从 xterm 全局实例读文本
  function readXtermGlobal() {
    try {
      if (window.term && window.term.buffer && window.term.buffer.active) {
        const buf = window.term.buffer.active;
        let out = '';
        for (let i = 0; i < buf.length; i++) {
          const line = buf.getLine(i);
          if (line) out += line.translateToString(true) + '\n';
        }
        return out;
      }
    } catch (e) { /* 忽略 */ }
    return null;
  }

  // 从 xterm 渲染后的 DOM 读文本
  function readXtermDom() {
    try {
      const rows = document.querySelector('.xterm-rows');
      if (!rows) return null;
      const lines = rows.querySelectorAll('div');
      if (!lines.length) return null;
      let out = '';
      lines.forEach(function (line) {
        out += (line.textContent || '') + '\n';
      });
      return out;
    } catch (e) { /* 忽略 */ }
    return null;
  }

  // 兜底：整页文本
  function readBody() {
    try {
      return document.body ? (document.body.innerText || '') : '';
    } catch (e) {
      return '';
    }
  }

  // 探测是否有 xterm 存在
  let hasXterm = false;
  const detectTimer = setInterval(function () {
    if (readXtermGlobal() !== null || readXtermDom() !== null) {
      hasXterm = true;
      clearInterval(detectTimer);
    }
  }, DETECT_INTERVAL_MS);

  // 定期推送
  let lastHash = 0;
  function hash(s) {
    // 简单 hash，用于判断内容是否变化
    let h = 0;
    for (let i = 0; i < s.length; i++) {
      h = ((h << 5) - h + s.charCodeAt(i)) | 0;
    }
    return h;
  }

  setInterval(function () {
    let text = null;
    if (hasXterm) {
      text = readXtermGlobal();
      if (text === null) text = readXtermDom();
    }
    if (text === null) {
      // xterm 还没出现，或页面根本不是终端：推整页文本
      text = readBody();
    }
    if (!text) return;
    const h = hash(text);
    if (h === lastHash) return;    // 内容没变，不推
    lastHash = h;
    pushText(text);
  }, PUSH_INTERVAL_MS);
})();
"#;
/// 打开一个浏览器 Webview，浮在主窗口上方。
///
/// 初始不可见，由前端调用 `browser_set_bounds` + `browser_set_visible` 定位后再显示。
#[tauri::command]
async fn browser_open(
    app: tauri::AppHandle,
    label: String,
    url: String,
) -> Result<(), String> {
    if app.get_webview_window(&label).is_some() {
        return Ok(());
    }

    let parsed = tauri::Url::parse(&url).map_err(|e| format!("URL 无效: {e}"))?;

    let builder = WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(parsed))
        .decorations(false)
        .resizable(false)
        .skip_taskbar(true)
        .visible(false)
        .initialization_script(BROWSER_CAPTURE_SCRIPT);

    let builder = match app.get_webview_window("main") {
        Some(main) => match builder.parent(&main) {
            Ok(b) => b,
            Err(_) => WebviewWindowBuilder::new(
                &app,
                &label,
                WebviewUrl::External(
                    tauri::Url::parse(&url).map_err(|e| format!("URL 无效: {e}"))?,
                ),
            )
            .decorations(false)
            .resizable(false)
            .skip_taskbar(true)
            .visible(false)
            .initialization_script(BROWSER_CAPTURE_SCRIPT),
        },
        None => builder,
    };

    builder.build().map_err(|e| e.to_string())?;
    Ok(())
}

/// 设置浏览器 Webview 的位置和尺寸。
///
/// 参数是**逻辑像素**（和 CSS 像素一致），Tauri 会按当前 DPI 换算成物理像素。
#[tauri::command]
async fn browser_set_bounds(
    app: tauri::AppHandle,
    label: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<(), String> {
    let Some(wv) = app.get_webview_window(&label) else {
        return Ok(());
    };
    wv.set_position(LogicalPosition::new(x, y))
        .map_err(|e| e.to_string())?;
    wv.set_size(LogicalSize::new(width, height))
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 显示或隐藏浏览器 Webview。
#[tauri::command]
async fn browser_set_visible(
    app: tauri::AppHandle,
    label: String,
    visible: bool,
) -> Result<(), String> {
    let Some(wv) = app.get_webview_window(&label) else {
        return Ok(());
    };
    if visible {
        wv.show().map_err(|e| e.to_string())?;
    } else {
        wv.hide().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 关闭浏览器 Webview。
#[tauri::command]
async fn browser_close(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    label: String,
) -> Result<(), String> {
    if let Some(wv) = app.get_webview_window(&label) {
        wv.close().map_err(|e| e.to_string())?;
    }
    if let Ok(mut map) = state.browser_texts.lock() {
        map.remove(&label);
    }
    Ok(())
}

/// 让浏览器 Webview 导航到新 URL。
#[tauri::command]
async fn browser_navigate(
    app: tauri::AppHandle,
    label: String,
    url: String,
) -> Result<(), String> {
    let Some(wv) = app.get_webview_window(&label) else {
        return Err(format!("browser {label} not found"));
    };
    let parsed = tauri::Url::parse(&url).map_err(|e| format!("URL 无效: {e}"))?;
    wv.navigate(parsed).map_err(|e| e.to_string())?;
    Ok(())
}

/// 由浏览器 Webview 的初始化脚本调用，把页面文本推给 Rust 缓存。
#[tauri::command]
fn browser_text_update(
    state: tauri::State<AppState>,
    label: String,
    text: String,
) {
    if let Ok(mut map) = state.browser_texts.lock() {
        map.insert(label, text);
    }
}

/// 供 AI 模块读取浏览器页面的当前文本。
#[tauri::command]
fn browser_read_text(
    state: tauri::State<AppState>,
    label: String,
) -> Result<String, String> {
    let map = state.browser_texts.lock().map_err(|e| e.to_string())?;
    Ok(map.get(&label).cloned().unwrap_or_default())
}

/// 给 SSH 会话的远程 shell 写入可用的 DISPLAY，返回实际写入的值。
///
/// 主路径是**反向端口转发**：远端 loopback 上的一个空闲端口经 SSH 转回本机
/// X server，再写 `DISPLAY=localhost:<port-6000>.0`。这条路不依赖 sshd 的
/// `X11Forwarding`/`xauth`，对真实远程主机也成立（反过来，直接写
/// `127.0.0.1:N.0` 指向的是**远端自己的 loopback**，只有 WSL / 本机这类
/// "客户端与远端同机"的场景才碰巧能用）。
///
/// 会话没有启用 X11 转发时（反向通道没有去处），退回 `127.0.0.1:N.0`。
#[tauri::command]
async fn setup_x11(
    state: tauri::State<'_, AppState>,
    xstate: tauri::State<'_, XServerState>,
    session_id: String,
) -> Result<String, String> {
    let local = xstate
        .0
        .lock()
        .unwrap()
        .as_ref()
        .map(|backend| backend.display_name())
        .ok_or("xserver-not-running")?;

    // 取值后立刻释放 std Mutex：下面要对 client 做 await，不能跨 await 持锁。
    let (client, x11_forwarding) = {
        let binding = state.ssh_sessions.lock().unwrap();
        let h = binding.get(&session_id).ok_or("session-not-found")?;
        (h.client.clone(), h.x11_forwarding)
    };

    let display = if x11_forwarding {
        // port=0：由远端挑一个空闲端口并回传，避免撞上远端已占用的 6000+N。
        // 服务端不回这条全局请求时不能把用户卡住。
        let asked = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            client.tcpip_forward("127.0.0.1", 0),
        )
        .await
        .map_err(|_| "x11-forward-failed:timeout".to_string())?
        .map_err(|e| format!("x11-forward-failed:{e}"))?;
        if !(6001..=65535).contains(&asked) {
            return Err(format!("x11-forward-failed:bad-port:{asked}"));
        }
        format!("localhost:{}.0", asked - 6000)
    } else {
        local
    };

    let binding = state.ssh_sessions.lock().unwrap();
    let h = binding.get(&session_id).ok_or("session-not-found")?;
    h.write(format!("export DISPLAY={display}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    Ok(display)
}

// ---------- SFTP ----------
#[tauri::command]
async fn sftp_list_dir(state: tauri::State<'_, AppState>, session_id: String, path: String) -> Result<Vec<sftp::RemoteEntry>, String> {
    let sftp = { let map = state.ssh_sessions.lock().unwrap(); let h = map.get(&session_id).ok_or("session-not-found")?; h.sftp.clone() };
    sftp.list_dir(&path).await.map_err(|e| e.to_string())
}

/// 取出会话的 SFTP 句柄。
fn sftp_of(state: &tauri::State<'_, AppState>, session_id: &str) -> Result<Arc<sftp::SftpHandle>, String> {
    let map = state.ssh_sessions.lock().unwrap();
    let handle = map.get(session_id).ok_or("session-not-found")?;
    Ok(handle.sftp.clone())
}

/// 注册取消标志 → 执行传输 → 无论成功、失败还是取消都注销标志。
///
/// 四个传输命令原来各写一遍这套流程，且只有正常返回才会 remove：
/// 一旦传输报错，标志就永久留在表里。
async fn with_cancel_flag<F, Fut>(
    state: &tauri::State<'_, AppState>,
    transfer_id: &str,
    run: F,
) -> Result<(), String>
where
    F: FnOnce(Arc<sftp::TransferCancel>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<()>>,
{
    let flag = sftp::TransferCancel::new();
    state.cancel_flags.lock().unwrap().insert(transfer_id.to_string(), flag.clone());
    let result = run(flag).await.map_err(|e| e.to_string());
    state.cancel_flags.lock().unwrap().remove(transfer_id);
    result
}

#[tauri::command]
async fn sftp_download(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String, transfer_id: String, remote: String, local: String) -> Result<(), String> {
    let sftp = sftp_of(&state, &session_id)?;
    let lp = std::path::PathBuf::from(&local);
    with_cancel_flag(&state, &transfer_id, |flag| {
        let (sftp, app, sid, remote) = (sftp.clone(), app.clone(), session_id.clone(), remote.clone());
        async move { sftp.download_with_cancel(app, sid, &remote, &lp, flag).await }
    }).await
}

#[tauri::command]
async fn sftp_download_resume(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String, transfer_id: String, remote: String, local: String) -> Result<(), String> {
    let sftp = sftp_of(&state, &session_id)?;
    let lp = std::path::PathBuf::from(&local);
    with_cancel_flag(&state, &transfer_id, |flag| {
        let (sftp, app, sid, remote) = (sftp.clone(), app.clone(), session_id.clone(), remote.clone());
        async move { sftp.download_resume(app, sid, &remote, &lp, flag).await }
    }).await
}

#[tauri::command]
async fn sftp_upload(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String, transfer_id: String, local: String, remote: String) -> Result<(), String> {
    let sftp = sftp_of(&state, &session_id)?;
    let lp = std::path::PathBuf::from(&local);
    with_cancel_flag(&state, &transfer_id, |flag| {
        let (sftp, app, sid, remote) = (sftp.clone(), app.clone(), session_id.clone(), remote.clone());
        async move { sftp.upload_with_cancel(app, sid, &lp, &remote, flag).await }
    }).await
}

#[tauri::command]
async fn sftp_upload_resume(app: tauri::AppHandle, state: tauri::State<'_, AppState>, session_id: String, transfer_id: String, local: String, remote: String) -> Result<(), String> {
    let sftp = sftp_of(&state, &session_id)?;
    let lp = std::path::PathBuf::from(&local);
    with_cancel_flag(&state, &transfer_id, |flag| {
        let (sftp, app, sid, remote) = (sftp.clone(), app.clone(), session_id.clone(), remote.clone());
        async move { sftp.upload_resume(app, sid, &lp, &remote, flag).await }
    }).await
}

/// 上传一个本地路径：是目录就递归上传，否则按单文件上传。
///
/// `transfer_id` 由前端传入，用于把这次上传登记进取消表——
/// 目录上传耗时最长，没有它用户无法中止。
/// 兼容旧调用：不传时自动生成，但那样就无法被取消了。
#[tauri::command]
async fn sftp_upload_path(
    app: tauri::AppHandle, state: tauri::State<'_, AppState>,
    session_id: String, local: String, remote: String,
    transfer_id: Option<String>,
) -> Result<(), String> {
    let sftp = sftp_of(&state, &session_id)?;
    let lp = std::path::PathBuf::from(&local);
    let id = transfer_id.unwrap_or_else(|| format!("upload-path-{}", uuid_like()));
    if lp.is_dir() {
        with_cancel_flag(&state, &id, |flag| {
            let (sftp, app, sid, remote) = (sftp.clone(), app.clone(), session_id.clone(), remote.clone());
            async move { sftp.upload_dir(app, sid, &lp, &remote, flag).await }
        }).await
    } else {
        with_cancel_flag(&state, &id, |flag| {
            let (sftp, app, sid, remote) = (sftp.clone(), app.clone(), session_id.clone(), remote.clone());
            async move { sftp.upload_with_cancel(app, sid, &lp, &remote, flag).await }
        }).await
    }
}

/// 界面上的"取消"按钮。标记为用户主动取消，
/// 传输层据此决定是否删除没传完的目标文件（网络中断则保留，供续传）。
#[tauri::command]
fn cancel_transfer(state: tauri::State<AppState>, transfer_id: String) -> Result<(), String> {
    let map = state.cancel_flags.lock().unwrap();
    if let Some(flag) = map.get(&transfer_id) {
        flag.request_user_cancel();
    }
    Ok(())
}

#[tauri::command]
async fn sftp_delete(state: tauri::State<'_, AppState>, session_id: String, path: String, is_dir: bool) -> Result<(), String> {
    let sftp = { let map = state.ssh_sessions.lock().unwrap(); let h = map.get(&session_id).ok_or("session-not-found")?; h.sftp.clone() };
    sftp.remove(&path, is_dir).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn sftp_mkdir(state: tauri::State<'_, AppState>, session_id: String, path: String) -> Result<(), String> {
    let sftp = { let map = state.ssh_sessions.lock().unwrap(); let h = map.get(&session_id).ok_or("session-not-found")?; h.sftp.clone() };
    sftp.mkdir(&path).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn sftp_rename(state: tauri::State<'_, AppState>, session_id: String, old_path: String, new_path: String) -> Result<(), String> {
    let sftp = { let map = state.ssh_sessions.lock().unwrap(); let h = map.get(&session_id).ok_or("session-not-found")?; h.sftp.clone() };
    sftp.rename(&old_path, &new_path).await.map_err(|e| e.to_string())
}

// ---------- 会话持久化 ----------
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedSession {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub group: String,
    #[serde(default)]
    pub color: String,
    /// 是否已把密码存进系统凭据库。
    /// 注意这里只存标记，**密码本身绝不写入 sessions.json**。
    #[serde(default)]
    pub save_password: bool,
    /// 'ssh' | 'vnc' | 'rdp'，缺省 'ssh'（兼容旧存档）
    #[serde(default = "default_protocol")]
    pub protocol: String,
    /// 该 SSH 会话是否默认启用 X11 转发。旧存档缺省 false。
    #[serde(default)]
    pub x11: bool,
}

fn default_protocol() -> String {
    "ssh".to_string()
}

fn sessions_path() -> Option<PathBuf> {
    let dirs = directories::ProjectDirs::from("com", "rustterm", "RustTerm")?;
    let dir = dirs.config_dir();
    std::fs::create_dir_all(dir).ok()?;
    Some(dir.join("sessions.json"))
}

fn load_sessions() -> Vec<SavedSession> {
    let Some(p) = sessions_path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(&p) else { return Vec::new() };
    serde_json::from_str(&text).unwrap_or_default()
}

fn store_sessions(list: &[SavedSession]) {
    let Some(p) = sessions_path() else { return };
    if let Ok(text) = serde_json::to_string_pretty(list) {
        let _ = std::fs::write(p, text);
    }
}

#[tauri::command]
fn save_session_full(
    host: String, port: u16, user: String, group: String, color: String,
    save_password: bool, password: Option<String>,
    protocol: Option<String>,
    x11: Option<bool>,
) -> Result<(), String> {
    let protocol = protocol.unwrap_or_else(|| "ssh".to_string());
    let x11 = x11.unwrap_or(false);

    // SSH 的 name 是 user@host；VNC/RDP 没有 user，用 host:port
    let name = if protocol == "ssh" {
        // 带 port：否则同一主机不同端口的两个 SSH 会话在侧栏显示相同名称，
        // 用户会以为"只保存了一个"。
        format!("{user}@{host}:{port}")
    } else {
        format!("{host}:{port}")
    };

    let mut list = load_sessions();

    // 凭据库操作先做：失败就不要把"已保存"写进配置，否则界面会撒谎。
    if save_password {
        match password {
            // 用户提供了新密码 → 写入凭据库
            Some(pw) if !pw.is_empty() => secret::save(&user, &host, port, &pw)?,
            // 没提供新密码，但此前已存过 → 保持不变
            _ => {
                let already = list.iter().any(|s|
                    s.host == host && s.user == user && s.port == port
                    && s.protocol == protocol && s.save_password);
                if !already {
                    return Err("secret-password-required".into());
                }
            }
        }
    } else if list.iter().any(|s|
        s.host == host && s.user == user && s.port == port
        && s.protocol == protocol && s.save_password)
    {
        // 用户取消勾选 → 顺手清掉凭据，避免留下无人引用的密码
        secret::delete(&user, &host, port)?;
    }

    // 保存会话本身是 upsert。
    // 匹配条件必须带 protocol：否则同 host:port 的 SSH 会话和 VNC 会话会互相覆盖。
    match list.iter_mut().find(|s|
        s.host == host && s.user == user && s.port == port && s.protocol == protocol
    ) {
        Some(existing) => {
            existing.group = group;
            existing.color = color;
            existing.save_password = save_password;
            existing.name = name;
            existing.x11 = x11;
        }
        None => list.push(SavedSession {
            name, host, port, user, group, color, save_password, protocol, x11,
        }),
    }

    store_sessions(&list);
    Ok(())
}

#[tauri::command]
fn list_sessions() -> Vec<SavedSession> { load_sessions() }

#[tauri::command]
fn delete_session(
    host: String,
    port: u16,
    user: String,
    protocol: Option<String>,
) -> Result<(), String> {
    let protocol = protocol.unwrap_or_else(|| "ssh".to_string());
    let mut list = load_sessions();
    // 一并清掉凭据库里的密码，否则会留下再也访问不到的孤儿记录
    if list.iter().any(|s|
        s.host == host && s.user == user && s.port == port
        && s.protocol == protocol && s.save_password)
    {
        let _ = secret::delete(&user, &host, port);
    }
    list.retain(|s| !(
        s.host == host && s.user == user && s.port == port && s.protocol == protocol
    ));
    store_sessions(&list);
    Ok(())
}

// ---------- 密码凭据库 ----------
#[tauri::command]
fn secret_store_status() -> secret::StoreStatus {
    secret::store_status()
}

#[tauri::command]
fn save_secret(host: String, port: u16, user: String, password: String) -> Result<(), String> {
    secret::save(&user, &host, port, &password)
}

/// 读取已保存的密码。没有记录返回 `None`，这是正常情况而非错误。
#[tauri::command]
fn get_secret(host: String, port: u16, user: String) -> Result<Option<String>, String> {
    secret::load(&user, &host, port)
}

#[tauri::command]
fn delete_secret(host: String, port: u16, user: String) -> Result<(), String> {
    secret::delete(&user, &host, port)
}

#[tauri::command]
fn import_putty_sessions() -> Result<Vec<SavedSession>, String> {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("reg");
        cmd.args(["query", r"HKCU\Software\SimonTatham\PuTTY\Sessions", "/s"]);
        hide_console(&mut cmd);
        let out = cmd.output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut list = Vec::new();
        let mut cur_host = String::new();
        for line in text.lines() {
            if line.contains("HostName") {
                if let Some(v) = line.split("REG_SZ").nth(1) { cur_host = v.trim().to_string(); }
            }
            if line.contains("UserName") {
                if let Some(v) = line.split("REG_SZ").nth(1) {
                    let user = v.trim().to_string();
                    if !cur_host.is_empty() {
                        list.push(SavedSession {
                            name: format!("{}@{}", user, cur_host),
                            host: cur_host.clone(),
                            port: 22,
                            user,
                            group: String::new(),
                            color: String::new(),
                            save_password: false,
                            protocol: "ssh".to_string(),
                            x11: false,
                        });
                    }
                }
            }
        }
        let mut existing = load_sessions();
        for s in &list {
            if !existing.iter().any(|e| e.host == s.host && e.user == s.user) {
                existing.push(s.clone());
            }
        }
        store_sessions(&existing);
        Ok(list)
    }
    #[cfg(not(windows))] { Ok(Vec::new()) }
}

#[tauri::command]
fn export_sessions(path: String) -> Result<(), String> {
    let list = load_sessions();
    let json = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())
}

#[tauri::command]
fn import_sessions(path: String) -> Result<usize, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let imported: Vec<SavedSession> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut existing = load_sessions();
    let mut count = 0;
    for s in imported {
        if !existing.iter().any(|e| e.host == s.host && e.user == s.user && e.port == s.port) {
            existing.push(s); count += 1;
        }
    }
    store_sessions(&existing);
    Ok(count)
}

// ---------- X server ----------
/// 启动本地 X server，成功后返回 DISPLAY（如 `127.0.0.1:1.0`）。
///
/// 幂等：已在运行时直接返回当前 display，前端可安全重复调用。
///
/// 后端选择：默认起**进程内**服务端（`xsrv`），这样画面能直接进 canvas、
/// 键鼠能回灌；只有在用户显式选了外部程序、或者内建启动失败时才回退到
/// VcXsrv / Xming。回退是必须的——内建服务端还在补扩展，某些 toolkit
/// 起不来，不能让用户从"能用但看不到"变成"完全不能用"。
#[tauri::command]
async fn xserver_start(
    state: tauri::State<'_, XServerState>,
    width: Option<u16>,
    height: Option<u16>,
    prefer_external: Option<bool>,
) -> Result<String, String> {
    ensure_xserver(&state, width, height, prefer_external).await?;
    state
        .0
        .lock()
        .unwrap()
        .as_ref()
        .map(|backend| backend.display_name())
        .ok_or_else(|| "xserver-not-running".to_string())
}

/// 确保 X server 正在运行（幂等）。
///
/// 抽出来是因为 SSH X11 转发也需要在连接前把服务端起好：
/// `xserver_start` 是前端按钮用的入口，`ssh_connect*` 走同一套启动逻辑。
///
/// 后端选择：默认起**进程内**服务端（`xsrv`），这样画面能直接进 canvas、
/// 键鼠能回灌；只有在用户显式选了外部程序、或者内建启动失败时才回退到
/// VcXsrv / Xming。回退是必须的——内建服务端还在补扩展，某些 toolkit
/// 起不来，不能让用户从"能用但看不到"变成"完全不能用"。
async fn ensure_xserver(
    state: &XServerState,
    width: Option<u16>,
    height: Option<u16>,
    prefer_external: Option<bool>,
) -> Result<(), String> {
    // 幂等：已在跑直接返回。{} 块让 MutexGuard 在 await 前释放。
    {
        let guard = state.0.lock().unwrap();
        if let Some(backend) = guard.as_ref() {
            eprintln!("[xserver] 已在运行（{}），display :{}", backend.kind(), backend.display());
            return Ok(());
        }
    }

    // 1) 内建服务端。屏幕尺寸跟前端画布走，避免缩放糊成一片。
    if prefer_external != Some(true) {
        let screen_width = width.unwrap_or(1280).max(320);
        let screen_height = height.unwrap_or(800).max(240);
        match xsrv::HostServer::start(screen_width, screen_height).await {
            Ok(server) => {
                let display = server.display;
                let server = Arc::new(server);
                // 赋值前再检查一次：并发调用可能已经抢先起了一个
                let mut guard = state.0.lock().unwrap();
                if guard.is_some() {
                    drop(guard);
                    server.shutdown();
                    return Ok(());
                }
                *guard = Some(XBackend::Internal(server));
                eprintln!("[xserver] 内建服务端就绪，display :{display}");
                return Ok(());
            }
            Err(e) => {
                eprintln!("[xserver] 内建服务端启动失败，回退外部程序：{e}");
            }
        }
    }

    // 2) 外部 VcXsrv / Xming。这一步可能耗时数秒，不能持有 std Mutex。
    let server = xserver::start().await?;
    eprintln!("[xserver] 外部程序启动完成，display :{}", server.display);

    let mut guard = state.0.lock().unwrap();
    if guard.is_some() {
        eprintln!("[xserver] 并发启动，丢弃本次 display :{}", server.display);
        drop(guard);
        drop(server); // Drop 会 kill 进程树
        return Ok(());
    }
    *guard = Some(XBackend::External(server));
    Ok(())
}

/// 当前运行中的 X server 的 DISPLAY；未运行返回 `None`。
#[tauri::command]
fn xserver_status(state: tauri::State<XServerState>) -> Option<String> {
    state
        .0
        .lock()
        .unwrap()
        .as_ref()
        .map(|backend| backend.display_name())
}

/// 当前后端类型：`internal` / `external`；未运行为 `None`。
///
/// 前端用它决定"要不要开一个画布标签"——外部程序有自己的窗口，
/// 再做一块画布只会多一块黑屏。
#[tauri::command]
fn xserver_backend(state: tauri::State<XServerState>) -> Option<String> {
    state
        .0
        .lock()
        .unwrap()
        .as_ref()
        .map(|backend| backend.kind().to_string())
}

/// 读取当前 X server 配置。
#[tauri::command]
fn xserver_get_config() -> Vec<xserver::XServerConfig> {
    xserver::get_config()
}

/// 保存 X server 配置。
#[tauri::command]
fn xserver_save_config(list: Vec<xserver::XServerConfig>) -> Result<(), String> {
    xserver::save_user_config(&list)
}

#[tauri::command]
fn xserver_stop(state: tauri::State<'_, XServerState>) -> Result<(), String> {
    // 必须先把后端从 Mutex 里取出来：内建服务端的 stop 是 async，
    // 持有 std MutexGuard 跨 await 会阻塞其它所有命令。
    let backend = state.0.lock().unwrap().take();
    match backend {
        Some(XBackend::External(mut server)) => server.stop(),
        Some(XBackend::Internal(server)) => server.shutdown(),
        None => {}
    }
    Ok(())
}

// ---------- 内建 X server 的显示与输入 ----------

/// 取出内建后端。外部后端没有画布，直接报错让前端提示。
fn internal_backend(
    state: &tauri::State<'_, XServerState>,
) -> Result<Arc<xsrv::HostServer>, String> {
    let guard = state.0.lock().unwrap();
    match guard.as_ref() {
        Some(XBackend::Internal(server)) => Ok(Arc::clone(server)),
        Some(XBackend::External(_)) => Err("xserver-external-backend".into()),
        None => Err("xserver-not-running".into()),
    }
}

/// 把前端画布挂到内建服务端的帧泵上。切标签回来时重新调用即可。
#[tauri::command]
fn x11_attach_viewer(
    state: tauri::State<'_, XServerState>,
    frame_channel: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    internal_backend(&state)?.attach_viewer(frame_channel);
    Ok(())
}

/// 前端画布销毁/切走时解绑，避免帧泵继续往已经死掉的通道里塞 JPEG。
#[tauri::command]
fn x11_detach_viewer(state: tauri::State<'_, XServerState>) -> Result<(), String> {
    internal_backend(&state)?.detach_viewer();
    Ok(())
}

/// 注入一批键盘/鼠标事件。
#[tauri::command]
fn x11_send_input(
    state: tauri::State<'_, XServerState>,
    events: Vec<xsrv::XInputEvent>,
) -> Result<(), String> {
    internal_backend(&state)?.send_input(&events)
}

/// 内建服务端的屏幕尺寸（前端用来设置 canvas 尺寸与坐标换算）。
#[tauri::command]
fn x11_screen_size(state: tauri::State<'_, XServerState>) -> Result<(u16, u16), String> {
    Ok(internal_backend(&state)?.screen_size())
}

// ---------- Tunneling ----------
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TunnelSpec { pub local_port: u16, pub remote_host: String, pub remote_port: u16 }

#[tauri::command]
async fn tunnel_start(state: tauri::State<'_, AppState>, tunnel_state: tauri::State<'_, TunnelState>, session_id: String, spec: TunnelSpec) -> Result<u16, String> {
    use tokio::net::TcpListener;
    let client = {
        let map = state.ssh_sessions.lock().unwrap();
        let handle = map.get(&session_id).ok_or("session-not-found")?;
        handle.client.clone()
    };
    let listener = TcpListener::bind(("127.0.0.1", spec.local_port)).await.map_err(|e| e.to_string())?;
    let actual_port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let remote_host = spec.remote_host.clone();
    let remote_port = spec.remote_port;
    let sid = session_id.clone();

    // 保存 JoinHandle，删除隧道时才能真正停掉监听、释放本地端口。
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut incoming, peer)) = listener.accept().await else { break };
            let client = client.clone();
            let rh = remote_host.clone();
            let sid = sid.clone();
            tokio::spawn(async move {
                match client.channel_open_direct_tcpip(&rh, remote_port as u32, "127.0.0.1", 0).await {
                    Ok(chan) => {
                        let mut stream = chan.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut incoming, &mut stream).await;
                    }
                    Err(e) => eprintln!("tunnel {sid} -> {peer} failed: {e}"),
                }
            });
        }
    });

    let record = TunnelRecord {
        id: format!("tn-{}", uuid_like()), session_id,
        local_port: actual_port, remote_host: spec.remote_host, remote_port: spec.remote_port,
    };
    tunnel_state.0.lock().unwrap().push(Tunnel { record, task });
    Ok(actual_port)
}

#[tauri::command]
fn list_tunnels(state: tauri::State<TunnelState>) -> Vec<TunnelRecord> {
    state.0.lock().unwrap().iter().map(|t| t.record.clone()).collect()
}

#[tauri::command]
fn remove_tunnel(state: tauri::State<TunnelState>, id: String) -> Result<(), String> {
    let mut tunnels = state.0.lock().unwrap();
    let mut removed = Vec::new();
    tunnels.retain(|t| {
        if t.record.id == id { removed.push(t.task.abort_handle()); false } else { true }
    });
    drop(tunnels);
    // 中止监听循环，listener 随之释放。
    for handle in removed { handle.abort(); }
    Ok(())
}

// ---------- Telnet ----------
#[tauri::command]
async fn telnet_connect(app: tauri::AppHandle, state: tauri::State<'_, AppState>, host: String, port: u16) -> Result<String, String> {
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpStream;
    let id = format!("telnet-{}", uuid_like());
    let stream = TcpStream::connect((host.as_str(), port)).await.map_err(|e| e.to_string())?;
    let (mut read, write) = stream.into_split();
    let write = Arc::new(tokio::sync::Mutex::new(write));
    let handle = pty::PtyHandle::from_tcp(write);
    state.sessions.lock().unwrap().insert(id.clone(), handle);
    let app_out = app.clone();
    let id_out = id.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match read.read(&mut buf).await {
                Ok(0) | Err(_) => { let _ = app_out.emit("pty:close", serde_json::json!({ "sessionId": id_out })); break; }
                Ok(n) => { let _ = app_out.emit("pty:data", serde_json::json!({ "sessionId": id_out, "data": &buf[..n] })); }
            }
        }
    });
    Ok(id)
}

// ---------- 工具 ----------
#[tauri::command]
fn path_exists(path: String) -> bool { std::path::Path::new(&path).exists() }

#[tauri::command]
fn file_version(path: String) -> Result<String, String> {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("powershell");
        cmd.args([
            "-NoProfile",
            "-Command",
            &format!("(Get-Item '{}').VersionInfo.FileVersion", path.replace('\'', "''")),
        ]);
        hide_console(&mut cmd);
        let out = cmd.output().map_err(|e| e.to_string())?;
        let version = String::from_utf8_lossy(&out.stdout).trim().to_string();
        // 空版本由前端按"未安装/未知"处理。
        Ok(version)
    }
    #[cfg(not(windows))] { Ok(String::new()) }
}

/// 用系统默认程序打开 URL 或可执行文件。
///
/// Windows 上走 `explorer.exe`，它不会解释 shell 元字符；
/// 原实现经由 `cmd /C start` 打开用户提供的字符串，存在命令注入面。
#[tauri::command]
fn open_external(program: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        Command::new("explorer.exe").arg(&program).spawn().map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        Command::new("xdg-open").arg(&program).spawn().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn exit_app(app: tauri::AppHandle) { app.exit(0); }

/// 前端切换语言后调用，重建原生菜单栏。
///
/// 菜单文本在 Rust 侧生成，前端改不了它；不重建的话
/// 界面是中文而菜单栏一直是英文。
#[tauri::command]
fn set_menu_language(app: tauri::AppHandle, lang: String) -> Result<(), String> {
    menu::set_english(lang == "en");
    let rebuilt = menu::build_with(&app).map_err(|e| e.to_string())?;
    app.set_menu(rebuilt).map_err(|e| e.to_string())?;
    Ok(())
}

/// 生成会话/隧道 ID。
///
/// 原实现只取纳秒时间戳，同一纳秒内创建的两个会话会拿到相同 ID，
/// 后者插入 HashMap 时直接覆盖前者，导致前一个会话的句柄被丢弃。
/// 这里叠加一个单调递增计数器，保证进程内唯一。
fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}{seq:x}")
}

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            sessions: Mutex::new(HashMap::new()),
            ssh_sessions: Mutex::new(HashMap::new()),
            vnc_manager: Arc::new(vnc::VncSessionManager::new()),
            rdp_sessions: Mutex::new(HashMap::new()),
            spice_manager: Arc::new(spice::SpiceSessionManager::new()),
            cancel_flags: Mutex::new(HashMap::new()),
            host_key_policy: Mutex::new(HostKeyPolicy::default()),
            rdp_pending_certificates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            browser_texts: Mutex::new(HashMap::new()),
        })
        .manage(XServerState(StdMutex::new(None)))
        .manage(TunnelState(Mutex::new(Vec::new())))
        .invoke_handler(tauri::generate_handler![
            pty_spawn, pty_write, pty_resize, pty_close,
            ssh_connect, ssh_connect_key, ssh_connect_jump, setup_x11,
            sftp_list_dir, sftp_download, sftp_download_resume,
            sftp_upload, sftp_upload_resume, sftp_upload_path,
            sftp_delete, sftp_mkdir, sftp_rename, cancel_transfer,
            save_session_full, list_sessions, delete_session,
            secret_store_status, save_secret, get_secret, delete_secret,
            import_putty_sessions, export_sessions, import_sessions,
            xserver_start, xserver_stop, xserver_status,xserver_get_config, xserver_save_config,
            xserver_backend, x11_attach_viewer, x11_detach_viewer, x11_send_input, x11_screen_size,
            tunnel_start, list_tunnels, remove_tunnel,
            telnet_connect, portscan::port_scan,portscan::cancel_scan,
            vnc_connect, vnc_send_input, vnc_set_clipboard_text,vnc_respond_server_key, vnc_attach_frame_channel, vnc_detach_frame_channel, vnc_close,
            rdp_connect, rdp_send_pointer, rdp_send_key, rdp_send_input_batch,rdp_set_streaming, rdp_attach_frame_channel, rdp_detach_frame_channel,rdp_resize, rdp_respond_certificate, rdp_list_known_hosts, rdp_remove_known_host, rdp_known_hosts_file,rdp_set_clipboard_text,rdp_close,
            spice_connect, spice_send_input, spice_attach_frame_channel, spice_detach_frame_channel, spice_close,
            path_exists, file_version, open_external, exit_app, set_menu_language,
            set_host_key_policy, get_host_key_policy, known_hosts_file, terminal_get_config, terminal_save_config,
            browser_open, browser_set_bounds, browser_set_visible,browser_close, browser_navigate,browser_text_update, browser_read_text,
            local_list_dir, local_home_dir, local_open, local_reveal,local_rename, local_delete, local_move, local_mkdir,local_copy,
            ai_chat, ai_extract_commands, ai_is_dangerous,ai_is_write_command,ai_is_task_done,ai_capture_tab_region,
        ])
        .setup(|app| {
            let built = menu::build(app)?;
            app.set_menu(built)?;
            Ok(())
        })
        .on_menu_event(|app, event| {
            let id = event.id().as_ref();
            match id {
                "term-exit" => app.exit(0),
                _ => { let _ = app.emit("menu:action", id); }
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::SavedSession;

    /// 旧存档没有 `x11` 字段，必须按 `false` 读取，不能因此让整个列表解析失败。
    #[test]
    fn saved_session_without_x11_defaults_to_false() {
        let json = r#"{
            "name": "u@h:22",
            "host": "h",
            "port": 22,
            "user": "u",
            "group": "",
            "color": "",
            "save_password": false,
            "protocol": "ssh"
        }"#;
        let session: SavedSession = serde_json::from_str(json).unwrap();
        assert!(!session.x11);
    }

    #[test]
    fn saved_session_x11_roundtrips() {
        let json = r#"{
            "name": "u@h:22",
            "host": "h",
            "port": 22,
            "user": "u",
            "group": "",
            "color": "",
            "save_password": false,
            "protocol": "ssh",
            "x11": true
        }"#;
        let session: SavedSession = serde_json::from_str(json).unwrap();
        assert!(session.x11);
    }
}