/**
 * 构建独立更新应用器 `chiron-updater.exe`。
 *
 * 与 `build-gateway.mjs` 同一套约束：
 *   - 产物落 `frontend-vue/assets/updater/`（electron-builder 从这里装进 resources 根）；
 *   - 固定 `GOOS=windows GOARCH=amd64 CGO_ENABLED=0` —— 只发布 Windows x64 安装包，
 *     且 updater 必须能在没有控制台、没有 Go 工具链的用户机上独立运行；
 *   - `-mod=mod`：仓库的 `vendor/` 缺 modules.txt，不加它 Go 直接报 inconsistent vendoring；
 *   - 失败一律抛错（找不到 go / 退出码非零 / 产物缺失或为空），不许静默跳过。
 *
 * 用法：`node scripts/build-updater.mjs`；可用 GO_BIN / GOOS / GOARCH 覆盖。
 */

import fs from 'node:fs'
import path from 'node:path'
import {spawnSync} from 'node:child_process'
import {fileURLToPath} from 'node:url'

export const UPDATER_PACKAGE = './cmd/chiron-updater'
export const UPDATER_OUTPUT_DIR = 'assets/updater'
export const UPDATER_ARTIFACT = 'chiron-updater.exe'
export const UPDATER_GOOS = 'windows'
export const UPDATER_GOARCH = 'amd64'

export function updaterOutputDir(root) {
    return path.join(root, 'frontend-vue', ...UPDATER_OUTPUT_DIR.split('/'))
}

export function planUpdaterBuild({
                                     root,
                                     goos = UPDATER_GOOS,
                                     goarch = UPDATER_GOARCH,
                                     goBin = 'go',
                                 } = {}) {
    const cwd = path.resolve(root || defaultRepoRoot())
    const dir = updaterOutputDir(cwd)
    const output = path.join(dir, UPDATER_ARTIFACT)
    return {
        goBin,
        cwd,
        dir,
        output,
        size: 0,
        goos,
        goarch,
        args: ['build', '-mod=mod', '-ldflags', '-s -w', '-o', output, UPDATER_PACKAGE],
        env: {
            CGO_ENABLED: '0',
            GOOS: goos,
            GOARCH: goarch,
        },
    }
}

export function defaultRepoRoot() {
    // frontend-vue/scripts/build-updater.mjs → 仓库根
    return path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
}

/** 检查产物是否真实存在且非空。 */
export function inspectArtifact(output) {
    try {
        const st = fs.statSync(output)
        if (!st.isFile() || st.size <= 0) return {ok: false, size: st.size}
        return {ok: true, size: st.size}
    } catch {
        return {ok: false, size: 0}
    }
}

export function buildUpdater(input = {}) {
    const plan = planUpdaterBuild(input)
    fs.mkdirSync(plan.dir, {recursive: true})
    const result = spawnSync(plan.goBin, plan.args, {
        cwd: plan.cwd,
        stdio: 'inherit',
        env: {...process.env, ...plan.env},
    })
    if (result.error) {
        throw new Error(`构建 chiron-updater 失败（找不到 go？不能跳过）：${result.error.message}`)
    }
    if (result.status !== 0) {
        throw new Error(`构建 chiron-updater 失败：go build 退出码 ${result.status}`)
    }
    const check = inspectArtifact(plan.output)
    if (!check.ok) {
        throw new Error(`构建 chiron-updater 失败：产物缺失或为空 ${plan.output}`)
    }
    return {...plan, size: check.size}
}

function main() {
    const {goos, goarch, goBin} = {
        goos: process.env.GOOS && process.env.GOOS !== process.platform ? process.env.GOOS : UPDATER_GOOS,
        goarch: process.env.GOARCH || UPDATER_GOARCH,
        goBin: process.env.GO_BIN || 'go',
    }
    // GOOS/GOARCH 由 planUpdaterBuild 统一写入子进程 env；这里只透传显式覆盖值
    const built = buildUpdater({
        root: defaultRepoRoot(),
        goos: process.env.GOOS || goos,
        goarch,
        goBin,
    })
    console.error(`更新应用器已就位：${built.output}（${built.size} 字节，${built.goos}/${built.goarch}）`)
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
    try {
        main()
    } catch (err) {
        console.error(`::error::${err instanceof Error ? err.message : String(err)}`)
        process.exitCode = 1
    }
}
