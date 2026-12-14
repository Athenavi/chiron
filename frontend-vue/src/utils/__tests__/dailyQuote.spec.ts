import { describe, expect, it } from 'vitest'
import { pickDailyQuote } from '../dailyQuote'

const quotes = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h', 'i', 'j', 'k', 'l']

describe('dailyQuote', () => {
  it('同一天稳定', () => {
    const d = new Date(2026, 10, 29, 9, 0, 0)
    expect(pickDailyQuote(quotes, d)).toBe(pickDailyQuote(quotes, new Date(2026, 10, 29, 23, 0, 0)))
  })

  it('连续两天必须不同', () => {
    const a = pickDailyQuote(quotes, new Date(2026, 10, 28, 12, 0, 0))
    const b = pickDailyQuote(quotes, new Date(2026, 10, 29, 12, 0, 0))
    expect(b).not.toBe(a)
  })

  it('跳过空项', () => {
    expect(pickDailyQuote(['', ' ', 'x'], new Date(2026, 10, 29))).toBe('x')
  })
})
