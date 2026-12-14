package api

import (
	"strings"
	"testing"
)

// P3 的可离线验证部分：修订 diff 与计划序列化。
//
// **故意不在这里造假 Redis**：审批的 CAS 语义（revision 不匹配即 409、改稿后
// 旧批准失效、stale epoch 被拒）只有在能真正执行 Lua 的存储上才有意义 ——
// 用一个自己实现比较逻辑的 fake，测到的只是 fake 本身。那部分用例走
// `withLiveRedis`（见 session_coord_live_test.go 的环境变量约定），本机没有
// Redis 时会 skip，而不是假装通过。

func TestDiffPlansMarksAddedAndRemovedLines(t *testing.T) {
	diff := diffPlans("a\nb\nc", "a\nB\nc")
	if diff.Added != 1 || diff.Removed != 1 {
		t.Fatalf("want added=1 removed=1, got added=%d removed=%d", diff.Added, diff.Removed)
	}
	if len(diff.Lines) != 4 {
		t.Fatalf("want 4 lines (a, -b, +B, c), got %d: %+v", len(diff.Lines), diff.Lines)
	}
	if diff.Lines[0].Kind != DiffSame || diff.Lines[0].Text != "a" {
		t.Fatalf("line 0 = %+v, want same a", diff.Lines[0])
	}
	if diff.Lines[1].Kind != DiffDel || diff.Lines[1].Text != "b" {
		t.Fatalf("line 1 = %+v, want del b", diff.Lines[1])
	}
	if diff.Lines[2].Kind != DiffAdd || diff.Lines[2].Text != "B" {
		t.Fatalf("line 2 = %+v, want add B", diff.Lines[2])
	}
}

func TestDiffPlansUnchangedIsAllSame(t *testing.T) {
	same := "line one\nline two"
	diff := diffPlans(same, same)
	if diff.Added != 0 || diff.Removed != 0 {
		t.Fatalf("unchanged text must produce no changes, got +%d -%d", diff.Added, diff.Removed)
	}
	for _, line := range diff.Lines {
		if line.Kind != DiffSame {
			t.Fatalf("unchanged text produced %q line %q", line.Kind, line.Text)
		}
	}
}

// 初稿：整份都是新增，且不能产生一行「删除」。
func TestDiffPlansFromEmptyIsAllAdded(t *testing.T) {
	diff := diffPlans("", "a\nb")
	if diff.Removed != 0 || diff.Added != 2 {
		t.Fatalf("want +2 -0, got +%d -%d", diff.Added, diff.Removed)
	}
	if diff.Truncated {
		t.Fatal("short plan must not be marked truncated")
	}
}

// CRLF 与 LF 的差别不该被当成改稿：计划内容可能来自 Windows 侧。
func TestDiffPlansIgnoresCRLFOnlyDifferences(t *testing.T) {
	diff := diffPlans("a\r\nb\r\n", "a\nb")
	if diff.Added != 0 || diff.Removed != 0 {
		t.Fatalf("CRLF-only difference must not count as a change, got +%d -%d", diff.Added, diff.Removed)
	}
}

// 一侧超过上限时退化为整份替换，并如实标记 Truncated（不能静默给出不完整的 diff）。
func TestDiffPlansTruncatesOversizedInput(t *testing.T) {
	huge := strings.Repeat("x\n", maxDiffLines+10)
	diff := diffPlans("short", huge)
	if !diff.Truncated {
		t.Fatal("oversized plan must be marked truncated")
	}
	if diff.Added < maxDiffLines {
		t.Fatalf("whole rewrite should list every new line, got added=%d", diff.Added)
	}
}

func TestPlanFieldsRoundTrip(t *testing.T) {
	want := Plan{
		PlanID:    "p-1",
		SessionID: "s-1",
		TurnID:    "t-1",
		Revision:  3,
		Content:   "step 1\nstep 2",
		Approved:  true,
		Epoch:     2,
	}
	fields := planToFields(want)
	hash := make(map[string]string, len(fields)/2)
	for i := 0; i+1 < len(fields); i += 2 {
		hash[fields[i].(string)] = fields[i+1].(string)
	}
	got := planFromHash(hash)
	if got == nil {
		t.Fatal("planFromHash returned nil for a complete hash")
	}
	if *got != want {
		t.Fatalf("round trip mismatch: got %+v want %+v", *got, want)
	}
}

// 空 hash / 无 plan_id ⇒ nil：调用方据此走 fail-closed（没有已批准计划）。
func TestPlanFromHashRejectsEmpty(t *testing.T) {
	if planFromHash(nil) != nil {
		t.Fatal("nil hash must decode to nil")
	}
	if planFromHash(map[string]string{}) != nil {
		t.Fatal("empty hash must decode to nil")
	}
	if planFromHash(map[string]string{"revision": "2"}) != nil {
		t.Fatal("hash without plan_id must decode to nil")
	}
}

// 损坏的数字字段按 0 处理，于是 revision/epoch 永远匹配不上任何请求 ——
// 数据损坏的结果是**拒绝执行**，不是放行。
func TestPlanFromHashCorruptNumbersFailClosed(t *testing.T) {
	got := planFromHash(map[string]string{
		"plan_id":    "p-1",
		"session_id": "s-1",
		"revision":   "not-a-number",
		"epoch":      "nope",
		"approved":   "1",
	})
	if got == nil {
		t.Fatal("plan_id present must decode")
	}
	if got.Revision != 0 || got.Epoch != 0 {
		t.Fatalf("corrupt numbers must fall back to 0, got revision=%d epoch=%d", got.Revision, got.Epoch)
	}
}
