'use strict'

/**
 * ZCode 插件 UI 的只读资源宿主。
 *
 * 渲染进程通过 `chiron-plugin://<plugin>/<asset>` 加载已内置、且
 * `license_status=ok` 的插件包里的 `ui/` 文件。这里只做三件事：
 *   1. 从 manifest 找包（blocked / 无 ui 的包一律拒绝）；
 *   2. 把 URL 路径限制在 `<pkg>/ui/` 内（拒绝 `..`、绝对路径、符号链接逃逸）；
 *   3. 返回带 CSP 的只读响应，不允许插件页面发网络请求。
 *
 * 不把文件系统路径直接暴露给渲染进程：协议 URL 只有插件名与包内相对路径。
 */

const fs = require('node:fs')
const path = require('node:path')

const SCHEME = 'chiron-plugin'
const MAX_ASSET_BYTES = 20 * 1024 * 1024

/** 插件页面禁止外连；脚本/样式只允许同源。 */
const CSP = [
  "default-src 'self'",
  "script-src 'self'",
  "style-src 'self' 'unsafe-inline'",
  "img-src 'self' data:",
  "font-src 'self'",
  "connect-src 'none'",
  "frame-src 'none'",
  "object-src 'none'",
  "base-uri 'none'",
].join('; ')

const MIME = {
  '.html': 'text/html; charset=utf-8',
  '.js': 'text/javascript; charset=utf-8',
  '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8',
  '.json': 'application/json; charset=utf-8',
  '.svg': 'image/svg+xml',
  '.png': 'image/png',
  '.jpg': 'image/jpeg',
  '.jpeg': 'image/jpeg',
  '.gif': 'image/gif',
  '.webp': 'image/webp',
  '.woff2': 'font/woff2',
  '.woff': 'font/woff',
  '.ttf': 'font/ttf',
  '.wasm': 'application/wasm',
}

function pluginRoot(resourcesPath = process.resourcesPath) {
  const override = String(process.env.CHIRON_ZCODE_PLUGINS_PATH || '').trim()
  if (override) return override
  if (resourcesPath) return path.join(resourcesPath, 'zcode-plugins')
  // 开发态：frontend-vue/electron/ -> 仓库根/bundled/zcode-plugins
  return path.join(__dirname, '..', '..', 'bundled', 'zcode-plugins')
}

function readManifest(root) {
  try {
    const raw = fs.readFileSync(path.join(root, 'manifest.json'), 'utf8')
    const manifest = JSON.parse(raw)
    return manifest && Array.isArray(manifest.plugins) ? manifest : null
  } catch {
    return null
  }
}

/** manifest 中可展示 UI 的包；blocked / 无 ui / 无 path 一律不算。 */
function findSurfacePackage(root, pluginName) {
  const manifest = readManifest(root)
  if (!manifest) return null
  return (
    manifest.plugins.find(
      p =>
        p &&
        p.name === pluginName &&
        p.license_status === 'ok' &&
        p.path &&
        p.ui &&
        typeof p.ui === 'object'
    ) || null
  )
}

/** 插件 ui 的默认入口：优先 ui.entry，其次 surfaces[0].entry / resourceUri。 */
function entryOf(pkg) {
  if (!pkg || !pkg.ui) return 'index.html'
  if (typeof pkg.ui.entry === 'string' && pkg.ui.entry) return pkg.ui.entry
  const surfaces = Array.isArray(pkg.ui.surfaces) ? pkg.ui.surfaces : []
  const first = surfaces[0]
  if (!first) return 'index.html'
  if (typeof first.entry === 'string' && first.entry) return first.entry
  if (typeof first.resourceUri === 'string') {
    // ui://pdf/panel.html -> panel.html
    const tail = first.resourceUri.split('/').pop()
    if (tail) return tail
  }
  return 'index.html'
}

function uiRootOf(root, pkg) {
  const rel = typeof pkg.ui.root === 'string' && pkg.ui.root ? pkg.ui.root : 'ui'
  return path.resolve(root, pkg.path, rel)
}

/**
 * 把协议 URL 的路径解析成包内文件。
 * 返回 `{ file, pkg }`；越界 / 不存在 / 超限一律 null。
 */
function resolveAsset(root, pluginName, assetPath) {
  const pkg = findSurfacePackage(root, pluginName)
  if (!pkg) return null
  const uiRoot = uiRootOf(root, pkg)
  const rel = String(assetPath || '').replace(/^[/\\]+/, '')
  const target = path.resolve(uiRoot, rel || entryOf(pkg))
  if (target !== uiRoot && !target.startsWith(uiRoot + path.sep)) return null
  try {
    const realRoot = fs.realpathSync(uiRoot)
    const realTarget = fs.realpathSync(target)
    if (realTarget !== realRoot && !realTarget.startsWith(realRoot + path.sep)) return null
    const stat = fs.statSync(realTarget)
    if (!stat.isFile() || stat.size > MAX_ASSET_BYTES) return null
    return { file: realTarget, pkg }
  } catch {
    return null
  }
}

function contentType(file) {
  return MIME[path.extname(file).toLowerCase()] || 'application/octet-stream'
}

/** protocol.handle 的纯函数核心，测试可直接调用。 */
function handleRequest(root, request) {
  let url
  try {
    url = new URL(request.url)
  } catch {
    return new Response('Bad Request', { status: 400 })
  }
  const pluginName = url.hostname
  let assetPath
  try {
    assetPath = decodeURIComponent(url.pathname || '/')
  } catch {
    return new Response('Bad Request', { status: 400 })
  }
  const resolved = resolveAsset(root, pluginName, assetPath)
  if (!resolved) return new Response('Not Found', { status: 404 })

  const data = fs.readFileSync(resolved.file)
  return new Response(data, {
    status: 200,
    headers: {
      'content-type': contentType(resolved.file),
      'content-security-policy': CSP,
      'x-content-type-options': 'nosniff',
      'cross-origin-resource-policy': 'same-origin',
      'cache-control': 'no-store',
    },
  })
}

/** 每个 session 只注册一次；partition 不同会各自注册。 */
function registerProtocol(ses, resourcesPath) {
  if (!ses || !ses.protocol || typeof ses.protocol.handle !== 'function') return false
  if (ses.__chironPluginProtocol) return false
  ses.__chironPluginProtocol = true
  const root = pluginRoot(resourcesPath)
  ses.protocol.handle(SCHEME, request => handleRequest(root, request))
  return true
}

module.exports = {
  SCHEME,
  CSP,
  pluginRoot,
  findSurfacePackage,
  entryOf,
  resolveAsset,
  handleRequest,
  registerProtocol,
}
