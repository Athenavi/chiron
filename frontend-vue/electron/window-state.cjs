'use strict'
/**
 * 窗口矩形持久化（`userData/window-state.json`）。
 *
 * 缺陷形态：每次启动都回到默认的 1440×900 屏幕正中。用户把窗口挪到副屏、调成自己
 * 习惯的尺寸，关掉应用再打开，一切归零 —— 对常驻型工作台来说这是每天都要重做一遍
 * 的动作。
 *
 * 三条约束决定了这个文件的形状：
 *
 *  1. **只有某个显示器还能显示它时才复用**。保存的位置来自上一次会话，中间可能拔掉了
 *     副屏、改了缩放、换了分辨率。此时那段坐标指向"什么都没有"的地方，而无边框窗口
 *     （main.cjs 里 `frame: false`）没有系统标题栏可以拖回来 —— 窗口会变成"启动了但
 *     看不见"。判据是**抓手**（标题栏那一条）必须落在某个显示器的工作区内：只看
 *     左上角是否可见是不够的，只露出右下角一像素的窗口同样拖不动。
 *
 *  2. **原子写**。临时文件 + rename：写到一半断电/崩溃时留下的是上一份完好的矩形，
 *     而不是半个 JSON（那会让下一次启动连尺寸都读不到）。
 *
 *  3. **最小化 / 全屏时不采集**。某些平台上这两种状态会把 `getNormalBounds()`
 *     报成整块屏幕，照抄回去等于把窗口永久放大到全屏尺寸。采集一律用
 *     `getNormalBounds()`，并在窗口回到普通状态之后才落盘。
 *
 * 纯 Node 模块（不 require electron），矩形判定可以被单测直接覆盖。
 */
const fs = require('node:fs')
const path = require('node:path')

/** 连续拖动窗口时的落盘节流：拖一下就写一次盘没有意义。 */
const SAVE_DELAY_MS = 400

/** 判定"还拖得动"的最小抓手：标题栏宽度与高度（CSS px）。 */
const GRAB = { width: 120, height: 40 }

/** 状态文件名（固定放在 userData 根，与 config.json 并列）。 */
function stateFile(userData) {
  const dir = String(userData || '')
  if (!dir) return ''
  return path.join(dir, 'window-state.json')
}

const whole = value => Number.isFinite(value) && Number.isInteger(value)

/**
 * 读回上次的矩形。
 *
 * 任何不像矩形的输入（缺字段、小数、负数、整个 JSON 坏掉）都返回 `null`：
 * 调用方据此走默认值。**不抛错** —— 配置文件是用户可手改的，一个坏文件不该让应用
 * 起不来，它最多让这一次启动回到默认位置。
 *
 * `x` / `y` 缺失是合法状态（平台自己决定放哪），因此允许只带尺寸。
 */
function loadState(file) {
  if (!file) return null
  try {
    const raw = JSON.parse(fs.readFileSync(file, 'utf8'))
    if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null
    if (!whole(raw.width) || !whole(raw.height) || raw.width <= 0 || raw.height <= 0) return null
    const placed = whole(raw.x) && whole(raw.y)
    return {
      ...(placed ? { x: raw.x, y: raw.y } : {}),
      width: raw.width,
      height: raw.height,
      maximized: raw.maximized === true,
    }
  } catch {
    return null
  }
}

/**
 * 落盘：写临时文件再 rename 覆盖。
 *
 * rename 在同一目录内是原子的（Windows 的 `MoveFileEx` 与 POSIX 的 `rename` 都保证
 * "要么旧内容、要么新内容"）。直接 `writeFileSync(file)` 在崩溃时可能留下半截 JSON，
 * 下次启动就退化成默认矩形 —— 恰好是这个模块要消除的体验。
 */
function saveState(file, state) {
  if (!file) throw new Error('no-state-file')
  fs.mkdirSync(path.dirname(file), { recursive: true })
  const tmp = `${file}.tmp`
  fs.writeFileSync(tmp, JSON.stringify(state), 'utf8')
  fs.renameSync(tmp, file)
}

/**
 * 保存的位置能否被某个显示器"抓得住"。
 *
 * 两条都要满足：
 *   · 抓手在水平方向上与该显示器有足够重叠（至少在它里面放得下 `GRAB.width`）；
 *   · 抓手的竖直区间完整落在该显示器的工作区内（工作区 = 扣掉任务栏/dock）。
 *
 * 返回命中的工作区，未命中返回 `null`。
 */
function grabbable(saved, areas) {
  if (!saved || saved.x === undefined || saved.y === undefined) return null
  const list = Array.isArray(areas) ? areas : []
  return (
    list.find(area => {
      if (!area) return false
      const across = Math.min(saved.x + saved.width, area.x + area.width) - Math.max(saved.x, area.x)
      const enoughWidth = across >= Math.min(GRAB.width, saved.width)
      const grabTop = saved.y
      const grabBottom = saved.y + Math.min(GRAB.height, saved.height)
      return enoughWidth && grabTop >= area.y && grabBottom <= area.y + area.height
    }) || null
  )
}

/**
 * 算出这次该用什么矩形开店。
 *
 * - 没有保存值 ⇒ 默认矩形（`fallback`）。
 * - 保存的位置还看得见 ⇒ 用它，并把尺寸收进那块显示器（换了更小的屏之后，
 *   保存的 1440 宽会溢出）；位置再往里挪，直到整窗都在工作区内。
 * - 保存的位置已经没人看得见 ⇒ 只保留**尺寸**（按主显示器收敛），位置交给平台。
 * - 最后统一不小于 `min`（`minWidth`/`minHeight`），否则 BrowserWindow 会把它们当成
 *   一次无效的构造参数。
 *
 * 返回值里 `maximized` 必须由调用方消费（建完窗口再 `maximize()`），不能塞进
 * BrowserWindow 的构造参数 —— 它不认这个键。
 */
function placement({ saved, areas, primary, fallback, min } = {}) {
  const base = { ...(fallback || {}) }
  const minimum = { width: Number(min?.width) || 0, height: Number(min?.height) || 0 }
  if (!saved) return { ...base, maximized: false }

  const home = grabbable(saved, areas)
  const area = home || primary
  const clamp = (value, lo, span) => Math.max(lo, Math.min(value, lo + span))
  // area 缺失（display 子系统还没就绪）时不猜：直接用默认矩形。
  if (!area || !Number.isFinite(area.width) || !Number.isFinite(area.height)) {
    return { ...base, maximized: saved.maximized === true }
  }

  const width = Math.max(minimum.width, Math.min(saved.width, area.width))
  const height = Math.max(minimum.height, Math.min(saved.height, area.height))
  if (!home) return { width, height, maximized: saved.maximized === true }

  return {
    x: Math.round(clamp(saved.x, area.x, area.width - width)),
    y: Math.round(clamp(saved.y, area.y, area.height - height)),
    width: Math.round(width),
    height: Math.round(height),
    maximized: saved.maximized === true,
  }
}

/**
 * 这个窗口此刻的矩形是否有意义。
 *
 * 最小化 / 全屏时某些平台会把屏幕尺寸当成 normal bounds 报出来，照抄回去等于
 * "下次启动就是全屏"。这两个状态下不采集，等窗口回到普通状态再说。
 */
const settled = win => !win.isMinimized() && !win.isFullScreen()

/** 采集：一律用 normal bounds，最大化状态单独记一个布尔。 */
function capture(win) {
  return { ...win.getNormalBounds(), maximized: win.isMaximized() }
}

/**
 * 开始跟踪一个窗口的矩形，返回一个"立刻落盘"的函数（退出前调用）。
 *
 * 事件覆盖 resize / move / maximize / unmaximize：Aero Snap、Win+方向键都只会
 * 触发 resize，只听 maximize 会漏掉"贴边半屏"。写盘节流到 `SAVE_DELAY_MS`，
 * 并且**关闭时再写一次**（用户在本次会话里最后改的那一下必须留下）。
 *
 * 写盘失败只吞掉：一个没保存上的矩形，代价是下次启动回到默认尺寸，不该让它变成
 * 建窗失败的异常。
 */
function track(win, file, options = {}) {
  const delay = Number.isFinite(options.delay) ? options.delay : SAVE_DELAY_MS
  const schedule = options.timer || setTimeout
  const unschedule = options.untimer || clearTimeout
  let pending = null

  const flush = () => {
    pending = null
    if (!win || win.isDestroyed() || !settled(win)) return
    try {
      saveState(file, capture(win))
    } catch {
      /* 见函数注释：保存失败不是窗口的错 */
    }
  }

  const later = () => {
    if (pending) unschedule(pending)
    pending = schedule(flush, delay)
  }

  for (const event of ['resize', 'move', 'maximize', 'unmaximize']) win.on(event, later)
  // 'close' 在「关窗收进托盘」的流程里也会派发（close 被 preventDefault 之后仍算一次
  // 关闭意图），所以这里能拿到"用户不看了"这个时机的矩形。
  win.on('close', () => {
    if (pending) unschedule(pending)
    flush()
  })

  return flush
}

module.exports = {
  SAVE_DELAY_MS,
  GRAB,
  stateFile,
  loadState,
  saveState,
  grabbable,
  placement,
  track,
}
