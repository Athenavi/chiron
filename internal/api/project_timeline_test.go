package api

import (
	"testing"
)

// 合并顺序是这条时间线的全部价值：提交在 git 里、还原点在 PG 里，
// 两边的时间字符串**格式不同**（`%aI` 带时区偏移，checkpoint 是 UTC 'Z'）。
// 直接按字符串比大小会把 `2026-01-01T10:00:00+08:00`（= 02:00Z）排在
// `2026-01-01T05:00:00Z` 之后 —— 界面上一片安静的错误。
func TestMergeTimelineOrdersAcrossTimeZones(t *testing.T) {
	commits := []ProjectCommit{
		// 10:00 +08:00 = 02:00Z（更早）
		{SHA: "aaa", Short: "aaa", Date: "2026-01-01T10:00:00+08:00", Subject: "早的提交"},
		// 12:00Z（更晚）
		{SHA: "bbb", Short: "bbb", Date: "2026-01-01T12:00:00Z", Subject: "晚的提交"},
	}
	checkpoints := []ProjectCheckpoint{
		{ID: "cp-1", Seq: 1, CreatedAt: "2026-01-01T06:00:00Z"},
	}

	entries := mergeTimeline(commits, checkpoints)
	if len(entries) != 3 {
		t.Fatalf("条目数应为 3，实际 %d", len(entries))
	}
	got := []string{entries[0].At, entries[1].At, entries[2].At}
	want := []string{
		"2026-01-01T12:00:00Z", // 晚的提交
		"2026-01-01T06:00:00Z", // 还原点
		"2026-01-01T02:00:00Z", // 早的提交（+08:00 折算后）
	}
	for i := range want {
		if got[i] != want[i] {
			t.Fatalf("第 %d 条时间应为 %s，实际 %s（全部：%v）", i, want[i], got[i], got)
		}
	}
	if entries[0].Kind != TimelineKindCommit || entries[0].Commit == nil {
		t.Fatalf("首条应是提交条目: %#v", entries[0])
	}
	if entries[1].Kind != TimelineKindCheckpoint || entries[1].Checkpoint == nil {
		t.Fatalf("第二条应是还原点条目: %#v", entries[1])
	}
}

// 同一时刻的顺序必须稳定：否则每次刷新都换位置，用户会以为数据变了。
func TestMergeTimelineTieBreakIsDeterministic(t *testing.T) {
	commits := []ProjectCommit{
		{SHA: "ccc", Date: "2026-02-02T09:00:00Z"},
	}
	checkpoints := []ProjectCheckpoint{
		{ID: "cp-a", CreatedAt: "2026-02-02T09:00:00Z"},
		{ID: "cp-b", CreatedAt: "2026-02-02T09:00:00Z"},
	}

	first := mergeTimeline(commits, checkpoints)
	second := mergeTimeline(commits, checkpoints)
	if len(first) != 3 || len(second) != 3 {
		t.Fatalf("条目数应为 3，实际 %d / %d", len(first), len(second))
	}
	for i := range first {
		if first[i].Kind != second[i].Kind {
			t.Fatalf("第 %d 条不稳定：%s vs %s", i, first[i].Kind, second[i].Kind)
		}
	}
	// 同一时刻还原点优先（描述"我们这边"的状态，提交是外部事实）。
	if first[0].Kind != TimelineKindCheckpoint || first[1].Kind != TimelineKindCheckpoint {
		t.Fatalf("同刻应还原点在前: %s / %s", first[0].Kind, first[1].Kind)
	}
	if first[2].Kind != TimelineKindCommit {
		t.Fatalf("最后一条应是提交: %s", first[2].Kind)
	}
}

// 一条时间戳坏掉不能拖垮整条时间线：它排到最后，其余顺序照旧。
func TestMergeTimelineToleratesBadTimestamp(t *testing.T) {
	commits := []ProjectCommit{
		{SHA: "bad", Date: "not-a-timestamp"},
		{SHA: "good", Date: "2026-03-03T00:00:00Z"},
	}
	entries := mergeTimeline(commits, nil)
	if len(entries) != 2 {
		t.Fatalf("条目数应为 2，实际 %d", len(entries))
	}
	if entries[0].Commit == nil || entries[0].Commit.SHA != "good" {
		t.Fatalf("可解析的那条应排在前: %#v", entries[0])
	}
	if entries[1].Commit == nil || entries[1].Commit.SHA != "bad" {
		t.Fatalf("坏时间戳应排在后: %#v", entries[1])
	}
}

// 两侧都空 = 合法的"还没有任何历史"，不是错误。
func TestMergeTimelineEmptyInputs(t *testing.T) {
	entries := mergeTimeline(nil, nil)
	if len(entries) != 0 {
		t.Fatalf("空输入应返回空列表，实际 %d 条", len(entries))
	}
}
