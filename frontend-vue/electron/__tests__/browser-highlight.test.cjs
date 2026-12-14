'use strict'
/**
 * 每步高亮的注入脚本与请求校验（P4）。
 *
 * 高亮是"给人看的"，出错绝不能连带让 agent 的操作失败；但它把**来自 agent 的字符串**
 * 拼进了要执行在网页里的脚本，所以注入面必须单独钉住：
 *   - 参数只能是数据，不能逃出字符串字面量；
 *   - 校验不过的请求不进 `executeJavaScript`。
 */
const test = require('node:test')
const assert = require('node:assert')

const hl = require('../browser-highlight.cjs')

test('注入脚本：带 selector 时生成查询与绘制逻辑', () => {
  const script = hl.buildHighlightScript({ selector: '#submit', label: '点击提交', seq: 3 })
  assert.match(script, /querySelector/)
  assert.match(script, /getBoundingClientRect/)
  assert.match(script, /__chiron_action_overlay__/)
  // 参数以 JSON 数据形式嵌入
  assert.ok(script.includes('"#submit"'))
  assert.ok(script.includes('"点击提交"'))
  // 必须是可立即执行的表达式（executeJavaScript 取返回值）
  assert.ok(script.trim().startsWith('(() =>'))
})

test('注入脚本：参数里的引号/反引号/闭合标签不能破坏脚本', () => {
  const nasty = `"'; alert(1); //` + '<\/script>` ${x}'
  const script = hl.buildHighlightScript({ selector: nasty, label: nasty, action: 'click' })

  // 脚本本身必须仍能作为 JS 解析：这里用 Function 构造做语法检查（不执行）。
  assert.doesNotThrow(() => new Function(`return ${script}`))

  // 恶意串没有以裸形式逃逸到脚本结构里
  assert.equal(script.includes('}); alert(1)'), false)
})

test('注入脚本：覆盖层不吃事件（否则会拦住下一次操作）', () => {
  const script = hl.buildHighlightScript({ selector: 'body', action: 'click' })
  assert.match(script, /pointer-events:none/)
})

test('注入脚本：定位不到元素时给出 fallback 而不是抛错', () => {
  const script = hl.buildHighlightScript({ action: 'scroll' })
  assert.match(script, /fallback/)
  // 没有 selector 时不会去查元素（P.selector 为空字符串）
  assert.ok(script.includes('P.selector'))
})

test('清理脚本：移除覆盖层且自吞异常', () => {
  const script = hl.buildClearScript()
  assert.doesNotThrow(() => new Function(`return ${script}`))
  assert.match(script, /remove\(\)/)
  assert.match(script, /catch/)
})

test('validateHighlightRequest：token 不对一律拒绝', () => {
  const TOKEN = 'secret-token'
  for (const body of [
    null,
    {},
    { token: '', action: 'click' },
    { token: 'wrong', action: 'click' },
  ]) {
    const r = hl.validateHighlightRequest(body, TOKEN)
    assert.equal(r.ok, false, `应拒绝 ${JSON.stringify(body)}`)
  }
  // 未配置 token 时任何请求都不放行：宁可没有高亮，也不开一个无鉴权的执行入口
  assert.equal(hl.validateHighlightRequest({ token: 'x', action: 'click' }, '').ok, false)
})

test('validateHighlightRequest：缺 action 拒绝，selector 超长截断而非拒绝', () => {
  const TOKEN = 't'
  assert.equal(hl.validateHighlightRequest({ token: TOKEN }, TOKEN).ok, false)

  const long = 'a'.repeat(5000)
  const r = hl.validateHighlightRequest({ token: TOKEN, action: 'click', selector: long }, TOKEN)
  assert.equal(r.ok, true)
  assert.equal(r.request.selector.length, 2000)
})

test('validateHighlightRequest：seq 归一成非负整数', () => {
  const TOKEN = 't'
  assert.equal(hl.validateHighlightRequest({ token: TOKEN, action: 'a', seq: '7' }, TOKEN).request.seq, 7)
  assert.equal(hl.validateHighlightRequest({ token: TOKEN, action: 'a', seq: -3 }, TOKEN).request.seq, 0)
  assert.equal(hl.validateHighlightRequest({ token: TOKEN, action: 'a', seq: 2.9 }, TOKEN).request.seq, 2)
})
