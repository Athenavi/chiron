'use strict'
/**
 * CDP 端点协商（P4）。
 *
 * 这里错了的表现都是"静默降级成 headless"：面板空白、agent 却在正常工作 ——
 * 没有报错，只有用户看见的结果不对。所以把三个判据钉住：
 *   1. 开关必须在 whenReady 之前设（appendSwitch 只此一次机会）；
 *   2. 只绑回环 + 端口 0（不写死、不抢端口）；
 *   3. DevToolsActivePort 的半成品/脏值不能被当成端点。
 */
const test = require('node:test')
const assert = require('node:assert')

const cdp = require('../browser-cdp.cjs')

test('enableCdp：设 127.0.0.1 与端口 0，返回 true', () => {
  const calls = []
  const app = { commandLine: { appendSwitch: (k, v) => calls.push([k, v]) } }

  assert.equal(cdp.enableCdp(app), true)
  assert.deepEqual(calls, [
    ['remote-debugging-address', '127.0.0.1'],
    ['remote-debugging-port', '0'],
  ])
})

test('enableCdp：显式关闭时不动命令行开关', () => {
  const calls = []
  const app = { commandLine: { appendSwitch: (k, v) => calls.push([k, v]) } }
  assert.equal(cdp.enableCdp(app, { enabled: false }), false)
  assert.equal(calls.length, 0)
})

test('enableCdp：拿不到 commandLine 时返回 false 而不是抛', () => {
  assert.equal(cdp.enableCdp(null), false)
  assert.equal(cdp.enableCdp({}), false)
})

test('parseActivePort：取第一行端口，忽略第二行 ws 路径', () => {
  assert.equal(
    cdp.parseActivePort('9333\n/devtools/browser/abc-123\n'),
    'http://127.0.0.1:9333',
  )
  // Windows 换行
  assert.equal(cdp.parseActivePort('4555\r\n/devtools/browser/x'), 'http://127.0.0.1:4555')
})

test('parseActivePort：半成品/脏值一律 null', () => {
  for (const bad of ['', '\n', '   ', 'abc', '0', '-1', '70000', '12.5', null, undefined]) {
    assert.equal(cdp.parseActivePort(bad), null, `应拒绝 ${JSON.stringify(bad)}`)
  }
})

test('readCdpEndpoint：文件稍后才出现时会重试到成功', async () => {
  let attempt = 0
  const endpoint = await cdp.readCdpEndpoint({
    userDataDir: 'C:/tmp/ud',
    intervalMs: 1,
      // 这是"重试到成功"的语义测试，不是延迟基准：慢机器/CI 上首次 await 也可能
      // 超过 50ms，预算太小会在第 3 次尝试前就判定超时（Windows Node 22 已复现）。
      timeoutMs: 2000,
    readFile: async () => {
      attempt += 1
      if (attempt < 3) throw new Error('ENOENT')
      return '6000\n/devtools/browser/x'
    },
    sleep: async () => {},
  })
  assert.equal(endpoint, 'http://127.0.0.1:6000')
  assert.equal(attempt, 3, '应重试到拿到有效值')
})

test('readCdpEndpoint：超时返回 null（由调用方降级）', async () => {
  const endpoint = await cdp.readCdpEndpoint({
    userDataDir: 'C:/tmp/ud',
    intervalMs: 1,
    timeoutMs: 5,
    readFile: async () => {
      throw new Error('ENOENT')
    },
    sleep: async () => {},
  })
  assert.equal(endpoint, null)
})

test('readCdpEndpoint：没有 userDataDir 直接 null，不去瞎猜路径', async () => {
  assert.equal(await cdp.readCdpEndpoint({}), null)
})
