//! 帧导出：把服务端的根窗口像素变成前端 canvas 能直接画的 JPEG 脏矩形。
//!
//! 帧格式和 RDP / VNC 完全一致（`remote-desktop.ts` 的 `handleBinaryFrame` 共用）：
//!
//! ```text
//! byte 0-1  : x
//! byte 2-3  : y
//! byte 4-5  : width
//! byte 6-7  : height
//! byte 8-11 : jpeg 字节数
//! byte 12.. : jpeg 数据
//! ```
//!
//! 两个关键约束：
//!
//! - **按需编码**：服务端每次 `compose()` 都会自增 `frame_seq`，序号没变就不做
//!   任何事。X 应用空闲时不会白白烧 CPU 编 JPEG。
//! - **脏矩形而不是整屏**：整屏 1280x800 的 JPEG 每帧上百 KB，经 IPC 传给
//!   webview 再解码，滚动时会明显掉帧。这里拿上一帧做逐行比较求包围盒，
//!   只有变化面积超过阈值（大幅重绘、窗口开关）才退化成整屏。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tauri::ipc::{Channel, InvokeResponseBody};

use super::server::ServerShared;

/// 相邻两帧之间的最小间隔（≈30fps）。再快对 X 应用没有意义，只会堆积 IPC。
const FRAME_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);
/// JPEG 质量：X 桌面以文字/纯色为主，65 已经看不出差别，体积却是 90 的一半。
const JPEG_QUALITY: u8 = 65;
/// 变化面积超过屏幕的这个比例时直接整屏发送——脏矩形本身也要一次全量比较，
/// 面积这么大时拆成矩形反而更亏。
const FULL_FRAME_RATIO: f32 = 0.6;

/// 一帧要发给前端的脏矩形。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl FrameRect {
    fn full(width: usize, height: usize) -> Self {
        Self {
            x: 0,
            y: 0,
            width: width as u16,
            height: height as u16,
        }
    }

    fn area(self) -> usize {
        usize::from(self.width) * usize::from(self.height)
    }
}

/// 帧泵：持有前端通道，按需把屏幕导出成帧。
pub struct FramePump {
    shared: Arc<ServerShared>,
    channel: Mutex<Option<Channel<InvokeResponseBody>>>,
    /// 停止标志：会话关闭时置位，循环自然退出。
    stopped: AtomicBool,
}

impl FramePump {
    pub fn new(shared: Arc<ServerShared>) -> Arc<Self> {
        Arc::new(Self {
            shared,
            channel: Mutex::new(None),
            stopped: AtomicBool::new(false),
        })
    }

    /// 挂上（或替换）前端的帧通道。切标签回来时前端会重新 attach。
    pub fn attach(&self, channel: Channel<InvokeResponseBody>) {
        *self.channel.lock().unwrap_or_else(|e| e.into_inner()) = Some(channel);
        self.stopped.store(false, Ordering::Release);
    }

    pub fn detach(&self) {
        *self.channel.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.detach();
    }

    fn has_viewer(&self) -> bool {
        self.channel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn send(&self, packet: Vec<u8>) {
        let guard = self.channel.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(channel) = guard.as_ref() {
            if channel.send(InvokeResponseBody::Raw(packet)).is_err() {
                // 前端标签已关：丢掉通道，避免后面每帧都失败一遍
                drop(guard);
                self.detach();
            }
        }
    }

    /// 启动帧循环。返回的 `JoinHandle` 在 `stop()` 后自行结束。
    pub fn spawn_loop(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let pump = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(FRAME_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // 上一帧的像素与尺寸：只用于求脏矩形，不参与协议
            let mut previous: Vec<u32> = Vec::new();
            let mut previous_seq = u64::MAX;
            let mut previous_size = (0usize, 0usize);

            loop {
                ticker.tick().await;
                if pump.stopped.load(Ordering::Acquire) {
                    break;
                }
                if !pump.has_viewer() {
                    // 没有观众时把基准帧作废，下次 attach 一定走整屏
                    previous_seq = u64::MAX;
                    continue;
                }

                let Some((seq, width, height, pixels)) = pump.snapshot() else {
                    continue;
                };
                if seq == previous_seq {
                    continue;
                }

                let rect = if previous_size == (width, height) && previous.len() == pixels.len() {
                    dirty_rect(&previous, &pixels, width, height)
                        .filter(|rect| {
                            rect.area() as f32 <= width as f32 * height as f32 * FULL_FRAME_RATIO
                        })
                        .unwrap_or_else(|| FrameRect::full(width, height))
                } else {
                    FrameRect::full(width, height)
                };

                let Some(packet) = encode_frame(&pixels, width, height, rect).await else {
                    previous_seq = seq;
                    continue;
                };
                pump.send(packet);

                previous = pixels;
                previous_size = (width, height);
                previous_seq = seq;
            }
        })
    }

    /// 取一份屏幕快照（尺寸 + 版本号 + 像素副本）。
    fn snapshot(&self) -> Option<(u64, usize, usize, Vec<u32>)> {
        let state = self.shared.state();
        let (width, height, pixels) = state.screen()?;
        Some((
            state.frame_seq,
            width as usize,
            height as usize,
            pixels.to_vec(),
        ))
    }
}

/// 求两帧之间的脏矩形（包围盒）。完全相同返回 `None`。
pub fn dirty_rect(
    previous: &[u32],
    current: &[u32],
    width: usize,
    height: usize,
) -> Option<FrameRect> {
    if previous.len() != current.len() || width == 0 || height == 0 {
        return None;
    }
    let mut min_x = width;
    let mut min_y = height;
    let mut max_x = 0;
    let mut max_y = 0;
    let mut changed = false;

    for y in 0..height {
        let start = y * width;
        let row = &current[start..start + width];
        let old = &previous[start..start + width];
        if row == old {
            continue;
        }
        changed = true;
        min_y = min_y.min(y);
        max_y = max_y.max(y);
        // 整行 memcmp 相等就跳过，只有不同的行才逐列找边界
        let first = row.iter().zip(old).position(|(a, b)| a != b)?;
        let last = row.iter().zip(old).rposition(|(a, b)| a != b)?;
        min_x = min_x.min(first);
        max_x = max_x.max(last);
    }

    if !changed {
        return None;
    }
    Some(FrameRect {
        x: min_x as u16,
        y: min_y as u16,
        width: (max_x - min_x + 1) as u16,
        height: (max_y - min_y + 1) as u16,
    })
}

/// 裁矩形 → 转 RGB → JPEG 编码 → 打包成帧。编码在线程池里做，不阻塞事件循环。
async fn encode_frame(
    pixels: &[u32],
    width: usize,
    height: usize,
    rect: FrameRect,
) -> Option<Vec<u8>> {
    let x = usize::from(rect.x);
    let y = usize::from(rect.y);
    let w = usize::from(rect.width).min(width.saturating_sub(x));
    let h = usize::from(rect.height).min(height.saturating_sub(y));
    if w == 0 || h == 0 {
        return None;
    }

    let mut rgb = Vec::with_capacity(w * h * 3);
    for row in y..y + h {
        let start = row * width + x;
        for &pixel in &pixels[start..start + w] {
            rgb.push((pixel >> 16) as u8);
            rgb.push((pixel >> 8) as u8);
            rgb.push(pixel as u8);
        }
    }

    let jpeg = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY);
        encoder
            .encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
            .ok()
            .map(|()| out)
    })
    .await
    .ok()??;

    let mut packet = Vec::with_capacity(12 + jpeg.len());
    packet.extend_from_slice(&rect.x.to_le_bytes());
    packet.extend_from_slice(&rect.y.to_le_bytes());
    packet.extend_from_slice(&(w as u16).to_le_bytes());
    packet.extend_from_slice(&(h as u16).to_le_bytes());
    packet.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    packet.extend_from_slice(&jpeg);
    Some(packet)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_frames_have_no_dirty_rect() {
        let frame = vec![0u32; 16 * 16];
        assert_eq!(dirty_rect(&frame, &frame, 16, 16), None);
    }

    #[test]
    fn dirty_rect_is_bounding_box_of_changes() {
        let old = vec![0u32; 16 * 16];
        let mut new = old.clone();
        new[5 * 16 + 3] = 0xff0000;
        new[9 * 16 + 7] = 0x00ff00;
        let rect = dirty_rect(&old, &new, 16, 16).expect("change should be detected");
        assert_eq!(rect, FrameRect { x: 3, y: 5, width: 5, height: 5 });
    }

    #[test]
    fn mismatched_sizes_yield_no_dirty_rect() {
        let old = vec![0u32; 4];
        let new = vec![0u32; 8];
        assert_eq!(dirty_rect(&old, &new, 2, 2), None);
    }

    /// 帧包的 12 字节头必须和 RDP/VNC 的格式完全一致，前端才不用分叉解析。
    #[tokio::test]
    async fn frame_packet_carries_header_and_jpeg() {
        let width = 8usize;
        let height = 4usize;
        let pixels = vec![0x0011_2233u32; width * height];
        let rect = FrameRect { x: 2, y: 1, width: 4, height: 2 };

        let packet = encode_frame(&pixels, width, height, rect)
            .await
            .expect("应该编码出一帧");

        let u16_at = |offset: usize| u16::from_le_bytes([packet[offset], packet[offset + 1]]);
        assert_eq!(u16_at(0), 2, "x");
        assert_eq!(u16_at(2), 1, "y");
        assert_eq!(u16_at(4), 4, "width");
        assert_eq!(u16_at(6), 2, "height");
        let jpeg_len = u32::from_le_bytes([packet[8], packet[9], packet[10], packet[11]]) as usize;
        assert_eq!(packet.len(), 12 + jpeg_len, "长度字段与实际负载必须自洽");
        assert_eq!(&packet[12..14], &[0xff, 0xd8], "JPEG 必须以 SOI 开头");
    }
}
