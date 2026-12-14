#!/usr/bin/env node
/**
 * Node 版本漂移提醒：把"本地绿、CI 红"的常见来源变成一条能被看见的警告。
 *
 * ## 为什么需要
 *
 * `node:test` 的行为随主版本变化。一个真实案例：`runCommand` 的计时器全部
 * `unref()`（正确做法），测试用纯 EventEmitter 当假子进程 ⇒ 事件循环为空。
 * 在 Node 22 上 test runner 判定 `Promise resolution is still pending but the event
 * loop has already resolved` 并把后续用例标成 `cancelledByParent`；在 Node 24/25 上
 * 同样的用例是绿的。于是"本地全过、CI 红 10 条"。
 *
 * 口径：
 *   - 版本来源只有一处：`frontend-vue/.nvmrc`（CI 的 setup-node 也读它）；
 *   - 不一致时**只警告、不失败** —— 升级/降级是开发者的自由，但必须知道差异；
 *   - 一致时静默（不制造噪音）。
 *
 * 用法：node scripts/check-node-version.mjs
 */
import { readFileSync, existsSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { join } from 'node:path'

const ROOT = fileURLToPath(new URL('..', import.meta.url))
const NVMRC = join(ROOT, '.nvmrc')

function majorOf(version) {
  const match = /^v?(\d+)/.exec(version.trim())
  return match ? Number(match[1]) : null
}

const expected = existsSync(NVMRC) ? majorOf(readFileSync(NVMRC, 'utf8')) : null
const actual = majorOf(process.versions.node)

if (expected === null) {
  console.log('node 版本检查跳过：缺少 .nvmrc（无法确定 CI 使用的版本）')
  process.exit(0)
}

if (actual !== expected) {
  console.warn(
    `⚠️  node 版本与 CI 不一致：本地 ${process.versions.node}（主版本 ${actual}），` +
      `CI 与 .nvmrc 是 ${expected}。\n` +
      '   `node:test` 的超时/unref 语义在主版本间有差异（见 electron/__tests__/runtime-install.test.cjs 的说明），' +
      '本地绿不代表 CI 绿。\n' +
      `   切到 CI 版本：fnm use（读 .nvmrc）或 nvm use ${expected}`,
  )
  process.exit(0)
}

console.log(`node 版本检查通过：${process.versions.node} 与 .nvmrc 一致`)
