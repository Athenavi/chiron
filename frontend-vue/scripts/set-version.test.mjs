import test from 'node:test'
import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'

import {normalizeVersion, stampPackageVersion, stampPyprojectVersion} from './set-version.mjs'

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

test('stampPyprojectVersion 只改 [project] 的 version，其余字节不变且幂等', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-set-version-'))
    try {
        const pyprojectPath = path.join(dir, 'pyproject.toml')
        const original = [
            '[build-system]',
            'requires = ["setuptools>=68"]',
            '',
            '[project]',
            'name = "chiron-python-engine"',
            'version = "0.1.260825.01"  # release version',
            'description = "Chiron Python AI Engine"',
            '',
            '[tool.demo]',
            'version = "9.9.9"',
            '',
        ].join('\n')
        fs.writeFileSync(pyprojectPath, original, 'utf8')

        const first = stampPyprojectVersion('V1.261217.1', pyprojectPath)
        assert.deepEqual(first, {before: '0.1.260825.01', after: '1.261217.1', changed: true})
        const updated = fs.readFileSync(pyprojectPath, 'utf8')
        assert.equal(
            updated,
            original.replace(
                'version = "0.1.260825.01"  # release version',
                'version = "1.261217.1"  # release version',
            ),
        )
        assert.match(updated, /\[tool\.demo\]\nversion = "9\.9\.9"/)

        const second = stampPyprojectVersion('v1.261217.1', pyprojectPath)
        assert.deepEqual(second, {before: '1.261217.1', after: '1.261217.1', changed: false})
    } finally {
        fs.rmSync(dir, {recursive: true, force: true})
    }
})

test('stampPyprojectVersion 缺少 [project] version 时拒绝而不是静默跳过', () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-set-version-'))
    try {
        const pyprojectPath = path.join(dir, 'pyproject.toml')
        fs.writeFileSync(pyprojectPath, '[project]\nname = "demo"\n', 'utf8')
        assert.throws(() => stampPyprojectVersion('1.2.3', pyprojectPath), /缺少 \[project\] version/)
    } finally {
        fs.rmSync(dir, {recursive: true, force: true})
    }
})
