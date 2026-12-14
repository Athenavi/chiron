/** F12：当前用户的日费用预算读数（只读；管理端配额是唯一写入口）。 */
import { api } from './index'

export interface UsageBudget {
  user_used_cents: number
  user_limit_cents: number
  tenant_used_cents: number
  tenant_limit_cents: number
}

export async function getUsageBudget(): Promise<UsageBudget> {
  const { data } = await api.get('/v1/usage/budget')
  const p = data?.data ?? {}
  return {
    user_used_cents: Number(p.user_used_cents ?? 0) || 0,
    user_limit_cents: Number(p.user_limit_cents ?? 0) || 0,
    tenant_used_cents: Number(p.tenant_used_cents ?? 0) || 0,
    tenant_limit_cents: Number(p.tenant_limit_cents ?? 0) || 0,
  }
}

/** N13：成本建议（只读；绝不自动切换模型）。 */
export interface RoutingSuggestion {
  model: string
  provider: string
  calls: number
  cost_cents: number
  suggested_model: string
  suggested_provider: string
  current_input_per_1k: number
  current_output_per_1k: number
  suggested_input_per_1k: number
  suggested_output_per_1k: number
  estimated_savings_cents: number
  estimated_saving_pct: number
  confidence: 'high' | 'medium' | 'low' | string
  reason: string
}

export interface RoutingSuggestions {
  period_days: number
  total_cost_cents: number
  suggestions: RoutingSuggestion[]
  auto_switch: boolean
}

export async function getRoutingSuggestions(range: '7d' | '30d' | '90d' = '30d'): Promise<RoutingSuggestions> {
  const { data } = await api.get('/v1/billing/routing-suggestions', { params: { range } })
  const p = data?.data ?? {}
  return {
    period_days: Number(p.period_days ?? 0) || 0,
    total_cost_cents: Number(p.total_cost_cents ?? 0) || 0,
    suggestions: Array.isArray(p.suggestions)
      ? p.suggestions.map((raw: Record<string, unknown>) => ({
          model: String(raw.model ?? ''),
          provider: String(raw.provider ?? ''),
          calls: Number(raw.calls ?? 0) || 0,
          cost_cents: Number(raw.cost_cents ?? 0) || 0,
          suggested_model: String(raw.suggested_model ?? ''),
          suggested_provider: String(raw.suggested_provider ?? ''),
          current_input_per_1k: Number(raw.current_input_per_1k ?? 0) || 0,
          current_output_per_1k: Number(raw.current_output_per_1k ?? 0) || 0,
          suggested_input_per_1k: Number(raw.suggested_input_per_1k ?? 0) || 0,
          suggested_output_per_1k: Number(raw.suggested_output_per_1k ?? 0) || 0,
          estimated_savings_cents: Number(raw.estimated_savings_cents ?? 0) || 0,
          estimated_saving_pct: Number(raw.estimated_saving_pct ?? 0) || 0,
          confidence: String(raw.confidence ?? 'medium'),
          reason: String(raw.reason ?? ''),
        }))
      : [],
    auto_switch: !!p.auto_switch,
  }
}
