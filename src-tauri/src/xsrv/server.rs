//! X11 服务端的连接循环。
//!
//! 一条连接的生命周期：
//! 1. 读 setup request → 回 setup reply（编解码在 `handshake.rs`）；
//! 2. 注册客户端，启动一个 writer 任务，把所有回复/事件按顺序写回 socket；
//! 3. 请求循环：分帧、`Request::parse`、交给 `ServerState::handle`；
//! 4. 断开时销毁客户端资源（DestroyAll），等 writer 把队列刷完再关连接。
//!
//! 为什么所有写出都走 writer 任务：事件可能由**别的连接**的请求产生
//! （A 建窗口、B 监听 StructureNotify），如果每个连接直接写 socket，
//! 同一 socket 会有多个写者。队列 + 单写者是最简单的顺序保证。
//!
//! 传输层在 M7 之前只有调试用的 TCP 监听：生产路径是 SSH 的 `x11` 通道，
//! 那条链路会把通道字节流交给同一个 `serve_stream()`。

use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use x11rb_protocol::protocol::Request;
use x11rb_protocol::x11_utils::{ExtInfoProvider, ExtensionInformation, RequestHeader};

use super::error::{self, XError};
use super::handshake::{self, SetupError, SETUP_PREFIX_LEN};
use super::state::ServerState;

/// 防御性上限：请求头被损坏时，不要按它去分配内存。
/// 协议本身的单请求上限是 0xffff 个 4 字节单位（256 KiB），启用 BIG-REQUESTS 后再放宽。
const MAX_REQUEST_BODY: usize = 0xffff * 4;

/// 服务端配置。M0/M1 只有屏幕尺寸；M6 起跟随 Tauri 窗口大小与 DPI。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub screen_width: u16,
    pub screen_height: u16,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            screen_width: 1280,
            screen_height: 800,
        }
    }
}

/// 多连接共享的服务端。
///
/// 用一个 `Mutex` 包住全部状态：每个请求的处理都很短，且持锁期间不做 I/O
/// （回复只是投递到各连接的发送队列），不会因为某个客户端不读数据而卡住别人。
pub struct ServerShared {
    state: Mutex<ServerState>,
}

impl ServerShared {
    pub fn new(config: ServerConfig) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ServerState::new(config)),
        })
    }

    pub fn state(&self) -> MutexGuard<'_, ServerState> {
        // 某个连接 panic 不应该让整个服务端失效：恢复内部状态继续服务
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// M1 没有实现任何扩展，`Request::parse` 只需要一个"什么都不知道"的提供者。
struct NoExtensions;

impl ExtInfoProvider for NoExtensions {
    fn get_from_major_opcode(&self, _major_opcode: u8) -> Option<(&str, ExtensionInformation)> {
        None
    }

    fn get_from_event_code(&self, _event_code: u8) -> Option<(&str, ExtensionInformation)> {
        None
    }

    fn get_from_error_code(&self, _error_code: u8) -> Option<(&str, ExtensionInformation)> {
        None
    }
}

/// 处理一条客户端连接，直到对方关闭或出错。
pub async fn serve_stream<S>(
    stream: S,
    client_index: u32,
    shared: Arc<ServerShared>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    // ---- 1. 握手 ----
    let mut prefix = [0u8; SETUP_PREFIX_LEN];
    match reader.read_exact(&mut prefix).await {
        Ok(_) => {}
        // 客户端连上就断开是正常现象（比如 X 客户端只做了一次探测），不当错误
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
        Err(e) => return Err(e),
    }

    let rest_len = match handshake::setup_prefix(&prefix) {
        Ok(len) => len,
        Err(SetupError::UnsupportedByteOrder(order)) => {
            // 回复本身只能按小端写；对方要求大端，只能明确拒绝后关连接
            eprintln!("[xsrv] 拒绝连接：不支持的字节序 {order:#04x}");
            writer
                .write_all(&handshake::setup_failed("byte-order not supported"))
                .await?;
            writer.flush().await?;
            return Ok(());
        }
        Err(e) => {
            eprintln!("[xsrv] setup 头部不合法：{e:?}");
            return Ok(());
        }
    };

    let mut setup_request = vec![0u8; SETUP_PREFIX_LEN + rest_len];
    setup_request[..SETUP_PREFIX_LEN].copy_from_slice(&prefix);
    reader.read_exact(&mut setup_request[SETUP_PREFIX_LEN..]).await?;

    let setup = match handshake::parse_setup(&setup_request) {
        Ok(setup) => setup,
        Err(e) => {
            eprintln!("[xsrv] setup request 解析失败：{e:?}");
            return Ok(());
        }
    };
    eprintln!(
        "[xsrv] 客户端 {client_index} 握手成功：协议 {}.{}，认证 {:?}，cookie {} 字节",
        setup.protocol_major_version,
        setup.protocol_minor_version,
        String::from_utf8_lossy(&setup.authorization_protocol_name),
        setup.authorization_protocol_data.len(),
    );

    let (screen_width, screen_height) = {
        let state = shared.state();
        (state.config.screen_width, state.config.screen_height)
    };
    writer
        .write_all(&handshake::setup_reply(
            client_index,
            screen_width,
            screen_height,
        ))
        .await?;
    writer.flush().await?;

    // ---- 2. 注册 + writer 任务 ----
    let (sender, mut receiver) = unbounded_channel::<Vec<u8>>();
    shared
        .state()
        .register_client(client_index, sender.clone());

    let writer_task = tokio::spawn(async move {
        while let Some(frame) = receiver.recv().await {
            writer.write_all(&frame).await?;
        }
        writer.flush().await?;
        Ok::<(), io::Error>(())
    });

    // ---- 3. 请求循环 ----
    let result = request_loop(&mut reader, client_index, Arc::clone(&shared), sender.clone()).await;

    // ---- 4. 清理 ----
    // 先销毁资源并把 DestroyNotify 塞进其他客户端的队列，再丢弃本连接的发送端，
    // 最后等 writer 把已排队的数据全部写出去。
    shared.state().remove_client(client_index);
    drop(sender);

    let _ = writer_task.await;
    result
}

async fn request_loop<R>(
    reader: &mut R,
    client_index: u32,
    shared: Arc<ServerShared>,
    sender: UnboundedSender<Vec<u8>>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    // X11 的序列号从 1 开始，每个请求（含 NoOperation）消费一个，
    // 回复与错误都要带上它，客户端靠它对上是哪个请求。
    let mut sequence: u16 = 0;

    loop {
        let mut header = [0u8; 4];
        match reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let major_opcode = header[0];
        let minor_opcode = header[1];
        // X11 的长度字段按 4 字节单位计，**包含**这 4 字节请求头：
        // 总长 8 的 GetInputFocus，长度字段是 2 而不是 1。
        let total_len = u16::from_ne_bytes([header[2], header[3]]) as usize * 4;
        if total_len < 4 {
            // 0 表示 BIG-REQUESTS（真实长度在接下来的 4 字节里）。M1 不支持，
            // 而且不知道真实长度就无法继续分帧，只能断开。
            eprintln!("[xsrv] 客户端 {client_index} 使用了 BIG-REQUESTS（暂不支持），断开");
            return Ok(());
        }
        let body_len = total_len - 4;

        if body_len > MAX_REQUEST_BODY {
            eprintln!("[xsrv] 客户端 {client_index} 发来的请求长度异常（{body_len} 字节），断开");
            return Ok(());
        }

        // 必须先按长度读干净请求体，否则后面的请求会错位
        let mut body = vec![0u8; body_len];
        reader.read_exact(&mut body).await?;
        sequence = sequence.wrapping_add(1);

        let header = RequestHeader {
            major_opcode,
            minor_opcode,
            remaining_length: (body_len / 4) as u32,
        };
        let mut fds = Vec::new();
        let request = match Request::parse(header, &body, &mut fds, &NoExtensions) {
            Ok(request) => request,
            Err(e) => {
                eprintln!("[xsrv] 客户端 {client_index} 发来的请求无法解析：{e:?}");
                let frame = error::encode(
                    XError::bad_request(),
                    sequence,
                    minor_opcode,
                    major_opcode,
                );
                let _ = sender.send(frame);
                continue;
            }
        };

        let result = shared.state().handle(client_index, sequence, &request);
        if let Err(e) = result {
            // 把请求名也打出来：只给 major opcode 的话，每接一个真实程序都得回来
            // 翻协议表查"93 到底是哪条请求"。Debug 输出可能很长（PutImage 带像素），
            // 取前 160 个字符够定位了。
            let what: String = format!("{request:?}").chars().take(160).collect();
            eprintln!(
                "[xsrv] 客户端 {client_index} 的请求 {sequence}（major={major_opcode}）出错：{e:?} ← {what}"
            );
            let frame = error::encode(e, sequence, minor_opcode, major_opcode);
            let _ = sender.send(frame);
        }
    }
}

/// 调试用：监听 TCP 端口，把每条连接交给 `serve_stream`。
///
/// 生产路径是 SSH 的 `x11` 通道（M7），这里只为本地直接 `DISPLAY=127.0.0.1:N.0`
/// 跑 X 客户端做验证。每个连接分配一个不同的 `client_index`，保证资源 ID 区间不重叠。
pub async fn serve_tcp(
    listener: tokio::net::TcpListener,
    shared: Arc<ServerShared>,
) -> io::Result<()> {
    let mut next_client: u32 = 0;
    loop {
        let (socket, peer) = listener.accept().await?;
        let shared = Arc::clone(&shared);
        let client_index = next_client;
        next_client = next_client.wrapping_add(1);
        tokio::spawn(async move {
            if let Err(e) = serve_stream(socket, client_index, shared).await {
                eprintln!("[xsrv] 客户端 {peer} 连接结束：{e}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `xproto::*` 也导出了名为 `Arc` 的圆弧结构体，显式导入 std 的 Arc 消除歧义。
    use std::sync::Arc;
    use std::borrow::Cow;
    use std::io::{Read as _, Write as _};

    use x11rb_protocol::protocol::xproto::*;
    use x11rb_protocol::protocol::Event as XEvent;
    use x11rb_protocol::x11_utils::{Request as RequestTrait, Serialize, TryParse};

    use super::super::handshake::{ROOT_COLORMAP, ROOT_WINDOW};
    use super::super::state::LAST_PREDEFINED_ATOM;

    /// 起一个真实监听，返回地址（runtime 要一直活着，所以一并返回）。
    fn spawn_server() -> (std::net::SocketAddr, tokio::runtime::Runtime, Arc<ServerShared>) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("建 tokio runtime");
        let shared = ServerShared::new(ServerConfig::default());
        let addr = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("监听本地端口");
            let addr = listener.local_addr().expect("拿本地地址");
            tokio::spawn(serve_tcp(listener, Arc::clone(&shared)));
            addr
        });
        (addr, runtime, shared)
    }

    /// 按协议手写一个 LSBFirst 的 setup request。
    ///
    /// 不用真实客户端库：x11rb 的 `RustConnection` 只为其平台别名 `DefaultStream`
    /// 实现 `Stream`，Windows 上没有 `TcpStream` 的实现，所以这里自己发字节，
    /// 但**请求的编码与回复的解析都交给 x11rb**——那才是真正的互操作证据。
    fn setup_request_lsb() -> Vec<u8> {
        let auth_name = b"MIT-MAGIC-COOKIE-1";
        let auth_data = [0x5au8; 16];
        let mut bytes = vec![0x6cu8, 0];
        bytes.extend_from_slice(&11u16.to_ne_bytes());
        bytes.extend_from_slice(&0u16.to_ne_bytes());
        bytes.extend_from_slice(&(auth_name.len() as u16).to_ne_bytes());
        bytes.extend_from_slice(&(auth_data.len() as u16).to_ne_bytes());
        bytes.extend_from_slice(&[0, 0]);
        bytes.extend_from_slice(auth_name);
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        bytes.extend_from_slice(&auth_data);
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
        bytes
    }

    fn read_exact(socket: &mut std::net::TcpStream, len: usize, what: &str) -> Vec<u8> {
        let mut buf = vec![0u8; len];
        socket
            .read_exact(&mut buf)
            .unwrap_or_else(|e| panic!("读{what}失败（期望 {len} 字节）：{e}"));
        buf
    }

    /// 完成握手，返回已就绪的连接。
    ///
    /// `client_index` 是这个连接在服务端的序号，用来校验分配到的资源 ID 区间：
    /// 第 N 个客户端的 base 是 `0x0020_0000 * (N + 1)`。
    fn connect(addr: std::net::SocketAddr, client_index: u32) -> std::net::TcpStream {
        let mut socket = std::net::TcpStream::connect(addr).expect("连接本地 X server");
        // 服务端 bug 会让客户端永远等下去；给一个上限，测试才能报错而不是挂住
        socket
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("设置读超时");
        socket.write_all(&setup_request_lsb()).expect("发 setup request");
        socket.flush().expect("flush");

        // setup reply：先读 8 字节拿到总长（length 字段是"前 8 字节之后"的 4 字节单位数）
        let head = read_exact(&mut socket, 8, "setup reply 头");
        assert_eq!(head[0], 1, "status 1 = 握手成功");
        let total = 8 + u16::from_ne_bytes([head[6], head[7]]) as usize * 4;
        let mut reply = head;
        reply.extend_from_slice(&read_exact(&mut socket, total - 8, "setup reply 正文"));

        let (setup, rest) = Setup::try_parse(&reply).expect("x11rb 应当能解析我们生成的 setup reply");
        assert!(rest.is_empty(), "回复长度与 length 字段必须自洽");
        assert_eq!(setup.roots.len(), 1, "M1 只提供一个 screen");
        assert_eq!(setup.roots[0].width_in_pixels, 1280);
        assert_eq!(setup.roots[0].height_in_pixels, 800);
        assert_eq!(
            setup.resource_id_base,
            0x0020_0000 * (client_index + 1),
            "每个客户端拿到互不重叠的 ID 区间"
        );
        socket
    }

    fn send_request(socket: &mut std::net::TcpStream, request: impl RequestTrait) {
        // 请求的 `serialize` 返回 (字节, fd)；核心协议没有 fd
        let (bytes, _fds) = request.serialize(0);
        socket.write_all(&bytes).expect("发请求");
        socket.flush().expect("flush");
    }

    /// 读一个 32 字节的事件或错误帧。
    fn read_frame(socket: &mut std::net::TcpStream, what: &str) -> Vec<u8> {
        read_exact(socket, 32, what)
    }

    /// 读一个回复。
    ///
    /// 回复的固定部分是 32 字节，`length` 字段只数**超出 32 字节**的部分。
    fn read_reply(socket: &mut std::net::TcpStream, what: &str) -> Vec<u8> {
        let head = read_exact(socket, 8, what);
        let extra = u32::from_ne_bytes([head[4], head[5], head[6], head[7]]) as usize * 4;
        let mut reply = head;
        reply.extend_from_slice(&read_exact(socket, 24, what));
        if extra > 0 {
            reply.extend_from_slice(&read_exact(socket, extra, what));
        }
        reply
    }


    /// M5/M6 验收：前端注入的指针/键盘事件能按协议到达选择了事件掩码的客户端。
    ///
    /// 这条链路没有真实 X 应用参与，但它验证的正是"画面之外"最关键的契约：
    /// 事件投给谁、`event` 字段是不是接收者、坐标是不是相对接收窗口。
    #[test]
    fn injected_input_reaches_client() {
        let (addr, _runtime, shared) = spawn_server();
        let mut socket = connect(addr, 0);

        let window = 0x0020_0201u32;
        send_request(
            &mut socket,
            CreateWindowRequest {
                depth: 0,
                wid: window,
                parent: ROOT_WINDOW,
                x: 10,
                y: 20,
                width: 64,
                height: 48,
                border_width: 0,
                class: WindowClass::INPUT_OUTPUT,
                visual: 0,
                value_list: Cow::Owned(CreateWindowAux {
                    background_pixel: Some(0x0033_6699),
                    event_mask: Some(EventMask::from(
                        u32::from(EventMask::BUTTON_PRESS) | u32::from(EventMask::KEY_PRESS),
                    )),
                    ..Default::default()
                }),
            },
        );
        send_request(&mut socket, MapWindowRequest { window });

        // 用一次往返确认上面的请求已经被处理：事件是投给"当前窗口树"的，
        // 建窗还没生效时注入就会打空，测试会退化成等超时。
        send_request(&mut socket, GetGeometryRequest { drawable: window });
        let _ = read_reply(&mut socket, "GetGeometry 回复");

        {
            let mut state = shared.state();
            state.pointer_motion(30, 40);
            state.pointer_button(1, true);
        }
        match read_event(&mut socket, "ButtonPress") {
            XEvent::ButtonPress(event) => {
                assert_eq!(event.event, window, "事件应直接投给鼠标下的窗口");
                assert_eq!(event.detail, 1, "左键是 1 号键");
                assert_eq!((event.root_x, event.root_y), (30, 40));
                assert_eq!((event.event_x, event.event_y), (20, 20), "坐标相对接收窗口");
                assert_eq!(event.child, 0, "窗口内部没有更深的子窗口");
            }
            other => panic!("期望 ButtonPress，实际 {other:?}"),
        }

        {
            let mut state = shared.state();
            state.set_input_focus(window, u8::from(InputFocus::PARENT));
            assert_eq!(state.input.focus, window);
            state.key_event(38, true, false); // keycode 38 = 'a'
        }
        match read_event(&mut socket, "KeyPress") {
            XEvent::KeyPress(event) => {
                assert_eq!(event.event, window);
                assert_eq!(event.detail, 38);
                assert_eq!(u16::from(event.state) & 0x01, 0, "没按 Shift 时 state 不该有 ShiftMask");
            }
            other => panic!("期望 KeyPress，实际 {other:?}"),
        }

        // 按下 Shift 再打 'A'：服务端要把 ShiftMask 放进后续事件的 state 里
        {
            let mut state = shared.state();
            state.key_event(50, true, false); // Shift_L
            state.key_event(38, true, true); // 'A'
        }
        for _ in 0..2 {
            let _ = read_event(&mut socket, "Shift/KeyPress");
        }
        let state_after = shared.state().input.modifiers;
        assert_eq!(state_after & 0x01, 0x01, "Shift 按下后修饰位要置位");
    }

    fn read_event(socket: &mut std::net::TcpStream, what: &str) -> XEvent {
        let frame = read_frame(socket, what);
        XEvent::parse(&frame, &NoExtensions)
            .unwrap_or_else(|e| panic!("x11rb 解析{what}失败：{e:?}，帧 {frame:02x?}"))
    }

    /// M0 验收：握手成功、客户端能解析我们的 setup reply，未实现的请求拿到 BadRequest。
    ///
    /// 这里用 `ReparentWindow` 当例子：它仍然没实现（窗口管理器才需要它，
    /// 而 RustTerm 目前没有 WM）。`OpenFont` 已经从 M2 起实现了，不能再用它当例子。
    #[test]
    fn handshake_succeeds_and_unimplemented_request_gets_bad_request() {
        let (addr, _runtime, _shared) = spawn_server();
        let mut socket = connect(addr, 0);

        let request = ReparentWindowRequest {
            window: 0x0020_0100,
            parent: ROOT_WINDOW,
            x: 0,
            y: 0,
        };
        send_request(&mut socket, request);
        let error = read_frame(&mut socket, "ReparentWindow 的错误帧");
        assert_eq!(error[0], 0, "0 = Error");
        assert_eq!(error[1], 1, "1 = BadRequest");
        assert_eq!(
            u16::from_ne_bytes([error[2], error[3]]),
            1,
            "握手后第一个请求的序列号是 1"
        );
        assert_eq!(error[10], 7, "ReparentWindow 的 major opcode 是 7");
    }

    /// 客户端要求大端字节序时要明确拒绝，而不是回一段它读不懂的 setup reply。
    #[test]
    fn big_endian_client_is_rejected() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("建 tokio runtime");

        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(serve_tcp(
                listener,
                ServerShared::new(ServerConfig::default()),
            ));

            let mut socket = tokio::net::TcpStream::connect(addr).await.unwrap();
            // 手写一个 MSBFirst 的 setup request：'B' + pad + major/minor/name_len/data_len
            let mut request = vec![0x42u8, 0];
            request.extend_from_slice(&11u16.to_be_bytes());
            request.extend_from_slice(&0u16.to_be_bytes());
            request.extend_from_slice(&0u16.to_be_bytes()); // 认证名长度
            request.extend_from_slice(&0u16.to_be_bytes()); // 认证数据长度
            request.extend_from_slice(&[0, 0]);
            socket.write_all(&request).await.unwrap();

            // status(1) 与 reason 长度(1) 都是单字节，不受字节序影响
            let mut head = [0u8; 8];
            socket.read_exact(&mut head).await.unwrap();
            assert_eq!(head[0], 0, "status 0 = setup failed");
            assert!(head[1] > 0, "setup failed 必须带上原因");
        });
    }

    /// 颜色 / 光标 / 抓取这一批请求。
    ///
    /// Xt+Xaw 的程序（xeyes 就是）启动阶段必然会用到它们：解析颜色名要
    /// `LookupColor`（XParseColor），`XCreateFontCursor` 要
    /// `OpenFont("cursor") + CreateGlyphCursor`，弹出菜单要 `GrabPointer`。
    /// 以前这些请求落到兜底的 BadRequest，客户端表现为
    /// `X Error of failed request: BadRequest` 然后退出。
    #[test]
    fn color_cursor_and_grab_requests_work() {
        let (addr, _runtime, _shared) = spawn_server();
        // 每个测试都起一台新的服务端，所以这是第 0 个客户端（资源 ID 区间 0x0020_0000）
        let mut socket = connect(addr, 0);
        let font = 0x0020_0002u32;
        let cursor = 0x0020_0001u32;

        // ---- LookupColor("red")：XParseColor 解析颜色名走这条 ----
        send_request(
            &mut socket,
            LookupColorRequest {
                cmap: ROOT_COLORMAP,
                name: b"red".to_vec().into(),
            },
        );
        let reply = read_reply(&mut socket, "LookupColor 回复");
        let (lookup, rest) = LookupColorReply::try_parse(&reply).expect("解析 LookupColor");
        assert!(rest.is_empty(), "LookupColor 回复长度必须自洽");
        assert_eq!(
            (lookup.exact_red, lookup.exact_green, lookup.exact_blue),
            (0xffff, 0, 0)
        );

        // ---- AllocNamedColor("white")：Xt 转换 XtDefaultBackground 走这条 ----
        send_request(
            &mut socket,
            AllocNamedColorRequest {
                cmap: ROOT_COLORMAP,
                name: b"white".to_vec().into(),
            },
        );
        let reply = read_reply(&mut socket, "AllocNamedColor 回复");
        let (alloc, _) = AllocNamedColorReply::try_parse(&reply).expect("解析 AllocNamedColor");
        assert_eq!(alloc.pixel, 0x00ff_ffff, "24 位 TrueColor 的 white");

        // ---- 未知颜色名必须是 BadName(15) 而不是 BadRequest(1) ----
        send_request(
            &mut socket,
            LookupColorRequest {
                cmap: ROOT_COLORMAP,
                name: b"definitely-not-a-color".to_vec().into(),
            },
        );
        let error = read_frame(&mut socket, "LookupColor 错误帧");
        assert_eq!(error[1], 15, "15 = BadName（客户端会退回默认色）");
        assert_eq!(
            u16::from_ne_bytes([error[2], error[3]]),
            3,
            "错误帧要带出错请求的序列号（第 3 条请求）"
        );

        // ---- XCreateFontCursor 的两步：OpenFont("cursor") + CreateGlyphCursor ----
        send_request(
            &mut socket,
            OpenFontRequest {
                fid: font,
                name: b"cursor".to_vec().into(),
            },
        );
        send_request(
            &mut socket,
            CreateGlyphCursorRequest {
                cid: cursor,
                source_font: font,
                mask_font: font,
                source_char: 68,
                mask_char: 68,
                fore_red: 0,
                fore_green: 0,
                fore_blue: 0,
                back_red: 0xffff,
                back_green: 0xffff,
                back_blue: 0xffff,
            },
        );

        // 前两条没有回复：后面这条能正常拿到回复，就说明它们没有被当成错误
        send_request(
            &mut socket,
            QueryBestSizeRequest {
                class: QueryShapeOf::LARGEST_CURSOR,
                drawable: ROOT_WINDOW,
                width: 16,
                height: 16,
            },
        );
        let reply = read_reply(&mut socket, "QueryBestSize 回复");
        let (best, _) = QueryBestSizeReply::try_parse(&reply).expect("解析 QueryBestSize");
        assert_eq!((best.width, best.height), (16, 16));

        // ---- GrabPointer 必须回 Success（Xaw 菜单靠它）----
        send_request(
            &mut socket,
            GrabPointerRequest {
                owner_events: false,
                grab_window: ROOT_WINDOW,
                event_mask: EventMask::BUTTON_PRESS,
                pointer_mode: GrabMode::ASYNC,
                keyboard_mode: GrabMode::ASYNC,
                confine_to: 0,
                cursor: 0,
                time: 0,
            },
        );
        let reply = read_reply(&mut socket, "GrabPointer 回复");
        let (grab, _) = GrabPointerReply::try_parse(&reply).expect("解析 GrabPointer");
        assert_eq!(grab.status, GrabStatus::SUCCESS);

        // ---- GetModifierMapping：toolkit 靠它认修饰键，不能是空表 ----
        send_request(&mut socket, GetModifierMappingRequest);
        let reply = read_reply(&mut socket, "GetModifierMapping 回复");
        let (modmap, _) =
            GetModifierMappingReply::try_parse(&reply).expect("解析 GetModifierMapping");
        assert_eq!(modmap.keycodes.len(), 64, "8 个修饰键 × 8 个 keycode");
        assert!(
            modmap.keycodes.contains(&50),
            "Shift_L(50) 必须在修饰键映射里：{:?}",
            modmap.keycodes
        );

        // ---- 释放后的光标再用必须是 BadCursor(6) ----
        send_request(&mut socket, FreeCursorRequest { cursor });
        send_request(
            &mut socket,
            RecolorCursorRequest {
                cursor,
                fore_red: 1,
                fore_green: 2,
                fore_blue: 3,
                back_red: 4,
                back_green: 5,
                back_blue: 6,
            },
        );
        let error = read_frame(&mut socket, "RecolorCursor 错误帧");
        assert_eq!(error[1], 6, "6 = BadCursor（已释放的光标不能再用）");
    }

    /// M1 验收：建窗、映射、事件、绘制点、GetImage 读回像素、几何/树/属性。
    #[test]
    fn core_requests_work_end_to_end() {
        let (addr, _runtime, shared) = spawn_server();
        let mut socket = connect(addr, 0);

        let window = 0x0020_0001u32;
        let gc = 0x0020_0002u32;
        let property = b"XSEL_DATA";

        // ---- CreateWindow（红底 + 结构/曝光事件） ----
        send_request(
            &mut socket,
            CreateWindowRequest {
                depth: 0,
                wid: window,
                parent: ROOT_WINDOW,
                x: 10,
                y: 20,
                width: 64,
                height: 48,
                border_width: 0,
                class: WindowClass::INPUT_OUTPUT,
                visual: 0,
                value_list: Cow::Owned(CreateWindowAux {
                    background_pixel: Some(0x00ff_0000),
                    event_mask: Some(EventMask::from(
                        u32::from(EventMask::STRUCTURE_NOTIFY) | u32::from(EventMask::EXPOSURE),
                    )),
                    ..Default::default()
                }),
            },
        );

        // CreateWindow 在父窗口上发 CreateNotify；我们没有在 root 上选事件，收不到。
        // 接下来 MapWindow 会按顺序产生 MapNotify + Expose。
        send_request(&mut socket, MapWindowRequest { window });

        match read_event(&mut socket, "MapNotify") {
            XEvent::MapNotify(event) => {
                assert_eq!(event.window, window);
                assert_eq!(event.event, window);
                assert_eq!(event.sequence, 2);
            }
            other => panic!("期望 MapNotify，实际 {other:?}"),
        }
        match read_event(&mut socket, "Expose") {
            XEvent::Expose(event) => {
                assert_eq!(event.window, window);
                assert_eq!((event.x, event.y), (0, 0));
                assert_eq!((event.width, event.height), (64, 48));
            }
            other => panic!("期望 Expose，实际 {other:?}"),
        }

        // ---- GetGeometry ----
        send_request(
            &mut socket,
            GetGeometryRequest {
                drawable: window,
            },
        );
        let reply = read_reply(&mut socket, "GetGeometry 回复");
        let (geometry, rest) = GetGeometryReply::try_parse(&reply).expect("解析 GetGeometry");
        assert!(rest.is_empty());
        assert_eq!(geometry.sequence, 3);
        assert_eq!((geometry.x, geometry.y), (10, 20));
        assert_eq!((geometry.width, geometry.height), (64, 48));
        assert_eq!(geometry.border_width, 0);

        // ---- QueryTree ----
        send_request(&mut socket, QueryTreeRequest { window: ROOT_WINDOW });
        let reply = read_reply(&mut socket, "QueryTree 回复");
        let (tree, _) = QueryTreeReply::try_parse(&reply).expect("解析 QueryTree");
        assert_eq!(tree.parent, 0, "根窗口没有父窗口");
        assert_eq!(tree.children, vec![window]);

        // ---- CreateGC + PolyPoint（画一个蓝点） ----
        send_request(
            &mut socket,
            CreateGCRequest {
                cid: gc,
                drawable: window,
                value_list: Cow::Owned(CreateGCAux {
                    foreground: Some(0x0000_00ff),
                    ..Default::default()
                }),
            },
        );
        send_request(
            &mut socket,
            PolyPointRequest {
                coordinate_mode: CoordMode::ORIGIN,
                drawable: window,
                gc,
                points: vec![Point { x: 5, y: 7 }].into(),
            },
        );

        // ---- GetImage 读回那个点 ----
        send_request(
            &mut socket,
            GetImageRequest {
                format: ImageFormat::Z_PIXMAP,
                drawable: window,
                x: 5,
                y: 7,
                width: 1,
                height: 1,
                plane_mask: 0xffff_ffff,
            },
        );
        let reply = read_reply(&mut socket, "GetImage(窗口) 回复");
        let (image, _) = GetImageReply::try_parse(&reply).expect("解析 GetImage");
        assert_eq!(image.depth, 24);
        assert_eq!(image.data, 0x0000_00ffu32.to_ne_bytes(), "画上去的蓝色像素");

        // ---- 窗口背景写进屏幕缓冲：GetImage(root) 能看到红色窗口 ----
        send_request(
            &mut socket,
            GetImageRequest {
                format: ImageFormat::Z_PIXMAP,
                drawable: ROOT_WINDOW,
                x: 10,
                y: 20,
                width: 1,
                height: 1,
                plane_mask: 0xffff_ffff,
            },
        );
        let reply = read_reply(&mut socket, "GetImage(root) 回复");
        let (image, _) = GetImageReply::try_parse(&reply).expect("解析 GetImage(root)");
        assert_eq!(image.data, 0x00ff_0000u32.to_ne_bytes(), "合成后的窗口背景");

        // ---- atom + property 往返 ----
        send_request(
            &mut socket,
            InternAtomRequest {
                only_if_exists: false,
                name: property.to_vec().into(),
            },
        );
        let reply = read_reply(&mut socket, "InternAtom 回复");
        let (atom, _) = InternAtomReply::try_parse(&reply).expect("解析 InternAtom");
        // 具体编号取决于启动时服务端自己 intern 了多少个内部 atom，
        // 所以校验"名字进表了"和"在预定义表之后"，不写死数字。
        assert!(
            atom.atom > LAST_PREDEFINED_ATOM,
            "新 atom 从预定义表之后分配，实际 {}",
            atom.atom
        );
        {
            let state = shared.state();
            assert_eq!(
                state.atoms.get(atom.atom as usize).and_then(|n| n.as_deref()),
                Some("XSEL_DATA"),
                "InternAtom 的返回值必须能查回名字"
            );
        }

        send_request(
            &mut socket,
            ChangePropertyRequest {
                mode: PropMode::REPLACE,
                window,
                property: atom.atom,
                type_: AtomEnum::STRING.into(),
                format: 8,
                data_len: property.len() as u32,
                data: property.to_vec().into(),
            },
        );
        // 没在窗口上选 PropertyChangeMask，所以不会有 PropertyNotify

        send_request(
            &mut socket,
            GetPropertyRequest {
                delete: false,
                window,
                property: atom.atom,
                type_: AtomEnum::STRING.into(),
                long_offset: 0,
                long_length: 0,
            },
        );
        let reply = read_reply(&mut socket, "GetProperty 回复");
        let (got, _) = GetPropertyReply::try_parse(&reply).expect("解析 GetProperty");
        assert_eq!(got.format, 8);
        assert_eq!(got.value, property);

        // ---- 清理 ----
        send_request(&mut socket, DestroyWindowRequest { window });
        match read_event(&mut socket, "DestroyNotify") {
            XEvent::DestroyNotify(event) => assert_eq!(event.window, window),
            other => panic!("期望 DestroyNotify，实际 {other:?}"),
        }
    }

    /// 读一个"固定部分不是 32 字节"的回复（`QueryFont` / `FontInfo` 的固定部分是 60）。
    ///
    /// `length` 字段按协议数的是**超出 32 字节通用回复头**的部分，所以整条回复的
    /// 长度是 `32 + length * 4`；固定部分多出来的那 28 字节**已经算在 length 里**，
    /// 不能再单独加一次（加两次就会多读 28 字节，把后面的流读歪）。
    fn read_reply_with_fixed(socket: &mut std::net::TcpStream, fixed: usize, what: &str) -> Vec<u8> {
        let head = read_exact(socket, 8, what);
        let after_header = u32::from_ne_bytes([head[4], head[5], head[6], head[7]]) as usize * 4;
        let total = 32 + after_header;
        assert!(
            total >= fixed,
            "{what}：length 字段给出的总长 {total} 比固定部分 {fixed} 还小"
        );
        let mut reply = head;
        reply.extend_from_slice(&read_exact(socket, total - 8, what));
        reply
    }

    /// 用 GetImage 读回一块像素。
    fn read_pixels(
        socket: &mut std::net::TcpStream,
        drawable: u32,
        x: u16,
        y: u16,
        width: u16,
        height: u16,
    ) -> Vec<u32> {
        send_request(
            socket,
            GetImageRequest {
                format: ImageFormat::Z_PIXMAP,
                drawable,
                x: x as i16,
                y: y as i16,
                width,
                height,
                plane_mask: 0xffff_ffff,
            },
        );
        let reply = read_reply(socket, "GetImage 回复");
        let (image, _) = GetImageReply::try_parse(&reply).expect("解析 GetImage");
        image
            .data
            .chunks_exact(4)
            .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
            .collect()
    }

    /// M2 验收：字体查询、文字绘制、圆弧与多边形填充。
    #[test]
    fn fonts_text_and_extended_drawing_work() {
        let (addr, _runtime, _shared) = spawn_server();
        let mut socket = connect(addr, 0);

        let window = 0x0020_0001u32;
        let gc = 0x0020_0002u32;
        let font = 0x0020_0003u32;

        send_request(
            &mut socket,
            CreateWindowRequest {
                depth: 0,
                wid: window,
                parent: ROOT_WINDOW,
                x: 0,
                y: 0,
                width: 64,
                height: 32,
                border_width: 0,
                class: WindowClass::INPUT_OUTPUT,
                visual: 0,
                value_list: Cow::Owned(CreateWindowAux {
                    background_pixel: Some(0),
                    event_mask: Some(EventMask::from(
                        u32::from(EventMask::STRUCTURE_NOTIFY) | u32::from(EventMask::EXPOSURE),
                    )),
                    ..Default::default()
                }),
            },
        );
        send_request(&mut socket, MapWindowRequest { window });
        let _ = read_event(&mut socket, "MapNotify");
        let _ = read_event(&mut socket, "Expose");

        // ---- OpenFont + QueryFont ----
        send_request(
            &mut socket,
            OpenFontRequest {
                fid: font,
                name: Cow::Owned(b"fixed".to_vec()),
            },
        );
        send_request(&mut socket, QueryFontRequest { font });
        let reply = read_reply_with_fixed(&mut socket, 60, "QueryFont 回复");
        let (query, rest) = QueryFontReply::try_parse(&reply).expect("解析 QueryFont");
        assert!(rest.is_empty(), "回复长度必须自洽");
        assert_eq!(query.font_ascent, 10);
        assert_eq!(query.font_descent, 4);
        assert_eq!(query.max_bounds.character_width, 7, "等宽字体的字符宽度");
        assert_eq!(query.char_infos.len(), 256, "0..=255 每个字符一份度量");
        assert!(
            query.properties.iter().any(|property| property.name != 0),
            "字体属性不能为空（客户端靠它判断是否等宽）"
        );

        // ---- QueryTextExtents：宽度只算到最后一个字符的起点 ----
        send_request(
            &mut socket,
            QueryTextExtentsRequest {
                font,
                string: Cow::Owned(vec![
                    Char2b { byte1: 0, byte2: b'A' },
                    Char2b { byte1: 0, byte2: b'B' },
                ]),
            },
        );
        let reply = read_reply(&mut socket, "QueryTextExtents 回复");
        let (extents, _) = QueryTextExtentsReply::try_parse(&reply).expect("解析 QueryTextExtents");
        assert_eq!(extents.overall_width, 7);

        // ---- ListFonts ----
        send_request(
            &mut socket,
            ListFontsRequest {
                max_names: 4,
                pattern: Cow::Owned(b"fixed".to_vec()),
            },
        );
        let reply = read_reply(&mut socket, "ListFonts 回复");
        let (list, _) = ListFontsReply::try_parse(&reply).expect("解析 ListFonts");
        assert_eq!(list.names.len(), 1);
        assert_eq!(list.names[0].name, b"fixed");

        // ---- ListFontsWithInfo：多条回复 + 空名字结束标记 ----
        send_request(
            &mut socket,
            ListFontsWithInfoRequest {
                max_names: 1,
                pattern: Cow::Owned(b"*".to_vec()),
            },
        );
        let reply = read_reply_with_fixed(&mut socket, 60, "FontInfo 回复");
        let (info, _) = ListFontsWithInfoReply::try_parse(&reply).expect("解析 FontInfo");
        assert!(!info.name.is_empty(), "第一条 FontInfo 必须带字体名");
        let reply = read_reply_with_fixed(&mut socket, 60, "FontInfo 结束标记");
        let (end, _) = ListFontsWithInfoReply::try_parse(&reply).expect("解析结束标记");
        assert!(end.name.is_empty(), "列表以空名字结束");

        // ---- GC + ImageText8 ----
        send_request(
            &mut socket,
            CreateGCRequest {
                cid: gc,
                drawable: window,
                value_list: Cow::Owned(CreateGCAux {
                    foreground: Some(0x00ff_ffff),
                    background: Some(0x0000_0000),
                    font: Some(font),
                    ..Default::default()
                }),
            },
        );
        send_request(
            &mut socket,
            ImageText8Request {
                drawable: window,
                gc,
                x: 1,
                y: 12,
                string: Cow::Owned(b"HI".to_vec()),
            },
        );
        let pixels = read_pixels(&mut socket, window, 0, 0, 16, 14);
        let white = pixels.iter().filter(|pixel| **pixel == 0x00ff_ffff).count();
        assert!(white > 8, "文字应当画出前景像素，实际只有 {white} 个");
        assert_eq!(pixels[0], 0, "字格之外应当保持窗口背景");

        // ---- FillPoly ----
        send_request(
            &mut socket,
            FillPolyRequest {
                drawable: window,
                gc,
                shape: PolyShape::CONVEX,
                coordinate_mode: CoordMode::ORIGIN,
                points: Cow::Owned(vec![
                    Point { x: 40, y: 2 },
                    Point { x: 62, y: 2 },
                    Point { x: 51, y: 30 },
                ]),
            },
        );
        let pixels = read_pixels(&mut socket, window, 40, 2, 22, 28);
        let white = pixels.iter().filter(|pixel| **pixel == 0x00ff_ffff).count();
        assert!(white > 50, "三角形内部应当被填充，实际只有 {white} 个像素");

        // ---- PolyFillArc（换前景色，确保是这一笔画的） ----
        send_request(
            &mut socket,
            ChangeGCRequest {
                gc,
                value_list: Cow::Owned(ChangeGCAux {
                    foreground: Some(0x0000_ff00),
                    ..Default::default()
                }),
            },
        );
        send_request(
            &mut socket,
            PolyFillArcRequest {
                drawable: window,
                gc,
                arcs: Cow::Owned(vec![x11rb_protocol::protocol::xproto::Arc {
                    x: 4,
                    y: 16,
                    width: 20,
                    height: 14,
                    angle1: 0,
                    angle2: 360 * 64,
                }]),
            },
        );
        let pixels = read_pixels(&mut socket, window, 4, 16, 20, 14);
        assert!(
            pixels.iter().any(|pixel| *pixel == 0x0000_ff00),
            "整圆内部应当被填充"
        );

        // ---- 收尾：关字体、销毁窗口 ----
        send_request(&mut socket, CloseFontRequest { font });
        send_request(&mut socket, DestroyWindowRequest { window });
        match read_event(&mut socket, "DestroyNotify") {
            XEvent::DestroyNotify(event) => assert_eq!(event.window, window),
            other => panic!("期望 DestroyNotify，实际 {other:?}"),
        }
    }

    /// 多客户端：A 创建的窗口，B 能查询（资源表是服务端全局的）。
    #[test]
    fn resources_are_visible_across_connections() {
        let (addr, _runtime, _shared) = spawn_server();
        let mut first = connect(addr, 0);
        let mut second = connect(addr, 1);

        let window = 0x0020_0010u32;
        send_request(
            &mut first,
            CreateWindowRequest {
                depth: 0,
                wid: window,
                parent: ROOT_WINDOW,
                x: 0,
                y: 0,
                width: 32,
                height: 32,
                border_width: 0,
                class: WindowClass::INPUT_OUTPUT,
                visual: 0,
                value_list: Cow::Owned(CreateWindowAux::default()),
            },
        );

        // 两条连接各有自己的处理任务，CreateWindow 不一定先于 QueryTree 被处理。
        // 先在第一条连接上做一次往返，保证窗口已经进资源表。
        send_request(&mut first, GetInputFocusRequest);
        let _ = read_reply(&mut first, "GetInputFocus 回复（同步用）");

        send_request(&mut second, QueryTreeRequest { window: ROOT_WINDOW });
        let reply = read_reply(&mut second, "QueryTree 回复");
        let (tree, _) = QueryTreeReply::try_parse(&reply).expect("解析 QueryTree");
        assert_eq!(tree.children, vec![window]);
    }
}
