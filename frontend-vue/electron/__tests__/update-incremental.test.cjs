'use strict'

const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const fsp = require('node:fs/promises')
const os = require('node:os')
const path = require('node:path')
const crypto = require('node:crypto')
const {pathToFileURL} = require('node:url')

const inc = require('../update-incremental.cjs')

function makeTemp(prefix) {
    return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

function writeTree(root, files) {
    for (const [rel, content] of Object.entries(files)) {
        const abs = path.join(root, ...rel.split('/'))
        fs.mkdirSync(path.dirname(abs), {recursive: true})
        fs.writeFileSync(abs, content)
    }
}

async function buildManifestFromTree(releaseDir, rootDir, version = '1.2.3') {
    const mod = await import(pathToFileURL(path.resolve(__dirname, '../../../scripts/build-file-manifest.mjs')).href)
    return mod.buildFileManifest({releaseDir, rootDir, version, shardBytes: 1024 * 1024})
}

function iterFiles(dir) {
    const out = []
    for (const entry of fs.readdirSync(dir, {withFileTypes: true})) {
        const abs = path.join(dir, entry.name)
        if (entry.isDirectory()) out.push(...iterFiles(abs))
        else out.push(abs)
    }
    return out
}

test('路径安全：拒绝 ..、绝对路径、反斜杠、保留名与尾随点', () => {
    assert.equal(inc.isSafeRelativePath('resources/app.asar'), true)
    assert.equal(inc.isSafeRelativePath('dist/assets/foo-bar.123.js'), true)
    for (const bad of [
        '',
        '../evil.txt',
        'a/../../evil.txt',
        '/etc/passwd',
        'C:/Windows/system32',
        'a\\b.txt',
        'a//b.txt',
        './a.txt',
        'a/./b.txt',
        'con.txt',
        'dir/NUL',
        'trail. ',
        'dir./x',
        'q?.txt',
        'a\0b',
    ]) {
        assert.equal(inc.isSafeRelativePath(bad), false, `应拒绝：${JSON.stringify(bad)}`)
    }
    assert.equal(inc.filesManifestUrlForTag('Athenavi/chiron', 'v1.2.3'), 'https://github.com/Athenavi/chiron/releases/download/v1.2.3/files.json')
    assert.equal(inc.filesManifestUrlForTag('bad', 'v1'), '')
    assert.equal(inc.filesManifestUrlForTag('a/b', ''), '')
    assert.equal(inc.decodeSignatureBase64('not base64!!'), null)
    assert.equal(inc.decodeSignatureBase64(Buffer.alloc(63).toString('base64')), null)
    assert.equal(inc.decodeSignatureBase64(Buffer.alloc(64, 1).toString('base64')).length, 64)
})

test('validateFilesManifest：四段版本号（0.1.261220.01）的清单通过', async () => {
    const tmp = makeTemp('chiron-inc-v4-')
    try {
        const root = path.join(tmp, 'new')
        writeTree(root, {'Chiron.exe': Buffer.from('launcher')})
        const {manifest} = await buildManifestFromTree(tmp, root, '0.1.261220.01')
        const ok = inc.validateFilesManifest(manifest, {version: '0.1.261220.01'})
        assert.equal(ok.ok, true, JSON.stringify(ok.errors))
        assert.equal(ok.manifest.version, '0.1.261220.01')
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('validateFilesManifest：接受真实构建器产物，篡改任一字段即拒绝', async () => {
    const tmp = makeTemp('chiron-inc-validate-')
    try {
        const root = path.join(tmp, 'new')
        writeTree(root, {
            'Chiron.exe': Buffer.from('MZ launcher '.repeat(100)),
            'resources/a.txt': Buffer.from('hello\n'.repeat(200)),
            'resources/pic.png': Buffer.from([1, 2, 3, 4, 5]),
            'resources/empty.txt': Buffer.alloc(0),
        })
        const {manifest} = await buildManifestFromTree(tmp, root, '1.2.3')
        const ok = inc.validateFilesManifest(manifest, {version: '1.2.3'})
        assert.equal(ok.ok, true, JSON.stringify(ok.errors))
        assert.equal(ok.manifest.fileCount, 4)
        assert.equal(ok.manifest.totalSize, manifest.totalSize)
        assert.equal(ok.manifest.files[0].path, manifest.files[0].path)

        const clone = () => JSON.parse(JSON.stringify(manifest))
        const expectFail = (mutate, needle) => {
            const m = clone()
            mutate(m)
            const res = inc.validateFilesManifest(m, {version: '1.2.3'})
            assert.equal(res.ok, false, `应拒绝（期望 ${needle}）`)
            assert.ok(res.errors.some((e) => e.includes(needle)), `errors=${JSON.stringify(res.errors)} 应包含 ${needle}`)
        }
        expectFail((m) => {
            m.version = '1.2.4'
        }, 'version-mismatch')
        expectFail((m) => {
            m.schema = 2
        }, 'schema')
        expectFail((m) => {
            m.platform = 'linux'
        }, 'platform')
        expectFail((m) => {
            m.arch = 'arm64'
        }, 'arch')
        expectFail((m) => {
            m.files[0].path = '../evil.txt'
        }, 'path-unsafe')
        expectFail((m) => {
            m.files[1].path = m.files[0].path
        }, 'duplicate')
        expectFail((m) => {
            m.files[0].sha256 = 'zz'
        }, 'sha256')
        expectFail((m) => {
            m.files[0].size = -1
        }, 'size')
        expectFail((m) => {
            m.files[0].offset = m.archives[0].size
        }, 'range')
        expectFail((m) => {
            m.files[0].method = 5
        }, 'method')
        expectFail((m) => {
            m.files[0].archive = 'other.zip'
        }, 'archive')
        expectFail((m) => {
            m.archives[0].name = '../evil.zip'
        }, 'archive-name-unsafe')
        expectFail((m) => {
            m.fileCount = 99
        }, 'file-count')
        expectFail((m) => {
            m.totalSize += 1
        }, 'total-size')
        expectFail((m) => {
            m.files = []
        }, 'files-missing')
        expectFail((m) => {
            m.archives = []
        }, 'archives-missing')

        // store 方法的 csize 必须等于 size
        const storeFile = clone()
        const pngIdx = storeFile.files.findIndex((f) => f.path === 'resources/pic.png')
        storeFile.files[pngIdx].csize -= 1
        const res = inc.validateFilesManifest(storeFile, {version: '1.2.3'})
        assert.equal(res.ok, false)
        assert.ok(res.errors.some((e) => e.includes('store-size')))
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('scanInstallFiles 与 computeIncrementalPlan：相同跳过、70% 阈值边界、删除列表、回退原因', async () => {
    const tmp = makeTemp('chiron-inc-plan-')
    try {
        const root = path.join(tmp, 'new')
        const files = {
            'same.txt': Buffer.from('same content'.repeat(10)),
            'changed.txt': Buffer.from('new version of file'),
            'new.txt': Buffer.from('brand new file'),
            'removed-later.txt': Buffer.from('still here'),
        }
        writeTree(root, files)
        const {manifest} = await buildManifestFromTree(tmp, root, '2.0.0')

        const installRoot = path.join(tmp, 'installed')
        writeTree(installRoot, {
            'same.txt': files['same.txt'],
            'changed.txt': Buffer.from('old content'),
            'removed-later.txt': files['removed-later.txt'],
            'old-only.txt': Buffer.from('old file to delete'),
        })

        const first = await inc.scanInstallFiles({installRoot, manifest})
        assert.equal(first.status.get('same.txt').same, true)
        assert.equal(first.status.get('changed.txt').same, false)
        assert.equal(first.status.get('new.txt').same, false)
        assert.equal(first.status.get('removed-later.txt').same, true)
        // 只有大小相同的条目才需要算/记录 sha256 缓存（same.txt 与 removed-later.txt）
        assert.equal(first.cache.size, 2)
        // 'new.txt' 本地不存在，不进入缓存
        assert.equal(first.cache.has('new.txt'), false)

        // 缓存命中：同 size + mtime 时不重新读文件（把缓存 sha 改成错误值可观察到被直接采用）
        const cached = new Map(first.cache)
        const sameEntry = cached.get('same.txt')
        cached.set('same.txt', {...sameEntry, sha256: 'f'.repeat(64)})
        const second = await inc.scanInstallFiles({installRoot, manifest, hashCache: cached})
        assert.equal(second.status.get('same.txt').same, false, '缓存 sha 被采用（不再重算）')

        const baseline = ['same.txt', 'changed.txt', 'removed-later.txt', 'old-only.txt', 'old dir/x.bin', '../escape.txt']
        const plan = inc.computeIncrementalPlan({
            manifest,
            status: first.status,
            baselinePaths: baseline,
            maxRatio: 0.7,
            installerSize: 0,
        })
        assert.equal(plan.mode, 'incremental')
        assert.equal(plan.fallbackReason, '')
        assert.deepEqual(plan.download.map((f) => f.path).sort(), ['changed.txt', 'new.txt'])
        assert.deepEqual(plan.deleteList, ['old dir/x.bin', 'old-only.txt'])
        assert.equal(plan.totalBytes, manifest.totalSize)
        assert.ok(plan.ratio > 0 && plan.ratio < 0.7)
        assert.equal(plan.downloadBytes, plan.download.reduce((n, f) => n + f.size, 0))

        // 阈值：> 0.7 回退；== 0.7 不回退
        const changedSize = manifest.files.find((f) => f.path === 'changed.txt').size
        const newSize = manifest.files.find((f) => f.path === 'new.txt').size
        const downloadBytes = changedSize + newSize
        const exactly70 = inc.computeIncrementalPlan({
            manifest,
            status: first.status,
            baselinePaths: baseline,
            maxRatio: downloadBytes / manifest.totalSize, // 等于 ratio → 不触发 >
        })
        assert.equal(exactly70.mode, 'incremental')
        const justBelow = inc.computeIncrementalPlan({
            manifest,
            status: first.status,
            baselinePaths: baseline,
            maxRatio: downloadBytes / manifest.totalSize - 0.0001,
        })
        assert.equal(justBelow.mode, 'full')
        assert.equal(justBelow.fallbackReason, 'ratio')

        const noBaseline = inc.computeIncrementalPlan({
            manifest,
            status: first.status,
            baselinePaths: null,
        })
        assert.equal(noBaseline.mode, 'full')
        assert.equal(noBaseline.fallbackReason, 'no-baseline')

        const compressedLarger = inc.computeIncrementalPlan({
            manifest,
            status: first.status,
            baselinePaths: baseline,
            installerSize: Math.max(1, plan.downloadCompressed - 1),
        })
        assert.equal(compressedLarger.mode, 'full')
        assert.equal(compressedLarger.fallbackReason, 'compressed-larger')

        // 非法阈值回退默认 0.7
        assert.equal(inc.normalizeMaxRatio('abc'), 0.7)
        assert.equal(inc.normalizeMaxRatio('0.5'), 0.5)
        assert.equal(inc.normalizeMaxRatio(-1), 0.7)
        assert.equal(inc.normalizeMaxRatio(2), 0.7)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('planRangeDownloads：合并邻近区间、整包阈值、空条目跳过与越界拒绝', () => {
    const manifest = {
        archives: [
            {name: 'a.zip', size: 10000},
            {name: 'b.zip', size: 1000},
        ],
        files: [],
    }
    const entry = (name, archive, offset, csize) => ({
        path: name,
        archive,
        offset,
        csize,
        size: csize,
        sha256: 'a'.repeat(64),
        method: 0
    })
    // a.zip：10..19 与 100..119 间距 81 > maxGap(50) → 两次；200..209 与 230..239 间距 21 → 合并
    const files = [
        entry('f1', 'a.zip', 10, 10),
        entry('f2', 'a.zip', 100, 20),
        entry('f3', 'a.zip', 200, 10),
        entry('f4', 'a.zip', 230, 10),
        entry('empty', 'a.zip', 500, 0),
        entry('b1', 'b.zip', 100, 50),
    ]
    const {ranges} = inc.planRangeDownloads({manifest, files, maxGap: 50, wholeArchiveRatio: 0.9})
    const aRanges = ranges.filter((r) => r.archive === 'a.zip')
    assert.deepEqual(aRanges.map((r) => [r.start, r.end]), [[10, 19], [100, 119], [200, 239]])
    assert.deepEqual(aRanges[2].entries.map((e) => e.path), ['f3', 'f4'])
    assert.equal(aRanges[0].length, 10)
    assert.deepEqual(ranges.filter((r) => r.archive === 'b.zip').map((r) => [r.start, r.end]), [[100, 149]])

    // 整包阈值：一个区间覆盖超过 90% 时扩成整个归档
    const nearlyWhole = inc.planRangeDownloads({
        manifest: {archives: [{name: 'c.zip', size: 1000}], files: []},
        files: [entry('g1', 'c.zip', 0, 950)],
        maxGap: 0,
        wholeArchiveRatio: 0.9,
    })
    assert.deepEqual(nearlyWhole.ranges.map((r) => [r.start, r.end, r.length]), [[0, 999, 1000]])

    // 越界 / 未知归档
    assert.throws(() => inc.planRangeDownloads({
        manifest,
        files: [entry('bad', 'a.zip', 9995, 10)]
    }), /range-out-of-bounds/)
    assert.throws(() => inc.planRangeDownloads({
        manifest,
        files: [entry('bad', 'missing.zip', 0, 1)]
    }), /unknown-archive/)
    const empty = inc.planRangeDownloads({manifest, files: []})
    assert.deepEqual(empty.ranges, [])
    assert.equal(empty.totalBytes, 0)
})

test('extractZipEntry：store/deflate/空文件可用，sha256 不符或越界时报错且不留临时文件', async () => {
    const tmp = makeTemp('chiron-inc-extract-')
    try {
        const payload = Buffer.from('extract me '.repeat(300))
        const deflated = require('node:zlib').deflateRawSync(payload)
        const source = path.join(tmp, 'range.bin')
        // 前 7 字节是前缀噪声，条目从 offset 7 开始；后面再拼一个 store 条目
        const stored = Buffer.from('stored-bytes')
        const archive = Buffer.concat([Buffer.alloc(7, 0xff), deflated, stored, Buffer.alloc(5, 0)])
        fs.writeFileSync(source, archive)
        const deflatedOffset = 7
        const storedOffset = deflatedOffset + deflated.length

        const staging = path.join(tmp, 'staging')
        const destDeflate = path.join(tmp, 'staging', 'dir', 'a.txt')
        const res = await inc.extractZipEntry({
            sourceFile: source,
            sourceOffset: deflatedOffset,
            csize: deflated.length,
            method: inc.ZIP_METHOD_DEFLATE,
            expectedSize: payload.length,
            expectedSha256: crypto.createHash('sha256').update(payload).digest('hex'),
            destPath: destDeflate,
        })
        assert.equal(res.bytes, payload.length)
        assert.deepEqual(fs.readFileSync(destDeflate), payload)

        const destStore = path.join(staging, 'b.bin')
        await inc.extractZipEntry({
            sourceFile: source,
            sourceOffset: storedOffset,
            csize: stored.length,
            method: inc.ZIP_METHOD_STORE,
            expectedSize: stored.length,
            expectedSha256: crypto.createHash('sha256').update(stored).digest('hex'),
            destPath: destStore,
        })
        assert.deepEqual(fs.readFileSync(destStore), stored)

        const destEmpty = path.join(staging, 'empty.txt')
        await inc.extractZipEntry({
            sourceFile: source,
            sourceOffset: 0,
            csize: 0,
            method: inc.ZIP_METHOD_STORE,
            expectedSize: 0,
            expectedSha256: crypto.createHash('sha256').update(Buffer.alloc(0)).digest('hex'),
            destPath: destEmpty,
        })
        assert.equal(fs.statSync(destEmpty).size, 0)

        const badDest = path.join(staging, 'bad.txt')
        await assert.rejects(
            inc.extractZipEntry({
                sourceFile: source,
                sourceOffset: storedOffset,
                csize: stored.length,
                method: inc.ZIP_METHOD_STORE,
                expectedSize: stored.length,
                expectedSha256: '0'.repeat(64),
                destPath: badDest,
            }),
            /sha256-mismatch/,
        )
        assert.equal(fs.existsSync(badDest), false)
        assert.equal(fs.existsSync(`${badDest}.part`), false)

        await assert.rejects(
            inc.extractZipEntry({
                sourceFile: source,
                sourceOffset: storedOffset,
                csize: stored.length,
                method: inc.ZIP_METHOD_STORE,
                expectedSize: stored.length - 1,
                expectedSha256: crypto.createHash('sha256').update(stored).digest('hex'),
                destPath: badDest,
            }),
            /size-mismatch/,
        )

        await assert.rejects(
            inc.extractZipEntry({
                sourceFile: source,
                sourceOffset: archive.length - 2,
                csize: 10,
                method: inc.ZIP_METHOD_STORE,
                expectedSize: 10,
                expectedSha256: '0'.repeat(64),
                destPath: badDest,
            }),
            /range-out-of-bounds/,
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('staging 过滤/校验：已完成的文件跳过重复下载，损坏或缺文件后拒绝应用', async () => {
    const tmp = makeTemp('chiron-inc-staging-')
    try {
        const staging = path.join(tmp, 'staging')
        const good = Buffer.from('good file')
        writeTree(staging, {'a/good.txt': good})
        const files = [
            {path: 'a/good.txt', size: good.length, sha256: crypto.createHash('sha256').update(good).digest('hex')},
            {path: 'b/missing.txt', size: 4, sha256: 'b'.repeat(64)},
        ]
        const {remaining, staged} = await inc.filterStagedFiles({stagingDir: staging, files})
        assert.deepEqual(staged.map((f) => f.path), ['a/good.txt'])
        assert.deepEqual(remaining.map((f) => f.path), ['b/missing.txt'])

        await assert.rejects(inc.verifyStagedFiles({stagingDir: staging, files}), /staged-missing:b\/missing.txt/)
        fs.mkdirSync(path.join(staging, 'b'), {recursive: true})
        fs.writeFileSync(path.join(staging, 'b', 'missing.txt'), Buffer.from('corrupt'))
        await assert.rejects(inc.verifyStagedFiles({stagingDir: staging, files}), /staged-size:b\/missing.txt/)
        await assert.rejects(
            inc.verifyStagedFiles({
                stagingDir: staging,
                files: [{path: '../outside.txt', size: 0, sha256: '0'.repeat(64)}]
            }),
            /unsafe-path/,
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('安装基线：首次扫描排除卸载器/更新配置、版本相同复用、版本变化重建', async () => {
    const tmp = makeTemp('chiron-inc-baseline-')
    try {
        const installRoot = path.join(tmp, 'install')
        writeTree(installRoot, {
            'Chiron.exe': 'exe',
            'Uninstall Chiron.exe': 'uninstaller',
            'resources/app-update.yml': 'provider: github',
            'resources/app.asar': 'asar',
            'resources/Thumbs.db': 'thumb',
            'resources/sub/image.png': 'png',
        })
        const baselinePath = inc.installedFilesPath(path.join(tmp, 'updates'))
        const first = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.0.0'})
        assert.equal(first.written, true)
        assert.deepEqual(first.files, ['Chiron.exe', 'resources/app.asar', 'resources/sub/image.png'])
        assert.equal(inc.installedFilesPath(path.join(tmp, 'updates')).endsWith('installed-files.json'), true)

        const second = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.0.0'})
        assert.equal(second.written, false)
        const loaded = await inc.readInstalledBaseline(baselinePath)
        assert.equal(loaded.version, '1.0.0')
        assert.deepEqual(loaded.files, first.files)

        // 完整安装包升级后：版本变了 → 重新扫描（新加的文件也进入基线）
        fs.writeFileSync(path.join(installRoot, 'resources', 'new.txt'), 'new')
        const third = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.1.0'})
        assert.equal(third.written, true)
        assert.ok(third.files.includes('resources/new.txt'))
        assert.equal((await inc.readInstalledBaseline(baselinePath)).version, '1.1.0')

        // 损坏的基线文件 → null，并触发重建
        fs.writeFileSync(baselinePath, '{"version":"1.0.0","files":["../evil"]}')
        assert.equal(await inc.readInstalledBaseline(baselinePath), null)
        const rebuilt = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.1.0'})
        assert.equal(rebuilt.written, true)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('buildApplyPlan：归一化字段、过滤重复/非法路径、原子写出 apply.json', async () => {
    const tmp = makeTemp('chiron-inc-apply-')
    try {
        const installRoot = path.join(tmp, 'install')
        const updateRoot = path.join(tmp, 'updates')
        const sha = 'a'.repeat(64)
        const plan = inc.buildApplyPlan({
            version: '1.2.3',
            pid: 4242,
            installRoot,
            updateRootDir: updateRoot,
            launchExe: path.join(installRoot, 'Chiron.exe'),
            files: [{path: 'resources/a.txt', size: 3, sha256: sha.toUpperCase()}],
            deleteList: ['resources/old.txt', 'resources/old.txt', 'resources/a.txt'],
            allFiles: ['resources/a.txt', 'resources/fixed.txt', 'resources/a.txt'],
        })
        assert.equal(plan.files[0].sha256, sha)
        assert.deepEqual(plan.delete, ['resources/old.txt'])
        assert.ok(plan.stagingDir.endsWith(path.join('1.2.3', 'staging')))
        assert.ok(plan.backupDir.endsWith(path.join('1.2.3', 'backup')))
        assert.ok(plan.resultPath.endsWith(path.join('1.2.3', 'result.json')))
        assert.equal(plan.baselinePath, path.join(updateRoot, 'installed-files.json'))
        assert.equal(plan.applyPath, path.join(updateRoot, '1.2.3', 'apply.json'))

        assert.throws(() => inc.buildApplyPlan({
            version: '../1',
            installRoot,
            updateRootDir: updateRoot,
            files: [],
            deleteList: [],
            allFiles: []
        }), /version-invalid/)
        assert.throws(() => inc.buildApplyPlan({
            version: '1.2.3',
            installRoot,
            updateRootDir: updateRoot,
            files: [{path: '../x', size: 1, sha256: sha}],
            deleteList: [],
            allFiles: []
        }), /unsafe-file-path/)
        assert.throws(() => inc.buildApplyPlan({
            version: '1.2.3',
            installRoot,
            updateRootDir: updateRoot,
            files: [],
            deleteList: ['../x'],
            allFiles: []
        }), /unsafe-delete-path/)
        assert.throws(() => inc.buildApplyPlan({
            version: '1.2.3',
            installRoot,
            updateRootDir: updateRoot,
            files: [],
            deleteList: [],
            allFiles: ['C:/x']
        }), /unsafe-all-files-path/)
        assert.throws(() => inc.buildApplyPlan({
            version: '1.2.3',
            installRoot,
            updateRootDir: updateRoot,
            files: [{path: 'a', size: 1, sha256: sha}, {path: 'a', size: 2, sha256: sha}],
            deleteList: [],
            allFiles: []
        }), /duplicate-file-path/)

        const written = await inc.writeApplyPlan(plan)
        const parsed = JSON.parse(fs.readFileSync(written, 'utf8'))
        assert.equal(parsed.version, '1.2.3')
        assert.equal(parsed.files[0].path, 'resources/a.txt')
        assert.equal(parsed.pid, 4242)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('端到端小往返：旧安装目录 → 扫描 → 计划 → 按 Range 读 zip → 校验 staging → apply 计划', async () => {
    const tmp = makeTemp('chiron-inc-e2e-')
    try {
        const oldRoot = path.join(tmp, 'old')
        const newRoot = path.join(tmp, 'new')
        const releaseDir = path.join(tmp, 'release')
        const updateRoot = path.join(tmp, 'updates')
        const stable = crypto.randomBytes(40 * 1024)
        writeTree(oldRoot, {
            'Chiron.exe': 'older exe',
            'resources/stable.bin': stable,
            'resources/changed.txt': 'old text',
            'resources/removed.txt': 'to be removed',
            'Uninstall Chiron.exe': 'uninstaller',
        })
        const changedNew = Buffer.from('new text content '.repeat(100))
        writeTree(newRoot, {
            'Chiron.exe': 'old exe',
            'resources/stable.bin': stable,
            'resources/changed.txt': changedNew,
            'resources/added/a.txt': Buffer.from('added file'),
            'resources/pic.png': Buffer.from([9, 9, 9, 9, 9, 9]),
        })
        const {manifest} = await buildManifestFromTree(releaseDir, newRoot, '1.2.3')
        const validated = inc.validateFilesManifest(manifest, {version: '1.2.3'})
        assert.equal(validated.ok, true, JSON.stringify(validated.errors))
        const newManifest = validated.manifest

        const baseline = await inc.ensureInstalledFilesBaseline({
            installRoot: oldRoot,
            baselinePath: inc.installedFilesPath(updateRoot),
            version: '1.2.2',
        })
        assert.ok(!baseline.files.includes('Uninstall Chiron.exe'))

        const scan = await inc.scanInstallFiles({installRoot: oldRoot, manifest: newManifest})
        assert.equal(scan.status.get('resources/stable.bin').same, true)
        const plan = inc.computeIncrementalPlan({
            manifest: newManifest,
            status: scan.status,
            baselinePaths: baseline.files,
            maxRatio: 0.7,
        })
        assert.equal(plan.mode, 'incremental')
        assert.deepEqual(plan.deleteList, ['resources/removed.txt'])
        assert.deepEqual(plan.download.map((f) => f.path).sort(), ['Chiron.exe', 'resources/added/a.txt', 'resources/changed.txt', 'resources/pic.png'])
        assert.ok(plan.downloadBytes < plan.totalBytes, '只下载变化文件，而不是整套文件')

        const stagingDir = path.join(updateRoot, '1.2.3', 'staging')
        const downloaded = []
        for (const archive of newManifest.archives) {
            const archiveBytes = fs.readFileSync(path.join(releaseDir, archive.name))
            const ranges = inc.planRangeDownloads({
                manifest: newManifest,
                files: plan.download,
                maxGap: 64,
                wholeArchiveRatio: 0.9
            })
            for (const range of ranges.ranges) {
                if (range.archive !== archive.name) continue
                const rangeFile = path.join(tmp, `range-${downloaded.length}.bin`)
                fs.writeFileSync(rangeFile, archiveBytes.subarray(range.start, range.end + 1))
                downloaded.push(range.length)
                try {
                    for (const entry of range.entries) {
                        const dest = path.join(stagingDir, ...entry.path.split('/'))
                        await inc.extractZipEntry({
                            sourceFile: rangeFile,
                            sourceOffset: entry.offset - range.start,
                            csize: entry.csize,
                            method: entry.method,
                            expectedSize: entry.size,
                            expectedSha256: entry.sha256,
                            destPath: dest,
                        })
                    }
                } finally {
                    fs.rmSync(rangeFile, {force: true})
                }
            }
        }
        assert.ok(downloaded.reduce((a, b) => a + b, 0) >= plan.downloadCompressed)
        await inc.verifyStagedFiles({stagingDir, files: plan.download})
        for (const entry of plan.download) {
            const staged = fs.readFileSync(path.join(stagingDir, ...entry.path.split('/')))
            const expected = fs.readFileSync(path.join(newRoot, ...entry.path.split('/')))
            assert.deepEqual(staged, expected, `${entry.path} staging 内容`)
        }

        const applyPlan = inc.buildApplyPlan({
            version: '1.2.3',
            pid: 1234,
            installRoot: oldRoot,
            updateRootDir: updateRoot,
            launchExe: path.join(oldRoot, 'Chiron.exe'),
            files: plan.download,
            deleteList: plan.deleteList,
            allFiles: newManifest.files.map((f) => f.path),
        })
        assert.equal(applyPlan.files.length, plan.download.length)
        assert.deepEqual(applyPlan.delete, ['resources/removed.txt'])
        await inc.writeApplyPlan(applyPlan)
        assert.equal(fs.existsSync(applyPlan.applyPath), true)
        // staging 目录里不应残留 .part 文件
        const stageFiles = iterFiles(path.join(updateRoot, '1.2.3'))
        assert.ok(stageFiles.every((f) => !f.endsWith('.part')), 'staging 不应残留 .part')
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})
