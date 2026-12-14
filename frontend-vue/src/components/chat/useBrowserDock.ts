/**
 * 浏览器面板的开关。
 *
 * ## 为什么默认关
 *
 * 这个面板承载的是**原生视图**（`WebContentsView`），一开就占掉一栏宽度、
 * 并且会盖住同区域内的 DOM 弹层。大多数会话根本不用浏览器工具，默认展开
 * 等于让所有人替少数场景付费。
 *
 * ## 为什么持久化
 *
 * 与 `useSubAgentDock` 同理：这是**用户的工作环境**，不是某次会话的状态。
 * 用户把浏览器栏打开，切会话、切项目后它应该还在；反过来，关掉之后也不该
 * 因为刷新页面又冒出来。
 *
 * ## 为什么不用 localStorage 之外的存储
 *
 * 这是纯界面偏好，不涉及数据，丢了最多是"下次再点一次"。走 localStorage
 * 与其它 dock 一致，隐私模式下降级为"关闭"。
 */
import { ref } from 'vue'

const STORAGE_KEY = 'chiron:browser-dock:open'

function readStored(): boolean {
  try {
    return localStorage.getItem(STORAGE_KEY) === '1'
  } catch {
    // 隐私模式 / 存储被禁：当作关闭
    return false
  }
}

export const browserDockOpen = ref<boolean>(readStored())

export function setBrowserDockOpen(next: boolean): void {
  browserDockOpen.value = next
  try {
    localStorage.setItem(STORAGE_KEY, next ? '1' : '0')
  } catch {
    // 存不下不影响本次会话内的开合
  }
}

export function toggleBrowserDock(): void {
  setBrowserDockOpen(!browserDockOpen.value)
}
