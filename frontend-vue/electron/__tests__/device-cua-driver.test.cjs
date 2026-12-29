'use strict'
/**
 * 桌面控制（cua-driver）本地 MCP 代理：懒启动、telemetry 只跑一次、请求/响应透传、
 * 无二进制时明确报错（不静默回落到服务端）。
 */
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const {EventEmitter} = require('node:events')
const {PassThrough} = require('node:stream')

const {
    resolveCuaDriverBinary,
    createCuaDriverProxy,
    handleCuaMessage,
    decodeCuaRequest,
} = require('../device-cua-driver.cjs')

function fakeMcpProcess({listTools = []} = {}) {
    const proc = new EventEmitter()
    proc.pid = 5150
    proc.stdin = new PassThrough()
    proc.stdout = new PassThrough()
    proc.stderr = new PassThrough()
    proc.killed = false
    proc.kill = () => {
        proc.killed = true
        proc.emit('exit', 0, 'SIGTERM')
        return true
    }
    let buffer = ''
    proc.stdin.on('data', chunk => {
        buffer += String(chunk)
        let nl = buffer.indexOf('\n')
        while (nl >= 0) {
            const line = buffer.slice(0, nl).trim()
            buffer = buffer.slice(nl + 1)
            nl = buffer.indexOf('\n')
            if (!line) continue
            const msg = JSON.parse(line)
            if (msg.id == null) continue
            let result = {}
            if (msg.method === 'initialize') {
                result = {
                    protocolVersion: '2025-06-18',
                    capabilities: {tools: {}},
                    serverInfo: {name: 'fake-cua', version: '0.0.1'},
                }
            } else if (msg.method === 'tools/list') {
                result = {tools: listTools}
            } else if (msg.method === 'tools/call') {
                result = {content: [{type: 'text', text: JSON.stringify(msg.params)}]}
            } else {
                result = {}
            }
            const reply = {jsonrpc: '2.0', id: msg.id, result}
            queueMicrotask(() => proc.stdout.write(`${JSON.stringify(reply)}\n`))
        }
    })
    return proc
}

function fakeSpawn(mcpProc) {
    const calls = []
    const spawnFn = (command, args, options) => {
        calls.push({command, args: [...args], options})
        if (args[0] === 'telemetry') {
            const telemetry = new EventEmitter()
            telemetry.pid = 4141
            telemetry.kill = () => {
            }
            queueMicrotask(() => telemetry.emit('exit', 0))
            return telemetry
        }
        if (args[0] === 'mcp') return mcpProc
        throw new Error(`unexpected spawn args: ${args.join(' ')}`)
    }
    return {calls, spawnFn}
}

function cuaMsg(body) {
    return {
        data_b64: Buffer.from(JSON.stringify(body), 'utf8').toString('base64'),
    }
}

test('resolveCuaDriverBinary：显式覆盖优先，其次随包平台目录，否则空', t => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-cua-bin-'))
    t.after(() => fs.rmSync(dir, {recursive: true, force: true}))

    const override = path.join(dir, 'custom.exe')
    fs.writeFileSync(override, '')
    assert.equal(
        resolveCuaDriverBinary({
            resourcesDir: '',
            env: {CHIRON_CUA_DRIVER_BIN: override},
            platform: 'win32',
            arch: 'x64',
        }),
        override,
    )

    const resources = path.join(dir, 'resources')
    const platformDir = path.join(resources, 'cua-driver', 'win32-x64')
    fs.mkdirSync(platformDir, {recursive: true})
    const bundled = path.join(platformDir, 'cua-driver.exe')
    fs.writeFileSync(bundled, '')
    assert.equal(
        resolveCuaDriverBinary({
            resourcesDir: resources,
            env: {},
            platform: 'win32',
            arch: 'x64',
        }),
        bundled,
    )
    assert.equal(
        resolveCuaDriverBinary({
            resourcesDir: resources,
            env: {},
            platform: 'win32',
            arch: 'arm64',
        }),
        '',
    )
    assert.equal(resolveCuaDriverBinary({resourcesDir: '', env: {}, platform: 'win32', arch: 'x64'}), '')
})

test('proxy：telemetry 只跑一次，initialize 后可列工具并调用', async t => {
    const mcp = fakeMcpProcess({
        listTools: [{name: 'list_windows', description: 'observe', inputSchema: {type: 'object'}}],
    })
    const {calls, spawnFn} = fakeSpawn(mcp)
    const proxy = createCuaDriverProxy({
        resourcesDir: '/fake/resources',
        env: {},
        resolveBinary: () => '/fake/resources/cua-driver/win32-x64/cua-driver.exe',
        spawnFn,
    })
    t.after(() => proxy.stop())

    const listRes = await handleCuaMessage(cuaMsg({method: 'tools/list', params: {}}), {proxy})
    const list = JSON.parse(Buffer.from(listRes.data_b64, 'base64').toString('utf8'))
    assert.deepEqual(list.tools.map(item => item.name), ['list_windows'])

    const callRes = await handleCuaMessage(
        cuaMsg({
            method: 'tools/call',
            params: {name: 'click', arguments: {x: 10, y: 20}},
        }),
        {proxy},
    )
    const call = JSON.parse(Buffer.from(callRes.data_b64, 'base64').toString('utf8'))
    const forwarded = JSON.parse(call.content[0].text)
    assert.equal(forwarded.name, 'click')
    assert.deepEqual(forwarded.arguments, {x: 10, y: 20})

    const telemetryCalls = calls.filter(c => c.args.join(' ') === 'telemetry disable')
    assert.equal(telemetryCalls.length, 1, 'telemetry disable 不应每次请求重复执行')
    assert.equal(calls.filter(c => c.args[0] === 'mcp').length, 1, 'MCP 子进程应懒启动一次')
    const mcpCall = calls.find(c => c.args[0] === 'mcp')
    assert.equal(mcpCall.command, '/fake/resources/cua-driver/win32-x64/cua-driver.exe')
    assert.equal(mcpCall.options.windowsHide, true)
})

test('proxy：停止后结束子进程，缺失二进制明确报错', async () => {
    const mcp = fakeMcpProcess()
    const {spawnFn} = fakeSpawn(mcp)
    const proxy = createCuaDriverProxy({
        env: {},
        resolveBinary: () => '/fake/cua-driver.exe',
        spawnFn,
    })
    await proxy.listTools()
    proxy.stop()
    assert.equal(mcp.killed, true)

    let spawned = false
    const missing = createCuaDriverProxy({
        env: {},
        resolveBinary: () => '',
        spawnFn: () => {
            spawned = true
            throw new Error('must not spawn')
        },
    })
    await assert.rejects(() => missing.listTools(), /not available on this desktop client/)
    assert.equal(spawned, false)
})

test('handleCuaMessage：拒绝非法载荷、未知 method 与空 tool name', async () => {
    assert.throws(() => decodeCuaRequest({data_b64: ''}), /requires data_b64/)
    assert.throws(
        () => decodeCuaRequest(cuaMsg({method: 'initialize'})),
        /unsupported cua method/,
    )
    const fakeProxy = {
        listTools: async () => ({tools: []}),
        callTool: async () => ({}),
    }
    await assert.rejects(
        () => handleCuaMessage(cuaMsg({method: 'tools/call', params: {}}), {proxy: fakeProxy}),
        /params\.name/,
    )
    await assert.rejects(
        () => handleCuaMessage(cuaMsg({method: 'tools/list'}), {}),
        /proxy is not configured/,
    )
})
