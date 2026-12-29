'use strict'
/**
 * 自动更新签名链路（H45 / H51）：内嵌公钥、`.sig` 地址推导、发布签名脚本与客户端接线。
 *
 * 现场：安装器启动门禁要求 Ed25519 公钥 + 签名，但客户端没有任何公钥来源，
 * 发布产物里也没有 `.sig`，于是自动更新必然报 no-public-key / missing-signature。
 */

const test = require('node:test')
const assert = require('node:assert/strict')
const crypto = require('node:crypto')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const {execFileSync} = require('node:child_process')

const {verifySignature, installerDigestPayload, sha512Base64} = require('../update-manifest.cjs')
const {signatureUrlForInstaller} = require('../update-check.cjs')
const {UPDATE_PUBKEY} = require('../update-pubkey.cjs')

test('内嵌公钥必须是合法的 Ed25519 SPKI（公钥非空且可解析）', () => {
    assert.ok(UPDATE_PUBKEY && typeof UPDATE_PUBKEY === 'string')
    const key = crypto.createPublicKey({
        key: Buffer.from(UPDATE_PUBKEY, 'base64'),
        format: 'der',
        type: 'spki',
    })
    assert.equal(key.asymmetricKeyType, 'ed25519')
})

test('signatureUrlForInstaller 只在 GitHub HTTPS 发布地址后追加 .sig', () => {
    const url = 'https://github.com/Athenavi/chiron/releases/download/V1.0.0/Chiron-1.0.0-win-x64.exe'
    assert.equal(signatureUrlForInstaller(url), `${url}.sig`)
    assert.equal(signatureUrlForInstaller('http://github.com/o/r/releases/download/v/x.exe'), '')
    assert.equal(signatureUrlForInstaller('https://evil.example/x.exe'), '')
    assert.equal(signatureUrlForInstaller(''), '')
})

test('sign-update.mjs：安装器 .sig 对 sha512 摘要签名；缺失私钥时拒绝产出', () => {
    const {publicKey, privateKey} = crypto.generateKeyPairSync('ed25519')
    const privateKeyBase64 = privateKey.export({format: 'der', type: 'pkcs8'}).toString('base64')
    const publicKeyBase64 = publicKey.export({format: 'der', type: 'spki'}).toString('base64')
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-update-sign-'))
    const installer = path.join(tmp, 'Chiron-9.9.9-win-x64.exe')
    const bytes = Buffer.from('fake installer bytes')
    fs.writeFileSync(installer, bytes)
    const script = path.resolve(__dirname, '../../..', 'scripts', 'sign-update.mjs')
    try {
        execFileSync(process.execPath, [script, installer], {
            env: {
                ...process.env,
                CHIRON_UPDATE_SIGNING_KEY: privateKeyBase64,
                // 测试用临时密钥对：客户端内置公钥的校验用同名环境变量覆盖（与客户端同语义）。
                CHIRON_UPDATE_PUBKEY: publicKeyBase64,
            },
            stdio: 'pipe',
        })
        const signature = fs.readFileSync(`${installer}.sig`, 'utf8').trim()
        const payload = installerDigestPayload(sha512Base64(bytes))
        assert.equal(verifySignature(payload, signature, publicKeyBase64).ok, true)
        assert.equal(
            verifySignature(
                installerDigestPayload(sha512Base64(Buffer.from('tampered'))),
                signature,
                publicKeyBase64,
            ).ok,
            false,
        )
        // 新签名不再是整包字节的消息：旧协议验证必然失败，客户端会走摘要协议。
        assert.equal(verifySignature(bytes, signature, publicKeyBase64).ok, false)

        assert.throws(() =>
            execFileSync(process.execPath, [script, installer], {
                env: {...process.env, CHIRON_UPDATE_SIGNING_KEY: ''},
                stdio: 'pipe',
            }),
        )
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('sign-update.mjs：私钥派生的公钥与客户端内置公钥不匹配时拒绝签名', () => {
    const {privateKey} = crypto.generateKeyPairSync('ed25519')
    const privateKeyBase64 = privateKey.export({format: 'der', type: 'pkcs8'}).toString('base64')
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-update-sign-mismatch-'))
    const installer = path.join(tmp, 'Chiron-9.9.9-win-x64.exe')
    fs.writeFileSync(installer, Buffer.from('fake installer bytes'))
    const script = path.resolve(__dirname, '../../..', 'scripts', 'sign-update.mjs')
    try {
        assert.throws(() =>
            execFileSync(process.execPath, [script, installer], {
                env: {...process.env, CHIRON_UPDATE_SIGNING_KEY: privateKeyBase64, CHIRON_UPDATE_PUBKEY: ''},
                stdio: 'pipe',
            }),
        )
        assert.equal(fs.existsSync(`${installer}.sig`), false)
    } finally {
        fs.rmSync(tmp, {recursive: true, force: true})
    }
})

test('main.cjs：安装器启动前下载 .sig 并用内嵌公钥校验', () => {
    const src = fs.readFileSync(path.resolve(__dirname, '..', 'main.cjs'), 'utf8')
    assert.match(src, /require\('\.\/update-pubkey\.cjs'\)/)
    assert.match(src, /signatureUrlForInstaller\(job\.url\)/)
    assert.match(src, /fetchInstallerSignature\(job\)/)
    assert.match(
        src,
        /publicKey:\s*updatePublicKey\(\)/,
    )
    // 环境变量覆盖公钥在打包环境默认无效（需显式 CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE=1）。
    const pubkeyBlock = src.slice(src.indexOf('function updatePublicKey()'), src.indexOf('function incrementalEnabled()'))
    assert.ok(pubkeyBlock.includes("process.env.CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE === '1'"))
    assert.ok(pubkeyBlock.includes('!app.isPackaged'))
})

test('desktop.yml：tag 发布必须配置 WIN_CSC_LINK / WIN_CSC_KEY_PASSWORD 证书', () => {
    const wf = fs.readFileSync(
        path.resolve(__dirname, '..', '..', '..', '.github', 'workflows', 'desktop.yml'),
        'utf8',
    )
    assert.ok(wf.includes('Require code signing certificate for tagged releases'))
    assert.ok(wf.includes("github.ref_type == 'tag' && (env.WIN_CSC_LINK == '' || env.WIN_CSC_KEY_PASSWORD == '')"))
})

test('desktop.yml：自签证书仅在 runner 上临时信任根，CA 证书不触发信任步骤', () => {
    const wf = fs.readFileSync(
        path.resolve(__dirname, '..', '..', '..', '.github', 'workflows', 'desktop.yml'),
        'utf8',
    )
    // Prepare 识别自签（Subject == Issuer）并导出公钥证书
    assert.ok(wf.includes('$cert.Subject -eq $cert.Issuer'))
    assert.ok(wf.includes('CHIRON_CODESIGN_CERT'))
    // Verify 之前用 certutil 把自签根写入一次性 runner 的 Root 存储（不改 signtool /pa 策略；
    // Import-Certificate / .NET X509Store 在 runner 上都会挂起，不能回退到它们）
    assert.ok(wf.includes('Trust self-signed code signing certificate'))
    assert.ok(wf.includes('certutil.exe -addstore -f Root'))
    assert.ok(!wf.includes('StoreLocation]::CurrentUser'))
})
