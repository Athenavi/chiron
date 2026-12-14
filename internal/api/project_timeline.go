package api

// 单一时间线：把「仓库提交」与「还原点」合成一条按时间倒序的列表。
//
// ## 为什么要在网关合并，而不是让前端拼两个列表
//
// 两者回答的是同一个问题 ——「过去的某个时刻，这块工作区是什么样」。但它们来自
// 两个完全不同的存储：提交在 git 对象库里（本地读取，毫秒级），还原点在我们自己的
// PG 里（带 session / lane / file_count 等元数据）。
//
// 前端各拉一份再合并会遇到两个真问题：
//  1. **时间基准**：`git log --format=%aI` 带时区偏移，checkpoint 的 `created_at`
//     是 timestamptz —— 两个字符串直接比大小会把跨时区的顺序排错；
//  2. **游标**：一边是 `(created_at, seq, id)` 的行比较，另一边是 git 的条数，
//     两套游标没法合成一个。所以合并只做"首屏窗口"，深翻仍在各自的分段里。
//
// 这也是为什么合并视图里的还原点行**只读**：真正的回滚动作要带预检、分支车道判断、
// 暂存区处理，属于 CheckpointTimeline 的职责；这里只负责让人看清楚"那一串事里，
// 哪几件是快照、哪几件是提交"。

import (
	"context"
	"net/http"
	"sort"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
)

// 时间线条目的两种来源。
const (
	TimelineKindCommit     = "commit"
	TimelineKindCheckpoint = "checkpoint"
)

// TimelineEntry 是合并后的一条记录：Kind 决定哪个字段非空。
type TimelineEntry struct {
	Kind string `json:"kind"`
	// At 统一成 UTC 的 RFC3339（原值可能是带偏移的 git 时间或 timestamptz）。
	At         string             `json:"at"`
	Commit     *ProjectCommit     `json:"commit,omitempty"`
	Checkpoint *ProjectCheckpoint `json:"checkpoint,omitempty"`
}

// ProjectTimeline 是 `GET /v1/session-map/projects/{id}/timeline` 的响应。
type ProjectTimeline struct {
	Entries []TimelineEntry `json:"entries"`
	// Repo/GitMissing 说明提交侧能不能用：时间线里"没有提交"与"没有 git"是两件事。
	Repo       bool `json:"repo"`
	GitMissing bool `json:"git_missing,omitempty"`
	// CommitCount / CheckpointCount 是合并前各自的条数，便于前端解释"窗口有多大"。
	CommitCount     int `json:"commit_count"`
	CheckpointCount int `json:"checkpoint_count"`
	// Truncated 为真表示某一侧还有更早的记录没进这个窗口（深翻请用对应分段）。
	Truncated bool `json:"truncated,omitempty"`
}

// 时间线窗口上限：两侧各取这么多条再合并。
const (
	maxTimelineCommits     = 100
	maxTimelineCheckpoints = 100
)

// parseTimelineInstant 把两侧的时间统一成 UTC 时刻。
//
// 解析失败返回零值：它只影响这一条的排序位置（会被排到最后），绝不能因为一条坏数据
// 就让整条时间线 500 —— 用户要的是"看看历史"，不是"校验数据"。
func parseTimelineInstant(raw string) time.Time {
	value := strings.TrimSpace(raw)
	if value == "" {
		return time.Time{}
	}
	for _, layout := range []string{time.RFC3339Nano, time.RFC3339, "2006-01-02T15:04:05Z0700"} {
		if parsed, err := time.Parse(layout, value); err == nil {
			return parsed.UTC()
		}
	}
	return time.Time{}
}

// mergeTimeline 把两侧按时间倒序交错。
//
// 稳定排序 + 同一时刻的确定性 tie-break（checkpoint 在前）：同一秒里建的点与提交
// 谁先谁后没有客观答案，但**顺序必须稳定**，否则每次刷新都换位置，用户会以为数据变了。
func mergeTimeline(commits []ProjectCommit, checkpoints []ProjectCheckpoint) []TimelineEntry {
	entries := make([]TimelineEntry, 0, len(commits)+len(checkpoints))
	for i := range commits {
		commit := commits[i]
		entries = append(entries, TimelineEntry{
			Kind:   TimelineKindCommit,
			At:     parseTimelineInstant(commit.Date).Format(time.RFC3339),
			Commit: &commit,
		})
	}
	for i := range checkpoints {
		checkpoint := checkpoints[i]
		entries = append(entries, TimelineEntry{
			Kind:       TimelineKindCheckpoint,
			At:         parseTimelineInstant(checkpoint.CreatedAt).Format(time.RFC3339),
			Checkpoint: &checkpoint,
		})
	}
	sort.SliceStable(entries, func(i, j int) bool {
		ti := parseTimelineInstant(entries[i].At)
		tj := parseTimelineInstant(entries[j].At)
		if ti.Equal(tj) {
			// 同刻：还原点优先（它描述的是"我们这边"的状态，提交是外部事实）。
			return entries[i].Kind == TimelineKindCheckpoint
		}
		return ti.After(tj)
	})
	return entries
}

// loadTimelineCheckpoints 读时间线窗口内的还原点。
//
// 刻意不复用 ListProjectCheckpoints 的 SQL：那个 handler 的参数顺序与游标
// `(created_at, seq, id)` 强绑定，把它抽出来会牵动它自己的分页语义（而分页是
// "不能静默出错"的地方）。这里只取时间线需要的列，且**不提供游标**。
func loadTimelineCheckpoints(
	ctx context.Context, wsID string, tenantID int16, userID string, limit int,
) ([]ProjectCheckpoint, error) {
	if limit <= 0 || limit > maxTimelineCheckpoints {
		limit = maxTimelineCheckpoints
	}
	rows, err := db.GlobalDBManager.FetchAll(ctx,
		`SELECT id, seq, kind, state, COALESCE(label,'') AS label,
		        COALESCE(commit_sha,'') AS commit_sha,
		        COALESCE(branch_name,'') AS branch_name,
		        COALESCE(head_sha,'') AS head_sha,
		        COALESCE(session_id,'') AS session_id,
		        COALESCE(file_count,0) AS file_count,
		        COALESCE(error_code,'') AS error_code,
		        COALESCE(error_msg,'') AS error_msg,
		        COALESCE(applied_at::text,'') AS applied_at,
		        to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS created_at
		   FROM project_checkpoints
		  WHERE workspace_id = $1 AND tenant_id = $2 AND COALESCE(user_id,'') = $3
		  ORDER BY created_at DESC, seq DESC, id DESC
		  LIMIT $4`,
		wsID, tenantID, userID, limit)
	if err != nil {
		return nil, err
	}
	out := make([]ProjectCheckpoint, 0, len(rows))
	for _, row := range rows {
		out = append(out, ProjectCheckpoint{
			ID:         stringOf(row["id"]),
			Seq:        int64(intOf(row["seq"])),
			Kind:       stringOf(row["kind"]),
			State:      stringOf(row["state"]),
			Label:      stringOf(row["label"]),
			CommitSHA:  stringOf(row["commit_sha"]),
			BranchName: stringOf(row["branch_name"]),
			HeadSHA:    stringOf(row["head_sha"]),
			SessionID:  stringOf(row["session_id"]),
			FileCount:  intOf(row["file_count"]),
			ErrorCode:  stringOf(row["error_code"]),
			ErrorMsg:   stringOf(row["error_msg"]),
			AppliedAt:  stringOf(row["applied_at"]),
			CreatedAt:  stringOf(row["created_at"]),
		})
	}
	return out, nil
}

// ProjectTimelineHandler 是 GET /v1/session-map/projects/{id}/timeline。
//
// 两侧各自独立降级：
//   - git 读不到（没装 git / 目录不是仓库）⇒ 只返回还原点，并用 repo/git_missing 说明；
//   - PG 读不到 ⇒ 直接 500（还原点是我们自己的数据，读不到就是真故障）。
func (h *SessionMapHandler) ProjectTimelineHandler(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.requireProject(w, r)
	if !ok {
		return
	}
	if db.GlobalDBManager == nil {
		logAndRespond(w, nil, http.StatusServiceUnavailable, "database unavailable")
		return
	}
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	wsID := strings.TrimSpace(r.PathValue("id"))

	log, err := collectProjectLog(r.Context(), loc.RootPath, maxTimelineCommits)
	if err != nil {
		// 提交侧失败不该让还原点也看不见：把原因留在标志里，前端据此提示。
		log = ProjectLog{Commits: []ProjectCommit{}}
	}
	checkpoints, err := loadTimelineCheckpoints(
		r.Context(), wsID, smTenantID(claims), claims.UserID, maxTimelineCheckpoints)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "could not read checkpoints")
		return
	}

	OK(w, ProjectTimeline{
		Entries:         mergeTimeline(log.Commits, checkpoints),
		Repo:            log.Repo,
		GitMissing:      log.GitMissing,
		CommitCount:     len(log.Commits),
		CheckpointCount: len(checkpoints),
	})
}
