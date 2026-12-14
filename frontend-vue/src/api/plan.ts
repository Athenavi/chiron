/**
 * 计划审批的数据面（网关 internal/api/plan_handler.go → Redis `plan:{sid}`）。
 *
 * 三个端点对位「看、改、批」：
 *
 *   GET  /v1/conversations/{id}/plan                  读当前在议计划（无计划是 200 + plan:null）
 *   POST /v1/conversations/{id}/plan                  模型改稿（返回 diff，旧批准随之失效）
 *   POST /v1/conversations/{id}/plan/{plan_id}/decide 用户审批（revision 不匹配即 409）
 *
 * 两条必须守住的口径：
 *
 * - **不改写 revision**。用户批的是「他看到的那一版」，所以 decide 必须带前端手里
 *   的 revision，而不是回读后再提交。后端用 Lua 单次比较，两个并发请求只有一个能成。
 * - **409 不是失败，是「稿子变了」**。后端会在 `data.plan` 里带当前稿，调用方应当
 *   用它刷新界面并让用户重新看，而不是把这次点击当错误弹个红条。
 *
 * 存储不可用是 503（Code=`plan_store_unavailable`），与「没有计划」的 404/200+null
 * 是两件事：前者请重试，后者去创建。混起来会让一次 Redis 抖动看起来像计划丢了。
 */
import { api } from './index'
import { errorCode, errorStatus } from '../utils/apiError'

/** 计划本身。`epoch` 只在 approved 之后才有意义（未批准时为 0）。 */
export interface Plan {
  plan_id: string
  session_id: string
  turn_id?: string
  /** 每次改稿 +1；批准状态绑定到 revision，改稿即失效。 */
  revision: number
  /** 完整计划正文（不是 patch）。 */
  content: string
  approved: boolean
  /** 已批准时由 host 递增；引擎持有它作为执行凭据。 */
  epoch: number
}

export type PlanDiffKind = 'same' | 'add' | 'del'

export interface PlanDiffLine {
  kind: PlanDiffKind
  text: string
}

/**
 * 后端算好的修订差异（行级 LCS）。
 *
 * 注意它**不是 unified diff 文本**：`kind` 已经分好类，直接渲染即可，
 * 不要喂给 `diffParse.ts`（那边解析 file/hunk/context，形状不同）。
 */
export interface PlanDiff {
  lines: PlanDiffLine[]
  added: number
  removed: number
  /** 一侧超长、退化为「整份重写」时为 true。 */
  truncated: boolean
}

export interface PlanView {
  plan: Plan | null
  /** 仅在改稿响应里有值。 */
  diff?: PlanDiff
}

export type PlanDecision = 'approve' | 'reject'

/** 读当前在议计划；无计划返回 `{ plan: null }`，不抛错。 */
export async function getPlan(sessionId: string): Promise<PlanView> {
  if (!sessionId) return { plan: null }
  const { data } = await api.get(`/v1/conversations/${encodeURIComponent(sessionId)}/plan`)
  return normalizePlanView(data?.data)
}

/** 模型改稿。旧批准随之失效（后端 revision+1 且 approved=false）。 */
export async function revisePlan(
  sessionId: string,
  payload: { content: string; planId?: string; turnId?: string },
): Promise<PlanView> {
  const { data } = await api.post(`/v1/conversations/${encodeURIComponent(sessionId)}/plan`, {
    plan_id: payload.planId ?? '',
    content: payload.content,
    turn_id: payload.turnId ?? '',
  })
  return normalizePlanView(data?.data)
}

export interface DecideResult {
  /** true = 已落库；false = 稿子变了（409），`view.plan` 是最新稿。 */
  applied: boolean
  view: PlanView
}

/**
 * 审批：批准或驳回**你看到的那一版**。
 *
 * 不抛 409 —— 把它翻成 `applied: false` 并带回当前稿，因为「你批的不是这一版」
 * 是正常的并发结果，不是需要用户理解的技术错误。
 */
export async function decidePlan(
  sessionId: string,
  planId: string,
  revision: number,
  action: PlanDecision,
): Promise<DecideResult> {
  try {
    const { data } = await api.post(
      `/v1/conversations/${encodeURIComponent(sessionId)}/plan/${encodeURIComponent(planId)}/decide`,
      { revision, action },
    )
    return { applied: true, view: normalizePlanView(data?.data) }
  } catch (err) {
    if (isRevisionConflict(err)) {
      // 后端的 409 把当前稿放在 `data.plan`；读不到也不该把 409 变成抛错。
      const current = (err as { response?: { data?: { data?: unknown } } })?.response?.data?.data
      return { applied: false, view: normalizePlanView(current) }
    }
    throw err
  }
}

/** 当前已批准的 epoch（未批准为 0）。 */
export async function getPlanEpoch(sessionId: string): Promise<number> {
  if (!sessionId) return 0
  const { data } = await api.get(`/v1/conversations/${encodeURIComponent(sessionId)}/plan/epoch`)
  const raw = data?.data?.epoch
  return typeof raw === 'number' && Number.isFinite(raw) && raw > 0 ? raw : 0
}

/** 409 + `plan_revision_conflict` 才算「稿子变了」；其它 409 照常抛。 */
export function isRevisionConflict(err: unknown): boolean {
  return errorStatus(err) === 409 && errorCode(err) === 'plan_revision_conflict'
}

function normalizePlanView(raw: unknown): PlanView {
  if (!raw || typeof raw !== 'object') return { plan: null }
  const o = raw as Record<string, unknown>
  return { plan: normalizePlan(o.plan), diff: normalizeDiff(o.diff) }
}

function normalizePlan(raw: unknown): Plan | null {
  if (!raw || typeof raw !== 'object') return null
  const o = raw as Record<string, unknown>
  const planId = typeof o.plan_id === 'string' ? o.plan_id : ''
  if (!planId) return null
  const revision = toInt(o.revision)
  // revision 非法说明这条记录已经坏了：宁可不显示，也不要让用户批一个
  // revision=0 的稿（后端会直接 400，用户只会看到莫名其妙失败）。
  if (revision <= 0) return null
  return {
    plan_id: planId,
    session_id: typeof o.session_id === 'string' ? o.session_id : '',
    turn_id: typeof o.turn_id === 'string' ? o.turn_id : undefined,
    revision,
    content: typeof o.content === 'string' ? o.content : '',
    approved: o.approved === true,
    epoch: toInt(o.epoch),
  }
}

function normalizeDiff(raw: unknown): PlanDiff | undefined {
  if (!raw || typeof raw !== 'object') return undefined
  const o = raw as Record<string, unknown>
  const lines = Array.isArray(o.lines)
    ? (o.lines as unknown[])
        .map((l) => normalizeDiffLine(l))
        .filter((l): l is PlanDiffLine => l !== null)
    : []
  return {
    lines,
    added: toInt(o.added),
    removed: toInt(o.removed),
    truncated: o.truncated === true,
  }
}

function normalizeDiffLine(raw: unknown): PlanDiffLine | null {
  if (!raw || typeof raw !== 'object') return null
  const o = raw as Record<string, unknown>
  const kind = o.kind
  if (kind !== 'same' && kind !== 'add' && kind !== 'del') return null
  return { kind, text: typeof o.text === 'string' ? o.text : '' }
}

function toInt(raw: unknown): number {
  if (typeof raw === 'number' && Number.isFinite(raw)) return Math.trunc(raw)
  if (typeof raw === 'string' && raw.trim() !== '') {
    const n = Number(raw.trim())
    return Number.isFinite(n) ? Math.trunc(n) : 0
  }
  return 0
}
