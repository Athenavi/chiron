'use strict'

const test = require('node:test')
const assert = require('node:assert/strict')
const crypto = require('node:crypto')

const {createPatch, applyPatch, HEADER_BYTES} = require('../update-patch.cjs')

test('createPatch/applyPatch：相似大文件的补丁显著小于新文件，还原字节完全一致', () => {
    const oldBuf = crypto.randomBytes(300 * 1024)
    const newBuf = Buffer.concat([
        oldBuf.subarray(0, 100 * 1024),
        Buffer.from('inserted-middle-piece'),
        oldBuf.subarray(100 * 1024, 250 * 1024),
        crypto.randomBytes(4 * 1024),
        oldBuf.subarray(250 * 1024),
    ])
    const patch = createPatch(oldBuf, newBuf)
    assert.ok(patch.length > HEADER_BYTES)
    assert.ok(patch.length < newBuf.length * 0.5, `patch ${patch.length} vs new ${newBuf.length}`)
    assert.ok(applyPatch(oldBuf, patch).equals(newBuf))
})

test('applyPatch：旧文件不匹配、补丁截断/篡改、未知指令均拒绝', () => {
    const oldBuf = crypto.randomBytes(64 * 1024)
    const newBuf = Buffer.from(oldBuf)
    newBuf[1000] ^= 0xff
    newBuf[50000] ^= 0x5a
    const patch = createPatch(oldBuf, newBuf)
    assert.ok(applyPatch(oldBuf, patch).equals(newBuf))
    assert.throws(() => applyPatch(crypto.randomBytes(64 * 1024), patch), /old file hash mismatch/)

    const badNewHash = Buffer.from(patch)
    badNewHash[72] = badNewHash[72] === 0x30 ? 0x31 : 0x30
    assert.throws(() => applyPatch(oldBuf, badNewHash), /new file hash mismatch/)

    assert.throws(() => applyPatch(oldBuf, patch.subarray(0, patch.length - 3)), /truncated|size mismatch/)

    const badOp = Buffer.from(patch)
    badOp[HEADER_BYTES] = 9
    assert.throws(() => applyPatch(oldBuf, badOp), /unknown patch op/)
})
