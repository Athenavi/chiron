import { describe, expect, it } from 'vitest'
import { mergeHistory, normalizeMeta } from '../chat-history'
import { splitThinking, type TextItem } from '../chat-types'

const T = '2026-09-22T10:00:00Z'

/**
 * `mergeHistory` 是主区域与分屏**共用**的历史→条目管线。
 *
 * 这些用例存在的理由是一次真实缺陷：分屏参考栏曾经自己手写映射（只取 content），
 * 于是**内部格式标签直接泄露到界面**、工具调用全部丢失。所以这里既验证行为，
 * 也验证"它确实用的是与主区域同一个 `splitThinking`"，而不是另写一套。
 */
describe('mergeHistory —— 主区域与分屏共用的历史管线', () => {
  it('★ 思维链剥离：正文与 reasoning 分开，正文里不含 thinking 标签', () => {
    // 真实标记是 [thinking] / [/thinking]（见 chat-types.ts 的 THINK_START/THINK_END）
    const content = '前言\n[thinking]\n内部推理\n[/thinking]\n正文结论'
    const { reasoning, body } = splitThinking(content, { loose: true })

    const items = mergeHistory(
      [{ id: 'm1', role: 'assistant', content, created_at: T }],
      [],
    )
    const texts = items.filter(i => i.kind === 'text').map((i: any) => i.content)
    const reasons = items.filter(i => i.kind === 'reasoning').map((i: any) => i.content)

    // 与 splitThinking 的结果一致（即：没有另写一套映射）
    expect(texts.join('')).toBe(body)
    expect(reasons.join('')).toBe(reasoning)
    // 关键断言：正文里不该残留任何内部标签
    expect(texts.join('')).not.toContain('thinking')
    expect(texts.join('')).not.toContain('<')
  })

  it('★ 没有思考块时，正文原样保留且不产生 reasoning 条目', () => {
    const items = mergeHistory(
      [{ id: 'm2', role: 'assistant', content: '就是一段普通回答', created_at: T }],
      [],
    )
    const texts = items.filter(i => i.kind === 'text').map((i: any) => i.content)
    expect(texts.join('')).toBe('就是一段普通回答')
    expect(items.some(i => i.kind === 'reasoning')).toBe(false)
  })

  it('用户消息走 stripUserInputTag（不泄露输入包装标记）', () => {
    const items = mergeHistory(
      [{ id: 'm3', role: 'user', content: '你好', created_at: T }],
      [],
    )
    const first = items[0] as any
    expect(first.kind).toBe('text')
    expect(first.role).toBe('user')
    expect(first.content).toBe('你好')
  })

  it('工具调用 → tool_call / tool_result 条目（分屏曾完全丢失这些）', () => {
    const items = mergeHistory(
      [],
      [
        {
          id: 'tc1',
          tool_name: 'read_file',
          input: '{"path":"a.txt"}',
          output: 'file body',
          is_error: false,
          created_at: T,
        },
      ],
    )
    const call = items.find(i => i.kind === 'tool_call') as any
    const result = items.find(i => i.kind === 'tool_result') as any
    expect(call?.name).toBe('read_file')
    expect(result?.content).toBe('file body')
  })

  it('assistant 内联 tool_calls（字符串形式）也会被收进时间线', () => {
    const items = mergeHistory(
      [
        {
          id: 'm4',
          role: 'assistant',
          content: '我来看一下',
          created_at: T,
          tool_calls: '[{"id":"tc9","function":{"name":"grep_files","arguments":"{}"}}]',
        },
      ],
      [],
    )
    expect(items.some(i => i.kind === 'tool_call' && (i as any).name === 'grep_files')).toBe(true)
  })

  it('normalizeMeta：字符串 JSON 解析、非法值返回 undefined', () => {
    expect(normalizeMeta('{"a":1}')).toEqual({ a: 1 })
    expect(normalizeMeta({ b: 2 })).toEqual({ b: 2 })
    expect(normalizeMeta('not json')).toBeUndefined()
    expect(normalizeMeta(null)).toBeUndefined()
    expect(normalizeMeta(42)).toBeUndefined()
  })

  /**
   * 护栏留痕（2026-10-09）：网关把 `guardrail_blocked` 存成 `tool_name='guardrail'` 的 tool_call
   * （`input` 是 `{"reason":"…"}`）。它此前刷新后渲染成**普通工具卡**，而实时路径只弹 toast ⇒
   * 同一条记录两种观感。现在两条路径都产出 `notice`。
   */
  it('★ 护栏留痕（tool_name=guardrail）→ notice 行而非工具卡，文案取自 reason', () => {
    const items = mergeHistory(
      [],
      [
        {
          id: 'guard_1',
          tool_name: 'guardrail',
          input: '{"reason":"输入包含不允许的指令，已拒绝本次请求"}',
          output: '',
          is_error: false,
          created_at: T,
        },
      ],
    )
    expect(items.some(i => i.kind === 'tool_call')).toBe(false)
    const notice = items.find(i => i.kind === 'notice') as any
    expect(notice?.tone).toBe('warning')
    expect(notice?.content).toBe('输入包含不允许的指令，已拒绝本次请求')
  })

  it('护栏留痕：reason 解析不出时回退到通用文案（不把 JSON 原样丢给用户）', () => {
    const items = mergeHistory(
      [],
      [
        { id: 'g_a', tool_name: 'guardrail', input: 'not-json', output: '', is_error: false, created_at: T },
        { id: 'g_b', tool_name: 'guardrail', input: '{"other":1}', output: '', is_error: false, created_at: T },
      ],
    )
    const notices = items.filter(i => i.kind === 'notice') as any[]
    expect(notices).toHaveLength(2)
    // 纯文本：原样用（引擎可能直接给一句人话）
    expect(notices[0]?.content).toBe('not-json')
    // 是 JSON 但没有 reason：回退到通用文案，而不是把 `{"other":1}` 显示出来
    expect(notices[1]?.content).not.toContain('other')
    expect(notices[1]?.content.length).toBeGreaterThan(0)
  })

  /**
   * 压缩留痕（2026-10-09）：网关把引擎的 `compaction` 事件落成 `tool_name='compaction'` 的记录，
   * 载荷是 `{before_tokens, after_tokens, saved_tokens, …}` ⇒ 渲染成 **info 通知行**（可追溯）。
   */
  it('★ 压缩留痕（tool_name=compaction）→ info 通知行，文案带压缩前/后', () => {
    const items = mergeHistory(
      [],
      [
        {
          id: 'compaction_1',
          tool_name: 'compaction',
          input: '{"before_tokens":42000,"after_tokens":18000,"saved_tokens":24000,"strategy":"auto"}',
          output: '',
          is_error: false,
          created_at: T,
        },
      ],
    )
    expect(items.some(i => i.kind === 'tool_call')).toBe(false)
    const notice = items.find(i => i.kind === 'notice') as any
    expect(notice?.tone).toBe('info')
    expect(notice?.content).toContain('42.0k')
    expect(notice?.content).toContain('18.0k')
  })

  it('压缩留痕：载荷解析不出时**不插行**（宁可没有，也不给半截信息）', () => {
    const items = mergeHistory(
      [],
      [{ id: 'c_bad', tool_name: 'compaction', input: 'not-json', output: '', is_error: false, created_at: T }],
    )
    expect(items.some(i => i.kind === 'notice')).toBe(false)
  })

  /**
   * 中断留痕（2026-10-09）：回合以 `cancelled` 收尾时网关落一条 `tool_name='interrupted'` 的记录
   * （`reason` 是 `cancelled` | `timeout`）。此前**断线 / 会话取消 / 超时**在界面上毫无痕迹 ——
   * 用户主动停止才有 `stopped` 标记，而那是纯前端字段、不入库 ⇒ 刷新即消失。
   */
  it('★ 中断留痕（tool_name=interrupted）→ warning 通知行，且超时与取消分开说', () => {
    const items = mergeHistory(
      [],
      [
        { id: 'int_1', tool_name: 'interrupted', input: '{"reason":"cancelled"}', output: '', is_error: false, created_at: T },
        { id: 'int_2', tool_name: 'interrupted', input: '{"reason":"timeout"}', output: '', is_error: false, created_at: T },
      ],
    )
    expect(items.some(i => i.kind === 'tool_call')).toBe(false)
    const notices = items.filter(i => i.kind === 'notice') as any[]
    expect(notices).toHaveLength(2)
    expect(notices.every(n => n.tone === 'warning')).toBe(true)
    // 两者文案不同（超时 vs 取消），且都不是空的
    expect(notices[0]?.content).not.toBe(notices[1]?.content)
    expect(notices[0]?.content.length).toBeGreaterThan(0)
    expect(notices[1]?.content.length).toBeGreaterThan(0)
  })
  it('★ 自动续跑（source=goal_enforce）→ info notice，而不是用户提问气泡', () => {
    const content = [
      '继续完成上一轮未满足的义务 —— 这是系统自动续跑，不是用户的新提问。',
      '未满足项：',
      '- verified-changes: 1 change(s) were not followed by a successful verification',
      '',
      '续跑预算：当前小目标还剩 16 轮，这条任务总共还剩 196 轮。',
    ].join('\n')
    const items = mergeHistory(
      [{ id: 'cont_1', role: 'user', content, source: 'goal_enforce', created_at: T }],
      [],
    )
    expect(items.some(i => i.kind === 'text' && i.role === 'user')).toBe(false)
    const notice = items.find(i => i.kind === 'notice') as any
    expect(notice?.tone).toBe('info')
    expect(notice?.content).toContain('1')
    expect(notice?.content).toContain('16')
    expect(notice?.content).toContain('196')
    expect(notice?.content).not.toContain('继续完成上一轮未满足的义务')
  })

})

/**
 * rewind 的落点靠**后端消息 id**，而聊天条目是按"渲染单元"切分的：一条 assistant
 * 消息可能拆成思考+正文两个条目，user 消息也可能被改写成 notice。
 *
 * 这里钉住的是：拆分出的**每个**条目都带上同一个 `messageId`。漏掉任何分支，那条
 * 条目上「回到这里」的按钮就会凭空消失（因为它按 `messageId` 是否存在门控），
 * 而这种缺失在界面上没有任何报错，只能靠这条用例发现。
 */
describe('mergeHistory —— 后端消息身份（rewind 落点）', () => {
  it('★ 一条 assistant 拆出的思考与正文条目共享同一个 messageId', () => {
    const content = '[thinking]\n内部推理\n[/thinking]\n正文结论'
    const items = mergeHistory(
      [{ id: 'msg-a1', role: 'assistant', content, created_at: T }],
      [],
    )
    expect(items.length).toBeGreaterThan(1)
    expect(items.every(i => i.messageId === 'msg-a1')).toBe(true)
  })

  it('user 消息带上 messageId，且与渲染 id 区分（assistant 的 id 有 :r 后缀）', () => {
    const items = mergeHistory(
      [
        { id: 'msg-u1', role: 'user', content: '提问', created_at: T },
        { id: 'msg-a2', role: 'assistant', content: '[thinking]\n想\n[/thinking]\n回答', created_at: T },
      ],
      [],
    )
    const user = items.find(i => i.kind === 'text' && i.role === 'user') as TextItem
    expect(user.messageId).toBe('msg-u1')
    // 渲染 id 与后端 id 相同（user 不拆分），但 reasoning 条目的 id 带后缀，
    // 这正是不能用 `id` 当落点的原因。
    const reasoning = items.find(i => i.kind === 'reasoning')
    expect(reasoning?.id).toBe('msg-a2:r')
    expect(reasoning?.messageId).toBe('msg-a2')
  })

  it('后端没给 id 时不伪造身份（宁可不给入口，也不给错入口）', () => {
    const items = mergeHistory(
      [{ role: 'user', content: '无 id 的消息', created_at: T }],
      [],
    )
    expect(items[0].messageId).toBeUndefined()
  })

  /**
   * 验收留痕（P1）：`goal_incomplete` 的载荷还带 `unverified[]`。
   *
   * 这一项必须**刷新后仍可见** —— 它比 reasons 更直接地告诉用户下一步该干什么
   * （"把这几处验了"）。实时 notice 早被虚拟列表回收，留痕是唯一的二次入口。
   */
  it('★ 未完成留痕带 unverified：刷新后仍逐条可见', () => {
    const items = mergeHistory(
      [],
      [{
        id: 'gi_1',
        tool_name: 'goal_incomplete',
        input: JSON.stringify({
          outcome: 'incomplete',
          reasons: ['changes were not verified'],
          unverified: ['src/a.go', 'src/b.go'],
        }),
        output: '',
        is_error: false,
        created_at: T,
      }],
    )
    const notice = items.find(i => i.kind === 'notice') as any
    expect(notice?.tone).toBe('warning')
    expect(notice?.unverified).toEqual(['src/a.go', 'src/b.go'])
    expect(notice?.content).toContain('changes were not verified')
  })

  it('只有 unverified、没有 reasons 的留痕也要插行', () => {
    const items = mergeHistory(
      [],
      [{
        id: 'gi_2',
        tool_name: 'goal_incomplete',
        input: JSON.stringify({ outcome: 'incomplete', unverified: ['x.go'] }),
        output: '',
        is_error: false,
        created_at: T,
      }],
    )
    const notice = items.find(i => i.kind === 'notice') as any
    // 文案退化为未验证目标摘要，但绝不静默丢弃这轮留痕。
    expect(notice?.content).toBeTruthy()
    expect(notice?.unverified).toEqual(['x.go'])
  })
})
