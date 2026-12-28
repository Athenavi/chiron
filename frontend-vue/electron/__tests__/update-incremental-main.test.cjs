'use strict'
/**
 * 主进程增量更新接入的静态契约。
 *
 * 这些断言不启动 Electron，只锁定"接线"不会在后续重构里被悄悄拆掉：
 *   - 检查更新时机会性获取增量清单且失败不阻塞；
 *   - 增量流程按 基线 → 扫描 → 计划(70% 阈值) → Range 下载 → 校验 → apply.json → spawn updater → 退出 的顺序执行；
 *   - 完整安装包路径（含 SHA-512 + 签名 fail-closed）原样保留；
 *   - 前端类型、VersionPanel 文案与三语 key 同步。
 */
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const repoRoot = path.resolve(__dirname, '..', '..', '..')
const read = (rel) => fs.readFileSync(path.join(repoRoot, rel), 'utf8')

const mainSource = read('frontend-vue/electron/main.cjs')
const deviceSource = read('frontend-vue/src/stores/device.ts')
const panelSource = read('frontend-vue/src/components/settings/VersionPanel.vue')

/** 取 [startMarker, endMarker) 之间的源码，endMarker 缺失时取到文件尾。 */
function sliceBetween(source, startMarker, endMarker) {
    const start = source.indexOf(startMarker)
    assert.ok(start >= 0, `missing marker: ${startMarker}`)
    const end = endMarker ? source.indexOf(endMarker, start + startMarker.length) : -1
    return end >= 0 ? source.slice(start, end) : source.slice(start)
}

function assertOrder(source, needles) {
    let from = 0
    for (const needle of needles) {
        const at = source.indexOf(needle, from)
        assert.ok(at >= 0, `missing or out of order: ${needle}`)
        from = at + needle.length
    }
}

test('main.cjs 引入增量模块与 verifySignature，IPC 通道保持不变', () => {
    const block = sliceBetween(mainSource, '  filesManifestUrlForTag,', "require('./update-incremental.cjs')")
    for (const fn of [
        'filesManifestUrlForTag',
        'validateFilesManifest',
        'decodeSignatureBase64',
        'scanInstallFiles',
        'computeIncrementalPlan',
        'planRangeDownloads',
        'extractZipEntry',
        'filterStagedFiles',
        'verifyStagedFiles',
        'ensureInstalledFilesBaseline',
        'installedFilesPath',
        'buildApplyPlan',
        'writeApplyPlan',
        'normalizeMaxRatio',
        'isSafeVersionSegment',
        'versionDirFor',
    ]) {
        assert.ok(block.includes(fn), `missing require: ${fn}`)
    }
    assert.match(mainSource, /verifySignature,\s*\n\}\s*=\s*require\('\.\/update-manifest\.cjs'\)/)
    assert.match(mainSource, /const \{\s*execFile,\s*spawn\s*\} = require\('node:child_process'\)/)
    for (const channel of ['desktop:check-update', 'desktop:install-update', 'desktop:update-status']) {
        assert.ok(mainSource.includes(`'${channel}'`), `missing IPC channel: ${channel}`)
    }
})

test('检查更新：两条路径都机会性挂增量信息，验签/schema 不通过只会放弃增量', () => {
    const attachCalls = mainSource.match(/attachIncrementalInfo\(buildUpdateCheckResult\(/g) || []
    assert.equal(attachCalls.length, 2, 'release-list 与 latest.yml 两条路径都要挂增量信息')

    const fetchBlock = sliceBetween(mainSource, 'async function fetchIncrementalManifest', 'async function attachIncrementalInfo')
    assert.ok(fetchBlock.includes('filesManifestUrlForTag(UPDATE_REPO, tag)'))
    // 候选 tag 必须同时覆盖发布 tag、小写 v、大写 V 与裸版本（本仓 tag 常态是 V0.1.xxx）。
    assert.ok(fetchBlock.includes('V${version}'))
    assert.ok(fetchBlock.includes('v${version}'))
    assert.ok(fetchBlock.includes('decodeSignatureBase64(sigText)'))
    assert.ok(fetchBlock.includes('verifySignature(raw, sigText, updatePublicKey())'))
    assert.match(fetchBlock, /if \(!verified\.ok\)[\s\S]*?continue/)
    assert.match(
        fetchBlock,
        /validateFilesManifest\(parsed,\s*\{\s*platform: 'win32',\s*arch: 'x64',\s*version\s*\}\)/,
    )
    assert.match(fetchBlock, /if \(!validated\.ok\)[\s\S]*?continue/)

    const attachBlock = sliceBetween(mainSource, 'async function attachIncrementalInfo', 'async function loadIncrementalSource')
    assert.match(attachBlock, /try \{[\s\S]*?fetchIncrementalManifest\(result\.latest\)[\s\S]*?\} catch \(err\) \{[\s\S]*?logMain\('warn'/)
})

test('增量流程顺序：基线→扫描→计划→Range→校验→apply.json→spawn updater→退出', () => {
    const block = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assertOrder(block, [
        'ensureInstalledFilesBaseline({',
        'scanInstallFiles({installRoot, manifest, hashCache})',
        'computeIncrementalPlan({',
        'planRangeDownloads({manifest, files: rangedEntries})',
        'downloadArchiveRange({',
        'resolveUnder(stagingDir, entry.path)',
        'extractZipEntry({',
        'verifyStagedFiles({stagingDir, files: plan.download})',
        'buildApplyPlan({',
        'writeApplyPlan(applyPlan)',
        'fs.promises.copyFile(updaterSrc, updaterDst)',
        'spawn(updaterDst,',
        "job.state = 'launching'",
        'app.quit()',
    ])
    // updater 不能从安装目录就地运行（会被自己替换），必须复制到版本目录再拉起。
    assert.ok(block.includes("const updaterSrc = path.join(process.resourcesPath, UPDATER_EXE_NAME)"))
    assert.ok(block.includes("const updaterDst = path.join(incrementalManifestDir(job.version), UPDATER_EXE_NAME)"))
    assert.ok(block.includes('detached: true'))
    assert.ok(block.includes("--plan"))
})

test('差异超阈值（默认 70%）回退完整包，并记录 fallbackReason', () => {
    assert.ok(mainSource.includes('function incrementalMaxRatio()'))
    assert.ok(mainSource.includes('return normalizeMaxRatio(process.env.CHIRON_INCREMENTAL_MAX_RATIO)'))
    const block = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(block.includes('maxRatio: incrementalMaxRatio()'))
    const planIdx = block.indexOf('computeIncrementalPlan({')
    const gateIdx = block.indexOf("if (plan.mode !== 'incremental')")
    const fallbackIdx = block.indexOf("return fallback(plan.fallbackReason || 'ratio')")
    assert.ok(planIdx >= 0 && gateIdx > planIdx && fallbackIdx > gateIdx)
    const head = block.slice(0, block.indexOf('if (!incrementalEnabled())'))
    assert.ok(head.includes('job.mode = \'full\''))
    assert.ok(head.includes('job.fallbackReason = reason'))
    assert.ok(head.includes('job.incremental = null'))
    assert.ok(head.includes('await persistUpdateJob(true)'))
})

test('增量只在打包后的 Windows x64 启用，且可用环境变量关闭', () => {
    const enabled = sliceBetween(mainSource, 'function incrementalEnabled()', 'function incrementalMaxRatio()')
    assert.ok(enabled.includes("process.env.CHIRON_INCREMENTAL_DISABLED === '1'"))
    assert.ok(enabled.includes("process.platform !== 'win32'"))
    assert.ok(enabled.includes("process.arch !== 'x64'"))
    assert.ok(enabled.includes('!app.isPackaged'))
})

test('runUpdateJob 先尝试增量，回退后进入保留完整的 runFullUpdateJob', () => {
    const wrapper = sliceBetween(mainSource, 'async function runUpdateJob()', 'async function runFullUpdateJob')
    assert.ok(wrapper.includes('await tryIncrementalUpdate(job)'))
    assert.ok(wrapper.includes("if (outcome === 'done') return"))
    assert.ok(wrapper.includes('await runFullUpdateJob(job)'))
    assert.ok(wrapper.includes('job.state !== \'ready\''))
    assert.ok(wrapper.includes('!fs.existsSync(finalInstaller)'))

    const full = sliceBetween(mainSource, 'async function runFullUpdateJob(job)', 'async function startUpdateInstall')
    assert.ok(full.includes('gateInstallerLaunch({'))
    assert.ok(full.includes('fetchInstallerSignature(job)'))
    assert.ok(full.includes('sha512File(final)'))
    assert.ok(full.includes('shell.openPath(final)'))
})

test('恢复与兼容：旧 state.json 按完整包处理，新任务带 mode/fallbackReason/incremental', () => {
    const loadBlock = sliceBetween(mainSource, 'async function loadUpdateJob()', 'function validUpdateJob')
    assert.ok(loadBlock.includes("if (!parsed.mode) parsed.mode = 'full'"))
    assert.ok(loadBlock.includes("parsed.state = 'paused'"))

    const validBlock = sliceBetween(mainSource, 'function validUpdateJob(job)', 'function newUpdateJobFromLatest')
    assert.ok(validBlock.includes("!['', 'full', 'incremental'].includes(job.mode)"))
    assert.ok(validBlock.includes('typeof job.fallbackReason'))

    const freshBlock = sliceBetween(mainSource, 'function newUpdateJobFromLatest()', 'async function sha512File')
    assert.ok(freshBlock.includes("mode: ''"))
    assert.ok(freshBlock.includes("fallbackReason: ''"))
    assert.ok(freshBlock.includes('incremental: null'))
})

test('落盘清单使用前重新验签，清单版本必须与任务版本一致', () => {
    const sourceBlock = sliceBetween(mainSource, 'async function loadIncrementalSource', '/* 本地扫描结果缓存')
    assert.ok(sourceBlock.includes('verifySignature(raw, sigText, updatePublicKey())'))
    assert.match(sourceBlock, /if \(!verified\.ok\)[\s\S]*?return null/)
    assert.ok(sourceBlock.includes('incrementalTagMatchesVersion(tag, version)'))
    assert.match(sourceBlock, /version,\s*\}\)/)
})

test('前端类型、VersionPanel 文案与三语 key 同步', () => {
    assert.ok(deviceSource.includes('incremental?: boolean'))
    assert.ok(deviceSource.includes("mode?: '' | 'incremental' | 'full'"))
    assert.ok(deviceSource.includes('fallbackReason?: string'))
    assert.ok(deviceSource.includes('export interface UpdateIncrementalSummary'))

    assert.ok(panelSource.includes("t('settings.version_incremental_hint'"))
    assert.ok(panelSource.includes("$t('settings.version_incremental_fallback')"))
    assert.ok(panelSource.includes("$t('settings.version_incremental_available')"))
    assert.ok(panelSource.includes("'ratio'"))
    assert.ok(panelSource.includes("'compressed-larger'"))
    assert.ok(panelSource.includes('j.mode === \'full\''))

    for (const locale of ['zh-CN', 'en-US', 'ar']) {
        const source = read(`frontend-vue/src/locales/${locale}/settings.ts`)
        for (const key of [
            'version_incremental_available',
            'version_incremental_hint',
            'version_incremental_fallback',
        ]) {
            assert.ok(source.includes(`${key}:`), `${locale} missing ${key}`)
        }
        const hintLine = source.split('\n').find((line) => line.includes('version_incremental_hint:')) || ''
        assert.ok(hintLine.includes('{size}'), `${locale} hint missing {size} placeholder`)
    }
})
