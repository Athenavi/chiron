package api

import (
	"context"
	"testing"
	"time"
)

// M24：`llm_config` 的注入必须**两条提交链路共用一处**。
//
// 这一批的起因是"有产出、无调用方"：`applyCostDefaults` 写好了、SSE 链路调了，
// 而统一链路 `/v1/chat/submit` 自己拼了一份 `llm_config`，于是同一个
// "每日费用上限"只对 `/submit` 生效 —— 用户从聊天页发起的回合永远不记账。
// 所以断言要打在"注入行为本身"上，而不是打在结构体字段上。

// seedPrice 往进程内单价缓存里写一条记录，让 lookupPrice 不必回源 DB。
//
// 用 `fetchedAt = now` 让它在 TTL 内命中；测试结束清空，避免污染同包其它用例。
func seedPrice(t *testing.T, model string, in, out float64) {
	t.Helper()
	priceCacheMu.Lock()
	priceCache[model] = priceEntry{
		inputPer1k:  in,
		outputPer1k: out,
		fetchedAt:   time.Now(),
		found:       true,
	}
	priceCacheMu.Unlock()
	t.Cleanup(clearPriceCache)
}

func TestApplyResolvedLLMConfigInjectsCostFromPriceTable(t *testing.T) {
	seedPrice(t, "cost-test-model", 1.5, 6.0)

	llmConfig := map[string]interface{}{}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		mode:      resolvedValue{Value: "normal"},
		toolsMode: resolvedValue{Value: "yolo"},
		model:     resolvedValue{Value: "cost-test-model"},
	})

	if got := llmConfig["cost_per_1k_input"]; got != 1.5 {
		t.Fatalf("cost_per_1k_input = %#v, want 1.5", got)
	}
	if got := llmConfig["cost_per_1k_output"]; got != 6.0 {
		t.Fatalf("cost_per_1k_output = %#v, want 6.0", got)
	}
	// 同一处注入，三个基础字段不能因此被漏掉。
	if llmConfig["mode"] != "normal" || llmConfig["tools_mode"] != "yolo" || llmConfig["model"] != "cost-test-model" {
		t.Fatalf("基础字段未写全: %#v", llmConfig)
	}
}

// 缺价必须**不写**：写了 0 会把"不知道"伪装成"免费"，cost 轴反而更难发现异常。
func TestApplyResolvedLLMConfigLeavesCostAbsentWhenPriceUnknown(t *testing.T) {
	priceCacheMu.Lock()
	priceCache["no-price-model"] = priceEntry{fetchedAt: time.Now(), found: false}
	priceCacheMu.Unlock()
	t.Cleanup(clearPriceCache)

	llmConfig := map[string]interface{}{}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		model: resolvedValue{Value: "no-price-model"},
	})

	if _, ok := llmConfig["cost_per_1k_input"]; ok {
		t.Fatalf("缺价时不应写入 cost_per_1k_input: %#v", llmConfig)
	}
	if _, ok := llmConfig["cost_per_1k_output"]; ok {
		t.Fatalf("缺价时不应写入 cost_per_1k_output: %#v", llmConfig)
	}
}

// 调用方显式给了单价时，网关注入不能覆盖它（与 applyMaxOutputDefault 同一优先级原则）。
func TestApplyResolvedLLMConfigKeepsExplicitCost(t *testing.T) {
	seedPrice(t, "cost-test-model", 1.5, 6.0)

	llmConfig := map[string]interface{}{
		"cost_per_1k_input":  float64(9),
		"cost_per_1k_output": float64(11),
	}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		model: resolvedValue{Value: "cost-test-model"},
	})

	if llmConfig["cost_per_1k_input"] != float64(9) || llmConfig["cost_per_1k_output"] != float64(11) {
		t.Fatalf("显式单价被覆盖: %#v", llmConfig)
	}
}

// provider 为空是合法状态（自动路由），此时不能写一个空串进去 ——
// 引擎侧 `llm_config.get("provider")` 拿到 "" 与"没有这个键"在 select 分支里表现不同。
func TestApplyResolvedLLMConfigOmitsEmptyProvider(t *testing.T) {
	llmConfig := map[string]interface{}{}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		model: resolvedValue{Value: "no-price-model"},
	})

	if _, ok := llmConfig["provider"]; ok {
		t.Fatalf("provider 为空时不应写入该键: %#v", llmConfig)
	}
}

func TestApplyResolvedLLMConfigWritesProviderWhenResolved(t *testing.T) {
	llmConfig := map[string]interface{}{}
	applyResolvedLLMConfig(context.Background(), llmConfig, agentConfig{
		model:    resolvedValue{Value: "no-price-model"},
		provider: resolvedValue{Value: "deepseek"},
	})

	if llmConfig["provider"] != "deepseek" {
		t.Fatalf("显式 provider 未下发: %#v", llmConfig)
	}
}

// nil map 时静默返回，不能 panic —— 统一链路的 body 可能完全没有 llm_config 键。
func TestApplyResolvedLLMConfigToleratesNilMap(t *testing.T) {
	applyResolvedLLMConfig(context.Background(), nil, agentConfig{
		model: resolvedValue{Value: "cost-test-model"},
	})
}
