import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import {normalizeVersion, stampPackageVersion} from './set-version.mjs'

test('normalizeVersion 去掉 v/V 前缀并接受本仓版本形状', () => {
    assert.equal(normalizeVersion('v1.261215.1'), '1.261215.1')
    assert.equal(normalizeVersion('V0.1.261025.01'), '0.1.261025.01')
    assert.equal(normalizeVersion(' 1.2.3-rc.1 '), '1.2.3-rc.1')
    assert.throws(() => normalizeVersion(''), /缺少版本号/)
    assert.throws(() => normalizeVersion('main'), /非法版本号/)
    assert.throws(() => normalizeVersion('../1.2.3'), /非法版本号/)
})

test('stampPackageVersion 只改 version，且重复执行幂等', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-set-version-'))
    try {
        const pkgPath = path.join(dir, 'package.json')
        fs.writeFileSync(
            pkgPath,
            JSON.stringify({name: 'frontend-vue', version: '0.1.0', private: true}, null, 2) + '\n',
        )
        const first = stampPackageVersion('v1.261215.1', pkgPath)
        assert.deepEqual(first, {before: '0.1.0', after: '1.261215.1', changed: true})
        assert.equal(JSON.parse(fs.readFileSync(pkgPath, 'utf8')).version, '1.261215.1')

        const second = stampPackageVersion('V1.261215.1', pkgPath)
        assert.deepEqual(second, {before: '1.261215.1', after: '1.261215.1', changed: false})
    } finally {
        fs.rmSync(dir, {recursive: true, force: true})
    }
})
