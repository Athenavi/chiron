'use strict'
/**
 * 本地栈降级启动（启动中心）测试：
 *   - buildGatewayEnv 降级模式不要求 PostgreSQL DSN，并强制网关走最小降级服务；
 *   - 数据栈（引导器）启动失败时 startLocalStack 改起最小降级网关（不起引擎/组件），
 *     并保留原因供「启动中心」展示（/healthz 返回 status=degraded）。
 */
const test = require('node:test')
const assert = require('node:assert/strict')
const {EventEmitter} = require('node:events')
const stack = require('../local-stack.cjs')

const VALID_SECRET = 'x'.repeat(48)

function fakeChild(pid = 4000) {
    const child = new EventEmitter()
    child.pid = pid
    child.stdout = new EventEmitter()
    child.stderr = new EventEmitter()
    child.stdin = {
        end() {
        }, on() {
        }, write() {
        }
    }
    child.killed = false
    child.exitCode = null
    child.kill = () => {
        child.killed = true
    }
    return child
}

test('buildGatewayEnv 降级模式不要求 DSN，并强制网关走最小降级服务', () => {
    const env = stack.buildGatewayEnv(
        {},
        {
            appSecret: VALID_SECRET,
            port: 9123,
            degraded: true,
            degradedReason: 'PostgreSQL init failed: 数据目录被占用',
            dataDir: '/tmp/chiron-data',
        },
    )
    assert.equal(env.CHIRON_FORCE_DEGRADED, '1')
    assert.equal(env.DEGRADED_MODE, 'true')
    assert.equal(env.CHIRON_DEGRADED_REASON, 'PostgreSQL init failed: 数据目录被占用')
    assert.equal(env.POSTGRES_DSN, undefined)
    assert.equal(env.REDIS_ADDR, undefined)
    assert.equal(env.PORT, '9123')

    // 非降级模式仍然必须显式拿到 DSN（原来的 fail-fast 不变）。
    assert.throws(
        () => stack.buildGatewayEnv({}, {appSecret: VALID_SECRET, port: 9123}),
        /PostgreSQL DSN/,
    )
})

test('startLocalStack：数据栈启动失败时以最小降级网关启动并保留原因', async t => {
    const previousFetch = globalThis.fetch
    const spawned = []
    const children = []
    stack._setDeps({
        spawn(command, args, options) {
            spawned.push({command, args, options})
            const child = fakeChild(5000 + spawned.length)
            children.push(child)
            return child
        },
    })
    globalThis.fetch = async input => {
        const url = String(input)
        if (url.endsWith('/healthz')) {
            return {
                ok: true,
                status: 200,
                json: async () => ({
                    status: 'degraded',
                    postgres: 'down',
                    redis: 'unknown',
                    reasons: {postgres: 'PostgreSQL init failed: 数据目录被占用'},
                }),
            }
        }
        if (url.endsWith('/health')) return {ok: true, status: 200, json: async () => ({})}
        return {ok: false, status: 404, json: async () => ({})}
    }
    t.after(() => {
        globalThis.fetch = previousFetch
        stack._resetDeps()
        stack._resetState()
    })

    const promise = stack.startLocalStack({
        launcher: {command: 'py', cwd: '.'},
        exe: 'chiron.exe',
        port: 9567,
        appSecret: VALID_SECRET,
        intervalMs: 1,
    })
    await new Promise(resolve => setTimeout(resolve, 5))
    assert.ok(spawned.length >= 1, 'launcher 应已 spawn')
    children[0].stdout.emit(
        'data',
        Buffer.from(
            `${JSON.stringify({event: 'launcher-error', error: 'PostgreSQL init failed: 数据目录被占用'})}\n`,
        ),
    )
    const result = await promise

    assert.equal(result.degraded, true)
    assert.equal(result.baseUrl, 'http://127.0.0.1:9567')
    assert.match(result.message, /PostgreSQL init failed/)
    assert.equal(result.ready.postgres, 'down')
    assert.equal(result.ready.degraded, true)

    // 降级路径只再启动网关：不拉引擎、知识库检索、可选组件。
    assert.equal(spawned.length, 2, '降级启动只再 spawn 网关')
    assert.equal(spawned[1].command, 'chiron.exe')
    const env = spawned[1].options.env
    assert.equal(env.CHIRON_FORCE_DEGRADED, '1')
    assert.equal(env.DEGRADED_MODE, 'true')
    assert.equal(env.POSTGRES_DSN, undefined)
    assert.match(env.CHIRON_DEGRADED_REASON, /PostgreSQL init failed/)

    const state = stack.getStackState()
    // makeLauncherError 会给引导器错误加统一前缀（"引导器内部错误："），这里按包含判断。
    assert.match(state.degraded?.message || '', /PostgreSQL init failed: 数据目录被占用/)
    assert.equal(state.degraded?.baseUrl, 'http://127.0.0.1:9567')
})

test('probeDegradedInfo：只认 /healthz 的 status=degraded', async t => {
    const previousFetch = globalThis.fetch
    t.after(() => {
        globalThis.fetch = previousFetch
    })

    globalThis.fetch = async () => ({
        ok: true,
        status: 200,
        json: async () => ({
            status: 'degraded',
            postgres: 'down',
            redis: 'unknown',
            reasons: {postgres: 'connection refused'},
        }),
    })
    const info = await stack.probeDegradedInfo('http://127.0.0.1:9567')
    assert.equal(info.postgres, 'down')
    assert.equal(info.redis, 'unknown')
    assert.equal(info.reasons.postgres, 'connection refused')

    globalThis.fetch = async () => ({
        ok: true,
        status: 200,
        json: async () => ({status: 'schema_mismatch', expected: 'a', actual: 'b'}),
    })
    assert.equal(await stack.probeDegradedInfo('http://127.0.0.1:9567'), null)

    globalThis.fetch = async () => ({ok: false, status: 404, json: async () => ({})})
    assert.equal(await stack.probeDegradedInfo('http://127.0.0.1:9567'), null)
})
