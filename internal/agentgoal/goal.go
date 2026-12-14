// Goal FSM（P6）—— 目标级自动续跑。
//
// 对照实现：Reasonix `internal/session/control/goal.go` 的 `goalMachine` +
// `turn_orchestrator.go` 的 `advanceGoalAfterTurn`（run_loop 注释："In Goal mode the FSM
// auto-continues"）。Chiron 在 P1c 已实现**单次提交内**的有限续跑
// （internal/api/submit_handler.go 的 maxGoalEnforceRounds）；本文件补的是**跨轮**的那一半：
// 目标的状态被**记下来**（跨用户请求），于是"上一次没做完"不会因为用户没再说话就消失。
//
// 设计纪律（与 P1 判定层一致）：
//
//  1. **Advance 是纯函数** —— 不读时钟、不读网络；时间戳由调用方写入（便于单测）。
//  2. **有界** —— 回合数（RoundsUsed vs MaxRounds）是硬闸门，防止"永不收敛的目标"烧 token。
//     到顶即 blocked（**不是** completed）—— 如实说"没做完"，绝不谎报。
//  3. **失败不伪装成继续** —— Failed 直接 blocked（要人介入），而不是无限续跑到预算耗尽。
package agentgoal

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"strings"
)

// GoalStatus 是目标的生命周期状态。
type GoalStatus string

const (
	// GoalActive：目标进行中（可以继续推进）。
	GoalActive GoalStatus = "active"
	// GoalCompleted：目标已达成（host 证据支持）。
	GoalCompleted GoalStatus = "completed"
	// GoalBlocked：目标卡住 / 到顶 —— **没有达成**，需要人或新的输入。
	GoalBlocked GoalStatus = "blocked"
	// GoalAbandoned：回合非自然结束（取消 / 超时），目标结论不适用。
	GoalAbandoned GoalStatus = "abandoned"
)

// Goal 是一个会话级的目标。
type Goal struct {
	ID          string     `json:"id"`
	SessionID   string     `json:"session_id"`
	Description string     `json:"description"`
	Status      GoalStatus `json:"status"`
	// RoundsUsed 是**当前小目标**已消耗的续跑回合数（**由 host 计数**，模型不能改）。
	// 换到下一个清单项时归零 —— 20 轮的墙只拦"这一件事卡住"，不拦整条任务。
	RoundsUsed int `json:"rounds_used"`
	// MaxRounds 是**单个小目标**的续跑回合上限（0 表示用 DefaultGoalRounds）。
	MaxRounds int `json:"max_rounds"`
	// TotalRounds 是**整条任务**累计消耗的续跑回合数（跨小目标累加，只增不减）。
	TotalRounds int `json:"total_rounds"`
	// MaxTotalRounds 是整条任务的累计回合上限（0 表示用 DefaultMaxTotalRounds）。
	MaxTotalRounds int `json:"max_total_rounds"`
	// SubGoal 是当前小目标的指纹（见 SubGoalOf）。它变化即"推进到下一件事"，
	// RoundsUsed 随之归零。为空表示还没有可识别的小目标边界（整条任务算一个）。
	SubGoal   string `json:"sub_goal,omitempty"`
	UpdatedAt int64  `json:"updated_at"`
	// Items 是**最近一次看到的任务清单**（模型通过 `todo_write` 写的，由 host 从
	// `todo_updated` 事件读出）。
	//
	// 为什么要存进 Goal：清单只在模型调用 `todo_write` 的那一轮出现在事件流里。续跑轮
	// 的第二、三轮通常不再重写清单（清单已经在往来历史里），如果每轮只从**当轮**事件
	// 读，续跑链从第二轮起就"没有清单" —— 判定层随即认为"没有未完成项"，又回到
	// "没有错误 + 有正文 = 完成"的老路。清单必须跨轮活下去。
	//
	// 与判定层 I2 的关系：清单是模型写的，所以它**只被用来收紧判定**（见
	// `verdict.go::derive` 的 goal-progress）—— 它能让回合从 Completed 降为
	// Incomplete，任何清单状态都不足以把回合判成 Completed。
	Items []SubGoalItem `json:"items,omitempty"`
	// LastReason 是最近一次推进的原因（给用户/日志）。
	LastReason string `json:"last_reason,omitempty"`
	// BudgetAxis 是最近一次**段级预算撞墙**的轴名（空 = 上一轮没撞墙）。
	BudgetAxis string `json:"budget_axis,omitempty"`
	// BudgetWalls 是**同一个轴连续**撞墙的次数。
	//
	// 撞墙判 Incomplete 让续跑接上，前提是"新的一段有额度"。但如果这条任务在
	// 这一档额度下每轮都立刻撞墙（例如历史已经撑满窗口），续跑就不会有任何进展 ——
	// 那时继续跑只是在同一堵墙上重复 200 次。所以连续同轴撞墙到 MaxBudgetWalls
	// 就判 blocked，并如实告诉用户"要提额，不是再等等"。换一个轴（或某轮没撞墙）
	// 从零重新计：那说明任务在推进，只是卡在另一处。
	BudgetWalls int `json:"budget_walls,omitempty"`
	// VerifyFrozen 是**连续**因为"改了没验"而被冻结的回合数（host 计数，模型不能改）。
	//
	// 这是 P0 的强制力所在：`judge` 观测到"改动未验证"只把回合判成 Incomplete，
	// 模型下一轮照样可以继续改文件而不验。把这一观测**跨轮累计**，到
	// MaxVerifyFreezes 就判 blocked —— 观测因此长出约束力。
	//
	// 为什么必须跨轮：单轮里"改了没验"可能只是还没来得及（改完下一步就是跑测试）。
	// 连续多轮都没验，才说明模型在持续回避验证，此时续跑只会重复同一段轨迹。
	// 一旦出现**成功验证**或那一轮没有改动，计数归零：任务在推进，不惩罚。
	VerifyFrozen int `json:"verify_frozen,omitempty"`
	// VerifyFrozenTargets 是最近一次冻结时点名过的"改了没验"目标（给用户看）。
	VerifyFrozenTargets []string `json:"verify_frozen_targets,omitempty"`
}

// MaxVerifyFreezes 是"改了没验"连续被判 Incomplete 的上限：**给两次机会**。
//
// 一次不够：改完到跑验证之间天然有一轮间隔（模型先批量改、再统一验），一上来就
// blocked 会误伤正常节奏。两次以上没有意义：第三轮往往只会重复第二轮的改动，
// 而验证一条没跑 —— 此时继续跑就是白烧 token 并扩大未验证的改动面。到顶判 blocked
// 并点名未验证目标，让用户或下一次输入介入。
const MaxVerifyFreezes = 2

// MaxBudgetWalls 是同轴连续撞墙的上限：**给两次机会**。
//
// 一次不够：单段额度用完时，第二段常常刚好能补齐（跑完剩下两条命令、写个结论）。
// 两次以上没有意义：额度是每段固定的，接上来还是同样的额度 —— 第三次只会重复
// 第二次的结果，白烧一整段。届时判 blocked 并点名轴，用户据此去提额。
const MaxBudgetWalls = 2

// DefaultGoalRounds 是**单个小目标**的续跑轮数上限（不是整条任务的上限）。
//
// 层级必须分清：一条长任务由多个小目标串起来（清单里的每一条），每个小目标最多
// 跑 20 轮；小目标推进到下一个，计数就重置。20 轮原来被当作**整条任务**的总上限，
// 于是一次典型的代码任务（定位 → 改 → 跑测试 → 修 → 再跑）第 20 轮之后整条链就
// 判 blocked，用户看到的是"长任务做不长" —— 这是层级错误，不是数字大小问题。
//
// 为什么仍要有个上限：卡在同一个死结上的小目标会反复撞墙，无上限等于无人看管的
// token 燃烧。到顶即 blocked（**不是** completed）—— 如实说"这个小目标没做完"，
// 让人或下一次输入来换方向。整条任务的成本闸门见 DefaultMaxTotalRounds。
const DefaultGoalRounds = 20

// DefaultMaxTotalRounds 是**整条任务**的累计轮数上限（成本闸门）。
//
// 单个小目标放开到 20 轮之后，缺的就是这一层：chiron 的 token 预算只在 per-run 层
// （`AGENT_RUN_MAX_TOKENS`），续跑链上没有跨轮预算，所以"小目标数 × 20 轮"必须有
// 一个总闸门，否则模型可以无限列新小目标把成本推到底。取 200（等于 10 个满额
// 小目标），同时必须小于链级墙钟预算能容纳的轮数（见 config.AgentGoalTimeout）。
const DefaultMaxTotalRounds = 200

// EffectiveMaxRounds 返回**单个小目标**生效的回合上限。
func (g Goal) EffectiveMaxRounds() int {
	if g.MaxRounds > 0 {
		return g.MaxRounds
	}
	return DefaultGoalRounds
}

// EffectiveMaxTotalRounds 返回**整条任务**生效的累计回合上限。
func (g Goal) EffectiveMaxTotalRounds() int {
	if g.MaxTotalRounds > 0 {
		return g.MaxTotalRounds
	}
	return DefaultMaxTotalRounds
}

// SubGoalItem 是清单里的一条 —— 只保留判定"小目标边界"需要的两项。
type SubGoalItem struct {
	Content string
	Status  string
}

// SubGoalOf 由任务清单推出**当前小目标**的稳定指纹，空串表示还没有边界。
//
// 取"第一个进行中"的项；没有进行中的就取第一个未完成的（下一个待办）—— 后者让
// 模型刚写完清单、还没开始动第一项时就已经有边界，不至于把整份清单算作一个目标。
// 指纹用哈希而不是原文：清单条目可能很长且含换行，塞进 Redis 的 goal JSON 会膨胀，
// 而判等只需要稳定；同样的 content 永远得到同样的指纹。
//
// 空清单返回空串 —— 没有清单就没有小目标边界，此时整条任务算一个目标（保守：
// 20 轮不重置），而不是把 20 轮无限续下去。
func SubGoalOf(items []SubGoalItem) string {
	pick := ""
	for _, it := range items {
		if strings.EqualFold(strings.TrimSpace(it.Status), "in_progress") {
			pick = it.Content
			break
		}
	}
	if pick == "" {
		for _, it := range items {
			if !strings.EqualFold(strings.TrimSpace(it.Status), "completed") {
				pick = it.Content
				break
			}
		}
	}
	pick = strings.TrimSpace(pick)
	if pick == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(pick))
	return hex.EncodeToString(sum[:6])
}

// PendingOf 从一份清单里挑出**尚未完成**的条目内容（按清单顺序）。
//
// 只认 `completed`：清单是模型写的，状态字符串的形状不受控（空串、中文别名、
// 拼错），所以"不是 completed 就算没做完"—— fail-closed，宁可多续一轮，也不能
// 把没做的事判成做完。空内容的条目跳过：没有可点名的事，列进续跑指令只是噪声。
//
// 抽成包级函数是给 `internal/api` 用的：网关在**本轮**拿到清单时就要算未完成项
// （判定发生在轮内收尾），此时手上只有 `[]SubGoalItem`，还没有回写到 Goal。
func PendingOf(items []SubGoalItem) []string {
	var out []string
	for _, it := range items {
		if strings.EqualFold(strings.TrimSpace(it.Status), "completed") {
			continue
		}
		content := strings.TrimSpace(it.Content)
		if content == "" {
			continue
		}
		out = append(out, content)
	}
	return out
}

// PendingItems 返回清单里**尚未完成**的条目内容（按清单顺序）。
//
// 只读 `Items`，不读 `SubGoal` 指纹 —— 指纹是给轮数归零用的，判定要的是"还剩几件事"。
func (g Goal) PendingItems() []string {
	return PendingOf(g.Items)
}

// SetItems 用最新看到的清单替换目标上的清单，并同步当前小目标指纹。
//
// 两件事必须一起做：指纹决定"轮数要不要归零"，清单决定"判定层看到几件未完成"。
// 分开更新会出现"轮数按新清单计、判定还看旧清单"的错位。
//
// **空清单原样返回**：`items` 为空表示"这一轮引擎没发 `todo_updated`"，而不是
// "模型把清单清空了"（网关侧的 `parseTodoItems` 对空数组直接返回 ok=false，空清单
// 根本到不了这里）。若这里把它当成"清空"，续跑的第二轮就会丢掉第一轮建的清单 ——
// 而判定层正是靠它确认"还有几件事没做"。
func (g Goal) SetItems(items []SubGoalItem) Goal {
	if len(items) == 0 {
		return g
	}
	g.Items = append([]SubGoalItem(nil), items...)
	return BeginRound(g, SubGoalOf(items))
}

// BeginRound 在**每轮开始前**把目标绑定到当轮的小目标。
//
// 指纹变化意味着"上一件事已经推进到下一件"，于是单小目标的轮数清零 —— 这是
// "20 轮拦的是单个小目标、不是整条任务"的落点。TotalRounds 不清零：它是整条
// 任务的成本闸门，跨小目标累加。
func BeginRound(g Goal, subGoal string) Goal {
	if subGoal == "" || subGoal == g.SubGoal {
		return g
	}
	g.SubGoal = subGoal
	g.RoundsUsed = 0
	g.LastReason = "sub-goal advanced: per-sub-goal continuation rounds reset"
	return g
}

// NewGoal 建一个 active 目标。
func NewGoal(id, sessionID, description string, now int64) Goal {
	return Goal{
		ID:          id,
		SessionID:   sessionID,
		Description: description,
		Status:      GoalActive,
		UpdatedAt:   now,
	}
}

// Advance 依据**一次回合的判定结果**推进目标，返回更新后的目标与"是否应继续跑".
//
// 这是 goalMachine 的核心转移（纯函数）。调用方负责把返回的目标持久化。
func Advance(g Goal, report Report, now int64) (Goal, bool) {
	g.UpdatedAt = now
	switch report.Outcome {
	case Completed, None:
		g.Status = GoalCompleted
		g.LastReason = "host evidence satisfied every obligation"
		return g, false

	case Failed:
		// 硬失败：交给用户/运维，不自动续跑（继续跑只会在同一堵墙上再撞几次）。
		g.Status = GoalBlocked
		g.LastReason = "turn failed: " + firstReason(report)
		return g, false

	case Blocked:
		// 取消 / 超时：结论不适用，目标不推进也不判死。
		g.Status = GoalAbandoned
		g.LastReason = "turn ended without a conclusion (cancelled or truncated)"
		return g, false

	case Incomplete:
		g.RoundsUsed++
		g.TotalRounds++
		// P0 冻结闸门：本回合有"改了没验"的目标 ⇒ 累计一次冻结。
		//
		// 位置在撞墙闸门**之前**：冻结是"模型回避验证"的直接证据，比预算更该先判 ——
		// 撞墙只是额度用完（换一段还有机会），而连续不验证说明续跑只会重复同一轨迹，
		// 且会持续扩大未验证的改动面。两者同时成立时，先说清"你没验"，用户才知道
		// 真正卡在哪里。
		//
		// 一旦本回合无未验证改动（模型补上了验证，或压根没改），计数归零：
		// 这只惩罚"连续回避"，不惩罚"改得多"。
		if advanceVerifyFreeze(&g, report) {
			g.Status = GoalBlocked
			g.LastReason = fmt.Sprintf(
				"%d change(s) were still unverified after %d consecutive round(s): %s; run a verification before continuing",
				len(report.Unverified), g.VerifyFrozen, strings.Join(report.Unverified, ", "))
			return g, false
		}
		// 同轴连续撞墙闸门：段级预算判 Incomplete 是为了"下一段接着跑"，前提是下一段
		// 真有额度。同一档额度下每轮都立刻撞墙时（例如历史已撑满上下文窗口），续跑
		// 不会有任何进展 —— 那就不该继续，而是如实说"要提额"。
		if axis := report.BudgetAxis; axis != "" {
			if axis == g.BudgetAxis {
				g.BudgetWalls++
			} else {
				g.BudgetAxis = axis
				g.BudgetWalls = 1
			}
			if g.BudgetWalls >= MaxBudgetWalls {
				g.Status = GoalBlocked
				g.LastReason = fmt.Sprintf(
					"the %s budget was exhausted %d rounds in a row; continuing needs a higher limit",
					axis, g.BudgetWalls)
				return g, false
			}
		} else {
			// 这一轮没撞墙（在推进，只是没做完）⇒ 撞墙计数归零。
			g.BudgetAxis = ""
			g.BudgetWalls = 0
		}
		// 两层闸门，顺序有意义：先判**单个小目标**（这一件事卡住了 → 换方向），
		// 再判**整条任务**（成本到底了 → 停）。反过来的话，一个满额小目标会被
		// 误报成"整条任务超预算"，用户看不出到底哪一层拦的。
		if g.RoundsUsed >= g.EffectiveMaxRounds() {
			g.Status = GoalBlocked
			g.LastReason = "sub-goal continuation budget exhausted: " + firstReason(report)
			return g, false
		}
		if g.TotalRounds >= g.EffectiveMaxTotalRounds() {
			g.Status = GoalBlocked
			g.LastReason = "task continuation budget exhausted: " + firstReason(report)
			return g, false
		}
		g.Status = GoalActive
		g.LastReason = "continuing: " + firstReason(report)
		return g, true
	}

	// 未知 outcome：不猜 —— 保持原状且不续跑（fail-closed）。
	g.LastReason = "unknown turn outcome: " + string(report.Outcome)
	return g, false
}

// advancedVerifyFreeze 的说明见 Advance；这里单独成函数是为了让"冻结计数怎么变"
// 只有**一处定义** —— `Advance` 用它判 blocked，验收报告也读它算出的计数，
// 两处各写一遍迟早会漂移成"报告说冻结了 1 轮、闸门按 2 轮算"。
//
// 返回 true 表示本次已到上限、调用方应判 blocked。注意它在**到上限时也已经**递增
// 并把目标记下：报告要如实说"连续 N 轮未验证"，而不是少算一轮。
func advanceVerifyFreeze(g *Goal, report Report) bool {
	if len(report.Unverified) == 0 {
		// 本回合没有未验证改动（补上了验证，或压根没改）⇒ 只惩罚"连续回避"。
		g.VerifyFrozen = 0
		g.VerifyFrozenTargets = nil
		return false
	}
	g.VerifyFrozen = FrozenRoundsAfter(*g, report)
	g.VerifyFrozenTargets = append([]string(nil), report.Unverified...)
	return g.VerifyFrozen >= MaxVerifyFreezes
}

// FrozenRoundsAfter 是"这一轮跑完之后，连续未验证轮数会是多少"。
//
// 导出的原因：验收报告要在**同一轮**里给出这个数字，而 `Advance` 只在续跑循环里
// 才跑。两处各算一遍迟早漂移（报告说 1 轮、闸门按 2 轮判），所以计数规则只有这一个
// 定义，`advanceVerifyFreeze` 也调它。
func FrozenRoundsAfter(g Goal, r Report) int {
	if len(r.Unverified) == 0 {
		return 0
	}
	return g.VerifyFrozen + 1
}

// Terminal 判断目标是否已到终态（不再推进）。
func (g Goal) Terminal() bool {
	return g.Status == GoalCompleted || g.Status == GoalBlocked || g.Status == GoalAbandoned
}

func firstReason(report Report) string {
	if len(report.Reasons) > 0 {
		return report.Reasons[0]
	}
	return string(report.Outcome)
}
