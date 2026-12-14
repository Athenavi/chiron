package api

import (
	"encoding/json"
	"testing"
)

// 上下文构成必须能经 PATCH 写入、经 Redis 热层读回 —— 这是"切回会话后构成还在"的基础。
// 它只由引擎的 `done` 帧产生，历史接口不返回，所以持久化是唯一恢复来源。
func TestApplyRuntimePatchContextSnapshot(t *testing.T) {
	state := &runtimeView{Context: map[string]any{}}

	applyRuntimePatch(state, map[string]json.RawMessage{
		"context_snapshot": json.RawMessage(`{"used":1234,"limit":100000,"breakdown":{"system":200}}`),
	}, "u1")
	if state.ContextSnapshot == nil {
		t.Fatal("context_snapshot 未写入")
	}
	if got := state.ContextSnapshot["used"]; got != float64(1234) {
		t.Fatalf("used = %v, want 1234", got)
	}

	// Redis 热层回读（loadRuntime 的第 2 层覆盖）。
	raw, err := json.Marshal(state.ContextSnapshot)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	view := &runtimeView{Context: map[string]any{}}
	mergeRuntime(view, map[string]string{"context_snapshot": string(raw)})
	if view.ContextSnapshot == nil || view.ContextSnapshot["limit"] != float64(100000) {
		t.Fatalf("热层回读失败: %+v", view.ContextSnapshot)
	}

	// 显式 null 清除该项（PATCH 语义与其他字段一致）。
	applyRuntimePatch(state, map[string]json.RawMessage{"context_snapshot": json.RawMessage(`null`)}, "u1")
	if state.ContextSnapshot != nil {
		t.Fatal("显式 null 应清除快照")
	}
}

// 落库键名必须是 context_snapshot（前端按这个名字读写），改名会静默断链。
func TestRuntimeViewContextSnapshotJSONKey(t *testing.T) {
	b, err := json.Marshal(runtimeView{ContextSnapshot: map[string]any{"used": 1}})
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	var m map[string]any
	if err := json.Unmarshal(b, &m); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if _, ok := m["context_snapshot"]; !ok {
		t.Fatalf("JSON 键名应为 context_snapshot，实际为 %s", b)
	}
}

// 未设置时不得出现在 JSON 里：omitempty 保证老会话的 runtime 不被塞进空对象。
func TestRuntimeViewContextSnapshotOmittedWhenNil(t *testing.T) {
	b, _ := json.Marshal(runtimeView{})
	var m map[string]any
	_ = json.Unmarshal(b, &m)
	if _, ok := m["context_snapshot"]; ok {
		t.Fatalf("空快照不应序列化: %s", b)
	}
}
