'use strict'

/**
 * 文件级增量更新（纯 Node 逻辑，不依赖 Electron）：清单校验、本地扫描、差异计划、
 * Range 区间合并、zip 条目解压校验、staging / apply 计划、本机安装基线读写。
 *
 * 与 `scripts/build-file-manifest.mjs` 的产出格式一一对应：
 *   - `files.json`：`{schema, version, platform, arch, totalSize, fileCount, archives, files}`；
 *   - `files[*]`：`{path, size, sha256, archive, offset, csize, method}`，
 *     `offset`/`csize` 是归档内**压缩数据**的绝对字节区间（Range 读它，再 inflateRaw）；
 *   - 下载前必须经 `validateFilesManifest` + Ed25519 验签（验签在 main.cjs 做）。
 *
 * 所有路径一律 fail-closed：清单里的相对路径不允许绝对路径、`..`、反斜杠、
 * Windows 非法字符或保留设备名；任何写盘/删除操作都要经 `resolveUnder` 确认
 * 仍在目标根目录之内。
 */

const crypto = require('node:crypto')
const fs = require('node:fs')
const fsp = require('node:fs/promises')
const os = require('node:os')
const path = require('node:path')
const zlib = require('node:zlib')
const {Transform} = require('node:stream')
const {pipeline} = require('node:stream/promises')

const FILES_MANIFEST_NAME = 'files.json'
const FILES_SIGNATURE_NAME = 'files.json.sig'
const FILES_MANIFEST_SCHEMA = 1
const ZIP_METHOD_STORE = 0
const ZIP_METHOD_DEFLATE = 8
const DEFAULT_MAX_RATIO = 0.7
const DEFAULT_RANGE_GAP = 256 * 1024
const DEFAULT_WHOLE_ARCHIVE_RATIO = 0.7
const INSTALLED_FILES_NAME = 'installed-files.json'
const BASELINE_SCHEMA = 1
// 读写大文件（归档条目、安装目录扫描）时单个流缓冲块的字节数：
// 默认 64KB 会产生大量事件循环往返，1MB 能显著提升 hash/inflate 吞吐。
const IO_CHUNK_BYTES = 1024 * 1024

// 本仓版本可为三段（1.261215.1）或四段（0.1.261025.01，见 scripts/set-version.mjs）。
// 只允许 {0,2} 时四段版本的 files.json 会被 validateFilesManifest 以 `version` 拒绝，
// 客户端于是永远拿不到增量更新（只能回退完整安装包）。
const VERSION_RE = /^\d+(\.\d+){0,3}(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/
const SHA256_HEX_RE = /^[0-9a-f]{64}$/
const WINDOWS_RESERVED_RE = /^(con|prn|aux|nul|com[1-9]|lpt[1-9])(\..*)?$/i

/** 相对路径的安全校验（同时覆盖 Windows 的保留名与尾随点/空格）。 */
function isSafeRelativePath(input) {
    if (typeof input !== 'string' || input.length === 0 || input.length > 1024) return false
    if (input.includes('\\') || input.includes('\0')) return false
    if (input.startsWith('/') || /^[A-Za-z]:/.test(input)) return false
    for (const part of input.split('/')) {
        if (!part || part === '.' || part === '..') return false
        if (part.length > 255) return false
        if (/[<>:"|?*]/.test(part)) return false
        if (/[. ]$/.test(part)) return false
        if (WINDOWS_RESERVED_RE.test(part)) return false
    }
    return true
}

/** 版本号只用于目录名与文件名，不允许路径分隔符与 `..`。 */
function isSafeVersionSegment(version) {
    return (
        typeof version === 'string' &&
        version.length > 0 &&
        version.length <= 64 &&
        /^[0-9A-Za-z][0-9A-Za-z.+-]*$/.test(version) &&
        !version.includes('..')
    )
}

function isValidVersionString(version) {
    return typeof version === 'string' && version.length <= 64 && VERSION_RE.test(version)
}

function isSha256Hex(value) {
    return typeof value === 'string' && SHA256_HEX_RE.test(value.toLowerCase())
}

function isSafeArchiveName(name) {
    return (
        typeof name === 'string' &&
        name.length > 0 &&
        name.length <= 200 &&
        isSafeRelativePath(name) &&
        !name.includes('/')
    )
}

/** files.json 的 GitHub Release 资产地址；repo/tag 不合法时返回空串。 */
function filesManifestUrlForTag(repo, tag) {
    const safeRepo = String(repo || '').trim()
    const safeTag = String(tag || '').trim()
    if (!/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(safeRepo) || !safeTag) return ''
    return `https://github.com/${safeRepo}/releases/download/${encodeURIComponent(safeTag)}/${FILES_MANIFEST_NAME}`
}

/** 解析 `.sig` 文本：必须是 base64 且恰好 64 字节（Ed25519 签名）。 */
function decodeSignatureBase64(text) {
    const trimmed = String(text || '').trim()
    if (!/^[A-Za-z0-9+/]+={0,2}$/.test(trimmed)) return null
    const buf = Buffer.from(trimmed, 'base64')
    if (buf.length !== 64) return null
    return buf
}

function resolveUnder(root, relPath) {
    if (!isSafeRelativePath(relPath)) throw new Error(`unsafe-path:${relPath}`)
    const rootAbs = path.resolve(root)
    const target = path.resolve(rootAbs, ...relPath.split('/'))
    if (!target.startsWith(rootAbs + path.sep)) throw new Error(`path-escape:${relPath}`)
    return target
}

/**
 * 校验并归一化 `files.json`。任何字段不符都整体拒绝（返回 errors 列表）。
 * 归一化结果只保留白名单字段，避免把 JSON 里的任意附加属性带进后续流程。
 */
function validateFilesManifest(input, options = {}) {
    const platform = options.platform || 'win32'
    const arch = options.arch || 'x64'
    const errors = []
    const fail = (code) => {
        if (errors.length < 40) errors.push(code)
    }
    if (!input || typeof input !== 'object' || Array.isArray(input)) {
        return {ok: false, errors: ['manifest-not-object']}
    }
    if (input.schema !== FILES_MANIFEST_SCHEMA) fail('schema')
    if (!isValidVersionString(input.version)) fail('version')
    else if (isSafeVersionSegment(input.version) === false) fail('version')
    if (options.version && input.version !== options.version) fail('version-mismatch')
    if (input.platform !== platform) fail('platform')
    if (input.arch !== arch) fail('arch')

    // 可选绑定字段（schema 1 向后兼容）：releaseTag 表示该清单属于哪个 Release tag，
    // 客户端用候选 tag 交叉校验，防止把同版本号的其它 tag 资产当成本次发布的清单；
    // baseVersion 表示清单基于哪个已安装版本构建，与当前版本不符时不得套用。
    let releaseTag = ''
    if (input.releaseTag !== undefined && input.releaseTag !== null) {
        if (typeof input.releaseTag !== 'string' || !/^[0-9A-Za-z][0-9A-Za-z._-]{0,63}$/.test(input.releaseTag)) {
            fail('release-tag')
        } else {
            releaseTag = input.releaseTag
            if (options.releaseTag && releaseTag !== options.releaseTag) fail('release-tag-mismatch')
        }
    }
    let baseVersion = ''
    if (input.baseVersion !== undefined && input.baseVersion !== null) {
        if (!isValidVersionString(input.baseVersion) || !isSafeVersionSegment(input.baseVersion)) {
            fail('base-version')
        } else {
            baseVersion = input.baseVersion
            if (options.baseVersion && baseVersion !== options.baseVersion) fail('base-version-mismatch')
        }
    }

    const archives = []
    const archiveSizes = new Map()
    if (!Array.isArray(input.archives) || input.archives.length === 0) {
        fail('archives-missing')
    } else {
        for (const raw of input.archives) {
            if (!raw || typeof raw !== 'object') {
                fail('archive-invalid')
                continue
            }
            if (!isSafeArchiveName(raw.name)) fail('archive-name-unsafe')
            if (!Number.isInteger(raw.size) || raw.size <= 0 || raw.size > 0xffffffff) fail('archive-size')
            if (archiveSizes.has(raw.name)) fail('archive-duplicate')
            if (isSafeArchiveName(raw.name) && Number.isInteger(raw.size) && raw.size > 0) {
                if (archiveSizes.has(raw.name)) continue
                archiveSizes.set(raw.name, raw.size)
                archives.push({name: raw.name, size: raw.size})
            }
        }
    }

    const files = []
    const seen = new Set()
    let totalSize = 0
    if (!Array.isArray(input.files) || input.files.length === 0) {
        fail('files-missing')
    } else {
        for (const raw of input.files) {
            if (!raw || typeof raw !== 'object') {
                fail('file-invalid')
                continue
            }
            const label = typeof raw.path === 'string' ? raw.path.slice(0, 120) : '?'
            if (!isSafeRelativePath(raw.path)) {
                fail(`path-unsafe:${label}`)
                continue
            }
            if (seen.has(raw.path)) {
                fail(`duplicate:${label}`)
                continue
            }
            seen.add(raw.path)
            if (!Number.isInteger(raw.size) || raw.size < 0) {
                fail(`size:${label}`)
                continue
            }
            if (!isSha256Hex(raw.sha256)) {
                fail(`sha256:${label}`)
                continue
            }
            if (!isSafeArchiveName(raw.archive) || !archiveSizes.has(raw.archive)) {
                fail(`archive:${label}`)
                continue
            }
            if (!Number.isInteger(raw.offset) || raw.offset < 0) {
                fail(`offset:${label}`)
                continue
            }
            if (!Number.isInteger(raw.csize) || raw.csize < 0) {
                fail(`csize:${label}`)
                continue
            }
            if (raw.method !== ZIP_METHOD_STORE && raw.method !== ZIP_METHOD_DEFLATE) {
                fail(`method:${label}`)
                continue
            }
            if (raw.method === ZIP_METHOD_STORE && raw.csize !== raw.size) {
                fail(`store-size:${label}`)
                continue
            }
            if (raw.offset + raw.csize > archiveSizes.get(raw.archive)) {
                fail(`range:${label}`)
                continue
            }
            files.push({
                path: raw.path,
                size: raw.size,
                sha256: raw.sha256.toLowerCase(),
                archive: raw.archive,
                offset: raw.offset,
                csize: raw.csize,
                method: raw.method,
            })
            totalSize += raw.size
        }
    }

    if (input.fileCount !== files.length) fail('file-count')
    if (input.totalSize !== totalSize) fail('total-size')

    if (errors.length > 0) return {ok: false, errors}
    return {
        ok: true,
        manifest: {
            schema: FILES_MANIFEST_SCHEMA,
            version: input.version,
            platform,
            arch,
            generatedAt: typeof input.generatedAt === 'string' ? input.generatedAt : '',
            totalSize,
            fileCount: files.length,
            archives,
            files,
            ...(releaseTag ? {releaseTag} : {}),
            ...(baseVersion ? {baseVersion} : {}),
        },
    }
}

async function sha256File(filePath) {
    const hash = crypto.createHash('sha256')
    const stream = fs.createReadStream(filePath, {highWaterMark: IO_CHUNK_BYTES})
    for await (const chunk of stream) hash.update(chunk)
    return hash.digest('hex')
}

/** 本地 I/O 并发度：按 CPU 核数取 4-8，扫描/校验/解压大量文件时并行利用磁盘队列。 */
function defaultIoConcurrency() {
    const cpus = typeof os.availableParallelism === 'function' ? os.availableParallelism() : 4
    return Math.max(4, Math.min(8, Number.isFinite(cpus) ? cpus : 4))
}

function resolveIoConcurrency(value) {
    const n = Number(value)
    if (Number.isInteger(n) && n >= 1) return Math.min(8, n)
    return defaultIoConcurrency()
}

/**
 * 扫描本机安装目录里"新清单需要的文件"，判断哪些已一致。
 *
 * 缓存键为相对路径，仅在 size + mtimeMs 都没变时复用 sha256（mtime 是浮点毫秒，
 * JSON 往返后仍是同一数值）。返回的 `cache` 只包含本次命中的条目，调用方可整体
 * 覆盖旧缓存（自动剪掉新清单里不存在的旧路径）。
 */
async function scanInstallFiles({installRoot, manifest, hashCache, concurrency} = {}) {
    if (!manifest || !Array.isArray(manifest.files)) throw new Error('manifest-required')
    const rootAbs = path.resolve(String(installRoot || ''))
    const previous = hashCache instanceof Map ? hashCache : new Map()
    // 有界并发扫描：lstat + sha256 是 I/O 密集操作，多个文件并行读明显快于逐文件串行；
    // runWithConcurrency 保持结果顺序，下面按原顺序重建 Map，输出与串行实现一致。
    const scanned = await runWithConcurrency(
        manifest.files,
        resolveIoConcurrency(concurrency),
        async (entry) => {
            const abs = resolveUnder(rootAbs, entry.path)
            let stat
            try {
                // lstat 不跟随符号链接/junction：链接可能指向安装目录之外，
                // 不能把"链接目标内容一致"误判成本地文件已一致。
                stat = await fsp.lstat(abs)
            } catch {
                return {path: entry.path, status: {exists: false, same: false}, cache: null}
            }
            if (stat.isSymbolicLink() || !stat.isFile() || stat.size !== entry.size) {
                return {
                    path: entry.path,
                    status: {
                        exists: stat.isFile() && !stat.isSymbolicLink(),
                        same: false,
                        size: stat.size,
                        mtimeMs: stat.mtimeMs,
                    },
                    cache: null,
                }
            }
            const cached = previous.get(entry.path)
            let sha = ''
            if (
                cached &&
                cached.size === stat.size &&
                cached.mtimeMs === stat.mtimeMs &&
                isSha256Hex(cached.sha256)
            ) {
                sha = cached.sha256.toLowerCase()
            } else {
                try {
                    sha = await sha256File(abs)
                } catch {
                    // 读不了（占用/权限）就保守地当成需要重新下载
                    return {
                        path: entry.path,
                        status: {exists: true, same: false, size: stat.size, mtimeMs: stat.mtimeMs},
                        cache: null,
                    }
                }
            }
            return {
                path: entry.path,
                status: {
                    exists: true,
                    same: sha === entry.sha256,
                    size: stat.size,
                    mtimeMs: stat.mtimeMs,
                    sha256: sha,
                },
                cache: {size: stat.size, mtimeMs: stat.mtimeMs, sha256: sha},
            }
        },
    )
    const status = new Map()
    const cache = new Map()
    for (const item of scanned) {
        status.set(item.path, item.status)
        if (item.cache) cache.set(item.path, item.cache)
    }
    return {status, cache}
}

/** 把环境变量/配置里的阈值规整到 [0,1]；非法值回退 70%。 */
function normalizeMaxRatio(value) {
    if (value === undefined || value === null || value === '') return DEFAULT_MAX_RATIO
    const n = Number(value)
    if (!Number.isFinite(n) || n < 0 || n > 1) return DEFAULT_MAX_RATIO
    return n
}

/**
 * 计算增量计划。
 *
 * - 需要下载的文件 = 本地缺失、大小不同或 sha256 不同的条目；
 * - 需要删除的文件 = 上一版本安装基线里存在、但新清单里没有的条目；
 * - 回退全量的条件（任一命中）：
 *   1. 没有安装基线（无法可靠判断该删什么）→ `no-baseline`；
 *   2. 需下载未压缩字节 / 新版本总字节 > maxRatio（默认 70%）→ `ratio`；
 *   3. 已知完整安装包大小时，需下载的压缩字节 ≥ 安装包大小 → `compressed-larger`。
 */
function computeIncrementalPlan({manifest, status, baselinePaths, maxRatio, installerSize} = {}) {
    if (!manifest || !Array.isArray(manifest.files)) throw new Error('manifest-required')
    const lookup = status instanceof Map ? status : new Map()
    const manifestPaths = new Set(manifest.files.map((f) => f.path))
    const download = manifest.files.filter((f) => {
        const s = lookup.get(f.path)
        return !(s && s.same === true)
    })
    const hasBaseline = Array.isArray(baselinePaths)
    const deleteSet = new Set()
    if (hasBaseline) {
        for (const p of baselinePaths) {
            if (isSafeRelativePath(p) && !manifestPaths.has(p)) deleteSet.add(p)
        }
    }
    const deleteList = [...deleteSet].sort()

    let downloadBytes = 0
    let downloadCompressed = 0
    for (const f of download) {
        downloadBytes += f.size
        downloadCompressed += f.csize
    }
    const totalBytes = manifest.totalSize
    const ratio = totalBytes > 0 ? downloadBytes / totalBytes : 1
    const limit = normalizeMaxRatio(maxRatio)
    const fullSize = Number.isFinite(Number(installerSize)) ? Number(installerSize) : 0

    let fallbackReason = ''
    if (!hasBaseline) fallbackReason = 'no-baseline'
    else if (ratio > limit) fallbackReason = 'ratio'
    else if (fullSize > 0 && downloadCompressed >= fullSize) fallbackReason = 'compressed-larger'

    return {
        mode: fallbackReason ? 'full' : 'incremental',
        fallbackReason,
        download,
        deleteList,
        downloadBytes,
        downloadCompressed,
        totalBytes,
        ratio,
    }
}

/**
 * 把待下载条目按归档合并成 HTTP Range 区间。
 *
 * 同一归档内相邻条目间距 ≤ maxGap 时合并成一次请求；某个合并区间覆盖了归档
 * 体积的 70% 以上时直接扩成整个归档（少一次边界计算，也让 CDN 走整文件缓存）。
 */
function planRangeDownloads({
                                manifest,
                                files,
                                maxGap = DEFAULT_RANGE_GAP,
                                wholeArchiveRatio = DEFAULT_WHOLE_ARCHIVE_RATIO,
                            } = {}) {
    if (!manifest || !Array.isArray(manifest.archives) || !Array.isArray(manifest.files)) {
        throw new Error('manifest-required')
    }
    const targets = Array.isArray(files) ? files : manifest.files
    const archiveMap = new Map(manifest.archives.map((a) => [a.name, a.size]))
    const byArchive = new Map()
    for (const entry of targets) {
        if (!entry || typeof entry.path !== 'string') throw new Error('entry-invalid')
        if (!archiveMap.has(entry.archive)) throw new Error(`unknown-archive:${entry.archive}`)
        if (!Number.isInteger(entry.offset) || !Number.isInteger(entry.csize) || entry.offset < 0 || entry.csize < 0) {
            throw new Error(`entry-invalid:${entry.path}`)
        }
        if (entry.offset + entry.csize > archiveMap.get(entry.archive)) {
            throw new Error(`range-out-of-bounds:${entry.path}`)
        }
        if (entry.csize === 0) continue // 空文件没有压缩数据可拉（本地直接建空文件）
        let list = byArchive.get(entry.archive)
        if (!list) {
            list = []
            byArchive.set(entry.archive, list)
        }
        list.push(entry)
    }

    const ranges = []
    let totalBytes = 0
    for (const archive of manifest.archives) {
        const list = byArchive.get(archive.name)
        if (!list || list.length === 0) continue
        list.sort((a, b) => a.offset - b.offset)
        const merged = []
        for (const entry of list) {
            const start = entry.offset
            const end = entry.offset + entry.csize - 1
            const last = merged[merged.length - 1]
            if (last && start - (last.end + 1) <= maxGap) {
                last.end = Math.max(last.end, end)
                last.entries.push(entry)
            } else {
                merged.push({archive: archive.name, start, end, entries: [entry]})
            }
        }
        for (const group of merged) {
            const span = group.end - group.start + 1
            if (span / archive.size > wholeArchiveRatio) {
                group.start = 0
                group.end = archive.size - 1
            }
            group.length = group.end - group.start + 1
            totalBytes += group.length
            ranges.push(group)
        }
    }
    return {ranges, totalBytes}
}

/**
 * 有界并发执行池：最多 `concurrency` 个任务同时运行，返回结果与输入顺序一致。
 * 首个任务失败后不再调度新任务，等所有在飞任务结束后抛出第一个错误（fail-closed，不吞错）。
 */
async function runWithConcurrency(items, concurrency, worker) {
    const list = Array.isArray(items) ? items : []
    const limit = Math.max(1, Math.min(8, Number.isInteger(concurrency) ? concurrency : 1))
    const results = new Array(list.length)
    let next = 0
    let firstError = null
    const runOne = async () => {
        for (; ;) {
            if (firstError) return
            const index = next
            next += 1
            if (index >= list.length) return
            try {
                results[index] = await worker(list[index], index)
            } catch (err) {
                if (!firstError) firstError = err
                return
            }
        }
    }
    const workers = []
    for (let i = 0; i < Math.min(limit, list.length); i += 1) workers.push(runOne())
    await Promise.all(workers)
    if (firstError) throw firstError
    return results
}

// Windows 上 rename 覆盖已存在文件（尤其 app.asar、安装包这类大文件）时，Defender 实时扫描、
// 搜索索引或尚未释放的旧句柄会短暂拦住操作，表现为 EPERM/EBUSY/EACCES。这类锁通常在一两秒内
// 释放，按退避序列重试即可，不应把整次更新直接判失败。
const RETRYABLE_RENAME_CODES = new Set(['EPERM', 'EBUSY', 'EACCES'])
// 与 Go 更新器 fsRetryDelays 保持同一序列（合计约 14.5 秒），覆盖杀软/索引短暂持锁。
const DEFAULT_RENAME_RETRY_DELAYS_MS = [100, 200, 400, 800, 1000, 1500, 2000, 2000, 2000, 2000, 2000]

function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms))
}

function isTransientFsError(err) {
    return RETRYABLE_RENAME_CODES.has(err && err.code)
}

/**
 * 原子替换文件：占用类错误（EPERM/EBUSY/EACCES）按退避序列重试。
 * `retryDelaysMs` 可覆盖等待序列（测试用；空数组表示不重试）。
 */
async function renameWithRetry(from, to, options = {}) {
    const delays = Array.isArray(options.retryDelaysMs)
        ? options.retryDelaysMs
        : DEFAULT_RENAME_RETRY_DELAYS_MS
    for (let attempt = 0; ; attempt += 1) {
        try {
            await fsp.rename(from, to)
            return
        } catch (err) {
            if (!isTransientFsError(err) || attempt >= delays.length) throw err
            await sleep(Math.max(0, Number(delays[attempt]) || 0))
        }
    }
}

/** Range 缓存的内容指纹文件：与 `.bin` 同目录，完整区间写完后原子落盘。 */
function rangeCacheMetaPath(rangePath) {
    return `${rangePath}.meta.json`
}

/** 为写满的 Range 缓存写一份 `{schema,length,sha256}` 指纹（tmp + rename）。 */
async function writeRangeCacheMeta(rangePath, length, knownSha256) {
    if (!Number.isInteger(length) || length < 0) throw new Error('range-invalid')
    // 调用方已在写入时算过摘要就复用，避免对同一段文件再次整段读盘；缺失时回退重算。
    const sha256 = isSha256Hex(knownSha256) ? String(knownSha256).toLowerCase() : await sha256File(rangePath)
    const meta = {schema: 1, length, sha256}
    const metaPath = rangeCacheMetaPath(rangePath)
    await fsp.mkdir(path.dirname(metaPath), {recursive: true})
    const tmpPath = `${metaPath}.tmp-${process.pid}-${Date.now()}`
    await fsp.writeFile(tmpPath, JSON.stringify(meta), 'utf8')
    await renameWithRetry(tmpPath, metaPath)
    return meta
}

/**
 * 已写满的 Range 缓存是否可信：大小一致 + 指纹文件合法 + 重新计算的 sha256 与指纹一致。
 * 缺指纹的旧缓存、被截断或内容被改写的缓存一律返回 false，由调用方丢弃重下。
 */
async function isRangeCacheValid(rangePath, length) {
    try {
        const st = await fsp.stat(rangePath)
        if (!st.isFile() || st.size !== length) return false
        const meta = JSON.parse(await fsp.readFile(rangeCacheMetaPath(rangePath), 'utf8'))
        if (!meta || meta.schema !== 1 || meta.length !== length || !isSha256Hex(meta.sha256)) return false
        return (await sha256File(rangePath)) === String(meta.sha256).toLowerCase()
    } catch {
        return false
    }
}

/**
 * 从已落盘的归档区间文件里解出单个条目并落 staging：
 * 读 `[sourceOffset, sourceOffset+csize)` →（deflate 时 inflateRaw）→ 计 sha256/字节数 →
 * 写临时文件 → 校验 size + sha256 → 原子 rename 到 destPath。失败清理临时文件并抛错。
 */
async function extractZipEntry(input = {}) {
    const {
        sourceFile,
        sourceOffset,
        csize,
        method,
        expectedSize,
        expectedSha256,
        destPath,
        tmpPath,
        retryDelaysMs,
    } = input
    if (typeof sourceFile !== 'string' || typeof destPath !== 'string') throw new Error('bad-extract-input')
    if (!Number.isInteger(sourceOffset) || sourceOffset < 0) throw new Error('bad-source-offset')
    if (!Number.isInteger(csize) || csize < 0) throw new Error('bad-csize')
    if (!Number.isInteger(expectedSize) || expectedSize < 0) throw new Error('bad-expected-size')
    if (!isSha256Hex(expectedSha256)) throw new Error('bad-expected-sha256')
    if (method !== ZIP_METHOD_STORE && method !== ZIP_METHOD_DEFLATE) throw new Error('bad-method')
    const expectedHash = expectedSha256.toLowerCase()
    // 临时文件必须本次调用唯一（进程号 + 时间戳 + 随机）：固定的 `${destPath}.part`
    // 在残留/并发、或上次遗留句柄仍被占用时，rename 源或目标会因占用失败。
    const workTmp = typeof tmpPath === 'string' && tmpPath
        ? tmpPath
        : `${destPath}.part-${process.pid}-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`
    const sourceStat = await fsp.stat(sourceFile)
    if (sourceOffset + csize > sourceStat.size) throw new Error('range-out-of-bounds')
    await fsp.mkdir(path.dirname(destPath), {recursive: true})

    const hash = crypto.createHash('sha256')
    let bytes = 0
    try {
        if (csize === 0) {
            if (method !== ZIP_METHOD_STORE || expectedSize !== 0) throw new Error('empty-entry-invalid')
            await fsp.writeFile(workTmp, Buffer.alloc(0))
        } else {
            const meter = new Transform({
                transform(chunk, _enc, cb) {
                    bytes += chunk.length
                    if (bytes > expectedSize) {
                        cb(new Error('size-mismatch'))
                        return
                    }
                    hash.update(chunk)
                    cb(null, chunk)
                },
            })
            const reader = fs.createReadStream(sourceFile, {
                start: sourceOffset,
                end: sourceOffset + csize - 1,
                highWaterMark: IO_CHUNK_BYTES,
            })
            const writer = fs.createWriteStream(workTmp, {highWaterMark: IO_CHUNK_BYTES})
            if (method === ZIP_METHOD_DEFLATE) {
                await pipeline(reader, zlib.createInflateRaw({chunkSize: 256 * 1024}), meter, writer)
            } else {
                await pipeline(reader, meter, writer)
            }
        }
        // 流式解压/复制时已经累计过 sha256：直接取摘要，不再把整个临时文件重读一遍。
        const actual = hash.digest('hex')
        if (bytes !== expectedSize) throw new Error('size-mismatch')
        if (actual !== expectedHash) throw new Error('sha256-mismatch')
        await renameWithRetry(workTmp, destPath, {retryDelaysMs})
        return {bytes, sha256: actual}
    } catch (err) {
        await fsp.rm(workTmp, {force: true}).catch(() => {
        })
        // zlib 解压错误（截断/头损坏/非法块）统一归类，调用方据此清理坏缓存并提示重试。
        const message = String((err && err.message) || err || '')
        const zlibCode = String((err && err.code) || '')
        if (
            /^Z_/.test(zlibCode) ||
            /unexpected end of file|incorrect header check|invalid stored block|invalid distance|invalid code|too many length or distance symbols|invalid block type|incorrect data check/.test(message)
        ) {
            throw new Error(`decompress-failed: ${message}`)
        }
        throw err
    }
}

/** 过滤出 staging 里已存在且 size+sha256 都正确的文件（断点续更时跳过重复下载）。 */
async function filterStagedFiles({stagingDir, files, concurrency} = {}) {
    const list = Array.isArray(files) ? files : []
    const checked = await runWithConcurrency(list, resolveIoConcurrency(concurrency), async (file) => {
        let ok = false
        try {
            const abs = resolveUnder(stagingDir, file.path)
            const stat = await fsp.stat(abs)
            if (stat.isFile() && stat.size === file.size) {
                ok = (await sha256File(abs)) === file.sha256
            }
        } catch {
            ok = false
        }
        return {file, ok}
    })
    const remaining = []
    const staged = []
    for (const item of checked) {
        if (item.ok) staged.push(item.file)
        else remaining.push(item.file)
    }
    return {remaining, staged}
}

/** 逐文件核对 staging：缺文件、尺寸不符或 sha256 不符都抛错（有界并发，首错即停）。 */
async function verifyStagedFiles({stagingDir, files, concurrency} = {}) {
    const list = Array.isArray(files) ? files : []
    await runWithConcurrency(list, resolveIoConcurrency(concurrency), async (file) => {
        const abs = resolveUnder(stagingDir, file.path)
        const stat = await fsp.stat(abs).catch(() => null)
        if (!stat || !stat.isFile()) throw new Error(`staged-missing:${file.path}`)
        if (stat.size !== file.size) throw new Error(`staged-size:${file.path}`)
        if ((await sha256File(abs)) !== file.sha256) throw new Error(`staged-sha256:${file.path}`)
    })
    return true
}

function installedFilesPath(updateRootDir) {
    return path.join(String(updateRootDir), INSTALLED_FILES_NAME)
}

/** 基线生成时排除安装器自己维护的文件，避免把卸载器/更新配置当成"旧版本文件"删掉。 */
function isBaselineExcluded(relPath) {
    const base = relPath.split('/').pop() || ''
    if (base === '.DS_Store' || base === 'Thumbs.db' || base === 'desktop.ini') return true
    if (!relPath.includes('/') && /^Uninstall.*\.exe$/i.test(relPath)) return true
    if (relPath === 'resources/app-update.yml') return true
    if (relPath === 'resources/install-files.json') return true
    return false
}

/** 递归列出安装目录里所有普通文件（相对路径 `/` 分隔，排除基线忽略项，跳过符号链接）。 */
async function listInstallFiles(installRoot) {
    const out = []

    async function walk(dir, relDir) {
        const entries = await fsp.readdir(dir, {withFileTypes: true})
        entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0))
        for (const entry of entries) {
            if (entry.isSymbolicLink()) continue
            const rel = relDir ? `${relDir}/${entry.name}` : entry.name
            const abs = path.join(dir, entry.name)
            if (entry.isDirectory()) {
                await walk(abs, rel)
            } else if (entry.isFile()) {
                if (!isBaselineExcluded(rel) && isSafeRelativePath(rel)) out.push(rel)
            }
        }
    }

    await walk(path.resolve(String(installRoot || '')), '')
    out.sort()
    return out
}

/** 安装根目录归一化（Windows 下大小写不敏感），只用于比较，不用于拼接路径。 */
function normalizeInstallRoot(installRoot) {
    const resolved = path.resolve(String(installRoot || ''))
    return process.platform === 'win32' ? resolved.toLowerCase() : resolved
}

/**
 * 读取 userData/updates/installed-files.json；缺失或非法都返回 null。
 *
 * `owned` 为 true 只表示这份文件清单是由 `chiron-updater` 按**已验签的发布清单**
 * （apply.json 的 allFiles）写入的，可以作为下一轮增量更新的删除依据。
 * 旧文档缺 `owned` / `installRoot` 字段 → 一律按不可信的扫描结果处理（owned=false）。
 */
async function readInstalledBaseline(baselinePath) {
    try {
        const raw = await fsp.readFile(baselinePath, 'utf8')
        const parsed = JSON.parse(raw)
        if (!parsed || typeof parsed !== 'object') return null
        if (typeof parsed.version !== 'string' || !isSafeVersionSegment(parsed.version)) return null
        if (!Array.isArray(parsed.files)) return null
        if (!parsed.files.every(isSafeRelativePath)) return null
        if (parsed.installRoot !== undefined && typeof parsed.installRoot !== 'string') return null
        return {
            version: parsed.version,
            installRoot: typeof parsed.installRoot === 'string' ? parsed.installRoot : '',
            owned: parsed.owned === true,
            files: [...new Set(parsed.files)].sort(),
        }
    } catch {
        return null
    }
}

/**
 * 保证"当前安装版本的文件基线"存在且与运行版本、安装目录一致：
 *   - 文件存在、版本号与安装根目录都匹配且结构合法 → 原样复用（保留其 owned 标记）；
 *   - 否则（首次运行 / 刚用完整安装包升级过 / 安装目录变了）重新扫描安装目录并原子写入，
 *     扫描产物显式标成 `owned: false`。
 *
 * 只有 Go 更新器按签名清单写入的基线才是 `owned: true`；扫描结果只是"本机实际有什么"，
 * 绝不能拿来反推"旧版本不再需要的文件"（会删掉用户文件与运行期产物）。
 * 基线仅在 userData 里，不会污染安装目录。
 */
async function ensureInstalledFilesBaseline({installRoot, baselinePath, version} = {}) {
    if (typeof baselinePath !== 'string' || !baselinePath) throw new Error('baselinePath-required')
    if (!isSafeVersionSegment(version)) throw new Error('version-invalid')
    if (!installRoot || !path.isAbsolute(String(installRoot))) throw new Error('installRoot-invalid')
    const rootAbs = path.resolve(String(installRoot))
    const existing = await readInstalledBaseline(baselinePath)
    if (
        existing &&
        existing.version === version &&
        existing.installRoot &&
        normalizeInstallRoot(existing.installRoot) === normalizeInstallRoot(rootAbs)
    ) {
        return {
            written: false,
            count: existing.files.length,
            files: existing.files,
            owned: existing.owned === true,
        }
    }
    const files = await listInstallFiles(rootAbs)
    const payload = {
        schema: BASELINE_SCHEMA,
        version,
        installRoot: rootAbs,
        owned: false,
        files,
        updatedAt: new Date().toISOString(),
    }
    await fsp.mkdir(path.dirname(baselinePath), {recursive: true})
    const tmpPath = `${baselinePath}.tmp-${process.pid}-${Date.now()}`
    await fsp.writeFile(tmpPath, JSON.stringify(payload), 'utf8')
    await renameWithRetry(tmpPath, baselinePath)
    return {written: true, count: files.length, files, owned: false}
}

/**
 * 原子写入安装基线（installed-files.json）。供"从官方已验签清单恢复 owned 基线"等外部流程使用，
 * 文件列表去重/排序并保持 owned 语义（只有官方清单来源才允许 owned=true）。
 */
async function writeInstalledBaseline({baselinePath, installRoot, version, owned, files} = {}) {
    if (typeof baselinePath !== 'string' || !baselinePath) throw new Error('baselinePath-required')
    if (!isSafeVersionSegment(version)) throw new Error('version-invalid')
    if (!installRoot || !path.isAbsolute(String(installRoot))) throw new Error('installRoot-invalid')
    const list = [...new Set((Array.isArray(files) ? files : []).filter(isSafeRelativePath))].filter(
        (rel) => !isBaselineExcluded(rel),
    ).sort()
    const payload = {
        schema: BASELINE_SCHEMA,
        version,
        installRoot: path.resolve(String(installRoot)),
        owned: owned === true,
        files: list,
        updatedAt: new Date().toISOString(),
    }
    await writeFileAtomic(baselinePath, JSON.stringify(payload))
    return payload
}

/**
 * 组装交给 `chiron-updater.exe` 的执行计划（apply.json）。只做字段归一化与路径校验；
 * 不落盘，调用方用 `writeApplyPlan` 原子写入。
 */
function buildApplyPlan(input = {}) {
    const {
        version,
        pid,
        installRoot,
        updateRootDir,
        launchExe,
        launchArgs,
        files,
        deleteList,
        allFiles,
    } = input
    if (!isSafeVersionSegment(version)) throw new Error('version-invalid')
    if (!installRoot || !path.isAbsolute(String(installRoot))) throw new Error('installRoot-invalid')
    if (!updateRootDir || !path.isAbsolute(String(updateRootDir))) throw new Error('updateRootDir-invalid')
    if (!Array.isArray(files)) throw new Error('files-invalid')
    if (!Array.isArray(deleteList)) throw new Error('deleteList-invalid')
    if (!Array.isArray(allFiles)) throw new Error('allFiles-invalid')

    const cleanFiles = files.map((f) => {
        if (!f || !isSafeRelativePath(f.path)) throw new Error(`unsafe-file-path:${f && f.path}`)
        if (!Number.isInteger(f.size) || f.size < 0) throw new Error(`bad-file-size:${f.path}`)
        if (!isSha256Hex(f.sha256)) throw new Error(`bad-file-sha256:${f.path}`)
        return {path: f.path, size: f.size, sha256: f.sha256.toLowerCase()}
    })
    const fileSet = new Set(cleanFiles.map((f) => f.path))
    if (fileSet.size !== cleanFiles.length) throw new Error('duplicate-file-path')
    const cleanDelete = []
    const deleteSeen = new Set()
    for (const rel of deleteList) {
        if (!isSafeRelativePath(rel)) throw new Error(`unsafe-delete-path:${rel}`)
        if (fileSet.has(rel) || deleteSeen.has(rel)) continue
        // 安装器自身维护的文件（app-update.yml / install-files.json / 卸载器）不属于旧版本文件，
        // 即使它们出现在旧基线里也不能交给 updater 删除。
        if (isBaselineExcluded(rel)) continue
        deleteSeen.add(rel)
        cleanDelete.push(rel)
    }
    const cleanAll = []
    const allSeen = new Set()
    for (const rel of allFiles) {
        if (!isSafeRelativePath(rel)) throw new Error(`unsafe-all-files-path:${rel}`)
        if (allSeen.has(rel)) continue
        allSeen.add(rel)
        cleanAll.push(rel)
    }
    // 重启参数：保留旧进程的启动参数（如 --dev / 模式开关），过滤非法项并限制数量与长度。
    const cleanArgs = []
    if (Array.isArray(launchArgs)) {
        for (const arg of launchArgs) {
            if (typeof arg !== 'string' || arg.length === 0 || arg.length > 4096) continue
            if (arg.includes('\0')) continue
            if (cleanArgs.length >= 64) break
            cleanArgs.push(arg)
        }
    }
    const versionDir = path.join(String(updateRootDir), version)
    const rootAbs = path.resolve(String(installRoot))
    return {
        version,
        pid: Number.isInteger(pid) && pid > 0 ? pid : 0,
        installRoot: rootAbs,
        stagingDir: path.join(versionDir, 'staging'),
        workDir: path.join(versionDir, 'work'),
        backupDir: path.join(versionDir, 'backup'),
        resultPath: path.join(versionDir, 'result.json'),
        baselinePath: installedFilesPath(updateRootDir),
        logPath: path.join(versionDir, 'updater.log'),
        applyPath: path.join(versionDir, 'apply.json'),
        launchExe: path.resolve(String(launchExe || path.join(rootAbs, 'Chiron.exe'))),
        launchArgs: cleanArgs,
        files: cleanFiles,
        delete: cleanDelete,
        allFiles: cleanAll,
    }
}

/**
 * 原子写文件：写到同目录唯一临时文件再 rename 覆盖（renameWithRetry 处理 Windows 占用）。
 * 多个并发写同一目标时临时文件名互不相同，不会互相截断或争抢 rename。
 */
async function writeFileAtomic(destPath, data) {
    if (typeof destPath !== 'string' || !destPath) throw new Error('dest-required')
    await fsp.mkdir(path.dirname(destPath), {recursive: true})
    const tmpPath = `${destPath}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`
    try {
        await fsp.writeFile(tmpPath, data)
        await renameWithRetry(tmpPath, destPath)
    } catch (err) {
        await fsp.rm(tmpPath, {force: true}).catch(() => {
        })
        throw err
    }
    return destPath
}

async function writeApplyPlan(plan) {
    if (!plan || typeof plan.applyPath !== 'string') throw new Error('plan-invalid')
    await writeFileAtomic(plan.applyPath, JSON.stringify(plan))
    return plan.applyPath
}

/**
 * 清扫更新根目录下不属于 `keepVersions` 的旧版本目录（updates/<version>/...）。
 * 只删名字同时满足 isSafeVersionSegment + isValidVersionString 的**子目录**；
 * 顶层文件（state.json / installed-files.json / hash-cache.json）与未知目录一律不动。
 * 删除失败的目录（仍被占用）忽略，等下次启动再清。
 *
 * `options.minAgeMs`（默认 0）：目录树里最近还有写入（文件/目录 mtime 距今小于该值）的目录本轮跳过，
 * 避免和刚中断/正在续传的下载任务争抢文件。正在运行的更新器（updates/updater.lock 的 pid 仍存活）
 * 使用的版本目录无论新旧都跳过。
 */
async function pruneStaleUpdateDirs(updateRootDir, keepVersions = [], options = {}) {
    if (typeof updateRootDir !== 'string' || !updateRootDir) return []
    const keep = new Set(
        (Array.isArray(keepVersions) ? keepVersions : []).filter(
            (v) => isSafeVersionSegment(v) && isValidVersionString(v),
        ),
    )
    const minAgeMs = Number.isFinite(options.minAgeMs) && options.minAgeMs > 0 ? options.minAgeMs : 0
    let activeUpdaterVersion = ''
    try {
        const lock = JSON.parse(await fsp.readFile(path.join(updateRootDir, 'updater.lock'), 'utf8'))
        const pid = Number(lock?.pid)
        if (Number.isInteger(pid) && pid > 0 && pid !== process.pid) {
            let alive = false
            try {
                process.kill(pid, 0)
                alive = true
            } catch (err) {
                alive = err?.code === 'EPERM'
            }
            if (alive && typeof lock?.version === 'string') activeUpdaterVersion = lock.version
        }
    } catch {
        // 没有 lock 文件：没有正在应用的更新器
    }
    let entries
    try {
        entries = await fsp.readdir(updateRootDir, {withFileTypes: true})
    } catch {
        return []
    }
    const removed = []
    for (const entry of entries) {
        if (!entry.isDirectory()) continue
        if (!isSafeVersionSegment(entry.name) || !isValidVersionString(entry.name)) continue
        if (keep.has(entry.name)) continue
        if (activeUpdaterVersion && entry.name === activeUpdaterVersion) continue
        const dirAbs = path.join(updateRootDir, entry.name)
        if (minAgeMs > 0 && Date.now() - (await latestMtimeMs(dirAbs)) < minAgeMs) continue
        try {
            await fsp.rm(dirAbs, {recursive: true, force: true})
            removed.push(entry.name)
        } catch {
            // 占用/权限：本次跳过，下次启动再试
        }
    }
    return removed
}

/** 目录树里最新的 mtime（含目录与文件）；都读不到返回 0。 */
async function latestMtimeMs(root) {
    let latest = 0
    const stack = [root]
    while (stack.length) {
        const current = stack.pop()
        const st = await fsp.stat(current).catch(() => null)
        if (!st) continue
        if (st.mtimeMs > latest) latest = st.mtimeMs
        if (!st.isDirectory()) continue
        const items = await fsp.readdir(current, {withFileTypes: true}).catch(() => [])
        for (const item of items) {
            if (item.isSymbolicLink()) continue
            stack.push(path.join(current, item.name))
        }
    }
    return latest
}

function versionDirFor(updateRootDir, version) {
    if (!isSafeVersionSegment(version)) throw new Error('version-invalid')
    return path.join(String(updateRootDir), version)
}

/**
 * 读取 updater 留下的终态结果：优先 result.json；缺失或损坏时用 updater.log 末尾的
 * OK/FAILED 行兜底（updater 在写结果前被杀）。返回 null 表示没有任何终态记录。
 */
async function readUpdaterOutcome(versionDir) {
    if (typeof versionDir !== 'string' || !versionDir) return null
    try {
        const parsed = JSON.parse(await fsp.readFile(path.join(versionDir, 'result.json'), 'utf8'))
        if (parsed && typeof parsed === 'object') {
            return {
                source: 'result.json',
                ok: parsed.ok === true,
                version: typeof parsed.version === 'string' ? parsed.version : '',
                error: typeof parsed.error === 'string' ? parsed.error : '',
                rolledBack: parsed.rolledBack === true,
                baselineError: typeof parsed.baselineError === 'string' ? parsed.baselineError : '',
                relaunchError: typeof parsed.relaunchError === 'string' ? parsed.relaunchError : '',
                updatedAt: typeof parsed.updatedAt === 'string' ? parsed.updatedAt : '',
            }
        }
    } catch {
        // result.json 不存在或损坏，继续尝试日志
    }
    try {
        const log = await fsp.readFile(path.join(versionDir, 'updater.log'), 'utf8')
        const lines = log.split(/\r?\n/).filter((line) => line.trim())
        for (let i = lines.length - 1; i >= 0; i -= 1) {
            const line = lines[i]
            if (/\bFAILED\b/.test(line) && !/\bWARN\b/.test(line)) {
                const errMatch = /\berror=(.*)$/.exec(line)
                return {
                    source: 'updater.log',
                    ok: false,
                    version: '',
                    error: errMatch ? errMatch[1] : line,
                    rolledBack: /rolledBack=true/.test(line),
                    baselineError: '',
                    relaunchError: '',
                    updatedAt: '',
                }
            }
            if (/\bOK version=/.test(line)) {
                const versionMatch = /\bOK version=(\S+)/.exec(line)
                return {
                    source: 'updater.log',
                    ok: true,
                    version: versionMatch ? versionMatch[1] : '',
                    error: '',
                    rolledBack: false,
                    baselineError: '',
                    relaunchError: '',
                    updatedAt: '',
                }
            }
        }
    } catch {
        // 没有日志
    }
    return null
}

module.exports = {
    FILES_MANIFEST_NAME,
    FILES_SIGNATURE_NAME,
    FILES_MANIFEST_SCHEMA,
    ZIP_METHOD_STORE,
    ZIP_METHOD_DEFLATE,
    DEFAULT_MAX_RATIO,
    DEFAULT_RANGE_GAP,
    DEFAULT_WHOLE_ARCHIVE_RATIO,
    DEFAULT_RENAME_RETRY_DELAYS_MS,
    INSTALLED_FILES_NAME,
    isSafeRelativePath,
    isSafeVersionSegment,
    isValidVersionString,
    isSha256Hex,
    isSafeArchiveName,
    filesManifestUrlForTag,
    decodeSignatureBase64,
    resolveUnder,
    validateFilesManifest,
    sha256File,
    scanInstallFiles,
    normalizeMaxRatio,
    computeIncrementalPlan,
    planRangeDownloads,
    runWithConcurrency,
    renameWithRetry,
    isTransientFsError,
    rangeCacheMetaPath,
    writeRangeCacheMeta,
    isRangeCacheValid,
    extractZipEntry,
    filterStagedFiles,
    verifyStagedFiles,
    installedFilesPath,
    isBaselineExcluded,
    listInstallFiles,
    readInstalledBaseline,
    ensureInstalledFilesBaseline,
    writeInstalledBaseline,
    buildApplyPlan,
    writeApplyPlan,
    writeFileAtomic,
    pruneStaleUpdateDirs,
    versionDirFor,
    readUpdaterOutcome,
}
