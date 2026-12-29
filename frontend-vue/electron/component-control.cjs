'use strict'
/**
 * 本地组件控制面（Electron 主进程侧）。
 *
 * 职责：维护「组件元数据 + 期望状态 + 配置 + 事件 + 自愈状态」，并把操作落到真实执行器：
 *   - service 组件（knowledge-service / xerj / mcp-broker）：由 local-stack.cjs 启动/停止；
 *   - package 组件（pageindex / langextract）：由 desktop-local 的组件守护进程（stdio JSON-RPC）管理。
 *
 * 对外暴露一个小型 HTTP 控制通道（只绑 loopback + 随机 Bearer token），
 * Go 网关的 /v1/admin/components* 代理到这里；渲染进程不直接接触控制通道。
 *
 * 自愈边界：
 *   - xerj / mcp-broker：进程非预期退出 → 复用 supervisor.cjs 的退避/预算/时间窗熔断，
 *     成功后记事件，耗尽后保留原因（不给用户一个"自己猜"的失败态）；
 *   - knowledge-service：local-stack 内部已有有限自动重启，这里只记录退出事件与错误，
 *     避免两套自动重启互相抢端口；
 *   - package 组件：监督线程在 desktop-local 组件守护进程里（ComponentManager），
 *     这里读取 supervisionGaveUp / restarts 展示。
 */
const childProcess = require('node:child_process')
const crypto = require('node:crypto')
const fs = require('node:fs')
const http = require('node:http')
const path = require('node:path')
const {createSupervisor} = require('./supervisor.cjs')

const CONTROL_BODY_LIMIT_BYTES = 1 << 20
const MAX_LOG_LINES = 2000
const MAX_EVENTS = 300

const COMPONENT_SPECS = Object.freeze([
    Object.freeze({
        id: 'knowledge-service',
        kind: 'service',
        optional: true,
        portPolicy: 'dynamic',
        actions: Object.freeze(['start', 'stop', 'restart', 'self-heal-reset']),
        configSchema: Object.freeze([
            Object.freeze({
                key: 'summaryConcurrency',
                env: 'KNOWLEDGE_SUMMARY_CONCURRENCY',
                type: 'number',
                default: 4,
                min: 1,
                max: 64,
                requiresRestart: true,
            }),
        ]),
    }),
    Object.freeze({
        id: 'xerj',
        kind: 'service',
        optional: true,
        portPolicy: 'fixed',
        actions: Object.freeze(['start', 'stop', 'restart', 'self-heal-reset']),
        configSchema: Object.freeze([]),
    }),
    Object.freeze({
        id: 'mcp-broker',
        kind: 'service',
        optional: true,
        portPolicy: 'dynamic',
        actions: Object.freeze(['start', 'stop', 'restart', 'self-heal-reset']),
        configSchema: Object.freeze([
            Object.freeze({
                key: 'maxClients',
                env: 'MCP_BROKER_MAX_CLIENTS',
                type: 'number',
                default: 128,
                min: 1,
                max: 4096,
                requiresRestart: true,
            }),
        ]),
    }),
    Object.freeze({
        id: 'pageindex',
        kind: 'package',
        optional: true,
        portPolicy: 'dynamic',
        installMode: 'package-source',
        actions: Object.freeze(['install', 'start', 'stop', 'restart', 'uninstall', 'self-heal-reset']),
        configSchema: Object.freeze([
            Object.freeze({
                key: 'logLevel',
                env: 'LOG_LEVEL',
                type: 'string',
                default: 'info',
                requiresRestart: true,
            }),
        ]),
    }),
    Object.freeze({
        id: 'langextract',
        kind: 'package',
        optional: true,
        portPolicy: 'dynamic',
        installMode: 'package-source',
        actions: Object.freeze(['install', 'start', 'stop', 'restart', 'uninstall', 'self-heal-reset']),
        configSchema: Object.freeze([
            Object.freeze({
                key: 'logLevel',
                env: 'LOG_LEVEL',
                type: 'string',
                default: 'info',
                requiresRestart: true,
            }),
        ]),
    }),
])

const STATUS_BY_CODE = Object.freeze({
    unknown_component: 404,
    component_not_found: 404,
    action_not_supported: 400,
    invalid_config: 400,
    invalid_component_name: 400,
    invalid_port: 400,
    not_installed: 409,
    already_running: 409,
    port_occupied: 409,
    source_unconfigured: 409,
    manifest_invalid: 422,
    integrity_failed: 422,
    unsafe_entry: 422,
    unsupported_entry: 422,
    not_in_source: 422,
    missing_runtime: 503,
    stack_not_ready: 503,
    component_daemon_unavailable: 503,
    component_daemon_error: 502,
    component_daemon_timeout: 504,
    start_timeout: 504,
    unauthorized: 401,
    not_found: 404,
})

const RETRYABLE_CODES = new Set([
    'stack_not_ready',
    'component_daemon_unavailable',
    'component_daemon_timeout',
    'start_timeout',
    'spawn_failed',
    'exited',
    'worker_failed',
])

const HINTS_BY_CODE = Object.freeze({
    not_installed: '该组件尚未安装，请先完成安装',
    port_occupied: '端口被其它进程占用：先结束占用进程或调整组件配置后重试',
    source_unconfigured: '未配置组件源（CHIRON_COMPONENT_BASE_URL），请先配置本地目录或 HTTP 基址',
    manifest_invalid: '组件 manifest 不合法，请检查组件源中的清单',
    integrity_failed: '组件文件校验失败（sha256 不符），已拒绝安装',
    unsafe_entry: '组件包包含不安全路径或链接，已拒绝安装',
    stack_not_ready: '本地栈尚未就绪，请稍后重试',
    component_daemon_unavailable: '组件守护进程不可用，无法管理可安装组件',
    start_timeout: '组件在超时时间内未就绪，请查看日志排查启动失败原因',
    crash_loop: '组件连续崩溃，自动重启已停止；修复根因后可手动重置自愈',
    gave_up: '组件多次重启仍失败，自动自愈已停止；修复根因后可手动重置自愈',
})

const REASON_TO_CODE = Object.freeze({
    'not-installed': 'not_installed',
    'no-context': 'stack_not_ready',
    'port-occupied': 'port_occupied',
    port_conflict: 'port_occupied',
    'spawn-failed': 'spawn_failed',
    'not-listening': 'start_timeout',
    exited: 'exited',
    timeout: 'start_timeout',
    'env-failed': 'invalid_config',
    'unknown-component': 'unknown_component',
    'no-engine': 'missing_runtime',
    'invalid-port': 'invalid_port',
    disabled: 'stopped',
    worker_failed: 'worker_failed',
    'source_unconfigured': 'source_unconfigured',
    'not_in_source': 'not_in_source',
    'unsafe_entry': 'unsafe_entry',
    'integrity_failed': 'integrity_failed',
    'manifest_invalid': 'manifest_invalid',
    'already_running': 'already_running',
    'start_failed': 'start_timeout',
})

function statusForCode(code) {
    const status = STATUS_BY_CODE[String(code || '')]
    return Number.isInteger(status) ? status : 500
}

function hintFor(code) {
    return HINTS_BY_CODE[String(code || '')] || ''
}

function normalizeReasonCode(reason) {
    const raw = String(reason || '').trim()
    return REASON_TO_CODE[raw] || raw || 'start_failed'
}

class ControlError extends Error {
    constructor(code, message, options = {}) {
        super(message || code)
        this.name = 'ControlError'
        this.code = String(code || 'component_operation_failed')
        this.status = Number.isInteger(options.status) ? options.status : undefined
        this.hint = options.hint ? String(options.hint) : ''
        this.retryable = Boolean(options.retryable)
    }
}

function specById(id) {
    const target = String(id || '')
    return COMPONENT_SPECS.find(spec => spec.id === target) || null
}

function readJsonFile(file, fallback) {
    try {
        if (!file || !fs.existsSync(file)) return fallback
        const parsed = JSON.parse(fs.readFileSync(file, 'utf8'))
        return parsed && typeof parsed === 'object' ? parsed : fallback
    } catch {
        return fallback
    }
}

function writeJsonFile(file, value) {
    if (!file) return false
    try {
        fs.mkdirSync(path.dirname(file), {recursive: true})
        const tmp = `${file}.${process.pid}.${Date.now()}.tmp`
        fs.writeFileSync(tmp, JSON.stringify(value, null, 2), 'utf8')
        try {
            fs.renameSync(tmp, file)
        } catch {
            // Windows 某些场景下 rename 覆盖失败：先删目标再重试，最后仍失败则清掉临时文件。
            try {
                fs.unlinkSync(file)
            } catch {
                /* target may not exist */
            }
            fs.renameSync(tmp, file)
        }
        return true
    } catch {
        return false
    }
}

function stackFailure(result, fallbackMessage) {
    const reason = String((result && result.reason) || 'start_failed')
    const code = normalizeReasonCode(reason)
    const message = String((result && result.message) || fallbackMessage || reason)
    return new ControlError(code, message, {
        status: statusForCode(code),
        hint: hintFor(code),
        retryable: RETRYABLE_CODES.has(code),
    })
}

/**
 * @param {object} options
 * @param {object} options.stack local-stack.cjs（或同形替身）
 * @param {string} options.dataDir 数据目录（组件状态/配置/事件/日志落在其下）
 * @param {object} [options.daemon] desktop-local 组件守护进程客户端（stdio JSON-RPC）
 * @param {Function} [options.log]
 * @param {Function} [options.now]
 */
function createComponentControl(options = {}) {
    const stack = options.stack
    if (!stack || typeof stack !== 'object') {
        throw new Error('createComponentControl 需要 local-stack 实例')
    }
    const dataDir = String(options.dataDir || '')
    const daemon = options.daemon || null
    const now = typeof options.now === 'function' ? options.now : () => Date.now()
    const log = typeof options.log === 'function' ? options.log : () => {
    }

    const stateFile = dataDir ? path.join(dataDir, 'components', 'state.json') : ''
    const configFile = dataDir ? path.join(dataDir, 'components', 'config.json') : ''
    const eventsFile = dataDir ? path.join(dataDir, 'components', 'events.json') : ''

    const stateDoc = readJsonFile(stateFile, null)
    const desiredById = {}
    if (stateDoc && stateDoc.desired && typeof stateDoc.desired === 'object') {
        for (const [key, value] of Object.entries(stateDoc.desired)) {
            if (value === 'running' || value === 'stopped' || value === 'absent') desiredById[key] = value
        }
    }
    const configDoc = readJsonFile(configFile, null)
    const configsById = {}
    if (configDoc && configDoc.configs && typeof configDoc.configs === 'object') {
        for (const [key, value] of Object.entries(configDoc.configs)) {
            if (value && typeof value === 'object' && !Array.isArray(value)) configsById[key] = {...value}
        }
    }
    const eventsDoc = readJsonFile(eventsFile, null)
    const events = Array.isArray(eventsDoc && eventsDoc.events) ? eventsDoc.events.slice(-MAX_EVENTS) : []
    let seq = events.reduce((max, item) => Math.max(max, Number(item && item.seq) || 0), 0)

    const lastError = {}
    const gaveUp = {}
    const pendingRestart = {}
    let daemonError = ''

    function persistDesired() {
        if (stateFile) writeJsonFile(stateFile, {schema: 1, desired: {...desiredById}})
    }

    function persistConfigs() {
        if (configFile) writeJsonFile(configFile, {schema: 1, configs: {...configsById}})
    }

    function appendEvent(componentId, type, message, extra = {}) {
        seq += 1
        const event = {
            seq,
            at: new Date(now()).toISOString(),
            componentId: String(componentId || ''),
            type: String(type || ''),
            message: String(message || ''),
            ...extra,
        }
        events.push(event)
        if (events.length > MAX_EVENTS) events.splice(0, events.length - MAX_EVENTS)
        if (eventsFile) writeJsonFile(eventsFile, {schema: 1, events})
        return event
    }

    function appendLog(componentId, line) {
        if (!dataDir || !componentId) return
        try {
            const dir = path.join(dataDir, 'logs', 'components')
            fs.mkdirSync(dir, {recursive: true})
            fs.appendFileSync(path.join(dir, `${componentId}.log`), `[${new Date(now()).toISOString()}] ${line}\n`, 'utf8')
        } catch {
            /* 日志失败不能影响组件操作 */
        }
    }

    // ── 配置 ────────────────────────────────────────────────────────────────
    function defaultsFor(spec) {
        const out = {}
        for (const field of spec.configSchema) {
            if (field.default !== undefined) out[field.key] = field.default
        }
        return out
    }

    function effectiveConfig(spec) {
        return {...defaultsFor(spec), ...(configsById[spec.id] || {})}
    }

    function configEnvFor(id) {
        const spec = specById(id)
        if (!spec) return {}
        const cfg = effectiveConfig(spec)
        const env = {}
        for (const field of spec.configSchema) {
            if (field.env && cfg[field.key] !== undefined && cfg[field.key] !== null) {
                env[field.env] = String(cfg[field.key])
            }
        }
        return env
    }

    function validateConfigValues(spec, raw) {
        if (!raw || typeof raw !== 'object' || Array.isArray(raw)) {
            throw new ControlError('invalid_config', '配置必须是 JSON 对象', {status: 400})
        }
        const allowed = new Set(spec.configSchema.map(field => field.key))
        for (const key of Object.keys(raw)) {
            if (!allowed.has(key)) {
                throw new ControlError('invalid_config', `未知配置项：${key}`, {status: 400})
            }
        }
        const out = {...effectiveConfig(spec)}
        for (const field of spec.configSchema) {
            if (!(field.key in raw)) continue
            const value = raw[field.key]
            if (field.type === 'number') {
                const num = typeof value === 'number' ? value : Number(value)
                if (!Number.isFinite(num) || !Number.isInteger(num)) {
                    throw new ControlError('invalid_config', `${field.key} 必须是整数`, {status: 400})
                }
                if (field.min !== undefined && num < field.min) {
                    throw new ControlError('invalid_config', `${field.key} 不能小于 ${field.min}`, {status: 400})
                }
                if (field.max !== undefined && num > field.max) {
                    throw new ControlError('invalid_config', `${field.key} 不能大于 ${field.max}`, {status: 400})
                }
                out[field.key] = num
            } else if (field.type === 'boolean') {
                if (typeof value !== 'boolean') {
                    throw new ControlError('invalid_config', `${field.key} 必须是布尔值`, {status: 400})
                }
                out[field.key] = value
            } else {
                if (typeof value !== 'string' || value.length > 2000) {
                    throw new ControlError('invalid_config', `${field.key} 必须是字符串（≤2000 字符）`, {status: 400})
                }
                out[field.key] = value
            }
        }
        return out
    }

    function getConfig(id) {
        const spec = specById(id)
        if (!spec) throw new ControlError('unknown_component', `未知组件：${id}`, {status: 404})
        return {
            componentId: spec.id,
            managedBy: 'local-controller',
            config: effectiveConfig(spec),
            schema: spec.configSchema,
            restartNeeded: Boolean(pendingRestart[spec.id]),
        }
    }

    function setConfig(id, body) {
        const spec = specById(id)
        if (!spec) throw new ControlError('unknown_component', `未知组件：${id}`, {status: 404})
        const previous = effectiveConfig(spec)
        const next = validateConfigValues(spec, body)
        configsById[spec.id] = next
        persistConfigs()
        let restartNeeded = false
        for (const field of spec.configSchema) {
            if (field.requiresRestart && previous[field.key] !== next[field.key]) restartNeeded = true
        }
        if (restartNeeded) pendingRestart[spec.id] = true
        appendEvent(spec.id, 'config-updated', restartNeeded ? '配置已保存（需重启组件生效）' : '配置已保存', {
            restartNeeded,
        })
        appendLog(spec.id, `config updated${restartNeeded ? ' (restart required)' : ''}`)
        return {
            componentId: spec.id,
            managedBy: 'local-controller',
            config: next,
            schema: spec.configSchema,
            restartNeeded: Boolean(pendingRestart[spec.id]),
        }
    }

    function componentDesired() {
        const out = {}
        for (const spec of COMPONENT_SPECS) {
            out[spec.id] = desiredById[spec.id] || (spec.kind === 'service' ? 'running' : 'stopped')
        }
        return out
    }

    function componentEnvMap() {
        const out = {}
        for (const spec of COMPONENT_SPECS) {
            if (spec.kind === 'service') out[spec.id] = configEnvFor(spec.id)
        }
        return out
    }

    // ── 自愈（xerj / mcp-broker；knowledge-service 由 local-stack 自管）─────────
    let supervisor = null

    function buildSupervisor() {
        return createSupervisor({
            restart: async role => {
                const result = await stack.startManagedComponent(role, {env: configEnvFor(role)})
                if (result && result.ok) return {ok: true, ...result}
                return {
                    ok: false,
                    reason: (result && result.reason) || 'start_failed',
                    message: (result && result.message) || '',
                }
            },
            // 测试可注入更短的退避/假时钟；生产用 supervisor.cjs 的默认值。
            ...(options.supervisorOptions && typeof options.supervisorOptions === 'object'
                ? options.supervisorOptions
                : {}),
            log: msg => log(`[component-supervisor] ${msg}`),
        })
    }

    function resetSupervisor() {
        if (supervisor && typeof supervisor.stop === 'function') {
            try {
                supervisor.stop()
            } catch {
                /* ignore */
            }
        }
        supervisor = buildSupervisor()
    }

    resetSupervisor()

    async function handleComponentExit(id, info = {}) {
        const spec = specById(id)
        if (!spec || spec.kind !== 'service') return
        const desiredState = desiredById[spec.id] || 'running'
        if (desiredState !== 'running') return
        // local-stack 内部的 knowledge 重启循环用事件回传自愈结果（它有自己的预算，不重复接管）。
        const event = String((info && info.event) || '')
        if (event === 'self-heal-gave-up') {
            const message = String((info && info.message) || '连续重启失败，已停止自动自愈')
            gaveUp[spec.id] = message
            lastError[spec.id] = {
                code: 'gave_up',
                message,
                hint: hintFor('gave_up'),
                retryable: false,
                at: new Date(now()).toISOString(),
            }
            appendEvent(spec.id, 'self-heal-gave-up', message, {reason: 'budget-exhausted'})
            appendLog(spec.id, `self-heal gave up: ${message}`)
            return
        }
        if (event === 'self-heal-restarted') {
            delete lastError[spec.id]
            delete gaveUp[spec.id]
            const attempt = Number(info && info.attempt) || 1
            appendEvent(spec.id, 'self-heal-restarted', `已自动重启（第 ${attempt} 次）`, {attempt})
            appendLog(spec.id, `self-heal restarted (attempt ${attempt})`)
            return
        }
        const exitCode = info && info.exitCode !== undefined ? info.exitCode : null
        const tail = String((info && info.stderrTail) || '').slice(-600)
        const message = `进程非预期退出（${exitCode === null ? '退出码未知' : `退出码 ${exitCode}`}）${tail ? `：${tail}` : ''}`
        lastError[spec.id] = {
            code: 'exited',
            message,
            hint: hintFor('exited'),
            retryable: true,
            at: new Date(now()).toISOString(),
        }
        appendEvent(spec.id, 'process-exited', message, {exitCode})
        appendLog(spec.id, `process exited: ${message}`)
        if (spec.id === 'knowledge-service') {
            // local-stack 内部有有限自动重启（restartKnowledgeService）；这里不重复拉起，
            // 避免两套自动重启互相抢端口。若它最终没能恢复，下一次 list() 会看到 stopped/错误。
            return
        }
        let result
        try {
            result = await supervisor.handleExit(spec.id, info || {})
        } catch (err) {
            appendEvent(spec.id, 'self-heal-failed', `自愈过程出错：${(err && err.message) || err}`)
            return
        }
        if (result && result.action === 'restart') {
            delete lastError[spec.id]
            delete gaveUp[spec.id]
            appendEvent(spec.id, 'self-heal-restarted', `已自动重启（第 ${result.attempt} 次）`, {attempt: result.attempt})
            appendLog(spec.id, `self-heal restarted (attempt ${result.attempt})`)
        } else if (result && result.action === 'give-up') {
            const reason =
                result.reason === 'crash-loop'
                    ? `10 分钟内崩溃 ${result.crashesInWindow || 3} 次，判定崩溃循环，已停止自愈`
                    : `连续重启失败（已尝试 ${result.restarts || 3} 次），已停止自愈`
            gaveUp[spec.id] = reason
            lastError[spec.id] = {
                code: result.reason === 'crash-loop' ? 'crash_loop' : 'gave_up',
                message: `${message}；${reason}`,
                hint: '修复根因后点击「重置自愈并重试」',
                retryable: false,
                at: new Date(now()).toISOString(),
            }
            appendEvent(spec.id, 'self-heal-gave-up', reason, {reason: result.reason})
            appendLog(spec.id, `self-heal gave up: ${reason}`)
        }
    }

    if (typeof stack.setComponentExitHandler === 'function') {
        stack.setComponentExitHandler((id, info) => {
            void handleComponentExit(id, info)
        })
    }

    // ── 快照 ────────────────────────────────────────────────────────────────
    function serviceSnapshot(spec) {
        const raw =
            typeof stack.managedComponentSnapshot === 'function' ? stack.managedComponentSnapshot(spec.id) : null
        const desiredState = desiredById[spec.id] || 'running'
        const running = Boolean(raw && raw.running)
        const installed = raw && raw.installed !== undefined ? raw.installed : null
        const gave = gaveUp[spec.id] || ''
        const error = running
            ? null
            : lastError[spec.id] || (raw && raw.lastError ? raw.lastError : null)
        let state
        if (installed === false) state = 'not_installed'
        else if (running) state = 'running'
        else if (gave) state = 'gave_up'
        else if (desiredState === 'stopped') state = 'stopped'
        else if (error) state = 'error'
        else state = 'stopped'
        const sup = supervisor && typeof supervisor.snapshot === 'function'
            ? supervisor.snapshot(spec.id)
            : {restarts: 0, crashesInWindow: 0}
        return {
            id: spec.id,
            kind: spec.kind,
            optional: true,
            managedBy: 'local-controller',
            portPolicy: spec.portPolicy,
            installed,
            version: null,
            state,
            desiredState,
            port: raw && Number(raw.port) ? Number(raw.port) : 0,
            pid: raw && raw.pid ? raw.pid : null,
            baseUrl: raw && raw.baseUrl ? String(raw.baseUrl) : '',
            lastError: error,
            selfHeal: {
                restarts: Number(sup.restarts) || 0,
                crashesInWindow: Number(sup.crashesInWindow) || 0,
                gaveUp: Boolean(gave),
                reason: gave,
            },
            actions: [...spec.actions],
            configSchema: spec.configSchema,
            restartNeeded: Boolean(pendingRestart[spec.id]),
        }
    }

    async function daemonList() {
        if (!daemon || typeof daemon.request !== 'function') {
            daemonError = '组件守护进程不可用'
            return null
        }
        try {
            const res = await daemon.request('list', {}, {timeoutMs: 10000})
            daemonError = ''
            const items = res && Array.isArray(res.components) ? res.components : []
            const map = new Map()
            for (const item of items) {
                if (item && item.name) map.set(String(item.name), item)
            }
            return map
        } catch (err) {
            daemonError = (err && err.message) || String(err)
            return null
        }
    }

    function packageSnapshot(spec, item) {
        const desiredState = desiredById[spec.id] || 'stopped'
        const controllerError = lastError[spec.id] || null
        const base = {
            id: spec.id,
            kind: spec.kind,
            optional: true,
            managedBy: 'local-controller',
            portPolicy: spec.portPolicy,
            actions: [...spec.actions],
            configSchema: spec.configSchema,
            restartNeeded: Boolean(pendingRestart[spec.id]),
            desiredState,
        }
        if (!item) {
            return {
                ...base,
                installed: false,
                version: '',
                state: 'not_installed',
                port: 0,
                pid: null,
                baseUrl: '',
                lastError:
                    controllerError ||
                    (daemonError
                        ? {
                            code: 'component_daemon_unavailable',
                            message: daemonError,
                            hint: hintFor('component_daemon_unavailable'),
                            retryable: true
                        }
                        : null),
                selfHeal: {restarts: 0, crashesInWindow: 0, gaveUp: false, reason: ''},
            }
        }
        const installed = Boolean(item.installed)
        const running = Boolean(item.running)
        const gave = String(item.supervisionGaveUp || '')
        const baseUrl = String(item.baseUrl || '')
        let port = 0
        try {
            port = Number(new URL(baseUrl).port) || 0
        } catch {
            port = 0
        }
        const state = !installed ? 'not_installed' : running ? 'running' : gave ? 'gave_up' : 'stopped'
        return {
            ...base,
            installed,
            version: String(item.version || ''),
            state,
            port,
            pid: item.pid || null,
            baseUrl,
            lastError: running
                ? null
                : controllerError ||
                (gave ? {code: 'crash_loop', message: gave, hint: hintFor('crash_loop'), retryable: false} : null),
            selfHeal: {
                restarts: Number(item.restarts) || 0,
                crashesInWindow: 0,
                gaveUp: Boolean(gave),
                reason: gave,
            },
        }
    }

    async function list() {
        const pkgMap = await daemonList()
        const components = COMPONENT_SPECS.map(spec => {
            if (spec.kind === 'service') return serviceSnapshot(spec)
            return packageSnapshot(spec, pkgMap ? pkgMap.get(spec.id) || null : null)
        })
        return {managedBy: 'local-controller', components}
    }

    // ── 组件守护进程 RPC ────────────────────────────────────────────────────
    async function daemonCall(method, params = {}, opts = {}) {
        if (!daemon || typeof daemon.request !== 'function') {
            throw new ControlError('component_daemon_unavailable', '组件守护进程不可用（无法管理可安装组件）', {
                status: 503,
                hint: hintFor('component_daemon_unavailable'),
                retryable: true,
            })
        }
        try {
            return await daemon.request(method, params, opts)
        } catch (err) {
            if (err instanceof ControlError) throw err
            const code = normalizeReasonCode((err && err.code) || 'component_daemon_error')
            throw new ControlError(code, (err && err.message) || String(err), {
                status: statusForCode(code),
                hint: (err && err.hint) || hintFor(code),
                retryable: Boolean(err && err.retryable),
            })
        }
    }

    async function packageResult(spec) {
        const map = await daemonList()
        return {component: packageSnapshot(spec, map ? map.get(spec.id) || null : null)}
    }

    async function runStackAction(id, eventType, result, opts = {}) {
        if (!result || !result.ok) {
            const err = stackFailure(result, `${id} 操作失败`)
            lastError[id] = {
                code: err.code,
                message: err.message,
                hint: err.hint,
                retryable: err.retryable,
                at: new Date(now()).toISOString(),
            }
            appendEvent(id, `${eventType}-failed`, err.message, {code: err.code})
            appendLog(id, `${eventType} failed: ${err.code} ${err.message}`)
            throw err
        }
        delete lastError[id]
        delete gaveUp[id]
        delete pendingRestart[id]
        if (opts.markAlive !== false && supervisor && typeof supervisor.markAlive === 'function') {
            supervisor.markAlive(id)
        }
        const port = Number(result.port) || undefined
        appendEvent(id, eventType, `${id} ${eventType}`, port ? {port} : {})
        appendLog(id, `${eventType} ok${port ? ` port=${port}` : ''}`)
        return result
    }

    async function packageAction(spec, action, payload) {
        const eventTypeByAction = {
            install: 'installed',
            start: 'started',
            stop: 'stopped',
            restart: 'restarted',
            uninstall: 'uninstalled',
            'self-heal-reset': 'self-heal-reset',
        }
        const eventType = eventTypeByAction[action] || action
        try {
            if (action === 'install') {
                await daemonCall('install', {name: spec.id}, {timeoutMs: 330000})
                desiredById[spec.id] = 'stopped'
                persistDesired()
            } else if (action === 'start') {
                await daemonCall('start', {name: spec.id, env: configEnvFor(spec.id)}, {timeoutMs: 60000})
                desiredById[spec.id] = 'running'
                persistDesired()
            } else if (action === 'stop') {
                await daemonCall('stop', {name: spec.id}, {timeoutMs: 60000})
                desiredById[spec.id] = 'stopped'
                persistDesired()
            } else if (action === 'restart') {
                await daemonCall('stop', {name: spec.id}, {timeoutMs: 60000})
                await daemonCall('start', {name: spec.id, env: configEnvFor(spec.id)}, {timeoutMs: 60000})
                desiredById[spec.id] = 'running'
                persistDesired()
            } else if (action === 'uninstall') {
                await daemonCall('remove', {name: spec.id}, {timeoutMs: 60000})
                desiredById[spec.id] = 'stopped'
                persistDesired()
            } else if (action === 'self-heal-reset') {
                delete gaveUp[spec.id]
                delete lastError[spec.id]
                if ((desiredById[spec.id] || 'stopped') === 'running') {
                    await daemonCall('start', {name: spec.id, env: configEnvFor(spec.id)}, {timeoutMs: 60000})
                }
            }
            delete lastError[spec.id]
            delete pendingRestart[spec.id]
            appendEvent(spec.id, eventType, `${spec.id} ${eventType}`, payload && payload.keepData ? {keepData: true} : {})
            appendLog(spec.id, `${eventType} ok`)
            return await packageResult(spec)
        } catch (err) {
            const code = normalizeReasonCode((err && err.code) || 'component_daemon_error')
            const error = err instanceof ControlError ? err : new ControlError(code, (err && err.message) || String(err), {
                status: statusForCode(code),
                hint: (err && err.hint) || hintFor(code),
                retryable: Boolean(err && err.retryable)
            })
            lastError[spec.id] = {
                code: error.code,
                message: error.message,
                hint: error.hint || hintFor(error.code),
                retryable: error.retryable,
                at: new Date(now()).toISOString(),
            }
            appendEvent(spec.id, `${eventType}-failed`, error.message, {code: error.code})
            appendLog(spec.id, `${eventType} failed: ${error.code} ${error.message}`)
            throw error
        }
    }

    // ── 动作 ────────────────────────────────────────────────────────────────
    async function act(id, action, body = {}) {
        const spec = specById(id)
        if (!spec) throw new ControlError('unknown_component', `未知组件：${id}`, {status: 404})
        const name = String(action || '')
        if (!spec.actions.includes(name)) {
            throw new ControlError('action_not_supported', `组件 ${id} 不支持动作：${name}`, {status: 400})
        }
        // 手动操作接管该组件：取消仍在排队的“初始启动失败”后台重试，避免两路并发启动抢端口。
        cancelInitialRetry(spec.id)
        const payload = body && typeof body === 'object' && !Array.isArray(body) ? body : {}

        if (spec.kind === 'package') {
            return await packageAction(spec, name, payload)
        }

        if (name === 'start') {
            desiredById[spec.id] = 'running'
            persistDesired()
            const result = await stack.startManagedComponent(spec.id, {env: configEnvFor(spec.id)})
            await runStackAction(spec.id, 'started', result)
        } else if (name === 'stop') {
            desiredById[spec.id] = 'stopped'
            persistDesired()
            const result = await stack.stopManagedComponent(spec.id)
            if (!result || result.ok === false) {
                const err = stackFailure(result, `停止 ${spec.id} 失败`)
                lastError[spec.id] = {code: err.code, message: err.message, hint: err.hint, retryable: err.retryable}
                appendEvent(spec.id, 'stop-failed', err.message, {code: err.code})
                throw err
            }
            delete pendingRestart[spec.id]
            appendEvent(spec.id, 'stopped', `${spec.id} stopped`)
            appendLog(spec.id, 'stopped ok')
        } else if (name === 'restart') {
            desiredById[spec.id] = 'running'
            persistDesired()
            const result = await stack.restartManagedComponent(spec.id, {env: configEnvFor(spec.id)})
            await runStackAction(spec.id, 'restarted', result)
        } else if (name === 'self-heal-reset') {
            delete gaveUp[spec.id]
            delete lastError[spec.id]
            resetSupervisor()
            appendEvent(spec.id, 'self-heal-reset', `${spec.id} self-heal budget reset`)
            appendLog(spec.id, 'self-heal reset')
            if ((desiredById[spec.id] || 'running') === 'running') {
                const result = await stack.startManagedComponent(spec.id, {env: configEnvFor(spec.id)})
                await runStackAction(spec.id, 'started', result)
            }
        }
        return {component: serviceSnapshot(spec)}
    }

    // ── 日志 / 事件 ─────────────────────────────────────────────────────────
    function logs(id, tail = 200) {
        const spec = specById(id)
        if (!spec) throw new ControlError('unknown_component', `未知组件：${id}`, {status: 404})
        const requested = Number(tail)
        const limit = Math.min(Math.max(Number.isFinite(requested) ? Math.trunc(requested) : 200, 1), MAX_LOG_LINES)
        const file = dataDir ? path.join(dataDir, 'logs', 'components', `${spec.id}.log`) : ''
        let lines = []
        if (file) {
            try {
                const text = fs.readFileSync(file, 'utf8').replace(/\r/g, '')
                lines = text.split('\n')
                if (lines.length && lines[lines.length - 1] === '') lines.pop()
            } catch {
                lines = []
            }
        }
        const out = lines.slice(-limit)
        return {componentId: spec.id, managedBy: 'local-controller', lines: out, text: out.join('\n')}
    }

    function listEvents(since = 0) {
        const min = Number(since) || 0
        return events.filter(event => Number(event.seq) > min)
    }

    // ── 初始启动失败的有限后台重试 ──────────────────────────────────────────
    // 可选组件在 startLocalStack 里首次启动失败时只记录原因、不阻断栈；这里在栈就绪后
    // 按有限次数重试（默认 2s、5s 各一次），成功清错，耗尽转入 gave_up 并给出原因。
    const retryTimers = new Map()
    let closed = false

    function cancelInitialRetry(id) {
        const state = retryTimers.get(id)
        if (!state) return
        if (state.timer) clearTimeout(state.timer)
        retryTimers.delete(id)
    }

    function scheduleInitialRetry(id) {
        if (closed || retryTimers.has(id)) return
        const configured = Array.isArray(options.initialRetryDelaysMs)
            ? options.initialRetryDelaysMs.map(value => Math.max(0, Number(value) || 0))
            : []
        const delays = configured.length ? configured : [2000, 5000]
        const state = {timer: null}
        retryTimers.set(id, state)
        let attempt = 0
        const finish = () => {
            if (state.timer) {
                clearTimeout(state.timer)
                state.timer = null
            }
            if (retryTimers.get(id) === state) retryTimers.delete(id)
        }
        const next = () => {
            if (closed) {
                finish()
                return
            }
            if (attempt >= delays.length) {
                if (!gaveUp[id]) {
                    const detail = lastError[id] && lastError[id].message ? `：${lastError[id].message}` : ''
                    const message = `${id} 初始启动失败，已后台重试 ${attempt} 次仍未恢复${detail}`
                    gaveUp[id] = message
                    lastError[id] = {
                        code: 'gave_up',
                        message,
                        hint: hintFor('gave_up'),
                        retryable: false,
                        at: new Date(now()).toISOString(),
                    }
                    appendEvent(id, 'self-heal-gave-up', message, {reason: 'initial-retry-exhausted'})
                    appendLog(id, `initial retry gave up: ${message}`)
                }
                finish()
                return
            }
            const delay = delays[attempt]
            state.timer = setTimeout(async () => {
                state.timer = null
                if (closed) {
                    finish()
                    return
                }
                if ((desiredById[id] || 'running') !== 'running') {
                    finish()
                    return
                }
                attempt += 1
                appendEvent(id, 'self-heal-retrying', `${id} 初始启动失败后进行第 ${attempt} 次后台重试`, {attempt})
                appendLog(id, `initial retry attempt ${attempt}`)
                try {
                    const result = await stack.startManagedComponent(id, {env: configEnvFor(id)})
                    if (result && result.ok) {
                        delete lastError[id]
                        delete gaveUp[id]
                        if (supervisor && typeof supervisor.markAlive === 'function') supervisor.markAlive(id)
                        appendEvent(id, 'self-heal-restarted', `${id} 已自动重启（第 ${attempt} 次）`, {attempt})
                        appendLog(id, `initial retry ok (attempt ${attempt})`)
                        finish()
                        return
                    }
                    const failure = stackFailure(result, `${id} 后台重试失败`)
                    lastError[id] = {
                        code: failure.code,
                        message: failure.message,
                        hint: failure.hint,
                        retryable: failure.retryable,
                        at: new Date(now()).toISOString(),
                    }
                    appendLog(id, `initial retry failed (attempt ${attempt}): ${failure.code} ${failure.message}`)
                } catch (err) {
                    lastError[id] = {
                        code: 'retry_failed',
                        message: (err && err.message) || String(err),
                        retryable: true,
                        at: new Date(now()).toISOString(),
                    }
                }
                next()
            }, delay)
            if (typeof state.timer.unref === 'function') state.timer.unref()
        }
        next()
    }

    /** 栈就绪后调用：只对“期望运行但初始启动失败（state=error）”的服务组件安排有限重试。 */
    function scheduleReconcile() {
        if (closed) return
        for (const spec of COMPONENT_SPECS) {
            if (spec.kind !== 'service') continue
            if ((desiredById[spec.id] || 'running') !== 'running') continue
            const snapshot = serviceSnapshot(spec)
            if (snapshot.running) continue
            if (snapshot.state !== 'error') continue
            scheduleInitialRetry(spec.id)
        }
    }

    function close() {
        closed = true
        for (const state of retryTimers.values()) {
            if (state.timer) clearTimeout(state.timer)
        }
        retryTimers.clear()
        if (supervisor && typeof supervisor.stop === 'function') {
            try {
                supervisor.stop()
            } catch {
                /* ignore */
            }
        }
        if (stack && typeof stack.setComponentExitHandler === 'function') {
            try {
                stack.setComponentExitHandler(null)
            } catch {
                /* ignore */
            }
        }
        if (daemon && typeof daemon.close === 'function') {
            try {
                daemon.close()
            } catch {
                /* ignore */
            }
        }
    }

    return {
        list,
        act,
        getConfig,
        setConfig,
        logs,
        events: listEvents,
        componentDesired,
        componentEnvMap,
        envFor: configEnvFor,
        scheduleReconcile,
        close,
    }
}

// ── 本地 HTTP 控制通道（loopback + Bearer token）────────────────────────────

function readBody(req, limit) {
    return new Promise((resolve, reject) => {
        const chunks = []
        let total = 0
        req.on('data', chunk => {
            total += chunk.length
            if (total > limit) {
                reject(new ControlError('invalid_request', '请求体过大', {status: 413}))
                req.destroy()
                return
            }
            chunks.push(chunk)
        })
        req.on('end', () => resolve(Buffer.concat(chunks).toString('utf8')))
        req.on('error', reject)
    })
}

async function readJsonBody(req) {
    const text = await readBody(req, CONTROL_BODY_LIMIT_BYTES)
    if (!text.trim()) return {}
    try {
        const parsed = JSON.parse(text)
        if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
            throw new ControlError('invalid_request', '请求体必须是 JSON 对象', {status: 400})
        }
        return parsed
    } catch (err) {
        if (err instanceof ControlError) throw err
        throw new ControlError('invalid_request', '请求体不是合法 JSON', {status: 400})
    }
}

/**
 * 启动本地组件控制通道。只监听 127.0.0.1 的随机端口；每个请求都要 Bearer token。
 * 返回 `{ url, token, port, close }`。
 */
function startControlServer(control, options = {}) {
    if (!control || typeof control.list !== 'function') {
        return Promise.reject(new Error('startControlServer 需要组件控制器'))
    }
    const token = String(options.token || crypto.randomBytes(24).toString('hex'))
    const listenHost = '127.0.0.1'

    function send(res, status, payload) {
        if (res.headersSent) return
        const body = JSON.stringify(payload)
        res.writeHead(status, {
            'Content-Type': 'application/json; charset=utf-8',
            'Cache-Control': 'no-store',
            'Content-Length': Buffer.byteLength(body),
        })
        res.end(body)
    }

    async function handle(req, res) {
        try {
            const auth = String(req.headers.authorization || '')
            if (auth !== `Bearer ${token}`) {
                send(res, 401, {error: {code: 'unauthorized', message: 'invalid control token', retryable: false}})
                return
            }
            const url = new URL(req.url || '/', 'http://127.0.0.1')
            const pathname = url.pathname
            const method = String(req.method || 'GET').toUpperCase()

            if (method === 'GET' && pathname === '/components') {
                send(res, 200, await control.list())
                return
            }
            if (method === 'GET' && pathname === '/events') {
                const since = Number(url.searchParams.get('since')) || 0
                const events = typeof control.events === 'function' ? control.events(since) : []
                send(res, 200, {events})
                return
            }
            const segments = pathname.split('/').filter(Boolean).map(segment => {
                try {
                    return decodeURIComponent(segment)
                } catch {
                    return segment
                }
            })
            if (segments[0] === 'components' && segments.length === 3) {
                const id = segments[1]
                const third = segments[2]
                if (method === 'POST' && third !== 'config' && third !== 'logs') {
                    const body = await readJsonBody(req)
                    send(res, 200, await control.act(id, third, body))
                    return
                }
                if (method === 'GET' && third === 'config') {
                    send(res, 200, control.getConfig(id))
                    return
                }
                if (method === 'PUT' && third === 'config') {
                    const body = await readJsonBody(req)
                    send(res, 200, control.setConfig(id, body))
                    return
                }
                if (method === 'GET' && third === 'logs') {
                    const tail = Number(url.searchParams.get('tail')) || 200
                    send(res, 200, control.logs(id, tail))
                    return
                }
            }
            send(res, 404, {error: {code: 'not_found', message: 'unknown control route', retryable: false}})
        } catch (err) {
            const code = String((err && err.code) || 'internal_error')
            const status = Number.isInteger(err && err.status) ? err.status : statusForCode(code)
            send(res, status, {
                error: {
                    code,
                    message: String((err && err.message) || err),
                    hint: err && err.hint ? String(err.hint) : hintFor(code),
                    retryable: Boolean(err && err.retryable),
                },
            })
        }
    }

    const server = http.createServer((req, res) => {
        void handle(req, res)
    })

    return new Promise((resolve, reject) => {
        server.once('error', reject)
        server.listen(0, listenHost, () => {
            server.removeListener('error', reject)
            if (typeof server.unref === 'function') server.unref()
            const address = server.address()
            const port = address && typeof address === 'object' ? address.port : 0
            resolve({
                url: `http://${listenHost}:${port}`,
                token,
                port,
                close() {
                    return new Promise(resolveClose => {
                        try {
                            if (typeof server.closeAllConnections === 'function') server.closeAllConnections()
                            server.close(() => resolveClose())
                        } catch {
                            resolveClose()
                        }
                    })
                },
            })
        })
    })
}

// ── desktop-local 组件守护进程（stdio JSON-RPC 行协议）────────────────────────

/**
 * 与 desktop-local 组件守护进程通信的客户端（懒启动子进程）。
 * 协议：每行一个 JSON —— 请求 `{id, method, params}`；响应 `{id, ok, result|error}`。
 */
function createDaemonClient(options = {}) {
    const spawnImpl = options.spawn || childProcess.spawn
    const command = String(options.command || '')
    const cwd = options.cwd || process.cwd()
    const dataDir = String(options.dataDir || '')
    const baseEnv = options.env && typeof options.env === 'object' ? options.env : {}
    const log = typeof options.log === 'function' ? options.log : () => {
    }

    let child = null
    let exited = false
    let stderrTail = ''
    let buffer = ''
    let seq = 0
    const pending = new Map()

    function failAll(err) {
        for (const item of pending.values()) {
            clearTimeout(item.timer)
            item.reject(err)
        }
        pending.clear()
    }

    function handleLine(line) {
        let msg
        try {
            msg = JSON.parse(line)
        } catch {
            return
        }
        const id = Number(msg && msg.id)
        const item = pending.get(id)
        if (!item) return
        pending.delete(id)
        clearTimeout(item.timer)
        if (msg.ok) {
            item.resolve(msg.result)
            return
        }
        const e = msg.error || {}
        const code = normalizeReasonCode(e.code || 'component_daemon_error')
        item.reject(
            new ControlError(code, String(e.message || e.code || '组件操作失败'), {
                status: Number.isInteger(e.status) ? e.status : statusForCode(code),
                hint: e.hint || hintFor(code),
                retryable: Boolean(e.retryable),
            }),
        )
    }

    function spawnDaemon() {
        if (!command) {
            throw new ControlError('component_daemon_unavailable', '缺少组件守护进程解释器', {
                status: 503,
                retryable: true,
            })
        }
        const args = ['-m', 'app.components.daemon']
        if (dataDir) args.push('--data-dir', dataDir)
        const proc = spawnImpl(command, args, {
            cwd,
            windowsHide: true,
            stdio: ['pipe', 'pipe', 'pipe'],
            env: {...process.env, ...baseEnv, PYTHONUTF8: '1', PYTHONIOENCODING: 'utf-8'},
        })
        child = proc
        exited = false
        stderrTail = ''
        buffer = ''
        if (proc.stdout) {
            proc.stdout.on('data', chunk => {
                buffer += chunk.toString('utf8')
                let idx
                while ((idx = buffer.indexOf('\n')) >= 0) {
                    const line = buffer.slice(0, idx).trim()
                    buffer = buffer.slice(idx + 1)
                    if (line) handleLine(line)
                }
            })
        }
        if (proc.stderr) {
            proc.stderr.on('data', chunk => {
                stderrTail = `${stderrTail}${chunk.toString('utf8')}`.slice(-2000)
            })
        }
        proc.once('error', err => {
            exited = true
            failAll(
                new ControlError('component_daemon_unavailable', `组件守护进程不可用：${(err && err.message) || err}`, {
                    status: 503,
                    retryable: true,
                }),
            )
        })
        proc.once('exit', code => {
            exited = true
            const tail = stderrTail.trim()
            failAll(
                new ControlError(
                    'component_daemon_unavailable',
                    `组件守护进程已退出（code ${code}）${tail ? `：${tail.slice(-300)}` : ''}`,
                    {status: 503, retryable: true},
                ),
            )
        })
        if (proc.stdin && typeof proc.stdin.on === 'function') {
            // 子进程提前退出时写 stdin 会 EPIPE：吞掉，由 exit 事件统一失败 pending 请求。
            proc.stdin.on('error', () => {
            })
        }
        return proc
    }

    function request(method, params = {}, opts = {}) {
        return new Promise((resolve, reject) => {
            let proc = child
            if (!proc || exited) {
                try {
                    proc = spawnDaemon()
                } catch (err) {
                    reject(err)
                    return
                }
            }
            seq += 1
            const id = seq
            const timeoutMs = Number(opts.timeoutMs) > 0 ? Number(opts.timeoutMs) : 30000
            const timer = setTimeout(() => {
                pending.delete(id)
                reject(
                    new ControlError('component_daemon_timeout', `组件守护进程响应超时（${method}）`, {
                        status: 504,
                        retryable: true,
                    }),
                )
            }, timeoutMs)
            if (typeof timer.unref === 'function') timer.unref()
            pending.set(id, {resolve, reject, timer})
            try {
                log(`[component-daemon] -> ${method}`)
                proc.stdin.write(`${JSON.stringify({id, method, params: params || {}})}\n`)
            } catch (err) {
                pending.delete(id)
                clearTimeout(timer)
                reject(
                    new ControlError('component_daemon_unavailable', `写入组件守护进程失败：${(err && err.message) || err}`, {
                        status: 503,
                        retryable: true,
                    }),
                )
            }
        })
    }

    function close() {
        const proc = child
        child = null
        exited = true
        failAll(new ControlError('component_daemon_unavailable', '组件守护进程已关闭', {status: 503, retryable: false}))
        if (proc && !proc.killed) {
            try {
                proc.kill()
            } catch {
                /* ignore */
            }
        }
    }

    return {request, close, stderrTail: () => stderrTail}
}

/**
 * 组件源（pageindex / langextract 安装源）环境变量注入。
 *
 * 优先级：进程环境已显式设置 CHIRON_COMPONENT_BASE_URL（或 CHIRON_LOCAL_ 别名）时尊重它；
 * 否则按候选目录顺序，选第一个真正含组件包（`<dir>/<name>/manifest.json`）的目录，以
 * CHIRON_COMPONENT_BASE_URL 注入组件守护进程。都找不到时返回空对象，保留 desktop-local
 * 原来的 source_unconfigured 明确提示，不伪造不存在的源。
 */
function resolveComponentEnv(options = {}) {
    const env = options.env && typeof options.env === 'object' ? options.env : process.env
    const configured = String(
        (env && (env.CHIRON_COMPONENT_BASE_URL || env.CHIRON_LOCAL_COMPONENT_BASE_URL)) || '',
    ).trim()
    if (configured) return {}
    const candidates = Array.isArray(options.candidates) ? options.candidates : []
    for (const raw of candidates) {
        const dir = String(raw || '').trim()
        if (!dir) continue
        if (!hasComponentPackages(dir)) continue
        return {CHIRON_COMPONENT_BASE_URL: dir}
    }
    return {}
}

function hasComponentPackages(dir) {
    for (const name of ['pageindex', 'langextract']) {
        try {
            if (fs.existsSync(path.join(dir, name, 'manifest.json'))) return true
        } catch {
            /* 目录不可读：继续看下一个候选 */
        }
    }
    return false
}

function createDesktopComponentDaemon(options = {}) {
    const launcher = options.launcher || {}
    if (!launcher.command) return null
    return createDaemonClient({
        spawn: options.spawn,
        command: launcher.command,
        cwd: launcher.cwd || process.cwd(),
        dataDir: String(options.dataDir || ''),
        env: options.env,
        log: options.log,
    })
}

module.exports = {
    COMPONENT_SPECS,
    ControlError,
    createComponentControl,
    startControlServer,
    createDaemonClient,
    createDesktopComponentDaemon,
    resolveComponentEnv,
    normalizeReasonCode,
    statusForCode,
}
