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
 * 常驻视图的初始地址，同时也是引擎认领页面的标记。
 *
 * 为什么需要一个标记：CDP 连接后同一个 context 里既有主界面又有视图（见
 * `pickViewPage`）。引擎不能凭空知道哪个 page 属于视图 —— 只按"第一个页面"选，
 * 可能把导航打到聊天界面上。这里给视图一个唯一的初始 URL，引擎连接后按它认领，
 * 之后页面怎么导航都不影响已经认领的 tab。
 *
 * 用 fragment 而不是 query：fragment 不参与请求，也不会被站点看到。
 */
const VIEW_MARKER_URL = 'about:blank#chiron-browser-view'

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
    // `about:blank#fragment` 也是空白页：常驻视图用它做初始标记（VIEW_MARKER_URL）。
    if (url === 'about:blank' || url.startsWith('about:blank#')) return true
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
    const onOpenNewTab =
        typeof options.onOpenNewTab === 'function' ? options.onOpenNewTab : null
  const hosts = new Map()
    // Electron 的 webRequest.onBeforeRequest 每个 session 只有一个监听槽，重复安装会
    // 直接覆盖前一个。多标签共享同一 partition/session，所以拦截器只能装一次，在回调
    // 里按 webContents 找到所属标签读它的策略；找不到归属（如主 frame 外的请求）时
    // 只要有任一标签处于 offline 就拦截，保守优先。
    let webRequestGuardInstalled = false

    function resolveWindow(key) {
        const window = options.getWindow ? options.getWindow(key) : null
        if (!window) return null
        const destroyed = typeof window.isDestroyed === 'function' && window.isDestroyed()
        return destroyed ? null : window
    }

    /**
     * 条目是否仍然可用：原生视图和它的 webContents 都还活着。
     *
     * 页面自己调用 window.close()、渲染进程崩溃或 view 被外部销毁时，WebContents
     * 会变成 undefined / isDestroyed()。此前 hosts 只在自己调用 destroy() 时才删条目，
     * 于是残留的死条目被 ensureHost 原样返回，navigate 走到
     * `entry.view.webContents.loadURL` 时抛
     * `TypeError: Cannot read properties of undefined (reading 'loadURL')`（用户实测）。
     */
    function isEntryAlive(entry) {
        if (!entry || !entry.view) return false
        const wc = entry.view.webContents
        if (!wc) return false
        if (typeof wc.isDestroyed === 'function' && wc.isDestroyed()) return false
        const viewDestroyed =
            typeof entry.view.isDestroyed === 'function' && entry.view.isDestroyed()
        return !viewDestroyed
    }

    /** 取仍然活着的条目；死条目就地摘除，让调用方重建。 */
    function usableEntry(key) {
        const entry = hosts.get(key)
        if (!entry) return null
        if (!isEntryAlive(entry)) {
            hosts.delete(key)
            return null
        }
        return entry
    }

    /** 视图当前的可见状态。读取失败一律降级为 false，不把旁路信息变成异常。 */
    function readState(entry) {
        const wc = entry.view.webContents
        const invoke = (target, name) => {
            try {
                return typeof target?.[name] === 'function' ? Boolean(target[name]()) : false
            } catch {
                return false
            }
        }
        const history = wc?.navigationHistory
        const canGoBack = history ? invoke(history, 'canGoBack') : invoke(wc, 'canGoBack')
        const canGoForward = history ? invoke(history, 'canGoForward') : invoke(wc, 'canGoForward')
        return {
            hostId: entry.key,
            attached: Boolean(entry.attached),
            visible: Boolean(entry.visible),
            url: typeof wc?.getURL === 'function' ? String(wc.getURL() || '') : '',
            title: String(entry.title || ''),
            loading: Boolean(entry.loading),
            canGoBack,
            canGoForward,
        }
    }

    /** 把状态推给外面（主进程转成 IPC 事件）。回调是旁路，失败不能影响页面。 */
    function emitState(entry) {
        if (typeof options.onStateChange !== 'function') return
        try {
            options.onStateChange(readState(entry))
        } catch {
            // 状态推送失败不需要重试：下一次导航/加载事件还会再推一次。
        }
    }

    function ensureHost(hostId, ensureOptions = {}) {
    const key = String(hostId || 'default')
        // 不能用 hosts.get 直接返回：死条目会让后续 loadURL 落到 undefined 的 webContents 上。
        const existing = usableEntry(key)
    if (existing) return existing

        const window = resolveWindow(key)
        // 默认仍要求窗口：attach / navigate 是"用户眼前这一块"的操作，没有窗口就
        // 没有可以挂的地方。只有常驻视图（prepare / 设备通道）允许先建后挂 ——
        // 引擎启动时主窗口可能还没创建，但 CDP 必须先能看到这个页面。
        if (!window && ensureOptions.allowDetached !== true) {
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
        // 后台也要能跑：agent 完全可以在面板收起时导航；被节流后 load/截图会表现为
        // "工具成功了但页面没动"，而且用户打开面板前看不到任何征兆。
        if (wc && typeof wc.setBackgroundThrottling === 'function') {
            wc.setBackgroundThrottling(false)
        }
        // 离线策略：挂在共享 session 上（独立 partition，不影响主界面）。整个 host 只装
        // 一次拦截器，避免后建标签覆盖先建标签的监听器。
        if (!webRequestGuardInstalled && wc && wc.session && typeof wc.session.webRequest.onBeforeRequest === 'function') {
            webRequestGuardInstalled = true
      wc.session.webRequest.onBeforeRequest((details, callback) => {
          const entries = Array.from(hosts.values())
          const owner = entries.find(item => {
              const itemWc = item.view && item.view.webContents
              return itemWc && typeof itemWc.id === 'number' && itemWc.id === details.webContentsId
          })
          const policy = owner
              ? owner.networkPolicy
              : entries.some(item => item.networkPolicy === 'offline')
                  ? 'offline'
                  : 'inherit'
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
        if (wc && typeof wc.on === 'function') {
            wc.on('will-navigate', (event, url) => {
                if (!isAllowedNavigationUrl(url)) {
                    event.preventDefault()
                    // 不静默：被拦下的地址要能出现在日志里，否则排查时只能看到"点了没反应"。
                    console.warn('[browser-view] 拒绝导航（非 http/https）:', String(url).slice(0, 200))
                }
            })
            // `window.open` / target=_blank 走新窗口路径：不新建窗口（那会让视图
            // 失去控制、agent 也看不到新页面），但在**当前视图**里打开目标地址。
            // 直接 deny 会让常见的 target=_blank 链接点了完全没反应。
            if (typeof wc.setWindowOpenHandler === 'function') {
                wc.setWindowOpenHandler((details) => {
                    const target = String((details && details.url) || '').trim()
                    const isBlank = !target || /^about:blank/i.test(target)
                    const isHttpTarget = isAllowedNavigationUrl(target) && !isBlank
                    if (isHttpTarget || isBlank) {
                        let openedInNewTab = false
                        if (onOpenNewTab) {
                            try {
                                openedInNewTab = Boolean(onOpenNewTab(isHttpTarget ? target : ''))
                            } catch (err) {
                                console.warn(
                                    '[browser-view] 新建标签失败:',
                                    String((err && err.message) || err).slice(0, 200),
                                )
                            }
                        }
                        if (openedInNewTab) {
                            // 主进程已创建独立 WebContentsView 标签：当前视图保持不动。
                        } else if (isHttpTarget) {
                            // 没有标签管理器（旧/单测环境）：保持在当前视图打开，
                            // 避免 target=_blank 链接点了没反应。
                            Promise.resolve()
                                .then(() => wc.loadURL(target))
                                .catch((err) => {
                                    console.warn(
                                        '[browser-view] 新窗口链接在当前视图打开失败:',
                                        target.slice(0, 200),
                                        String((err && err.message) || err).slice(0, 200),
                                    )
                                })
                        } else {
                            console.warn('[browser-view] 拒绝新窗口（非 http/https）:', target.slice(0, 200))
                        }
                    } else {
                        console.warn('[browser-view] 拒绝新窗口（非 http/https）:', target.slice(0, 200))
                    }
                    return {action: 'deny'}
                })
            }

            // 状态回传：前端地址栏/按钮不能靠轮询，否则用户看到的 URL 永远慢一拍。
            wc.on('dom-ready', () => {
                // 跨导航的身份标记：引擎连上 CDP 后，context 里同时有主界面和视图。
                // 初始 URL 只能认出第一次加载；用户自己导航过之后，就只能靠页面里的
                // 标记认领，否则引擎会新建一个用户看不见的 tab（回到“AI 说点了但没反应”）。
                if (typeof wc.executeJavaScript !== 'function') return
                Promise.resolve(wc.executeJavaScript('window.__chironView = true', true)).catch(() => {
                })
            })
            wc.on('did-start-loading', () => {
                entry.loading = true
                emitState(entry)
            })
            wc.on('did-stop-loading', () => {
                entry.loading = false
                emitState(entry)
            })
            wc.on('did-navigate', () => {
                entry.title = ''
                emitState(entry)
            })
            wc.on('did-navigate-in-page', () => emitState(entry))
            wc.on('page-title-updated', (_event, title) => {
                entry.title = String(title || '')
                emitState(entry)
            })
        }

    // networkPolicy 由 setNetworkPolicy 更新；拦截器读的是这个活引用，
    // 所以策略变了不需要重装监听。
        const entry = {
            key,
            view,
            window,
            visible: false,
            attached: false,
            partition,
            networkPolicy: 'inherit',
            title: '',
            loading: false,
            prepared: false,
        }
    hosts.set(key, entry)
        // 视图被页面/崩溃销毁时立即摘掉条目 —— 不依赖调用方记得先 destroy()。
        // 只删仍然指向自己的条目：同 key 已经重建的新条目不能被迟到的事件误删。
        if (wc && typeof wc.on === 'function') {
            wc.on('destroyed', () => {
                if (hosts.get(key) === entry) {
                    hosts.delete(key)
                    console.warn('[browser-view] 视图 webContents 已销毁，已清理 host:', key)
                }
            })
        }
    return entry
  }

  async function attach(hostId, bounds) {
      const entry = ensureHost(hostId, {allowDetached: true})
      const windowAlive =
          entry.window &&
          !(typeof entry.window.isDestroyed === 'function' && entry.window.isDestroyed())
      if (!windowAlive) {
          const window = resolveWindow(entry.key)
          if (!window) {
              throw new Error(`找不到可用于承载浏览器的窗口：${entry.key}`)
          }
          entry.window = window
          // 换了新窗口：旧窗口上的挂载关系已随窗口销毁，需要重新 addChildView。
          entry.attached = false
      }
    if (!entry.attached) {
      entry.window.contentView.addChildView(entry.view)
      entry.attached = true
    }
    entry.view.setBounds(toViewBounds(bounds))
    entry.visible = true
      emitState(entry)
      const wc = entry.view.webContents
      return {attached: true, webContentsId: wc && typeof wc.id === 'number' ? wc.id : null}
  }

  function setBounds(hostId, bounds) {
      const entry = usableEntry(String(hostId || 'default'))
    if (!entry) return false
    entry.view.setBounds(toViewBounds(bounds))
    return true
  }

  function setVisible(hostId, visible) {
      const entry = usableEntry(String(hostId || 'default'))
    if (!entry) return false
    entry.visible = Boolean(visible)
    if (entry.attached && typeof entry.view.setVisible === 'function') {
      entry.view.setVisible(Boolean(visible))
    }
      emitState(entry)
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

    /**
     * 建好常驻视图并加载初始标记地址，但**不挂到窗口上**。
     *
     * 引擎启动时主窗口可能还没创建；CDP 必须先能看到这个页面，否则引擎会回落到
     * 自己 launch 的 headless Chromium —— 页面能操作，但用户在界面上什么都看不到。
     * 挂载仍然由 attach 完成，所以"默认关着面板"不会占用户的屏幕。
     */
    function prepare(hostId, url) {
        const entry = ensureHost(hostId, {allowDetached: true})
        if (!entry.prepared) {
            entry.prepared = true
            const target = String(url || VIEW_MARKER_URL)
            const wc = entry.view.webContents
            if (wc && typeof wc.loadURL === 'function') {
                try {
                    Promise.resolve(wc.loadURL(target)).catch((err) => {
                        console.warn(
                            '[browser-view] 常驻视图初始地址加载失败:',
                            target,
                            String((err && err.message) || err).slice(0, 200),
                        )
                    })
                } catch (err) {
                    console.warn('[browser-view] 常驻视图初始地址加载失败:', target, String(err).slice(0, 200))
                }
            }
        }
        return entry.view
    }

    /** 取视图；不存在就常驻建一个（设备通道在面板打开前也要能执行 browser_*）。 */
    function ensureView(hostId) {
        return ensureHost(hostId, {allowDetached: true}).view
    }

    function getState(hostId) {
        const key = String(hostId || 'default')
        const entry = usableEntry(key)
        if (!entry) {
            return {
                hostId: key,
                attached: false,
                visible: false,
                url: '',
                title: '',
                loading: false,
                canGoBack: false,
                canGoForward: false,
            }
        }
        return readState(entry)
    }

    function historyAction(hostId, direction) {
        const entry = usableEntry(String(hostId || 'default'))
        const wc = entry && entry.view.webContents
        if (!wc) return false
        const history = wc.navigationHistory
        const allowed = direction === 'back' ? 'canGoBack' : 'canGoForward'
        const action = direction === 'back' ? 'goBack' : 'goForward'
        try {
            if (history && typeof history[action] === 'function') {
                if (typeof history[allowed] === 'function' && !history[allowed]()) return false
                history[action]()
                return true
            }
            if (typeof wc[action] === 'function') {
                if (typeof wc[allowed] === 'function' && !wc[allowed]()) return false
                wc[action]()
                return true
            }
        } catch {
            return false
        }
        return false
    }

    function goBack(hostId) {
        return historyAction(hostId, 'back')
    }

    function goForward(hostId) {
        return historyAction(hostId, 'forward')
    }

    function reload(hostId) {
        const entry = usableEntry(String(hostId || 'default'))
        const wc = entry && entry.view.webContents
        if (!wc || typeof wc.reload !== 'function') return false
        try {
            wc.reload()
            return true
        } catch {
            return false
        }
    }

  async function navigate(hostId, url) {
    if (!isAllowedNavigationUrl(url)) {
      throw new Error(`不允许导航到该地址：${String(url).slice(0, 120)}`)
    }
      const key = String(hostId || 'default')
    const entry = ensureHost(hostId)
      const wc = entry.view && entry.view.webContents
      if (!wc || (typeof wc.isDestroyed === 'function' && wc.isDestroyed())) {
          // 极端竞态（ensureHost 刚建好就被销毁）下给出可诊断的错误，而不是 undefined.loadURL。
          throw new Error(`视图不可用（webContents 已销毁）：${key}，请重新打开浏览器面板`)
      }
      await wc.loadURL(url)
      return {url: wc.getURL()}
  }

  /** 注入脚本执行。P4 的每步高亮走这里：主进程自己注入，生命周期不受引擎连接影响。 */
  async function executeJavaScript(hostId, script) {
      const key = String(hostId || 'default')
      const entry = usableEntry(key)
    if (!entry) throw new Error(`视图不存在：${hostId}`)
    return entry.view.webContents.executeJavaScript(String(script), true)
  }

  /** 设定离线策略。'offline' 时视图层的请求拦截立即生效，不需要重建视图。 */
  function setNetworkPolicy(hostId, policy) {
      const entry = usableEntry(String(hostId || 'default'))
    if (!entry) return false
    entry.networkPolicy = String(policy || 'inherit')
    return true
  }

  /** 取原生视图（设备通道执行 browser_* 时需要它）。 */
  function getView(hostId) {
      const entry = usableEntry(String(hostId || 'default'))
    return entry ? entry.view : null
  }

  function webContentsId(hostId) {
      const entry = usableEntry(String(hostId || 'default'))
      const wc = entry && entry.view.webContents
      return wc && typeof wc.id === 'number' ? wc.id : null
  }

  function currentUrl(hostId) {
      const entry = usableEntry(String(hostId || 'default'))
      if (!entry) return ''
      const wc = entry.view && entry.view.webContents
      return wc && typeof wc.getURL === 'function' ? String(wc.getURL() || '') : ''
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
      prepare,
      ensureView,
      getState,
      goBack,
      goForward,
      reload,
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
    VIEW_MARKER_URL,
  isAllowedNavigationUrl,
  toViewBounds,
  shouldShowView,
  cdpEndpoint,
  pickViewPage,
  shouldAllowNetworkRequest,
  createBrowserViewHost,
}
