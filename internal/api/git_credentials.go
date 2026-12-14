// git_credentials.go —— 用户级 Git 凭据管理器（N8）。
//
// ## 为什么需要它
//
// N8 要开放"受控 push"。push 必然要凭据，而把 token 写进 URL、git config 或环境
// 变量里，都会让它出现在日志、进程列表或仓库配置里。这里把凭据收进一个**写入即
// 单向**的仓库：
//
//   - 创建 / 轮换时客户端提交一次明文；服务端用 `settings.Store` 的 v2 信封加密落库；
//   - 列表与详情**永不 SELECT `secret_cipher`**，也不回传任何密钥片段；
//   - push 请求只携带 `credential_id`；只有 push runner 在服务端解密使用。
//
// ## 作用域
//
// 凭据属于 `(tenant_id, user_id)`，可绑定到具体项目（`user_git_credential_projects`）。
// 绑定为空 = 该用户全部项目可用；非空 = 仅这些项目可用。管理员**不能读**密钥；
// 这条边界由 SQL 的 tenant+user 条件保证，不依赖任何前端隐藏。
//
// ## 为什么创建/轮换/删除拒绝 API Key 会话
//
// 长期 API Key 一旦泄漏，若还能铸造新的 Git 凭据，撤销就被拖成一条追不清的派生链。
// 与 `api_keys_handler.go` 的 `rejectAPIKeyManagement` 同一理由：管理凭据本身必须
// 重新走交互式登录。
package api

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"net/http"
	"os/exec"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/db"
	"github.com/JulyZ0/chiron-desktop/internal/id"
	"github.com/JulyZ0/chiron-desktop/internal/settings"
	"golang.org/x/crypto/ssh"
)

const (
	gitCredentialKindHTTPSToken = "https_token"
	gitCredentialKindHTTPSBasic = "https_basic"
	gitCredentialKindSSHKey     = "ssh_key"

	// gitCredentialMaxPerUser 是防御性上限，不是产品限制。
	gitCredentialMaxPerUser = 50
	// gitCredentialLabelMax / HostMax / UsernameMax 与迁移列宽对齐（按字符计）。
	gitCredentialLabelMax    = 120
	gitCredentialHostMax     = 255
	gitCredentialUsernameMax = 255
	// gitCredentialSecretMax 限制单次提交的密钥体积；SSH 私钥通常 < 16KB。
	gitCredentialSecretMax = 64 << 10
	// gitCredentialScanTimeout 是保存 SSH 凭据时 ssh-keyscan 的上限。
	gitCredentialScanTimeout = 10 * time.Second
)

// ── 数据面 ──

type gitCredentialSecret struct {
	Token      string `json:"token,omitempty"`
	Password   string `json:"password,omitempty"`
	PrivateKey string `json:"private_key,omitempty"`
	Passphrase string `json:"passphrase,omitempty"`
}

// GitCredential 是**对外可见**的元数据。字段里不能出现 secret / key 这类会被
// 响应清洗器误伤的命名；SSH 指纹是公开信息，用 `ssh_fingerprint` 表达。
type GitCredential struct {
	ID             string   `json:"id"`
	Label          string   `json:"label"`
	Kind           string   `json:"kind"`
	Host           string   `json:"host"`
	Username       string   `json:"username"`
	Status         string   `json:"status"`
	ProjectIDs     []string `json:"project_ids"`
	SSHFingerprint string   `json:"ssh_fingerprint,omitempty"`
	CreatedAt      string   `json:"created_at,omitempty"`
	UpdatedAt      string   `json:"updated_at,omitempty"`
	RotatedAt      string   `json:"rotated_at,omitempty"`
	LastUsedAt     string   `json:"last_used_at,omitempty"`
}

type gitCredentialRow struct {
	GitCredential
	SecretCipher string
	SSHHostKey   string
}

// gitCredentialDB 是 handler 需要的最小 DB 面。生产实现是 *db.DBManager；
// 单测用窄替身即可覆盖"越权 404 / 不回密钥 / 绑定过滤"这些分支。
type gitCredentialDB interface {
	FetchOne(ctx context.Context, sql string, args ...interface{}) (map[string]interface{}, error)
	FetchAll(ctx context.Context, sql string, args ...interface{}) ([]map[string]interface{}, error)
	Execute(ctx context.Context, sql string, args ...interface{}) (int64, error)
}

type GitCredentialHandler struct {
	store gitCredentialDB
	enc   *settings.Store
	// scanHostKey 可替换，单测不依赖外网/ssh-keyscan。
	scanHostKey func(ctx context.Context, host string) (knownHosts, fingerprint string, err error)
}

func NewGitCredentialHandler(appSecret string) *GitCredentialHandler {
	return &GitCredentialHandler{
		store:       db.GlobalDBManager,
		enc:         settings.New(db.Pool, appSecret),
		scanHostKey: scanGitHostKey,
	}
}

func (h *GitCredentialHandler) RegisterRoutes(mux *http.ServeMux, authMW, rlMW routeMiddleware) {
	// 用户级路径：越权靠 SQL 的 tenant_id + user_id 条件挡住，不用 admin 中间件。
	mux.Handle("GET /v1/git/credentials", authMW(rlMW(http.HandlerFunc(h.List))))
	mux.Handle("POST /v1/git/credentials", authMW(rlMW(http.HandlerFunc(h.Create))))
	mux.Handle("PATCH /v1/git/credentials/{id}", authMW(rlMW(http.HandlerFunc(h.Update))))
	mux.Handle("POST /v1/git/credentials/{id}/rotate", authMW(rlMW(http.HandlerFunc(h.Rotate))))
	mux.Handle("DELETE /v1/git/credentials/{id}", authMW(rlMW(http.HandlerFunc(h.Delete))))
	mux.Handle("GET /v1/git/credentials/available", authMW(rlMW(http.HandlerFunc(h.Available))))
}

// ── HTTP handlers ──

func (h *GitCredentialHandler) List(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	rows, err := h.list(r.Context(), smTenantID(claims), claims.UserID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "list git credentials failed")
		return
	}
	OK(w, map[string]interface{}{"credentials": rows})
}

func (h *GitCredentialHandler) Available(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	host := strings.ToLower(strings.TrimSpace(r.URL.Query().Get("host")))
	projectID := strings.TrimSpace(r.URL.Query().Get("project_id"))
	rows, err := h.listAvailable(r.Context(), smTenantID(claims), claims.UserID, host, projectID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "list available git credentials failed")
		return
	}
	OK(w, map[string]interface{}{"credentials": rows})
}

type gitCredentialCreateRequest struct {
	Label      string   `json:"label"`
	Kind       string   `json:"kind"`
	Host       string   `json:"host"`
	Username   string   `json:"username"`
	Token      string   `json:"token"`
	Password   string   `json:"password"`
	PrivateKey string   `json:"private_key"`
	Passphrase string   `json:"passphrase"`
	ProjectIDs []string `json:"project_ids"`
}

func (h *GitCredentialHandler) Create(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if rejectAPIKeyManagement(w, claims) {
		return
	}
	var body gitCredentialCreateRequest
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	tenant := smTenantID(claims)
	meta, secret, hostKey, err := h.validateCreate(r.Context(), tenant, claims.UserID, body)
	if err != nil {
		BadRequest(w, err.Error())
		return
	}
	count, err := h.count(r.Context(), tenant, claims.UserID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "count git credentials failed")
		return
	}
	if count >= gitCredentialMaxPerUser {
		BadRequest(w, fmt.Sprintf("too many git credentials (limit %d)", gitCredentialMaxPerUser))
		return
	}

	credID, err := id.UUID()
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "generate credential id failed")
		return
	}
	cipher, err := h.seal(secret)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "encrypt credential failed")
		return
	}
	now := time.Now().UTC()
	if _, err := h.store.Execute(r.Context(),
		`INSERT INTO user_git_credentials
		   (id, tenant_id, user_id, label, kind, host, username, secret_cipher,
		    ssh_fingerprint, ssh_host_key, status, created_at, updated_at)
		 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'active',$11,$12)`,
		credID, tenant, claims.UserID, meta.Label, meta.Kind, meta.Host, meta.Username,
		cipher, meta.SSHFingerprint, hostKey, now, now); err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "create git credential failed")
		return
	}
	if err := h.replaceBindings(r.Context(), tenant, credID, body.ProjectIDs); err != nil {
		// 补偿：绑定失败时不要把半成品留在列表里。
		_, _ = h.store.Execute(r.Context(),
			`DELETE FROM user_git_credentials WHERE id=$1 AND tenant_id=$2 AND user_id=$3`,
			credID, tenant, claims.UserID)
		logAndRespond(w, err, http.StatusInternalServerError, "bind git credential projects failed")
		return
	}

	auditGitCredential(r, claims, tenant, "git.credential.create", credID,
		meta.Kind, meta.Host, body.ProjectIDs)
	meta.ID = credID
	meta.Status = "active"
	meta.CreatedAt = now.Format(time.RFC3339)
	meta.UpdatedAt = meta.CreatedAt
	meta.ProjectIDs = normalizeProjectIDs(body.ProjectIDs)
	Created(w, meta)
}

type gitCredentialPatchRequest struct {
	Label      *string   `json:"label"`
	ProjectIDs *[]string `json:"project_ids"`
}

func (h *GitCredentialHandler) Update(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if rejectAPIKeyManagement(w, claims) {
		return
	}
	credID := strings.TrimSpace(r.PathValue("id"))
	if credID == "" {
		BadRequest(w, "credential id is required")
		return
	}
	var body gitCredentialPatchRequest
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	tenant := smTenantID(claims)
	row, err := h.loadRow(r.Context(), tenant, claims.UserID, credID, false)
	if err != nil {
		h.respondLoadErr(w, err)
		return
	}
	if body.Label != nil {
		label, err := normalizeGitCredentialLabel(*body.Label)
		if err != nil {
			BadRequest(w, err.Error())
			return
		}
		if _, err := h.store.Execute(r.Context(),
			`UPDATE user_git_credentials SET label=$1, updated_at=now()
			  WHERE id=$2 AND tenant_id=$3 AND user_id=$4`,
			label, credID, tenant, claims.UserID); err != nil {
			logAndRespond(w, err, http.StatusInternalServerError, "update git credential failed")
			return
		}
		row.Label = label
	}
	if body.ProjectIDs != nil {
		if err := h.replaceBindings(r.Context(), tenant, credID, *body.ProjectIDs); err != nil {
			logAndRespond(w, err, http.StatusInternalServerError, "bind git credential projects failed")
			return
		}
		row.ProjectIDs = normalizeProjectIDs(*body.ProjectIDs)
	}
	auditGitCredential(r, claims, tenant, "git.credential.update", credID,
		row.Kind, row.Host, row.ProjectIDs)
	row.UpdatedAt = time.Now().UTC().Format(time.RFC3339)
	OK(w, row.GitCredential)
}

type gitCredentialRotateRequest struct {
	Token      string `json:"token"`
	Password   string `json:"password"`
	PrivateKey string `json:"private_key"`
	Passphrase string `json:"passphrase"`
}

func (h *GitCredentialHandler) Rotate(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if rejectAPIKeyManagement(w, claims) {
		return
	}
	credID := strings.TrimSpace(r.PathValue("id"))
	if credID == "" {
		BadRequest(w, "credential id is required")
		return
	}
	var body gitCredentialRotateRequest
	if err := DecodeJSON(w, r, &body); err != nil {
		BadRequest(w, ErrInvalidReq)
		return
	}
	tenant := smTenantID(claims)
	row, err := h.loadRow(r.Context(), tenant, claims.UserID, credID, false)
	if err != nil {
		h.respondLoadErr(w, err)
		return
	}
	secret, fingerprint, hostKey, err := h.buildSecret(r.Context(), row.Kind, row.Host, gitCredentialCreateRequest{
		Token: body.Token, Password: body.Password, PrivateKey: body.PrivateKey, Passphrase: body.Passphrase,
	})
	if err != nil {
		BadRequest(w, err.Error())
		return
	}
	cipher, err := h.seal(secret)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "encrypt credential failed")
		return
	}
	if _, err := h.store.Execute(r.Context(),
		`UPDATE user_git_credentials
		    SET secret_cipher=$1, ssh_fingerprint=$2, ssh_host_key=$3,
		        rotated_at=now(), updated_at=now()
		  WHERE id=$4 AND tenant_id=$5 AND user_id=$6`,
		cipher, fingerprint, hostKey, credID, tenant, claims.UserID); err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "rotate git credential failed")
		return
	}
	auditGitCredential(r, claims, tenant, "git.credential.rotate", credID, row.Kind, row.Host, row.ProjectIDs)
	OK(w, map[string]interface{}{"id": credID, "rotated": true, "ssh_fingerprint": fingerprint})
}

func (h *GitCredentialHandler) Delete(w http.ResponseWriter, r *http.Request) {
	claims := auth.GetClaims(r.Context())
	if claims == nil {
		Unauthorized(w, ErrAuthRequired)
		return
	}
	if rejectAPIKeyManagement(w, claims) {
		return
	}
	credID := strings.TrimSpace(r.PathValue("id"))
	if credID == "" {
		BadRequest(w, "credential id is required")
		return
	}
	tenant := smTenantID(claims)
	row, err := h.loadRow(r.Context(), tenant, claims.UserID, credID, false)
	if err != nil {
		h.respondLoadErr(w, err)
		return
	}
	affected, err := h.store.Execute(r.Context(),
		`DELETE FROM user_git_credentials WHERE id=$1 AND tenant_id=$2 AND user_id=$3`,
		credID, tenant, claims.UserID)
	if err != nil {
		logAndRespond(w, err, http.StatusInternalServerError, "delete git credential failed")
		return
	}
	if affected == 0 {
		NotFound(w, "credential not found")
		return
	}
	auditGitCredential(r, claims, tenant, "git.credential.delete", credID, row.Kind, row.Host, row.ProjectIDs)
	NoContent(w)
}

// ── 校验 / 加密 ──

func (h *GitCredentialHandler) validateCreate(
	ctx context.Context, tenant int16, userID string, body gitCredentialCreateRequest,
) (GitCredential, gitCredentialSecret, string, error) {
	label, err := normalizeGitCredentialLabel(body.Label)
	if err != nil {
		return GitCredential{}, gitCredentialSecret{}, "", err
	}
	kind := strings.TrimSpace(body.Kind)
	if kind != gitCredentialKindHTTPSToken && kind != gitCredentialKindHTTPSBasic && kind != gitCredentialKindSSHKey {
		return GitCredential{}, gitCredentialSecret{}, "", fmt.Errorf("unsupported credential kind %q", body.Kind)
	}
	host, err := normalizeGitHost(body.Host)
	if err != nil {
		return GitCredential{}, gitCredentialSecret{}, "", err
	}
	username := strings.TrimSpace(body.Username)
	if utf8.RuneCountInString(username) > gitCredentialUsernameMax {
		return GitCredential{}, gitCredentialSecret{}, "", fmt.Errorf("username is too long")
	}
	if kind == gitCredentialKindHTTPSBasic && username == "" {
		return GitCredential{}, gitCredentialSecret{}, "", fmt.Errorf("username is required for basic auth")
	}
	if kind == gitCredentialKindSSHKey && username == "" {
		username = "git"
	}
	if kind == gitCredentialKindHTTPSToken && username == "" {
		// token 认证的用户名按托管方给默认值：GitHub 认任意非空（惯用
		// x-access-token），GitLab 认 oauth2。避免 askpass 先问用户名时拿到空串。
		if strings.Contains(host, "gitlab") {
			username = "oauth2"
		} else {
			username = "x-access-token"
		}
	}

	secret, fingerprint, hostKey, err := h.buildSecret(ctx, kind, host, body)
	if err != nil {
		return GitCredential{}, gitCredentialSecret{}, "", err
	}
	if err := h.validateProjects(ctx, tenant, userID, body.ProjectIDs); err != nil {
		return GitCredential{}, gitCredentialSecret{}, "", err
	}
	return GitCredential{
		Label:          label,
		Kind:           kind,
		Host:           host,
		Username:       username,
		SSHFingerprint: fingerprint,
	}, secret, hostKey, nil
}

// buildSecret 校验并返回 (secret, ssh指纹, ssh host key)。
func (h *GitCredentialHandler) buildSecret(
	ctx context.Context, kind, host string, body gitCredentialCreateRequest,
) (gitCredentialSecret, string, string, error) {
	switch kind {
	case gitCredentialKindHTTPSToken:
		token := strings.TrimSpace(body.Token)
		if token == "" {
			return gitCredentialSecret{}, "", "", fmt.Errorf("token is required")
		}
		if len(token) > gitCredentialSecretMax {
			return gitCredentialSecret{}, "", "", fmt.Errorf("token is too long")
		}
		return gitCredentialSecret{Token: token}, "", "", nil
	case gitCredentialKindHTTPSBasic:
		password := body.Password
		if password == "" {
			return gitCredentialSecret{}, "", "", fmt.Errorf("password is required")
		}
		if len(password) > gitCredentialSecretMax {
			return gitCredentialSecret{}, "", "", fmt.Errorf("password is too long")
		}
		return gitCredentialSecret{Password: password}, "", "", nil
	case gitCredentialKindSSHKey:
		key := strings.TrimSpace(body.PrivateKey)
		if key == "" {
			return gitCredentialSecret{}, "", "", fmt.Errorf("private key is required")
		}
		if len(key) > gitCredentialSecretMax {
			return gitCredentialSecret{}, "", "", fmt.Errorf("private key is too long")
		}
		signer, err := parseSSHPrivateKey([]byte(body.PrivateKey), body.Passphrase)
		if err != nil {
			return gitCredentialSecret{}, "", "", fmt.Errorf("invalid SSH private key: %w", err)
		}
		fingerprint := ssh.FingerprintSHA256(signer.PublicKey())
		hostKey, _, err := h.scanHostKey(ctx, host)
		if err != nil {
			return gitCredentialSecret{}, "", "", fmt.Errorf("cannot pin SSH host key for %s: %w", host, err)
		}
		return gitCredentialSecret{
			PrivateKey: body.PrivateKey,
			Passphrase: body.Passphrase,
		}, fingerprint, hostKey, nil
	default:
		return gitCredentialSecret{}, "", "", fmt.Errorf("unsupported credential kind %q", kind)
	}
}

func parseSSHPrivateKey(raw []byte, passphrase string) (ssh.Signer, error) {
	if passphrase != "" {
		return ssh.ParsePrivateKeyWithPassphrase(raw, []byte(passphrase))
	}
	return ssh.ParsePrivateKey(raw)
}

func (h *GitCredentialHandler) seal(secret gitCredentialSecret) (string, error) {
	raw, err := json.Marshal(secret)
	if err != nil {
		return "", err
	}
	return h.enc.EncryptString(string(raw))
}

func (h *GitCredentialHandler) open(cipher string) (gitCredentialSecret, error) {
	plain, err := h.enc.DecryptString(cipher)
	if err != nil {
		return gitCredentialSecret{}, err
	}
	var secret gitCredentialSecret
	if err := json.Unmarshal([]byte(plain), &secret); err != nil {
		return gitCredentialSecret{}, err
	}
	return secret, nil
}

// ── 查询 ──

// meta 选择**不读 secret_cipher**：列表与详情从查询层就不该拿到密文。
const gitCredentialMetaSelect = `SELECT c.id, c.label, c.kind, c.host, c.username, c.status,
       c.ssh_fingerprint, c.created_at, c.updated_at, c.rotated_at, c.last_used_at,
       COALESCE(array_agg(p.project_id) FILTER (WHERE p.project_id IS NOT NULL), '{}') AS project_ids
  FROM user_git_credentials c
  LEFT JOIN user_git_credential_projects p ON p.credential_id = c.id`

// secret 选择只给 push/rotate 的内部路径用。
const gitCredentialSecretSelect = `SELECT c.id, c.label, c.kind, c.host, c.username, c.status,
       c.ssh_fingerprint, c.created_at, c.updated_at, c.rotated_at, c.last_used_at,
       c.secret_cipher, c.ssh_host_key,
       COALESCE(array_agg(p.project_id) FILTER (WHERE p.project_id IS NOT NULL), '{}') AS project_ids
  FROM user_git_credentials c
  LEFT JOIN user_git_credential_projects p ON p.credential_id = c.id`

func (h *GitCredentialHandler) list(ctx context.Context, tenant int16, userID string) ([]GitCredential, error) {
	rows, err := h.store.FetchAll(ctx,
		gitCredentialMetaSelect+` WHERE c.tenant_id=$1 AND c.user_id=$2
		 GROUP BY c.id ORDER BY c.created_at DESC`, tenant, userID)
	if err != nil {
		return nil, err
	}
	return mapCredentialRows(rows), nil
}

func (h *GitCredentialHandler) listAvailable(
	ctx context.Context, tenant int16, userID, host, projectID string,
) ([]GitCredential, error) {
	args := []interface{}{tenant, userID}
	where := ` WHERE c.tenant_id=$1 AND c.user_id=$2 AND c.status='active'`
	if host != "" {
		args = append(args, host)
		where += fmt.Sprintf(" AND c.host=$%d", len(args))
	}
	if projectID != "" {
		args = append(args, projectID)
		// 绑定为空 = 通用；绑定非空时必须命中当前项目。
		where += fmt.Sprintf(` AND (NOT EXISTS (SELECT 1 FROM user_git_credential_projects b WHERE b.credential_id=c.id)
		      OR EXISTS (SELECT 1 FROM user_git_credential_projects b WHERE b.credential_id=c.id AND b.project_id=$%d))`, len(args))
	}
	rows, err := h.store.FetchAll(ctx,
		gitCredentialMetaSelect+where+` GROUP BY c.id ORDER BY c.label, c.id`, args...)
	if err != nil {
		return nil, err
	}
	return mapCredentialRows(rows), nil
}

func (h *GitCredentialHandler) count(ctx context.Context, tenant int16, userID string) (int, error) {
	row, err := h.store.FetchOne(ctx,
		`SELECT COUNT(*) AS n FROM user_git_credentials WHERE tenant_id=$1 AND user_id=$2`,
		tenant, userID)
	if err != nil {
		return 0, err
	}
	return int(asInt64(row["n"])), nil
}

// loadRow 读取一条凭据（含密文）。`withSecret` 只影响调用方是否使用密文；
// 这里始终不把密文放进返回给 HTTP 的结构体。
func (h *GitCredentialHandler) loadRow(
	ctx context.Context, tenant int16, userID, credID string, withSecret bool,
) (gitCredentialRow, error) {
	query := gitCredentialMetaSelect
	if withSecret {
		query = gitCredentialSecretSelect
	}
	row, err := h.store.FetchOne(ctx,
		query+` WHERE c.id=$1 AND c.tenant_id=$2 AND c.user_id=$3 GROUP BY c.id`,
		credID, tenant, userID)
	if err != nil {
		return gitCredentialRow{}, err
	}
	if row == nil {
		return gitCredentialRow{}, errGitCredentialNotFound
	}
	out := mapCredentialRow(row)
	out.SecretCipher = stringOf(row["secret_cipher"])
	out.SSHHostKey = stringOf(row["ssh_host_key"])
	if !withSecret {
		out.SecretCipher = ""
		out.SSHHostKey = ""
	}
	return out, nil
}

var (
	errGitCredentialNotFound         = errors.New("credential not found")
	errGitCredentialProjectForbidden = errors.New("credential is not bound to this project")
	errGitCredentialHostMismatch     = errors.New("credential host does not match the remote")
	errGitCredentialKindUnsupported  = errors.New("credential type does not match the remote protocol")
)

func (h *GitCredentialHandler) respondLoadErr(w http.ResponseWriter, err error) {
	if errors.Is(err, errGitCredentialNotFound) {
		NotFound(w, "credential not found")
		return
	}
	logAndRespond(w, err, http.StatusInternalServerError, "load git credential failed")
}

func mapCredentialRows(rows []map[string]interface{}) []GitCredential {
	out := make([]GitCredential, 0, len(rows))
	for _, row := range rows {
		out = append(out, mapCredentialRow(row).GitCredential)
	}
	return out
}

func mapCredentialRow(row map[string]interface{}) gitCredentialRow {
	return gitCredentialRow{
		GitCredential: GitCredential{
			ID:             stringOf(row["id"]),
			Label:          stringOf(row["label"]),
			Kind:           stringOf(row["kind"]),
			Host:           stringOf(row["host"]),
			Username:       stringOf(row["username"]),
			Status:         stringOf(row["status"]),
			ProjectIDs:     stringSliceOf(row["project_ids"]),
			SSHFingerprint: stringOf(row["ssh_fingerprint"]),
			CreatedAt:      timeString(row["created_at"]),
			UpdatedAt:      timeString(row["updated_at"]),
			RotatedAt:      timeString(row["rotated_at"]),
			LastUsedAt:     timeString(row["last_used_at"]),
		},
	}
}

// ── 绑定 / 项目校验 ──

func (h *GitCredentialHandler) replaceBindings(
	ctx context.Context, tenant int16, credID string, projectIDs []string,
) error {
	ids := normalizeProjectIDs(projectIDs)
	if _, err := h.store.Execute(ctx,
		`DELETE FROM user_git_credential_projects WHERE credential_id=$1 AND tenant_id=$2`,
		credID, tenant); err != nil {
		return err
	}
	for _, projectID := range ids {
		if _, err := h.store.Execute(ctx,
			`INSERT INTO user_git_credential_projects (credential_id, tenant_id, project_id)
			 VALUES ($1,$2,$3) ON CONFLICT DO NOTHING`,
			credID, tenant, projectID); err != nil {
			return err
		}
	}
	return nil
}

func (h *GitCredentialHandler) validateProjects(
	ctx context.Context, tenant int16, userID string, projectIDs []string,
) error {
	for _, projectID := range normalizeProjectIDs(projectIDs) {
		row, err := h.store.FetchOne(ctx,
			`SELECT 1 AS ok FROM session_map_workspaces
			  WHERE id=$1 AND tenant_id=$2 AND user_id=$3`, projectID, tenant, userID)
		if err != nil {
			return err
		}
		if row == nil {
			return fmt.Errorf("project %s does not belong to the current user", projectID)
		}
	}
	return nil
}

func normalizeProjectIDs(ids []string) []string {
	seen := make(map[string]bool, len(ids))
	out := make([]string, 0, len(ids))
	for _, raw := range ids {
		v := strings.TrimSpace(raw)
		if v == "" || seen[v] {
			continue
		}
		seen[v] = true
		out = append(out, v)
	}
	return out
}

func normalizeGitCredentialLabel(raw string) (string, error) {
	label := strings.TrimSpace(raw)
	if label == "" {
		return "", fmt.Errorf("label is required")
	}
	if utf8.RuneCountInString(label) > gitCredentialLabelMax {
		return "", fmt.Errorf("label is too long (max %d)", gitCredentialLabelMax)
	}
	return label, nil
}

// normalizeGitHost 只接受 host / host:port，不接受完整 URL。
//
// 让客户端传完整 URL 会把路径、userinfo 一起带进来；这里只留主机部分，push 时
// 再与 `git remote get-url --push` 解析出的 host 做严格比较。
func normalizeGitHost(raw string) (string, error) {
	host := strings.ToLower(strings.TrimSpace(raw))
	if host == "" {
		return "", fmt.Errorf("host is required")
	}
	if strings.HasPrefix(host, "-") || strings.ContainsAny(host, "/\\@?# \t\r\n") {
		return "", fmt.Errorf("host must be a hostname or host:port, not a URL or option")
	}
	if strings.ContainsRune(host, '\x00') || utf8.RuneCountInString(host) > gitCredentialHostMax {
		return "", fmt.Errorf("invalid host")
	}
	// 端口部分必须是数字（如果存在）；IPv6 字面量本版不承诺。
	if strings.Count(host, ":") > 1 {
		return "", fmt.Errorf("invalid host")
	}
	if h, port, err := net.SplitHostPort(host); err == nil {
		if h == "" {
			return "", fmt.Errorf("invalid host")
		}
		if _, err := strconv.Atoi(port); err != nil {
			return "", fmt.Errorf("invalid host port")
		}
		return host, nil
	}
	return host, nil
}

// ── SSH host key pinning ──

var scanGitHostKey = func(ctx context.Context, host string) (knownHosts, fingerprint string, err error) {
	ctx, cancel := context.WithTimeout(ctx, gitCredentialScanTimeout)
	defer cancel()
	args := []string{"-T", "8", "-t", "ed25519,rsa"}
	if h, port, splitErr := net.SplitHostPort(host); splitErr == nil {
		args = append(args, "-p", port)
		host = h
	}
	args = append(args, host)
	cmd := exec.CommandContext(ctx, "ssh-keyscan", args...)
	out, err := cmd.Output()
	if err != nil {
		return "", "", err
	}
	for _, line := range strings.Split(string(out), "\n") {
		line = strings.TrimSpace(line)
		if line == "" || strings.HasPrefix(line, "#") {
			continue
		}
		pub, _, _, _, parseErr := ssh.ParseAuthorizedKey([]byte(line))
		if parseErr != nil {
			continue
		}
		return line, ssh.FingerprintSHA256(pub), nil
	}
	return "", "", fmt.Errorf("no host key returned")
}

// ── 小工具 ──

func auditGitCredential(
	r *http.Request, claims *auth.Claims, tenant int16, action, credID, kind, host string, projects []string,
) {
	if claims == nil {
		return
	}
	// detail/meta 只放可公开的定位信息；密钥、密文、passphrase 一律不进来。
	db.AuditLog(r.Context(), claims.UserID, tenant, action, "user_git_credentials:"+credID,
		"kind="+kind+" host="+host, remoteIP(r), map[string]interface{}{
			"credential_id": credID,
			"kind":          kind,
			"host":          host,
			"projects":      projects,
		})
}

func stringSliceOf(value interface{}) []string {
	switch v := value.(type) {
	case []string:
		return v
	case []interface{}:
		out := make([]string, 0, len(v))
		for _, item := range v {
			if s, ok := item.(string); ok && s != "" {
				out = append(out, s)
			}
		}
		return out
	case string:
		// PostgreSQL array 在个别驱动下会以 `{a,b}` 形式返回。
		v = strings.Trim(strings.TrimSpace(v), "{}")
		if v == "" {
			return nil
		}
		return strings.Split(v, ",")
	default:
		return nil
	}
}

func timeString(value interface{}) string {
	switch v := value.(type) {
	case time.Time:
		return v.UTC().Format(time.RFC3339)
	case *time.Time:
		if v != nil {
			return v.UTC().Format(time.RFC3339)
		}
	case string:
		return v
	}
	return ""
}
