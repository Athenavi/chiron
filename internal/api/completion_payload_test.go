package api

import (
	"encoding/json"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/agentgoal"
	"github.com/JulyZ0/chiron-desktop/internal/evidence"
)

// completion 事件的 JSON 形状是**前端契约**：`completionNotice` 读顶层
// `outcome` / `reasons`，实时文案与刷新后的留痕共用同一套措辞。把报告塞进子对象
// 会让老前端读到 undefined 并静默不显示 —— 这种坏法不会报错，只会让"这轮没做完"
// 从此看不见。所以形状必须被测试钉死。

func TestCompletionPayloadKeepsOutcomeAtTopLevel(t *testing.T) {
	rep := agentgoal.Report{
		Outcome:  agentgoal.Incomplete,
		Reasons:  []string{"3 of 5 items are still open"},
		Findings: []agentgoal.Finding{},
	}
	p := completionPayload{Report: rep, Acceptance: agentgoal.Acceptance(
		agentgoal.NewGoal("g", "s", "d", 0), rep, nil)}

	b, err := json.Marshal(p)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	var got map[string]any
	if err := json.Unmarshal(b, &got); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if got["outcome"] != "incomplete" {
		t.Fatalf("outcome must stay at the top level (frontend reads it there), got %v", got["outcome"])
	}
	if _, ok := got["reasons"]; !ok {
		t.Fatalf("reasons must stay at the top level, got keys %v", keysOf(got))
	}
	acc, ok := got["acceptance"].(map[string]any)
	if !ok {
		t.Fatalf("acceptance must be an object, got %T", got["acceptance"])
	}
	if acc["outcome"] != "incomplete" {
		t.Fatalf("acceptance must carry the same outcome, got %v", acc["outcome"])
	}
}

func TestCompletionPayloadCarriesUnverifiedTargets(t *testing.T) {
	ev := evidence.NewCollector()
	ev.ObserveToolCall("1", "edit_file", `{"path":"a.go"}`)
	ev.ObserveToolResult("1", "", `{"ok":true}`)
	rep := agentgoal.Evaluate(ev, agentgoal.Signals{HasAnswer: true})

	p := completionPayload{
		Report:     rep,
		Acceptance: agentgoal.Acceptance(agentgoal.NewGoal("g", "s", "d", 0), rep, ev),
	}
	b, err := json.Marshal(p)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	var got struct {
		Acceptance struct {
			Unverified   []string `json:"unverified"`
			FrozenRounds int      `json:"frozen_rounds"`
			Changes      []struct {
				Target   string `json:"target"`
				Verified bool   `json:"verified"`
			} `json:"changes"`
		} `json:"acceptance"`
	}
	if err := json.Unmarshal(b, &got); err != nil {
		t.Fatalf("unmarshal: %v", err)
	}
	if len(got.Acceptance.Unverified) != 1 || got.Acceptance.Unverified[0] != "a.go" {
		t.Fatalf("payload must name the unverified target, got %v", got.Acceptance.Unverified)
	}
	if got.Acceptance.FrozenRounds != 1 {
		t.Fatalf("first frozen round must be reported as 1, got %d", got.Acceptance.FrozenRounds)
	}
	if len(got.Acceptance.Changes) != 1 || got.Acceptance.Changes[0].Verified {
		t.Fatalf("the change must be listed as unverified, got %+v", got.Acceptance.Changes)
	}
}

func keysOf(m map[string]any) []string {
	out := make([]string, 0, len(m))
	for k := range m {
		out = append(out, k)
	}
	return out
}
