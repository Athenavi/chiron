'use strict'
/**
 * 本地组件控制面测试（Electron 主进程侧，不启动 Electron）。
 *
 * 覆盖：
 *   - 组件列表快照（service 来自 local-stack、package 来自 desktop-local 守护进程）
 *   - 服务启停/重启、失败原因透传与事件记录
 *   - 配置 schema 校验、持久化、重启提示与环境变量映射
 *   - 可安装组件（pageindex / langextract）经守护进程的 install/start/stop/uninstall
 *   - 非预期退出的有限自愈：重启成功、耗尽后给出原因、重置后恢复
 *   - loopback 控制通道的 Bearer 鉴权、路由与错误状态码
 *   - 网关/引擎 env 注入边界（控制 token 只给网关、MCP Broker 地址给引擎）
 *   - 守护进程 stdio JSON-RPC 客户端
 *   - main.cjs / local-stack.cjs 接线静态契约
 */
const test = require('node:test')
const assert = require('node:assert/strict')
const {EventEmitter} = require('node:events')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')

const controlModule = require('../component-control.cjs')
const stack = require('../local-stack.cjs')

const {createComponentControl, startControlServer, createDaemonClient, ControlError} = controlModule

const VALID_SECRET = 'component-control-test-secret-0123456789abcdef'

function tempDir(t) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-component-control-'))
    t.after(() => {
        try {
            fs.rmSync(dir, {recursive: true, force: true})
        } catch {
            /* ignore */
        }
    })
    return dir
}

function createFakeStack(initial = {}) {
    const state = {
        snapshots: {
            'knowledge-service': {
                id: 'knowledge-service',
                running: false,
                installed: true,
                port: 8100,
                pid: null,
                baseUrl: '',
                lastError: null,
            },
            xerj: {id: 'xerj', running: false, installed: true, port: 9200, pid: null, baseUrl: '', lastError: null},
            'mcp-broker': {
                id: 'mcp-broker',
                running: false,
                installed: true,
                port: 8111,
                pid: null,
                baseUrl: '',
                lastError: null,
            },
            ...initial,
        },
        calls: [],
        exitHandler: null,
        failStart: null,
    }
    return {
        state,
        managedComponentSnapshot(id) {
            return state.snapshots[id] ? {...state.snapshots[id]} : null
        },
        async startManagedComponent(id, opts) {
            state.calls.push({fn: 'start', id, opts})
            if (state.failStartFor && state.failStartFor[id]) return {ok: false, ...state.failStartFor[id]}
            if (state.failStart) return {ok: false, ...state.failStart}
            const current = state.snapshots[id] || {id, port: 0}
            state.snapshots[id] = {...current, running: true, pid: 1234}
            return {ok: true, port: current.port || 0}
        },
        async stopManagedComponent(id) {
            state.calls.push({fn: 'stop', id})
            const current = state.snapshots[id] || {id, port: 0}
            state.snapshots[id] = {...current, running: false, pid: null}
            return {ok: true, stopped: true}
        },
        async restartManagedComponent(id, opts) {
            state.calls.push({fn: 'restart', id, opts})
            const current = state.snapshots[id] || {id, port: 0}
            state.snapshots[id] = {...current, running: true, pid: 4321}
            return {ok: true, port: current.port || 0}
        },
        setComponentExitHandler(fn) {
            state.exitHandler = fn
        },
    }
}

function createFakeDaemon() {
    const calls = []
    const packages = new Map()
    const fake = {
        calls,
        packages,
        failWith: null,
        async request(method, params = {}) {
            calls.push({method, params})
            if (fake.failWith) {
                const failure = fake.failWith
                fake.failWith = null
                throw failure
            }
            const name = params.name
            if (method === 'list') return {components: Array.from(packages.values())}
            if (method === 'install') {
                packages.set(name, {
                    name,
                    version: '0.1.0',
                    installed: true,
                    running: false,
                    baseUrl: '',
                    pid: null,
                    restarts: 0,
                    supervisionGaveUp: '',
                })
                return {name, installed: true}
            }
            if (method === 'start') {
                const current = packages.get(name)
                if (!current) {
                    const err = new Error(`组件 ${name} 未安装`)
                    err.code = 'not_installed'
                    throw err
                }
                current.running = true
                current.pid = 999
                current.baseUrl = 'http://127.0.0.1:8123'
                return {name, running: true}
            }
            if (method === 'stop') {
                const current = packages.get(name)
                if (current) {
                    current.running = false
                    current.pid = null
                }
                return {stopped: true}
            }
            if (method === 'remove') {
                packages.delete(name)
                return {removed: true}
            }
            throw new Error(`unknown daemon method: ${method}`)
        },
        close() {
        },
    }
    return fake
}

async function waitFor(predicate, timeoutMs = 500) {
    const deadline = Date.now() + timeoutMs
    while (Date.now() < deadline) {
        if (predicate()) return true
        await new Promise(resolve => setTimeout(resolve, 5))
    }
    return predicate()
}

test('组件列表：5 个组件、服务快照映射与 package 状态', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack({
        'knowledge-service': {
            id: 'knowledge-service',
            running: true,
            installed: true,
            port: 8123,
            pid: 77,
            baseUrl: 'http://127.0.0.1:8123',
            lastError: null,
        },
    })
    const daemon = createFakeDaemon()
    daemon.packages.set('pageindex', {
        name: 'pageindex',
        version: '0.4.4',
        installed: true,
        running: false,
        baseUrl: '',
        pid: null,
        restarts: 0,
        supervisionGaveUp: '',
    })
    const control = createComponentControl({stack: fakeStack, dataDir, daemon})
    t.after(() => control.close())

    const result = await control.list()
    assert.equal(result.managedBy, 'local-controller')
    assert.deepEqual(
        result.components.map(item => item.id),
        ['knowledge-service', 'xerj', 'mcp-broker', 'pageindex', 'langextract'],
    )
    const byId = new Map(result.components.map(item => [item.id, item]))
    assert.equal(byId.get('knowledge-service').state, 'running')
    assert.equal(byId.get('knowledge-service').port, 8123)
    assert.equal(byId.get('knowledge-service').pid, 77)
    assert.equal(byId.get('xerj').state, 'stopped')
    assert.equal(byId.get('xerj').desiredState, 'running')
    assert.equal(byId.get('pageindex').state, 'stopped')
    assert.equal(byId.get('pageindex').installed, true)
    assert.equal(byId.get('pageindex').desiredState, 'stopped')
    assert.equal(byId.get('langextract').state, 'not_installed')
    for (const item of result.components) {
        assert.equal(item.managedBy, 'local-controller')
        assert.ok(Array.isArray(item.actions))
        assert.ok(Array.isArray(item.configSchema))
    }

    // 没有守护进程时 package 组件应明确报 daemon 不可用，而不是假装未安装。
    const noDaemon = createComponentControl({stack: fakeStack, dataDir: tempDir(t)})
    t.after(() => noDaemon.close())
    const result2 = await noDaemon.list()
    const pkg = result2.components.find(item => item.id === 'pageindex')
    assert.equal(pkg.state, 'not_installed')
    assert.equal(pkg.lastError.code, 'component_daemon_unavailable')
})

test('服务操作：start/stop/restart 调用执行器、持久化 desired、失败给原因', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack()
    const control = createComponentControl({stack: fakeStack, dataDir})
    t.after(() => control.close())

    let res = await control.act('xerj', 'start', {})
    assert.equal(res.component.state, 'running')
    assert.equal(fakeStack.state.calls.at(-1).fn, 'start')
    assert.equal(fakeStack.state.calls.at(-1).id, 'xerj')
    const stateFile = path.join(dataDir, 'components', 'state.json')
    assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).desired.xerj, 'running')

    res = await control.act('xerj', 'stop', {})
    assert.equal(res.component.state, 'stopped')
    assert.equal(res.component.desiredState, 'stopped')
    assert.equal(fakeStack.state.calls.at(-1).fn, 'stop')
    assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).desired.xerj, 'stopped')

    res = await control.act('xerj', 'restart', {})
    assert.equal(res.component.state, 'running')
    assert.equal(fakeStack.state.calls.at(-1).fn, 'restart')
    assert.equal(JSON.parse(fs.readFileSync(stateFile, 'utf8')).desired.xerj, 'running')

    // 启动失败：真实原因透传，状态与事件留存，不假装成功。
    // 场景前提：进程确实不在运行（真实栈里快照由退出记录推出；fake 需同步）。
    fakeStack.state.snapshots.xerj = {...fakeStack.state.snapshots.xerj, running: false, pid: null}
    fakeStack.state.failStart = {reason: 'port-occupied', message: '端口 9200 已被其它程序占用'}
    await assert.rejects(
        () => control.act('xerj', 'start', {}),
        err => {
            assert.ok(err instanceof ControlError)
            assert.equal(err.code, 'port_occupied')
            assert.equal(err.status, 409)
            assert.match(err.message, /9200/)
            assert.ok(err.hint)
            assert.equal(err.retryable, false)
            return true
        },
    )
    let list = await control.list()
    let xerj = list.components.find(item => item.id === 'xerj')
    assert.equal(xerj.state, 'error')
    assert.equal(xerj.lastError.code, 'port_occupied')
    assert.ok(control.events(0).some(event => event.type === 'started-failed' && event.componentId === 'xerj'))

    fakeStack.state.failStart = null
    res = await control.act('xerj', 'start', {})
    assert.equal(res.component.state, 'running')
    assert.equal(res.component.lastError, null)
    assert.ok(control.events(0).some(event => event.type === 'started' && event.componentId === 'xerj'))

    await assert.rejects(() => control.act('nope', 'start', {}), err => err.code === 'unknown_component' && err.status === 404)
    await assert.rejects(
        () => control.act('xerj', 'install', {}),
        err => err.code === 'action_not_supported' && err.status === 400,
    )
})

test('配置：schema 校验、持久化、重启提示与 env 映射', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack()
    const control = createComponentControl({stack: fakeStack, dataDir})
    t.after(() => control.close())

    const initial = control.getConfig('knowledge-service')
    assert.equal(initial.config.summaryConcurrency, 4)
    assert.equal(initial.schema[0].key, 'summaryConcurrency')
    assert.equal(initial.schema[0].env, 'KNOWLEDGE_SUMMARY_CONCURRENCY')

    const saved = control.setConfig('mcp-broker', {maxClients: 256})
    assert.equal(saved.config.maxClients, 256)
    assert.equal(saved.restartNeeded, true)
    assert.ok(fs.existsSync(path.join(dataDir, 'components', 'config.json')))
    assert.deepEqual(control.componentEnvMap()['mcp-broker'], {MCP_BROKER_MAX_CLIENTS: '256'})
    assert.deepEqual(control.componentEnvMap()['knowledge-service'], {KNOWLEDGE_SUMMARY_CONCURRENCY: '4'})

    for (const bad of [{maxClients: 0}, {maxClients: 'abc'}, {maxClients: 999999}, {unknown: 1}]) {
        assert.throws(
            () => control.setConfig('mcp-broker', bad),
            err => err instanceof ControlError && err.code === 'invalid_config' && err.status === 400,
        )
    }
    assert.throws(
        () => control.setConfig('nope', {x: 1}),
        err => err instanceof ControlError && err.code === 'unknown_component' && err.status === 404,
    )

    // 重启后 restartNeeded 清零，配置在重建 controller 后仍保留。
    await control.act('mcp-broker', 'restart', {})
    assert.equal(control.getConfig('mcp-broker').restartNeeded, false)

    const reopened = createComponentControl({stack: fakeStack, dataDir})
    t.after(() => reopened.close())
    assert.equal(reopened.getConfig('mcp-broker').config.maxClients, 256)
    assert.equal(reopened.getConfig('mcp-broker').restartNeeded, false)
})

test('desired 持久化：用户停止的组件与启动意图跨 controller 重建保留', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack()
    const control = createComponentControl({stack: fakeStack, dataDir})
    await control.act('xerj', 'stop', {})
    const desired = control.componentDesired()
    assert.equal(desired.xerj, 'stopped')
    assert.equal(desired.knowledge, undefined)
    assert.equal(desired['knowledge-service'], 'running')
    assert.equal(desired.pageindex, 'stopped')

    const reopened = createComponentControl({stack: fakeStack, dataDir})
    t.after(() => reopened.close())
    t.after(() => control.close())
    const list = await reopened.list()
    const xerj = list.components.find(item => item.id === 'xerj')
    assert.equal(xerj.desiredState, 'stopped')
    assert.equal(reopened.componentDesired().xerj, 'stopped')
})

test('包组件：通过守护进程 install/start/stop/restart/uninstall 与失败透传', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack()
    const daemon = createFakeDaemon()
    const control = createComponentControl({stack: fakeStack, dataDir, daemon})
    t.after(() => control.close())

    let res = await control.act('pageindex', 'install', {})
    assert.equal(res.component.installed, true)
    assert.equal(res.component.state, 'stopped')
    assert.ok(daemon.calls.some(call => call.method === 'install' && call.params.name === 'pageindex'))

    res = await control.act('pageindex', 'start', {})
    assert.equal(res.component.state, 'running')
    assert.equal(res.component.port, 8123)
    assert.equal(res.component.pid, 999)
    assert.equal(res.component.desiredState, 'running')

    res = await control.act('pageindex', 'restart', {})
    assert.equal(res.component.state, 'running')
    assert.deepEqual(
        daemon.calls
            .map(call => call.method)
            .filter(method => method !== 'list')
            .slice(-2),
        ['stop', 'start'],
    )

    res = await control.act('pageindex', 'stop', {})
    assert.equal(res.component.state, 'stopped')
    assert.equal(res.component.desiredState, 'stopped')

    // 失败透传：错误码/状态码/事件都保留。
    const failure = new ControlError('source_unconfigured', '未配置组件源（CHIRON_COMPONENT_BASE_URL）', {
        status: 409,
        retryable: false,
    })
    daemon.failWith = failure
    await assert.rejects(
        () => control.act('pageindex', 'install', {}),
        err => err.code === 'source_unconfigured' && err.status === 409 && err.retryable === false,
    )
    const list = await control.list()
    const pkg = list.components.find(item => item.id === 'pageindex')
    assert.equal(pkg.lastError.code, 'source_unconfigured')
    assert.equal(pkg.state, 'stopped')
    assert.ok(control.events(0).some(event => event.type === 'installed-failed'))

    res = await control.act('pageindex', 'uninstall', {})
    assert.equal(res.component.installed, false)
    assert.equal(res.component.state, 'not_installed')
    assert.equal(
        daemon.calls
            .map(call => call.method)
            .filter(method => method !== 'list')
            .at(-1),
        'remove',
    )

    const noDaemon = createComponentControl({stack: fakeStack, dataDir: tempDir(t)})
    t.after(() => noDaemon.close())
    await assert.rejects(
        () => noDaemon.act('pageindex', 'install', {}),
        err => err.code === 'component_daemon_unavailable' && err.status === 503,
    )
})

test('自愈：非预期退出按退避重启，耗尽后给出原因并支持重置', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack({
        xerj: {
            id: 'xerj',
            running: true,
            installed: true,
            port: 9200,
            pid: 500,
            baseUrl: 'http://127.0.0.1:9200',
            lastError: null
        },
    })
    const control = createComponentControl({
        stack: fakeStack,
        dataDir,
        supervisorOptions: {
            backoffMs: [1, 1, 1],
            maxRestarts: 1,
            stableMs: 60_000,
            crashWindowMs: 60_000,
            maxCrashesInWindow: 5,
        },
    })
    t.after(() => control.close())
    assert.equal(typeof fakeStack.state.exitHandler, 'function')

    const simulateExit = info => {
        // 进程退出后快照应是 running:false（真实栈由 exited 标记推出）。
        fakeStack.state.snapshots.xerj = {...fakeStack.state.snapshots.xerj, running: false, pid: null}
        fakeStack.state.exitHandler('xerj', info)
    }

    // 第一次崩溃：预算内自动重启成功。
    simulateExit({exitCode: 1, stderrTail: 'boom'})
    assert.ok(await waitFor(() => control.events(0).some(event => event.type === 'self-heal-restarted')))
    let list = await control.list()
    let xerj = list.components.find(item => item.id === 'xerj')
    assert.equal(xerj.state, 'running')
    assert.equal(xerj.lastError, null)
    assert.equal(xerj.selfHeal.restarts, 1)
    assert.ok(control.events(0).some(event => event.type === 'process-exited' && event.componentId === 'xerj'))

    // 第二次崩溃且重启失败 → 预算耗尽，进入 gave_up 并保留原因。
    fakeStack.state.failStart = {reason: 'spawn-failed', message: 'cannot spawn xerj'}
    simulateExit({exitCode: 1, stderrTail: 'boom again'})
    assert.ok(await waitFor(() => control.events(0).some(event => event.type === 'self-heal-gave-up')))
    list = await control.list()
    xerj = list.components.find(item => item.id === 'xerj')
    assert.equal(xerj.state, 'gave_up')
    assert.equal(xerj.selfHeal.gaveUp, true)
    assert.ok(xerj.selfHeal.reason.includes('自愈'))
    assert.equal(xerj.lastError.code, 'gave_up')

    // 修复后重置自愈预算 → 恢复运行。
    fakeStack.state.failStart = null
    const res = await control.act('xerj', 'self-heal-reset', {})
    assert.equal(res.component.state, 'running')
    assert.equal(res.component.selfHeal.gaveUp, false)
    assert.equal(res.component.lastError, null)

    // 主动停止后发生的退出不应触发自愈。
    await control.act('xerj', 'stop', {})
    const callsBefore = fakeStack.state.calls.length
    simulateExit({exitCode: 0, stderrTail: ''})
    await new Promise(resolve => setTimeout(resolve, 20))
    assert.equal(fakeStack.state.calls.length, callsBefore)
})

test('控制通道 HTTP：Bearer 鉴权、路由、错误状态码', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack()
    const daemon = createFakeDaemon()
    const control = createComponentControl({stack: fakeStack, dataDir, daemon})
    t.after(() => control.close())
    const channel = await startControlServer(control, {token: 'unit-test-token'})
    t.after(() => channel.close())
    const authHeaders = {Authorization: 'Bearer unit-test-token'}

    let res = await fetch(`${channel.url}/components`)
    assert.equal(res.status, 401)
    assert.equal((await res.json()).error.code, 'unauthorized')

    res = await fetch(`${channel.url}/components`, {headers: authHeaders})
    assert.equal(res.status, 200)
    const listed = await res.json()
    assert.equal(listed.managedBy, 'local-controller')
    assert.equal(listed.components.length, 5)

    res = await fetch(`${channel.url}/components/xerj/start`, {
        method: 'POST',
        headers: {...authHeaders, 'Content-Type': 'application/json'},
        body: JSON.stringify({}),
    })
    assert.equal(res.status, 200)
    assert.equal((await res.json()).component.state, 'running')

    res = await fetch(`${channel.url}/components/xerj/exec`, {
        method: 'POST',
        headers: authHeaders,
        body: '{}',
    })
    assert.equal(res.status, 400)
    assert.equal((await res.json()).error.code, 'action_not_supported')

    res = await fetch(`${channel.url}/components/nope/start`, {method: 'POST', headers: authHeaders, body: '{}'})
    assert.equal(res.status, 404)
    assert.equal((await res.json()).error.code, 'unknown_component')

    res = await fetch(`${channel.url}/components/mcp-broker/config`, {
        method: 'PUT',
        headers: {...authHeaders, 'Content-Type': 'application/json'},
        body: JSON.stringify({maxClients: 512}),
    })
    assert.equal(res.status, 200)
    const cfg = await res.json()
    assert.equal(cfg.config.maxClients, 512)
    assert.equal(cfg.restartNeeded, true)

    res = await fetch(`${channel.url}/components/mcp-broker/config`, {
        method: 'PUT',
        headers: authHeaders,
        body: JSON.stringify({maxClients: -1}),
    })
    assert.equal(res.status, 400)
    assert.equal((await res.json()).error.code, 'invalid_config')

    res = await fetch(`${channel.url}/components/mcp-broker/config`, {
        method: 'PUT',
        headers: authHeaders,
        body: '{',
    })
    assert.equal(res.status, 400)
    assert.equal((await res.json()).error.code, 'invalid_request')

    res = await fetch(`${channel.url}/components/xerj/logs?tail=2`, {headers: authHeaders})
    assert.equal(res.status, 200)
    const logs = await res.json()
    assert.ok(Array.isArray(logs.lines))
    assert.ok(logs.lines.length <= 2)

    res = await fetch(`${channel.url}/events`, {headers: authHeaders})
    assert.equal(res.status, 200)
    const eventsBody = await res.json()
    assert.ok(Array.isArray(eventsBody.events))
    assert.ok(eventsBody.events.length > 0)

    res = await fetch(`${channel.url}/unknown`, {headers: authHeaders})
    assert.equal(res.status, 404)
})

test('控制通道 env 注入边界：网关有控制 token，引擎只有 MCP Broker 地址', () => {
    const dataDir = tempDir({after: fn => fn()})
    const info = {pgDsn: 'postgresql://u@127.0.0.1:5432/c', redisAddr: '127.0.0.1:6379'}
    const control = {url: 'http://127.0.0.1:54321', token: 'secret-token'}
    // 桌面本地网关默认允许依赖降级：Redis 不可用时继续运行；PostgreSQL 不可用时进入最小降级服务。
    const previousDegraded = process.env.DEGRADED_MODE
    delete process.env.DEGRADED_MODE
    try {
        const gatewayEnv = stack.buildGatewayEnv(info, {
            appSecret: VALID_SECRET,
            port: 9000,
            dataDir,
            componentControl: control,
        })
        assert.equal(gatewayEnv.CHIRON_COMPONENT_CONTROL_URL, control.url)
        assert.equal(gatewayEnv.CHIRON_COMPONENT_CONTROL_TOKEN, control.token)
        assert.equal(gatewayEnv.DEGRADED_MODE, 'true', '桌面本地网关默认允许依赖降级启动')
        const gatewayOverride = stack.buildGatewayEnv(info, {
            appSecret: VALID_SECRET,
            port: 9000,
            dataDir,
            env: {DEGRADED_MODE: 'false'},
        })
        assert.equal(gatewayOverride.DEGRADED_MODE, 'false', '显式 env 可覆盖默认降级开关')
    } finally {
        if (previousDegraded === undefined) delete process.env.DEGRADED_MODE
        else process.env.DEGRADED_MODE = previousDegraded
    }
    const gatewayNoControl = stack.buildGatewayEnv(info, {appSecret: VALID_SECRET, port: 9000, dataDir})
    assert.equal(gatewayNoControl.CHIRON_COMPONENT_CONTROL_URL, undefined)
    assert.equal(gatewayNoControl.CHIRON_COMPONENT_CONTROL_TOKEN, undefined)

    const engineEnv = stack.buildEngineEnv(info, {
        appSecret: VALID_SECRET,
        port: 9001,
        dataDir,
        mcpBrokerPort: 9123,
        componentControl: control,
    })
    assert.equal(engineEnv.MCP_BROKER_URL, 'http://127.0.0.1:9123')
    assert.equal(engineEnv.CHIRON_COMPONENT_CONTROL_URL, undefined)
    assert.equal(engineEnv.CHIRON_COMPONENT_CONTROL_TOKEN, undefined)

    const engineNoBroker = stack.buildEngineEnv(info, {appSecret: VALID_SECRET, port: 9001, dataDir})
    assert.equal(engineNoBroker.MCP_BROKER_URL, undefined)
})

function fakeStream() {
    const stream = new EventEmitter()
    stream.writes = []
    stream.write = chunk => {
        stream.writes.push(String(chunk))
        return true
    }
    stream.end = () => {
    }
    return stream
}

test('守护进程客户端：JSON 行协议、错误透传、超时与关闭', async t => {
    let proc = null
    const spawned = []
    const fakeSpawn = (command, args, opts) => {
        proc = new EventEmitter()
        proc.stdout = fakeStream()
        proc.stderr = fakeStream()
        proc.stdin = fakeStream()
        proc.killed = false
        proc.kill = () => {
            proc.killed = true
            proc.emit('exit', 0)
        }
        spawned.push({command, args, opts})
        return proc
    }
    const client = createDaemonClient({
        spawn: fakeSpawn,
        command: 'python',
        cwd: '/desktop-local',
        dataDir: '/tmp/data',
        env: {CHIRON_COMPONENT_BASE_URL: '/src'},
    })

    const pending = client.request('list', {})
    assert.equal(spawned.length, 1)
    assert.deepEqual(spawned[0].args, ['-m', 'app.components.daemon', '--data-dir', '/tmp/data'])
    assert.equal(spawned[0].opts.env.PYTHONUTF8, '1')
    const firstLine = JSON.parse(proc.stdin.writes[0])
    assert.equal(firstLine.method, 'list')
    assert.equal(typeof firstLine.id, 'number')
    proc.stdout.emit('data', Buffer.from(`${JSON.stringify({id: firstLine.id, ok: true, result: {components: []}})}\n`))
    assert.deepEqual(await pending, {components: []})

    const failing = client.request('install', {name: 'pageindex'})
    const secondLine = JSON.parse(proc.stdin.writes[1])
    proc.stdout.emit(
        'data',
        Buffer.from(
            `${JSON.stringify({
                id: secondLine.id,
                ok: false,
                error: {code: 'source_unconfigured', message: '未配置组件源', retryable: false},
            })}\n`,
        ),
    )
    await assert.rejects(
        () => failing,
        err => err instanceof ControlError && err.code === 'source_unconfigured' && err.status === 409 && err.retryable === false,
    )

    // createDaemonClient 的超时 timer 是 unref 的（生产上不应阻止进程退出）。测试里没有
    // 真实子进程，事件循环会因此提前变空；Node 22 会把仍在等待超时的 Promise 判成
    // "resolution is still pending but the event loop has already resolved" 并取消
    // 同文件后续测试（CI Linux 实测）。用 ref'd timer 撑住到 20ms 超时触发。
    const keepAlive = setTimeout(() => {
    }, 1000)
    try {
        await assert.rejects(
            () => client.request('list', {}, {timeoutMs: 20}),
            err => err.code === 'component_daemon_timeout' && err.status === 504,
        )
    } finally {
        clearTimeout(keepAlive)
    }

    // 守护进程退出：未决请求失败，下一次请求会重新拉起。
    const hung = client.request('list', {})
    proc.emit('exit', 1)
    await assert.rejects(
        () => hung,
        err => err.code === 'component_daemon_unavailable' && err.status === 503 && err.retryable === true,
    )

    client.close()
    assert.equal(proc.killed, true)
})

test('main.cjs 与 local-stack.cjs 接线静态契约', () => {
    const root = path.resolve(__dirname, '..', '..', '..')
    const mainSource = fs.readFileSync(path.join(root, 'frontend-vue', 'electron', 'main.cjs'), 'utf8')
    for (const needle of [
        "loadOptionalModule('./component-control.cjs')",
        'createDesktopComponentDaemon({',
        'createComponentControl({',
        'startControlServer(localComponentControl)',
        'localComponentControlChannel',
        'componentControl: controlChannel',
        'componentDesired: localComponentControl',
        'componentEnv: localComponentControl',
    ]) {
        assert.ok(mainSource.includes(needle), `main.cjs missing ${needle}`)
    }

    const stackSource = fs.readFileSync(path.join(root, 'frontend-vue', 'electron', 'local-stack.cjs'), 'utf8')
    for (const needle of [
        'CHIRON_COMPONENT_CONTROL_URL',
        'CHIRON_COMPONENT_CONTROL_TOKEN',
        'MCP_BROKER_URL',
        'startMcpBroker',
        'setComponentExitHandler',
        'managedComponentSnapshot',
        'startManagedComponent',
        'restartManagedComponent',
        // 可选组件启动失败的最近原因（自愈不了时给出原因）
        'componentErrors',
        'recordComponentError',
        'componentErrorFromResult',
        // 引擎重建/池化实例必须继续拿到 MCP Broker 地址（否则重启后静默丢功能）
        'mcpBrokerPort: ctx.mcpBrokerPort',
    ]) {
        assert.ok(stackSource.includes(needle), `local-stack.cjs missing ${needle}`)
    }
})

test('package 配置：logLevel schema 持久化并随 start 传给 daemon', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack()
    const daemon = createFakeDaemon()
    daemon.packages.set('pageindex', {
        name: 'pageindex',
        version: '0.1.0',
        installed: true,
        running: false,
        baseUrl: '',
        pid: null,
        restarts: 0,
        supervisionGaveUp: '',
    })
    const control = createComponentControl({stack: fakeStack, dataDir, daemon})
    t.after(() => control.close())

    const initial = control.getConfig('pageindex')
    assert.equal(initial.config.logLevel, 'info')
    assert.equal(initial.schema[0].env, 'LOG_LEVEL')
    const saved = control.setConfig('pageindex', {logLevel: 'debug'})
    assert.equal(saved.restartNeeded, true)

    await control.act('pageindex', 'start', {})
    const startCall = daemon.calls.filter(call => call.method === 'start').at(-1)
    assert.deepEqual(startCall.params.env, {LOG_LEVEL: 'debug'})
    await control.act('pageindex', 'restart', {})
    const restartedStart = daemon.calls.filter(call => call.method === 'start').at(-1)
    assert.deepEqual(restartedStart.params.env, {LOG_LEVEL: 'debug'})
    assert.equal(control.getConfig('pageindex').restartNeeded, false)
})

test('knowledge 自愈事件回传：self-heal-gave-up 记录原因，恢复事件清错', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack({
        'knowledge-service': {
            id: 'knowledge-service',
            running: false,
            installed: true,
            port: 8100,
            pid: null,
            baseUrl: '',
            lastError: null,
        },
    })
    const control = createComponentControl({stack: fakeStack, dataDir})
    t.after(() => control.close())
    assert.equal(typeof fakeStack.state.exitHandler, 'function')

    fakeStack.state.exitHandler('knowledge-service', {
        event: 'self-heal-gave-up',
        message: '连续重启 3 次仍未恢复：boom'
    })
    assert.ok(await waitFor(() => control.events(0).some(e => e.type === 'self-heal-gave-up' && e.componentId === 'knowledge-service')))
    let kb = (await control.list()).components.find(c => c.id === 'knowledge-service')
    assert.equal(kb.state, 'gave_up')
    assert.equal(kb.selfHeal.gaveUp, true)
    assert.ok(String(kb.selfHeal.reason).includes('连续重启'))
    assert.equal(kb.lastError.code, 'gave_up')

    fakeStack.state.snapshots['knowledge-service'] = {
        ...fakeStack.state.snapshots['knowledge-service'], running: true, pid: 777,
    }
    fakeStack.state.exitHandler('knowledge-service', {event: 'self-heal-restarted', attempt: 2})
    assert.ok(await waitFor(() => control.events(0).some(e => e.type === 'self-heal-restarted' && e.componentId === 'knowledge-service')))
    kb = (await control.list()).components.find(c => c.id === 'knowledge-service')
    assert.equal(kb.state, 'running')
    assert.equal(kb.selfHeal.gaveUp, false)
    assert.equal(kb.lastError, null)
})

test('resolveComponentEnv：尊重显式环境变量，否则按候选目录选第一个含组件包的', t => {
    const root = tempDir(t)
    const empty = path.join(root, 'empty')
    const source = path.join(root, 'components')
    fs.mkdirSync(empty, {recursive: true})
    fs.mkdirSync(path.join(source, 'pageindex'), {recursive: true})
    fs.writeFileSync(path.join(source, 'pageindex', 'manifest.json'), '{}')
    fs.mkdirSync(path.join(root, 'only-blob'), {recursive: true})
    fs.writeFileSync(path.join(root, 'only-blob', 'readme.txt'), 'x')

    assert.deepEqual(
        controlModule.resolveComponentEnv({env: {CHIRON_COMPONENT_BASE_URL: '/explicit'}, candidates: [source]}),
        {},
        '显式 CHIRON_COMPONENT_BASE_URL 优先，不再覆盖',
    )
    assert.deepEqual(
        controlModule.resolveComponentEnv({env: {CHIRON_LOCAL_COMPONENT_BASE_URL: '/explicit'}, candidates: [source]}),
        {},
        'CHIRON_LOCAL_ 别名同样优先',
    )
    assert.deepEqual(
        controlModule.resolveComponentEnv({
            env: {},
            candidates: [path.join(root, 'missing'), empty, path.join(root, 'only-blob'), source],
        }),
        {CHIRON_COMPONENT_BASE_URL: source},
        '跳过不存在/不含组件包的目录，选到真正含 manifest 的源',
    )
    assert.deepEqual(
        controlModule.resolveComponentEnv({env: {}, candidates: [empty, path.join(root, 'missing')]}),
        {},
        '没有可用组件源时不伪造路径，保留 source_unconfigured 提示',
    )
})

test('初始启动失败的后台有限重试：成功清零，耗尽进入 gave_up', async t => {
    const dataDir = tempDir(t)
    const fakeStack = createFakeStack({
        xerj: {
            id: 'xerj',
            running: false,
            installed: true,
            port: 9200,
            pid: null,
            baseUrl: '',
            lastError: {code: 'start_timeout', message: 'xerj 未就绪'}
        },
        'knowledge-service': {
            id: 'knowledge-service',
            running: false,
            installed: true,
            port: 8100,
            pid: null,
            baseUrl: '',
            lastError: {code: 'start_timeout', message: 'knowledge 未就绪'}
        },
    })
    fakeStack.state.failStartFor = {xerj: {reason: 'spawn-failed', message: 'still broken'}}
    const control = createComponentControl({stack: fakeStack, dataDir, initialRetryDelaysMs: [1, 1]})
    t.after(() => control.close())

    control.scheduleReconcile()
    const done = await waitFor(() => {
        const events = control.events(0)
        return (
            events.some(e => e.type === 'self-heal-restarted' && e.componentId === 'knowledge-service') &&
            events.some(e => e.type === 'self-heal-gave-up' && e.componentId === 'xerj')
        )
    }, 1500)
    assert.ok(done, `等待重试完成超时；events=${JSON.stringify(control.events(0).map(e => `${e.componentId}:${e.type}`))}`)
    const list = await control.list()
    const xerj = list.components.find(c => c.id === 'xerj')
    const kb = list.components.find(c => c.id === 'knowledge-service')
    assert.equal(xerj.state, 'gave_up')
    assert.equal(xerj.selfHeal.gaveUp, true)
    assert.equal(xerj.lastError.code, 'gave_up')
    assert.equal(kb.state, 'running')
    assert.equal(kb.lastError, null)
    assert.equal(kb.selfHeal.gaveUp, false)
    assert.equal(control.events(0).filter(e => e.type === 'self-heal-retrying' && e.componentId === 'xerj').length, 2)
})
