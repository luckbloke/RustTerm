use crate::hostkey::{describe_failure, HostKeyChecker, HostKeyPolicy, X11Channel};
use crate::sftp::SftpHandle;
use anyhow::Result;
use russh::client::{self, Handle, KeyboardInteractiveAuthResponse};
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg};
use russh::{Channel, ChannelMsg};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc;
use std::borrow::Cow;

pub struct SshHandle {
    input_tx: mpsc::UnboundedSender<Vec<u8>>,
    resize_tx: mpsc::UnboundedSender<(u16, u16)>,
    pub sftp: Arc<SftpHandle>,
    pub client: Arc<Handle<HostKeyChecker>>,
    /// SSH X11 通道的接收端。启用转发时由调用方取走并交给 X server。
    x11_rx: Option<mpsc::UnboundedReceiver<X11Channel>>,
    /// 本次连接是否请求了 X11 转发（决定 `setup_x11` 能不能走兼容模式）。
    pub x11_forwarding: bool,
}

impl SshHandle {
    pub fn write(&self, data: &[u8]) -> Result<()> {
        let _ = self.input_tx.send(data.to_vec());
        Ok(())
    }
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let _ = self.resize_tx.send((cols, rows));
        Ok(())
    }
    /// 取走 X11 通道接收端。只能取一次；未启用转发时返回 `None`。
    pub fn take_x11_channels(&mut self) -> Option<mpsc::UnboundedReceiver<X11Channel>> {
        self.x11_rx.take()
    }
}

/// 生成 X11 认证 cookie。
///
/// 内建 X server 不校验 cookie，外部 VcXsrv/Xming 以 `-ac` 启动也不校验，
/// 因此这里只保证格式合法（32 个十六进制字符）且每次不同。
fn x11_cookie() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// 建立到主机的 SSH 连接，并在握手期间校验主机密钥。
///
/// `failure` 用来把"主机密钥被拒"的具体原因带出握手过程：
/// `check_server_key` 只能返回 bool，若不额外记录，用户只会看到
/// 一句含糊的握手失败，无法区分是密钥变了还是网络问题。
async fn connect_target<T>(
    policy: HostKeyPolicy,
    target: T,
    host: &str,
    port: u16,
    failure: &Arc<Mutex<Option<String>>>,
    x11_sink: Option<mpsc::UnboundedSender<X11Channel>>,
) -> Result<Handle<HostKeyChecker>>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    // 显式配置：在默认安全算法之后，追加旧算法兜底
    let mut config = client::Config::default();
    {
        let p = &mut config.preferred;

        // 1. 旧 KEX：DH group1 / group14 (SHA-1)
        //    把它们追加到末尾，现代算法优先，旧算法兜底
        let mut kex: Vec<russh::kex::Name> = p.kex.iter().copied().collect();
        kex.push(russh::kex::DH_G1_SHA1);
        kex.push(russh::kex::DH_G14_SHA1);
        kex.push(russh::kex::DH_GEX_SHA1);
        p.kex = Cow::Owned(kex);

        // cipher
        let mut cipher: Vec<russh::cipher::Name> = p.cipher.iter().copied().collect();
        cipher.push(russh::cipher::AES_128_CBC);
        cipher.push(russh::cipher::AES_192_CBC);
        cipher.push(russh::cipher::AES_256_CBC);
        cipher.push(russh::cipher::TRIPLE_DES_CBC);
        p.cipher = Cow::Owned(cipher);

        // mac
        let mut mac: Vec<russh::mac::Name> = p.mac.iter().copied().collect();
        mac.push(russh::mac::HMAC_SHA1);
        p.mac = Cow::Owned(mac);

        // 4. 旧主机密钥算法：ssh-rsa (SHA-1)
        let mut key: Vec<russh::keys::Algorithm> = p.key.iter().cloned().collect();
        key.push(russh::keys::Algorithm::Rsa { hash: None }); // None = SHA-1
        p.key = Cow::Owned(key);
    }

    let config = Arc::new(config);
    let mut checker = HostKeyChecker::new(policy, host, port);
    if let Some(sink) = x11_sink {
        checker = checker.with_x11_sink(sink);
    }
    let reporter = checker.failure_reporter();
    let result = client::connect_stream(config, target, checker).await;
    if result.is_err() {
        if let Ok(reason) = reporter.lock() {
            if let Ok(mut slot) = failure.lock() {
                *slot = reason.clone();
            }
        }
    }
    Ok(result?)
}

/// 连接失败时区分"主机密钥问题"与普通网络/协议错误。
fn connection_error(
    host: &str,
    port: u16,
    e: anyhow::Error,
    failure: &Arc<Mutex<Option<String>>>,
) -> anyhow::Error {
    let message = describe_failure(failure, || format!("connect-failed:{host}:{port}"));
    anyhow::anyhow!("{message} ({e})")
}

/// 尝试多种认证方式，直到成功或全部失败。
///
/// 顺序：
/// 1. password——现代服务器默认
/// 2. keyboard-interactive——老服务器 / `PasswordAuthentication no` 但
///    `KbdInteractiveAuthentication yes` 时，PAM 把密码转发到键盘交互
///
/// 服务器 `sshd_config` 里 `PasswordAuthentication no` 时，
/// password 会被直接拒绝，必须 fallback 到 keyboard-interactive。
async fn authenticate_with_fallback(
    handle: &mut Handle<HostKeyChecker>,
    user: &str,
    password: &str,
) -> Result<()> {
    // 1. 先试 password
    let auth = handle.authenticate_password(user, password).await?;
    if auth.success() {
        return Ok(());
    }
    eprintln!("[ssh] password 认证失败: {:?}，尝试 keyboard-interactive", auth);

    // 2. keyboard-interactive
    //    服务器会发一个 InfoRequest，通常是 "Password: " 提示，
    //    我们把密码作为响应发回去。
    let resp = handle
        .authenticate_keyboard_interactive_start(user, None::<String>)
        .await?;

    match resp {
        KeyboardInteractiveAuthResponse::Success => Ok(()),
        KeyboardInteractiveAuthResponse::Failure { .. } => {
            anyhow::bail!("auth-failed");
        }
        KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
            // 服务器给 N 个提示，我们全都回同一个密码。
            // PAM 场景通常只有一个 "Password: " 提示。
            let responses = vec![password.to_string(); prompts.len()];
            let resp = handle
                .authenticate_keyboard_interactive_respond(responses)
                .await?;
            match resp {
                KeyboardInteractiveAuthResponse::Success => Ok(()),
                KeyboardInteractiveAuthResponse::Failure { .. } => {
                    anyhow::bail!("auth-failed");
                }
                KeyboardInteractiveAuthResponse::InfoRequest { .. } => {
                    // 多轮交互（少见）。不支持，直接失败。
                    anyhow::bail!("auth-failed: 服务器要求多轮键盘交互");
                }
            }
        }
    }
}

/// `x11-req` 的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum X11Status {
    /// sshd 接受了转发：远端 shell 里有它设置的 DISPLAY。
    Accepted,
    /// sshd 明确拒绝（X11Forwarding no、缺 xauth、authorized_keys 里的限制）。
    Rejected,
    /// 没等到回复。不能再当成"成功"：真要成功，sshd 会回 Success。
    NoReply,
}

impl X11Status {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::NoReply => "timeout",
        }
    }
}

/// 会话首包序列的结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct X11Report {
    pub status: X11Status,
    /// 兼容模式设置进远端 shell 的 DISPLAY。没走兼容模式时为 `None`。
    pub display: Option<String>,
}

/// 等 `x11-req` 回复的上限。
///
/// 超过就不能再等：用户在等一个能用的终端，而"没有回复"本身就是要报出去的结论。
const X11_REPLY_TIMEOUT: Duration = Duration::from_millis(1500);

/// 等 `tcpip-forward` 回复的上限。
///
/// 服务端不回这条全局请求时不能把连接卡住（真实服务端都会回）。
const X11_FORWARD_TIMEOUT: Duration = Duration::from_secs(3);

/// 等一个通道请求的回复：`Some(true)` = Success，`Some(false)` = Failure，
/// `None` = 超时或通道结束。
///
/// 调用点保证此时只有这一条请求要回复（pty-req 与 shell 都是 want_reply=false），
/// 因此不会把远端数据或别的回复误当成它的答案。
async fn await_channel_reply(channel: &mut Channel<client::Msg>) -> Option<bool> {
    let deadline = tokio::time::Instant::now() + X11_REPLY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return None;
        }
        match tokio::time::timeout(left, channel.wait()).await {
            Ok(Some(ChannelMsg::Success)) => return Some(true),
            Ok(Some(ChannelMsg::Failure)) => return Some(false),
            // 其它消息与本次请求无关，跳过继续等
            Ok(Some(_)) => continue,
            Ok(None) => return None,
            Err(_) => return None,
        }
    }
}

/// 建立远程会话：pty-req → x11-req → shell。
///
/// sshd 没接住 `x11-req`（拒绝或没回复）时退回**兼容模式**：远端不会有
/// DISPLAY，所以把远端 loopback 上一个端口反向转回本机 X server，再往 shell
/// 里写一条 `DISPLAY`。这条路不需要 xauth，也不依赖服务端的 `X11Forwarding`。
///
/// 抽成独立函数，是为了能对着假 sshd 验证请求顺序与兼容模式（见文末测试）。
pub(crate) async fn open_session_channel(
    channel: &mut Channel<client::Msg>,
    handle: &Handle<HostKeyChecker>,
    cols: u16,
    rows: u16,
    x11: bool,
) -> Result<X11Report, russh::Error> {
    channel
        .request_pty(false, "xterm-256color", cols as u32, rows as u32, 0, 0, &[])
        .await?;

    let mut status = X11Status::NoReply;
    if x11 {
        // `x11-req` 必须在 `request_shell` 之前发：sshd 只有在 shell 启动前收到它，
        // 才会给远端设置 DISPLAY/XAUTHORITY，并把后续的 `x11` 通道转回来。
        channel
            .request_x11(true, false, "MIT-MAGIC-COOKIE-1", x11_cookie(), 0)
            .await?;
        status = match await_channel_reply(channel).await {
            Some(true) => X11Status::Accepted,
            Some(false) => X11Status::Rejected,
            None => X11Status::NoReply,
        };
    }

    channel.request_shell(false).await?;

    let mut display = None;
    if x11 && status != X11Status::Accepted {
        let asked =
            tokio::time::timeout(X11_FORWARD_TIMEOUT, handle.tcpip_forward("127.0.0.1", 0)).await;
        match asked {
            // port == 0 由服务端挑空闲端口并回传；X 的 display 编号是 端口 - 6000。
            Ok(Ok(port)) if (6001..=65535).contains(&port) => {
                let name = format!("localhost:{}.0", port - 6000);
                channel
                    .data(format!("export DISPLAY={name}\n").as_bytes())
                    .await?;
                eprintln!(
                    "[ssh] sshd 未转发 x11（{:?}），已用反向端口 {port} 设置 DISPLAY={name}",
                    status
                );
                display = Some(name);
            }
            Ok(Ok(port)) => {
                eprintln!("[ssh] sshd 未转发 x11（{status:?}），反向端口申请返回 {port}，放弃兼容模式");
            }
            Ok(Err(e)) => {
                eprintln!("[ssh] sshd 未转发 x11（{status:?}），反向端口申请失败（远端可能禁用了 AllowTcpForwarding）：{e}");
            }
            Err(_) => {
                eprintln!("[ssh] sshd 未转发 x11（{status:?}），反向端口申请超时，放弃兼容模式");
            }
        }
    }

    Ok(X11Report { status, display })
}

async fn open_shell_and_sftp(
    app: AppHandle,
    id: String,
    handle: Handle<HostKeyChecker>,
    cols: u16,
    rows: u16,
    x11: bool,
    x11_rx: Option<mpsc::UnboundedReceiver<X11Channel>>,
) -> Result<SshHandle> {
    let mut channel: Channel<client::Msg> = handle.channel_open_session().await?;
    let report = open_session_channel(&mut channel, &handle, cols, rows, x11).await?;
    // 结论同步发出去：前端据此决定开不开 X 画面、要不要提示服务端没转发。
    // 放在这里（而不是帧循环里）是为了 `ssh_connect` 返回时结论已经产生。
    if x11 {
        let _ = app.emit("ssh:x11", serde_json::json!({
            "sessionId": id,
            "status": report.status.as_str(),
            "display": report.display,
        }));
    }

    let sftp_channel = handle.channel_open_session().await?;
    sftp_channel.request_subsystem(true, "sftp").await?;
    let sftp_session = russh_sftp::client::SftpSession::new(sftp_channel.into_stream()).await?;
    let sftp = Arc::new(SftpHandle::new(sftp_session));

    let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (resize_tx, mut resize_rx) = mpsc::unbounded_channel::<(u16, u16)>();
    let client = Arc::new(handle);

    let app_out = app.clone();
    let id_out = id.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = channel.wait() => {
                    match msg {
                        Some(ChannelMsg::Data { data }) => {
                            let _ = app_out.emit("pty:data", serde_json::json!({ "sessionId": id_out, "data": data.to_vec() }));
                        }
                        Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                            let _ = app_out.emit("pty:close", serde_json::json!({ "sessionId": id_out }));
                            break;
                        }
                        _ => {}
                    }
                }
                Some(data) = input_rx.recv() => { let _ = channel.data(&data[..]).await; }
                Some((c, r)) = resize_rx.recv() => { let _ = channel.window_change(c as u32, r as u32, 0, 0).await; }
            }
        }
    });

    Ok(SshHandle { input_tx, resize_tx, sftp, client, x11_rx, x11_forwarding: x11 })
}

/// 按是否启用 X11 转发创建通道收发端。
fn x11_channels(
    enabled: bool,
) -> (
    Option<mpsc::UnboundedSender<X11Channel>>,
    Option<mpsc::UnboundedReceiver<X11Channel>>,
) {
    if enabled {
        let (tx, rx) = mpsc::unbounded_channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    }
}

pub async fn connect(
    app: AppHandle, id: String,
    policy: HostKeyPolicy,
    host: &str, port: u16, user: &str, password: &str,
    cols: u16, rows: u16,
    x11: bool,
) -> Result<SshHandle> {
    let failure = Arc::new(Mutex::new(None));
    let (x11_tx, x11_rx) = x11_channels(x11);
    let target = tokio::net::TcpStream::connect((host, port)).await?;
    let mut handle = connect_target(policy, target, host, port, &failure, x11_tx)
        .await
        .map_err(|e| connection_error(host, port, e, &failure))?;
    authenticate_with_fallback(&mut handle, user, password).await?;
    open_shell_and_sftp(app, id, handle, cols, rows, x11, x11_rx).await
}

pub async fn connect_key(
    app: AppHandle, id: String,
    policy: HostKeyPolicy,
    host: &str, port: u16, user: &str,
    key_path: &str, passphrase: Option<&str>,
    cols: u16, rows: u16,
    x11: bool,
) -> Result<SshHandle> {
    let failure = Arc::new(Mutex::new(None));
    let (x11_tx, x11_rx) = x11_channels(x11);
    let target = tokio::net::TcpStream::connect((host, port)).await?;
    let mut handle = connect_target(policy, target, host, port, &failure, x11_tx)
        .await
        .map_err(|e| connection_error(host, port, e, &failure))?;
    let key = load_secret_key(key_path, passphrase)?;
    let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), None);
    let auth = handle.authenticate_publickey(user, key_with_alg).await?;
    if !auth.success() {
        anyhow::bail!("key-auth-failed");
    }
    open_shell_and_sftp(app, id, handle, cols, rows, x11, x11_rx).await
}

/// 通过跳板机连接目标主机。
///
/// 两段连接都做主机密钥校验：跳板机本身也可能被冒充。
/// X11 转发只加在**目标主机**上：远端 X 客户端在目标主机上，
/// 让它绕一圈回到跳板机没有意义，也会把跳板机的 DISPLAY 搅乱。
pub async fn connect_jump(
    app: AppHandle, id: String,
    policy: HostKeyPolicy,
    jump_host: &str, jump_port: u16, jump_user: &str, jump_password: &str,
    host: &str, port: u16, user: &str, password: &str,
    cols: u16, rows: u16,
    x11: bool,
) -> Result<SshHandle> {
    // 1. 连跳板机
    let jump_failure = Arc::new(Mutex::new(None));
    let jump_stream = tokio::net::TcpStream::connect((jump_host, jump_port)).await?;
    let mut jump = connect_target(
        policy,
        jump_stream,
        jump_host,
        jump_port,
        &jump_failure,
        None,
    )
    .await
    .map_err(|e| connection_error(jump_host, jump_port, e, &jump_failure))?;
    authenticate_with_fallback(&mut jump, jump_user, jump_password)
        .await
        .map_err(|_| anyhow::anyhow!("jump-auth-failed"))?;
    let jump = Arc::new(jump);

    // 2. 通过跳板机开 direct-tcpip 通道到目标主机
    let chan = jump
        .channel_open_direct_tcpip(host, port as u32, "127.0.0.1", 0)
        .await?;

    // 3. 在通道上建立到目标主机的 SSH 连接（同样校验目标主机密钥）
    let target_failure = Arc::new(Mutex::new(None));
    let (x11_tx, x11_rx) = x11_channels(x11);
    let mut target = connect_target(
        policy,
        chan.into_stream(),
        host,
        port,
        &target_failure,
        x11_tx,
    )
    .await
    .map_err(|e| connection_error(host, port, e, &target_failure))?;
    authenticate_with_fallback(&mut target, user, password)
        .await
        .map_err(|_| anyhow::anyhow!("target-auth-failed"))?;

    open_shell_and_sftp(app, id, target, cols, rows, x11, x11_rx).await
}

#[cfg(test)]
mod tests {
    use super::{x11_channels, x11_cookie};

    #[test]
    fn x11_cookie_is_32_hex_chars() {
        let cookie = x11_cookie();
        assert_eq!(cookie.len(), 32);
        assert!(cookie.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn x11_cookie_changes_between_calls() {
        // 16 字节随机数，碰撞概率可以忽略；这条断言防止误写成固定值。
        assert_ne!(x11_cookie(), x11_cookie());
    }

    #[test]
    fn x11_channels_disabled_creates_no_endpoints() {
        let (tx, rx) = x11_channels(false);
        assert!(tx.is_none());
        assert!(rx.is_none());
    }

    #[test]
    fn x11_channels_enabled_creates_both_endpoints() {
        let (tx, rx) = x11_channels(true);
        assert!(tx.is_some());
        assert!(rx.is_some());
    }

    /// 对着假 sshd 跑真实的 `open_session_channel`。
    ///
    /// 这些用例守住三件事：x11-req 一定在 shell 之前发、参数不能被改坏，
    /// 以及 sshd 没接住时兼容模式真的把 DISPLAY 写了进去——"没等到回复"
    /// 以前是按成功处理的，正是"远端 DISPLAY 为空"却毫无提示的来源。
    mod x11_forwarding {
        use crate::hostkey::{HostKeyChecker, HostKeyPolicy, X11Channel};
        use russh::server::{Auth, Msg, Server as _, Session};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use super::super::{open_session_channel, x11_channels, X11Report, X11Status};

        /// 测试专用主机密钥（只为本地假 sshd 生成，不用于任何真实主机）。
        const HOST_KEY: &str = "\
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACCcnsWkmJS+JydeJKYuQNpuDGh3ZQcSSF704BcoT63AOQAAAJhVkn4aVZJ+
GgAAAAtzc2gtZWQyNTUxOQAAACCcnsWkmJS+JydeJKYuQNpuDGh3ZQcSSF704BcoT63AOQ
AAAEDS5yh+VAYLo2IP9EDH/uBWJScArVO4PJ36lubcfcnsKJyexaSYlL4nJ14kpi5A2m4M
aHdlBxJIXvTgFyhPrcA5AAAAE2x3dEBERVNLVE9QLTJFTEROQTUBAg==
-----END OPENSSH PRIVATE KEY-----
";

        /// 假 sshd 对 x11-req 的应答方式。
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum X11Answer {
            Accept,
            Reject,
            /// 像不认识这条请求一样，既不回 Success 也不回 Failure。
            Silent,
        }

        #[derive(Default)]
        struct Seen {
            /// 收到的通道请求，按到达顺序。
            requests: Vec<String>,
            /// 客户端写进远端 shell 的字节。
            shell_input: Vec<u8>,
        }

        impl Seen {
            fn snapshot(&self) -> (Vec<String>, String) {
                (
                    self.requests.clone(),
                    String::from_utf8_lossy(&self.shell_input).to_string(),
                )
            }
        }

        #[derive(Clone)]
        struct FakeSshd {
            answer: X11Answer,
            forward_port: u32,
            seen: Arc<Mutex<Seen>>,
        }

        impl russh::server::Server for FakeSshd {
            type Handler = FakeSshd;
            fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
                self.clone()
            }
            fn handle_session_error(&mut self, _: <Self as russh::server::Handler>::Error) {}
        }

        impl russh::server::Handler for FakeSshd {
            type Error = russh::Error;

            async fn auth_password(
                &mut self,
                _user: &str,
                _password: &str,
            ) -> Result<Auth, Self::Error> {
                Ok(Auth::Accept)
            }

            async fn channel_open_session(
                &mut self,
                _channel: russh::Channel<Msg>,
                reply: russh::server::ChannelOpenHandle,
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                reply.accept().await;
                Ok(())
            }

            async fn pty_request(
                &mut self,
                channel: russh::ChannelId,
                _term: &str,
                _col_width: u32,
                _row_height: u32,
                _pix_width: u32,
                _pix_height: u32,
                _modes: &[(russh::Pty, u32)],
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.seen.lock().unwrap().requests.push("pty".to_string());
                session.channel_success(channel)?;
                Ok(())
            }

            async fn x11_request(
                &mut self,
                channel: russh::ChannelId,
                single_connection: bool,
                x11_auth_protocol: &str,
                x11_auth_cookie: &str,
                x11_screen_number: u32,
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.seen.lock().unwrap().requests.push(format!(
                    "x11 single={single_connection} proto={x11_auth_protocol} cookie_len={} screen={x11_screen_number}",
                    x11_auth_cookie.len()
                ));
                match self.answer {
                    X11Answer::Accept => session.channel_success(channel)?,
                    X11Answer::Reject => session.channel_failure(channel)?,
                    X11Answer::Silent => {}
                }
                Ok(())
            }

            async fn shell_request(
                &mut self,
                channel: russh::ChannelId,
                session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.seen.lock().unwrap().requests.push("shell".to_string());
                session.channel_success(channel)?;
                Ok(())
            }

            async fn data(
                &mut self,
                _channel: russh::ChannelId,
                data: &[u8],
                _session: &mut Session,
            ) -> Result<(), Self::Error> {
                self.seen
                    .lock()
                    .unwrap()
                    .shell_input
                    .extend_from_slice(data);
                Ok(())
            }

            async fn tcpip_forward(
                &mut self,
                _address: &str,
                port: &mut u32,
                _session: &mut Session,
            ) -> Result<bool, Self::Error> {
                // OpenSSH 的语义：请求端口为 0 时由服务端分配并回传。
                *port = self.forward_port;
                Ok(true)
            }
        }

        struct Fake {
            port: u16,
            seen: Arc<Mutex<Seen>>,
        }

        async fn start_fake_sshd(answer: X11Answer) -> Fake {
            let key = russh::keys::decode_secret_key(HOST_KEY, None).expect("测试密钥应当能解析");
            let config = Arc::new(russh::server::Config {
                inactivity_timeout: Some(Duration::from_secs(10)),
                auth_rejection_time: Duration::from_millis(10),
                auth_rejection_time_initial: Some(Duration::ZERO),
                keys: vec![key],
                ..Default::default()
            });
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .expect("应当能监听本地端口");
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(Seen::default()));
            let mut server = FakeSshd {
                answer,
                forward_port: 41234,
                seen: Arc::clone(&seen),
            };
            tokio::spawn(async move {
                let _ = server.run_on_socket(config, &listener).await;
            });
            Fake { port, seen }
        }

        type Client = russh::client::Handle<HostKeyChecker>;

        /// 连接假 sshd，并带上与生产同样的 X11 通道接收端。
        async fn connect(
            port: u16,
            x11: bool,
        ) -> (
            Client,
            Option<tokio::sync::mpsc::UnboundedReceiver<X11Channel>>,
        ) {
            let (tx, rx) = x11_channels(x11);
            // Insecure：测试不该去碰真实的 known_hosts。
            let mut checker = HostKeyChecker::new(HostKeyPolicy::Insecure, "127.0.0.1", port);
            if let Some(tx) = tx {
                checker = checker.with_x11_sink(tx);
            }
            let config = Arc::new(russh::client::Config::default());
            let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("应当能连上假 sshd");
            let mut handle = russh::client::connect_stream(config, stream, checker)
                .await
                .expect("握手应当成功");
            let auth = handle
                .authenticate_password("probe", "probe")
                .await
                .expect("认证应当成功");
            assert!(auth.success());
            (handle, rx)
        }

        /// 假 sshd 的处理是异步的，轮询等它把该记的记完。
        async fn wait_for(
            seen: &Arc<Mutex<Seen>>,
            want: impl Fn(&Seen) -> bool,
        ) -> (Vec<String>, String) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            loop {
                {
                    let guard = seen.lock().unwrap();
                    if want(&guard) {
                        return guard.snapshot();
                    }
                }
                if tokio::time::Instant::now() >= deadline {
                    return seen.lock().unwrap().snapshot();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn run(answer: X11Answer) -> (X11Report, Vec<String>, String) {
            let fake = start_fake_sshd(answer).await;
            let (handle, _rx) = connect(fake.port, true).await;
            let mut channel = handle
                .channel_open_session()
                .await
                .expect("应当能开会话通道");
            let report = open_session_channel(&mut channel, &handle, 80, 24, true)
                .await
                .expect("首包序列不该失败");
            let (requests, shell_input) = wait_for(&fake.seen, |s| s.requests.len() >= 3).await;
            (report, requests, shell_input)
        }

        #[tokio::test]
        async fn x11_req_goes_before_shell_and_accept_is_reported() {
            let (report, requests, shell_input) = run(X11Answer::Accept).await;

            assert_eq!(report.status, X11Status::Accepted);
            assert_eq!(report.display, None, "sshd 接住了就不该再自己写 DISPLAY");
            assert_eq!(requests.len(), 3, "请求序列：{requests:?}");
            assert_eq!(requests[0], "pty");
            assert_eq!(
                requests[1],
                "x11 single=false proto=MIT-MAGIC-COOKIE-1 cookie_len=32 screen=0",
                "x11-req 的参数不能被改坏"
            );
            assert_eq!(requests[2], "shell", "x11-req 必须在 shell 之前");
            assert!(shell_input.is_empty(), "不该往 shell 里写东西：{shell_input:?}");
        }

        #[tokio::test]
        async fn rejected_x11_falls_back_to_reverse_port() {
            let fake = start_fake_sshd(X11Answer::Reject).await;
            let (handle, _rx) = connect(fake.port, true).await;
            let mut channel = handle.channel_open_session().await.unwrap();
            let report = open_session_channel(&mut channel, &handle, 80, 24, true)
                .await
                .unwrap();

            assert_eq!(report.status, X11Status::Rejected);
            // 远端 41234 → display 编号 41234 - 6000
            assert_eq!(report.display.as_deref(), Some("localhost:35234.0"));
            // 写进 shell 的字节是异步送出的，要等它到齐
            let (requests, shell_input) =
                wait_for(&fake.seen, |s| !s.shell_input.is_empty()).await;
            assert_eq!(shell_input, "export DISPLAY=localhost:35234.0\n");
            assert_eq!(requests.len(), 3, "请求序列：{requests:?}");
        }

        #[tokio::test]
        async fn silent_x11_is_not_treated_as_accepted() {
            let fake = start_fake_sshd(X11Answer::Silent).await;
            let (handle, _rx) = connect(fake.port, true).await;
            let mut channel = handle.channel_open_session().await.unwrap();
            let report = open_session_channel(&mut channel, &handle, 80, 24, true)
                .await
                .unwrap();

            assert_eq!(report.status, X11Status::NoReply, "没有回复就不能当成成功");
            assert_eq!(report.display.as_deref(), Some("localhost:35234.0"));
            let (_, shell_input) = wait_for(&fake.seen, |s| !s.shell_input.is_empty()).await;
            assert_eq!(shell_input, "export DISPLAY=localhost:35234.0\n");
        }

        #[tokio::test]
        async fn x11_disabled_sends_no_x11_req() {
            let fake = start_fake_sshd(X11Answer::Accept).await;
            let (handle, rx) = connect(fake.port, false).await;
            assert!(rx.is_none(), "没开转发就不该有通道接收端");
            let mut channel = handle.channel_open_session().await.unwrap();
            let report = open_session_channel(&mut channel, &handle, 80, 24, false)
                .await
                .unwrap();

            assert_eq!(report.status, X11Status::NoReply);
            assert_eq!(report.display, None);
            let (requests, shell_input) = wait_for(&fake.seen, |s| s.requests.len() >= 2).await;
            assert!(
                requests.iter().all(|r| !r.starts_with("x11")),
                "不该发 x11-req：{requests:?}"
            );
            assert!(shell_input.is_empty());
        }
    }
}