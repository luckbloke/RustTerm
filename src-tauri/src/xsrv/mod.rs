//! 进程内 X11 服务端（自研，纯 Rust）。
//!
//! 设计与里程碑见 `docs/x11-server.md`。当前进度：**M2 + M5/M6 的精简版**
//! —— M1（握手、分帧、资源与窗口语义、核心事件）之上有绘制能力（圆弧/多边形、
//! 线宽与虚线、tile/stipple、核心字体），并且已经接进应用：
//! `host.rs` 起进程内服务端并分配 display，`viewer.rs` 把合成结果当帧推给
//! 前端 canvas，`input.rs` 把画布上的键鼠翻译成 X 事件。
//!
//! 边界：线格式（请求解析、回复/事件编码、资源 ID 分配、认证）复用
//! `x11rb-protocol`，本模块只实现服务端语义。这样精力花在协议行为上，
//! 而不是字节拼装与长度回填这类容易写错的地方。

pub mod draw;
pub mod error;
pub mod font;
pub mod font_data;
pub mod handshake;
pub mod host;
pub mod input;
pub mod misc;
pub mod raster;
pub mod request;
pub mod server;
pub mod state;
pub mod viewer;

pub use handshake::{resource_id_base, SetupError, SETUP_PREFIX_LEN};
pub use host::{HostServer, XInputEvent};
pub use server::{serve_stream, serve_tcp, ServerConfig, ServerShared};
