'use strict'
/**
 * 运行时自查数据：GPU 合成状态 + 各进程内存占用。
 *
 * 为什么需要：用户报「白屏 / 花屏 / 界面卡顿」时，桌面壳这边**一条可查的数据都没有**。
 * 日志里只有加载失败与渲染进程崩溃（见 main.cjs 的 did-fail-load /
 * render-process-gone），但那已经是"事后";最常见的一类（GPU 合成降级到软件渲染，
 * 一切正常只是慢）在日志里完全不留痕。
 *
 * 两条硬约束：
 *
 *  1. **只上报，不解释**。`app.getGPUFeatureStatus()` 返回的是 Chromium 内部的
 *     状态字符串（`enabled` / `disabled_off` / `unavailable_software` …），Electron
 *     文档明确说它只在 `gpu-info-update` 之后可用、且不保证取值域。壳里把它翻成
 *     "你的显卡被禁用了"这类结论，一旦取值域变化就会误导用户 —— 所以这里原样透传，
 *     由人来判断。
 *
 *  2. **不读 pid / 进程名 / 命令行**。`app.getAppMetrics()` 里这些字段都有，但它们
 *     对排障没有增益（壳里能起的进程就那几个），而一旦经由 IPC 过到渲染进程，就
 *     变成"本地进程清单"这条不该存在的能力。这里只保留**类型（收敛成四个词）、
 *     工作集、私有字节**三个量。
 *
 * 纯 Node 模块（不 require electron）：行/字段的收敛规则可以被单测直接覆盖。
 */

/** `getGPUFeatureStatus()` 里允许透传的键。其余一律不出去（取值域不保证）。 */
const GPU_FEATURE_KEYS = [
  'gpu_compositing',
  'gpu_device',
  'rasterization',
  '2d_canvas',
  'canvas_oop_rasterization',
  'multiple_raster_threads',
  'webgl',
  'webgl2',
  'video_decode',
  'video_encode',
  'vulkan',
  'opengl',
]

/** 状态字符串的上限：它们是枚举值，理论上很短，这里防的是"被替换成一整段错误信息"。 */
const MAX_STATUS_LENGTH = 64

/** `getAppMetrics()` 的元素上限：核显机器十几个进程很常见，再多对排障没有帮助。 */
const MAX_MEMORY_ROWS = 11

/** Electron 的 `metric.type` → 四个固定词。未知类型一律 `utility`。 */
const PROCESS_TYPES = {
  Browser: 'browser',
  Tab: 'renderer',
  GPU: 'gpu',
  Utility: 'utility',
  Zygote: 'utility',
  Sandbox: 'utility',
  PepperPlugin: 'utility',
  NetworkService: 'utility',
}

/** KB 收敛：非法/负值归零，超界截断到 int32 上限（避免 JSON 里出现 1e+308 这种值）。 */
const kb = value => {
  const n = Number(value)
  if (!Number.isFinite(n) || n <= 0) return 0
  return Math.min(Math.round(n), 2 ** 31 - 1)
}

const status = value => {
  const text = typeof value === 'string' ? value : String(value ?? '')
  return text.slice(0, MAX_STATUS_LENGTH)
}

/**
 * GPU 报告。
 *
 * @param {object} options
 * @param {{ getGPUFeatureStatus?: Function }} options.app Electron app（缺失时降级为空报告）
 * @param {string[]} [options.argv] 本次启动的命令行（只用来判断有没有 `--disable-gpu`）
 * @param {string} [options.disableGpuEnv] 环境变量值（`'1'` 表示显式关闭）
 * @returns {{ ok: boolean, features: Record<string,string>, disabledBy: string }}
 *   `disabledBy` 只说明**本次启动是否被显式关掉 GPU**以及来源：`''` / `flag` / `env`，
 *   不做任何推断（"是不是因此变慢"由人判断）。
 */
function graphicsReport({ app, argv, disableGpuEnv } = {}) {
  const features = {}
  let ok = false
  try {
    const raw = app && typeof app.getGPUFeatureStatus === 'function' ? app.getGPUFeatureStatus() : null
    if (raw && typeof raw === 'object') {
      for (const key of GPU_FEATURE_KEYS) {
        if (Object.hasOwn(raw, key)) features[key] = status(raw[key])
      }
      ok = true
    }
  } catch {
    // 还没到 gpu-info-update：只报"没拿到"，不报原因
  }
  const args = Array.isArray(argv) ? argv : []
  const disabledBy = args.includes('--disable-gpu')
    ? 'flag'
    : String(disableGpuEnv || '') === '1'
      ? 'env'
      : ''
  return { ok, features, disabledBy }
}

/**
 * 进程内存行。`getAppMetrics()` 的裁剪视图。
 *
 * @param {Array<{type?: string, memory?: {workingSetSize?: number, privateBytes?: number}}>} metrics
 * @returns {Array<{process: string, workingSetKB: number, privateKB: number}>}
 */
function processMemoryRows(metrics) {
  const list = Array.isArray(metrics) ? metrics : []
  return list.slice(0, MAX_MEMORY_ROWS).map(metric => ({
    process: PROCESS_TYPES[status(metric?.type)] || 'utility',
    workingSetKB: kb(metric?.memory?.workingSetSize),
    privateKB: kb(metric?.memory?.privateBytes),
  }))
}

module.exports = {
  GPU_FEATURE_KEYS,
  MAX_STATUS_LENGTH,
  MAX_MEMORY_ROWS,
  PROCESS_TYPES,
  graphicsReport,
  processMemoryRows,
}
