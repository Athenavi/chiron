import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'

import {
    buildFileManifest,
    chooseDeflateLevel,
    chooseZipMethod,
    ZIP_METHOD_DEFLATE,
    ZIP_METHOD_STORE,
} from './build-file-manifest.mjs'

test('chooseDeflateLevel：文本类用 9，二进制沿用默认/参数，level 0 不覆盖', () => {
    assert.equal(chooseDeflateLevel('assets/app.js'), 9)
    assert.equal(chooseDeflateLevel('index.html'), 9)
    assert.equal(chooseDeflateLevel('package.json'), 9)
    assert.equal(chooseDeflateLevel('resources/chiron.exe'), 6)
    assert.equal(chooseDeflateLevel('resources/chiron.exe', 8), 8)
    assert.equal(chooseDeflateLevel('assets/app.js', 0), 0)
    assert.equal(chooseDeflateLevel('assets/app.JS', 6), 9)
    assert.equal(chooseZipMethod('a.png'), ZIP_METHOD_STORE)
    assert.equal(chooseZipMethod('a.js'), ZIP_METHOD_DEFLATE)
})

test('buildFileManifest：文本条目用高压缩级别生成合法归档，解压结果与原文一致', async () => {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-inc-level-'))
    try {
        const root = path.join(tmp, 'root')
        fs.mkdirSync(root, {recursive: true})
        const text = 'console.log("chiron")\n'.repeat(2000)
        fs.writeFileSync(path.join(root, 'app.js'), text)
        fs.writeFileSync(path.join(root, 'photo.png'), Buffer.from([0x89, 0x50, 0x4e, 0x47, 1, 2, 3, 4]))
        const releaseDir = path.join(tmp, 'release')
        const {manifest} = await buildFileManifest({releaseDir, rootDir: root, version: '1.0.0', level: 6})
        const js = manifest.files.find((f) => f.path === 'app.js')
        const png = manifest.files.find((f) => f.path === 'photo.png')
        assert.equal(js.method, ZIP_METHOD_DEFLATE)
        assert.equal(png.method, ZIP_METHOD_STORE)
        assert.ok(js.csize < Buffer.byteLength(text), '文本文件 deflate 后应明显变小')
        const zip = fs.readFileSync(path.join(releaseDir, js.archive))
        const compressed = zip.subarray(js.offset, js.offset + js.csize)
        assert.equal(zlib.inflateRawSync(compressed).toString('utf8'), text)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})
