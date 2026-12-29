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
        'renameWithRetry',
        'isTransientFsError',
        'rangeCacheMetaPath',
        'writeRangeCacheMeta',
        'isRangeCacheValid',
        'extractZipEntry',
        'filterStagedFiles',
        'verifyStagedFiles',
        'ensureInstalledFilesBaseline',
        'installedFilesPath',
        'buildApplyPlan',
        'writeApplyPlan',
        'writeFileAtomic',
        'pruneStaleUpdateDirs',
        'normalizeMaxRatio',
        'isSafeVersionSegment',
        'versionDirFor',
        'readUpdaterOutcome',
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
        /validateFilesManifest\(parsed,\s*\{[^}]*platform: 'win32'[^}]*arch: 'x64'[^}]*version[^}]*\}\)/,
    )
    assert.match(fetchBlock, /validateFilesManifest\(parsed,\s*\{[^}]*releaseTag: tag[^}]*\}\)/)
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
        'fs.promises.copyFile(updaterSource, updaterDst)',
        "job.state = 'launching'",
        'const child = spawn(',
        'app.quit()',
    ])
    // updater 不能从安装目录就地运行（会被自己替换），必须复制到版本目录再拉起。
    assert.ok(block.includes("const updaterSrc = path.join(process.resourcesPath, UPDATER_EXE_NAME)"))
    assert.ok(block.includes("`chiron-updater-${process.pid}-${Date.now()}.exe`"), 'updater 副本必须使用唯一文件名')
    assert.ok(block.includes('detached: true'))
    assert.ok(block.includes("--plan"))
    assert.ok(block.includes('updaterSource = stagedUpdater'), '目标版本自带的 updater 在计划内时必须优先使用 staged 副本')
    assert.ok(block.includes('launchArgs: process.argv.slice(1)'), '重启时必须保留原进程启动参数')
    // P2-4/P2-5：准备与拉起失败必须回退完整安装包；launching 必须在 spawn 之前落盘。
    assert.ok(block.includes("return fallback('apply-plan')"), 'apply 计划/复制 updater 失败必须回退完整包')
    assert.ok(block.includes("return fallback('updater-spawn')"), 'spawn updater 失败必须回退完整包')
    const launchIdx = block.indexOf("job.state = 'launching'")
    const persistIdx = block.indexOf('await persistUpdateJob(true)', launchIdx)
    const spawnIdx = block.indexOf('const child = spawn(', launchIdx)
    assert.ok(launchIdx >= 0 && persistIdx > launchIdx && spawnIdx > persistIdx, '必须先持久化 launching 再 spawn updater')
})

test('Range 缓存写满也要校验内容指纹；解压/条目/Range 错误清理缓存后提示重试', () => {
    const rangeBlock = sliceBetween(mainSource, 'async function downloadArchiveRange', 'async function tryIncrementalUpdate')
    assert.ok(rangeBlock.includes('isRangeCacheValid(rangePath, length)'), '写满的 range 缓存复用前必须校验内容指纹')
    assert.ok(rangeBlock.includes('staleBytes = st.size'), '指纹不符的旧缓存要丢弃重下')
    assert.ok(
        rangeBlock.includes('writeRangeCacheMeta(rangePath, length,'),
        '完整区间写完后必须落指纹（写入时同步算出的 sha256 直接传入，避免再整段重读）',
    )
    assert.ok(rangeBlock.includes('onBytes?.(-staleBytes)'), '丢弃坏缓存要回调负字节修正进度')

    const tryBlock = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(tryBlock.includes('isIncrementalChecksumError(err)'))
    assert.ok(tryBlock.includes('clearIncrementalArtifacts(job.version)'))
    assert.equal(
        tryBlock.includes('if (st.isFile() && st.size === group.length) continue'),
        false,
        '不能按文件大小直接跳过，必须交给 downloadArchiveRange 校验指纹',
    )

    const checksumFn = mainSource.slice(
        mainSource.indexOf('function isIncrementalChecksumError'),
        mainSource.indexOf('async function clearIncrementalArtifacts'),
    )
    for (const marker of ['decompress-failed', 'empty-entry-invalid', 'range-invalid', 'range-out-of-bounds']) {
        assert.ok(checksumFn.includes(marker), `checksum 分类缺少 ${marker}`)
    }

    const incSource = read('frontend-vue/electron/update-incremental.cjs')
    const metaBlock = sliceBetween(incSource, 'function rangeCacheMetaPath', 'async function extractZipEntry')
    assert.ok(metaBlock.includes('schema: 1, length, sha256'))
    assert.ok(metaBlock.includes('(await sha256File(rangePath)) === String(meta.sha256).toLowerCase()'))
    const extractBlock = sliceBetween(incSource, 'async function extractZipEntry', 'async function filterStagedFiles')
    assert.ok(extractBlock.includes('decompress-failed'))
    assert.ok(extractBlock.includes('renameWithRetry(workTmp, destPath'), '解压落盘必须走占用重试')
    assert.equal(extractBlock.includes('tmpPath || `${destPath}.part`'), false, '临时文件不能复用固定的 .part 名称')
    assert.ok(extractBlock.includes('${destPath}.part-${process.pid}-'), '默认临时文件必须唯一')
})

test('增量落盘遇到占用类错误时重试，仍失败则回退完整安装包', () => {
    const block = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(block.includes('await renameWithRetry(tmp, dest)'))
    assert.ok(block.includes("} else if (isTransientFsError(err)) {"))
    assert.ok(block.includes("return fallback('fs-busy')"))
    const full = sliceBetween(mainSource, 'async function runFullUpdateJob(job)', 'async function startUpdateInstall')
    assert.ok(full.includes('await renameWithRetry(part, final)'))
})

test('删除清单只取 updater 按签名清单写入的 owned 基线；扫描基线回退完整安装包', () => {
    const block = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(block.includes('baseline.owned !== true'), '必须校验基线 owned 标记')
    assert.ok(block.includes("return fallback('no-baseline')"), '扫描基线/旧格式基线必须回退 no-baseline')
    assert.ok(block.includes('baselinePaths: baseline.owned === true ? baseline.files : null'))

    const incSource = read('frontend-vue/electron/update-incremental.cjs')
    const readBlock = sliceBetween(incSource, 'async function readInstalledBaseline', 'async function ensureInstalledFilesBaseline')
    assert.ok(readBlock.includes('owned: parsed.owned === true'))
    assert.ok(readBlock.includes('installRoot'))
    const ensureBlock = sliceBetween(incSource, 'async function ensureInstalledFilesBaseline', 'function buildApplyPlan')
    assert.ok(ensureBlock.includes('owned: false'))
    assert.ok(ensureBlock.includes('normalizeInstallRoot(existing.installRoot) === normalizeInstallRoot(rootAbs)'))
    assert.ok(ensureBlock.includes('installRoot: rootAbs'))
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
    const loadBlock = sliceBetween(mainSource, 'async function loadUpdateJobFromDisk()', 'function validUpdateJob')
    assert.ok(loadBlock.includes("if (!parsed.mode) parsed.mode = 'full'"))
    assert.ok(loadBlock.includes("parsed.state = 'paused'"))
    // P1-6：任务目标版本已是当前运行版本时必须清掉残留 state.json。
    assert.ok(loadBlock.includes('parsed.version === app.getVersion()'))
    // P1-7：旧版 mode=incremental + state=ready（本地已一致）迁移为 applied 终态。
    assert.ok(loadBlock.includes("parsed.mode === 'incremental' && parsed.state === 'ready'"))
    assert.ok(loadBlock.includes("parsed.state = 'applied'"))
    // 上次交棒 updater 后重启：必须消费 result.json / updater.log，把失败与回滚状态展示出来。
    assert.ok(loadBlock.includes('readUpdaterOutcome(versionDirFor(updateRootDir(), parsed.version))'))
    assert.ok(loadBlock.includes("parsed.state = 'error'"))
    assert.ok(loadBlock.includes('已回滚到旧版本'))
    assert.ok(loadBlock.includes('回滚未完成'))
    assert.ok(loadBlock.includes('更新已应用，但未能自动重启'))
    assert.ok(loadBlock.includes("parsed.reason = 'updater'"))
    assert.ok(loadBlock.includes("parsed.reason = 'relaunch'"))
    assert.ok(loadBlock.includes("outcome.version === app.getVersion()"))

    const validBlock = sliceBetween(mainSource, 'function validUpdateJob(job)', 'function newUpdateJobFromLatest')
    assert.ok(validBlock.includes("!['', 'full', 'incremental'].includes(job.mode)"))
    assert.ok(validBlock.includes('typeof job.fallbackReason'))

    const freshBlock = sliceBetween(mainSource, 'function newUpdateJobFromLatest()', 'async function sha512File')
    assert.ok(freshBlock.includes("mode: ''"))
    assert.ok(freshBlock.includes("fallbackReason: ''"))
    assert.ok(freshBlock.includes('incremental: null'))
    assert.ok(freshBlock.includes('installerSize: Number(file.size) || 0'))
})

test('落盘清单使用前重新验签，清单版本必须与任务版本一致', () => {
    const sourceBlock = sliceBetween(mainSource, 'async function loadIncrementalSource', '/* 本地扫描结果缓存')
    assert.ok(sourceBlock.includes('verifySignature(raw, sigText, updatePublicKey())'))
    assert.match(sourceBlock, /if \(!verified\.ok\)[\s\S]*?return null/)
    assert.ok(sourceBlock.includes('incrementalTagMatchesVersion(tag, version)'))
    assert.match(sourceBlock, /version,\s*releaseTag: tag,\s*\}\)/)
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
    // P2-13：所有会切回完整包的回退原因都要在 UI 上说明（fs-busy/no-manifest/... 等）。
    for (const reason of [
        'fs-busy',
        'no-manifest',
        'baseline-failed',
        'scan-failed',
        'plan-failed',
        'updater-missing',
        'launcher-missing',
    ]) {
        assert.ok(panelSource.includes(`'${reason}'`), `fallback 原因未在 UI 展示: ${reason}`)
    }
    assert.ok(panelSource.includes('version_incremental_fallback_generic'))
    // P1-7：applied 终态隐藏安装按钮并展示专用 Tag。
    assert.ok(deviceSource.includes("'applied'"))
    assert.ok(panelSource.includes('!jobApplied'))
    assert.ok(panelSource.includes('version_update_applied'))

    for (const locale of ['zh-CN', 'en-US', 'ar']) {
        const source = read(`frontend-vue/src/locales/${locale}/settings.ts`)
        for (const key of [
            'version_incremental_available',
            'version_incremental_hint',
            'version_incremental_fallback',
            'version_incremental_fallback_generic',
            'version_update_applied',
        ]) {
            assert.ok(source.includes(`${key}:`), `${locale} missing ${key}`)
        }
        const hintLine = source.split('\n').find((line) => line.includes('version_incremental_hint:')) || ''
        assert.ok(hintLine.includes('{size}'), `${locale} hint missing {size} placeholder`)
    }
})

test('增量本地一致终态化为 applied：不落回完整包下载，旧 ready 组合迁移', () => {
    const incBlock = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(incBlock.includes("job.state = 'applied'"))
    assert.ok(!incBlock.includes("job.state = 'ready'"), '增量路径不得写入 ready（ready 仅表示完整包安装器已拉起）')
    const installBlock = sliceBetween(mainSource, 'async function startUpdateInstall()', '// userData 根必须在这里定下来')
    assert.ok(installBlock.includes("if (updateJob.state === 'applied')"))
    assert.ok(installBlock.includes('started: false'))
    assert.ok(installBlock.includes("if (updateJob.state === 'ready')"))
    // 完整包的 ready 分支与 runUpdateJob 的 ready 跳过条件保持不变
    assert.ok(mainSource.includes("job.state !== 'ready'"))
    assert.ok(panelSource.includes("job.state === 'applied'"))
})

test('P2 修复：状态原子持久化、启动恢复与清理、探测负缓存、installerSize 与 updater 选择', () => {
    // 缺陷 16：并发持久化不能争抢同一个固定 .tmp，且快照按队列串行落盘。
    const persistBlock = sliceBetween(mainSource, 'async function persistUpdateJob', 'async function loadUpdateJobFromDisk')
    assert.ok(persistBlock.includes('updateJobPersistQueue'))
    assert.ok(persistBlock.includes('const snapshot = JSON.stringify(updateJob)'))
    assert.ok(persistBlock.includes('writeFileAtomic(updateStatePath(), snapshot)'))
    assert.equal(persistBlock.includes('updateStatePath()}.tmp'), false, '不得再拼固定 .tmp 路径')

    // 缺陷 8/启动恢复：whenReady 立即恢复任务，后台清扫旧版本目录并保留活动任务版本。
    assert.ok(mainSource.includes('void loadUpdateJob().catch('), 'whenReady 启动即恢复上次更新任务')
    const cleanupBlock = sliceBetween(mainSource, 'function scheduleUpdateDirsCleanup()', 'async function loadUpdateJob()')
    assert.ok(cleanupBlock.includes('pruneStaleUpdateDirs(updateRootDir(), keep, {'))
    assert.ok(cleanupBlock.includes('minAgeMs: 10 * 60 * 1000'))
    assert.ok(cleanupBlock.includes('if (updateJob && isSafeVersionSegment(updateJob.version)) keep.push(updateJob.version)'))
    assert.ok(cleanupBlock.includes('updateDirsCleanupStarted'))

    // 缺陷 10：已知 tag 只探测该 tag，短超时 + 失败负缓存，清单原子落盘。
    const fetchBlock = sliceBetween(mainSource, 'async function fetchIncrementalManifest', 'async function attachIncrementalInfo')
    assert.ok(fetchBlock.includes('if (lastUpdate.tag)'))
    assert.ok(fetchBlock.includes('INCREMENTAL_PROBE_TIMEOUT_MS'))
    assert.ok(fetchBlock.includes('isIncrementalMissFresh(version, tag)'))
    assert.ok(fetchBlock.includes('rememberIncrementalMiss(version, tag)'))
    assert.ok(fetchBlock.includes('forgetIncrementalMiss(version, tag)'))
    assert.ok(fetchBlock.includes('Promise.all('))
    assert.ok(fetchBlock.includes('writeFileAtomic(path.join(dir, INCREMENTAL_SIGNATURE_FILE), sigText)'))
    assert.ok(fetchBlock.includes('writeFileAtomic(path.join(dir, INCREMENTAL_MANIFEST_FILE), raw)'))
    assert.ok(fetchBlock.includes('writeFileAtomic(path.join(dir, INCREMENTAL_META_FILE), JSON.stringify({tag}))'))

    // 缺陷 14/15/17：installerSize 持久化 + HEAD 探测、staged 新 updater 优先、重启参数保留、空条目唯一临时文件。
    const tryBlock = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(tryBlock.includes('let installerSize = Number(job.installerSize) || Number(lastUpdate?.file?.size) || 0'))
    assert.ok(tryBlock.includes('installerSize = await probeInstallerSize(job.url)'))
    assert.ok(tryBlock.includes('if (installerSize > 0) job.installerSize = installerSize'))
    assert.ok(tryBlock.includes('updaterSource = stagedUpdater'))
    assert.ok(tryBlock.includes('stagedUpdaterEntry = plan.download.find('))
    assert.ok(tryBlock.includes('launchArgs: process.argv.slice(1)'))
    assert.ok(tryBlock.includes('fs.promises.copyFile(updaterSource, updaterDst)'))
    assert.ok(tryBlock.includes('const tmp = `${dest}.part-${process.pid}-${Date.now()}'))

    const probeBlock = sliceBetween(mainSource, 'async function probeInstallerSize(url)', '/** 把清单转成对渲染层的检查结果')
    assert.ok(probeBlock.includes("method: 'HEAD'"))
    assert.ok(probeBlock.includes("res.headers.get('content-length')"))
    assert.ok(probeBlock.includes('INCREMENTAL_PROBE_TIMEOUT_MS'))

    const full = sliceBetween(mainSource, 'async function runFullUpdateJob(job)', 'async function startUpdateInstall')
    assert.ok(full.includes('job.installerSize = job.total'))
    const freshBlock = sliceBetween(mainSource, 'function newUpdateJobFromLatest()', 'async function sha512File')
    assert.ok(freshBlock.includes('installerSize: Number(file.size) || 0'))
})

test('P3 加固：重启按钮/IPC、hash cache 原子写、tag 交叉校验、owned 基线恢复、清理跳过近期目录', () => {
    // applied 终态可一键重启：主进程 IPC（受信任来源校验）+ preload + 渲染层按钮 + 三语 key。
    const relaunchBlock = sliceBetween(mainSource, "ipcMain.handle('desktop:relaunch-app'", "ipcMain.handle(")
    assert.ok(relaunchBlock.includes('assertTrustedSender(event)'))
    assert.ok(relaunchBlock.includes('app.relaunch()'))
    assert.ok(relaunchBlock.includes('app.exit(0)'))
    assert.ok(read('frontend-vue/electron/preload.cjs').includes("relaunchApp: () => ipcRenderer.invoke('desktop:relaunch-app')"))
    assert.ok(deviceSource.includes('relaunchApp?: () => Promise<{ ok?: boolean; message?: string }>'))
    assert.ok(deviceSource.includes('async function relaunchApp()'))
    assert.ok(panelSource.includes('@click="restart"'))
    assert.ok(panelSource.includes('v-if="jobApplied"'))
    for (const lang of ['zh-CN', 'en-US', 'ar']) {
        assert.ok(read(`frontend-vue/src/locales/${lang}/settings.ts`).includes('version_update_restart'), lang)
    }

    // hash cache 原子写：不得再拼固定 .tmp + 裸 rename。
    const hashCacheBlock = sliceBetween(mainSource, 'async function saveIncrementalHashCache', 'async function')
    assert.ok(hashCacheBlock.includes('writeFileAtomic(file,'))
    assert.equal(hashCacheBlock.includes('${file}.tmp'), false)

    // tag 与清单版本交叉校验 + owned:false 回查官方清单重建基线。
    const releaseListBlock = sliceBetween(mainSource, 'async function checkUpdateViaReleaseList', 'async function checkAppUpdate')
    assert.ok(releaseListBlock.includes('incrementalTagMatchesVersion(String(release.tag'))
    const tryBlock = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(tryBlock.includes('recoverOwnedBaselineFromOfficial('))
    const recoverBlock = sliceBetween(mainSource, 'async function recoverOwnedBaselineFromOfficial', 'async function tryIncrementalUpdate')
    assert.ok(recoverBlock.includes('verifySignature(raw, sigText, updatePublicKey())'))
    assert.ok(recoverBlock.includes('validateFilesManifest('))
    assert.ok(recoverBlock.includes('owned: true'))
    assert.ok(recoverBlock.includes('writeInstalledBaseline('))

    // 启动清理跳过近期/活跃目录。
    assert.ok(mainSource.includes('minAgeMs: 10 * 60 * 1000'))
})

test('P4 加固：陈旧 lock 时效、公钥覆盖门禁、install-root 绑定、重定向白名单与全量下载网络续传重试', () => {
    // updater.lock 时效窗口：startedAt 过期即清理，不因 PID 复用锁死启动。
    const lockBlock = sliceBetween(mainSource, 'async function readActiveUpdaterLock', 'async function handleActiveUpdaterOnBoot')
    assert.ok(lockBlock.includes('UPDATER_LOCK_STALE_MS'))
    assert.ok(lockBlock.includes('Date.parse(parsed.startedAt)'))
    assert.ok(lockBlock.includes('清理陈旧的 updater.lock'))
    assert.ok(mainSource.includes('const UPDATER_LOCK_STALE_MS = 30 * 60 * 1000'))

    // 打包环境默认忽略 CHIRON_UPDATE_PUBKEY 覆盖。
    const keyBlock = sliceBetween(mainSource, 'function updatePublicKey()', 'function incrementalEnabled()')
    assert.ok(keyBlock.includes('CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE'))
    assert.ok(keyBlock.includes('app.isPackaged'))

    // apply.json 的 installRoot 与启动器传入目录绑定。
    const spawnBlock = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(spawnBlock.includes("'--install-root', installRoot"))

    // 重定向后的最终响应域名白名单，每个 net.fetch 响应都要校验。
    assert.ok(mainSource.includes('TRUSTED_UPDATE_HOSTS'))
    for (const host of ['github.com', 'objects.githubusercontent.com', 'release-assets.githubusercontent.com']) {
        assert.ok(mainSource.includes(`'${host}'`), host)
    }
    const checks = (mainSource.match(/^\s*assertTrustedUpdateResponse\(res\)/gm) || []).length
    assert.ok(checks >= 5, `每个 net.fetch 响应都需校验最终域名，当前 ${checks} 处`)

    // 全量下载瞬时网络错误：1 秒退避、保留 .part 续传、空闲超时不重试。
    const full = sliceBetween(mainSource, 'async function runFullUpdateJob(job)', 'async function startUpdateInstall')
    assert.ok(full.includes('retryPause()'))
    assert.ok(full.includes('refreshStart()'))
    assert.ok(full.includes('attempt < 2'))
    assert.ok(full.includes('controller.signal.aborted'))
    assert.ok(full.includes('安装包下载网络错误'))
    assert.ok(full.includes('安装包下载中断'))

    // owned 基线恢复：候选 tag 覆盖 lastUpdate.tag + V/v/裸版本号，并并发探测。
    const recoverBlock = sliceBetween(mainSource, 'async function recoverOwnedBaselineFromOfficial', 'async function tryIncrementalUpdate')
    assert.ok(recoverBlock.includes('candidateTags.push(`V${version}`, `v${version}`, String(version))'))
    assert.ok(recoverBlock.includes('await Promise.all('))
})

test('P5 加固：apply.json 哈希经命令行绑定给更新器，磁盘预检查询失败留痕但不阻断', () => {
    const spawnBlock = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(spawnBlock.includes("'--plan-sha256', applyPlanSHA256"))
    assert.ok(spawnBlock.includes("createHash('sha256')"))
    assert.ok(spawnBlock.includes('readFile(applyPlan.applyPath)'))

    const goSource = read('cmd/chiron-updater/main.go')
    assert.ok(goSource.includes('expectedPlanSHA256'))
    assert.ok(goSource.includes('"plan-sha256"'))
    assert.ok(goSource.includes('apply plan hash mismatch'))
    assert.ok(goSource.includes('disk space check skipped'))
    assert.equal(goSource.includes('_ = path'), false)
})

test('P1：增量 Range 并发下载（有界并发、共享 AbortController、失败中止其余区间）', () => {
    const block = sliceBetween(mainSource, 'async function tryIncrementalUpdate', 'async function runUpdateJob')
    assert.ok(block.includes('runWithConcurrency(allRanges, incrementalConcurrency()'))
    assert.ok(block.includes('planPatchDownloads({manifest, files: patchEntries})'))
    assert.ok(block.includes('applyPatchEntry({'))
    assert.ok(block.includes("return fallback('patch-old-mismatch')"))
    assert.ok(block.includes('rangeFailed = true'))
    assert.ok(block.includes('controller.abort()'))
    assert.ok(block.includes('!rangeFailed && (controller.signal.aborted'))
    assert.ok(mainSource.includes('CHIRON_INCREMENTAL_CONCURRENCY'))
    assert.ok(mainSource.includes('function incrementalConcurrency()'))
    assert.equal(typeof require('../update-incremental.cjs').runWithConcurrency, 'function')
})
