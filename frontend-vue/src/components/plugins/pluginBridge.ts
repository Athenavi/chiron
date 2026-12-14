/**
 * `chiron-plugin://` iframe 与宿主之间的消息契约。
 *
 * 安全边界分两层，缺一不可：
 * 1. **来源**：只接受 `event.source === iframe.contentWindow`（见 PluginSurface.vue）。
 *    插件页面是 opaque origin（sandbox 不给 allow-same-origin），`event.origin` 恒为
 *    `"null"`，拿它做白名单等于没做 —— 别的窗口也能拿到 `"null"`。
 * 2. **形状**：来源可信不代表内容可信。这里把消息收窄成宿主认识的少数几种，未知类型
 *    一律丢弃，避免插件把任意对象塞进宿主状态。
 *
 * 目前只实现「引用选中文本回对话」；截图 / 打开文件等桥接留待插件包真实需要时再加，
 * 新增类型必须同时补这里的解析与测试。
 */

/** 插件 → 宿主：把一段选中文本引用回输入框（宿主会加 `>` 引用块）。 */
export const PLUGIN_REFERENCE_MESSAGE = 'chiron:reference-selection'

export interface PluginReferenceMessage {
  type: 'reference'
  text: string
}

/** 解析 iframe 消息；不认识的形状返回 null（调用方直接丢弃）。 */
export function parsePluginMessage(data: unknown): PluginReferenceMessage | null {
  if (!data || typeof data !== 'object') return null
  const message = data as { type?: unknown; text?: unknown }
  if (message.type !== PLUGIN_REFERENCE_MESSAGE) return null
  if (typeof message.text !== 'string') return null
  const text = message.text.trim()
  if (!text) return null
  return { type: 'reference', text }
}
