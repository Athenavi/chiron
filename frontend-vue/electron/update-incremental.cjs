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
        },
    }
}

async function sha256File(filePath) {
    const hash = crypto.createHash('sha256')
    const stream = fs.createReadStream(filePath)
    for await (const chunk of stream) hash.update(chunk)
    return hash.digest('hex')
}

/**
 * 扫描本机安装目录里"新清单需要的文件"，判断哪些已一致。
 *
 * 缓存键为相对路径，仅在 size + mtimeMs 都没变时复用 sha256（mtime 是浮点毫秒，
 * JSON 往返后仍是同一数值）。返回的 `cache` 只包含本次命中的条目，调用方可整体
 * 覆盖旧缓存（自动剪掉新清单里不存在的旧路径）。
 */
async function scanInstallFiles({installRoot, manifest, hashCache} = {}) {
    const status = new Map()
    const cache = new Map()
    if (!manifest || !Array.isArray(manifest.files)) throw new Error('manifest-required')
    const rootAbs = path.resolve(String(installRoot || ''))
    const previous = hashCache instanceof Map ? hashCache : new Map()
    for (const entry of manifest.files) {
        const abs = resolveUnder(rootAbs, entry.path)
        let stat
        try {
            stat = await fsp.stat(abs)
        } catch {
            status.set(entry.path, {exists: false, same: false})
            continue
        }
        if (!stat.isFile() || stat.size !== entry.size) {
            status.set(entry.path, {exists: stat.isFile(), same: false, size: stat.size, mtimeMs: stat.mtimeMs})
            continue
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
                status.set(entry.path, {exists: true, same: false, size: stat.size, mtimeMs: stat.mtimeMs})
                continue
            }
        }
        cache.set(entry.path, {size: stat.size, mtimeMs: stat.mtimeMs, sha256: sha})
        status.set(entry.path, {
            exists: true,
            same: sha === entry.sha256,
            size: stat.size,
            mtimeMs: stat.mtimeMs,
            sha256: sha,
        })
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
    } = input
    if (typeof sourceFile !== 'string' || typeof destPath !== 'string') throw new Error('bad-extract-input')
    if (!Number.isInteger(sourceOffset) || sourceOffset < 0) throw new Error('bad-source-offset')
    if (!Number.isInteger(csize) || csize < 0) throw new Error('bad-csize')
    if (!Number.isInteger(expectedSize) || expectedSize < 0) throw new Error('bad-expected-size')
    if (!isSha256Hex(expectedSha256)) throw new Error('bad-expected-sha256')
    if (method !== ZIP_METHOD_STORE && method !== ZIP_METHOD_DEFLATE) throw new Error('bad-method')
    const expectedHash = expectedSha256.toLowerCase()
    const workTmp = tmpPath || `${destPath}.part`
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
            })
            const writer = fs.createWriteStream(workTmp)
            if (method === ZIP_METHOD_DEFLATE) {
                await pipeline(reader, zlib.createInflateRaw(), meter, writer)
            } else {
                await pipeline(reader, meter, writer)
            }
        }
        const actual = await sha256File(workTmp)
        if (bytes !== expectedSize && csize !== 0) throw new Error('size-mismatch')
        if (actual !== expectedHash) throw new Error('sha256-mismatch')
        await fsp.rename(workTmp, destPath)
        return {bytes, sha256: actual}
    } catch (err) {
        await fsp.rm(workTmp, {force: true}).catch(() => {
        })
        throw err
    }
}

/** 过滤出 staging 里已存在且 size+sha256 都正确的文件（断点续更时跳过重复下载）。 */
async function filterStagedFiles({stagingDir, files} = {}) {
    const remaining = []
    const staged = []
    for (const file of Array.isArray(files) ? files : []) {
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
        if (ok) staged.push(file)
        else remaining.push(file)
    }
    return {remaining, staged}
}

/** 逐文件核对 staging：缺文件、尺寸不符或 sha256 不符都抛错。 */
async function verifyStagedFiles({stagingDir, files} = {}) {
    for (const file of Array.isArray(files) ? files : []) {
        const abs = resolveUnder(stagingDir, file.path)
        const stat = await fsp.stat(abs).catch(() => null)
        if (!stat || !stat.isFile()) throw new Error(`staged-missing:${file.path}`)
        if (stat.size !== file.size) throw new Error(`staged-size:${file.path}`)
        if ((await sha256File(abs)) !== file.sha256) throw new Error(`staged-sha256:${file.path}`)
    }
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

/** 读取 userData/updates/installed-files.json；缺失或非法都返回 null。 */
async function readInstalledBaseline(baselinePath) {
    try {
        const raw = await fsp.readFile(baselinePath, 'utf8')
        const parsed = JSON.parse(raw)
        if (!parsed || typeof parsed !== 'object') return null
        if (typeof parsed.version !== 'string' || !isSafeVersionSegment(parsed.version)) return null
        if (!Array.isArray(parsed.files)) return null
        if (!parsed.files.every(isSafeRelativePath)) return null
        return {version: parsed.version, files: [...new Set(parsed.files)].sort()}
    } catch {
        return null
    }
}

/**
 * 保证"当前安装版本的文件基线"存在且与运行版本一致：
 *   - 文件存在、版本号匹配且结构合法 → 原样复用；
 *   - 否则（首次运行 / 刚用完整安装包升级过）重新扫描安装目录并原子写入。
 * 基线仅在 userData 里，不会污染安装目录。
 */
async function ensureInstalledFilesBaseline({installRoot, baselinePath, version} = {}) {
    if (typeof baselinePath !== 'string' || !baselinePath) throw new Error('baselinePath-required')
    if (!isSafeVersionSegment(version)) throw new Error('version-invalid')
    const existing = await readInstalledBaseline(baselinePath)
    if (existing && existing.version === version) {
        return {written: false, count: existing.files.length, files: existing.files}
    }
    const files = await listInstallFiles(installRoot)
    const payload = {
        schema: BASELINE_SCHEMA,
        version,
        files,
        updatedAt: new Date().toISOString(),
    }
    await fsp.mkdir(path.dirname(baselinePath), {recursive: true})
    const tmpPath = `${baselinePath}.tmp-${process.pid}-${Date.now()}`
    await fsp.writeFile(tmpPath, JSON.stringify(payload), 'utf8')
    await fsp.rename(tmpPath, baselinePath)
    return {written: true, count: files.length, files}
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
        files: cleanFiles,
        delete: cleanDelete,
        allFiles: cleanAll,
    }
}

async function writeApplyPlan(plan) {
    if (!plan || typeof plan.applyPath !== 'string') throw new Error('plan-invalid')
    await fsp.mkdir(path.dirname(plan.applyPath), {recursive: true})
    const tmpPath = `${plan.applyPath}.tmp-${process.pid}-${Date.now()}`
    await fsp.writeFile(tmpPath, JSON.stringify(plan), 'utf8')
    await fsp.rename(tmpPath, plan.applyPath)
    return plan.applyPath
}

function versionDirFor(updateRootDir, version) {
    if (!isSafeVersionSegment(version)) throw new Error('version-invalid')
    return path.join(String(updateRootDir), version)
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
    extractZipEntry,
    filterStagedFiles,
    verifyStagedFiles,
    installedFilesPath,
    isBaselineExcluded,
    listInstallFiles,
    readInstalledBaseline,
    ensureInstalledFilesBaseline,
    buildApplyPlan,
    writeApplyPlan,
    versionDirFor,
}
