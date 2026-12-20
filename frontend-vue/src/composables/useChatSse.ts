/**
 * ChatView 的 SSE 事件分发器（P0-1 收尾）。
 *
 * 前四刀把"状态所有权"（runtimes / 文本投影）与"纯投影"（工具卡/清单/用量）拿出去后，
 * 剩下的 `onSSEMessage` 是一张**事件类型 → 生命周期动作**的分发表。它仍然依赖视图的
 * 十余个 action（收尾、计费刷新、收件箱唤醒、补拉、审批 timer），所以这里不 import
 * 视图，而是用一份**显式端口**注入：依赖清单就是接口，谁新增依赖一眼可见。
 *
 * 判据：`ChatView.onSSEMessage` 只剩一行调用；事件分支全部落在本文件，且可用假端口
 * 单测（不需要挂载 ChatView）。
 */
import type { Ref } from 'vue'

import type { ChatItem } from '../components/chat/chat-types'
import { normalizeMeta } from '../components/chat/chat-history'
import type { SubagentEvent } from '../api/subagent'
import type { SessionRunState } from './useChatRunState'
import {
  completionNotice,
  projectCompaction,
  projectCompletion,
  projectKnowledgeRetrieval,
  projectSteerNotice,
  projectTodoEvent,
  projectToolCall,
  projectToolResult,
  projectUsage,
  projectVerification,
  normalizeVerification,
} from '../components/chat/sseProjection'
import type {
  BudgetSnapshot,
  CacheSnapshot,
  CompactionInfo,
  ContextSnapshot,
  VerificationSnapshot,
} from '../components/chat/sseProjection'
// 快照类型定义在投影模块（纯类型、无依赖），这里转出去：调用方仍可从
// `useChatSse` 取，而 `useChatRunState` 不必反向依赖本文件。
export type { BudgetSnapshot, CacheSnapshot, ContextSnapshot }

type Obj = Record<string, unknown>

export interface ChatSsePorts {
  // ── 投影 ──
  items: Ref<ChatItem[]>
  streamState: () => SessionRunState
  genItemId: () => string
  runOf: (sid: string) => SessionRunState
  onTextChunk: (text: string) => void
  onThinkingChunk: (text: string) => void
    /**
     * 工具调用事件 → 视图侧附加动作（F4：本回合写过的文件）。
     * `sid` 是事件所属会话：视图可能已经切走，面板类动作需要据此避免打扰。
     */
    onToolCall?: (d: Record<string, unknown>, sid?: string) => void
  flushStreamingFlags: () => void
  applyTodos: (sid: string, todos: unknown[], revision: unknown) => void
  mergeStats: (
    items: ChatItem[],
    id: string,
    usage: { inputTokens: number; outputTokens: number; durationMs: number },
    genId: () => string,
  ) => string
  // ── 生命周期 ──
  loading: { value: boolean }
  stopTurnTimer: () => void
  closeSessionStream: (sid: string) => void
  refreshInbox: () => void
  flushPendingInboxWake: () => void
  clearPendingInboxWake: () => void
  scheduleGapResync: (sid: string) => void
  flushGapResync: (sid: string) => void
  /** 入参是**事件所属**会话：`done` 可能来自后台会话，不能按当前视图的 id 记成本。 */
  refreshSessionCost: (sid: string) => void
  /** `session_renamed`：首轮后自动命名完成，侧栏/列表按新标题刷新。 */
  onSessionRenamed?: (sid: string, title: string) => void
  // ── 交互票据 ──
  interactionScope: {
    addApproval: (ticket: Obj) => void
    addQuestion: (ticket: Obj) => void
  }
  ensureApprovalTimer: () => void
  ensureAskTimer: () => void
  approvalTimeoutMs: number
  askTimeoutMs: number
  // ── 遥测快照 ──
  currentTraceId: Ref<string>
  turnElapsed: Ref<number>
  lastCompaction: Ref<CompactionInfo | null>
  /** 轴 → {used, limit}：引擎按轴给读数，不是单个预算对象。 */
  budgetSnapshot: Ref<Record<string, BudgetSnapshot> | null>
  contextSnapshot: Ref<ContextSnapshot | null>
  cacheSnapshot: Ref<CacheSnapshot | null>
  /** 本轮验证结论（N6）：工作台 diff 头部的徽标用它，与消息流提示同源。 */
  verificationSnapshot: Ref<VerificationSnapshot | null>
  /**
   * 上下文构成落盘：`done` 之后把快照写回会话 runtime。
   *
   * 快照原本只活在内存的 per-session run state 里 —— 刷新即丢，切过 8 个以上会话
   * 后旧会话也会被淘汰，切换回来时历史接口不带它。落盘后由 ChatView 在切换会话时回填。
   */
  persistContextSnapshot?: (sid: string, snapshot: ContextSnapshot) => void
  // ── 后台作业 ──
  /** `job.started` / `job.settled`：只更新状态，命令/输出由列表接口补齐。 */
  pushJobEvent?: (sid: string, event: Record<string, unknown>) => void
    /** 协作成员/角色/会话开关变化：重新拉取协作状态，保持面板和只读态即时。 */
    onCollabChanged?: (sid: string) => void
    /** 服务端明确告知本连接已无权读取该会话：立即切到只读，不落消息流。 */
    onCollabRevoked?: (sid: string) => void
  // ── 子 Agent ──
  pushSubagentEvent: (event: SubagentEvent, frameId: string) => void
  // ── UI ──
  notify: { warning: (msg: string) => void; error: (msg: string) => void }
  offerSetupTour: (reason: 'provider-auth', message: string, tone: 'warning' | 'error') => void
  actionableStreamError: (raw: string) => string
  isProviderAuthError: (raw: string) => boolean
  t: (key: string, params?: Record<string, unknown>) => string
}

export function createSseDispatcher(ports: ChatSsePorts) {
  return function onSSEMessage(raw: unknown, sid: string, frameId = ''): void {
    const evt = (raw ?? {}) as Obj
    const type = evt.type
    const d = (evt.data ?? {}) as Obj

    if (type === 'text') {
      const text = String(d.content ?? evt.content ?? '')
      if (text) ports.onTextChunk(text)
    } else if (type === 'thinking') {
      ports.onThinkingChunk(String(d.content ?? evt.content ?? ''))
    } else if (type === 'tool_call') {
      projectToolCall(ports.items.value, d)
        ports.onToolCall?.(d, sid)
    } else if (type === 'tool_result') {
      projectToolResult(ports.items.value, d)
    } else if (type === 'todo_updated') {
      projectTodoEvent(sid, d, evt, ports.applyTodos)
    } else if (type === 'completion') {
      projectCompletion(
        ports.items.value,
        String(d.content ?? evt.content ?? ''),
        raw => completionNotice(raw, ports.t),
      )
    } else if (type === 'usage' || type === 'turn_stats') {
      projectUsage(ports.items.value, ports.streamState(), d, evt, ports.mergeStats, ports.genItemId)
    } else if (type === 'steer') {
      projectSteerNotice(ports.items.value, d.content ?? evt.content, ports.t('common.steer_applied'))
    } else if (type === 'session_renamed') {
      ports.onSessionRenamed?.(sid, String(d.title ?? ''))
    } else if (type === 'goal_continuation') {
      // 系统自动续跑段开始：插一条 info notice，明确这不是用户的新提问。
      const pending = Number(d.pending ?? 0) || 0
      ports.items.value.push({
        kind: 'notice',
        tone: 'info',
        content: pending
          ? ports.t('workflow.goal_enforce_notice', { pending })
          : ports.t('workflow.goal_enforce_title'),
        id: `goal-${String(d.round ?? 0)}-${ports.genItemId()}`,
      })
    } else if (type === 'knowledge_retrieval') {
      projectKnowledgeRetrieval(ports.items.value, d, evt)
    } else if (type === 'compaction') {
      projectCompaction(
        ports.items.value,
        d,
        evt,
        info => { ports.lastCompaction.value = info },
        (before, after) => ports.t('common.compressed_before_after', { before, after }),
      )
    } else if (type === 'done') {
      // `done` 是**引擎一段**的终态，不是整条任务；链级收尾是 `turn_done`。
      ports.flushStreamingFlags()
      ports.currentTraceId.value = String(d.trace_id || '')
      const doneMeta = normalizeMeta(d.metadata)
      const doneStreamId = ports.streamState().streamTextId
      if (doneMeta && Object.keys(doneMeta).length && doneStreamId) {
        const streamItem = ports.items.value.find(x => x.id === doneStreamId)
        if (streamItem?.kind === 'text' && streamItem.role === 'assistant') {
          streamItem.metadata = { ...(streamItem.metadata || {}), ...doneMeta }
        }
      }
      const it = Number(d.input_tokens ?? 0) || 0
      const ot = Number(d.output_tokens ?? 0) || 0
      if (it || ot) {
        ports.items.value.push({
          kind: 'turn_stats',
          inputTokens: it,
          outputTokens: ot,
          durationSec: ports.turnElapsed.value,
        })
      }
      ports.budgetSnapshot.value = (d.budget && typeof d.budget === 'object')
        ? (d.budget as Record<string, BudgetSnapshot>)
        : null
      // **只在带 `context` 字段时更新**：一段结束的 `done` 不带它，无条件覆盖会把
      // 上一段的构成清成 null —— 这就是"上下文构成偶发变空"的直接成因（与下方
      // verification 的 hasOwnProperty 保护同一类问题，那里早有注释）。
      if (Object.prototype.hasOwnProperty.call(d, 'context')) {
        ports.contextSnapshot.value = (d.context && typeof d.context === 'object')
          ? (d.context as ContextSnapshot)
          : null
        const snap = ports.contextSnapshot.value
        if (snap && ports.persistContextSnapshot) {
          // 传**事件所属会话**：`done` 可能来自后台会话，按当前视图记会把 A 的构成写到 B。
          ports.persistContextSnapshot(sid, snap)
        }
      }
      ports.cacheSnapshot.value = (d.cache && typeof d.cache === 'object')
        ? (d.cache as CacheSnapshot)
        : null
      // N6：本轮验证结论（只会在最终 done 上带）。`not-needed` 不插行。
      projectVerification(ports.items.value, d.verification, ports.t)
      // 只有**带这个字段**的终态帧才更新快照：一段结束的 done 不带 verification，
      // 不能把上一段的结论清掉。
      if (Object.prototype.hasOwnProperty.call(d, 'verification')) {
        ports.verificationSnapshot.value = normalizeVerification(d.verification)
      }
      void ports.refreshSessionCost(sid)
    } else if (type === 'turn_done') {
      ports.flushStreamingFlags()
      ports.loading.value = false
      ports.stopTurnTimer()
      ports.closeSessionStream(sid)
      ports.refreshInbox()
      ports.flushPendingInboxWake()
      ports.flushGapResync(sid)
    } else if (type === 'approval') {
      const callId = String(d.id ?? d.tool_call_id ?? Date.now())
      ports.interactionScope.addApproval({
        id: callId,
        toolName: String(d.name ?? 'tool'),
        arguments: String(d.arguments ?? ''),
        expiresAt: Date.now() + ports.approvalTimeoutMs,
        sessionId: sid,
        runGen: ports.runOf(sid).gen,
      })
      ports.ensureApprovalTimer()
    } else if (type === 'ask') {
      ports.interactionScope.addQuestion({
        id: String(d.id ?? d.tool_call_id ?? Date.now()),
        question: String(d.question ?? d.content ?? ports.t('common.needs_your_confirmation')),
        options: Array.isArray(d.options) ? d.options.map((option: unknown) => String(option)) : [],
        allowFreeText: d.allow_free_text !== false,
        expiresAt: Date.now() + ports.askTimeoutMs,
        sessionId: sid,
        runGen: ports.runOf(sid).gen,
      })
      ports.ensureAskTimer()
    } else if (type === 'stream_gap') {
      ports.scheduleGapResync(sid)
    } else if (type === 'output_redacted') {
      // 本机路径只做**展示脱敏**，不是终态：插一条 info notice，继续收流。
      // 不能复用 guardrail_blocked 的分支 —— 那会关流并把整轮回答截断。
      const note = typeof d.content === 'string' && d.content
        ? d.content
        : ports.t('common.output_redacted')
      ports.items.value.push({
        kind: 'notice',
        tone: 'info',
        content: note,
        id: `redact-${String(d.id ?? Date.now())}`,
      })
    } else if (type === 'guardrail_blocked') {
      ports.flushStreamingFlags()
      ports.loading.value = false
      ports.stopTurnTimer()
      ports.closeSessionStream(sid)
      ports.clearPendingInboxWake()
      const reason = typeof d.content === 'string' && d.content
        ? d.content
        : ports.t('admin.request_blocked_by_security_policy')
      ports.items.value.push({
        kind: 'notice',
        tone: 'warning',
        content: reason,
        id: `guard-${String(d.id ?? Date.now())}`,
      })
      ports.notify.warning(reason)
    } else if (type === 'error') {
      ports.flushStreamingFlags()
      ports.loading.value = false
      ports.stopTurnTimer()
      ports.closeSessionStream(sid)
      ports.clearPendingInboxWake()
      const rawText = typeof d.content === 'string' && d.content
        ? d.content
        : (typeof d.error === 'string' && d.error ? d.error : '')
      if (rawText && ports.isProviderAuthError(rawText)) {
        ports.offerSetupTour('provider-auth', ports.actionableStreamError(rawText), 'error')
      } else {
        ports.notify.error(
          rawText ? ports.actionableStreamError(rawText) : ports.t('errors.request_failed_2'),
        )
      }
    } else if (type === 'collab_changed') {
        ports.onCollabChanged?.(sid)
    } else if (type === 'collab_revoked') {
        ports.onCollabRevoked?.(sid)
    } else if (type === 'job.started' || type === 'job.settled') {
      // 作业事件是旁路（没有 tool_call 卡片）：单独进后台任务状态。
      ports.pushJobEvent?.(sid, { ...d, type })
    } else if (typeof type === 'string' && type.startsWith('subagent.')) {
      const event = (Object.keys(d).length ? { ...d, type } : { ...evt }) as unknown as SubagentEvent
      ports.pushSubagentEvent(event, frameId)
    }
  }
}
