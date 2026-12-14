'use strict'
/**
 * 高亮接收通道（P4）：一个只绑回环的本地 HTTP 服务。
 *
 * ## 为什么是 HTTP 而不是 IPC
 *
 * 发起方是**引擎进程**（Python），不是渲染进程。Electron 的 IPC 只连自己的渲染
 * 进程，跨不到引擎，所以这里只能开一个本地端口。
 *
 * ## 为什么绑 127.0.0.1 + 随机端口 + token
 *
 * CDP 端点交出的是"能操作页面"，这个端点交出的是"能往页面里注入脚本"——后者同样
 * 是执行能力。三条一起用：
 *   - `127.0.0.1`：不对外监听；
 *   - 端口 0（系统分配）：不写死，避免与别的进程抢；
 *   - token：本机其它进程也能连回环口，token 是唯一的身份判据。
 *
 * ## 为什么高亮失败一定要吞掉
 *
 * 这个服务是"尽力而为"的旁路：它挂了、超时了、页面还没加载，agent 的操作都必须
 * 照常完成。所以 `dispatch` 返回 `{ok:false}` 而不是抛错，调用方也只记 debug。
 */

const http = require('node:http')

const { buildHighlightScript, validateHighlightRequest } = require('./browser-highlight.cjs')

/** 请求体上限：高亮请求很小（几个字符串），超过这个数直接断开。 */
const MAX_BODY_BYTES = 32 * 1024

/**
 * 创建高亮服务。
 *
 * @param {{ token: string, onHighlight: (request: object) => Promise<object>, port?: number, host?: string }} options
 * @returns {Promise<{ url: string, port: number, close: () => Promise<void>, token: string }>}
 */
function startHighlightServer(options = {}) {
  const token = String(options.token || '')
  const onHighlight = options.onHighlight
  if (!token) {
    // 没有 token 就等于开一个无鉴权的脚本执行入口，宁可不启动。
    return Promise.reject(new Error('高亮服务需要 token'))
  }
  if (typeof onHighlight !== 'function') {
    return Promise.reject(new Error('高亮服务需要 onHighlight 回调'))
  }

  const host = String(options.host || '127.0.0.1')

  const server = http.createServer((req, res) => {
    const reply = (status, payload) => {
      const body = JSON.stringify(payload)
      res.writeHead(status, {
        'content-type': 'application/json; charset=utf-8',
        'content-length': Buffer.byteLength(body),
        // 本地口仍然显式禁缓存：避免中间层把一次注入的结果复用给下一步。
        'cache-control': 'no-store',
      })
      res.end(body)
    }

    if (req.method !== 'POST') {
      reply(405, { ok: false, error: 'method-not-allowed' })
      return
    }
    if (req.url !== '/highlight') {
      reply(404, { ok: false, error: 'not-found' })
      return
    }

    let size = 0
    const chunks = []
    req.on('data', (chunk) => {
      size += chunk.length
      if (size > MAX_BODY_BYTES) {
        // 不缓冲超大请求：直接断开，避免被本机进程用内存拖垮主进程。
        reply(413, { ok: false, error: 'too-large' })
        req.destroy()
        return
      }
      chunks.push(chunk)
    })
    req.on('end', () => {
      if (size > MAX_BODY_BYTES) return
      let body = null
      try {
        body = JSON.parse(Buffer.concat(chunks).toString('utf8') || '{}')
      } catch {
        reply(400, { ok: false, error: 'bad-json' })
        return
      }
      const check = validateHighlightRequest(body, token)
      if (!check.ok) {
        reply(403, { ok: false, error: check.reason })
        return
      }
      // 回调里的错误一律转成 200 + ok:false：调用方（引擎）不该因为"画不上"而重试或报错。
      Promise.resolve()
        .then(() => onHighlight(check.request))
        .then((result) => reply(200, { ok: true, result: result || null }))
        .catch((err) => reply(200, { ok: false, error: String((err && err.message) || err) }))
    })
    req.on('error', () => {
      // 连接被对端断开：没有可回复的对象了。
    })
  })

  return new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(Number.isInteger(options.port) ? options.port : 0, host, () => {
      const addr = server.address()
      const port = addr && typeof addr === 'object' ? addr.port : 0
      resolve({
        url: `http://${host}:${port}`,
        port,
        token,
        close: () =>
          new Promise((done) => {
            server.close(() => done())
            // close 只停新连接；已存在的 keep-alive 连接要主动断，否则进程退不干净。
            server.closeAllConnections?.()
          }),
      })
    })
  })
}

module.exports = { startHighlightServer, MAX_BODY_BYTES, buildHighlightScript }
