'use strict'
/**
 * 设备侧浏览器操作执行（S2）。
 *
 * ## 这个模块解决什么
 *
 * 服务端不再为每个会话起一个无头 Chromium。agent 的 `browser_*` 调用经
 * `/ws/device-fs` 下发到这里，由**用户眼前那个视图**执行：
 *
 *     引擎 → Go 网关 → deviceHub → /ws/device-fs → 这里 → WebContentsView
 *
 * 于是服务端每个会话省掉 100–300MB，而用户还能看见 agent 在操作什么。
 *
 * ## 为什么不把 Playwright 搬过来
 *
 * 服务端用的是 Playwright 语义（`page.locator(selector).click()`）。本进程没有
 * Playwright，也不需要它：页面就在 `WebContentsView` 里，直接
 * `webContents.executeJavaScript` 更直接、启动更快、没有第二套浏览器进程。
 *
 * 代价是 selector 语义要自己实现。这里只做**保守子集**（CSS + text= + role=），
 * 命中不了就明确报错 —— 静默的"点了但没反应"是最难排查的一类问题。
 *
 * ## 过程事件
 *
 * 用户要求"调用过程和结果实时上传"。每次操作产生 start / element / done 事件，
 * 随结果回给服务端；审计与 agent 上下文都靠它。事件里**不含页面内容**
 * （只有 url / selector / 短说明），避免把用户的页面数据搬回服务端。
 */

const HIGHLIGHT_TTL_MS = 1600
const DEFAULT_TIMEOUT_MS = 15000

/** 把 Playwright 风格 selector 的前缀语法分类（纯函数，便于单测）。 */
function normalizeSelector(raw) {
  const sel = String(raw ?? '').trim()
  if (!sel) return { kind: 'none' }
  if (sel.startsWith('text=')) {
    return { kind: 'text', value: sel.slice(5).replace(/^["']|["']$/g, '') }
  }
  if (sel.startsWith('role=')) {
    const rest = sel.slice(5)
    const i = rest.indexOf('[')
    const role = (i < 0 ? rest : rest.slice(0, i)).trim()
    const label = i < 0 ? '' : rest.slice(i + 1).replace(/\]$/, '').replace(/^name=["']?|["']?$/g, '')
    return { kind: 'role', value: role, label }
  }
  return { kind: 'css', value: sel }
}

/**
 * 生成页面内"定位元素"的解析器（返回函数）。
 *
 * 三种语法走同一条路径、同一处报错，避免 CSS 能查而 text= 静默失败。
 */
function buildResolverSource() {
  return `(() => {
    const norm = (raw) => {
      const s = String(raw || '').trim();
      if (!s) return { kind: 'none' };
      if (s.startsWith('text=')) return { kind: 'text', value: s.slice(5).replace(/^["']|["']$/g, '') };
      if (s.startsWith('role=')) {
        const rest = s.slice(5);
        const i = rest.indexOf('[');
        const role = (i < 0 ? rest : rest.slice(0, i)).trim();
        const label = i < 0 ? '' : rest.slice(i + 1).replace(/\]$/, '').replace(/^name=["']?|["']?$/g, '');
        return { kind: 'role', value: role, label };
      }
      return { kind: 'css', value: s };
    };
    return (raw) => {
      const q = norm(raw);
      if (q.kind === 'none') return null;
      if (q.kind === 'css') {
        try { return document.querySelector(q.value); } catch (e) { return null; }
      }
      const all = Array.from(document.querySelectorAll('*'));
      if (q.kind === 'text') {
        return all.find((el) => (el.innerText || '').trim().includes(q.value)) || null;
      }
      const roleOf = (el) => {
        const explicit = el.getAttribute && el.getAttribute('role');
        if (explicit) return explicit;
        if (el.matches && el.matches('button,input[type=button],input[type=submit]')) return 'button';
        if (el.matches && el.matches('a[href]')) return 'link';
        if (el.matches && el.matches('input,textarea')) return 'textbox';
        return '';
      };
      return all.find((el) => {
        if (roleOf(el) !== q.value) return false;
        if (!q.label) return true;
        const name = (el.innerText || (el.getAttribute && el.getAttribute('aria-label')) || el.value || '').trim();
        return name.includes(q.label);
      }) || null;
    };
  })()`
}

/** 画高亮框：与 browser-highlight.cjs 同款视觉，让用户形成一致印象。 */
function buildPaintSource(label, seq) {
  const payload = JSON.stringify({
    label: String(label || ''),
    seq: Number(seq) || 0,
    ttl: HIGHLIGHT_TTL_MS,
  })
  return `(() => {
    const P = ${payload};
    const el = document.__chironTarget;
    if (!el) return { ok: false };
    const r = el.getBoundingClientRect();
    let host = document.getElementById('__chiron_action_overlay__');
    if (!host) {
      host = document.createElement('div');
      host.id = '__chiron_action_overlay__';
      host.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;';
      (document.body || document.documentElement).appendChild(host);
    }
    const box = document.createElement('div');
    box.style.cssText = [
      'position:fixed',
      'left:' + r.left + 'px',
      'top:' + r.top + 'px',
      'width:' + r.width + 'px',
      'height:' + r.height + 'px',
      'border:2px solid #2f7cf6',
      'border-radius:4px',
      'box-sizing:border-box',
      'transition:opacity 240ms ease',
      'opacity:1',
    ].join(';');
    if (P.label) {
      const badge = document.createElement('div');
      badge.textContent = (P.seq ? P.seq + ' ' : '') + P.label;
      badge.style.cssText = 'position:absolute;left:-2px;top:-22px;padding:2px 6px;border-radius:4px;' +
        'font:600 12px/1.6 system-ui,sans-serif;color:#fff;background:#2f7cf6;white-space:nowrap;' +
        'max-width:360px;overflow:hidden;text-overflow:ellipsis;';
      box.appendChild(badge);
    }
    host.appendChild(box);
    setTimeout(() => {
      box.style.opacity = '0';
      setTimeout(() => box.remove(), 260);
    }, P.ttl);
    return { ok: true };
  })()`
}

/**
 * 执行一条浏览器操作。
 *
 * @param {{op: string, params?: object, session_id?: string}} request
 * @param {{getView: (sessionId?: string) => any, now?: () => number}} deps
 * @returns {Promise<{result: object, events: object[]}>}
 */
async function handleBrowserOp(request, deps = {}) {
  const op = String((request && request.op) || '').trim()
  const params = (request && request.params) || {}
  const sessionId = String((request && request.session_id) || '')
  const now = typeof deps.now === 'function' ? deps.now : () => Date.now()
  const started = now()

  const events = []
  const push = (phase, extra = {}) => {
    events.push({
      phase,
      action: op || 'unknown',
      target: String(extra.target || '').slice(0, 2000),
      detail: String(extra.detail || '').slice(0, 200),
      elapsed_ms: now() - started,
      at: now(),
    })
  }

  if (!op) throw new Error('browser op is required')
    // 标签操作落到主进程的标签管理器（main.cjs 注入 deps.tabs），不依赖当前活动
    // 视图的 DOM —— 页面里没有"另一个标签"这种东西。
    if (op === 'tab_list' || op === 'tab_create' || op === 'tab_switch' || op === 'tab_close') {
        const tabs = deps.tabs
        if (!tabs) {
            throw new Error(
                `browser ${op} is not supported on the desktop client: no tab manager is wired up`,
            )
        }
        push('start', {target: '', detail: `开始 ${op}`})
        try {
            let result
            if (op === 'tab_list') {
                const list = typeof tabs.listTabs === 'function' ? await tabs.listTabs() : []
                result = {tabs: Array.isArray(list) ? list : []}
                push('done', {detail: `共 ${result.tabs.length} 个标签`})
            } else if (op === 'tab_create') {
                const url = String(params.url || '').trim()
                const tab = await tabs.createTab(url)
                push('done', {target: url, detail: `已创建标签 ${tab && tab.id}`})
                result = tab
            } else if (op === 'tab_switch') {
                const tabId = params.tab_id ?? params.tabId ?? params.id
                const tab = await tabs.switchTab(tabId)
                push('done', {detail: `切换到标签 ${tab && tab.id}`})
                result = tab
            } else {
                const tabId = params.tab_id ?? params.tabId ?? params.id
                const closed = await tabs.closeTab(tabId)
                push('done', {detail: `关闭标签 ${tabId}`})
                result = closed
            }
            return {result, events}
        } catch (err) {
            push('error', {detail: String((err && err.message) || err).slice(0, 200)})
            throw err
        }
    }
  const view = deps.getView ? deps.getView(sessionId) : null
  if (!view) {
    // 没有视图 = 客户端没打开浏览器面板。这是"用户没开面板"，不是"工具坏了"，
    // 所以要给一条能指导动作的错误。
    throw new Error(
      'browser view is not available: open the browser panel in the desktop app first',
    )
  }

  const wc = view.webContents
  push('start', { target: params.url || params.selector || '', detail: `开始 ${op}` })

  const locate = async (selector) => {
    const found = await wc.executeJavaScript(
      `(() => {
         const resolve = ${buildResolverSource()};
         const el = resolve(${JSON.stringify(selector)});
         if (el) { document.__chironTarget = el; return { ok: true, tag: el.tagName }; }
         return { ok: false };
       })()`,
      true,
    )
    if (!found || !found.ok) {
      throw new Error(`element not found for selector: ${String(selector).slice(0, 120)}`)
    }
    push('element', { target: String(selector), detail: `命中 ${found.tag || '元素'}` })
    // 画出来：用户要"看得见 agent 在做什么"，这条是那个需求的核心。
    await wc.executeJavaScript(buildPaintSource(params.label || op, 0), true).catch(() => null)
    return found
  }

  switch (op) {
    case 'navigate': {
      const url = String(params.url || '').trim()
      if (!url) throw new Error('url is required')
      const { isAllowedNavigationUrl } = require('./browser-view.cjs')
      if (!isAllowedNavigationUrl(url)) throw new Error(`navigation not allowed: ${url}`)
      await wc.loadURL(url)
      push('done', { target: url, detail: '页面已加载' })
      return { result: { url: wc.getURL(), title: wc.getTitle(), status: 0 }, events }
    }

    case 'click': {
      await locate(params.selector)
      await wc.executeJavaScript(
        `(() => { const el = document.__chironTarget; if (!el) return false; el.click(); return true; })()`,
        true,
      )
      push('done', { detail: '已点击' })
      return { result: { ok: true, url: wc.getURL(), title: wc.getTitle() }, events }
    }

    case 'type': {
      await locate(params.selector)
      const text = String(params.text ?? '')
      await wc.executeJavaScript(
        `(() => {
           const el = document.__chironTarget;
           if (!el) return false;
           el.focus();
           el.value = ${JSON.stringify(text)};
           el.dispatchEvent(new Event('input', { bubbles: true }));
           el.dispatchEvent(new Event('change', { bubbles: true }));
           return true;
         })()`,
        true,
      )
        const pressEnter = params.press_enter === true || params.pressEnter === true
        if (pressEnter) {
            let sent = false
            if (wc && typeof wc.sendInputEvent === 'function') {
                try {
                    wc.sendInputEvent({type: 'keyDown', keyCode: 'Enter'})
                    wc.sendInputEvent({type: 'char', keyCode: '\r'})
                    wc.sendInputEvent({type: 'keyUp', keyCode: 'Enter'})
                    sent = true
                } catch {
                    sent = false
                }
            }
            if (!sent) {
                await wc.executeJavaScript(
                    `(() => {
               const el = document.__chironTarget;
               if (!el) return false;
               const form = el.form || (el.closest && el.closest('form'));
               if (form && typeof form.requestSubmit === 'function') {
                 form.requestSubmit();
                 return true;
               }
               return false;
             })()`,
                    true,
                )
            }
        }
        push('done', {detail: `已输入 ${text.length} 字符${pressEnter ? '并回车提交' : ''}`})
      return { result: { ok: true, url: wc.getURL(), title: wc.getTitle() }, events }
    }

    case 'read': {
      await locate(params.selector)
      const out = await wc.executeJavaScript(
        `(() => {
           const raw = ${JSON.stringify(String(params.selector ?? ''))};
           const sel = String(raw || '').trim();
           const el = (sel === '*' || sel === 'body' || sel === 'html')
             ? (document.body || document.documentElement)
             : document.__chironTarget;
           if (!el) return { text: '', html: '' };
           return { text: el.innerText || el.textContent || '', html: el.innerHTML || '' };
         })()`,
        true,
      )
      push('done', { detail: '已读取元素' })
      const text = String(out.text || '')
      const html = String(out.html || '')
      return {
        result: {
          text: text.slice(0, 8000),
          html: html.slice(0, 20000),
          truncated: text.length > 8000 || html.length > 20000,
          url: wc.getURL(),
          title: wc.getTitle(),
        },
        events,
      }
    }

    case 'screenshot': {
      const png = (await wc.capturePage()).toPNG()
      push('done', { detail: `截图 ${png.length} 字节` })
      return {
        result: {
          mime: 'image/png',
          bytes: png.length,
          image_base64: png.toString('base64'),
          url: wc.getURL(),
          title: wc.getTitle(),
        },
        events,
      }
    }

    case 'scroll': {
      const dir = String(params.direction || 'down')
      const amount = Number(params.amount) || 500
      const delta = {
        down: [0, amount],
        up: [0, -amount],
        right: [amount, 0],
        left: [-amount, 0],
      }[dir]
      if (!delta) throw new Error('direction must be up/down/left/right')
      await wc.executeJavaScript(`window.scrollBy(${delta[0]}, ${delta[1]})`, true)
      push('done', { detail: `滚动 ${dir}` })
      return {
        result: { ok: true, direction: dir, amount, url: wc.getURL(), title: wc.getTitle() },
        events,
      }
    }

    case 'get_state': {
      const out = await wc.executeJavaScript(
        `(() => {
           const t = document.body ? document.body.innerText || '' : '';
           return { text: t.slice(0, 8000), full: t.length };
         })()`,
        true,
      )
      push('done', { detail: '已读取页面状态' })
      return {
        result: {
          text: out.text,
          truncated: out.full > 8000,
          url: wc.getURL(),
          title: wc.getTitle(),
        },
        events,
      }
    }

    default:
      throw new Error(`unsupported browser op: ${op}`)
  }
}

module.exports = {
  handleBrowserOp,
  normalizeSelector,
  buildResolverSource,
  buildPaintSource,
  DEFAULT_TIMEOUT_MS,
}
