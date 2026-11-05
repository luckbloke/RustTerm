# 自研进程内 X server 设计文档

> 目标：RustTerm 自带一个纯 Rust 的 X11 服务端，取代"检测并启动 VcXsrv / Xming"的方案。
> 状态：设计已定稿，按里程碑实施中（见文末进度表）。

## 1. 为什么要自研

现状（`src-tauri/src/xserver.rs`）是：找已安装的 VcXsrv / Xming → 挑一个空闲 display →
用 `-ac` 起进程 → 探测 X11 握手 → 往远端 shell 写 `export DISPLAY=127.0.0.1:N.0`。

三个问题：

1. **依赖用户预装**第三方 X server，没装就整条链路不可用（错误码 `xserver-not-found`）。
2. **架构上不成立**：写进远端的 `DISPLAY=127.0.0.1:N.0` 指向的是**远端自己的 loopback**。
   只有远端能回连到客户端 `127.0.0.1:6000+N` 的场景（部分 WSL / 本机）才碰巧能用；
   真正的远程主机必须走 SSH X11 转发（`x11-req` + `x11` 通道），而 `ssh.rs` 里目前
   完全没有这部分（没有 `request_x11`、没有 `channel_open_x11`），也没有配反向隧道。
3. 进程外 X server 无法与应用内状态（标签、DPI、剪贴板、缩放、主题）打通，窗口和剪贴板
   只能靠 VcXsrv 自己的行为。

自研之后：X 服务端就在进程内，客户端连接可以**直接从 SSH 的 `x11` 通道灌进来**，不需要
TCP 端口、不需要 `-ac`、不需要反向隧道；画面、输入、剪贴板都由我们自己掌控。

## 2. 非目标（明确不做，避免范围失控）

- **GLX / 硬件 OpenGL**：不做。需要 GL 的程序会看到扩展缺失，走软件渲染或直接报错。
- DRI3 / Present / Vulkan：不做。
- Xinerama / RandR 多屏：暂不做，先单屏；RandR 只报告一个 CRTC。
- XIM（X 输入法）：先不做，中文输入走"系统输入法 → 我们翻译成 X 事件"的近似方案，后续再评估。
- 跨平台：先只保证 Windows 客户端侧；服务端本身与平台无关。

## 3. 架构

```
SSH 会话（russh）
  │  x11-req（auth cookie / screen）
  │  ← sshd 把 DISPLAY=localhost:10.0 写进远端 shell 环境
  │  ← 每个 X 连接是一条 x11 通道（ChannelMsg::X11Request 给出 originator）
  ▼
xsrv::Transport ──字节流（AsyncRead/AsyncWrite）──► xsrv::Server
                                                    ├── Connection（每客户端一份）
                                                    ├── Core 状态：资源表 / atoms / 窗口 / pixmap / GC / 字体 / 事件队列
                                                    ├── Extensions：BIG-REQUESTS、XC-MISC、MIT-SHM、XTEST、XFIXES、SHAPE、Composite、Damage、RENDER
                                                    └── Screen 帧缓冲（无窗口系统依赖，纯 RGBA/BGRA 像素）
                                                             ▲
                        Tauri 前端 canvas ◄──帧通道── xsrv::Viewer（合成 + 缩放 + DPI）
                                                             ▲
                        键盘 / 鼠标 / 滚轮 ────────────────┘（翻译成 X 事件）
                        剪贴板（arboard）◄──► selections（CLIPBOARD / PRIMARY）
```

要点：

- **传输与协议解耦**：`Transport` 只提供字节流。SSH `x11` 通道是生产路径；同时保留一个
  `127.0.0.1:6000+N` 的 TCP 监听，只为本地调试（能直接 `DISPLAY=127.0.0.1:N.0` 起
  本机 X 客户端），生产路径不依赖它。
- **渲染与协议解耦**：服务端只维护像素缓冲和"哪个窗口在哪个矩形"，合成、缩放、光标、
  帧率控制交给 `Viewer`；前端复用 `remote-desktop.ts` 已有的帧通道与 canvas 渲染路径
  （VNC / RDP / SPICE 已经跑通这条链路）。
- **回退开关**：在自研服务端达到"GTK/Qt 可用"之前，设置里保留"使用外部 X server
  （VcXsrv / Xming）"开关，默认仍是外部，自研上线后切换默认值。

## 4. 复用与自研的边界

线格式不自己写。`x11rb-protocol`（纯 Rust，无 C 依赖，本机已在 `Cargo.lock` 中，随
`arboard` 下载过）提供：

| 复用 | 说明 |
|---|---|
| `x11rb_protocol::protocol::xproto::*Request` + `Request::parse` | 请求解码（含长度校验、错误码） |
| `Serialize`（replies / `Event`） | 回复与事件编码 |
| `x11rb_protocol::id_allocator::IdAllocator` | X 资源 ID 分配（含 base/mask） |
| `x11rb_protocol::xauth` | 认证（MIT-MAGIC-COOKIE-1）解析 |
| `x11rb_protocol::packet_reader` | 分帧 |

自研的是**语义**：资源生命周期、窗口/绘制/事件规则、扩展行为、合成与输入。
这跟"用 serde 不算自己写 JSON 解析器"是同一件事；如果后续发现某个扩展 x11rb 没定义，
再按协议规范手写那一小块编解码。

## 5. 里程碑与验收

每个里程碑都以"某个真实 X 客户端能跑起来"为验收标准，而不是"代码写完了"。

| # | 内容 | 验收 |
|---|---|---|
| M0 | 模块骨架 + `Transport` 抽象 + TCP 调试监听 + setup 握手（认证、screen/format 描述）+ 请求循环骨架 | `x11rb` 客户端能连上并完成 setup；单元测试覆盖握手字节 |
| M1 | 核心语义：atoms/properties、window/pixmap/GC/colormap、CreateWindow/MapWindow/ConfigureWindow/GetGeometry/QueryTree、Expose/Configure/Map 事件、错误回复 | 用 `x11rb` 写测试客户端建窗、画点、`GetImage` 读回像素 |
| M2 | 绘制：PutImage/GetImage/CopyArea/ClearArea/PolyFillRectangle/PolyLine/PolyPoint、ImageText8（core 字体最小集）、CreateGC 属性 | 本机起 `xeyes` / `xclock` / `xterm` 能正常显示与刷新 |
| M3 | 扩展第一梯队：BIG-REQUESTS、XC-MISC、MIT-SHM（不可用则回退 PutImage）、XTEST、XFIXES、SHAPE、Composite、Damage | GTK3 小程序（`zenity`、`xcalc`）可交互 |
| M4 | RENDER：Pictures、Glyphs、Composite、FillRectangles、Trapezoids、图片格式（ARGB32/A8） | GTK3 / Qt5 的文字、图标、半透明正常 |
| M5 | 输入与剪贴板：键盘映射（最小 XKB：QWERTY + 修饰键 + keycode↔keysym）、指针、焦点、grab；selections ↔ Windows 剪贴板 | 在 X 应用里打字、复制粘贴文本到 Windows 剪贴板（双向） |
| M6 | 显示与窗口管理：合成进 Tauri canvas、窗口叠放/焦点、缩放与 DPI、最小 ICCCM/EWMH（WM 角色） | 多窗口应用（`xterm` + `xcalc` 同时开）可切换、可拖动 |
| M7 | SSH 传输：`request_x11` + `channel_open_x11` 接入，x11 通道字节流直接喂给服务端；`DISPLAY` 交给 sshd | 连真实 Linux 主机，远端 `xeyes` 显示在 RustTerm 窗口里 |
| M8 | 兼容性加固：应用探测的扩展补齐、性能（PutImage 批量、脏矩形、帧差分）、压力与模糊测试 | 常见工具（`xterm`、`xclock`、`xcalc`、`zenity`、`gimp` 启动不崩） |

依赖顺序：M0 → M1 → M2 为主线；M3/M4 决定"能不能跑现代 toolkit"，M5/M6 决定"能不能用"，
M7 是生产路径，M8 是长期投入。

## 6. 测试策略

- **本地环回**：`x11rb` 写一个测试客户端（建窗、绘制、读回、断言），随 `cargo test` 跑；
  协议解析层加模糊测试（随机字节不 panic、不死循环）。
- **真实客户端**：Windows 侧先跑纯 X 客户端（`xeyes` 等，需要 Windows 版 X 客户端二进制，
  或经 WSL 转发）；主战场是 M7 之后连 Linux 主机跑各类应用。
- **回归清单**：把"跑通哪些应用"写成清单（`docs/x11-apps.md`），每次改协议层都过一遍。
- **不引入 CI 假绿灯**：没有真实客户端跑通的里程碑不算完成。

## 7. 风险

| 风险 | 影响 | 应对 |
|---|---|---|
| toolkit 探测的扩展非常多 | 应用起不来 | 扩展缺失时按协议返回"不支持"，让应用走降级路径；优先补高频扩展 |
| XKB / 输入法 | 键位不对、中文打不进去 | 先做固定 QWERTY + 常用修饰键映射，输入法后置 |
| PutImage 数据量大（滚动、图片） | 经 SSH 卡顿 | 脏矩形 + 帧差分 + 后续评估 zlib/JPEG 压缩与 MIT-SHM 本地路径 |
| 无 WM 时部分应用行为怪异 | 焦点/图标不显示 | 内置最小 WM 语义（ICCCM 的 WM_STATE / WM_PROTOCOLS / _NET_* 子集） |
| 工作量（数周级） | 长期占用 | 里程碑独立可验收；M7 之前保留 VcXsrv 回退，不让用户功能倒退 |

## 8. 进度

- [x] M0 骨架与握手
- [x] M1 核心语义
- [x] M2 绘制（含核心字体）
- [ ] M3 扩展第一梯队
- [ ] M4 RENDER
- [~] M5 输入与剪贴板（输入已完成，剪贴板未做）
- [~] M6 显示与窗口管理（显示已完成，缩放/DPI 与最小 WM 未做）
- [x] M7 SSH 传输（`request_x11` + `x11` 通道 → 内建服务端 / 外部程序）
- [ ] M8 兼容性与性能

### 已接进应用（M5/M6 精简版 + M7）

自研服务端不再是"只有代码没有入口"的模块，X 服务默认就走它：

| 层 | 文件 | 内容 |
|---|---|---|
| 宿主 | `xsrv/host.rs` | 扫描空闲 display、在 `127.0.0.1:6000+N` 监听、accept 循环、注入输入；`serve_channel` 接 SSH `x11` 通道 |
| 传输 | `ssh.rs` / `hostkey.rs` | `request_x11` + `server_channel_open_x11`，通道经 mpsc 交给 X server 或外部程序 |
| 显示 | `xsrv/viewer.rs` | 按 `frame_seq` 变化导出帧、逐行求脏矩形、JPEG 编码、推 Tauri 通道 |
| 输入 | `xsrv/input.rs` | Xorg keycode 键位表、keysym→keycode 反查、焦点/指针状态、事件传播 |
| 协议补充 | `xsrv/request.rs` | `SetInputFocus` / `QueryPointer` / 真实 `GetKeyboardMapping` / `QueryKeymap` |
| 命令层 | `src-tauri/src/lib.rs` | `xserver_start`（默认内建，失败回退外部）、`xserver_backend`、`x11_attach_viewer`、`x11_send_input`、`x11_screen_size` |
| 前端 | `src/remote-desktop.ts` / `src/main.ts` | `connectX11()` 复用既有 canvas 帧通道；键鼠按 16ms 合批注入；「X 屏幕」标签 |

几条实现上的取舍：

- **输入用 keysym 而不是 scancode**。浏览器给出的 `e.key` 已按系统布局翻译过字符，
  服务端用 `KEYMAP` 反查 keycode 并按需要置 ShiftMask；用 PC scancode 近似会在
  Home 与 KP_7（同为 0x47）、方向键与数字键盘上直接撞车。
- **帧按需发送**。`compose()` 自增 `frame_seq`，帧泵只有序号变化才编码，
  X 应用空闲时 CPU 占用为 0；变化面积小于屏幕 60% 时只发脏矩形。
- **点击即聚焦**。没有窗口管理器时若不做这件事，应用能画但永远收不到键盘。
  真实 toolkit 随后还会自己调 `SetInputFocus`，这条请求此前是 BadRequest，现在落实了。
- **回退开关**：`xserver_start` 接受 `preferExternal`。前端把用户选择存在
  localStorage 的 `x11Backend`（`internal` / `external`）。内建启动失败会自动回退。

### 尚未打通的（验收会卡在这里）

- 扩展（M3）：`QueryExtension` 全部回 present=false。纯核心协议的客户端（`xeyes`、
  `xclock`、`xcalc`）可以跑；GTK/Qt 现代 toolkit 会因缺 MIT-SHM / XFIXES / SHAPE
  直接退出或降级得很厉害。
- RENDER（M4）：GTK3 的文字与图标走 RENDER，缺了会显示成空白。

### SSH X11 转发（M7）

连接时勾选 X11 后，`ssh.rs` 在 `request_shell` 之前发送 `x11-req`，sshd 会给远端
设置 `DISPLAY=localhost:10.0` 并把每个 X 客户端反向打开成一条 `x11` 通道：

- `hostkey.rs` 的 `server_channel_open_x11` 接受通道，交给 `x11_sink`；
- 内建后端：通道字节流直接进 `xsrv::HostServer::serve_channel`，与 TCP 连接共用
  同一个客户端编号计数器，资源 ID 不会重叠；
- 外部后端（VcXsrv / Xming）：通道字节流原样转发到 `127.0.0.1:6000+N`；
- 前端在连接成功后按 `ssh:x11` 事件决定是否自动打开 X 屏幕标签（外部后端只提示）。

`x11-req` 的回复有三种结论，都必须报给前端（**"没等到回复"不能当成功**——
那正是"远端 DISPLAY 是空的、界面上却什么都没有"的来源）：

| 结论 | 含义 | 状态栏 |
|---|---|---|
| `accepted` | sshd 接了，远端有它设置的 DISPLAY | 无额外提示，直接开 X 画面 |
| `rejected` | sshd 明确拒绝（`X11Forwarding no` / 缺 `xauth` / authorized_keys 限制） | 提示原因 |
| `timeout` | 服务端不认这条请求，不回 Success 也不回 Failure | 提示原因 |

#### 兼容模式（sshd 没接住 x11-req 时）

被拒绝或没有回复时，远端不会有 DISPLAY。此时退回**反向端口转发**：
`tcpip_forward("127.0.0.1", 0)` 让远端挑一个空闲端口（回传的实际端口减 6000 就是
display 编号），`forwarded-tcpip` 通道与 `x11` 通道走同一个 `x11_sink` 进 X server，
再往远端 shell 写一条：

```
export DISPLAY=localhost:<port-6000>.0
```

这条路不需要 `xauth`，也不依赖服务端的 `X11Forwarding`，只要求远端
`AllowTcpForwarding yes`（默认开）。真实远程主机也能用。

`setup_x11`（X 服务按钮里"是否为当前会话设置 DISPLAY"）走的就是这一套：
会话带 X11 转发时申请反向端口并写 `localhost:<port-6000>.0`；会话没开转发
（反向通道没有去处）时才退回旧的 `127.0.0.1:N.0` —— 那种写法指向**远端自己的
loopback**，只在 WSL / 本机这类"客户端与远端同机"的场景才成立。

另外：X 服务在跑时，新建会话的「启用 X11 转发」默认勾上（MobaXterm 的默认行为），
用户仍然可以在连接前取消。这样"开了 X 服务 → SSH 连上去"不会得到一个 DISPLAY
为空的会话。

### 已实现清单（M0–M2）

代码在 `src-tauri/src/xsrv/`：

| 文件 | 内容 |
|---|---|
| `handshake.rs` | setup 握手（字节序检查、认证字段解析、单屏 24 位真彩描述） |
| `server.rs` | 连接生命周期、请求分帧、每连接 writer 任务、调试用 TCP 监听 |
| `state.rs` | 资源表（窗口/pixmap/GC/colormap/字体）、atom 表、窗口树、屏幕合成 |
| `request.rs` | 核心请求分发与语义 |
| `draw.rs` | 绘制语义：GX、plane mask、裁剪、填充样式、线宽/虚线、文字 |
| `raster.rs` | 圆弧与多边形的扫描转换（纯几何，可单测） |
| `font.rs` / `font_data.rs` | 内置 7x14 等宽点阵字体与字体度量 |
| `error.rs` | 错误帧编码 |
| `misc.rs` | 颜色/光标/抓取/选择区/参数查询（Xt/Xaw 程序启动必经，缺一条就 BadRequest） |

请求覆盖：

- 窗口：Create/Destroy/DestroySubwindows/Map/MapSubwindows/Unmap/UnmapSubwindows/
  Configure/ChangeWindowAttributes/GetWindowAttributes/GetGeometry/QueryTree
- 绘制：ClearArea/CopyArea/PolyPoint/PolyLine/PolySegment/PolyRectangle/PolyFillRectangle/
  PolyArc/PolyFillArc/FillPoly/PutImage（ZPixmap 与 1 位位图）/GetImage
- 文字：ImageText8/ImageText16/PolyText8/PolyText16
- 字体：OpenFont/CloseFont/QueryFont/QueryTextExtents/ListFonts/ListFontsWithInfo/
  SetFontPath/GetFontPath
- 资源：CreatePixmap/FreePixmap/CreateGC/ChangeGC/CopyGC/SetDashes/SetClipRectangles/
  FreeGC/CreateColormap/FreeColormap/AllocColor/InstallColormap/UninstallColormap/
  ListInstalledColormaps/CopyColormapAndFree
- 属性与事件：InternAtom/GetAtomName/ChangeProperty/DeleteProperty/GetProperty/
  ListProperties/SendEvent（含 PropertyNotify）
- 其它：QueryExtension/ListExtensions/GetInputFocus/GetKeyboardMapping/QueryKeymap/NoOperation
- 颜色：LookupColor/AllocNamedColor/QueryColors/StoreColors/StoreNamedColor/FreeColors
  （内建颜色名表见 `xsrv/misc.rs`；TrueColor 上 AllocColorCells/AllocColorPlanes 回 BadMatch）
- 光标：CreateCursor/CreateGlyphCursor/FreeCursor/RecolorCursor/QueryBestSize
  （只记账不渲染）
- 抓取：GrabPointer/GrabKeyboard 回 Success，Ungrab*/GrabButton/GrabKey/AllowEvents/
  GrabServer/UngrabServer 接受但不冻结事件流
- 选择区：SetSelectionOwner/GetSelectionOwner（只记属主）/ConvertSelection
  （回 property=None 的 SelectionNotify，先让请求方拿到确定结果）
- 坐标与指针：TranslateCoordinates/WarpPointer/GetMotionEvents（空列表）
- 参数查询：GetKeyboardControl/GetPointerControl/GetScreenSaver/GetPointerMapping/
  GetModifierMapping（+ 对应的 Set*，回 Success）/ListHosts/ChangeSaveSet/
  CirculateWindow/Bell/SetScreenSaver/ForceScreenSaver

> **还没实现**：ReparentWindow（只有 WM 需要）、CopyPlane、运动历史。
> 未实现的请求一律回 BadRequest —— 客户端表现为
> `X Error of failed request: BadRequest (invalid request code or no such operation)`
> 并多半直接退出，所以每接一个真实程序都要回来补这张表。

### 回复长度字段的坑（踩过一次）

X11 的 `length` 字段数的是**超出 32 字节通用回复头**的 4 字节单元数，
而不是"超出该回复自己的固定部分"。`QueryFont` 与 `ListFontsWithInfo` 的
`FontInfo` 固定部分是 **60** 字节，所以：

```
length = (60 - 32 + 变长字节数) / 4 = 7 + 变长字节数 / 4
```

- `QueryFont`：`7 + (属性数 × 8 + 字符信息数 × 12) / 4`
- `FontInfo`：`7 + (属性数 × 8 + 名字补齐后长度) / 4`
- 结束标记（空名字、无属性）：`7`，**不能写 0**

写小了会让严格按 `length` 定位的客户端（x11rb 等）把变长部分读歪；
Xlib 因为按"属性数 / 字符数"读，反而看不出来——所以这个坑只在
非 Xlib 客户端或单测里暴露。

输入（M5 精简版）：`GetKeyboardMapping`（US 布局，keysyms_per_keycode=2）、
`QueryKeymap`、`GetInputFocus` / `SetInputFocus`、`QueryPointer`；注入侧支持
`MotionNotify` / `ButtonPress` / `ButtonRelease` / `KeyPress` / `KeyRelease` /
`EnterNotify` / `LeaveNotify` / `FocusIn` / `FocusOut`，事件按协议向祖先传播，
遇到 `do_not_propagate` 截断。

尚未覆盖（后续里程碑）：扩展（BIG-REQUESTS/MIT-SHM/XTEST/XFIXES/SHAPE/Composite/
Damage/RENDER）、光标渲染、选择区内容、grab 的冻结/重放语义、运动历史。

### 字体策略

自研服务端不带 fontconfig / Xft / X 字体路径，所有字体名统一映射到内置的
7x14 等宽点阵字体（`scripts/gen-xfont.py` 从系统等宽字体栅格化生成，产物
`font_data.rs` 随代码提交，构建时不需要 Python 与字体文件）。

理由：客户端请求的字体名千奇百怪（`fixed`、`-misc-fixed-*`、`9x15`……），
**名字都能打开、度量一致**比"部分名字打不开"对可用性重要得多——拿到 `BadName`
的客户端往往会直接退出。度量固定为：字符宽 7、基线以上 10、基线以下 4、
字符集 0x20–0xff。
