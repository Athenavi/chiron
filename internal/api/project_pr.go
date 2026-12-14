// project_pr.go —— 准备 PR / 创建 PR（N8）。
//
// ## 两条路
//
//  1. **准备 PR**：不联网，只根据当前分支与远端生成 compare URL、标题与正文草稿。
//     这是所有凭据类型都能用的保底路径。
//  2. **创建 PR**：仅 HTTPS Token 且 host 是 github.com / gitlab.com 时，调 Python
//     内网的 `/v1/internal/git/pr`（Go 不发外部 HTTP）。SSH 凭据只做 push 与
//     compare URL，不参与 PR API。
//
// ## 为什么不信任请求里的 URL/分支
//
// 分支永远是服务端当前分支；远端名必须是仓库里真实存在的 remote；API 的 owner/repo
// 由服务端从 remote URL 解析后传给 Python，调用方无法指定任意目标。
package api

import (
	"context"
	"errors"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"strings"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/id"
)

type projectPullRequestRequest struct {
	Remote       string `json:"remote"`
	Base         string `json:"base"`
	Title        string `json:"title"`
	Body         string `json:"body"`
	CredentialID string `json:"credential_id"`
}

type projectPullRequestView struct {
	Created    bool   `json:"created"`
	Provider   string `json:"provider"`
	CompareURL string `json:"compare_url"`
	PRURL      string `json:"pr_url,omitempty"`
	Number     int    `json:"number,omitempty"`
	State      string `json:"state,omitempty"`
	Base       string `json:"base"`
	Head       string `json:"head"`
	Title      string `json:"title"`
	Body       string `json:"body"`
	Reason     string `json:"reason,omitempty"`
	Credential string `json:"credential_id,omitempty"`
	ProjectID  string `json:"project_id"`
	Remote     string `json:"remote"`
}

func (h *ProjectGitDeliveryHandler) RegisterPRRoutes(mux *http.ServeMux, authMW, rlMW routeMiddleware) {
	mux.Handle("GET /v1/session-map/projects/{id}/git/pr",
		authMW(rlMW(http.HandlerFunc(h.GetPullRequest))))
	mux.Handle("POST /v1/session-map/projects/{id}/git/pr",
		authMW(rlMW(http.HandlerFunc(h.CreatePullRequest))))
	mux.Handle("POST /v1/session-map/projects/{id}/git/pr/status",
		authMW(rlMW(http.HandlerFunc(h.RefreshPullRequest))))
}

func (h *ProjectGitDeliveryHandler) GetPullRequest(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	loc, ok := h.requireProject(w, r)
	if !ok {
		return
	}
	remote := strings.TrimSpace(r.URL.Query().Get("remote"))
	if remote == "" {
		remote = "origin"
	}
	branch, err := currentGitBranch(r.Context(), loc.RootPath)
	if err != nil {
		JSONWithCode(w, http.StatusConflict, CodeGitDetachedHead, nil, err.Error())
		return
	}
	if requested := strings.TrimSpace(r.URL.Query().Get("branch")); requested != "" {
		branch = requested
	}
	view, err := h.pullRequestView(r.Context(), claims, loc, remote, branch, strings.TrimSpace(r.URL.Query().Get("base")))
	if err != nil {
		if errors.Is(err, errGitRemoteMissing) {
			JSONWithCode(w, http.StatusConflict, CodeGitRemoteMissing, nil, err.Error())
			return
		}
		if errors.Is(err, errGitRemoteInvalid) || errors.Is(err, errGitEmbeddedCreds) {
			JSONWithCode(w, http.StatusConflict, CodeGitRemoteInvalid, nil, err.Error())
			return
		}
		logAndRespond(w, err, http.StatusInternalServerError, "load pull request failed")
		return
	}
	OK(w, view)
}

func (h *ProjectGitDeliveryHandler) CreatePullRequest(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if claims.APIKey {
		Forbidden(w, "pull request creation requires interactive login")
		return
	}
	loc, ok := h.requireProject(w, r)
	if !ok {
		return
	}
	var body projectPullRequestRequest
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	remote := strings.TrimSpace(body.Remote)
	if remote == "" {
		remote = "origin"
	}
	if !gitRemoteNameRe.MatchString(remote) {
		BadRequest(w, "invalid remote name")
		return
	}
	branch, err := currentGitBranch(r.Context(), loc.RootPath)
	if err != nil {
		JSONWithCode(w, http.StatusConflict, CodeGitDetachedHead, nil, err.Error())
		return
	}
	target, err := h.remoteTarget(r.Context(), loc.RootPath, remote)
	if err != nil {
		code := CodeGitRemoteInvalid
		if errors.Is(err, errGitRemoteMissing) {
			code = CodeGitRemoteMissing
		}
		JSONWithCode(w, http.StatusConflict, code, nil, err.Error())
		return
	}
	provider := gitProviderForHost(target.Host)
	base := strings.TrimSpace(body.Base)
	if base == "" {
		base = defaultBaseBranch(r.Context(), loc.RootPath, remote)
	}
	title := strings.TrimSpace(body.Title)
	if title == "" {
		title = defaultPRTitle(r.Context(), loc.RootPath, branch)
	}
	view := projectPullRequestView{
		Provider: provider, Base: base, Head: branch, Title: title, Body: body.Body,
		ProjectID: loc.ID, Remote: remote, Credential: body.CredentialID,
	}
	if provider == "" {
		view.CompareURL = compareURLFor(target, base, branch)
		view.Reason = "provider does not support PR creation; use the compare URL"
		OK(w, view)
		return
	}
	view.CompareURL = compareURLFor(target, base, branch)

	// 没有凭据 = 只准备草稿；这是合法用法（用户自己打开 compare URL）。
	if strings.TrimSpace(body.CredentialID) == "" {
		view.Reason = "no credential selected; use the compare URL"
		OK(w, view)
		return
	}
	cred, secret, err := h.authorizePullRequest(r.Context(), claims, loc.ID, body.CredentialID, target)
	if err != nil {
		h.respondPushAuthErr(w, err)
		return
	}
	if cred.Kind != gitCredentialKindHTTPSToken {
		view.Reason = "credential type cannot create a pull request; use the compare URL"
		OK(w, view)
		return
	}
	if h.python == nil {
		view.Reason = "python engine unavailable; use the compare URL"
		OK(w, view)
		return
	}
	host := hostOnly(target.Host)
	req := map[string]interface{}{
		"provider": provider,
		"host":     host,
		"path":     target.Path,
		"title":    title,
		"body":     body.Body,
		"base":     base,
		"head":     branch,
		"token":    secret.Token,
	}
	var resp struct {
		Number int    `json:"number"`
		URL    string `json:"url"`
		State  string `json:"state"`
	}
	if err := h.python.PostJSON(r.Context(), "/v1/internal/git/pr", req, &resp); err != nil {
		// 建 PR 失败不回 500：compare URL 仍然可用，界面应让用户复制它。
		view.Reason = redactGitOutput(err.Error(), secret)
		OK(w, view)
		return
	}
	view.Created = true
	view.PRURL = resp.URL
	view.Number = resp.Number
	view.State = resp.State
	h.storePullRequest(r.Context(), claims, loc.ID, view)
	auditGitPR(r, claims, loc.ID, provider, branch, base, body.CredentialID, resp.URL)
	OK(w, view)
}

type projectPRStatusRequest struct {
	CredentialID string `json:"credential_id"`
	Remote       string `json:"remote"`
}

type projectPRStatusView struct {
	Number      int    `json:"number"`
	Provider    string `json:"provider"`
	State       string `json:"state"`
	ChecksState string `json:"checks_state"`
	Merged      bool   `json:"merged"`
	URL         string `json:"url"`
}

// RefreshPullRequest 刷新已回填 PR 的状态。凭据仍然只从请求里拿 id，服务端解密后
// 交给 Python 内网端点；状态只更新本地行，不改变 PR 内容。
func (h *ProjectGitDeliveryHandler) RefreshPullRequest(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if claims.APIKey {
		Forbidden(w, "pull request status requires interactive login")
		return
	}
	loc, ok := h.requireProject(w, r)
	if !ok {
		return
	}
	var body projectPRStatusRequest
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	branch, err := currentGitBranch(r.Context(), loc.RootPath)
	if err != nil {
		JSONWithCode(w, http.StatusConflict, CodeGitDetachedHead, nil, err.Error())
		return
	}
	row, err := h.creds.store.FetchOne(r.Context(),
		`SELECT provider, number, url FROM project_pull_requests
		  WHERE tenant_id=$1 AND project_id=$2 AND branch=$3`,
		smTenantID(claims), loc.ID, branch)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "load pull request failed")
		return
	}
	if row == nil {
		JSONWithCode(w, http.StatusNotFound, CodeNotFound, nil, "no pull request recorded for this branch")
		return
	}
	provider := stringOf(row["provider"])
	number := int(asInt64(row["number"]))
	if number <= 0 || (provider != "github" && provider != "gitlab") {
		JSONWithCode(w, http.StatusConflict, CodeGitPRUnsupported, nil, "stored pull request cannot be refreshed")
		return
	}
	remote := strings.TrimSpace(body.Remote)
	if remote == "" {
		remote = "origin"
	}
	if !gitRemoteNameRe.MatchString(remote) {
		BadRequest(w, "invalid remote name")
		return
	}
	target, err := h.remoteTarget(r.Context(), loc.RootPath, remote)
	if err != nil {
		code := CodeGitRemoteInvalid
		if errors.Is(err, errGitRemoteMissing) {
			code = CodeGitRemoteMissing
		}
		JSONWithCode(w, http.StatusConflict, code, nil, err.Error())
		return
	}
	cred, secret, err := h.authorizePullRequest(r.Context(), claims, loc.ID, body.CredentialID, target)
	if err != nil {
		h.respondPushAuthErr(w, err)
		return
	}
	if cred.Kind != gitCredentialKindHTTPSToken || secret.Token == "" {
		JSONWithCode(w, http.StatusConflict, CodeGitPRUnsupported, nil, "pull request status requires an HTTPS token credential")
		return
	}
	if h.python == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, CodeServiceUnavailable, nil, "python engine unavailable")
		return
	}
	req := map[string]interface{}{
		"provider": provider, "host": hostOnly(target.Host), "path": target.Path,
		"number": number, "token": secret.Token,
	}
	var resp struct {
		State       string `json:"state"`
		ChecksState string `json:"checks_state"`
		Merged      bool   `json:"merged"`
		URL         string `json:"url"`
	}
	if err := h.python.PostJSON(r.Context(), "/v1/internal/git/pr/status", req, &resp); err != nil {
		JSONWithCode(w, http.StatusBadGateway, CodeGitProviderFailed, nil, redactGitOutput(err.Error(), secret))
		return
	}
	_, _ = h.creds.store.Execute(r.Context(),
		`UPDATE project_pull_requests SET state=$1, updated_at=now()
		  WHERE tenant_id=$2 AND project_id=$3 AND branch=$4`,
		resp.State, smTenantID(claims), loc.ID, branch)
	view := projectPRStatusView{
		Number: number, Provider: provider, State: resp.State,
		ChecksState: resp.ChecksState, Merged: resp.Merged, URL: resp.URL,
	}
	if view.URL == "" {
		view.URL = stringOf(row["url"])
	}
	OK(w, view)
}

func (h *ProjectGitDeliveryHandler) pullRequestView(
	ctx context.Context, claims *auth.Claims, loc projectLocator, remote, branch, base string,
) (projectPullRequestView, error) {
	target, err := h.remoteTarget(ctx, loc.RootPath, remote)
	if err != nil {
		return projectPullRequestView{}, err
	}
	provider := gitProviderForHost(target.Host)
	if base == "" {
		base = defaultBaseBranch(ctx, loc.RootPath, remote)
	}
	view := projectPullRequestView{
		Provider: provider, CompareURL: compareURLFor(target, base, branch),
		Base: base, Head: branch, Title: defaultPRTitle(ctx, loc.RootPath, branch),
		ProjectID: loc.ID, Remote: remote,
	}
	row, err := h.creds.store.FetchOne(ctx,
		`SELECT number, url, state, title, base FROM project_pull_requests
		  WHERE tenant_id=$1 AND project_id=$2 AND branch=$3`,
		smTenantID(claims), loc.ID, branch)
	if err != nil {
		return projectPullRequestView{}, err
	}
	if row != nil {
		view.Created = true
		view.Number = int(asInt64(row["number"]))
		view.PRURL = stringOf(row["url"])
		view.State = stringOf(row["state"])
		if title := stringOf(row["title"]); title != "" {
			view.Title = title
		}
		if b := stringOf(row["base"]); b != "" {
			view.Base = b
		}
	}
	return view, nil
}

func (h *ProjectGitDeliveryHandler) remoteTarget(ctx context.Context, root, remote string) (gitRemoteTarget, error) {
	raw, err := remotePushURL(ctx, root, remote)
	if err != nil {
		return gitRemoteTarget{}, err
	}
	return parseGitRemoteURL(raw)
}

// authorizePullRequest 与 push 的授权同源，但不把 scheme 与凭据类型绑死：
// PR 可以从 SSH remote 上准备，只是创建 PR 需要 HTTPS Token。
func (h *ProjectGitDeliveryHandler) authorizePullRequest(
	ctx context.Context, claims *auth.Claims, projectID, credID string, target gitRemoteTarget,
) (gitCredentialRow, gitCredentialSecret, error) {
	row, err := h.creds.loadRow(ctx, smTenantID(claims), claims.UserID, credID, true)
	if err != nil {
		return gitCredentialRow{}, gitCredentialSecret{}, err
	}
	if row.Status != "active" {
		return gitCredentialRow{}, gitCredentialSecret{}, fmt.Errorf("credential is disabled")
	}
	if len(row.ProjectIDs) > 0 && !containsString(row.ProjectIDs, projectID) {
		return gitCredentialRow{}, gitCredentialSecret{}, errGitCredentialProjectForbidden
	}
	if !sameGitHost(row.Host, target.Host, target.Scheme) {
		return gitCredentialRow{}, gitCredentialSecret{}, errGitCredentialHostMismatch
	}
	secret, err := h.creds.open(row.SecretCipher)
	if err != nil {
		return gitCredentialRow{}, gitCredentialSecret{}, err
	}
	return row, secret, nil
}

func (h *ProjectGitDeliveryHandler) storePullRequest(
	ctx context.Context, claims *auth.Claims, projectID string, view projectPullRequestView,
) {
	rowID, err := id.UUID()
	if err != nil {
		return
	}
	_, _ = h.creds.store.Execute(ctx,
		`INSERT INTO project_pull_requests
		   (id, tenant_id, project_id, provider, number, url, branch, base, title, state, created_at, updated_at)
		 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now(),now())
		 ON CONFLICT (tenant_id, project_id, branch) DO UPDATE
		   SET provider=EXCLUDED.provider, number=EXCLUDED.number, url=EXCLUDED.url,
		       base=EXCLUDED.base, title=EXCLUDED.title, state=EXCLUDED.state, updated_at=now()`,
		rowID, smTenantID(claims), projectID, view.Provider, view.Number, view.PRURL,
		view.Head, view.Base, view.Title, view.State)
}

// ── 纯函数 ──

func gitProviderForHost(host string) string {
	h := strings.ToLower(strings.TrimSpace(host))
	if only, _, err := net.SplitHostPort(h); err == nil {
		h = only
	}
	switch h {
	case "github.com":
		return "github"
	case "gitlab.com":
		return "gitlab"
	default:
		return ""
	}
}

func compareURLFor(target gitRemoteTarget, base, head string) string {
	// web compare URL 用标准端口；ssh 的 :2222 只对 git 传输有意义。
	host := hostOnly(target.Host)
	if gitProviderForHost(target.Host) == "gitlab" {
		return fmt.Sprintf("https://%s/%s/-/merge_requests/new?merge_request[source_branch]=%s&merge_request[target_branch]=%s",
			host, target.Path, url.QueryEscape(head), url.QueryEscape(base))
	}
	return fmt.Sprintf("https://%s/%s/compare/%s...%s?expand=1",
		host, target.Path, escapeCompareRef(base), escapeCompareRef(head))
}

// escapeCompareRef 只处理会破坏路径的字符；分支里的 `/` 是合法且常见的，必须保留。
func escapeCompareRef(ref string) string {
	ref = strings.TrimSpace(ref)
	replacer := strings.NewReplacer(
		"#", "%23", "?", "%3F", "%", "%25", " ", "%20",
	)
	return replacer.Replace(ref)
}

func defaultBaseBranch(ctx context.Context, root, remote string) string {
	out, err := gitRead(ctx, root, "symbolic-ref", "--short", "-q", "refs/remotes/"+remote+"/HEAD")
	if err == nil {
		ref := strings.TrimSpace(out)
		ref = strings.TrimPrefix(ref, remote+"/")
		if ref != "" && ref != "HEAD" {
			return ref
		}
	}
	for _, candidate := range []string{"main", "master"} {
		if _, err := gitRead(ctx, root, "rev-parse", "--verify", "refs/remotes/"+remote+"/"+candidate); err == nil {
			return candidate
		}
	}
	return "main"
}

func defaultPRTitle(ctx context.Context, root, branch string) string {
	out, err := gitRead(ctx, root, "log", "-1", "--pretty=%s")
	if err == nil {
		if title := strings.TrimSpace(out); title != "" {
			return title
		}
	}
	return branch
}

func auditGitPR(
	r *http.Request, claims *auth.Claims, projectID, provider, branch, base, credID, prURL string,
) {
	if claims == nil {
		return
	}
	db.AuditLog(r.Context(), claims.UserID, smTenantID(claims), "project.git.pr.create",
		"session_map_workspaces:"+projectID,
		"provider="+provider+" branch="+branch+" base="+base+" credential="+credID,
		remoteIP(r), map[string]interface{}{
			"project_id": projectID, "provider": provider, "branch": branch,
			"base": base, "credential_id": credID, "pr_url": prURL,
		})
}
