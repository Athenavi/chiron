package api

// project_git_commit_message.go —— 根据**已暂存**改动生成提交信息。
//
// 只读：不 stage、不 commit、不拿写锁。生成结果是建议，用户仍可编辑后再提交。
// 输入必须来自 `git diff --cached`（而不是 `git diff HEAD`）：否则提交信息会描述
// 一些并没有进入这次提交的未暂存改动。

import (
	"encoding/json"
	"errors"
	"net/http"
	"strings"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
)

const (
	maxCommitMessageDiffChars = 12_000
	maxCommitMessageFiles     = 200
)

type commitMessageRequest struct {
	// Model 可选：前端可指定会话当前模型；空 = 引擎默认模型。
	Model string `json:"model"`
}

type commitMessageResult struct {
	Subject string   `json:"subject"`
	Body    string   `json:"body"`
	Model   string   `json:"model,omitempty"`
	Files   []string `json:"files"`
}

// GenerateCommitMessage POST /v1/session-map/projects/{id}/git/commit-message
func (h *SessionMapHandler) GenerateCommitMessage(w http.ResponseWriter, r *http.Request) {
	loc, ok := h.requireProject(w, r)
	if !ok {
		return
	}
	if loc.Provider == smProviderClient {
		JSONWithCode(w, http.StatusConflict, CodeGitClientUnsupported, nil,
			"git operations are not supported for device projects")
		return
	}
	if !projectVCS(r.Context(), loc.RootPath).Repo {
		JSONWithCode(w, http.StatusConflict, CodeGitNotRepo, nil,
			"project is not a git work tree")
		return
	}
	if h.python == nil {
		JSONWithCode(w, http.StatusServiceUnavailable, CodeServiceUnavailable, nil,
			"python engine unavailable")
		return
	}

	var body commitMessageRequest
	_ = json.NewDecoder(http.MaxBytesReader(w, r.Body, 4*1024)).Decode(&body)

	changes, err := collectProjectChanges(r.Context(), loc.RootPath)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "could not read git changes")
		return
	}
	paths := make([]string, 0, len(changes.Changes))
	files := make([]string, 0, len(changes.Changes))
	for _, change := range changes.Changes {
		if !change.Staged || commitMessageSkipPath(change.Path) {
			continue
		}
		paths = append(paths, change.Path)
		files = append(files, change.Path)
	}
	if len(paths) == 0 {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil,
			"nothing staged; stage files before generating a commit message")
		return
	}
	if len(files) > maxCommitMessageFiles {
		files = files[:maxCommitMessageFiles]
	}

	diff, err := gitReadWith(r.Context(), loc.RootPath, repoFilterOverrides(r.Context(), loc.RootPath),
		append([]string{"diff", "--cached", "--no-ext-diff", "--unified=3", "--"}, paths...)...)
	if err != nil {
		if errors.Is(err, errGitMissing) {
			JSONWithCode(w, http.StatusConflict, CodeServiceUnavailable, nil, "git is not installed")
			return
		}
		logAndRespond(w, err, http.StatusInternalServerError, "could not read staged diff")
		return
	}
	diff = truncateCommitDiff(diff, maxCommitMessageDiffChars)
	if strings.TrimSpace(diff) == "" {
		JSONWithCode(w, http.StatusBadRequest, CodeInvalidRequest, nil,
			"staged changes have no text diff (binary or empty)")
		return
	}

	branch := ""
	if log, err := gitRead(r.Context(), loc.RootPath, "rev-parse", "--abbrev-ref", "HEAD"); err == nil {
		branch = strings.TrimSpace(log)
	}

	payload := map[string]interface{}{
		"diff":   diff,
		"files":  files,
		"branch": branch,
		"model":  strings.TrimSpace(body.Model),
	}
	var resp struct {
		Subject string `json:"subject"`
		Body    string `json:"body"`
		Model   string `json:"model"`
	}
	if err := h.python.PostJSON(r.Context(), "/v1/internal/git/commit-message", payload, &resp); err != nil {
		JSONWithCode(w, http.StatusBadGateway, CodeServiceUnavailable, nil,
			"commit message generation failed: "+err.Error())
		return
	}
	if strings.TrimSpace(resp.Subject) == "" {
		JSONWithCode(w, http.StatusBadGateway, CodeServiceUnavailable, nil,
			"model returned an empty commit subject")
		return
	}
	if claims := auth.GetClaims(r.Context()); claims != nil {
		db.AuditLog(r.Context(), claims.UserID, smTenantID(claims), "project.git.commit_message",
			"session_map_workspaces:"+loc.ID,
			"generated for "+itoa(len(paths))+" staged file(s)", r.RemoteAddr,
			map[string]interface{}{"project_id": loc.ID, "file_count": len(paths)})
	}
	OK(w, commitMessageResult{
		Subject: resp.Subject,
		Body:    resp.Body,
		Model:   resp.Model,
		Files:   files,
	})
}

// commitMessageSkipPath 与 apply 的密钥口径一致：这些文件的内容不该进模型。
func commitMessageSkipPath(path string) bool {
	p := strings.ToLower(strings.ReplaceAll(path, "\\", "/"))
	base := p
	if idx := strings.LastIndexByte(p, '/'); idx >= 0 {
		base = p[idx+1:]
	}
	if base == ".env" || strings.HasPrefix(base, ".env.") {
		return true
	}
	switch base {
	case ".npmrc", ".netrc", "id_rsa", "id_ed25519", "id_ecdsa", "id_dsa":
		return true
	}
	for _, suffix := range []string{".pem", ".key", ".p12", ".pfx"} {
		if strings.HasSuffix(base, suffix) {
			return true
		}
	}
	return strings.Contains(p, "/.ssh/") || strings.Contains(p, "/.aws/") || strings.Contains(p, "/.gnupg/")
}

func truncateCommitDiff(s string, limit int) string {
	if limit <= 0 || len(s) <= limit {
		return s
	}
	cut := s[:limit]
	if at := strings.LastIndexByte(cut, '\n'); at > 0 {
		cut = cut[:at+1]
	}
	return cut + "\n... (diff truncated)\n"
}
