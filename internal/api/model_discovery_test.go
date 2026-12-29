package api

import (
	"testing"
	"time"

	"github.com/Athenavi/chiron/config"
	"github.com/Athenavi/chiron/internal/settings"
)

// TestInferContextWindow 锁死 P1-f 的行为：
// 模型发现写回 llm_models 时必须给出**可用**的上下文窗口（此前写死 0，
// 导致前端上下文环分母恒为 0、环永远不显示），且推断不出时宁可返回 0。
func TestInferContextWindow(t *testing.T) {
	cases := []struct {
		model string
		want  int
	}{
		// 名字里显式声明窗口 —— 优先级最高
		{"claude-sonnet-4-128k", 128000},
		{"qwen3-32k", 32000},
		{"some-model-1m", 1000000},
		{"openai/gpt-4o_16k", 16000},
		// 已知家族（名字未声明时的保守估计）
		{"claude-sonnet-4-20250514", 200000},
		{"gpt-4o", 128000},
		{"gpt-4.1-mini", 1000000},
		{"gemini-2.5-pro", 1000000},
		{"deepseek-chat", 128000},
		{"kimi-k2-0905-preview", 128000},
		{"glm-4.6", 128000},
		{"qwen-max", 131072},
		{"llama-3.3-70b", 131072},
		{"grok-4", 131072},
		// 无法判断：返回 0，由前端决定不显示上下文环（不给误导性的分母）
		{"opencode-zen-unknown", 0},
		{"", 0},
	}
	for _, c := range cases {
		if got := inferContextWindow(c.model); got != c.want {
			t.Errorf("inferContextWindow(%q) = %d, want %d", c.model, got, c.want)
		}
	}
}

// TestPlanModelSyncPreservesUserState 锁死 2026-10-09 的修复（用户报
// 「/models 刷新后全部变回启用」）：
//
// 旧实现是「DELETE 该 provider 全部行 → 以 `enabled = true` 重新 INSERT」，
// 而且每次 `id` 都是新的 `gen_random_uuid()` ⇒ 管理员刚关掉的模型，**下一次模型发现
// 就被重新启用**（`GET /v1/models` 会触发发现，所以表现为"刷新后全部变回启用"）。
//
// 所以这里最要紧的断言是：**已存在的模型一次都不许出现在 Insert 里** ——
// 只要它进了 Insert，`enabled` 就必然被写回 true。
func TestPlanModelSyncPreservesUserState(t *testing.T) {
	existing := []existingModel{
		{ID: "row-1", Name: "claude-sonnet-4", Window: 200000},
		{ID: "row-2", Name: "gpt-4o", Window: 128000},
	}
	plan := planModelSync(existing, []discoveredModel{{ID: "claude-sonnet-4"}, {ID: "gpt-4o"}})

	if len(plan.Insert) != 0 {
		t.Fatalf("已存在的模型不许被重新 INSERT（那会把 enabled 写回 true）：%v", plan.Insert)
	}
	if len(plan.Delete) != 0 {
		t.Fatalf("仍在发现结果里的模型不许被删：%v", plan.Delete)
	}
	if len(plan.Keep) != 2 {
		t.Fatalf("应原样保留 2 行，实得 %d", len(plan.Keep))
	}
	// 行 id 也必须保留：前端 PUT /v1/admin/models/{id} 打的就是它，
	// 换了 id 就等于用户在下一次点击时打到一个不存在的行
	if plan.Keep[0].ID != "row-1" || plan.Keep[1].ID != "row-2" {
		t.Fatalf("行 id 必须原样保留，实得 %+v", plan.Keep)
	}
}

// TestPlanModelSyncWindowBackfillOnly 保住 P1-f 的口径：
// 网关**没上报**窗口时，只在"之前不知道"的时候用名字推断补一次，绝不覆盖已有值。
func TestPlanModelSyncWindowBackfillOnly(t *testing.T) {
	existing := []existingModel{
		{ID: "row-known", Name: "claude-sonnet-4", Window: 111111},    // 已有值 ⇒ 不许动
		{ID: "row-unknown", Name: "gpt-4o", Window: 0},                // 未知 ⇒ 推断补一次
		{ID: "row-hintless", Name: "opencode-zen-unknown", Window: 0}, // 推不出来 ⇒ 不补
	}
	// 三条都没上报窗口（Window 为 0）——正是"网关不给元数据"的现场。
	plan := planModelSync(existing, []discoveredModel{
		{ID: "claude-sonnet-4"}, {ID: "gpt-4o"}, {ID: "opencode-zen-unknown"},
	})

	if len(plan.BackfillWin) != 1 {
		t.Fatalf("只该补 1 行窗口，实得 %d：%+v", len(plan.BackfillWin), plan.BackfillWin)
	}
	got := plan.BackfillWin[0]
	if got.ID != "row-unknown" || got.Window != 128000 {
		t.Fatalf("应补 row-unknown 为 128000，实得 %+v", got)
	}
}

// TestPlanModelSyncReportedWindowOverridesInference 是本次修复的核心：
//
// 用户报（2026-11-15）「deepseek-v4.1-flash 有 1M 上下文，但 /chat 页显示 128000」。
// 根因不是推断表里 deepseek 那行写错了，而是**推断值一旦落库就再也改不掉**：
// 旧规则是"绝不覆盖已有值"，于是即便网关如实上报 1M，也永远写不回库里。
//
// 这条用例钉住新的权威性排序：provider 上报 > 库里已有 > 名字推断。
func TestPlanModelSyncReportedWindowOverridesInference(t *testing.T) {
	existing := []existingModel{
		// 家族表把 deepseek 一律猜成 128000，落库后就是这个值
		{ID: "row-ds", Name: "deepseek-v4.1-flash", Window: 128000},
	}
	plan := planModelSync(existing, []discoveredModel{
		{ID: "deepseek-v4.1-flash", Window: 1000000},
	})

	if len(plan.BackfillWin) != 1 {
		t.Fatalf("上报值与库里的推断值不同 ⇒ 必须回写一行，实得 %+v", plan.BackfillWin)
	}
	if got := plan.BackfillWin[0]; got.ID != "row-ds" || got.Window != 1000000 {
		t.Fatalf("应把 row-ds 纠正为上报的 1000000，实得 %+v", got)
	}
	// 已存在的行仍然不许走 Insert（那会把 enabled 写回 true）
	if len(plan.Insert) != 0 {
		t.Fatalf("已存在的行不许重新 INSERT：%+v", plan.Insert)
	}
}

// 上报值与库里一致时不该产生无谓的 UPDATE（每 5 分钟一次的模型发现不该反复写库）。
func TestPlanModelSyncReportedWindowNoopWhenEqual(t *testing.T) {
	existing := []existingModel{{ID: "row-1", Name: "gpt-4o", Window: 128000}}
	plan := planModelSync(existing, []discoveredModel{{ID: "gpt-4o", Window: 128000}})

	if len(plan.BackfillWin) != 0 {
		t.Fatalf("上报值与已有值相同，不该回写：%+v", plan.BackfillWin)
	}
	if len(plan.Keep) != 1 {
		t.Fatalf("应原样保留，实得 %+v", plan.Keep)
	}
}

// TestPlanModelSyncAddAndRemove 新发现的建、消失的删，且**只删消失的那些**
// （不能像旧实现那样"先全删"）。
func TestPlanModelSyncAddAndRemove(t *testing.T) {
	existing := []existingModel{
		{ID: "row-gone", Name: "removed-model", Window: 128000},
		{ID: "row-kept", Name: "gpt-4o", Window: 128000},
	}
	plan := planModelSync(existing, []discoveredModel{
		{ID: "gpt-4o"}, {ID: "brand-new-model"}, {ID: "gpt-4o"},
	})

	if len(plan.Insert) != 1 || plan.Insert[0].ID != "brand-new-model" {
		t.Fatalf("应只新建 brand-new-model（重复发现也只算一次），实得 %v", plan.Insert)
	}
	if len(plan.Delete) != 1 || plan.Delete[0] != "row-gone" {
		t.Fatalf("应只删除消失的那一行，实得 %v", plan.Delete)
	}
	if len(plan.Keep) != 1 || plan.Keep[0].ID != "row-kept" {
		t.Fatalf("应保留 row-kept，实得 %+v", plan.Keep)
	}
}

// 新模型若带上报窗口，直接用它落库，不必等下一次发现再回填。
func TestPlanModelSyncNewModelKeepsReportedWindow(t *testing.T) {
	plan := planModelSync(nil, []discoveredModel{{ID: "brand-new", Window: 1000000}})
	if len(plan.Insert) != 1 {
		t.Fatalf("应新建一行，实得 %+v", plan.Insert)
	}
	if got := plan.Insert[0]; got.ID != "brand-new" || got.Window != 1000000 {
		t.Fatalf("新模型应直接用上报窗口 1000000，实得 %+v", got)
	}
}

// 空发现结果 ⇒ 与旧实现一致：清空该 provider 的缓存行（并由后续发现重建）
func TestPlanModelSyncEmptyDiscoveryClears(t *testing.T) {
	existing := []existingModel{{ID: "row-1", Name: "a", Window: 1}}
	plan := planModelSync(existing, nil)
	if len(plan.Keep) != 0 || len(plan.Insert) != 0 {
		t.Fatalf("空发现不该保留/新建任何行：%+v", plan)
	}
	if len(plan.Delete) != 1 || plan.Delete[0] != "row-1" {
		t.Fatalf("空发现应清掉现有行，实得 %v", plan.Delete)
	}
}

// TestDecryptKeysetProviderKey 锁死 H20 后的口径：Redis keyset 的 `k` 是密文，
// 模型发现必须解密后才能拿去打上游 /models（否则 Bearer 里是一条 `v2:...` 必然 401）。
func TestDecryptKeysetProviderKey(t *testing.T) {
	cfg := &config.Config{AppSecret: "unit-test-secret"}
	cipher, err := settings.New(nil, cfg.AppSecret).EncryptString("sk-live-key")
	if err != nil {
		t.Fatalf("EncryptString: %v", err)
	}
	if got := decryptKeysetProviderKey(cfg, "openai", cipher); got != "sk-live-key" {
		t.Fatalf("密文应被还原为明文，实得 %q（cipher=%q）", got, cipher)
	}
	// 无前缀的历史明文值保持兼容
	if got := decryptKeysetProviderKey(cfg, "openai", "sk-legacy"); got != "sk-legacy" {
		t.Fatalf("旧明文值应原样返回，实得 %q", got)
	}
	// 解不开时返回空串（跳过该 key，绝不拿密文当 token）
	if got := decryptKeysetProviderKey(cfg, "openai", "v2:not-a-valid-envelope"); got != "" {
		t.Fatalf("非法密文应返回空串，实得 %q", got)
	}
}

// 管理端变更 provider 配置（base_url / key）后必须清掉发现节流，让下一次 /v1/models
// 立刻重新发现，而不是继续用最多 5 分钟前的缓存跳过。
func TestForgetModelsSynced(t *testing.T) {
	modelSyncMu.Lock()
	modelSyncLast["unit-provider"] = time.Now()
	modelSyncMu.Unlock()
	t.Cleanup(func() {
		modelSyncMu.Lock()
		delete(modelSyncLast, "unit-provider")
		modelSyncMu.Unlock()
	})
	if !modelsRecentlySynced("unit-provider") {
		t.Fatal("预置的同步标记应当命中节流")
	}
	forgetModelsSynced("unit-provider")
	if modelsRecentlySynced("unit-provider") {
		t.Fatal("清除后必须立刻重新发现，不能被节流窗口挡住")
	}
	forgetModelsSynced("missing-provider") // 幂等：未知 provider 不 panic
}
