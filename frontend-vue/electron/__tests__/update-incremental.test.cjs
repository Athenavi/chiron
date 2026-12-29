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
        assert.deepEqual(noBaseline.deleteList, [], '没有可信基线时不得产生任何删除项')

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

test('renameWithRetry：占用类错误（EPERM/EBUSY/EACCES）退避重试，其他错误立即抛出', async () => {
    const tmp = makeTemp('chiron-inc-rename-')
    const origRename = fsp.rename
    try {
        const from = path.join(tmp, 'a.part')
        const to = path.join(tmp, 'a.bin')
        let calls = 0
        fs.writeFileSync(from, 'x')
        fsp.rename = async (src, dst) => {
            calls += 1
            if (calls <= 2) throw Object.assign(new Error('operation not permitted'), {code: 'EPERM'})
            return origRename(src, dst)
        }
        await inc.renameWithRetry(from, to, {retryDelaysMs: [0, 0, 0]})
        assert.equal(calls, 3)
        assert.equal(fs.existsSync(from), false)
        assert.equal(fs.readFileSync(to, 'utf8'), 'x')

        // 非占用类错误不重试
        fs.writeFileSync(from, 'y')
        calls = 0
        fsp.rename = async () => {
            calls += 1
            throw Object.assign(new Error('no such file'), {code: 'ENOENT'})
        }
        await assert.rejects(inc.renameWithRetry(from, to, {retryDelaysMs: [0, 0]}), /no such file/)
        assert.equal(calls, 1)

        // 重试次数耗尽后把最后一次错误抛给调用方
        calls = 0
        fsp.rename = async () => {
            calls += 1
            throw Object.assign(new Error('resource busy'), {code: 'EBUSY'})
        }
        await assert.rejects(inc.renameWithRetry(from, to, {retryDelaysMs: [0, 0]}), /resource busy/)
        assert.equal(calls, 3)
    } finally {
        fsp.rename = origRename
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('Range 缓存内容指纹：无指纹的旧缓存/被改写/被截断都判无效，写指纹后可复用', async () => {
    const tmp = makeTemp('chiron-inc-range-meta-')
    try {
        const rangePath = path.join(tmp, 'ranges', 'Chiron.zip.0-9.bin')
        fs.mkdirSync(path.dirname(rangePath), {recursive: true})
        fs.writeFileSync(rangePath, Buffer.from('0123456789'))

        // 旧缓存只有大小、没有指纹 → 不可信
        assert.equal(await inc.isRangeCacheValid(rangePath, 10), false)

        const meta = await inc.writeRangeCacheMeta(rangePath, 10)
        assert.deepEqual(Object.keys(meta).sort(), ['length', 'schema', 'sha256'])
        assert.equal(meta.schema, 1)
        assert.equal(meta.length, 10)
        assert.match(meta.sha256, /^[0-9a-f]{64}$/)
        assert.equal(inc.rangeCacheMetaPath(rangePath), `${rangePath}.meta.json`)
        assert.equal(await inc.isRangeCacheValid(rangePath, 10), true)

        // 同长度但字节被改写 → 指纹不符
        fs.writeFileSync(rangePath, Buffer.from('012345678X'))
        assert.equal(await inc.isRangeCacheValid(rangePath, 10), false)

        // 长度不符 → 无效
        fs.writeFileSync(rangePath, Buffer.from('0123456789X'))
        assert.equal(await inc.isRangeCacheValid(rangePath, 10), false)

        // 指纹文件损坏 → 无效
        fs.writeFileSync(rangePath, Buffer.from('0123456789'))
        fs.writeFileSync(inc.rangeCacheMetaPath(rangePath), '{broken')
        assert.equal(await inc.isRangeCacheValid(rangePath, 10), false)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('extractZipEntry：zlib 解压失败归类为 decompress-failed 且不留临时文件', async () => {
    const tmp = makeTemp('chiron-inc-extract-zlib-')
    try {
        const payload = Buffer.from('this payload will be truncated '.repeat(50))
        const deflated = require('node:zlib').deflateRawSync(payload)
        const truncated = deflated.subarray(0, Math.max(4, Math.floor(deflated.length / 3)))
        const source = path.join(tmp, 'range.bin')
        fs.writeFileSync(source, truncated)
        const dest = path.join(tmp, 'staging', 'resources', 'broken.txt')
        await assert.rejects(
            inc.extractZipEntry({
                sourceFile: source,
                sourceOffset: 0,
                csize: truncated.length,
                method: inc.ZIP_METHOD_DEFLATE,
                expectedSize: payload.length,
                expectedSha256: 'a'.repeat(64),
                destPath: dest,
            }),
            (err) => /decompress-failed/.test(String(err && err.message)),
        )
        assert.equal(fs.existsSync(`${dest}.part`), false)
        assert.equal(fs.existsSync(dest), false)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('extractZipEntry：rename 遇到一次 EPERM 时重试成功并覆盖已有目标', async () => {
    const tmp = makeTemp('chiron-inc-extract-busy-')
    const origRename = fsp.rename
    try {
        const payload = Buffer.from('overwrite me '.repeat(100))
        const deflated = require('node:zlib').deflateRawSync(payload)
        const source = path.join(tmp, 'range.bin')
        fs.writeFileSync(source, deflated)
        const dest = path.join(tmp, 'staging', 'resources', 'app.asar')
        fs.mkdirSync(path.dirname(dest), {recursive: true})
        fs.writeFileSync(dest, 'stale')

        let calls = 0
        fsp.rename = async (src, dst) => {
            calls += 1
            if (calls === 1) throw Object.assign(new Error('operation not permitted'), {code: 'EPERM'})
            return origRename(src, dst)
        }
        const res = await inc.extractZipEntry({
            sourceFile: source,
            sourceOffset: 0,
            csize: deflated.length,
            method: inc.ZIP_METHOD_DEFLATE,
            expectedSize: payload.length,
            expectedSha256: crypto.createHash('sha256').update(payload).digest('hex'),
            destPath: dest,
            retryDelaysMs: [0],
        })
        assert.equal(calls, 2)
        assert.equal(res.bytes, payload.length)
        assert.deepEqual(fs.readFileSync(dest), payload)
        assert.equal(fs.existsSync(`${dest}.part`), false)
    } finally {
        fsp.rename = origRename
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('extractZipEntry：默认临时文件唯一，不触碰残留的固定 .part 且失败时不留新临时文件', async () => {
    const tmp = makeTemp('chiron-inc-extract-unique-')
    try {
        const payload = Buffer.from('unique temp '.repeat(120))
        const deflated = require('node:zlib').deflateRawSync(payload)
        const source = path.join(tmp, 'range.bin')
        fs.writeFileSync(source, deflated)
        const dest = path.join(tmp, 'staging', 'resources', 'app.asar')
        fs.mkdirSync(path.dirname(dest), {recursive: true})
        // 模拟旧版本或上次崩溃留下的固定 .part 残留（可能正被其他进程/杀软占用）。
        const legacyPart = `${dest}.part`
        fs.writeFileSync(legacyPart, 'stale legacy part')

        const res = await inc.extractZipEntry({
            sourceFile: source,
            sourceOffset: 0,
            csize: deflated.length,
            method: inc.ZIP_METHOD_DEFLATE,
            expectedSize: payload.length,
            expectedSha256: crypto.createHash('sha256').update(payload).digest('hex'),
            destPath: dest,
        })
        assert.equal(res.bytes, payload.length)
        assert.deepEqual(fs.readFileSync(dest), payload)
        // 没使用共享的 `${dest}.part`：旧残留原样保留，且不留下唯一临时文件。
        assert.equal(fs.readFileSync(legacyPart, 'utf8'), 'stale legacy part')
        assert.deepEqual(fs.readdirSync(path.dirname(dest)).sort(), ['app.asar', 'app.asar.part'])

        // 失败路径也不能清理/覆盖旧的共享 .part，且不残留新的唯一临时文件。
        await assert.rejects(
            inc.extractZipEntry({
                sourceFile: source,
                sourceOffset: 0,
                csize: deflated.length,
                method: inc.ZIP_METHOD_DEFLATE,
                expectedSize: payload.length,
                expectedSha256: 'f'.repeat(64),
                destPath: dest,
            }),
            /sha256-mismatch/,
        )
        assert.equal(fs.readFileSync(legacyPart, 'utf8'), 'stale legacy part')
        assert.deepEqual(fs.readdirSync(path.dirname(dest)).sort(), ['app.asar', 'app.asar.part'])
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

test('安装基线：首次扫描排除卸载器/更新配置、版本相同且安装目录一致才复用、变化则重建', async () => {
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
        assert.equal(first.owned, false, '目录扫描产物必须标记 owned=false，不能作为删除依据')
        assert.deepEqual(first.files, ['Chiron.exe', 'resources/app.asar', 'resources/sub/image.png'])
        assert.equal(inc.installedFilesPath(path.join(tmp, 'updates')).endsWith('installed-files.json'), true)

        const second = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.0.0'})
        assert.equal(second.written, false)
        assert.equal(second.owned, false)
        const loaded = await inc.readInstalledBaseline(baselinePath)
        assert.equal(loaded.version, '1.0.0')
        assert.equal(loaded.installRoot, path.resolve(installRoot))
        assert.equal(loaded.owned, false)
        assert.deepEqual(loaded.files, first.files)

        // 完整安装包升级后：版本变了 → 重新扫描（新加的文件也进入基线）
        fs.writeFileSync(path.join(installRoot, 'resources', 'new.txt'), 'new')
        const third = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.1.0'})
        assert.equal(third.written, true)
        assert.ok(third.files.includes('resources/new.txt'))
        assert.equal((await inc.readInstalledBaseline(baselinePath)).version, '1.1.0')

        // updater 按已验签清单写入的 owned 基线：版本、安装目录一致时复用并保留 owned=true
        const ownedDoc = {
            schema: 1,
            version: '1.1.0',
            installRoot: path.resolve(installRoot),
            owned: true,
            files: ['Chiron.exe', 'resources/app.asar', 'resources/sub/image.png'],
            updatedAt: new Date().toISOString(),
        }
        fs.writeFileSync(baselinePath, JSON.stringify(ownedDoc), 'utf8')
        const reusedOwned = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.1.0'})
        assert.equal(reusedOwned.written, false)
        assert.equal(reusedOwned.owned, true)
        assert.deepEqual(reusedOwned.files, ownedDoc.files)

        // 同一份 userData 被另一处安装目录使用：根目录不匹配 → 重建为当前目录的扫描基线（owned=false）
        const otherRoot = path.join(tmp, 'other-install')
        writeTree(otherRoot, {'Chiron.exe': 'exe', 'resources/app.asar': 'asar'})
        const movedRoot = await inc.ensureInstalledFilesBaseline({
            installRoot: otherRoot,
            baselinePath,
            version: '1.1.0',
        })
        assert.equal(movedRoot.written, true)
        assert.equal(movedRoot.owned, false)
        const movedLoaded = await inc.readInstalledBaseline(baselinePath)
        assert.equal(movedLoaded.installRoot, path.resolve(otherRoot))
        assert.deepEqual(movedLoaded.files, ['Chiron.exe', 'resources/app.asar'])

        // 旧格式基线（缺 owned/installRoot）：视为不可信扫描结果，且因根目录未知而重建
        fs.writeFileSync(baselinePath, JSON.stringify({schema: 1, version: '1.1.0', files: ['Chiron.exe']}))
        const legacy = await inc.readInstalledBaseline(baselinePath)
        assert.equal(legacy.owned, false)
        assert.equal(legacy.installRoot, '')
        const upgraded = await inc.ensureInstalledFilesBaseline({
            installRoot: otherRoot,
            baselinePath,
            version: '1.1.0'
        })
        assert.equal(upgraded.written, true)
        assert.equal(upgraded.owned, false)

        // 损坏的基线文件 → null，并触发重建
        fs.writeFileSync(baselinePath, '{"version":"1.0.0","files":["../evil"]}')
        assert.equal(await inc.readInstalledBaseline(baselinePath), null)
        const rebuilt = await inc.ensureInstalledFilesBaseline({installRoot, baselinePath, version: '1.1.0'})
        assert.equal(rebuilt.written, true)
        assert.equal(rebuilt.owned, false)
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
            launchArgs: ['--dev', 7, '', '--mode=local', 'bad\u0000arg'],
            files: [{path: 'resources/a.txt', size: 3, sha256: sha.toUpperCase()}],
            deleteList: [
                'resources/old.txt',
                'resources/old.txt',
                'resources/a.txt',
                'resources/app-update.yml',
                'resources/install-files.json',
                'Uninstall Chiron.exe',
                'Thumbs.db',
            ],
            allFiles: ['resources/a.txt', 'resources/fixed.txt', 'resources/a.txt'],
        })
        assert.equal(plan.files[0].sha256, sha)
        assert.deepEqual(plan.delete, ['resources/old.txt'])
        assert.deepEqual(plan.launchArgs, ['--dev', '--mode=local'])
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
        assert.deepEqual(parsed.launchArgs, ['--dev', '--mode=local'])
        const defaults = inc.buildApplyPlan({
            version: '1.2.3',
            installRoot,
            updateRootDir: updateRoot,
            files: [],
            deleteList: [],
            allFiles: [],
        })
        assert.deepEqual(defaults.launchArgs, [])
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

        const scanBaseline = await inc.ensureInstalledFilesBaseline({
            installRoot: oldRoot,
            baselinePath: inc.installedFilesPath(updateRoot),
            version: '1.2.2',
        })
        assert.ok(!scanBaseline.files.includes('Uninstall Chiron.exe'))
        assert.equal(scanBaseline.owned, false, '目录扫描基线不得作为删除依据')

        // 上一版本已验签清单写下的 owned 基线（chiron-updater 成功应用后写入的就是这种）
        const ownedDoc = {
            schema: 1,
            version: '1.2.2',
            installRoot: path.resolve(oldRoot),
            owned: true,
            files: ['Chiron.exe', 'resources/stable.bin', 'resources/changed.txt', 'resources/removed.txt'],
            updatedAt: new Date().toISOString(),
        }
        fs.writeFileSync(inc.installedFilesPath(updateRoot), JSON.stringify(ownedDoc), 'utf8')
        const baseline = await inc.readInstalledBaseline(inc.installedFilesPath(updateRoot))
        assert.equal(baseline.owned, true)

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

test('readUpdaterOutcome：result.json 优先，缺失/损坏时用 updater.log 兜底，均无则返回 null', async () => {
    const tmp = makeTemp('chiron-updater-outcome-')
    try {
        assert.equal(await inc.readUpdaterOutcome(tmp), null)
        assert.equal(await inc.readUpdaterOutcome(''), null)

        // result.json 失败结果：字段完整映射，ok 必须是严格 true
        const dir = path.join(tmp, '1.261228.2')
        fs.mkdirSync(dir, {recursive: true})
        await fsp.writeFile(
            path.join(dir, 'result.json'),
            JSON.stringify({
                ok: false,
                version: '1.261228.2',
                error: 'replace app.exe: access denied',
                rolledBack: true,
                baselineError: 'disk full',
                relaunchError: '',
            }),
        )
        const failed = await inc.readUpdaterOutcome(dir)
        assert.equal(failed.source, 'result.json')
        assert.equal(failed.ok, false)
        assert.equal(failed.error, 'replace app.exe: access denied')
        assert.equal(failed.rolledBack, true)
        assert.equal(failed.baselineError, 'disk full')

        // 成功的 ok 只认布尔 true（字符串 "true" 不算成功）
        await fsp.writeFile(path.join(dir, 'result.json'), JSON.stringify({ok: 'true', version: '1.261228.2'}))
        const notOk = await inc.readUpdaterOutcome(dir)
        assert.equal(notOk.ok, false)

        // result.json 损坏时回退 updater.log 的 FAILED 行，并解析 rolledBack/error
        await fsp.writeFile(path.join(dir, 'result.json'), '{not json')
        await fsp.writeFile(
            path.join(dir, 'updater.log'),
            [
                '2026/12/28 10:00:00 start version=1.261228.2 pid=123',
                '2026/12/28 10:00:01 WARN baseline write failed: disk full',
                '2026/12/28 10:00:02 FAILED version=1.261228.2 error=delete resources/x.asar: sharing violation rolledBack=true',
            ].join('\n'),
        )
        const fromLog = await inc.readUpdaterOutcome(dir)
        assert.equal(fromLog.source, 'updater.log')
        assert.equal(fromLog.ok, false)
        assert.equal(fromLog.rolledBack, true)
        assert.match(fromLog.error, /sharing violation/)

        // updater.log 只有 OK 行（result.json 还没落盘）
        await fsp.rm(path.join(dir, 'result.json'))
        await fsp.writeFile(
            path.join(dir, 'updater.log'),
            '2026/12/28 10:00:00 start version=1.261228.2\n2026/12/28 10:00:05 OK version=1.261228.2 applied=12 deleted=3\n',
        )
        const okLog = await inc.readUpdaterOutcome(dir)
        assert.equal(okLog.source, 'updater.log')
        assert.equal(okLog.ok, true)
        assert.equal(okLog.version, '1.261228.2')

        // 日志里既无终态行（例如刚启动就崩）：返回 null，不猜测
        await fsp.writeFile(path.join(dir, 'updater.log'), '2026/12/28 10:00:00 start version=1.261228.2\n')
        assert.equal(await inc.readUpdaterOutcome(dir), null)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('writeFileAtomic：并发写同一目标不争抢临时文件且无残留临时文件', async () => {
    const tmp = makeTemp('chiron-atomic-')
    try {
        const target = path.join(tmp, 'state.json')
        await Promise.all(
            Array.from({length: 24}, (_, i) => inc.writeFileAtomic(target, JSON.stringify({i}))),
        )
        const parsed = JSON.parse(fs.readFileSync(target, 'utf8'))
        assert.ok(Number.isInteger(parsed.i))
        const leftovers = fs.readdirSync(tmp).filter((name) => name.includes('.tmp-'))
        assert.deepEqual(leftovers, [])
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('pruneStaleUpdateDirs：只清理旧版本目录，保留活动版本、非法目录名与顶层文件', async () => {
    const tmp = makeTemp('chiron-prune-')
    try {
        const updates = path.join(tmp, 'updates')
        for (const version of ['1.261228.2', '1.261227.1', '0.1.261001.01']) {
            fs.mkdirSync(path.join(updates, version, 'staging'), {recursive: true})
            fs.writeFileSync(path.join(updates, version, 'staging', 'x'), 'x')
        }
        fs.mkdirSync(path.join(updates, 'not-a-version'), {recursive: true})
        fs.writeFileSync(path.join(updates, 'state.json'), '{}')
        fs.writeFileSync(path.join(updates, 'installed-files.json'), '{}')

        const removed = await inc.pruneStaleUpdateDirs(updates, ['1.261228.2'])
        assert.deepEqual(removed.sort(), ['0.1.261001.01', '1.261227.1'])
        assert.equal(fs.existsSync(path.join(updates, '1.261228.2')), true)
        assert.equal(fs.existsSync(path.join(updates, '1.261227.1')), false)
        assert.equal(fs.existsSync(path.join(updates, 'not-a-version')), true)
        assert.equal(fs.existsSync(path.join(updates, 'state.json')), true)
        assert.equal(fs.existsSync(path.join(updates, 'installed-files.json')), true)
        assert.deepEqual(await inc.pruneStaleUpdateDirs(path.join(tmp, 'missing')), [])
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('pruneStaleUpdateDirs：minAgeMs 跳过近期目录，活跃 updater.lock 对应的版本目录始终保留', async () => {
    const tmp = makeTemp('chiron-prune-recent-')
    try {
        const updates = path.join(tmp, 'updates')
        const oldDir = path.join(updates, '1.261227.1')
        const recentDir = path.join(updates, '1.261228.1')
        const lockedDir = path.join(updates, '1.261228.2')
        for (const dir of [oldDir, recentDir, lockedDir]) {
            fs.mkdirSync(path.join(dir, 'ranges'), {recursive: true})
            fs.writeFileSync(path.join(dir, 'ranges', 'a.bin'), 'x')
        }
        const old = new Date(Date.now() - 60 * 60 * 1000)
        fs.utimesSync(path.join(oldDir, 'ranges', 'a.bin'), old, old)
        fs.utimesSync(path.join(oldDir, 'ranges'), old, old)
        fs.utimesSync(oldDir, old, old)
        fs.writeFileSync(
            path.join(updates, 'updater.lock'),
            JSON.stringify({pid: process.pid + 999999, version: '1.261228.1'}),
        )
        fs.utimesSync(lockedDir, old, old)

        // 死 pid 的 lock 不生效：近期目录因 minAgeMs 跳过，旧目录照常删除。
        const removed1 = await inc.pruneStaleUpdateDirs(updates, [], {minAgeMs: 10 * 60 * 1000})
        assert.deepEqual(removed1, ['1.261227.1'])
        assert.equal(fs.existsSync(recentDir), true)
        assert.equal(fs.existsSync(lockedDir), true)

        // 活跃 pid 的 lock：即使目录很旧也保留。
        fs.writeFileSync(
            path.join(updates, 'updater.lock'),
            JSON.stringify({pid: process.pid, version: '1.261228.2'}),
        )
        // process.pid 被跳过（=== 当前进程），改用当前进程的父进程 pid 模拟存活外部更新器。
        fs.writeFileSync(
            path.join(updates, 'updater.lock'),
            JSON.stringify({pid: process.ppid, version: '1.261228.2'}),
        )
        const recentOld = new Date(Date.now() - 60 * 60 * 1000)
        fs.utimesSync(recentDir, recentOld, recentOld)
        const removed2 = await inc.pruneStaleUpdateDirs(updates, [], {minAgeMs: 10 * 60 * 1000})
        assert.deepEqual(removed2, [])
        assert.equal(fs.existsSync(lockedDir), true)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('writeInstalledBaseline：原子写入 owned 基线并可被 readInstalledBaseline 读回', async () => {
    const tmp = makeTemp('chiron-baseline-write-')
    try {
        const baselinePath = path.join(tmp, 'updates', 'installed-files.json')
        const installRoot = path.join(tmp, 'install')
        const payload = await inc.writeInstalledBaseline({
            baselinePath,
            installRoot,
            version: '0.1.261229.01',
            owned: true,
            files: [
                'Chiron.exe',
                'resources/app.asar',
                'Chiron.exe',
                'resources/app-update.yml',
                'resources/install-files.json',
                'Uninstall Chiron.exe',
                'Thumbs.db',
            ],
        })
        assert.deepEqual(payload.files, ['Chiron.exe', 'resources/app.asar'])
        const read = await inc.readInstalledBaseline(baselinePath)
        assert.ok(read)
        assert.equal(read.owned, true)
        assert.equal(read.version, '0.1.261229.01')
        assert.deepEqual(read.files, ['Chiron.exe', 'resources/app.asar'])
        await assert.rejects(() =>
            inc.writeInstalledBaseline({baselinePath, installRoot, version: '../bad', owned: true, files: []}),
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('validateFilesManifest：releaseTag/baseVersion 可选绑定与不一致拒绝', async () => {
    const tmp = makeTemp('chiron-inc-tagbind-')
    try {
        const root = path.join(tmp, 'new')
        writeTree(root, {'Chiron.exe': Buffer.from('launcher')})
        const {manifest} = await buildManifestFromTree(tmp, root, '1.2.3')
        assert.equal(manifest.releaseTag, undefined)
        assert.equal(manifest.baseVersion, undefined)

        const tagged = {...manifest, releaseTag: 'V1.2.3', baseVersion: '1.2.2'}
        const ok = inc.validateFilesManifest(tagged, {version: '1.2.3', releaseTag: 'V1.2.3', baseVersion: '1.2.2'})
        assert.equal(ok.ok, true, JSON.stringify(ok.errors))
        assert.equal(ok.manifest.releaseTag, 'V1.2.3')
        assert.equal(ok.manifest.baseVersion, '1.2.2')

        const badTag = inc.validateFilesManifest(tagged, {version: '1.2.3', releaseTag: 'v1.2.3'})
        assert.equal(badTag.ok, false)
        assert.ok(badTag.errors.includes('release-tag-mismatch'))

        const badBase = inc.validateFilesManifest(tagged, {version: '1.2.3', baseVersion: '1.2.0'})
        assert.equal(badBase.ok, false)
        assert.ok(badBase.errors.includes('base-version-mismatch'))

        const invalid = inc.validateFilesManifest({...manifest, releaseTag: '../x'}, {version: '1.2.3'})
        assert.equal(invalid.ok, false)
        assert.ok(invalid.errors.includes('release-tag'))
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('重试退避序列：Go 更新器 fsRetryDelays 与 JS DEFAULT_RENAME_RETRY_DELAYS_MS 一致且窗口足够长', () => {
    const goSource = fs.readFileSync(path.resolve(__dirname, '../../../cmd/chiron-updater/retry.go'), 'utf8')
    const block = goSource.slice(goSource.indexOf('var fsRetryDelays'), goSource.indexOf('}', goSource.indexOf('var fsRetryDelays')))
    const goMs = []
    for (const line of block.split('\n')) {
        const m = line.match(/(?:(\d+)\s*\*\s*)?time\.(Millisecond|Second)/)
        if (!m) continue
        goMs.push(Number(m[1] || 1) * (m[2] === 'Second' ? 1000 : 1))
    }
    const jsMs = inc.DEFAULT_RENAME_RETRY_DELAYS_MS
    assert.deepEqual(jsMs, goMs)
    const totalMs = jsMs.reduce((a, b) => a + b, 0)
    assert.ok(totalMs >= 10000, `重试窗口应 ≥ 10 秒，实际 ${totalMs}ms`)
})

test('runWithConcurrency：有界并发、结果有序、首个错误传播并停止调度', async () => {
    let active = 0
    let peak = 0
    const result = await inc.runWithConcurrency([1, 2, 3, 4, 5], 2, async (item) => {
        active += 1
        peak = Math.max(peak, active)
        await new Promise((resolve) => setTimeout(resolve, 5))
        active -= 1
        return item * 10
    })
    assert.equal(peak, 2)
    assert.deepEqual(result, [10, 20, 30, 40, 50])

    const launched = []
    await assert.rejects(
        () =>
            inc.runWithConcurrency([1, 2, 3, 4, 5, 6], 2, async (item) => {
                launched.push(item)
                if (item === 2) throw new Error('boom')
                await new Promise((resolve) => setTimeout(resolve, 10))
                return item
            }),
        /boom/,
    )
    assert.ok(launched.length <= 4, `出错后不应继续调度所有任务，实际启动 ${launched.length}`)

    assert.deepEqual(await inc.runWithConcurrency([], 4, async () => 1), [])
    assert.deepEqual(await inc.runWithConcurrency([1, 2], 0, async (n) => n), [1, 2], '非法并发数按 1 处理')
})

test('writeRangeCacheMeta：复用写入时已算出的 sha256，非法值回退重算', async () => {
    const tmp = makeTemp('chiron-inc-range-meta-known-')
    try {
        const rangePath = path.join(tmp, 'ranges', 'Chiron.zip.0-4.bin')
        fs.mkdirSync(path.dirname(rangePath), {recursive: true})
        const payload = Buffer.from('hello')
        fs.writeFileSync(rangePath, payload)
        const sha = await inc.sha256File(rangePath)

        const reused = await inc.writeRangeCacheMeta(rangePath, payload.length, sha.toUpperCase())
        assert.equal(reused.sha256, sha.toLowerCase(), '已算出的摘要应大小写归一后直接复用')
        assert.equal(await inc.isRangeCacheValid(rangePath, payload.length), true)

        const fallback = await inc.writeRangeCacheMeta(rangePath, payload.length, 'not-a-digest')
        assert.equal(fallback.sha256, sha.toLowerCase(), '非法摘要回退为重新读文件计算')
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('scanInstallFiles：并发与串行输出一致（状态与 manifest 顺序）', async () => {
    const tmp = makeTemp('chiron-inc-scan-concurrency-')
    try {
        const root = path.join(tmp, 'new')
        const names = ['d.txt', 'b.txt', 'a.txt', 'c.txt', 'e.txt', 'f.txt']
        const files = {}
        for (const [i, name] of names.entries()) files[name] = Buffer.from(`content-${i}`.repeat(20))
        writeTree(root, files)
        const {manifest} = await buildManifestFromTree(tmp, root, '2.0.0')
        const installRoot = path.join(tmp, 'installed')
        writeTree(installRoot, {
            'a.txt': files['a.txt'],
            'b.txt': Buffer.from('different'),
            'd.txt': files['d.txt'],
        })

        const serial = await inc.scanInstallFiles({installRoot, manifest, concurrency: 1})
        const parallel = await inc.scanInstallFiles({installRoot, manifest})
        assert.deepEqual([...serial.status.entries()], [...parallel.status.entries()], '并发不改变状态结果与 manifest 顺序')
        assert.equal(parallel.status.get('a.txt').same, true)
        assert.equal(parallel.status.get('b.txt').same, false)
        assert.equal(parallel.status.get('c.txt').same, false, '本地缺失视为不同')
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('补丁清单：validateFilesManifest 校验 patches 元数据并拒绝非法字段', async () => {
    const tmp = makeTemp('chiron-inc-patch-manifest-')
    try {
        const baseRoot = path.join(tmp, 'base', 'win-unpacked')
        const newRoot = path.join(tmp, 'new', 'win-unpacked')
        const oldBig = crypto.randomBytes(80 * 1024)
        const newBig = Buffer.concat([oldBig.subarray(0, 40 * 1024), crypto.randomBytes(1024), oldBig.subarray(41 * 1024)])
        writeTree(baseRoot, {'Chiron.exe': oldBig})
        writeTree(newRoot, {'Chiron.exe': newBig})
        const mod = await import(pathToFileURL(path.resolve(__dirname, '../../../scripts/build-file-manifest.mjs')).href)
        const {manifest: raw} = await mod.buildFileManifest({
            releaseDir: tmp,
            rootDir: newRoot,
            version: '2.0.0',
            baseVersion: '1.0.0',
            baseRootDir: baseRoot,
        })
        assert.ok(raw.patches && raw.patches.entries.length === 1)
        const ok = inc.validateFilesManifest(raw, {version: '2.0.0'})
        assert.equal(ok.ok, true, JSON.stringify(ok.errors))
        assert.equal(ok.manifest.patches.baseVersion, '1.0.0')
        assert.equal(ok.manifest.patches.entries[0].path, 'Chiron.exe')
        assert.equal(
            ok.manifest.patches.entries[0].toSha256,
            raw.files.find((f) => f.path === 'Chiron.exe').sha256,
        )

        const reject = (mutator, code) => {
            const copy = JSON.parse(JSON.stringify(raw))
            mutator(copy)
            const res = inc.validateFilesManifest(copy, {version: '2.0.0'})
            assert.equal(res.ok, false, `应拒绝：${code}`)
            assert.ok(
                res.errors.some((e) => e.includes(code)),
                `缺少错误码 ${code}：${res.errors.join(',')}`,
            )
        }
        reject((m) => {
            m.patches.baseVersion = '9.9.9'
        }, 'patches:base-version-mismatch')
        reject((m) => {
            m.patches.entries[0].toSha256 = '0'.repeat(64)
        }, 'patches:entry-mismatch')
        reject((m) => {
            m.patches.entries[0].offset = m.patches.archive.size
        }, 'patches:entry-range')
        reject((m) => {
            m.patches.entries[0].method = 5
        }, 'patches:entry-method')
        reject((m) => {
            m.patches.entries[0].path = 'missing.bin'
        }, 'patches:entry-unknown')
        reject((m) => {
            m.patches.entries.push({...m.patches.entries[0]})
        }, 'patches:entry-duplicate')
        reject((m) => {
            m.patches.archive.name = m.archives[0].name
        }, 'patches:archive-name')
        reject((m) => {
            m.patches.baseVersion = '../x'
        }, 'patches:base-version')
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('补丁选择：本地旧文件哈希匹配 fromSha256 时才挂 patch 并计入补丁下载量', async () => {
    const tmp = makeTemp('chiron-inc-patch-plan-')
    try {
        const baseRoot = path.join(tmp, 'base', 'win-unpacked')
        const newRoot = path.join(tmp, 'new', 'win-unpacked')
        const oldBig = crypto.randomBytes(80 * 1024)
        const newBig = Buffer.concat([oldBig.subarray(0, 40 * 1024), crypto.randomBytes(1024), oldBig.subarray(41 * 1024)])
        writeTree(baseRoot, {'Chiron.exe': oldBig, 'resources/app.js': Buffer.from('old-small-content')})
        writeTree(newRoot, {'Chiron.exe': newBig, 'resources/app.js': Buffer.from('new-small-content')})
        const mod = await import(pathToFileURL(path.resolve(__dirname, '../../../scripts/build-file-manifest.mjs')).href)
        const {manifest: raw} = await mod.buildFileManifest({
            releaseDir: tmp,
            rootDir: newRoot,
            version: '2.0.0',
            baseVersion: '1.0.0',
            baseRootDir: baseRoot,
        })
        const validated = inc.validateFilesManifest(raw, {version: '2.0.0'})
        assert.equal(validated.ok, true, JSON.stringify(validated.errors))
        const manifest = validated.manifest
        const patchEntry = manifest.patches.entries.find((p) => p.path === 'Chiron.exe')
        assert.ok(patchEntry)

        // 本机有旧版 Chiron.exe（大小与新版本不同）+ 已是新版的 app.js
        const installRoot = path.join(tmp, 'installed')
        writeTree(installRoot, {'Chiron.exe': oldBig, 'resources/app.js': Buffer.from('new-small-content')})
        const scan = await inc.scanInstallFiles({installRoot, manifest})
        assert.equal(scan.status.get('Chiron.exe').exists, true)
        assert.equal(scan.status.get('Chiron.exe').sha256, patchEntry.fromSha256, '有补丁候选时大小不同也要算出本地 sha256')

        const plan = inc.computeIncrementalPlan({manifest, status: scan.status, baselinePaths: []})
        assert.equal(plan.mode, 'incremental')
        assert.equal(plan.download.length, 1)
        assert.equal(plan.download[0].path, 'Chiron.exe')
        assert.ok(plan.download[0].patch, '旧文件哈希匹配时应选补丁')
        assert.equal(plan.patchCount, 1)
        assert.equal(plan.downloadBytes, patchEntry.patchSize)
        assert.equal(plan.downloadCompressed, patchEntry.csize)

        // 本地旧文件被替换成别的字节：哈希不匹配 → 不选补丁，按完整条目计下载量
        const otherRoot = path.join(tmp, 'other')
        writeTree(otherRoot, {
            'Chiron.exe': crypto.randomBytes(80 * 1024),
            'resources/app.js': Buffer.from('new-small-content')
        })
        const otherScan = await inc.scanInstallFiles({installRoot: otherRoot, manifest})
        const otherPlan = inc.computeIncrementalPlan({manifest, status: otherScan.status, baselinePaths: []})
        assert.equal(otherPlan.download[0].patch, undefined)
        assert.equal(otherPlan.patchCount, 0)
        assert.equal(otherPlan.downloadBytes, manifest.files.find((f) => f.path === 'Chiron.exe').size)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('planPatchDownloads：补丁条目映射到补丁归档并合并 Range；缺 patches 元数据拒绝', () => {
    const manifest = {
        archives: [{name: 'Chiron-2.0.0-win-x64.files.zip', size: 1000}],
        files: [{
            path: 'a.bin',
            size: 100,
            sha256: 'a'.repeat(64),
            archive: 'Chiron-2.0.0-win-x64.files.zip',
            offset: 0,
            csize: 100,
            method: 0
        }],
        patches: {
            baseVersion: '1.0.0',
            archive: {name: 'Chiron-2.0.0-win-x64.files-patches.zip', size: 4096, sha256: 'b'.repeat(64)},
            entries: [{
                path: 'a.bin',
                fromSha256: 'c'.repeat(64),
                toSha256: 'a'.repeat(64),
                size: 100,
                patchSize: 40,
                offset: 100,
                csize: 40,
                method: 0,
            }],
        },
    }
    const target = {
        path: 'a.bin',
        size: 100,
        sha256: 'a'.repeat(64),
        archive: manifest.archives[0].name,
        offset: 0,
        csize: 100,
        method: 0,
        patch: {
            archive: manifest.patches.archive.name,
            archiveSize: 4096,
            archiveSha256: 'b'.repeat(64),
            offset: 100,
            csize: 40,
            method: 0,
            patchSize: 40,
            fromSha256: 'c'.repeat(64),
            toSha256: 'a'.repeat(64),
        },
    }
    const plan = inc.planPatchDownloads({manifest, files: [target]})
    assert.equal(plan.ranges.length, 1)
    const range = plan.ranges[0]
    assert.equal(range.archive, manifest.patches.archive.name)
    assert.equal(range.start, 100)
    assert.equal(range.end, 139)
    assert.equal(range.length, 40)
    assert.equal(range.entries[0].target, target)
    assert.equal(plan.totalBytes, 40)
    assert.deepEqual(inc.planPatchDownloads({manifest, files: [{path: 'a.bin'}]}).ranges, [])
    assert.throws(() => inc.planPatchDownloads({manifest: {archives: [], files: []}, files: []}), /patches-missing/)
})

test('applyPatchEntry：流式应用 CHRPAT01 补丁重建新文件，旧文件变化或补丁头部损坏即拒绝', async () => {
    const zlib = require('node:zlib')
    const patchMod = require('../update-patch.cjs')
    const tmp = makeTemp('chiron-inc-patch-apply-')
    try {
        const oldBuf = crypto.randomBytes(300 * 1024)
        const newBuf = Buffer.concat([oldBuf.subarray(0, 120 * 1024), crypto.randomBytes(3000), oldBuf.subarray(130 * 1024)])
        const patchBuf = patchMod.createPatch(oldBuf, newBuf)
        const deflated = zlib.deflateRawSync(patchBuf)
        const archivePath = path.join(tmp, 'patches.bin')
        // 前置 64 字节垃圾偏移验证 sourceOffset 生效；STORE 与 DEFLATE 两条补丁分别验证。
        fs.writeFileSync(archivePath, Buffer.concat([crypto.randomBytes(64), patchBuf, deflated]))
        writeTree(path.join(tmp, 'old'), {'Chiron.exe': oldBuf})
        const oldPath = path.join(tmp, 'old', 'Chiron.exe')
        const staging = path.join(tmp, 'staging')
        const fromSha = crypto.createHash('sha256').update(oldBuf).digest('hex')
        const toSha = crypto.createHash('sha256').update(newBuf).digest('hex')

        for (const [method, offset, csize] of [[0, 64, patchBuf.length], [8, 64 + patchBuf.length, deflated.length]]) {
            const dest = path.join(staging, `out-${method}.bin`)
            const result = await inc.applyPatchEntry({
                sourceFile: archivePath,
                sourceOffset: offset,
                csize,
                method,
                patchSize: patchBuf.length,
                fromSha256: fromSha,
                expectedSize: newBuf.length,
                expectedSha256: toSha,
                oldPath,
                destPath: dest,
            })
            assert.equal(result.bytes, newBuf.length)
            assert.equal(result.sha256, toSha)
            assert.deepEqual(fs.readFileSync(dest), newBuf)
        }

        // 旧文件内容变化：抛 code=patch-old-mismatch，不留目标/临时文件
        const changedOld = path.join(tmp, 'changed', 'Chiron.exe')
        writeTree(path.join(tmp, 'changed'), {'Chiron.exe': crypto.randomBytes(300 * 1024)})
        const badDest = path.join(staging, 'bad-old.bin')
        await assert.rejects(
            inc.applyPatchEntry({
                sourceFile: archivePath,
                sourceOffset: 64,
                csize: patchBuf.length,
                method: 0,
                patchSize: patchBuf.length,
                fromSha256: fromSha,
                expectedSize: newBuf.length,
                expectedSha256: toSha,
                oldPath: changedOld,
                destPath: badDest,
            }),
            (err) => err.code === 'patch-old-mismatch',
        )
        assert.equal(fs.existsSync(badDest), false)

        // 补丁字节被篡改（头部旧哈希不符）：拒绝且不留目标/临时文件
        const tampered = Buffer.from(patchBuf)
        tampered[10] = tampered[10] === 0x30 ? 0x31 : 0x30
        const badArchive = path.join(tmp, 'tampered.bin')
        fs.writeFileSync(badArchive, tampered)
        const badDest2 = path.join(staging, 'bad-patch.bin')
        await assert.rejects(
            inc.applyPatchEntry({
                sourceFile: badArchive,
                sourceOffset: 0,
                csize: tampered.length,
                method: 0,
                patchSize: tampered.length,
                fromSha256: fromSha,
                expectedSize: newBuf.length,
                expectedSha256: toSha,
                oldPath,
                destPath: badDest2,
            }),
            /patch-header-mismatch/,
        )
        assert.equal(fs.existsSync(badDest2), false)
        assert.equal(
            fs.readdirSync(staging).filter((n) => n.includes('.part-')).length,
            0,
            '失败后不留临时文件',
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})
