//! 核心协议请求的分发与语义。
//!
//! 线格式解析在 `server.rs`（用 `Request::parse`），这里只处理"解析之后做什么"：
//! 资源校验、窗口树维护、事件投递、像素绘制。未实现的请求统一返回
//! BadRequest/BadImplementation，而不是静默丢弃——客户端在等回复，丢弃会表现为
//! "服务端无响应"，很难定位。
//!
//! M1 覆盖：窗口生命周期、atom/property、pixmap/GC/colormap、点线矩形等实心绘制、
//! PutImage/GetImage。字体、RENDER、XTEST 等见后续里程碑。

use x11rb_protocol::protocol::xproto::Property as PropertyState;
use x11rb_protocol::protocol::xproto::*;
use x11rb_protocol::protocol::Request;
use x11rb_protocol::x11_utils::Serialize;

use super::draw;
use super::error::XError;
use super::font;
use super::handshake::{ROOT_COLORMAP, ROOT_VISUAL, ROOT_WINDOW, SCREEN_DEPTH};
use super::state::{ColormapData, FontData, GcData, PixmapData, Property, ServerState};

/// 裁剪坐标到 u16（宽高字段用）。
fn clamp_u16(value: i32) -> u16 {
    value.clamp(0, u16::MAX as i32) as u16
}

/// 4 字节对齐后的长度（X11 的变长字段都要补齐）。
fn padded4(len: usize) -> usize {
    (len + 3) & !3
}

impl ServerState {
    pub fn handle(
        &mut self,
        client: u32,
        sequence: u16,
        request: &Request<'_>,
    ) -> Result<(), XError> {
        match request {
            Request::CreateWindow(request) => self.create_window(client, sequence, request),
            Request::ChangeWindowAttributes(request) => {
                self.change_window_attributes(client, request)
            }
            Request::GetWindowAttributes(request) => {
                self.get_window_attributes(client, sequence, request.window)
            }
            Request::DestroyWindow(request) => self.destroy_window(request.window, sequence),
            Request::DestroySubwindows(request) => {
                let children = self.window(request.window)?.children.clone();
                for child in children {
                    self.destroy_window(child, sequence)?;
                }
                Ok(())
            }
            Request::MapWindow(request) => self.map_window(request.window, sequence),
            Request::MapSubwindows(request) => {
                let children = self.window(request.window)?.children.clone();
                for child in children {
                    self.map_window(child, sequence)?;
                }
                Ok(())
            }
            Request::UnmapWindow(request) => self.unmap_window(request.window, sequence),
            Request::UnmapSubwindows(request) => {
                let children = self.window(request.window)?.children.clone();
                for child in children {
                    self.unmap_window(child, sequence)?;
                }
                Ok(())
            }
            Request::ConfigureWindow(request) => {
                self.configure_window(request.window, sequence, request)
            }
            Request::GetGeometry(request) => {
                self.get_geometry(client, sequence, request.drawable)
            }
            Request::QueryTree(request) => self.query_tree(client, sequence, request.window),
            Request::InternAtom(request) => {
                let atom = self.intern_atom(&request.name, request.only_if_exists)?;
                self.send_reply(
                    client,
                    &InternAtomReply {
                        sequence,
                        length: 0,
                        atom,
                    },
                );
                Ok(())
            }
            Request::GetAtomName(request) => {
                let name = self.atom_name(request.atom)?.as_bytes().to_vec();
                self.send_reply(
                    client,
                    &GetAtomNameReply {
                        sequence,
                        length: name.len().div_ceil(4) as u32,
                        name,
                    },
                );
                Ok(())
            }
            Request::ChangeProperty(request) => self.change_property(client, sequence, request),
            Request::DeleteProperty(request) => {
                self.delete_property(sequence, request.window, request.property)
            }
            Request::GetProperty(request) => self.get_property(client, sequence, request),
            Request::ListProperties(request) => {
                let atoms: Vec<Atom> = self
                    .window(request.window)?
                    .properties
                    .keys()
                    .copied()
                    .collect();
                self.send_reply(
                    client,
                    &ListPropertiesReply {
                        sequence,
                        length: atoms.len() as u32,
                        atoms,
                    },
                );
                Ok(())
            }
            Request::SendEvent(request) => self.send_event(sequence, request),
            Request::CreatePixmap(request) => self.create_pixmap(client, request),
            Request::FreePixmap(request) => {
                if self.pixmaps.remove(&request.pixmap).is_none() {
                    return Err(XError::bad_pixmap(request.pixmap));
                }
                Ok(())
            }
            Request::CreateGC(request) => self.create_gc(client, request),
            Request::ChangeGC(request) => {
                let aux = &request.value_list;
                let gc = self
                    .gcs
                    .get_mut(&request.gc)
                    .ok_or_else(|| XError::bad_gc(request.gc))?;
                if let Some(value) = aux.function {
                    gc.function = u32::from(value);
                }
                if let Some(value) = aux.plane_mask {
                    gc.plane_mask = value;
                }
                if let Some(value) = aux.foreground {
                    gc.foreground = value;
                }
                if let Some(value) = aux.background {
                    gc.background = Some(value);
                }
                if let Some(value) = aux.line_width {
                    gc.line_width = value;
                }
                if let Some(value) = aux.line_style {
                    gc.line_style = u32::from(value);
                }
                if let Some(value) = aux.fill_style {
                    gc.fill_style = u32::from(value);
                }
                if let Some(value) = aux.tile {
                    gc.tile = Some(value).filter(|id| *id != 0);
                }
                if let Some(value) = aux.stipple {
                    gc.stipple = Some(value).filter(|id| *id != 0);
                }
                if let Some(value) = aux.font {
                    gc.font = Some(value).filter(|id| *id != 0);
                }
                if let Some(value) = aux.graphics_exposures {
                    gc.graphics_exposures = value != 0;
                }
                if let Some(value) = aux.clip_x_origin {
                    gc.clip_x_origin = value;
                }
                if let Some(value) = aux.clip_y_origin {
                    gc.clip_y_origin = value;
                }
                if let Some(value) = aux.clip_mask {
                    // clip-mask 与裁剪矩形互斥：设置 mask 就清掉矩形列表
                    gc.clip_mask = Some(value).filter(|id| *id != 0);
                    gc.clip_rectangles.clear();
                }
                if let Some(value) = aux.dash_offset {
                    gc.dash_offset = value;
                }
                if let Some(value) = aux.arc_mode {
                    gc.arc_mode = u32::from(value);
                }
                Ok(())
            }
            Request::CopyGC(request) => {
                let source = self.gc(request.src_gc)?.clone();
                self.check_new_id(client, request.dst_gc)?;
                let mask = u32::from(request.value_mask);
                let mut gc = GcData::new(request.dst_gc, client, source.depth);
                if mask & u32::from(GC::FUNCTION) != 0 {
                    gc.function = source.function;
                }
                if mask & u32::from(GC::PLANE_MASK) != 0 {
                    gc.plane_mask = source.plane_mask;
                }
                if mask & u32::from(GC::FOREGROUND) != 0 {
                    gc.foreground = source.foreground;
                }
                if mask & u32::from(GC::BACKGROUND) != 0 {
                    gc.background = source.background;
                }
                if mask & u32::from(GC::LINE_WIDTH) != 0 {
                    gc.line_width = source.line_width;
                }
                if mask & u32::from(GC::LINE_STYLE) != 0 {
                    gc.line_style = source.line_style;
                }
                if mask & u32::from(GC::FILL_STYLE) != 0 {
                    gc.fill_style = source.fill_style;
                }
                if mask & u32::from(GC::TILE) != 0 {
                    gc.tile = source.tile;
                }
                if mask & u32::from(GC::STIPPLE) != 0 {
                    gc.stipple = source.stipple;
                }
                if mask & u32::from(GC::FONT) != 0 {
                    gc.font = source.font;
                }
                if mask & u32::from(GC::GRAPHICS_EXPOSURES) != 0 {
                    gc.graphics_exposures = source.graphics_exposures;
                }
                if mask & u32::from(GC::CLIP_ORIGIN_X) != 0 {
                    gc.clip_x_origin = source.clip_x_origin;
                }
                if mask & u32::from(GC::CLIP_ORIGIN_Y) != 0 {
                    gc.clip_y_origin = source.clip_y_origin;
                }
                if mask & u32::from(GC::CLIP_MASK) != 0 {
                    gc.clip_mask = source.clip_mask;
                    gc.clip_rectangles.clear();
                }
                if mask & u32::from(GC::DASH_OFFSET) != 0 {
                    gc.dash_offset = source.dash_offset;
                }
                if mask & u32::from(GC::ARC_MODE) != 0 {
                    gc.arc_mode = source.arc_mode;
                }
                self.gcs.insert(request.dst_gc, gc);
                Ok(())
            }
            Request::SetDashes(request) => {
                let gc = self
                    .gcs
                    .get_mut(&request.gc)
                    .ok_or_else(|| XError::bad_gc(request.gc))?;
                gc.dash_offset = u32::from(request.dash_offset);
                gc.dashes = request.dashes.to_vec();
                Ok(())
            }
            Request::SetClipRectangles(request) => {
                let gc = self
                    .gcs
                    .get_mut(&request.gc)
                    .ok_or_else(|| XError::bad_gc(request.gc))?;
                gc.clip_x_origin = i32::from(request.clip_x_origin);
                gc.clip_y_origin = i32::from(request.clip_y_origin);
                gc.clip_rectangles = request.rectangles.to_vec();
                // 设置裁剪矩形会让 clip-mask 失效
                gc.clip_mask = None;
                Ok(())
            }
            Request::FreeGC(request) => {
                if self.gcs.remove(&request.gc).is_none() {
                    return Err(XError::bad_gc(request.gc));
                }
                Ok(())
            }
            Request::ClearArea(request) => self.clear_area(sequence, request),
            Request::CopyArea(request) => self.copy_area(request),
            Request::PolyPoint(request) => self.poly_point(request),
            Request::PolyLine(request) => self.poly_line(request),
            Request::PolySegment(request) => self.poly_segment(request),
            Request::PolyRectangle(request) => self.poly_rectangle(request),
            Request::PolyFillRectangle(request) => self.poly_fill_rectangle(request),
            Request::PolyArc(request) => self.poly_arc(request),
            Request::PolyFillArc(request) => self.poly_fill_arc(request),
            Request::FillPoly(request) => self.fill_poly(request),
            Request::PutImage(request) => self.put_image(request),
            Request::ImageText8(request) => self.image_text8(request),
            Request::ImageText16(request) => self.image_text16(request),
            Request::PolyText8(request) => self.poly_text8(request),
            Request::PolyText16(request) => self.poly_text16(request),
            Request::OpenFont(request) => self.open_font(client, request),
            Request::CloseFont(request) => {
                if self.fonts.remove(&request.font).is_none() {
                    return Err(XError::bad_font(request.font));
                }
                Ok(())
            }
            Request::QueryFont(request) => self.query_font(client, sequence, request.font),
            Request::QueryTextExtents(request) => {
                self.query_text_extents(client, sequence, request)
            }
            Request::ListFonts(request) => self.list_fonts(client, sequence, request),
            Request::ListFontsWithInfo(request) => {
                self.list_fonts_with_info(client, sequence, request)
            }
            Request::SetFontPath(_) => Ok(()),
            Request::GetFontPath(_) => {
                self.send_reply(
                    client,
                    &GetFontPathReply {
                        sequence,
                        length: 0,
                        path: Vec::new(),
                    },
                );
                Ok(())
            }
            Request::GetImage(request) => self.get_image(client, sequence, request),
            Request::CreateColormap(request) => {
                self.check_new_id(client, request.mid)?;
                if request.visual != ROOT_VISUAL {
                    return Err(XError::bad_match());
                }
                self.window(request.window)?;
                self.colormaps.insert(
                    request.mid,
                    ColormapData {
                        id: request.mid,
                        visual: request.visual,
                        owner: client,
                    },
                );
                Ok(())
            }
            Request::FreeColormap(request) => {
                if request.cmap == ROOT_COLORMAP || self.colormaps.remove(&request.cmap).is_none()
                {
                    return Err(XError::bad_colormap(request.cmap));
                }
                Ok(())
            }
            Request::AllocColor(request) => {
                if !self.colormaps.contains_key(&request.cmap) {
                    return Err(XError::bad_colormap(request.cmap));
                }
                let pixel = (u32::from(request.red >> 8) << 16)
                    | (u32::from(request.green >> 8) << 8)
                    | u32::from(request.blue >> 8);
                self.send_reply(
                    client,
                    &AllocColorReply {
                        sequence,
                        length: 0,
                        red: request.red,
                        green: request.green,
                        blue: request.blue,
                        pixel,
                    },
                );
                Ok(())
            }
            Request::QueryExtension(request) => {
                // M1 还不提供扩展。应用会因此走核心协议路径；M3 开始逐个上报。
                let _ = &request.name;
                self.send_reply(
                    client,
                    &QueryExtensionReply {
                        sequence,
                        length: 0,
                        present: false,
                        major_opcode: 0,
                        first_event: 0,
                        first_error: 0,
                    },
                );
                Ok(())
            }
            Request::ListExtensions(_) => {
                self.send_reply(
                    client,
                    &ListExtensionsReply {
                        sequence,
                        length: 0,
                        names: Vec::new(),
                    },
                );
                Ok(())
            }
            Request::GetInputFocus(_) => {
                // 焦点可能是具体窗口、PointerRoot(1) 或 None(0)，全部从状态里取。
                self.send_reply(
                    client,
                    &GetInputFocusReply {
                        revert_to: InputFocus::from(self.input.revert_to),
                        sequence,
                        length: 0,
                        focus: self.input.focus,
                    },
                );
                Ok(())
            }
            Request::SetInputFocus(request) => {
                // 应用（尤其 toolkit）在窗口被点下后会自己抢焦点；之前这里落到
                // 兜底的 BadRequest，GTK 打一行警告后键盘就彻底没反应。
                self.set_input_focus(request.focus, u8::from(request.revert_to));
                Ok(())
            }
            Request::GetKeyboardMapping(request) => {
                // keymap 必须和前端注入的 keysym 对应（见 `input.rs` 的 KEYMAP）：
                // 应用靠它把 keycode 反查成字符，全 0 的回复会让 xterm 之类
                // "能连上但一个字都打不出来"。
                let keysyms = super::input::keysym_table(request.first_keycode, request.count);
                self.send_reply(
                    client,
                    &GetKeyboardMappingReply {
                        keysyms_per_keycode: super::input::KEYSYMS_PER_KEYCODE,
                        sequence,
                        keysyms,
                    },
                );
                Ok(())
            }
            Request::QueryKeymap(_) => {
                let mut keys = [0u8; 32];
                for (keycode, &down) in self.input.keys_down.iter().enumerate() {
                    if down {
                        keys[keycode / 8] |= 1 << (keycode % 8);
                    }
                }
                self.send_reply(
                    client,
                    &QueryKeymapReply {
                        sequence,
                        length: 0,
                        keys,
                    },
                );
                Ok(())
            }
            Request::QueryPointer(request) => {
                let (root_x, root_y, child, mask) = self.pointer_snapshot();
                let (origin_x, origin_y) = self.window_origin(request.window);
                self.send_reply(
                    client,
                    &QueryPointerReply {
                        same_screen: true,
                        sequence,
                        length: 0,
                        root: ROOT_WINDOW,
                        child,
                        root_x,
                        root_y,
                        win_x: (i32::from(root_x) - origin_x) as i16,
                        win_y: (i32::from(root_y) - origin_y) as i16,
                        mask: KeyButMask::from(mask),
                    },
                );
                Ok(())
            }
            Request::NoOperation(_) => Ok(()),

            // ---- 颜色（Xt/Xaw 解析颜色名会走这两条）----
            Request::LookupColor(request) => self.lookup_color(client, sequence, request),
            Request::AllocNamedColor(request) => self.alloc_named_color(client, sequence, request),
            Request::QueryColors(request) => self.query_colors(client, sequence, request),
            Request::StoreColors(request) => self.touch_colormap(request.cmap),
            Request::FreeColors(request) => self.touch_colormap(request.cmap),
            Request::StoreNamedColor(request) => {
                self.touch_colormap(request.cmap)?;
                self.named_color_known(&request.name)
            }
            // TrueColor 上没有可分配的颜色单元：按协议回 BadMatch 让客户端走
            // "直接用像素值"的降级路径（Xlib 对这两条请求的失败是静默返回 0）。
            Request::AllocColorCells(_) | Request::AllocColorPlanes(_) => Err(XError::bad_match()),
            Request::InstallColormap(request) => self.install_colormap(request.cmap),
            Request::UninstallColormap(request) => self.install_colormap(request.cmap),
            Request::ListInstalledColormaps(request) => {
                self.list_installed_colormaps(client, sequence, request)
            }
            Request::CopyColormapAndFree(request) => self.copy_colormap_and_free(client, request),

            // ---- 光标（`XCreateFontCursor` = OpenFont("cursor") + CreateGlyphCursor）----
            Request::CreateCursor(request) => self.create_cursor(client, request),
            Request::CreateGlyphCursor(request) => self.create_glyph_cursor(client, request),
            Request::FreeCursor(request) => self.free_cursor(request.cursor),
            Request::RecolorCursor(request) => self.recolor_cursor(request.cursor),
            Request::QueryBestSize(request) => self.query_best_size(client, sequence, request),

            // ---- 抓取：接受，但不真正冻结事件流（见 misc.rs 的说明）----
            Request::GrabServer(_) | Request::UngrabServer(_) => Ok(()),
            Request::GrabPointer(request) => self.grab_pointer(client, sequence, request),
            Request::GrabKeyboard(request) => self.grab_keyboard(client, sequence, request),
            Request::UngrabPointer(_)
            | Request::UngrabKeyboard(_)
            | Request::ChangeActivePointerGrab(_)
            | Request::GrabButton(_)
            | Request::UngrabButton(_)
            | Request::GrabKey(_)
            | Request::UngrabKey(_)
            | Request::AllowEvents(_) => Ok(()),

            // ---- 选择区（剪贴板）：先只维护属主与"拿不到数据"的通知 ----
            Request::SetSelectionOwner(request) => self.set_selection_owner(request),
            Request::GetSelectionOwner(request) => {
                self.get_selection_owner(client, sequence, request)
            }
            Request::ConvertSelection(request) => self.convert_selection(request),

            // ---- 窗口 / 坐标 / 指针 ----
            Request::ChangeSaveSet(request) => self.window(request.window).map(|_| ()),
            Request::CirculateWindow(_) => Ok(()),
            Request::TranslateCoordinates(request) => {
                self.translate_coordinates(client, sequence, request)
            }
            Request::WarpPointer(request) => self.warp_pointer(request),
            Request::GetMotionEvents(request) => self.get_motion_events(client, sequence, request),

            // ---- 键盘 / 指针 / 屏保参数 ----
            Request::Bell(_) | Request::SetScreenSaver(_) | Request::ForceScreenSaver(_) => Ok(()),
            Request::ChangeKeyboardMapping(_)
            | Request::ChangeKeyboardControl(_)
            | Request::ChangePointerControl(_)
            | Request::SetAccessControl(_)
            | Request::SetCloseDownMode(_)
            | Request::ChangeHosts(_)
            | Request::RotateProperties(_)
            | Request::KillClient(_) => Ok(()),
            Request::GetKeyboardControl(_) => self.get_keyboard_control(client, sequence),
            Request::GetPointerControl(_) => self.get_pointer_control(client, sequence),
            Request::GetScreenSaver(_) => self.get_screen_saver(client, sequence),
            Request::GetPointerMapping(_) => self.get_pointer_mapping(client, sequence),
            Request::SetPointerMapping(_) => self.set_pointer_mapping(client, sequence),
            Request::GetModifierMapping(_) => self.get_modifier_mapping(client, sequence),
            Request::SetModifierMapping(_) => self.set_modifier_mapping(client, sequence),
            Request::ListHosts(_) => self.list_hosts(client, sequence),

            _ => Err(XError::bad_request()),
        }
    }

    fn get_window_attributes(
        &self,
        client: u32,
        sequence: u16,
        window: Window,
    ) -> Result<(), XError> {
        let data = self.window(window)?;
        let all_event_masks = data
            .event_masks
            .values()
            .fold(0u32, |all, mask| all | *mask);
        let reply = GetWindowAttributesReply {
            backing_store: BackingStore::NOT_USEFUL,
            sequence,
            length: 0,
            visual: data.visual,
            class: data.class,
            bit_gravity: data.bit_gravity,
            win_gravity: data.win_gravity,
            backing_planes: 0xffff_ffff,
            backing_pixel: 0,
            save_under: false,
            map_is_installed: true,
            map_state: self.map_state(window),
            override_redirect: data.override_redirect,
            colormap: data.colormap,
            all_event_masks: EventMask::from(all_event_masks),
            your_event_mask: EventMask::from(data.event_mask(client)),
            do_not_propagate_mask: EventMask::from(data.do_not_propagate),
        };
        self.send_reply(client, &reply);
        Ok(())
    }

    fn change_window_attributes(
        &mut self,
        client: u32,
        request: &ChangeWindowAttributesRequest<'_>,
    ) -> Result<(), XError> {
        let aux = &request.value_list;
        if let Some(colormap) = aux.colormap {
            if colormap != ROOT_COLORMAP && !self.colormaps.contains_key(&colormap) {
                return Err(XError::bad_colormap(colormap));
            }
        }
        {
            let window = self.window_mut(request.window)?;
            if let Some(mask) = aux.event_mask {
                window.event_masks.insert(client, u32::from(mask));
            }
            if let Some(mask) = aux.do_not_propogate_mask {
                window.do_not_propagate = u32::from(mask);
            }
            if let Some(pixel) = aux.background_pixel {
                window.background_pixel = pixel;
            }
            if let Some(pixel) = aux.border_pixel {
                window.border_pixel = pixel;
            }
            if let Some(value) = aux.override_redirect {
                window.override_redirect = value != 0;
            }
            if let Some(value) = aux.bit_gravity {
                window.bit_gravity = value;
            }
            if let Some(value) = aux.win_gravity {
                window.win_gravity = value;
            }
            if let Some(value) = aux.colormap {
                window.colormap = value;
            }
        }
        self.compose();
        Ok(())
    }

    fn get_geometry(
        &self,
        client: u32,
        sequence: u16,
        drawable: Drawable,
    ) -> Result<(), XError> {
        let reply = if let Some(window) = self.windows.get(&drawable) {
            GetGeometryReply {
                depth: window.depth,
                sequence,
                length: 0,
                root: ROOT_WINDOW,
                x: if drawable == ROOT_WINDOW { 0 } else { window.x },
                y: if drawable == ROOT_WINDOW { 0 } else { window.y },
                width: window.width,
                height: window.height,
                border_width: window.border_width,
            }
        } else if let Some(pixmap) = self.pixmaps.get(&drawable) {
            GetGeometryReply {
                depth: pixmap.depth,
                sequence,
                length: 0,
                root: 0,
                x: 0,
                y: 0,
                width: pixmap.width,
                height: pixmap.height,
                border_width: 0,
            }
        } else {
            return Err(XError::bad_drawable(drawable));
        };
        self.send_reply(client, &reply);
        Ok(())
    }

    fn query_tree(&self, client: u32, sequence: u16, window: Window) -> Result<(), XError> {
        let data = self.window(window)?;
        let children = data.children.clone();
        let reply = QueryTreeReply {
            sequence,
            length: children.len() as u32,
            root: ROOT_WINDOW,
            parent: data.parent,
            children,
        };
        self.send_reply(client, &reply);
        Ok(())
    }

    fn change_property(
        &mut self,
        client: u32,
        sequence: u16,
        request: &ChangePropertyRequest<'_>,
    ) -> Result<(), XError> {
        if !matches!(request.format, 8 | 16 | 32) {
            return Err(XError::bad_value(u32::from(request.format)));
        }
        let unit = usize::from(request.format / 8);
        let expected = request.data_len as usize * unit;
        if request.data.len() < expected {
            return Err(XError::bad_length());
        }
        let data = request.data[..expected].to_vec();
        let mode = u8::from(request.mode);

        {
            let window = self.window_mut(request.window)?;
            let existing = window.properties.get_mut(&request.property);
            match mode {
                0 => {
                    // Replace：直接覆盖
                    window.properties.insert(
                        request.property,
                        Property {
                            type_: request.type_,
                            format: request.format,
                            data,
                        },
                    );
                }
                1 | 2 => {
                    // Prepend / Append：类型与格式必须与已有属性一致
                    if let Some(existing) = existing {
                        if existing.format != request.format || existing.type_ != request.type_ {
                            return Err(XError::bad_match());
                        }
                        if mode == 1 {
                            let mut combined = data;
                            combined.extend_from_slice(&existing.data);
                            existing.data = combined;
                        } else {
                            existing.data.extend_from_slice(&data);
                        }
                    } else {
                        window.properties.insert(
                            request.property,
                            Property {
                                type_: request.type_,
                                format: request.format,
                                data,
                            },
                        );
                    }
                }
                other => return Err(XError::bad_value(u32::from(other))),
            }
        }

        let _ = client;
        self.notify_property(
            request.window,
            sequence,
            request.property,
            PropertyState::NEW_VALUE,
        );
        Ok(())
    }

    fn delete_property(
        &mut self,
        sequence: u16,
        window: Window,
        property: Atom,
    ) -> Result<(), XError> {
        let removed = self.window_mut(window)?.properties.remove(&property);
        if removed.is_some() {
            self.notify_property(window, sequence, property, PropertyState::DELETE);
        }
        Ok(())
    }

    fn notify_property(
        &self,
        window: Window,
        sequence: u16,
        property: Atom,
        state: PropertyState,
    ) {
        self.deliver(window, u32::from(EventMask::PROPERTY_CHANGE), |_| {
            PropertyNotifyEvent {
                response_type: PROPERTY_NOTIFY_EVENT,
                sequence,
                window,
                atom: property,
                time: 0, // CurrentTime
                state,
            }
            .serialize()
            .to_vec()
        });
    }

    fn get_property(
        &mut self,
        client: u32,
        sequence: u16,
        request: &GetPropertyRequest,
    ) -> Result<(), XError> {
        let (type_, format, value, bytes_after, existed) = {
            let window = self.window(request.window)?;
            match window.properties.get(&request.property) {
                None => (0, 0, Vec::new(), 0, false),
                Some(property) => {
                    if request.type_ != 0 && request.type_ != property.type_ {
                        (0, 0, Vec::new(), 0, true)
                    } else {
                        let unit = usize::from(property.format / 8).max(1);
                        let total = property.data.len();
                        let start = ((request.long_offset as usize) * 4).min(total);
                        let max_bytes = if request.long_length == 0 {
                            usize::MAX
                        } else {
                            request.long_length as usize * 4
                        };
                        let end = start.saturating_add(max_bytes).min(total);
                        // 返回的数据必须是完整元素
                        let end = start + (end - start) / unit * unit;
                        let value = property.data[start..end].to_vec();
                        (property.type_, property.format, value, total - end, true)
                    }
                }
            }
        };

        if existed && request.delete {
            self.window_mut(request.window)?
                .properties
                .remove(&request.property);
            self.notify_property(
                request.window,
                sequence,
                request.property,
                PropertyState::DELETE,
            );
        }

        let value_len = if format == 0 {
            0
        } else {
            (value.len() / usize::from(format / 8)) as u32
        };
        self.send_reply(
            client,
            &GetPropertyReply {
                format,
                sequence,
                length: value.len().div_ceil(4) as u32,
                type_,
                bytes_after: bytes_after as u32,
                value_len,
                value,
            },
        );
        Ok(())
    }

    fn send_event(&self, sequence: u16, request: &SendEventRequest<'_>) -> Result<(), XError> {
        let mut event = request.event.to_vec();
        // 发送方填的序列号是它自己的；服务端要换成当前请求的序列号
        event[2..4].copy_from_slice(&sequence.to_ne_bytes());
        let mask = u32::from(request.event_mask);
        if mask != 0 {
            self.deliver(request.destination, mask, |_| event.clone());
        } else if let Ok(window) = self.window(request.destination) {
            // event_mask 为 0：发给创建该窗口的客户端（ICCCM 的"定向事件"）
            self.send(window.owner, &event);
        }
        Ok(())
    }

    fn create_pixmap(
        &mut self,
        client: u32,
        request: &CreatePixmapRequest,
    ) -> Result<(), XError> {
        self.check_new_id(client, request.pid)?;
        if request.width == 0 || request.height == 0 {
            return Err(XError::bad_value(0));
        }
        if request.depth != 1 && request.depth != SCREEN_DEPTH && request.depth != 32 {
            return Err(XError::bad_value(u32::from(request.depth)));
        }
        self.pixmaps.insert(
            request.pid,
            PixmapData {
                id: request.pid,
                depth: request.depth,
                width: request.width,
                height: request.height,
                pixels: vec![0; request.width as usize * request.height as usize],
                owner: client,
            },
        );
        Ok(())
    }

    fn create_gc(&mut self, client: u32, request: &CreateGCRequest<'_>) -> Result<(), XError> {
        self.check_new_id(client, request.cid)?;
        let (_, _, depth) = self.drawable_geometry(request.drawable)?;
        let mut gc = GcData::new(request.cid, client, depth);
        let aux = &request.value_list;
        if let Some(value) = aux.function {
            gc.function = u32::from(value);
        }
        if let Some(value) = aux.plane_mask {
            gc.plane_mask = value;
        }
        if let Some(value) = aux.foreground {
            gc.foreground = value;
        }
        if let Some(value) = aux.background {
            gc.background = Some(value);
        }
        if let Some(value) = aux.line_width {
            gc.line_width = value;
        }
        if let Some(value) = aux.line_style {
            gc.line_style = u32::from(value);
        }
        if let Some(value) = aux.fill_style {
            gc.fill_style = u32::from(value);
        }
        if let Some(value) = aux.tile {
            gc.tile = Some(value).filter(|id| *id != 0);
        }
        if let Some(value) = aux.stipple {
            gc.stipple = Some(value).filter(|id| *id != 0);
        }
        if let Some(value) = aux.font {
            gc.font = Some(value).filter(|id| *id != 0);
        }
        if let Some(value) = aux.graphics_exposures {
            gc.graphics_exposures = value != 0;
        }
        if let Some(value) = aux.clip_x_origin {
            gc.clip_x_origin = value;
        }
        if let Some(value) = aux.clip_y_origin {
            gc.clip_y_origin = value;
        }
        if let Some(value) = aux.clip_mask {
            // clip-mask 与裁剪矩形互斥：设置 mask 就清掉矩形列表
            gc.clip_mask = Some(value).filter(|id| *id != 0);
            gc.clip_rectangles.clear();
        }
        if let Some(value) = aux.dash_offset {
            gc.dash_offset = value;
        }
        if let Some(value) = aux.arc_mode {
            gc.arc_mode = u32::from(value);
        }
        self.gcs.insert(request.cid, gc);
        Ok(())
    }

    fn clear_area(&mut self, sequence: u16, request: &ClearAreaRequest) -> Result<(), XError> {
        let (background, width, height, mapped) = {
            let window = self.window(request.window)?;
            (
                window.background_pixel,
                window.width,
                window.height,
                window.mapped,
            )
        };
        let x = i32::from(request.x);
        let y = i32::from(request.y);
        // 协议规定宽/高为 0 表示"到窗口边缘"
        let clear_width = if request.width == 0 {
            i32::from(width) - x
        } else {
            i32::from(request.width)
        };
        let clear_height = if request.height == 0 {
            i32::from(height) - y
        } else {
            i32::from(request.height)
        };

        self.draw_on(request.window, |canvas| {
            canvas.fill_solid(x, y, clear_width, clear_height, background);
        })?;

        if request.exposures && mapped {
            self.deliver(request.window, u32::from(EventMask::EXPOSURE), |_| {
                ExposeEvent {
                    response_type: EXPOSE_EVENT,
                    sequence,
                    window: request.window,
                    x: clamp_u16(x),
                    y: clamp_u16(y),
                    width: clamp_u16(clear_width),
                    height: clamp_u16(clear_height),
                    count: 0,
                }
                .serialize()
                .to_vec()
            });
        }
        Ok(())
    }

    fn copy_area(&mut self, request: &CopyAreaRequest) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.dst_drawable)?.clone();
        let (source, source_width, source_height, _) =
            self.drawable_pixels(request.src_drawable)?;
        let source = source.to_vec();

        // 源坐标可能为负/越界；只处理两边都有效的区域
        let width = (i32::from(request.width))
            .min(source_width as i32 - i32::from(request.src_x))
            .max(0) as u16;
        let height = (i32::from(request.height))
            .min(source_height as i32 - i32::from(request.src_y))
            .max(0) as u16;
        if width == 0 || height == 0 {
            return Ok(());
        }

        self.draw_with_gc(request.dst_drawable, &gc, |canvas| {
            draw::copy_area(
                canvas,
                &source,
                source_width,
                i32::from(request.src_x),
                i32::from(request.src_y),
                i32::from(request.dst_x),
                i32::from(request.dst_y),
                width,
                height,
            );
        })?;
        Ok(())
    }

    fn poly_point(&mut self, request: &PolyPointRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let points = absolute_points(&request.points, u8::from(request.coordinate_mode) == 1);
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            for (x, y) in points {
                canvas.paint(x, y, gc.foreground);
            }
        })?;
        Ok(())
    }

    fn poly_line(&mut self, request: &PolyLineRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let points = absolute_points(&request.points, u8::from(request.coordinate_mode) == 1);
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            canvas.polyline(&points);
        })?;
        Ok(())
    }

    fn poly_segment(&mut self, request: &PolySegmentRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let segments: Vec<(i32, i32, i32, i32)> = request
            .segments
            .iter()
            .map(|segment| {
                (
                    i32::from(segment.x1),
                    i32::from(segment.y1),
                    i32::from(segment.x2),
                    i32::from(segment.y2),
                )
            })
            .collect();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            for (x1, y1, x2, y2) in segments {
                canvas.line(x1, y1, x2, y2);
            }
        })?;
        Ok(())
    }

    fn poly_rectangle(&mut self, request: &PolyRectangleRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let rectangles = request.rectangles.to_vec();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            for rectangle in rectangles {
                canvas.stroke_rect(
                    i32::from(rectangle.x),
                    i32::from(rectangle.y),
                    i32::from(rectangle.width),
                    i32::from(rectangle.height),
                );
            }
        })?;
        Ok(())
    }

    fn poly_fill_rectangle(
        &mut self,
        request: &PolyFillRectangleRequest<'_>,
    ) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let rectangles = request.rectangles.to_vec();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            for rectangle in rectangles {
                canvas.fill_rect(
                    i32::from(rectangle.x),
                    i32::from(rectangle.y),
                    i32::from(rectangle.width),
                    i32::from(rectangle.height),
                );
            }
        })?;
        Ok(())
    }

    fn poly_arc(&mut self, request: &PolyArcRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let arcs = request.arcs.to_vec();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            for arc in &arcs {
                canvas.arc(arc);
            }
        })?;
        Ok(())
    }

    fn poly_fill_arc(&mut self, request: &PolyFillArcRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let arcs = request.arcs.to_vec();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            for arc in &arcs {
                canvas.fill_arc(arc);
            }
        })?;
        Ok(())
    }

    fn fill_poly(&mut self, request: &FillPolyRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let points = absolute_points(&request.points, u8::from(request.coordinate_mode) == 1);
        let shape = request.shape;
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            canvas.fill_polygon(&points, shape);
        })?;
        Ok(())
    }

    fn put_image(&mut self, request: &PutImageRequest<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let (_, _, depth) = self.drawable_geometry(request.drawable)?;
        let format = u8::from(request.format);
        let data = request.data.to_vec();
        let width = request.width;
        let height = request.height;
        let dst_x = i32::from(request.dst_x);
        let dst_y = i32::from(request.dst_y);
        let mut bad_length = false;

        self.draw_with_gc(request.drawable, &gc, |canvas| {
            match format {
                // ZPixmap：每个像素 4 字节（24/32 位深）
                2 if depth != 1 => {
                    if !draw::put_zpixmap(canvas, dst_x, dst_y, width, height, &data) {
                        bad_length = true;
                    }
                }
                // XYBitmap / XYPixmap：每像素 1 位。写进 1 位深的 pixmap（stipple、
                // tile、cursor 位图都是这条路），或用 GC 的前景/背景色画到彩色目标上。
                _ => {
                    // 位图一行按 32 位补齐（setup 里声明的 bitmap_format_scanline_pad）
                    let stride_bits = usize::from(width).div_ceil(32) * 32;
                    let (foreground, background) = if depth == 1 {
                        (1, None)
                    } else {
                        (gc.foreground, gc.background)
                    };
                    if !draw::put_bitmap(
                        canvas,
                        dst_x,
                        dst_y,
                        width,
                        height,
                        stride_bits,
                        &data,
                        foreground,
                        background,
                    ) {
                        bad_length = true;
                    }
                }
            }
        })?;
        if bad_length {
            return Err(XError::bad_length());
        }
        Ok(())
    }

    fn image_text8(&mut self, request: &ImageText8Request<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let string = request.string.to_vec();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            canvas.text8(i32::from(request.x), i32::from(request.y), &string);
        })?;
        Ok(())
    }

    fn image_text16(&mut self, request: &ImageText16Request<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let chars: Vec<u16> = request
            .string
            .iter()
            .map(|char2b| char2b_to_u16(*char2b))
            .collect();
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            canvas.text16(i32::from(request.x), i32::from(request.y), &chars);
        })?;
        Ok(())
    }

    fn poly_text8(&mut self, request: &PolyText8Request<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let items = parse_text_items(&request.items, false);
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            let mut pen = i32::from(request.x);
            for item in items {
                let chars: Vec<u16> = item.chars.iter().map(|byte| u16::from(*byte)).collect();
                pen = canvas.text16(pen, i32::from(request.y), &chars);
                pen += item.delta;
            }
        })?;
        Ok(())
    }

    fn poly_text16(&mut self, request: &PolyText16Request<'_>) -> Result<(), XError> {
        let gc = self.gc_for(request.gc, request.drawable)?.clone();
        let items = parse_text_items(&request.items, true);
        self.draw_with_gc(request.drawable, &gc, move |canvas| {
            let mut pen = i32::from(request.x);
            for item in items {
                pen = canvas.text16(pen, i32::from(request.y), &item.chars);
                pen += item.delta;
            }
        })?;
        Ok(())
    }

    // ---- 字体 ----

    fn open_font(&mut self, client: u32, request: &OpenFontRequest<'_>) -> Result<(), XError> {
        self.check_new_id(client, request.fid)?;
        // 任何名字都接受并映射到内置字体：客户端拿到 BadName 往往直接退出，
        // 而"字体度量一致"比"名字精确"对可用性更重要。
        let name = String::from_utf8_lossy(&request.name).into_owned();
        self.fonts.insert(
            request.fid,
            FontData {
                id: request.fid,
                name,
                owner: client,
            },
        );
        Ok(())
    }

    /// `QueryFont` / `QueryTextExtents` 的 font 参数可以是字体 ID，也可以是 GC。
    fn resolve_font(&self, fontable: Fontable) -> Result<Font, XError> {
        if self.fonts.contains_key(&fontable) {
            return Ok(fontable);
        }
        if let Some(gc) = self.gcs.get(&fontable) {
            return gc.font.ok_or_else(|| XError::bad_font(fontable));
        }
        Err(XError::bad_font(fontable))
    }

    fn query_font(
        &self,
        client: u32,
        sequence: u16,
        fontable: Fontable,
    ) -> Result<(), XError> {
        let font_id = self.resolve_font(fontable)?;
        let properties = self.font_properties(font_id);
        let char_infos: Vec<Charinfo> = (0u16..=255).map(font::charinfo).collect();
        // QueryFont 的固定部分是 60 字节（比通用的 32 字节多 28），而 length 字段按
        // 协议数的是"32 字节之后"的全部 4 字节单元——**必须把那 28 字节算进去**。
        // 少算会让严格按 length 定位的客户端（x11rb 等）把变长部分读歪。
        let length = (28 + properties.len() * 8 + char_infos.len() * 12) / 4;
        self.send_reply(
            client,
            &QueryFontReply {
                sequence,
                length: length as u32,
                min_bounds: font::min_bounds(),
                max_bounds: font::max_bounds(),
                min_char_or_byte2: u16::from(font::MIN_CHAR as u8),
                max_char_or_byte2: u16::from(font::MAX_CHAR as u8),
                default_char: font::DEFAULT_CHAR,
                draw_direction: FontDraw::LEFT_TO_RIGHT,
                min_byte1: 0,
                max_byte1: 0,
                all_chars_exist: true,
                font_ascent: font::ASCENT,
                font_descent: font::DESCENT,
                properties,
                char_infos,
            },
        );
        Ok(())
    }

    /// 字体的属性表。客户端靠它判断字体是否为等宽、字号多大（xterm 用
    /// `MIN_SPACE` / `MAX_SPACE` 决定字符单元宽度）。
    fn font_properties(&self, font_id: Font) -> Vec<Fontprop> {
        let atom = |name: &str| self.atom_ids.get(name).copied().unwrap_or(0);
        let width = u32::from(font::CHAR_WIDTH.unsigned_abs());
        let height = u32::from(font::CELL_HEIGHT.unsigned_abs());
        let mut properties = vec![
            Fontprop { name: atom("FONT"), value: font_id },
            Fontprop { name: atom("DEFAULT_CHAR"), value: u32::from(font::DEFAULT_CHAR) },
            Fontprop { name: atom("MIN_SPACE"), value: width },
            Fontprop { name: atom("NORM_SPACE"), value: width },
            Fontprop { name: atom("MAX_SPACE"), value: width },
            Fontprop { name: atom("END_SPACE"), value: width },
            Fontprop { name: atom("PIXEL_SIZE"), value: height },
            Fontprop { name: atom("POINT_SIZE"), value: height * 10 },
            Fontprop { name: atom("RESOLUTION_X"), value: 96 },
            Fontprop { name: atom("RESOLUTION_Y"), value: 96 },
            Fontprop { name: atom("SPACING"), value: 1 }, // 1 = monospace
            Fontprop { name: atom("X_HEIGHT"), value: u32::from(font::ASCENT.unsigned_abs()) - 3 },
            Fontprop { name: atom("QUAD_WIDTH"), value: width },
            Fontprop { name: atom("WEIGHT"), value: 100 }, // 100 = medium
        ];
        // atom 缺失（理论上不会）时不要发 name=0 的属性，客户端会当成 None
        properties.retain(|property| property.name != 0);
        properties
    }

    fn query_text_extents(
        &self,
        client: u32,
        sequence: u16,
        request: &QueryTextExtentsRequest<'_>,
    ) -> Result<(), XError> {
        self.resolve_font(request.font)?;
        // `TextWidth` 只算到最后一个字符的起点，所以要少一个字符宽
        let count = request.string.len().saturating_sub(1);
        let width = font::text_width(count);
        self.send_reply(
            client,
            &QueryTextExtentsReply {
                draw_direction: FontDraw::LEFT_TO_RIGHT,
                sequence,
                length: 0,
                font_ascent: font::ASCENT,
                font_descent: font::DESCENT,
                overall_ascent: font::ASCENT,
                overall_descent: font::DESCENT,
                overall_width: width,
                overall_left: 0,
                overall_right: width,
            },
        );
        Ok(())
    }

    fn list_fonts(
        &self,
        client: u32,
        sequence: u16,
        request: &ListFontsRequest<'_>,
    ) -> Result<(), XError> {
        let pattern = String::from_utf8_lossy(&request.pattern).into_owned();
        let names: Vec<Str> = matching_font_names(&pattern, request.max_names)
            .into_iter()
            .map(|name| Str { name: name.into_bytes() })
            .collect();
        let length: usize = names.iter().map(|name| padded4(name.name.len())).sum();
        self.send_reply(
            client,
            &ListFontsReply {
                sequence,
                length: (length / 4) as u32,
                names,
            },
        );
        Ok(())
    }

    /// `ListFontsWithInfo` 是"一个请求、多个回复"：每个匹配的字体回一条 `FontInfo`，
    /// 最后用一条名字为空的回复收尾。客户端（比如 Xlib 的 `XListFontsWithInfo`）
    /// 靠这个空名字判断列表结束，少发会导致它一直等下去。
    fn list_fonts_with_info(
        &self,
        client: u32,
        sequence: u16,
        request: &ListFontsWithInfoRequest<'_>,
    ) -> Result<(), XError> {
        let pattern = String::from_utf8_lossy(&request.pattern).into_owned();
        let names = matching_font_names(&pattern, request.max_names);
        let properties = self.font_properties(0);
        for name in &names {
            // FontInfo 的固定部分同样是 60 字节：length 要算上多出来的 28 字节
            let length = 28 + properties.len() * 8 + padded4(name.len());
            self.send_reply(
                client,
                &ListFontsWithInfoReply {
                    sequence,
                    length: (length / 4) as u32,
                    min_bounds: font::min_bounds(),
                    max_bounds: font::max_bounds(),
                    min_char_or_byte2: u16::from(font::MIN_CHAR as u8),
                    max_char_or_byte2: u16::from(font::MAX_CHAR as u8),
                    default_char: font::DEFAULT_CHAR,
                    draw_direction: FontDraw::LEFT_TO_RIGHT,
                    min_byte1: 0,
                    max_byte1: 0,
                    all_chars_exist: true,
                    font_ascent: font::ASCENT,
                    font_descent: font::DESCENT,
                    replies_hint: names.len() as u32,
                    properties: properties.clone(),
                    name: name.as_bytes().to_vec(),
                },
            );
        }
        // 结束标记：名字为空、没有属性。
        //
        // length 不能写 0：FontInfo 的固定部分是 60 字节，按协议 length 数的是
        // "超出 32 字节通用回复头"的部分，所以光是固定部分就有 7 个 4 字节单元。
        // 写 0 会让按 length 定位的客户端以为回复只有 32 字节，把后面的流读歪。
        self.send_reply(
            client,
            &ListFontsWithInfoReply {
                sequence,
                length: (60 - 32) / 4,
                min_bounds: font::min_bounds(),
                max_bounds: font::max_bounds(),
                min_char_or_byte2: 0,
                max_char_or_byte2: 0,
                default_char: 0,
                draw_direction: FontDraw::LEFT_TO_RIGHT,
                min_byte1: 0,
                max_byte1: 0,
                all_chars_exist: false,
                font_ascent: 0,
                font_descent: 0,
                replies_hint: 0,
                properties: Vec::new(),
                name: Vec::new(),
            },
        );
        Ok(())
    }

    fn get_image(
        &self,
        client: u32,
        sequence: u16,
        request: &GetImageRequest,
    ) -> Result<(), XError> {
        if u8::from(request.format) != u8::from(ImageFormat::Z_PIXMAP) {
            return Err(XError::bad_match());
        }
        let (pixels, width, height, depth) = self.drawable_pixels(request.drawable)?;
        // 1 位深的可绘制对象（位图）按位打包返回，其余按 4 字节像素
        let data = if depth == 1 {
            draw::get_bitmap(
                pixels,
                width,
                height,
                i32::from(request.x),
                i32::from(request.y),
                request.width,
                request.height,
            )
        } else {
            draw::get_zpixmap(
                pixels,
                width,
                height,
                i32::from(request.x),
                i32::from(request.y),
                request.width,
                request.height,
            )
        }
        .ok_or_else(XError::bad_match)?;
        let visual = if self.windows.contains_key(&request.drawable) {
            ROOT_VISUAL
        } else {
            0
        };
        self.send_reply(
            client,
            &GetImageReply {
                depth,
                sequence,
                visual,
                data,
            },
        );
        Ok(())
    }
}

/// 把相对坐标的点列表按 `CoordinateMode` 展开成绝对坐标。
fn absolute_points(points: &[Point], previous: bool) -> Vec<(i32, i32)> {
    if !previous {
        return points
            .iter()
            .map(|point| (i32::from(point.x), i32::from(point.y)))
            .collect();
    }
    let mut last = (0i32, 0i32);
    let mut absolute = Vec::with_capacity(points.len());
    for point in points {
        last = (last.0 + i32::from(point.x), last.1 + i32::from(point.y));
        absolute.push(last);
    }
    absolute
}

/// `PolyText` 里的一个文字项。
struct TextItem {
    chars: Vec<u16>,
    /// 画完这段文字后笔位置的额外位移。
    delta: i32,
}

/// 解析 `PolyText8` / `PolyText16` 的 item 列表。
///
/// 线格式（X11 协议）：每项第一个字节是长度 `n`。
/// - `n == 255`：字体切换项，第二个字节是字体号，整项 4 字节；客户端在换字体，
///   我们只有一套字体，忽略但必须跳过，否则后面的偏移会全错；
/// - 否则：`n` 个字符 + 1 字节 `delta`，整项补齐到 4 字节。
fn parse_text_items(bytes: &[u8], wide: bool) -> Vec<TextItem> {
    let mut items = Vec::new();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let length = usize::from(bytes[offset]);
        if length == 255 {
            offset += 4;
            continue;
        }
        let char_bytes = if wide { length * 2 } else { length };
        let start = offset + 1;
        let end = start + char_bytes;
        if end + 1 > bytes.len() {
            break;
        }
        let chars = if wide {
            bytes[start..end]
                .chunks_exact(2)
                .map(|pair| u16::from(pair[0]) | (u16::from(pair[1]) << 8))
                .collect()
        } else {
            bytes[start..end].iter().map(|byte| u16::from(*byte)).collect()
        };
        // delta 是 i8：负数表示向左移，常见于连字/回退
        let delta = i32::from(bytes[end] as i8);
        items.push(TextItem { chars, delta });
        offset += padded4(char_bytes + 2);
    }
    items
}

/// `Char2b` 是一个 16 位字符，两个字节分开存放（byte1 高位）。
fn char2b_to_u16(char2b: Char2b) -> u16 {
    (u16::from(char2b.byte1) << 8) | u16::from(char2b.byte2)
}

/// 按 X11 的通配模式从内置字体名表里挑出最多 `max_names` 个名字。
fn matching_font_names(pattern: &str, max_names: u16) -> Vec<String> {
    let limit = if max_names == 0 { usize::MAX } else { usize::from(max_names) };
    font::FONT_NAMES
        .iter()
        .filter(|name| font::matches_pattern(name, pattern))
        .take(limit)
        .map(|name| (*name).to_string())
        .collect()
}
