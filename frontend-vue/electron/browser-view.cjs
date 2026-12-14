'use strict'
/**
 * 内嵌浏览器的**视图宿主**：把 agent 操作的页面变成用户眼前的一块钱。
 *
 * ## 为什么是 WebContentsView
 *
 * 原来的浏览器工具是引擎侧 Playwright 起一个 headless Chromium。它能干活，但用户
 * 只看到一张工具卡片：agent 点了什么、页面现在长什么样，全靠最后那张截图猜。
 *
 * 这里换掉的是**承载方式**，不是工具契约：页面由 Electron 主进程亲自渲染，引擎侧
 * Playwright 通过 CDP 连上来操作它。工具名、参数、返回结构一个都不变（见
 * `python-engine/app/tools/browser.py`），所以隔离策略、审计、既有测试全部继续有效。
 *
 * ## 为什么这个文件里有"纯函数"和"宿主"两段
 *
 * `main.cjs` 一 require 就起 Electron，任何 require 了 electron 的模块都进不了单测。
 * 而"CSS px 怎么换算成 DIP"、"哪些 URL 能导航"这类判据一旦算错，表现出来是视图
 * 错位或页面跳出到 file://，都是很难在真机上复现的。所以把它们提成不依赖 electron
 * 的纯函数，由 `__tests__/browser-view.test.cjs` 钉住；宿主部分只在运行时调用。
 *
 * ## 已知代价：原生视图进不了 DOM
 *
 * `WebContentsView` 是原生层，不在渲染进程的 DOM 树里。所以 Vue 那边只能放一个
 * **占位 div**，把它的 `getBoundingClientRect()` 报上来，由这里 `setBounds`。窗口
 * 缩放、面板折叠、页面滚动都必须重报 —— 漏一次就是视图错位。这也是为什么 P0 的
 * 探针先验证链路、再动界面：错位类问题只能靠真机看。
 */

/** 与 CDP 连接共用的分区名。隔离语义对齐引擎侧 `credential=isolated`。 */
const BROWSER_PARTITION = 'persist:chiron-browser'

/** 视图默认底色。白底而不是透明：页面加载前的透明块会露出下层界面，像穿帮。 */
const VIEW_BACKGROUND = '#ffffff'

/**
 * 允许导航到的协议。
 *
 * 只放行 http/https —— 与引擎侧 `_validate_url` 保持同一口径。这里的拦截是**第二道**：
 * 引擎那层已经被工具参数校验挡住了，但页面自己也会导航（点链接、JS 跳转、
 * meta refresh），那些不经过工具调用，只能在这里拦。
 *
 * 拦掉 file: 的理由不是"怕读文件"（那有 fs_guard），而是**视图跑在应用进程里**：
 * 一个 file:// 页面能引用本地资源、能读它所在目录下的相对文件，等于把应用的
 * 文件边界从 agent 工具挪到了网页。
 */
const ALLOWED_PROTOCOLS = new Set(['http:', 'https:'])

/**
 * 判断一个 URL 是否允许在视图里导航。
 *
 * `about:blank` 单独放行：新建视图和 `window.open` 的初始态都是它，拦掉的话
 * 首次 attach 就会失败。它是空白页，没有资源边界问题。
 */
function isAllowedNavigationUrl(rawUrl) {
  const url = String(rawUrl ?? '').trim()
  if (!url) return false
  if (url === 'about:blank') return true
  try {
    return ALLOWED_PROTOCOLS.has(new URL(url).protocol)
  } catch {
    // 相对 URL / 畸形串：`new URL` 抛错说明它自己都不成立，不能放行。
    return false
  }
}

/**
 * CSS px 矩形 → Electron `setBounds` 需要的 DIP 矩形。
 *
 * 两个换算都要做，少一个都会错位：
 *   - `zoomFactor`：页面缩放后，渲染进程报的 CSS px 与实际渲染尺寸不同；
 *   - `scaleFactor`：Windows 上 125%/150% 缩放，CSS px 与 DIP 不是 1:1。
 *
 * 结果取整并按最小尺寸兜底：宽或高为 0 时 Electron 会直接隐藏视图，而面板折叠的
 * 中间态很容易算出 0，那样会闪一下白块。
 */
function toViewBounds(cssRect, options = {}) {
  const zoomFactor = Number(options.zoomFactor) > 0 ? Number(options.zoomFactor) : 1
  const scaleFactor = Number(options.scaleFactor) > 0 ? Number(options.scaleFactor) : 1
  const rect = cssRect && typeof cssRect === 'object' ? cssRect : {}

  const num = (value) => {
    const n = Number(value)
    return Number.isFinite(n) ? n : 0
  }

  // CSS px * zoomFactor = 该页面的逻辑像素；再 * scaleFactor = 设备无关像素。
  // 两个乘数都是 1 时结果就是原值，所以普通 1080p / 100% 缩放下行为不变。
  const factor = zoomFactor * scaleFactor
  const round = (value) => Math.round(value)

  return {
    x: round(num(rect.x) * factor),
    y: round(num(rect.y) * factor),
    width: Math.max(1, round(num(rect.width) * factor)),
    height: Math.max(1, round(num(rect.height) * factor)),
  }
}

/**
 * 视图是否该显示。
 *
 * 三个条件缺一不可：面板展开、有正的可见面积、窗口没最小化。少判一个的后果都是
 * 实打实的：窗口最小化时原生视图不会跟着收进任务栏，会浮在桌面上（Electron 已知
 * 行为），用户会以为程序关不掉。
 */
function shouldShowView(state = {}) {
  const { visible, bounds, minimized } = state
  if (!visible || minimized) return false
  if (!bounds || typeof bounds !== 'object') return false
  return Number(bounds.width) > 0 && Number(bounds.height) > 0
}

/** CDP 端点：只绑回环。CDP 等于页面控制权，对外暴露就是把这个视图交出去。 */
function cdpEndpoint(port) {
  const n = Number(port)
  if (!Number.isInteger(n) || n <= 0 || n > 65535) return null
  return `http://127.0.0.1:${n}`
}

/**
 * 在 CDP 连上来的页面列表里挑出**属于视图的那个**。
 *
 * P0 探针实测：主界面和视图共享同一个 CDP context，`contexts[0].pages` 里两个都在
 * （本次是 2 个）。所以绝不能取 `pages[0]` —— 那样可能把 agent 的导航打到主界面
 * 自己身上，用户会看到整个聊天界面跳走。
 *
 * 判定顺序：优先用调用方给的匹配函数（按 webContents 身份），其次比 URL，
 * 最后只有在"列表里就一个页面"时才敢认定。
 */
function pickViewPage(pages, options = {}) {
  const list = Array.isArray(pages) ? pages.filter(Boolean) : []
  if (!list.length) return null

  if (typeof options.matches === 'function') {
    const hit = list.find((page) => options.matches(page))
    if (hit) return hit
  }

  const wantedUrl = String(options.url ?? '').trim()
  if (wantedUrl) {
    const urlOf = (page) =>
      String(typeof page.url === 'function' ? page.url() : (page.url ?? ''))
    const byUrl = list.find((page) => urlOf(page) === wantedUrl)
    if (byUrl) return byUrl
  }

  // 多页面且无法区分时宁可不选：选错等于把 agent 的下一步打到主界面上。
  return list.length === 1 ? list[0] : null
}

/**
 * 离线策略下是否放行一个网络请求。
 *
 * 引擎侧已经在工具层拒绝了 `browser_navigate` 等调用，但那只挡住"agent 主动要求
 * 导航"。页面自己的行为管不到：站内脚本 fetch、`<img>`、字体、埋点、重定向 —— 一个
 * 已经加载的页面照样能把数据发出去。所以视图层必须有第二道闸。
 *
 * 放行的只有"不给外网"的那几类：本地回环与内网地址。它们不出本机，与
 * `network=offline` 的意图（不把数据送出去）不冲突，且放行它们才能让本地文档站、
 * localhost 开发服务器继续可用。
 */
function shouldAllowNetworkRequest(rawUrl, policy) {
  // 只有明确的 offline 才拦：'inherit' / 'online' 都按正常处理。
  if (policy !== 'offline') return true
  const url = String(rawUrl ?? '').trim()
  if (!url) return false
  let parsed
  try {
    parsed = new URL(url)
  } catch {
    // 畸形串：离线时一律不放行。
    return false
  }
  const protocol = parsed.protocol.toLowerCase()
  // 非网络协议（data:/blob:/about:）不产生外呼，放行。
  if (protocol === 'data:' || protocol === 'blob:' || protocol === 'about:') return true
  if (protocol !== 'http:' && protocol !== 'https:') return false

  const host = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, '')
  if (host === 'localhost' || host === '::1' || host === '0.0.0.0') return true
  // 127.0.0.0/8
  if (/^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host)) return true
  // 私有网段：10/8、172.16/12、192.168/16、169.254/16（链路本地）
  if (/^10\./.test(host)) return true
  if (/^192\.168\./.test(host)) return true
  if (/^169\.254\./.test(host)) return true
  const m = /^172\.(\d{1,3})\./.exec(host)
  if (m) {
    const second = Number(m[1])
    if (second >= 16 && second <= 31) return true
  }
  return false
}

/**
 * 创建视图宿主。
 *
 * `electron` 从参数传入而不是 require：单测 require 这个文件时不该把 Electron
 * 一起拉起来。宿主方法全部返回可断言的结果，不静默吞掉失败。
 */
function createBrowserViewHost(electron, options = {}) {
  const { WebContentsView } = electron || {}
  if (typeof WebContentsView !== 'function') {
    throw new Error('createBrowserViewHost 需要 electron.WebContentsView')
  }

  const partition = String(options.partition || BROWSER_PARTITION)
  const hosts = new Map()

  function ensureHost(hostId) {
    const key = String(hostId || 'default')
    const existing = hosts.get(key)
    if (existing) return existing

    const window = options.getWindow ? options.getWindow(key) : null
    const destroyed = window && typeof window.isDestroyed === 'function' && window.isDestroyed()
    if (!window || destroyed) {
      throw new Error(`找不到可用于承载浏览器的窗口：${key}`)
    }

    const view = new WebContentsView({
      webPreferences: {
        // 独立分区：视图里的 cookie / localStorage 与主界面互不可见，对齐
        // credential=isolated —— agent 浏览过的站点不该污染用户的登录态。
        partition,
        contextIsolation: true,
        nodeIntegration: false,
        // 视图加载的是任意站点，绝不给 preload：它不需要任何应用能力。
        sandbox: true,
      },
    })
    if (typeof view.setBackgroundColor === 'function') {
      view.setBackgroundColor(VIEW_BACKGROUND)
    }

    const wc = view.webContents
    // 离线策略：挂在这个视图自己的 session 上（独立 partition，不影响主界面）。
    // 幂等：同一 partition 只有一个 session，重复设置会覆盖同一份过滤器。
    if (wc.session && typeof wc.session.webRequest.onBeforeRequest === 'function') {
      wc.session.webRequest.onBeforeRequest((details, callback) => {
        const policy = entry.networkPolicy
        if (shouldAllowNetworkRequest(details.url, policy)) {
          callback({})
          return
        }
        // 不静默放行，也不弹窗打断：直接取消。被取消的请求在页面里表现为网络错误，
        // 这正是"离线"应有的样子；日志留一条便于排查"为什么这张图不显示"。
        console.warn('[browser-view] 离线策略拦截:', String(details.url).slice(0, 200))
        callback({ cancel: true })
      })
    }

    // 页面自己发起的导航也要过协议检查（工具参数校验管不到这里）。
    wc.on('will-navigate', (event, url) => {
      if (!isAllowedNavigationUrl(url)) {
        event.preventDefault()
        // 不静默：被拦下的地址要能出现在日志里，否则排查时只能看到"点了没反应"。
        console.warn('[browser-view] 拒绝导航（非 http/https）:', String(url).slice(0, 200))
      }
    })
    // `window.open` / target=_blank 走新窗口路径，同样拦。
    // 一律 deny：agent 的 tab 语义由工具层 tab_* 管，弹窗会让视图失去控制。
    wc.setWindowOpenHandler(() => ({ action: 'deny' }))

    // networkPolicy 由 setNetworkPolicy 更新；拦截器读的是这个活引用，
    // 所以策略变了不需要重装监听。
    const entry = { view, window, visible: false, attached: false, partition, networkPolicy: 'inherit' }
    hosts.set(key, entry)
    return entry
  }

  async function attach(hostId, bounds) {
    const entry = ensureHost(hostId)
    if (!entry.attached) {
      entry.window.contentView.addChildView(entry.view)
      entry.attached = true
    }
    entry.view.setBounds(toViewBounds(bounds))
    entry.visible = true
    return { attached: true, webContentsId: entry.view.webContents.id }
  }

  function setBounds(hostId, bounds) {
    const entry = hosts.get(String(hostId || 'default'))
    if (!entry) return false
    entry.view.setBounds(toViewBounds(bounds))
    return true
  }

  function setVisible(hostId, visible) {
    const entry = hosts.get(String(hostId || 'default'))
    if (!entry) return false
    entry.visible = Boolean(visible)
    if (entry.attached && typeof entry.view.setVisible === 'function') {
      entry.view.setVisible(Boolean(visible))
    }
    return true
  }

  function detach(hostId) {
    const entry = hosts.get(String(hostId || 'default'))
    if (!entry || !entry.attached) return false
    try {
      entry.window.contentView.removeChildView(entry.view)
    } catch {
      // 窗口已销毁时 removeChildView 会抛，这里没有"恢复"可做，忽略即可。
    }
    entry.attached = false
    return true
  }

  function destroy(hostId) {
    const key = String(hostId || 'default')
    const entry = hosts.get(key)
    if (!entry) return false
    detach(key)
    try {
      entry.view.webContents.close()
    } catch {
      // 已关闭
    }
    hosts.delete(key)
    return true
  }

  async function navigate(hostId, url) {
    if (!isAllowedNavigationUrl(url)) {
      throw new Error(`不允许导航到该地址：${String(url).slice(0, 120)}`)
    }
    const entry = ensureHost(hostId)
    await entry.view.webContents.loadURL(url)
    return { url: entry.view.webContents.getURL() }
  }

  /** 注入脚本执行。P4 的每步高亮走这里：主进程自己注入，生命周期不受引擎连接影响。 */
  async function executeJavaScript(hostId, script) {
    const entry = hosts.get(String(hostId || 'default'))
    if (!entry) throw new Error(`视图不存在：${hostId}`)
    return entry.view.webContents.executeJavaScript(String(script), true)
  }

  /** 设定离线策略。'offline' 时视图层的请求拦截立即生效，不需要重建视图。 */
  function setNetworkPolicy(hostId, policy) {
    const entry = hosts.get(String(hostId || 'default'))
    if (!entry) return false
    entry.networkPolicy = String(policy || 'inherit')
    return true
  }

  /** 取原生视图（设备通道执行 browser_* 时需要它）。 */
  function getView(hostId) {
    const entry = hosts.get(String(hostId || 'default'))
    return entry ? entry.view : null
  }

  function webContentsId(hostId) {
    const entry = hosts.get(String(hostId || 'default'))
    return entry ? entry.view.webContents.id : null
  }

  function currentUrl(hostId) {
    const entry = hosts.get(String(hostId || 'default'))
    return entry ? entry.view.webContents.getURL() : ''
  }

  /** 全部销毁：窗口关闭 / 引擎退出时调用，避免原生视图变成僵尸子窗口。 */
  function destroyAll() {
    for (const key of [...hosts.keys()]) destroy(key)
  }

  return {
    attach,
    setBounds,
    setVisible,
    detach,
    destroy,
    destroyAll,
    navigate,
    executeJavaScript,
    webContentsId,
    getView,
    currentUrl,
    setNetworkPolicy,
    partition,
  }
}

module.exports = {
  BROWSER_PARTITION,
  isAllowedNavigationUrl,
  toViewBounds,
  shouldShowView,
  cdpEndpoint,
  pickViewPage,
  shouldAllowNetworkRequest,
  createBrowserViewHost,
}
