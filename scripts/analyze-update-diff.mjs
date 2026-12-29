#!/usr/bin/env node
// 用两个版本已验签的 files.json 统计文件级差异，扫描增量下载参数组合并给出建议值。
// 用法：node scripts/analyze-update-diff.mjs --old old/files.json --new new/files.json [--json]
// 输出用于校准 update-incremental.cjs 的 DEFAULT_MAX_RATIO / DEFAULT_RANGE_GAP /
// DEFAULT_WHOLE_ARCHIVE_RATIO 与 build-file-manifest.mjs 的 DEFAULT_SHARD_BYTES。
import fs from 'node:fs'
import {createRequire} from 'node:module'

const require = createRequire(import.meta.url)
const {
    DEFAULT_MAX_RATIO,
    DEFAULT_RANGE_GAP,
    DEFAULT_WHOLE_ARCHIVE_RATIO,
} = require('../frontend-vue/electron/update-incremental.cjs')

const GAP_CANDIDATES = [32 * 1024, 64 * 1024, 128 * 1024, 256 * 1024, 512 * 1024, 1024 * 1024]
const WHOLE_CANDIDATES = [0.3, 0.5, 0.7, 0.9, 1]
const RATIO_CANDIDATES = [0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9]

function isManifest(value) {
    return Boolean(value && typeof value === 'object' && Array.isArray(value.files))
}

/** 统计两个清单间的新增/变更文件与体积。缺失的旧清单视作空基线。 */
export function diffManifests(oldManifest, newManifest) {
    if (!isManifest(newManifest)) throw new Error('new manifests 需要 files[]')
    const oldHashes = new Map()
    if (isManifest(oldManifest)) {
        for (const f of oldManifest.files) {
            if (f && typeof f.path === 'string') oldHashes.set(f.path, f.sha256 || '')
        }
    }
    const changed = []
    let unchangedBytes = 0
    for (const f of newManifest.files) {
        if (!f || typeof f.path !== 'string') continue
        if (oldHashes.get(f.path) === f.sha256) unchangedBytes += Number(f.size) || 0
        else changed.push(f)
    }
    let changedBytes = 0
    for (const f of changed) changedBytes += Number(f.size) || 0
    const totalBytes = changedBytes + unchangedBytes
    return {changed, changedBytes, unchangedBytes, totalBytes}
}

/** 按与客户端 planRangeDownloads 相同的规则估算下载请求数/字节数与是否回退。 */
export function estimatePlan(newManifest, diff, {
    maxRatio = DEFAULT_MAX_RATIO,
    rangeGap = DEFAULT_RANGE_GAP,
    wholeArchiveRatio = DEFAULT_WHOLE_ARCHIVE_RATIO
} = {}) {
    if (diff.totalBytes > 0 && diff.changedBytes / diff.totalBytes > maxRatio) {
        return {
            fallback: true,
            reason: 'ratio',
            ratio: diff.changedBytes / diff.totalBytes,
            requests: 0,
            downloadBytes: 0
        }
    }
    const archives = new Map()
    for (const a of newManifest.archives || []) archives.set(a.name, a)
    const entries = []
    for (const f of diff.changed) {
        if (!f.csize) continue
        const archive = archives.get(f.archive)
        if (!archive) return {fallback: true, reason: `unknown-archive:${f.archive}`, requests: 0, downloadBytes: 0}
        entries.push({...f, archiveSize: Number(archive.size) || 0})
    }
    entries.sort((a, b) => (a.offset || 0) - (b.offset || 0))
    const groups = []
    for (const e of entries) {
        const start = Number(e.offset) || 0
        const end = start + Number(e.csize) - 1
        const last = groups[groups.length - 1]
        if (last && start - (last.end + 1) <= rangeGap) {
            last.end = Math.max(last.end, end)
            last.archiveSize = e.archiveSize
        } else {
            groups.push({start, end, archiveSize: e.archiveSize})
        }
    }
    let requests = 0
    let downloadBytes = 0
    for (const g of groups) {
        const whole = g.archiveSize > 0 && (g.end - g.start + 1) / g.archiveSize > wholeArchiveRatio
        requests += 1
        downloadBytes += whole ? g.archiveSize : g.end - g.start + 1
    }
    return {
        fallback: false,
        ratio: diff.totalBytes > 0 ? diff.changedBytes / diff.totalBytes : 0,
        requests,
        downloadBytes
    }
}

/** 扫描候选参数组合，返回下载字节最少的可行方案（回退方案不计入）。 */
export function sweep(newManifest, diff, {maxRatio = DEFAULT_MAX_RATIO} = {}) {
    const rows = []
    const ratios = [maxRatio, ...RATIO_CANDIDATES].filter((v, i, arr) => arr.indexOf(v) === i)
    for (const ratio of ratios) {
        for (const rangeGap of GAP_CANDIDATES) {
            for (const wholeArchiveRatio of WHOLE_CANDIDATES) {
                const plan = estimatePlan(newManifest, diff, {maxRatio: ratio, rangeGap, wholeArchiveRatio})
                rows.push({maxRatio: ratio, rangeGap, wholeArchiveRatio, ...plan})
            }
        }
    }
    const feasible = rows.filter((r) => !r.fallback)
    feasible.sort((a, b) => a.downloadBytes - b.downloadBytes || a.requests - b.requests)
    return {rows, best: feasible[0] || null}
}

export function summarize(newManifest, diff, best) {
    const total = diff.totalBytes || 0
    const pct = total > 0 ? ((diff.changedBytes / total) * 100).toFixed(1) : '0.0'
    return [
        `changed files: ${diff.changed.length} / ${newManifest.files.length}, changed bytes: ${diff.changedBytes} (${pct}%), unchanged bytes: ${diff.unchangedBytes}, total: ${total}`,
        `current defaults: maxRatio=${DEFAULT_MAX_RATIO} rangeGap=${DEFAULT_RANGE_GAP} wholeArchiveRatio=${DEFAULT_WHOLE_ARCHIVE_RATIO}`,
        best
            ? `best: maxRatio=${best.maxRatio} rangeGap=${best.rangeGap} wholeArchiveRatio=${best.wholeArchiveRatio} requests=${best.requests} downloadBytes=${best.downloadBytes}`
            : 'best: no feasible plan (all candidates fall back to full installer)',
    ].join('\n')
}

function parseArgs(argv) {
    const opts = {old: '', next: '', json: false}
    for (let i = 0; i < argv.length; i += 1) {
        const a = argv[i]
        if (a === '--help' || a === '-h') {
            opts.help = true
        } else if (a === '--old') {
            opts.old = argv[++i] || ''
        } else if (a === '--new') {
            opts.next = argv[++i] || ''
        } else if (a === '--json') {
            opts.json = true
        } else {
            throw new Error(`unknown option: ${a}`)
        }
    }
    return opts
}

function main(argv) {
    const opts = parseArgs(argv)
    if (opts.help || !opts.next) {
        console.log('用法：node scripts/analyze-update-diff.mjs --old <old/files.json> --new <new/files.json> [--json]')
        return opts.help ? 0 : 1
    }
    const oldManifest = opts.old ? JSON.parse(fs.readFileSync(opts.old, 'utf8')) : null
    const newManifest = JSON.parse(fs.readFileSync(opts.next, 'utf8'))
    const diff = diffManifests(oldManifest, newManifest)
    const {rows, best} = sweep(newManifest, diff)
    if (opts.json) {
        console.log(JSON.stringify({
            diff: {
                changedFiles: diff.changed.length,
                changedBytes: diff.changedBytes,
                unchangedBytes: diff.unchangedBytes,
                totalBytes: diff.totalBytes
            }, best, top: rows.filter((r) => !r.fallback).slice(0, 10)
        }, null, 2))
    } else {
        console.log(summarize(newManifest, diff, best))
    }
    return 0
}

if (process.argv[1] && import.meta.url === new URL(`file://${process.argv[1].replace(/\\/g, '/')}`).href) {
    try {
        process.exitCode = main(process.argv.slice(2))
    } catch (err) {
        console.error(err?.message || err)
        process.exitCode = 1
    }
}
