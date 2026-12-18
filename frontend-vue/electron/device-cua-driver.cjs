'use strict'
/**
 * 桌面控制（cua-driver）的本地 MCP 子进程代理。
 *
 * 远程模式下服务端引擎**不能**自己拉起 cua-driver：它驱动的是用户眼前的窗口与
 * 键鼠，在服务端执行等于操作错了机器。设备桥 `/ws/device-fs` 收到 `op: "cua"` 后
 * 由这里按需启动随桌面客户端分发的 `cua-driver mcp`，只暴露两条 MCP 入口
 * （tools/list / tools/call），请求/响应经 DataB64 透传。
 *
 * 生命周期：懒启动；首次使用前执行一次 `telemetry disable`（与 Python 本地模式
 * 同一隐私口径）；桥停止或应用退出时结束进程树。二进制只从随包资源或显式的
 * `CHIRON_CUA_DRIVER_BIN` 解析，不接受服务端指定路径。
 */
const fs = require('node:fs')
const path = require('node:path')
const {spawn} = require('node:child_process')
const {killProcessTree, killOptions} = require('./proc-tree.cjs')

const MCP_PROTOCOL_VERSION = '2025-06-18'
const DEFAULT_REQUEST_TIMEOUT_MS = 30000
const DEFAULT_TOOL_TIMEOUT_MS = 55000
const TELEMETRY_TIMEOUT_MS = 5000
const MAX_TOOL_LIST_PAGES = 50

function platformKey(platform = process.platform, arch = process.arch) {
    return `${platform}-${arch}`
}

function cuaBinaryName(platform = process.platform) {
    return platform === 'win32' ? 'cua-driver.exe' : 'cua-driver'
}

function resolveCuaDriverBinary({
                                    resourcesDir = '',
                                    env = process.env,
                                    platform = process.platform,
                                    arch = process.arch,
                                    existsSync = fs.existsSync,
                                } = {}) {
    const override = String((env && env.CHIRON_CUA_DRIVER_BIN) || '').trim()
    if (override && existsSync(override)) return override
    const root = String(resourcesDir || '').trim()
    if (!root) return ''
    const candidate = path.join(root, 'cua-driver', platformKey(platform, arch), cuaBinaryName(platform))
    return existsSync(candidate) ? candidate : ''
}

function createCuaDriverProxy({
                                  resourcesDir = '',
                                  log = () => {
                                  },
                                  env = process.env,
                                  resolveBinary = resolveCuaDriverBinary,
                                  spawnFn = spawn,
                                  requestTimeoutMs = DEFAULT_REQUEST_TIMEOUT_MS,
                                  toolTimeoutMs = DEFAULT_TOOL_TIMEOUT_MS,
                                  telemetryTimeoutMs = TELEMETRY_TIMEOUT_MS,
                              } = {}) {
    let child = null
    let ready = false
    let starting = null
    let buffer = ''
    let nextId = 1
    let generation = 0
    let telemetryPrepared = false
    const pending = new Map()

    function rejectAll(err) {
        for (const [id, entry] of pending) {
            clearTimeout(entry.timer)
            pending.delete(id)
            entry.reject(err)
        }
    }

    function onChildGone(proc, err) {
        if (child !== proc) return
        child = null
        ready = false
        buffer = ''
        rejectAll(err)
    }

    function writeLine(payload) {
        if (!child || !child.stdin || typeof child.stdin.write !== 'function') {
            throw new Error('cua-driver mcp process is not running')
        }
        child.stdin.write(`${JSON.stringify(payload)}\n`)
    }

    function onData(proc, chunk) {
        if (child !== proc) return
        buffer += String(chunk)
        let newline = buffer.indexOf('\n')
        while (newline >= 0) {
            const line = buffer.slice(0, newline).trim()
            buffer = buffer.slice(newline + 1)
            newline = buffer.indexOf('\n')
            if (!line) continue
            let msg
            try {
                msg = JSON.parse(line)
            } catch {
                log('warn', 'cua-driver mcp emitted non-JSON output; ignored')
                continue
            }
            if (!msg || msg.id == null) continue
            const entry = pending.get(msg.id)
            if (!entry) continue
            pending.delete(msg.id)
            clearTimeout(entry.timer)
            if (msg.error) {
                const err = new Error(String((msg.error && msg.error.message) || 'cua-driver MCP error'))
                err.code = msg.error.code
                entry.reject(err)
            } else {
                entry.resolve(msg.result && typeof msg.result === 'object' ? msg.result : {})
            }
        }
    }

    function attach(proc) {
        child = proc
        if (proc.stdout) {
            if (typeof proc.stdout.setEncoding === 'function') proc.stdout.setEncoding('utf8')
            proc.stdout.on('data', chunk => onData(proc, chunk))
        }
        if (proc.stderr) {
            proc.stderr.on('data', chunk => {
                const text = String(chunk).trim()
                if (text) log('debug', `cua-driver mcp: ${text.slice(0, 500)}`)
            })
        }
        if (proc.stdin && typeof proc.stdin.on === 'function') {
            proc.stdin.on('error', err => {
                log('warn', `cua-driver mcp stdin failed: ${(err && err.message) || err}`)
            })
        }
        proc.on('error', err => onChildGone(proc, err))
        proc.on('exit', (code, signal) => {
            if (child !== proc) return
            onChildGone(
                proc,
                new Error(`cua-driver exited (code=${code}, signal=${signal || ''})`),
            )
        })
    }

    function sendRpc(method, params, timeoutMs) {
        return new Promise((resolve, reject) => {
            const id = nextId++
            const timer = setTimeout(() => {
                pending.delete(id)
                reject(new Error(`cua-driver ${method} timed out after ${timeoutMs}ms`))
            }, Math.max(1, timeoutMs))
            pending.set(id, {resolve, reject, timer})
            try {
                writeLine({jsonrpc: '2.0', id, method, params: params || {}})
            } catch (err) {
                pending.delete(id)
                clearTimeout(timer)
                reject(err)
            }
        })
    }

    function disableTelemetry(bin) {
        if (telemetryPrepared) return Promise.resolve()
        telemetryPrepared = true
        return new Promise(resolve => {
            let settled = false
            let proc = null
            let timer = null
            const done = () => {
                if (settled) return
                settled = true
                if (timer) clearTimeout(timer)
                resolve()
            }
            try {
                proc = spawnFn(bin, ['telemetry', 'disable'], {
                    stdio: 'ignore',
                    windowsHide: true,
                    env,
                })
            } catch (err) {
                log('debug', `cua-driver telemetry disable failed: ${(err && err.message) || err}`)
                done()
                return
            }
            if (!proc || typeof proc.pid !== 'number') {
                done()
                return
            }
            timer = setTimeout(() => {
                try {
                    proc.kill()
                } catch {
                    /* ignore */
                }
                done()
            }, telemetryTimeoutMs)
            proc.on('exit', done)
            proc.on('error', done)
        })
    }

    async function start() {
        if (ready && child) return
        if (starting) return starting
        const gen = ++generation
        const run = (async () => {
            const bin = resolveBinary({resourcesDir, env})
            if (!bin) {
                throw new Error(
                    'cua-driver binary is not available on this desktop client; reinstall the desktop app',
                )
            }
            await disableTelemetry(bin)
            if (gen !== generation) throw new Error('cua-driver proxy stopped')
            let proc
            try {
                proc = spawnFn(bin, ['mcp'], {
                    stdio: ['pipe', 'pipe', 'pipe'],
                    windowsHide: true,
                    env,
                    ...killOptions(process.platform),
                })
            } catch (err) {
                throw new Error(`failed to start cua-driver mcp: ${(err && err.message) || err}`)
            }
            if (!proc || !proc.stdin || !proc.stdout) {
                throw new Error('failed to start cua-driver mcp: stdio unavailable')
            }
            attach(proc)
            try {
                await sendRpc(
                    'initialize',
                    {
                        protocolVersion: MCP_PROTOCOL_VERSION,
                        capabilities: {},
                        clientInfo: {name: 'chiron-desktop', version: '1.0.0'},
                    },
                    requestTimeoutMs,
                )
                if (gen !== generation) throw new Error('cua-driver proxy stopped')
                writeLine({jsonrpc: '2.0', method: 'notifications/initialized'})
                ready = true
            } catch (err) {
                if (child === proc) child = null
                ready = false
                try {
                    await killProcessTree(proc, {log})
                } catch {
                    /* ignore */
                }
                throw err
            }
        })()
        starting = run.finally(() => {
            if (starting === run) starting = null
        })
        return starting
    }

    async function listTools() {
        await start()
        const tools = []
        let cursor = ''
        for (let page = 0; page < MAX_TOOL_LIST_PAGES; page += 1) {
            const result = await sendRpc(
                'tools/list',
                cursor ? {cursor} : {},
                requestTimeoutMs,
            )
            if (Array.isArray(result.tools)) tools.push(...result.tools)
            cursor = typeof result.nextCursor === 'string' ? result.nextCursor : ''
            if (!cursor) break
        }
        return {tools}
    }

    async function callTool(name, args = {}) {
        await start()
        const result = await sendRpc(
            'tools/call',
            {name: String(name || ''), arguments: args && typeof args === 'object' ? args : {}},
            toolTimeoutMs,
        )
        return result
    }

    function stop() {
        generation += 1
        ready = false
        buffer = ''
        const proc = child
        child = null
        if (proc) {
            rejectAll(new Error('cua-driver proxy stopped'))
            void killProcessTree(proc, {log}).catch(() => {
            })
        } else {
            rejectAll(new Error('cua-driver proxy stopped'))
        }
    }

    return {start, listTools, callTool, stop}
}

function decodeCuaRequest(msg) {
    const raw = String((msg && msg.data_b64) || '')
    if (!raw) throw new Error('cua op requires data_b64')
    let parsed
    try {
        parsed = JSON.parse(Buffer.from(raw, 'base64').toString('utf8'))
    } catch {
        throw new Error('invalid cua op payload')
    }
    if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
        throw new Error('invalid cua op payload')
    }
    const method = String(parsed.method || '')
    if (method !== 'tools/list' && method !== 'tools/call') {
        throw new Error(`unsupported cua method: ${method || '(empty)'}`)
    }
    const params = parsed.params && typeof parsed.params === 'object' && !Array.isArray(parsed.params)
        ? parsed.params
        : {}
    return {method, params}
}

async function handleCuaMessage(msg, deps = {}) {
    const {method, params} = decodeCuaRequest(msg)
    let proxy = deps.proxy || null
    if (!proxy && typeof deps.getProxy === 'function') proxy = deps.getProxy()
    if (!proxy) throw new Error('cua-driver proxy is not configured')

    let result
    if (method === 'tools/list') {
        result = await proxy.listTools()
    } else {
        const name = String(params.name || '').trim()
        if (!name) throw new Error('cua tools/call requires params.name')
        const args = params.arguments
        if (args !== undefined && (args === null || typeof args !== 'object' || Array.isArray(args))) {
            throw new Error('cua tools/call params.arguments must be an object')
        }
        result = await proxy.callTool(name, args || {})
    }
    return {
        data_b64: Buffer.from(JSON.stringify(result || {}), 'utf8').toString('base64'),
    }
}

module.exports = {
    MCP_PROTOCOL_VERSION,
    platformKey,
    cuaBinaryName,
    resolveCuaDriverBinary,
    createCuaDriverProxy,
    decodeCuaRequest,
    handleCuaMessage,
}
