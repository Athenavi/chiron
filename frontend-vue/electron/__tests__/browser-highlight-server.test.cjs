'use strict'
/**
 * 高亮接收服务（P4）。
 *
 * 这个端点能往页面里注入脚本，等于一份执行能力。钉住四件事：
 *   1. 无 token / 错 token 一律 403，绝不落到 onHighlight；
 *   2. 只监听回环，端口由系统分配；
 *   3. 超大请求直接 413，不做无界缓冲；
 *   4. onHighlight 失败返回 200 + ok:false —— 高亮是旁路，不能把失败传染给调用方。
 */
const test = require('node:test')
const assert = require('node:assert')

const { startHighlightServer, MAX_BODY_BYTES } = require('../browser-highlight-server.cjs')

const TOKEN = 'test-token-abc'

async function withServer(fn, opts = {}) {
  const calls = []
  const svc = await startHighlightServer({
    token: TOKEN,
    onHighlight: async (req) => {
      calls.push(req)
      if (opts.throwOn) throw new Error('boom')
      return { painted: true }
    },
  })
  try {
    await fn(svc, calls)
  } finally {
    await svc.close()
  }
}

function post(url, body, { method = 'POST', path = '/highlight' } = {}) {
  // GET/HEAD 按规范不能带 body：不带的话 fetch 会直接抛，测不到服务端的状态码。
  const hasBody = method !== 'GET' && method !== 'HEAD'
  return fetch(`${url}${path}`, {
    method,
    ...(hasBody
      ? {
          headers: { 'content-type': 'application/json' },
          body: typeof body === 'string' ? body : JSON.stringify(body),
        }
      : {}),
  })
}

test('服务正常处理一次带 token 的高亮请求', async () => {
  await withServer(async (svc, calls) => {
    assert.match(svc.url, /^http:\/\/127\.0\.0\.1:\d+$/, '必须只绑回环')
    assert.ok(svc.port > 0, '端口应由系统分配')

    const res = await post(svc.url, { token: TOKEN, action: 'click', selector: '#go', label: '提交', seq: 2 })
    assert.equal(res.status, 200)
    const json = await res.json()
    assert.equal(json.ok, true)
    assert.equal(calls.length, 1)
    assert.deepEqual(calls[0], { action: 'click', selector: '#go', label: '提交', seq: 2 })
  })
})

test('token 不对返回 403，且不触发注入', async () => {
  await withServer(async (svc, calls) => {
    for (const token of ['', 'wrong', undefined]) {
      const res = await post(svc.url, { token, action: 'click' })
      assert.equal(res.status, 403, `token=${token} 应被拒`)
    }
    const missing = await post(svc.url, { action: 'click' })
    assert.equal(missing.status, 403)
    assert.equal(calls.length, 0, '被拒请求不得进入注入路径')
  })
})

test('非 POST / 路径不对 / 坏 JSON 都给出明确状态码', async () => {
  await withServer(async (svc, calls) => {
    assert.equal((await post(svc.url, {}, { method: 'GET' })).status, 405)
    assert.equal((await post(svc.url, { token: TOKEN, action: 'x' }, { path: '/other' })).status, 404)
    assert.equal((await post(svc.url, '{not json')).status, 400)
    assert.equal(calls.length, 0)
  })
})

test('超大请求体返回 413，不做无界缓冲', async () => {
  await withServer(async (svc, calls) => {
    const huge = 'x'.repeat(MAX_BODY_BYTES + 1024)
    const res = await post(svc.url, { token: TOKEN, action: 'click', label: huge })
    assert.equal(res.status, 413)
    assert.equal(calls.length, 0)
  })
})

test('注入回调抛错时仍是 200 + ok:false（旁路失败不外溢）', async () => {
  await withServer(
    async (svc) => {
      const res = await post(svc.url, { token: TOKEN, action: 'click', selector: '#a' })
      assert.equal(res.status, 200, '不能返回 5xx：调用方不该为画不上而重试')
      const json = await res.json()
      assert.equal(json.ok, false)
      assert.match(String(json.error), /boom/)
    },
    { throwOn: true },
  )
})

test('缺少 token 时拒绝启动（不开无鉴权的执行入口）', async () => {
  await assert.rejects(
    () => startHighlightServer({ onHighlight: async () => ({}) }),
    /需要 token/,
  )
})
