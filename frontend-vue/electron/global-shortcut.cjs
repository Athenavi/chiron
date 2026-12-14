'use strict'
/**
 * 可配置的全局快捷键（「快速提问」）。
 *
 * 缺陷形态：`CommandOrControl+Alt+Space` 硬编码在 main.cjs 里。两个后果都很具体：
 *
 *   1. **被占用时用户无从得知**。`globalShortcut.register()` 返回 false（输入法、录屏
 *      工具、Windows 自带截图都爱占 Ctrl+Alt+Space），旧实现只往日志里写一行 warn，
 *      界面上什么都不显示 —— 用户按下去没反应，只会以为"这个功能坏了"。
 *   2. **改不了**。笔记本外接键盘、macOS 与 Windows 的习惯键位不同，用户没有出路。
 *
 * 所以这里给出一份**带回执的**状态机：`registered` / `disabled`（用户清空）/
 * `unavailable`（系统里已被别人占用）/ `invalid`（accelerator 格式不对）/ `save`（写盘失败）。
 * 渲染层据此能说"这个组合被别的程序占了，换一个"，而不是只能沉默。
 *
 * 本模块不 require electron：`globalShortcut` 由调用方注入，判定逻辑可以被单测覆盖。
 */

/** 出厂绑定。与旧硬编码值一致：老用户升级上来行为不变。 */
const DEFAULT_BINDING = 'CommandOrControl+Alt+Space'

/** 绑定串长度上限：accelerator 是枚举式的短串，超过这个长度只可能是脏输入。 */
const MAX_BINDING_LENGTH = 128

/**
 * Electron accelerator 的修饰键词表。
 *
 * 不能只校验"格式像"。一个**没有修饰键**的绑定（例如 `F5` 或 `A`）在
 * `globalShortcut.register` 时不一定失败，但它会把整个系统里那个键吃掉 ——
 * 用户从此在任何程序里按 F5 都被 Chiron 接走。所以要求至少带一个修饰键。
 */
const MODIFIER_WORDS = [
  'CommandOrControl',
  'CmdOrCtrl',
  'Command',
  'Cmd',
  'Control',
  'Ctrl',
  'Alt',
  'Option',
  'AltGr',
  'Shift',
  'Super',
  'Meta',
]

const modifierPattern = new RegExp(`^(${MODIFIER_WORDS.join('|')})$`, 'i')

/**
 * 收敛一个用户输入的绑定串。
 *
 * @param {unknown} value
 * @returns {{ ok: boolean, binding: string, reason?: string }}
 *   `ok=false` 时 `reason` ∈ `not-a-string` / `too-long` / `no-key` / `no-modifier`。
 *   `binding` 在 ok 时是**规范化后的**取值（去空白），空串表示"用户要关掉它"，
 *   这是合法状态（`disabled`），不是错误。
 */
function normalizeBinding(value) {
  if (typeof value !== 'string') return { ok: false, binding: '', reason: 'not-a-string' }
  if (value.length > MAX_BINDING_LENGTH) return { ok: false, binding: '', reason: 'too-long' }
  const binding = value.trim().replace(/\s+/g, '')
  if (!binding) return { ok: true, binding: '' }
  const parts = binding.split('+')
  // 末尾必须是主键（`Ctrl+Alt+` 这种尾随加号会切出一个空段）
  const key = parts[parts.length - 1]
  if (!key) return { ok: false, binding: '', reason: 'no-key' }
  const modifiers = parts.slice(0, -1)
  if (modifiers.length === 0) return { ok: false, binding: '', reason: 'no-modifier' }
  if (!modifiers.every(part => modifierPattern.test(part))) {
    return { ok: false, binding: '', reason: 'no-modifier' }
  }
  // 保留用户写法的原始大小写，只把修饰键统一成 Electron 认的标准名。
  const canonical = modifiers.map(part => {
    const lower = part.toLowerCase()
    if (lower === 'cmdorctrl' || lower === 'commandorcontrol') return 'CommandOrControl'
    if (lower === 'cmd' || lower === 'command') return 'Command'
    if (lower === 'ctrl' || lower === 'control') return 'Control'
    if (lower === 'option' || lower === 'alt') return 'Alt'
    if (lower === 'super' || lower === 'meta') return 'Super'
    if (lower === 'altgr') return 'AltGr'
    return 'Shift'
  })
  return { ok: true, binding: [...canonical, key].join('+') }
}

/**
 * 绑定状态机。
 *
 * @param {object} options
 * @param {{ register: Function, unregister: Function, isRegistered?: Function }} options.globalShortcut
 * @param {string} [options.binding] 启动时从配置读到的绑定
 * @param {(binding: string) => void} [options.save] 持久化（`apply` 时用；`start` 不写盘）
 * @param {() => void} [options.press] 按下时要执行的动作
 */
function createGlobalShortcut({ globalShortcut, binding = '', save, press } = {}) {
  let state = { binding: '', status: 'disabled', error: '' }
  let closed = false

  /** 回到"没有绑定任何东西"的状态，同时保证不留下一个注册着的热键。 */
  function release() {
    if (state.status === 'registered' && state.binding && globalShortcut) {
      try {
        globalShortcut.unregister(state.binding)
      } catch {
        /* 注销失败只能让它留到进程退出：unregisterAll 在 before-quit 里兜底 */
      }
    }
  }

  /**
   * 注册一个绑定。
   * @returns {'' | 'unavailable' | 'invalid'} 空串表示成功
   */
  function register(value) {
    try {
      return globalShortcut.register(value, press || (() => {})) ? '' : 'unavailable'
    } catch {
      // accelerator 语法不对时 Electron 抛错；对它而言这既不是"被占用"也不是"成功"
      return 'invalid'
    }
  }

  /**
   * 应用一个新绑定。
   *
   * @param {unknown} value
   * @param {boolean} persist 是否写盘（`start` 用 false：配置里的值不该被回写一遍）
   * @returns {{ binding: string, status: string, error: string }}
   */
  function apply(value, persist) {
    if (closed) return { ...state, error: 'quitting' }
    const normalized = normalizeBinding(value)
    if (!normalized.ok) return { ...state, error: normalized.reason }
    const next = normalized.binding
    const previous = state

    // 幂等：同一个绑定已经注册成功，只可能在用户点了一次没变的值时走到
    if (next === previous.binding && previous.status === 'registered') return { ...previous }

    // 先把旧的摘掉，再注册新的：两个绑定重合时（例如只换了修饰键顺序）
    // 不摘就注册会得到自己的 "unavailable" —— 那是假的失败。
    release()

    let failure = ''
    if (next) {
      failure = register(next)
      if (failure) {
        // 新绑定没装上：把旧绑定恢复回去，别让用户手里的可用键位一起丢掉。
        if (previous.status === 'registered' && previous.binding) {
          const restored = register(previous.binding)
          state = restored
            ? { ...previous }
            : { binding: next, status: restored, error: restored }
        } else {
          state = { binding: next, status: failure, error: failure }
        }
        return { ...state }
      }
    }

    if (persist) {
      try {
        save?.(next)
      } catch {
        // 写盘失败：撤销刚装的绑定，保持"盘上的样子 = 跑着的样子"
        if (next) release()
        if (previous.status === 'registered' && previous.binding) register(previous.binding)
        state = { ...previous, error: 'save' }
        return { ...state }
      }
    }

    state = { binding: next, status: next ? 'registered' : 'disabled', error: '' }
    return { ...state }
  }

  return {
    /** 启动时按配置注册一次。失败**不抛**：快捷键是增强功能，不该拦住应用启动。 */
    start() {
      const result = apply(binding, false)
      if (result.error) {
        // 回执要保住"为什么不是 registered"，否则渲染层只能看到 disabled
        state = { binding: result.binding || String(binding || ''), status: result.status === 'disabled' ? result.error : result.status, error: result.error }
      }
      return { ...state }
    },
    /** 当前状态（渲染层读它画设置页） */
    read() {
      return { ...state }
    },
    /** 用户改绑定（写盘） */
    apply(value) {
      return apply(value, true)
    },
    /** 退出前注销。`globalShortcut.unregisterAll()` 仍是最后的兜底。 */
    close() {
      closed = true
      release()
      state = { ...state, status: state.status === 'registered' ? 'disabled' : state.status }
    },
  }
}

module.exports = {
  DEFAULT_BINDING,
  MAX_BINDING_LENGTH,
  MODIFIER_WORDS,
  normalizeBinding,
  createGlobalShortcut,
}
