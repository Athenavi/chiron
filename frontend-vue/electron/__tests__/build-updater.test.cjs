'use strict'
/**
 * `scripts/build-updater.mjs` 的契约测试。
 *
 * 与 `build-gateway.test.cjs` 同样守"静默失效"：electron-builder 对匹配不到的
 * extraResources glob 只 warn 不报错，所以必须锁住：
 *   1. 产物名与落点：`frontend-vue/assets/updater/chiron-updater.exe`；
 *   2. 构建参数：固定 GOOS=windows GOARCH=amd64 CGO_ENABLED=0、`-mod=mod`、`-ldflags -s -w`；
 *   3. 失败必须抛（go 不存在 / 非零退出）。
 */

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')

// 平台无关的绝对根路径：不要用 `X:` 盘符构造——POSIX 上 path.resolve('X:/repo')
// 会被当成相对路径拼到进程 cwd 下（CI 的 Linux runner 实测：输出路径多出前缀）。
const PLAN_ROOT = path.resolve(os.tmpdir(), 'chiron-updater-plan-root')

async function loadScript() {
    return await import('../../scripts/build-updater.mjs')
}

test('产物名与落点：assets/updater/chiron-updater.exe，cwd 仍是仓库根', async () => {
    const {
        planUpdaterBuild,
        defaultRepoRoot,
        updaterOutputDir,
        UPDATER_PACKAGE,
        UPDATER_OUTPUT_DIR,
        UPDATER_ARTIFACT,
    } = await loadScript()
    assert.equal(UPDATER_PACKAGE, './cmd/chiron-updater')
    assert.equal(UPDATER_OUTPUT_DIR, 'assets/updater')
    assert.equal(UPDATER_ARTIFACT, 'chiron-updater.exe')

    const root = PLAN_ROOT
    const plan = planUpdaterBuild({root})
    assert.equal(plan.output, path.join(root, 'frontend-vue', 'assets', 'updater', 'chiron-updater.exe'))
    assert.equal(plan.dir, path.dirname(plan.output))
    assert.equal(plan.dir, updaterOutputDir(root))
    assert.equal(plan.cwd, root)

    const fallback = planUpdaterBuild()
    assert.equal(fallback.cwd, defaultRepoRoot())
    assert.ok(fs.existsSync(path.join(defaultRepoRoot(), 'frontend-vue', 'package.json')))
    assert.ok(fs.existsSync(path.join(defaultRepoRoot(), 'cmd', 'chiron-updater', 'main.go')))
    assert.ok(fs.existsSync(path.join(defaultRepoRoot(), 'cmd', 'chiron-updater', 'wait_windows.go')))
})

test('构建参数：固定 windows/amd64、CGO 关闭、-mod=mod、-ldflags -s -w、-o 成对', async () => {
    const {planUpdaterBuild, UPDATER_PACKAGE} = await loadScript()
    const plan = planUpdaterBuild({root: PLAN_ROOT})
    assert.deepEqual(plan.args.slice(0, 4), ['build', '-mod=mod', '-ldflags', '-s -w'])
    assert.equal(plan.args.at(-1), UPDATER_PACKAGE)
    assert.equal(plan.args[plan.args.indexOf('-o') + 1], plan.output)
    assert.equal(plan.env.CGO_ENABLED, '0')
    assert.equal(plan.env.GOOS, 'windows')
    assert.equal(plan.env.GOARCH, 'amd64')
    // 默认值即为发布目标；显式覆盖仍然生效
    const custom = planUpdaterBuild({
        root: PLAN_ROOT,
        goos: 'linux',
        goarch: 'arm64',
        goBin: 'C:/go/bin/go.exe'
    })
    assert.equal(custom.env.GOOS, 'linux')
    assert.equal(custom.env.GOARCH, 'arm64')
    assert.equal(custom.goBin, 'C:/go/bin/go.exe')
})

test('产物体检：不存在 / 零字节 / 目录都算失败', async () => {
    const {inspectArtifact} = await loadScript()
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-updater-art-'))
    try {
        assert.equal(inspectArtifact(path.join(dir, 'nope')).ok, false)
        const empty = path.join(dir, 'empty.exe')
        fs.writeFileSync(empty, '')
        assert.equal(inspectArtifact(empty).ok, false)
        const good = path.join(dir, 'good.exe')
        fs.writeFileSync(good, 'MZ'.repeat(10))
        assert.equal(inspectArtifact(good).ok, true)
        assert.equal(inspectArtifact(good).size, 20)
        assert.equal(inspectArtifact(dir).ok, false)
    } finally {
        fs.rmSync(dir, {recursive: true, force: true})
    }
})

test('失败必须抛：go 不存在 / 非零退出都不许静默跳过，且产物目录在 spawn 前建好', async () => {
    const {buildUpdater} = await loadScript()
    const root = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-updater-build-'))
    try {
        const nested = path.join(root, 'frontend-vue', 'assets', 'updater')
        assert.equal(fs.existsSync(nested), false)
        assert.throws(
            () => buildUpdater({root, goBin: path.join(root, 'definitely-not-go')}),
            /找不到 go|不能跳过|ENOENT/,
        )
        assert.equal(fs.existsSync(nested), true, '没在 spawn 前 mkdir，干净检出会直接失败')

        // 用 node 冒充 go：收到 go build 参数后必然非零退出
        assert.throws(
            () => buildUpdater({root, goBin: process.execPath}),
            /退出码/,
        )
    } finally {
        fs.rmSync(root, {recursive: true, force: true})
    }
})
