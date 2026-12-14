'use strict'
/**
 * 每步操作的高亮注入（P4）。
 *
 * ## 为什么要由主进程注入，而不是引擎侧的 Playwright
 *
 * 引擎和主进程是两个进程，但连在**同一个 CDP 浏览器**上。理论上引擎可以自己
 * `page.evaluate()` 注入样式，问题不在"能不能"，而在**生命周期归属**：引擎断开
 * （用户关掉对话、引擎重启、CDP 重连）时，它注入的 DOM 节点与 `<style>` 会留在页面里
 * 变成残留。主进程持有视图，由它注入就能保证"视图没了高亮也没了"。
 *
 * ## 为什么高亮失败不能影响操作
 *
 * 高亮是给人看的，操作是给 agent 用的。定位不到元素（selector 是 Playwright 语义，
 * 页面里可能压根没有对应 CSS）、页面还没加载完、CSP 极严 —— 这些都不该让
 * `browser_click` 失败。所以注入脚本自己 try/catch，调用方也只记 debug 日志。
 *
 * ## 为什么用 overlay 而不是给元素本身加样式
 *
 * 直接改元素 `style` 有三个坑：会被站点自己的样式覆盖；改完要还原，还原逻辑一漏
 * 就把用户的页面改花了；`position: fixed` 的固定定位框（cookie 横幅等）会把描边
 * 位置算错。覆盖层 + `getBoundingClientRect()` 是纯读操作，不改页面任何状态。
 */

/** 高亮保留时长（毫秒）。太短看不清，太长会在连续操作时叠成一团。 */
const HIGHLIGHT_TTL_MS = 1600

/** 覆盖层容器的固定 id：重复注入时靠它复用，避免每步都往页面里塞 DOM。 */
const OVERLAY_ID = '__chiron_action_overlay__'

/**
 * 生成注入脚本文本。
 *
 * 参数全部 JSON 化后拼进脚本：这些都是来自 agent 的字符串（selector / 说明），
 * 直接模板拼接会被引号或 `</script>` 破坏，也会构成注入面。`JSON.stringify`
 * 之后仍然是"数据"，但脚本本身只做查询与绘制，不 eval 参数。
 *
 * @param {{selector?: string, label?: string, action?: string, seq?: number}} input
 */
function buildHighlightScript(input = {}) {
  const payload = {
    selector: String(input.selector ?? ''),
    label: String(input.label ?? input.action ?? ''),
    action: String(input.action ?? ''),
    seq: Number.isFinite(Number(input.seq)) ? Number(input.seq) : 0,
    ttl: HIGHLIGHT_TTL_MS,
    overlayId: OVERLAY_ID,
  }

  // 返回立即执行的函数表达式：executeJavaScript 会把它当表达式执行并取回返回值。
  return `(() => {
  const P = ${JSON.stringify(payload)};
  try {
    const doc = document;
    let host = doc.getElementById(P.overlayId);
    if (!host) {
      host = doc.createElement('div');
      host.id = P.overlayId;
      // 覆盖层本身不吃事件：一旦吃事件，高亮就会拦住用户/agent 的下一次点击。
      host.style.cssText = 'position:fixed;inset:0;pointer-events:none;z-index:2147483647;';
      (doc.body || doc.documentElement).appendChild(host);
    }

    const paint = (rect, text, found) => {
      const box = doc.createElement('div');
      // 颜色写死是有意的：高亮必须与站点主题无关，跟着主题走会在深色站点上消失。
      const color = found ? '#2f7cf6' : '#e5484d';
      box.style.cssText = [
        'position:fixed',
        'left:' + rect.left + 'px',
        'top:' + rect.top + 'px',
        'width:' + rect.width + 'px',
        'height:' + rect.height + 'px',
        'border:2px solid ' + color,
        'border-radius:4px',
        'box-sizing:border-box',
        'box-shadow:0 0 0 9999px rgba(0,0,0,0.06)',
        'transition:opacity 240ms ease',
        'opacity:1',
      ].join(';');

      const badge = doc.createElement('div');
      const seq = P.seq ? P.seq + ' ' : '';
      badge.textContent = seq + (text || '');
      badge.style.cssText = [
        'position:absolute',
        'left:-2px',
        'top:-22px',
        'max-width:360px',
        'padding:2px 6px',
        'border-radius:4px',
        'font:600 12px/1.6 system-ui,sans-serif',
        'color:#fff',
        'background:' + color,
        'white-space:nowrap',
        'overflow:hidden',
        'text-overflow:ellipsis',
      ].join(';');
      box.appendChild(badge);
      host.appendChild(box);

      const drop = () => {
        box.style.opacity = '0';
        setTimeout(() => box.remove(), 260);
      };
      setTimeout(drop, P.ttl);
      return drop;
    };

    let rect = null;
    let text = P.label || P.action;
    if (P.selector) {
      try {
        const el = doc.querySelector(P.selector);
        if (el) {
          rect = el.getBoundingClientRect();
          const tag = el.tagName ? el.tagName.toLowerCase() : '';
          const own = (el.innerText || el.value || el.getAttribute('aria-label') || '')
            .trim().slice(0, 40);
          text = (text ? text + ' · ' : '') + (own || tag);
        }
      } catch (e) {
        // Playwright 语义的选择器（text= / role=）不是合法 CSS：退化为整页提示。
        rect = null;
      }
    }

    if (!rect || (!rect.width && !rect.height)) {
      // 定位不到也要给反馈：用户至少知道"agent 试图操作、但没找到目标"。
      rect = { left: 8, top: 8, width: Math.min(520, window.innerWidth - 16), height: 44 };
      return { ok: true, found: false, painted: 'fallback', label: text || P.action };
    }
    paint(rect, text, true);
    return { ok: true, found: true, painted: 'element', label: text };
  } catch (e) {
    return { ok: false, error: String((e && e.message) || e) };
  }
})()`
}

/** 清理覆盖层。视图销毁 / 面板关闭时调用，避免残留 DOM。 */
function buildClearScript() {
  return `(() => {
  try {
    const el = document.getElementById(${JSON.stringify(OVERLAY_ID)});
    if (el) el.remove();
    return { ok: true };
  } catch (e) {
    return { ok: false, error: String((e && e.message) || e) };
  }
})()`
}

/**
 * 校验高亮请求。
 *
 * 这个端点是**本地 HTTP 服务**：任何本机进程都能往它发请求。真正的防线是 token
 * （引擎启动时由主进程写进 env），但在此之前先把明显无效的请求挡掉 —— 少一次
 * `executeJavaScript` 就少一次在页面里执行字符串的机会。
 */
function validateHighlightRequest(body, expectedToken) {
  if (!body || typeof body !== 'object') return { ok: false, reason: 'bad-body' }
  const token = String(body.token ?? '')
  if (!expectedToken || token !== expectedToken) return { ok: false, reason: 'bad-token' }
  const action = String(body.action ?? '').trim()
  if (!action) return { ok: false, reason: 'no-action' }
  // selector 可以为空（比如 navigate 没有目标元素），超长则截断而不是拒绝：
  // 拒绝会让整条高亮静默消失，而这本来就是"尽力而为"的功能。
  const selector = String(body.selector ?? '').slice(0, 2000)
  const label = String(body.label ?? '').slice(0, 200)
  const seq = Number(body.seq)
  return {
    ok: true,
    request: {
      action,
      selector,
      label,
      seq: Number.isFinite(seq) && seq > 0 ? Math.floor(seq) : 0,
    },
  }
}

module.exports = {
  HIGHLIGHT_TTL_MS,
  OVERLAY_ID,
  buildHighlightScript,
  buildClearScript,
  validateHighlightRequest,
}
