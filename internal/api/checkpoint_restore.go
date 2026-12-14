package api

import (
	"context"
	"errors"
	"log/slog"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// currentGitRef 返回当前分支与 HEAD；detached HEAD 的 branch 为空。
func currentGitRef(ctx context.Context, root string) (string, string) {
	branch := ""
	if out, err := runProjectGit(ctx, root, "rev-parse", "--abbrev-ref", "HEAD"); err == nil {
		branch = strings.TrimSpace(out)
		if branch == "HEAD" {
			branch = ""
		}
	}
	head := ""
	if out, err := runProjectGit(ctx, root, "rev-parse", "--verify", "--quiet", "HEAD"); err == nil {
		head = strings.TrimSpace(out)
	}
	return branch, head
}

func gitWorktreeClean(ctx context.Context, root string) bool {
	out, err := runProjectGit(ctx, root, "status", "--porcelain", "-z")
	return err == nil && strings.TrimSpace(out) == ""
}

func gitBranchExists(ctx context.Context, root, branch string) bool {
	if strings.TrimSpace(branch) == "" {
		return false
	}
	_, err := runProjectGit(ctx, root, "show-ref", "--verify", "--quiet", "refs/heads/"+branch)
	return err == nil
}

func gitStashDirty(ctx context.Context, root, message string) error {
	_, err := runProjectGit(ctx, root, "stash", "push", "-u", "-m", message)
	return err
}

func gitSwitchTo(ctx context.Context, root, branch, head string) error {
	if gitBranchExists(ctx, root, branch) {
		_, err := runProjectGit(ctx, root, "switch", branch)
		return err
	}
	if strings.TrimSpace(head) == "" {
		return errors.New("target branch no longer exists and checkpoint has no HEAD to detach")
	}
	_, err := runProjectGit(ctx, root, "switch", "--detach", head)
	return err
}

// projectGitOperationInProgress 返回正在进行的 Git 操作名（merge/rebase/...）。
//
// 回滚会直接改写工作区；在 merge/rebase/cherry-pick 进行中回滚会把用户未完成的
// 操作搅乱（索引与冲突标记都还在），且之后 `git status` 的解释完全失真。
// 这类状态宁可拒绝，也不要"帮用户做一个他不知道的决定"。
func projectGitOperationInProgress(ctx context.Context, root string) string {
	for _, name := range []string{
		"MERGE_HEAD", "rebase-merge", "rebase-apply", "CHERRY_PICK_HEAD", "REVERT_HEAD",
	} {
		out, err := runProjectGit(ctx, root, "rev-parse", "--git-path", name)
		if err != nil {
			continue
		}
		path := strings.TrimSpace(out)
		if path == "" {
			continue
		}
		if !filepath.IsAbs(path) {
			// `--git-path` 可能输出相对 cwd 的路径；这里必须相对项目根解析，
			// 否则 os.Stat 会在网关工作目录里找一个不存在的文件。
			path = filepath.Join(root, path)
		}
		if st, statErr := os.Stat(path); statErr == nil && st != nil {
			return name
		}
	}
	return ""
}

// 还原点的**回滚**入口（POST /v1/checkpoints/{cid}/restore）。
//
// 为什么不在网关里自己动手恢复文件：回滚要读引擎的 CAS blob、复用
// `git_checkpoint.restore()` 的两阶段落地逻辑。网关另写一份必然与它行为不一致，
// 而"两份实现里有一份是错的"在回滚这种写用户磁盘的操作上代价最高。
// 所以网关只做两件事：**校验归属**，然后转发。
//
// 为什么归属必须在这里查：引擎侧的回滚端点只认内部令牌，它拿到 `checkpoint_id`
// 就直接开工 —— 那个端点无法区分"这个 id 是调用者自己的"还是别人的。少了这道
// 校验，任何登录用户（或任何一个账号泄露）都能凭一个猜到的 id 覆写他人工作区。
// 所以这里先用 claims 把 `(id, tenant, user)` 一起查一遍，查不到就当不存在。
func CheckpointRestoreHandler(python *engine.PythonClient) http.HandlerFunc {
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
		var body map[string]interface{}
		if err := DecodeJSON(w, r, &body); err != nil {
			BadRequest(w, ErrInvalidReq)
			return
		}
		if db.GlobalDBManager == nil {
			JSON(w, http.StatusServiceUnavailable, APIResponse{Success: false, Error: "database unavailable"})
			return
		}

		// 归属校验与"存在性"合成一次查询：查不到与无权限返回同一个 404，
		// 不泄露"这个 id 存在但不是你的"。
		//
		// `COALESCE(user_id,'')`：`project_checkpoints.user_id` 可空（写入侧是
		// `NULLIF($3,'')`），而 `user_id = ''` 永远不匹配 NULL。少这层包裹时，
		// 任何"创建时没有 user_id"的检查点都会被判成不存在 —— 用户看到的是
		// "还原点列得出来，但点了回滚报 not found"。
		owned, err := db.GlobalDBManager.FetchOne(r.Context(),
			`SELECT c.id, c.state, COALESCE(c.session_id,'') AS session_id,
			        COALESCE(c.branch_name,'') AS branch_name,
			        COALESCE(c.head_sha,'') AS head_sha,
			        COALESCE(c.backend,'') AS backend,
			        COALESCE(c.workspace_id,'') AS workspace_id,
			        COALESCE(w.provider,'server') AS provider,
			        COALESCE(w.device_id,'') AS device_id,
			        COALESCE(w.root_path,'') AS root_path,
			        COALESCE(w.root_key,'') AS root_key
			   FROM project_checkpoints c
			   LEFT JOIN session_map_workspaces w ON w.id = c.workspace_id AND w.tenant_id = c.tenant_id
			  WHERE c.id = $1 AND c.tenant_id = $2 AND COALESCE(c.user_id,'') = $3`,
			cid, smTenantID(claims), claims.UserID)
		if err != nil {
			slog.Error("checkpoint restore: ownership lookup failed", "error", err, "id", cid)
			InternalError(w, "lookup failed")
			return
		}
		if owned == nil {
			NotFound(w, "checkpoint not found")
			return
		}
		if st := stringOf(owned["state"]); st != "" && st != "ok" {
			// 状态不是 ok 的快照本身就没完整写出来。让引擎也拒一次是多余的，
			// 但在这里拦住能给出更清楚的原因。
			JSON(w, http.StatusConflict, APIResponse{
				Success: false,
				Error:   "checkpoint state is " + st + ", not ok",
				Code:    CodeRequestFailed,
			})
			return
		}

		loc := checkpointLocatorFromRow(owned)
		if loc.Provider == smProviderClient && !deviceWriteAllowed(r.Context(), loc.ID) {
			JSONWithCode(w, http.StatusForbidden, "device_write_required", nil,
				"grant write access to this project before restoring a checkpoint")
			return
		}
		root, err := checkpointRootForLocator(r.Context(), claims, loc)
		if err != nil {
			JSONWithCode(w, http.StatusConflict, "checkpoint_root_unavailable", nil, err.Error())
			return
		}

		// 回滚是写工作区的动作，必须与 Git 写操作同级：
		//   - 有活跃 agent run 时拒绝（等这一轮结束即可重试）；
		//   - 抢项目级写锁，避免两个回滚 / 回滚与 commit・stash・切分支互相踩。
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
					"a git operation ("+op+") is in progress; finish or abort it before restoring")
				return
			}
		}

		// 跨分支回滚：同 lane 直接回滚；跨 lane 必须走 switch（或高级 force）。
		//
		// 回滚只写文件、不切 HEAD。跨分支直接覆盖会得到"当前分支 B + A 的文件内容"
		// 的混合体；因此默认返回 409，由前端引导用户 stash → switch/detach → 再回滚。
		force, _ := body["force"].(bool)
		mode, _ := body["mode"].(string)
		mode = strings.ToLower(strings.TrimSpace(mode))
		stashDirty, _ := body["stash_dirty"].(bool)
		checkpointBranch := strings.TrimSpace(stringOf(owned["branch_name"]))
		checkpointHead := strings.TrimSpace(stringOf(owned["head_sha"]))
		checkpointBackend := strings.TrimSpace(stringOf(owned["backend"]))
		currentBranch, currentHead := currentGitRef(r.Context(), root)
		sameLane := checkpointBackend == "plain" ||
			(checkpointBranch != "" && checkpointBranch == currentBranch) ||
			(checkpointBranch == "" && checkpointHead != "" && checkpointHead == currentHead) ||
			(checkpointBranch == "" && checkpointHead == "" && currentBranch == "")
		switched := false
		if loc.Provider != smProviderClient && !sameLane && !(force && mode != "switch") {
			if mode != "switch" {
				JSONWithCode(w, http.StatusConflict, "checkpoint_branch_mismatch",
					map[string]interface{}{
						"checkpoint_branch": checkpointBranch,
						"checkpoint_head":   checkpointHead,
						"current_branch":    currentBranch,
						"current_head":      currentHead,
						"action_required":   "switch",
					},
					"checkpoint belongs to another branch; switch to it (or send mode=force) before restoring")
				return
			}
			if !gitWorktreeClean(r.Context(), root) {
				if !stashDirty {
					JSONWithCode(w, http.StatusConflict, "checkpoint_dirty_worktree",
						map[string]interface{}{"action_required": "stash"},
						"working tree is not clean; stash/commit changes before switching branches")
					return
				}
				if err := gitStashDirty(r.Context(), root, "chiron: before restore "+cid); err != nil {
					JSONWithCode(w, http.StatusConflict, "checkpoint_stash_failed", nil, err.Error())
					return
				}
			}
			if err := gitSwitchTo(r.Context(), root, checkpointBranch, checkpointHead); err != nil {
				JSONWithCode(w, http.StatusConflict, "checkpoint_switch_failed",
					map[string]interface{}{
						"checkpoint_branch": checkpointBranch,
						"checkpoint_head":   checkpointHead,
					}, err.Error())
				return
			}
			switched = true
			currentBranch, currentHead = currentGitRef(r.Context(), root)
			if !((checkpointBranch != "" && checkpointBranch == currentBranch) ||
				(checkpointBranch == "" && checkpointHead != "" && checkpointHead == currentHead)) {
				JSONWithCode(w, http.StatusConflict, "checkpoint_switch_mismatch",
					map[string]interface{}{
						"checkpoint_branch": checkpointBranch,
						"checkpoint_head":   checkpointHead,
						"current_branch":    currentBranch,
						"current_head":      currentHead,
					}, "git switch completed but HEAD does not match the checkpoint lane")
				return
			}
		}

		// 只转发白名单字段：调用方不该能用请求体改 checkpoint_id 以外的任何身份信息。
		// client 项目的 root 只能由网关按归属查询结果解析为服务端镜像。
		forward := map[string]interface{}{"checkpoint_id": cid}
		if loc.Provider == smProviderClient {
			forward["root"] = root
		}
		if v, ok := body["allow_delete"]; ok {
			forward["allow_delete"] = v
		}
		if v, ok := body["paths"]; ok {
			forward["paths"] = v
		}

		var result map[string]interface{}
		// 回滚可能写很多文件：默认 5 分钟超时会把仍在写入的请求判成失败，
		// 用户重试时第一次还在跑。显式放宽到 30 分钟，并禁用自动重试
		// （写用户磁盘的操作不应因 5xx 被客户端悄悄重放）。
		restoreOpts := []engine.RequestOption{
			engine.WithRequestTimeout(30 * time.Minute),
			engine.WithoutRetry(),
		}
		// 回滚不能因为浏览器断线就被取消：引擎侧是同步写磁盘，请求 ctx 取消后
		// 它会继续写，而网关会提前释放项目锁 —— 下一次写操作就会与它并发。
		// 因此用"脱离取消"的上下文等它真正结束（仍保留 30 分钟上限）。
		restoreCtx, restoreCancel := context.WithTimeout(
			context.WithoutCancel(r.Context()), 30*time.Minute,
		)
		defer restoreCancel()
		if err := python.PostJSON(restoreCtx, "/v1/checkpoints/restore", forward, &result, restoreOpts...); err != nil {
			slog.Warn("checkpoint restore failed", "id", cid, "error", err)
			db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "checkpoint.restore.failed",
				"project_checkpoints:"+cid, "", remoteIP(r),
				map[string]any{"checkpoint_id": cid, "error": "restore failed"})
			// 引擎的 4xx/5xx 被 PostJSON 压成 error 文本。回滚失败的原因
			// （CAS blob 缺失、文件被占用）对用户有意义，原样带出去。
			JSON(w, http.StatusConflict, APIResponse{
				Success: false,
				Error:   err.Error(),
				Code:    CodeRequestFailed,
			})
			return
		}
		// client 项目：引擎回滚写的是服务端镜像；成功后按既有 ExpectedHash 语义
		// 立刻回写。冲突必须显式返回，不能把"镜像已恢复、设备未改"报成完整成功。
		if loc.Provider == smProviderClient {
			if ok, _ := result["ok"].(bool); ok {
				// 回写用**独立**上下文：用户点完回滚就切走页面时请求 ctx 会被取消，
				// 那会让镜像已经恢复、设备却停在半路（下一次回合还会以旧为基线）。
				sctx, cancel := context.WithTimeout(context.Background(), 5*time.Minute)
				defer cancel()
				if err := syncProjectMirrorBack(sctx, smTenant(claims), claims.UserID, loc); err != nil {
					// 回写失败：镜像已经变了，若不撤回，下一次成功的 sync 会把这次
					// "失败的回滚"写到设备上。用回滚前自动创建的 pre_restore 点把
					// 镜像恢复回去；同时清掉 applied_at（时间线不能标成已回滚）。
					_, _ = db.GlobalDBManager.Execute(context.Background(),
						`UPDATE project_checkpoints SET applied_at = NULL WHERE id = $1`, cid)
					rollbackCtx, rollbackCancel := context.WithTimeout(context.Background(), 10*time.Minute)
					rollbackErr := rollbackClientMirror(rollbackCtx, python, result, root)
					rollbackCancel()
					detail := err.Error()
					if rollbackErr != nil {
						detail += "; mirror rollback failed: " + rollbackErr.Error()
					}
					db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "checkpoint.restore.sync_failed",
						"project_checkpoints:"+cid, "", remoteIP(r),
						map[string]any{"checkpoint_id": cid})
					JSONWithCode(w, http.StatusConflict, "checkpoint_sync_failed", nil, detail)
					return
				}
			}
		}
		db.AuditLog(r.Context(), claims.UserID, claims.TenantID, "checkpoint.restore",
			"project_checkpoints:"+cid, "", remoteIP(r),
			map[string]any{
				"checkpoint_id": cid,
				"project_id":    loc.ID,
				"force":         body["force"] == true,
				"mode":          mode,
				"switched":      switched,
				"ok":            result["ok"],
				"written":       len(toAnySlice(result["written"])),
				"added":         len(toAnySlice(result["added"])),
				"deleted":       len(toAnySlice(result["deleted"])),
			})
		OK(w, result)
	}
}

// CheckpointPreflightHandler 是 POST /v1/checkpoints/{cid}/preflight。
//
// 只读：告诉前端"这个点属于哪个分支、当前在哪、工作区是否干净、能否直接切换"。
// 跨分支回滚的引导 UI 依赖这份结果，避免用户点下去才看到 409。
func CheckpointPreflightHandler() http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		claims := auth.GetClaims(r.Context())
		if claims == nil {
			Unauthorized(w, "missing auth context")
			return
		}
		cid := strings.TrimSpace(r.PathValue("cid"))
		if cid == "" || db.GlobalDBManager == nil {
			BadRequest(w, "checkpoint id is required")
			return
		}
		owned, err := db.GlobalDBManager.FetchOne(r.Context(),
			`SELECT c.id, c.state, COALESCE(c.branch_name,'') AS branch_name,
			        COALESCE(c.head_sha,'') AS head_sha,
			        COALESCE(c.workspace_id,'') AS workspace_id,
			        COALESCE(w.provider,'server') AS provider,
			        COALESCE(w.device_id,'') AS device_id,
			        COALESCE(w.root_path,'') AS root_path,
			        COALESCE(w.root_key,'') AS root_key
			   FROM project_checkpoints c
			   LEFT JOIN session_map_workspaces w ON w.id = c.workspace_id AND w.tenant_id = c.tenant_id
			  WHERE c.id = $1 AND c.tenant_id = $2 AND COALESCE(c.user_id,'') = $3`,
			cid, smTenantID(claims), claims.UserID)
		if err != nil {
			InternalError(w, "lookup failed")
			return
		}
		if owned == nil {
			NotFound(w, "checkpoint not found")
			return
		}
		loc := checkpointLocatorFromRow(owned)
		root, err := checkpointRootForLocator(r.Context(), claims, loc)
		if err != nil {
			JSONWithCode(w, http.StatusConflict, "checkpoint_root_unavailable", nil, err.Error())
			return
		}
		targetBranch := strings.TrimSpace(stringOf(owned["branch_name"]))
		targetHead := strings.TrimSpace(stringOf(owned["head_sha"]))
		backend := strings.TrimSpace(stringOf(owned["backend"]))
		currentBranch, currentHead := "", ""
		clean := true
		if loc.Provider != smProviderClient {
			currentBranch, currentHead = currentGitRef(r.Context(), root)
			clean = gitWorktreeClean(r.Context(), root)
		}
		sameLane := backend == "plain" ||
			(targetBranch != "" && targetBranch == currentBranch) ||
			(targetBranch == "" && targetHead != "" && targetHead == currentHead) ||
			(targetBranch == "" && targetHead == "" && currentBranch == "")
		action := "none"
		if !sameLane {
			if loc.Provider == smProviderClient {
				action = "unsupported"
			} else if !clean {
				action = "stash"
			} else {
				action = "switch"
			}
		}
		OK(w, map[string]interface{}{
			"checkpoint_id":     cid,
			"checkpoint_branch": targetBranch,
			"checkpoint_head":   targetHead,
			"current_branch":    currentBranch,
			"current_head":      currentHead,
			"clean":             clean,
			"same_lane":         sameLane,
			"branch_exists":     gitBranchExists(r.Context(), root, targetBranch),
			"action_required":   action,
		})
	}
}

// rollbackClientMirror 用 pre_restore 还原点把服务端镜像恢复到回滚前。
//
// 只在客户端项目的设备回写失败时调用：否则镜像里已经生效的回滚会在下一次
// 成功 sync 时静默写到设备上 —— 用户看到的是一次失败，设备却在之后某轮
// 对话结束时突然被改。
func rollbackClientMirror(ctx context.Context, python *engine.PythonClient, result map[string]interface{}, root string) error {
	pre, _ := result["pre_restore"].(map[string]interface{})
	if pre == nil {
		return errors.New("no pre-restore checkpoint available")
	}
	sessionID, _ := pre["session_id"].(string)
	kind, _ := pre["kind"].(string)
	repoKey, _ := pre["repo_key"].(string)
	seq := intOf(pre["seq"])
	if sessionID == "" || kind == "" || seq <= 0 {
		return errors.New("pre-restore checkpoint is incomplete")
	}
	id := checkpointID(sessionID, int64(seq), kind, repoKey)
	opts := []engine.RequestOption{
		engine.WithRequestTimeout(30 * time.Minute),
		engine.WithoutRetry(),
	}
	var out map[string]interface{}
	return python.PostJSON(ctx, "/v1/checkpoints/restore", map[string]interface{}{
		"checkpoint_id": id,
		"root":          root,
		"allow_delete":  true,
		"skip_backup":   true,
	}, &out, opts...)
}

func toAnySlice(v interface{}) []interface{} {
	if list, ok := v.([]interface{}); ok {
		return list
	}
	return nil
}
