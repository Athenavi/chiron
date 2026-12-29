#!/usr/bin/env node
/**
 * 把版本号同步为指定 tag / 版本号：
 *   - frontend-vue/package.json
 *   - python-engine/pyproject.toml（[project].version）
 *
 * 用法：
 *   node scripts/set-version.mjs v1.261215.1
 *   node scripts/set-version.mjs V0.1.261025.01
 *   node scripts/set-version.mjs --check v1.261215.1
 *
 * 版本号唯一真相是 git tag（v/V 前缀会去掉）。CI 在 tag 发布打包前用它给
 * 产物版本盖章（产物名 / app version / Release 标题三者一致）；发布成功后再由
 * desktop.yml 的 sync-version job 把更新提交回默认分支，避免仓库里的 version 长期滞后。
 * python-engine/pyproject.toml 与前端共享同一个 Release 版本，避免两处版本号漂移。
 */
import fs from 'node:fs'
import path from 'node:path'
import {fileURLToPath} from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO_ROOT = path.resolve(HERE, '..', '..')
export const PACKAGE_JSON_PATH = path.resolve(HERE, '..', 'package.json')
export const PYPROJECT_PATH = path.resolve(REPO_ROOT, 'python-engine', 'pyproject.toml')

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

/**
 * 就地更新 pyproject.toml 中 [project] 表的 version，其余字节保持不变。
 *
 * 只在 `[project]` 段内匹配，避免误改 `[build-system]` 等其它表里的同名字段；
 * 不用 TOML 序列化库重写整个文件（会丢注释、重排格式，让版本提交的 diff 失真）。
 */
export function stampPyprojectVersion(rawVersion, pyprojectPath = PYPROJECT_PATH) {
    const version = normalizeVersion(rawVersion)
    const raw = fs.readFileSync(pyprojectPath, 'utf8')
    const lines = raw.split('\n')
    let section = ''
    let before = ''
    let replaced = false
    for (let i = 0; i < lines.length; i += 1) {
        const header = /^\s*\[([^\]]+)\]\s*$/.exec(lines[i])
        if (header) {
            section = header[1].trim()
            continue
        }
        if (section !== 'project') continue
        const match = /^(\s*version\s*=\s*)(["'])([^"']*)\2(\s*(?:#.*)?)$/.exec(lines[i])
        if (!match) continue
        before = match[3]
        lines[i] = `${match[1]}${match[2]}${version}${match[2]}${match[4]}`
        replaced = true
        break
    }
    if (!replaced) {
        throw new Error(`pyproject.toml 缺少 [project] version：${pyprojectPath}`)
    }
    if (before === version) return {before, after: version, changed: false}
    fs.writeFileSync(pyprojectPath, lines.join('\n'), 'utf8')
    return {before, after: version, changed: true}
}

/** 同时同步 package.json 与 python-engine/pyproject.toml 的 version。 */
export function stampVersions(rawVersion, options = {}) {
    const packageJsonPath = options.packageJsonPath ?? PACKAGE_JSON_PATH
    const pyprojectPath = options.pyprojectPath ?? PYPROJECT_PATH
    return {
        packageJson: stampPackageVersion(rawVersion, packageJsonPath),
        pyproject: stampPyprojectVersion(rawVersion, pyprojectPath),
    }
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
            const pyproject = fs.readFileSync(PYPROJECT_PATH, 'utf8')
            const mismatch = []
            if (pkg.version !== target) mismatch.push(`package.json=${pkg.version}`)
            const pyMatch = /^\s*version\s*=\s*["']([^"']*)["']/m.exec(
                pyproject.slice(pyproject.indexOf('[project]')),
            )
            if (!pyMatch || pyMatch[1] !== target) {
                mismatch.push(`pyproject.toml=${pyMatch ? pyMatch[1] : '（缺少 [project] version）'}`)
            }
            if (mismatch.length > 0) {
                console.error(`version 不一致：${mismatch.join('，')}，期望=${target}`)
                return 1
            }
            console.log(`version ok: ${target}`)
            return 0
        }
        const result = stampVersions(rest[0])
        for (const [label, item] of [
            ['package.json', result.packageJson],
            ['pyproject.toml', result.pyproject],
        ]) {
            console.log(`${label}: ${item.changed ? `${item.before} -> ${item.after}` : `unchanged (${item.after})`}`)
        }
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
