'use strict'
/**
 * 回归测试：「双击后 15 秒才进应用，启动加载动画没出现」。
 *
 * 根因：主窗口要等本地后端就绪后才 createWindow，这段空窗期屏幕上什么都没有。
 * 修复是在 whenReady 最前面先亮启动加载窗（splash），复用 index.html 的
 * .boot-loader 动画，并用独立内存 session 挡掉脚本请求（只跑首帧 CSS 动画）。
 *
 * 这里锁两部分：
 *   1. 源码断言：创建时机、拦截规则、安全的 webPreferences、显示/关闭生命周期；
 *   2. 真实 Electron 探针：脱离主进程跑同一套拦截 + 页面加载，确认
 *      .boot-loader 可见、动画确实在跑、主应用脚本没有把页面接管掉。
 */
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const os = require('node:os')
const path = require('node:path')
const {spawnSync} = require('node:child_process')

const MAIN = path.join(__dirname, '..', 'main.cjs')
const SOURCE = fs.readFileSync(MAIN, 'utf8')

function stripComments(code) {
    return code
        .replace(/\/\*[\s\S]*?\*\//g, '')
        .replace(/^\s*\/\/.*$/gm, '')
}

function functionBody(name) {
    const start = SOURCE.indexOf(`function ${name}(`)
    assert.ok(start > 0, `找不到 ${name} 的定义`)
    const end = SOURCE.indexOf('\n}', start)
    assert.ok(end > start, `找不到 ${name} 的结尾`)
    return SOURCE.slice(start, end + 2)
}

test.describe('启动加载窗源码契约', () => {
    test.it('★ whenReady 中最先建 splash，且抢在一切 await（模式选择）之前', () => {
        const readyStart = SOURCE.indexOf('app.whenReady().then')
        assert.ok(readyStart > 0, '找不到 app.whenReady() 注册')
        const readyEnd = SOURCE.indexOf("app.on('window-all-closed'", readyStart)
        assert.ok(readyEnd > readyStart, '找不到 whenReady 的结尾')
        const body = stripComments(SOURCE.slice(readyStart, readyEnd))

        const splashIndex = body.indexOf('openSplashWindow()')
        const askIndex = body.indexOf('askInitialMode(')
        assert.ok(splashIndex > 0, 'whenReady 中必须调用 openSplashWindow()')
        assert.ok(askIndex > splashIndex, 'openSplashWindow() 必须在首启模式选择之前调用')
        assert.doesNotMatch(
            body.slice(0, splashIndex),
            /\bawait\b/,
            'openSplashWindow() 之前不能有 await，否则启动期仍会出现无窗口空档'
        )
    })

    test.it('加载窗使用独立内存 session，挡掉脚本请求但没有 preload 能力面', () => {
        assert.match(SOURCE, /const SPLASH_PARTITION = 'chiron-splash'/, 'splash 必须使用独立分区')
        const partitionDecl = SOURCE.match(/const SPLASH_PARTITION = '([^']+)'/)
        assert.ok(partitionDecl, '找不到 SPLASH_PARTITION 常量')
        assert.doesNotMatch(
            partitionDecl[1],
            /^persist:/,
            'splash 分区必须在内存中（不能写盘持久化）'
        )

        const body = stripComments(functionBody('openSplashWindow'))
        assert.match(body, /session\.fromPartition\(SPLASH_PARTITION\)/, '必须使用 splash 分区 session')
        assert.match(
            body,
            /details\.resourceType === 'script'/,
            'webRequest 必须按 resourceType 拦截脚本请求'
        )
        assert.match(body, /cancel\s*:\s*details\.resourceType === 'script'/, '脚本请求必须被 cancel')
        assert.match(body, /partition:\s*SPLASH_PARTITION/, 'BrowserWindow 必须挂到 splash 分区')
        assert.match(body, /contextIsolation:\s*true/, 'splash 必须开启 contextIsolation')
        assert.match(body, /nodeIntegration:\s*false/, 'splash 不得开启 nodeIntegration')
        assert.match(body, /sandbox:\s*true/, 'splash 必须开启 sandbox')
        assert.doesNotMatch(body, /\bpreload\s*:/, 'splash 没有 IPC 能力面，不应挂 preload')
    })

    test.it('页面优先用 dist/index.html，未构建时回退源码 index.html', () => {
        const body = stripComments(functionBody('openSplashWindow'))
        assert.match(body, /path\.join\(__dirname, '\.\.', 'dist', 'index\.html'\)/, '应优先指向 dist/index.html')
        assert.match(body, /fs\.existsSync\(builtPage\)\s*\?\s*builtPage/, 'dist 不存在时应回退')
        assert.match(body, /path\.join\(__dirname, '\.\.', 'index\.html'\)/, '回退路径应是源码 index.html')
    })

    test.it('ready-to-show 显示并记录耗时，另有不超过 2.5s 的兜底显示', () => {
        const body = stripComments(functionBody('openSplashWindow'))
        assert.match(body, /win\.once\('ready-to-show',\s*reveal\)/, '必须在 ready-to-show 时 reveal')
        assert.match(body, /win\.show\(\)/, 'reveal 必须调用 show()')
        const fallback = body.match(/setTimeout\(reveal,\s*(\d+)\)/)
        assert.ok(fallback, '必须有兜底 reveal 定时器，避免渲染首帧慢时窗口一直不显示')
        assert.ok(
            Number(fallback[1]) <= 2500,
            `兜底延迟 ${fallback[1]}ms 超过了"双击后 2.5s 内显示"的要求`
        )
    })

    test.it('★ 主窗口 / 安装窗 ready-to-show 时关闭 splash，且顺序是先关后显', () => {
        for (const [marker, showCall] of [
            ["mainWindow.once('ready-to-show'", 'mainWindow.show()'],
            ["installWindow.once('ready-to-show'", 'installWindow.show()'],
        ]) {
            const start = SOURCE.indexOf(marker)
            assert.ok(start > 0, `找不到 ${marker}`)
            const end = SOURCE.indexOf('\n  })', start)
            assert.ok(end > start, `找不到 ${marker} 处理器的结尾`)
            const block = stripComments(SOURCE.slice(start, end))
            const closeIndex = block.indexOf('closeSplashWindow()')
            const showIndex = block.indexOf(showCall)
            assert.ok(closeIndex >= 0, `${marker} 必须调用 closeSplashWindow()`)
            assert.ok(showIndex > closeIndex, `${marker} 必须先关 splash 再显示目标窗口`)
        }
    })

    test.it('closeSplashWindow 清理状态/定时器并销毁窗口；退出流程也会清理', () => {
        const closeBody = stripComments(functionBody('closeSplashWindow'))
        assert.match(closeBody, /splashWindow = null/, '关闭时必须清空 splashWindow')
        assert.match(closeBody, /clearTimeout\(splashRevealTimer\)/, '关闭时必须清理兜底定时器')
        assert.match(closeBody, /win\.destroy\(\)/, '关闭时必须销毁窗口')

        const quitStart = SOURCE.indexOf("app.on('before-quit'")
        assert.ok(quitStart > 0, '找不到 before-quit 注册')
        const quitBlock = stripComments(SOURCE.slice(quitStart, quitStart + 1200))
        assert.match(quitBlock, /closeSplashWindow\(\)/, 'before-quit 必须关闭 splash，避免退出时残留窗口')
    })
})

test.describe('真实 Electron 探针：splash 页面动画与脚本拦截', () => {
    const probeDir = fs.mkdtempSync(path.join(os.tmpdir(), 'chiron-splash-'))
    const probeFile = path.join(probeDir, 'probe.cjs')
    const frontendRoot = path.join(__dirname, '..', '..')
    const builtPage = path.join(frontendRoot, 'dist', 'index.html')
    const sourcePage = path.join(frontendRoot, 'index.html')
    const page = fs.existsSync(builtPage) ? builtPage : sourcePage
    const electronExe = path.join(frontendRoot, 'node_modules', 'electron', 'dist', 'electron.exe')
    const electronBin = path.join(frontendRoot, 'node_modules', '.bin', 'electron')

    fs.writeFileSync(
        probeFile,
        `
    const { app, BrowserWindow, session } = require('electron')
    const fs = require('node:fs')
    const path = require('node:path')
    const PAGE = ${JSON.stringify(page)}
    app.whenReady().then(async () => {
      const partition = 'chiron-splash-probe-' + process.pid
      const ses = session.fromPartition(partition)
      let blockedScripts = 0
      ses.webRequest.onBeforeRequest({ urls: ['<all_urls>'] }, (details, cb) => {
        if (details.resourceType === 'script') {
          blockedScripts++
          cb({ cancel: true })
          return
        }
        cb({})
      })
      const win = new BrowserWindow({
        width: 420,
        height: 420,
        frame: false,
        show: false,
        webPreferences: {
          partition,
          contextIsolation: true,
          nodeIntegration: false,
          sandbox: true,
        },
      })
      let shownByReady = false
      win.once('ready-to-show', () => {
        shownByReady = true
        win.show()
      })
      await win.loadFile(PAGE).catch(() => {})
      // 等首帧就绪（最多 3s），再留出 400ms 让 CSS 动画跑起来。
      // 固定 sleep 在高负载机器上偶发抢跑，会把「慢」误判成「ready-to-show 没触发」。
      await Promise.race([
        new Promise((r) => (shownByReady ? r() : win.once('ready-to-show', () => r()))),
        new Promise((r) => { setTimeout(r, 3000) }),
      ])
      await new Promise((r) => setTimeout(r, 400))
      const state = await win.webContents.executeJavaScript(\`(() => {
        const loader = document.querySelector('.boot-loader')
        const appEl = document.querySelector('#app')
        const rect = loader && loader.getBoundingClientRect()
        const arc = document.querySelector('.boot-loader__arc')
        const animations = document.getAnimations
          ? document.getAnimations().map((a) => a.animationName || a.id)
          : []
        return {
          hasLoader: !!loader,
          loaderVisible: !!rect && rect.width > 0 && rect.height > 0 &&
            getComputedStyle(loader).visibility !== 'hidden',
          arcAnimation: arc ? getComputedStyle(arc).animationName : '',
          animations,
          vueMounted: !!(appEl && appEl.__vue_app__),
        }
      })()\`)
      console.log('SPLASH_PROBE=' + JSON.stringify({
        page: path.basename(PAGE),
        ...state,
        blockedScripts,
        shownByReady,
        visible: win.isVisible(),
      }))
      app.exit(0)
    }).catch((err) => {
      console.log('SPLASH_PROBE_ERR=' + (err && err.stack ? err.stack : err))
      app.exit(1)
    })
    `,
        'utf8'
    )

    test.it('★ .boot-loader 首帧动画可见且在运行，主应用脚本请求被拦下', {timeout: 60000}, () => {
        const exe = fs.existsSync(electronExe) ? electronExe : electronBin
        if (!fs.existsSync(exe)) return // 没装 electron 的机器跳过，不把环境缺失当成失败
        const env = {...process.env, ELECTRON_ENABLE_LOGGING: '0'}
        delete env.ELECTRON_RUN_AS_NODE
        const r = spawnSync(exe, [probeFile, '--no-sandbox'], {
            encoding: 'utf8',
            timeout: 50000,
            env,
        })
        try {
            fs.rmSync(probeDir, {recursive: true, force: true})
        } catch {
            /* Electron 退出后文件句柄偶尔晚释放，临时目录留给系统清理 */
        }
        const out = String(r.stdout || '') + String(r.stderr || '')
        assert.doesNotMatch(out, /SPLASH_PROBE_ERR=/, `探针抛错：${out.slice(-1200)}`)
        const m = out.match(/SPLASH_PROBE=(\{.*\})/)
        assert.ok(m, `探针没有输出结果：${out.slice(-1200)}`)
        const result = JSON.parse(m[1])
        assert.equal(result.hasLoader, true, '加载页缺少 .boot-loader 结构')
        assert.equal(result.loaderVisible, true, '.boot-loader 不可见（宽高或 visibility 异常）')
        assert.equal(result.shownByReady, true, 'ready-to-show 没有触发，启动窗无法及时显示')
        assert.equal(result.visible, true, '加载窗没有真正 show()')
        assert.equal(result.arcAnimation, 'boot-spin', '.boot-loader__arc 的旋转动画没有运行')
        assert.ok(
            result.animations.includes('boot-spin'),
            `document.getAnimations() 未包含 boot-spin：${JSON.stringify(result.animations)}`
        )
        assert.ok(result.blockedScripts >= 1, '主应用脚本请求没有被拦截')
        assert.equal(result.vueMounted, false, 'Vue 主应用被启动了，启动加载窗应只跑首帧动画')
    })
})
