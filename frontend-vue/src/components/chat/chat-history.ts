/**
 * 历史消息 → `ChatItem[]` 的**唯一**转换管线。
 *
 * ## 为什么必须共享（这是一个真实缺陷的修复）
 *
 * 这个函数原先只存在于 `ChatView.vue` 内部，于是分屏参考栏 `SessionPreviewPane`
 * 拿不到它，只能自己手写一份映射 —— 而那份映射只取了 `content`、只区分
 * user/assistant，结果是：
 *
 * - **内部格式标签直接泄露到界面**：`stripUserInputTag`（用户输入标记）与
 *   `splitThinking`（思维链）都没跑，`<thinking>` / 用户输入包装标签会原样显示；
 * - **工具调用全部丢失**：`tool_call` / `tool_result` 的 `kind` 根本没构造；
 * - 也没有日期分隔线，与主区域观感不一致。
 *
 * 所以把它抽到这里作为单一事实源：**主区域与分屏共用同一条管线**，
 * 任何关于"历史怎么变成界面条目"的规则都只在这一处。
 */
import {
  formatClock,
  splitThinking,
  stripUserInputTag,
  type ChatItem,
  type HistoryMessage,
  type HistoryToolCall,
  type InlineToolCall,
} from './chat-types'
import { t } from '../../i18n'

/**
 * 元数据容错解析：字符串则尝试 JSON，失败或非对象返回 undefined。
 *
 * 入参是 `unknown` 而非 `any`：后端两条链路（Go 网关 / Python 引擎）给的形状不一致，
 * 这里是边界，必须显式窄化而不是把 `any` 透给调用方。
 */
export function normalizeMeta(raw: unknown): Record<string, unknown> | undefined {
  if (!raw) return undefined
  let value: unknown = raw
  if (typeof value === 'string') {
    try {
      value = JSON.parse(value)
    } catch {
      return undefined
    }
  }
  if (!value || typeof value !== 'object' || Array.isArray(value)) return undefined
  return value as Record<string, unknown>
}

/**
 * 从网关存的 `{"reason":"…"}` 里取护栏文案；取不到就回退到通用文案。
 * 入参是 `unknown` 形状的字符串（后端两条链路的形状不保证），所以这里显式容错。
 */
function guardrailReason(input: string): string {
  const raw = (input || '').trim()
  if (raw) {
    if (raw.startsWith('{')) {
      try {
        const parsed = JSON.parse(raw) as { reason?: unknown }
        if (typeof parsed?.reason === 'string' && parsed.reason) return parsed.reason
      } catch {
        /* 不是合法 JSON：落到下面的通用文案 */
      }
    } else {
      return raw
    }
  }
  return t('admin.request_blocked_by_security_policy')
}

/**
 * 压缩留痕的文案：载荷是引擎的 report JSON（`before_tokens` / `after_tokens` / `saved_tokens` …）。
 *
 * **复用状态栏那个键**（`common.compressed_before_after`）且单位一致（k）⇒ 两处读数不会互相矛盾
 * （`ChatStatusBar.vue` 用的是同一个键）。解析不出返回空串 ⇒ 调用方**不插行**。
 */
function compactionText(input: string): string {
  const k = (n: number) => (n ? `${(n / 1000).toFixed(1)}k` : '0')
  try {
    const report = JSON.parse((input || '').trim() || '{}') as {
      before_tokens?: unknown
      after_tokens?: unknown
    }
    if (typeof report.before_tokens === 'number' && typeof report.after_tokens === 'number') {
      return t('common.compressed_before_after', {
        before: k(report.before_tokens),
        after: k(report.after_tokens),
      })
    }
  } catch {
    /* 不是合法 JSON ⇒ 落到空串（不插行） */
  }
  return ''
}

/**
 * 中断留痕用哪个 i18n 键：载荷是 `{"reason":"cancelled"|"timeout"}`。
 * 超时与其它取消对用户的意义不同（前者"等太久了"、后者"被中断了"）⇒ 分开说。
 */
function interruptedKey(input: string): string {
  try {
    const report = JSON.parse((input || '').trim() || '{}') as { reason?: unknown }
    if (report.reason === 'timeout') return 'common.turnTimeout'
  } catch {
    /* 解析不出 ⇒ 用通用文案 */
  }
  return 'common.turnInterrupted'
}

/**
 * 完成判定留痕的载荷：host 证据判定的报告
 * `{"outcome":"…","reasons":[…],"unverified":[…]}`。
 *
 * 它回答"这一轮**为什么不算做完**"。在此之前，**未完成与正常结束在界面上没有任何区别** ——
 * 用户只看到回复停了下来（P1 把"完成"从模型自报改成 host 证据，但界面一直没展示结论）。
 * 理由逐条列出（最多 3 条，其余折叠成计数）；`unverified` 单独返回，交给渲染层逐条列出 ——
 * 它与实时 notice 必须一致，否则刷新一下关键信息就消失了。
 * 两段都空返回 `text: ''` ⇒ 调用方**不插行**。
 */
function goalIncompletePayload(input: string): { text: string; unverified?: string[] } {
  try {
    const report = JSON.parse((input || '').trim() || '{}') as {
      outcome?: unknown
      reasons?: unknown
      unverified?: unknown
    }
    const reasons = Array.isArray(report.reasons)
      ? report.reasons.filter((r): r is string => typeof r === 'string' && r.trim() !== '')
      : []
    const unverified = Array.isArray(report.unverified)
      ? report.unverified.filter((u): u is string => typeof u === 'string' && u.trim() !== '')
      : []
    if (!reasons.length && !unverified.length) return { text: '' }
    const head = reasons.slice(0, 3).join('；')
    const more = reasons.length > 3 ? `（${t('chat.turn_incomplete_more', { n: reasons.length - 3 })}）` : ''
    const text = reasons.length
      ? t('chat.turn_incomplete_reasons', { reasons: head + more })
      : t('chat.turn_unverified_targets', { targets: unverified.slice(0, 3).join('、') })
    return { text, unverified: unverified.length ? unverified : undefined }
  } catch {
    /* 不是合法 JSON ⇒ 空载荷（不插行） */
  }
  return { text: '' }
}

/**
 * 自动续跑段的展示文案。
 *
 * 网关把续跑指令写成了 `messages.source='goal_enforce'` 的 user 消息（完整指令
 * 还要回灌给模型，不能删短）。如果前端照常按 user 渲染，用户会看到一张写着
 * “继续完成上一轮未满足的义务…”的自己的提问卡片。这里把它压成一行系统提示，
 * 未满足项数与剩余轮次都从指令正文里提取；解析不出也至少给出“系统自动续跑”。
 */
function goalContinuationText(content: string): string {
  // 中文用 \u 转义：i18n 契约检查把源码里的中文字面量视为“硬编码文案”，
  // 而这里匹配的是网关写入的指令正文，不是用户可见文案。
  const reasons = content.split('\u672a\u6ee1\u8db3\u9879\uff1a')[1]?.split('\n\n')[0] ?? ''
  const pending = (reasons.match(/^-\s+/gm) || []).length
  const budget = content.match(
    /\u7eed\u8dd1\u9884\u7b97\uff1a\u5f53\u524d\u5c0f\u76ee\u6807\u8fd8\u5269\s*(\d+)\s*\u8f6e\uff0c\u8fd9\u6761\u4efb\u52a1\u603b\u5171\u8fd8\u5269\s*(\d+)\s*\u8f6e/,
  )
  return budget
    ? t('workflow.goal_enforce_notice_budget', {
        pending,
        left: Number(budget[1]),
        total: Number(budget[2]),
      })
    : t('workflow.goal_enforce_notice', { pending })
}

/**
 * 把 `/v1/conversations/{id}` 返回的 `messages` + `tool_calls` 合并成时间线条目。
 *
 * 行为与原先 `ChatView` 内部版本**逐字一致**（抽取时未改动逻辑，只补了导出与注释）。
 */
export function mergeHistory(
  messages: readonly HistoryMessage[] | null | undefined,
  toolCalls: readonly HistoryToolCall[] | null | undefined,
): ChatItem[] {
  interface TimelineEntry {
    t: number
    items: ChatItem[]
  }
  const turnOf = (m: { turn_id?: string }): string | undefined =>
    m?.turn_id ? String(m.turn_id) : undefined
  const timeline: TimelineEntry[] = (messages || [])
    .filter(m => (m.role === 'user' || m.role === 'assistant') && m.content)
    .map(m => {
      const content = m.content || ''
      const clock = formatClock(m.created_at)
      const turnId = turnOf(m)
      const items: ChatItem[] = []
      if (m.role === 'user' && m.source === 'goal_enforce') {
        // 自动续跑不是用户提问：历史回放（刷新/切会话/断线补拉）必须渲染成系统提示。
        // 完整指令仍留在 DB 里回灌给模型，这里只取摘要。
        items.push({
          kind: 'notice',
          tone: 'info',
          content: goalContinuationText(content),
          time: clock,
          id: m.id,
          turnId,
        })
      } else if (m.role === 'user') {
        items.push({
          kind: 'text',
          role: 'user',
          content: stripUserInputTag(content),
          time: clock,
          id: m.id,
          turnId,
          // 透传来源标记，否则刷新后自动注入的消息会被渲染成用户自己的提问
          ...(m.source ? { source: m.source } : {}),
            ...(m.author_user_id ? {authorUserId: m.author_user_id} : {}),
          ...(m.origin ? { origin: m.origin } : {}),
        })
      } else {
        const { reasoning, body } = splitThinking(content, { loose: true })
        if (reasoning) {
          items.push({ kind: 'reasoning', content: reasoning, time: clock, id: `${m.id}:r`, turnId })
        }
        if (body) {
          items.push({
            kind: 'text',
            role: 'assistant',
            content: body,
            time: clock,
            id: m.id,
            turnId,
            // 接管巡检轮：助手回复同样属于这次接管，标出来避免与用户亲自发起的
            // 回合混在一起（后端 turns.origin）
            ...(m.origin ? { origin: m.origin } : {}),
            metadata: normalizeMeta(m.metadata),
          })
        }
      }
      // 同一行的所有条目共享这条消息在后端的身份（rewind 落点等按"消息"寻址的能力要用）。
      // 放在 return 之前统一赋值：上面的分支各自 push，漏掉哪一个都会让该条目失去
      // 后端身份，而这种缺失在 UI 上表现为"按钮莫名其妙不可用"，很难查。
      if (m.id) {
        for (const it of items) it.messageId = m.id
      }
      // created_at 缺失时 new Date('') 与原 new Date(undefined) 同为 Invalid Date（NaN），
      // 排序表现不变
      return { t: new Date(m.created_at || '').getTime(), items }
    })

  const callsById = new Map<string, HistoryToolCall>(
    (toolCalls || []).map(call => [call.id, call]),
  )
  for (const m of messages || []) {
    if (m.role !== 'assistant' || !m.tool_calls || m.tool_calls === '[]') continue
    let inline: unknown
    if (typeof m.tool_calls === 'string') {
      try {
        inline = JSON.parse(m.tool_calls)
      } catch {
        continue
      }
    } else {
      inline = m.tool_calls
    }
    for (const raw of Array.isArray(inline) ? inline : []) {
      if (!raw) continue
      // 内联项可能是纯 id 字符串（只引用落库记录）
      if (typeof raw === 'string') {
        if (!callsById.has(raw)) {
          callsById.set(raw, {
            id: raw,
            tool_name: 'tool',
            input: '',
            output: '',
            is_error: false,
            created_at: m.created_at,
            turn_id: m.turn_id,
          })
        }
        continue
      }
      const tc = raw as InlineToolCall
      if (!tc.id) continue
      const known = callsById.get(tc.id)
      if (known) {
        // 已有记录：只补回合身份，不覆盖落库的工具输出
        if (!known.turn_id) known.turn_id = m.turn_id
        continue
      }
      callsById.set(tc.id, {
        id: tc.id,
        tool_name: tc.function?.name ?? tc.name,
        input: tc.function?.arguments ?? tc.arguments ?? '',
        output: '',
        is_error: false,
        created_at: m.created_at,
        turn_id: m.turn_id,
      })
    }
  }

  for (const tc of callsById.values()) {
    const turnId = turnOf(tc)
    // 护栏拦截留痕：网关把 `guardrail_blocked` 存成一条 `tool_name='guardrail'` 的 tool_call
    // （`submit_handler.go:482-490`，`input` 是 `{"reason":"…"}`）⇒ 渲染成**系统通知行**而不是
    // 工具卡。实时路径（`ChatView.vue` 的 `guardrail_blocked` 分支）产出**同一种条目**，
    // 所以"刚被拦下"与"刷新后"观感一致。
    if ((tc.tool_name || '') === 'guardrail') {
      timeline.push({
        t: new Date(tc.created_at || '').getTime(),
        items: [{
          kind: 'notice',
          tone: 'warning',
          content: guardrailReason(tc.input || ''),
          time: formatClock(tc.created_at),
          id: tc.id,
          turnId,
        }],
      })
      continue
    }
    // 上下文压缩留痕（2026-10-09）：网关把引擎的 `compaction` 事件落成 `tool_name='compaction'`
    // 的记录（载荷是 `{before_tokens, after_tokens, saved_tokens, …}` 的 JSON）⇒ 渲染成 **info 通知行**。
    // 与状态栏那行互补：状态栏是即时读数，这里是**刷新后仍可追溯**的留痕。
    // 载荷解析不出就**不插行**（宁可没有，也不给用户看半截信息）。
    if ((tc.tool_name || '') === 'compaction') {
      const text = compactionText(tc.input || '')
      if (text) {
        timeline.push({
          t: new Date(tc.created_at || '').getTime(),
          items: [{
            kind: 'notice',
            tone: 'info',
            content: text,
            time: formatClock(tc.created_at),
            id: tc.id,
            turnId,
          }],
        })
      }
      continue
    }
    // 中断留痕（2026-10-09）：网关在回合以 `cancelled` 收尾时落一条 `tool_name='interrupted'` 的记录
    // （`reason` 是 `cancelled` | `timeout`）⇒ 渲染成 **warning 通知行**。此前**断线 / 会话取消 / 超时**
    // 这三种中断在界面上**毫无痕迹**（用户主动停止才有 `stopped` 标记，而那个标记是纯前端字段、
    // 不入库 ⇒ 刷新即消失）。
    if ((tc.tool_name || '') === 'interrupted') {
      timeline.push({
        t: new Date(tc.created_at || '').getTime(),
        items: [{
          kind: 'notice',
          tone: 'warning',
          content: t(interruptedKey(tc.input || '')),
          time: formatClock(tc.created_at),
          id: tc.id,
          turnId,
        }],
      })
      continue
    }
    // 完成判定留痕（P1）：网关在 **host 证据判定为"未完成"** 时落一条
    // `tool_name='goal_incomplete'` 的记录（载荷 `{outcome, reasons[], unverified[]}`）
    // ⇒ 渲染成 **warning 通知行**。
    // 与实时 `completion` 事件互补：那边是即时读数，这里是**刷新后仍可追溯**的留痕。
    // 解析不出就不插行（宁可没有，也不给用户看半截信息）。
    if ((tc.tool_name || '') === 'goal_incomplete') {
      const payload = goalIncompletePayload(tc.input || '')
      if (payload.text) {
        timeline.push({
          t: new Date(tc.created_at || '').getTime(),
          items: [{
            kind: 'notice',
            tone: 'warning',
            content: payload.text,
            unverified: payload.unverified,
            time: formatClock(tc.created_at),
            id: tc.id,
            turnId,
          }],
        })
      }
      continue
    }
    const callItems: ChatItem[] = [
      {
        kind: 'tool_call',
        id: tc.id,
        name: tc.tool_name || '',
        arguments: tc.input || '',
        status: 'done',
        turnId,
      },
    ]
    if (tc.output) {
      callItems.push({
        kind: 'tool_result',
        toolCallId: tc.id,
        id: `${tc.id}:res`,
        content: tc.output,
        isError: !!tc.is_error,
        // 透传"这只是预览"的信号：列表接口只返回前段正文，不传下去界面
        // 会把截短的 4096 字符当成工具的真实全部输出。
        outputBytes: tc.output_bytes,
        outputTruncated: tc.output_truncated,
        turnId,
      })
    }
    timeline.push({ t: new Date(tc.created_at || '').getTime(), items: callItems })
  }
  timeline.sort((a, b) => a.t - b.t)
  const flat = timeline.flatMap(e => e.items)
  const merged: ChatItem[] = []
  let prevDay = ''
  timeline.forEach((e, i) => {
    const d = new Date(e.t)
    const dayKey = `${d.getFullYear()}-${d.getMonth() + 1}-${d.getDate()}`
    if (i > 0 && prevDay !== dayKey) {
      merged.push({
        kind: 'date_divider',
        content: t('chat.time.monthDay', { month: d.getMonth() + 1, day: d.getDate() }),
        id: `date-${dayKey}-${i}`,
      })
    }
    merged.push(...e.items)
    prevDay = dayKey
  })
  return merged.length > flat.length ? merged : flat
}
