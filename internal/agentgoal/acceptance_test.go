package agentgoal

import (
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/evidence"
)

// P1：验收证据报告的投影。
//
// 这些用例锁住的是"披露"与"判定"的分工：报告只转述判定结果与证据，
// 不重新裁决；未验证改动必须在报告里能一眼看见。

func TestAcceptancePairsEachChangeWithItsVerification(t *testing.T) {
	c := evidence.NewCollector()
	c.ObserveToolCall("1", "edit_file", `{"path":"a.go"}`)
	c.ObserveToolResult("1", "", `{"ok":true}`)
	c.ObserveToolCall("2", "shell_exec", `{"command":"go test ./internal/agentgoal"}`)
	c.ObserveToolResult("2", "", `{"ok":true}`)
	c.ObserveToolCall("3", "write_file", `{"path":"b.go"}`)
	c.ObserveToolResult("3", "", `{"ok":true}`)

	rep := Evaluate(c, Signals{HasAnswer: true})
	g := NewGoal("g1", "s1", "d", 0)
	// 轮**前**已经连续冻结 1 轮；本轮又有未验证改动 ⇒ 报告应给出"跑完后"的 2 轮，
	// 与随后闸门的判定口径一致（`FrozenRoundsAfter`）。直接抄轮前值会永远少一轮。
	g.VerifyFrozen = 1
	acc := Acceptance(g, rep, c)

	if acc.Outcome != Incomplete {
		t.Fatalf("want incomplete, got %s", acc.Outcome)
	}
	if acc.FrozenRounds != 2 {
		t.Fatalf("frozen rounds must be counted after this round, got %d", acc.FrozenRounds)
	}
	// 两处改动，一处有验证跟随、一处没有 —— 这是"逐条配对"而非"只给未验证集合"的意义。
	if len(acc.Changes) != 2 {
		t.Fatalf("want 2 changes, got %d: %+v", len(acc.Changes), acc.Changes)
	}
	byTarget := map[string]AcceptanceChange{}
	for _, ch := range acc.Changes {
		byTarget[ch.Target] = ch
	}
	if a, ok := byTarget["a.go"]; !ok || !a.Verified || a.By == "" {
		t.Fatalf("a.go must be paired with its verification: %+v", byTarget["a.go"])
	}
	if b, ok := byTarget["b.go"]; !ok || b.Verified {
		t.Fatalf("b.go must be reported as unverified: %+v", byTarget["b.go"])
	}
	if len(acc.Unverified) != 1 || acc.Unverified[0] != "b.go" {
		t.Fatalf("want unverified [b.go], got %v", acc.Unverified)
	}
}

func TestAcceptanceListsOnlyRequiredObligations(t *testing.T) {
	rep := Report{
		Outcome: Incomplete,
		Findings: []Finding{
			{Obligation: Obligation{ID: "no-error", Required: true}, Verdict: Satisfied, Reason: "ok"},
			{Obligation: Obligation{ID: "optional-hint", Required: false}, Verdict: Owed, Reason: "hint"},
		},
	}
	acc := Acceptance(NewGoal("g", "s", "d", 0), rep, nil)

	if len(acc.Obligations) != 1 || acc.Obligations[0].ID != "no-error" {
		t.Fatalf("optional obligations must not be listed: %+v", acc.Obligations)
	}
	if acc.Obligations[0].Verdict != string(Satisfied) {
		t.Fatalf("verdict must be transcribed, got %q", acc.Obligations[0].Verdict)
	}
}

func TestAcceptanceWithoutCollectorStillReportsObligations(t *testing.T) {
	rep := Report{
		Outcome:  Completed,
		Findings: []Finding{{Obligation: Obligation{ID: "answered", Required: true}, Verdict: Satisfied}},
	}
	acc := Acceptance(NewGoal("g", "s", "d", 0), rep, nil)

	if len(acc.Changes) != 0 {
		t.Fatalf("no collector must mean no change evidence, got %+v", acc.Changes)
	}
	if len(acc.Obligations) != 1 {
		t.Fatalf("obligations come from the report, not the collector: %+v", acc.Obligations)
	}
}

func TestAcceptanceIsPure(t *testing.T) {
	c := evidence.NewCollector()
	c.ObserveToolCall("1", "edit_file", `{"path":"a.go"}`)
	c.ObserveToolResult("1", "", `{"ok":true}`)
	rep := Evaluate(c, Signals{HasAnswer: true})
	g := NewGoal("g1", "s1", "d", 0)

	first := Acceptance(g, rep, c)
	second := Acceptance(g, rep, c)
	if len(first.Changes) != len(second.Changes) || len(first.Obligations) != len(second.Obligations) {
		t.Fatalf("same input must give same output: %+v vs %+v", first, second)
	}
	// 报告持有一份拷贝：外部修改 Report.Unverified 不应改变已产出的报告。
	rep.Unverified = append(rep.Unverified, "mutated.go")
	if len(first.Unverified) != 1 {
		t.Fatalf("acceptance must copy the unverified list, got %v", first.Unverified)
	}
}
