'use strict'
/**
 * `local-stack.cjs` 的契约测试：引导器 → 网关这条交接链路。
 *
 * 这条链路有两处"错了也很难看出来"的地方，都用用例钉住：
 *
 * 1. **引导器 stdout 是混合流**。它混着 alembic 的 `[Alembic] ...` 日志。若解析时
 *    用"包含某字符串"之类的模糊判断，日志里出现 `launcher-ready` 字样就会误判就绪，
 *    于是拿着空 DSN 去起网关 —— 用户看到的是网关报 PG 不可用，真因被埋掉。
 * 2. **APP_SECRET 不足 32 字符网关会直接拒绝启动**。在交接处校验，错误才指向真正原因；
 *    放行到网关侧，用户看到的是网关日志里一句 FATAL。
 */

const test = require('node:test')
const assert = require('node:assert/strict')
const { EventEmitter } = require('node:events')
const { PassThrough } = require('node:stream')
const fs = require('node:fs')
const http = require('node:http')
const os = require('node:os')
const path = require('node:path')

const stack = require('../local-stack.cjs')
const components = require('../components.cjs')

const VALID_SECRET = 'x'.repeat(32)

/** 让 PassThrough 的 'data' 事件（stderr 落地等）跑完一个宏任务 */
const tick = () => new Promise(resolve => setImmediate(resolve))

/** 假子进程：stdout/stderr 用 PassThrough，便于按行喂数据 */
function fakeChild() {
  const child = new EventEmitter()
  child.stdout = new PassThrough()
  child.stderr = new PassThrough()
  child.stdin = new PassThrough()
  child.pid = 4242
  child.exitCode = null
  child.kill = () => {
    child.exitCode = 0
    child.emit('exit', 0)
    return true
  }
  return child
}

function withFakeSpawn(t, child) {
  const calls = []
  stack._setDeps({
    spawn: (command, args, options) => {
      calls.push({ command, args, options })
      return child
    },
  })
  t.after(() => {
    stack._resetDeps()
    stack._resetState()
  })
  return calls
}

// ------------------------------------------------------------------ 行解析

test('parseLauncherLine 忽略 alembic 等非 JSON 日志行', () => {
  for (const line of [
    '[Alembic] Loaded .env from X:\\project\\Chiron\\.env',
    '[Alembic] Database URL: postgresql+psycopg2://postgres:***@127.0.0.1:1/chiron',
    'WARNING: something',
    '',
    '{ not json',
  ]) {
    assert.equal(stack.parseLauncherLine(line), null, `不该把 ${JSON.stringify(line)} 当成事件`)
  }
})

test('parseLauncherLine 认不出的事件返回 null（不误判就绪）', () => {
  assert.equal(stack.parseLauncherLine('{"event":"listening","port":123}'), null)
  assert.equal(stack.parseLauncherLine('{"event":"something-else"}'), null)
})

test('parseLauncherLine 解析 launcher-ready 的全部交接字段', () => {
  const line = JSON.stringify({
    event: 'launcher-ready',
    pg_dsn: 'postgresql://postgres:@127.0.0.1:50165/chiron',
    redis_addr: '127.0.0.1:50404',
    data_dir: 'C:\\data',
    pg_backend: 'embedded-pack',
    pg_port: 50165,
    redis_backend: 'bundled',
    redis_port: 50404,
    migration: { ok: true, revision: 'abc' },
    startup_ms: 5658.1,
  })

  const parsed = stack.parseLauncherLine(line)

  assert.equal(parsed.event, stack.LAUNCHER_READY_EVENT)
  assert.equal(parsed.pgDsn, 'postgresql://postgres:@127.0.0.1:50165/chiron')
  assert.equal(parsed.redisAddr, '127.0.0.1:50404')
  assert.equal(parsed.pgPort, 50165)
  assert.equal(parsed.redisPort, 50404)
  assert.equal(parsed.pgBackend, 'embedded-pack')
  assert.deepEqual(parsed.migration, { ok: true, revision: 'abc' })
})

test('parseLauncherLine 解析 launcher-error', () => {
  const parsed = stack.parseLauncherLine('{"event":"launcher-error","error":"RedisUnavailable: 找不到 redis-server"}')

  assert.equal(parsed.event, stack.LAUNCHER_ERROR_EVENT)
  assert.match(parsed.error, /找不到 redis-server/)
})

// ------------------------------------------------------------------ 网关环境

test('buildGatewayEnv 缺 DSN 时在交接处就报错', () => {
  assert.throws(
    () => stack.buildGatewayEnv({ pgDsn: '', redisAddr: '127.0.0.1:1' }, { appSecret: VALID_SECRET, port: 9000 }),
    /未提供 PostgreSQL DSN/,
  )
})

test('buildGatewayEnv 拒绝过短的 APP_SECRET', () => {
  assert.throws(
    () => stack.buildGatewayEnv({ pgDsn: 'postgresql://x' }, { appSecret: 'short', port: 9000 }),
    /至少需要 32 个字符/,
  )
})

test('buildGatewayEnv 拒绝非法端口', () => {
  assert.throws(
    () => stack.buildGatewayEnv({ pgDsn: 'postgresql://x' }, { appSecret: VALID_SECRET, port: 0 }),
    /端口非法/,
  )
})

test('buildGatewayEnv 把 DSN / 端口 / 密钥 / Redis 地址写成网关认的名字', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://postgres:@127.0.0.1:50165/chiron', redisAddr: '127.0.0.1:50404' },
    { appSecret: VALID_SECRET, port: 9100 },
  )

  assert.equal(env.POSTGRES_DSN, 'postgresql://postgres:@127.0.0.1:50165/chiron')
  assert.equal(env.PORT, '9100')
  assert.equal(env.APP_SECRET, VALID_SECRET)
  assert.equal(env.REDIS_ADDR, '127.0.0.1:50404')
})

test('buildGatewayEnv 默认只监听回环，避免桌面网关暴露到局域网', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )
  assert.equal(env.BIND_HOST, '127.0.0.1')

  // 显式设置时尊重调用方（团队/局域网场景）。
  const explicit = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: { BIND_HOST: '0.0.0.0' } },
  )
  assert.equal(explicit.BIND_HOST, '0.0.0.0')
})

test('buildGatewayEnv 无 Redis 地址时不写 REDIS_ADDR（交给网关自己的默认与报错）', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )

  // 环境里可能继承到用户设置的 REDIS_ADDR，这里只断言我们没主动覆盖成空串
  assert.notEqual(env.REDIS_ADDR, '')
})

test('buildGatewayEnv 打开本地会话引导：不打开就没有任何身份，本地模式只能停在未登录', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )

  assert.equal(env[stack.LOCAL_BOOTSTRAP_ENV], '1')
})

test('buildGatewayEnv 注入前端产物目录：网关据此托管 SPA，分享链接才有可打开的宿主', () => {
    const webRoot = 'C:\\app\\resources\\app.asar.unpacked\\dist'
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
      {appSecret: VALID_SECRET, port: 9100, env: {}, webRoot},
  )

    assert.equal(env.CHIRON_WEB_ROOT, webRoot)
})

test('buildGatewayEnv 没有 webRoot 时不写 CHIRON_WEB_ROOT（网关不托管，行为与引入前一致）', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )
  assert.equal(env.CHIRON_WEB_ROOT, undefined)
})

test('resolveWebRoot：打包态取 <resources>/app.asar.unpacked/dist，开发态取传入的 dist，找不到返回空串', () => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-webroot-'))
  try {
    const resourcesDir = path.join(base, 'resources')
      const unpackedDist = path.join(resourcesDir, 'app.asar.unpacked', 'dist')
      fs.mkdirSync(unpackedDist, {recursive: true})
      fs.writeFileSync(path.join(unpackedDist, 'index.html'), '<html></html>')

      // 打包态：<resources>/app.asar.unpacked/dist 优先于开发态 dist。
    const devDist = path.join(base, 'dist')
    fs.mkdirSync(devDist, { recursive: true })
    fs.writeFileSync(path.join(devDist, 'index.html'), '<html></html>')
      assert.equal(stack.resolveWebRoot({resourcesDir, devDist}), unpackedDist)

      // 旧布局 resources/web 不再被识别（asarUnpack 已取代额外复制）。
      fs.mkdirSync(path.join(resourcesDir, 'web'), {recursive: true})
      fs.writeFileSync(path.join(resourcesDir, 'web', 'index.html'), '<html></html>')

    // 目录存在但没有 index.html ⇒ 不算找到（"托管成功但永远 404"就是这个坑）。
      fs.rmSync(path.join(unpackedDist, 'index.html'))
    assert.equal(stack.resolveWebRoot({ resourcesDir, devDist }), devDist)
    fs.rmSync(path.join(devDist, 'index.html'))
    assert.equal(stack.resolveWebRoot({ resourcesDir, devDist }), '')
    // 什么都没传（纯 Node 环境没有 process.resourcesPath）也要安全返回空串。
    assert.equal(stack.resolveWebRoot({}), '')
  } finally {
    fs.rmSync(base, { recursive: true, force: true })
  }
})

test('buildGatewayEnv 未给 webRoot 时从 resourcesDir 探测，而不是各自拼路径', () => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-gwenv-'))
  try {
      const unpackedDist = path.join(base, 'app.asar.unpacked', 'dist')
      fs.mkdirSync(unpackedDist, {recursive: true})
      fs.writeFileSync(path.join(unpackedDist, 'index.html'), '<html></html>')

    const env = stack.buildGatewayEnv(
      { pgDsn: 'postgresql://x', redisAddr: '' },
      { appSecret: VALID_SECRET, port: 9100, env: {}, resourcesDir: base },
    )
      assert.equal(env.CHIRON_WEB_ROOT, unpackedDist)
  } finally {
    fs.rmSync(base, { recursive: true, force: true })
  }
})

test('buildGatewayEnv 强制关闭注册：本地模式没有任何"新账号"可注册', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )
  assert.equal(env[stack.DISABLE_REGISTRATION_ENV], '1')
})

test('buildGatewayEnv 不许调用方把 DISABLE_REGISTRATION 关掉（不同于 LOCAL_BOOTSTRAP 的口径）', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: { DISABLE_REGISTRATION: '0' } },
  )
  assert.equal(
    env[stack.DISABLE_REGISTRATION_ENV],
    '1',
    '显式传 0 也不行：这条正是要给本机堵死的口子',
  )
})

test('buildGatewayEnv 保留调用方显式给出的 LOCAL_BOOTSTRAP（含关闭）', () => {
  const env = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9100, env: { LOCAL_BOOTSTRAP: '0' } },
  )

  assert.equal(env[stack.LOCAL_BOOTSTRAP_ENV], '0')
})

// ------------------------------------------------------------------ 引导器握手

test('startLauncher 用 -m app.launcher 起进程，并在 ready 行后返回连接信息', async t => {
  const child = fakeChild()
  const calls = withFakeSpawn(t, child)

  const promise = stack.startLauncher({ launcher: { command: 'python', cwd: '/tmp' }, dataDir: '/tmp/data' })

  // 先喂一条 alembic 噪声行，确认它不会让人抢跑
  child.stdout.write('[Alembic] Loaded .env\n')
  child.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )

  const result = await promise

  assert.equal(calls.length, 1)
  assert.equal(calls[0].command, 'python')
  assert.deepEqual(calls[0].args, ['-m', 'app.launcher', '--data-dir', '/tmp/data'])
  // stdin 必须是 pipe：引导器靠 stdin EOF 判断父进程是否退出
  assert.equal(calls[0].options.stdio[0], 'pipe')
  assert.equal(result.info.pgDsn, 'postgresql://u@127.0.0.1:1/c')
  assert.equal(result.info.redisAddr, '127.0.0.1:2')
})

test('startLauncher 收到 launcher-error 事件时拒绝，并带上原因', async t => {
  const child = fakeChild()
  withFakeSpawn(t, child)

  const promise = stack.startLauncher({ launcher: { command: 'python' } })
  child.stdout.write(JSON.stringify({ event: 'launcher-error', error: 'RedisUnavailable: 找不到 redis-server' }) + '\n')

  await assert.rejects(promise, /找不到 redis-server/)
})

test('startLauncher 在未就绪就退出时拒绝（不假装成功）', async t => {
  const child = fakeChild()
  withFakeSpawn(t, child)

  const promise = stack.startLauncher({ launcher: { command: 'python' } })
  child.exitCode = 1
  child.emit('exit', 1)

  await assert.rejects(promise, /未就绪即退出/)
})

test('stopLauncher 通过关闭 stdin 请求正常退出', async t => {
  const child = fakeChild()
  withFakeSpawn(t, child)

  const promise = stack.startLauncher({ launcher: { command: 'python' } })
  child.stdout.write(JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u', redis_addr: '' }) + '\n')
  await promise

  // 引导器收到 EOF 后自行退出
  child.stdin.on('finish', () => {
    child.exitCode = 0
    child.emit('exit', 0)
  })

  assert.equal(await stack.stopLauncher(), true)
})

/**
 * ★ 回归：树杀那条路**不能**报"已回收"。
 *
 * 真机现场：应用退出后日志写 `local backend stopped go-stack（gateway=true engine=true
 * launcher=true）`，可 postgres 还在监听 64762。PG 是 `pg_ctl` 起的**非子进程**，
 * `killProcessTree` 收不到它 —— 只有引导器自己走到 `run()` 的 `finally` 才会 `pg.stop()`。
 * 所以"我们是靠树杀收的场"这件事必须原样上报，别让它伪装成一次正常停机。
 */
test('★ 回归：引导器不响应 stdin 时，树杀之后返回 false', async t => {
  const child = fakeChild()
  withFakeSpawn(t, child)

  const promise = stack.startLauncher({ launcher: { command: 'python' } })
  child.stdout.write(JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u', redis_addr: '' }) + '\n')
  await promise

  // 关 stdin 不退出（原 bug 的形状：Windows 上 EOF 侦测失效就是这个表现）
  let treeKilled = 0
  components._setDeps({
    killTree: target => {
      treeKilled += 1
      assert.equal(target, child, '收的必须是引导器那一棵树')
      // exit 必须**异步**到达：真实 taskkill 是同步调用的，但子进程的 exit 事件要等
      // 下一个 tick。同步 emit 会让紧接着注册的 waitExit 监听器错过这次事件，只能
      // 一路等到超时——而那个超时定时器是 unref 的，于是测试的 Promise 永远悬着。
      setImmediate(() => child.emit('exit', null, 'SIGKILL'))
      return true
    },
  })
  t.after(() => components._resetDeps())

  assert.equal(await stack.stopLauncher(30), false, '绕过引导器的 finally 却报已回收 = 谎报 PG 已停')
  assert.equal(treeKilled, 1, '宽限期后仍要收树，Redis 那类子进程得带走')
})

test('宽限期要够引导器停 Redis + pg_ctl -m fast', () => {
  // 给短了就会落到树杀那条路，而 PG 不在树里：等于每次退出都赌一次孤儿
  assert.ok(stack.LAUNCHER_EXIT_GRACE_MS >= 15000, `宽限期只有 ${stack.LAUNCHER_EXIT_GRACE_MS}ms`)
})

// ------------------------------------------------------------------ 引擎环境
//
// 引擎与网关的环境变量名**几乎全不一样**，写错不会有明显报错，只会让引擎连不上
// 库或压根起不来。这组用例把每个键钉住。

test('buildEngineEnv 缺 DSN 时在交接处就报错', () => {
  assert.throws(
    () => stack.buildEngineEnv({ pgDsn: '' }, { appSecret: VALID_SECRET, port: 9000 }),
    /未提供 PostgreSQL DSN/,
  )
})

test('buildEngineEnv 拒绝过短的 APP_SECRET', () => {
  assert.throws(
    () => stack.buildEngineEnv({ pgDsn: 'postgresql://x' }, { appSecret: 'short', port: 9000 }),
    /至少需要 32 个字符/,
  )
})

test('buildEngineEnv 用引擎认的变量名，并显式开降级模式', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://postgres:@127.0.0.1:50165/chiron', redisAddr: '127.0.0.1:50404' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )

  assert.equal(env.POSTGRES_DSN, 'postgresql://postgres:@127.0.0.1:50165/chiron')
  assert.equal(env.APP_SECRET, VALID_SECRET)
  // 引擎走 uvicorn，认 HTTP_HOST/HTTP_PORT；网关认的是 PORT
  assert.equal(env.HTTP_HOST, '127.0.0.1')
  assert.equal(env.HTTP_PORT, '9100')
  // **单机必须显式降级**：否则 verify_sandbox_backend 会在缺 SANDBOX_SERVICE_URL 时拒绝启动
  assert.equal(env.DEGRADED_MODE, 'true')
    // 只有本地桌面引擎可直连 cua-driver；远程/服务端引擎没有这个标记，改走设备桥。
    assert.equal(env.CHIRON_DESKTOP_LOCAL, '1')
  // 引擎要 URI 形态；引导器给的是 host:port
  assert.equal(env.REDIS_URL, 'redis://127.0.0.1:50404')
})

test('buildEngineEnv 不把已带 scheme 的 Redis 地址拼成两遍', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x', redisAddr: 'redis://127.0.0.1:50404' },
    { appSecret: VALID_SECRET, port: 9100, env: {} },
  )

  assert.equal(env.REDIS_URL, 'redis://127.0.0.1:50404')
})

/**
 * ★ 随包资产根必须进引擎环境。
 *
 * 桌面运行时 venv 实测**没有 pip**（`python -m pip` → `No module named pip`），
 * 依赖页的 `pip list` 因此整页 502。安装包随带的 uv 在
 * `resources/uv/<platform>/uv.exe`，引擎只能靠 `CHIRON_RESOURCES_DIR` 找到它 ——
 * 不注入就等于"有 uv 但用不上"，修复回落到"整页报错"。
 */
test('buildEngineEnv 注入 CHIRON_RESOURCES_DIR（否则引擎找不到随包 uv）', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    { appSecret: VALID_SECRET, port: 9100, env: {}, resourcesDir: 'C:\\Program Files\\Chiron\\resources' },
  )

  assert.equal(env.CHIRON_RESOURCES_DIR, 'C:\\Program Files\\Chiron\\resources')
})

test('buildEngineEnv 让显式 env 覆盖 CHIRON_RESOURCES_DIR（单测/运维钉值）', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    {
      appSecret: VALID_SECRET,
      port: 9100,
      env: { CHIRON_RESOURCES_DIR: 'D:\\pinned\\resources' },
      resourcesDir: 'C:\\Program Files\\Chiron\\resources',
    },
  )

  assert.equal(env.CHIRON_RESOURCES_DIR, 'D:\\pinned\\resources')
})

/** 随包资产的平台键：与 `local-stack.cjs` 的 `resourcePlatformKey` 同口径。 */
function bundledPlatformKey() {
  if (process.platform === 'win32') return 'win32-x64'
  if (process.platform === 'darwin') return process.arch === 'arm64' ? 'darwin-arm64' : 'darwin-x64'
  return 'linux-x64'
}

/**
 * ★ 随包 Chromium 的注入路径必须带平台键。
 *
 * 这是三处约定里的一处：`prepare_browsers.py` 把浏览器装到
 * `assets/playwright-browsers/<key>/chromium-*`、`electron-builder.yml` 原样搬到
 * `resources/playwright-browsers/<key>/`，引擎再从本函数注入的
 * `PLAYWRIGHT_BROWSERS_PATH` 找过去。三个 `<key>` 里任意一个缺了或拼错，
 * 引擎就看不到内置浏览器 —— 表现为"浏览器工具能用但走系统 Chrome"。
 */
test('★ buildEngineEnv 注入随包 Chromium 路径，且带平台键', () => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-browsers-'))
  try {
    const keyed = path.join(base, 'playwright-browsers', bundledPlatformKey(), 'chromium-1255')
    fs.mkdirSync(keyed, { recursive: true })

    const env = stack.buildEngineEnv(
      { pgDsn: 'postgresql://x', redisAddr: '' },
      { appSecret: VALID_SECRET, port: 9100, env: {}, resourcesDir: base },
    )

    assert.equal(env.PLAYWRIGHT_BROWSERS_PATH, path.join(base, 'playwright-browsers', bundledPlatformKey()))
  } finally {
    fs.rmSync(base, { recursive: true, force: true })
  }
})

test('buildEngineEnv 不注入缺平台键的旧布局（那会让引擎找错地方）', () => {
  // 目录存在但不是 Playwright 期望的布局：注入它比不注入更糟 —— 引擎会"配了却用不上"，
  // 静默回退系统 Chrome，而构建期一切正常。
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-browsers-flat-'))
  try {
    fs.mkdirSync(path.join(base, 'playwright-browsers', 'chromium-1255'), { recursive: true })

    const env = stack.buildEngineEnv(
      { pgDsn: 'postgresql://x', redisAddr: '' },
      { appSecret: VALID_SECRET, port: 9100, env: {}, resourcesDir: base },
    )

    assert.equal(env.PLAYWRIGHT_BROWSERS_PATH, undefined)
  } finally {
    fs.rmSync(base, { recursive: true, force: true })
  }
})

test('buildEngineEnv 没有随包浏览器时不注入 PLAYWRIGHT_BROWSERS_PATH', () => {
  // 开发态（无 resources/playwright-browsers）不写这一项：留给 Playwright 的默认缓存，
  // 与引入内置浏览器之前的行为一致。
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-browsers-none-'))
  try {
    const env = stack.buildEngineEnv(
      { pgDsn: 'postgresql://x', redisAddr: '' },
      { appSecret: VALID_SECRET, port: 9100, env: {}, resourcesDir: base },
    )

    assert.equal(env.PLAYWRIGHT_BROWSERS_PATH, undefined)
  } finally {
    fs.rmSync(base, { recursive: true, force: true })
  }
})

test('buildEngineEnv 让显式 env 覆盖 PLAYWRIGHT_BROWSERS_PATH', () => {
  const base = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-browsers-pin-'))
  try {
    fs.mkdirSync(path.join(base, 'playwright-browsers', bundledPlatformKey(), 'chromium-1255'), {
      recursive: true,
    })

    const env = stack.buildEngineEnv(
      { pgDsn: 'postgresql://x', redisAddr: '' },
      {
        appSecret: VALID_SECRET,
        port: 9100,
        env: { PLAYWRIGHT_BROWSERS_PATH: '/pinned/browsers' },
        resourcesDir: base,
      },
    )

    assert.equal(env.PLAYWRIGHT_BROWSERS_PATH, '/pinned/browsers')
  } finally {
    fs.rmSync(base, { recursive: true, force: true })
  }
})

/**
 * ★ 引擎功能开关必须真的进 spawn 的 env。
 *
 * 只把开关写进 `engine-env.json` 是不够的 —— 引擎读的是**进程环境变量**。
 * 这一段先前缺失时的真机表现：用户在界面上打开了定时接管，重启后依旧什么都不发生，
 * 因为 `buildEngineEnv` 从没把 `SUPERAGENT_TAKEOVER_ENABLED` 传下去，
 * 引擎一直用默认 `false`，而链路上没有任何一处会报错。
 */
test('★ 引擎开关进入 spawn env（superagent 不能永远是关的）', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    {
      appSecret: VALID_SECRET,
      port: 9100,
      env: {},
      engineToggles: { SUPERAGENT_TAKEOVER_ENABLED: true },
    },
  )

  assert.equal(env.SUPERAGENT_TAKEOVER_ENABLED, 'true')
})

test('显式关掉的开关下发 false，与"从没配过"可区分', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    {
      appSecret: VALID_SECRET,
      port: 9100,
      env: {},
      engineToggles: { SUPERAGENT_TAKEOVER_ENABLED: false },
    },
  )

  assert.equal(env.SUPERAGENT_TAKEOVER_ENABLED, 'false')
})

test('没配开关就不往 env 里塞（留给引擎默认值）', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    { appSecret: VALID_SECRET, port: 9100, env: {}, engineToggles: {} },
  )

  assert.equal(env.SUPERAGENT_TAKEOVER_ENABLED, undefined)
})

/**
 * 开关**不能**覆盖安全边界。
 *
 * `APP_SECRET` 是本地模式派生 JWT / INTERNAL_TOKEN 的种子，`SANDBOX_BACKEND` 决定
 * 隔离是否成立。配置文件是用户可手改的，所以过滤必须发生在 `buildEngineEnv` 里，
 * 而不是指望写入侧拦得住。
 */
test('★ 白名单外的键即使写进配置也不会进 env', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    {
      appSecret: VALID_SECRET,
      port: 9100,
      env: {},
      engineToggles: { APP_SECRET: 'hijacked', SANDBOX_BACKEND: 'none', PATH: 'C:\\evil' },
    },
  )

  assert.equal(env.APP_SECRET, VALID_SECRET, 'APP_SECRET 必须仍是壳层生成的那个')
  assert.equal(env.SANDBOX_BACKEND, 'local', '隔离后端不能被配置改成 none')
})

test('options.env 优先级最高（单测与 ops 要把值钉死）', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    {
      appSecret: VALID_SECRET,
      port: 9100,
      env: { SUPERAGENT_TAKEOVER_ENABLED: 'pinned' },
      engineToggles: { SUPERAGENT_TAKEOVER_ENABLED: true },
    },
  )

  assert.equal(env.SUPERAGENT_TAKEOVER_ENABLED, 'pinned')
})


// ------------------------------------------------------------ 本地模式身份密钥

/**
 * 事故形状（真机）：打包态网关的 cwd 在仓库树里，`config/config.go::loadDotEnv` 的
 * `findFileUpward` 会一路往上找到文件系统根，命中开发用 `.env` 里的
 * `JWT_SECRET` / `INTERNAL_TOKEN`（显式配置优先于派生）；而引擎的
 * `app/config.py::_find_env_file` 只从自己的包目录往上找 3 层，打包态找不到，
 * 于是按 APP_SECRET 老实派生。两侧各信一个 token：网关→引擎全线 401。
 *
 * 口径钉在这里：值来自**同一个表达式**，且不因为继承来的环境而改变。
 */

function envOfGateway() {
  return stack.buildGatewayEnv({ pgDsn: 'postgresql://x' }, { appSecret: VALID_SECRET, port: 9100, env: {} })
}

test('派生口径与 Go / Python 逐字一致（跨语言黄金向量）', () => {
  // 由 python 侧真实实现算出：base64.urlsafe_b64encode(HMAC_SHA256('x'*32, domain)).rstrip('=')
  // go 侧同口径见 config/derive_subsecret_test.go 的同一组向量
  assert.equal(
    stack.deriveSubsecret(VALID_SECRET, 'chiron-jwt'),
    'SYvVXpKr8n5cZ_vf3u_0XzzekZyu1aXr-v225-TQbTg',
  )
  assert.equal(
    stack.deriveSubsecret(VALID_SECRET, 'chiron-internal'),
    'BzcOjSRtC43_-5jEb9X-OwD3Degb-CMKy8RwVEyQ9ok',
  )
  // base64url 且**无 padding**：Go 用 RawURLEncoding、Python 把 '=' 剥掉，多一个 '=' 就是 401
  assert.match(stack.deriveSubsecret(VALID_SECRET, 'chiron-internal'), /^[A-Za-z0-9_-]{43}$/)
})

test('网关与引擎拿到同一个 INTERNAL_TOKEN / JWT_SECRET', () => {
  const gatewayEnv = envOfGateway()
  const engineEnv = stack.buildEngineEnv({ pgDsn: 'postgresql://x' }, { appSecret: VALID_SECRET, port: 9200, env: {} })

  assert.equal(gatewayEnv.INTERNAL_TOKEN, engineEnv.INTERNAL_TOKEN)
  assert.equal(gatewayEnv.JWT_SECRET, engineEnv.JWT_SECRET)
  assert.equal(gatewayEnv.INTERNAL_TOKEN, 'BzcOjSRtC43_-5jEb9X-OwD3Degb-CMKy8RwVEyQ9ok')
  assert.equal(engineEnv.JWT_SECRET, 'SYvVXpKr8n5cZ_vf3u_0XzzekZyu1aXr-v225-TQbTg')
})

test('继承来的同名变量不能把两侧推开：本地模式的密钥只由 APP_SECRET 决定', () => {
  // 开发机上 shell / .env 加载器留下的旧值必须被覆盖，否则又是一次"各信各的"
  const poisoned = { JWT_SECRET: 'stale-jwt-from-shell', INTERNAL_TOKEN: 'stale-internal-from-shell' }

  const gatewayEnv = stack.buildGatewayEnv(
    { pgDsn: 'postgresql://x' },
    { appSecret: VALID_SECRET, port: 9100, env: { ...poisoned } },
  )
  const engineEnv = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x' },
    { appSecret: VALID_SECRET, port: 9200, env: { ...poisoned } },
  )

  assert.notEqual(gatewayEnv.INTERNAL_TOKEN, poisoned.INTERNAL_TOKEN)
  assert.equal(gatewayEnv.INTERNAL_TOKEN, engineEnv.INTERNAL_TOKEN)
  assert.equal(gatewayEnv.JWT_SECRET, engineEnv.JWT_SECRET)
})

test('换一个 APP_SECRET，两个子进程的密钥一起变（不留旧值）', () => {
  const other = 'y'.repeat(48)
  const gatewayEnv = stack.buildGatewayEnv({ pgDsn: 'postgresql://x' }, { appSecret: other, port: 9100, env: {} })
  const engineEnv = stack.buildEngineEnv({ pgDsn: 'postgresql://x' }, { appSecret: other, port: 9200, env: {} })

  assert.equal(gatewayEnv.INTERNAL_TOKEN, stack.deriveSubsecret(other, 'chiron-internal'))
  assert.equal(gatewayEnv.INTERNAL_TOKEN, engineEnv.INTERNAL_TOKEN)
  assert.notEqual(engineEnv.JWT_SECRET, 'SYvVXpKr8n5cZ_vf3u_0XzzekZyu1aXr-v225-TQbTg')
})

// ------------------------------------------------------------------ 引擎进程

/** 替换全局 fetch：本模块的探针都走 fetch，不打真实网络。返回原始实现供用例按需转发。 */
function mockFetch(t, handler) {
  const original = globalThis.fetch
  globalThis.fetch = handler
  t.after(() => {
    globalThis.fetch = original
  })
  return original
}

test('startEngine 没有启动信息时返回 ok:false，且不 spawn', async t => {
  const calls = withFakeSpawn(t, fakeChild())

  const result = await stack.startEngine({ pgDsn: 'postgresql://x' }, { appSecret: VALID_SECRET })

  assert.equal(result.ok, false)
  assert.equal(result.reason, 'no-launch')
  assert.equal(calls.length, 0)
})

test('startEngine 探测到 /healthz 后返回可交给网关的地址', async t => {
  const child = fakeChild()
  const calls = withFakeSpawn(t, child)
  const probed = []
  mockFetch(t, async url => {
    probed.push(String(url))
    return { ok: true, json: async () => ({}) }
  })

  const result = await stack.startEngine(
    { pgDsn: 'postgresql://x', redisAddr: '127.0.0.1:2' },
    { appSecret: VALID_SECRET, port: 9300, engine: { command: 'py', args: ['-m', 'app.main'], cwd: '/' }, intervalMs: 1 },
  )

  assert.equal(result.ok, true)
  // 网关要的是 host:port（不含 scheme），这里给了带 scheme 的就会连不上
  assert.equal(result.address, '127.0.0.1:9300')
  assert.equal(calls[0].command, 'py')
  assert.deepEqual(calls[0].args, ['-m', 'app.main'])
  // 判"活着"只认 /healthz：降级模式下 /readyz 的语义与网关的 /ready 不同
  assert.ok(probed.some(u => u.endsWith('/healthz')), `探针应打 /healthz，实际：${probed.join(',')}`)
})

test('startEngine 进程立即退出时返回 ok:false 并带上 stderr', async t => {
  const child = fakeChild()
  withFakeSpawn(t, child)
  mockFetch(t, async () => ({ ok: false }))

  const promise = stack.startEngine(
    { pgDsn: 'postgresql://x' },
    { appSecret: VALID_SECRET, port: 9301, engine: { command: 'py', cwd: '/' }, intervalMs: 1 },
  )
  child.stderr.write('ModuleNotFoundError: No module named "pydantic_ai"\n')
  child.exitCode = 1
  child.emit('exit', 1)

  const result = await promise

  assert.equal(result.ok, false)
  assert.equal(result.reason, 'exited')
  // stderr 必须带回去：缺依赖与端口占用都只能从这里看出来
  assert.match(result.stderrTail, /pydantic_ai/)
})

// ------------------------------------------------------------------ 整栈编排

/** 让 spawn 按调用顺序返回不同假子进程（引导器 / 引擎 / 网关） */
function withSpawnQueue(t, children) {
  const calls = []
  stack._setDeps({
    spawn: (command, args, options) => {
      calls.push({ command, args, options })
      const child = children[calls.length - 1]
      assert.ok(child, `意外的第 ${calls.length} 次 spawn：${command}`)
      return child
    },
  })
  t.after(() => {
    stack._resetDeps()
    stack._resetState()
  })
  return calls
}

/** 网关的就绪探针：/health 只证明活着，/ready 要求 PG 与 Redis 都 up */
function gatewayFetch(url) {
  const u = String(url)
  if (u.endsWith('/ready')) {
    return { ok: true, json: async () => ({ success: true, data: { postgres: 'up', redis: 'up' } }) }
  }
  return { ok: true, json: async () => ({}) }
}

test('startLocalStack 按 引导器 → 引擎 → 网关 的顺序起，并把引擎地址交给网关', async t => {
  const launcherChild = fakeChild()
  const engineChild = fakeChild()
  const gatewayChild = fakeChild()
  const calls = withSpawnQueue(t, [launcherChild, engineChild, gatewayChild])
  mockFetch(t, async url => gatewayFetch(url))

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9400,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9401,
    intervalMs: 1,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )

  const result = await promise

  assert.equal(result.engine.ok, true)
  // 顺序不变量：引擎必须先于网关，否则网关起来时拿不到地址
  assert.deepEqual(calls[0].args.slice(0, 2), ['-m', 'app.launcher'])
  assert.deepEqual(calls[1].args, ['-m', 'app.main'])
  assert.equal(calls[2].command, 'gateway.exe')
  // 全仓唯一写 PYTHON_ENGINE_ADDRESS 的地方，错了网关就建不出客户端
  assert.equal(calls[2].options.env.PYTHON_ENGINE_ADDRESS, '127.0.0.1:9401')
})

test('引擎起不来就是整栈失败：不悄悄降级成"没有引擎的本地模式"', async t => {
  const launcherChild = fakeChild()
  const engineChild = fakeChild()
  const gatewayChild = fakeChild()
  // 真实引导器收到 stdin EOF 后自行退出（见 launcher.py::_watch_stdin_eof）。
  // 不模拟这一条，回滚就要在 waitExit 里干等满 8s。
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  const calls = withSpawnQueue(t, [launcherChild, engineChild, gatewayChild])
  mockFetch(t, async () => ({ ok: false })) // 引擎永远不健康

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9400,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', cwd: '/' },
    enginePort: 9401,
    intervalMs: 1,
    timeoutMs: 60,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )

  // PG、Redis、引擎三者同级：引擎缺席不是"少几个页面"，而是本地模式不可用
  await assert.rejects(promise, /python-engine 未能启动/)
  // 网关不该被拉起：起了它就会用一个不存在的引擎地址对外提供服务
  assert.equal(calls.length, 2, `只该 spawn 引导器与引擎，实际 ${calls.length} 次`)
  // 已启动的部分必须回滚，否则下次启动会撞上残留的 postmaster
  const state = stack.getStackState()
  assert.equal(state.launcher, null, '引导器应已被停掉')
  assert.equal(state.engine, null, '引擎应已被停掉')
})

test('引擎起不来时 stderr 尾部拼进错误：那是唯一能区分缺依赖与配置错的证据', async t => {
  const launcherChild = fakeChild()
  const engineChild = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  withSpawnQueue(t, [launcherChild, engineChild, fakeChild()])
  mockFetch(t, async () => ({ ok: false }))

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9410,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', cwd: '/' },
    enginePort: 9411,
    intervalMs: 1,
    timeoutMs: 200,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  // 等引擎真的被 spawn 出来再喂退出：早一步 emit 时监听器还没挂上，
  // 那条 exit 会落到无人监听的子进程上，用例就变成"超时失败"而不是"退出失败"。
  for (let i = 0; i < 20 && !stack.getStackState().engine; i += 1) await tick()
  engineChild.stderr.write('ModuleNotFoundError: No module named "pymupdf"\n')
  await tick()
  engineChild.exitCode = 1
  engineChild.emit('exit', 1)

  await assert.rejects(promise, err => {
    assert.match(err.message, /python-engine 未能启动/)
    // "引擎未能启动"这种消息用户没法照着修；缺哪个模块必须直接出现在消息里
    assert.match(err.message, /pymupdf/, '错误消息要带 stderr 尾部')
    assert.equal(err.reason, 'exited')
    return true
  })
  // 失败结论落在状态里（这个字段以前是死的）：组件管理页与日志才有的可展示
  assert.equal(stack.getStackState().engineFailure.reason, 'exited')
})

// ---------------------------------------------------- 引擎回调网关的地址（GATEWAY_INTERNAL_URL）

test('buildEngineEnv 给定网关端口时写下真实回调地址，而不是让引擎用默认的 8080', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9200, gatewayPort: 9100, env: {} },
  )

  assert.equal(env.GATEWAY_INTERNAL_URL, 'http://127.0.0.1:9100')
})

test('buildEngineEnv 不知道网关端口时不写这一项（写了就是替引擎编一个地址）', () => {
  const env = stack.buildEngineEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9200, env: {} },
  )

  assert.equal(env.GATEWAY_INTERNAL_URL, undefined)
})

test('startLocalStack 把网关端口预先告诉引擎：引擎先起，URL 只能 spawn 时给全', async t => {
  const launcherChild = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  const calls = withSpawnQueue(t, [launcherChild, fakeChild(), fakeChild()])
  mockFetch(t, async url => gatewayFetch(url))

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9460,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9461,
    intervalMs: 1,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  await promise

  // calls[1] = 引擎，calls[2] = 网关：两边必须落在同一个端口上
  assert.equal(calls[1].options.env.GATEWAY_INTERNAL_URL, 'http://127.0.0.1:9460')
  assert.equal(calls[2].options.env.PORT, '9460')
})

test('startLocalStack 在没给定端口时先挑一个，并同时告诉引擎和网关', async t => {
  const launcherChild = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  const original = components.pickFreePort
  components.pickFreePort = async () => 9777
  t.after(() => {
    components.pickFreePort = original
  })
  const calls = withSpawnQueue(t, [launcherChild, fakeChild(), fakeChild()])
  mockFetch(t, async url => gatewayFetch(url))

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9778,
    intervalMs: 1,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  await promise

  assert.equal(calls[1].options.env.GATEWAY_INTERNAL_URL, 'http://127.0.0.1:9777')
  assert.equal(calls[2].options.env.PORT, '9777')
})

test('网关没能落在预定端口就失败：引擎已经按前者配置，将就是静默半残', async t => {
  const launcherChild = fakeChild()
  const gatewayFirst = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  const original = components.pickFreePort
  components.pickFreePort = async () => 9555
  t.after(() => {
    components.pickFreePort = original
  })
  const calls = withSpawnQueue(t, [launcherChild, fakeChild(), gatewayFirst, fakeChild()])
  // 预定的 9500 怎么都不就绪（像被别的进程占着），换到 9555 才通
  mockFetch(t, async url => (String(url).includes('127.0.0.1:9500/') ? { ok: false } : gatewayFetch(url)))

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9500,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9501,
    intervalMs: 1,
    timeoutMs: 40,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )

  for (let i = 0; i < 200 && calls.length < 3; i += 1) await tick()
  gatewayFirst.stderr.write('2026/11/01 listen tcp 127.0.0.1:9500: bind: address in use\n')

  await assert.rejects(promise, err => {
    assert.match(err.message, /没能落在预定端口 9500/)
    assert.match(err.message, /9555/)
    assert.equal(err.reason, 'gateway-port-drift')
    return true
  })
})

// ------------------------------------------------------------------ 引擎运行中退出
//
// 网关对引擎是**按请求解析地址**、不探活也不熔断：引擎崩了之后网关还是照常应答，
// 用户看到的只是"发消息就报服务暂时不可用"。真正的原因只有子进程的退出码知道，
// 所以这条通知通道必须有；同时主动关停不能报故障，否则每次正常退出应用都会弹崩溃窗。

/** 起一个"引导器 + 引擎 + 网关都就绪"的假栈，返回引擎子进程与退出通知记录 */
async function startAndReady(t, { portBase = 9420 } = {}) {
  const launcherChild = fakeChild()
  const engineChild = fakeChild()
  const gatewayChild = fakeChild()
  // 真实引导器收到 stdin EOF 后自行退出；回滚时靠这条不等满超时
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  withSpawnQueue(t, [launcherChild, engineChild, gatewayChild])
  mockFetch(t, async url => gatewayFetch(url))

  const notices = []
  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: portBase,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: portBase + 1,
    intervalMs: 1,
    onEngineExit: info => notices.push(info),
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  const result = await promise
  return { engineChild, notices, result }
}

test('引擎就绪后自己退出 ⇒ 立刻通知，带退出码与 stderr 尾部', async t => {
  const { engineChild, notices } = await startAndReady(t)

  engineChild.stderr.write('RuntimeError: boom\n')
  await tick()
  engineChild.emit('exit', 3)

  assert.equal(notices.length, 1, '引擎崩了必须有一次通知')
  assert.equal(notices[0].code, 3)
  assert.match(notices[0].stderrTail, /boom/)
  assert.equal(notices[0].address, '127.0.0.1:9421')
  assert.ok(notices[0].at, '要带时间戳，日志里才排得出顺序')

  // 只通知一次：反复崩不该弹一串窗
  engineChild.emit('exit', 4)
  assert.equal(notices.length, 1, '退出通知只能有一条')
})

test('信号杀死引擎也要报：退出码为 null 时不能当成正常退出', async t => {
  const { engineChild, notices } = await startAndReady(t, { portBase: 9430 })

  engineChild.emit('exit', null, 'SIGKILL')

  assert.equal(notices.length, 1)
  assert.equal(notices[0].code, null)
  assert.equal(notices[0].signal, 'SIGKILL', 'OOM 杀手只有信号可查，丢了就没法定因')
})

test('主动关停引擎不通知（正常退出应用不该弹"引擎已停止"）', async t => {
  const { engineChild, notices } = await startAndReady(t, { portBase: 9440 })

  await stack.stopEngine()
  engineChild.stderr.write('shutting down\n')
  await tick()

  assert.equal(notices.length, 0, '我们让它退的，不算故障')
})


// ------------------------------------------------------- 崩溃自愈（接线级）
//
// supervisor.test.cjs 用假时钟测的是**决策**；这里测的是**接线**：崩溃事件真的送到了
// 监督器、重启真的落在原端口、主动关停真的不会被误判成崩溃。决策对而接线断过一次
// （`watchGatewayExit(gatewayResult.record)` 里 record 根本不存在），所以这层必须单独钉住。

/** 等到条件成立或超时：重启走 setTimeout + 多次 await，步数不固定 */
async function waitFor(predicate, { timeoutMs = 3000, label = 'condition' } = {}) {
  const deadline = Date.now() + timeoutMs
  while (Date.now() < deadline) {
    if (predicate()) return true
    await new Promise(resolve => setTimeout(resolve, 5))
  }
  throw new Error('等待超时：' + label)
}

/**
 * 起一套栈，并把监督器退避压到 0。
 *
 * 真实退避是 1/2/4 秒，用例没必要真的等；`stableMs` 放大到 1 分钟，免得跑得慢一点
 * 就被判成"已稳定"把预算清零，让"连续崩溃"的用例变成偶发通过。
 * `extraChildren` 是给"重启"那几次 spawn 预留的假子进程。
 */
async function startWithSupervisor(t, { portBase = 9460, extraChildren = [] } = {}) {
  const launcherChild = fakeChild()
  const engineChild = fakeChild()
  const gatewayChild = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  const calls = withSpawnQueue(t, [launcherChild, engineChild, gatewayChild, ...extraChildren])
  mockFetch(t, async url => gatewayFetch(url))

  const giveUps = []
  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: portBase,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: portBase + 1,
    intervalMs: 1,
    onSupervisorGiveUp: (role, info) => giveUps.push({ role, info }),
    supervisorOptions: { backoffMs: [0], stableMs: 60_000 },
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  await promise
  return { calls, engineChild, gatewayChild, giveUps }
}

test('★ 引擎运行中崩溃 ⇒ 在原端口上自动重建', async t => {
  const { calls, engineChild } = await startWithSupervisor(t, {
    portBase: 9460,
    extraChildren: [fakeChild()],
  })
  const before = calls.length

  engineChild.emit('exit', 1)

  await waitFor(() => calls.length > before, { label: '引擎被重建' })

  const rebuilt = calls[calls.length - 1]
  assert.equal(rebuilt.command, 'py-engine', '重建的必须是引擎')
  assert.equal(
    rebuilt.options.env.HTTP_PORT,
    '9461',
    '必须在原端口重建：网关的 PYTHON_ENGINE_ADDRESS 已按这个端口写死，换号等于让网关对着空气发请求',
  )
})

test('★ 重建出来的进程再崩一次，也照样能自愈（监听要重挂）', async t => {
  const second = fakeChild()
  const { calls, engineChild } = await startWithSupervisor(t, {
    portBase: 9470,
    extraChildren: [second],
  })
  const before = calls.length

  engineChild.emit('exit', 1)
  await waitFor(() => calls.length > before, { label: '第一次重建' })

  // `once('exit')` 已随旧 child 消失；不重挂的话这里就再也等不到第二次重建，
  // "能自愈"退化成"能自愈一次"。
  second.emit('exit', 1)
  await waitFor(() => calls.length > before + 1, { label: '第二次重建' })

  assert.equal(calls[calls.length - 1].command, 'py-engine')
})

test('★ 网关运行中崩溃 ⇒ 也自动重建（此前这一侧完全没人管）', async t => {
  const { calls, gatewayChild } = await startWithSupervisor(t, {
    portBase: 9490,
    extraChildren: [fakeChild()],
  })
  const before = calls.length

  gatewayChild.emit('exit', 1)

  await waitFor(() => calls.length > before, { label: '网关被重建' })

  const rebuilt = calls[calls.length - 1]
  assert.equal(rebuilt.command, 'gateway.exe', '重建的必须是网关')
  assert.equal(
    rebuilt.options.env.PORT,
    '9490',
    '网关也必须原端口重建：引擎的 GATEWAY_INTERNAL_URL 已经写死了这个端口',
  )
})

test('★ 主动关停引擎 ⇒ 不自愈（退出应用后不该留下后台引擎）', async t => {
  const { calls } = await startWithSupervisor(t, { portBase: 9510 })
  const before = calls.length

  await stack.stopEngine()
  await new Promise(resolve => setTimeout(resolve, 80))

  assert.equal(calls.length, before, '主动关停不是崩溃，重建会让"退出应用"变成"后台还留着引擎"')
})

test('★ stopLocalStack 会拆掉自愈：关停过程中不会被一边杀一边重启', async t => {
  const { calls } = await startWithSupervisor(t, { portBase: 9530 })
  const before = calls.length

  await stack.stopLocalStack()
  await new Promise(resolve => setTimeout(resolve, 80))

  assert.equal(calls.length, before, '关停流程里逐个子进程 kill 必须不被当成崩溃')
})

// ------------------------------------------------------- 知识库服务的端口 / endpoint 契约

async function waitForKnowledgeSpawn(calls, count) {
  for (let i = 0; i < 200 && calls.length < count; i += 1) await tick()
  assert.ok(calls.length >= count, `等待第 ${count} 次 spawn 超时，实际 ${calls.length} 次`)
}

test('★ pageindex 初次冲突换号后引擎使用新 endpoint，后续重启锁定该端口', async t => {
  const launcherChild = fakeChild()
  const knowledgeFirst = fakeChild()
  const knowledgeSecond = fakeChild()
  const knowledgeRestart = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  // 引导器 → pageindex(:9600 失败) → pageindex(:9602) → worker → 引擎 → 网关 → 手动重启
  const calls = withSpawnQueue(t, [
    launcherChild,
    knowledgeFirst,
    knowledgeSecond,
    fakeChild(),
    fakeChild(),
    fakeChild(),
    knowledgeRestart,
  ])
  let knowledgeHealth = false
  mockFetch(t, async url => {
    const u = String(url)
    if ((u.includes(':9600/healthz') || u.includes(':9602/healthz')) && !knowledgeHealth) {
      return { ok: false }
    }
    return gatewayFetch(url)
  })

  const originalPickFreePort = components.pickFreePort
  let picks = 0
  components.pickFreePort = async () => {
    picks += 1
    return 9602
  }
  t.after(() => {
    components.pickFreePort = originalPickFreePort
  })

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9601,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9603,
    knowledge: { command: 'pageindex', args: ['-m', 'app.main'], cwd: '/' },
    knowledgePort: 9600,
    intervalMs: 1,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )

  await waitForKnowledgeSpawn(calls, 2)
  knowledgeFirst.stderr.write('listen tcp 127.0.0.1:9600: bind: address already in use\n')
  await tick()
  knowledgeFirst.exitCode = 1
  knowledgeFirst.emit('exit', 1)
  knowledgeHealth = true // 换号后的 :9602 正常监听

  await promise

  assert.equal(picks, 1, '只有初次启动允许冲突换号')
  assert.deepEqual(calls[2].args.slice(-2), ['--port', '9602'])
  assert.equal(calls[2].options.env.PAGEINDEX_PORT, '9602')
  assert.equal(
    calls[4].options.env.KNOWLEDGE_SERVICE_URL,
    'http://127.0.0.1:9602',
    '引擎必须拿到初次换号后的真实 endpoint，而不是原始 :9600',
  )

  // 运行中重启再遇冲突：禁止偷偷换到 :9603/其它端口，让引擎继续连旧地址。
  knowledgeHealth = false
  const restarting = stack.restartProcess('knowledge')
  await waitForKnowledgeSpawn(calls, 7)
  knowledgeRestart.stderr.write('listen tcp 127.0.0.1:9602: bind: address already in use\n')
  await tick()
  knowledgeRestart.exitCode = 1
  knowledgeRestart.emit('exit', 1)

  const restarted = await restarting
  assert.equal(restarted.ok, false)
  assert.match(restarted.message, /保持引擎 endpoint :9602/)
  assert.equal(picks, 1, '运行中重启不得挑选新端口')
  assert.equal(calls.length, 7, '失败后不应再拉起一个换号后的 pageindex')
  assert.equal(calls[4].options.env.KNOWLEDGE_SERVICE_URL, 'http://127.0.0.1:9602')
})

test('★ pageindex 初次启动失败也预留端口，后续同端口重启即可被引擎使用', async t => {
  const launcherChild = fakeChild()
  const knowledgeFailed = fakeChild()
  const knowledgeRestart = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  // 引导器 → pageindex(失败) → 引擎 → 网关 → pageindex(同端口恢复) → worker
  const calls = withSpawnQueue(t, [
    launcherChild,
    knowledgeFailed,
    fakeChild(),
    fakeChild(),
    knowledgeRestart,
    fakeChild(),
  ])
  let knowledgeHealth = false
  mockFetch(t, async url => {
    const u = String(url)
    if (u.includes(':9610/healthz') && !knowledgeHealth) return { ok: false }
    return gatewayFetch(url)
  })

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9611,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9612,
    knowledge: { command: 'pageindex', args: ['-m', 'app.main'], cwd: '/' },
    knowledgePort: 9610,
    intervalMs: 1,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )

  await waitForKnowledgeSpawn(calls, 2)
  knowledgeFailed.stderr.write('ModuleNotFoundError: pageindex dependency missing\n')
  await tick()
  knowledgeFailed.exitCode = 1
  knowledgeFailed.emit('exit', 1)
  await promise

  assert.equal(
    calls[2].options.env.KNOWLEDGE_SERVICE_URL,
    'http://127.0.0.1:9610',
    '可选组件失败不能把引擎的本地 endpoint 留成空值',
  )

  knowledgeHealth = true
  const restarting = stack.restartProcess('knowledge')
  await waitForKnowledgeSpawn(calls, 5)
  const restarted = await restarting
  assert.equal(restarted.ok, true)
  assert.equal(restarted.port, 9610)
  assert.deepEqual(calls[4].args.slice(-2), ['--port', '9610'])
  assert.equal(calls[4].options.env.PAGEINDEX_PORT, '9610')
})

// ------------------------------------------------------- 知识库服务的复用 / 占用判定
//
// 端口是**跨重启固定**的：引擎的 `KNOWLEDGE_SERVICE_URL` 在 spawn 时就写死了。上一轮
// 异常退出后 pageindex 往往还活着并占着它 —— 直接 spawn 只会拿到 `bind: address
// already in use`，而它恰恰最该被复用；反过来，占端口的也可能是**无关程序**，
// 绝不能因为"端口被占"就杀掉它。下面几条用例分别钉住这三条路径。

/** pageindex `/healthz` 的可信样例（字段定义见 pageindex-service/app/search_api.py） */
const PAGEINDEX_HEALTH = {
  ok: true,
  status: 'ready',
  service: 'pageindex-search',
  engine: 'pageindex==0.4.4',
  version: '1',
  schema: 1,
  worker_alive: true,
}

/**
 * 起一个**真实监听**的知识库服务替身。
 *
 * 为什么不用 mock fetch 冒充"端口被占用"：复用前要先判端口有没有人在听
 * （`components.isPortListening` 走真 socket）。没有真实监听时它永远回"空闲"，
 * 那样测到的不是线上路径。这里用真 HTTP 服务，探测与健康检查都走真实网络。
 */
async function startFakePageindex(t, health, options = {}) {
  const server = http.createServer((req, res) => {
    const pathname = String(req.url || '').split('?')[0]
    if (pathname === '/healthz') {
      const body = typeof health === 'function' ? health() : health
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify(body || {}))
      return
    }
    res.writeHead(404, { 'content-type': 'text/plain' })
    res.end('not found')
  })
  await new Promise((resolve, reject) => {
    server.once('error', reject)
    server.listen(options.port || 0, '127.0.0.1', resolve)
  })
  t.after(() => new Promise(resolve => {
    if (typeof server.closeAllConnections === 'function') server.closeAllConnections()
    server.close(() => resolve())
  }))
  const port = server.address().port
  return { port, baseUrl: `http://127.0.0.1:${port}` }
}

/**
 * 起一套带 pageindex 的栈：引导器 → pageindex → worker → 引擎 → 网关。
 *
 * `state.live` 控制知识库 `/healthz` 走真网络还是 mock：启动期还没绑定真实服务，
 * 用 mock 让启动就绪检查通过；置 true 之后一律转发给真实服务 —— 与线上一致。
 */
async function startStackWithPageindex(t, kport, state) {
  const realFetch = mockFetch(t, async (url, init) => {
    const u = String(url)
    if (u.includes(`:${kport}/healthz`)) {
      if (!state.live) return { ok: true, json: async () => ({ ok: true, status: 'starting' }) }
      return realFetch(url, init)
    }
    return gatewayFetch(url)
  })

  const launcherChild = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  const pageindexChild = fakeChild()
  const workerChild = fakeChild()
  const calls = withSpawnQueue(t, [
    launcherChild,
    pageindexChild,
    workerChild,
    fakeChild(), // 引擎
    fakeChild(), // 网关
  ])
  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: kport + 1,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: kport + 2,
    knowledge: { command: 'pageindex', args: ['-m', 'app.main'], cwd: '/' },
    knowledgePort: kport,
    intervalMs: 1,
    // 崩溃自愈的退避在单测里压到 0：要验的是判定，不是等待
    knowledgeRestartDelayMs: 0,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  await promise
  return { calls, pageindexChild, workerChild }
}

test('★★ 应用重启：固定端口上已有可信 pageindex ⇒ 复用，不再 spawn，endpoint 同步给引擎', async t => {
  // 上一轮进程还活着（真实监听），本轮拿到同一个固定端口
  const fake = await startFakePageindex(t, PAGEINDEX_HEALTH)
  const realFetch = mockFetch(t, async (url, init) => {
    if (String(url).startsWith(fake.baseUrl)) return realFetch(url, init)
    return gatewayFetch(url)
  })

  const launcherChild = fakeChild()
  launcherChild.stdin.on('finish', () => {
    launcherChild.exitCode = 0
    launcherChild.emit('exit', 0)
  })
  // 复用时 knowledge/worker 都不该 spawn：队列只给 引导器 → 引擎 → 网关 三个
  const calls = withSpawnQueue(t, [launcherChild, fakeChild(), fakeChild()])

  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9621,
    appSecret: VALID_SECRET,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9622,
    knowledge: { command: 'pageindex', args: ['-m', 'app.main'], cwd: '/' },
    knowledgePort: fake.port,
    intervalMs: 1,
  })
  launcherChild.stdout.write(
    JSON.stringify({ event: 'launcher-ready', pg_dsn: 'postgresql://u@127.0.0.1:1/c', redis_addr: '127.0.0.1:2' }) + '\n',
  )
  await promise

  assert.equal(
    calls.length,
    3,
    `复用可信实例时不得再拉起进程，实际 spawn：${calls.map(c => c.command).join(',')}`,
  )
  assert.equal(calls[1].command, 'py-engine')
  assert.equal(
    calls[1].options.env.KNOWLEDGE_SERVICE_URL,
    fake.baseUrl,
    '引擎必须拿到被复用实例的 endpoint（否则建索引/检索全打到空地址）',
  )
  const kb = stack.getStackState().knowledge
  assert.equal(kb.port, fake.port)
  assert.equal(kb.adopted, true, 'adopted 标记要能被健康面板看到（不是本实例拉起的进程）')
})

test('★★ pageindex 崩溃自愈：固定端口上已有可信实例 ⇒ 复用，不再拉起新进程', async t => {
  const kport = await components.pickFreePort()
  const state = { live: false }
  const { calls, pageindexChild } = await startStackWithPageindex(t, kport, state)
  assert.equal(calls.length, 5)
  assert.equal(calls[1].command, 'pageindex')
  assert.equal(stack.getStackState().knowledge.adopted, false)

  // 崩溃发生时，端口上是"上一轮残留"的可信实例（真实监听）
  await startFakePageindex(t, PAGEINDEX_HEALTH, { port: kport })
  state.live = true

  // 本实例拉起的服务崩掉（非零退出、非主动关停）⇒ 自愈路径先停后起
  pageindexChild.exitCode = 1
  pageindexChild.emit('exit', 1)

  await waitFor(() => {
    const kb = stack.getStackState().knowledge
    return Boolean(kb && kb.adopted)
  }, { label: '崩溃自愈时复用残留实例' })

  assert.equal(calls.length, 5, '复用残留实例时不得再 spawn 新进程')
  const kb = stack.getStackState().knowledge
  assert.equal(kb.port, kport, 'endpoint 必须仍是被引擎写死的那个端口')
  assert.equal(kb.pid, null, '复用的进程不归本实例所有，不该有 pid')
})

test('★ 手动重启 pageindex：端口被可信实例占着 ⇒ 复用成功，不换端口也不 spawn', async t => {
  const kport = await components.pickFreePort()
  const state = { live: false }
  const { calls, pageindexChild } = await startStackWithPageindex(t, kport, state)

  // 用户点「重启」时，端口上是可信实例（真实监听）
  const fake = await startFakePageindex(t, PAGEINDEX_HEALTH, { port: kport })
  state.live = true
  const before = calls.length

  const result = await stack.restartProcess('knowledge')

  assert.equal(result.ok, true, `复用应成功，实际：${result.message || result.reason}`)
  assert.equal(result.reused, true)
  assert.equal(result.port, kport, '复用的 endpoint 必须与引擎写死的一致')
  assert.equal(result.baseUrl, fake.baseUrl)
  assert.equal(calls.length, before, '复用时不得再 spawn（spawn 必然撞 bind 冲突）')
  // 旧记录（ours）已经停了，但复用的实例仍在
  assert.equal(pageindexChild.exitCode, 0)
})

test('★ 手动重启 pageindex：端口被无关进程占用 ⇒ 可行动错误，不杀对方也不换端口', async t => {
  const kport = await components.pickFreePort()
  const state = { live: false }
  const { calls } = await startStackWithPageindex(t, kport, state)

  // 无关程序占着这个端口（自报服务名不是 pageindex-search）
  const foreign = await startFakePageindex(t, { ok: true, service: 'someone-else' }, { port: kport })
  state.live = true
  const before = calls.length

  const result = await stack.restartProcess('knowledge')

  assert.equal(result.ok, false)
  assert.equal(result.reason, 'port-occupied')
  assert.match(result.message, /已被其它程序占用/)
  assert.match(result.message, /没有终止它/, '必须明确说明没有误杀其它进程')
  assert.match(result.message, new RegExp(`:${kport}`))
  assert.equal(calls.length, before, '不得换端口重拉：引擎的 endpoint 已经写死')

  // 对方仍在正常应答（探测/判断都不会终止它）
  const res = await fetch(`${foreign.baseUrl}/healthz`)
  assert.equal(res.status, 200)
})

test('evaluateKnowledgeHealth：身份 / 版本 / schema 三项判据', () => {
  assert.equal(stack.evaluateKnowledgeHealth(PAGEINDEX_HEALTH).trusted, true)

  // 身份不符：绝不能把别人的服务当成知识库索引服务
  assert.equal(stack.evaluateKnowledgeHealth({ ...PAGEINDEX_HEALTH, service: 'nginx' }).trusted, false)
  assert.equal(stack.evaluateKnowledgeHealth(null).trusted, false)

  // 身份对但版本缺失/unknown：它自己都没装好 SDK，复用只会把"不可用"伪装成"就绪"
  for (const engine of ['', 'pageindex==unknown']) {
    assert.equal(
      stack.evaluateKnowledgeHealth({ service: 'pageindex-search', engine }).trusted,
      false,
      `engine=${JSON.stringify(engine)} 不该被信任`,
    )
  }

  // schema 不兼容：产物布局不同，宁可重启也不读写错目录
  const mismatch = stack.evaluateKnowledgeHealth({ ...PAGEINDEX_HEALTH, schema: 2 })
  assert.equal(mismatch.trusted, false)
  assert.equal(mismatch.reason, 'schema-mismatch')

  // 老版本没有 schema 字段：身份+版本已经足够窄，放行（否则升级后第一次重启必失败）
  assert.equal(
    stack.evaluateKnowledgeHealth({ service: 'pageindex-search', engine: 'pageindex==0.4.4' }).trusted,
    true,
  )
})

test('isPortListening 只探测不占用：空闲 false，有监听 true，且不打断对方', async t => {
  const freePort = await components.pickFreePort()
  assert.equal(await components.isPortListening(freePort), false)

  const fake = await startFakePageindex(t, PAGEINDEX_HEALTH)
  assert.equal(await components.isPortListening(fake.port), true)
  // 反复探测不会占住端口，也不影响对方
  assert.equal(await components.isPortListening(fake.port), true)
  const res = await fetch(`${fake.baseUrl}/healthz`)
  assert.equal(res.status, 200)
})

test('probeKnowledgeEndpoint：空闲端口回 free（不 spawn 判定交给调用方）', async t => {
  const freePort = await components.pickFreePort()
  mockFetch(t, async () => {
    throw new Error('空闲端口不该发 HTTP 请求')
  })
  const probe = await stack.probeKnowledgeEndpoint(freePort)
  assert.equal(probe.state, 'free')
})

// ------------------------------------------------------- 知识库服务的模型配置

test('★★ 桌面端配置的模型必须传给 pageindex 服务（否则 /healthz 恒为 disabled）', () => {
  // 缺陷形态（真机实测）：pageindex-search 进程起来了、端口也通，但 `/healthz` 回
  // `{"ok":false,"status":"disabled","detail":"未配置自托管模型"}`。
  // `Config.selfhosted_ready()` 要求 index/chat 两个模型名**都非空**，而桌面用户的
  // 模型配置在 safeStorage 加密的 secrets.bin 里，`buildKnowledgeServiceEnv` 却只从
  // `process.env` 取 OPENAI_MODEL / LLM_MODEL（打包态从开始菜单启动没有 shell）。
  // 于是知识库建索引全部失败，界面上只显示"服务不可用"。
  const env = stack.buildKnowledgeServiceEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    {
      appSecret: VALID_SECRET,
      port: 9200,
      env: {},
      knowledgeSecrets: {
        model: 'qwen2.5:7b',
        baseUrl: 'http://127.0.0.1:11434',
        apiKey: 'sk-test',
      },
    },
  )

  assert.equal(
    env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL,
    'qwen2.5:7b',
    '索引模型缺了 selfhosted_ready() 就为 false，建索引全部失败',
  )
  assert.equal(env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL, 'qwen2.5:7b')
  assert.equal(env.KNOWLEDGE_SELFHOSTED_LLM_BASE_URL, 'http://127.0.0.1:11434')
  assert.equal(env.KNOWLEDGE_SELFHOSTED_LLM_API_KEY, 'sk-test')
})

test('显式 KNOWLEDGE_SELFHOSTED_* 优先于界面配置（ops 要能钉死）', () => {
  const env = stack.buildKnowledgeServiceEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    {
      appSecret: VALID_SECRET,
      port: 9200,
      env: { KNOWLEDGE_SELFHOSTED_CHAT_MODEL: 'from-env' },
      knowledgeSecrets: { model: 'from-ui', baseUrl: '', apiKey: '' },
    },
  )

  assert.equal(env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL, 'from-env')
  // 没显式给的那一项仍由界面配置补上（不是"整组被 env 顶掉"）
  assert.equal(env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL, 'from-ui')
})

test('界面里没配模型时不写这些键（退回环境变量那条老路径）', () => {
  const env = stack.buildKnowledgeServiceEnv(
    { pgDsn: 'postgresql://x', redisAddr: '' },
    { appSecret: VALID_SECRET, port: 9200, env: {}, knowledgeSecrets: undefined },
  )

  assert.equal(env.KNOWLEDGE_SELFHOSTED_INDEX_MODEL, undefined)
  assert.equal(env.KNOWLEDGE_SELFHOSTED_CHAT_MODEL, undefined)
})

// --------------------------------------------------- schema 漂移（起网关的就绪探测）
//
// 漂移态下网关的 `/health` 与 `/ready` 都是 503，只有 `/healthz` 回 200 + 详情。
// 若就绪探测不问这一条，唯一结果是等满 90s 超时再报"网关未就绪"，用户看到的是通用
// 错误页 —— 而真因（迁移没跑）就在 `/healthz` 里。这里钉住"只认 status"这条判定：
// 正常网关这条路径是 404，把 404/非 JSON 当成漂移会把每次启动都变成诊断页。

test('probeSchemaMismatchInfo 只认 status=schema_mismatch', async t => {
  t.after(() => {
    delete globalThis.fetch
  })
  globalThis.fetch = async () => ({
    ok: true,
    async json() {
      return {
        status: 'schema_mismatch',
        expected: 'head_abc',
        actual: 'old_xyz',
        reason: 'revision',
        missing_tables: ['users'],
        fix: 'run alembic upgrade head',
      }
    },
  })

  const info = await stack.probeSchemaMismatchInfo('http://127.0.0.1:1')
  assert.equal(info.expected, 'head_abc')
  assert.equal(info.actual, 'old_xyz')
  assert.deepEqual(info.missing, ['users'])
  assert.equal(info.fix, 'run alembic upgrade head')
})

test('probeSchemaMismatchInfo：404 / 非漂移 JSON / 连接失败都返回 null', async t => {
  t.after(() => {
    delete globalThis.fetch
  })

  // 正常网关：/healthz 是 404
  globalThis.fetch = async () => ({ ok: false, async json() { return {} } })
  assert.equal(await stack.probeSchemaMismatchInfo('http://127.0.0.1:1'), null)

  // 其它服务的 200（例如把别的 HTTP 服务配到了网关端口）
  globalThis.fetch = async () => ({ ok: true, async json() { return { status: 'ok' } } })
  assert.equal(await stack.probeSchemaMismatchInfo('http://127.0.0.1:1'), null)

  // 网关还没开始监听
  globalThis.fetch = async () => {
    throw new Error('ECONNREFUSED')
  }
  assert.equal(await stack.probeSchemaMismatchInfo('http://127.0.0.1:1'), null)
})

test('schema 诊断路径与网关一致：/healthz（不是 /health）', () => {
  assert.equal(stack.GATEWAY_SCHEMA_PATH, '/healthz')
  assert.notEqual(stack.GATEWAY_SCHEMA_PATH, stack.GATEWAY_HEALTH_PATH)
})

// --------------------------------------------------- 崩溃取证（P0-3）
//
// 真机事故的形态：Electron 的 main.log 只有一行「python-engine 运行中退出（退出码
// 1073807364）」，随后重启也没成功，**没有任何堆栈**。这里钉住两条判定：
//
// 1. 引擎崩溃后必须能把 Python 侧写下的取证文件（路径 + 最后一行错误）交给上层；
// 2. 10 分钟内崩 3 次就**停止重启**并通知一次 —— 否则用户看到的是无限刷屏，
//    而永远等不到"这次真的起不来了"的结论。

/** 轮询等待条件成立（重启是异步的：退避 → spawn → 探针） */
function waitFor(cond, timeoutMs = 3000) {
  const deadline = Date.now() + timeoutMs
  return new Promise((resolve, reject) => {
    const step = () => {
      let ok = false
      try {
        ok = Boolean(cond())
      } catch {
        ok = false
      }
      if (ok) return resolve()
      if (Date.now() > deadline) return reject(new Error('等待条件成立超时'))
      setTimeout(step, 5)
    }
    step()
  })
}

test('engineCrashLogInfo 取最新的非空崩溃日志，并跳过 === end === 取真正的错误行', async t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-crash-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))

  const older = path.join(dir, 'engine-crash-20260101T000000.log')
  fs.writeFileSync(older, 'older report\nRuntimeError: first failure\n=== end ===\n')
  const newer = path.join(dir, 'engine-crash-20260101T000100.log')
  fs.writeFileSync(newer, 'report\nRuntimeError: engine exploded on submit\n=== end ===\n')
  // 空文件（这是硬杀留下的噪声）不该被当成"最新证据"
  fs.writeFileSync(path.join(dir, 'engine-crash-20260101T000200.log'), '')
  // 不同名的文件不参与匹配
  fs.writeFileSync(path.join(dir, 'engine.log'), 'noise\n')
  fs.utimesSync(older, new Date(1000), new Date(1000))
  fs.utimesSync(newer, new Date(2000), new Date(2000))

  const info = stack.engineCrashLogInfo(dir)
  assert.ok(info, '有崩溃日志时必须返回它')
  assert.equal(info.path, newer)
  assert.match(info.lastLine, /engine exploded on submit/, '最后一行是排障摘要，不是结束标记')
})

test('engineCrashLogInfo：目录不存在 / 只有空文件时返回 null（"没有证据"≠"证据是空"）', async t => {
  assert.equal(stack.engineCrashLogInfo(''), null)
  assert.equal(stack.engineCrashLogInfo(path.join(os.tmpdir(), 'chiron-definitely-missing-dir')), null)

  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-crash-empty-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  fs.writeFileSync(path.join(dir, 'engine-crash-20260101T000000.log'), '')
  assert.equal(stack.engineCrashLogInfo(dir), null)
})

test('engine-faulthandler.log 也被认作崩溃证据（原生崩溃只有它有栈）', async t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-fatal-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  const fatal = path.join(dir, 'engine-faulthandler.log')
  fs.writeFileSync(fatal, '--- boot 2026 ---\nWindows fatal exception: access violation\n')

  const info = stack.engineCrashLogInfo(dir)
  assert.ok(info)
  assert.equal(info.path, fatal)
  assert.match(info.lastLine, /access violation/)
})

test('engine-faulthandler.log 只有 boot 头时不算证据（每次启动都会写一行）', async t => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-fatal-boot-'))
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }))
  fs.writeFileSync(path.join(dir, 'engine-faulthandler.log'), '--- boot 2026-01-01 pid=1 ---\n')

  assert.equal(
    stack.engineCrashLogInfo(dir),
    null,
    '把 boot 头当成"最后一行错误"报给用户，等于在事故现场再骗他一次',
  )
})

test('引擎 10 分钟内崩 3 次：停止自动重启，并把崩溃日志与最后一行交给上层', async t => {
  const dataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-crash-loop-'))
  t.after(() => fs.rmSync(dataDir, { recursive: true, force: true }))
  const logDir = path.join(dataDir, 'logs')
  fs.mkdirSync(logDir, { recursive: true })
  const crashFile = path.join(logDir, 'engine-crash-20260101T000000.log')
  fs.writeFileSync(
    crashFile,
    [
      '=== Chiron python-engine crash report ===',
      'exit-type: uncaught-exception',
      '--- traceback ---',
      'RuntimeError: engine exploded on submit',
      '=== end ===',
      '',
    ].join('\n'),
  )

  // spawn 顺序：引导器 → 引擎（首次）→ 网关 → 引擎（第 1 次重启）→ 引擎（第 2 次重启）
  const launcherChild = fakeChild()
  const firstEngine = fakeChild()
  const gatewayChild = fakeChild()
  const restartedEngine1 = fakeChild()
  const restartedEngine2 = fakeChild()
  const calls = withSpawnQueue(t, [
    launcherChild,
    firstEngine,
    gatewayChild,
    restartedEngine1,
    restartedEngine2,
  ])
  mockFetch(t, async url => gatewayFetch(url))

  const giveUps = []
  const promise = stack.startLocalStack({
    launcher: { command: 'py', cwd: '/' },
    exe: 'gateway.exe',
    port: 9500,
    appSecret: VALID_SECRET,
    dataDir,
    engine: { command: 'py-engine', args: ['-m', 'app.main'], cwd: '/' },
    enginePort: 9501,
    intervalMs: 1,
    onSupervisorGiveUp: (role, info) => giveUps.push({ role, info }),
    // 退避压到 0：用例要跑完"崩溃 → 重启 → 再崩 → 放弃"的整条链
    supervisorOptions: { backoffMs: [0] },
  })
  launcherChild.stdout.write(
    JSON.stringify({
      event: 'launcher-ready',
      pg_dsn: 'postgresql://u@127.0.0.1:1/c',
      redis_addr: '127.0.0.1:2',
    }) + '\n',
  )
  const started = await promise
  assert.equal(started.engine.ok, true)

  firstEngine.emit('exit', 5)
  await waitFor(() => calls.length === 4)
  restartedEngine1.emit('exit', 5)
  await waitFor(() => calls.length === 5)
  // 第三次崩溃仍在 10 分钟窗口内 ⇒ 判定崩溃循环
  restartedEngine2.emit('exit', 5)
  await waitFor(() => giveUps.length === 1)

  assert.equal(calls.length, 5, '放弃自愈后不许再 spawn，否则就是刷屏兜圈')
  const [{ role, info }] = giveUps
  assert.equal(role, 'engine')
  assert.equal(info.reason, 'crash-loop')
  assert.ok(info.crashLog, '崩溃取证文件必须随放弃通知一起交上去')
  assert.equal(info.crashLog.path, crashFile)
  assert.match(info.crashLog.lastLine, /engine exploded on submit/)

  // 放弃之后再崩一次：只记账，不再拉起新进程、也不再重复通知
  restartedEngine2.emit('exit', 5)
  await new Promise(r => setTimeout(r, 50))
  assert.equal(calls.length, 5, '放弃自愈后不许再 spawn，否则就是刷屏兜圈')
  assert.equal(giveUps.length, 1, '放弃通知只发一次，避免崩溃循环里反复弹窗')
})

test('startXerj 在进程退出时快速失败，并把 stderr 原因写进日志', async t => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-xerj-test-'))
    t.after(() => fs.rmSync(tmp, {recursive: true, force: true}))
    const resources = path.join(tmp, 'resources')
  const platformKey =
      process.platform === 'win32'
          ? 'win32-x64'
          : process.platform === 'darwin'
              ? process.arch === 'arm64'
                  ? 'darwin-arm64'
                  : 'darwin-x64'
              : 'linux-x64'
  const exeName = process.platform === 'win32' ? 'xerj.exe' : 'xerj'
  const exeDir = path.join(resources, 'xerj', platformKey)
    fs.mkdirSync(exeDir, {recursive: true})
  fs.writeFileSync(path.join(exeDir, exeName), 'stub')

    const child = fakeChild()
    withFakeSpawn(t, child)
    const logs = []
    stack._setLog(msg => logs.push(msg))
    t.after(() => stack._setLog(null))

    const net = require('node:net')
    const probe = net.createServer()
    await new Promise(resolve => probe.listen(0, '127.0.0.1', resolve))
    const closedPort = probe.address().port
    await new Promise(resolve => probe.close(resolve))

    const promise = stack.startXerj({
        resourcesDir: resources,
        dataDir: path.join(tmp, 'data'),
        xerjPort: closedPort,
    })
    child.stderr.write('Error: xerj-console bootstrap: format version 4 > supported 3\n')
    child.emit('exit', 1)
    const result = await promise

    assert.equal(result.ok, false)
    assert.equal(result.reason, 'not-listening')
    assert.equal(result.up, false)
    assert.match(logs.join('\n'), /format version 4/)
    assert.match(logs.join('\n'), /进程已退出/)
})
