//! 服务端共享状态：资源表、atom 表、窗口树和屏幕像素。
//!
//! 所有客户端连接共享同一份 `ServerState`（X11 的资源本来就是跨连接可见的：
//! 一个客户端创建的窗口，另一个客户端可以查询、绘制、监听事件）。并发访问用
//! `Mutex` 串行化——每个请求的处理都很短，且不持有锁做 I/O（回复/事件只是往
//! 各连接的发送队列里塞字节）。
//!
//! 像素模型（M1）：
//! - 每个窗口 / pixmap 各自持有一块 `u32` 像素缓冲，格式 `0x00RRGGBB`；
//! - 窗口内容用**窗口自身坐标**，绘制不关心它在屏幕上的位置；
//! - `compose()` 从根窗口开始按叠放顺序把子窗口画进根缓冲（含边框裁剪），
//!   供 `GetImage(root)` 和后续的 Viewer 使用。
//!
//! 这是"先正确、后高效"的版本：每次绘制都整屏重合成。M8 再做脏矩形/帧差分。

use std::collections::HashMap;

use tokio::sync::mpsc::UnboundedSender;
use x11rb_protocol::protocol::xproto::*;
use x11rb_protocol::x11_utils::Serialize;

use super::draw::{Bitmap, Canvas, Clip};
use super::error::XError;
use super::input::InputState;
use super::handshake::{resource_id_base, RESOURCE_ID_MASK, ROOT_COLORMAP, ROOT_VISUAL, ROOT_WINDOW, SCREEN_DEPTH};
use super::server::ServerConfig;

/// X11 预定义 atom。协议规定这些名字必须占用固定 ID（1..=68），
/// 客户端会直接拿数字当 atom 用（比如 `WM_NAME = 39`），不能按需分配。
const PREDEFINED_ATOMS: &[&str] = &[
    "PRIMARY",
    "SECONDARY",
    "ARC",
    "ATOM",
    "BITMAP",
    "CARDINAL",
    "COLORMAP",
    "CURSOR",
    "CUT_BUFFER0",
    "CUT_BUFFER1",
    "CUT_BUFFER2",
    "CUT_BUFFER3",
    "CUT_BUFFER4",
    "CUT_BUFFER5",
    "CUT_BUFFER6",
    "CUT_BUFFER7",
    "DRAWABLE",
    "FONT",
    "INTEGER",
    "PIXMAP",
    "POINT",
    "RECTANGLE",
    "RESOURCE_MANAGER",
    "RGB_COLOR_MAP",
    "RGB_BEST_MAP",
    "RGB_BLUE_MAP",
    "RGB_DEFAULT_MAP",
    "RGB_GRAY_MAP",
    "RGB_GREEN_MAP",
    "RGB_RED_MAP",
    "STRING",
    "VISUALID",
    "WINDOW",
    "WM_COMMAND",
    "WM_HINTS",
    "WM_CLIENT_MACHINE",
    "WM_ICON_NAME",
    "WM_ICON_SIZE",
    "WM_NAME",
    "WM_NORMAL_HINTS",
    "WM_SIZE_HINTS",
    "WM_ZOOM_HINTS",
    "MIN_SPACE",
    "NORM_SPACE",
    "MAX_SPACE",
    "END_SPACE",
    "SUPERSCRIPT_X",
    "SUPERSCRIPT_Y",
    "SUBSCRIPT_X",
    "SUBSCRIPT_Y",
    "UNDERLINE_POSITION",
    "UNDERLINE_THICKNESS",
    "STRIKEOUT_ASCENT",
    "STRIKEOUT_DESCENT",
    "ITALIC_ANGLE",
    "X_HEIGHT",
    "QUAD_WIDTH",
    "WEIGHT",
    "POINT_SIZE",
    "RESOLUTION",
    "COPYRIGHT",
    "NOTICE",
    "FONT_NAME",
    "FAMILY_NAME",
    "FULL_NAME",
    "CAP_HEIGHT",
    "WM_CLASS",
    "WM_TRANSIENT_FOR",
];

/// XA_LAST_PREDEFINED：新 atom 从它后面开始分配。
pub const LAST_PREDEFINED_ATOM: u32 = PREDEFINED_ATOMS.len() as u32;

/// 把事件帧补齐到协议规定的 32 字节。
///
/// `event.serialize()`（x11rb 的 `Serialize`）只写有意义的字段：比如 `MapNotify`
/// 返回 16 字节、`Expose` 返回 20 字节，**不含**尾部填充，而线上每一帧事件都必须
/// 正好 32 字节。紧凑序列化是线格式的前缀，补零即可。
fn pad_event(mut frame: Vec<u8>) -> Vec<u8> {
    debug_assert!(frame.len() <= 32, "事件帧不该超过 32 字节");
    frame.resize(32, 0);
    frame
}

/// 一个已连接的客户端。
pub struct ClientHandle {
    pub sender: UnboundedSender<Vec<u8>>,
    /// 本客户端可用的资源 ID 基址（高位固定）。
    pub resource_id_base: u32,
}

/// 窗口上的一个属性。
pub struct Property {
    pub type_: Atom,
    pub format: u8,
    /// 按 format 展开后的原始字节（大端元素顺序？不：X11 属性里的 16/32 位
    /// 元素按客户端字节序存放，我们只做透传，不做数值解释）。
    pub data: Vec<u8>,
}

/// 窗口（含根窗口）。
pub struct WindowData {
    pub id: Window,
    pub parent: Window,
    pub depth: u8,
    pub class: WindowClass,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub border_width: u16,
    pub mapped: bool,
    pub override_redirect: bool,
    pub background_pixel: u32,
    pub border_pixel: u32,
    pub colormap: Colormap,
    pub visual: Visualid,
    pub bit_gravity: Gravity,
    pub win_gravity: Gravity,
    pub do_not_propagate: u32,
    /// 每个客户端单独选择的 event mask（X11 语义：mask 是每客户端独立的）。
    pub event_masks: HashMap<u32, u32>,
    /// 子窗口，按叠放顺序从下到上。
    pub children: Vec<Window>,
    pub pixels: Vec<u32>,
    pub properties: HashMap<Atom, Property>,
    pub owner: u32,
}

impl WindowData {
    pub fn event_mask(&self, client: u32) -> u32 {
        self.event_masks.get(&client).copied().unwrap_or(0)
    }

    fn content_len(&self) -> usize {
        self.width as usize * self.height as usize
    }
}

/// 位图 / 离屏绘制目标。
pub struct PixmapData {
    pub id: Pixmap,
    pub depth: u8,
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u32>,
    pub owner: u32,
}

/// 图形上下文。M1 只实现影响核心绘制的那部分字段，其余字段照收不报错。
#[derive(Clone)]
pub struct GcData {
    pub id: Gcontext,
    pub depth: u8,
    pub foreground: u32,
    /// `None` 表示未设置：X11 语义下"不填背景"，文字绘制时字格里除字形外保持原样。
    pub background: Option<u32>,
    pub function: u32,
    pub plane_mask: u32,
    pub line_width: u32,
    pub line_style: u32,
    pub fill_style: u32,
    pub tile: Option<Pixmap>,
    pub stipple: Option<Pixmap>,
    pub font: Option<Font>,
    pub graphics_exposures: bool,
    pub clip_x_origin: i32,
    pub clip_y_origin: i32,
    pub clip_mask: Option<Pixmap>,
    /// SetClipRectangles 设置的矩形裁剪；M1 只保存不使用（TODO M2）。
    pub clip_rectangles: Vec<Rectangle>,
    pub dashes: Vec<u8>,
    pub dash_offset: u32,
    pub arc_mode: u32,
    pub owner: u32,
}

impl GcData {
    pub fn new(id: Gcontext, owner: u32, depth: u8) -> Self {
        Self {
            id,
            depth,
            foreground: 0x0000_0000,
            background: None,
            function: u32::from(GX::COPY),
            plane_mask: 0xffff_ffff,
            line_width: 0,
            line_style: u32::from(LineStyle::SOLID),
            fill_style: u32::from(FillStyle::SOLID),
            tile: None,
            stipple: None,
            font: None,
            graphics_exposures: true,
            clip_x_origin: 0,
            clip_y_origin: 0,
            clip_mask: None,
            clip_rectangles: Vec::new(),
            dashes: Vec::new(),
            dash_offset: 0,
            arc_mode: 0,
            owner,
        }
    }
}

pub struct ColormapData {
    pub id: Colormap,
    pub visual: Visualid,
    pub owner: u32,
}

/// 一个已打开的字体。
///
/// 所有名字都映射到同一份内置点阵字体（见 `font.rs`），这里只保留名字用于
/// `QueryFont` 的属性回显和排查日志。
pub struct FontData {
    pub id: Font,
    pub name: String,
    pub owner: u32,
}

/// 服务端全部状态。
pub struct ServerState {
    pub config: ServerConfig,
    pub clients: HashMap<u32, ClientHandle>,
    /// atom ID -> 名字；下标 0 固定为空（atom 0 = None）。
    pub atoms: Vec<Option<String>>,
    pub atom_ids: HashMap<String, Atom>,
    pub windows: HashMap<Window, WindowData>,
    pub pixmaps: HashMap<Pixmap, PixmapData>,
    pub gcs: HashMap<Gcontext, GcData>,
    pub colormaps: HashMap<Colormap, ColormapData>,
    pub fonts: HashMap<Font, FontData>,
    /// 光标 ID → 属主客户端。画面上不渲染光标，但**必须记住它存在**：
    /// `XDefineCursor` / `FreeCursor` / `RecolorCursor` 都要求光标有效，
    /// 回 BadCursor 会让 Xt/Xaw 程序在启动阶段就报错退出。
    pub cursors: HashMap<Cursor, u32>,
    /// 选择区（剪贴板/PRIMARY）的属主窗口。只有属主记录，内容交给后续里程碑。
    pub selections: HashMap<Atom, Window>,
    /// 指针/焦点/修饰键状态（由 Viewer 注入的输入驱动，见 `input.rs`）。
    pub input: InputState,
    /// 合成版本号：每次 `compose()` 自增。Viewer 用它判断"这一帧要不要发"，
    /// 避免每 30ms 都把整屏 JPEG 重新编码一遍。
    pub frame_seq: u64,
}

impl ServerState {
    pub fn new(config: ServerConfig) -> Self {
        let mut atoms = vec![None];
        let mut atom_ids = HashMap::new();
        for name in PREDEFINED_ATOMS {
            let id = atoms.len() as Atom;
            atoms.push(Some((*name).to_string()));
            atom_ids.insert((*name).to_string(), id);
        }

        let mut windows = HashMap::new();
        windows.insert(
            ROOT_WINDOW,
            WindowData {
                id: ROOT_WINDOW,
                parent: 0,
                depth: SCREEN_DEPTH,
                class: WindowClass::INPUT_OUTPUT,
                x: 0,
                y: 0,
                width: config.screen_width,
                height: config.screen_height,
                border_width: 0,
                mapped: true,
                override_redirect: true,
                background_pixel: 0x0000_0000,
                border_pixel: 0x0000_0000,
                colormap: ROOT_COLORMAP,
                visual: ROOT_VISUAL,
                bit_gravity: Gravity::NORTH_WEST,
                win_gravity: Gravity::NORTH_WEST,
                do_not_propagate: 0,
                event_masks: HashMap::new(),
                children: Vec::new(),
                pixels: vec![0; config.screen_width as usize * config.screen_height as usize],
                properties: HashMap::new(),
                owner: u32::MAX, // 服务端自己
            },
        );

        let mut colormaps = HashMap::new();
        colormaps.insert(
            ROOT_COLORMAP,
            ColormapData {
                id: ROOT_COLORMAP,
                visual: ROOT_VISUAL,
                owner: u32::MAX,
            },
        );

        let mut state = Self {
            config,
            clients: HashMap::new(),
            atoms,
            atom_ids,
            windows,
            pixmaps: HashMap::new(),
            gcs: HashMap::new(),
            colormaps,
            fonts: HashMap::new(),
            cursors: HashMap::new(),
            selections: HashMap::new(),
            input: InputState::default(),
            frame_seq: 0,
        };
        state.intern_server_atoms();
        state
    }

    /// 服务端自己需要用到的、但协议没有预定义的 atom（字体属性表用）。
    ///
    /// 开机就 intern 好，这样 `QueryFont` 里回显的属性名在所有客户端看到的是同一份
    /// atom ID——客户端会拿 `InternAtom` 的结果去比对，两边不一致就会当成未知属性。
    pub fn intern_server_atoms(&mut self) -> Vec<Atom> {
        const NAMES: &[&str] = &[
            "DEFAULT_CHAR",
            "PIXEL_SIZE",
            "POINT_SIZE",
            "RESOLUTION_X",
            "RESOLUTION_Y",
            "SPACING",
            "X_HEIGHT",
            "QUAD_WIDTH",
            "WEIGHT",
        ];
        NAMES
            .iter()
            .filter_map(|name| self.intern_atom(name.as_bytes(), false).ok())
            .collect()
    }

    // ---- 客户端 ----

    pub fn register_client(&mut self, index: u32, sender: UnboundedSender<Vec<u8>>) {
        self.clients.insert(
            index,
            ClientHandle {
                sender,
                resource_id_base: resource_id_base(index),
            },
        );
    }

    pub fn send(&self, client: u32, frame: &[u8]) {
        if let Some(handle) = self.clients.get(&client) {
            // 客户端断开后队列可能已关闭；发不出去就算了，清理在连接结束时统一做
            let _ = handle.sender.send(frame.to_vec());
        }
    }

    pub fn send_reply<T: Serialize>(&self, client: u32, reply: &T) {
        // `Serialize::Bytes` 可能是数组也可能是 Vec，统一用 serialize_into 落到同一个缓冲
        let mut bytes = Vec::with_capacity(32);
        reply.serialize_into(&mut bytes);
        // 回复的固定部分是 32 字节，变长部分必须是 4 字节的整数倍；x11rb 只写有意义的
        // 字段（GetGeometry 是 24 字节、GetProperty 的 value 不带尾部填充），这里补齐。
        let padded = bytes.len().max(32).div_ceil(4) * 4;
        bytes.resize(padded, 0);
        self.send(client, &bytes);
    }

    /// 连接断开：销毁该客户端拥有的全部资源（X11 默认 close-down mode = DestroyAll），
    /// 并向其他客户端补发 DestroyNotify。
    pub fn remove_client(&mut self, client: u32) {
        self.clients.remove(&client);

        let owned_windows: Vec<Window> = self
            .windows
            .values()
            .filter(|w| w.owner == client && w.id != ROOT_WINDOW)
            .map(|w| w.id)
            .collect();
        for id in owned_windows {
            // 父窗口可能已经被同一轮销毁；destroy_window 内部会忽略不存在的 id
            self.destroy_window(id, 0);
        }

        self.pixmaps.retain(|_, p| p.owner != client);
        self.gcs.retain(|_, g| g.owner != client);
        self.colormaps.retain(|_, c| c.owner != client);
        self.fonts.retain(|_, f| f.owner != client);
        self.cursors.retain(|_, owner| *owner != client);
        // 选择区的属主窗口没了，属主关系也就没了
        self.selections.retain(|_, owner| self.windows.contains_key(owner));

        for window in self.windows.values_mut() {
            window.event_masks.remove(&client);
        }

        self.compose();
    }

    // ---- 资源 ----

    fn client_owns_id(&self, client: u32, id: u32) -> bool {
        match self.clients.get(&client) {
            Some(handle) => id & !RESOURCE_ID_MASK == handle.resource_id_base,
            None => false,
        }
    }

    pub fn resource_exists(&self, id: u32) -> bool {
        self.windows.contains_key(&id)
            || self.pixmaps.contains_key(&id)
            || self.gcs.contains_key(&id)
            || self.colormaps.contains_key(&id)
            || self.fonts.contains_key(&id)
            || self.cursors.contains_key(&id)
    }

    /// 校验一个"即将创建"的资源 ID：必须落在本客户端区间内且没有被占用。
    pub fn check_new_id(&self, client: u32, id: u32) -> Result<(), XError> {
        if !self.client_owns_id(client, id) {
            return Err(XError::bad_id_choice(id));
        }
        if self.resource_exists(id) {
            return Err(XError::bad_id_choice(id));
        }
        Ok(())
    }

    pub fn window(&self, id: Window) -> Result<&WindowData, XError> {
        self.windows.get(&id).ok_or_else(|| XError::bad_window(id))
    }

    pub fn window_mut(&mut self, id: Window) -> Result<&mut WindowData, XError> {
        self.windows.get_mut(&id).ok_or_else(|| XError::bad_window(id))
    }

    pub fn gc(&self, id: Gcontext) -> Result<&GcData, XError> {
        self.gcs.get(&id).ok_or_else(|| XError::bad_gc(id))
    }

    /// 可绘制对象的几何信息：宽、高、深度。
    pub fn drawable_geometry(&self, id: Drawable) -> Result<(u16, u16, u8), XError> {
        if let Some(window) = self.windows.get(&id) {
            Ok((window.width, window.height, window.depth))
        } else if let Some(pixmap) = self.pixmaps.get(&id) {
            Ok((pixmap.width, pixmap.height, pixmap.depth))
        } else {
            Err(XError::bad_drawable(id))
        }
    }

    // ---- atoms ----

    pub fn intern_atom(&mut self, name: &[u8], only_if_exists: bool) -> Result<Atom, XError> {
        // atom 名字按 Latin-1 处理；用 lossy 足够（协议只要求原样回显）
        let name = String::from_utf8_lossy(name).into_owned();
        if let Some(&atom) = self.atom_ids.get(&name) {
            return Ok(atom);
        }
        if only_if_exists {
            return Ok(0);
        }
        let atom = self.atoms.len() as Atom;
        self.atoms.push(Some(name.clone()));
        self.atom_ids.insert(name, atom);
        Ok(atom)
    }

    pub fn atom_name(&self, atom: Atom) -> Result<&str, XError> {
        self.atoms
            .get(atom as usize)
            .and_then(|name| name.as_deref())
            .ok_or_else(|| XError::bad_atom(atom))
    }

    // ---- 事件 ----

    /// 把事件投递给在 `window` 上选择了 `mask` 的客户端。
    ///
    /// `build` 的参数是事件帧里的 `event` 字段：同一次结构变化，窗口自己收到的是
    /// `event = window`，父窗口收到的是 `event = parent`，所以帧要按接收者重建。
    pub fn deliver(&self, window: Window, mask: u32, build: impl Fn(Window) -> Vec<u8>) {
        let Some(target) = self.windows.get(&window) else {
            return;
        };
        for (&client, &selected) in &target.event_masks {
            if selected & mask == 0 {
                continue;
            }
            if let Some(handle) = self.clients.get(&client) {
                let _ = handle.sender.send(pad_event(build(window)));
            }
        }
    }

    /// 给某个窗口的属主客户端直接发一条事件（不看 event mask）。
    ///
    /// `SelectionNotify` 这类"点对点"事件按协议就是发给请求方窗口的属主，
    /// 与它选了哪些 mask 无关。
    pub fn send_to_owner(&self, window: Window, frame: Vec<u8>) {
        let Some(target) = self.windows.get(&window) else {
            return;
        };
        if let Some(handle) = self.clients.get(&target.owner) {
            let _ = handle.sender.send(pad_event(frame));
        }
    }

    /// 光标必须存在（`FreeCursor` / `RecolorCursor` 走这里）。
    pub fn cursor(&self, id: Cursor) -> Result<(), XError> {
        if self.cursors.contains_key(&id) {
            Ok(())
        } else {
            Err(XError::bad_cursor(id))
        }
    }

    /// 窗口当前是否可见（自己和所有祖先都 mapped）。
    pub fn map_state(&self, id: Window) -> MapState {
        let Some(window) = self.windows.get(&id) else {
            return MapState::UNMAPPED;
        };
        if !window.mapped {
            return MapState::UNMAPPED;
        }
        let mut current = window.parent;
        while current != 0 && current != ROOT_WINDOW {
            let Some(parent) = self.windows.get(&current) else {
                return MapState::UNMAPPED;
            };
            if !parent.mapped {
                return MapState::UNVIEWABLE;
            }
            current = parent.parent;
        }
        MapState::VIEWABLE
    }

    // ---- 窗口 ----

    pub fn create_window(
        &mut self,
        client: u32,
        sequence: u16,
        request: &CreateWindowRequest<'_>,
    ) -> Result<(), XError> {
        self.check_new_id(client, request.wid)?;

        let parent = self.window(request.parent)?.clone_geometry();
        if request.width == 0 || request.height == 0 {
            return Err(XError::bad_value(0));
        }

        let depth = if request.depth == 0 {
            parent.depth
        } else {
            request.depth
        };
        let class = if request.class == WindowClass::COPY_FROM_PARENT {
            WindowClass::INPUT_OUTPUT
        } else {
            request.class
        };
        if class == WindowClass::INPUT_ONLY {
            if depth != 0 {
                return Err(XError::bad_match());
            }
        } else if depth != parent.depth {
            return Err(XError::bad_match());
        }

        let visual = if request.visual == 0 {
            parent.visual
        } else {
            request.visual
        };
        if visual != ROOT_VISUAL {
            return Err(XError::bad_match());
        }

        let aux = &request.value_list;
        let background_pixel = match (aux.background_pixel, aux.background_pixmap) {
            (Some(pixel), _) => pixel,
            // ParentRelative(1) / CopyFromParent(0)：继承父窗口背景
            (None, Some(1)) | (None, None) => parent.background_pixel,
            // 其他 pixmap 背景 M1 不支持，退化成黑色
            (None, Some(_)) => 0,
        };
        let border_pixel = aux.border_pixel.unwrap_or(0);
        let override_redirect = aux.override_redirect.unwrap_or(0) != 0;
        let colormap = aux.colormap.unwrap_or(ROOT_COLORMAP);
        if colormap != ROOT_COLORMAP && !self.colormaps.contains_key(&colormap) {
            return Err(XError::bad_colormap(colormap));
        }

        let width = request.width;
        let height = request.height;
        let window = WindowData {
            id: request.wid,
            parent: request.parent,
            depth,
            class,
            x: request.x,
            y: request.y,
            width,
            height,
            border_width: request.border_width,
            mapped: false,
            override_redirect,
            background_pixel,
            border_pixel,
            colormap,
            visual,
            bit_gravity: aux.bit_gravity.unwrap_or(Gravity::NORTH_WEST),
            win_gravity: aux.win_gravity.unwrap_or(Gravity::NORTH_WEST),
            do_not_propagate: aux.do_not_propogate_mask.map(u32::from).unwrap_or(0),
            event_masks: HashMap::new(),
            children: Vec::new(),
            pixels: vec![background_pixel; width as usize * height as usize],
            properties: HashMap::new(),
            owner: client,
        };
        let mut event_masks = HashMap::new();
        if let Some(mask) = aux.event_mask {
            event_masks.insert(client, u32::from(mask));
        }

        self.windows.insert(request.wid, window);
        if let Some(parent) = self.windows.get_mut(&request.parent) {
            parent.children.push(request.wid);
        }
        if let Some(window) = self.windows.get_mut(&request.wid) {
            window.event_masks = event_masks;
        }

        // CreateNotify 只发给在父窗口上选了 SubstructureNotify 的客户端。
        // 它没有序列号参数：由分发层在事件帧里回填当前序列号。
        self.deliver(request.parent, u32::from(EventMask::SUBSTRUCTURE_NOTIFY), |event| {
            CreateNotifyEvent {
                response_type: CREATE_NOTIFY_EVENT,
                sequence,
                parent: event,
                window: request.wid,
                x: request.x,
                y: request.y,
                width,
                height,
                border_width: request.border_width,
                override_redirect,
            }
            .serialize()
            .to_vec()
        });

        Ok(())
    }

    pub fn destroy_window(&mut self, id: Window, sequence: u16) -> Result<(), XError> {
        if id == ROOT_WINDOW {
            return Err(XError::bad_window(id));
        }
        let Some(window) = self.windows.get(&id) else {
            return Err(XError::bad_window(id));
        };
        let parent = window.parent;
        let children = window.children.clone();

        for child in children {
            let _ = self.destroy_window(child, sequence);
        }

        // DestroyNotify 发给谁，取决于窗口和父窗口上各自选的事件掩码，所以窗口
        // 自己那份必须在它离开资源表之前投递（deliver 需要窗口上的 event_masks）。
        let notify = |event| {
            DestroyNotifyEvent {
                response_type: DESTROY_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
            }
            .serialize()
            .to_vec()
        };
        self.deliver(id, u32::from(EventMask::STRUCTURE_NOTIFY), notify);

        if let Some(parent) = self.windows.get_mut(&parent) {
            parent.children.retain(|child| *child != id);
        }
        self.windows.remove(&id);

        self.deliver(parent, u32::from(EventMask::SUBSTRUCTURE_NOTIFY), notify);

        self.compose();
        Ok(())
    }

    pub fn map_window(&mut self, id: Window, sequence: u16) -> Result<(), XError> {
        let (parent, width, height, override_redirect) = {
            let window = self.window(id)?;
            (window.parent, window.width, window.height, window.override_redirect)
        };
        if self.window(id)?.mapped {
            return Ok(());
        }
        self.window_mut(id)?.mapped = true;

        self.deliver(id, u32::from(EventMask::STRUCTURE_NOTIFY), |event| {
            MapNotifyEvent {
                response_type: MAP_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
                override_redirect,
            }
            .serialize()
            .to_vec()
        });
        self.deliver(parent, u32::from(EventMask::SUBSTRUCTURE_NOTIFY), |event| {
            MapNotifyEvent {
                response_type: MAP_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
                override_redirect,
            }
            .serialize()
            .to_vec()
        });
        self.deliver(id, u32::from(EventMask::EXPOSURE), |_| {
            ExposeEvent {
                response_type: EXPOSE_EVENT,
                sequence,
                window: id,
                x: 0,
                y: 0,
                width,
                height,
                count: 0,
            }
            .serialize()
            .to_vec()
        });

        self.compose();
        Ok(())
    }

    pub fn unmap_window(&mut self, id: Window, sequence: u16) -> Result<(), XError> {
        let (parent, mapped) = {
            let window = self.window(id)?;
            (window.parent, window.mapped)
        };
        if !mapped {
            return Ok(());
        }
        self.window_mut(id)?.mapped = false;

        self.deliver(id, u32::from(EventMask::STRUCTURE_NOTIFY), |event| {
            UnmapNotifyEvent {
                response_type: UNMAP_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
                from_configure: false,
            }
            .serialize()
            .to_vec()
        });
        self.deliver(parent, u32::from(EventMask::SUBSTRUCTURE_NOTIFY), |event| {
            UnmapNotifyEvent {
                response_type: UNMAP_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
                from_configure: false,
            }
            .serialize()
            .to_vec()
        });

        self.compose();
        Ok(())
    }

    pub fn configure_window(
        &mut self,
        id: Window,
        sequence: u16,
        request: &ConfigureWindowRequest<'_>,
    ) -> Result<(), XError> {
        let aux = &request.value_list;
        let (parent, old_width, old_height, mapped, override_redirect) = {
            let window = self.window(id)?;
            (window.parent, window.width, window.height, window.mapped, window.override_redirect)
        };

        let width = match aux.width {
            Some(0) => return Err(XError::bad_value(0)),
            Some(width) => u16::try_from(width).map_err(|_| XError::bad_value(width))?,
            None => old_width,
        };
        let height = match aux.height {
            Some(0) => return Err(XError::bad_value(0)),
            Some(height) => u16::try_from(height).map_err(|_| XError::bad_value(height))?,
            None => old_height,
        };
        let x = aux
            .x
            .map(|value| i16::try_from(value).map_err(|_| XError::bad_value(value as u32)))
            .transpose()?;
        let y = aux
            .y
            .map(|value| i16::try_from(value).map_err(|_| XError::bad_value(value as u32)))
            .transpose()?;
        let border_width = aux
            .border_width
            .map(|value| u16::try_from(value).map_err(|_| XError::bad_value(value)))
            .transpose()?;

        let resized = width != old_width || height != old_height;
        {
            let window = self.window_mut(id)?;
            if let Some(x) = x {
                window.x = x;
            }
            if let Some(y) = y {
                window.y = y;
            }
            if let Some(border) = border_width {
                window.border_width = border;
            }
            if resized {
                window.width = width;
                window.height = height;
                let background = window.background_pixel;
                window.pixels = vec![background; window.content_len()];
            }
        }

        self.deliver(id, u32::from(EventMask::STRUCTURE_NOTIFY), |event| {
            ConfigureNotifyEvent {
                response_type: CONFIGURE_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
                above_sibling: 0,
                x: self.window(id).map(|w| w.x).unwrap_or(0),
                y: self.window(id).map(|w| w.y).unwrap_or(0),
                width,
                height,
                border_width: self.window(id).map(|w| w.border_width).unwrap_or(0),
                override_redirect,
            }
            .serialize()
            .to_vec()
        });
        self.deliver(parent, u32::from(EventMask::SUBSTRUCTURE_NOTIFY), |event| {
            ConfigureNotifyEvent {
                response_type: CONFIGURE_NOTIFY_EVENT,
                sequence,
                event,
                window: id,
                above_sibling: 0,
                x: self.window(id).map(|w| w.x).unwrap_or(0),
                y: self.window(id).map(|w| w.y).unwrap_or(0),
                width,
                height,
                border_width: self.window(id).map(|w| w.border_width).unwrap_or(0),
                override_redirect,
            }
            .serialize()
            .to_vec()
        });

        if resized && mapped {
            self.deliver(id, u32::from(EventMask::EXPOSURE), |_| {
                ExposeEvent {
                    response_type: EXPOSE_EVENT,
                    sequence,
                    window: id,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    count: 0,
                }
                .serialize()
                .to_vec()
            });
        }

        self.compose();
        Ok(())
    }

    // ---- 合成 ----

    /// 从根窗口重画整个屏幕。
    ///
    /// 先在局部缓冲里画，最后再写回根窗口的 `pixels`：递归需要同时读窗口树
    /// （`&self.windows`）和写目标缓冲，先 `take` 出来可以避免借用冲突。
    /// 缓冲是**复用**的（`mem::take` 后原样放回），不是每次重画都重新分配——
    /// 每个绘制请求都会走这里，1280x800 的缓冲按 60fps 分配会很浪费。
    pub fn compose(&mut self) {
        let (width, height, background) = match self.windows.get(&ROOT_WINDOW) {
            Some(root) => (root.width as usize, root.height as usize, root.background_pixel),
            None => return,
        };
        let mut screen = match self.windows.get_mut(&ROOT_WINDOW) {
            Some(root) => std::mem::take(&mut root.pixels),
            None => return,
        };
        screen.resize(width * height, background);
        screen.fill(background);

        compose_children(
            &mut screen,
            width,
            height,
            0,
            0,
            width as i32,
            height as i32,
            ROOT_WINDOW,
            &self.windows,
        );

        if let Some(root) = self.windows.get_mut(&ROOT_WINDOW) {
            root.pixels = screen;
        }

        // 版本号只增不减：Viewer 拿它和上次发送的版本比较，相同就跳过编码
        self.frame_seq = self.frame_seq.wrapping_add(1);
    }

    /// 屏幕尺寸与当前像素缓冲（只读）。帧导出走这里，Viewer 不直接碰窗口树。
    pub fn screen(&self) -> Option<(u16, u16, &[u32])> {
        self.windows
            .get(&ROOT_WINDOW)
            .map(|root| (root.width, root.height, root.pixels.as_slice()))
    }
}

impl WindowData {
    /// 拷贝一份构造窗口时需要的父窗口信息，避免长时间持有不可变借用。
    fn clone_geometry(&self) -> ParentGeometry {
        ParentGeometry {
            depth: self.depth,
            visual: self.visual,
            background_pixel: self.background_pixel,
        }
    }
}

/// 绘制与读取的入口：窗口绘制后自动重新合成屏幕。
impl ServerState {
    /// 只读获取可绘制对象的像素、宽、高、深度。
    pub fn drawable_pixels(&self, id: Drawable) -> Result<(&[u32], usize, usize, u8), XError> {
        if let Some(window) = self.windows.get(&id) {
            Ok((
                &window.pixels,
                window.width as usize,
                window.height as usize,
                window.depth,
            ))
        } else if let Some(pixmap) = self.pixmaps.get(&id) {
            Ok((
                &pixmap.pixels,
                pixmap.width as usize,
                pixmap.height as usize,
                pixmap.depth,
            ))
        } else {
            Err(XError::bad_drawable(id))
        }
    }

    /// 在可绘制对象上执行一次绘制，**不带 GC**（ClearArea 这类自带颜色的操作用）。
    pub fn draw_on<F>(&mut self, id: Drawable, draw: F) -> Result<(), XError>
    where
        F: FnOnce(&mut Canvas<'_>),
    {
        let placeholder = GcData::new(0, u32::MAX, self.drawable_geometry(id)?.2);
        self.draw_with_gc(id, &placeholder, draw)
    }

    /// 带 GC 的绘制：裁剪矩形 / clip-mask / tile / stipple 都按 GC 生效。
    ///
    /// 窗口（如果已映射）绘制完立即重新合成屏幕。
    pub fn draw_with_gc<F>(&mut self, id: Drawable, gc: &GcData, draw: F) -> Result<(), XError>
    where
        F: FnOnce(&mut Canvas<'_>),
    {
        // 先确认目标存在，再借用辅助位图——借用之后就没法回头做错误检查了
        let (width, height, mapped) = if let Some(window) = self.windows.get(&id) {
            (window.width as usize, window.height as usize, Some(window.mapped))
        } else if let Some(pixmap) = self.pixmaps.get(&id) {
            (pixmap.width as usize, pixmap.height as usize, None)
        } else {
            return Err(XError::bad_drawable(id));
        };

        let tile = BorrowedBitmap::take(self, gc.tile, id);
        let stipple = BorrowedBitmap::take(self, gc.stipple, id);
        let mask = BorrowedBitmap::take(self, gc.clip_mask, id);

        let clip = Clip {
            x_origin: gc.clip_x_origin,
            y_origin: gc.clip_y_origin,
            rectangles: &gc.clip_rectangles,
            mask: mask.view(),
        };
        let clip = if clip.rectangles.is_empty() && clip.mask.is_none() {
            None
        } else {
            Some(clip)
        };

        {
            let target = match self.windows.get_mut(&id) {
                Some(window) => &mut window.pixels,
                None => &mut self.pixmaps.get_mut(&id).expect("上面已确认存在").pixels,
            };
            let mut canvas = Canvas::with_gc(
                target.as_mut_slice(),
                width,
                height,
                gc,
                clip,
                tile.view(),
                stipple.view(),
            );
            draw(&mut canvas);
        }

        tile.restore(self);
        stipple.restore(self);
        mask.restore(self);

        if mapped == Some(true) {
            self.compose();
        }
        Ok(())
    }

    /// 取出 GC，并校验它的深度与绘制目标一致。
    pub fn gc_for(&self, gc: Gcontext, drawable: Drawable) -> Result<&GcData, XError> {
        let gc = self.gc(gc)?;
        let (_, _, depth) = self.drawable_geometry(drawable)?;
        if gc.depth != 0 && gc.depth != depth {
            return Err(XError::bad_match());
        }
        Ok(gc)
    }
}

/// 绘制期间从资源表里"借走"的一块辅助位图（tile / stipple / clip-mask）。
///
/// 绘制目标要 `&mut`，辅助位图要 `&`，两者都在 `ServerState` 里，直接借会违反
/// 借用规则。`mem::take` 只移动 `Vec` 的头指针，没有像素拷贝；用完放回原处。
/// 辅助位图恰好就是绘制目标时（自己给自己当遮罩）直接跳过，否则会被取空。
struct BorrowedBitmap {
    id: Option<Pixmap>,
    pixels: Vec<u32>,
    width: usize,
    height: usize,
}

impl BorrowedBitmap {
    fn take(state: &mut ServerState, id: Option<Pixmap>, target: Drawable) -> Self {
        let empty = Self { id: None, pixels: Vec::new(), width: 0, height: 0 };
        let Some(id) = id else { return empty };
        if id == target {
            return empty;
        }
        match state.pixmaps.get_mut(&id) {
            Some(pixmap) => Self {
                id: Some(id),
                pixels: std::mem::take(&mut pixmap.pixels),
                width: pixmap.width as usize,
                height: pixmap.height as usize,
            },
            None => empty,
        }
    }

    fn view(&self) -> Option<Bitmap<'_>> {
        self.id.map(|_| Bitmap {
            pixels: &self.pixels,
            width: self.width,
            height: self.height,
        })
    }

    fn restore(self, state: &mut ServerState) {
        if let Some(id) = self.id {
            if let Some(pixmap) = state.pixmaps.get_mut(&id) {
                pixmap.pixels = self.pixels;
            }
        }
    }
}

struct ParentGeometry {
    depth: u8,
    visual: Visualid,
    background_pixel: u32,
}

/// 递归把 `parent` 的子窗口画进 `screen`。
///
/// `origin_x/origin_y` 是父窗口内容区在屏幕上的左上角；`clip_w/clip_h` 是父窗口
/// 内容区大小，子窗口超出父窗口的部分要被裁掉（X11 的窗口层次裁剪）。
fn compose_children(
    screen: &mut [u32],
    screen_w: usize,
    screen_h: usize,
    origin_x: i32,
    origin_y: i32,
    clip_w: i32,
    clip_h: i32,
    parent: Window,
    windows: &HashMap<Window, WindowData>,
) {
    let Some(parent) = windows.get(&parent) else {
        return;
    };
    for child_id in &parent.children {
        let Some(child) = windows.get(child_id) else {
            continue;
        };
        if !child.mapped {
            continue;
        }

        let x = origin_x + child.x as i32;
        let y = origin_y + child.y as i32;
        let border = child.border_width as i32;

        // 边框矩形（含内容，内容会覆盖上去）
        fill_clipped(
            screen,
            screen_w,
            screen_h,
            x,
            y,
            child.width as i32 + border * 2,
            child.height as i32 + border * 2,
            child.border_pixel,
            origin_x,
            origin_y,
            clip_w,
            clip_h,
        );

        // 内容
        let content_x = x + border;
        let content_y = y + border;
        let content_clip_w = (child.width as i32).min(clip_w - (content_x - origin_x));
        let content_clip_h = (child.height as i32).min(clip_h - (content_y - origin_y));
        if content_clip_w > 0 && content_clip_h > 0 {
            blit_clipped(
                screen,
                screen_w,
                screen_h,
                content_x,
                content_y,
                &child.pixels,
                child.width as usize,
                content_clip_w,
                content_clip_h,
                origin_x,
                origin_y,
                clip_w,
                clip_h,
            );
        }

        compose_children(
            screen,
            screen_w,
            screen_h,
            content_x,
            content_y,
            child.width as i32,
            child.height as i32,
            *child_id,
            windows,
        );
    }
}

/// 在裁剪矩形内填充实心矩形。
#[allow(clippy::too_many_arguments)]
fn fill_clipped(
    screen: &mut [u32],
    screen_w: usize,
    screen_h: usize,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    pixel: u32,
    clip_x: i32,
    clip_y: i32,
    clip_w: i32,
    clip_h: i32,
) {
    let left = x.max(clip_x).max(0);
    let top = y.max(clip_y).max(0);
    let right = (x + width).min(clip_x + clip_w).min(screen_w as i32);
    let bottom = (y + height).min(clip_y + clip_h).min(screen_h as i32);
    if right <= left || bottom <= top {
        return;
    }
    for row in top..bottom {
        let start = row as usize * screen_w + left as usize;
        let end = row as usize * screen_w + right as usize;
        screen[start..end].fill(pixel);
    }
}

/// 把一块窗口内容拷贝到屏幕（带裁剪；源坐标从 0,0 开始）。
#[allow(clippy::too_many_arguments)]
fn blit_clipped(
    screen: &mut [u32],
    screen_w: usize,
    screen_h: usize,
    x: i32,
    y: i32,
    source: &[u32],
    source_w: usize,
    width: i32,
    height: i32,
    clip_x: i32,
    clip_y: i32,
    clip_w: i32,
    clip_h: i32,
) {
    let left = x.max(clip_x).max(0);
    let top = y.max(clip_y).max(0);
    let right = (x + width).min(clip_x + clip_w).min(screen_w as i32);
    let bottom = (y + height).min(clip_y + clip_h).min(screen_h as i32);
    if right <= left || bottom <= top {
        return;
    }
    for row in top..bottom {
        let src_row = (row - y) as usize;
        let src_start = src_row * source_w + (left - x) as usize;
        let dst_start = row as usize * screen_w + left as usize;
        let len = (right - left) as usize;
        screen[dst_start..dst_start + len]
            .copy_from_slice(&source[src_start..src_start + len]);
    }
}
