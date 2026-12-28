#!/usr/bin/env node
/**
 * 为自动更新的安装包与文件级增量清单生成 Ed25519 签名资产
 * `<installer>.sig` / `files.json.sig`（base64 文本）。
 *
 * `--dir` 模式下要求目录里同时存在 `files.json`（由 `scripts/build-file-manifest.mjs`
 * 产出）与至少一个 `*-win-x64.exe`：缺任何一个都拒绝继续，避免发布出无法增量更新
 * 或无法全量更新的半成品。
 *
 * 私钥只从环境变量 `CHIRON_UPDATE_SIGNING_KEY`（PKCS8 DER 的 base64）或
 * `--key-file <path>` 读取；绝不写入仓库。缺私钥必须非零退出 —— 否则发布会产出
 * 无法自动安装的包（客户端会报 missing-signature）。
 *
 * 用法：
 *   node scripts/sign-update.mjs --dir frontend-vue/release
 *   node scripts/sign-update.mjs frontend-vue/release/Chiron-1.2.3-win-x64.exe
 */
import fs from 'node:fs'
import path from 'node:path'
import process from 'node:process'
import crypto from 'node:crypto'
import {createRequire} from 'node:module'
import {fileURLToPath} from 'node:url'

function usage() {
    return [
        'Usage: node scripts/sign-update.mjs [--dir <release-dir>] [--key-file <file>] [installer.exe|files.json ...]',
        '  --dir 模式下同时为 <dir>/files.json 产出 files.json.sig（缺文件则失败）。',
        '  env: CHIRON_UPDATE_SIGNING_KEY=<PKCS8 DER base64>',
    ].join('\n')
}

function parseArgs(argv) {
    const out = {dir: '', keyFile: '', files: [], help: false}
    for (let i = 0; i < argv.length; i += 1) {
        const arg = argv[i]
        if (arg === '--dir') {
            out.dir = argv[i + 1] || ''
            i += 1
        } else if (arg === '--key-file') {
            out.keyFile = argv[i + 1] || ''
            i += 1
        } else if (arg === '--help' || arg === '-h') {
            out.help = true
        } else if (arg.startsWith('-')) {
            throw new Error(`unknown option: ${arg}`)
        } else {
            out.files.push(arg)
        }
    }
    return out
}

function loadPrivateKeyBase64(options) {
    if (options.keyFile) return fs.readFileSync(options.keyFile, 'utf8').trim()
    return String(process.env.CHIRON_UPDATE_SIGNING_KEY || '').trim()
}

function main() {
    const options = parseArgs(process.argv.slice(2))
    if (options.help) {
        console.log(usage())
        return 0
    }
    const rawKey = loadPrivateKeyBase64(options)
    if (!rawKey) {
        console.error(
            'CHIRON_UPDATE_SIGNING_KEY 未配置（或 --key-file 未给出）：拒绝产出没有 .sig 的发布包。',
        )
        return 1
    }
    let privateKey
    try {
        privateKey = crypto.createPrivateKey({
            key: Buffer.from(rawKey.replace(/\s+/g, ''), 'base64'),
            format: 'der',
            type: 'pkcs8',
        })
    } catch (err) {
        console.error(`更新签名私钥无效：${err.message}`)
        return 1
    }
    if (privateKey.asymmetricKeyType !== 'ed25519') {
        console.error(`更新签名私钥必须是 Ed25519，实际是 ${privateKey.asymmetricKeyType || 'unknown'}`)
        return 1
    }
    const publicKey = crypto.createPublicKey(privateKey)
    const publicKeyBase64 = publicKey.export({format: 'der', type: 'spki'}).toString('base64')

    // 发布包必须能被客户端内置公钥验证：只做自验（同一私钥派生公钥）发现不了
    // “Secret 与仓库 update-pubkey.cjs 不配对”——那种包发出去后所有客户端都会验签失败，
    // 增量和完整安装都会被门禁拒绝。CHIRON_UPDATE_PUBKEY 与客户端同语义，可覆盖内置公钥
    // （测试/轮换用），默认读取仓库内嵌公钥。
    const scriptDir = path.dirname(fileURLToPath(import.meta.url))
    let expectedPubkey = String(process.env.CHIRON_UPDATE_PUBKEY || '').trim()
    if (!expectedPubkey) {
        try {
            const require = createRequire(import.meta.url)
            const pubkeyModule = require(
                path.resolve(scriptDir, '..', 'frontend-vue', 'electron', 'update-pubkey.cjs'),
            )
            expectedPubkey = String(pubkeyModule.UPDATE_PUBKEY || '').trim()
        } catch (err) {
            console.error(`无法读取客户端内置更新公钥：${err.message}`)
            return 1
        }
    }
    if (!expectedPubkey) {
        console.error('客户端内置更新公钥为空：拒绝产出无法被客户端验证的签名。')
        return 1
    }
    if (publicKeyBase64 !== expectedPubkey) {
        console.error(
            'CHIRON_UPDATE_SIGNING_KEY 与客户端内置更新公钥不匹配：' +
            `signing=${publicKeyBase64} expected=${expectedPubkey}。` +
            '请更新 frontend-vue/electron/update-pubkey.cjs 或 GitHub Secret（测试可用 CHIRON_UPDATE_PUBKEY 覆盖）。',
        )
        return 1
    }

    const candidates = [...options.files]
    if (options.dir) {
        for (const entry of fs.readdirSync(options.dir, {withFileTypes: true})) {
            if (entry.isFile() && /-win-x64\.exe$/i.test(entry.name)) {
                candidates.push(path.join(options.dir, entry.name))
            }
        }
        const filesManifest = path.join(options.dir, 'files.json')
        if (!fs.existsSync(filesManifest)) {
            console.error(`缺少 ${filesManifest}：请先运行 scripts/build-file-manifest.mjs 再签名。`)
            return 1
        }
        candidates.push(filesManifest)
    }
    const targets = [...new Set(candidates)].filter(file => {
        const name = path.basename(file).toLowerCase()
        return name.endsWith('.exe') || name === 'files.json'
    })
    if (!targets.length) {
        console.error('未找到待签名的安装包（传 .exe 路径，或 --dir 下须有 *-win-x64.exe 与 files.json）')
        return 1
    }
    if (options.dir && !targets.some(file => file.toLowerCase().endsWith('.exe'))) {
        console.error('未找到待签名的安装包（--dir 下须有 *-win-x64.exe）')
        return 1
    }

    for (const installer of targets) {
        if (!fs.existsSync(installer)) {
            console.error(`安装包不存在：${installer}`)
            return 1
        }
        const bytes = fs.readFileSync(installer)
        const signature = crypto.sign(null, bytes, privateKey).toString('base64')
        const verified = crypto.verify(null, bytes, publicKey, Buffer.from(signature, 'base64'))
        if (!verified) {
            console.error(`自验签失败：${installer}`)
            return 1
        }
        const sigPath = `${installer}.sig`
        fs.writeFileSync(sigPath, `${signature}\n`, 'utf8')
        console.log(
            `signed ${path.basename(installer)} -> ${path.basename(sigPath)} (publicKey=${publicKeyBase64})`,
        )
    }
    return 0
}

try {
    process.exitCode = main()
} catch (err) {
    console.error(err?.stack || String(err))
    process.exitCode = 1
}
