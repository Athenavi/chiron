'use strict'
/**
 * 把内嵌视图的 CDP 端点交给引擎（P4 的一半，P3 的落地前提）。
 *
 * ## 为什么必须在 `app.whenReady()` 之前设定
 *
 * `remote-debugging-port` 是 Chromium 的**命令行开关**，只在进程启动时读一次。
 * 等到有了窗口再 appendSwitch 是无效的（不报错，静默不生效），届时引擎连不上、
 * 浏览器退化成 headless —— 用户看到的是"面板一直是空白的"。
 *
 * ## 为什么用端口 0 + DevToolsActivePort，而不是写死一个端口
 *
 * 写死端口有两个硬问题：与用户机器上别的调试实例冲突（Chromium 直接不监听），
 * 以及多开时会串到别人的浏览器上。端口 0 让 Chromium 自己挑，实际端口写进
 * `userData/DevToolsActivePort` 的第一行 —— 文件方式是我们**唯一**能确认
 * "这个端点属于本次进程"的证据。
 */

const fs = require('node:fs')
const path = require('node:path')

/** DevToolsActivePort 的文件名（Chromium 固定行为）。 */
const ACTIVE_PORT_FILE = 'DevToolsActivePort'

/**
 * 在 `app.whenReady()` 之前调用。
 *
 * 只绑回环：CDP 端点等于"能操作这个浏览器里的一切页面"，包括主界面本身。
 *
 * @param {{ commandLine: { appendSwitch: (k: string, v?: string) => void } }} app
 * @param {{ enabled?: boolean }} [options]
 * @returns {boolean} 是否真的开了开关（关掉时返回 false，便于测试与排查）
 */
function enableCdp(app, options = {}) {
  if (options.enabled === false) return false
  const append = app && app.commandLine && app.commandLine.appendSwitch
  if (typeof append !== 'function') return false
  append.call(app.commandLine, 'remote-debugging-address', '127.0.0.1')
  // '0' = 由 Chromium 分配空闲端口，实际值稍后从 DevToolsActivePort 读。
  append.call(app.commandLine, 'remote-debugging-port', '0')
  return true
}

/**
 * 解析 DevToolsActivePort 的内容 → CDP HTTP 端点。
 *
 * 文件格式（Chromium 固定）：第一行是端口，第二行是浏览器级 WebSocket 路径。
 * 只取端口；Playwright 的 `connect_over_cdp` 会自己去拿 ws 地址。
 *
 * 端口非法（空文件、写了一半、越界）时返回 null 而不是抛：调用方据此降级，
 * 而"端点还没写好"在启动早期是正常状态。
 */
function parseActivePort(content) {
  const text = String(content ?? '')
  const firstLine = text.split(/\r?\n/, 1)[0].trim()
  if (!firstLine) return null
  const port = Number(firstLine)
  if (!Number.isInteger(port) || port <= 0 || port > 65535) return null
  return `http://127.0.0.1:${port}`
}

/**
 * 读端点，带重试。
 *
 * 启动早期文件可能还不存在或只有半行 —— 这是常态，不是错误。轮询到超时仍未就绪
 * 才返回 null，由调用方降级到 headless 浏览器。
 *
 * @param {{ userDataDir: string, timeoutMs?: number, intervalMs?: number, readFile?: Function, sleep?: Function }} options
 */
async function readCdpEndpoint(options = {}) {
  const userDataDir = String(options.userDataDir || '')
  if (!userDataDir) return null
  const target = path.join(userDataDir, ACTIVE_PORT_FILE)
  const timeoutMs = Number.isFinite(Number(options.timeoutMs)) ? Number(options.timeoutMs) : 5000
  const intervalMs = Number.isFinite(Number(options.intervalMs)) ? Number(options.intervalMs) : 100
  const readFile = options.readFile || ((p) => fs.promises.readFile(p, 'utf8'))
  const sleep =
    options.sleep || ((ms) => new Promise((resolve) => setTimeout(resolve, ms)))

  const deadline = Date.now() + timeoutMs
  for (;;) {
    try {
      const endpoint = parseActivePort(await readFile(target))
      if (endpoint) return endpoint
    } catch {
      // 文件还没写出来：继续等
    }
    if (Date.now() >= deadline) return null
    await sleep(intervalMs)
  }
}

module.exports = {
  ACTIVE_PORT_FILE,
  enableCdp,
  parseActivePort,
  readCdpEndpoint,
}
