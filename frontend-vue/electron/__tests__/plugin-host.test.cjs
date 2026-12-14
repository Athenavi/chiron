'use strict'

const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const test = require('node:test')

const pluginHost = require('../plugin-host.cjs')

function makeRoot() {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-plugin-host-'))
  const demo = path.join(root, 'demo', '0.1.0', 'ui')
  fs.mkdirSync(demo, { recursive: true })
  fs.writeFileSync(path.join(demo, 'index.html'), '<!doctype html><script src="app.js"></script>', 'utf8')
  fs.writeFileSync(path.join(demo, 'app.js'), 'console.log("demo")', 'utf8')
  fs.writeFileSync(path.join(demo, 'style.css'), 'body { color: red }', 'utf8')

  const blocked = path.join(root, 'blocked', '0.1.0', 'ui')
  fs.mkdirSync(blocked, { recursive: true })
  fs.writeFileSync(path.join(blocked, 'index.html'), 'blocked', 'utf8')

  fs.writeFileSync(
    path.join(root, 'manifest.json'),
    JSON.stringify({
      schema_version: 1,
      plugins: [
        {
          name: 'demo',
          version: '0.1.0',
          license: 'MIT',
          license_status: 'ok',
          path: 'demo/0.1.0',
          skills: null,
          commands: null,
          mcp: null,
          ui: { root: 'ui', entry: 'index.html' },
          sha256: null,
        },
        {
          name: 'blocked',
          version: '0.1.0',
          license: 'Apache-2.0',
          license_status: 'blocked',
          path: 'blocked/0.1.0',
          skills: null,
          commands: null,
          mcp: null,
          ui: { root: 'ui', entry: 'index.html' },
          sha256: null,
        },
      ],
    }),
    'utf8',
  )
  return root
}

test('只解析 license_status=ok 且有 ui 的包', () => {
  const root = makeRoot()
  assert.ok(pluginHost.findSurfacePackage(root, 'demo'))
  assert.equal(pluginHost.findSurfacePackage(root, 'blocked'), null)
  assert.equal(pluginHost.findSurfacePackage(root, 'missing'), null)
})

test('resolveAsset 限制在 ui 根内并拒绝穿越', () => {
  const root = makeRoot()
  const hit = pluginHost.resolveAsset(root, 'demo', '/app.js')
  assert.ok(hit)
  assert.equal(path.basename(hit.file), 'app.js')

  assert.equal(pluginHost.resolveAsset(root, 'demo', '../manifest.json'), null)
  assert.equal(pluginHost.resolveAsset(root, 'demo', '..%2Fmanifest.json'), null)
  assert.equal(pluginHost.resolveAsset(root, 'demo', '/missing.js'), null)
  assert.equal(pluginHost.resolveAsset(root, 'blocked', '/index.html'), null)
})

test('handleRequest 返回 CSP 与正确 MIME', async () => {
  const root = makeRoot()
  const resp = await pluginHost.handleRequest(
    root,
    new Request('chiron-plugin://demo/app.js'),
  )
  assert.equal(resp.status, 200)
  assert.match(resp.headers.get('content-type') || '', /javascript/)
  assert.match(resp.headers.get('content-security-policy') || '', /connect-src 'none'/)
  assert.equal(await resp.text(), 'console.log("demo")')
})

test('handleRequest 对穿越 / blocked / 未知插件返回 404', async () => {
  const root = makeRoot()
  for (const url of [
    'chiron-plugin://demo/..%2Fmanifest.json',
    'chiron-plugin://blocked/index.html',
    'chiron-plugin://missing/index.html',
  ]) {
    const resp = await pluginHost.handleRequest(root, new Request(url))
    assert.equal(resp.status, 404, url)
  }
})
