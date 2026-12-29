'use strict'
/**
 * 打包冒烟（静态断言）。
 *
 * 这一组用例守的是"**安装包看起来是好的、装完却少一块能力**"的静默失效：
 * electron-builder 的 extraResources 匹配不到只 warn、前端路由与网关回退
 * 各写一份也不会互相报错。全部断言都只读源码/配置，不启动 Electron、不打包，
 * 因此可以在任何 CI job（含纯 Node）里跑。
 *
 * 覆盖四簇：
 *   1. `dist/` 通过 `asarUnpack` 落到 `resources/app.asar.unpacked/dist` —— 网关
 *      （独立 Go 进程）打不开 asar，且不再用 extraResources 重复存一份 `resources/web`；
 *      独立更新器 `chiron-updater.exe` 随包落到 resources 根；
 *   2. 壳层算路径、`CHIRON_WEB_ROOT` 注入 spawn 环境 —— 两侧路径必须一致；
 *   3. 网关的 SPA 回退（`/` → index.html，handler 仅允许 GET/HEAD）—— `/s/:token`
 *      这类客户端路由在网关托管下必须能直接打开，而不是 404；
 *   4. 前端路由里 `/s/:token`、`/knowledge`、`/admin/deps` 仍在 —— 分享页、
 *      知识库与依赖页可达。
 */

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const ELECTRON_DIR = path.resolve(__dirname, '..')
const FRONTEND_DIR = path.resolve(ELECTRON_DIR, '..')
const REPO_ROOT = path.resolve(FRONTEND_DIR, '..')

function read(relPath) {
  return fs.readFileSync(path.join(REPO_ROOT, relPath), 'utf8')
}

test('electron-builder.yml：dist/** 走 asarUnpack（不再复制 resources/web），updater 随包', () => {
  const yml = read('frontend-vue/electron-builder.yml')
  const extraIdx = yml.indexOf('extraResources:')
  assert.ok(extraIdx >= 0, 'electron-builder.yml 必须有 extraResources 段')

  const extra = yml.slice(extraIdx)
  assert.ok(
      !/-\s*from:\s*dist\s*\n\s*to:\s*web\b/.test(extra),
      '不能再额外复制 dist → resources/web：asarUnpack: dist/** 已提供真实文件，双份白涨 ~157MB',
  )
    assert.match(
        yml,
        /asarUnpack:\s*\n\s*-\s*dist\/\*\*/,
        'asarUnpack 必须整目录解包 dist/**（Go 网关需要真实文件路径，wasm/vendor 也需要真实文件）',
  )
    assert.match(
        extra,
        /-\s*from:\s*assets\/updater\s*\n\s*to:\s*\.\s*\n\s*filter:\s*\n\s*-\s*"chiron-updater\.exe"/,
        'extraResources 必须把 assets/updater/chiron-updater.exe 放到 resources 根（主进程按 process.resourcesPath 定位）',
    )
})

test('main.cjs：webRoot 由 resolveWebRoot() 算出并交给本地栈', () => {
  const main = fs.readFileSync(path.join(ELECTRON_DIR, 'main.cjs'), 'utf8')
  assert.match(main, /function resolveWebRoot\s*\(/, 'main.cjs 必须有 resolveWebRoot()')
  assert.match(
    main,
    /webRoot:\s*resolveWebRoot\(\)/,
    'startLocalStack 必须收到 webRoot: resolveWebRoot()',
  )
  // 实现只有一份（local-stack.cjs 的 resolver）：壳层把 resourcesDir 与开发态 dist
  // 交给它算，不再自己拼 `resources/web` —— 两处各拼一份就会静默漂移。
  // resourcesDir 走 appResourcesDir()：打包态 process.resourcesPath；开发态没有
  // resourcesPath 下的 assets，回退到源码目录的 `assets`（ripgrep / cua-driver 落点）。
  assert.match(
      main,
      /function appResourcesDir\s*\(\)[\s\S]{0,200}process\.resourcesPath/,
      'appResourcesDir() 必须给出打包态 resourcesPath',
  )
  assert.match(
    main,
      /stack\.resolveWebRoot\(\{[\s\S]{0,120}resourcesDir:\s*appResourcesDir\(\)[\s\S]{0,120}devDist/,
      'main.cjs 必须委托 local-stack.resolveWebRoot（resourcesDir / 开发态 dist）',
  )
  assert.match(main, /return ''/, '拿不到 resolver 时必须返回空串而不是抛错')
})

test('local-stack.cjs：webRoot 解析只有一份实现（打包态 app.asar.unpacked/dist、开发态 dist）', () => {
  const stack = fs.readFileSync(path.join(ELECTRON_DIR, 'local-stack.cjs'), 'utf8')
  assert.match(stack, /function resolveWebRoot\s*\(/, '必须导出 resolveWebRoot 作为唯一实现')
    assert.match(
        stack,
        /path\.join\(resourcesDir,\s*'app\.asar\.unpacked',\s*'dist'\)/,
        '打包态必须定位 <resources>/app.asar.unpacked/dist（与 asarUnpack: dist/** 落点一致）',
    )
    assert.ok(!stack.includes("path.join(resourcesDir, 'web')"), '不能再找已不存在的 resources/web')
  assert.match(stack, /index\.html/, '必须检查 index.html（目录存在但没产物等于没托管）')
  assert.match(stack, /resolveResourcesDir\(options\)/, '资产根解析也必须走同一入口')
})

test('local-stack.cjs：把 webRoot 注入网关 spawn 环境的 CHIRON_WEB_ROOT', () => {
  const stack = fs.readFileSync(path.join(ELECTRON_DIR, 'local-stack.cjs'), 'utf8')
  assert.match(
    stack,
    /env\.CHIRON_WEB_ROOT\s*=\s*webRoot/,
    'spawn 环境必须注入 CHIRON_WEB_ROOT（网关只认这个环境变量）',
  )
  assert.match(stack, /if\s*\(\s*webRoot\s*\)/, '空串代表不托管，不能注入空路径')
})

test('internal/api/web_static.go：存在 mountSPA 与 SPA 回退', () => {
  const goSrc = read('internal/api/web_static.go')
  assert.match(goSrc, /func mountSPA\s*\(/, '必须导出 mountSPA（装配处一行接上）')
  assert.match(
    goSrc,
    /mux\.Handle\("\/"/,
    '必须以无方法限定的 "/" 注册兜底，避免 Go 1.22 ServeMux 与更具体的 WebDAV 路由冲突',
  )
  assert.match(goSrc, /r\.Method != http\.MethodGet && r\.Method != http\.MethodHead/, 'handler 只允许 GET/HEAD')
  assert.match(goSrc, /NotFound\(w, "not found"\)/, '非 GET/HEAD 与保留 API 前缀必须返回 404')
  assert.match(goSrc, /index\.html/, '回退必须返回 index.html')
  assert.match(goSrc, /SPA/, '文件里必须还写着 SPA 兜底语义（防止被改成纯静态）')
  // API 前缀不能被 SPA 吞掉：否则 /v1/* 未命中会返回 HTML 而不是 JSON 错误
  assert.match(goSrc, /isReservedAPIPath/, 'SPA 兜底必须排除 API 前缀')
})

test('前端路由：分享页 /s/:token、知识库 /knowledge、依赖页 /admin/deps 可达', () => {
  const router = read('frontend-vue/src/router/index.ts')
  assert.match(router, /path:\s*'\/s\/:token'/, '分享页路由 /s/:token 必须存在')
  assert.match(router, /path:\s*'\/knowledge'/, '知识库路由 /knowledge 必须存在')
  // admin 子路由 path: 'deps' 拼成 /admin/deps（父级 path 是 '/admin'）
  assert.match(router, /path:\s*'deps'/, "/admin/deps 的 admin 子路由 path: 'deps' 必须存在")
  assert.match(router, /name:\s*'AdminDeps'/, 'AdminDeps 命名路由必须存在')
  assert.match(router, /DepsView\.vue/, '依赖页组件必须是懒加载的 DepsView.vue')
})
