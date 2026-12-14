package agentgoal

import (
	"strings"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/evidence"
)

// P0：回合 verify 冻结。
//
// 这三条测试锁住的是"观测 → 约束力"的转换：`judge` 早已能观测到"改了没验"，
// 但它只把回合判成 Incomplete，模型下一轮照样可以继续改而不验。`Advance` 的
// 冻结计数把这一观测跨轮累计，到 MaxVerifyFreezes 判 blocked。

func TestReportCarriesUnverifiedTargetsDedupedAndSorted(t *testing.T) {
	c := evidence.NewCollector()
	// 两个文件被改，其中 a.go 改了两次；都没有验证跟随。
	c.ObserveToolCall("1", "edit_file", `{"path":"b.go"}`)
	c.ObserveToolResult("1", "", `{"ok":true}`)
	c.ObserveToolCall("2", "write_file", `{"path":"a.go"}`)
	c.ObserveToolResult("2", "", `{"ok":true}`)
	c.ObserveToolCall("3", "edit_file", `{"path":"a.go"}`)
	c.ObserveToolResult("3", "", `{"ok":true}`)

	rep := Evaluate(c, Signals{HasAnswer: true})
	if rep.Outcome != Incomplete {
		t.Fatalf("want incomplete, got %s", rep.Outcome)
	}
	want := []string{"a.go", "b.go"}
	if len(rep.Unverified) != len(want) {
		t.Fatalf("want %v, got %v", want, rep.Unverified)
	}
	for i := range want {
		if rep.Unverified[i] != want[i] {
			t.Fatalf("want %v (deduped, sorted), got %v", want, rep.Unverified)
		}
	}
}

func TestVerifiedChangesLeaveNoUnverifiedTargets(t *testing.T) {
	c := evidence.NewCollector()
	c.ObserveToolCall("1", "edit_file", `{"path":"a.go"}`)
	c.ObserveToolResult("1", "", `{"ok":true}`)
	c.ObserveToolCall("2", "shell_exec", `{"command":"go test ./..."}`)
	c.ObserveToolResult("2", "", `{"ok":true}`)

	rep := Evaluate(c, Signals{HasAnswer: true})
	if rep.Outcome != Completed {
		t.Fatalf("want completed, got %s", rep.Outcome)
	}
	if len(rep.Unverified) != 0 {
		t.Fatalf("verified changes must not be listed as unverified: %v", rep.Unverified)
	}
}

func TestVerifyFreezeBlocksAfterTwoConsecutiveRounds(t *testing.T) {
	g := NewGoal("g1", "s1", "x", 0)
	// 冻结上限是独立闸门：把其他上限放大，确保拦住它的是冻结而不是回合预算。
	g.MaxRounds = 99
	g.MaxTotalRounds = 999

	rep := Report{Outcome: Incomplete, Unverified: []string{"a.go"}, Reasons: []string{"owed"}}

	// 第一轮：给模型一次机会 —— 继续，并记下冻结次数。
	g, cont := Advance(g, rep, 1)
	if !cont {
		t.Fatalf("first unverified round must continue: %+v", g)
	}
	if g.Status != GoalActive {
		t.Fatalf("want active, got %s", g.Status)
	}
	if g.VerifyFrozen != 1 {
		t.Fatalf("want verify_frozen=1, got %d", g.VerifyFrozen)
	}

	// 第二轮仍未验证：到上限，判 blocked 且不再续跑。
	g, cont = Advance(g, rep, 2)
	if cont {
		t.Fatalf("second consecutive unverified round must not continue")
	}
	if g.Status != GoalBlocked {
		t.Fatalf("want blocked, got %s", g.Status)
	}
	if g.VerifyFrozen != MaxVerifyFreezes {
		t.Fatalf("want verify_frozen=%d, got %d", MaxVerifyFreezes, g.VerifyFrozen)
	}
	// 理由必须点名未验证目标，而不是只说"没做完"。
	if !strings.Contains(g.LastReason, "a.go") {
		t.Fatalf("block reason must name the unverified target: %q", g.LastReason)
	}
}

func TestVerifyFreezeResetsAfterAVerifiedRound(t *testing.T) {
	g := NewGoal("g1", "s1", "x", 0)
	g.MaxRounds = 99
	g.MaxTotalRounds = 999

	// 先冻结一次。
	g, cont := Advance(g, Report{Outcome: Incomplete, Unverified: []string{"a.go"}}, 1)
	if !cont || g.VerifyFrozen != 1 {
		t.Fatalf("setup: want continued with verify_frozen=1, got %+v cont=%v", g, cont)
	}

	// 下一轮补上了验证 ⇒ Incomplete 但无未验证改动 ⇒ 计数归零，不惩罚"改得多"。
	g, cont = Advance(g, Report{Outcome: Incomplete, Reasons: []string{"goal-progress: 2 items open"}}, 2)
	if !cont {
		t.Fatalf("a round without unverified changes must continue")
	}
	if g.VerifyFrozen != 0 {
		t.Fatalf("want verify_frozen reset to 0, got %d", g.VerifyFrozen)
	}
	if len(g.VerifyFrozenTargets) != 0 {
		t.Fatalf("frozen targets must be cleared with the counter: %v", g.VerifyFrozenTargets)
	}
}

func TestPureQATurnNeverFreezes(t *testing.T) {
	g := NewGoal("g1", "s1", "x", 0)
	g.MaxRounds = 99
	g.MaxTotalRounds = 999

	// 纯问答：没有改动 ⇒ 不派生 verified-changes ⇒ 不会冻结。
	for i := 1; i <= 5; i++ {
		rep := Report{Outcome: Completed}
		g, cont := Advance(g, rep, int64(i))
		if cont {
			t.Fatalf("completed turn must not continue")
		}
		if g.VerifyFrozen != 0 {
			t.Fatalf("pure QA must never freeze, got %d", g.VerifyFrozen)
		}
		break
	}
}

func TestTruncatedTurnCarriesUnverifiedTargets(t *testing.T) {
	c := evidence.NewCollector()
	c.ObserveToolCall("1", "edit_file", `{"path":"a.go"}`)
	c.ObserveToolResult("1", "", `{"ok":true}`)

	rep := Evaluate(c, Signals{Truncated: true})
	if rep.Outcome != Incomplete {
		t.Fatalf("truncated turn must be incomplete, got %s", rep.Outcome)
	}
	// 截断不改变"这些改动尚未被证明"的事实，续跑段必须先验证它们。
	if len(rep.Unverified) != 1 || rep.Unverified[0] != "a.go" {
		t.Fatalf("truncated turn must still report unverified targets, got %v", rep.Unverified)
	}
}

func contains(s, sub string) bool {
	for i := 0; i+len(sub) <= len(s); i++ {
		if s[i:i+len(sub)] == sub {
			return true
		}
	}
	return false
}
