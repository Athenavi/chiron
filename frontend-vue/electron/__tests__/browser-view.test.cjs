'use strict'
/**
 * 内嵌浏览器的视图宿主：纯判据 + 宿主接线。
 *
 * 钉住三件"错了很难在真机上发现"的事：
 *   1. CSS px → DIP 的换算（125%/150% 缩放下错位是视觉问题，不是报错）；
 *   2. 导航协议白名单（漏拦 file: 等于把应用的文件边界交给网页）；
 *   3. CDP 页面路由（主界面与视图共享 context，选错会操作到界面本身）。
 */
const test = require('node:test')
const assert = require('node:assert')
const fs = require('node:fs')
const path = require('node:path')

const bv = require('../browser-view.cjs')

test('toViewBounds：1:1 时原值返回，取整避免亚像素抖动', () => {
  const b = bv.toViewBounds({ x: 10, y: 20, width: 300, height: 200 })
  assert.deepEqual(b, { x: 10, y: 20, width: 300, height: 200 })
  const r = bv.toViewBounds({ x: 10.4, y: 20.6, width: 300.5, height: 200.2 })
  assert.deepEqual(r, { x: 10, y: 21, width: 301, height: 200 })
})

test('toViewBounds：scaleFactor 与 zoomFactor 都要乘（漏一个就错位）', () => {
  const rect = { x: 100, y: 100, width: 400, height: 300 }
  // Windows 150% 缩放
  assert.deepEqual(bv.toViewBounds(rect, { scaleFactor: 1.5 }), {
    x: 150, y: 150, width: 600, height: 450,
  })
  // 页面 125% 放大
  assert.deepEqual(bv.toViewBounds(rect, { zoomFactor: 1.25 }), {
    x: 125, y: 125, width: 500, height: 375,
  })
  // 两者同时存在要**相乘**而不是相加
  assert.deepEqual(bv.toViewBounds(rect, { zoomFactor: 1.25, scaleFactor: 1.5 }), {
    x: 188, y: 188, width: 750, height: 563,
  })
})

test('toViewBounds：0 尺寸兜底到 1，Electron 收到 0 会隐藏视图', () => {
  assert.deepEqual(bv.toViewBounds({ x: 0, y: 0, width: 0, height: 0 }), {
    x: 0, y: 0, width: 1, height: 1,
  })
  // 脏值不该算出 NaN
  const dirty = bv.toViewBounds({ x: 'a', y: null, width: undefined, height: NaN })
  assert.deepEqual(dirty, { x: 0, y: 0, width: 1, height: 1 })
  assert.ok(Object.values(dirty).every(Number.isFinite))
})

test('isAllowedNavigationUrl：只放行 http/https，about:blank 例外', () => {
  assert.equal(bv.isAllowedNavigationUrl('https://example.com/a'), true)
  assert.equal(bv.isAllowedNavigationUrl('http://127.0.0.1:8000'), true)
  assert.equal(bv.isAllowedNavigationUrl('about:blank'), true)

  for (const bad of [
    'file:///C:/Windows/win.ini',
    'javascript:alert(1)',
    'data:text/html,<h1>x</h1>',
    'ftp://example.com',
    '',
    null,
    'not a url',
  ]) {
    assert.equal(bv.isAllowedNavigationUrl(bad), false, `应拒绝 ${String(bad)}`)
  }
})

test('shouldShowView：最小化时一定要隐藏（否则浮在桌面上）', () => {
  const bounds = { x: 0, y: 0, width: 400, height: 300 }
  assert.equal(bv.shouldShowView({ visible: true, bounds }), true)
  assert.equal(bv.shouldShowView({ visible: false, bounds }), false)
  assert.equal(bv.shouldShowView({ visible: true, minimized: true, bounds }), false)
  assert.equal(bv.shouldShowView({ visible: true, bounds: { width: 0, height: 300 } }), false)
  assert.equal(bv.shouldShowView({ visible: true, bounds: null }), false)
})

test('cdpEndpoint：只构造回环地址，非法端口返回 null', () => {
  assert.equal(bv.cdpEndpoint(9333), 'http://127.0.0.1:9333')
  for (const bad of [0, -1, 70000, 1.5, 'x', null]) {
    assert.equal(bv.cdpEndpoint(bad), null, `端口 ${String(bad)} 应无效`)
  }
})

test('pickViewPage：多页面时绝不猜（P0 实测主界面与视图共享 context）', () => {
  const mainPage = { url: () => 'http://localhost:5173/' }
  const viewPage = { url: () => 'https://example.com/' }

  // 两个页面、没有匹配线索 → 不选。选错会把 agent 的导航打到主界面上。
  assert.equal(bv.pickViewPage([mainPage, viewPage]), null)

  // 给 URL 线索时按 URL 命中
  assert.equal(bv.pickViewPage([mainPage, viewPage], { url: 'https://example.com/' }), viewPage)

  // 给匹配函数时优先用匹配函数（按 webContents 身份最可靠）
  assert.equal(
    bv.pickViewPage([mainPage, viewPage], { matches: (p) => p === viewPage }),
    viewPage,
  )

  // 只有一个页面时才敢认定
  assert.equal(bv.pickViewPage([viewPage]), viewPage)
  assert.equal(bv.pickViewPage([]), null)
  assert.equal(bv.pickViewPage(null), null)
})

test('宿主：attach 挂载并回报 webContentsId，setVisible 控制显隐', async () => {
  const calls = []
  class FakeView {
    constructor(opts) {
      this.opts = opts
      this.attached = false
      this.bounds = null
      this.js = []
      this.webContents = {
        id: 42,
        on: (evt, fn) => calls.push(['on', evt]),
        setWindowOpenHandler: (fn) => calls.push(['openHandler', fn]),
        loadURL: async (url) => { calls.push(['loadURL', url]) },
        getURL: () => 'https://example.com/',
        executeJavaScript: async (s) => { this.js.push(s); return 'ok' },
        close: () => calls.push(['close']),
      }
    }
    setBounds(b) { this.bounds = b }
    setBackgroundColor(c) { this.bg = c }
    setVisible(v) { this.visible = v }
  }
  const win = {
    isDestroyed: () => false,
    contentView: {
      addChildView: (v) => calls.push(['add', v]),
      removeChildView: (v) => calls.push(['remove', v]),
    },
  }

  const host = bv.createBrowserViewHost({ WebContentsView: FakeView }, {
    getWindow: () => win,
  })

  const res = await host.attach('main', { x: 5, y: 6, width: 700, height: 500 })
  assert.equal(res.webContentsId, 42)
  assert.ok(calls.some(([k]) => k === 'add'))

  // attach 时设的矩形要走换算
  const view = calls.find(([k]) => k === 'add')[1]
  assert.deepEqual(view.bounds, { x: 5, y: 6, width: 700, height: 500 })

  // 分区必须是隔离分区，且不给 preload / node 能力
  assert.equal(view.opts.webPreferences.partition, 'persist:chiron-browser')
  assert.equal(view.opts.webPreferences.nodeIntegration, false)
  assert.equal(view.opts.webPreferences.contextIsolation, true)
  assert.equal(view.opts.webPreferences.sandbox, true)
  assert.equal('preload' in view.opts.webPreferences, false)

  // will-navigate 与 window.open 都要接上（页面自己发起的导航只能在这一层拦）
  assert.ok(calls.some(([k, v]) => k === 'on' && v === 'will-navigate'))
  assert.ok(calls.some(([k]) => k === 'openHandler'))

  host.setVisible('main', false)
  assert.equal(view.visible, false)

  // 不允许的地址在宿主层也要拒绝，而不是只靠上层校验
  await assert.rejects(() => host.navigate('main', 'file:///C:/x'), /不允许导航/)
})

test('宿主：destroy 会摘挂并关闭 webContents，destroyAll 清空全部', () => {
  const closed = []
  class FakeView {
    constructor() {
      this.webContents = {
        id: 7,
        on() {},
        setWindowOpenHandler() {},
        getURL: () => '',
        close: () => closed.push(1),
      }
    }
    setBounds() {}
    setVisible() {}
  }
  const win = {
    isDestroyed: () => false,
    contentView: { addChildView() {}, removeChildView() {} },
  }
  const host = bv.createBrowserViewHost({ WebContentsView: FakeView }, { getWindow: () => win })

  host.attach('a', { x: 0, y: 0, width: 10, height: 10 })
  host.attach('b', { x: 0, y: 0, width: 10, height: 10 })
  assert.equal(host.webContentsId('a'), 7)

  assert.equal(host.destroy('a'), true)
  assert.equal(host.webContentsId('a'), null)
  assert.deepEqual(closed, [1])

  host.destroyAll()
  assert.equal(host.webContentsId('b'), null)
})

test('宿主：窗口不存在时给出可操作错误，而不是静默不挂', async () => {
  class FakeView { }
  const host = bv.createBrowserViewHost({ WebContentsView: FakeView }, { getWindow: () => null })
  // attach 是 async 的：错误走 rejected promise，用 throws 会漏掉
  await assert.rejects(
    () => host.attach('x', { x: 0, y: 0, width: 1, height: 1 }),
    /找不到可用于承载浏览器的窗口/,
  )
})

test('宿主：缺少 WebContentsView 时立即失败（Electron 版本不符要暴露出来）', () => {
  assert.throws(() => bv.createBrowserViewHost({}), /需要 electron.WebContentsView/)
})

test('shouldAllowNetworkRequest：offline 只放行本机与内网', () => {
  const allow = (u) => bv.shouldAllowNetworkRequest(u, 'offline')

  // 放行：不出本机
  for (const u of [
    'http://localhost:5173/x',
    'http://127.0.0.1:8000/api',
    'http://127.1.2.3/',
    'http://10.0.0.5/',
    'http://192.168.1.10/',
    'http://172.16.0.1/',
    'http://172.31.255.255/',
    'http://169.254.1.1/',
    'data:text/html,<h1>x</h1>',
    'blob:https://example.com/abc',
  ]) {
    assert.equal(allow(u), true, `应放行 ${u}`)
  }

  // 拦截：会离开本机
  for (const u of [
    'https://example.com/',
    'https://api.github.com/x',
    'http://172.32.0.1/',
    'http://8.8.8.8/',
    'ftp://example.com/x',
    'file:///C:/x',
    'not a url',
    '',
  ]) {
    assert.equal(allow(u), false, `应拦截 ${u}`)
  }
})

test('shouldAllowNetworkRequest：非 offline 一律放行（策略没开时不误伤）', () => {
  for (const policy of ['inherit', 'online', '', null, undefined]) {
    assert.equal(
      bv.shouldAllowNetworkRequest('https://example.com/', policy),
      true,
      `policy=${String(policy)} 不该拦`,
    )
  }
})

test('宿主：setNetworkPolicy 立即影响后续请求判定', () => {
  class FakeView {
    constructor() {
      this.webContents = { id: 1, on() {}, setWindowOpenHandler() {}, getURL: () => '' }
    }
    setBounds() {}
    setVisible() {}
  }
  const win = {
    isDestroyed: () => false,
    contentView: { addChildView() {}, removeChildView() {} },
  }
  const host = bv.createBrowserViewHost({ WebContentsView: FakeView }, { getWindow: () => win })
  host.attach('main', { x: 0, y: 0, width: 10, height: 10 })

  assert.equal(host.setNetworkPolicy('main', 'offline'), true)
  assert.equal(host.setNetworkPolicy('missing', 'offline'), false)
})

test('宿主：prepare 在没有窗口时也常驻建视图并加载标记地址', () => {
  const calls = []

  class FakeView {
    constructor(opts) {
      this.opts = opts
      this.webContents = {
        id: 9,
        on: (evt) => calls.push(['on', evt]),
        setWindowOpenHandler: () => calls.push(['openHandler']),
        getURL: () => bv.VIEW_MARKER_URL,
        loadURL: async (url) => {
          calls.push(['loadURL', url])
        },
      }
    }

    setBackgroundColor() {
    }

    setBounds() {
    }

    setVisible() {
    }
  }

  // 主窗口还没创建：引擎要先通过 CDP 看到页面，所以这里必须允许 detached。
  const host = bv.createBrowserViewHost({WebContentsView: FakeView}, {getWindow: () => null})
  const view = host.prepare('main', bv.VIEW_MARKER_URL)

  assert.ok(view, '应创建视图')
  assert.deepEqual(calls.filter(([k]) => k === 'loadURL'), [['loadURL', bv.VIEW_MARKER_URL]])
  const state = host.getState('main')
  assert.equal(state.attached, false, 'prepare 不挂到窗口上')
  assert.equal(state.url, bv.VIEW_MARKER_URL)
  assert.ok(view.opts.webPreferences.partition === 'persist:chiron-browser')
})

test('宿主：导航按钮走 webContents 历史，状态变化会推送', () => {
  const states = []
  const hits = {back: 0, forward: 0, reload: 0}

  class FakeView {
    constructor() {
      this.webContents = {
        id: 3,
        on() {
        },
        setWindowOpenHandler() {
        },
        getURL: () => 'https://example.com/',
        navigationHistory: {
          canGoBack: () => true,
          canGoForward: () => false,
          goBack: () => {
            hits.back += 1
          },
          goForward: () => {
            hits.forward += 1
          },
        },
        reload: () => {
          hits.reload += 1
        },
      }
    }

    setBackgroundColor() {
    }

    setBounds() {
    }

    setVisible() {
    }
  }

  const host = bv.createBrowserViewHost(
      {WebContentsView: FakeView},
      {getWindow: () => null, onStateChange: (state) => states.push(state)},
  )
  host.ensureView('main')

  assert.equal(host.goBack('main'), true)
  assert.equal(host.goForward('main'), false, '不能前进时不该调用')
  assert.equal(host.reload('main'), true)
  assert.deepEqual(hits, {back: 1, forward: 0, reload: 1})

  host.setVisible('main', true)
  assert.ok(states.some((s) => s.visible === true), '应推送可见状态')
})

test('isAllowedNavigationUrl：常驻视图的 about:blank 标记也要放行', () => {
  assert.equal(bv.isAllowedNavigationUrl(bv.VIEW_MARKER_URL), true)
})

test('宿主：target=_blank / window.open 的 http(s) 链接在当前视图打开', async () => {
    const loaded = []
    let openHandler = null

    class FakeView {
        constructor() {
            this.webContents = {
                id: 3,
                on() {
                },
                setWindowOpenHandler: (fn) => {
                    openHandler = fn
                },
                loadURL: async (url) => {
                    loaded.push(url)
                },
                getURL: () => '',
            }
        }

        setBounds() {
        }

        setVisible() {
        }
    }

    const host = bv.createBrowserViewHost({WebContentsView: FakeView}, {getWindow: () => null})
    host.ensureView('main')
    assert.equal(typeof openHandler, 'function')

    assert.deepEqual(openHandler({url: 'https://example.org/path'}), {action: 'deny'})
    await new Promise((resolve) => setImmediate(resolve))
    assert.deepEqual(loaded, ['https://example.org/path'])

    assert.deepEqual(openHandler({url: 'file:///C:/secret.txt'}), {action: 'deny'})
    await new Promise((resolve) => setImmediate(resolve))
    assert.deepEqual(loaded, ['https://example.org/path'], '非 http(s) 不应在当前视图加载')

    assert.deepEqual(openHandler({url: 'about:blank'}), {action: 'deny'})
    await new Promise((resolve) => setImmediate(resolve))
    assert.deepEqual(loaded, ['https://example.org/path'], 'about:blank 不应清空当前页面')
})

test('宿主：webContents 被销毁后 navigate 会重建视图，不再抛 undefined.loadURL', async () => {
    const views = []

    class FakeView {
        constructor() {
            this.destroyed = false
            this.listeners = {}
            const wc = {
                id: 100 + views.length,
                on: (evt, fn) => {
                    (this.listeners[evt] ||= []).push(fn)
                },
                setWindowOpenHandler() {
                },
                loadURL: async (url) => {
                    this.loaded = url
                },
                getURL: () => this.loaded || '',
                isDestroyed: () => this.destroyed,
                close: () => {
                    this.destroyed = true
                },
            }
            this.webContents = wc
            views.push(this)
        }

        setBounds() {
        }

        setVisible() {
        }

        setBackgroundColor() {
        }
    }

    const win = {
        isDestroyed: () => false,
        contentView: {
            addChildView() {
            }, removeChildView() {
            }
        },
    }
    const host = bv.createBrowserViewHost({WebContentsView: FakeView}, {getWindow: () => win})

    host.ensureView('main')
    assert.equal(views.length, 1)

    // 页面自己 window.close()/渲染进程崩溃：WebContents 失效但没有经过 host.destroy()
    views[0].destroyed = true
    views[0].webContents = undefined

    const res = await host.navigate('main', 'https://example.com/')
    assert.equal(res.url, 'https://example.com/')
    assert.equal(views.length, 2, '死条目应被摘除并重建视图')
    assert.equal(host.webContentsId('main'), 101)
})

test('宿主：webContents destroyed 事件会立即清理 hosts 条目', () => {
    let view

    class FakeView {
        constructor() {
            this.listeners = {}
            const wc = {
                id: 5,
                on: (evt, fn) => {
                    (this.listeners[evt] ||= []).push(fn)
                },
                setWindowOpenHandler() {
                },
                getURL: () => '',
                isDestroyed: () => false,
                close: () => {
                },
            }
            this.webContents = wc
            view = this
        }

        setBounds() {
        }

        setVisible() {
        }
    }

    const win = {
        isDestroyed: () => false,
        contentView: {
            addChildView() {
            }, removeChildView() {
            }
        },
    }
    const host = bv.createBrowserViewHost({WebContentsView: FakeView}, {getWindow: () => win})
    host.ensureView('main')
    assert.equal(host.webContentsId('main'), 5)

    for (const fn of view.listeners.destroyed || []) fn()

    assert.equal(host.getView('main'), null)
    assert.equal(host.webContentsId('main'), null)
})

test('宿主：窗口被销毁后 attach 重新绑定新窗口并重新挂载', async () => {
    class FakeView {
        constructor() {
            this.webContents = {
                id: 9,
                on() {
                },
                setWindowOpenHandler() {
                },
                getURL: () => '',
                isDestroyed: () => false,
                close: () => {
                },
            }
        }

        setBounds() {
        }

        setVisible() {
        }
    }

    const added = []
    const oldWin = {
        isDestroyed: () => true,
        contentView: {
            addChildView() {
            }, removeChildView() {
            }
        },
    }
    const newWin = {
        isDestroyed: () => false,
        contentView: {
            addChildView: (v) => added.push(v),
            removeChildView() {
            },
        },
    }
    let current = oldWin
    const host = bv.createBrowserViewHost(
        {WebContentsView: FakeView},
        {getWindow: () => current},
    )
    host.ensureView('main')

    current = newWin
    await host.attach('main', {x: 0, y: 0, width: 10, height: 10})

    assert.equal(added.length, 1, '新窗口应重新 addChildView')
})
