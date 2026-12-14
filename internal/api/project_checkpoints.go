package api

// ── 检查点时间线（只读）──
//
// 这个端点只回答一件事：**这个项目里，过去哪些时刻是可以回滚回去的**。
// 它不建检查点、不执行回滚 —— 建点由引擎在回合起止处做（`checkpoint_hooks`），
// 回滚是另一条端点的事。
//
// **为什么单独一个文件**
//
// `project_git.go` 是「读用户仓库的现状」，这里读的是「Chiron 自己记的历史」，
// 两者数据源与失败模式都不同（前者可能没装 git，后者是 PG 里的一张表）。
// 放一起会让 `repo: false` 这类语义混进来 —— 而"没有检查点"与"没有 git"
// 是完全不同的两件事，前端要给不同的提示。
//
// **`COALESCE` 必须带别名**
//
// `FetchAll` 用**列名**建 map。`COALESCE(error_code,'')` 不带别名时列名就是
// `coalesce`，`row["error_code"]` 恒取不到 —— 项目里已因同一个坑出过
// 「无法加载项目文件列表」。

import (
	"context"
	"crypto/md5"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
)

// ProjectCheckpoint 是时间线上的一个节点，字段与 `project_checkpoints` 对齐。
type ProjectCheckpoint struct {
	ID        string `json:"id"`
	Seq       int64  `json:"seq"`
	Kind      string `json:"kind"`
	State     string `json:"state"`
	Label     string `json:"label"`
	CommitSHA string `json:"commit_sha"`
	RefName   string `json:"ref_name"`
	// BranchName 是快照创建时工作区所在分支（detached / 非 git 为空）。
	// 回滚只覆盖文件、不切 HEAD，所以界面必须让用户看见"这个点属于哪个分支"。
	BranchName string `json:"branch_name"`
	// Backend 是建点时的后端：`git` | `plain`（普通目录的影子仓库）。
	// 回滚要按它找对象库，不能按"现在有没有 .git"猜。
	Backend string `json:"backend,omitempty"`
	// HeadSHA 是建点时的 HEAD；detached HEAD 时界面用它代替分支名展示。
	HeadSHA string `json:"head_sha,omitempty"`
	// 分支车道与段：时间线按 lane 分泳道，段表示同一 lane 内连续区间。
	LaneID        string `json:"lane_id,omitempty"`
	SegmentID     int    `json:"segment_id"`
	Trigger       string `json:"trigger,omitempty"`
	ParentNodeID  string `json:"parent_node_id,omitempty"`
	BranchFrom    string `json:"branch_from,omitempty"`
	HeadBefore    string `json:"head_before,omitempty"`
	HeadAfter     string `json:"head_after,omitempty"`
	BranchChanged bool   `json:"branch_changed,omitempty"`
	Exactness     string `json:"exactness,omitempty"`
	SessionID     string `json:"session_id,omitempty"`
	FileCount     int    `json:"file_count"`
	SkippedCount  int    `json:"skipped_count"`
	ByteSize      int64  `json:"byte_size"`
	ErrorCode     string `json:"error_code,omitempty"`
	// ErrorMsg 是失败原因的可读描述（`state != 'ok'` 时非空）。
	// 只有错误码时用户仍不知道"为什么"，而这是那一刻没保护成功的唯一线索。
	ErrorMsg string `json:"error_msg,omitempty"`
	// AppliedAt 非空表示这个检查点曾被回滚到过；前端据此标记"回滚过"。
	AppliedAt string `json:"applied_at,omitempty"`
	CreatedAt string `json:"created_at"`
}

// ListProjectCheckpoints 返回项目的检查点时间线（按 created_at 倒序，最新在前）。
//
// **不能按 seq 排序**：seq 是每个会话独立递增的，多会话项目里 seq 100 的旧点会
// 排在另一个会话 seq 5 的新点前面；配合 LIMIT 会把低 seq 会话的最新点直接截掉。
// 可选 query 参数：
//   - `session_id`：只看某个会话的检查点（会话内回滚用的视图）。
//   - `limit`：条数上限，默认 100，硬上限 500 —— 时间线是给人看的，
//     一次拉几千条既没有用，也会让前端首屏变慢。
//
// **不做 state 过滤**：失败的检查点（`state='failed'`）也要显示。
// 用户需要知道"这一刻没能保护成功"，静默丢弃会让他以为回滚点是完整的。
func (h *SessionMapHandler) ListProjectCheckpoints(w http.ResponseWriter, r *http.Request) {
	// requireProject 会校验项目存在、绑定目录、且属于当前用户。
	if _, ok := h.requireProject(w, r); !ok {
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

	limit := 100
	if raw := strings.TrimSpace(r.URL.Query().Get("limit")); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil && n > 0 && n <= 500 {
			limit = n
		}
	}
	sessionID := strings.TrimSpace(r.URL.Query().Get("session_id"))
	cursor := strings.TrimSpace(r.URL.Query().Get("cursor"))

	// 参数顺序固定为 workspace / tenant / user / [session] / [cursor] / limit，
	// 与下面的 SQL 占位符一一对应。
	args := []interface{}{wsID, smTenantID(claims), claims.UserID}
	// `COALESCE(user_id,'')`：该列可空（写入侧 `NULLIF($3,'')`），而 `user_id = ''`
	// 永不匹配 NULL ⇒ 没有 user_id 的检查点会在列表里"消失"，但它在库里。
	// 与回滚入口（`CheckpointRestoreHandler`）保持同一判据，否则会出现
	// "列不出来 / 列出来却回滚不了"的不一致。
	where := `workspace_id = $1 AND tenant_id = $2 AND COALESCE(user_id,'') = $3`
	if sessionID != "" {
		args = append(args, sessionID)
		where += ` AND session_id = $` + strconv.Itoa(len(args))
	}
	if cursor != "" {
		parts := strings.SplitN(cursor, "|", 3)
		if len(parts) != 3 || parts[0] == "" || parts[2] == "" {
			BadRequest(w, "invalid cursor")
			return
		}
		base := len(args)
		args = append(args, parts[0], parts[1], parts[2])
		// 行比较必须与 ORDER BY 完全一致（created_at DESC, seq DESC, id DESC），
		// 少一颗 tie-break 会让同一秒内的节点在翻页时重复或丢失。
		where += fmt.Sprintf(
			` AND (created_at, seq, id) < ($%d::timestamptz, $%d::bigint, $%d)`,
			base+1, base+2, base+3,
		)
	}
	// 多取一条判断是否还有下一页；只把 limit 条返回给前端。
	args = append(args, limit+1)
	limitPlaceholder := "$" + strconv.Itoa(len(args))

	rows, err := db.GlobalDBManager.FetchAll(r.Context(),
		`SELECT id, seq, kind, state, label, commit_sha, ref_name,
		        COALESCE(branch_name,'') AS branch_name,
		        COALESCE(backend,'') AS backend,
		        COALESCE(head_sha,'') AS head_sha,
		        COALESCE(lane_id,'') AS lane_id,
		        COALESCE(segment_id,0) AS segment_id,
		        COALESCE(trigger,'') AS trigger,
		        COALESCE(parent_node_id,'') AS parent_node_id,
		        COALESCE(branch_from,'') AS branch_from,
		        COALESCE(head_before,'') AS head_before,
		        COALESCE(head_after,'') AS head_after,
		        COALESCE(branch_changed,false) AS branch_changed,
		        COALESCE(exactness,'') AS exactness,
		        COALESCE(session_id,'') AS session_id,
		        COALESCE(file_count,0) AS file_count,
		        COALESCE(skipped_count,0) AS skipped_count,
		        COALESCE(byte_size,0) AS byte_size,
		        COALESCE(error_code,'') AS error_code,
		        COALESCE(error_msg,'') AS error_msg,
		        applied_at, created_at
		   FROM project_checkpoints
		  WHERE `+where+`
		  ORDER BY created_at DESC, seq DESC, id DESC
		  LIMIT `+limitPlaceholder, args...)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "could not read checkpoints")
		return
	}

	hasMore := len(rows) > limit
	if hasMore {
		rows = rows[:limit]
	}
	nextCursor := ""
	if hasMore && len(rows) > 0 {
		nextCursor = checkpointCursorOf(rows[len(rows)-1])
	}

	out := make([]ProjectCheckpoint, 0, len(rows))
	for _, row := range rows {
		out = append(out, ProjectCheckpoint{
			ID:            stringOf(row["id"]),
			Seq:           int64(intOf(row["seq"])),
			Kind:          stringOf(row["kind"]),
			State:         stringOf(row["state"]),
			Label:         stringOf(row["label"]),
			CommitSHA:     stringOf(row["commit_sha"]),
			RefName:       stringOf(row["ref_name"]),
			BranchName:    stringOf(row["branch_name"]),
			Backend:       stringOf(row["backend"]),
			HeadSHA:       stringOf(row["head_sha"]),
			LaneID:        stringOf(row["lane_id"]),
			SegmentID:     intOf(row["segment_id"]),
			Trigger:       stringOf(row["trigger"]),
			ParentNodeID:  stringOf(row["parent_node_id"]),
			BranchFrom:    stringOf(row["branch_from"]),
			HeadBefore:    stringOf(row["head_before"]),
			HeadAfter:     stringOf(row["head_after"]),
			BranchChanged: boolOf(row["branch_changed"]),
			Exactness:     stringOf(row["exactness"]),
			SessionID:     stringOf(row["session_id"]),
			FileCount:     intOf(row["file_count"]),
			SkippedCount:  intOf(row["skipped_count"]),
			ByteSize:      int64(intOf(row["byte_size"])),
			ErrorCode:     stringOf(row["error_code"]),
			ErrorMsg:      stringOf(row["error_msg"]),
			AppliedAt:     smTimeOf(row["applied_at"]),
			CreatedAt:     smTimeOf(row["created_at"]),
		})
	}
	lanes := []map[string]interface{}{}
	if rows, err := db.GlobalDBManager.FetchAll(r.Context(),
		`SELECT l.id, l.repo_key, l.branch_name, l.detached_sha,
		        COUNT(c.id) AS node_count,
		        MAX(c.created_at) AS last_node_at
		   FROM checkpoint_lanes l
		   LEFT JOIN project_checkpoints c
		     ON c.lane_id = l.id AND c.tenant_id = l.tenant_id
		  WHERE l.workspace_id = $1 AND l.tenant_id = $2
		  GROUP BY l.id, l.repo_key, l.branch_name, l.detached_sha
		  ORDER BY last_node_at DESC NULLS LAST`,
		wsID, smTenantID(claims)); err == nil {
		for _, row := range rows {
			lanes = append(lanes, map[string]interface{}{
				"id":           stringOf(row["id"]),
				"repo_key":     stringOf(row["repo_key"]),
				"branch_name":  stringOf(row["branch_name"]),
				"detached_sha": stringOf(row["detached_sha"]),
				"node_count":   intOf(row["node_count"]),
				"last_node_at": smTimeOf(row["last_node_at"]),
			})
		}
	} else {
		slog.Warn("checkpoint lanes query failed", "workspace", wsID, "error", err)
	}

	transitions := []map[string]interface{}{}
	if rows, err := db.GlobalDBManager.FetchAll(r.Context(),
		`SELECT id, from_node_id, to_node_id, kind,
		        from_branch, to_branch, from_head, to_head,
		        detected_by, created_at
		   FROM checkpoint_transitions
		  WHERE workspace_id = $1 AND tenant_id = $2
		  ORDER BY created_at DESC
		  LIMIT 500`,
		wsID, smTenantID(claims)); err == nil {
		for _, row := range rows {
			transitions = append(transitions, map[string]interface{}{
				"id":           stringOf(row["id"]),
				"from_node_id": stringOf(row["from_node_id"]),
				"to_node_id":   stringOf(row["to_node_id"]),
				"kind":         stringOf(row["kind"]),
				"from_branch":  stringOf(row["from_branch"]),
				"to_branch":    stringOf(row["to_branch"]),
				"from_head":    stringOf(row["from_head"]),
				"to_head":      stringOf(row["to_head"]),
				"detected_by":  stringOf(row["detected_by"]),
				"created_at":   smTimeOf(row["created_at"]),
			})
		}
	} else {
		slog.Warn("checkpoint transitions query failed", "workspace", wsID, "error", err)
	}

	OK(w, map[string]interface{}{
		"checkpoints": out,
		"lanes":       lanes,
		"transitions": transitions,
		// 游标分页：`next_cursor` 只在确实还有更早的节点时返回。前端据此决定
		// 是否显示"加载更早"。行比较的 tie-break 与 ORDER BY 一致（见上方 SQL）。
		"has_more":    hasMore,
		"next_cursor": nextCursor,
		// 规模统计放在列表里一起返回：时间线头部要显示"当前快照多大、近 30 天
		// 平均多大"，多一次往返会让首屏多等一个 RTT，而它只需要一条聚合查询。
		// 查询失败只返回零值（`checkpointAverages` 内部吞掉错误）—— 统计坏掉
		// 不该让时间线变成一条红字。
		"stats": checkpointAverages(r.Context(), wsID),
	})
}

// ── 检查点上报（写）──
//
// 这条端点补的是整条链路的缺口：`project_checkpoints` 表由迁移 0004 建好、时间线
// 只读端点也写好了，但**从来没有代码往里写一行** —— 于是列表恒为空，前端也就
// 无从渲染回滚点。引擎侧早就把快照做出来了（`checkpoint_hooks` 写 git ref、
// 未跟踪文件进 CAS），缺的只是"把它送过来"这一步。
//
// **为什么走内部令牌而不是用户 JWT**
//
// 上报者是引擎，它手里只有会话身份，没有用户的浏览器凭据。因此归属**不由请求体
// 声明**：网关按 `session_id` 反查 `session_map_nodes` → `session_map_workspaces`
// 得到 workspace/tenant/user。这样即使 internal_token 泄露，也只能往"真实存在的
// 会话所属项目"里写，而不是任意伪造归属。
//
// **幂等**
//
// 主键由 `(session_id, seq, kind)` 派生（sha256 前 32 位），重复上报 `ON CONFLICT
// DO NOTHING`。引擎在回合结束后可能重试，而同一个检查点被记两次会让时间线出现
// 两个"同一时刻"的节点，用户回滚时会分不清。
//
// **不做 state 过滤**：失败的检查点同样入表（`state='failed'`），前端要能显示
// "这一刻没保护成功"。静默丢弃会让用户以为回滚点是完整的。

const ingestUntrackedMax = 5000

type ingestUntrackedEntry struct {
	Path   string `json:"path"`
	SHA256 string `json:"sha256"`
	Size   int64  `json:"size"`
}

type ingestRawFile struct {
	Path   string `json:"path"`
	SHA256 string `json:"sha256"`
	Mode   string `json:"mode"`
	Size   int64  `json:"size"`
}

// ingestAds 是 Windows 备用数据流的一条：名称 + CAS 摘要 + 字节数。
type ingestAds struct {
	Name   string `json:"name"`
	SHA256 string `json:"sha256"`
	Size   int64  `json:"size"`
}

// ingestFsMeta 是 `checkpoint_fs_metadata` 的一行（空目录 / mtime / 硬链接 / ADS）。
// 层级由项目设置 `metadata_tier` 决定：层级 1 只会有 empty_dir 行。
type ingestFsMeta struct {
	Path      string      `json:"path"`
	Kind      string      `json:"kind"`
	Mode      int         `json:"mode"`
	Size      int64       `json:"size"`
	MtimeNS   *int64      `json:"mtime_ns"`
	LinkGroup string      `json:"link_group"`
	ACLSHA256 string      `json:"acl_sha256"`
	ADS       []ingestAds `json:"ads"`
}

type ingestCheckpointBody struct {
	SessionID     string `json:"session_id"`
	TurnID        string `json:"turn_id"`
	Seq           int64  `json:"seq"`
	Kind          string `json:"kind"`
	CommitSHA     string `json:"commit_sha"`
	TreeSHA       string `json:"tree_sha"`
	ParentSHA     string `json:"parent_sha"`
	HeadSHA       string `json:"head_sha"`
	RefName       string `json:"ref_name"`
	BranchName    string `json:"branch_name"`
	Backend       string `json:"backend"`
	RepoKey       string `json:"repo_key"`
	Trigger       string `json:"trigger"`
	HeadBefore    string `json:"head_before"`
	HeadAfter     string `json:"head_after"`
	BranchBefore  string `json:"branch_before"`
	BranchAfter   string `json:"branch_after"`
	BranchChanged bool   `json:"branch_changed"`
	Exactness     string `json:"exactness"`
	// GitConfig 是建点时刻影响工作区字节的 Git 配置（core.autocrlf / core.eol /
	// core.safecrlf）。回滚时重放，避免用户之后改了设置导致还原字节漂移。
	GitConfig    map[string]string `json:"git_config"`
	FileCount    int               `json:"file_count"`
	SkippedCount int               `json:"skipped_count"`
	ByteSize     int64             `json:"byte_size"`
	// State 是这次快照的结果：`ok`（默认，老引擎不带）或 `failed`。
	// 失败态必须落库并展示——列表端刻意不过滤 state，用户要能看见"这一刻没保护成功"。
	State string `json:"state"`
	// Error 是给人看的失败原因；ErrorCode 是稳定错误码（git / io / unknown），供前端分类。
	Error      string                 `json:"error"`
	ErrorCode  string                 `json:"error_code"`
	Untracked  []ingestUntrackedEntry `json:"untracked"`
	RawFiles   []ingestRawFile        `json:"raw_files"`
	FsMetadata []ingestFsMeta         `json:"fs_metadata"`
}

// checkpointCursorOf 把一行的排序键编成翻页游标。
//
// 用 RFC3339Nano 而不是列表里的 `created_at`（秒级）：同一秒内可以写入多个检查点，
// 截断精度后行比较会把它们当成同一个位置，翻页时重复或漏掉。游标只服务端消费，
// 不需要与展示格式一致。
func checkpointCursorOf(row map[string]interface{}) string {
	var ts string
	switch t := row["created_at"].(type) {
	case time.Time:
		ts = t.UTC().Format(time.RFC3339Nano)
	case string:
		ts = t
	default:
		ts = fmt.Sprint(t)
	}
	return fmt.Sprintf("%s|%d|%s", ts, intOf(row["seq"]), stringOf(row["id"]))
}

// checkpointID 由会话内的位置 + 仓库身份派生，保证同一检查点重复上报得到同一个主键。
//
// 加 `repoKey` 是必要的：seq 是会话内序号，项目被移到另一个仓库、或普通目录后来
// `git init` 时序号会从 1 重来。只按 (session, seq, kind) 派生会让新检查点与旧
// 检查点撞主键，UPSERT 随后把旧点的 tree/ref 覆盖掉（而清单又是合并的），
// 时间线上留下一个"tree 在 A 仓库、清单来自 B 仓库"的混合体。
//
// 老引擎不传 repoKey 时保持旧格式，升级前的失败记录重试仍能命中同一行。
func checkpointID(sessionID string, seq int64, kind, repoKey string) string {
	raw := fmt.Sprintf("%s|%d|%s", sessionID, seq, kind)
	if repoKey != "" {
		raw += "|" + repoKey
	}
	sum := sha256.Sum256([]byte(raw))
	return hex.EncodeToString(sum[:])[:32]
}

// checkpointLaneID 由 (workspace, repo_key, branch, detached_sha) 派生。
//
// 与迁移 0022 的回填公式保持一致：老行回填出的 lane 与新上报算出的是同一个
// id，时间线不会在升级后出现两条"同一分支"的泳道。
func checkpointLaneID(workspaceID, repoKey, branchName, detachedSHA string) string {
	// 必须与迁移 0022 的 `md5(concat_ws('|', ...))` 完全一致；这里用 MD5 不是安全
	// 用途，只是与 SQL 回填公式对齐，避免升级后同一分支出现两条泳道。
	sum := md5.Sum([]byte(strings.Join([]string{
		workspaceID, repoKey, branchName, detachedSHA,
	}, "|")))
	return hex.EncodeToString(sum[:])
}

// ensureCheckpointLane 找到或创建分支车道，返回 lane id。
func ensureCheckpointLane(ctx context.Context, tenantID int, userID, workspaceID, repoKey, branchName, detachedSHA string) (string, error) {
	laneID := checkpointLaneID(workspaceID, repoKey, branchName, detachedSHA)
	_, err := db.GlobalDBManager.Exec(ctx,
		`INSERT INTO checkpoint_lanes
		   (id, tenant_id, user_id, workspace_id, repo_key, branch_name, detached_sha,
		    created_at, last_seen_at)
		 VALUES ($1,$2,NULLIF($3,''),$4,$5,$6,$7,NOW(),NOW())
		 ON CONFLICT (workspace_id, repo_key, branch_name, detached_sha)
		 DO UPDATE SET last_seen_at = NOW()`,
		laneID, tenantID, userID, workspaceID, repoKey, branchName, detachedSHA)
	if err != nil {
		return "", err
	}
	return laneID, nil
}

// checkpointNode 是 ingest 用来推导 segment/parent 的上一个节点。
type checkpointNode struct {
	ID         string
	LaneID     string
	SegmentID  int
	BranchName string
	HeadSHA    string
	TurnID     string
}

// checkpointTransitionID 由两端节点派生，重复上报不会产生重复边。
func checkpointTransitionID(fromNodeID, toNodeID string) string {
	sum := sha256.Sum256([]byte(fromNodeID + "|" + toNodeID))
	return hex.EncodeToString(sum[:])[:32]
}

// IngestProjectCheckpoint 接收引擎上报的检查点（POST /v1/internal/checkpoints）。
func IngestProjectCheckpoint(w http.ResponseWriter, r *http.Request) {
	var body ingestCheckpointBody
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, "invalid request")
		return
	}
	body.SessionID = strings.TrimSpace(body.SessionID)
	body.Kind = strings.TrimSpace(body.Kind)
	body.CommitSHA = strings.TrimSpace(body.CommitSHA)
	body.TreeSHA = strings.TrimSpace(body.TreeSHA)
	body.RefName = strings.TrimSpace(body.RefName)
	body.BranchName = strings.TrimSpace(body.BranchName)
	body.Trigger = strings.ToLower(strings.TrimSpace(body.Trigger))
	body.HeadBefore = strings.TrimSpace(body.HeadBefore)
	body.HeadAfter = strings.TrimSpace(body.HeadAfter)
	body.BranchBefore = strings.TrimSpace(body.BranchBefore)
	body.BranchAfter = strings.TrimSpace(body.BranchAfter)
	body.Exactness = strings.ToLower(strings.TrimSpace(body.Exactness))
	if body.Trigger == "" {
		body.Trigger = body.Kind
	}
	switch body.Trigger {
	case "pre_turn", "post_turn", "pre_restore", "branch_leave", "branch_enter", "detected_switch", "manual":
	default:
		body.Trigger = body.Kind
	}
	switch body.Exactness {
	case "legacy", "code", "selective":
	default:
		body.Exactness = "code"
	}
	body.Backend = strings.ToLower(strings.TrimSpace(body.Backend))
	body.RepoKey = strings.TrimSpace(body.RepoKey)
	body.State = strings.TrimSpace(body.State)
	body.Error = strings.TrimSpace(body.Error)
	body.ErrorCode = strings.TrimSpace(body.ErrorCode)
	if body.Backend != "" && body.Backend != "git" && body.Backend != "plain" {
		body.Backend = ""
	}
	if len(body.RepoKey) > 64 {
		body.RepoKey = body.RepoKey[:64]
	}
	if body.State == "" {
		// 老引擎（不发明 state）恒为成功态：保持后向兼容。
		body.State = "ok"
	}
	// 失败态**没有** commit/tree/ref —— 那正是它失败的原因。只对成功态要求这些字段，
	// 否则引擎的失败记录会被这里 400 挡掉，时间线又变回"什么都不缺"。
	if body.SessionID == "" || body.Kind == "" {
		BadRequest(w, "session_id and kind are required")
		return
	}
	if body.State == "ok" && (body.CommitSHA == "" || body.TreeSHA == "" || body.RefName == "") {
		BadRequest(w, "commit_sha, tree_sha and ref_name are required when state is ok")
		return
	}
	if body.Seq <= 0 {
		BadRequest(w, "seq must be positive")
		return
	}
	// （事务在下面查到项目绑定之后才开：没绑定项目时不该占着连接）
	if len(body.Untracked) > ingestUntrackedMax {
		BadRequest(w, fmt.Sprintf("too many untracked entries (max %d)", ingestUntrackedMax))
		return
	}
	if len(body.RawFiles) > ingestUntrackedMax {
		BadRequest(w, fmt.Sprintf("too many raw files (max %d)", ingestUntrackedMax))
		return
	}
	if db.GlobalDBManager == nil {
		JSON(w, http.StatusServiceUnavailable, APIResponse{Success: false, Error: "database unavailable"})
		return
	}

	// 归属只信数据库里的会话-项目映射，不信请求体。查不到就等于"这个会话没绑项目",
	// 引擎那边本来也不该建点（`project_root()` 为空时直接跳过），这里如实返回未入库。
	ws, err := db.GlobalDBManager.FetchOne(r.Context(),
		`SELECT w.id AS workspace_id, w.tenant_id AS tenant_id, COALESCE(w.user_id,'') AS user_id
		   FROM session_map_nodes n
		   JOIN session_map_workspaces w ON w.id = n.workspace_id
		  WHERE n.session_id = $1 AND n.edge_kind = 'project'
		  LIMIT 1`, body.SessionID)
	if err != nil {
		slog.Error("checkpoint ingest: session project lookup failed", "error", err, "session", body.SessionID)
		InternalError(w, "lookup failed")
		return
	}
	if ws == nil {
		OK(w, map[string]interface{}{"stored": false, "reason": "session has no bound project"})
		return
	}

	wsID := stringOf(ws["workspace_id"])
	tenantID := intOf(ws["tenant_id"])
	userID := stringOf(ws["user_id"])

	// 分支车道：快照后状态（BranchAfter/HeadAfter）优先；老引擎只有 branch_name/head_sha。
	ctx := r.Context()
	nodeBranch := firstNonEmpty(body.BranchAfter, body.BranchName)
	nodeHead := firstNonEmpty(body.HeadAfter, body.HeadSHA)
	detachedSHA := ""
	if nodeBranch == "" && nodeHead != "" {
		detachedSHA = nodeHead
	}
	laneID, err := ensureCheckpointLane(
		ctx, tenantID, userID, wsID, body.RepoKey, nodeBranch, detachedSHA,
	)
	if err != nil {
		slog.Error("checkpoint ingest: ensure lane failed", "error", err)
		InternalError(w, "store failed")
		return
	}
	prev, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT id, COALESCE(lane_id,'') AS lane_id,
		        COALESCE(segment_id,0) AS segment_id,
		        COALESCE(branch_name,'') AS branch_name,
		        COALESCE(head_sha,'') AS head_sha,
		        COALESCE(turn_id,'') AS turn_id
		   FROM project_checkpoints
		  WHERE workspace_id = $1 AND session_id = $2
		  ORDER BY created_at DESC, seq DESC
		  LIMIT 1`, wsID, body.SessionID)
	if err != nil {
		slog.Error("checkpoint ingest: previous node lookup failed", "error", err)
		InternalError(w, "store failed")
		return
	}
	segmentID := 0
	parentNodeID := ""
	branchFrom := ""
	branchChanged := body.BranchChanged
	prevLane := ""
	if prev != nil {
		prevLane = stringOf(prev["lane_id"])
		prevSegment := intOf(prev["segment_id"])
		prevBranch := stringOf(prev["branch_name"])
		if prevLane == laneID {
			segmentID = prevSegment
			parentNodeID = stringOf(prev["id"])
		} else {
			segmentID = prevSegment + 1
			branchFrom = prevBranch
			// 只有"同一回合内"跨 lane 才是 cross-branch turn；回合之间切分支
			// 只是换了泳道，不应把新回合标成"本回合跨分支"。
			if prevTurn := stringOf(prev["turn_id"]); prevTurn != "" && body.TurnID != "" && prevTurn == body.TurnID {
				branchChanged = true
			}
		}
	}

	// H14：从这里开始主记录与清单在同一个事务里（见下方两处 Rollback）。
	tx, err := db.GlobalDBManager.Begin(ctx)
	if err != nil {
		slog.Error("checkpoint ingest: begin tx failed", "error", err)
		InternalError(w, "store failed")
		return
	}
	committed := false
	defer func() {
		if !committed {
			_ = tx.Rollback(ctx)
		}
	}()
	cpID := checkpointID(body.SessionID, body.Seq, body.Kind, body.RepoKey)
	headBefore := firstNonEmpty(body.HeadBefore, body.HeadSHA)
	// 空 map 必须落成 `{}` 而不是 `null`：列是 NOT NULL，显式传 jsonb null 会整条插入失败。
	gitConfigJSON := "{}"
	if len(body.GitConfig) > 0 {
		if encoded, err := json.Marshal(body.GitConfig); err == nil {
			gitConfigJSON = string(encoded)
		} else {
			slog.Warn("checkpoint ingest: git_config marshal failed", "error", err, "id", cpID)
		}
	}

	// **必须用 tx.Exec**：用 db.GlobalDBManager.Exec 会走连接池、在事务之外立即
	// 提交，清单写失败时 Rollback 只能回滚清单，主记录仍留下 —— 正是 H14 想避免
	// 的"有 ok 记录、没有清单"状态。
	tag, err := tx.Exec(ctx,
		`INSERT INTO project_checkpoints
		   (id, tenant_id, user_id, workspace_id, session_id, turn_id, seq,
		    commit_sha, tree_sha, parent_sha, head_sha, ref_name, branch_name,
		    backend, repo_key, lane_id, segment_id, trigger, parent_node_id,
		    branch_from, head_before, head_after, branch_changed, exactness, kind,
		    state, error_code, error_msg, label,
		    file_count, skipped_count, byte_size, git_config, created_at)
		 VALUES ($1,$2,NULLIF($3,''),$4,$5,NULLIF($6,''),$7,$8,$9,NULLIF($10,''),NULLIF($11,''),
		         $12,$13,$14,$15,$16,$17,$18,NULLIF($19,''),$20,$21,$22,$23,$24,$25,
		         $26,NULLIF($27,''),NULLIF($28,''),'',$29,$30,$31,$32::jsonb,NOW())
		 ON CONFLICT (id) DO UPDATE SET
		   workspace_id = EXCLUDED.workspace_id,
		   session_id  = EXCLUDED.session_id,
		   turn_id     = EXCLUDED.turn_id,
		   commit_sha  = EXCLUDED.commit_sha,
		   tree_sha    = EXCLUDED.tree_sha,
		   parent_sha  = EXCLUDED.parent_sha,
		   head_sha    = EXCLUDED.head_sha,
		   ref_name    = EXCLUDED.ref_name,
		   branch_name = EXCLUDED.branch_name,
		   backend     = EXCLUDED.backend,
		   repo_key    = EXCLUDED.repo_key,
		   lane_id     = EXCLUDED.lane_id,
		   segment_id  = EXCLUDED.segment_id,
		   trigger     = EXCLUDED.trigger,
		   parent_node_id = EXCLUDED.parent_node_id,
		   branch_from = EXCLUDED.branch_from,
		   head_before = EXCLUDED.head_before,
		   head_after  = EXCLUDED.head_after,
		   branch_changed = EXCLUDED.branch_changed,
		   exactness   = EXCLUDED.exactness,
		   state       = EXCLUDED.state,
		   error_code  = EXCLUDED.error_code,
		   error_msg   = EXCLUDED.error_msg,
		   file_count  = EXCLUDED.file_count,
		   skipped_count = EXCLUDED.skipped_count,
		   byte_size   = EXCLUDED.byte_size,
		   git_config  = EXCLUDED.git_config,
		   created_at  = EXCLUDED.created_at,
		   applied_at  = NULL
		 -- 成功记录只能被"同一个 commit / 同一个项目"的重试覆盖。
		 -- 只按 (session, seq, kind) 判重时，seq 因仓库切换而回退会让**不同的**
		 -- 快照撞上同一行：tree/ref 被换掉、清单却按 DO NOTHING 合并，时间线
		 -- 出现树与清单不属于同一时刻的混合点。失败记录仍允许升级为成功。
		 WHERE (EXCLUDED.state = 'ok' AND (
		          project_checkpoints.state <> 'ok'
		          OR (project_checkpoints.commit_sha = EXCLUDED.commit_sha
		              AND project_checkpoints.workspace_id = EXCLUDED.workspace_id)))
		    OR (EXCLUDED.state <> 'ok' AND project_checkpoints.state <> 'ok')`,
		cpID, tenantID, userID, wsID, body.SessionID, body.TurnID, body.Seq,
		body.CommitSHA, body.TreeSHA, body.ParentSHA, body.HeadSHA, body.RefName, body.BranchName,
		body.Backend, body.RepoKey, laneID, segmentID, body.Trigger,
		parentNodeID, branchFrom, headBefore, nodeHead, branchChanged, body.Exactness, body.Kind,
		body.State, body.ErrorCode, body.Error,
		body.FileCount, body.SkippedCount, body.ByteSize, gitConfigJSON)
	if err != nil {
		_ = tx.Rollback(ctx)
		slog.Error("checkpoint ingest: insert failed", "error", err, "id", cpID)
		InternalError(w, "store failed")
		return
	}
	if tag.RowsAffected() == 0 {
		// UPSERT 的 WHERE 拒绝了这次写入：同一 seq 上已有另一个 commit/项目的成功
		// 记录，或失败记录想覆盖已成功的点。**不能**继续写清单 —— 那会把旧点的
		// 清单与这次的内容混在一起。返回 409 让引擎日志留下明确原因；旧点保持完整。
		_ = tx.Rollback(ctx)
		JSONWithCode(w, http.StatusConflict, "checkpoint_conflict", nil,
			"checkpoint id already exists with a different commit/workspace")
		return
	}

	// 车道变化 → 一条转移边。受控切换（branch_enter）标 branch_switch；
	// 其它情况是外部/agent shell 切换，只能在下一个快照发现。
	if prev != nil && prevLane != "" && prevLane != laneID {
		kind := "detected_switch"
		detectedBy := "external"
		if body.Trigger == "branch_enter" {
			kind = "branch_switch"
			detectedBy = "tool"
		}
		_, err = tx.Exec(ctx,
			`INSERT INTO checkpoint_transitions
			   (id, tenant_id, workspace_id, from_node_id, to_node_id, kind,
			    from_branch, to_branch, from_head, to_head, detected_by, created_at)
			 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,NOW())
			 ON CONFLICT (id) DO NOTHING`,
			checkpointTransitionID(stringOf(prev["id"]), cpID),
			tenantID, wsID, stringOf(prev["id"]), cpID, kind,
			stringOf(prev["branch_name"]), nodeBranch,
			stringOf(prev["head_sha"]), nodeHead, detectedBy)
		if err != nil {
			_ = tx.Rollback(ctx)
			slog.Error("checkpoint ingest: transition insert failed", "error", err, "id", cpID)
			InternalError(w, "store failed")
			return
		}
	}

	// 清单**整体替换**，不能 ON CONFLICT DO NOTHING：同一检查点重试时，旧清单里
	// 可能包含这次已经不存在的路径；合并会让回滚把已删除的文件又写回来。
	if _, err := tx.Exec(ctx,
		`DELETE FROM checkpoint_untracked WHERE checkpoint_id = $1`, cpID); err != nil {
		_ = tx.Rollback(ctx)
		slog.Error("checkpoint ingest: clear manifest failed", "error", err, "id", cpID)
		InternalError(w, "store failed")
		return
	}

	// 清单分块插入。块大小取 500：Postgres 单条语句的参数上限是 65535，
	// 每行 4 个参数时理论上限远大于此，但过大的语句会让错误信息难以定位。
	if len(body.Untracked) > 0 {
		const chunk = 500
		for start := 0; start < len(body.Untracked); start += chunk {
			end := start + chunk
			if end > len(body.Untracked) {
				end = len(body.Untracked)
			}
			args := make([]interface{}, 0, (end-start)*4)
			var sb strings.Builder
			sb.WriteString(`INSERT INTO checkpoint_untracked (checkpoint_id, path, sha256, size) VALUES `)
			for i, e := range body.Untracked[start:end] {
				if i > 0 {
					sb.WriteString(",")
				}
				base := len(args)
				sb.WriteString(fmt.Sprintf("($%d,$%d,$%d,$%d)", base+1, base+2, base+3, base+4))
				args = append(args, cpID, e.Path, e.SHA256, e.Size)
			}
			sb.WriteString(" ON CONFLICT DO NOTHING")
			if _, err := tx.Exec(ctx, sb.String(), args...); err != nil {
				// 主记录与清单现在在同一个真实事务里：这里 Rollback 会把主记录
				// 一起撤掉，不会留下"state=ok 但没有清单"的半条记录。
				_ = tx.Rollback(ctx)
				slog.Error("checkpoint ingest: untracked insert failed", "error", err, "id", cpID)
				JSON(w, http.StatusInternalServerError, APIResponse{
					Success: false, Error: "checkpoint ingest rolled back: untracked manifest failed",
					Code: CodeInternal,
				})
				return
			}
		}
	}

	// D+ 敏感文件：同样整体替换，避免重试时残留上一代路径。
	if _, err := tx.Exec(ctx,
		`DELETE FROM checkpoint_raw_files WHERE checkpoint_id = $1`, cpID); err != nil {
		_ = tx.Rollback(ctx)
		slog.Error("checkpoint ingest: clear raw files failed", "error", err, "id", cpID)
		InternalError(w, "store failed")
		return
	}
	if len(body.RawFiles) > 0 {
		const chunk = 500
		for start := 0; start < len(body.RawFiles); start += chunk {
			end := start + chunk
			if end > len(body.RawFiles) {
				end = len(body.RawFiles)
			}
			args := make([]interface{}, 0, (end-start)*5)
			var sb strings.Builder
			sb.WriteString(`INSERT INTO checkpoint_raw_files (checkpoint_id, path, sha256, mode, size) VALUES `)
			for i, e := range body.RawFiles[start:end] {
				if i > 0 {
					sb.WriteString(",")
				}
				base := len(args)
				sb.WriteString(fmt.Sprintf("($%d,$%d,$%d,$%d,$%d)", base+1, base+2, base+3, base+4, base+5))
				args = append(args, cpID, e.Path, e.SHA256, e.Mode, e.Size)
			}
			if _, err := tx.Exec(ctx, sb.String(), args...); err != nil {
				_ = tx.Rollback(ctx)
				slog.Error("checkpoint ingest: raw files insert failed", "error", err, "id", cpID)
				InternalError(w, "store failed")
				return
			}
		}
	}

	// 文件系统元数据整体替换：同一检查点重试时旧的空目录/链接分组不能残留。
	if _, err := tx.Exec(ctx,
		`DELETE FROM checkpoint_fs_metadata WHERE checkpoint_id = $1`, cpID); err != nil {
		_ = tx.Rollback(ctx)
		slog.Error("checkpoint ingest: clear fs metadata failed", "error", err, "id", cpID)
		InternalError(w, "store failed")
		return
	}
	if len(body.FsMetadata) > 0 {
		const chunk = 500
		for start := 0; start < len(body.FsMetadata); start += chunk {
			end := start + chunk
			if end > len(body.FsMetadata) {
				end = len(body.FsMetadata)
			}
			args := make([]interface{}, 0, (end-start)*8)
			var sb strings.Builder
			sb.WriteString(`INSERT INTO checkpoint_fs_metadata
			   (checkpoint_id, path, kind, mode, size, mtime_ns, link_group, acl_sha256, ads_manifest) VALUES `)
			for i, e := range body.FsMetadata[start:end] {
				if i > 0 {
					sb.WriteString(",")
				}
				base := len(args)
				sb.WriteString(fmt.Sprintf(
					"($%d,$%d,$%d,$%d,$%d,$%d,$%d,$%d,$%d::jsonb)",
					base+1, base+2, base+3, base+4, base+5, base+6, base+7, base+8, base+9,
				))
				// mtime_ns 可空：NULL 与 0 在"没记录"和"纪元"之间含义不同。
				var mtime interface{}
				if e.MtimeNS != nil {
					mtime = *e.MtimeNS
				}
				ads := "[]"
				if len(e.ADS) > 0 {
					if encoded, err := json.Marshal(e.ADS); err == nil {
						ads = string(encoded)
					}
				}
				args = append(args, cpID, e.Path, e.Kind, e.Mode, e.Size, mtime,
					e.LinkGroup, e.ACLSHA256, ads)
			}
			if _, err := tx.Exec(ctx, sb.String(), args...); err != nil {
				_ = tx.Rollback(ctx)
				slog.Error("checkpoint ingest: fs metadata insert failed", "error", err, "id", cpID)
				InternalError(w, "store failed")
				return
			}
		}
	}

	// 提交：主记录 + 清单一起生效（defer 里的 Rollback 在 committed=true 后成为空操作）。
	if err := tx.Commit(ctx); err != nil {
		slog.Error("checkpoint ingest: commit failed", "error", err, "id", cpID)
		InternalError(w, "store failed")
		return
	}
	committed = true

	OK(w, map[string]interface{}{"stored": true, "id": cpID})
}
