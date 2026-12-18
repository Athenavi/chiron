// project_git_commit_push.go —— 引擎内部入口：在真实项目里提交并推送。
//
// ## 为什么放在 Go 侧
//
// 引擎（Python）负责影子工作区与用户确认编排，但**不能持有 Git 凭据**。
// 影子同步回真实项目后，真正的 `git add/commit` 与受控 `git push` 必须在网关完成：
// 凭据只在服务端解密，push 复用 project_git_push.go 的硬化、脱敏与审计。
//
// ## 与页面触发的 push 的区别
//
//   - 调用方是引擎（X-Internal-Token），身份来自请求体的 user_id/tenant_id；
//   - 回合内该项目的 agent run 仍然是 running，所以不能走 `beginProjectGitWrite`
//     （它见了任何 active run 直接 409）。这里只拒绝**其他会话**的 active run，
//     同样获取项目写锁后再操作真实仓库。
package api

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"net/http"
	"os"
	"strconv"
	"strings"

	"github.com/Athenavi/chiron/internal/db"
)

// InternalProjectGitHandler 暴露给引擎的内部 git 提交/推送入口。
type InternalProjectGitHandler struct {
	creds *GitCredentialHandler
}

func NewInternalProjectGitHandler(creds *GitCredentialHandler) *InternalProjectGitHandler {
	return &InternalProjectGitHandler{creds: creds}
}

type internalGitCommitPushRequest struct {
	UserID       string      `json:"user_id"`
	TenantID     interface{} `json:"tenant_id"`
	SessionID    string      `json:"session_id"`
	ApprovalID   string      `json:"approval_id"`
	Message      string      `json:"message"`
	CredentialID string      `json:"credential_id"`
	Remote       string      `json:"remote"`
	Paths        []string    `json:"paths"`
}

// InternalGitCommitPushResult 同时表达"已提交"和"已推送"两个阶段：
//
//   - committed=true, pushed=false：真实仓库已有提交，但推送失败；**不自动 reset**，
//     调用方必须把这种部分成功明确告诉用户；
//   - committed=false, pushed=false：真实仓库没有新提交（通常在 add/commit 阶段失败）。
type InternalGitCommitPushResult struct {
	OK           bool     `json:"ok"`
	Committed    bool     `json:"committed"`
	Pushed       bool     `json:"pushed"`
	Error        string   `json:"error,omitempty"`
	CommitError  string   `json:"commit_error,omitempty"`
	PushError    string   `json:"push_error,omitempty"`
	CommitSHA    string   `json:"commit_sha,omitempty"`
	ShortSHA     string   `json:"short_sha,omitempty"`
	Branch       string   `json:"branch,omitempty"`
	Remote       string   `json:"remote,omitempty"`
	CredentialID string   `json:"credential_id,omitempty"`
	Files        []string `json:"files,omitempty"`
	FileCount    int      `json:"file_count"`
	Summary      string   `json:"summary,omitempty"`
}

func parseInternalTenantID(v interface{}) (int16, bool) {
	switch t := v.(type) {
	case nil:
		return 0, true
	case float64:
		if math.IsNaN(t) || math.IsInf(t, 0) || t < 0 || t > 32767 || t != math.Trunc(t) {
			return 0, false
		}
		return int16(t), true
	case string:
		s := strings.TrimSpace(t)
		if s == "" {
			return 0, true
		}
		n, err := strconv.Atoi(s)
		if err != nil || n < 0 || n > 32767 {
			return 0, false
		}
		return int16(n), true
	default:
		return 0, false
	}
}

// resolveInternalProject 校验项目属于该用户，并返回根目录。
// 与 projectLocatorOf 同一口径：先校验归属，再校验隔离根目录，最后确认目录存在。
func (h *InternalProjectGitHandler) resolveInternalProject(
	ctx context.Context, userID string, tenantID int16, scopeTenant, projectID string,
) (projectLocator, int, string, string, bool) {
	if db.GlobalDBManager == nil {
		return projectLocator{}, http.StatusServiceUnavailable, CodeServiceUnavailable, "database unavailable", false
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT id, COALESCE(root_path,'') AS root_path,
		        COALESCE(provider,'server') AS provider
		   FROM session_map_workspaces
		  WHERE id = $1 AND tenant_id = $2 AND user_id = $3`,
		projectID, tenantID, userID)
	if err != nil {
		return projectLocator{}, http.StatusInternalServerError, CodeInternal, "could not read project", false
	}
	if row == nil {
		return projectLocator{}, http.StatusNotFound, CodeNotFound, "project not found", false
	}
	loc := projectLocator{
		ID:       stringOf(row["id"]),
		Provider: stringOf(row["provider"]),
		RootPath: stringOf(row["root_path"]),
	}
	if loc.Provider == "" {
		loc.Provider = smProviderServer
	}
	if loc.RootPath == "" {
		return projectLocator{}, http.StatusConflict, CodeProjectRootUnavailable, "project has no root folder", false
	}
	if loc.Provider == smProviderClient {
		return projectLocator{}, http.StatusConflict, CodeGitClientUnsupported, "device projects do not support server-side git operations", false
	}
	role := ""
	if roleRow, roleErr := db.GlobalDBManager.FetchOne(ctx,
		`SELECT role FROM users WHERE id = $1 AND tenant_id = $2`, userID, tenantID); roleErr == nil && roleRow != nil {
		role = stringOf(roleRow["role"])
	}
	if !projectRootAllowed(scopeTenant, userID, role, loc.RootPath) {
		return projectLocator{}, http.StatusForbidden, CodeForbidden, "project root is outside your isolated project directory", false
	}
	info, statErr := os.Stat(loc.RootPath)
	if statErr != nil || !info.IsDir() {
		return projectLocator{}, http.StatusConflict, CodeProjectRootUnavailable, "project root is unavailable", false
	}
	return loc, 0, "", "", true
}

func projectHasOtherActiveRuns(ctx context.Context, projectID, sessionID string) (bool, error) {
	if db.GlobalDBManager == nil {
		return false, errors.New("database unavailable")
	}
	row, err := db.GlobalDBManager.FetchOne(ctx,
		`SELECT 1 AS busy
		   FROM agent_runs r
		   JOIN session_map_nodes n ON n.session_id = r.session_id
		  WHERE n.workspace_id = $1 AND n.edge_kind = 'project'
		    AND r.status IN ('running','checkpointed','resuming')
		    AND r.session_id <> $2
		  LIMIT 1`, projectID, sessionID)
	if err != nil {
		return false, err
	}
	return row != nil, nil
}

// resolveInternalRemote 解析当前分支与指定远端的受控目标。
func resolveInternalRemote(
	ctx context.Context, root, remote string,
) (branch string, target gitRemoteTarget, status int, code, message string) {
	branch, err := currentGitBranch(ctx, root)
	if err != nil {
		if errors.Is(err, errGitDetachedHead) {
			return "", gitRemoteTarget{}, http.StatusConflict, CodeGitDetachedHead, err.Error()
		}
		return "", gitRemoteTarget{}, http.StatusConflict, CodeGitDetachedHead, "read current branch failed"
	}
	remoteURL, err := remotePushURL(ctx, root, remote)
	if err != nil {
		status = http.StatusConflict
		code = CodeGitRemoteMissing
		if errors.Is(err, errGitRemoteInvalid) || errors.Is(err, errGitEmbeddedCreds) {
			code = CodeGitRemoteInvalid
		}
		return "", gitRemoteTarget{}, status, code, err.Error()
	}
	target, err = parseGitRemoteURL(remoteURL)
	if err != nil {
		return "", gitRemoteTarget{}, http.StatusConflict, CodeGitRemoteInvalid, err.Error()
	}
	return branch, target, 0, "", ""
}

// CommitPush POST /v1/internal/projects/{id}/git/commit-push
//
// 调用顺序：校验身份/项目/远端/凭据 → 取项目写锁（拒绝其他会话的 run）→
// 仅暂存并提交指定路径（当前 status 允许集合）→ 用所选凭据推送。
// 提交后推送失败仍返回 200，但 ok=false / committed=true / pushed=false。
func (h *InternalProjectGitHandler) CommitPush(w http.ResponseWriter, r *http.Request) {
	projectID := strings.TrimSpace(r.PathValue("id"))
	var body internalGitCommitPushRequest
	if err := json.NewDecoder(http.MaxBytesReader(w, r.Body, 64*1024)).Decode(&body); err != nil {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "invalid request body")
		return
	}
	userID := strings.TrimSpace(body.UserID)
	sessionID := strings.TrimSpace(body.SessionID)
	if projectID == "" || userID == "" || sessionID == "" {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "project, user_id and session_id are required")
		return
	}
	reqTenant, ok := parseInternalTenantID(body.TenantID)
	if !ok {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "invalid tenant_id")
		return
	}
	tenantID := reqTenant
	if tenantID == 0 {
		tenantID = db.DefaultTenantID
	}
	scopeTenant := userID
	if reqTenant != 0 {
		scopeTenant = strconv.Itoa(int(reqTenant))
	}

	message := strings.TrimSpace(body.Message)
	if message == "" {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "commit message is required")
		return
	}
	if len(message) > 5000 {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "commit message is too long")
		return
	}
	remote := strings.TrimSpace(body.Remote)
	if remote == "" {
		remote = "origin"
	}
	if !gitRemoteNameRe.MatchString(remote) {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "invalid remote name")
		return
	}
	credID := strings.TrimSpace(body.CredentialID)
	if credID == "" {
		JSONWithCode(w, http.StatusBadRequest, CodeGitCredentialRequired, nil,
			"a saved git credential is required to commit and push")
		return
	}

	loc, status, code, msg, ok := h.resolveInternalProject(r.Context(), userID, tenantID, scopeTenant, projectID)
	if !ok {
		JSONWithCode(w, status, code, nil, msg)
		return
	}
	busy, err := projectHasOtherActiveRuns(r.Context(), loc.ID, sessionID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "check active project runs failed")
		return
	}
	if busy {
		JSONWithRetryable(w, http.StatusConflict, CodeGitBusy, nil, "another session is running in this project", true)
		return
	}
	if !projectVCS(r.Context(), loc.RootPath).Repo {
		JSONWithCode(w, http.StatusConflict, CodeGitNotRepo, nil, "project is not a git repository")
		return
	}

	release, lockErr := acquireProjectGitLockTTL(r.Context(), loc.ID, gitPushLockTTL)
	if lockErr != nil {
		JSONWithRetryable(w, http.StatusConflict, CodeGitBusy, nil, "another git operation is in progress", true)
		return
	}
	defer release()

	branch, target, status, code, msg := resolveInternalRemote(r.Context(), loc.RootPath, remote)
	if status != 0 {
		JSONWithCode(w, status, code, nil, msg)
		return
	}

	// 凭据在触碰真实仓库之前完成校验：无效凭据不能留下半提交状态。
	cred, secret, err := authorizeGitCredential(r.Context(), h.creds, tenantID, userID, loc.ID, credID, target)
	if err != nil {
		respondGitPushAuthErr(w, err)
		return
	}

	before, err := collectProjectChanges(r.Context(), loc.RootPath)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "could not read git changes")
		return
	}
	if !before.Repo {
		JSONWithCode(w, http.StatusConflict, CodeGitNotRepo, nil, "project is not a git repository")
		return
	}
	var paths []string
	if len(body.Paths) > 0 {
		paths, err = allowedGitPaths(body.Paths, before)
		if err != nil {
			JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, err.Error())
			return
		}
	} else {
		for _, change := range before.Changes {
			if change.Path != "" {
				paths = append(paths, change.Path)
			}
		}
		if len(paths) == 0 {
			JSONWithCode(w, http.StatusConflict, CodeGitNothingToCommit, nil, "there are no changes to commit")
			return
		}
	}

	approvalID := strings.TrimSpace(body.ApprovalID)
	if err := stageGitPaths(r.Context(), loc.RootPath, paths); err != nil {
		detail := redactGitOutput(err.Error(), secret)
		db.AuditLog(r.Context(), userID, tenantID, "project.git.commit", "session_map_workspaces:"+loc.ID,
			fmt.Sprintf("files=%d approval=%s ok=false", len(paths), approvalID), remoteIP(r),
			map[string]interface{}{"project_id": loc.ID, "file_count": len(paths), "approval_id": approvalID, "ok": false, "source": "agent"})
		OK(w, InternalGitCommitPushResult{
			OK: false, Committed: false, Pushed: false, Error: "commit_failed",
			CommitError: detail, Branch: branch, Remote: remote, CredentialID: credID, Files: paths, FileCount: len(paths),
		})
		return
	}
	commitArgs := append([]string{"commit", "-m", message}, gitPathsArgs(paths)...)
	if _, err := gitWrite(r.Context(), loc.RootPath, commitArgs...); err != nil {
		detail := redactGitOutput(err.Error(), secret)
		db.AuditLog(r.Context(), userID, tenantID, "project.git.commit", "session_map_workspaces:"+loc.ID,
			fmt.Sprintf("files=%d approval=%s ok=false", len(paths), approvalID), remoteIP(r),
			map[string]interface{}{"project_id": loc.ID, "file_count": len(paths), "approval_id": approvalID, "ok": false, "source": "agent"})
		OK(w, InternalGitCommitPushResult{
			OK: false, Committed: false, Pushed: false, Error: "commit_failed",
			CommitError: detail, Branch: branch, Remote: remote, CredentialID: credID, Files: paths, FileCount: len(paths),
		})
		return
	}
	fullSHA, _ := gitRead(r.Context(), loc.RootPath, "rev-parse", "HEAD")
	shortSHA, _ := gitRead(r.Context(), loc.RootPath, "rev-parse", "--short", "HEAD")
	fullSHA = strings.TrimSpace(fullSHA)
	shortSHA = strings.TrimSpace(shortSHA)
	if shortSHA == "" {
		shortSHA = fullSHA
	}
	db.AuditLog(r.Context(), userID, tenantID, "project.git.commit", "session_map_workspaces:"+loc.ID,
		fmt.Sprintf("sha=%s files=%d approval=%s", shortSHA, len(paths), approvalID), remoteIP(r),
		map[string]interface{}{"project_id": loc.ID, "file_count": len(paths), "commit_sha": shortSHA, "approval_id": approvalID, "source": "agent"})

	plan, planErr := buildPushPlan(r.Context(), loc.RootPath, remote, branch, target, cred, secret)
	if planErr != nil {
		reason := redactGitOutput(strings.TrimSpace(planErr.Error()), secret)
		auditInternalGitPush(r, userID, tenantID, loc.ID, remote, branch, credID, target.Host, false, reason)
		OK(w, InternalGitCommitPushResult{
			OK: false, Committed: true, Pushed: false, Error: "push_failed",
			PushError: reason, CommitSHA: fullSHA, ShortSHA: shortSHA, Branch: branch,
			Remote: remote, CredentialID: credID, Files: paths, FileCount: len(paths),
		})
		return
	}
	defer plan.cleanup()

	stdout, stderr, runErr := gitRunTimeoutEnv(r.Context(), loc.RootPath, gitPushTimeout, plan.env, plan.args...)
	if runErr != nil {
		reason := redactGitOutput(strings.TrimSpace(stderr), secret)
		if reason == "" {
			reason = redactGitOutput(strings.TrimSpace(stdout), secret)
		}
		if reason == "" {
			reason = redactGitOutput(strings.TrimSpace(runErr.Error()), secret)
		}
		if reason == "" {
			reason = "git push failed"
		}
		auditInternalGitPush(r, userID, tenantID, loc.ID, remote, branch, credID, target.Host, false, reason)
		OK(w, InternalGitCommitPushResult{
			OK: false, Committed: true, Pushed: false, Error: "push_failed",
			PushError: reason, CommitSHA: fullSHA, ShortSHA: shortSHA, Branch: branch,
			Remote: remote, CredentialID: credID, Files: paths, FileCount: len(paths),
		})
		return
	}

	touchGitCredential(r.Context(), h.creds, credID, tenantID, userID)
	summary := redactGitOutput(strings.TrimSpace(stdout), secret)
	if summary == "" {
		summary = fmt.Sprintf("%s -> %s/%s", branch, remote, branch)
	}
	auditInternalGitPush(r, userID, tenantID, loc.ID, remote, branch, credID, target.Host, true, "")
	OK(w, InternalGitCommitPushResult{
		OK: true, Committed: true, Pushed: true,
		CommitSHA: fullSHA, ShortSHA: shortSHA, Branch: branch, Remote: remote,
		CredentialID: credID, Files: paths, FileCount: len(paths), Summary: summary,
	})
}

// ListCredentials GET /v1/internal/projects/{id}/git/credentials?user_id=&tenant_id=&remote=
//
// 只返回该用户可用凭据的**元数据**（id/label/kind/host），永远不含密钥。
// 引擎用它在缺少 credential_id 时告诉模型有哪些已保存凭据可选。
func (h *InternalProjectGitHandler) ListCredentials(w http.ResponseWriter, r *http.Request) {
	projectID := strings.TrimSpace(r.PathValue("id"))
	userID := strings.TrimSpace(r.URL.Query().Get("user_id"))
	sessionID := strings.TrimSpace(r.URL.Query().Get("session_id"))
	if projectID == "" || userID == "" {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "project and user_id are required")
		return
	}
	reqTenant, ok := parseInternalTenantID(r.URL.Query().Get("tenant_id"))
	if !ok {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "invalid tenant_id")
		return
	}
	tenantID := reqTenant
	if tenantID == 0 {
		tenantID = db.DefaultTenantID
	}
	scopeTenant := userID
	if reqTenant != 0 {
		scopeTenant = strconv.Itoa(int(reqTenant))
	}
	loc, status, code, msg, ok := h.resolveInternalProject(r.Context(), userID, tenantID, scopeTenant, projectID)
	if !ok {
		JSONWithCode(w, status, code, nil, msg)
		return
	}
	remote := strings.TrimSpace(r.URL.Query().Get("remote"))
	if remote == "" {
		remote = "origin"
	}
	if !gitRemoteNameRe.MatchString(remote) {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil, "invalid remote name")
		return
	}
	_, target, status, code, msg := resolveInternalRemote(r.Context(), loc.RootPath, remote)
	if status != 0 {
		JSONWithCode(w, status, code, nil, msg)
		return
	}
	if sessionID != "" {
		if busy, err := projectHasOtherActiveRuns(r.Context(), loc.ID, sessionID); err == nil && busy {
			JSONWithCode(w, http.StatusConflict, CodeGitBusy, nil, "another session is running in this project")
			return
		}
	}
	creds, err := h.creds.listAvailable(r.Context(), tenantID, userID, target.Host, loc.ID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "list git credentials failed")
		return
	}
	if creds == nil {
		creds = []GitCredential{}
	}
	usable := make([]GitCredential, 0, len(creds))
	for _, c := range creds {
		switch {
		case target.Scheme == "ssh" && c.Kind != gitCredentialKindSSHKey:
			continue
		case target.Scheme == "https" && c.Kind == gitCredentialKindSSHKey:
			continue
		}
		usable = append(usable, c)
	}
	OK(w, map[string]interface{}{
		"credentials": usable,
		"remote": map[string]interface{}{
			"name": remote, "host": target.Host, "scheme": target.Scheme,
		},
	})
}

func auditInternalGitPush(
	r *http.Request, userID string, tenantID int16, projectID, remote, branch, credID, host string, ok bool, reason string,
) {
	db.AuditLog(r.Context(), userID, tenantID, "project.git.push", "session_map_workspaces:"+projectID,
		"remote="+remote+" branch="+branch+" credential="+credID+" host="+host+" ok="+strconv.FormatBool(ok),
		remoteIP(r), map[string]interface{}{
			"project_id": projectID, "remote": remote, "branch": branch,
			"credential_id": credID, "host": host, "ok": ok, "reason": reason, "source": "agent",
		})
}
