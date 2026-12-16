#!/usr/bin/env node
/**
 * 生成一对新的 Ed25519 自动更新签名密钥（仅用于离线轮换）。
 *
 * 输出的 `publicKeyBase64` 写入 `frontend-vue/electron/update-pubkey.cjs`；
 * 输出的 `privateKeyBase64` 只配置成 GitHub Actions Secret `CHIRON_UPDATE_SIGNING_KEY`，
 * 不要提交到仓库、不要贴进 issue/PR。
 */
import crypto from 'node:crypto'

const {publicKey, privateKey} = crypto.generateKeyPairSync('ed25519')
const publicKeyBase64 = publicKey.export({format: 'der', type: 'spki'}).toString('base64')
const privateKeyBase64 = privateKey.export({format: 'der', type: 'pkcs8'}).toString('base64')

console.log(JSON.stringify({publicKeyBase64, privateKeyBase64}, null, 2))
console.error(
    '把 privateKeyBase64 配成 GitHub Actions Secret CHIRON_UPDATE_SIGNING_KEY（不要进 git）；' +
    'publicKeyBase64 写入 frontend-vue/electron/update-pubkey.cjs。',
)
