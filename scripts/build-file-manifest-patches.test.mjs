import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import crypto from 'node:crypto'
import updatePatch from '../frontend-vue/electron/update-patch.cjs'
import {
    buildFileManifest,
    FILES_MANIFEST_NAME,
    parseArgs,
    PATCH_MIN_FILE_BYTES,
    ZIP_METHOD_DEFLATE,
} from './build-file-manifest.mjs'

function sha256(buf) {
    return crypto.createHash('sha256').update(buf).digest('hex')
}

function writeTree(root, files) {
    for (const [rel, content] of Object.entries(files)) {
        const abs = path.join(root, ...rel.split('/'))
        fs.mkdirSync(path.dirname(abs), {recursive: true})
        fs.writeFileSync(abs, content)
    }
}

function readPatchEntry(archivePath, entry) {
    const fd = fs.openSync(archivePath, 'r')
    try {
        const compressed = Buffer.alloc(entry.csize)
        fs.readSync(fd, compressed, 0, entry.csize, entry.offset)
        return entry.method === ZIP_METHOD_DEFLATE ? zlib.inflateRawSync(compressed) : compressed
    } finally {
        fs.closeSync(fd)
    }
}

test('buildFileManifest：--base-root 生成大文件补丁归档与 manifest.patches 元数据', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-files-patches-'))
    try {
        const baseRoot = path.join(tmp, 'base', 'win-unpacked')
        const newRoot = path.join(tmp, 'new', 'win-unpacked')
        // 200KB 随机数据：deflate 压不动，补丁（几十字节 COPY/INSERT）明显小于直接下载；
        // 只改中间 2KB，createPatch 应产出极小的增量补丁。
        const oldBig = crypto.randomBytes(200 * 1024)
        const newBig = Buffer.concat([oldBig.subarray(0, 100 * 1024), crypto.randomBytes(2 * 1024), oldBig.subarray(102 * 1024)])
        const keep = crypto.randomBytes(200 * 1024)
        const newOnly = crypto.randomBytes(200 * 1024)
        // 完全不相关的 100KB 文件：补丁 ≈ 新文件大小，不划算，不应出现在 patches 里。
        const unrelatedOld = crypto.randomBytes(100 * 1024)
        const unrelatedNew = crypto.randomBytes(100 * 1024)
        assert.ok(PATCH_MIN_FILE_BYTES <= 64 * 1024)
        writeTree(baseRoot, {
            'Chiron.exe': oldBig,
            'resources/keep.bin': keep,
            'resources/unrelated.bin': unrelatedOld,
            'resources/small.js': Buffer.from('console.log(1)\n'.repeat(40)),
        })
        writeTree(newRoot, {
            'Chiron.exe': newBig,
            'resources/keep.bin': keep,
            'resources/new.bin': newOnly,
            'resources/unrelated.bin': unrelatedNew,
            'resources/small.js': Buffer.from('console.log(2)\n'.repeat(40)),
        })

        const result = await buildFileManifest({
            releaseDir: tmp,
            rootDir: newRoot,
            version: '2.0.0',
            baseVersion: '1.0.0',
            baseRootDir: baseRoot,
            shardBytes: 16 * 1024 * 1024,
        })
        const {manifest, manifestPath, patchArchivePath} = result
        assert.equal(path.basename(manifestPath), FILES_MANIFEST_NAME)
        assert.ok(manifest.patches, '应写入 patches 元数据')
        assert.equal(manifest.patches.baseVersion, '1.0.0')
        assert.equal(manifest.patches.archive.name, 'Chiron-2.0.0-win-x64.files-patches.zip')
        assert.equal(patchArchivePath, path.join(tmp, manifest.patches.archive.name))
        const archiveBytes = fs.readFileSync(patchArchivePath)
        assert.equal(manifest.patches.archive.size, archiveBytes.length)
        assert.equal(manifest.patches.archive.sha256, sha256(archiveBytes))

        // 只有大且改动的 Chiron.exe 出补丁；小文件/未变/新增/不划算文件都跳过。
        assert.deepEqual(manifest.patches.entries.map((e) => e.path), ['Chiron.exe'])
        const entry = manifest.patches.entries[0]
        assert.equal(entry.fromSha256, sha256(oldBig))
        assert.equal(entry.toSha256, sha256(newBig))
        assert.equal(entry.size, newBig.length)
        assert.ok(entry.patchSize > 0 && entry.patchSize < 8 * 1024, `补丁应很小：${entry.patchSize}`)
        assert.ok(entry.offset + entry.csize <= archiveBytes.length)

        // 用补丁 + 旧文件重建新文件，必须与清单里的 toSha256 一致（CHRPAT01 端到端）。
        const patchBuf = readPatchEntry(patchArchivePath, entry)
        assert.equal(patchBuf.length, entry.patchSize)
        const rebuilt = updatePatch.applyPatch(oldBig, patchBuf)
        assert.equal(sha256(rebuilt), entry.toSha256)
        assert.deepEqual(rebuilt, newBig)

        // 清单里的 files 归档仍能正常解出 Chiron.exe 新内容，且与补丁目标一致。
        const filesEntry = manifest.files.find((f) => f.path === 'Chiron.exe')
        assert.equal(filesEntry.sha256, sha256(newBig))
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('buildFileManifest：未给 --base-root 时不产出 patches；参数不完整/目录不存在时拒绝', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-files-no-patches-'))
    try {
        const root = path.join(tmp, 'win-unpacked')
        writeTree(root, {'a.bin': crypto.randomBytes(PATCH_MIN_FILE_BYTES + 100)})
        const result = await buildFileManifest({releaseDir: tmp, rootDir: root, version: '2.0.0'})
        assert.equal(result.manifest.patches, undefined)
        assert.equal(result.patchArchivePath, null)
        assert.equal(fs.readdirSync(tmp).some((n) => n.includes('-patches.zip')), false)

        await assert.rejects(
            buildFileManifest({
                releaseDir: tmp,
                rootDir: root,
                version: '2.0.0',
                baseRootDir: path.join(tmp, 'base'),
            }),
            /必须同时给出 --base-version/,
        )
        await assert.rejects(
            buildFileManifest({
                releaseDir: tmp,
                rootDir: root,
                version: '2.0.0',
                baseVersion: '1.0.0',
                baseRootDir: path.join(tmp, 'missing-base'),
            }),
            /基线目录不存在/,
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('parseArgs 支持 --base-root 并可省略', () => {
    assert.deepEqual(
        parseArgs(['--dir', 'out', '--base-version', '1.0.0', '--base-root', 'old/win-unpacked']),
        {
            dir: 'out',
            root: '',
            version: '',
            tag: '',
            baseVersion: '1.0.0',
            baseRoot: 'old/win-unpacked',
            shardSize: 0,
            help: false,
        },
    )
    assert.equal(parseArgs(['--dir', 'out']).baseRoot, '')
})
