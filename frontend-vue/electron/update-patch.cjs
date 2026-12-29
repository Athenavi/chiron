'use strict'

/**
 * 大文件二进制差分补丁（块级 COPY/INSERT）。
 *
 * 格式（全部小端）：
 *   0..8    magic 'CHRPAT01'（8 字节）
 *   8..72   old file sha256（64 ASCII hex）
 *   72..136 new file sha256（64 ASCII hex）
 *   136..140 new file size（uint32）
 *   140..   指令流：op=0 COPY(oldOffset uint32, length uint32) / op=1 INSERT(length uint32, bytes)
 *
 * 应用端强制校验：旧文件 sha256 必须与补丁头一致，指令不得越界/溢出，输出大小与
 * sha256 必须与补丁头一致；任何不符直接抛错（fail-closed，绝不产出未经验证的文件）。
 */

const crypto = require('node:crypto')

const PATCH_MAGIC = Buffer.from('CHRPAT01', 'ascii')
const HEADER_BYTES = 8 + 64 + 64 + 4
const OP_COPY = 0
const OP_INSERT = 1
const WINDOW = 32
const BASE = 0x01000193
const MAX_CANDIDATES = 16

function sha256(buffer) {
    return crypto.createHash('sha256').update(buffer).digest('hex')
}

function initHash(buf, start) {
    let h = 0
    for (let i = 0; i < WINDOW; i += 1) h = (Math.imul(h, BASE) + buf[start + i]) >>> 0
    return h
}

function rollHash(h, outByte, inByte, pow) {
    return (Math.imul(h, BASE) + inByte - Math.imul(outByte, pow)) >>> 0
}

function createPatch(oldBuf, newBuf) {
    if (!Buffer.isBuffer(oldBuf) || !Buffer.isBuffer(newBuf)) throw new Error('createPatch: Buffer required')
    if (newBuf.length > 0xffffffff) throw new Error('createPatch: file too large')
    const pow = (() => {
        let p = 1
        for (let i = 0; i < WINDOW; i += 1) p = Math.imul(p, BASE) >>> 0
        return p
    })()
    const oldIndex = new Map()
    if (oldBuf.length >= WINDOW) {
        let oh = initHash(oldBuf, 0)
        for (let i = 0; i + WINDOW <= oldBuf.length; i += 1) {
            if (i > 0) oh = rollHash(oh, oldBuf[i - 1], oldBuf[i + WINDOW - 1], pow)
            let list = oldIndex.get(oh)
            if (!list) {
                list = []
                oldIndex.set(oh, list)
            }
            if (list.length < MAX_CANDIDATES) list.push(i)
        }
    }
    const ops = []
    const emitInsert = (start, end) => {
        if (end <= start) return
        const data = newBuf.subarray(start, end)
        const head = Buffer.allocUnsafe(5)
        head.writeUInt8(OP_INSERT, 0)
        head.writeUInt32LE(data.length, 1)
        ops.push(head, data)
    }
    let pos = 0
    let literalStart = 0
    let h = newBuf.length >= WINDOW ? initHash(newBuf, 0) : 0
    while (pos < newBuf.length) {
        let bestLen = 0
        let bestOld = -1
        if (pos + WINDOW <= newBuf.length) {
            const list = oldIndex.get(h)
            if (list) {
                for (const off of list) {
                    const max = Math.min(newBuf.length - pos, oldBuf.length - off)
                    let len = 0
                    while (len < max && newBuf[pos + len] === oldBuf[off + len]) len += 1
                    if (len > bestLen) {
                        bestLen = len
                        bestOld = off
                    }
                }
            }
        }
        if (bestLen >= WINDOW) {
            emitInsert(literalStart, pos)
            const head = Buffer.allocUnsafe(9)
            head.writeUInt8(OP_COPY, 0)
            head.writeUInt32LE(bestOld, 1)
            head.writeUInt32LE(bestLen, 5)
            ops.push(head)
            pos += bestLen
            literalStart = pos
            if (pos + WINDOW <= newBuf.length) h = initHash(newBuf, pos)
        } else {
            pos += 1
            if (pos + WINDOW <= newBuf.length) h = rollHash(h, newBuf[pos - 1], newBuf[pos + WINDOW - 1], pow)
        }
    }
    emitInsert(literalStart, newBuf.length)
    const header = Buffer.allocUnsafe(HEADER_BYTES)
    PATCH_MAGIC.copy(header, 0)
    header.write(sha256(oldBuf), 8, 64, 'ascii')
    header.write(sha256(newBuf), 72, 64, 'ascii')
    header.writeUInt32LE(newBuf.length >>> 0, 136)
    return Buffer.concat([header, ...ops])
}

function applyPatch(oldBuf, patchBuf) {
    if (!Buffer.isBuffer(oldBuf) || !Buffer.isBuffer(patchBuf)) throw new Error('applyPatch: Buffer required')
    if (patchBuf.length < HEADER_BYTES || !patchBuf.subarray(0, 8).equals(PATCH_MAGIC)) {
        throw new Error('applyPatch: invalid patch header')
    }
    const oldSha = patchBuf.toString('ascii', 8, 72)
    const newSha = patchBuf.toString('ascii', 72, 136)
    const newSize = patchBuf.readUInt32LE(136)
    if (sha256(oldBuf) !== oldSha) throw new Error('applyPatch: old file hash mismatch')
    const chunks = []
    let cursor = HEADER_BYTES
    let outSize = 0
    while (cursor < patchBuf.length) {
        const op = patchBuf.readUInt8(cursor)
        cursor += 1
        if (op === OP_COPY) {
            if (cursor + 8 > patchBuf.length) throw new Error('applyPatch: truncated copy op')
            const off = patchBuf.readUInt32LE(cursor)
            const len = patchBuf.readUInt32LE(cursor + 4)
            cursor += 8
            if (off + len > oldBuf.length) throw new Error('applyPatch: copy out of range')
            chunks.push(oldBuf.subarray(off, off + len))
            outSize += len
        } else if (op === OP_INSERT) {
            if (cursor + 4 > patchBuf.length) throw new Error('applyPatch: truncated insert op')
            const len = patchBuf.readUInt32LE(cursor)
            cursor += 4
            if (cursor + len > patchBuf.length) throw new Error('applyPatch: truncated insert data')
            chunks.push(patchBuf.subarray(cursor, cursor + len))
            cursor += len
            outSize += len
        } else {
            throw new Error(`applyPatch: unknown patch op ${op}`)
        }
        if (outSize > newSize) throw new Error('applyPatch: patch overflow')
    }
    if (outSize !== newSize) throw new Error('applyPatch: patch size mismatch')
    const out = Buffer.concat(chunks, newSize)
    if (sha256(out) !== newSha) throw new Error('applyPatch: new file hash mismatch')
    return out
}

module.exports = {
    PATCH_MAGIC,
    HEADER_BYTES,
    OP_COPY,
    OP_INSERT,
    sha256,
    createPatch,
    applyPatch,
}
