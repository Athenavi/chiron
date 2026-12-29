import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import crypto from 'node:crypto'
import {execFileSync} from 'node:child_process'
import {fileURLToPath} from 'node:url'
import updateManifest from '../frontend-vue/electron/update-manifest.cjs'
import {
    buildFileManifest,
    crc32,
    FILES_MANIFEST_NAME,
    FILES_SIGNATURE_NAME,
    listFiles,
    planShards,
    ZIP_METHOD_DEFLATE,
    ZIP_METHOD_STORE,
} from './build-file-manifest.mjs'

const here = path.dirname(fileURLToPath(import.meta.url))

function writeTree(root, files) {
    for (const [rel, content] of Object.entries(files)) {
        const abs = path.join(root, ...rel.split('/'))
        fs.mkdirSync(path.dirname(abs), {recursive: true})
        fs.writeFileSync(abs, content)
    }
}

function readEntry(archivePath, entry) {
    const fd = fs.openSync(archivePath, 'r')
    try {
        const compressed = Buffer.alloc(entry.csize)
        fs.readSync(fd, compressed, 0, entry.csize, entry.offset)
        const descriptor = Buffer.alloc(16)
        fs.readSync(fd, descriptor, 0, 16, entry.offset + entry.csize)
        assert.equal(descriptor.readUInt32LE(0), 0x08074b50, 'data descriptor 签名')
        const data = entry.method === ZIP_METHOD_DEFLATE
            ? zlib.inflateRawSync(compressed)
            : entry.method === ZIP_METHOD_STORE
                ? compressed
                : (() => {
                    throw new Error(`unknown method ${entry.method}`)
                })()
        assert.equal(descriptor.readUInt32LE(4), crc32(data), 'descriptor crc')
        assert.equal(descriptor.readUInt32LE(8), entry.csize, 'descriptor csize')
        assert.equal(descriptor.readUInt32LE(12), entry.size, 'descriptor usize')
        return data
    } finally {
        fs.closeSync(fd)
    }
}

const SAMPLE = {
    'Chiron.exe': Buffer.from('MZ fake electron launcher '.repeat(200)),
    'resources/a.txt': Buffer.from('hello incremental world\n'.repeat(50)),
    'resources/sub/b.bin': Buffer.from(Array.from({length: 4096}, (_, i) => (i * 37) & 0xff)),
    'resources/empty.txt': Buffer.alloc(0),
    'resources/pic.png': Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47]), crypto.randomBytes(1024)]),
}

test('crc32 标准向量与链式调用', () => {
    assert.equal(crc32(Buffer.from('123456789')), 0xcbf43926)
    const buf = Buffer.from('chained crc32 check')
    const whole = crc32(buf)
    const half = crc32(buf.subarray(10), crc32(buf.subarray(0, 10)))
    assert.equal(half, whole)
})

test('buildFileManifest：清单字段、sha256、偏移解压与 method 选择', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-files-manifest-'))
    try {
        const root = path.join(tmp, 'win-unpacked')
        writeTree(root, SAMPLE)
        const {manifest, manifestPath, archivePaths} = await buildFileManifest({
            releaseDir: tmp,
            rootDir: root,
            version: '1.2.3',
            shardBytes: 10 * 1024 * 1024,
        })
        assert.equal(path.basename(manifestPath), FILES_MANIFEST_NAME)
        assert.equal(archivePaths.length, 1)
        assert.equal(path.basename(archivePaths[0]), 'Chiron-1.2.3-win-x64.files.zip')
        assert.equal(manifest.schema, 1)
        assert.equal(manifest.version, '1.2.3')
        assert.equal(manifest.platform, 'win32')
        assert.equal(manifest.arch, 'x64')
        assert.equal(manifest.fileCount, Object.keys(SAMPLE).length)
        assert.deepEqual(manifest.files.map((f) => f.path), Object.keys(SAMPLE).sort())
        assert.equal(manifest.totalSize, Object.values(SAMPLE).reduce((n, b) => n + b.length, 0))
        assert.equal(manifest.archives.length, 1)

        const archive = archivePaths[0]
        const archiveBytes = fs.readFileSync(archive)
        assert.equal(manifest.archives[0].size, archiveBytes.length)
        for (const entry of manifest.files) {
            const original = SAMPLE[entry.path]
            assert.equal(entry.size, original.length, `${entry.path} size`)
            assert.equal(entry.sha256, crypto.createHash('sha256').update(original).digest('hex'))
            assert.equal(entry.archive, manifest.archives[0].name)
            assert.ok(entry.offset >= 30 + Buffer.byteLength(entry.path), 'offset 在本地头之后')
            assert.ok(entry.offset + entry.csize <= archiveBytes.length, '区间在归档内')
            assert.ok(
                archiveBytes.readUInt32LE(entry.offset - 30 - Buffer.byteLength(entry.path)) === 0x04034b50,
                'offset 回推正是本地文件头',
            )
            const decoded = readEntry(archive, entry)
            assert.deepEqual(decoded, original, `${entry.path} 解压内容`)
        }
        const png = manifest.files.find((f) => f.path === 'resources/pic.png')
        assert.equal(png.method, ZIP_METHOD_STORE)
        const text = manifest.files.find((f) => f.path === 'resources/a.txt')
        assert.equal(text.method, ZIP_METHOD_DEFLATE)
        assert.ok(text.csize < text.size, '文本应被 deflate 压缩')
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('buildFileManifest：超过分片上限时切成多个归档并在清理旧产物', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-files-shard-'))
    try {
        const root = path.join(tmp, 'win-unpacked')
        writeTree(root, SAMPLE)
        // 旧构建残留：同前缀归档应被清掉；别的前缀不动
        fs.writeFileSync(path.join(tmp, 'Chiron-1.2.3-win-x64.files-9.zip'), 'stale')
        fs.writeFileSync(path.join(tmp, 'Chiron-1.2.3-win-x64.files.zip'), 'stale')
        fs.writeFileSync(path.join(tmp, 'Chiron-1.2.3-win-x64.files.zip'), 'stale')
        fs.writeFileSync(path.join(tmp, 'other.zip'), 'keep')
        fs.writeFileSync(path.join(tmp, FILES_SIGNATURE_NAME), 'stale-sig')

        const {manifest, archivePaths} = await buildFileManifest({
            releaseDir: tmp,
            rootDir: root,
            version: '1.2.3',
            shardBytes: 1024,
        })
        assert.ok(archivePaths.length > 1, '应切成多片')
        assert.equal(archivePaths[0] && path.basename(archivePaths[0]), 'Chiron-1.2.3-win-x64.files-1.zip')
        assert.equal(path.basename(archivePaths[1]), 'Chiron-1.2.3-win-x64.files-2.zip')
        assert.equal(manifest.archives.length, archivePaths.length)
        assert.equal(fs.existsSync(path.join(tmp, 'Chiron-1.2.3-win-x64.files-9.zip')), false)
        assert.equal(fs.existsSync(path.join(tmp, 'Chiron-1.2.3-win-x64.files.zip')), false)
        assert.equal(fs.existsSync(path.join(tmp, FILES_SIGNATURE_NAME)), false)
        assert.equal(fs.existsSync(path.join(tmp, 'other.zip')), true)

        for (const entry of manifest.files) {
            const archivePath = path.join(tmp, entry.archive)
            const decoded = readEntry(archivePath, entry)
            assert.deepEqual(decoded, SAMPLE[entry.path], `${entry.path} from ${entry.archive}`)
        }
        // 每个归档体积不超过分片上限的保守上界（未压缩估算已把头部算进去）
        for (const archive of manifest.archives) {
            assert.ok(archive.size <= 1024 + 30 + 200, `${archive.name} 不应超出分片预算太多：${archive.size}`)
        }
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('buildFileManifest：非法版本号/空目录拒绝生成', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-files-invalid-'))
    try {
        await assert.rejects(
            buildFileManifest({releaseDir: tmp, rootDir: tmp, version: ''}),
            /非法版本号/,
        )
        await assert.rejects(
            buildFileManifest({releaseDir: tmp, rootDir: tmp, version: '../1.2.3'}),
            /非法版本号/,
        )
        const empty = path.join(tmp, 'empty')
        fs.mkdirSync(empty)
        await assert.rejects(
            buildFileManifest({releaseDir: tmp, rootDir: empty, version: '1.2.3'}),
            /打包目录为空/,
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('listFiles 与 planShards 纯函数行为', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-files-list-'))
    try {
        writeTree(tmp, {'b.txt': 'b', 'a/c.txt': 'c', 'a/d.bin': 'd'})
        assert.deepEqual(await listFiles(tmp), ['a/c.txt', 'a/d.bin', 'b.txt'])
        assert.deepEqual(await listFiles(tmp, {exclude: (rel) => rel.endsWith('.bin')}), ['a/c.txt', 'b.txt'])

        const shards = planShards(
            [{path: 'a', size: 600}, {path: 'b', size: 600}, {path: 'c', size: 100}],
            1024,
        )
        assert.deepEqual(shards.map((s) => s.map((i) => i.path)), [['a'], ['b', 'c']])
        // 单个超大文件独占一个分片，不被丢弃
        const big = planShards([{path: 'big', size: 5000}, {path: 'small', size: 10}], 1024)
        assert.deepEqual(big.map((s) => s.map((i) => i.path)), [['big'], ['small']])
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('sign-update.mjs：--dir 同时签安装包与 files.json；缺 files.json 时拒绝', () => {
    const {publicKey, privateKey} = crypto.generateKeyPairSync('ed25519')
    const privateKeyBase64 = privateKey.export({format: 'der', type: 'pkcs8'}).toString('base64')
    const publicKeyBase64 = publicKey.export({format: 'der', type: 'spki'}).toString('base64')
    const script = path.join(here, 'sign-update.mjs')
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-sign-dir-'))
    try {
        const releaseDir = path.join(tmp, 'release')
        fs.mkdirSync(releaseDir)
        const installer = path.join(releaseDir, 'Chiron-1.2.3-win-x64.exe')
        const manifest = path.join(releaseDir, FILES_MANIFEST_NAME)
        fs.writeFileSync(installer, Buffer.from('fake installer'))
        fs.writeFileSync(manifest, JSON.stringify({schema: 1, version: '1.2.3', files: []}))

        execFileSync(process.execPath, [script, '--dir', releaseDir], {
            env: {...process.env, CHIRON_UPDATE_SIGNING_KEY: privateKeyBase64, CHIRON_UPDATE_PUBKEY: publicKeyBase64},
            stdio: 'pipe',
        })
        // files.json 仍对整文件字节签名；安装器改为对 sha512 摘要载荷签名（客户端流式验签）。
        const manifestSig = fs.readFileSync(`${manifest}.sig`, 'utf8').trim()
        assert.ok(/^[A-Za-z0-9+/]+={0,2}$/.test(manifestSig))
        assert.equal(
            crypto.verify(null, fs.readFileSync(manifest), publicKey, Buffer.from(manifestSig, 'base64')),
            true,
        )
        const installerSig = fs.readFileSync(`${installer}.sig`, 'utf8').trim()
        assert.ok(/^[A-Za-z0-9+/]+={0,2}$/.test(installerSig))
        const installerDigest = updateManifest.installerDigestPayload(
            updateManifest.sha512Base64(fs.readFileSync(installer)),
        )
        assert.equal(crypto.verify(null, installerDigest, publicKey, Buffer.from(installerSig, 'base64')), true)

        // 换成没有 files.json 的目录：必须非零退出
        const bareDir = path.join(tmp, 'bare')
        fs.mkdirSync(bareDir)
        fs.writeFileSync(path.join(bareDir, 'Chiron-1.2.4-win-x64.exe'), 'x')
        assert.throws(() =>
            execFileSync(process.execPath, [script, '--dir', bareDir], {
                env: {
                    ...process.env,
                    CHIRON_UPDATE_SIGNING_KEY: privateKeyBase64,
                    CHIRON_UPDATE_PUBKEY: publicKeyBase64
                },
                stdio: 'pipe',
            }),
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})
