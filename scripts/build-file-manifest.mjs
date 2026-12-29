#!/usr/bin/env node
/**
 * 生成文件级增量更新清单 `files.json` 与完整文件归档 `*.files.zip`。
 *
 * 背景：桌面安装包 ~520MB，但相邻版本之间真正变化的文件通常只有几十 MB。
 * 这里把 `release/win-unpacked/` 的**每个文件**按相对路径登记：
 *   - `files.json`：`{path, size, sha256, archive, offset, csize, method}`
 *     `offset`/`csize` 指向归档里该条目**压缩数据的绝对字节区间**，客户端用
 *     HTTP Range 按需拉取，不需要下载整个 zip；
 *   - `Chiron-<version>-win-x64.files.zip`（分片超 1.5GB 时追加 `-1`/`-2`）：
 *     每个条目独立 deflate/store，`data descriptor` 写 crc/size，客户端只按
 *     `offset`/`csize` 读压缩块再 `inflateRaw`。
 *
 * 约定（与客户端 `update-incremental.cjs` 一一对应，改动须同步）：
 *   - 清单 `version` 必须与 `latest.yml` / 安装包版本一致；
 *   - `path` 一律用 `/` 分隔的相对路径，不允许 `..`、绝对路径、反斜杠；
 *   - zip 条目顺序 = 路径字典序，保证构建可复现、分片边界稳定；
 *   - 单个条目与单个归档都不超过 zip32 的 4GB 上限（分片默认 1.5GB，留余量）。
 *
 * 用法：
 *   node scripts/build-file-manifest.mjs --dir frontend-vue/release
 *   node scripts/build-file-manifest.mjs --dir frontend-vue/release --root frontend-vue/release/win-unpacked --version 1.2.3
 */
import fs from 'node:fs'
import fsp from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import zlib from 'node:zlib'
import crypto from 'node:crypto'
import {createRequire} from 'node:module'
import {Transform, Writable} from 'node:stream'
import {pipeline} from 'node:stream/promises'
import {fileURLToPath} from 'node:url'
import process from 'node:process'

const requireFromHere = createRequire(import.meta.url)
// 补丁格式与客户端共用一个实现（`CHRPAT01`，见 update-patch.cjs），避免两端漂移。
const {createPatch} = requireFromHere('../frontend-vue/electron/update-patch.cjs')

export const FILES_MANIFEST_NAME = 'files.json'
export const FILES_SIGNATURE_NAME = 'files.json.sig'
export const FILES_MANIFEST_SCHEMA = 1
export const DEFAULT_SHARD_BYTES = 1500 * 1024 * 1024
export const ZIP_METHOD_STORE = 0
export const ZIP_METHOD_DEFLATE = 8
// 补丁策略：小文件 diff 收益低、直接走 files.zip；过大文件整读内存有风险直接跳过；
// 补丁体积必须明显小于直接下载新条目的压缩块（< 90%），否则客户端走原路径更划算。
export const PATCH_MIN_FILE_BYTES = 64 * 1024
export const PATCH_MAX_FILE_BYTES = 512 * 1024 * 1024
export const PATCH_MAX_DOWNLOAD_RATIO = 0.9

/** 压缩收益有限的扩展名直接 store（省 CPU，也避免 deflate 把数据撑大）。 */
const STORE_EXTENSIONS = new Set([
    '.png', '.jpg', '.jpeg', '.webp', '.gif', '.ico', '.woff2',
    '.zip', '.gz', '.br', '.7z', '.mp4', '.webm', '.pdf',
])

/** 文本类资源压缩收益高，使用最高 deflate 级别（9）；二进制资源沿用构建参数。 */
const HIGH_COMPRESSION_EXTENSIONS = new Set([
    '.js', '.mjs', '.cjs', '.css', '.html', '.htm', '.json', '.map',
    '.txt', '.md', '.svg', '.xml', '.yml', '.yaml', '.ts', '.tsx', '.vue',
    '.py', '.toml', '.ini', '.csv',
])

const CRC32_TABLE = (() => {
    const table = new Uint32Array(256)
    for (let i = 0; i < 256; i += 1) {
        let c = i
        for (let k = 0; k < 8; k += 1) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
        table[i] = c >>> 0
    }
    return table
})()

/** 与 zlib.crc32 / zip 标准一致的 CRC-32（可链式：把上次结果作为 seed）。 */
export function crc32(buffer, seed = 0) {
    let crc = (seed ^ 0xffffffff) >>> 0
    for (let i = 0; i < buffer.length; i += 1) {
        crc = CRC32_TABLE[(crc ^ buffer[i]) & 0xff] ^ (crc >>> 8)
    }
    return (crc ^ 0xffffffff) >>> 0
}

export function isSafeVersion(version) {
    return (
        typeof version === 'string' &&
        version.length > 0 &&
        version.length <= 64 &&
        /^[0-9A-Za-z][0-9A-Za-z.+-]*$/.test(version) &&
        !version.includes('..')
    )
}

/** 递归列出目录下所有普通文件（相对路径用 `/` 分隔，字典序）。跳过符号链接。 */
export async function listFiles(root, {exclude = null} = {}) {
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
                if (exclude && exclude(rel)) continue
                out.push(rel)
            }
        }
    }

    await walk(root, '')
    out.sort()
    return out
}

export function chooseZipMethod(filePath) {
    return STORE_EXTENSIONS.has(path.extname(filePath).toLowerCase()) ? ZIP_METHOD_STORE : ZIP_METHOD_DEFLATE
}

/** 按文件类型选择 deflate 级别：文本类用 9，其余沿用构建参数（默认 6）；level 0 保持不压缩。 */
export function chooseDeflateLevel(filePath, fallbackLevel = 6) {
    const fallback =
        Number.isInteger(fallbackLevel) && fallbackLevel >= 0 && fallbackLevel <= 9 ? fallbackLevel : 6
    if (fallback === 0) return 0
    return HIGH_COMPRESSION_EXTENSIONS.has(path.extname(String(filePath || '')).toLowerCase()) ? 9 : fallback
}

function dosDateTime(date) {
    const d = date instanceof Date && !Number.isNaN(date.getTime()) ? date : new Date()
    const year = Math.min(2107, Math.max(1980, d.getFullYear()))
    const time =
        ((d.getHours() & 0x1f) << 11) | ((d.getMinutes() & 0x3f) << 5) | ((Math.floor(d.getSeconds() / 2)) & 0x1f)
    const day = ((year - 1980) & 0x7f) << 9 | ((d.getMonth() + 1) & 0x0f) << 5 | (d.getDate() & 0x1f)
    return {time: time & 0xffff, date: day & 0xffff}
}

/**
 * 按未压缩大小的保守估算分组（每个条目留 128 字节头 + 路径开销）。
 * deflate 输出几乎不会大于输入，因此压缩后的分片一定不超过上限。
 */
export function planShards(items, shardBytes = DEFAULT_SHARD_BYTES) {
    const limit = Number.isFinite(shardBytes) && shardBytes > 0 ? Math.floor(shardBytes) : DEFAULT_SHARD_BYTES
    const shards = []
    let current = []
    let estimate = 0
    for (const item of items) {
        const cost = item.size + 128 + Buffer.byteLength(item.path, 'utf8')
        if (current.length > 0 && estimate + cost > limit) {
            shards.push(current)
            current = []
            estimate = 0
        }
        current.push(item)
        estimate += cost
    }
    if (current.length > 0) shards.push(current)
    return shards
}

export function archiveNamesFor(prefix, count) {
    if (count === 1) return [`${prefix}.zip`]
    const names = []
    for (let i = 0; i < count; i += 1) names.push(`${prefix}-${i + 1}.zip`)
    return names
}

async function writeZipShard({rootDir, paths, outPath, level}) {
    const fd = await fsp.open(outPath, 'w')
    let offset = 0
    const central = []
    const entries = []
    const write = async (buf) => {
        let written = 0
        while (written < buf.length) {
            const {bytesWritten} = await fd.write(buf, written, buf.length - written, offset + written)
            if (!bytesWritten) throw new Error(`写入失败：${outPath}`)
            written += bytesWritten
        }
        offset += buf.length
    }
    try {
        for (const rel of paths) {
            const src = path.join(rootDir, ...rel.split('/'))
            const stat = await fsp.stat(src)
            if (!stat.isFile()) throw new Error(`不是普通文件：${rel}`)
            if (stat.size > 0xffffffff) throw new Error(`文件超过 zip32 的 4GB 上限：${rel}`)
            const nameBytes = Buffer.from(rel, 'utf8')
            if (nameBytes.length > 0xffff) throw new Error(`路径过长：${rel}`)
            const method = chooseZipMethod(rel)
            const {time, date} = dosDateTime(stat.mtime)
            const localOffset = offset

            const header = Buffer.alloc(30)
            header.writeUInt32LE(0x04034b50, 0)
            header.writeUInt16LE(20, 4) // version needed
            header.writeUInt16LE(0x0808, 6) // bit 3 data descriptor + bit 11 UTF-8
            header.writeUInt16LE(method, 8)
            header.writeUInt16LE(time, 10)
            header.writeUInt16LE(date, 12)
            header.writeUInt32LE(0, 14) // crc（data descriptor）
            header.writeUInt32LE(0, 18) // csize
            header.writeUInt32LE(0, 22) // usize
            header.writeUInt16LE(nameBytes.length, 26)
            header.writeUInt16LE(0, 28) // extra len
            await write(header)
            await write(nameBytes)
            const dataOffset = offset

            const hash = crypto.createHash('sha256')
            let crc = 0
            let usize = 0
            const counter = new Transform({
                transform(chunk, _enc, cb) {
                    crc = crc32(chunk, crc)
                    usize += chunk.length
                    hash.update(chunk)
                    cb(null, chunk)
                },
            })
            const sink = new Writable({
                write(chunk, _enc, cb) {
                    write(chunk).then(() => cb(), cb)
                },
            })
            const input = fs.createReadStream(src)
            if (method === ZIP_METHOD_DEFLATE) {
                await pipeline(input, counter, zlib.createDeflateRaw({level: chooseDeflateLevel(rel, level)}), sink)
            } else {
                await pipeline(input, counter, sink)
            }
            const csize = offset - dataOffset
            if (csize > 0xffffffff) throw new Error(`压缩条目超过 zip32 的 4GB 上限：${rel}`)
            const finalCrc = crc >>> 0

            const descriptor = Buffer.alloc(16)
            descriptor.writeUInt32LE(0x08074b50, 0)
            descriptor.writeUInt32LE(finalCrc, 4)
            descriptor.writeUInt32LE(csize, 8)
            descriptor.writeUInt32LE(usize, 12)
            await write(descriptor)

            central.push({nameBytes, method, time, date, crc: finalCrc, csize, usize, localOffset})
            entries.push({
                path: rel,
                size: usize,
                sha256: hash.digest('hex'),
                offset: dataOffset,
                csize,
                method,
            })
        }

        const centralStart = offset
        for (const c of central) {
            const rec = Buffer.alloc(46)
            rec.writeUInt32LE(0x02014b50, 0)
            rec.writeUInt16LE(0x031e, 4) // made by: unix, version 3.0
            rec.writeUInt16LE(20, 6)
            rec.writeUInt16LE(0x0808, 8)
            rec.writeUInt16LE(c.method, 10)
            rec.writeUInt16LE(c.time, 12)
            rec.writeUInt16LE(c.date, 14)
            rec.writeUInt32LE(c.crc, 16)
            rec.writeUInt32LE(c.csize, 20)
            rec.writeUInt32LE(c.usize, 24)
            rec.writeUInt16LE(c.nameBytes.length, 28)
            rec.writeUInt16LE(0, 30)
            rec.writeUInt16LE(0, 32)
            rec.writeUInt16LE(0, 34)
            rec.writeUInt16LE(0, 36)
            rec.writeUInt32LE(0, 38)
            rec.writeUInt32LE(c.localOffset, 42)
            await write(rec)
            await write(c.nameBytes)
        }
        const centralSize = offset - centralStart
        if (
            offset > 0xffffffff ||
            centralStart > 0xffffffff ||
            centralSize > 0xffffffff ||
            central.length > 0xffff
        ) {
            throw new Error(`归档超出 zip32 的 4GB/65535 条目上限：${outPath}`)
        }
        const eocd = Buffer.alloc(22)
        eocd.writeUInt32LE(0x06054b50, 0)
        eocd.writeUInt16LE(0, 4)
        eocd.writeUInt16LE(0, 6)
        eocd.writeUInt16LE(central.length, 8)
        eocd.writeUInt16LE(central.length, 10)
        eocd.writeUInt32LE(centralSize, 12)
        eocd.writeUInt32LE(centralStart, 16)
        eocd.writeUInt16LE(0, 20)
        await write(eocd)
        await fd.sync()
    } finally {
        await fd.close()
    }
    const stat = await fsp.stat(outPath)
    return {entries, size: stat.size}
}

function readVersionFromReleaseDir(releaseDir) {
    const latestYml = path.join(releaseDir, 'latest.yml')
    try {
        const raw = fs.readFileSync(latestYml, 'utf8')
        const m = /^version:\s*['"]?([^'"\s]+)['"]?\s*$/m.exec(raw)
        if (m) return m[1]
    } catch {
        /* 没 latest.yml 再看 package.json */
    }
    try {
        const pkg = JSON.parse(fs.readFileSync(path.join(releaseDir, '..', 'package.json'), 'utf8'))
        if (typeof pkg.version === 'string') return pkg.version
    } catch {
        /* 无 */
    }
    return ''
}

/**
 * 生成 `files.json` 与归档分片。任何异常直接抛出（CI 非零退出，不允许产出缺清单的发布）。
 *
 * @param {object} options
 * @param {string} options.releaseDir 产物目录（放 files.json 与 zip）
 * @param {string} [options.rootDir]  被扫描的安装目录，默认 `<releaseDir>/win-unpacked`
 * @param {string} options.version    版本号（须与 latest.yml 一致）
 * @param {number} [options.shardBytes] 分片上限（未压缩估算）
 * @param {number} [options.level]    deflate 级别
 * @param {(msg: string) => void} [options.log]
 */
export async function buildFileManifest(options = {}) {
    if (!options.releaseDir) throw new Error('缺少 releaseDir')
    const releaseDir = path.resolve(String(options.releaseDir))
    const rootDir = path.resolve(String(options.rootDir || path.join(releaseDir, 'win-unpacked')))
    const version = String(options.version || '')
    if (!isSafeVersion(version)) throw new Error(`非法版本号：${version || '(空)'}`)
    // 可选绑定字段：releaseTag 把清单绑定到具体 Release tag，baseVersion 绑定基线版本。
    // 两者为空时不写入清单（向后兼容旧格式）；写入时必须合法。
    const releaseTag = options.releaseTag ? String(options.releaseTag).trim() : ''
    if (releaseTag) {
        if (!/^[0-9A-Za-z][0-9A-Za-z._-]{0,63}$/.test(releaseTag)) {
            throw new Error(`非法 releaseTag：${releaseTag}`)
        }
        if (releaseTag !== version && releaseTag !== `v${version}` && releaseTag !== `V${version}`) {
            throw new Error(`releaseTag（${releaseTag}）与版本号（${version}）不匹配`)
        }
    }
    const baseVersion = options.baseVersion ? String(options.baseVersion).trim() : ''
    if (baseVersion && !isSafeVersion(baseVersion)) {
        throw new Error(`非法 baseVersion：${baseVersion}`)
    }
    const baseRootRaw = options.baseRootDir ? String(options.baseRootDir).trim() : ''
    if (baseRootRaw && !baseVersion) {
        throw new Error('给出 --base-root 时必须同时给出 --base-version')
    }
    let baseRootDir = ''
    if (baseRootRaw) {
        baseRootDir = path.resolve(baseRootRaw)
        const baseStat = await fsp.stat(baseRootDir).catch(() => null)
        if (!baseStat || !baseStat.isDirectory()) throw new Error(`基线目录不存在：${baseRootDir}`)
    }
    const shardBytes =
        Number.isFinite(options.shardBytes) && options.shardBytes > 0
            ? Math.floor(options.shardBytes)
            : DEFAULT_SHARD_BYTES
    const level = Number.isInteger(options.level) && options.level >= 0 && options.level <= 9 ? options.level : 6
    const prefix = options.archivePrefix || `Chiron-${version}-win-x64.files`
    if (!/^[0-9A-Za-z][0-9A-Za-z._-]*$/.test(prefix)) throw new Error(`非法归档前缀：${prefix}`)
    const log = typeof options.log === 'function' ? options.log : () => {
    }

    const rootStat = await fsp.stat(rootDir).catch(() => null)
    if (!rootStat || !rootStat.isDirectory()) throw new Error(`打包目录不存在：${rootDir}`)
    await fsp.mkdir(releaseDir, {recursive: true})

    const paths = await listFiles(rootDir)
    if (paths.length === 0) throw new Error(`打包目录为空：${rootDir}`)
    const items = []
    for (const rel of paths) {
        const stat = await fsp.stat(path.join(rootDir, ...rel.split('/')))
        items.push({path: rel, size: stat.size})
    }
    items.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0))

    const shardPlans = planShards(items, shardBytes)
    const archiveNames = archiveNamesFor(prefix, shardPlans.length)

    // 清掉上一次构建的同前缀归档与旧签名：files.json 会重建，旧签名必然失效（fail-closed）。
    for (const name of await fsp.readdir(releaseDir)) {
        if (name === FILES_SIGNATURE_NAME) {
            await fsp.rm(path.join(releaseDir, name), {force: true})
        } else if (name.startsWith(prefix) && name.endsWith('.zip')) {
            await fsp.rm(path.join(releaseDir, name), {force: true})
        }
    }

    const archives = []
    const files = []
    let totalSize = 0
    for (let i = 0; i < shardPlans.length; i += 1) {
        const archiveName = archiveNames[i]
        const outPath = path.join(releaseDir, archiveName)
        log(`写入 ${archiveName}（${shardPlans[i].length} 个文件）`)
        const {entries, size} = await writeZipShard({
            rootDir,
            paths: shardPlans[i].map((item) => item.path),
            outPath,
            level,
        })
        archives.push({name: archiveName, size})
        for (const entry of entries) {
            files.push({
                path: entry.path,
                size: entry.size,
                sha256: entry.sha256,
                archive: archiveName,
                offset: entry.offset,
                csize: entry.csize,
                method: entry.method,
            })
            totalSize += entry.size
        }
    }

    files.sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0))

    // ── 发布侧补丁：仅当提供 --base-root（旧版本 win-unpacked 目录）时生成 ──────
    // 对变化的大文件用与客户端一致的 CHRPAT01 格式做二进制差分，打包成独立归档
    // `<prefix>-patches.zip`，并把条目的归档偏移写进 files.json 的 `patches` 字段
    // （已受 files.json.sig 签名保护）；客户端可用本地旧文件 + 补丁直接重建新文件。
    let patches = null
    let patchArchivePath = null
    if (baseRootDir) {
        const patchItems = []
        for (const entry of files) {
            if (entry.size < PATCH_MIN_FILE_BYTES || entry.size > PATCH_MAX_FILE_BYTES) continue
            const oldPath = path.join(baseRootDir, ...entry.path.split('/'))
            const oldStat = await fsp.stat(oldPath).catch(() => null)
            if (!oldStat || !oldStat.isFile() || oldStat.size > PATCH_MAX_FILE_BYTES) continue
            let oldBuf
            let newBuf
            try {
                oldBuf = await fsp.readFile(oldPath)
                newBuf = await fsp.readFile(path.join(rootDir, ...entry.path.split('/')))
            } catch {
                continue
            }
            const oldSha = crypto.createHash('sha256').update(oldBuf).digest('hex')
            if (oldSha === entry.sha256) continue
            const newSha = crypto.createHash('sha256').update(newBuf).digest('hex')
            if (newSha !== entry.sha256 || newBuf.length !== entry.size) continue
            let patch
            try {
                patch = createPatch(oldBuf, newBuf)
            } catch {
                continue
            }
            // 与"直接下载该条目的压缩块"比较：补丁没明显更小就不值得出。
            if (entry.csize > 0 && patch.length >= Math.floor(entry.csize * PATCH_MAX_DOWNLOAD_RATIO)) continue
            patchItems.push({entry, oldSha, patch})
        }
        if (patchItems.length > 0) {
            const tmpDir = await fsp.mkdtemp(path.join(os.tmpdir(), 'chiron-patches-'))
            try {
                const relPaths = []
                for (const item of patchItems) {
                    const rel = `${item.entry.path}.patch`
                    const abs = path.join(tmpDir, ...rel.split('/'))
                    await fsp.mkdir(path.dirname(abs), {recursive: true})
                    await fsp.writeFile(abs, item.patch)
                    relPaths.push(rel)
                }
                const patchArchiveName = `${prefix}-patches.zip`
                patchArchivePath = path.join(releaseDir, patchArchiveName)
                log(`写入 ${patchArchiveName}（${patchItems.length} 个补丁）`)
                const {entries: zipEntries, size} = await writeZipShard({
                    rootDir: tmpDir,
                    paths: relPaths,
                    outPath: patchArchivePath,
                    level,
                })
                const archiveHash = crypto.createHash('sha256')
                const archiveStream = fs.createReadStream(patchArchivePath, {highWaterMark: 1024 * 1024})
                for await (const chunk of archiveStream) archiveHash.update(chunk)
                const byName = new Map(zipEntries.map((e) => [e.path, e]))
                patches = {
                    baseVersion,
                    archive: {name: patchArchiveName, size, sha256: archiveHash.digest('hex')},
                    entries: patchItems.map((item) => {
                        const z = byName.get(`${item.entry.path}.patch`)
                        return {
                            path: item.entry.path,
                            fromSha256: item.oldSha,
                            toSha256: item.entry.sha256,
                            size: item.entry.size,
                            patchSize: z ? z.size : item.patch.length,
                            offset: z.offset,
                            csize: z.csize,
                            method: z.method,
                        }
                    }),
                }
            } finally {
                await fsp.rm(tmpDir, {recursive: true, force: true})
            }
        }
    }

    const manifest = {
        schema: FILES_MANIFEST_SCHEMA,
        version,
        platform: 'win32',
        arch: 'x64',
        generatedAt: new Date().toISOString(),
        totalSize,
        fileCount: files.length,
        archives,
        files,
        ...(patches ? {patches} : {}),
        ...(releaseTag ? {releaseTag} : {}),
        ...(baseVersion ? {baseVersion} : {}),
    }
    const manifestPath = path.join(releaseDir, FILES_MANIFEST_NAME)
    const tmpPath = `${manifestPath}.tmp`
    await fsp.writeFile(tmpPath, JSON.stringify(manifest), 'utf8')
    await fsp.rename(tmpPath, manifestPath)
    return {
        manifest,
        manifestPath,
        archivePaths: archiveNames.map((name) => path.join(releaseDir, name)),
        patchArchivePath,
    }
}

function usage() {
    return [
        'Usage: node scripts/build-file-manifest.mjs --dir <release-dir> [--root <win-unpacked>] [--version <ver>] [--tag <release-tag>] [--base-version <ver>] [--base-root <old-win-unpacked>] [--shard-size <bytes>]',
        '  默认 version 取 <release-dir>/latest.yml 的 version，其次取 <release-dir>/../package.json。',
        '  --tag 可选：写入清单 releaseTag 字段并与 version 交叉校验（V<ver>/v<ver>/<ver>）。',
        '  --base-version 可选：写入清单 baseVersion，客户端只在当前版本匹配时套用该清单。',
        '  --base-root 可选（需同时给 --base-version）：用旧版本 win-unpacked 生成大文件差分补丁归档',
        '    <prefix>-patches.zip 并在清单写入 patches 元数据（baseVersion，用于 CHRPAT01 增量链）。',
    ].join('\n')
}

export function parseArgs(argv) {
    const out = {dir: '', root: '', version: '', tag: '', baseVersion: '', baseRoot: '', shardSize: 0, help: false}
    for (let i = 0; i < argv.length; i += 1) {
        const arg = argv[i]
        if (arg === '--dir') {
            out.dir = argv[i + 1] || ''
            i += 1
        } else if (arg === '--root') {
            out.root = argv[i + 1] || ''
            i += 1
        } else if (arg === '--version') {
            out.version = argv[i + 1] || ''
            i += 1
        } else if (arg === '--tag') {
            out.tag = argv[i + 1] || ''
            i += 1
        } else if (arg === '--base-version') {
            out.baseVersion = argv[i + 1] || ''
            i += 1
        } else if (arg === '--base-root') {
            out.baseRoot = argv[i + 1] || ''
            i += 1
        } else if (arg === '--shard-size') {
            out.shardSize = Number(argv[i + 1] || 0)
            i += 1
        } else if (arg === '--help' || arg === '-h') {
            out.help = true
        } else {
            throw new Error(`unknown option: ${arg}`)
        }
    }
    return out
}

export async function main(argv = process.argv.slice(2)) {
    const options = parseArgs(argv)
    if (options.help) {
        console.log(usage())
        return 0
    }
    if (!options.dir) {
        console.error(usage())
        return 1
    }
    const releaseDir = path.resolve(options.dir)
    const version = options.version || readVersionFromReleaseDir(releaseDir)
    if (!version) {
        console.error('无法确定版本号：请传 --version，或确保 release 目录有 latest.yml。')
        return 1
    }
    const result = await buildFileManifest({
        releaseDir,
        rootDir: options.root || undefined,
        version,
        releaseTag: options.tag || undefined,
        baseVersion: options.baseVersion || undefined,
        baseRootDir: options.baseRoot || undefined,
        shardBytes: options.shardSize || undefined,
        log: (msg) => console.log(msg),
    })
    const total = result.manifest.totalSize
    console.log(
        `files.json 已生成：${result.manifest.fileCount} 个文件，${(total / 1048576).toFixed(1)} MB，` +
        `${result.archivePaths.length} 个归档 -> ${result.manifestPath}`,
    )
    if (result.patchArchivePath && result.manifest.patches) {
        const patches = result.manifest.patches
        const patchBytes = patches.entries.reduce((n, e) => n + e.patchSize, 0)
        console.log(
            `补丁归档已生成：${patches.entries.length} 个补丁，${(patchBytes / 1048576).toFixed(1)} MB ` +
            `(base ${patches.baseVersion}) -> ${result.patchArchivePath}`,
        )
    }
    return 0
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
    main()
        .then((code) => {
            process.exitCode = code
        })
        .catch((err) => {
            console.error(`::error::${err?.stack || err}`)
            process.exitCode = 1
        })
}
