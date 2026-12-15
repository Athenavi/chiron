#!/usr/bin/env node
/**
 * 把 frontend-vue/package.json 的 version 同步为指定 tag / 版本号。
 *
 * 用法：
 *   node scripts/set-version.mjs v1.261215.1
 *   node scripts/set-version.mjs V0.1.261025.01
 *   node scripts/set-version.mjs --check v1.261215.1
 *
 * 版本号唯一真相是 git tag（v/V 前缀会去掉）。CI 在 tag 发布打包前用它给
 * package.json 盖章（产物名 / app version / Release 标题三者一致）；发布成功后再由
 * desktop.yml 的 sync-version job 把更新提交回默认分支，避免仓库里的 version 长期滞后。
 */
import fs from 'node:fs'
import path from 'node:path'
import {fileURLToPath} from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
export const PACKAGE_JSON_PATH = path.resolve(HERE, '..', 'package.json')

/** 去掉前导 v/V 并校验版本形状（兼容本仓三段 1.261215.1 与四段 0.1.261025.01）。 */
export function normalizeVersion(raw) {
    const version = String(raw ?? '').trim().replace(/^[vV]/, '')
    if (!version) {
        throw new Error('缺少版本号（用法：node scripts/set-version.mjs v1.261215.1）')
    }
    if (!/^\d+\.\d+\.\d+(?:\.\d+)?(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
        throw new Error(`非法版本号：${raw}（期望 vX.Y.Z 或 X.Y.Z，如 v1.261215.1 / v0.1.261025.01）`)
    }
    return version
}

/** 就地更新 package.json 的 version；返回前后值和是否真的发生变化。 */
export function stampPackageVersion(rawVersion, packageJsonPath = PACKAGE_JSON_PATH) {
    const version = normalizeVersion(rawVersion)
    const raw = fs.readFileSync(packageJsonPath, 'utf8')
    const pkg = JSON.parse(raw)
    const before = typeof pkg.version === 'string' ? pkg.version : ''
    if (before === version) return {before, after: version, changed: false}
    pkg.version = version
    fs.writeFileSync(packageJsonPath, `${JSON.stringify(pkg, null, 2)}\n`, 'utf8')
    return {before, after: version, changed: true}
}

function main(argv) {
    let check = false
    const rest = []
    for (const arg of argv) {
        if (arg === '--check') check = true
        else if (arg === '-h' || arg === '--help') {
            console.log('用法: node scripts/set-version.mjs [--check] <tag|version>')
            return 0
        } else rest.push(arg)
    }
    if (rest.length !== 1) {
        console.error('用法: node scripts/set-version.mjs [--check] <tag|version>')
        return 2
    }
    try {
        const target = normalizeVersion(rest[0])
        if (check) {
            const pkg = JSON.parse(fs.readFileSync(PACKAGE_JSON_PATH, 'utf8'))
            if (pkg.version !== target) {
                console.error(`version 不一致：package.json=${pkg.version}，期望=${target}`)
                return 1
            }
            console.log(`version ok: ${target}`)
            return 0
        }
        const {before, after, changed} = stampPackageVersion(rest[0])
        console.log(changed ? `version: ${before} -> ${after}` : `version unchanged: ${after}`)
        return 0
    } catch (err) {
        console.error(err instanceof Error ? err.message : String(err))
        return 1
    }
}

const invokedPath = process.argv[1] ? path.resolve(process.argv[1]) : ''
if (invokedPath === fileURLToPath(import.meta.url)) {
    process.exitCode = main(process.argv.slice(2))
}
