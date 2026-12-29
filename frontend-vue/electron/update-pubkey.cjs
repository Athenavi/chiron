'use strict'
/**
 * 内嵌的自动更新签名公钥（Ed25519，SPKI DER 的 base64）。
 *
 * 私钥只保存在发布流水线的 GitHub Actions Secret `CHIRON_UPDATE_SIGNING_KEY`；
 * 发布时由 `scripts/sign-update.mjs` 对最终安装包字节签名，产出 `<installer>.sig`，
 * 客户端下载后由 `update-manifest.cjs::gateInstallerLaunch` 用它验签。
 *
 * 更换密钥对：换本文件 + 换 Secret。旧客户端只认旧公钥，无法验证新密钥签出的包
 * —— 必须先发一版同时带新公钥和旧私钥签名的版本，让用户升级后再轮换私钥。
 */
const UPDATE_PUBKEY = 'MCowBQYDK2VwAyEAmf5GJZyIvGnxCJNjwapR9GRu3CivgmqDu5HQbjbBxuc='

module.exports = {UPDATE_PUBKEY}
