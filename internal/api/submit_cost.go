package api

// 计价口径下发（`llm_config.cost_per_1k_*`）。
//
// **为什么需要它**：引擎侧 `python-engine/app/agent/runtime.py` 的 cost 预算轴
// （M24）读 `llm_config.cost_per_1k_input` / `cost_per_1k_output` 来换算
// "本 run 花了多少钱"，但**这个字段从来没有人写** —— 网关侧的构造点
// （`submit_handler.go` 的 `llmConfig["model"] = ...` 一段）只填 mode / tools_mode /
// model / provider / max_tokens。于是引擎每次都读到 0：
//
//	_cost_per_1k_in  = 0.0
//	_cost_per_1k_out = 0.0
//	_cost_spent()    = 0.0        ⇒ cost 轴永远不越界、快照里 cost.used 恒 0
//
// 表现就是"设了每日费用上限，却永远不会停"。
//
// **从哪取值**：复用网关**唯一**的按模型单价来源 `model_prices`
// （`usage_pricing.go` 的 `lookupPrice`，由 `python-engine/app/pricing/sync.py`
// 多源交叉验证后写入，USD / 1k tokens，进程内 5 分钟缓存）。
// 不在这里另立一份价表 —— 两份必然漂移，而计费观测（`usage_events.cost_cents`）
// 与引擎侧的预算判断必须是同一个数。
//
// **单位**：下发的是 `USD / 1000 tokens`，与 `usageCostUSD` 的换算公式
// `tokens/1000 * usd_per_1k` 逐字同形，所以引擎算出的 cost 与网关记的账同源。
// 注意引擎注释里把该字段称作 "credits/1000 tokens" —— 那是 billing 域整体删除前的
// 旧单位；口径上仍是"每 1000 token 的单价"，公式不变，只是量纲沿用 USD。
//
// **取不到价格时不写**：与 `usageCostCents` 返回 nil（"不知道"）而不是 0（"免费"）
// 同一理由。不写 ⇒ 引擎侧 `or 0.0` 兜底为 0 ⇒ cost 轴不触发，行为与 M24 之前一致；
// 写 0 则会把"缺价"伪装成"免费"，反而更难发现。

import (
	"context"
	"log/slog"
	"strings"
	"time"
)

// costPriceLookupTimeout 是提交链路上查一次单价的预算。
//
// 单价查询命中缓存时是纯内存操作；回源也只是一条带索引的点查。给 2s 是为了
// 让"价格表抖动"绝不可能变成"用户提交卡住"：查不到就按"不知道"处理，下一轮再试。
const costPriceLookupTimeout = 2 * time.Second

// applyCostDefaults 把当前模型的单价注入发给引擎的 `llm_config`。
//
// 与 `applyMaxOutputDefault` 同一条优先级原则：**只在请求没带时注入** ——
// 前端 / 外部调用方显式给的 `cost_per_1k_*` 优先，本函数不覆盖。
func applyCostDefaults(ctx context.Context, llmConfig map[string]interface{}, model string) {
	if llmConfig == nil {
		return
	}
	_, hasIn := llmConfig["cost_per_1k_input"]
	_, hasOut := llmConfig["cost_per_1k_output"]
	if hasIn && hasOut {
		return
	}
	model = strings.TrimSpace(model)
	if model == "" {
		return
	}

	lctx, cancel := context.WithTimeout(ctx, costPriceLookupTimeout)
	defer cancel()

	entry := lookupPrice(lctx, model)
	if !entry.found {
		// 缺价不是错误：价格表还没同步到该模型时，cost 轴静默不触发。
		slog.Debug("cost defaults: no price for model, cost axis stays inert", "model", model)
		return
	}
	if !hasIn {
		llmConfig["cost_per_1k_input"] = entry.inputPer1k
	}
	if !hasOut {
		llmConfig["cost_per_1k_output"] = entry.outputPer1k
	}
}
