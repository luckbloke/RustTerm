//! 键盘映射与输入注入（M5 的核心部分）。
//!
//! 输入有两条独立的路径，必须都成立才算"能操作"：
//!
//! 1. **客户端握手的 keymap**：X 客户端（尤其是 toolkit）启动时会要
//!    `GetKeyboardMapping`，把 keysym 反查成 keycode；`XLookupString` 也靠它把
//!    KeyPress 的 keycode + state 还原成字符。表里没有的 keysym，应用就"打不出字"。
//! 2. **事件投递**：真实 X server 由设备产生事件，我们是把前端画布上的键鼠翻译成
//!    事件帧，按协议的传播规则（子窗口 → 祖先，受 `do_not_propagate` 截断）
//!    投给选择了对应事件掩码的客户端。
//!
//! 键位表用 **Xorg 标准 keycode**（不是 PC scancode）：前端发的是 keysym，
//! 由这里反查 keycode 与是否需要 Shift。这样扩展键（Home/End/方向键）
//! 不会和数字键盘撞车——scancode 近似做法在这里必然踩坑（Home 与 KP_7 同为 0x47）。

use x11rb_protocol::protocol::xproto::*;
use x11rb_protocol::x11_utils::Serialize;

use super::handshake::ROOT_WINDOW;
use super::state::ServerState;

/// 每个 keycode 的 keysym 个数：0 = 不按 Shift，1 = 按住 Shift。
/// 真实的 XKB 是 2~4 组乘 2~8 层，这里只做 US 布局的最小可用集。
pub const KEYSYMS_PER_KEYCODE: u8 = 2;

/// 焦点语义里的 `PointerRoot`：焦点跟随指针位置（X 协议的默认行为）。
pub const POINTER_ROOT: Window = 1;
/// 焦点语义里的 `None`：没有窗口有焦点，键盘事件丢弃。
pub const FOCUS_NONE: Window = 0;

// ---- 修饰键 keycode（Xorg 默认映射）----
const KC_SHIFT_L: u8 = 50;
const KC_SHIFT_R: u8 = 62;
const KC_CONTROL_L: u8 = 37;
const KC_CONTROL_R: u8 = 105;
const KC_ALT_L: u8 = 64;
const KC_ALT_R: u8 = 108;
const KC_CAPS_LOCK: u8 = 66;
const KC_NUM_LOCK: u8 = 77;
const KC_SUPER_L: u8 = 133;
const KC_SUPER_R: u8 = 134;

// ---- KeyButMask 的位（x11rb 里是 newtype，这里直接用数值做位运算）----
pub const MASK_SHIFT: u16 = 1 << 0;
pub const MASK_LOCK: u16 = 1 << 1;
pub const MASK_CONTROL: u16 = 1 << 2;
pub const MASK_MOD1: u16 = 1 << 3;
pub const MASK_MOD4: u16 = 1 << 6;

/// 键位表：`(keycode, 未按 Shift 的 keysym, 按住 Shift 的 keysym)`。
///
/// 按 keycode 升序排列（`keysyms_for` 用二分查找）。未列出的 keycode 一律
/// 回 `NoSymbol`，客户端拿到全 0 只会认为这个键"没有符号"，不会报错。
const KEYMAP: &[(u8, u32, u32)] = &[
    // 主键区第一排
    (9, 0xff1b, 0xff1b),  // Escape
    (10, 0x31, 0x21),     // 1 !
    (11, 0x32, 0x40),     // 2 @
    (12, 0x33, 0x23),     // 3 #
    (13, 0x34, 0x24),     // 4 $
    (14, 0x35, 0x25),     // 5 %
    (15, 0x36, 0x5e),     // 6 ^
    (16, 0x37, 0x26),     // 7 &
    (17, 0x38, 0x2a),     // 8 *
    (18, 0x39, 0x28),     // 9 (
    (19, 0x30, 0x29),     // 0 )
    (20, 0x2d, 0x5f),     // - _
    (21, 0x3d, 0x2b),     // = +
    (22, 0xff08, 0xff08), // BackSpace
    (23, 0xff09, 0xff09), // Tab
    // QWERTY 行
    (24, 0x71, 0x51), // q
    (25, 0x77, 0x57), // w
    (26, 0x65, 0x45), // e
    (27, 0x72, 0x52), // r
    (28, 0x74, 0x54), // t
    (29, 0x79, 0x59), // y
    (30, 0x75, 0x55), // u
    (31, 0x69, 0x49), // i
    (32, 0x6f, 0x4f), // o
    (33, 0x70, 0x50), // p
    (34, 0x5b, 0x7b), // [ {
    (35, 0x5d, 0x7d), // ] }
    (36, 0xff0d, 0xff0d), // Return
    (37, 0xffe3, 0xffe3), // Control_L
    // ASDF 行
    (38, 0x61, 0x41),     // a
    (39, 0x73, 0x53),     // s
    (40, 0x64, 0x44),     // d
    (41, 0x66, 0x46),     // f
    (42, 0x67, 0x47),     // g
    (43, 0x68, 0x48),     // h
    (44, 0x6a, 0x4a),     // j
    (45, 0x6b, 0x4b),     // k
    (46, 0x6c, 0x4c),     // l
    (47, 0x3b, 0x3a),     // ; :
    (48, 0x27, 0x22),     // ' "
    (49, 0x60, 0x7e),     // ` ~
    (50, 0xffe1, 0xffe1), // Shift_L
    (51, 0x5c, 0x7c),     // \ |
    // ZXCV 行
    (52, 0x7a, 0x5a),     // z
    (53, 0x78, 0x58),     // x
    (54, 0x63, 0x43),     // c
    (55, 0x76, 0x56),     // v
    (56, 0x62, 0x42),     // b
    (57, 0x6e, 0x4e),     // n
    (58, 0x6d, 0x4d),     // m
    (59, 0x2c, 0x3c),     // , <
    (60, 0x2e, 0x3e),     // . >
    (61, 0x2f, 0x3f),     // / ?
    (62, 0xffe2, 0xffe2), // Shift_R
    (63, 0xffaa, 0xffaa), // KP_Multiply
    (64, 0xffe9, 0xffe9), // Alt_L
    (65, 0x20, 0x20),     // space
    (66, 0xffe5, 0xffe5), // Caps_Lock
    // F1..F10
    (67, 0xffbe, 0xffbe),
    (68, 0xffbf, 0xffbf),
    (69, 0xffc0, 0xffc0),
    (70, 0xffc1, 0xffc1),
    (71, 0xffc2, 0xffc2),
    (72, 0xffc3, 0xffc3),
    (73, 0xffc4, 0xffc4),
    (74, 0xffc5, 0xffc5),
    (75, 0xffc6, 0xffc6),
    (76, 0xffc7, 0xffc7),
    (77, 0xff7f, 0xff7f), // Num_Lock
    (78, 0xff14, 0xff14), // Scroll_Lock
    // 数字键盘（NumLock 打开时的符号；NumLock 关闭的导航符号不做二次映射）
    (79, 0xffb7, 0xff95), // KP_7 / KP_Home
    (80, 0xffb8, 0xff97), // KP_8 / KP_Up
    (81, 0xffb9, 0xff9a), // KP_9 / KP_Prior
    (82, 0xffad, 0xffad), // KP_Subtract
    (83, 0xffb4, 0xff96), // KP_4 / KP_Left
    (84, 0xffb5, 0xffb5), // KP_5
    (85, 0xffb6, 0xffb6), // KP_6
    (86, 0xffab, 0xffab), // KP_Add
    (87, 0xffb1, 0xff9c), // KP_1 / KP_End
    (88, 0xffb2, 0xff99), // KP_2 / KP_Down
    (89, 0xffb3, 0xff9b), // KP_3 / KP_Next
    (90, 0xffb0, 0xff9e), // KP_0 / KP_Insert
    (91, 0xffae, 0xff9f), // KP_Decimal / KP_Delete
    (92, 0xffe8, 0xffe8), // Meta_L
    (93, 0xffeb, 0xffeb), // Super_L（左侧 Win 键）
    (95, 0xffc8, 0xffc8), // F11
    (96, 0xffc9, 0xffc9), // F12
    // 编辑与导航键
    (104, 0xfffa, 0xfffa), // 未定义键（留空避免越界）
    (105, 0xffe4, 0xffe4), // Control_R
    (106, 0xffe7, 0xffe7), // Meta_R
    (107, 0xffec, 0xffec), // Super_R
    (108, 0xffea, 0xffea), // Alt_R
    (110, 0xff50, 0xff50), // Home
    (111, 0xff52, 0xff52), // Up
    (112, 0xff55, 0xff55), // Prior (Page Up)
    (113, 0xff51, 0xff51), // Left
    (114, 0xff53, 0xff53), // Right
    (115, 0xff57, 0xff57), // End
    (116, 0xff54, 0xff54), // Down
    (117, 0xff56, 0xff56), // Next (Page Down)
    (118, 0xff63, 0xff63), // Insert
    (119, 0xffff, 0xffff), // Delete
    (127, 0xff13, 0xff13), // Pause
];

/// 某个 keycode 的两个 keysym。
pub fn keysyms_for(keycode: u8) -> [u32; 2] {
    match KEYMAP.binary_search_by_key(&keycode, |entry| entry.0) {
        Ok(index) => [KEYMAP[index].1, KEYMAP[index].2],
        Err(_) => [0, 0],
    }
}

/// 从 `first_keycode` 开始取 `count` 个 keycode 的 keysym 平铺表，
/// 供 `GetKeyboardMapping` 回复使用。
pub fn keysym_table(first_keycode: u8, count: u8) -> Vec<u32> {
    let mut table = Vec::with_capacity(usize::from(count) * usize::from(KEYSYMS_PER_KEYCODE));
    for offset in 0..count {
        let keycode = first_keycode.saturating_add(offset);
        table.extend_from_slice(&keysyms_for(keycode));
    }
    table
}

/// `GetModifierMapping` 的回复内容：8 个修饰键行 × 每行 8 个 keycode。
///
/// Xlib/Xt 用它把 `KeyButMask` 的 ShiftMask/ControlMask/Mod1Mask… 对应到具体
/// keycode；回全 0 会让 toolkit 认不出修饰键（快捷键、Shift+方向键选择之类失效）。
/// 行序按协议固定：Shift、Lock、Control、Mod1…Mod5。
pub fn modifier_mapping() -> Vec<Keycode> {
    let mut map = vec![0u8; 8 * 8];
    // 每行一个 keycode：不足 8 个的行其余位置保持 0（表示"没有绑定"）
    map[0] = KC_SHIFT_L;
    map[8] = KC_CAPS_LOCK;
    map[16] = KC_CONTROL_L;
    map[24] = KC_ALT_L; // Mod1
    map[48] = KC_SUPER_L; // Mod4
    map
}

/// keysym → `(keycode, 是否需要 Shift)`。
///
/// 前端发的是 keysym（浏览器已经按系统布局算好了字符），这里反查 keycode；
/// 命中的是第二个 keysym 就要求 Shift 位置位，应用才会按 `XLookupString`
/// 拿到正确的字符。
pub fn keycode_for_keysym(keysym: u32) -> Option<(u8, bool)> {
    if keysym == 0 {
        return None;
    }
    for entry in KEYMAP {
        if entry.1 == keysym {
            return Some((entry.0, false));
        }
        if entry.2 == keysym {
            return Some((entry.0, true));
        }
    }
    None
}

/// keycode 对应的修饰位（没有修饰作用返回 0）。
fn modifier_mask(keycode: u8) -> u16 {
    match keycode {
        KC_SHIFT_L | KC_SHIFT_R => MASK_SHIFT,
        KC_CAPS_LOCK => MASK_LOCK,
        KC_CONTROL_L | KC_CONTROL_R => MASK_CONTROL,
        KC_ALT_L | KC_ALT_R => MASK_MOD1,
        KC_SUPER_L | KC_SUPER_R => MASK_MOD4,
        _ => 0,
    }
}

/// 指针与焦点的当前状态。
///
/// 注意 X11 里焦点和指针是**两件独立的事**：键盘事件去焦点窗口，
/// 指针事件去指针下的窗口。没有窗口管理器时默认焦点是 `PointerRoot`，
/// 我们把"跟随指针"实现成按当时指针位置解析，等价于 X 的 PointerRoot 语义。
pub struct InputState {
    pub pointer_x: i16,
    pub pointer_y: i16,
    pub button_mask: u16,
    /// 指针当前所在的最深窗口（用于 Enter/Leave 转换判断）。
    pub pointer_window: Option<Window>,
    /// 焦点窗口：`POINTER_ROOT` / `FOCUS_NONE` / 具体窗口 ID。
    pub focus: Window,
    pub revert_to: u8,
    pub modifiers: u16,
    pub keys_down: [bool; 256],
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            pointer_x: 0,
            pointer_y: 0,
            button_mask: 0,
            pointer_window: None,
            focus: POINTER_ROOT,
            revert_to: u8::from(InputFocus::POINTER_ROOT),
            modifiers: 0,
            keys_down: [false; 256],
        }
    }
}

impl InputState {
    /// 事件帧里 `state` 字段的值：修饰键 + 按住的鼠标键。
    fn event_state(&self) -> u16 {
        self.modifiers | self.button_mask
    }
}

impl ServerState {
    // ---- 坐标 ----

    /// 窗口内容区左上角在屏幕上的绝对坐标（累加祖先的位置与边框）。
    pub fn window_origin(&self, id: Window) -> (i32, i32) {
        let (mut x, mut y) = (0, 0);
        let mut current = id;
        while current != ROOT_WINDOW {
            let Some(window) = self.windows.get(&current) else {
                break;
            };
            x += i32::from(window.x) + i32::from(window.border_width);
            y += i32::from(window.y) + i32::from(window.border_width);
            current = window.parent;
        }
        (x, y)
    }

    /// 屏幕坐标处最深的**可见**窗口（自根窗口按叠放顺序从上往下找）。
    pub fn window_at(&self, x: i16, y: i16) -> Window {
        let mut current = ROOT_WINDOW;
        'descend: loop {
            let Some(window) = self.windows.get(&current) else {
                break;
            };
            // children 的顺序就是叠放顺序，最后一个在最上层，所以要反向遍历
            for child_id in window.children.iter().rev() {
                let Some(child) = self.windows.get(child_id) else {
                    continue;
                };
                if self.map_state(*child_id) != MapState::VIEWABLE {
                    continue;
                }
                let (content_x, content_y) = self.window_origin(*child_id);
                let border = i32::from(child.border_width);
                let left = content_x - border;
                let top = content_y - border;
                let right = content_x + i32::from(child.width) + border;
                let bottom = content_y + i32::from(child.height) + border;
                if i32::from(x) >= left
                    && i32::from(x) < right
                    && i32::from(y) >= top
                    && i32::from(y) < bottom
                {
                    current = *child_id;
                    continue 'descend;
                }
            }
            break;
        }
        current
    }

    /// `parent` 的直接子窗口里，包含屏幕坐标 `(x, y)` 的那个（没有则 0）。
    fn child_at(&self, parent: Window, x: i16, y: i16) -> Window {
        let Some(window) = self.windows.get(&parent) else {
            return 0;
        };
        for child_id in window.children.iter().rev() {
            let Some(child) = self.windows.get(child_id) else {
                continue;
            };
            if self.map_state(*child_id) != MapState::VIEWABLE {
                continue;
            }
            let (content_x, content_y) = self.window_origin(*child_id);
            let border = i32::from(child.border_width);
            if i32::from(x) >= content_x - border
                && i32::from(x) < content_x + i32::from(child.width) + border
                && i32::from(y) >= content_y - border
                && i32::from(y) < content_y + i32::from(child.height) + border
            {
                return *child_id;
            }
        }
        0
    }

    // ---- 事件投递 ----

    /// 把指针事件投给 `start` 及其祖先，直到某个窗口的 `do_not_propagate` 命中。
    ///
    /// `build` 的入参是 `(接收窗口, 该窗口的 child 字段, event_x, event_y)`：
    /// 同一个物理事件对每个接收窗口的坐标都不一样，不能算一次复用。
    fn propagate_pointer(
        &self,
        start: Window,
        x: i16,
        y: i16,
        mask: u32,
        build: impl Fn(Window, Window, i16, i16) -> Vec<u8>,
    ) {
        let mut current = start;
        loop {
            let Some(window) = self.windows.get(&current) else {
                break;
            };
            let stop = window.do_not_propagate & mask != 0;
            self.deliver(current, mask, |event| {
                let child = self.child_at(event, x, y);
                let (origin_x, origin_y) = self.window_origin(event);
                build(
                    event,
                    child,
                    (i32::from(x) - origin_x) as i16,
                    (i32::from(y) - origin_y) as i16,
                )
            });
            if stop || current == ROOT_WINDOW {
                break;
            }
            current = window.parent;
        }
    }

    // ---- 指针 ----

    /// 指针移动。返回是否有窗口需要重绘（本实现恒 false，帧由合成序号驱动）。
    pub fn pointer_motion(&mut self, x: i16, y: i16) {
        let (width, height) = match self.windows.get(&ROOT_WINDOW) {
            Some(root) => (root.width as i16, root.height as i16),
            None => return,
        };
        let x = x.clamp(0, width.saturating_sub(1));
        let y = y.clamp(0, height.saturating_sub(1));

        let target = self.window_at(x, y);
        let previous = self.input.pointer_window;
        self.input.pointer_x = x;
        self.input.pointer_y = y;
        self.input.pointer_window = Some(target);

        // Enter/Leave：只在"最深窗口"发生变化时发，够 toolkit 更新光标与 hover 状态。
        if previous != Some(target) {
            let state = self.input.event_state();
            if let Some(old) = previous {
                self.deliver(old, u32::from(EventMask::LEAVE_WINDOW), |event| {
                    let (origin_x, origin_y) = self.window_origin(event);
                    LeaveNotifyEvent {
                        response_type: LEAVE_NOTIFY_EVENT,
                        detail: NotifyDetail::ANCESTOR,
                        sequence: 0,
                        time: 0,
                        root: ROOT_WINDOW,
                        event,
                        child: 0,
                        root_x: x,
                        root_y: y,
                        event_x: (i32::from(x) - origin_x) as i16,
                        event_y: (i32::from(y) - origin_y) as i16,
                        state: KeyButMask::from(state),
                        mode: NotifyMode::NORMAL,
                        same_screen_focus: 0,
                    }
                    .serialize()
                    .to_vec()
                });
            }
            if target != ROOT_WINDOW {
                self.deliver(target, u32::from(EventMask::ENTER_WINDOW), |event| {
                    let (origin_x, origin_y) = self.window_origin(event);
                    EnterNotifyEvent {
                        response_type: ENTER_NOTIFY_EVENT,
                        detail: NotifyDetail::ANCESTOR,
                        sequence: 0,
                        time: 0,
                        root: ROOT_WINDOW,
                        event,
                        child: 0,
                        root_x: x,
                        root_y: y,
                        event_x: (i32::from(x) - origin_x) as i16,
                        event_y: (i32::from(y) - origin_y) as i16,
                        state: KeyButMask::from(state),
                        mode: NotifyMode::NORMAL,
                        same_screen_focus: 0,
                    }
                    .serialize()
                    .to_vec()
                });
            }
        }

        let state = self.input.event_state();
        self.propagate_pointer(
            target,
            x,
            y,
            u32::from(EventMask::POINTER_MOTION),
            |event, child, event_x, event_y| {
                MotionNotifyEvent {
                    response_type: MOTION_NOTIFY_EVENT,
                    detail: Motion::NORMAL,
                    sequence: 0,
                    time: 0,
                    root: ROOT_WINDOW,
                    event,
                    child,
                    root_x: x,
                    root_y: y,
                    event_x,
                    event_y,
                    state: KeyButMask::from(state),
                    same_screen: true,
                }
                .serialize()
                .to_vec()
            },
        );
    }

    /// 鼠标键按下/抬起。按下时顺带把焦点给指针下的窗口：
    /// 我们没有窗口管理器，不这么做的话应用永远收不到键盘。
    pub fn pointer_button(&mut self, button: u8, pressed: bool) {
        let (x, y) = (self.input.pointer_x, self.input.pointer_y);
        let target = self.window_at(x, y);
        if target != ROOT_WINDOW {
            self.input.pointer_window = Some(target);
        }

        if pressed && button <= 5 {
            let bit = 1u16 << (7 + button);
            if self.input.focus != target {
                self.set_input_focus(target, u8::from(InputFocus::POINTER_ROOT));
            }
            // X 协议里 ButtonPress 的 state 不含本次按下的键
            let state = self.input.event_state();
            self.propagate_pointer(
                target,
                x,
                y,
                u32::from(EventMask::BUTTON_PRESS),
                |event, child, event_x, event_y| {
                    ButtonPressEvent {
                        response_type: BUTTON_PRESS_EVENT,
                        detail: button,
                        sequence: 0,
                        time: 0,
                        root: ROOT_WINDOW,
                        event,
                        child,
                        root_x: x,
                        root_y: y,
                        event_x,
                        event_y,
                        state: KeyButMask::from(state),
                        same_screen: true,
                    }
                    .serialize()
                    .to_vec()
                },
            );
            self.input.button_mask |= bit;
        } else {
            self.input.button_mask &= !(1u16 << (7 + button.min(5)));
            let state = self.input.event_state();
            self.propagate_pointer(
                target,
                x,
                y,
                u32::from(EventMask::BUTTON_RELEASE),
                |event, child, event_x, event_y| {
                    ButtonReleaseEvent {
                        response_type: BUTTON_RELEASE_EVENT,
                        detail: button,
                        sequence: 0,
                        time: 0,
                        root: ROOT_WINDOW,
                        event,
                        child,
                        root_x: x,
                        root_y: y,
                        event_x,
                        event_y,
                        state: KeyButMask::from(state),
                        same_screen: true,
                    }
                    .serialize()
                    .to_vec()
                },
            );
        }
    }

    /// 滚轮：X 核心协议用 4/5 号键表示上下滚动（横向用 6/7）。
    pub fn pointer_scroll(&mut self, up: bool) {
        let button = if up { 4 } else { 5 };
        self.pointer_button(button, true);
        self.pointer_button(button, false);
    }

    // ---- 键盘 ----

    /// 键盘事件。`keycode` 由 `keycode_for_keysym` 反查得到；
    /// `forced_shift` 表示这个 keysym 只有按住 Shift 才打得出来。
    pub fn key_event(&mut self, keycode: u8, pressed: bool, forced_shift: bool) {
        if keycode == 0 {
            return;
        }
        let modifier = modifier_mask(keycode);

        // X 的 state 字段是"事件发生后的修饰状态"，但 KeyPress 自己的修饰位
        // 要在按下之后才算——顺序反了 Shift+A 会被应用当成 'a'。
        let before = self.input.event_state();
        let state = match (pressed, forced_shift) {
            (true, true) => before | MASK_SHIFT,
            _ => before,
        };

        let target = self.focus_target();
        if target != ROOT_WINDOW && target != FOCUS_NONE {
            let (x, y) = (self.input.pointer_x, self.input.pointer_y);
            let event_type = if pressed {
                KEY_PRESS_EVENT
            } else {
                KEY_RELEASE_EVENT
            };
            let mask = if pressed {
                u32::from(EventMask::KEY_PRESS)
            } else {
                u32::from(EventMask::KEY_RELEASE)
            };
            self.propagate_pointer(
                target,
                x,
                y,
                mask,
                |event, child, event_x, event_y| {
                    KeyPressEvent {
                        response_type: event_type,
                        detail: keycode,
                        sequence: 0,
                        time: 0,
                        root: ROOT_WINDOW,
                        event,
                        child,
                        root_x: x,
                        root_y: y,
                        event_x,
                        event_y,
                        state: KeyButMask::from(state),
                        same_screen: true,
                    }
                    .serialize()
                    .to_vec()
                },
            );
        }

        // 修饰状态在事件之后更新：上面算的 state 已是"按下后"的值
        if pressed {
            self.input.modifiers |= modifier;
            self.input.keys_down[usize::from(keycode)] = true;
        } else {
            self.input.modifiers &= !modifier;
            self.input.keys_down[usize::from(keycode)] = false;
        }
    }

    /// 焦点落在哪个窗口上：`PointerRoot` 解析成指针下的窗口。
    fn focus_target(&self) -> Window {
        match self.input.focus {
            POINTER_ROOT => self
                .input
                .pointer_window
                .unwrap_or_else(|| self.window_at(self.input.pointer_x, self.input.pointer_y)),
            FOCUS_NONE => FOCUS_NONE,
            window => window,
        }
    }

    /// 设置输入焦点，并按协议补发 FocusOut / FocusIn。
    pub fn set_input_focus(&mut self, focus: Window, revert_to: u8) {
        let old = self.focus_target();
        if focus != POINTER_ROOT && focus != FOCUS_NONE && !self.windows.contains_key(&focus) {
            return;
        }
        self.input.focus = focus;
        self.input.revert_to = revert_to;
        let new = self.focus_target();
        if old == new {
            return;
        }
        if old != FOCUS_NONE && old != ROOT_WINDOW {
            self.deliver(old, u32::from(EventMask::FOCUS_CHANGE), |event| {
                FocusOutEvent {
                    response_type: FOCUS_OUT_EVENT,
                    detail: NotifyDetail::ANCESTOR,
                    sequence: 0,
                    event,
                    mode: NotifyMode::NORMAL,
                }
                .serialize()
                .to_vec()
            });
        }
        if new != FOCUS_NONE && new != ROOT_WINDOW {
            self.deliver(new, u32::from(EventMask::FOCUS_CHANGE), |event| {
                FocusInEvent {
                    response_type: FOCUS_IN_EVENT,
                    detail: NotifyDetail::ANCESTOR,
                    sequence: 0,
                    event,
                    mode: NotifyMode::NORMAL,
                }
                .serialize()
                .to_vec()
            });
        }
    }

    /// `QueryPointer` 需要的当前指针信息：`(root_x, root_y, child, mask)`。
    pub fn pointer_snapshot(&self) -> (i16, i16, Window, u16) {
        (
            self.input.pointer_x,
            self.input.pointer_y,
            self.input.pointer_window.unwrap_or(0),
            self.input.event_state(),
        )
    }
}
