/**
 * 每条 i18n 文案都必须能编译。
 *
 * 背景：`"detached HEAD @{sha}"` 是 **非法** 的 vue-i18n linked-message 语法
 * （`@` 后跟 `{` 会被当成 linked message 的开头）。它不会在启动时报错，只在
 * **第一次渲染该键** 时抛 `Message compilation error` —— 组件被 ErrorBoundary
 * 接住，用户看到的是那句没有信息量的 "An unexpected error occurred."。
 *
 * 这类错误只靠"打开对应页面"才能发现，而那个页面往往需要特定数据形态
 * （例如 detached HEAD 的还原点）。这里在 CI 里把所有 locale 的所有键都编译一遍：
 * 任何非法语法直接红，不必等到线上触发。
 */
import { describe, expect, it } from 'vitest'
import { createI18n } from 'vue-i18n'

import ar from '../../locales/ar'
import enUS from '../../locales/en-US'
import zhCN from '../../locales/zh-CN'

function leafKeys(node: unknown, prefix = ''): string[] {
  if (node === null || typeof node !== 'object') return prefix ? [prefix] : []
  const out: string[] = []
  for (const [key, value] of Object.entries(node as Record<string, unknown>)) {
    const path = prefix ? `${prefix}.${key}` : key
    if (value !== null && typeof value === 'object') out.push(...leafKeys(value, path))
    else out.push(path)
  }
  return out
}

const LOCALES: Record<string, unknown> = {
  'zh-CN': zhCN,
  'en-US': enUS,
  ar,
}

describe('locale message syntax', () => {
  for (const [locale, messages] of Object.entries(LOCALES)) {
    it(`${locale} 的所有文案都能编译`, () => {
      const i18n = createI18n({
        legacy: false,
        locale,
        messages: { [locale]: messages as Record<string, string> },
        missingWarn: false,
        fallbackWarn: false,
      })
      const failures: string[] = []
      for (const key of leafKeys(messages)) {
        try {
          // 任意命名参数都按同一份替身解析；这里只关心"消息本身能否编译"。
          i18n.global.t(key, { n: 1, count: 1, name: 'x', sha: 'x', at: 'x', id: 'x' })
        } catch (err) {
          failures.push(`${key}: ${(err as Error)?.message ?? String(err)}`)
        }
      }
      expect(failures, failures.join('\n')).toEqual([])
    })
  }
})
