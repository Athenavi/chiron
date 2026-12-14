import { describe, expect, it, vi } from 'vitest'

import type { ChatItem } from '../chat-types'
import {
  completionNotice,
  projectCompletion,
  projectSteerNotice,
  projectTodoEvent,
  projectToolCall,
  projectToolResult,
  projectUsage,
  projectVerification,
} from '../sseProjection'

describe('SSE 纯投影', () => {
  it('tool_call → running 卡片；tool_result 置 done 并补结果块', () => {
    const items: ChatItem[] = []
    projectToolCall(items, { id: 'tc1', name: 'read_file', arguments: '{"path":"a"}' })
    expect(items).toHaveLength(1)
    expect(items[0]).toMatchObject({
      kind: 'tool_call',
      id: 'tc1',
      name: 'read_file',
      status: 'running',
    })

    projectToolResult(items, { tool_call_id: 'tc1', content: 'hello' })
    expect(items[0]).toMatchObject({ kind: 'tool_call', status: 'done' })
    expect(items[1]).toMatchObject({
      kind: 'tool_result',
      toolCallId: 'tc1',
      id: 'tc1:res',
      content: 'hello',
      isError: false,
    })
  })

  it('tool_result 空内容不插块；对象内容序列化', () => {
    const items: ChatItem[] = []
    projectToolCall(items, { id: 'tc2', name: 'x' })
    projectToolResult(items, { tool_call_id: 'tc2', content: '' })
    expect(items).toHaveLength(1)

    projectToolResult(items, { tool_call_id: 'tc2', content: { ok: true } })
    expect(items[1]).toMatchObject({ kind: 'tool_result', content: '{"ok":true}' })
  })

  it('todo 事件按显式 sid 归属，非法 JSON 退化为空数组', () => {
    const apply = vi.fn()
    projectTodoEvent('s1', { content: '[{"id":"t"}]', revision: 3 }, {}, apply)
    expect(apply).toHaveBeenCalledWith('s1', [{ id: 't' }], 3)

    projectTodoEvent('s2', { content: 'not-json' }, {}, apply)
    expect(apply).toHaveBeenLastCalledWith('s2', [], undefined)
  })

  it('completion 只在未完成时插 notice', () => {
    const items: ChatItem[] = []
    projectCompletion(items, '', () => '', () => 1000)
    expect(items).toHaveLength(0)

    projectCompletion(items, 'raw', () => '未完成：缺少测试', () => 1000)
    expect(items).toHaveLength(1)
    expect(items[0]).toMatchObject({
      kind: 'notice',
      tone: 'warning',
      content: '未完成：缺少测试',
      id: 'completion:1000',
    })
  })

  it('completionNotice 把未验证目标也说出来（即便本轮判 completed）', () => {
    const t = (key: string, params?: Record<string, unknown>) =>
      `${key}:${JSON.stringify(params ?? {})}`

    // 未完成 + 未验证：两段都要出现，合成一条 notice。
    const both = completionNotice(
      JSON.stringify({
        outcome: 'incomplete',
        reasons: ['没跑测试'],
        acceptance: { unverified: ['a.go', 'b.go'] },
      }),
      t,
    )
    expect(both).toContain('chat.turn_incomplete_reasons')
    expect(both).toContain('chat.turn_unverified_targets')
    expect(both).toContain('a.go')

    // 判定 completed 但仍有未验证改动：不能静默 —— 这正是"不能宣称完成"的依据。
    const onlyUnverified = completionNotice(
      JSON.stringify({ outcome: 'completed', acceptance: { unverified: ['c.go'] } }),
      t,
    )
    expect(onlyUnverified).toContain('chat.turn_unverified_targets')
    expect(onlyUnverified).not.toContain('chat.turn_incomplete_reasons')

    // 干净的一轮：不插行。
    expect(completionNotice(JSON.stringify({ outcome: 'completed' }), t)).toBe('')
  })

  it('projectCompletion 把未验证目标以结构化清单带出（不压进文案）', () => {
    const items: ChatItem[] = []
    projectCompletion(
      items,
      JSON.stringify({ outcome: 'incomplete', acceptance: { unverified: ['src/a.go', 'src/b.go'] } }),
      () => '摘要',
      () => 2000,
    )
    expect(items).toHaveLength(1)
    // 完整清单不能被文案的"只列前 3 条"截断逻辑牵连。
    expect(items[0]).toMatchObject({ kind: 'notice', unverified: ['src/a.go', 'src/b.go'] })

    // 没有未验证项时不挂空数组，免得渲染层凭空多一个空 <ul>。
    const clean: ChatItem[] = []
    projectCompletion(clean, JSON.stringify({ outcome: 'incomplete', reasons: ['x'] }), () => '摘要', () => 2001)
    const cleanNotice = clean[0]
    expect(cleanNotice.kind).toBe('notice')
    if (cleanNotice.kind !== 'notice') throw new Error('未完成判定应插一条 notice')
    expect(cleanNotice.unverified).toBeUndefined()
  })

  it('usage 累加到同一条 turn_stats（零用量不建行）', () => {
    const items: ChatItem[] = []
    const st = { streamStatsId: '' }
    const merge = vi.fn(
      (_items: ChatItem[], id: string, usage: { inputTokens: number }, gen: () => string) => {
        if (!id) return 'stats-1'
        expect(usage.inputTokens).toBeGreaterThan(0)
        expect(gen()).toBeTruthy()
        return id
      },
    )
    let seq = 0
    const gen = () => `id-${seq++}`

    projectUsage(items, st, { input_tokens: 0 }, {}, merge, gen)
    expect(merge).not.toHaveBeenCalled()

    projectUsage(items, st, { input_tokens: 10, output_tokens: 5 }, {}, merge, gen)
    expect(st.streamStatsId).toBe('stats-1')
    projectUsage(items, st, { input_tokens: 3 }, {}, merge, gen)
    expect(st.streamStatsId).toBe('stats-1')
  })

  it('steer 只落一行小字，正文为空则不插', () => {
    const items: ChatItem[] = []
    projectSteerNotice(items, '', '已应用补充指令', () => 2000)
    expect(items).toHaveLength(0)

    projectSteerNotice(items, '先跑单测', '已应用补充指令', () => 2000)
    expect(items[0]).toMatchObject({
      kind: 'notice',
      tone: 'info',
      content: '已应用补充指令',
      id: 'steer:2000',
    })
  })

  describe('N6 验证结论', () => {
    const t = (key: string, params: Record<string, unknown> = {}) => {
      if (key === 'common.verification_passed') return `通过:${params.command}`
      if (key === 'common.verification_failed') return `失败:${params.command}:${params.code}`
      if (key === 'common.verification_unverified') return '未验证'
      return key
    }

    it('通过落 info，失败落 warning 并带退出码', () => {
      const items: ChatItem[] = []
      projectVerification(items, { status: 'passed', command: 'pnpm test' }, t, () => 1)
      expect(items[0]).toMatchObject({ kind: 'notice', tone: 'info', content: '通过:pnpm test' })

      const failed: ChatItem[] = []
      projectVerification(
        failed,
        { status: 'failed', command: 'go test ./...', exit_code: 2 },
        t,
        () => 2,
      )
      expect(failed[0]).toMatchObject({
        kind: 'notice',
        tone: 'warning',
        content: '失败:go test ./...:2',
      })
    })

    it('未验证是 warning；not-needed 与缺字段都不插行', () => {
      const items: ChatItem[] = []
      projectVerification(items, { status: 'unverified', wrote_files: true }, t, () => 3)
      expect(items[0]).toMatchObject({ kind: 'notice', tone: 'warning', content: '未验证' })

      const quiet: ChatItem[] = []
      projectVerification(quiet, { status: 'not-needed' }, t)
      projectVerification(quiet, undefined, t)
      projectVerification(quiet, {}, t)
      expect(quiet).toHaveLength(0)
    })
  })
})
