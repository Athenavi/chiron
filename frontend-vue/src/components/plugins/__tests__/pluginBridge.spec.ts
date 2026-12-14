import { describe, expect, it } from 'vitest'
import { parsePluginMessage, PLUGIN_REFERENCE_MESSAGE } from '../pluginBridge'

describe('pluginBridge · 引用选中文本', () => {
  it('接受约定形状并去掉首尾空白', () => {
    const parsed = parsePluginMessage({
      type: PLUGIN_REFERENCE_MESSAGE,
      text: '  选中的一段文字\n第二行  ',
    })
    expect(parsed).toEqual({ type: 'reference', text: '选中的一段文字\n第二行' })
  })

  it('拒绝未知类型（插件不能往宿主塞任意消息）', () => {
    expect(parsePluginMessage({ type: 'chiron:open-file', path: '/etc/passwd' })).toBeNull()
    expect(parsePluginMessage({ type: 'chiron:reference-selection-typo', text: 'x' })).toBeNull()
  })

  it('拒绝非字符串 / 空白文本', () => {
    expect(parsePluginMessage(null)).toBeNull()
    expect(parsePluginMessage('text')).toBeNull()
    expect(parsePluginMessage({ type: PLUGIN_REFERENCE_MESSAGE, text: 42 })).toBeNull()
    expect(parsePluginMessage({ type: PLUGIN_REFERENCE_MESSAGE, text: '   \n  ' })).toBeNull()
  })
})
