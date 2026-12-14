package api

// ── 检查点项目偏好设置（读写 `project_checkpoint_settings`）──
//
// 迁移 0022 建了这张表，但此前没有任何读写入口：`trust_filters` 只在回滚引擎里
// 被读（LEFT JOIN），用户却只能直接改库。这里补上两个端点，让前端可以查看和修改：
//
//   - `index_mode`：回滚后暂存区怎么办（ask / stage / reset）。**默认 ask**：
//     改索引是用户可见状态，自动做掉必须先显式选择。
//   - `trust_filters`：是否信任仓库自定义 filter driver（默认只信任 LFS）。
//     打开意味着回滚时会执行 `.git/config` 里的 smudge/process 命令。
//   - `extra_blacklist` / `metadata_tier`：存下来供后续阶段使用（引擎尚未消费）。
//
// 写权限与读权限同一判据：`requireProject` 校验项目归属与绑定目录。

import (
	"encoding/json"
	"log/slog"
	"net/http"
	"strings"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
)

const (
	// checkpointIndexModes 是 index_mode 的合法取值。默认 ask 必须显式选择才改索引。
	checkpointIndexModeAsk   = "ask"
	checkpointIndexModeStage = "stage"
	checkpointIndexModeReset = "reset"

	// checkpointExtraBlacklistMax 与 `checkpoint_untracked` 的路径规模同量级：
	// 再多就不是"额外排除几条"，而是把整个 gitignore 抄进来了。
	checkpointExtraBlacklistMax = 200
	checkpointBlacklistEntryMax = 256
)

// checkpointSettings 是端点返回/接收的形状（与列一一对应）。
type checkpointSettings struct {
	IndexMode      string   `json:"index_mode"`
	TrustFilters   bool     `json:"trust_filters"`
	ExtraBlacklist []string `json:"extra_blacklist"`
	MetadataTier   int      `json:"metadata_tier"`
}

// defaultCheckpointSettings 与迁移里的列默认值保持一致。
func defaultCheckpointSettings() checkpointSettings {
	return checkpointSettings{
		IndexMode:      checkpointIndexModeAsk,
		TrustFilters:   false,
		ExtraBlacklist: []string{},
		MetadataTier:   1,
	}
}

// validIndexMode 只接受三个文档化的值；未知值一律拒绝而不是"回落 ask"，
// 否则用户以为自己设了自动同步，实际每次都问。
func validIndexMode(mode string) bool {
	switch mode {
	case checkpointIndexModeAsk, checkpointIndexModeStage, checkpointIndexModeReset:
		return true
	default:
		return false
	}
}

// normalizeExtraBlacklist 去空白、去重、限长；返回 nil + 错误说明非法原因。
func normalizeExtraBlacklist(items []string) ([]string, string) {
	if len(items) > checkpointExtraBlacklistMax {
		return nil, "too many blacklist entries"
	}
	seen := make(map[string]struct{}, len(items))
	out := make([]string, 0, len(items))
	for _, raw := range items {
		item := strings.TrimSpace(strings.ReplaceAll(raw, "\\", "/"))
		if item == "" {
			continue
		}
		if len(item) > checkpointBlacklistEntryMax {
			return nil, "blacklist entry too long"
		}
		// 绝对路径与上跳没有意义：排除规则是相对项目根的 glob。
		if strings.HasPrefix(item, "/") || (len(item) > 1 && item[1] == ':') {
			return nil, "blacklist entry must be relative to the project root"
		}
		for _, segment := range strings.Split(item, "/") {
			if segment == ".." {
				return nil, "blacklist entry must not escape the project root"
			}
		}
		if _, dup := seen[item]; dup {
			continue
		}
		seen[item] = struct{}{}
		out = append(out, item)
	}
	return out, ""
}

// CheckpointSettingsHandler 是 GET /v1/session-map/projects/{id}/checkpoint-settings。
func (h *SessionMapHandler) CheckpointSettingsHandler(w http.ResponseWriter, r *http.Request) {
	if _, ok := h.requireProject(w, r); !ok {
		return
	}
	if db.GlobalDBManager == nil {
		logAndRespond(w, nil, http.StatusServiceUnavailable, "database unavailable")
		return
	}
	wsID := strings.TrimSpace(r.PathValue("id"))
	settings := defaultCheckpointSettings()
	// jsonb 统一按 `::text` 取回再反序列化：驱动可能给 []byte / map / string，
	// 直接断言类型会在某一种驱动上静默丢失整张黑名单。
	row, err := db.GlobalDBManager.FetchOne(r.Context(),
		`SELECT index_mode, trust_filters,
		        COALESCE(extra_blacklist, '[]'::jsonb)::text AS extra_blacklist,
		        metadata_tier
		   FROM project_checkpoint_settings
		  WHERE workspace_id = $1`, wsID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "could not read checkpoint settings")
		return
	}
	if row != nil {
		if mode := strings.TrimSpace(stringOf(row["index_mode"])); validIndexMode(mode) {
			settings.IndexMode = mode
		}
		settings.TrustFilters = boolOf(row["trust_filters"])
		if raw := stringOf(row["extra_blacklist"]); raw != "" {
			var items []string
			if err := json.Unmarshal([]byte(raw), &items); err == nil {
				settings.ExtraBlacklist = items
			}
		}
		if tier := intOf(row["metadata_tier"]); tier >= 1 && tier <= 3 {
			settings.MetadataTier = tier
		}
	}
	OK(w, settings)
}

// CheckpointSettingsPutHandler 是 PUT /v1/session-map/projects/{id}/checkpoint-settings。
func (h *SessionMapHandler) CheckpointSettingsPutHandler(w http.ResponseWriter, r *http.Request) {
	if _, ok := h.requireProject(w, r); !ok {
		return
	}
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if db.GlobalDBManager == nil {
		logAndRespond(w, nil, http.StatusServiceUnavailable, "database unavailable")
		return
	}
	var body checkpointSettings
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	body.IndexMode = strings.ToLower(strings.TrimSpace(body.IndexMode))
	if !validIndexMode(body.IndexMode) {
		BadRequest(w, "index_mode must be one of: ask, stage, reset")
		return
	}
	if body.MetadataTier == 0 {
		body.MetadataTier = 1
	}
	if body.MetadataTier < 1 || body.MetadataTier > 3 {
		BadRequest(w, "metadata_tier must be between 1 and 3")
		return
	}
	blacklist, reason := normalizeExtraBlacklist(body.ExtraBlacklist)
	if reason != "" {
		BadRequest(w, reason)
		return
	}

	wsID := strings.TrimSpace(r.PathValue("id"))
	// 排序列成 `[]` 时 pgx/JSON 编码与列类型无关；这里用 json.Marshal 的字符串口径
	// 与其它 jsonb 写入保持一致（`$n::jsonb`）。
	encoded, err := json.Marshal(blacklist)
	if err != nil {
		InternalError(w, "encode blacklist failed")
		return
	}
	payload := string(encoded)
	if _, err := db.GlobalDBManager.Exec(r.Context(),
		`INSERT INTO project_checkpoint_settings
		   (workspace_id, index_mode, trust_filters, extra_blacklist, metadata_tier, updated_at)
		 VALUES ($1,$2,$3,$4::jsonb,$5,NOW())
		 ON CONFLICT (workspace_id) DO UPDATE SET
		   index_mode = EXCLUDED.index_mode,
		   trust_filters = EXCLUDED.trust_filters,
		   extra_blacklist = EXCLUDED.extra_blacklist,
		   metadata_tier = EXCLUDED.metadata_tier,
		   updated_at = NOW()`,
		wsID, body.IndexMode, body.TrustFilters, payload, body.MetadataTier); err != nil {
		slog.Error("checkpoint settings: upsert failed", "error", err, "workspace", wsID)
		InternalError(w, "store failed")
		return
	}
	db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "checkpoint.settings.update",
		"session_map_workspaces:"+wsID, "", remoteIP(r),
		map[string]any{
			"workspace_id":  wsID,
			"index_mode":    body.IndexMode,
			"trust_filters": body.TrustFilters,
		})
	OK(w, body)
}
