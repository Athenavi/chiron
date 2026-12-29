import test from 'node:test'
import assert from 'node:assert/strict'

import {diffManifests, estimatePlan, sweep} from './analyze-update-diff.mjs'

const entry = (path, sha, offset, csize, size = csize) => ({
    path,
    sha256: sha,
    size,
    archive: 'Chiron-1.0-win-x64.files.zip',
    offset,
    csize,
    method: 8,
})

function makeNewManifest(files) {
    const last = files[files.length - 1]
    const archiveSize = last.offset + last.csize + 4096
    return {
        schema: 1,
        version: '1.0.0',
        platform: 'win32',
        arch: 'x64',
        totalSize: files.reduce((a, f) => a + f.size, 0),
        fileCount: files.length,
        archives: [{name: 'Chiron-1.0-win-x64.files.zip', size: archiveSize, entryCount: files.length}],
        files,
    }
}

test('diffManifests：按 path+sha256 识别新增/变更/未变文件与字节数', () => {
    const oldManifest = {files: [entry('a.js', 'aa', 0, 1000), entry('b.js', 'bb', 1000, 2000), entry('c.js', 'cc', 3000, 200)]}
    const newManifest = makeNewManifest([entry('a.js', 'a2', 0, 1000), entry('b.js', 'bb', 1000, 2000), entry('d.js', 'dd', 3000, 500)])
    const diff = diffManifests(oldManifest, newManifest)
    assert.deepEqual(diff.changed.map((f) => f.path), ['a.js', 'd.js'])
    assert.equal(diff.changedBytes, 1500)
    assert.equal(diff.unchangedBytes, 2000)
    assert.equal(diff.totalBytes, 3500)
    assert.equal(diffManifests(null, newManifest).changed.length, 3)
})

test('estimatePlan：相邻区间按 rangeGap 合并，整档占比高于阈值时下载整档', () => {
    const manifest = makeNewManifest([entry('a.js', 'a2', 0, 1000), entry('b.js', 'b2', 1200, 1000), entry('c.js', 'c2', 1000000, 1000)])
    const diff = diffManifests(null, manifest)
    const merged = estimatePlan(manifest, diff, {maxRatio: 1, rangeGap: 256 * 1024, wholeArchiveRatio: 1})
    assert.equal(merged.requests, 2)
    assert.equal(merged.downloadBytes, 1200 + 1000 + 1000)
    const split = estimatePlan(manifest, diff, {maxRatio: 1, rangeGap: 100, wholeArchiveRatio: 1})
    assert.equal(split.requests, 3)
    assert.equal(split.downloadBytes, 3000)
    const whole = estimatePlan(manifest, diff, {maxRatio: 1, rangeGap: 256 * 1024, wholeArchiveRatio: 0.0001})
    assert.equal(whole.requests, 2)
    assert.equal(whole.downloadBytes, manifest.archives[0].size * 2)
})

test('estimatePlan：变更占比超过 maxRatio 回退完整安装包', () => {
    const manifest = makeNewManifest([entry('a.js', 'a2', 0, 9000), entry('b.js', 'bb', 9000, 1000)])
    const oldManifest = {files: [entry('a.js', 'aa', 0, 9000), entry('b.js', 'bb', 9000, 1000)]}
    const diff = diffManifests(oldManifest, manifest)
    const plan = estimatePlan(manifest, diff, {maxRatio: 0.5})
    assert.equal(plan.fallback, true)
    assert.equal(plan.reason, 'ratio')
    const ok = estimatePlan(manifest, diff, {maxRatio: 0.95})
    assert.equal(ok.fallback, false)
})

test('sweep：返回可行参数方案且下载字节不超过变更字节的合并上界', () => {
    const manifest = makeNewManifest([entry('a.js', 'a2', 0, 1000), entry('b.js', 'bb', 1000, 2000)])
    const oldManifest = {files: [entry('a.js', 'aa', 0, 1000), entry('b.js', 'bb', 1000, 2000)]}
    const diff = diffManifests(oldManifest, manifest)
    const {rows, best} = sweep(manifest, diff)
    assert.ok(rows.length > 0)
    assert.ok(best)
    assert.equal(best.fallback, false)
    assert.ok(best.requests >= 1)
    assert.ok(best.downloadBytes >= diff.changedBytes)
})
