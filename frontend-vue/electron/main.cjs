/**
 * Chiron Desktop — Electron 主进程
 *
 * 形态：双模式桌面壳。渲染层始终是已构建的前端（dist/），后端按模式分流：
 *   local —— 本机后端（embedded-postgres + 本地 API，由 components.cjs 负责拉起）
 *   cloud —— 已废除（当前版本与云端服务端不兼容），不再说明
 * 契约见 docs/desktop-local/contracts.md：config.json 是模式真相，两个模式各用一个
 * Electron session partition，切换模式时清掉离开模式的会话数据并重启。
 *
 * 为什么选 Electron 而不是 Tauri/Wails：本仓样式对现代 CSS 是硬依赖
 * （`color-mix` 86 处、`@container` 4 处、`backdrop-filter` 25 处），而
 * Tauri/Wails 在 Linux 上借用系统 WebKitGTK —— Ubuntu 22.04 的 2.36 不支持
 * color-mix，主题阴影会静默失效。Electron 自带 Chromium，开发环境所见即用户所见。
 *
 * 启动分流：
 *   local 且本地后端拉起成功 → 主界面
 *   local 且本地后端未安装/启动失败 → 给重试 / 切回云端 / 退出三个选择，仍打不开则落到 error.html
 *   老配置（有 apiUrl 但没有 mode） → 先弹一次迁移提示，默认本地，apiUrl 保留
 *
 * 安全基线：contextIsolation 开、nodeIntegration 关、preload 只暴露明确的几个动作，
 * 外部链接一律交给系统浏览器。
 */
const {
  app,
  BrowserWindow,
  // 内嵌浏览器视图（P1）：agent 操作的页面由主进程亲自渲染，见 browser-view.cjs。
  WebContentsView,
  shell,
  Menu,
  ipcMain,
  session,
  dialog,
  Tray,
  Notification,
  globalShortcut,
  nativeImage,
  clipboard,
  powerMonitor,
  net,
  screen,
  nativeTheme,
  protocol,
} = require('electron')
const fs = require('node:fs')
const crypto = require('node:crypto')
const path = require('node:path')
const {Readable, Transform} = require('node:stream')
const {pipeline} = require('node:stream/promises')
const {execFile, spawn} = require('node:child_process')
const { fileURLToPath } = require('node:url')
const {
  resolveApiUrl,
  resolveMode,
  readDeviceSettings,
  readRuntimeDeviceSettings,
  readConfig,
  writeConfig,
  saveApiUrl,
  saveDeviceSettings,
  saveMode,
  markApiUrlPending,
  consumeApiUrlPending,
  probe,
} = require('./config.cjs')
const shared = require('./shared.cjs')
const browserViewModule = require('./browser-view.cjs')
const browserCdp = require('./browser-cdp.cjs')
const browserHighlight = require('./browser-highlight.cjs')
const { startHighlightServer } = require('./browser-highlight-server.cjs')
const captchaCsp = require('./captcha-csp.cjs')
const pluginHost = require('./plugin-host.cjs')
// 插件 UI 的自定义 scheme 必须在 app ready 之前登记；否则 renderer 里的
// chiron-plugin:// iframe 会被当成未知 scheme 直接拒绝。
protocol.registerSchemesAsPrivileged([
  {
    scheme: pluginHost.SCHEME,
    privileges: { standard: true, secure: true, supportFetchAPI: true, corsEnabled: false },
  },
])
const engineEnvSettings = require('./engine-env.cjs')
const dataDirAcl = require('./data-dir-acl.cjs')
const { createSensitiveStoreGate } = require('./sensitive-store-gate.cjs')
const windowsHello = require('./windows-hello.cjs')
const accountVerify = require('./account-verify.cjs')
const twoFactor = require('./two-factor.cjs')
const ipcGuard = require('./ipc-guard.cjs')
// 窗口矩形持久化：多屏可见性校验 + 原子写（`window-state.json`）。
const windowState = require('./window-state.cjs')
// 运行时自查：GPU 合成状态 + 各进程内存（只上报，不解释，不读 pid / 命令行）。
const shellDiagnostics = require('./shell-diagnostics.cjs')
// 可配置全局快捷键：带回执（registered / disabled / unavailable / invalid）。
const { createGlobalShortcut, DEFAULT_BINDING } = require('./global-shortcut.cjs')
const {
  API_URL_ARG_PREFIX,
  MODE_ARG_PREFIX,
  ALLOW_INSECURE_ARG_PREFIX,
  DEFAULT_DEV_URL,
  partitionFor,
  shouldQuitOnAllWindowsClosed,
  resolveStartupWindow,
  isAllowedPermission,
  PIP_INDEX_MIRRORS,
  RUNTIME_CANCEL_CHANNEL,
  RUNTIME_MIRROR_CHANNEL,
  AUTO_LOCK_CHANNEL,
  TITLEBAR_ARG_PREFIX,
  WINDOW_CHANNELS,
} = shared
/**
 * 本地设备 token 的注入前缀（`--chiron-device-token=<token>`）。
 *
 * 首选 shared.cjs 里的同名常量（契约 §3.1 要求共享常量集中在那里），本 worktree 没有
 * 改 shared.cjs 的授权，所以缺失时用这里的兜底字面量 —— preload.cjs 用同一套写法，
 * 两边只要有一处把常量搬到 shared.cjs 就会同时生效。
 */
const DEVICE_TOKEN_ARG_PREFIX = shared.DEVICE_TOKEN_ARG_PREFIX || '--chiron-device-token='
const tokenOrigin = require('./token-origin.cjs')
const { readToken, readTokenResult, writeToken, clearToken } = require('./token-store.cjs')
const { switchMode } = require('./mode-switch.cjs')
const { wipeLocalData, relaunchAfterWipe } = require('./wipe-data.cjs')
const { createDeviceFSBridge } = require('./device-fs.cjs')
const deviceFsModule = require('./device-fs.cjs')
const { createApprovedRoots, screenRootCandidate } = require('./approved-roots.cjs')
const openPathGuard = require('./open-path-guard.cjs')
const { createMountDeps } = require('./mount-deps.cjs')
const {
  parseLatestYml,
  compareVersions,
    selectReleaseCandidates,
  pickLatestRelease,
  parseReleasesAtom,
  manifestUrlForTag,
  installerUrlForTag,
    signatureUrlForInstaller,
} = require('./update-check.cjs')
const {
  validateLatestManifest,
  gateInstallerLaunch,
    verifySignature,
} = require('./update-manifest.cjs')
const {
    filesManifestUrlForTag,
    validateFilesManifest,
    decodeSignatureBase64,
    resolveUnder,
    scanInstallFiles,
    computeIncrementalPlan,
    planRangeDownloads,
    planPatchDownloads,
    runWithConcurrency,
    renameWithRetry,
    isTransientFsError,
    rangeCacheMetaPath,
    writeRangeCacheMeta,
    isRangeCacheValid,
    extractZipEntry,
    applyPatchEntry,
    filterStagedFiles,
    verifyStagedFiles,
    ensureInstalledFilesBaseline,
    writeInstalledBaseline,
    installedFilesPath,
    buildApplyPlan,
    writeApplyPlan,
    writeFileAtomic,
    pruneStaleUpdateDirs,
    normalizeMaxRatio,
    isSafeVersionSegment,
    versionDirFor,
    readUpdaterOutcome,
} = require('./update-incremental.cjs')
const {UPDATE_PUBKEY} = require('./update-pubkey.cjs')
const { normalizeUnread, trayTooltip, showWindowLabel } = require('./tray-badge.cjs')

/** 开发模式：`electron . --dev` 时连 Vite dev server，否则加载 dist/ */
const isDev = process.argv.includes('--dev')
const DEV_URL = process.env.CHIRON_DEV_URL || DEFAULT_DEV_URL

/** 窗口底色取 ZCode zai-dark 的 --bg-page：主进程拿不到 CSS 变量，只能写字面值。 */
const WINDOW_BACKGROUND = '#161616'

/**
 * 是否用自绘标题栏（`frame: false`）。
 *
 * Windows 的默认窗口框是一条 1px 的系统描边 + 系统标题栏，放在这套纸色界面里
 * 显得像另一个程序；而 macOS 的系统红绿灯反而是用户预期的一部分。所以：
 *   - Windows / Linux：`frame: false`，标题栏、拖拽区、最小化/最大化/关闭全部自绘
 *     （见 src/components/shell/TitleBar.vue 与 preload 的 windowControls）；
 *   - macOS：`titleBarStyle: 'hiddenInset'`，保留原生红绿灯，只把内容上移到
 *     标题栏区域，双击缩放等系统行为不变。
 *
 * 抽成常量而不是内联三元：建窗有两处（主窗口 / 安装窗口），漏掉一处就会
 * 出现"一个窗口有边框、另一个没有"的割裂感。
 */
const USE_CUSTOM_TITLEBAR = process.platform !== 'darwin'

let mainWindow = null

/**
 * 启动加载窗（splash）。
 *
 * 为什么要在 whenReady **最前面**就建它：本地后端的就绪检查、身份确认、网关启动
 * 可能要十几秒，而主窗口要到 startLocalBackend 成功后才 createWindow。此前这段
 * 时间屏幕上没有任何窗口，用户看不到 index.html 里那段首帧动画，会以为双击没反应。
 *
 * splash 直接复用 index.html 的 .boot-loader（不复制一份 CSS/SVG），但用独立的内存
 * session 把脚本请求全部挡掉 —— 页面只保留内联主题脚本首帧着色与纯 CSS 动画，
 * 不会把整套 Vue 应用拉起来。主窗口 / 安装窗口显示时立即关掉它。
 */
let splashWindow = null
let splashRevealTimer = null
const SPLASH_PARTITION = 'chiron-splash'
let splashSessionConfigured = false

/** 当前窗口使用的 API 地址；CORS 响应头只补给它，不碰其它站点 */
let currentApiUrl = ''

/** 「连接设置…」菜单强制进配置页（即使已有地址），见 relaunchIntoSetup */
let forceSetup = false

/**
 * 当前云端凭据应当绑定的 origin（PRD H79）。
 *
 * 只有云端模式才有"云端登录凭据"这回事：本地模式的 Bearer 是设备 token / 本地会话，
 * 不落 safeStorage（见 api/index.ts 的分桶）。所以这里在本地模式返回空串 —— 空串
 * 在 token-store 里是**明确的拒绝信号**（不恢复也不误删），不会把云端凭据交给本机后端。
 *
 * 取值来自 config.json 的规范化结果，而不是渲染层传回来的字符串：凭据归属只能由
 * 主进程自己的配置真相决定，否则渲染层一句谎话就能把 A 的 token 记到 B 名下。
 */
function currentCloudTokenOrigin() {
  try {
    const settings = readDeviceSettings()
    if (resolveMode(settings) !== 'cloud') return ''
    return tokenOrigin.normalizeOrigin(resolveApiUrl(settings))
  } catch {
    return ''
  }
}


/** 本次运行的运行模式（whenReady 时定一次；切换模式一律走重启） */
let currentMode = 'local'

/** 设备文件桥（仅 cloud 模式）：桌面端主动外连远端网关，供 ProjectFS 读本机项目。 */
let deviceBridge = null

/**
 * 用户批准的项目根名单（canonical root grant）。
 *
 * 设备文件桥与 `desktop:open-path` 共用这一份：两处都不接受"调用方说这是根"
 * 这种自证，只认这里被**用户**批准过的 realpath。延迟到 whenReady 里创建，
 * 因为 userData 根在模块加载期才被 `app.setPath` 定下来。
 */
let projectRoots = null

/**
 * 敏感落盘门禁（H52）：加固结论决定能否往 userData 写 token / provider key。
 *
 * 初值 `allowed: false`（未评估即拒绝）是**故意的**：加固发生在模块加载期，
 * 早于任何 IPC。若加固没跑成（异常、平台不支持、账户名取不到），也绝不能
 * 退回"照写不误"。
 */
const sensitiveStoreGate = createSensitiveStoreGate({
  log: (level, message) => logMain(level, message),
})

/** 团队挂载依赖管理器（rclone/WinFsp，按需下载校验；不随安装包）。 */
let mountDeps = null
/**
 * 本地后端状态：`{ ok, baseUrl, token, dataDir, via, reason, message }`，由 startLocalBackend 填充。
 * 本地模式下设备 token 由 Go 网关注入，这里留空（见 tryStartGoStack 的返回值）。
 *
 * `via` 是**进程归属**：本地模式恒为 `'go-stack'` —— 网关/引擎/引导器（PG、Redis）
 * 都归 local-stack.cjs。停止时必须按它找 owner，停错那套等于一个进程都没回收
 * （见 stopLocalBackend）。
 */
let localBackend = blankLocalBackend()

/** 空态：停过之后不能把死 baseUrl 和废 token 留给后面重建的窗口 */
function blankLocalBackend() {
  return { ok: false, baseUrl: '', token: '', dataDir: '', via: '', reason: 'not-started', message: '' }
}

/** 已经注册过 webRequest / 权限 / 下载监听的 session（重建窗口时不能重复注册） */
const configuredSessions = new WeakSet()

/** 本地后端只停一次：before-quit 与模式切换都会触发停止 */
let localBackendStopped = false

/** 组件管理控制通道（loopback）与控制面实例：由 tryStartGoStack 创建，停栈时关闭。 */
let localComponentControlChannel = null
let localComponentControl = null

/**
 * 是否处于**真正的退出**流程（托盘菜单「退出 Chiron」、系统关机、菜单栏退出）。
 *
 * 关窗默认只是收进托盘 —— 核心 Agent 在后台跑，用户关掉窗口不等于要中断它。
 * 没有这个标志就无法区分「关窗」和「退出」：两者都会走到 window-all-closed。
 */
let isQuitting = false

/** 首次收进托盘时提示过一次的标记键（存 config.json，跟着用户数据走） */
const TRAY_HINT_KEY = 'trayHintShown'

/**
 * 启动流程（whenReady 里那串 await）是否已经走到建主窗口这一步。
 *
 * 存在的唯一原因：首次启动时安装进度窗是**当时唯一的窗口**，而 `destroy()`
 * 会**同步**派发 window-all-closed（electron 45 实测确认，不是"下个 tick 才发"）。
 * 不在启动期间拦一下，closeInstallWindow() 会立刻把 app.quit() 排进队列，
 * 紧接着建好的主窗口还没显示，进程就退了 —— 用户看到的就是
 * "检查本地运行时就闪退"。
 */
let startupComplete = false

/**
 * 正在做的"先销毁旧窗口、再建新窗口"的同步重建次数。
 *
 * relaunchIntoApp / relaunchIntoSetup 都是 `destroy()` 紧接着 `createWindow()`，
 * 和启动期同一个坑：destroy 同步触发 window-all-closed。计数 >0 期间不允许因此退出。
 */
let holdingWindows = 0

/** 把"销毁 + 重建"包成原子操作：中间那一下空窗口不触发退出 */
function holdingWindowQuota(fn) {
  holdingWindows += 1
  try {
    return fn()
  } finally {
    holdingWindows -= 1
  }
}

/**
 * 系统托盘：最小化时把窗口收进托盘，而不是留在任务栏。
 *
 * 为什么需要：这个应用是常驻型工作台（本地后端与引擎都跑在后台），用户点最小化
 * 多半是"先收起来，等会儿还要用"。留在任务栏占一格，直接关掉又要重等后端启动 ——
 * 托盘是这两者之间唯一合理的落点。
 *
 * 只在主界面启用：setup / error 是单栏对话框，收进托盘后没有任何能恢复它的入口
 * （用户不会想到去托盘里找一个配置窗口）。
 */
let tray = null
/**
 * 托盘计数：**未读站内通知数**（F10 后半）。
 *
 * 由渲染层（登录后的 AppLayout 每 30s 轮询 `GET /v1/notifications/unread`）通过
 * `desktop:tray-unread` 推进来；主进程不自己发 HTTP —— token 只在渲染层的请求层里，
 * 在这里再实现一套鉴权/刷新等于把登录态复制一份。
 */
let trayUnreadCount = 0

/** 迷你输入框尺寸（F10）。quick-ask.css 的版心按这里的高度排版，改一处要同时看另一边。 */
const QUICK_ASK_WINDOW_SIZE = { width: 560, height: 172 }
/** 主进程 → 迷你窗口：每次显示时清空并聚焦输入框。 */
const QUICK_ASK_RESET_CHANNEL = 'desktop:quick-ask-reset'

let quickAskWindow = null
/** 首次加载期间按了快捷键：加载完成后补一次显示（不重复排队）。 */
let quickAskRevealPending = false

/**
 * 迷你输入框（F10 后半）。
 *
 * 为什么用**独立窗口**而不是"把主窗口拉起来再聚焦输入框"：用户按下快捷键时往往
 * 主窗口还在托盘/最小化，把整窗拉起来再收起，比直接出一个只装 textarea 的小窗
 * 重得多；而提交之后才需要看完整会话。
 *
 * 安全面与主界面隔离：窄 preload（只有 submit/cancel）、sandbox 开、
 * 禁止导航与新窗口、复用当前模式的 partition（继承同一套 CSP）。
 */
function createQuickAskWindow() {
  if (quickAskWindow && !quickAskWindow.isDestroyed()) return quickAskWindow
  const partition = partitionFor(currentMode || resolveMode(readDeviceSettings()))
  quickAskWindow = new BrowserWindow({
    width: QUICK_ASK_WINDOW_SIZE.width,
    height: QUICK_ASK_WINDOW_SIZE.height,
    show: false,
    frame: false,
    resizable: false,
    minimizable: false,
    maximizable: false,
    fullscreenable: false,
    skipTaskbar: true,
    alwaysOnTop: true,
    backgroundColor: nativeTheme.shouldUseDarkColors ? '#161a1f' : '#fbfbfa',
    webPreferences: {
      preload: path.join(__dirname, 'quick-ask-preload.cjs'),
      partition,
      contextIsolation: true,
      nodeIntegration: false,
      // preload 只用 contextBridge / ipcRenderer（Electron 内置），不需要 Node。
      sandbox: true,
    },
  })
  // H47：登记为可信窗口，但能力表里只给 submit/cancel 两条通道。
  registerTrustedWebContents(quickAskWindow.webContents, 'quickAsk')
  quickAskWindow.webContents.setWindowOpenHandler(() => ({ action: 'deny' }))
  quickAskWindow.webContents.on('will-navigate', event => event.preventDefault())
  // 失焦即收起：它是个浮层，留在屏幕上会挡住用户接下来要看的主窗口。
  quickAskWindow.on('blur', () => {
    if (quickAskWindow && !quickAskWindow.isDestroyed() && !quickAskWindow.webContents.isDevToolsOpened()) {
      quickAskWindow.hide()
    }
  })
  quickAskWindow.on('closed', () => {
    quickAskWindow = null
    quickAskRevealPending = false
  })
  quickAskWindow
    .loadFile(path.join(__dirname, 'quick-ask.html'))
    .catch(err => logMain('warn', `quick-ask window load failed: ${err && err.message}`))
  return quickAskWindow
}

/** 显示迷你输入框；返回 false 表示建不出来（调用方负责退回旧行为）。 */
function showQuickAskWindow() {
  const win = createQuickAskWindow()
  if (!win || win.isDestroyed()) return false
  const reveal = () => {
    if (!win || win.isDestroyed()) return
    try {
      // 出现在**鼠标所在显示器**的偏上位置（多显示器下不能固定主屏居中）。
      const cursor = screen.getCursorScreenPoint()
      const area = screen.getDisplayNearestPoint(cursor).workArea
      win.setPosition(
        Math.round(area.x + (area.width - QUICK_ASK_WINDOW_SIZE.width) / 2),
        Math.round(area.y + Math.max(72, (area.height - QUICK_ASK_WINDOW_SIZE.height) * 0.2)),
      )
    } catch {
      /* 显示器热插拔竞态：位置失败不影响显示 */
    }
    win.show()
    win.focus()
    win.webContents.send(QUICK_ASK_RESET_CHANNEL)
  }
  // 首次创建时页面还在加载：等它落地再显示，否则会闪一下空白小窗。
  if (win.webContents.isLoading()) {
    quickAskRevealPending = true
    win.webContents.once('did-finish-load', () => {
      if (!quickAskRevealPending) return
      quickAskRevealPending = false
      reveal()
    })
  } else {
    reveal()
  }
  return true
}

/**
 * 全局快捷键：默认 Ctrl/Cmd+Alt+Space —— 打开迷你输入框（F10 后半）。
 *
 * 迷你窗口建不出来时退回旧行为：把主窗口拉到前台并聚焦输入框。快捷键是唯一入口，
 * 降级路径不能丢。
 *
 * 键位**可配置**（`config.json` 的 `shortcuts.quickAsk`），并且注册结果带回执：
 * 组合被别的程序占用时不再是"只在日志里写一行 warn"，而是把 `unavailable` 交给
 * 渲染层（设置页能说清"这个组合被占了，换一个"）。细节见 `global-shortcut.cjs`。
 */
let quickAskShortcut = null
/**
 * 本平台是否支持全局快捷键。
 *
 * Linux 上刻意不注册：X11/Wayland 的全局热键在各发行版上的行为差异太大（同一条
 * accelerator 可能被合成器吞掉或全局劫持）。功能性影响只是"少一个便利入口"，所以
 * 状态如实报 `unsupported`，界面据此不显示设置项 —— 而不是显示一个按了没反应的键位。
 */
const QUICK_ASK_SHORTCUT_SUPPORTED =
  process.platform === 'win32' || process.platform === 'darwin'

/** 按下快捷键（以及托盘的「快速提问」菜单项）时要做的事：两份入口共用同一段。 */
function triggerQuickAsk() {
  if (showQuickAskWindow()) return
  // 迷你窗口建不出来（窗口被销毁 / 加载失败）：退回"拉起主窗口 + 聚焦输入框"。
  showMainWindow()
  if (mainWindow && !mainWindow.isDestroyed()) {
    mainWindow.webContents.send(shared.QUICK_ASK_CHANNEL)
  }
}

/** 当前快捷键回执。渲染层读它（设置页据此显示键位与失败原因）。 */
function quickAskShortcutState() {
  if (!QUICK_ASK_SHORTCUT_SUPPORTED) return { binding: '', status: 'unsupported', error: '' }
  if (!quickAskShortcut) return { binding: '', status: 'disabled', error: '' }
  return quickAskShortcut.read()
}

/**
 * 首次注册全局快捷键。返回当前状态（`{ binding, status, error }`）。
 *
 * 键位从 `config.json` 的 `shortcuts.quickAsk` 读；用户没配过就用出厂值。空串是
 * 合法取值（用户主动关掉），此时保持 `disabled` 而不是回落到出厂值。
 */
function registerQuickAskShortcut() {
  if (!QUICK_ASK_SHORTCUT_SUPPORTED) {
    logMain('info', 'global shortcut disabled on this platform')
    return quickAskShortcutState()
  }
  if (quickAskShortcut) return quickAskShortcutState()
  // 盘上**没有**这个键（老配置）⇒ 出厂值；盘上是空串 ⇒ 用户主动关掉了，保持空。
  // 两者必须分开：混成 `||` 会让用户关一次、重启一次，快捷键自己又回来。
  const raw = readConfig()
  const stored =
    raw && typeof raw === 'object' && raw.shortcuts && typeof raw.shortcuts.quickAsk === 'string'
      ? raw.shortcuts.quickAsk
      : DEFAULT_BINDING
  quickAskShortcut = createGlobalShortcut({
    globalShortcut,
    binding: stored,
    // 写盘走 config.json（契约 §1 的唯一真相），与设备设置同一个文件。
    save: binding => saveDeviceSettings({ shortcuts: { quickAsk: binding } }),
    press: triggerQuickAsk,
  })
  const state = quickAskShortcut.start()
  if (state.status === 'unavailable') {
    logMain('warn', `quick-ask shortcut ${state.binding} is already in use by another program`)
  } else if (state.status !== 'registered' && state.status !== 'disabled') {
    logMain('warn', `quick-ask shortcut ${state.binding} not registered: ${state.error || state.status}`)
  }
  return state
}

/**
 * 托盘菜单。计数变化时要整块重建 —— Electron 的 MenuItem.label 不支持原地改。
 * 纯函数化的文案在 `tray-badge.cjs`，这里只做菜单结构。
 *
 * 「快速提问」的 accelerator 跟随**用户配置**（`shortcuts.quickAsk`），不写死：
 * 菜单上显示一个用户改掉的键位比不显示更糟。用户把它关掉（空串）时菜单项保留
 * —— 从托盘点开迷你窗口仍然有效 —— 只是不再标注快捷键。
 */
function buildTrayMenu() {
  const shortcut = quickAskShortcutState()
  return Menu.buildFromTemplate([
    { label: showWindowLabel(trayUnreadCount), click: () => showMainWindow() },
    {
      label: '快速提问',
      ...(shortcut.binding ? { accelerator: shortcut.binding } : {}),
      click: () => {
        if (!showQuickAskWindow()) showMainWindow()
      },
    },
    { type: 'separator' },
    {
      label: '退出 Chiron',
      click: () => {
        // 只有这里（以及系统关机）算"真的要退出"。关窗只是收进托盘，
        // 不设这个标志，close 拦截会把退出流程也拦下来。
        isQuitting = true
        app.quit()
      },
    },
  ])
}

/**
 * 创建托盘图标（只创建一次；createWindow 会被 relaunch* 多次调用）。
 *
 * 图标缺失时**不建托盘也不报错退出**：托盘是增强功能，缺它只是退化成
 * "最小化仍留在任务栏"，不该让整个应用起不来。
 */
function createTray() {
  if (tray || process.platform !== 'win32') return
  const iconPath = path.join(__dirname, 'resources', 'icon-32.png')
  const image = nativeImage.createFromPath(iconPath)
  if (image.isEmpty()) {
    logMain('warn', `tray icon missing or unreadable: ${iconPath}`)
    return
  }
  tray = new Tray(image)
  tray.setToolTip(trayTooltip(trayUnreadCount))
  tray.on('click', () => showMainWindow())
  tray.on('double-click', () => showMainWindow())
  tray.setContextMenu(buildTrayMenu())
}

/**
 * 首次"关窗收进托盘"时提示一次。
 *
 * 不提示的后果很具体：用户点了 ×，以为程序已经退出，而后台 Agent 还在跑。
 * 预期与实际对不上，下一步往往是去任务管理器强杀进程 —— 那会连带掐掉正在跑的回合。
 * 只提示一次：用过一次之后这个行为就不需要再解释了。
 */
function showTrayHintOnce() {
  if (!tray || process.platform !== 'win32') return
  try {
    const cfg = readConfig() || {}
    if (cfg[TRAY_HINT_KEY]) return
    tray.displayBalloon({
      title: 'Chiron 仍在后台运行',
      content: '窗口已收进托盘，Agent 会继续运行。要彻底退出，请右键托盘图标选择「退出 Chiron」。',
    })
    writeConfig({ ...cfg, [TRAY_HINT_KEY]: true })
  } catch (err) {
    // 提示失败不影响收进托盘本身的语义
    logMain('warn', `tray hint failed: ${err && err.message}`)
  }
}

/**
 * 从托盘恢复主窗口。
 *
 * 窗口并没有被 hide()，只是最小化 + 摘掉了任务栏按钮，所以标准 restore() 就是
 * 正确的恢复路径 —— 不要换成 show()：对最小化窗口，show() 不会清除最小化状态。
 */
function showMainWindow() {
  if (!mainWindow || mainWindow.isDestroyed()) {
    createWindow()
    return
  }
  // 无条件 restore()：窗口的最小化状态是系统在管的，restore() 对正常窗口是 no-op。
  // 反过来用 `if (isMinimized())` 做守卫会踩坑 —— 守卫一旦判断失误就跳过 restore()，
  // 窗口带着最小化的内部状态被 show() 出来，表现为"框在、内容冻住点不动"。
  mainWindow.restore()
  mainWindow.show()
  mainWindow.focus()
}

/**
 * 首次启动安装进度窗口。安装发生在 createWindow 之前，没有窗口就没有任何东西
 * 能显示进度 —— 用户只会看到"点了图标没反应"。装完立刻关掉，主界面照旧走 createWindow。
 */
let installWindow = null

/** 安装进度推送通道名，必须与 preload.cjs 的订阅名一致 */
const RUNTIME_STAGE_CHANNEL = 'desktop:runtime-stage'

const APP_ID = 'com.chiron.agent'
const APP_ROOT = path.resolve(__dirname, '..')
const DEV_ORIGIN = (() => {
  try {
    return new URL(DEV_URL).origin
  } catch {
    return ''
  }
})()

/** 本地诊断日志：不依赖网络，崩溃/加载失败时至少能给用户一个文件 */
function logMain(level, message) {
  const line = `${new Date().toISOString()} [${level}] ${message}\n`
  try {
    const file = path.join(app.getPath('userData'), 'logs', 'main.log')
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.appendFileSync(file, line)
  } catch {
    /* 日志失败不能影响主流程 */
  }
  if (level === 'error') console.error(message)
}

/**
 * 允许的页面地址：本地 app 根目录下的 file://，或开发模式的 Vite origin。
 * 导航限制与 IPC sender 校验共用这一份判断，避免两处规则漂移。
 */
function isTrustedUrl(rawUrl) {
  try {
    const url = new URL(rawUrl)
    if (url.protocol === 'file:') {
      const filePath = path.resolve(fileURLToPath(url))
      return filePath === APP_ROOT || filePath.startsWith(APP_ROOT + path.sep)
    }
    return isDev && url.origin === DEV_ORIGIN
  } catch {
    return false
  }
}

/**
 * file:// 页面没有 CSP 时 Electron 会直接报安全警告；XSS 也能任意外连。
 * 只放行本地资源与用户自己配置的 API/WS origin，其余 connect 一律拒绝。
 */
function buildCsp() {
  const local = "'self' file:"
  const connect = ["'self'", 'file:']
  if (currentApiUrl) {
    try {
      const api = new URL(currentApiUrl)
      connect.push(api.origin)
      connect.push(`${api.protocol === 'https:' ? 'wss' : 'ws'}://${api.host}`)
    } catch {
      /* 地址已在 config.cjs 校验；这里失败就不额外放行 */
    }
  }
  // 验证码（PRD H74）：脚本、组件 iframe、令牌回调都要放行，且只放行**实际启用**的
  // 服务商（`CHIRON_CAPTCHA_PROVIDERS`，默认 turnstile）。表与前端
  // `src/utils/captchaProviders.ts` 由单测比对；桌面壳这里不放通配。
  const captcha = captchaCsp.buildCaptchaCsp()
  return [
    `default-src ${local}`,
    `script-src ${[local, "'wasm-unsafe-eval'", ...captcha.script].join(' ')}`,
    `style-src ${local} 'unsafe-inline'`,
    `img-src ${local} data: blob:`,
    `media-src ${local} data: blob:`,
    `font-src ${local} data:`,
    `connect-src ${[...connect, ...captcha.connect].join(' ')}`,
    `worker-src ${local} blob:`,
    `child-src ${local} blob:`,
    // frame-src 必须与 child-src 同样放行 blob:。
    //
    // PDF 预览走的是 `<iframe src="blob:…">`（raw 端点要 Bearer 鉴权，而 iframe
    // 带不了请求头，只能先取字节再转 objectURL —— 见 projectFiles.ts）。frame-src
    // 一旦存在就会**覆盖** child-src 对 frame 的授权，只写 child-src 等于没写：
    // 图片能看、PDF 一片空白，且控制台只报一句 CSP 违规，很容易被当成后端坏了。
    //
    // 验证码的组件 iframe 也走这一条（缺了它验证码框是空白）。
    `frame-src ${[local, 'blob:', ...captcha.frame].join(' ')}`,
    "object-src 'none'",
    "base-uri 'none'",
    `form-action ${local}`,
  ].join('; ')
}

/** 主文档加载失败时切到本地错误页，而不是留一个空白窗口 */
function showLoadError(code, description, failedUrl) {
  if (!mainWindow || mainWindow.isDestroyed()) return
  if (code === -3) return // ERR_ABORTED：用户主动取消导航
  if (failedUrl.includes('/error.html')) return
  logMain('error', `load failed (${code}) ${description} ${failedUrl}`)
  mainWindow
    .loadFile(path.join(__dirname, 'error.html'), {
      query: {
        code: String(code),
        desc: description || '',
        url: failedUrl || '',
        retry: failedUrl || '',
      },
    })
    .catch(err => logMain('error', `error page load failed: ${err.message}`))
}

process.on('uncaughtException', err => logMain('error', `uncaughtException: ${err?.stack || err}`))
process.on('unhandledRejection', reason => logMain('error', `unhandledRejection: ${reason}`))

/** IPC 只接受来自应用自身页面（或开发服务器）的调用 */
/**
 * H47：IPC 来源判定收紧为**三道**（见 `electron/ipc-guard.cjs`）：
 *   1. 必须是**主框架**（iframe 也继承了 preload 的通道，但它不是我们的界面）；
 *   2. URL 必须在本应用白名单内（沿用既有判定）；
 *   3. 必须来自**登记过的窗口**（别处 new BrowserWindow 拿不到这套特权）。
 *
 * 旧实现只 `senderFrame?.url || getURL()` 比一次 URL：iframe、以及任何同源窗口
 * 都能发特权调用；setup/error 这类辅助页还和主界面共用同一份 preload。
 */
function assertTrustedSender(event) {
  const verdict = ipcGuard.checkSender(event, {
    isTrustedUrl,
    allowedWebContents: trustedWebContents,
  })
  if (!verdict.ok) {
    logMain('warn', `blocked IPC (${verdict.reason}) from ${verdict.url || '<unknown>'}`)
    throw new Error('forbidden')
  }
  // 能力表：辅助页即使拿到通道也不许调特权 IPC（见 WINDOW_CAPABILITIES）。
  const kind = windowKindOf(verdict.webContentsId)
  const channel = String((event && event.channel) || '')
  if (channel && kind && !ipcGuard.canCall(kind, channel)) {
    logMain('warn', `blocked IPC channel=${channel} for window=${kind}`)
    throw new Error('forbidden')
  }
  return verdict
}

/**
 * 内嵌浏览器视图宿主（P1）。
 *
 * 惰性创建：绝大多数会话根本不用浏览器工具，启动时就建视图等于白占一个
 * 渲染进程（每个约 100MB+）。第一次 attach 才初始化。
 *
 * 窗口取 mainWindow：视图必须叠在**用户正在看的那个窗口**上，否则它会挂在
 * 一个不可见的窗口里，agent 的操作就白做了。
 */
let browserViewHost = null

// ── 浏览器标签页 ─────────────────────────────────────────────
//
// 每个标签是一个独立的 WebContentsView（hostId），同一时刻只有活动标签挂在窗口上。
// 标签 id 从 1 递增；第一个标签沿用 hostId `main`：browserEngineEnv 的 prepare 依赖
// 这个固定键，也让设备通道在用户没打开面板时有一个确定的视图可用。
let browserTabs = []
let browserActiveTabId = 0
let browserNextTabId = 1
let browserOpenNewTabHandler = null
let browserLastBounds = null
let browserAttached = false
let browserVisible = false
let browserLastNetworkPolicy = 'inherit'

function hostIdForBrowserTab(tabId) {
    return tabId === 1 ? 'main' : `main#${tabId}`
}

function ensureBrowserTabState() {
    if (browserTabs.length === 0) {
        browserTabs = [{id: 1, hostId: 'main'}]
        browserActiveTabId = 1
        if (browserNextTabId < 2) browserNextTabId = 2
    }
}

function activeBrowserTab() {
    ensureBrowserTabState()
    return browserTabs.find(tab => tab.id === browserActiveTabId) || browserTabs[0]
}

function activeBrowserHostId() {
    return activeBrowserTab().hostId
}

function browserTabInfo(tab) {
    let state = null
    if (browserViewHost) {
        try {
            state = browserViewHost.getState(tab.hostId)
        } catch (err) {
            logMain('debug', `browser tab state failed: ${err?.message || err}`)
        }
    }
    return {
        id: tab.id,
        url: String((state && state.url) || ''),
        title: String((state && state.title) || ''),
        loading: Boolean(state && state.loading),
        active: tab.id === browserActiveTabId,
    }
}

function browserStateSnapshot() {
    ensureBrowserTabState()
    const hostId = activeBrowserHostId()
    const fallback = {
        hostId,
        attached: false,
        visible: false,
        url: '',
        title: '',
        loading: false,
        canGoBack: false,
        canGoForward: false,
    }
    let state = fallback
    let webContentsId = null
    if (browserViewHost) {
        try {
            state = browserViewHost.getState(hostId) || fallback
            webContentsId = browserViewHost.webContentsId(hostId)
        } catch (err) {
            logMain('debug', `browser state failed: ${err?.message || err}`)
        }
    }
    return {
        ...state,
        hostId,
        webContentsId,
        activeTabId: browserActiveTabId,
        tabs: browserTabs.map(tab => browserTabInfo(tab)),
    }
}

function pushBrowserViewState() {
    if (!mainWindow || mainWindow.isDestroyed()) return
    mainWindow.webContents.send('desktop:browser-view-state', browserStateSnapshot())
}

function getBrowserViewHost() {
  if (browserViewHost) return browserViewHost
    ensureBrowserTabState()
  browserViewHost = browserViewModule.createBrowserViewHost(
    { WebContentsView },
      {
          getWindow: () => mainWindow,
          // 地址栏/前进后退不能靠轮询：页面导航、标题变化、加载完成都由视图推上来。
          // 多标签下这里推聚合状态（活动标签字段 + tabs 列表），前端一次同步。
          onStateChange: () => pushBrowserViewState(),
          // 引擎在 CDP 模式下无法用 Target.createTarget 建新标签：让它通过
          // window.open 请求主进程的标签管理器建一个真正的 WebContentsView。
          onOpenNewTab: url => {
              if (typeof browserOpenNewTabHandler !== 'function') return false
              browserOpenNewTabHandler(url)
              return true
          },
      },
  )
  return browserViewHost
}

/**
 * 引擎侧浏览器环境变量（P3 + P4）。
 *
 * 两个端点都可能是空串，引擎侧各自有降级路径：
 *   - 没有 `CHIRON_BROWSER_CDP_URL` ⇒ 引擎自己起 headless 浏览器（团队模式正常）；
 *   - 没有高亮端点 ⇒ 只少了"每步描边"，工具行为不变。
 * 所以这里失败不抛，宁可少一个可视化，也不让引擎起不来。
 *
 * 高亮 token 每次启动重新生成：它只用于"本次进程内的引擎 → 本进程"这一条链路，
 * 没必要持久化；持久化反而让它有机会被别的进程读到。
 */
let browserHighlightService = null

async function browserEngineEnv() {
  const env = {}

  const cdpUrl = await browserCdp
    .readCdpEndpoint({ userDataDir: app.getPath('userData') })
    .catch(() => null)
    if (cdpUrl) {
        env.CHIRON_BROWSER_CDP_URL = cdpUrl
        // 先建好常驻视图，再把它的初始地址告诉引擎。顺序不能反：
        // 引擎连上 CDP 后要按这个地址认领页面，否则它会新建一个用户看不见的 tab
        // （“AI 说点过了，但屏幕上什么都没变”）。
        try {
            env.CHIRON_BROWSER_VIEW_URL = browserViewModule.VIEW_MARKER_URL
            ensureBrowserTabState()
            getBrowserViewHost().prepare(activeBrowserHostId(), browserViewModule.VIEW_MARKER_URL)
            // 设备通道不走本地 BrowserManager，也要拿到同一个视图。
            deviceFsModule.setActiveBrowserView(browserViewForDevice())
        } catch (err) {
            logMain('warn', `browser view prepare failed: ${err?.message || err}`)
        }
    }

  try {
    if (!browserHighlightService) {
      browserHighlightService = await startHighlightServer({
        token: crypto.randomBytes(24).toString('hex'),
        onHighlight: async (request) => {
          // 视图还没建（agent 直接调工具、用户没开面板）时静默跳过：
          // 这是常态，不是错误。
          if (!browserViewHost) return { skipped: 'no-view' }
          const script = browserHighlight.buildHighlightScript(request)
          try {
              return await browserViewHost.executeJavaScript(activeBrowserHostId(), script)
          } catch (err) {
            // 高亮失败不能影响操作：这里只记 debug，由引擎侧当作"画不上"忽略。
            logMain('debug', `browser highlight failed: ${err?.message || err}`)
            return { skipped: 'error' }
          }
        },
      })
    }
    env.CHIRON_BROWSER_HIGHLIGHT_URL = browserHighlightService.url
    env.CHIRON_BROWSER_HIGHLIGHT_TOKEN = browserHighlightService.token
  } catch (err) {
    logMain('warn', `browser highlight server unavailable: ${err?.message || err}`)
  }

  return env
}

/**
 * 取当前活动的原生视图（设备通道执行 browser_* 用）。
 *
 * 视图不存在时**现场建一个**（detached），而不是返回 null。
 *
 * 旧行为要求用户先打开面板：面板默认收起 ⇒ `getView` 为 null ⇒ 每条设备通道
 * 的 browser_* 都报“先打开面板”。但 agent 才是调用方，用户根本不知道该先点
 * 哪里。现在视图先建好（不可见），agent 的操作照常执行；前端收到工具调用后
 * 自动打开面板并 attach，用户就能看到同一块页面。
 */
function browserViewForDevice() {
    try {
        ensureBrowserTabState()
        return getBrowserViewHost().ensureView(activeBrowserHostId())
    } catch (err) {
        logMain('warn', `browser view ensure failed: ${err?.message || err}`)
        return null
    }
}

// 设备通道每次取视图都走这里：远程（cloud）模式不会执行 browserEngineEnv()，
// 面板也可能从未打开过；不能依赖 attach 时写入的一次性快照。
deviceFsModule.setActiveBrowserViewProvider(browserViewForDevice)

/**
 * 跑一段 PowerShell 并取回 stdout。
 *
 * 用 `-EncodedCommand`（UTF-16LE base64）而不是 `-Command`：脚本里有中文/引号/
 * 反斜杠时，命令行拼接会被 Windows 的引号规则吃掉字符。编码传输只有一种解释方式。
 *
 * 不设 `shell: true`：参数已经是数组，交给 shell 反而多一层转义风险。
 */
function runPowerShell(script, timeoutMs) {
  return new Promise((resolve, reject) => {
    const encoded = Buffer.from(script, 'utf16le').toString('base64')
    execFile(
      'powershell.exe',
      ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-EncodedCommand', encoded],
      { timeout: timeoutMs, windowsHide: true, maxBuffer: 1024 * 1024 },
      (error, stdout, stderr) => {
        if (error) {
          reject(new Error(String(stderr || error.message || error)))
          return
        }
        resolve(String(stdout || ''))
      },
    )
  })
}

function registerBrowserViewIpc() {
  // 最近一次下发的联网策略。渲染进程在**会话切换时**就会推送，而视图要到用户
  // 打开面板才创建（attach），两者顺序不确定 —— 所以这里记住最后一次，attach
  // 成功后补发一次，避免"策略先到、视图后建"时拦截器停在默认值上。
  const guard = (event) => {
    assertTrustedSender(event)
    // 只有主界面能操作这个视图：辅助页（setup/error）没有浏览器面板。
    return true
  }
    const flushNetworkPolicy = () => {
        if (!browserViewHost) return false
        ensureBrowserTabState()
        let applied = false
        for (const tab of browserTabs) {
            if (browserViewHost.setNetworkPolicy(tab.hostId, browserLastNetworkPolicy)) applied = true
        }
        return applied
    }
    // 切标签 / 新建 / 关闭后都要把设备通道的视图引用同步到当前活动标签。
    const syncDeviceView = () => {
        try {
            deviceFsModule.setActiveBrowserView(browserViewForDevice())
        } catch (err) {
            logMain('warn', `browser device view sync failed: ${err?.message || err}`)
        }
    }
    // 把新活动标签挂到上次 attach 的位置；没有挂在窗口上时只更新 active 指针。
    const applyActiveTabMount = (previousTab) => {
        if (!browserViewHost) return
        if (previousTab && previousTab.id !== browserActiveTabId && browserAttached) {
            try {
                browserViewHost.detach(previousTab.hostId)
            } catch (err) {
                logMain('debug', `browser tab detach failed: ${err?.message || err}`)
            }
        }
        if (browserAttached && browserLastBounds) {
            try {
                browserViewHost.attach(activeBrowserHostId(), browserLastBounds)
                browserViewHost.setVisible(activeBrowserHostId(), browserVisible)
            } catch (err) {
                logMain('warn', `browser tab attach failed: ${err?.message || err}`)
            }
        }
    }
    const activateBrowserTab = (tabId) => {
        ensureBrowserTabState()
        const id = Number(tabId)
        const target = browserTabs.find(tab => tab.id === id)
        if (!target) throw new Error(`tab ${id} not found`)
        const previous = browserTabs.find(tab => tab.id === browserActiveTabId)
        browserActiveTabId = target.id
        applyActiveTabMount(previous)
        syncDeviceView()
        pushBrowserViewState()
        return browserTabInfo(target)
    }
    const createBrowserTab = (rawUrl = '') => {
        ensureBrowserTabState()
        const host = getBrowserViewHost()
        const tab = {id: browserNextTabId++, hostId: ''}
        tab.hostId = hostIdForBrowserTab(tab.id)
        browserTabs.push(tab)
        try {
            host.ensureView(tab.hostId)
            host.setNetworkPolicy(tab.hostId, browserLastNetworkPolicy)
        } catch (err) {
            logMain('warn', `browser tab create failed: ${err?.message || err}`)
        }
        const target = String(rawUrl || '').trim()
        if (target) {
            if (!browserViewModule.isAllowedNavigationUrl(target)) {
                browserTabs = browserTabs.filter(item => item.id !== tab.id)
                try {
                    host.destroy(tab.hostId)
                } catch {
                    // 刚建出来的视图销毁失败不影响调用方看到真正的错误。
                }
                throw new Error(`不允许导航到该地址：${target.slice(0, 120)}`)
            }
            try {
                const wc = host.getView(tab.hostId)?.webContents
                if (wc && typeof wc.loadURL === 'function') {
                    void Promise.resolve(wc.loadURL(target)).catch(err => {
                        logMain('warn', `browser tab load failed: ${err?.message || err}`)
                    })
                }
            } catch (err) {
                logMain('warn', `browser tab load failed: ${err?.message || err}`)
            }
        }
        return activateBrowserTab(tab.id)
    }
    const closeBrowserTab = (tabId) => {
        ensureBrowserTabState()
        const id = Number(tabId)
        const index = browserTabs.findIndex(tab => tab.id === id)
        if (index < 0) throw new Error(`tab ${id} not found`)
        if (browserTabs.length <= 1) throw new Error('cannot close the last tab')
        const [removed] = browserTabs.splice(index, 1)
        const wasActive = removed.id === browserActiveTabId
        if (wasActive) {
            const next = browserTabs[Math.min(index, browserTabs.length - 1)]
            browserActiveTabId = next.id
            applyActiveTabMount(removed)
        }
        if (browserViewHost) {
            try {
                browserViewHost.destroy(removed.hostId)
            } catch (err) {
                logMain('debug', `browser tab destroy failed: ${err?.message || err}`)
            }
        }
        syncDeviceView()
        pushBrowserViewState()
        return {closed: removed.id, active: browserActiveTabId}
    }
    const listBrowserTabs = () => {
        ensureBrowserTabState()
        return browserTabs.map(browserTabInfo)
    }

    // CDP 模式下引擎用 window.open 请求新建标签（Electron 不支持 Target.createTarget）。
    browserOpenNewTabHandler = url => createBrowserTab(String(url || ''))

    // 设备通道的 tab_* 操作落到同一套标签上；未注册时 device-browser 仍会给出明确的不支持提示。
    if (typeof deviceFsModule.setBrowserTabHandlers === 'function') {
        deviceFsModule.setBrowserTabHandlers({
            listTabs: listBrowserTabs,
            createTab: createBrowserTab,
            switchTab: tabId => activateBrowserTab(tabId),
            closeTab: tabId => closeBrowserTab(tabId),
        })
    }

  ipcMain.handle('desktop:browser-view-attach', (event, rect) => {
    guard(event)
      ensureBrowserTabState()
    const host = getBrowserViewHost()
      if (rect) browserLastBounds = rect
      const attached = host.attach(activeBrowserHostId(), rect)
      browserAttached = true
      browserVisible = true
    // 把视图交给设备通道：服务端下发的 browser_* 要能找到它。
    deviceFsModule.setActiveBrowserView(browserViewForDevice())
    // 视图刚建出来，把之前暂存的策略补上：否则挂载到首次同步之间是放行状态。
    if (attached) flushNetworkPolicy()
      pushBrowserViewState()
    return attached
  })

  ipcMain.handle('desktop:browser-view-set-bounds', (event, rect) => {
    guard(event)
    if (!browserViewHost) return false
      if (rect) browserLastBounds = rect
      return browserViewHost.setBounds(activeBrowserHostId(), rect)
  })

  ipcMain.handle('desktop:browser-view-set-visible', (event, visible) => {
    guard(event)
    if (!browserViewHost) return false
      ensureBrowserTabState()
    const minimized = Boolean(mainWindow && mainWindow.isMinimized && mainWindow.isMinimized())
    // 最小化时必须隐藏：原生视图不会跟着收进任务栏，会浮在桌面上。
    const show = browserViewModule.shouldShowView({
      visible: Boolean(visible),
      minimized,
      bounds: { width: 1, height: 1 },
    })
      browserVisible = show
      const ok = browserViewHost.setVisible(activeBrowserHostId(), show)
      pushBrowserViewState()
      return ok
  })

  /**
   * 设定离线策略。策略来自工作台的隔离设置（`network_policy`），由渲染进程在
   * 每次设置变化时同步过来 —— 主进程无从得知用户在界面上选了什么。
   *
   * 引擎侧已经在工具层拒绝浏览器调用，但页面自身的请求（脚本 fetch、图片、重定向）
   * 不经过工具层，只有视图层的 webRequest 拦截能挡住。
   */
  ipcMain.handle('desktop:browser-view-network-policy', (event, policy) => {
    guard(event)
      browserLastNetworkPolicy = String(policy || 'inherit')
    return flushNetworkPolicy()
  })

  ipcMain.handle('desktop:browser-view-detach', (event) => {
    guard(event)
    if (!browserViewHost) return false
      browserAttached = false
      const ok = browserViewHost.detach(activeBrowserHostId())
      pushBrowserViewState()
      return ok
  })

    // 用户自己操作地址栏/前进后退：这条链路与 agent 的 browser_* 共用同一个
    // WebContentsView，所以用户看到的就是 agent 正在操作的页面。
    ipcMain.handle('desktop:browser-view-navigate', async (event, url) => {
        guard(event)
        ensureBrowserTabState()
        return getBrowserViewHost().navigate(activeBrowserHostId(), String(url || ''))
    })

    ipcMain.handle('desktop:browser-view-back', (event) => {
        guard(event)
        return browserViewHost ? browserViewHost.goBack(activeBrowserHostId()) : false
    })

    ipcMain.handle('desktop:browser-view-forward', (event) => {
        guard(event)
        return browserViewHost ? browserViewHost.goForward(activeBrowserHostId()) : false
    })

    ipcMain.handle('desktop:browser-view-reload', (event) => {
        guard(event)
        return browserViewHost ? browserViewHost.reload(activeBrowserHostId()) : false
    })

    ipcMain.handle('desktop:browser-view-get-state', (event) => {
        guard(event)
        return browserStateSnapshot()
    })

    ipcMain.handle('desktop:browser-view-list-tabs', (event) => {
        guard(event)
        return listBrowserTabs()
    })

    ipcMain.handle('desktop:browser-view-create-tab', (event, url) => {
        guard(event)
        return createBrowserTab(String(url || ''))
    })

    ipcMain.handle('desktop:browser-view-switch-tab', (event, tabId) => {
        guard(event)
        return activateBrowserTab(tabId)
    })

    ipcMain.handle('desktop:browser-view-close-tab', (event, tabId) => {
        guard(event)
        return closeBrowserTab(tabId)
    })

  // ── 语音输入：Windows 自带 Microsoft 语音识别（SAPI / System.Speech） ──
  //
  // 为什么不用 Web Speech API：`webkitSpeechRecognition` 的识别后端是 Google 在线
  // 服务，Electron 官方构建不带该密钥，桌面包里 `start()` 后必然 `onerror`。改用
  // 系统自带的 SAPI：音频不出这台机器，也不需要模型下载。
  //
  // 两条通道分开：`status` 只探测（识别器是否安装、语言是什么），`listen` 才真正
  // 开麦。合成一体的后果是"只是想知道能不能用"就会弹麦克风授权。
  //
  // 本机实测 `InstalledRecognizers` 可能为空（只装了 TTS 语音包）—— 那不是错误，
  // 是"没装识别语言包"，status 如实返回后由界面给出可执行的提示。
  ipcMain.handle('desktop:voice-status', async (event) => {
      guard(event)
    // `InstalledRecognizers` 是**静态**属性：不需要构造引擎实例。这一点很重要 ——
    // 没有任何识别语言包的机器上 `New-Object SpeechRecognitionEngine` 会直接抛
    // `InvalidOperationException`，用静态属性才能把"没装"和"探测失败"区分开。
    const script = [
      'Add-Type -AssemblyName System.Speech',
      '$c = @([System.Speech.Recognition.SpeechRecognitionEngine]::InstalledRecognizers | ForEach-Object { $_.Culture.Name })',
      'ConvertTo-Json -Compress -InputObject ([pscustomobject]@{ cultures = $c })',
    ].join('; ')
    try {
      const out = await runPowerShell(script, 20000)
      const data = JSON.parse(out.trim() || '{}')
      // PowerShell 5 的 ConvertTo-Json 会把单元素数组摊平成标量，两边的形状都得接。
      const rawCultures = data.cultures
      const cultures = (Array.isArray(rawCultures) ? rawCultures : rawCultures ? [rawCultures] : [])
        .map(name => String(name || ''))
        .filter(Boolean)
      return { available: cultures.length > 0, cultures, reason: cultures.length ? '' : 'no_recognizer' }
    } catch (error) {
      return { available: false, cultures: [], reason: String(error?.message || error || 'probe_failed') }
    }
  })

  ipcMain.handle('desktop:voice-listen', async (event, options) => {
      guard(event)
    const seconds = Math.min(60, Math.max(3, Number(options?.seconds) || 15))
    // 一次听写：`Recognize()` 阻塞到说出一句或静音超时。超时交给引擎自带的
    // `InitialSilenceTimeout` / `BabbleTimeout`，不另起计时器 —— 让 SAPI 自己在
    // 静音时收尾，比在外面强杀子进程干净。
    //
    // 输出统一走 `ConvertTo-Json`：早先版本手工拼 JSON 字符串，靠 `\"` 转义引号
    // —— 而 PowerShell 里引号靠**双写**（`""`）转义，`\"` 是字面反斜杠 + 引号，
    // 拼出来的 JSON 必然解析失败。交给序列化器就没有这层隐患。
    const script = [
      'Add-Type -AssemblyName System.Speech',
      '$e = $null',
      '$out = @{ ok = $false; text = ""; error = "engine_failed" }',
      'try {',
      '  $e = New-Object System.Speech.Recognition.SpeechRecognitionEngine',
      '  $e.SetInputToDefaultAudioDevice()',
      '  $e.InitialSilenceTimeout = [TimeSpan]::FromSeconds(' + seconds + ')',
      '  $e.BabbleTimeout = [TimeSpan]::FromSeconds(' + seconds + ')',
      '  $r = $e.Recognize()',
      '  if ($null -eq $r) { $out = @{ ok = $false; text = ""; error = "silence" } }',
      '  else { $out = @{ ok = $true; text = [string]$r.Text; error = "" } }',
      '} catch { $out = @{ ok = $false; text = ""; error = [string]$_.Exception.Message } }',
      'finally { if ($null -ne $e) { try { $e.Dispose() } catch { } } }',
      'ConvertTo-Json -Compress -InputObject $out',
    ].join('; ')
    try {
      const out = await runPowerShell(script, (seconds + 15) * 1000)
      const data = JSON.parse(out.trim() || '{}')
      return {
        ok: data.ok === true,
        text: typeof data.text === 'string' ? data.text : '',
        error: String(data.error || ''),
      }
    } catch (error) {
      return { ok: false, text: '', error: String(error?.message || error || 'listen_failed') }
    }
  })

  ipcMain.handle('desktop:browser-view-status', (event) => {
    guard(event)
      return browserStateSnapshot()
  })
}

//: 允许发特权 IPC 的 webContents（主窗口 + 主窗口的全部子窗口）。
const trustedWebContents = new Set()
//: webContents id → 窗口种类（main / setup / error），用于能力表。
const webContentsKinds = new Map()

function registerTrustedWebContents(contents, kind) {
  if (!contents) return
  trustedWebContents.add(contents.id)
  webContentsKinds.set(contents.id, kind)
  contents.once('destroyed', () => {
    trustedWebContents.delete(contents.id)
    webContentsKinds.delete(contents.id)
  })
}

function windowKindOf(id) {
  return webContentsKinds.get(Number(id)) || ''
}

/**
 * 窗口当前的"可视状态"。
 *
 * 渲染进程要靠它画最大化/还原图标（自绘标题栏的图标不能靠页面自己猜：
 * 用户也可能用 Win+↑、Aero Snap 或系统菜单改变窗口状态，页面完全收不到点击事件）。
 */
function windowStateOf(win) {
  return {
    maximized: win.isMaximized(),
    fullScreen: win.isFullScreen(),
    focused: win.isFocused(),
  }
}

/**
 * 把窗口状态变化推给自绘标题栏。
 *
 * 监听 resize 是必须的：Windows 的 Aero Snap（拖到屏幕边缘 / Win+方向键）只会
 * 触发 resize，不一定先派发 maximize。只听 maximize 的话，贴边半屏之后图标
 * 还停在"最大化"，用户点一下反而把窗口缩小了。
 */
function attachWindowStateBroadcast(win) {
  const push = () => {
    if (!win || win.isDestroyed() || win.webContents.isDestroyed()) return
    win.webContents.send(WINDOW_CHANNELS.state, windowStateOf(win))
  }
  for (const evt of ['maximize', 'unmaximize', 'enter-full-screen', 'leave-full-screen', 'focus', 'blur', 'resize']) {
    win.on(evt, push)
  }
}

/**
 * 被动锁定：系统锁屏 / 休眠回到桌面时，通知渲染层把界面锁上。
 *
 * 为什么必须挂在主进程：渲染层拿不到系统级锁屏与休眠事件。`visibilityState`
 * 只在窗口被遮住时变化，机器休眠时更是什么都收不到 —— 于是"人走开"之后
 * 应用一直保持解锁，与两步验证的启用状态完全无关。
 *
 * 只在**已启用第二因素**时广播。没开 2FA 的用户刚在系统锁屏里输过 Windows
 * 密码，再让应用问一遍同一个密码不是加固，是骚扰；而"解锁要多证明一件事"
 * 这件事本身只有启用 2FA 之后才存在。
 *
 * 监听 `resume` 而不只是 `suspend`：休眠时渲染进程会被冻住，那一刻发出去的
 * IPC 有可能丢；回来时补发一次，代价只是对已锁的界面重复置真（幂等）。
 */
function registerAutoLock() {
  const push = reason => {
    if (currentMode !== 'local') return
    for (const win of BrowserWindow.getAllWindows()) {
      if (win.isDestroyed() || win.webContents.isDestroyed()) continue
      win.webContents.send(AUTO_LOCK_CHANNEL, { reason })
    }
  }
  const maybeLock = reason => {
    if (currentMode !== 'local') return
    twoFactor
      .getStatus()
      .then(status => {
        if (!status.enabled) return
        logMain('info', `auto-lock on ${reason}`)
        push(reason)
      })
      .catch(err => logMain('warn', `auto-lock status failed: ${err?.message || err}`))
  }
  for (const evt of ['lock-screen', 'suspend', 'resume']) {
    powerMonitor.on(evt, () => maybeLock(evt))
  }
}

/**
 * 自绘标题栏的四个 IPC。
 *
 * 目标是 `BrowserWindow.fromWebContents(event.sender)` 而不是模块级的 `mainWindow`：
 * 安装进度窗（openInstallWindow）在 createWindow 之前就存在，主界面重建时旧窗口
 * 也还在关闭途中；用 mainWindow 可能作用到另一个窗口，甚至作用在已销毁的窗口上
 * 直接抛错 —— 而这条链路上用户已经没有系统标题栏可以兜底了。
 */
function registerWindowControlIpc() {
  const windowFor = event => {
    assertTrustedSender(event)
    const win = BrowserWindow.fromWebContents(event.sender)
    if (!win || win.isDestroyed()) throw new Error('no-window')
    return win
  }

  ipcMain.handle(WINDOW_CHANNELS.minimize, event => {
    windowFor(event).minimize()
    return true
  })

  ipcMain.handle(WINDOW_CHANNELS.toggleMaximize, event => {
    const win = windowFor(event)
    // 对话框（配置页/错误页）不可最大化：直接回当前状态，让按钮维持原样，
    // 而不是 throw —— 页面没必要为"这个窗口不能最大化"弹一个错误。
    if (!win.isMaximizable()) return windowStateOf(win)
    if (win.isMaximized()) win.unmaximize()
    else win.maximize()
    return windowStateOf(win)
  })

  ipcMain.handle(WINDOW_CHANNELS.close, event => {
    windowFor(event).close()
    return true
  })

  ipcMain.handle(WINDOW_CHANNELS.getState, event => windowStateOf(windowFor(event)))
}

/**
 * 可选模块接线：components.cjs / secrets.cjs / inference-proxy.cjs 由另一个
 * worktree 实现并按需发布。本文件只 require + try/catch 接线，绝不在这里写它们的实现，
 * 模块不存在时安静降级（未安装本地组件是用户的正常状态）。
 */
const optionalModules = new Map()
function loadOptionalModule(name) {
  if (optionalModules.has(name)) return optionalModules.get(name)
  let mod = null
  try {
    mod = require(name)
  } catch (err) {
    logMain('info', `optional module ${name} unavailable: ${err?.message || err}`)
  }
  optionalModules.set(name, mod)
  return mod
}

/**
 * 启动本地后端（mode=local）。
 *
 * 启动回调由 W4 的 components.cjs 提供；这里全部走可选探测 —— 模块缺失、接口缺失、
 * 启动抛错都要变成一条可读状态再显示本地错误页，而不是让主进程崩掉。
 *
 * **返回值的两条语义必须分清**（本轮改的就是这条）：
 *   - `null`  = 这条链路**不适用**（壳里没有 local-stack / components，或这台机器
 *     根本没有网关二进制，或引导器运行时还没装）→ 调用方才允许走 desktop-local core；
 *   - **抛错** = 真的试过并且失败了 → 绝不回退。回退会拉起第二套 PG/Redis，
 *     还会把"引擎没起来"这种必须让用户知道的细节全部丢掉。
 * 过去这里把抛错也吞成 null，于是打包态每次引擎失败都变成"界面能开但半数是坏的"。
 */
async function tryStartGoStack(options = {}) {
  const stack = loadOptionalModule('./local-stack.cjs')
  const components = loadOptionalModule('./components.cjs')
  if (!stack || !components) return null

  // 诊断出口：重启第几次、为什么放弃，这些只在 main.log 里查得到。
  // 不注入就静默丢弃 —— 打包态 stdout 没有接收方。
  if (typeof stack._setLog === 'function') {
    stack._setLog(msg => logMain('info', msg))
  }

  const gatewayExe = resolveGatewayExe()
  if (!gatewayExe) {
    logMain('info', '本地网关不可用（未找到 chiron.exe），退回 desktop-local core')
    return null
  }

  let launch
  try {
    // 用 prepareCoreLaunch 而不是裸 resolveCoreLaunch：全新安装时 venv 还不存在，
    // 后者必然抛错，那时若直接回退到老路径，用户第一次启动拿到的是只有 desktop-local
    // 的**半套**界面（网关那侧的 skills/graphs/kb/workflows 全缺），而且引擎依赖
    // 也永远轮不到装。这里先按需装好 core，装完仍然拿不到启动信息才算这条链路不适用。
    launch = await components.prepareCoreLaunch(options)
  } catch (err) {
    // **必须把真因抛出去，不能 return null**：回退到 desktop-local core 的那条老路径
    // 已经随业务层删除（见 startLocalBackend 的注释：这里刻意没有回退分支）。返回 null
    // 只会让调用方落到「本地网关不可用：未找到 chiron 二进制或本地运行时尚未就绪」这句
    // 笼统文案上。真机现场就是这么被误导的：实际失败是"装依赖时 PyPI 超时"，界面却说
    // 二进制的不是，用户照着提示去查安装包完整性，永远查不到问题。
    logMain('info', `引导器运行时不可用：${err?.message || err}`)
    const failure = new Error(err?.message || String(err))
    // reason 透传：安装失败（runtime-unavailable）与二进制缺失（gateway-unavailable）
    // 在恢复对话框里是两件完全不同的事，不能被合并成同一句提示。
    failure.reason = err?.reason || 'runtime-unavailable'
    failure.runtimeFailure = err
    throw failure
  }

  const dataDir = resolveLocalDataDir(options.dataDir)

  // 引擎的依赖是**按需**装的（用到才装，见 components.ensureEngineRuntime），
  // 进度沿用同一条推送通道：首启弹了安装窗的话，这一段就显示在同一个窗里。
  // 装失败会抛 —— 由 startLocalBackend 转成可读状态，这里不吞。
  const engineLaunch = await prepareEngine(components, options)

  // 知识库检索服务（pageindex-service）**也要按需装**，理由同引擎：它有自己的 venv
  // （pageindex → litellm 要求 openai<3，与引擎的 openai 3.x 无法共存）。
  //
  // 这里原来是直接 `resolveKnowledgeServiceLaunch()` —— 那个函数**只查不装**，于是
  // 首启必然返回 null，检索服务从没起来过，引擎侧 `KNOWLEDGE_SERVICE_URL` 为空，
  // 用户在"自托管"下看到的是一句内部变量名。现在先装再用。
  //
  // 它不是强依赖：装不上也继续，只是知识库的建索引/检索不可用（建库与上传照常）。
  let knowledgeLaunch = null
  try {
    const knowledgeRuntime = await components.ensureKnowledgeServiceRuntime({
      userDataPath: app.getPath('userData'),
      onRuntimeStage: options.onRuntimeStage,
      onRuntimeLine: options.onRuntimeLine,
      indexUrl: options.indexUrl,
      signal: options.signal,
    })
    if (!knowledgeRuntime.ok) {
      // 只记日志：这条链没有会把该状态渲染出去的消费者，凭空虚设一个字段等于留死代码。
      // 用户侧看到的是知识库页的"服务不可用"，而定位问题看这行日志。
      logMain('warn', `知识库索引服务未就绪：${knowledgeRuntime.message || knowledgeRuntime.reason}`)
    }
    knowledgeLaunch = components.resolveKnowledgeServiceLaunch({
      userDataPath: app.getPath('userData'),
    })
  } catch (err) {
    // 安装器本身出错也不该拖垮本地模式
    logMain('warn', `知识库索引服务准备失败：${err?.message || err}`)
  }

  try {
      // 组件管理控制面（loopback + 随机 token）：主进程是本地组件的执行器，网关
      // /v1/admin/components* 通过它代理启停/配置/日志。创建失败不阻断本地栈启动
      //（组件页退化为 managedBy=external 的只读展示）。
      let controlChannel = null
      try {
          const componentControlModule = loadOptionalModule('./component-control.cjs')
          if (componentControlModule) {
              const daemonClient = componentControlModule.createDesktopComponentDaemon({
                  launcher: launch,
                  dataDir,
                  env: componentControlModule.resolveComponentEnv
                      ? componentControlModule.resolveComponentEnv({candidates: componentSourceCandidates()})
                      : undefined,
                  log: msg => logMain('info', msg),
              })
              localComponentControl = componentControlModule.createComponentControl({
                  stack,
                  dataDir,
                  daemon: daemonClient,
                  log: msg => logMain('info', msg),
              })
              controlChannel = await componentControlModule.startControlServer(localComponentControl)
              localComponentControlChannel = controlChannel
              logMain('info', `本地组件控制通道已就绪：${controlChannel.url}`)
          }
      } catch (err) {
          logMain('warn', `本地组件控制通道不可用：${err?.message || err}`)
          try {
              if (localComponentControl && typeof localComponentControl.close === 'function') localComponentControl.close()
          } catch {
              /* ignore */
          }
          localComponentControl = null
          controlChannel = null
          localComponentControlChannel = null
      }

    // 端口稳定性是局域网访问的前提：反代/书签/防火墙规则都指向一个端口，
    // 每次启动换号会让整站静默不可达。优先级：
    //   显式 options.gatewayPort → CHIRON_GATEWAY_PORT → 上次使用的端口（仍空闲时）
    //   → 随机空闲端口。
    const fixedPort = Number(process.env.CHIRON_GATEWAY_PORT || 0)
    let port =
      Number(options.gatewayPort) > 0
        ? Number(options.gatewayPort)
        : fixedPort > 0
          ? fixedPort
          : 0
    if (!port) {
      const preferred = readPreferredGatewayPort(dataDir)
      if (preferred && (await components.isPortAvailable(preferred))) {
        port = preferred
      }
    }
    if (!port) port = await components.pickFreePort()
    rememberGatewayPort(dataDir, port)

    // APP_SECRET 提前取好：知识库模型的网关回查要用它派生的 INTERNAL_TOKEN
    // （与网关 `deriveSubsecret` 同算法，见 local-stack.cjs）。
    const appSecret = ensureAppSecret(dataDir)
    const started = await stack.startLocalStack({
        resourcesDir: appResourcesDir(),
      launcher: { command: launch.command, cwd: launch.cwd },
      dataDir,
      exe: gatewayExe,
      port,
      appSecret,
      engine: engineLaunch || undefined,
      knowledge: knowledgeLaunch || undefined,
      // 桌面态的模型配置在 safeStorage 里（`secrets.bin`），`local-stack.cjs` 是纯
      // Node 模块读不到 —— 必须在这里解密后交下去。缺了它 pageindex-search 会自报
      // `status: "disabled"`，知识库建索引全部失败。
      // 两路来源（同源口径）：本地「设置 → 本地模型」（secrets.bin）＞网关 /models。
      // 后者是管理员在 /models 配的那份，也是 pageindex `/healthz` 判就绪的唯一权威。
      knowledgeSecrets:
        (await resolveKnowledgeSecrets({
          gatewayBaseUrl:
            typeof stack.getStackState === 'function' ? stack.getStackState()?.gateway?.baseUrl || '' : '',
          internalToken:
            typeof stack.deriveSubsecret === 'function'
              ? stack.deriveSubsecret(appSecret, 'chiron-internal')
              : '',
        })) || undefined,
        // 网关托管前端产物（打包态 resources/app.asar.unpacked/dist）：分享链接必须有一个别人也能打开的宿主，
      // 否则链接只能是 file://，换台机器就是「找不到文件」。空串 = 不托管。
      webRoot: resolveWebRoot(),
      onEngineExit: notifyEngineExit,
      // 自愈放弃才通知：这条是"放弃了"，与上一条"抖了一下"必须能区分开。
      onSupervisorGiveUp: notifySupervisorGiveUp,
      // 内嵌浏览器的两个端点（P3 靠前者把页面变成"用户眼前那一块"，P4 靠后者
      // 把每一步操作画出来）。都可能是空串 —— 引擎侧会各自降级，不会因此起不来。
      env: await browserEngineEnv(),
        // 组件管理：控制通道地址/令牌只给网关（local-stack 的 buildGatewayEnv 单独注入，
        // 不进入引擎/组件的 env）；desired/env 用于启动时按用户意图跳过已停组件并注入配置。
        componentControl: controlChannel ? {url: controlChannel.url, token: controlChannel.token} : undefined,
        componentDesired: localComponentControl ? localComponentControl.componentDesired() : undefined,
        componentEnv: localComponentControl ? localComponentControl.componentEnvMap() : undefined,
    })

      // 栈已就绪：对初始启动失败的可选组件安排有限后台重试（降级启动不重试）。
      if (
          !started.degraded &&
          localComponentControl &&
          typeof localComponentControl.scheduleReconcile === 'function'
      ) {
          localComponentControl.scheduleReconcile()
      }

    logMain(
      'info',
      `本地网关就绪 ${started.baseUrl}（pg=${started.launcher?.pgBackend} redis=${started.launcher?.redisBackend}）`,
    )
    // PG、Redis、引擎都是强依赖，能走到这里说明三者都起来了（缺一个 startLocalStack 就会抛）
    logMain('info', `python-engine 就绪 ${started.engine?.address || '（接管既有实例）'}`)
    // schema 漂移：网关活着但业务路径全 503。**不当作启动失败** —— 让窗口照常打开，
    // 前端的路由跳转器会探 /healthz 并把人送到 /schema-mismatch，那里有 expected/actual
    // 与修复命令。走失败路径只会得到一句"本地后端未就绪"，真因又丢掉。
    if (started.schemaMismatch) {
      logMain(
        'warn',
        `网关 schema 漂移：expected=${started.schemaMismatch.expected} ` +
          `actual=${started.schemaMismatch.actual}（前端会跳到 /schema-mismatch）`,
      )
    }
    // 新一轮运行重新计一次提示额度：上一轮崩过不该让这一轮的崩溃从此无声
    engineExitNotified = false
    return {
      ok: true,
      baseUrl: started.baseUrl,
      token: '',
      dataDir,
      // 进程归属标记：PG/Redis/引擎/网关由 local-stack.cjs 拉起，停止也必须走它
      //（见 stopLocalBackend 的注释 —— 停错那套等于什么都没停）。
      via: 'go-stack',
      reason: '',
      message: '',
      // 透传漂移详情（见 local-stack.cjs 的 GATEWAY_SCHEMA_PATH）：窗口照常打开，
      // 界面侧由前端跳转器接手；这里只留一份给日志与排障看。
      schemaMismatch: started.schemaMismatch || null,
        // 降级模式（数据栈失败后最小网关服务）：窗口照常打开，前端跳转器会送到「启动中心」。
        degraded: Boolean(started.degraded),
        degradedMessage: started.degraded ? String(started.message || '') : '',
    }
  } catch (err) {
    const message = err?.message || String(err)
    logMain('error', `本地网关启动失败：${message}`)
      // 启动失败时把组件控制通道与守护进程子进程收掉：失败态不该留下半套控制面。
      try {
          if (localComponentControlChannel && typeof localComponentControlChannel.close === 'function') {
              await localComponentControlChannel.close()
          }
      } catch {
          /* ignore */
      }
      localComponentControlChannel = null
      try {
          if (localComponentControl && typeof localComponentControl.close === 'function') {
              localComponentControl.close()
          }
      } catch {
          /* ignore */
      }
      localComponentControl = null
    // 带 reason 往上抛：startLocalBackend 会把它放进返回状态，恢复对话框与错误页
    // 才有的可显示；只留一句"启动失败"等于让用户对着黑箱猜。
    const error = err instanceof Error ? err : new Error(message)
    error.reason = error.reason || 'gateway-stack-failed'
    throw error
  }
}

/**
 * 找 Go 网关可执行文件。
 *
 * 打包态在 `resources/chiron.exe`（见 electron-builder.yml 的 extraResources），
 * 开发态在仓库根。找不到就返回空串，由调用方退回旧路径。
 */
function resolveGatewayExe() {
  const exeName = process.platform === 'win32' ? 'chiron.exe' : 'chiron'
  const candidates = []
  if (process.resourcesPath) candidates.push(path.join(process.resourcesPath, exeName))
  candidates.push(path.join(__dirname, '..', '..', exeName))
  for (const candidate of candidates) {
    if (fs.existsSync(candidate)) return candidate
  }
  return ''
}

/**
 * 找前端产物目录（含 index.html），交给网关托管（`CHIRON_WEB_ROOT`）。
 *
 * **为什么不能直接给 asar 里的 `dist/` 路径**：asar 是归档格式，只有 Node 的 fs 能透明读，
 * Go 子进程用普通文件 API 打不开 —— 交给它一个 asar 内路径，结果是"托管成功但永远
 * 404"。所以 electron-builder.yml 用 `asarUnpack: dist/**` 把 `dist/` 解包到
 * `resources/app.asar.unpacked/dist`（真实文件，不再额外复制一份 `resources/web`），
 * 这里按那个路径找；开发态回落到源码目录的 `dist/`。
 *
 * 实现**只有一份**（`local-stack.cjs::resolveWebRoot`）：网关 spawn 环境的
 * `CHIRON_WEB_ROOT` 用同一个函数算，两处各拼一份路径就会静默漂移
 * （改了一处、另一处仍指向旧位置）。
 * 找不到就返回空串：网关不托管，本地栈照常启动（分享链接退化为不可对外）。
 */
/**
 * 随包资源根。
 *
 * 打包态是 `process.resourcesPath`（electron-builder 的 extraResources 落点）；
 * 开发态没有 resourcesPath 下的 assets（`electron:dev` 直接跑源码），回退到
 * `frontend-vue/assets` —— ripgrep / cua-driver 的二进制在那里。
 * 不传这个值时 local-stack 只能拼出 `<process.resourcesPath>/ripgrep/...`，
 * 开发态永远找不到二进制，`RIPGREP_ENABLED=true` 也会退回内置扫描。
 */
function appResourcesDir() {
    if (app.isPackaged) return process.resourcesPath
    try {
        const devAssets = path.join(__dirname, '..', 'assets')
        if (fs.existsSync(devAssets)) return devAssets
    } catch {
        // 极端路径下 existsSync 也可能抛（权限/盘符），退回打包口径。
    }
    return process.resourcesPath
}

function resolveWebRoot() {
  const stack = loadOptionalModule('./local-stack.cjs')
  if (!stack || typeof stack.resolveWebRoot !== 'function') return ''
  return stack.resolveWebRoot({
      resourcesDir: appResourcesDir(),
    devDist: path.join(__dirname, '..', 'dist'),
  })
}

/**
 * 引擎就位：**用到才装**，然后给出启动信息。
 *
 * 解释器选择与依赖安装都在 `components.cjs`（`ensureEngineRuntime` /
 * `resolveEngineLaunch`）：那里才有"随包 vs 开发态"的唯一判据，写在两处必然漂移。
 * 壳这一层只做两件事 —— 起栈之前把依赖装上（进度照样推给进度窗），
 * 以及把装不出来时的原因**如实上抛**（不吞掉、不回退）。
 *
 * 返回 null 只有一种含义：这台机器上没有可用的 python-engine（既没随包源码也没有
 * 开发态源码）。网关随后会因"引擎未启动"整体失败，而不是悄悄少一块功能。
 */
async function prepareEngine(components, options) {
  await components.ensureEngineRuntime(options)
  return components.resolveEngineLaunch({ userDataPath: app.getPath('userData') })
}

/**
 * 把用户在「设置 → 本地模型」里配的模型，解析成知识库服务要的三项。
 *
 * **为什么必须由主进程来做**：模型配置存在 safeStorage 加密的 `secrets.bin`
 * （`secrets.cjs`），而 `local-stack.cjs` 是纯 Node 模块（单测里没有 Electron
 * 运行时），读不了它。所以解密只能在壳这一层完成，再把解析结果交下去。
 *
 * **为什么以前不生效**：`buildKnowledgeServiceEnv` 只从 `process.env` 取
 * `OPENAI_MODEL` / `LLM_MODEL` —— 打包态从开始菜单启动根本没有 shell 可以设，
 * 于是 pageindex-search 虽然起来了、端口也通，`/healthz` 却回
 * `status: "disabled"`（`selfhosted_ready()` 要 index/chat 两个模型名都非空），
 * 建索引全部失败。桌面用户看到的只有"知识库服务不可用"。
 *
 * 返回 `null` 表示"没配过 / 读不到"，调用方据此退回环境变量那条老路径。
 * **绝不记录 apiKey**（契约 §8：provider key 不进日志）。
 */
async function resolveKnowledgeSecrets(options = {}) {
  const mod = loadOptionalModule('./secrets.cjs')
  if (!mod || typeof mod.readSecrets !== 'function') return null
  let secrets
  try {
    secrets = await mod.readSecrets()
  } catch (err) {
    logMain('warn', `读取模型配置失败，知识库将退回环境变量: ${err?.message || err}`)
    return null
  }
  if (!secrets || typeof secrets !== 'object') {
    // 没有本地模型配置不等于"没有模型"：权威源在网关 PG（见下方 fetchGatewayKnowledgeModel）
    return fetchGatewayKnowledgeModel(options.gatewayBaseUrl, options.internalToken)
  }

  const providers = secrets.providers && typeof secrets.providers === 'object' ? secrets.providers : {}
  const pick = name => (providers[name] && typeof providers[name] === 'object' ? providers[name] : null)
  // 与 inference-proxy 同一套别名口径：openai 与 openai-compatible 是同一个桶
  const active = String(secrets.active || '').trim().toLowerCase()
  const wanted = active === 'openai' ? 'openai-compatible' : active
  const entry =
    pick(wanted) ||
    pick('openai-compatible') ||
    pick('openai') ||
    pick('ollama')
  if (!entry) return null

  const model = String(entry.model || '').trim()
  if (!model) return fetchGatewayKnowledgeModel(options.gatewayBaseUrl, options.internalToken)
  return {
    model,
    baseUrl: String(entry.baseUrl || '').trim(),
    apiKey: String(entry.apiKey || '').trim(),
  }
}

/**
 * 从网关取「这台机器上第一个可用 chat 模型」（权威源 = PG 的 llm_models）。
 *
 * **为什么需要这一路**：`secrets.bin` 里只有用户在「本地模型」页手工填的那一份；
 * 管理员在 /models 配的模型（provider + key + base_url）根本不在那儿。只读 secrets.bin
 * 的结果就是 pageindex 拿到空模型、`/healthz` 回 disabled —— 即"配了模型却说没配"。
 *
 * 与 `run.py::fetch_gateway_knowledge_model` 读的是**同一个端点**，因此两条启动路径
 * （本机直跑 / 桌面）不会各自理解"哪个模型算可用"。
 *
 * 网关尚未就绪是**正常情况**（检索服务先于网关启动）：返回 null，由检索服务自己
 * 在首次需要模型时回查（`pageindex-service/app/models.py`，带短负缓存）。
 * 绝不抛：这一路失败只是"少一份配置"，不能让本地栈启动失败。
 */
async function fetchGatewayKnowledgeModel(baseUrl, internalToken = '') {
  const base = String(baseUrl || process.env.CHIRON_GATEWAY_URL || process.env.GATEWAY_INTERNAL_URL || '')
    .trim()
    .replace(/\/+$/, '')
  if (!base) return null
  const token = String(internalToken || process.env.INTERNAL_TOKEN || '').trim()
  if (!token) return null
  try {
    const resp = await runtime().fetch(`${base}/v1/internal/knowledge-model`, {
      headers: { 'X-Internal-Token': token, Accept: 'application/json' },
      signal: AbortSignal.timeout ? AbortSignal.timeout(3000) : undefined,
    })
    if (!resp.ok) return null
    const body = await resp.json()
    const payload = body && typeof body.data === 'object' && body.data ? body.data : body
    if (!payload || !payload.available || !payload.chat_model) return null
    return {
      model: String(payload.chat_model || '').trim(),
      baseUrl: String(payload.base_url || '').trim(),
      apiKey: String(payload.api_key || '').trim(),
    }
  } catch (err) {
    logMain('info', `网关模型配置不可用（检索服务会自行重试）：${err?.message || err}`)
    return null
  }
}

/**
 * 取（或首次生成）网关的 APP_SECRET。
 *
 * 必须**跨重启稳定**：JWT_SECRET 与 INTERNAL_TOKEN 都由它派生，每次启动换新密钥
 * 会让所有已登录会话失效、用户被反复踢下线。
 * 长度 32 是网关的硬要求（`config/config.go` 强制），生成的 hex 有 64 字符。
 */
function ensureAppSecret(dataDir) {
  const file = path.join(dataDir, 'auth', 'app-secret')
  try {
    const existing = fs.readFileSync(file, 'utf8').trim()
    if (existing.length >= 32) return existing
  } catch {
    /* 不存在则生成 */
  }
  const secret = crypto.randomBytes(32).toString('hex')
  try {
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, secret, { mode: 0o600 })
  } catch (err) {
    logMain('warn', `无法持久化 APP_SECRET：${err?.message || err}`)
  }
  return secret
}

/**
 * 本地数据目录：`<userData>/local`，或被显式指定时用指定的那个。
 *
 * 抽成函数是因为它现在有**三个**读者，而它们必须指向同一处：
 *   - `startLocalBackend` 把它交给 `startLocalStack`（引擎/网关的落盘路径全在它下面）；
 *   - 引擎开关配置 `engine-env.json` 写在它里面（`engine-env.cjs`）；
 *   - 清空数据 / 账户验证失败时要把这个路径告诉用户。
 *
 * 三处各写一遍 `path.join(app.getPath('userData'), 'local')` 的后果是：
 * 以后改目录名会漏掉一处，于是"界面上设了开关但引擎没读到"——而那条链上
 * 没有任何报错，只有行为不对。
 */
function resolveLocalDataDir(explicit) {
  return explicit ? String(explicit) : path.join(app.getPath('userData'), 'local')
}

/**
 * 本地组件源（pageindex / langextract 安装源）候选目录。
 *
 * 组件包不进仓库（体积大且需发布者签名），由 desktop-local/scripts/build_component.py
 * 产出后放到以下任一位置即可被自动发现，不用手工设置 system 环境变量：
 *   - 打包态 resources/components（electron-builder.yml 的 extraResources 已拷入）
 *   - 开发态 desktop-local/dist/components（build_component.py 默认输出目录）
 *   - 开发态 frontend-vue/components（electron-builder extraResources 的源目录）
 *   - <userData>/components-source（用户手工放置）
 * 只有真实存在且包含组件包的目录才会被 resolveComponentEnv 选中注入。
 */
function componentSourceCandidates() {
    const candidates = []
    try {
        candidates.push(path.join(app.getPath('userData'), 'components-source'))
    } catch {
        /* userData 不可用时忽略该候选 */
    }
    if (app.isPackaged && process.resourcesPath) {
        candidates.push(path.join(process.resourcesPath, 'components'))
    }
    candidates.push(path.join(__dirname, '..', '..', 'desktop-local', 'dist', 'components'))
    candidates.push(path.join(__dirname, '..', 'components'))
    return candidates
}

/** 上次成功使用的网关端口偏好（跨正常退出保留，供下次启动复用）。 */
const GATEWAY_PORT_PREF_FILENAME = 'gateway-port.pref'

function readPreferredGatewayPort(dataDir) {
  try {
    const raw = fs.readFileSync(path.join(String(dataDir || ''), GATEWAY_PORT_PREF_FILENAME), 'utf8').trim()
    const port = Number(raw)
    return Number.isInteger(port) && port > 0 && port < 65536 ? port : 0
  } catch {
    return 0
  }
}

function rememberGatewayPort(dataDir, port) {
  const value = Number(port)
  if (!dataDir || !Number.isInteger(value) || value <= 0) return
  const target = path.join(String(dataDir), GATEWAY_PORT_PREF_FILENAME)
  try {
    fs.mkdirSync(path.dirname(target), { recursive: true })
    fs.writeFileSync(target, String(value), { encoding: 'utf8', mode: 0o600 })
  } catch {
    /* 端口偏好只求"尽量稳定"，写不了不影响本次启动 */
  }
}

async function startLocalBackend(options = {}) {
  // 显式守卫：云端模式下**一律不启动**本地 core（以及它拉起的 PG / redis）。
  // 调用点目前都在 `currentMode === 'local'` 分支里，但这条不变量不能只靠调用方自律 ——
  // 以后新增一处调用就可能让云端用户白起一套数据库。放在这里，误用会立刻变成可读状态。
  if (currentMode !== 'local') {
    return {
      ok: false,
      baseUrl: '',
      token: '',
      dataDir: '',
      reason: 'not-local',
      message: `当前是${currentMode}模式，不启动本地后端`,
    }
  }
  const components = loadOptionalModule('./components.cjs')
  if (!components) {
    return {
      ok: false,
      baseUrl: '',
      token: '',
      dataDir: '',
      reason: 'components-missing',
      message: '本地组件未随此版本安装',
    }
  }
  // 本地模式**只有一条**启动链：引导器 → python-engine → Go 网关。
  //
  // 这里刻意没有回退分支。过去 `tryStartGoStack` 返回 null（找不到 chiron.exe /
  // 运行时没装）就会落到 desktop-local core 那条「自带 HTTP 服务」的老路径上，
  // 而那条路径已经随业务层一起删除（见 desktop-local/app/launcher.py 的模块文档：
  // 引导器只起 PG/Redis，不再提供任何 HTTP 端点）。留着回退只会让"网关二进制缺失"
  // 这个真实故障变成"起来了但所有业务端点 404"，用户和日志都无从判断。
  //
  // 因此：能起就起，起不来就把可读原因交回去（恢复对话框与错误页据此显示）。
  try {
    const goStack = await tryStartGoStack(options)
    if (goStack && goStack.ok) return goStack
  } catch (err) {
    const message = err?.message || String(err)
    logMain('error', `本地网关链路失败：${message}`)
    // 用户主动取消要能和真正的失败区分开：它的正确反应是"回到界面/再试一次"，
    // 而不是"排查安装包"。取消时不再弹恢复对话框（见启动循环里的 cancelled 分支）。
    const cancelled = isAbortError(err) || /安装已被取消|用户取消了这次安装/.test(message)
    return {
      ok: false,
      baseUrl: '',
      token: '',
      dataDir: '',
      reason: cancelled ? 'install-cancelled' : err?.reason || 'stack-failed',
      message,
    }
  }

  // tryStartGoStack 返回 null 只有两种可能（见其注释）：缺网关二进制、或缺运行时。
  // 两种情况都必须让用户看到具体缺什么，而不是静默降级。
  return {
    ok: false,
    baseUrl: '',
    token: '',
    dataDir: '',
    reason: 'gateway-unavailable',
    message:
      '本地网关不可用：未找到 chiron 二进制或本地运行时尚未就绪。' +
      '请确认安装包完整（resources/chiron），或先执行一次运行时安装后重启应用。',
  }
}

/**
 * 建启动加载窗。
 *
 * 加载页不需要 preload（没有 IPC 能力面），也不需要联网。页面路径优先用构建产物
 * dist/index.html（打包态必然存在），开发环境未构建时退回源码 index.html ——
 * 两者都包含 .boot-loader 的首屏 CSS 与内联主题脚本。
 */
function openSplashWindow() {
    if (splashWindow && !splashWindow.isDestroyed()) return splashWindow
    const startedAt = Date.now()
    const ses = session.fromPartition(SPLASH_PARTITION)
    if (!splashSessionConfigured) {
        splashSessionConfigured = true
        // 只放行文档/样式等资源，挡掉 <script src>（Vite 入口）与预加载模块：
        // 这里要的是首帧加载动画，不是主应用。内联主题脚本不产生网络请求，照常执行。
        ses.webRequest.onBeforeRequest({urls: ['<all_urls>']}, (details, callback) => {
            callback({cancel: details.resourceType === 'script'})
        })
    }
    const builtPage = path.join(__dirname, '..', 'dist', 'index.html')
    const page = fs.existsSync(builtPage) ? builtPage : path.join(__dirname, '..', 'index.html')

    let win
    try {
        win = new BrowserWindow({
            width: 420,
            height: 420,
            resizable: false,
            movable: true,
            minimizable: false,
            maximizable: false,
            fullscreenable: false,
            frame: false,
            show: false,
            center: true,
            skipTaskbar: true,
            backgroundColor: nativeTheme.shouldUseDarkColors ? WINDOW_BACKGROUND : '#f8f8f8',
            title: 'Chiron',
            webPreferences: {
                partition: SPLASH_PARTITION,
                contextIsolation: true,
                nodeIntegration: false,
                sandbox: true,
                devTools: isDev,
            },
        })
    } catch (err) {
        logMain('warn', `splash window create failed: ${err?.message || err}`)
        return null
    }
    splashWindow = win

    const reveal = () => {
        if (splashWindow !== win || win.isDestroyed()) return
        if (splashRevealTimer) {
            clearTimeout(splashRevealTimer)
            splashRevealTimer = null
        }
        if (!win.isVisible()) {
            win.show()
            logMain('info', `splash window shown in ${Date.now() - startedAt}ms`)
        }
    }
    win.once('ready-to-show', reveal)
    // 兜底：渲染首帧偶发慢时也保证启动期屏幕上不是空的
    splashRevealTimer = setTimeout(reveal, 800)
    win.on('closed', () => {
        if (splashRevealTimer) {
            clearTimeout(splashRevealTimer)
            splashRevealTimer = null
        }
        if (splashWindow === win) splashWindow = null
    })
    win.loadFile(page).catch(err => {
        logMain('warn', `splash page load failed: ${err?.message || err}`)
    })
    return win
}

/** 主窗口或安装窗口已经能显示时调用：关掉启动加载窗，避免两个窗口叠在一起 */
function closeSplashWindow() {
    const win = splashWindow
    splashWindow = null
    if (splashRevealTimer) {
        clearTimeout(splashRevealTimer)
        splashRevealTimer = null
    }
    if (win && !win.isDestroyed()) win.destroy()
}

/**
 * 建安装进度窗口。
 *
 * 为什么单独建一个 520×620 的窗口而不是复用主窗口：安装发生在 createWindow 之前，
 * 那时主窗口还不存在；而安装一旦开始就是几分钟的网络下载，没有反馈会被当成卡死。
 * 装完立刻销毁，主界面完全不感知它的存在。
 */
function openInstallWindow() {
  if (installWindow && !installWindow.isDestroyed()) return installWindow
  installWindow = new BrowserWindow({
    width: 520,
    height: 620,
    resizable: false,
    maximizable: false,
    fullscreenable: false,
    backgroundColor: WINDOW_BACKGROUND,
    show: false,
    title: 'Chiron — 正在准备本地环境',
    webPreferences: {
      preload: path.join(__dirname, 'preload.cjs'),
      partition: partitionFor('local'),
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: false,
      // 进度页也用 preload 的订阅能力；模式按 local 注入，与它实际服务的东西一致
      additionalArguments: [`${MODE_ARG_PREFIX}local`, `${TITLEBAR_ARG_PREFIX}native`],
    },
  })
  installWindow.once('ready-to-show', () => {
      closeSplashWindow()
    if (installWindow && !installWindow.isDestroyed()) installWindow.show()
  })
  installWindow.on('closed', () => {
    installWindow = null
  })
  installWindow.loadFile(path.join(__dirname, 'install.html')).catch(err => {
    logMain('warn', `install page load failed: ${err?.message || err}`)
  })
  return installWindow
}

/** 关掉进度窗口。安装结束（成功或失败）必须调，否则它会一直盖在屏幕上 */
function closeInstallWindow() {
  const win = installWindow
  installWindow = null
  if (win && !win.isDestroyed()) win.destroy()
}

/**
 * 把安装阶段推给进度窗口。
 * 窗口不在就丢弃：安装也可能由"重启本地后端"触发，那时用户已经在主界面里了。
 */
function broadcastRuntimeStage(info) {
  const win = installWindow
  if (!win || win.isDestroyed()) return
  try {
    win.webContents.send(RUNTIME_STAGE_CHANNEL, info)
  } catch {
    /* 窗口正在销毁：进度丢了不影响安装本身 */
  }
}

/**
/** 判断一个错误是不是「用户取消」：AbortError 或我们自己的取消文案 */
function isAbortError(err) {
  if (!err) return false
  if (err.name === 'AbortError') return true
  return err.code === 'ABORT_ERR'
}

/**
 * 本轮安装的取消与换源控制器。
 * 为什么用 AbortController 而不是在 IPC 里直接 `kill` 进程：安装链是
 * `prepareCoreLaunch → ensureRuntime → runCommand`，中间还夹着 uv 的解析/下载/安装
 * 三个阶段与引擎那一套。只有让信号沿着这条链一路透传，才能保证"取消"之后**不会**
 * 又在下一阶段悄悄拉起一个新进程。换源同理：它必须作用在**下一次**尝试上，
 * 所以先 abort 当前这轮，再由启动循环带着新 indexUrl 重跑。
 */
const runtimeInstallControl = {
  controller: null,
  indexUrl: '',

  /** 每次启动一轮安装前生成新的 controller；旧的必须已经 abort 掉 */
  reset() {
    if (this.controller) {
      try {
        this.controller.abort('安装已重新开始')
      } catch {
        /* 已经结束 */
      }
    }
    this.controller = new AbortController()
    return this.controller
  },

  cancel(reason = '用户取消了这次安装') {
    const controller = this.controller
    if (!controller || controller.signal.aborted) return { ok: false, reason: 'not-running' }
    try {
      controller.abort(reason)
    } catch {
      /* 忽略 */
    }
    logMain('info', `运行时安装已取消：${reason}`)
    return { ok: true }
  },

  signal() {
    return this.controller ? this.controller.signal : undefined
  },
}

/**
 * 安装页的"取消"。
 *
 * 取消后不退出应用：把进度窗关掉、让启动流程带着"用户取消"的结论往下走，
 * 于是主窗口的恢复对话框会出现（重试/退出）—— 用户随时能再来一次。
 */
function handleRuntimeCancel() {
  const result = runtimeInstallControl.cancel()
  if (result.ok) {
    broadcastRuntimeStage({
      stage: 'cancelled',
      message: '已取消安装。可以重试，或改用镜像源后重试。',
      failed: true,
      retryableWithMirror: true,
    })
  }
  return result
}

/**
 * 安装页的"改用国内镜像重试"。
 *
 * 只做两件事：记下用户选的源、中止当前这轮。真正的重跑由启动循环负责 ——
 * 在 IPC 里直接调 startLocalBackend 会绕过主流程的单实例与状态管理。
 */
function handleRuntimeMirrorRetry() {
  const mirror = PIP_INDEX_MIRRORS[0]
  if (!mirror) return { ok: false, reason: 'no-mirror' }
  runtimeInstallControl.indexUrl = mirror.url
  logMain('info', `运行时安装改用镜像源：${mirror.label} ${mirror.url}`)
  runtimeInstallControl.cancel(`改用镜像源 ${mirror.label} 重试`)
  return { ok: true, mirror }
}

/**
 * 只读询问：本地运行时现在能不能直接用。
 * 内部任何失败都当作"就绪"，让启动照原路走 —— 进度窗只是个提示，不该成为新的失败点。
 */
function inspectLocalRuntime() {
  const components = loadOptionalModule('./components.cjs')
  if (!components || typeof components.inspectLocalRuntime !== 'function') {
    return { ready: true, reason: 'unknown', message: '' }
  }
  try {
    const result = components.inspectLocalRuntime()
    // 就地改绑是"零成本修好、但用户永远看不见"的那类自愈：不在日志里留一行，
    // 下次出问题就没法区分"环境从没装过"与"绑定还跟着上一个包跑"。
    // 记的是 `rebinds`（core + 引擎两套）而不是 `result.binding`（只有最终返回那套）：
    // core 修好后函数会继续判引擎，返回值带的是引擎的绑定，core 那次就没人记了。
    for (const b of Array.isArray(result?.rebinds) ? result.rebinds : []) {
      if (!b || !b.rebound) continue
      logMain('info', `runtime python binding rebound (${b.target}): ${b.from} -> ${b.to}`)
    }
    return result && typeof result === 'object' ? result : { ready: true, reason: 'unknown', message: '' }
  } catch (err) {
    logMain('warn', `runtime inspect failed: ${err?.message || err}`)
    return { ready: true, reason: 'unknown', message: '' }
  }
}

/**
 * 停止本地后端：退出前与切换模式时都要调；没接线就当作已经停了。
 *
 * **两条链路各有各的停止函数，停错那套等于什么都没停。** 真机现场（Windows 安装包）：
 * 打包态走「引导器 → PG/Redis → 引擎 → Go 网关」，进程归 `local-stack.cjs` 所有，
 * 而这里过去只调 `components.stopCore` —— 那条链没起 core，`state.core` 为空，
 * stopCore 直接返回 false，日志照样打 `local backend stopped`。结果是退出之后
 * postgres 与 redis-server 仍在监听、仍占着 data dir；下一次启动又拉起一套 PG，
 * 两套实例抢同一个目录（本轮能连续启动成功只因为上一套是被我手动清掉的）。
 *
 * 现在按启动时记下的 `via` 分派，并把每一条的回收结果如实写进日志。
 * 是否要停只看 `localBackend.ok`（成功启动过才谈得上停）—— 归属是 ok 之后才会写的
 * 从属信息，拿它当入口闸门等于把不变量抄两份，改一处忘一处就回到"静默没停"。
 * `via` 为空 = 从没成功起过本地后端，没什么要停，直接返回 false（不打"stopped"）。
 */
async function stopLocalBackend() {
  if (localBackendStopped || !localBackend.ok) return false
  const ownership = localBackend
  localBackend = blankLocalBackend()
  localBackendStopped = true

  const via = ownership.via
  if (!via) {
    logMain('info', 'local backend 未曾成功启动，无需停止')
    return false
  }

  const stoppers = {
      'go-stack': async () => {
      const stack = loadOptionalModule('./local-stack.cjs')
          const result =
              stack && typeof stack.stopLocalStack === 'function' ? await stack.stopLocalStack() : null
          // 停栈同时关闭组件控制通道与控制器（含 desktop-local 组件守护进程）。
          const channel = localComponentControlChannel
          localComponentControlChannel = null
          if (channel && typeof channel.close === 'function') {
              try {
                  await channel.close()
              } catch {
                  /* ignore */
              }
          }
          const control = localComponentControl
          localComponentControl = null
          if (control && typeof control.close === 'function') {
              try {
                  control.close()
              } catch {
                  /* ignore */
              }
          }
          return result
    },
  }
  const stopper = stoppers[via]
  if (!stopper) {
    // 未知链路必须响：静默返回 true 就是上面那个 bug 的翻版（换了 owner 却没换停止函数）。
    logMain('warn', `本地后端链路未知（via=${via}），没有对应的停止函数：进程可能未被回收`)
    return false
  }

  try {
    const result = await stopper()
    if (result === null) {
      logMain('warn', `本地后端链路 ${via} 的停止函数不可用：进程可能未被回收`)
      return false
    }
    // go-stack 返回三条回收结果；core 返回布尔。有明细就打明细，别看板报"stopped"了事。
    const detail =
      via === 'go-stack' && result && typeof result === 'object'
        ? `（gateway=${Boolean(result.gatewayStopped)} engine=${Boolean(result.engineStopped)} launcher=${Boolean(result.launcherStopped)}）`
        : `（core=${Boolean(result)}）`
    logMain('info', `local backend stopped ${via}${detail}`)
    return true
  } catch (err) {
    logMain('warn', `local backend stop failed (${via}): ${err?.message || err}`)
    return false
  }
}

/**
 * 窗口 session 的通用配置：CORS/CSP 补头、权限、下载日志。
 *
 * 窗口用一个持久 partition（persist:chiron-local），所以这些监听必须挂在
 * 窗口真正使用的 session 上，不能再写死 session.defaultSession —— 否则补头会落在
 * 没人用的默认 session 上，界面会缺 CSP / CORS。
 */
function configureSession(partition) {
  const winSession = session.fromPartition(partition)
  if (configuredSessions.has(winSession)) return winSession
  configuredSessions.add(winSession)

  // 插件 UI 只读协议：chiron-plugin://<plugin>/<asset>。
  // 注册在窗口实际使用的 session 上（不是 defaultSession），分区之间互不串。
  pluginHost.registerProtocol(winSession)

  // 桌面壳从 file:// 访问 API：浏览器把 Origin 序列化成 null，后端 CORS 白名单
  // 不会为 null 返回 Access-Control-Allow-Origin，带 Authorization 的预检会被
  // 浏览器直接拒绝（表现为登录后所有请求失败）。这里只给用户配置的 API 前缀
  // 补上精确匹配的 null（不是 *），其它站点响应不受影响。
  winSession.webRequest.onHeadersReceived((details, callback) => {
    const responseHeaders = details.responseHeaders || {}
    const isApiRequest =
      currentApiUrl &&
      (details.url === currentApiUrl || details.url.startsWith(`${currentApiUrl}/`))
    if (isApiRequest) {
      responseHeaders['Access-Control-Allow-Origin'] = ['null']
    }
    // file:// 主文档默认没有 CSP，Electron 会直接报安全警告；只放行本地资源
    // 与用户配置的 API/WS origin，XSS 无法把数据外传到任意站点。
    // 判据抽在 shared.cjs：辅助页自带 meta CSP 且依赖内联脚本，注入响应头会让
    // 两者取交集后拒掉内联脚本，整页按钮静默失效（详见该函数的注释与单测）。
    if (shared.shouldInjectHeaderCsp(details)) {
      responseHeaders['Content-Security-Policy'] = [buildCsp()]
    }
    callback({ responseHeaders })
  })

  // 权限：只允许本地应用页面使用麦克风（语音输入）、剪贴板读写与全屏。
  //
  // 白名单本身在 `shared.cjs`（`ALLOWED_PERMISSIONS` / `isAllowedPermission`）：
  // 这些是 Chromium 的内部字符串名，写错一个不会报错、只会让对应能力静默失效，
  // 所以它必须被单测钉住 —— 而 main.cjs 一 require 就起 Electron，测不了。
  // 踩过的坑是 `clipboard-sanitized-write`：页面侧调 `navigator.clipboard.writeText()`，
  // Chromium 对外暴露的权限名就是它（不是 `clipboard-write`），漏了它桌面端
  // **所有复制按钮一起失效**，且不抛错、只在控制台留一条 unhandled rejection。
  winSession.setPermissionRequestHandler((wc, permission, callback, details) => {
    const requestingUrl = details?.requestingUrl || wc.getURL()
    if (!isTrustedUrl(requestingUrl) || !isAllowedPermission(permission)) {
      logMain('warn', `denied permission ${permission} from ${requestingUrl}`)
      callback(false)
      return
    }
    if (permission === 'media') {
      const types = details?.mediaTypes || []
      callback(types.length === 0 || types.every(type => type === 'audio'))
      return
    }
    callback(true)
  })
  winSession.setPermissionCheckHandler((wc, permission, requestingOrigin, details) => {
    const requestingUrl = details?.requestingUrl || wc.getURL() || requestingOrigin
    if (!isTrustedUrl(requestingUrl) || !isAllowedPermission(permission)) return false
    if (permission === 'media' && details?.mediaType === 'video') return false
    return true
  })

  // 下载走 Electron 默认保存流程，记录到本地日志便于排查
  winSession.on('will-download', (_event, item) => {
    logMain('info', `download start: ${item.getFilename()} ${item.getURL()}`)
    item.once('done', (_e, state) => {
      logMain(
        state === 'completed' ? 'info' : 'warn',
        `download ${state}: ${item.getFilename()} -> ${item.getSavePath()}`,
      )
    })
  })

  return winSession
}

/**
 * 首启选择运行模式（契约 §1）。
 *
 * 两种情形共用这一处询问，但**判据不同**：
 *   - 全新安装：磁盘上连配置文件都没有（`configExists=false`），用户从未选过 → 必须问；
 *   - 老配置迁移：有配置文件但没有 `mode` → 也必须问，且要提示它原来用的云端地址。
 *
 * 为什么不沿用 `needsMigration` 一个字段：它含 `configExists` 条件，全新安装恒为 false，
 * 结果就是"首启一声不响按默认值起步" —— 用户从未做过选择。这里改用 `needsModeChoice`
 * （只取决于 `modeChosen`），迁移文案再按 `needsMigration` 细分。
 *
 * 默认按钮是「本地模式」：本地是默认选项，但必须由用户确认后才继续。
 * 用户直接关掉对话框（取消）时按**本地**继续而不是退出应用 —— 点图标毫无反应
 * 比"按默认值开始"更糟，且模式随时可在菜单里切换、不会丢数据。
 */
async function askInitialMode(settings) {
  if (!settings.needsModeChoice) return false
  // 首启给出两条路：本机随包后端（免登录），或连接团队服务器（账密/API Key）。
  // 选远程后把「确认服务地址」排到本次启动最前面，建窗直接落到 setup。
  const { response } = await dialog.showMessageBox({
    type: 'question',
    title: '选择运行模式',
    message: '这台设备要如何运行 Chiron？',
    detail:
      '本地模式：数据与模型都在本机运行，免登录。\n' +
      '连接服务器：使用团队 Chiron 服务，用账号密码或 API Key 登录。',
    buttons: ['使用本地模式', '连接服务器'],
    defaultId: 0,
    cancelId: 0,
    noLink: true,
  })
  if (response === 1) {
    saveMode('cloud')
    markApiUrlPending(true)
    logMain('info', `initial mode recorded: cloud (was ${settings.mode})`)
  } else {
    saveMode('local')
    logMain('info', `initial mode recorded: local (was ${settings.mode})`)
  }
  return true
}

/** 菜单里的模式切换：默认保留本地数据（契约 §1 规定默认不删 userData/local） */
async function confirmModeSwitch(nextMode) {
  const label = nextMode === 'local' ? '本地模式' : '云端模式'
  const detail =
    nextMode === 'local'
      ? '应用会重启并尝试启动本机后端；本地组件未安装时会显示提示页。本地数据目录不会被删除。'
      : '应用会重启，并清空本地模式下的登录状态与缓存。本地数据目录不会被删除。'
  const { response } = await dialog.showMessageBox({
    type: 'question',
    title: '切换运行模式',
    message: `切换到${label}？`,
    detail,
    buttons: ['切换并重启', '取消'],
    defaultId: 1,
    cancelId: 1,
    noLink: true,
  })
  if (response !== 0) return
  try {
    await applyModeSwitch(nextMode, {})
  } catch (err) {
    dialog.showErrorBox('切换运行模式失败', err?.message || String(err))
  }
}

/** 记下最近一次本地后端的启动信息（契约 §1 的 local.lastStartedAt / local.dataDir） */
function recordLocalStart(status) {
  if (!status || !status.ok) return
  try {
    const patch = { local: { lastStartedAt: new Date().toISOString() } }
    if (status.dataDir) patch.local.dataDir = String(status.dataDir)
    saveDeviceSettings(patch)
  } catch (err) {
    logMain('warn', `record local start failed: ${err?.message || err}`)
  }
}

/**
 * 切换模式：清零离开模式的会话数据 → 写盘 → relaunch。
 * 实际流程在 mode-switch.cjs（可单测），这里只负责注入 Electron 侧的回调：
 * 停止本地后端是必须的，否则重启后两个后端会抢同一个数据目录。
 */
async function applyModeSwitch(mode, opts) {
  const result = await switchMode({
    nextMode: mode,
    deleteLocalData: Boolean(opts && opts.deleteLocalData),
    skipApiUrlConfirm: Boolean(opts && opts.skipApiUrlConfirm),
    stopBackend: async () => {
      if (currentMode === 'local') {
        // 标记由 stopLocalBackend 自己置位；这里再置一次只会掩盖"到底停没停"
        await stopLocalBackend()
      }
    },
    electron: { app, session },
    log: logMain,
  })
  return result
}

/** 重启应用（不改模式）：本地后端先停，避免 restart 后两个后端抢端口 */
function restartNow() {
  void (async () => {
    try {
      if (currentMode === 'local') {
        await stopLocalBackend()
      }
    } catch (err) {
      logMain('warn', `stop before restart failed: ${err?.message || err}`)
    }
    app.relaunch()
    // 让 IPC 回复先发出，再杀进程，否则渲染进程只会看到 "frame was disposed"
    setImmediate(() => app.exit(0))
  })()
}

/**
 * 本地模式启动失败时的恢复选项。
 * 用原生对话框而不是自建页面：这时前端 dist 还没被信任能跑（后端可能压根没起），
 * 而用户需要的是两个明确动作：重试 / 退出，不要静默卡在白屏上。
 * （云端模式已废除，原来那个「切回云端」的去路一并去掉。）
 */
async function askLocalBackendRecovery(status) {
  const actions = ['retry', 'quit']
  // 安装失败与二进制缺失要给**不同**的话术。原先两种情况都落到 reason='gateway-unavailable'
  // 上，文案一律让用户"确认安装包完整（resources/chiron）"—— 真机现场是 PyPI 超时导致
  // 装依赖失败，用户照着这句去查安装包，永远查不到问题所在。
  const installFailed =
    status?.reason === 'runtime-unavailable' || status?.reason === 'install-failed'
  const message = installFailed
    ? '本地运行时没能装好，Chiron 打不开主界面'
    : '本机后端没能启动，Chiron 打不开主界面'
  const hint = installFailed
    ? '这是首次启动准备 Python 环境时的失败，通常与网络有关（下载依赖超时）。\n' +
      '可以重试一次；若反复失败，请检查网络或在安装窗口里切换镜像源。'
    : '可以重试一次，或退出应用排查安装。'
  try {
    const { response } = await dialog.showMessageBox({
      type: 'warning',
      title: '本地模式未就绪',
      message,
      detail: `${status.message || '未知原因'}\n\n${hint}`,
      buttons: ['重试启动', '退出'],
      defaultId: 0,
      cancelId: 2,
      noLink: true,
    })
    return actions[response] || 'quit'
  } catch (err) {
    logMain('warn', `local recovery dialog failed: ${err?.message || err}`)
    return 'quit'
  }
}

/**
 * 引擎在**运行中**退出。
 *
 * 这是本地模式里最难自己发现的一种故障：界面还活着，网关还活着，只有聊天会在
 * SSE 上回一句"服务暂时不可用"、并把这一轮标成 failed —— 用户完全看不出原因。
 * 网关侧对引擎是按请求解析地址、不探活也不熔断，所以它自己也不会主动宣告引擎掉了。
 *
 * 所以这里做三件事：写一条**带退出码**的错误日志；只提示一次（反复崩不该弹一串窗）；
 * 给一个真的能按的按钮（重启应用），而不是只说"请重启"。
 */
let engineExitNotified = false

function notifyEngineExit(info = {}) {
  const how =
    info.code === null || info.code === undefined
      ? `信号 ${info.signal || '未知'}`
      : `退出码 ${info.code}`
  const tail = String(info.stderrTail || '').trim().split('\n').slice(-8).join('\n')
  logMain('error', `python-engine 运行中退出（${how}）${tail ? `\n${tail}` : ''}`)
  if (engineExitNotified) return
  engineExitNotified = true

  const win = mainWindow && !mainWindow.isDestroyed() ? mainWindow : null
  if (!win) return
  dialog
    .showMessageBox(win, {
      type: 'error',
      title: '本地 AI 引擎已停止',
      message: '聊天、知识库与记忆现在都不可用',
      detail:
        `python-engine 进程退出了（${how}）。界面与本地数据库还在，所以其它页面照常，` +
        '但一发消息就会失败。\n\n' +
        (tail ? `引擎输出（尾部）：\n${tail}\n\n` : '') +
        '可以立刻重启应用；若反复出现，请连同这条信息一起反馈。',
      buttons: ['重启应用', '稍后手动重启'],
      defaultId: 0,
      cancelId: 1,
      noLink: true,
    })
    .then(({ response }) => {
      if (response === 0) restartNow()
    })
    .catch(err => logMain('warn', `engine exit dialog failed: ${err?.message || err}`))
}

/**
 * 崩溃自愈放弃后的收口。
 *
 * 为什么必须通知：自愈失败意味着本地后端**再也起不来了**，而界面还活着 —— 用户点任何
 * 功能都只会得到一句"服务暂时不可用"。不告诉他"已经试过 N 次、不会再试了"，他唯一的
 * 选择就是反复点重试，然后再也等不到结论。这与引擎崩溃那条提示不同：那条是"抖了一下"，
 * 这条是"放弃"。
 */
let supervisorGaveUpNotified = false

/**
 * 把崩溃取证文件的位置与最后一行错误推给渲染层。
 *
 * 为什么走 IPC 而不是只弹窗：弹窗是一次性的，用户点掉就没了；而"崩溃日志在哪"是
 * 用户反馈时**唯一**能被带出来的证据（真机退出码 1073807364 时引擎一个字节都没写）。
 * 页面可以把它显示在错误条上并提供"复制路径"。
 */
function forwardEngineCrash(crashLog) {
  const win = mainWindow && !mainWindow.isDestroyed() ? mainWindow : null
  if (!win || !crashLog || !crashLog.path) return
  try {
    win.webContents.send(shared.ENGINE_CRASH_CHANNEL, {
      path: String(crashLog.path),
      lastLine: String(crashLog.lastLine || ''),
      at: String(crashLog.at || ''),
    })
  } catch (err) {
    logMain('warn', `engine crash log forward failed: ${err?.message || err}`)
  }
}

function notifySupervisorGiveUp(role, info = {}) {
  const label = role === 'gateway' ? '本地网关' : role === 'engine' ? '本地 AI 引擎' : String(role)
  const tail = String(info.stderrTail || '').trim().split('\n').slice(-8).join('\n')
  // 引擎侧取证文件（local-stack.cjs 在放弃时挂上来的）：stderr 可能是空的，
  // 这份文件是唯一的现场。没有它时保持原文案，不编造占位内容。
  const crashLog = info.crashLog || null
  const crashText = crashLog
    ? `崩溃日志：${crashLog.path}` +
      (crashLog.lastLine ? `\n最后一行：${crashLog.lastLine}` : '')
    : ''
  forwardEngineCrash(crashLog)
  logMain(
    'error',
    `本地组件 ${role} 连续崩溃已达上限，停止自愈（code=${info.code} signal=${info.signal || ''}` +
      (info.reason ? ` reason=${info.reason}` : '') +
      '）' +
      (crashLog ? `\n${crashText}` : '') +
      (tail ? `\n${tail}` : ''),
  )
  if (supervisorGaveUpNotified) return
  supervisorGaveUpNotified = true

  const win = mainWindow && !mainWindow.isDestroyed() ? mainWindow : null
  if (!win) return
  dialog
    .showMessageBox(win, {
      type: 'error',
      title: `${label}反复崩溃，已停止自动重启`,
      message: '本地后端无法自行恢复，功能会持续不可用',
      detail:
        `${label}在短时间内连续崩溃（连续 3 次，或 10 分钟内累计 3 次），` +
        '自动重启已停止：' +
        '为避免反复重建拖垮机器，不再继续尝试。\n\n' +
        (crashText ? `${crashText}\n\n` : '') +
        (tail ? `最近的输出（尾部）：\n${tail}\n\n` : '') +
        '重启应用会重新尝试一次完整的启动。若反复出现，请连同这条信息一起反馈。',
      buttons: ['重启应用', '稍后手动重启'],
      defaultId: 0,
      cancelId: 1,
      noLink: true,
    })
    .then(({ response }) => {
      if (response === 0) restartNow()
    })
    .catch(err => logMain('warn', `supervisor give-up dialog failed: ${err?.message || err}`))
}

/**
 * 需要装环境时把进度窗开起来，装完（成败都算）关掉。
 *
 * 首启那条路径自己管窗口（启动循环期间窗口一直开着，重试不闪窗），这里服务的是
 * **已经进了主界面之后**再起本地后端的情况（菜单/前端的"重启本地后端"）。那时
 * 安装一跑就是几分钟，没有窗口就等于让界面静默假死。
 */
async function startLocalBackendWithProgress(options = {}) {
  const runtime = inspectLocalRuntime()
  // 与首启那条判定保持一致：知识库环境缺失也算"需要装"，否则升级上来的用户会在
  // 主界面里静默下载几百 MB，且没有任何进度提示。
  const knowledgeNeedsInstall = Boolean(runtime.knowledge) && runtime.knowledge.ready === false
  if (runtime.ready && !knowledgeNeedsInstall) return startLocalBackend(options)
  logMain(
    'info',
    runtime.ready
      ? `knowledge runtime not ready (${runtime.knowledge?.reason}): ${runtime.knowledge?.message || ''}`
      : `local runtime not ready (${runtime.reason}): ${runtime.message || ''}`,
  )
  openInstallWindow()
  try {
    return await startLocalBackend({
      ...options,
      onRuntimeStage: info => broadcastRuntimeStage(info),
      onRuntimeLine: line => logMain('info', `[runtime] ${line}`),
    })
  } finally {
    closeInstallWindow()
  }
}

/**
 * 建窗口：模式决定加载目标与 session 分区。
 *   local 且本地后端就绪 → 主界面（apiUrl = 本地 baseUrl）
 *   local 且未就绪 → 先给恢复选项，仍失败则落到 error.html（提示原因，不崩溃）
 * 云端模式已废除，不再有「填服务地址」的分流。
 */
/**
 * 启动时的 Windows Hello 二次确认。
 *
 * 为什么需要：本地身份来自 OS 账户，免口令会话由网关按 loopback 直接签发 ——
 * 能坐到这台机器前的人自动就是"账户主人"。共用工作站上，登录 Windows 的人
 * 走开而屏幕未锁时，回来的是另一个人。这道确认证明"仍是同一个已通过 OS 登录
 * 的人在场"。
 *
 * 分级处理（**不能一刀切锁死**）：
 *   · `Available` 且 `Verified`        → 放行
 *   · `Available` 但 `Canceled` /
 *     `RetriesExhausted`               → 用户明确没通过，退出应用
 *   · 设备不可用（`DeviceNotPresent`
 *     / `NotConfiguredForUser` / …）   → 跳过。加固不该让没有 Hello 硬件的
 *                                        机器永远进不去
 *   · 探测或调用本身失败（组策略禁用
 *     powershell、脚本异常）           → 跳过，只记日志
 *
 * @returns {Promise<boolean>} 是否继续启动
 */
async function confirmUnlockWithHello(options = {}) {
  const message = options.message || '确认是您本人正在打开 Chiron'
  const failTitle = options.failTitle || '未通过身份确认'
  const failBody =
    options.failBody || 'Chiron 需要先确认是您本人才能打开。请重新启动应用并完成 Windows Hello 验证。'
  if (process.platform !== 'win32') return true

  let availability = null
  try {
    availability = await windowsHello.checkAvailability()
  } catch (err) {
    logMain('warn', `Windows Hello 可用性探测失败，跳过确认：${err?.message || err}`)
    return true
  }
  if (availability !== 'Available') {
    logMain('info', `Windows Hello 不可用（${availability || 'unknown'}），跳过二次确认`)
    return true
  }

  let result = null
  try {
    result = await windowsHello.requestVerificationResult(message)
  } catch (err) {
    logMain('warn', `Windows Hello 确认调用失败，跳过：${err?.message || err}`)
    return true
  }

  if (result === 'Verified') {
    logMain('info', 'Windows Hello 二次确认通过')
    return true
  }

  // 走到这里说明设备可用、用户却没过：取消或重试耗尽。这是明确的拒绝。
  logMain('warn', `Windows Hello 二次确认未通过（${result || 'unknown'}），退出应用`)
  dialog.showErrorBox(failTitle, failBody)
  return false
}

/**
 * 敏感操作（清空数据）的身份确认。
 *
 * 与启动时的 `confirmUnlockWithHello` 关键差别：**Hello 不可用时不放行**，
 * 而是要求用户输入当前 Windows 账户密码。
 *
 * 为什么不能沿用「不可用就跳过」：跳过等于零验证，而清空数据不可逆。
 * Windows 的 PIN 属于 Hello 体系（配了 PIN 时 CheckAvailability 报 Available），
 * 所以「Hello 不可用」通常意味着这台机器两者都没配 —— 此时密码是唯一还能
 * 证明「你是这个账户主人」的东西。
 *
 * @returns {Promise<{ok:boolean, reason:string, message:string}>}
 *   reason: `verified` / `denied`（Hello 上被拒绝）/ `needs-password` /
 *           `bad-credential` / `account-issue` / `error`
 */
async function confirmSensitiveAction(options = {}) {
  const message = options.message || '确认执行此操作'
  const password = typeof options.password === 'string' ? options.password : ''

  if (process.platform !== 'win32') {
    // H48：**不支持原生重认证的平台不得执行破坏性操作**。
    //
    // 旧实现直接返回 `{ok:true, verified}` —— 在 Linux/macOS 上，"清空本机数据"这类
    // 不可逆动作**完全没有第二道确认**，而同一份界面文案却告诉用户"会再次验证身份"。
    // 现在如实拒绝：宁可这条功能在非 Windows 上不可用，也不能让用户以为验证发生过。
    return {
      ok: false,
      reason: 'verification-unavailable',
      message: '当前平台没有可用的原生身份验证，已拒绝执行该操作（请改用设置页的显式确认）',
    }
  }

  let availability = null
  try {
    availability = await windowsHello.checkAvailability()
  } catch (err) {
    logMain('warn', `Windows Hello 探测失败，转密码验证：${err?.message || err}`)
    availability = null
  }

  // ① Hello 可用：先走它。用户明确拒绝就不再给密码这条路（拒绝就是拒绝）
  if (availability === 'Available') {
    let result = null
    try {
      result = await windowsHello.requestVerificationResult(message)
    } catch (err) {
      logMain('warn', `Windows Hello 调用失败，转密码验证：${err?.message || err}`)
      result = null
    }
    if (result === 'Verified') return { ok: true, reason: 'verified', message: '' }
    if (result === 'Canceled' || result === 'RetriesExhausted') {
      return { ok: false, reason: 'denied', message: '身份确认未通过' }
    }
    // 其他（DeviceBusy / 脚本异常）继续往下降级
  }

  // ② Hello 不可用：必须给密码。没给就先要一次，别直接执行
  if (!password) {
    return {
      ok: false,
      reason: 'needs-password',
      message: '未检测到可用的 Windows Hello，请输入当前 Windows 账户密码以确认身份',
    }
  }

  // ③ 验密码（主进程内完成，密码不落库、不进日志、不回传）
  const account = dataDirAcl.currentAccount()
  const result = await accountVerify.verifyAccountPassword({ account, password })
  if (result.ok) return { ok: true, reason: 'verified', message: '' }

  // ④ 验证基础设施本身不可用（断网 / 域控不可达 / RPC 不通）：用户没错，
  //    这台机器此刻没法完成验证。不能报成「密码错」让人反复重试，
  //    也不能无声放行 —— 交给调用方给出可诊断的降级出口。
  if (result.reason === 'unavailable' || result.reason === 'unsupported') {
    logMain('warn', `账户验证不可用：${result.message || result.reason}`)
    return { ok: false, reason: 'verification-unavailable', message: result.message }
  }

  logMain('warn', `账户密码验证未通过：${result.reason}`)
  return { ok: false, reason: result.reason, message: result.message }
}

function createWindow() {
  const settings = readDeviceSettings()
  currentMode = resolveMode(settings)
  const partition = partitionFor(currentMode)

  const route = resolveStartupWindow({
    localBackend,
    mode: currentMode,
    apiUrl: currentMode === 'cloud' ? resolveApiUrl(settings) : '',
    pendingApiUrl: currentMode === 'cloud' ? consumeApiUrlPending() : false,
    forceSetup,
  })
  const apiUrl = route.apiUrl
  const target = route.target
  currentApiUrl = apiUrl
  // 会话监听必须在建窗之前挂好：窗口一创建就开始发首次请求
  configureSession(partition)

  // 配置页与本机错误页都是单栏布局，主界面才用大窗口
  const isDialog = target !== 'app'

  // 只有主界面自绘标题栏：setup/error.html 是独立静态页，没有标题栏组件，
  // 去掉系统框之后用户既拖不动也关不掉窗口，所以它们一律保留原生窗口框。
  const frameless = USE_CUSTOM_TITLEBAR && target === 'app'
  const windowChrome = target !== 'app' ? {} : frameless ? { frame: false } : { titleBarStyle: 'hiddenInset' }

  // 每次创建窗口现传模式 / 地址 / token：渲染进程的 process.env 是启动时继承的，
  // 用户保存新地址后旧 env 不会更新。
  const additionalArguments = [`${MODE_ARG_PREFIX}${currentMode}`]
  if (apiUrl) additionalArguments.push(`${API_URL_ARG_PREFIX}${apiUrl}`)
  // 用户显式开启了「允许不安全连接」：渲染进程的凭据策略据此决定
  // 明文 http 下是否附 Authorization。默认（未勾选）必须是 false。
  additionalArguments.push(`${ALLOW_INSECURE_ARG_PREFIX}${settings.allowInsecure === true ? '1' : '0'}`)
  // 本地模式的设备 token 由网关侧提供；拿到 token 才注入。
  if (currentMode === 'local' && localBackend.token) {
    additionalArguments.push(`${DEVICE_TOKEN_ARG_PREFIX}${localBackend.token}`)
  }
  // 标题栏形态（custom / inset / native）：页面据此决定是否画自绘控制按钮。
  // 必须与上面的 windowChrome 用同一个判断 —— 两者各自按平台推算的话，
  // 一旦有一边改了口径，页面就会在没有系统标题栏的窗口里不画按钮（窗口关不掉）。
  const titleBarMode = target !== 'app' ? 'native' : frameless ? 'custom' : 'inset'
  additionalArguments.push(`${TITLEBAR_ARG_PREFIX}${titleBarMode}`)

  // 窗口矩形持久化：只在主界面生效。
  //
  // setup / error 是单次交互的对话框（`resizable: false`），位置没有记忆价值；
  // 更关键的是它们**不该**被上次主界面的副屏坐标带跑到一块已经拔掉的屏幕上 ——
  // 那种情况下用户看到的是"点了「连接设置」，什么都没出现"。
  //
  // `placement()` 负责三件事：保存的位置还在某块显示器里就复用；已经看不见就只
  // 保留尺寸并交给平台定位；尺寸统一收敛进目标工作区（换了小屏之后 1440 会溢出）。
  const restoreRect =
    target === 'app'
      ? windowState.placement({
          saved: windowState.loadState(windowState.stateFile(app.getPath('userData'))),
          areas: screen.getAllDisplays().map(display => display.workArea),
          primary: screen.getPrimaryDisplay().workArea,
          fallback: { width: 1440, height: 900 },
          min: { width: 960, height: 640 },
        })
      : {}

  mainWindow = new BrowserWindow({
    // 有可复用的矩形就用它；否则退回默认尺寸（此时不带 x/y，让平台自己居中）。
    ...(restoreRect.x !== undefined ? { x: restoreRect.x, y: restoreRect.y } : {}),
    width: restoreRect.width || (isDialog ? 520 : 1440),
    height: restoreRect.height || (isDialog ? 620 : 900),
    minWidth: isDialog ? 420 : 960,
    minHeight: isDialog ? 480 : 640,
    resizable: !isDialog,
    backgroundColor: WINDOW_BACKGROUND,
    show: false, // 等首帧就绪再显示，避免白屏闪一下
    autoHideMenuBar: true,
    // 去掉系统窗口框：Windows 上那圈 1px 描边 + 系统标题栏与这套界面不同源，
    // 放在一起像嵌套了另一个程序。标题栏改由页面自绘（TitleBar.vue）。
    //
    // 只有主界面（target === 'app'）自绘：setup / error 是独立的单栏静态页，
    // 里面没有标题栏组件，frameless 之后既拖不动也关不掉，所以它们保留系统框。
    // macOS 一律保留原生红绿灯，只让内容顶到标题栏区域。
    ...windowChrome,
    webPreferences: {
      // H47：主界面用完整 preload；setup/error 这类辅助页用**窄 preload**
      // （只给版本信息 / 开外链 / 重启 / 窗口状态）。旧实现共用一份，
      // 于是辅助页的上下文里也有 token 读写、清空数据、开任意路径的能力。
      preload: path.join(
        __dirname,
        target === 'app' ? 'preload.cjs' : 'aux-preload.cjs',
      ),
      // 双模式各用一个持久分区：cookie / localStorage / IndexedDB 互不可见；
      // 切换模式时 mode-switch.cjs 清的就是「离开模式」的那个分区。
      partition,
      contextIsolation: true,
      nodeIntegration: false,
      // preload 要读 process.argv / versions，故不开 sandbox；
      // contextIsolation 已经隔离了页面与 preload 的执行上下文。
      sandbox: false,
      // PDF 预览依赖 Chromium 内置的 PDF 查看器，而它是**以插件形式**注册的：
      // 不开这个开关，`<iframe src="blob:…pdf">` 只会得到一片空白（图片不受影响，
      // 因为 <img> 不走插件），用户看到的就是「图片能看、PDF 打不开」。
      plugins: true,
      additionalArguments,
    },
  })

  // H47：登记为本进程**可信**窗口，并按种类套能力表（`ipc-guard.cjs`）。
  // 只有这里创建的窗口才有特权 IPC；别处 new BrowserWindow 拿不到。
  registerTrustedWebContents(mainWindow.webContents, target === 'app' ? 'main' : target)

    mainWindow.once('ready-to-show', () => {
        closeSplashWindow()
        mainWindow.show()
    })

  if (target === 'app') {
    // 最大化状态不能用构造参数表达（BrowserWindow 不认 `maximized`），必须建完再调。
    // 放在 ready-to-show 之外先记下：`show()` 之后再 maximize 会有一帧普通尺寸的
    // 闪烁，所以先 maximize 再交给上面的 ready-to-show 显示。
    if (restoreRect.maximized) mainWindow.maximize()
    // 开始跟踪：resize / move / maximize / unmaximize 节流落盘，close 时补一次。
    windowState.track(mainWindow, windowState.stateFile(app.getPath('userData')))
  }

  // 主界面最小化即收进托盘（原因见 createTray 的说明）。
  //
  // 用 'minimize' 而不是拦截标题栏按钮：自绘标题栏、系统快捷键（Win+↓）、
  // 任务栏右键都会走到同一个窗口事件，只挂在标题栏上会漏掉后两条。
  // setup / error 不做 —— 它们收起来就没有恢复入口。
  if (target === 'app') {
    createTray()
    registerQuickAskShortcut()
    // 最小化即"收进托盘"：只摘掉任务栏按钮，**不做 hide()**。
    //
    // hide() 会让窗口进入「已最小化 + 已隐藏」的复合态：Windows 认为它仍是最小化的，
    // Chromium 又认为它被遮挡，从托盘恢复时两边的状态对不上 —— 窗口框回来了，内容
    // 却是冻住的旧画面，点哪都没反应（用户报的"还原后卡死"）。
    // 让窗口保持为普通的最小化状态、只摘任务栏按钮，恢复就走标准的 restore()，
    // 两边状态始终一致。托盘图标缺失时不动任务栏：否则窗口最小化后既没有任务栏
    // 按钮、也没有托盘入口，等于把它弄丢了。
    mainWindow.on('minimize', () => {
      // 原生视图不会跟着收进任务栏，最小化后它会浮在桌面上 —— 必须显式隐藏。
        // 覆盖所有标签的 hostId：此前硬编码只隐藏 'main'，多标签时非首标签的 hostId
        // 是 `main#<id>`，最小化后它的视图仍会浮在桌面上。
        if (browserViewHost) {
            const hostIds = new Set(['main'])
            for (const tab of browserTabs) {
                if (tab && tab.hostId) hostIds.add(tab.hostId)
            }
            for (const hostId of hostIds) browserViewHost.setVisible(hostId, false)
        }
      if (!tray || !mainWindow || mainWindow.isDestroyed()) return
      mainWindow.setSkipTaskbar(true)
    })
    mainWindow.on('restore', () => {
      // 还原时交回给页面：面板是否展开由渲染进程的 visible 决定，这里不擅自显示。
      if (!mainWindow || mainWindow.isDestroyed()) return
      mainWindow.setSkipTaskbar(false)
    })

    // 关窗 = 收进托盘，**不退出应用**：核心 Agent 跑在本地后端（网关 + 引擎进程）里，
    // 退出应用会把它们一起停掉，正在跑的回合就此中断。用户点 × 的意图是"先把窗口收起来"，
    // 不是"掐掉后台任务"；真要退出走托盘菜单「退出 Chiron」。
    //
    // 托盘缺失时**不拦**（`!tray` 直接放行）：没有托盘入口还把窗口藏起来，
    // 窗口就再也找不回来了 —— 那比"关窗即退出"更糟。
    mainWindow.on('close', event => {
      if (isQuitting) return
      if (!tray || !mainWindow || mainWindow.isDestroyed()) return
      event.preventDefault()
      // 这里用 hide() 是安全的：窗口此时并没有处于最小化状态，不存在
      // minimize 分支里那个"已最小化 + 已隐藏"的复合态问题。
      mainWindow.hide()
      showTrayHintOnce()
      logMain('info', 'main window hidden to tray; local backend and agent keep running')
    })
  }

  // 自绘标题栏要跟着窗口状态（最大化/全屏）换图标，事件源必须在建窗时就挂上
  attachWindowStateBroadcast(mainWindow)

  // 外部链接交给系统浏览器：壳内不该出现第二个浏览器的地址栏
  mainWindow.webContents.setWindowOpenHandler(({ url }) => {
    if (/^https?:/i.test(url)) shell.openExternal(url)
    return { action: 'deny' }
  })

  // 同窗口导航限制：只允许本地 app 根目录 / 开发服务器；外部 http(s) 交系统浏览器
  mainWindow.webContents.on('will-navigate', (event, url) => {
    if (isTrustedUrl(url)) return
    event.preventDefault()
    if (/^https?:/i.test(url)) shell.openExternal(url)
    else logMain('warn', `blocked navigation: ${url}`)
  })

  // 主文档加载失败：切到本地错误页，而不是留一个空白窗口
  mainWindow.webContents.on('did-fail-load', (_event, code, description, validatedURL, isMainFrame) => {
    if (!isMainFrame) return
    showLoadError(code, description, validatedURL)
  })

  // 渲染进程崩溃：记录并给用户选择重载
  mainWindow.webContents.on('render-process-gone', (_event, details) => {
    logMain('error', `renderer gone: ${details.reason} exitCode=${details.exitCode}`)
    if (details.reason === 'clean-exit' || !mainWindow || mainWindow.isDestroyed()) return
    const choice = dialog.showMessageBoxSync(mainWindow, {
      type: 'error',
      title: '页面进程已退出',
      message: `界面进程异常退出（${details.reason}）。`,
      buttons: ['重新加载', '关闭'],
      defaultId: 0,
      cancelId: 1,
    })
    if (choice === 0) mainWindow.reload()
  })

  // 界面长时间无响应：记录并让用户决定是否重载
  mainWindow.on('unresponsive', () => {
    logMain('warn', 'window unresponsive')
    if (!mainWindow || mainWindow.isDestroyed()) return
    const choice = dialog.showMessageBoxSync(mainWindow, {
      type: 'warning',
      title: '界面无响应',
      message: '界面暂时没有响应，是否重新加载？',
      buttons: ['继续等待', '重新加载'],
      defaultId: 0,
      cancelId: 1,
    })
    if (choice === 1) mainWindow.reload()
  })

  if (isDev && target === 'app') {
    mainWindow.loadURL(DEV_URL)
    mainWindow.webContents.openDevTools({ mode: 'detach' })
  } else if (target === 'setup') {
    mainWindow.loadFile(path.join(__dirname, 'setup.html'))
  } else if (target === 'error') {
    // 本地模式但后端没起来：复用通用错误页，把原因写进详情
    mainWindow.loadFile(path.join(__dirname, 'error.html'), {
      query: {
        code: localBackend.reason || '',
        desc: localBackend.message || '本地后端未就绪',
        url: '',
        retry: '',
      },
    })
  } else {
    mainWindow.loadFile(path.join(__dirname, '..', 'dist', 'index.html'))
  }

  mainWindow.on('closed', () => {
    // 视图挂在窗口的 contentView 上：窗口没了必须一起销毁，否则 webContents
    // 会成为没有宿主的僵尸渲染进程，内存不回收、页面继续跑（甚至继续联网）。
    try {
      browserViewHost?.destroyAll()
    } catch (err) {
      logMain('debug', `browser view destroy failed: ${err?.message || err}`)
    }
    browserViewHost = null
      browserTabs = []
      browserActiveTabId = 0
      browserNextTabId = 1
      browserLastBounds = null
      browserAttached = false
      browserVisible = false
    mainWindow = null
  })

  syncDeviceBridge()
}

/**
 * 让设备文件桥跟随当前模式：cloud 且有服务地址时连接，其余情况断开。
 * 在每次建窗后调用 —— 建窗是 currentMode / currentApiUrl 唯一同时就绪的位置。
 */
function syncDeviceBridge() {
  if (!deviceBridge) return
  if (currentMode === 'cloud' && currentApiUrl) {
    deviceBridge.start(currentApiUrl).catch(err => {
      logMain('warn', `device fs bridge start failed: ${err?.message || err}`)
    })
  } else {
    deviceBridge.stop()
  }
}

/** 保存地址后重建窗口：尺寸、preload 注入的地址、加载目标都要换 */
function relaunchIntoApp() {
  const old = mainWindow
  mainWindow = null
  holdingWindowQuota(() => {
    if (old) old.destroy()
    createWindow()
  })
}

/**
 * 从「连接设置…」菜单进入配置页。
 * 走"重建窗口"而不是在同窗口 loadFile：配置页是 520×620 的单栏布局，
 * 塞进 1440 宽的主窗口会显得空荡；重建一次反而干净（代价是主界面重载，可接受）。
 */
function relaunchIntoSetup() {
  const old = mainWindow
  mainWindow = null
  holdingWindowQuota(() => {
    if (old) old.destroy()
    // createWindow 会重新读配置：此时若已有地址，会直接进主界面 —— 所以这里
    // 先把窗口配置成"强制 setup"模式，避免用户点了"连接设置"却又弹回主界面。
    forceSetup = true
    try {
      createWindow()
    } finally {
      forceSetup = false
    }
  })
}

/**
 * 让用户批准一个项目根（H46/H49 共用的唯一授权入口）。
 *
 * **为什么必须是主进程自己弹的对话框**：渲染层的 `confirmed: true` 只是又一个
 * 不可信输入；真正有约束力的是"用户看见 canonical 路径并点了允许"。这里把
 * realpath 之后的路径原样展示 —— 用户批准的是 `D:\secrets`，而不是一个看起来
 * 无害的 `D:\proj\link`。
 */
async function confirmProjectRootApproval(rootCanonical, targetPath) {
  const detailLines = [`目录：${rootCanonical}`]
  if (targetPath && targetPath !== rootCanonical) detailLines.push(`目标：${targetPath}`)
  detailLines.push('', '批准后桌面端才能读写/打开该目录内的文件；随时可在设置里撤销。')
  const options = {
    type: 'warning',
    title: '授权项目根目录',
    message: '桌面端请求访问一个尚未授权的目录',
    detail: detailLines.join('\n'),
    buttons: ['允许', '取消'],
    defaultId: 1,
    cancelId: 1,
    noLink: true,
  }
  try {
    const result = mainWindow && !mainWindow.isDestroyed()
      ? await dialog.showMessageBox(mainWindow, options)
      : await dialog.showMessageBox(options)
    const approved = result && result.response === 0
    logMain(approved ? 'info' : 'warn', `项目根授权${approved ? '通过' : '被用户拒绝'}`)
    return approved
  } catch (err) {
    logMain('error', `项目根授权对话框失败：${err?.message || err}`)
    return false
  }
}

/**
 * 打开可执行/未知类型前的独立确认（H49）。
 *
 * 不是"再点一次确定"那种橡皮图章：复选框默认为空，必须**同时**点「打开」且勾选
 * 才能继续。这一步的意义是给用户一个明确的、只能由他完成的动作 —— 渲染层无法
 * 伪造，也不存在"顺手回车"就执行的可能。
 */
async function confirmExecutableOpen(info = {}) {
  const file = String(info.path || '')
  const name = path.basename(file)
  const ext = String(info.ext || '')
  const options = {
    type: 'warning',
    title: '确认打开可执行内容',
    message: `即将用系统默认程序打开：${name}`,
    detail: [
      `路径：${file}`,
      `类型：${info.kind || 'unknown'}${ext ? `（.${ext}）` : ''}`,
      '',
      '打开它可能执行代码（脚本、安装器、快捷方式都在此列）。',
      '确认请勾选下面的复选框后再点「打开」。',
    ].join('\n'),
    buttons: ['打开', '取消'],
    defaultId: 1,
    cancelId: 1,
    noLink: true,
    checkboxLabel: '我确认要打开这个可执行文件',
    checkboxChecked: false,
  }
  try {
    const result = mainWindow && !mainWindow.isDestroyed()
      ? await dialog.showMessageBox(mainWindow, options)
      : await dialog.showMessageBox(options)
    const approved = Boolean(result && result.response === 0 && result.checkboxChecked)
    logMain(approved ? 'warn' : 'info', `可执行文件打开确认${approved ? '通过' : '未通过'}：${name}`)
    return approved
  } catch (err) {
    logMain('error', `可执行打开确认对话框失败：${err?.message || err}`)
    return false
  }
}

/**
 * 在线升级（不依赖 electron-updater）。
 *
 * ## 为什么不直接用 electron-updater
 *
 * 安装包刻意排除了 `node_modules`（asar 体积从 863MB 降到可用量级），
 * electron-updater 及其依赖链因此不在包里。这里改用**官方发布清单** `latest.yml`：检查版本、展示更新、下载并
 * 校验 SHA-512 后拉起安装器。链路短、无额外依赖，也与 CI 的上传资产一一对应。
 *
 * ## 安全边界
 *
 * - 只从固定仓库（`UPDATE_REPO`）取清单与安装包，不接受渲染层传入的 URL；
 * - 安装包必须与清单里的 `sha512` 一致才会被执行；
 * - 安装是**用户显式点击**的动作，不做静默升级。
 */
const UPDATE_REPO = process.env.CHIRON_UPDATE_REPO || 'Athenavi/chiron'
const UPDATE_MANIFEST_URL = `https://github.com/${UPDATE_REPO}/releases/latest/download/latest.yml`
const UPDATE_HTTP_TIMEOUT_MS = 15000
const UPDATE_DOWNLOAD_TIMEOUT_MS = 30 * 60 * 1000
// 下载空闲超时：只要持续有字节到达就续期，单次超过该阈值无数据才中止。
// 取代原先"整次下载共享 30 分钟总时限"（慢速大文件会被误杀，且下载完仍占着定时器）。
const UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS = 60 * 1000

/** 最近一次检查结果（下载阶段复用，避免信任渲染层回传的 URL）。 */
let lastUpdate = null
/** 后台升级任务（见 startUpdateInstall）；状态持久化到 userData/updates/state.json。 */
let updateJob = null
let updateTask = null
let updateJobSavedAt = 0

/**
 * 更新流程允许的最终响应主机：初始 URL 只指向 github.com / api.github.com，
 * GitHub Release 资产会 302 到下列 GitHub CDN 域名。跟随重定向后如果最终主机
 * 不在白名单里，拒绝使用响应体（防止被重定向到非信任端点供给清单/安装包）。
 */
const TRUSTED_UPDATE_HOSTS = new Set([
    'github.com',
    'api.github.com',
    'objects.githubusercontent.com',
    'release-assets.githubusercontent.com',
    'github-releases.githubusercontent.com',
])

function assertTrustedUpdateResponse(res) {
    const raw = typeof res?.url === 'string' ? res.url : ''
    // 测试桩 / 部分环境不暴露最终 URL：此时保持原有行为（初始 URL 已由调用方限定）。
    if (!raw) return
    let host = ''
    try {
        host = new URL(raw).hostname.toLowerCase()
    } catch {
        host = ''
    }
    if (TRUSTED_UPDATE_HOSTS.has(host)) return
    try {
        res?.body?.cancel?.()
    } catch {
        // ignore
    }
    const err = new Error(`更新请求被重定向到不受信任的主机（${host || raw}），已拒绝`)
    err.reason = 'untrusted-redirect'
    throw err
}

/* 更新资产（GitHub Release 资产）下载会先 302 到对象存储。同一资产的大量 Range 请求
 * 若每次都先访问 github.com，每个请求都多付一次重定向往返。这里按原始 URL 缓存已通过
 * 白名单校验的最终地址（短 TTL）；直连返回 403/404/410（签名过期）或网络失败时删除缓存、
 * 回退原 URL 重新跟随重定向，因此不会把过期地址变成持久故障。 */
const UPDATE_DIRECT_URL_TTL_MS = 4 * 60 * 1000
const UPDATE_DIRECT_URL_CACHE_LIMIT = 32
const updateDirectUrlCache = new Map()

function rememberUpdateDirectUrl(originalUrl, finalUrl) {
    if (!finalUrl || finalUrl === originalUrl) return
    try {
        if (!TRUSTED_UPDATE_HOSTS.has(new URL(finalUrl).hostname.toLowerCase())) return
    } catch {
        return
    }
    if (updateDirectUrlCache.size >= UPDATE_DIRECT_URL_CACHE_LIMIT) updateDirectUrlCache.clear()
    updateDirectUrlCache.set(originalUrl, {url: finalUrl, expiresAt: Date.now() + UPDATE_DIRECT_URL_TTL_MS})
}

async function fetchUpdateAsset(url, init = {}) {
    const hit = updateDirectUrlCache.get(url)
    if (hit) {
        if (hit.expiresAt > Date.now()) {
            try {
                const res = await net.fetch(hit.url, {...init, redirect: 'follow'})
                assertTrustedUpdateResponse(res)
                if (res.status !== 403 && res.status !== 404 && res.status !== 410) return res
                await res.body?.cancel?.().catch(() => {
                })
            } catch (err) {
                if (init?.signal?.aborted) throw err
            }
        }
        updateDirectUrlCache.delete(url)
    }
    const res = await net.fetch(url, {...init, redirect: 'follow'})
    assertTrustedUpdateResponse(res)
    if (res.ok) rememberUpdateDirectUrl(url, res.url)
    return res
}

async function httpsGetBuffer(url, _redirects = 5, timeoutMs = UPDATE_HTTP_TIMEOUT_MS) {
  // 走 Electron 的 net（Chromium 网络栈）：它使用**系统证书库与系统代理**。
  // Node 的 https 只信自带的 CA 包，在公司 MITM 代理/自签根证书环境里会报
  // "unable to verify the first certificate" —— 在线升级在那种网络下永远不可用。
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), timeoutMs)
  try {
    const res = await net.fetch(url, {
      redirect: 'follow',
      signal: controller.signal,
      headers: { 'User-Agent': `Chiron/${app.getVersion()}` },
    })
      assertTrustedUpdateResponse(res)
    if (!res.ok) {
      const error = new Error(`HTTP ${res.status}`)
      // 状态码要带出去：404 与其他网络失败对用户的含义完全不同
      // （未发布 vs 网络不通），上层据此给可行动提示。
      error.status = res.status
      throw error
    }
    return Buffer.from(await res.arrayBuffer())
  } finally {
    clearTimeout(timer)
  }
}

/** 探测完整安装包大小（用于 compressed-larger 回退判断）；失败返回 0（跳过该判断）。 */
async function probeInstallerSize(url) {
    if (!/^https:\/\/github\.com\//i.test(String(url || ''))) return 0
    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), INCREMENTAL_PROBE_TIMEOUT_MS)
    try {
        const res = await net.fetch(url, {
            method: 'HEAD',
            redirect: 'follow',
            signal: controller.signal,
            headers: {'User-Agent': `Chiron/${app.getVersion()}`},
        })
        assertTrustedUpdateResponse(res)
        if (!res.ok) return 0
        const size = Number(res.headers.get('content-length') || 0)
        return Number.isFinite(size) && size > 0 ? Math.floor(size) : 0
    } catch {
        return 0
    } finally {
        clearTimeout(timer)
    }
}

/** 把清单转成对渲染层的检查结果；下载地址用的 tag 随结果一起存进 lastUpdate。 */
function buildUpdateCheckResult(current, manifest, release) {
  if (!manifest.version || !manifest.file?.url) {
    return { ok: false, reason: 'manifest', message: '更新清单缺少版本或安装包地址', current }
  }
  const hasUpdate = compareVersions(manifest.version, current) > 0
  lastUpdate = hasUpdate
    ? (release ? { ...manifest, tag: release.tag } : manifest)
    : null
  return {
    ok: true,
    current,
    latest: manifest.version,
    hasUpdate,
    releaseUrl: release?.htmlUrl || `https://github.com/${UPDATE_REPO}/releases/latest`,
  }
}

/* ────────────────────────────── 增量更新：清单获取与读取 ──────────────────────────────
 *
 * 发布端在 Release 资产里附上 `files.json`（逐文件 size/sha256 + 归档内压缩字节区间）
 * 与 Ed25519 签名 `files.json.sig`。检查更新时**机会性**取它们：取不到/签名不对
 * 只意味着"这次没有增量可用"，完整安装包路径照常工作。
 *
 * 所有落盘的东西都在 userData/updates/<version>/ 下，且使用时重新验签。
 */

const INCREMENTAL_MANIFEST_FILE = 'files.json'
const INCREMENTAL_SIGNATURE_FILE = 'files.json.sig'
const INCREMENTAL_META_FILE = 'files.meta.json'
const INCREMENTAL_HASH_CACHE_FILE = 'hash-cache.json'
const UPDATER_EXE_NAME = 'chiron-updater.exe'
const UPDATER_LOCK_FILE = 'updater.lock'
// updater.lock 的时效窗口：正常更新器通常几十秒内结束（等待旧进程 ≤60s + 替换）。
// 更新器被强杀会残留 lock，PID 被系统复用给无关进程后，若只看 pid 存活会导致
// 用户每次启动 Chiron 都被误判为「正在完成更新」并退出。超过窗口即视为陈旧并清理。
const UPDATER_LOCK_STALE_MS = 30 * 60 * 1000

function updatePublicKey() {
    const override = String(process.env.CHIRON_UPDATE_PUBKEY || '').trim()
    if (!override) return UPDATE_PUBKEY
    // 环境变量覆盖只用于开发/测试与密钥轮换：正式打包环境下默认忽略，
    // 必须显式设置 CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE=1 才生效。
    // 否则快捷方式/启动器注入环境变量就能让验签恒通过，绕过整套签名门禁。
    if (!app.isPackaged || process.env.CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE === '1') return override
    logMain('warn', '已忽略 CHIRON_UPDATE_PUBKEY：打包环境需显式设置 CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE=1')
    return UPDATE_PUBKEY
}

/** 增量更新只在打包后的 Windows x64 上启用；CHIRON_INCREMENTAL_DISABLED=1 可整体关闭。 */
function incrementalEnabled() {
    if (process.env.CHIRON_INCREMENTAL_DISABLED === '1') return false
    if (process.platform !== 'win32' || process.arch !== 'x64') return false
    if (!app.isPackaged) return false
    return true
}

function incrementalMaxRatio() {
    return normalizeMaxRatio(process.env.CHIRON_INCREMENTAL_MAX_RATIO)
}

/** 增量 Range 并发下载数：默认 4，可用 CHIRON_INCREMENTAL_CONCURRENCY 在 1-8 间覆写。 */
function incrementalConcurrency() {
    const raw = Number(process.env.CHIRON_INCREMENTAL_CONCURRENCY)
    if (!Number.isFinite(raw)) return 4
    return Math.max(1, Math.min(8, Math.floor(raw)))
}

function incrementalReleaseUrl(tag, name) {
    if (!tag || !name) return ''
    return `https://github.com/${UPDATE_REPO}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(name)}`
}

function incrementalManifestDir(version) {
    return versionDirFor(updateRootDir(), version)
}

function incrementalTagMatchesVersion(tag, version) {
    return tag === version || tag === `v${version}` || tag === `V${version}`
}

// 增量清单探测的短超时、失败负缓存（404 的老 release 不反复探测）与内存表。
const INCREMENTAL_PROBE_TIMEOUT_MS = 6000
const INCREMENTAL_MISS_TTL_MS = 10 * 60 * 1000
const incrementalManifestMisses = new Map()

function incrementalMissKey(version, tag) {
    return `${UPDATE_REPO}:${version}:${String(tag).toLowerCase()}`
}

function isIncrementalMissFresh(version, tag) {
    const key = incrementalMissKey(version, tag)
    const at = incrementalManifestMisses.get(key)
    if (at === undefined) return false
    if (Date.now() - at > INCREMENTAL_MISS_TTL_MS) {
        incrementalManifestMisses.delete(key)
        return false
    }
    return true
}

function rememberIncrementalMiss(version, tag) {
    incrementalManifestMisses.set(incrementalMissKey(version, tag), Date.now())
}

function forgetIncrementalMiss(version, tag) {
    incrementalManifestMisses.delete(incrementalMissKey(version, tag))
}

/**
 * 机会性获取增量清单 `files.json` + `files.json.sig`。
 *
 * 只有验签 + schema 校验都通过才缓存。已知发布 tag 时只探测该 tag；否则（latest.yml
 * 路径没有 tag）并发探测 `v<version>` / `V<version>` / `<version>`，全部请求共用
 * 短超时；404/缺失的候选进入内存负缓存，避免每次检查更新都重复请求。
 * 任何失败都返回 null，绝不阻塞检查更新或完整安装包下载。
 */
async function fetchIncrementalManifest(version) {
    if (!incrementalEnabled()) return null
    if (!lastUpdate || lastUpdate.version !== version) return null
    const candidates = []
    if (lastUpdate.tag) {
        // 已知发布 tag：只探测这个 tag —— 同一 release 的资产都在该 tag 下。
        candidates.push(String(lastUpdate.tag))
    } else {
        // 本仓 tag 常态是大写 V（如 V0.1.261229.01）：小写 v 与裸版本之外还要补大写 V。
        candidates.push(`v${version}`, `V${version}`, String(version))
    }
    const seen = new Set()
    const probes = []
    for (const tag of candidates) {
        if (!tag || seen.has(tag)) continue
        seen.add(tag)
        if (isIncrementalMissFresh(version, tag)) continue
        const url = filesManifestUrlForTag(UPDATE_REPO, tag)
        if (!url) continue
        probes.push({tag, url})
    }
    if (!probes.length) return null
    // 并发发起所有候选请求（共用短超时）；拿到响应再按候选顺序验签选择。
    const fetched = await Promise.all(
        probes.map(async ({tag, url}) => {
            try {
                const [raw, sigBuf] = await Promise.all([
                    httpsGetBuffer(url, 5, INCREMENTAL_PROBE_TIMEOUT_MS),
                    httpsGetBuffer(`${url}.sig`, 5, INCREMENTAL_PROBE_TIMEOUT_MS),
                ])
                return {tag, raw, sigText: sigBuf.toString('utf8')}
            } catch (error) {
                return {tag, error}
            }
        }),
    )
    for (const item of fetched) {
        const {tag, raw, sigText, error} = item
        if (error) {
            const code = Number(error?.status) || 0
            if (code === 404 || /HTTP 404/.test(String(error?.message || ''))) {
                rememberIncrementalMiss(version, tag)
            }
            continue
        }
        if (!decodeSignatureBase64(sigText)) continue
        const verified = verifySignature(raw, sigText, updatePublicKey())
        if (!verified.ok) {
            logMain('warn', `增量清单签名未通过（${verified.reason}），本次不提供增量更新`)
            continue
        }
        let parsed
        try {
            parsed = JSON.parse(raw.toString('utf8'))
        } catch {
            continue
        }
        const validated = validateFilesManifest(parsed, {platform: 'win32', arch: 'x64', version, releaseTag: tag})
        if (!validated.ok) {
            logMain('warn', `增量清单不合法（${validated.errors.slice(0, 5).join(', ')}），本次不提供增量更新`)
            continue
        }
        const dir = incrementalManifestDir(version)
        try {
            // 先写签名再写清单/元数据，每个文件各自原子替换，读端不会读到截断内容。
            await writeFileAtomic(path.join(dir, INCREMENTAL_SIGNATURE_FILE), sigText)
            await writeFileAtomic(path.join(dir, INCREMENTAL_MANIFEST_FILE), raw)
            await writeFileAtomic(path.join(dir, INCREMENTAL_META_FILE), JSON.stringify({tag}))
        } catch (err) {
            logMain('warn', `增量清单落盘失败：${err?.message || err}`)
            continue
        }
        forgetIncrementalMiss(version, tag)
        logMain('info', `增量清单可用：version=${version} tag=${tag} files=${validated.manifest.fileCount}`)
        return {tag, manifest: validated.manifest}
    }
    return null
}

/** 把增量可用性挂到检查结果上（可选字段，UI 可据此提示）。 */
async function attachIncrementalInfo(result) {
    if (!result || !result.ok || !result.hasUpdate) return result
    try {
        const info = await fetchIncrementalManifest(result.latest)
        if (info) result.incremental = true
    } catch (err) {
        logMain('warn', `增量清单获取失败（不影响完整更新）：${err?.message || err}`)
    }
    return result
}

/** 读取已落盘的增量清单并重新验签 + 校验（重启应用后也能继续增量更新）。 */
async function loadIncrementalSource(version) {
    if (!isSafeVersionSegment(version)) return null
    const dir = incrementalManifestDir(version)
    try {
        const meta = JSON.parse(await fs.promises.readFile(path.join(dir, INCREMENTAL_META_FILE), 'utf8'))
        const tag = typeof meta?.tag === 'string' ? meta.tag : ''
        if (!tag || !incrementalTagMatchesVersion(tag, version)) return null
        const raw = await fs.promises.readFile(path.join(dir, INCREMENTAL_MANIFEST_FILE))
        const sigText = (await fs.promises.readFile(path.join(dir, INCREMENTAL_SIGNATURE_FILE))).toString('utf8')
        if (!decodeSignatureBase64(sigText)) return null
        const verified = verifySignature(raw, sigText, updatePublicKey())
        if (!verified.ok) {
            logMain('warn', `本地增量清单验签失败（${verified.reason}），不使用增量更新`)
            return null
        }
        const validated = validateFilesManifest(JSON.parse(raw.toString('utf8')), {
            platform: 'win32',
            arch: 'x64',
            version,
            releaseTag: tag,
        })
        if (!validated.ok) return null
        return {tag, manifest: validated.manifest}
    } catch {
        return null
    }
}

/** 本地扫描结果缓存（path+size+mtime → sha256），避免每次安装都重算整个安装目录。 */
async function loadIncrementalHashCache() {
    const map = new Map()
    try {
        const parsed = JSON.parse(
            await fs.promises.readFile(path.join(updateRootDir(), INCREMENTAL_HASH_CACHE_FILE), 'utf8'),
        )
        if (!parsed || parsed.schema !== 1 || !parsed.entries || typeof parsed.entries !== 'object') {
            return map
        }
        for (const [rel, value] of Object.entries(parsed.entries)) {
            if (
                value &&
                Number.isFinite(value.size) &&
                Number.isFinite(value.mtimeMs) &&
                /^[0-9a-f]{64}$/i.test(String(value.sha256 || ''))
            ) {
                map.set(rel, {
                    size: value.size,
                    mtimeMs: value.mtimeMs,
                    sha256: String(value.sha256).toLowerCase(),
                })
            }
        }
    } catch {
        // 没有缓存：首次扫描全量计算 sha256
    }
    return map
}

async function saveIncrementalHashCache(cache) {
    try {
        const file = path.join(updateRootDir(), INCREMENTAL_HASH_CACHE_FILE)
        const entries = {}
        for (const [rel, value] of cache) entries[rel] = value
        // 统一走原子写（唯一临时名 + rename 重试）：并发保存不会争抢同一个 `.tmp`，
        // 写一半崩溃也不会留下被截断的 JSON 让下次启动丢掉全部缓存。
        await writeFileAtomic(file, JSON.stringify({schema: 1, entries}))
    } catch (err) {
        logMain('warn', `hash cache persist failed: ${err?.message || err}`)
    }
}

/**
 * `releases/latest` 404 时的回退：从公开的发布列表里自己挑最新版。
 *
 * 本仓的发布全部标成 pre-release（未签名，不进入 GitHub 的 "latest" 语义），
 * 所以 `/releases/latest/download/latest.yml` 对**每一个**版本都 404。
 * 这时真正的判据是发布列表：排除草稿，按 tag 的版本号取最大的那个，
 * 再从该 tag 固定路径取清单 —— 预发布版本同样能得到更新。
 */
async function checkUpdateViaReleaseList(current) {
  const listUrl = `https://api.github.com/repos/${UPDATE_REPO}/releases?per_page=30`
  const atomUrl = `https://github.com/${UPDATE_REPO}/releases.atom`
  let releases = null
  // 首选 releases.atom：不消耗 GitHub REST API 的匿名配额（60 次/小时/IP）。
  // 此前只查 API，出口 IP 配额耗尽时返回 HTTP 403，叠加 latest.yml 404 后
  // 更新检查彻底失效；atom 是页面级资源，同样包含公开的预发布版本。
  try {
    const xml = (await httpsGetBuffer(atomUrl)).toString('utf8')
    if (/<feed[\s>]/i.test(xml)) releases = parseReleasesAtom(xml)
  } catch (_) {
    // feed 不可用：下面退到 REST API（两者都失败才算真的读取失败）。
  }
  if (releases === null) {
    try {
      const raw = await httpsGetBuffer(listUrl)
      releases = JSON.parse(raw.toString('utf8'))
    } catch (err) {
      return {
        ok: false,
        reason: 'not-published',
        message: `更新清单不可用（latest.yml 404），读取发布列表也失败：${err?.message || String(err)}。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
        current,
      }
    }
  }
    let candidates = []
  try {
    // H57：把渠道/撤回/钉版策略显式传给选择器。
    //
    // 三者的取值都来自**主进程自己的配置**（环境变量），不接受渲染层输入 ——
    // 否则页面一句 \channel: stable\ 就能绕过运维的撤回决定。
      candidates = selectReleaseCandidates(releases, {
      current,
      channel: String(process.env.CHIRON_UPDATE_CHANNEL || '').trim() || undefined,
      withdrawn: String(process.env.CHIRON_UPDATE_WITHDRAWN || '')
        .split(',')
        .map(t => t.trim())
        .filter(Boolean),
      pin: String(process.env.CHIRON_UPDATE_PIN || '').trim() || undefined,
    })
  } catch (err) {
    return {
      ok: false,
      reason: 'not-published',
      message: `更新清单不可用（latest.yml 404），读取发布列表也失败：${err?.message || String(err)}。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
      current,
    }
  }
    if (!candidates.length) {
    return {
      ok: false,
      reason: 'not-published',
      message: `没有找到公开的安装包（Release 可能仍是草稿）。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
      current,
    }
  }
    // 最新 tag 可能漏传 latest.yml / 清单尚未传完 / 清单不合法：按版本号从高到低逐个
    // 尝试，直到拿到一份通过严格校验的清单；只有全部候选都失败才报错。
    let lastError = null
    for (const release of candidates) {
        try {
            const text = (await httpsGetBuffer(manifestUrlForTag(UPDATE_REPO, release.tag))).toString('utf8')
            // H45：清单必须过严格 schema —— 缺 sha512 / 大小非正 / 域名不在白名单，
            // 一律视为"不可用"，而不是"少校验一项照样装"。
            const validated = validateLatestManifest(parseLatestYml(text))
            if (!validated.ok) {
                lastError = {
                    reason: 'manifest-invalid',
                    message: `更新清单不合法（${validated.errors.join(', ')}）。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
                }
                continue
            }
            // tag 与清单版本交叉校验：防止候选顺序错误（如移动/复用 tag）把别的版本清单当成这一版。
            if (!incrementalTagMatchesVersion(String(release.tag || ''), validated.manifest.version)) {
                lastError = {
                    reason: 'manifest-invalid',
                    message: `发布 ${release.tag} 的清单版本（${validated.manifest.version}）与 tag 不一致，已忽略。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
                }
                continue
            }
            const manifest = {...validated.manifest, notes: validated.manifest.notes || ''}
            return attachIncrementalInfo(buildUpdateCheckResult(current, manifest, release))
        } catch (err) {
            lastError = {
                reason: 'not-published',
                message: `公开版本 ${release.tag} 的更新清单不可用（${err?.message || String(err)}）。请到发布页手动下载：${release.htmlUrl || `https://github.com/${UPDATE_REPO}/releases`}`,
            }
            continue
        }
    }
    return {
        ok: false,
        reason: lastError?.reason || 'not-published',
        message: lastError?.message || `没有找到可用的更新清单。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
        current,
    }
}

async function checkAppUpdate() {
  const current = app.getVersion()
  if (!app.isPackaged) {
    return { ok: false, reason: 'unpackaged', message: '开发模式不检查更新', current }
  }
  let text = ''
  try {
    text = (await httpsGetBuffer(UPDATE_MANIFEST_URL)).toString('utf8')
  } catch (err) {
    if (err?.status === 404) {
      // `releases/latest` 只认**稳定版**：预发布（本仓常态）或草稿都会 404。
      // 这不是网络故障，改走发布列表挑选真正最新的安装包。
      return checkUpdateViaReleaseList(current)
    }
    return { ok: false, reason: 'network', message: err?.message || String(err), current }
  }
  const validated = validateLatestManifest(parseLatestYml(text))
  if (!validated.ok) {
    return {
      ok: false,
      reason: 'manifest-invalid',
      message: `更新清单不合法（${validated.errors.join(', ')}）。请到发布页手动下载：https://github.com/${UPDATE_REPO}/releases`,
      current,
    }
  }
    return attachIncrementalInfo(buildUpdateCheckResult(current, validated.manifest, null))
}

/**
 * 在线升级任务（主进程后台执行）。
 *
 * 旧实现把"下载 → 校验 → 拉起"整个 Promise 交给渲染层 await：关闭设置页/重开窗口后
 * 没人再持有它，用户看到的就是"升级中断"；再次点击又从 0 开始下载（整包几百 MB）。
 * 现在改成主进程任务：
 *   - 下载/校验/拉起与渲染层生命周期解耦，关页面不影响；
 *   - `.part` 文件 + state.json 落盘，重新检查后按 HTTP Range 续传；
 *   - 渲染层通过 `desktop:update-status` 订阅进度，重开设置页能看到"已暂停/继续下载"。
 */
function updateRootDir() {
  return path.join(app.getPath('userData'), 'updates')
}

function updateStatePath() {
  return path.join(updateRootDir(), 'state.json')
}

function updateJobSnapshot() {
  if (!updateJob) return { state: 'idle' }
  return { ...updateJob }
}

let updateJobPersistQueue = Promise.resolve()

/** 持久化任务进度（约 1s 一次，避免每个 chunk 都写盘）。 */
async function persistUpdateJob(force = false) {
  if (!updateJob) return
  const now = Date.now()
  if (!force && now - updateJobSavedAt < 1000) return
  updateJobSavedAt = now
    // 快照后串行写盘：每次写到唯一临时文件再原子 rename，并发调用不会争抢同一个 `.tmp`，
    // 也不会用旧快照覆盖新快照。
    const snapshot = JSON.stringify(updateJob)
    const task = updateJobPersistQueue.then(async () => {
        try {
            await writeFileAtomic(updateStatePath(), snapshot)
        } catch (err) {
            logMain('warn', `update state persist failed: ${err?.message || err}`)
        }
    })
    updateJobPersistQueue = task.catch(() => {
    })
    return task
}

async function loadUpdateJobFromDisk() {
  try {
    const raw = await fs.promises.readFile(updateStatePath(), 'utf8')
    const parsed = JSON.parse(raw)
    if (!validUpdateJob(parsed)) return
      if (parsed.version === app.getVersion()) {
          // 目标版本已是当前运行版本：上次升级已完成，清掉残留 state.json，
          // 避免旧任务继续展示进度条或被再次"安装"。
          await fs.promises.rm(updateStatePath(), {force: true}).catch(() => {
          })
          return
      }
      const wasLaunching = parsed.state === 'launching'
    // 上次退出时还在下载：恢复到"已暂停"，由用户点击继续（或重新安装按钮）续传。
    if (parsed.state === 'downloading' || parsed.state === 'verifying' || parsed.state === 'launching') {
      parsed.state = 'paused'
    }
      // 旧 state.json 没有 mode 字段：按完整包任务处理。
      if (!parsed.mode) parsed.mode = 'full'
      // 旧版本用 mode=incremental + state=ready 表示"本地已一致"：迁移为 applied 终态。
      if (parsed.mode === 'incremental' && parsed.state === 'ready') {
          parsed.state = 'applied'
      }
      if (wasLaunching && isSafeVersionSegment(parsed.version)) {
          // 上次任务已交给 updater：app 重启后消费它的终态结果（result.json / updater.log），
          // 不能只把 launching 改成 paused —— 用户必须看到失败原因以及是否已回滚。
          const outcome = await readUpdaterOutcome(versionDirFor(updateRootDir(), parsed.version))
          if (outcome && !outcome.ok) {
              parsed.state = 'error'
              parsed.reason = 'updater'
              parsed.message = outcome.rolledBack
                  ? `更新器应用失败（已回滚到旧版本）：${outcome.error || '未知错误'}`
                  : `更新器应用失败（回滚未完成，请重新安装或手动恢复）：${outcome.error || '未知错误'}`
          } else if (outcome && outcome.ok && (outcome.version === app.getVersion() || parsed.version === app.getVersion())) {
              // 已成功升级到目标版本：清掉残留任务，不展示旧进度。
              await fs.promises.rm(updateStatePath(), {force: true}).catch(() => {
              })
              return
          } else if (outcome && outcome.ok) {
              parsed.state = 'error'
              parsed.reason = 'relaunch'
              parsed.message = `更新已应用，但未能自动重启到 ${parsed.version}：${outcome.relaunchError || '请手动重启应用'}`
          } else if (!outcome) {
              // 更新器被终止/崩溃/被安全软件拦截，没有留下 result.json 或 OK/FAILED 日志：
              // 不能停在 paused 让用户误以为还可以"继续下载"，给出可重试的明确错误。
              parsed.state = 'error'
              parsed.reason = 'updater'
              parsed.message = '上次更新未完成：更新程序没有留下结果（可能被安全软件拦截或异常退出），请重试'
          }
      }
    updateJob = parsed
  } catch {
    /* 没有历史任务 */
  }
}

/** 探测 pid 是否仍在运行（Windows 下 process.kill(pid, 0) 也可用）。 */
function isProcessAlive(pid) {
    if (!Number.isInteger(pid) || pid <= 0) return false
    try {
        process.kill(pid, 0)
        return true
    } catch (err) {
        return err?.code === 'EPERM'
    }
}

/** 读取 updates/updater.lock；只有记录里的 pid 仍存活且不是自己时才视为活跃更新器。 */
async function readActiveUpdaterLock() {
    const lockPath = path.join(updateRootDir(), UPDATER_LOCK_FILE)
    try {
        const raw = await fs.promises.readFile(lockPath, 'utf8')
        const parsed = JSON.parse(raw)
        if (!parsed || typeof parsed !== 'object') return null
        const pid = Number(parsed.pid)
        const startedAt = typeof parsed.startedAt === 'string' ? Date.parse(parsed.startedAt) : NaN
        if (Number.isFinite(startedAt) && Date.now() - startedAt > UPDATER_LOCK_STALE_MS) {
            // 更新器早已结束（被强杀/崩溃残留）：清掉陈旧 lock，即使 pid 现在被复用也不误判。
            logMain('warn', `清理陈旧的 updater.lock（startedAt=${parsed.startedAt} pid=${pid}）`)
            await fs.promises.rm(lockPath, {force: true}).catch(() => {
            })
            return null
        }
        if (!Number.isInteger(pid) || pid <= 0 || pid === process.pid) return null
        if (!isProcessAlive(pid)) {
            // 更新器已退出但没有清理 lock：顺手删掉，避免后续 PID 复用时误判。
            await fs.promises.rm(lockPath, {force: true}).catch(() => {
            })
            return null
        }
        return {pid, version: typeof parsed.version === 'string' ? parsed.version : ''}
    } catch {
        return null
    }
}

/**
 * 启动前检查是否有正在运行的 chiron-updater。
 *
 * 更新器与主进程不能同时操作安装目录：新启动的 Chiron 会锁住安装目录里的 exe，
 * 更新器替换/重启都会失败回滚。发现活跃更新器时提示用户并退出，让更新器完成并自动重启。
 * 返回 true 表示调用方应立即停止后续启动流程（进程即将退出）。
 */
async function handleActiveUpdaterOnBoot() {
    const lock = await readActiveUpdaterLock()
    if (!lock) return false
    logMain('warn', `检测到正在运行的更新器（pid=${lock.pid} version=${lock.version}），本次启动退出让更新器完成`)
    try {
        dialog.showMessageBoxSync({
            type: 'info',
            title: 'Chiron 正在完成更新',
            message: `Chiron 正在应用更新${lock.version ? `（${lock.version}）` : ''}，请稍候。`,
            detail: '更新完成后 Chiron 会自动重新打开；如果未自动打开，请稍后手动启动。',
            buttons: ['好'],
        })
    } catch {
        // 无桌面环境：直接退出
    }
    app.exit(0)
    return true
}

let updateJobLoadPromise = null
let updateDirsCleanupStarted = false

/**
 * 启动后台清理旧更新目录：保留当前活动任务的版本目录，
 * 其余 `updates/<version>/`（staging/ranges/旧安装包/旧日志）整目录删除。
 * 只在第一次调用时执行；失败不影响更新功能。
 */
function scheduleUpdateDirsCleanup() {
    if (updateDirsCleanupStarted) return
    updateDirsCleanupStarted = true
    void (async () => {
        try {
            if (!updateJob) await loadUpdateJob()
            const keep = []
            if (updateJob && isSafeVersionSegment(updateJob.version)) keep.push(updateJob.version)
            const removed = await pruneStaleUpdateDirs(updateRootDir(), keep, {
                // 10 分钟内仍有写入的目录（刚中断/正在续传的任务缓存）本轮跳过，避免与活动写盘竞争。
                minAgeMs: 10 * 60 * 1000,
            })
            if (removed.length) logMain('info', `已清理旧更新目录：${removed.join(', ')}`)
        } catch (err) {
            logMain('warn', `清理旧更新目录失败：${err?.message || err}`)
        }
    })()
}

async function loadUpdateJob() {
    if (updateJob) {
        scheduleUpdateDirsCleanup()
        return
    }
    if (updateJobLoadPromise) return updateJobLoadPromise
    updateJobLoadPromise = loadUpdateJobFromDisk().finally(() => {
        updateJobLoadPromise = null
        scheduleUpdateDirsCleanup()
    })
    return updateJobLoadPromise
}

/** 只接受本仓库 release 下的安装包，防 state.json 被改写成本地任意程序。 */
function validUpdateJob(job) {
  if (!job || typeof job !== 'object') return false
  if (!job.version || !job.asset || !job.url) return false
  if (!/\.(exe|msi)$/i.test(job.asset)) return false
    // 固定 tag 的下载地址，以及走 /releases/latest/download 的稳定版清单路径
    // （latest.yml 从 /releases/latest 取到时 lastUpdate.tag 为空，下载地址就是后者）。
    const releasePrefix = `https://github.com/${UPDATE_REPO}/releases/download/`
    const latestPrefix = `https://github.com/${UPDATE_REPO}/releases/latest/download/`
    if (!String(job.url).startsWith(releasePrefix) && !String(job.url).startsWith(latestPrefix)) return false
    if (job.mode !== undefined && !['', 'full', 'incremental'].includes(job.mode)) return false
    if (job.fallbackReason !== undefined && typeof job.fallbackReason !== 'string') return false
  return true
}

function newUpdateJobFromLatest() {
  const file = lastUpdate.file
  return {
    state: 'downloading',
    version: lastUpdate.version,
    url: installerUrlForTag(UPDATE_REPO, lastUpdate.tag || '', file.url),
    asset: path.basename(file.url),
    sha512: file.sha512 || '',
      signature: '',
      // 完整安装包大小（可能为 0）：持久化到任务里，跨重启仍能用于 compressed-larger 回退判断。
      installerSize: Number(file.size) || 0,
    total: 0,
    downloaded: 0,
    message: '',
      // 增量更新：mode '' 表示尚未决定，由 runUpdateJob 尝试增量后落成 incremental/full。
      mode: '',
      fallbackReason: '',
      incremental: null,
  }
}

async function sha512File(file) {
  return new Promise((resolve, reject) => {
    const h = crypto.createHash('sha512')
      // 1MB 读缓冲：大安装包（数十到数百 MB）的摘要计算明显更快。
      const s = fs.createReadStream(file, {highWaterMark: 1024 * 1024})
    s.on('data', c => h.update(c))
    s.on('error', reject)
    s.on('end', () => resolve(h.digest('base64')))
  })
}

/**
 * 取安装包的 Ed25519 签名资产（`<installer-url>.sig`，base64 文本）。
 * 发布流水线在出包后由 scripts/sign-update.mjs 生成并随 Release 上传；
 * 客户端在启动安装器前下载它，存进 job.signature 供 gateInstallerLaunch 验证。
 */
async function fetchInstallerSignature(job) {
    const url = signatureUrlForInstaller(job.url)
    if (!url) {
        throw Object.assign(new Error('安装包签名地址无效，已拒绝启动'), {reason: 'signature'})
    }
    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), UPDATE_HTTP_TIMEOUT_MS)
    try {
        const res = await net.fetch(url, {
            redirect: 'follow',
            signal: controller.signal,
            headers: {'User-Agent': `Chiron/${app.getVersion()}`},
        })
        assertTrustedUpdateResponse(res)
        if (!res.ok) {
            throw Object.assign(
                new Error(`安装包签名文件不可用（HTTP ${res.status}），已拒绝启动`),
                {reason: 'signature'},
            )
        }
        const text = (await res.text()).replace(/\s+/g, '')
        if (!/^[A-Za-z0-9+/]+={0,2}$/.test(text) || Buffer.from(text, 'base64').length !== 64) {
            throw Object.assign(new Error('安装包签名文件格式无效，已拒绝启动'), {reason: 'signature'})
        }
        return text
    } catch (err) {
        if (err?.name === 'AbortError') {
            throw Object.assign(new Error('下载安装包签名超时，已拒绝启动'), {reason: 'signature'})
        }
        throw err
    } finally {
        clearTimeout(timer)
    }
}

function incrementalFallbackError(reason, message) {
    const err = new Error(message || reason)
    err.incrementalFallback = reason
    return err
}

function isIncrementalChecksumError(err) {
    const msg = String((err && err.message) || err || '')
    // sha256/size 不符、staging 校验失败、Range 越界/参数非法、空条目非法、zlib 解压失败
    // 与补丁内容损坏（尺寸/头部/指令截断/越界/未知操作码）都说明本地缓存或归档字节已不可信：
    // 必须清掉 ranges/staging 后再重试，否则会反复复用坏缓存。
    return /sha256-mismatch|size-mismatch|staged-|range-out-of-bounds|range-invalid|empty-entry-invalid|decompress-failed|patch-size-mismatch|patch-header-invalid|patch-header-mismatch|patch-truncated|patch-overflow|patch-copy-out-of-range|patch-unknown-op/.test(
        msg,
    )
}

async function clearIncrementalArtifacts(version) {
    if (!isSafeVersionSegment(version)) return
    const dir = incrementalManifestDir(version)
    for (const name of ['staging', 'ranges']) {
        await fs.promises.rm(path.join(dir, name), {recursive: true, force: true}).catch(() => {
        })
    }
}

/**
 * 探测安装目录当前用户是否可写（写一个临时探针文件后立刻删除）。
 * 不可写时增量替换必然失败，用于提前回退完整安装包（由 NSIS 请求提权）。
 */
async function isInstallRootWritable(installRoot) {
    const probe = path.join(installRoot, `.chiron-write-probe-${process.pid}-${Date.now()}`)
    try {
        const handle = await fs.promises.open(probe, 'wx')
        await handle.close()
        await fs.promises.rm(probe, {force: true}).catch(() => {
        })
        return true
    } catch {
        return false
    }
}

/**
 * 只拉 `start..end`（闭区间）的归档字节到 `rangePath`。
 *
 * 已完成的 range 文件直接复用；写到一半的按已写字节续传（Range 从 start+have 开始）。
 * 服务端不支持 Range / 响应头对不上时抛带 `incrementalFallback` 的错，由调用方回退完整包；
 * 网络错误、HTTP 错误、下载不完整抛普通 Error，保留 `.bin` 供下次续传。
 */
/**
 * 把 fetch 响应体流式写入文件（flags 支持续传追加），边写边回调已写字节数。
 * 通过 stream.pipeline 批量搬运并合并写入：不再对每个网络分块单独 await handle.write，
 * 显著减少事件循环与系统调用往返；maxBytes 用于提前拒绝超出请求区间的响应。
 */
async function streamResponseBodyToFile(
    res,
    filePath,
    {flags = 'w', maxBytes = Infinity, onChunk, overflowError, hash} = {},
) {
    const body = res.body
    if (!body || typeof body.getReader !== 'function' || typeof Readable.fromWeb !== 'function') {
        throw new Error('download stream unavailable')
    }
    let written = 0
    const meter = new Transform({
        transform(chunk, _enc, cb) {
            if (!chunk || chunk.length === 0) {
                cb()
                return
            }
            if (written + chunk.length > maxBytes) {
                cb(typeof overflowError === 'function' ? overflowError() : new Error('download overflow'))
                return
            }
            written += chunk.length
            // 可选的哈希对象：写入时同步累计摘要，调用方无需把刚写好的文件再读一遍。
            if (hash) hash.update(chunk)
            try {
                onChunk?.(chunk.length)
            } catch {
                // 进度回调失败不影响下载本身
            }
            cb(null, chunk)
        },
    })
    const sink = fs.createWriteStream(filePath, {flags, highWaterMark: 1024 * 1024})
    await pipeline(Readable.fromWeb(body), meter, sink)
    return written
}

async function downloadArchiveRange({url, rangePath, archiveSize, start, end, signal, onBytes}) {
    const length = end - start + 1
    if (!Number.isInteger(length) || length <= 0) throw new Error('range-invalid')
    let have = 0
    let staleBytes = 0
    try {
        const st = await fs.promises.stat(rangePath)
        if (st.isFile()) {
            if (st.size === length) {
                // 大小对上不代表内容可信：必须有内容指纹且重新计算的 sha256 一致才复用。
                // 旧版本留下的无指纹缓存、或内容被改写的缓存，一律丢弃重下。
                if (await isRangeCacheValid(rangePath, length)) return rangePath
                staleBytes = st.size
                await fs.promises.rm(rangePath, {force: true}).catch(() => {
                })
                await fs.promises.rm(rangeCacheMetaPath(rangePath), {force: true}).catch(() => {
                })
            } else if (st.size > 0 && st.size < length) {
                have = st.size
                // 未写完的缓存没有指纹；续传完成后会重新生成。
                await fs.promises.rm(rangeCacheMetaPath(rangePath), {force: true}).catch(() => {
                })
            } else if (st.size > length) {
                await fs.promises.rm(rangeCacheMetaPath(rangePath), {force: true}).catch(() => {
                })
            }
        }
    } catch {
        // 没有缓存
    }
    if (staleBytes > 0) onBytes?.(-staleBytes)
    await fs.promises.mkdir(path.dirname(rangePath), {recursive: true})
    const from = start + have
    const res = await fetchUpdateAsset(url, {
        signal,
        headers: {
            'User-Agent': `Chiron/${app.getVersion()}`,
            Range: `bytes=${from}-${end}`,
        },
    })
    if (res.status !== 206 && res.status !== 200) {
        const err = new Error(`HTTP ${res.status}`)
        err.status = res.status
        throw err
    }
    if (res.status === 206) {
        const contentRange = (res.headers.get('content-range') || '').trim()
        const match = /^bytes (\d+)-(\d+)\/(\d+)$/.exec(contentRange)
        if (
            !match ||
            Number(match[1]) !== from ||
            Number(match[2]) !== end ||
            Number(match[3]) !== archiveSize
        ) {
            throw incrementalFallbackError(
                'range-header',
                `归档 Range 响应不匹配（${contentRange || '缺少 Content-Range'}）`,
            )
        }
    } else if (from !== 0 || end !== archiveSize - 1) {
        // 服务端忽略 Range 返回整个归档：只有"请求的本就是整档"才可接受。
        throw incrementalFallbackError('range-unsupported', '下载源不支持 Range 按需读取')
    }
    // 下载途中同步计算整段 range 的 sha256（续传时先补读本地已有的前缀）：
    // 写完后直接落指纹，不再把刚写好的整段文件重读一遍。
    const rangeHash = crypto.createHash('sha256')
    if (have > 0) {
        const prefix = fs.createReadStream(rangePath, {start: 0, end: have - 1, highWaterMark: 1024 * 1024})
        for await (const chunk of prefix) rangeHash.update(chunk)
    }
    // 流式写入（续传时以追加模式打开）：超长响应由 maxBytes 拒绝并触发回退。
    let written = await streamResponseBodyToFile(res, rangePath, {
        flags: have > 0 ? 'a' : 'w',
        maxBytes: length - have,
        onChunk: (n) => onBytes?.(n),
        overflowError: () => incrementalFallbackError('range-overflow', '归档 Range 内容超出请求区间'),
        hash: rangeHash,
    })
    written += have
    if (written !== length) throw new Error(`下载不完整（${written}/${length}）`)
    // 完整区间写完后落内容指纹；复用前会重新计算 sha256 比对。
    await writeRangeCacheMeta(rangePath, length, rangeHash.digest('hex'))
    return rangePath
}

/**
 * 完整安装包升级或首次运行后，本地基线只是目录扫描产物（owned:false），不能用来推断
 * 删除列表。这里回查**当前运行版本**官方发布中已验签的 files.json：清单列出了该版本
 * 官方安装的全部文件，可据此重建 owned:true 基线，让下一次增量更新仍可用。
 * 验签/校验失败或取不到任何候选时返回 null（调用方回退完整安装包），绝不把未验签的数据当基线。
 */
async function recoverOwnedBaselineFromOfficial({installRoot, baselinePath, version}) {
    if (!isSafeVersionSegment(version)) return null
    const candidateTags = []
    if (lastUpdate && lastUpdate.version === version && lastUpdate.tag) candidateTags.push(String(lastUpdate.tag))
    candidateTags.push(`V${version}`, `v${version}`, String(version))
    const tags = [...new Set(candidateTags)]
    // 并发探测所有候选（与 fetchIncrementalManifest 同一口径：含已知 tag 与裸版本号），
    // 再按候选顺序验签挑选；避免串行 6s 超时在最坏情况下把回退拖到十几秒。
    const probed = await Promise.all(
        tags.map(async (tag) => {
            try {
                const [raw, sigBuf] = await Promise.all([
                    httpsGetBuffer(incrementalReleaseUrl(tag, INCREMENTAL_MANIFEST_FILE), 5, INCREMENTAL_PROBE_TIMEOUT_MS),
                    httpsGetBuffer(incrementalReleaseUrl(tag, INCREMENTAL_SIGNATURE_FILE), 5, INCREMENTAL_PROBE_TIMEOUT_MS),
                ])
                return {tag, raw, sigText: sigBuf.toString('utf8')}
            } catch {
                return null
            }
        }),
    )
    for (const item of probed) {
        if (!item) continue
        const {tag, raw, sigText} = item
        try {
            if (!decodeSignatureBase64(sigText)) continue
            const verified = verifySignature(raw, sigText, updatePublicKey())
            if (!verified.ok) {
                logMain('warn', `官方清单验签失败（${tag}: ${verified.reason}），不恢复基线`)
                continue
            }
            const validated = validateFilesManifest(JSON.parse(raw.toString('utf8')), {
                platform: 'win32',
                arch: 'x64',
                version,
                releaseTag: tag,
            })
            if (!validated.ok) continue
            const payload = await writeInstalledBaseline({
                baselinePath,
                installRoot,
                version,
                owned: true,
                files: validated.manifest.files.map((f) => f.path),
            })
            logMain('info', `已从官方清单恢复已安装基线：tag=${tag} files=${payload.files.length}`)
            return {written: true, count: payload.files.length, files: payload.files, owned: true}
        } catch {
            // 该候选解析/写入失败：继续下一个
        }
    }
    return null
}

/**
 * 尝试按文件级增量完成本次更新。
 *
 * 返回 'done'：已交给 updater 并退出、已就绪、或已写明 error，不再走完整逻辑；
 * 返回 'fallback'：已把 job.mode 置为 'full' 并记下 fallbackReason，调用方继续下载完整安装包。
 */
async function tryIncrementalUpdate(job) {
    const fallback = async (reason) => {
        job.mode = 'full'
        job.fallbackReason = reason
        job.incremental = null
        // 已在 launching 阶段失败（如拉起 updater 失败）时先退回可重试状态再走完整包。
        if (job.state === 'launching') job.state = 'downloading'
        logMain('info', `增量更新回退完整安装包：version=${job.version} reason=${reason}`)
        await persistUpdateJob(true)
        return 'fallback'
    }
    if (!incrementalEnabled()) return fallback('disabled')
    if (!job.version || !isSafeVersionSegment(job.version)) return fallback('version-invalid')

    const installRoot = path.dirname(process.execPath)
    const launcher = path.join(installRoot, 'Chiron.exe')
    const updaterSrc = path.join(process.resourcesPath, UPDATER_EXE_NAME)
    let launcherOk = false
    try {
        launcherOk = fs.statSync(launcher).isFile()
    } catch {
        launcherOk = false
    }
    if (!launcherOk) return fallback('launcher-missing')
    let updaterOk = false
    try {
        updaterOk = fs.statSync(updaterSrc).isFile()
    } catch {
        updaterOk = false
    }
    if (!updaterOk) return fallback('updater-missing')
    if (!(await isInstallRootWritable(installRoot))) {
        // 安装目录不可写（例如装到 Program Files 且未提权）：增量替换必然 EPERM 回滚，
        // 提前回退完整安装包，由 NSIS 安装器自行请求 UAC 提权。
        logMain('warn', `安装目录不可写（可能需要管理员权限）：${installRoot}，回退完整安装包`)
        return fallback('install-readonly')
    }

    const source = await loadIncrementalSource(job.version)
    if (!source) return fallback('no-manifest')
    const {tag, manifest} = source
    if (manifest.baseVersion && manifest.baseVersion !== app.getVersion()) {
        logMain(
            'info',
            `增量清单绑定的基线版本为 ${manifest.baseVersion}，当前运行 ${app.getVersion()}，回退完整安装包`,
        )
        return fallback('base-version')
    }

    job.state = 'verifying'
    job.message = '正在比对本地文件…'
    await persistUpdateJob(true)

    let baseline
    try {
        baseline = await ensureInstalledFilesBaseline({
            installRoot,
            baselinePath: installedFilesPath(updateRootDir()),
            version: app.getVersion(),
        })
    } catch (err) {
        logMain('warn', `建立安装基线失败：${err?.message || err}`)
        return fallback('baseline-failed')
    }
    // 只有 updater 按上一版本已验签清单写下的 `owned: true` 基线，才能用来推断
    // "新版本不再包含的旧文件"。目录扫描产物（全量升级后的首次运行、旧格式基线）
    // 会把用户文件、运行期缓存也算进去，据此生成删除列表会误删数据。
    // 但"刚用完整安装包升级过"正是增量最需要的场景：先试着从当前版本的官方已验签清单
    // 重建 owned 基线，取不到/验签失败才回退完整包。
    if (!baseline || baseline.owned !== true) {
        const baselinePath = installedFilesPath(updateRootDir())
        baseline = await recoverOwnedBaselineFromOfficial({
            installRoot,
            baselinePath,
            version: app.getVersion(),
        })
    }
    if (!baseline || baseline.owned !== true) {
        logMain('info', `没有可信的上一版本文件清单（owned=${Boolean(baseline?.owned)}），回退完整安装包`)
        return fallback('no-baseline')
    }

    let scan
    try {
        const hashCache = await loadIncrementalHashCache()
        scan = await scanInstallFiles({installRoot, manifest, hashCache})
        await saveIncrementalHashCache(scan.cache)
    } catch (err) {
        logMain('warn', `扫描安装目录失败：${err?.message || err}`)
        return fallback('scan-failed')
    }

    // 完整安装包大小用于 compressed-larger 保护：优先用任务里持久化的值（跨重启有效），
    // 未知时 HEAD 探测真实安装包（GitHub 重定向到对象存储，仍带 Content-Length）并写回任务。
    let installerSize = Number(job.installerSize) || Number(lastUpdate?.file?.size) || 0
    if (!(installerSize > 0)) {
        installerSize = await probeInstallerSize(job.url)
        if (installerSize > 0) job.installerSize = installerSize
    }
    let plan
    try {
        plan = computeIncrementalPlan({
            manifest,
            status: scan.status,
            baselinePaths: baseline.owned === true ? baseline.files : null,
            maxRatio: incrementalMaxRatio(),
            installerSize,
        })
    } catch (err) {
        logMain('warn', `增量下载计划失败：${err?.message || err}`)
        return fallback('plan-failed')
    }
    if (plan.mode !== 'incremental') {
        return fallback(plan.fallbackReason || 'ratio')
    }

    job.mode = 'incremental'
    job.fallbackReason = ''
    job.reason = ''

    if (plan.download.length === 0 && plan.deleteList.length === 0) {
        // 本地文件已经与目标版本完全一致：不重启、不写 apply.json，直接标成 ready。
        job.incremental = {
            downloadBytes: 0,
            compressBytes: 0,
            totalBytes: plan.totalBytes,
            fileCount: 0,
            stagedCount: 0,
            totalFiles: manifest.files.length,
            ratio: 0,
        }
        // 本地已一致是终态（applied），不能复用 ready：ready 表示"安装器已拉起"，
        // 否则 startUpdateInstall 的 ready 分支会跳过增量、转去下载完整安装包。
        job.state = 'applied'
        job.message = '本地文件已与目标版本一致，重启应用后生效'
        await persistUpdateJob(true)
        return 'done'
    }

    const stagingDir = path.join(incrementalManifestDir(job.version), 'staging')
    let staged
    try {
        staged = await filterStagedFiles({stagingDir, files: plan.download})
    } catch {
        staged = {staged: [], remaining: plan.download}
    }
    const remaining = staged.remaining
    // 可应用补丁的条目走单独链路：下载补丁归档区间 → 与本地旧文件合成新文件；
    // 其余条目仍按原 zip 条目 Range 下载 + inflate。
    const patchEntries = remaining.filter((f) => f.patch)
    const plainEntries = remaining.filter((f) => !f.patch)
    const emptyEntries = plainEntries.filter((f) => f.csize === 0)
    const rangedEntries = plainEntries.filter((f) => f.csize > 0)

    let rangePlan
    try {
        rangePlan = planRangeDownloads({manifest, files: rangedEntries})
    } catch (err) {
        logMain('warn', `增量 Range 计划失败：${err?.message || err}`)
        await clearIncrementalArtifacts(job.version)
        return fallback('range-plan-failed')
    }

    let patchPlan
    try {
        patchPlan = patchEntries.length > 0
            ? planPatchDownloads({manifest, files: patchEntries})
            : {ranges: [], totalBytes: 0}
    } catch (err) {
        logMain('warn', `增量补丁计划失败：${err?.message || err}`)
        await clearIncrementalArtifacts(job.version)
        return fallback('patch-plan-failed')
    }

    const rangesDir = path.join(incrementalManifestDir(job.version), 'ranges')
    const archiveSizes = new Map(manifest.archives.map((a) => [a.name, a.size]))
    if (manifest.patches && manifest.patches.archive) {
        archiveSizes.set(manifest.patches.archive.name, manifest.patches.archive.size)
    }
    const allRanges = [...rangePlan.ranges, ...patchPlan.ranges]
    for (const group of allRanges) {
        const safeName = String(group.archive).replace(/[^A-Za-z0-9._-]/g, '_')
        group.path = path.join(rangesDir, `${safeName}.${group.start}-${group.end}.bin`)
        group.size = archiveSizes.get(group.archive)
    }

    job.incremental = {
        downloadBytes: remaining.reduce((sum, f) => sum + (f.patch ? f.patch.patchSize : f.size), 0),
        compressBytes: rangePlan.totalBytes + patchPlan.totalBytes,
        totalBytes: plan.totalBytes,
        fileCount: plan.download.length,
        stagedCount: staged.staged.length,
        totalFiles: manifest.files.length,
        ratio: Math.round(plan.ratio * 1000) / 1000,
    }
    job.total = rangePlan.totalBytes + patchPlan.totalBytes
    job.downloaded = 0
    for (const group of allRanges) {
        try {
            const st = await fs.promises.stat(group.path)
            if (st.isFile() && st.size <= group.length) job.downloaded += st.size
        } catch {
            // 还没下载
        }
    }
    job.state = 'downloading'
    job.message = ''
    await persistUpdateJob(true)

    const controller = new AbortController()
    let timer = null
    const resetIdleTimer = () => {
        if (timer) clearTimeout(timer)
        timer = setTimeout(() => controller.abort(), UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS)
    }
    resetIdleTimer()
    let rangeFailed = false
    let lastIncrementalPersist = 0
    try {
        // 有界并发 Range 下载：默认 4 路（CHIRON_INCREMENTAL_CONCURRENCY 可在 1-8 间覆写）。
        // 每个区间写独立的 rangePath，共用同一个 AbortController 与空闲超时计时器；
        // 任一区间失败立即中止其他在飞下载，避免故障时继续消耗流量。
        await runWithConcurrency(allRanges, incrementalConcurrency(), async (group) => {
            resetIdleTimer()
            try {
                // 是否复用缓存由 downloadArchiveRange 内部按内容指纹决定（写满的文件也要校验）。
                await downloadArchiveRange({
                    url: incrementalReleaseUrl(tag, group.archive),
                    rangePath: group.path,
                    archiveSize: group.size,
                    start: group.start,
                    end: group.end,
                    signal: controller.signal,
                    onBytes: (n) => {
                        job.downloaded += n
                        resetIdleTimer()
                        const now = Date.now()
                        if (now - lastIncrementalPersist > 1000) {
                            lastIncrementalPersist = now
                            void persistUpdateJob()
                        }
                    },
                })
            } catch (err) {
                rangeFailed = true
                controller.abort()
                throw err
            }
        })
        // 下载阶段结束：后面的解压/校验是本地磁盘操作，不应被下载空闲超时中止。
        if (timer) {
            clearTimeout(timer)
            timer = null
        }

        // 空文件在归档里没有压缩数据：直接在 staging 建空文件（同样先落 .part 再原子替换，
        // 避免覆盖残留同名文件时被占用）。
        await runWithConcurrency(emptyEntries, incrementalConcurrency(), async (entry) => {
            const dest = resolveUnder(stagingDir, entry.path)
            await fs.promises.mkdir(path.dirname(dest), {recursive: true})
            const tmp = `${dest}.part-${process.pid}-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
            try {
                await fs.promises.writeFile(tmp, Buffer.alloc(0))
                await renameWithRetry(tmp, dest)
            } catch (err) {
                await fs.promises.rm(tmp, {force: true}).catch(() => {
                })
                throw err
            }
        })

        job.state = 'verifying'
        job.message = ''
        job.downloaded = job.total || job.downloaded
        await persistUpdateJob(true)
        // 解压是 inflate（libuv 线程池）与磁盘写的混合负载：按与下载相同的并发上限并行处理，
        // 让 zlib 线程池与磁盘队列同时保持忙碌；每个条目写向不同目标，互不冲突。
        const extractTasks = []
        for (const group of rangePlan.ranges) {
            for (const entry of group.entries) {
                const dest = resolveUnder(stagingDir, entry.path)
                extractTasks.push({group, entry, dest})
            }
        }
        await runWithConcurrency(extractTasks, incrementalConcurrency(), async ({group, entry, dest}) => {
            await extractZipEntry({
                sourceFile: group.path,
                sourceOffset: entry.offset - group.start,
                csize: entry.csize,
                method: entry.method,
                expectedSize: entry.size,
                expectedSha256: entry.sha256,
                destPath: dest,
            })
        })
        // 补丁条目：解出 CHRPAT01 补丁并与安装目录里的旧文件流式合成，直接落 staging。
        const patchTasks = []
        for (const group of patchPlan.ranges) {
            for (const entry of group.entries) {
                const target = entry.target
                const dest = resolveUnder(stagingDir, target.path)
                patchTasks.push({group, entry, target, dest})
            }
        }
        await runWithConcurrency(patchTasks, incrementalConcurrency(), async ({group, entry, target, dest}) => {
            await applyPatchEntry({
                sourceFile: group.path,
                sourceOffset: entry.offset - group.start,
                csize: entry.csize,
                method: entry.method,
                patchSize: entry.patchSize,
                fromSha256: entry.fromSha256,
                expectedSize: target.size,
                expectedSha256: target.sha256,
                oldPath: resolveUnder(installRoot, target.path),
                destPath: dest,
            })
        })
        await verifyStagedFiles({stagingDir, files: plan.download})
    } catch (err) {
        if (err?.incrementalFallback) {
            logMain('warn', `增量下载不可用（${err.incrementalFallback}）：${err.message}，回退完整安装包`)
            await clearIncrementalArtifacts(job.version)
            return fallback(err.incrementalFallback)
        }
        if (err?.status === 404) {
            logMain('warn', '增量归档缺失（HTTP 404），回退完整安装包')
            await clearIncrementalArtifacts(job.version)
            return fallback('archive-missing')
        }
        if (err?.code === 'patch-old-mismatch') {
            // 扫描后本地旧文件被改动/替换：补丁的 fromSha256 不再成立，改走完整安装包。
            logMain('warn', '本地文件已变化，补丁不适用，回退完整安装包')
            await clearIncrementalArtifacts(job.version)
            return fallback('patch-old-mismatch')
        }
        if (!rangeFailed && (controller.signal.aborted || err?.name === 'AbortError')) {
            job.state = 'error'
            job.reason = 'download'
            job.message = `增量下载超时（${Math.round(UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS / 1000)} 秒无数据），请检查网络后重试`
        } else if (isIncrementalChecksumError(err)) {
            await clearIncrementalArtifacts(job.version)
            job.state = 'error'
            job.reason = 'checksum'
            job.message = `增量文件校验失败（${err?.message || err}），已清理缓存，请重试`
        } else if (isTransientFsError(err)) {
            // 退避重试后 staging 仍被其他进程占用：增量绕不开这个锁，改走完整安装包
            // （完整包落到 updates/<version>/<installer>，与 staging 不共享文件）。
            logMain('warn', `增量更新落盘被占用（${err.code}）：${err.message}，回退完整安装包`)
            await clearIncrementalArtifacts(job.version)
            return fallback('fs-busy')
        } else {
            job.state = 'error'
            job.reason = 'download'
            job.message = `增量下载失败：${err?.message || err}`
        }
        await persistUpdateJob(true)
        return 'done'
    } finally {
        clearTimeout(timer)
    }

    // 校验通过：写 apply.json、把 updater 复制到版本目录（运行中的 exe 不能被覆盖）、
    // 拉起它后退出应用；替换/回滚/重启由 chiron-updater 独立完成。
    // 目标副本用唯一名字：上一次失败/中断遗留的 updater 进程若仍占用旧文件，固定名会导致
    // 之后每次重试都在 copyFile 处失败（而完整安装包路径其实可用）。
    const updaterDst = path.join(
        incrementalManifestDir(job.version),
        `chiron-updater-${process.pid}-${Date.now()}.exe`,
    )
    // 目标版本自带的新 chiron-updater.exe 若已在本次计划里（并已通过 verifyStagedFiles 校验），
    // 优先用新版 updater 执行本次替换/回滚/重启；清单里没有它时才用当前版本自带的兜底。
    let updaterSource = updaterSrc
    const stagedUpdaterEntry = plan.download.find(
        (f) => f.path === `resources/${UPDATER_EXE_NAME}` || f.path === UPDATER_EXE_NAME,
    )
    if (stagedUpdaterEntry) {
        const stagedUpdater = resolveUnder(stagingDir, stagedUpdaterEntry.path)
        try {
            if ((await fs.promises.stat(stagedUpdater)).isFile()) updaterSource = stagedUpdater
        } catch {
            updaterSource = updaterSrc
        }
    }
    let applyPlan
    try {
        applyPlan = buildApplyPlan({
            version: job.version,
            pid: process.pid,
            installRoot,
            updateRootDir: updateRootDir(),
            launchExe: launcher,
            // 重启时保留原进程的启动参数（如 --dev / 模式开关），避免升级后丢失。
            launchArgs: process.argv.slice(1),
            files: plan.download,
            deleteList: plan.deleteList,
            allFiles: manifest.files.map((f) => f.path),
        })
    } catch (err) {
        logMain('warn', `增量 apply 计划生成失败：${err?.message || err}，回退完整安装包`)
        return fallback('apply-plan')
    }
    let applyPlanSHA256 = ''
    try {
        await writeApplyPlan(applyPlan)
        // apply.json 没有独立签名：把写出后的 sha256 经命令行绑定给更新器，
        // 防止计划文件在 spawn 之后被替换或篡改。
        applyPlanSHA256 = crypto
            .createHash('sha256')
            .update(await fs.promises.readFile(applyPlan.applyPath))
            .digest('hex')
        await fs.promises.copyFile(updaterSource, updaterDst)
    } catch (err) {
        // 准备阶段失败（磁盘满/被杀软拦截/文件占用）不能卡死更新：改走完整安装包。
        logMain('warn', `增量准备应用文件失败：${err?.message || err}，回退完整安装包`)
        await fs.promises.rm(applyPlan.applyPath, {force: true}).catch(() => {
        })
        return fallback('apply-plan')
    }

    // 先落盘 launching 再拉起 updater：即使进程在 spawn 与持久化之间被杀，
    // 重启后也能识别"上次已交棒"并消费 updater 的终态结果，而不是停留在 downloading/verifying。
    job.state = 'launching'
    job.message = ''
    job.reason = ''
    await persistUpdateJob(true)
    try {
        const child = spawn(
            updaterDst,
            ['--plan', applyPlan.applyPath, '--install-root', installRoot, '--plan-sha256', applyPlanSHA256],
            {
                detached: true,
                stdio: 'ignore',
                windowsHide: true,
            },
        )
        await new Promise((resolve, reject) => {
            child.once('error', reject)
            child.once('spawn', resolve)
        })
        child.unref()
    } catch (err) {
        // 被杀软拦截或二进制损坏时拉起失败：清理副本并回退完整安装包。
        logMain('warn', `无法启动更新程序：${err?.message || err}，回退完整安装包`)
        await fs.promises.rm(updaterDst, {force: true}).catch(() => {
        })
        return fallback('updater-spawn')
    }

    logMain(
        'info',
        `增量更新已交给 chiron-updater：version=${job.version} files=${plan.download.length} delete=${plan.deleteList.length}`,
    )
    app.quit()
    return 'done'
}

async function runUpdateJob() {
  const job = updateJob
    const finalInstaller = path.join(updateRootDir(), job.version, job.asset)
    if (job.mode !== 'full' && job.state !== 'ready' && !fs.existsSync(finalInstaller)) {
        const outcome = await tryIncrementalUpdate(job)
        if (outcome === 'done') return
    } else if (!job.mode) {
        job.mode = 'full'
    }
    await runFullUpdateJob(job)
}

// 单分片 16MB：分片数减半 → 重定向/握手/状态更新次数减半，同时保留完好的分片级续传粒度。
const FULL_DOWNLOAD_CHUNK_BYTES = 16 * 1024 * 1024

/**
 * 全量安装包并发 Range 下载（分片大小 16MB，按 CHIRON_INCREMENTAL_CONCURRENCY 控制并发）。
 * 每个分片独立落盘（<asset>.part.<index>），完整分片可跨重试/跨次启动续传；
 * 全部完成后流式合并为 .part 并在合并途中同步计算 SHA-512（不再二次整包读盘）。
 * 服务端不支持 Range 时返回 false（由调用方回退单流）。
 */
async function downloadFullInstallerConcurrent(job, {part, dir, final}) {
    const chunkPath = (index) => path.join(dir, `${job.asset}.part.${index}`)
    let total = Number(job.installerSize || job.total || 0)
    if (!Number.isFinite(total) || total <= 0) {
        const probe = new AbortController()
        const timer = setTimeout(() => probe.abort(), UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS)
        try {
            const res = await fetchUpdateAsset(job.url, {
                signal: probe.signal,
                headers: {'User-Agent': `Chiron/${app.getVersion()}`, Range: 'bytes=0-0'},
            })
            if (res.status !== 206) {
                await res.body?.cancel?.().catch(() => {
                })
                return false
            }
            const m = (res.headers.get('content-range') || '').trim().match(/^bytes\s+0-0\/(\d+)$/i)
            await res.body?.cancel?.().catch(() => {
            })
            total = Number(m?.[1] || 0)
            if (!m || !Number.isFinite(total) || total <= 0) return false
        } catch {
            return false
        } finally {
            clearTimeout(timer)
        }
    }
    total = Math.floor(total)
    if (total <= 0) return false
    job.total = total
    job.installerSize = total
    const ranges = []
    for (let start = 0, index = 0; start < total; start += FULL_DOWNLOAD_CHUNK_BYTES, index += 1) {
        ranges.push({index, start, end: Math.min(total - 1, start + FULL_DOWNLOAD_CHUNK_BYTES - 1)})
    }
    const isComplete = async (r) => {
        try {
            return (await fs.promises.stat(chunkPath(r.index))).size === r.end - r.start + 1
        } catch {
            return false
        }
    }
    const recount = async () => {
        let bytes = 0
        for (const r of ranges) if (await isComplete(r)) bytes += r.end - r.start + 1
        job.downloaded = bytes
        return bytes
    }
    await recount()
    job.state = 'downloading'
    await persistUpdateJob(true)
    let controller = null
    let timer = null
    let lastPersist = 0
    const resetIdleTimer = () => {
        if (timer) clearTimeout(timer)
        timer = setTimeout(() => controller?.abort(), UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS)
    }
    for (let attempt = 1; ; attempt += 1) {
        controller = new AbortController()
        resetIdleTimer()
        let rangeUnsupported = false
        try {
            await runWithConcurrency(ranges, incrementalConcurrency(), async (r) => {
                const want = r.end - r.start + 1
                const p = chunkPath(r.index)
                if (await isComplete(r)) return
                await fs.promises.rm(p, {force: true}).catch(() => {
                })
                resetIdleTimer()
                try {
                    const res = await fetchUpdateAsset(job.url, {
                        signal: controller.signal,
                        headers: {'User-Agent': `Chiron/${app.getVersion()}`, Range: `bytes=${r.start}-${r.end}`},
                    })
                    if (res.status === 200) {
                        rangeUnsupported = true
                        await res.body?.cancel?.().catch(() => {
                        })
                        throw Object.assign(new Error('服务端不支持 Range'), {rangeUnsupported: true})
                    }
                    if (res.status !== 206) {
                        const err = new Error(`HTTP ${res.status}`)
                        err.status = res.status
                        throw err
                    }
                    const m = (res.headers.get('content-range') || '').trim().match(/^bytes\s+(\d+)-(\d+)\/(\d+)$/i)
                    if (!m || Number(m[1]) !== r.start || Number(m[2]) !== r.end || Number(m[3]) !== total) {
                        rangeUnsupported = true
                        await res.body?.cancel?.().catch(() => {
                        })
                        throw Object.assign(new Error('Range 响应不匹配'), {rangeUnsupported: true})
                    }
                    // 流式写盘：pipeline 批量合并网络分块后写入，减少 await 写盘往返。
                    const written = await streamResponseBodyToFile(res, p, {
                        flags: 'w',
                        maxBytes: want,
                        onChunk: (n) => {
                            job.downloaded += n
                            resetIdleTimer()
                            if (Date.now() - lastPersist > 2000) {
                                lastPersist = Date.now()
                                void persistUpdateJob()
                            }
                        },
                        overflowError: () => new Error('分段下载超出预期大小'),
                    })
                    if (written !== want) throw new Error('分段下载不完整')
                } catch (err) {
                    await fs.promises.rm(p, {force: true}).catch(() => {
                    })
                    controller.abort()
                    throw err
                }
            })
            break
        } catch (err) {
            if (timer) {
                clearTimeout(timer)
                timer = null
            }
            if (rangeUnsupported || err?.rangeUnsupported) {
                for (const r of ranges) await fs.promises.rm(chunkPath(r.index), {force: true}).catch(() => {
                })
                job.downloaded = 0
                return false
            }
            const aborted = controller.signal.aborted || err?.name === 'AbortError'
            if (!aborted && attempt < 2) {
                logMain('warn', `安装包分段下载失败（attempt ${attempt}）：${err?.message || err}，1 秒后续传重试`)
                await new Promise((resolve) => setTimeout(resolve, 1000))
                await recount()
                continue
            }
            await recount()
            throw err
        }
    }
    if (timer) {
        clearTimeout(timer)
        timer = null
    }
    // 流式合并分片并同步计算 SHA-512：不再把整个安装包逐分片读进内存，
    // 也省掉合并后再整包读盘算摘要的一遍 I/O。
    const mergeHash = job.sha512 ? crypto.createHash('sha512') : null
    try {
        const mergedChunks = async function* mergeChunkFiles() {
            for (const r of ranges) {
                const input = fs.createReadStream(chunkPath(r.index), {highWaterMark: 1024 * 1024})
                for await (const chunk of input) yield chunk
            }
        }
        const sink = fs.createWriteStream(part, {highWaterMark: 1024 * 1024})
        if (mergeHash) {
            const meter = new Transform({
                transform(chunk, _enc, cb) {
                    mergeHash.update(chunk)
                    cb(null, chunk)
                },
            })
            await pipeline(Readable.from(mergedChunks()), meter, sink)
        } else {
            await pipeline(Readable.from(mergedChunks()), sink)
        }
    } catch (err) {
        await fs.promises.rm(part, {force: true}).catch(() => {
        })
        throw err
    }
    for (const r of ranges) await fs.promises.rm(chunkPath(r.index), {force: true}).catch(() => {
    })
    job.downloaded = total
    job.state = 'verifying'
    await persistUpdateJob(true)
    if (job.sha512) {
        const actual = mergeHash.digest('base64')
        if (actual !== job.sha512) {
            await fs.promises.rm(part, {force: true}).catch(() => {
            })
            job.downloaded = 0
            job.total = 0
            throw Object.assign(new Error('安装包校验失败（SHA-512 不一致），已删除并拒绝执行'), {reason: 'checksum'})
        }
    }
    // 校验通过后才把 .part 原子改名成最终安装包：openInstaller 读取的是 final，
    // 必须先落位（校验失败时上面已删掉 part，不会留下坏包）。
    if (final) await renameWithRetry(part, final)
    return true
}

async function runFullUpdateJob(job) {
  const dir = path.join(updateRootDir(), job.version)
  await fs.promises.mkdir(dir, { recursive: true })
  const part = path.join(dir, `${job.asset}.part`)
  const final = path.join(dir, job.asset)

    const openInstaller = async (knownSha512 = '') => {
    // H45：执行安装器前过完整门禁（摘要 + 发布者签名）。
      // 公钥内嵌在 update-pubkey.cjs（可用 CHIRON_UPDATE_PUBKEY 覆盖，仅测试/轮换用）；
      // `.sig` 从同一 Release 下载后存进 job.signature，缺失或格式不对同样 fail-closed。
      if (!job.signature) {
          try {
              job.signature = await fetchInstallerSignature(job)
              await persistUpdateJob(true)
          } catch (err) {
              job.state = 'error'
              job.message = (err && err.message) || String(err)
              await persistUpdateJob(true)
              return
          }
      }
        // 先流式计算安装包 sha512（大包不再整读进内存），用摘要签名门禁；
        // 只有摘要签名不通过（可能是旧版对整包字节签名的 .sig）时才把整包读入复验兼容。
        let digest = ''
        try {
            digest = typeof knownSha512 === 'string' && knownSha512 ? knownSha512 : await sha512File(final)
        } catch (err) {
            job.state = 'error'
            job.message = `读取安装包失败：${(err && err.message) || err}`
            await persistUpdateJob(true)
            return
        }
        let gate = gateInstallerLaunch({
            sha512: digest,
            manifest: {file: {sha512: job.sha512}},
            installerSignature: job.signature || '',
            publicKey: updatePublicKey(),
        })
        if (!gate.ok && gate.reason === 'bad-signature') {
            let bytes = null
            try {
                bytes = await fs.promises.readFile(final)
            } catch (err) {
                job.state = 'error'
                job.message = `读取安装包失败：${(err && err.message) || err}`
                await persistUpdateJob(true)
                return
            }
            gate = gateInstallerLaunch({
                buffer: bytes,
                sha512: digest,
                manifest: {file: {sha512: job.sha512}},
                installerSignature: job.signature || '',
        publicKey: updatePublicKey(),
            })
        }
    if (!gate.ok) {
      job.state = 'error'
      job.message = `安装包未通过校验（${gate.reason}），已拒绝启动`
      logMain('error', `installer launch refused: ${gate.reason}`)
      await persistUpdateJob(true)
      return
    }

    const failure = await shell.openPath(final)
    if (failure) {
      job.state = 'error'
      job.message = failure
      await persistUpdateJob(true)
      return
    }
    job.state = 'ready'
    job.message = ''
    await persistUpdateJob(true)
  }

  // 已经下载并校验过的包：复验后再次拉起（升级 UAC 取消后用户重试）。
  //
  // H45：旧实现的条件是 `!job.sha512 || 摘要相等` —— **没有摘要就直接放行**，
  // 于是"缓存包无摘要"等于永久免检。现在缺摘要即拒绝（与清单侧同一口径）。
  if (fs.existsSync(final)) {
    if (!job.sha512) {
      job.state = 'error'
      job.message = '缓存安装包缺少摘要，已拒绝启动（请重新下载）'
      await persistUpdateJob(true)
      return
    }
      let cachedDigest = ''
      try {
          cachedDigest = await sha512File(final)
      } catch {
          cachedDigest = ''
      }
      if (cachedDigest && cachedDigest === job.sha512) {
      job.downloaded = job.total || fs.statSync(final).size
          await openInstaller(cachedDigest)
      return
    }
    await fs.promises.rm(final, { force: true }).catch(() => {})
  }

    let concurrentDone = false
    try {
        concurrentDone = await downloadFullInstallerConcurrent(job, {part, dir, final})
    } catch (err) {
        job.state = 'error'
        job.message = (err && err.message) || String(err)
        if (err && err.reason) job.reason = err.reason
        await persistUpdateJob(true)
        return
    }
    if (concurrentDone) {
        job.state = 'launching'
        await persistUpdateJob(true)
        await openInstaller()
        return
    }
  let start = 0
  try {
    start = (await fs.promises.stat(part)).size
  } catch {
    start = 0
  }
  job.downloaded = start
  job.state = 'downloading'
  await persistUpdateJob(true)

    let controller = null
    let timer = null
    let lastFullPersist = 0
    const resetIdleTimer = () => {
        if (timer) clearTimeout(timer)
        timer = setTimeout(() => controller?.abort(), UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS)
    }
  try {
      // 最多两次：首次 + 校验失败后自动从头重下一次（网络截断/内容变动）。
      // retryPause/refreshStart 供网络异常时的短退避续传重试使用。
      const retryPause = () => new Promise((resolve) => setTimeout(resolve, 1000))
      const refreshStart = async () => {
          try {
              start = (await fs.promises.stat(part)).size
          } catch {
              start = 0
          }
          job.downloaded = start
      }
      for (let attempt = 1; ; attempt += 1) {
          controller = new AbortController()
          resetIdleTimer()
          const headers = {'User-Agent': `Chiron/${app.getVersion()}`}
          if (start > 0) headers.Range = `bytes=${start}-`
          let res
          try {
              res = await net.fetch(job.url, {
                  redirect: 'follow',
                  signal: controller.signal,
                  headers,
              })
          } catch (err) {
              // 瞬时网络错误（DNS 抖动/连接被重置）：保留 .part 自动续传重试一次；
              // 空闲超时（已 abort）不在此列，避免用户等待时间翻倍。
              const aborted = controller.signal.aborted || err?.name === 'AbortError'
              if (!aborted && attempt < 2) {
                  logMain('warn', `安装包下载网络错误（attempt ${attempt}）：${err?.message || err}，1 秒后续传重试`)
                  await retryPause()
                  await refreshStart()
                  if (timer) clearTimeout(timer)
                  continue
              }
              throw err
          }
          assertTrustedUpdateResponse(res)
          if (!res.ok && res.status !== 416) {
              const err = new Error(`HTTP ${res.status}`)
              err.status = res.status
              throw err
          }

          if (res.status === 416 && start > 0) {
              // 服务端认为偏移已到头：按已下载完成处理，走校验。
              job.downloaded = start
              job.total = start
          } else {
              let append = res.status === 206 && start > 0
              if (append) {
                  // 续传必须确认服务端返回的区间起点正是本地已落盘的偏移：
                  // 否则把错位字节追加进 .part 只会得到坏包。
                  const contentRange = (res.headers.get('content-range') || '').trim()
                  const matched = contentRange.match(/^bytes\s+(\d+)-/i)
                  if (!matched || Number(matched[1]) !== start) {
                      const expectedStart = start
                      await res.body?.cancel?.().catch(() => {
                      })
                      await fs.promises.rm(part, {force: true}).catch(() => {
                      })
                      start = 0
                      job.downloaded = 0
                      if (attempt < 3) continue
                      throw Object.assign(
                          new Error(`续传区间不匹配（期望从 ${expectedStart} 开始，服务端：${contentRange || '缺少 Content-Range'}）`),
                          {reason: 'download'},
                      )
                  }
              }
              if (!append) {
                  start = 0
                  job.downloaded = 0
              }
              const range = res.headers.get('content-range') || ''
              const rangeTotal = Number((range.match(/\/(\d+)$/) || [])[1] || 0)
              const len = Number(res.headers.get('content-length') || 0)
              job.total = rangeTotal || (len > 0 ? start + len : 0)
        if (job.total > 0) job.installerSize = job.total
              try {
                  // 流式写盘（续传时追加）：pipeline 批量搬运响应体并合并写入，
                  // 进度落盘按 1 秒节流（persistUpdateJob 自身也有 1 秒节流，这里避免高频调用）。
                  await streamResponseBodyToFile(res, part, {
                      flags: append ? 'a' : 'w',
                      onChunk: (n) => {
                          job.downloaded += n
                          resetIdleTimer()
                          const now = Date.now()
                          if (now - lastFullPersist > 1000) {
                              lastFullPersist = now
                              void persistUpdateJob()
                          }
                      },
                  })
              } catch (streamErr) {
                  const aborted = controller.signal.aborted || streamErr?.name === 'AbortError'
                  if (!aborted && attempt < 2) {
                      logMain('warn', `安装包下载中断（attempt ${attempt}）：${streamErr?.message || streamErr}，1 秒后续传重试`)
                      await retryPause()
                      await refreshStart()
                      if (timer) clearTimeout(timer)
                      continue
                  }
                  throw streamErr
              }
          }

          job.state = 'verifying'
          await persistUpdateJob(true)
          // 本地校验不受下载空闲超时约束。
          if (timer) {
              clearTimeout(timer)
              timer = null
          }
          if (job.sha512) {
              const actual = await sha512File(part)
              if (actual !== job.sha512) {
                  // 校验失败不能保留坏包，否则下次续传只会再次失败；先自动从头重下一次。
                  await fs.promises.rm(part, {force: true}).catch(() => {
                  })
                  job.downloaded = 0
                  job.total = 0
                  start = 0
                  if (attempt < 2) {
                      logMain('warn', `安装包校验失败（attempt ${attempt}），自动从头重新下载`)
                      job.state = 'downloading'
                      await persistUpdateJob(true)
                      continue
                  }
                  throw Object.assign(new Error('安装包校验失败（SHA-512 不一致），已删除并拒绝执行'), {
                      reason: 'checksum',
                  })
              }
          }
          break
      }
      await renameWithRetry(part, final)
    job.state = 'launching'
    await persistUpdateJob(true)
    await openInstaller()
  } catch (err) {
    job.state = 'error'
      if (controller?.signal.aborted || err?.name === 'AbortError') {
          job.message = `下载超时（${Math.round(UPDATE_DOWNLOAD_IDLE_TIMEOUT_MS / 1000)} 秒无数据），请检查网络后重试`
          job.reason = 'download'
      } else {
          job.message = err?.message || String(err)
          job.reason = err?.reason || 'download'
      }
    await persistUpdateJob(true)
  } finally {
    clearTimeout(timer)
  }
}

async function startUpdateInstall() {
  await loadUpdateJob()
  if (updateTask) return { ok: true, started: true, status: updateJobSnapshot() }
  if (lastUpdate) {
    const fresh = newUpdateJobFromLatest()
    if (!updateJob || updateJob.version !== fresh.version) updateJob = fresh
  }
  if (!updateJob || !validUpdateJob(updateJob)) {
    return { ok: false, reason: 'no-update', message: '请先检查更新' }
  }
    if (updateJob.state === 'launching') {
        // 已交棒 updater：重复点击只会再拉起一个 updater 或让替换半途失败。
        return {
            ok: true,
            started: false,
            status: updateJobSnapshot(),
            message: '更新正在应用，请稍候（应用会自动重启）',
        }
    }
    if (updateJob.state === 'applied') {
        // 增量计划判定本地文件已与目标版本一致：不再触发下载，尤其不能落入完整包下载。
        return {
            ok: true,
            started: false,
            status: updateJobSnapshot(),
            message: updateJob.message || '本地文件已与目标版本一致，无需重新下载',
        }
    }
  if (updateJob.state === 'ready') {
    // 已下载并校验过：直接再次拉起安装器，不重复下载。
    updateTask = runUpdateJob().finally(() => {
      updateTask = null
    })
    return { ok: true, started: true, status: updateJobSnapshot() }
  }
  updateJob.state = 'downloading'
  updateJob.message = ''
    updateJob.reason = ''
  await persistUpdateJob(true)
  updateTask = runUpdateJob().finally(() => {
    updateTask = null
  })
  return { ok: true, started: true, status: updateJobSnapshot() }
}

// userData 根必须在这里定下来，**早于单实例锁与 whenReady**：
// 锁文件、config.json、日志、两套 venv、PG 数据目录全都在它下面。晚一步定，就会出现
// 「锁在旧根、数据在新根」这种同一进程内两套目录并存的局面。
//
// 为什么不靠 package.json 的 name：那是 `frontend-vue`，安装后的数据目录叫
// `%APPDATA%\frontend-vue`，用户既认不出也不敢删。`resolveUserDataDir` 把它换成
// 可识别的固定名，同时保留 CHIRON_DESKTOP_USER_DATA 的显式覆盖。
//
// Electron 的 `appData` 在 ready 之前就能读（它只依赖 APPDATA 环境变量），
// 因此这里不会因为过早调用而拿到空值；拿不到就保持默认，不拿空串去 setPath。
// 隔离模式：本地模式的数据必须留在**当前 OS 用户的 appData** 之内。
// 判据取自 config.json 里已持久化的运行模式；全新安装（还没有 mode）按本地处理 ——
// 那是桌面端的主路径，宁可多收一次口子，也不要让首启就落在一个共享目录里。
// 云端模式已废除 ⇒ 数据永远留在本机，隔离恒开。
const enforceUserDataIsolation = true

try {
  let resolvedUserData = shared.resolveUserDataDir({
    appData: app.getPath('appData'),
    override: process.env.CHIRON_DESKTOP_USER_DATA,
    enforceIsolation: enforceUserDataIsolation,
  })
    // 默认目录名从 gh_Athenavi_chiron 改为 gh_Athenavi_chiron：全新安装直接用新目录；
  // 老用户升级时把旧目录整体 rename 过去。rename 失败（占用/跨卷/权限）就继续用旧目录，
  // 绝不因为改名让用户“看起来丢了数据”。
  const usingDefaultName =
    !String(process.env.CHIRON_DESKTOP_USER_DATA || '').trim() &&
    !String(process.env.CHIRON_DESKTOP_USER_DATA_DIR_NAME || '').trim()
  if (resolvedUserData && usingDefaultName) {
    const legacyUserData = path.join(app.getPath('appData'), shared.LEGACY_USER_DATA_DIR_NAME)
    if (!fs.existsSync(resolvedUserData) && fs.existsSync(legacyUserData)) {
      try {
        fs.renameSync(legacyUserData, resolvedUserData)
        logMain('info', `userData 已从旧目录迁移：${legacyUserData} -> ${resolvedUserData}`)
      } catch (err) {
        logMain('warn', `userData 目录迁移失败，继续使用旧目录：${err?.message || err}`)
        resolvedUserData = legacyUserData
      }
    }
  }
  if (resolvedUserData) app.setPath('userData', resolvedUserData)
} catch (err) {
  // 定目录失败不能让应用起不来：保持 Electron 默认值，后续安装/启动各自会报自己的错
  logMain('warn', `userData 目录改写失败，沿用默认值：${err?.message || err}`)
}

// 数据目录收口：本地模式的数据必须只有当前 OS 用户与 SYSTEM 可访问。
// 必须在单实例锁之前做 —— 锁文件本身就在这个目录里。
//
// 时机说明：这里只对**已存在**的 userData 根收口；`local/` 子树由引导器与
// Electron 后续创建，会继承根的 ACL，所以不必逐个子目录递归。
//
// H52：加固 = 补授权 + 移除继承 + **显式审计并清掉未授权显式 ACE** + 再验证
// （`audit: true`）。以前只取前两步，别人的显式 ACE 会原样留下。
// 结论不写日志了事，而是喂给敏感落盘门禁：没加固成功就不许写 token / provider key。
if (enforceUserDataIsolation) {
  let aclResult = { ok: false, reason: 'not-run' }
  try {
    aclResult = dataDirAcl.hardenDataDir({ dir: app.getPath('userData'), audit: true })
  } catch (err) {
    aclResult = { ok: false, reason: `harden-threw: ${err?.message || err}` }
  }
  sensitiveStoreGate.applyHardenResult(aclResult)
  // 输出**脱敏** DACL：主体名已打码，只保留"还有几条、属于哪个类别"。
  logMain(aclResult.ok ? 'info' : 'error',
    `数据目录权限收口：${aclResult.ok ? '通过' : `未通过（${aclResult.reason}）`} ${dataDirAcl.summarizeDacl(aclResult)}`)
}

// 项目根批准名单：设备桥与 open-path 共用的唯一真值来源。
// 必须在 `app.setPath('userData', ...)` 之后创建，否则名单会落到旧的默认目录里，
// 重装/升级后"已批准的根"凭空消失。
projectRoots = createApprovedRoots({
  dir: app.getPath('userData'),
  log: (level, message) => logMain(level, message),
})

// 内嵌浏览器的 CDP 端点（P4/P3 的落地前提）。
//
// 这一步**必须**在 whenReady 之前：`remote-debugging-port` 只在进程启动时读一次，
// 之后 appendSwitch 静默无效。失效的表现是"浏览器面板一直空白、agent 却在正常工作"，
// 没有报错，很难反查。端口用 0 让 Chromium 自选，实际值稍后从 DevToolsActivePort 读。
browserCdp.enableCdp(app, { enabled: process.env.CHIRON_BROWSER_EMBEDDED !== '0' })

// 单实例：第二次启动时聚焦已有窗口，而不是再开一个进程
const gotLock = app.requestSingleInstanceLock()
if (!gotLock) {
  app.quit()
} else {
  app.on('second-instance', () => {
    // 走 showMainWindow 而不是只 focus()：窗口可能正最小化在托盘里，
    // 单靠 focus() 不会把它从最小化状态里拉回来。
    showMainWindow()
  })

  app.whenReady().then(async () => {
    // Windows 通知/任务栏需要显式的 AppUserModelId，且要与打包 appId 一致
    if (process.platform === 'win32') app.setAppUserModelId(APP_ID)

      // 0) 先亮启动加载窗：后面还有模式选择、身份确认与本地后端启动，可能耗时十几秒。
      //    加载窗不依赖配置/后端状态，只显示首帧动画，必须抢在一切 await 之前建好。
      openSplashWindow()

      // 启动即恢复上次更新任务，并清扫旧 updates/<version> 目录（保留未完成任务）。
      // 先确认没有正在运行的 chiron-updater：否则当前进程会锁住安装目录，和更新器互相踩。
      // 放在 splash 之后：这一步要读盘 await，不能挡在「双击后马上出窗口」前面。
      if (await handleActiveUpdaterOnBoot()) return
      void loadUpdateJob().catch(() => {
      })

    // 1) 首启选择运行模式：必须在建窗之前完成 —— 它决定 session 分区、启动分流与注入的地址。
    //    全新安装与老配置迁移都走这里（判据是 needsModeChoice，见 askInitialMode）。
    try {
      await askInitialMode(readDeviceSettings())
    } catch (err) {
      logMain('warn', `initial mode selection failed: ${err?.message || err}`)
    }

    // 2) 二次确认：本地身份来自 OS 账户，补一道"人在场"的证明。
    //    必须在任何业务启动之前 —— 确认没过就不该建窗、不该拉后端。
    currentMode = resolveMode(readDeviceSettings())
    if (currentMode === 'local' && enforceUserDataIsolation) {
      if (!(await confirmUnlockWithHello())) {
        app.quit()
        return
      }
    }

    // 3) 按模式准备后端：本地模式先把本机后端拉起来（未安装则提示并给恢复选项）
    logMain('info', `starting in ${currentMode} mode`)
    if (currentMode === 'local') {
      // 首次启动（或运行时被破坏）时，安装要跑几分钟。此时主窗口还不存在，
      // 所以先弹一个进度窗口 —— 否则用户看到的是"点了图标，什么都没有"。
      // 已就绪就完全不建这个窗口，避免正常启动时闪一下。
      const runtimeState = inspectLocalRuntime()
      // 知识库索引服务（pageindex）的依赖是**可选但会静默下载几百 MB** 的那一类：
      // 老用户升级上来时它必然缺失。若只按 core/引擎判定，进度窗不会打开，那几百 MB
      // 就在后台默默下载 —— 用户看到的是"自托管用不了"，且没有任何进度提示。
      // 所以把它一并纳入判定（它 miss 不影响主栈启动，只影响窗口要不要出现）。
      const knowledgeNeedsInstall =
        Boolean(runtimeState.knowledge) && runtimeState.knowledge.ready === false
      const needsInstall = !runtimeState.ready || knowledgeNeedsInstall
      if (needsInstall) {
        const why = runtimeState.ready
          ? `knowledge runtime not ready (${runtimeState.knowledge?.reason}): ${runtimeState.knowledge?.message || ''}`
          : `local runtime not ready (${runtimeState.reason}): ${runtimeState.message || ''}`
        logMain('info', why)
        openInstallWindow()
      }

      // 进度/输出行只推给安装窗口；它在装完后会被销毁，广播会自行丢弃
      const runtimeHooks = needsInstall
        ? {
            onRuntimeStage: info => broadcastRuntimeStage(info),
            onRuntimeLine: line => logMain('info', `[runtime] ${line}`),
          }
        : {}

      // 每轮都带一个新的取消信号与用户选的源：上一轮被取消/换源之后，
      // 这里必须拿到干净的状态，否则重试会立刻又一次 abort。
      const runOnce = () => {
        const controller = runtimeInstallControl.reset()
        return startLocalBackend({
          ...runtimeHooks,
          signal: controller.signal,
          indexUrl: runtimeInstallControl.indexUrl || undefined,
        })
      }

      try {
        localBackend = await runOnce()
        let attempts = 0
        // 最多再重试两次；仍失败就继续建窗口，让错误页把原因写在界面上
        while (!localBackend.ok && attempts < 2) {
          // 失败事件必须标记 failed，安装页据此才露出"换源重试"。
          // 用户主动取消时不再弹恢复对话框，直接进主界面看错误页。
          const cancelled = localBackend.reason === 'install-cancelled'
          broadcastRuntimeStage({
            stage: 'failed',
            message: localBackend.message || '安装未完成',
            failed: true,
            retryableWithMirror: !cancelled,
          })
          if (cancelled) break
          attempts += 1
          const action = await askLocalBackendRecovery(localBackend)
          if (action === 'quit') {
            app.quit()
            return
          }
          localBackend = await runOnce()
        }
      } finally {
        // 无论成败都必须关掉：失败时留着它会盖住后面的错误页
        closeInstallWindow()
      }
      recordLocalStart(localBackend)
    }

    // 3) 精简菜单：保留复制/粘贴/全选/重载/开发者工具，去掉 Electron 默认的多余项
    Menu.setApplicationMenu(
      Menu.buildFromTemplate([
        {
          label: app.name,
          submenu: [
            { role: 'about' },
            { type: 'separator' },
            { role: 'hide' },
            { role: 'hideOthers' },
            { role: 'unhide' },
            { type: 'separator' },
            { role: 'quit' },
          ],
        },
        {
          label: '编辑',
          submenu: [
            { role: 'undo' },
            { role: 'redo' },
            { type: 'separator' },
            { role: 'cut' },
            { role: 'copy' },
            { role: 'paste' },
            { role: 'selectAll' },
          ],
        },
        {
          label: '视图',
          submenu: [
            { role: 'reload' },
            { role: 'forceReload' },
            { role: 'toggleDevTools' },
            { type: 'separator' },
            { role: 'resetZoom' },
            { role: 'zoomIn' },
            { role: 'zoomOut' },
            { type: 'separator' },
            { role: 'togglefullscreen' },
            { type: 'separator' },
          ],
        },
      ]),
    )

    // 配置页的两个动作。地址校验与持久化都在 config.cjs 里，主进程只做转发。
    // 同时校验 sender：只有应用自身页面（或开发服务器）能改服务地址。
    ipcMain.handle('desktop:test-api-url', (event, url) => {
      assertTrustedSender(event)
      return probe(url)
    })

    // 自绘标题栏的三个动作。target 一律从 event.sender 反查窗口，而不是用
    // 模块级的 mainWindow：安装窗口（openInstallWindow）也建在 createWindow 之前，
    // 用 mainWindow 会作用到错误的窗口，或者干脆什么都没发生。
    registerWindowControlIpc()
    registerAutoLock()
    // 内嵌浏览器视图的通道。惰性建视图：不用浏览器工具的会话不付这份开销。
    registerBrowserViewIpc()

    // 安装页的「取消」与「换源重试」。
    // 只允许安装窗口自己触发：这两个动作会中止本进程里正在跑的 uv，
    // 从主界面或任何其它页面打过来都该拒绝。
    ipcMain.handle(RUNTIME_CANCEL_CHANNEL, event => {
      assertTrustedSender(event)
      return handleRuntimeCancel()
    })
    ipcMain.handle(RUNTIME_MIRROR_CHANNEL, event => {
      assertTrustedSender(event)
      return handleRuntimeMirrorRetry()
    })
    ipcMain.handle('desktop:set-api-url', async (event, url, options) => {
      assertTrustedSender(event)
      // H79：服务地址变了 ⇒ 旧凭据**立刻作废**。
      //
      // 旧实现只写 apiUrl 并重启窗口，盘上 token 原样留着 —— 于是"A 服务登录后
      // 把地址改成 B"，下一次启动会把 A 的 Bearer 交给 B。这里在写入前比较
      // **规范化后的 origin**（`https://a.b` 与 `https://a.b:443` 视为同一个认证域），
      // 变了就清盘并要求重新登录。
      const before = currentCloudTokenOrigin()
      saveApiUrl(url, { allowInsecure: options && options.allowInsecure === true })
      const after = currentCloudTokenOrigin()
      if (!tokenOrigin.sameOrigin(before, after)) {
        await clearToken()
        deviceBridge?.notifyTokenChanged()
        logMain('info', `服务地址已切换（${before || 'unset'} → ${after || 'unset'}），已清除旧登录凭据`)
      }
      if (currentMode === 'cloud') {
        relaunchIntoApp()
        return true
      }
      // 本地模式下保存服务地址 = 用户要连远程服务：地址已在此刻确认过，
      // 切模式时不再把配置页排到下次启动（skipApiUrlConfirm）。
      await applyModeSwitch('cloud', { skipApiUrlConfirm: true })
      return true
    })

    // 「修改服务地址」的界面入口（设置页与登录页用）。
    // 在此之前唯一的入口是菜单里那个「连接设置…」—— 快捷键 Ctrl+,，而菜单栏默认隐藏，
    // 等于没有入口：地址填错时主界面连不上后端，设置页又在登录之后，用户只能手改 config.json。
    ipcMain.handle('desktop:open-setup', event => {
      assertTrustedSender(event)
      relaunchIntoSetup()
      return true
    })

    // token：异步读取（safeStorage 的 async API），保存/清除走 invoke；全部校验 sender。
    ipcMain.handle('desktop:get-token', async event => {
      assertTrustedSender(event)
      // H79：只交出**属于当前 API origin** 的凭据。
      // 归属不匹配时 token-store 已把盘上凭据清掉（A 服务登录后切到 B 的典型场景）：
      // 这里返回空串，渲染层据此走登录页，而不是拿着别人的 token 去连新服务。
      const origin = currentCloudTokenOrigin()
      const result = await readTokenResult(origin)
      if (result.cleared) {
        logMain('warn', `已清除不属于当前服务地址的登录凭据（${result.reason}）`)
      }
      return result.token
    })
    ipcMain.handle('desktop:save-token', async (event, token) => {
      assertTrustedSender(event)
      const next = String(token || '')
      // H52 门禁：目录没加固成功时不落 token（清空不拦 —— 那是减少泄露面的方向）。
      if (next && !sensitiveStoreGate.isAllowed()) {
        const refusal = sensitiveStoreGate.refusal('token')
        logMain('error', `拒绝保存登录凭据：${refusal.message}`)
        return false
      }
      // H79：凭据必须绑定 origin —— 主进程自己的配置才是归属的真相来源，
      // 不能用渲染层传回来的地址（否则一句谎话就能把 A 的 token 记到 B 名下）。
      const ok = await writeToken(next, currentCloudTokenOrigin())
      // 登录后 token 才可用：立即让设备桥重连，远程模式下项目文件才能马上读。
      deviceBridge?.notifyTokenChanged()
      return ok
    })
    ipcMain.handle('desktop:clear-token', event => {
      assertTrustedSender(event)
      const ok = clearToken()
      deviceBridge?.notifyTokenChanged()
      return ok
    })
    // 设备身份与桥状态（项目创建需要 device_id；设置页可展示连接状态）
    ipcMain.handle('desktop:get-device-id', event => {
      assertTrustedSender(event)
      return deviceBridge ? deviceBridge.ensureDeviceId() : null
    })
    ipcMain.handle('desktop:get-device-bridge-status', event => {
      assertTrustedSender(event)
      return deviceBridge ? deviceBridge.status() : null
    })
    // 团队挂载依赖：只允许受信页面查询/触发；下载地址与校验值由主进程固定。
    ipcMain.handle('desktop:mount-deps-status', event => {
      assertTrustedSender(event)
      return mountDeps ? mountDeps.status() : null
    })
    ipcMain.handle('desktop:install-mount-dep', (event, name) => {
      assertTrustedSender(event)
      return mountDeps ? mountDeps.install(String(name || '')) : { ok: false, reason: 'unsupported' }
    })

    // 设备设置与模式：真相在主进程的 config.json（契约 §1），渲染进程读到的只是它。
    //
    // 用 `readRuntimeDeviceSettings` 而不是 `readDeviceSettings`：后者会把磁盘上
    // 残留的 `mode:"cloud"`（云端模式已废除）原样交给渲染层，渲染层 `loadSettings()`
    // 拿它覆盖运行模式，「退出登录」就走云端分支真登出并清会话 —— 而云端登录页
    // 早已删除，用户被永久留在首页只剩「登录已过期，请重新登录」。详见 config.cjs。
    ipcMain.handle('desktop:get-device-settings', event => {
      assertTrustedSender(event)
      return readRuntimeDeviceSettings()
    })

    // ── 运行时自查（排障数据）──────────────────────────────────────────────
    //
    // 用户报「白屏 / 花屏 / 卡顿」时，壳里此前一条可查的数据都没有：日志只记加载
    // 失败与渲染进程崩溃，而最常见的一类（GPU 合成降级到软件渲染 —— 一切正常只是慢）
    // 完全不留痕。这两条通道只做**转录**，不做解释：
    //
    //   · `desktop:shell-graphics`  → GPU 特性状态原样透传（`app.getGPUFeatureStatus()`
    //     的取值域不受 Electron 承诺，壳里翻成"你的显卡被禁用了"会误导人）。
    //   · `desktop:shell-process-memory` → 只给进程类型 / 工作集 / 私有字节。
    //     `getAppMetrics()` 里还有 pid、进程名、命令行，全部丢弃：它们对排障没有
    //     增益，而过到渲染进程就成了"本地进程清单"这条不该存在的能力。
    //
    // 两者都无参数、都不落盘。
    ipcMain.handle('desktop:shell-graphics', event => {
      assertTrustedSender(event)
      return shellDiagnostics.graphicsReport({
        app,
        argv: process.argv,
        disableGpuEnv: process.env.CHIRON_DISABLE_GPU,
      })
    })

    ipcMain.handle('desktop:shell-process-memory', event => {
      assertTrustedSender(event)
      try {
        return { ok: true, rows: shellDiagnostics.processMemoryRows(app.getAppMetrics()) }
      } catch (err) {
        // 还没 ready 时 getAppMetrics 可能不可用：报"没拿到"，不报原因
        return { ok: false, rows: [], reason: err?.message || String(err) }
      }
    })

    // ── 可配置全局快捷键（回执）────────────────────────────────────────────
    //
    // 设置页要能显示「当前键位」和「为什么没生效」。注册失败（组合被别的程序占用）
    // 以前只往日志写一行 warn，用户按下去没反应只会以为功能坏了。
    ipcMain.handle('desktop:get-global-shortcuts', event => {
      assertTrustedSender(event)
      return quickAskShortcutState()
    })

    ipcMain.handle('desktop:set-global-shortcut', (event, payload) => {
      assertTrustedSender(event)
      if (!QUICK_ASK_SHORTCUT_SUPPORTED) return { binding: '', status: 'unsupported', error: '' }
      // 参数收敛：只认 `{ binding: string }`，其余（含超长串）交给
      // `normalizeBinding` 判死 —— 校验规则只有一份，就在 global-shortcut.cjs。
      const binding = typeof payload === 'string' ? payload : payload?.binding
      if (typeof binding !== 'string') return { ...quickAskShortcutState(), error: 'not-a-string' }
      if (!quickAskShortcut) {
        // 首次改键位前先建状态机（正常路径下 createWindow 已经建过）。
        registerQuickAskShortcut()
      }
      const state = quickAskShortcut ? quickAskShortcut.apply(binding) : quickAskShortcutState()
      // 托盘菜单上的 accelerator 跟着改：不同步的话，用户改完键位看到的还是旧的那个。
      if (tray) tray.setContextMenu(buildTrayMenu())
      if (state.status === 'unavailable') {
        logMain('warn', `quick-ask shortcut ${state.binding} rejected: already in use`)
      } else if (state.error && state.error !== 'unavailable') {
        logMain('warn', `quick-ask shortcut ${binding} rejected: ${state.error}`)
      } else {
        logMain('info', `quick-ask shortcut now ${state.status} (${state.binding || 'none'})`)
      }
      return state
    })

    /**
     * 复制文本（主进程通道）。
     *
     * 页面侧的 `navigator.clipboard.writeText()` 在桌面端有三道闸门：Chromium 权限
     * 白名单、文档焦点（`Document is not focused` 直接抛错）、安全上下文。任何一道
     * 没开都是**静默失败**，而调用点普遍不接 catch —— 用户看到的就是"所有复制按钮
     * 都没反应"。Electron 的 `clipboard` 模块在主进程里不受这三条约束，所以这里给它
     * 一条确定的通道（前端 `utils/clipboard.ts` 的标准通道失败后降级到这里）。
     *
     * 只接受字符串并截断到合理长度：剪贴板 IPC 能被页面任意调用，不该成为
     * "把 100MB 塞进系统剪贴板"的入口。
     */
    ipcMain.handle('desktop:copy-text', (event, text) => {
      assertTrustedSender(event)
      if (typeof text !== 'string') return { ok: false, reason: 'not-a-string' }
      const MAX_COPY_LENGTH = 4 * 1024 * 1024
      if (text.length > MAX_COPY_LENGTH) return { ok: false, reason: 'too-large' }
      try {
        clipboard.writeText(text)
        return { ok: true }
      } catch (err) {
        logMain('warn', `clipboard write failed: ${err?.message || err}`)
        return { ok: false, reason: 'write-failed', message: err?.message || String(err) }
      }
    })
    // ── 迷你输入框（F10 后半）────────────────────────────────────────────
    //
    // 来源校验比普通通道多一条：必须是**那个迷你窗口**。能力表只说明"quickAsk
    // 这类窗口能调这两条通道"，不能说明"这条事件真的来自它" —— 后者用 webContents 引用比。
    const isQuickAskSender = event => {
      assertTrustedSender(event)
      return Boolean(
        quickAskWindow &&
          !quickAskWindow.isDestroyed() &&
          event.sender === quickAskWindow.webContents,
      )
    }

    ipcMain.handle('desktop:quick-ask-submit', (event, payload) => {
      if (!isQuickAskSender(event)) return { ok: false, reason: 'unexpected-sender' }
      // 上限与主界面输入框同量级：迷你框只用来说一句话，超长文本按粘贴误差处理。
      const text = String(payload?.text ?? '').trim().slice(0, 8000)
      if (!text) return { ok: false, reason: 'empty' }
      if (!mainWindow || mainWindow.isDestroyed()) return { ok: false, reason: 'no-window' }
      quickAskWindow.hide()
      // 提交后必须把主界面带到前台：回答在那边流式输出，藏在托盘里等于没反应。
      showMainWindow()
      mainWindow.webContents.send(shared.QUICK_ASK_TEXT_CHANNEL, { text })
      return { ok: true }
    })

    ipcMain.on('desktop:quick-ask-cancel', event => {
      if (!isQuickAskSender(event)) return
      quickAskWindow.hide()
    })

    // 托盘未读计数（F10 后半）：渲染层轮询后推过来，主进程只负责显示。
    //
    // 用 `on` 而不是 `invoke`：这是纯展示型遥测，界面不需要等确认；每秒一次也不会
    // （30s 轮询）。未知/越界值由 `normalizeUnread` 收敛，不让一个脏数字把 tooltip 刷成 NaN。
    ipcMain.on('desktop:tray-unread', (event, payload) => {
      assertTrustedSender(event)
      const next = normalizeUnread(payload?.count)
      if (next === trayUnreadCount) return
      trayUnreadCount = next
      if (!tray) return // 托盘还没建（首次启动/图标缺失）：值先记着，createTray 会用上
      tray.setToolTip(trayTooltip(trayUnreadCount))
      tray.setContextMenu(buildTrayMenu())
    })

    // 系统通知（新未读且窗口在后台）。只在渲染层判定"变多 + hidden"后触发，
    // 主进程不重复判断业务条件；这里只做长度收敛与"平台不支持时安静跳过"。
    ipcMain.on('desktop:notify-native', (event, payload) => {
      assertTrustedSender(event)
      if (!Notification.isSupported()) return
      const title = String(payload?.title || 'Chiron').slice(0, 120)
      const body = String(payload?.body || '').slice(0, 500)
      if (!body) return
      try {
        const notice = new Notification({ title, body })
        notice.on('click', () => showMainWindow())
        notice.show()
      } catch (err) {
        // 系统通知是旁路：托盘角标已经更新，弹不出来只记一条 warn。
        logMain('warn', `native notification failed: ${err && err.message}`)
      }
    })

    /**
     * 引擎环境变量开关（白名单，见 engine-env.cjs）。
     *
     * 为什么这条 IPC 必须存在：`SUPERAGENT_TAKEOVER_ENABLED` 这类开关只认进程
     * 环境变量，而打包态从开始菜单启动、没有 shell 可设。没有界面入口就等于
     * "这个功能永远是关的"—— 用户只能改服务端环境变量，而桌面端根本没有服务端。
     *
     * 只返回**白名单内**的项与它们的说明，不接受任意键：`APP_SECRET` /
     * `SANDBOX_BACKEND` 这类值不可由渲染进程改写（安全边界，理由见该模块文档）。
     */
    ipcMain.handle('desktop:get-engine-env-settings', event => {
      assertTrustedSender(event)
      const dataDir = resolveLocalDataDir()
      return {
        ok: true,
        dataDir,
        // 界面要能显示"这项是布尔、默认关"，所以把规格一起下发而不是让前端另写一份
        toggles: engineEnvSettings.ENGINE_TOGGLES.map(spec => ({ ...spec })),
        values: engineEnvSettings.readEngineEnvSettings(dataDir),
      }
    })

    /**
     * 保存开关。写入后**不会**自动重启引擎：重启会中断正在进行的会话，
     * 这一步留给用户显式触发（界面上的「重启本地后端」）。
     * 返回写入后的值，让界面显示真相而不是它自己以为的值。
     */
    ipcMain.handle('desktop:save-engine-env-settings', (event, toggles) => {
      assertTrustedSender(event)
      try {
        const dataDir = resolveLocalDataDir()
        const saved = engineEnvSettings.writeEngineEnvSettings(dataDir, toggles)
        logMain('info', `engine env toggles saved: ${JSON.stringify(saved)}`)
        return { ok: true, values: saved }
      } catch (err) {
        // 写盘失败要如实回传：界面不能显示"已保存"然后重启后一切照旧
        return { ok: false, reason: 'write-failed', message: err?.message || String(err) }
      }
    })

    // 当前 OS 账户：本地模式下它**就是**应用用户（一个 OS 账户一套数据，
    // 见 data-dir-acl.cjs 与 userData 的隔离根）。账户页显示它，用户才知道
    // 自己看到的是哪一份数据。
    ipcMain.handle('desktop:get-os-account', event => {
      assertTrustedSender(event)
      return dataDirAcl.currentAccount()
    })

    /**
     * 验证当前 Windows 账户密码 —— 本地模式「锁定」后的解锁入口。
     *
     * ## 为什么要这一条
     *
     * 本地模式的身份来自 OS 账户（一个 Windows 用户 = 一个应用用户），网关按本机
     * 回环来源免口令签发会话。也就是说**坐到这台机器前的人就自动是账户主人**。
     * 共用工作站上这不够：登录 Windows 后人走开、屏幕没锁，回来的是另一个人。
     *
     * 此前「退出登录」在本地模式下会**立刻重建同一个会话**（等于没登出），用户点完
     * 只看到界面闪一下；而若把重建去掉，就变成"点一次登出整个应用永久不可用"。
     * 两条路都不对 —— 正确的语义是**锁定**：证明"还是同一个人"之后回到原状态。
     *
     * ## 为什么直接验密码，不先试 Windows Hello
     *
     * 这里的语义是"解锁"，必须**确定**会要密码，界面才能一次把输入框摆出来。
     * Hello 弹窗与密码框二选一会让界面先猜一次；而这个判断在主进程里随时可能变
     * （设备忙 / 组策略）。清空数据那条路仍走 `confirmSensitiveAction`（Hello 优先），
     * 因为那是不可逆动作，能上强认证就上强认证。
     *
     * ## 失败原因必须分类
     *
     * `bad-credential`（密码错，可重试）与 `verification-unavailable`（断网 / 域控
     * 不可达，用户没错）是两件完全不同的事。后者若也报"密码错误"，用户会反复试一个
     * 正确的密码。
     *
     * 密码只在本次调用内存在：不写日志、不落盘、不进返回值。
     */
    ipcMain.handle('desktop:verify-lock-password', async (event, payload) => {
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        // 云端模式的身份不来自 OS 账户，解锁没有可验证的对象。
        return { ok: false, reason: 'not-local', message: '只有本地模式需要解锁' }
      }
      const password = payload && typeof payload.password === 'string' ? payload.password : ''
      const secondFactor = payload && typeof payload.token === 'string' ? payload.token : ''
      if (!password) {
        return { ok: false, reason: 'needs-password', message: '请输入当前 Windows 账户密码' }
      }
      const account = dataDirAcl.currentAccount()
      const result = await accountVerify.verifyAccountPassword({ account, password })
      if (!result.ok) {
        // 环境原因（不可用 / 平台不支持）：用户没错，别报成密码错。
        if (result.reason === 'unavailable' || result.reason === 'unsupported') {
          logMain('warn', `解锁验证不可用：${result.message || result.reason}`)
          return {
            ok: false,
            reason: 'verification-unavailable',
            message: result.message,
            // 附上 OS 账户名：界面要能说清"正在验证哪一个账户"
            account,
          }
        }
        logMain('warn', `解锁验证未通过：${result.reason}`)
        return { ok: false, reason: result.reason, message: result.message, account }
      }

      // ── 第二因素（可选）──
      //
      // 顺序是刻意的：**先验 OS 密码，再验 TOTP**。反过来的话，攻击者可以先拿
      // 无限次的验证码猜错去试探"这台机器有没有开 2FA"，而 OS 密码验证本身就是
      // 一道昂贵闸门（LogonUser + 账户锁定策略）。
      //
      // 未启用 2FA 时 `verify()` 返回 `{ok:true, skipped:true}` —— 不能因为用户
      // 没开第二因素就拒绝解锁（那会让升级上来的用户直接进不去）。
      const status = await twoFactor.getStatus()
      if (status.unreadable) {
        // H48：**不可读 ≠ 未启用**。
        //
        // 旧行为是"记一条 warning 然后当没开 2FA 放行" —— 密文损坏 / 密钥轮换后
        // 第二因素被**静默关闭**，而这次解锁还会成功，用户永远不会知道。
        // 现在直接拒绝解锁，并把"重置 2FA"作为显式恢复路径交给用户选择
        // （`desktop:two-factor-reset`），而不是我们替他决定把第二因素关掉。
        logMain('error', '2FA 配置不可读：拒绝解锁，要求显式重置')
        return {
          ok: false,
          reason: 'second-factor-unreadable',
          recoverable: 'reset-two-factor',
          message:
            '第二因素配置无法读取（密钥损坏或被系统重置）。已拒绝解锁；请在 2FA 面板重置后重试。',
          account,
        }
      }
      if (status.enabled) {
        if (!secondFactor) {
          // 让界面切到"输入验证码"那一步，而不是报"密码错误"
          return { ok: false, reason: 'needs-second-factor', message: '请输入验证码', account }
        }
        const second = await twoFactor.verify(secondFactor)
        if (!second.ok) {
          logMain('warn', `第二因素验证未通过：${second.reason}`)
          // 原因**原样**带出去：`replayed`（这个码刚用过，等 30 秒）与 `mismatch`
          // （码不对）对用户是两条不同的行动指引，混成一句只会让人反复试同一个码。
          return {
            ok: false,
            reason:
              second.reason === 'needs-token'
                ? 'needs-second-factor'
                : second.reason || 'bad-second-factor',
            message: second.reason === 'replayed' ? '这个验证码刚用过，请等下一个' : '验证码不正确',
            account,
          }
        }
      }

      logMain('info', '解锁验证通过')
      return { ok: true, reason: 'verified', message: '' }
    })

    // ── 可选第二因素（TOTP）──
    //
    // 为什么配置动作全部放主进程：`two-factor.bin` 是 safeStorage 加密的，
    // 渲染进程既读不到、也不该读。它只能拿到"开没开 / 还剩几个恢复码"这类
    // 状态，以及启用那一刻**唯一一次**的明文恢复码。
    ipcMain.handle('desktop:get-two-factor-status', async event => {
      assertTrustedSender(event)
      return { ok: true, status: await twoFactor.getStatus() }
    })

    /**
     * 开始启用：生成候选密钥 + otpauth URI，但**不落盘**。
     *
     * 密钥会回给渲染进程（它要显示出来供手动输入，或编码成二维码）。这不是泄露：
     * 它此刻还没生效，用户不确认就等于什么都没发生；而确认要求回填一个当前有效的
     * 验证码 —— 手机没配对成功就不可能通过。
     */
    ipcMain.handle('desktop:begin-two-factor', async event => {
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '只有本地模式支持第二因素' }
      }
      const status = await twoFactor.getStatus()
      if (status.enabled) {
        return { ok: false, reason: 'already-enabled', message: '第二因素已启用' }
      }
      const started = twoFactor.beginEnrollment({ account: dataDirAcl.currentAccount() })
      return { ok: true, secret: started.secret, otpauth: started.otpauth }
    })

    /**
     * 确认启用：验证用户回填的验证码。
     *
     * 返回**明文恢复码**（唯一一次）。文案里必须强调这一点 —— 关掉弹窗就再也
     * 拿不到了，而它们是 TOTP 设备丢失时唯一的出路。
     */
    ipcMain.handle('desktop:confirm-two-factor', async (event, payload) => {
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '只有本地模式支持第二因素' }
      }
      const token = payload && typeof payload.token === 'string' ? payload.token : ''
      const result = await twoFactor.confirmEnrollment(token, {
        account: dataDirAcl.currentAccount(),
      })
      if (!result.ok) {
        logMain('warn', `第二因素启用失败：${result.reason}`)
        return { ok: false, reason: result.reason, message: '验证码不正确或配置写入失败' }
      }
      logMain('info', '第二因素已启用')
      return { ok: true, recoveryCodes: result.recoveryCodes }
    })

    /** 停用：删掉配置。需要密码 —— 否则旁人拿到未锁的窗口就能把第二因素关掉。 */
    ipcMain.handle('desktop:disable-two-factor', async (event, payload) => {

    /**
     * H48：重置**不可读**的 2FA 配置（唯一合法用途）。
     *
     * 解锁在密文不可读时会被拒绝（fail-closed），所以必须有一条用户可走的恢复路径，
     * 否则等于把用户永久锁死 —— 那只是把"静默关闭第二因素"换成了"永久不可用"。
     * 状态可读时本接口拒绝，避免用它绕过正常的「停用（需密码）」流程。
     */
    ipcMain.handle('desktop:reset-two-factor', async event => {
      assertTrustedSender(event)
      const result = await twoFactor.reset()
      logMain(result.ok ? 'warn' : 'info', `2FA reset: ${result.reason}`)
      return { ...result, status: await twoFactor.getStatus() }
    })
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '只有本地模式支持第二因素' }
      }
      const password = payload && typeof payload.password === 'string' ? payload.password : ''
      if (!password) {
        return { ok: false, reason: 'needs-password', message: '停用第二因素需要验证账户密码' }
      }
      const account = dataDirAcl.currentAccount()
      const verified = await accountVerify.verifyAccountPassword({ account, password })
      if (!verified.ok) {
        return {
          ok: false,
          reason: verified.reason === 'bad-credential' ? 'bad-credential' : 'verify-failed',
          message: verified.message || '账户密码验证未通过',
        }
      }
      const result = await twoFactor.disable()
      if (!result.ok) return { ok: false, reason: result.reason, message: '删除配置失败' }
      logMain('info', '第二因素已停用')
      return { ok: true }
    })

    /** 重新生成恢复码（旧的立即失效）。需要密码，理由同停用。 */
    ipcMain.handle('desktop:regenerate-recovery-codes', async (event, payload) => {
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '只有本地模式支持第二因素' }
      }
      const password = payload && typeof payload.password === 'string' ? payload.password : ''
      if (!password) {
        return { ok: false, reason: 'needs-password', message: '重新生成恢复码需要验证账户密码' }
      }
      const verified = await accountVerify.verifyAccountPassword({
        account: dataDirAcl.currentAccount(),
        password,
      })
      if (!verified.ok) {
        return {
          ok: false,
          reason: verified.reason === 'bad-credential' ? 'bad-credential' : 'verify-failed',
          message: verified.message || '账户密码验证未通过',
        }
      }
      const result = await twoFactor.regenerateRecoveryCodes()
      if (!result.ok) return { ok: false, reason: result.reason, message: '写入失败' }
      return { ok: true, recoveryCodes: result.recoveryCodes }
    })

    ipcMain.handle('desktop:set-mode', (event, mode, opts) => {
      assertTrustedSender(event)
      return applyModeSwitch(mode, opts)
    })
    ipcMain.handle('desktop:restart', event => {
      assertTrustedSender(event)
      restartNow()
      return true
    })

    /**
     * 清空本机数据 —— 设置页「运行模式」标签页里唯一的破坏性动作。
     *
     * **为什么 Hello 确认放在主进程**：渲染进程只是界面，它说"用户确认过了"
     * 不等于真的确认过；一个被注入的页面可以照样调这个 IPC。
     * 所以核对身份的这一步必须在主进程、在真正动手之前完成。
     *
     * 分批次的确认（勾选 → 手打确认词）在渲染进程做，那是防误触；
     * 这里是防冒用，两者不能互相替代。
     *
     * 失败返回结构化结果而不是抛错：界面要能区分"用户拒绝"（不该报错弹窗）
     * 与"清空过程出错"（要给出可读原因）。
     */
    /**
     * 本机 Windows Hello 是否可用。渲染进程据此决定要不要显示密码输入框 ——
     * 不可用时主进程不会放行清空操作，界面应提前告知，而不是等两次确认后才发现。
     */
    ipcMain.handle('desktop:get-hello-availability', async event => {
      assertTrustedSender(event)
      if (process.platform !== 'win32') {
        return { available: false, platform: process.platform }
      }
      try {
        const availability = await windowsHello.checkAvailability()
        return { available: availability === 'Available', availability: availability || 'unknown' }
      } catch (err) {
        logMain('warn', `Windows Hello 可用性探测失败：${err?.message || err}`)
        return { available: false, availability: 'unknown' }
      }
    })

    ipcMain.handle('desktop:wipe-local-data', async (event, payload) => {
      assertTrustedSender(event)

      // 只有本地模式才有"本机数据"可清
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '当前不是本地模式' }
      }

      // 破坏性动作：必须验证身份。**Hello 不可用时不再放行**，改要账户密码 ——
      // 放行等于零验证，而这一步不可逆（见 confirmSensitiveAction 的说明）。
      // 密码只在本次调用内存在：不写日志、不落盘、不进返回值。
      const auth = await confirmSensitiveAction({
        message: '确认清空 Chiron 的全部本机数据',
        password: payload && typeof payload.password === 'string' ? payload.password : '',
      })
      if (!auth.ok) {
        // 需要密码时把 reason 原样带回，界面据此显示密码输入框。
        // 验证基础设施不可用时附上数据目录：这是绕开验证的**唯一诚实出路** ——
        // 用户本来就能在资源管理器里删掉它，应用内假装"验证失败就放行"没有
        // 任何安全收益，只会让界面对安全状态撒谎。
        const dataDir = currentMode === 'local'
          ? path.join(app.getPath('userData'), 'local')
          : ''
        return { ok: false, reason: auth.reason, message: auth.message, dataDir }
      }

      try {
        const result = await wipeLocalData({
          electron: { app, session },
          stopBackend: async () => {
            if (currentMode === 'local') await stopLocalBackend()
          },
          tokenStore: { clearToken },
          log: logMain,
        })
        // 数据已删：重启到干净状态。重启失败不算清空失败 —— 数据已经没了，
        // 用户手动重开即可，这时报"清空失败"反而是误导。
        const relaunched = relaunchAfterWipe({ app }, logMain)
        return {
          ok: true,
          relaunched,
          cleaned: result.cleaned,
          warnings: result.warnings,
        }
      } catch (err) {
        logMain('error', `wipe local data failed: ${err?.message || err}`)
        return { ok: false, reason: 'wipe-failed', message: err?.message || String(err) }
      }
    })

    // ── 本地文档选择（契约 §2 的 `pickDocument`）──
    //
    // 只回 `{ path, name }`，**不读内容**：文档正文属于用户数据，读取与抽取由本地链路
    // 按需处理，主进程不在这里把它带进内存。用户取消返回 `null`（不是错误）。
    //
    // 对话框归属发起请求的窗口：`BrowserWindow.fromWebContents(event.sender)` 而不是
    // 模块级的 `mainWindow` —— 设置页开在独立窗口时，模态父窗口必须是它自己。
    // 不加 `filters`：本地抽取接受任意文件，限死扩展名只会让用户选不到自己的文档。
    ipcMain.handle('desktop:pick-document', async event => {
      assertTrustedSender(event)
      const owner = BrowserWindow.fromWebContents(event.sender)
      const options = { title: '选择文档', properties: ['openFile'] }
      const result = owner
        ? await dialog.showOpenDialog(owner, options)
        : await dialog.showOpenDialog(options)
      return shared.pickDocumentResult(result)
    })

    // ── 本地目录选择（项目根目录）──
    //
    // 与 `pick-document` 同一套约定：只回 `{ path, name }`，取消返回 `null`，
    // 不在这里做路径合法性判断 —— 那是后端 `validateRootPath` 的职责
    //（绝对路径 / 存在 / 是目录 / 非系统目录）。主进程多做一遍只会让两处判据漂移。
    //
    // `createDirectory` 允许用户在选择对话框里直接新建文件夹：让用户被迫先到资源管理器
    // 建目录再回来选，是没必要的往返。
    ipcMain.handle('desktop:pick-directory', async event => {
      assertTrustedSender(event)
      const owner = BrowserWindow.fromWebContents(event.sender)
      const options = {
        title: '选择项目文件夹',
        properties: ['openDirectory', 'createDirectory'],
      }
      const result = owner
        ? await dialog.showOpenDialog(owner, options)
        : await dialog.showOpenDialog(options)
      return shared.pickDirectoryResult(result)
    })

    // ── 本地模型配置（provider / 端点 / 模型名 / key）──
    //
    // 三个动作都不抛异常给渲染进程：IPC 抛错会被 Electron 包成
    // "Error invoking remote method '...': Error: ..." 的一大串，界面只能整段回显。
    // 统一返回 { ok, message } —— message 是给人看的一句话（含原因），界面直接显示。
    //
    // 明文 apiKey 只在这一层与 secrets.cjs 之间流动：读回的配置里只有 hasKey 布尔，
    // 保存时也不回显、不写日志（契约 §8：不要把用户 provider key 写入日志/明文）。
    const MODEL_CONFIG_PROVIDERS = new Set(['ollama', 'openai-compatible'])

    function optionalSecrets() {
      const mod = loadOptionalModule('./secrets.cjs')
      if (!mod || typeof mod.readSecrets !== 'function' || typeof mod.writeSecrets !== 'function') {
        return null
      }
      return mod
    }

    /**
     * 合并单个 provider 条目：
     *   · baseUrl / model 显式给出才覆盖（允许清成空串 —— 用户主动恢复默认）；
     *   · apiKey 空白视为"保持不变"（界面上不回显 key，用户不重填就不该被清掉）；
     *   · clearApiKey === true 时删除已存的 key（明确的删密钥动作）。
     */
    function mergeProviderEntry(previous, patch) {
      const merged = { ...(previous && typeof previous === 'object' ? previous : {}) }
      for (const field of ['baseUrl', 'model']) {
        if (typeof patch[field] === 'string') merged[field] = patch[field].trim()
      }
      if (typeof patch.apiKey === 'string' && patch.apiKey.trim()) merged.apiKey = patch.apiKey.trim()
      if (patch.clearApiKey === true) delete merged.apiKey
      return merged
    }

    ipcMain.handle('desktop:get-model-config', async event => {
      assertTrustedSender(event)
      const mod = optionalSecrets()
      if (!mod || typeof mod.readPublicSecrets !== 'function') {
        return { ok: false, reason: 'secrets-unavailable', message: '当前版本不支持模型配置（secrets.cjs 未随包发布）' }
      }
      try {
        return { ok: true, config: await mod.readPublicSecrets() }
      } catch (err) {
        return { ok: false, reason: 'read-failed', message: err?.message || String(err) }
      }
    })

    ipcMain.handle('desktop:save-model-config', async (event, payload) => {
      assertTrustedSender(event)
      // H52 门禁：provider key 也是密钥，与 token 同一条门槛。
      if (!sensitiveStoreGate.isAllowed()) {
        const refusal = sensitiveStoreGate.refusal('provider key')
        logMain('error', `拒绝保存模型密钥：${refusal.message}`)
        return refusal
      }
      const mod = optionalSecrets()
      if (!mod) {
        return { ok: false, reason: 'secrets-unavailable', message: '当前版本不支持模型配置（secrets.cjs 未随包发布）' }
      }
      try {
        const incoming = payload && typeof payload === 'object' ? payload : {}
        const current = await mod.readSecrets()
        const next = {
          version: current && current.version ? current.version : undefined,
          active: current && typeof current.active === 'string' ? current.active : '',
          providers: { ...(current && current.providers ? current.providers : {}) },
        }
        if (typeof incoming.active === 'string') next.active = incoming.active.trim().toLowerCase()
        const patches = incoming.providers && typeof incoming.providers === 'object' ? incoming.providers : {}
        for (const [name, patch] of Object.entries(patches)) {
          if (!MODEL_CONFIG_PROVIDERS.has(name)) {
            return { ok: false, reason: 'unknown-provider', message: `未知的模型服务：${name}` }
          }
          next.providers[name] = mergeProviderEntry(next.providers[name], patch && typeof patch === 'object' ? patch : {})
        }
        const written = await mod.writeSecrets(next)
        if (!written) {
          // 最常见的原因：Linux 上没有可用的系统密钥环 / Windows DPAPI 被策略禁用
          return {
            ok: false,
            reason: 'write-failed',
            message: '无法写入密钥库：系统加密存储（safeStorage）不可用或写入失败，配置未保存',
          }
        }
        logMain('info', `model config saved (active: ${next.active || 'default'})`)
        const config = typeof mod.readPublicSecrets === 'function' ? await mod.readPublicSecrets() : null
        return { ok: true, config }
      } catch (err) {
        return { ok: false, reason: 'save-failed', message: err?.message || String(err) }
      }
    })

    /**
     * 重启本地后端（改完模型配置后让核心重新握手；不需要重启整个应用）。
     * 只允许本地模式调用 —— 云端模式下没有本地后端，静默成功会让用户以为生效了。
     *
     * ⚠ **网关端口会变**：`startLocalBackend` 每次都用 `pickFreePort()` 挑新端口，
     * 而 preload 的 `apiUrl` 是**建窗时**通过 `additionalArguments` 固定注入的。
     * 只重启进程、不重建窗口的后果是：渲染进程继续打那个已经不存在的端口，
     * 每个请求都失败 —— 用户看到的正是「开关保存了但什么都没生效」（甚至更糟：
     * 整个界面失灵，只有重启应用才能恢复）。
     *
     * 所以这里在**返回值送出之后**重建窗口。顺序不能颠倒：重建会销毁渲染进程，
     * 提前重建会让这次 IPC 的 promise 永远不 resolve，界面停在"正在重启…"。
     */
    ipcMain.handle('desktop:restart-local-backend', async event => {
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '当前不是本地模式，没有可重启的本地后端' }
      }
      try {
        await stopLocalBackend()
        // stopLocalBackend 里有"只停一次"的标志位，重启要把它复位，否则下次退出不会停
        localBackendStopped = false
        // 走带进度窗的那一条：引擎依赖是"用到才装"的，从主界面重启后端时
        // 完全可能撞上从没装过的引擎环境，不弹窗就是静默假死几分钟。
        localBackend = await startLocalBackendWithProgress()
        recordLocalStart(localBackend)
        const nextBaseUrl = localBackend.ok ? String(localBackend.baseUrl || '') : ''
        // 端口没变（比如接管了同一套栈）就不必重建：重建会打断用户正在做的事。
        const needsRebuild = Boolean(nextBaseUrl) && nextBaseUrl !== currentApiUrl
        if (needsRebuild) {
          logMain('info', `本地后端端口已变（${currentApiUrl || '(空)'} → ${nextBaseUrl}），重建窗口以换掉注入的 API 地址`)
          // 让本次 IPC 先把结果送回渲染进程，再动窗口。
          setImmediate(() => {
            try {
              relaunchIntoApp()
            } catch (err) {
              logMain('warn', `重建窗口失败：${err && err.message ? err.message : err}`)
            }
          })
        }
        return {
          ok: Boolean(localBackend.ok),
          reason: localBackend.reason,
          message: localBackend.message,
          baseUrl: nextBaseUrl,
          // 界面据此决定"要不要提示用户稍候" —— 重建窗口时页面会被重新加载
          reloading: needsRebuild,
        }
      } catch (err) {
        return { ok: false, reason: 'restart-failed', message: err?.message || String(err) }
      }
    })

    /**
     * 重启**单个**子组件（健康面板的「重启」按钮）。
     *
     * 与 `desktop:restart-local-backend` 的区别：那个是整栈重启，网关会挑新端口、
     * 必须重建窗口；这里的 `restartProcess` 用**原端口**重建，`apiUrl` 不变，
     * 所以**不**重建窗口 —— 用户不该因为重启了引擎就丢掉正在编辑的草稿。
     *
     * 只接受白名单内的组件名：渲染进程能触发的动作必须在这里收敛，
     * 否则等于把一个"能起停任意子进程"的开关交给页面。
     *
     * 接管来的栈（`state.attached`）没有 `restartCtx`，`restartProcess` 会回
     * `no-context` —— 如实透传：那些进程不归本实例所有，重启会打断别人。
     */
    ipcMain.handle('desktop:restart-component', async (event, payload) => {
      assertTrustedSender(event)
      if (currentMode !== 'local') {
        return { ok: false, reason: 'not-local', message: '当前不是本地模式，没有本地组件可重启' }
      }
      const name = String((payload && payload.name) || '')
      const ALLOWED = new Set(['engine', 'gateway', 'knowledge'])
      if (!ALLOWED.has(name)) {
        return { ok: false, reason: 'unknown-component', message: `不支持重启的组件：${name || '(空)'}` }
      }
      const stack = loadOptionalModule('./local-stack.cjs')
      if (!stack || typeof stack.restartProcess !== 'function') {
        return { ok: false, reason: 'unsupported', message: '当前外壳版本不支持单组件重启' }
      }
      try {
        const result = await stack.restartProcess(name)
        const ok = Boolean(result && result.ok)
        logMain(ok ? 'info' : 'warn', `重启组件 ${name}：${ok ? '成功' : (result && result.reason) || '失败'}`)
        return {
          ok,
          reason: (result && result.reason) || '',
          message: (result && result.message) || '',
        }
      } catch (err) {
        return { ok: false, reason: 'restart-failed', message: err?.message || String(err) }
      }
    })

    /**
     * 用系统默认程序打开一个本地路径，或在文件管理器里定位它。
     *
     * H49：判定不在这个 handler 里写死，而是交给 `open-path-guard.cjs`，因为
     * "该不该开"有三层判据，全塞进 handler 会变成一堆 assert：
     *
     *   1. canonical（realpath）之后的路径必须落在**用户批准的项目根**内；
     *      不在就先弹主进程自己的原生对话框问一次用户 —— 渲染层无权自助批准；
     *   2. 默认只做安全动作：`reveal`（定位不执行）与白名单文档类型；
     *   3. 可执行类型（exe/bat/cmd/ps1/js/lnk/…）与未知类型必须再经一次
     *      **独立的勾选式确认**才放行；UNC / 网络路径直接拒绝。
     *
     * 以前这里只查"绝对路径 + 存在"，而工作台的文件列表来自后端 API ——
     * 服务端投毒一条 `report.pdf.exe` 就能让用户"点开文件"时运行任意程序。
     *
     * 回结构化结果而不是抛错：调用方要能区分"文件没了""根没授权""类型要确认"。
     */
    ipcMain.handle('desktop:open-path', async (event, payload) => {
      assertTrustedSender(event)
      const target = payload && typeof payload === 'object' ? String(payload.path || '') : ''
      const reveal = Boolean(payload && payload.reveal)
      const declaredRoot = payload && typeof payload === 'object' ? String(payload.root || '') : ''
      if (!projectRoots) return { ok: false, reason: 'not-ready', message: '应用尚未就绪' }
      const verdict = await openPathGuard.authorizeOpenPath({
        target,
        reveal,
        root: declaredRoot,
        roots: projectRoots.list(),
        platform: process.platform,
        confirmRoot: async ({ root }) => confirmProjectRootApproval(root, target),
        confirmExecutable: async info => confirmExecutableOpen(info),
      })
      if (!verdict.ok) {
        if (verdict.reason !== 'missing' && verdict.reason !== 'empty-path') {
          logMain('warn', `打开路径被拒（${verdict.reason}）：${verdict.path || target}`)
        }
        return {
          ok: false,
          reason: verdict.reason || 'blocked',
          message: verdict.message || '打开失败',
          kind: verdict.kind,
        }
      }
      if (verdict.action === 'reveal') {
        shell.showItemInFolder(verdict.path)
        return { ok: true, action: 'reveal' }
      }
      // openPath 用空串表示成功，非空串是系统给出的错误描述
      const failure = await shell.openPath(verdict.path)
      if (failure) return { ok: false, reason: 'open-failed', message: failure }
      return { ok: true, action: 'open' }
    })

    // 项目根授权：只由主进程的原生对话框产生，渲染层拿到的是只读名单。
    ipcMain.handle('desktop:project-roots', event => {
      assertTrustedSender(event)
      return { roots: projectRoots ? projectRoots.list() : [] }
    })
    ipcMain.handle('desktop:grant-project-root', async (event, candidate) => {
      assertTrustedSender(event)
      if (!projectRoots) return { ok: false, reason: 'not-ready' }
      const value = String(candidate || '').trim()
      const screened = screenRootCandidate(value)
      if (!screened.ok) return { ok: false, reason: screened.reason, message: screened.message }
      const approved = await confirmProjectRootApproval(screened.root, screened.root)
      if (!approved) return { ok: false, reason: 'root-not-approved', message: '用户未批准该项目根' }
      try {
        const root = projectRoots.grant(screened.root)
        return { ok: true, root }
      } catch (err) {
        return { ok: false, reason: err?.reason || 'grant-failed', message: err?.message || String(err) }
      }
    })
    ipcMain.handle('desktop:revoke-project-root', (event, root) => {
      assertTrustedSender(event)
      if (!projectRoots) return { ok: false, reason: 'not-ready' }
      const removed = projectRoots.revoke(String(root || ''))
      logMain('info', `撤销项目根授权：${removed ? '已移除' : '未命中'}`)
      return { ok: removed, roots: projectRoots.list() }
    })

    // 版本与在线升级（手动清单方案，见 UPDATE_MANIFEST_URL 上方说明）。
    ipcMain.handle('desktop:get-app-info', event => {
      assertTrustedSender(event)
      return {
        version: app.getVersion(),
        electron: process.versions.electron,
        chrome: process.versions.chrome,
        packaged: app.isPackaged,
      }
    })
    ipcMain.handle('desktop:check-update', async event => {
      assertTrustedSender(event)
      return checkAppUpdate()
    })
    ipcMain.handle('desktop:install-update', async event => {
      assertTrustedSender(event)
      return startUpdateInstall()
    })
    ipcMain.handle('desktop:update-status', async event => {
      assertTrustedSender(event)
      await loadUpdateJob()
      return updateJobSnapshot()
    })
      ipcMain.handle('desktop:relaunch-app', async event => {
          assertTrustedSender(event)
          // applied 状态（本地文件已与目标版本一致）需要整体重启进程才会加载新文件。
          // 先回包，再延迟触发重启，避免 invoke 的响应还没发出去进程就退了。
          setTimeout(() => {
              app.relaunch()
              app.exit(0)
          }, 100)
          return {ok: true}
      })

    // 设备文件桥：只在 cloud 模式启动（local 模式本机即执行端，不需要隧道）。
      // readToken 是 token-store.readToken(expectedOrigin)：device-fs.cjs 连接时会把
      // 当前 API 地址作为期望 origin 传入，否则 H79 校验返回空 token、桥一直 not signed in。
    //
    // H46：桥不再"服务端说哪个 root 就是哪个"。注入的是主进程持有的**用户批准名单**，
    // 未授权 root 在 op 执行前就会被拒；`requestRootApproval` 让用户在原生的
    // 目录授权对话框里当场批准（一次），拒绝则永久拒到用户主动批准为止。
    // 票据换取走 HTTP（Authorization 头），WS 只带一次性 ticket —— 见 device-fs.cjs。
    if (!deviceBridge) {
      deviceBridge = createDeviceFSBridge({
        app,
        readToken,
        log: logMain,
          resourcesDir: appResourcesDir(),
        isRootGranted: candidate => (projectRoots ? projectRoots.covers(candidate) : false),
        requestRootApproval: async info => {
          const screened = screenRootCandidate(info.root)
          if (!screened.ok) {
            logMain('warn', `设备桥请求的根不可授权（${screened.reason}）`)
            return false
          }
          const approved = await confirmProjectRootApproval(screened.root, info.path || screened.root)
          if (!approved) return false
          try {
            projectRoots.grant(screened.root)
            return true
          } catch (err) {
            logMain('warn', `设备桥根授权写入失败：${err?.message || err}`)
            return false
          }
        },
      })
    }
    if (!mountDeps) {
      mountDeps = createMountDeps({ app, net, shell, log: logMain })
    }
    createWindow()
    // 主窗口已建出来，启动流程到此结束。此后 window-all-closed 才代表"用户真的关了窗口"；
    // 之前没有窗口只是启动期的正常中间态（见 window-all-closed 里的说明）。
    startupComplete = true

    // macOS：点 Dock 图标且没有窗口时重开
    app.on('activate', () => {
      if (BrowserWindow.getAllWindows().length === 0) createWindow()
    })
  })

  // macOS 习惯：关掉窗口不退出应用
  app.on('window-all-closed', () => {
    if (
      !shouldQuitOnAllWindowsClosed({
        platform: process.platform,
        startupComplete,
        holdingWindows,
      })
    ) {
      // 不能静默：真·退出和"被启动流程误伤"在日志里必须能区分开
      logMain(
        'info',
        `window-all-closed ignored (startupComplete=${startupComplete}, holdingWindows=${holdingWindows})`,
      )
      return
    }
    app.quit()
  })

  // 退出前停掉本地后端：否则 embedded-postgres / 推理代理会留成孤儿进程。
  // 停的过程是异步的，所以先 preventDefault，停完再真的 quit。
  // "只停一次"的标记由 stopLocalBackend 自己维护：它一进门就清空 localBackend 的归属，
  // 这里若再置一次，等于在壳里留第二个状态真值来源。
  app.on('before-quit', event => {
    // 全局快捷键必须在进程退出前注销；否则热重载/重启后组合键会显示被占用。
    globalShortcut.unregisterAll()
    // 真正的退出从这里开始（托盘菜单、系统关机、菜单栏退出都会走到）。
    // 必须先立标志：紧接着派发的 close 若还看到 isQuitting=false，
    // 就会把它当成"用户关窗"拦下来 —— 系统关机也会被卡住。
    isQuitting = true
      closeSplashWindow()
    deviceBridge?.stop()
    // Windows 上不销毁托盘图标会在通知区留下一个点不动的幽灵图标，
    // 直到用户把鼠标划过去才消失。这里先摘掉，再走后面的停后端流程。
    if (tray) {
      tray.destroy()
      tray = null
    }
    if (currentMode !== 'local' || localBackendStopped || !localBackend.ok) return
    event.preventDefault()
    void stopLocalBackend().finally(() => app.quit())
  })
}

/**
 * 仅供诊断脚本 / 单测引用注入前缀，避免第二处再抄一遍字面量。
 * `electron .` 加载主进程入口时不看这个导出，写在这里无副作用。
 */
module.exports = { DEVICE_TOKEN_ARG_PREFIX }
