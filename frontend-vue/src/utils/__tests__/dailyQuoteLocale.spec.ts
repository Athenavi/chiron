import { describe, expect, it } from 'vitest'
import { createI18n } from 'vue-i18n'
import zhChat from '../../locales/zh-CN/chat'

describe('daily_quotes locale', () => {
  it('不会被 vue-i18n 当成复数分支吞成一句', () => {
    const i18n = createI18n({
      legacy: false,
      locale: 'zh-CN',
      messages: { 'zh-CN': { chat: zhChat } },
    })
    const raw = i18n.global.t('chat.daily_quotes')
    expect(raw.split('\n').length).toBeGreaterThan(1)
    expect(raw).not.toContain('|')
  })
})
