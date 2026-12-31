# Chiron Desktop Windows 品牌图标资源

## 文件

- `icon.ico` — 唯一使用的图标资源，49102 字节，
  SHA-256 `b9aacd248b142d9c63a4f67f4b9b2f60c7a2bdf7000439a22b3e650539f7b064`。

## 来源与许可

- 逐字节复制自仓库已有的 Electron 桌面品牌资源
  `frontend-vue/electron/resources/icon.ico`（初始提交 `a34b6be feat(chiron): init` 加入；
  `frontend-vue/electron-builder.yml` 的 `directories.buildResources` 指向该目录，Electron
  安装包同样使用这个图标）。原文件保持不变。
- 这是 Chiron 项目自有品牌图形，不是从第三方图标包引入的资源。仓库内没有为它单独列出第三方
  许可或署名文件；它随仓库根目录的 MIT `LICENSE` 分发。
- 替换品牌图标时：源文件与本目录副本一起替换并保持逐字节一致，同时更新本文的尺寸与哈希，
  不要只改其中一份。

## ICO 内容

文件头为 `reserved=0, type=1 (ICO), count=7`；7 个目录项都是 32 位 PNG 压缩图像：

| 尺寸      | 位深 | 数据字节  |
|---------|----|-------|
| 16×16   | 32 | 710   |
| 24×24   | 32 | 1131  |
| 32×32   | 32 | 1488  |
| 48×48   | 32 | 2604  |
| 64×64   | 32 | 3920  |
| 128×128 | 32 | 10870 |
| 256×256 | 32 | 28261 |

小尺寸覆盖托盘（系统小图标 16/20/24 px）、窗口标题栏与任务栏，大尺寸覆盖资源管理器与快捷方式。

## 接线（Windows）

- **编译资源**：`build.rs` 在生成的 `.rc` 中追加 `1 ICON "<icon.ico 的绝对路径>"`，与原有的
  `1 VERSIONINFO` 一起交给 `embed-resource`（`rc.exe`）编译并链接进 `chiron-desktop.exe`。
  图标路径改为 `/` 分隔，避免 RC 把反斜杠当转义符；`cargo:rerun-if-changed` 已包含本文件。
  Windows 目标上资源编译失败会直接让构建失败，不再静默生成没有图标的 exe。
- **资源 ID**：`1` 同时用于 `RT_GROUP_ICON`（图标）与 `RT_VERSION`（版本信息）不冲突，
  Windows 的资源 ID 只在同一类型内唯一。这个 ID 不能改：Explorer 取 exe 的首个图标作为
  文件/快捷方式图标；`gpui-fast-windows 0.1.25` 的 `load_icon()` 硬编码从当前模块加载
  `RT_GROUP_ICON` ID 1，`register_window_class` 把它用作窗口类的 `hIcon`，因此主窗口标题栏和
  任务栏会自动显示品牌图标，不需要在 `main.rs` 里另设窗口图标。
- **窗口图标 API**：`gpui 0.3.0` / `gpui-fast 0.1.25` 的 `WindowOptions.icon` 文档明确标注
  “X11 only”，Windows 后端不读取它。所以这里不设置该字段，也不为 `main.rs` 增加 `image`
  依赖；Windows 的窗口/任务栏图标由上面的 exe 资源提供。
- **托盘**：`src/tray_host.rs` 的候选顺序是
  `[TrayIconSource::Resource(1), TrayIconSource::Stock(StockIcon::Application)]`。
  `select_available_icon` 依次尝试，品牌图标加载或注册失败时记录警告并退回系统默认应用图标；
  全部失败才让托盘按原有路径禁用，主窗口启动不受影响。
- **打包**：图标已经在 exe 内部，`deploy/windows/chiron-installer.nsi` 的
  `DisplayIcon` 与快捷方式都指向 `$INSTDIR\chiron-desktop.exe`，所以
  `scripts/stage-windows-release.ps1` 和安装器不需要再复制/安装一份散装 `icon.ico`，也不依赖
  安装目录之外的路径。若以后把托盘改成 `TrayIconSource::File`，必须同步让 stage 与安装器把
  图标放到 exe 同目录，并保留 `StockIcon::Application` 回退。

## 验证点（未运行 cargo）

- 静态校验：源文件与副本 SHA-256 相同；ICO 头与 7 个目录项合法（尺寸、偏移、PNG 签名）。
- 单元测试（`src/tray_host.rs` 的 `tests`）：候选顺序、成功时只尝试品牌图标、品牌图标失败时
  回退到 `StockIcon::Application`、全部失败返回最后错误，以及本目录 ICO 的头/尺寸校验。
- 仍需 lead 编译验证：`rc.exe` 接受含 `1 ICON` 的生成 `.rc` 且链接成功；
  `chiron-desktop.exe` 在资源管理器中显示品牌图标；启动后主窗口标题栏/任务栏和通知区域
  托盘都显示品牌图标；`cargo test -p chiron-desktop tray_host::tests` 通过。
- 注意：`build.rs` 用绝对路径引用本文件。当前工作区路径（`D:\desket\compare\chiron`）为纯
  ASCII；如果以后在含非 ASCII 字符的路径下构建，需确认 `rc.exe` 对生成 `.rc` 的代码页处理。
