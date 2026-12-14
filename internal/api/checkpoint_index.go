package api

// ── 检查点：回滚后的暂存区修正（index stage / reset）──
//
// 回滚只写工作区，不动 `.git/index`。被覆盖的路径如果本来有暂存改动，之后直接
// `git commit` 会提交**回滚前**的旧内容 —— 用户看到"工作区是快照、提交出来却
// 不是"。前端在回滚结果里拿到 `index_stale` 后，让用户对这批路径三选一：
//
//  1. 不动（默认，最保守）；
//  2. `stage`：把工作区（= 快照内容）同步进索引；
//  3. `reset`：把索引退回 HEAD（保留工作区）。
//
// 引擎在改索引前把旧暂存内容导出成补丁，随响应返回；用户反悔时可以
// `git apply --cached` 装回去。这条路由与回滚同权：校验归属、抢项目 Git 写锁。

import (
	"errors"
	"log/slog"
	"net/http"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// checkpointIndexMaxPaths 与引擎的 MAX_RESTORE_PATHS 同口径：逐文件操作，
// 上千条只可能是脚本出了错。
const checkpointIndexMaxPaths = 2000

type checkpointIndexBody struct {
	// Mode 只能是 stage / reset。**没有"默认值"**：这是改索引的动作，
	// 缺省即拒绝，避免一个手滑的 {} 请求把暂存区改掉。
	Mode string `json:"mode"`
	// Paths 通常是回滚结果里的 `index_stale`，原样回传。
	Paths []string `json:"paths"`
}

// CheckpointIndexHandler 是 POST /v1/checkpoints/{cid}/index。
func CheckpointIndexHandler(python *engine.PythonClient) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if python == nil {
			InternalError(w, "python engine not available")
			return
		}
		claims := auth.GetClaims(r.Context())
		if claims == nil {
			Unauthorized(w, "missing auth context")
			return
		}
		cid := strings.TrimSpace(r.PathValue("cid"))
		if cid == "" {
			BadRequest(w, "checkpoint id is required")
			return
		}
		var body checkpointIndexBody
		if err := DecodeJSON(w, r, &body); err != nil {
			BadRequest(w, ErrInvalidReq)
			return
		}
		mode := strings.ToLower(strings.TrimSpace(body.Mode))
		if mode != "stage" && mode != "reset" {
			BadRequest(w, "mode must be 'stage' or 'reset'")
			return
		}
		if len(body.Paths) == 0 {
			BadRequest(w, "paths is required")
			return
		}
		if len(body.Paths) > checkpointIndexMaxPaths {
			BadRequest(w, "too many paths")
			return
		}
		if db.GlobalDBManager == nil {
			JSON(w, http.StatusServiceUnavailable, APIResponse{Success: false, Error: "database unavailable"})
			return
		}

		owned, err := db.GlobalDBManager.FetchOne(r.Context(), checkpointDiffOwnershipSQL,
			cid, smTenantID(claims), claims.UserID)
		if err != nil {
			slog.Error("checkpoint index: ownership lookup failed", "error", err, "id", cid)
			InternalError(w, "lookup failed")
			return
		}
		if owned == nil {
			NotFound(w, "checkpoint not found")
			return
		}
		if st := stringOf(owned["state"]); st != "" && st != "ok" {
			JSON(w, http.StatusConflict, APIResponse{
				Success: false, Error: "checkpoint state is " + st + ", not ok",
				Code: CodeRequestFailed,
			})
			return
		}

		loc := checkpointLocatorFromRow(owned)
		if loc.Provider == smProviderClient && !deviceWriteAllowed(r.Context(), loc.ID) {
			JSONWithCode(w, http.StatusForbidden, "device_write_required", nil,
				"grant write access to this project before changing its git index")
			return
		}
		root, err := checkpointRootForLocator(r.Context(), claims, loc)
		if err != nil {
			JSONWithCode(w, http.StatusConflict, "checkpoint_root_unavailable", nil, err.Error())
			return
		}

		// 与回滚同级：有活跃 run 时不改索引（那一轮可能正在 add/commit）；
		// 抢项目写锁避免与回滚/提交/stash 互相踩。
		active, err := projectHasActiveRuns(r.Context(), loc.ID)
		if err != nil {
			logAndRespond(w, err, http.StatusServiceUnavailable, ErrDBUnavailable)
			return
		}
		if active {
			JSONWithRetryable(w, http.StatusConflict, CodeGitBusy, nil,
				"an agent run is still active for this project", true)
			return
		}
		release, err := acquireProjectGitLock(r.Context(), loc.ID)
		if err != nil {
			if errors.Is(err, errGitWriteBusy) {
				JSONWithRetryable(w, http.StatusConflict, CodeGitBusy, nil,
					"another write (git or restore) is in progress for this project", true)
				return
			}
			logAndRespond(w, err, http.StatusServiceUnavailable, ErrDBUnavailable)
			return
		}
		defer release()

		if loc.Provider != smProviderClient {
			if op := projectGitOperationInProgress(r.Context(), root); op != "" {
				JSONWithCode(w, http.StatusConflict, "checkpoint_git_operation_in_progress",
					map[string]interface{}{"operation": op},
					"a git operation ("+op+") is in progress; finish or abort it first")
				return
			}
		}

		forward := map[string]interface{}{
			"checkpoint_id": cid,
			"mode":          mode,
			"paths":         body.Paths,
		}
		if loc.Provider == smProviderClient {
			forward["root"] = root
		}
		var result map[string]interface{}
		if err := python.PostJSON(r.Context(), "/v1/checkpoints/index", forward, &result,
			engine.WithRequestTimeout(2*time.Minute), engine.WithoutRetry()); err != nil {
			slog.Warn("checkpoint index failed", "id", cid, "error", err)
			JSON(w, http.StatusConflict, APIResponse{
				Success: false, Error: err.Error(), Code: CodeRequestFailed,
			})
			return
		}
		if result == nil {
			result = map[string]interface{}{}
		}
		db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "checkpoint.index",
			"project_checkpoints:"+cid, "", remoteIP(r),
			map[string]any{"checkpoint_id": cid, "mode": mode, "paths": len(body.Paths)})
		OK(w, result)
	}
}

// CheckpointIndexPatchHandler 是 GET /v1/checkpoints/{cid}/index-patch/{sha}。
//
// 只读：取回改索引前导出的旧暂存补丁。补丁按检查点分目录存放，因此校验
// checkpoint 归属就足以授权 —— 不能只用全局摘要，否则"知道 sha"就等于"能读"。
func CheckpointIndexPatchHandler(python *engine.PythonClient) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if python == nil {
			InternalError(w, "python engine not available")
			return
		}
		claims := auth.GetClaims(r.Context())
		if claims == nil {
			Unauthorized(w, "missing auth context")
			return
		}
		cid := strings.TrimSpace(r.PathValue("cid"))
		sha := strings.ToLower(strings.TrimSpace(r.PathValue("sha")))
		if cid == "" {
			BadRequest(w, "checkpoint id is required")
			return
		}
		if len(sha) != 64 || !isHexString(sha) {
			BadRequest(w, "invalid patch digest")
			return
		}
		if db.GlobalDBManager == nil {
			JSON(w, http.StatusServiceUnavailable, APIResponse{Success: false, Error: "database unavailable"})
			return
		}
		owned, err := db.GlobalDBManager.FetchOne(r.Context(), checkpointDiffOwnershipSQL,
			cid, smTenantID(claims), claims.UserID)
		if err != nil {
			slog.Error("checkpoint patch: ownership lookup failed", "error", err, "id", cid)
			InternalError(w, "lookup failed")
			return
		}
		if owned == nil {
			// 与其它检查点端点同口径：不存在与无权访问都是 404。
			NotFound(w, "checkpoint not found")
			return
		}
		var result map[string]interface{}
		if err := python.PostJSON(r.Context(), "/v1/checkpoints/patch",
			map[string]interface{}{"checkpoint_id": cid, "sha": sha},
			&result, engine.WithRequestTimeout(30*time.Second)); err != nil {
			// 补丁可能已被保留期回收：这是正常的 404，不是服务故障。
			JSON(w, http.StatusNotFound, APIResponse{
				Success: false, Error: "checkpoint patch not found", Code: CodeNotFound,
			})
			return
		}
		OK(w, result)
	}
}

// isHexString 只接受小写/大写十六进制（调用方已 lower）。
func isHexString(v string) bool {
	for _, ch := range v {
		if (ch < '0' || ch > '9') && (ch < 'a' || ch > 'f') {
			return false
		}
	}
	return true
}
