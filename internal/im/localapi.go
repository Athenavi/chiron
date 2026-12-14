package im

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
)

// LocalAPI 是 Bot Runtime 访问 Chiron 业务 API 的唯一入口。
//
// 它**不直连数据库、不直接调用 SubmitHandler**：每个动作都走网关自己的
// http.Handler（进程内，不经过网络），因此鉴权、限流、日费用熔断、会话 run 锁、
// 并发闸门与普通客户端完全一致。JWT 只存在内存里，不落盘、不进日志。
type LocalAPI struct {
	handler http.Handler
	auth    *auth.Authenticator
	userID  string
	email   string
	role    string
	tenant  int16
}

func NewLocalAPI(handler http.Handler, authenticator *auth.Authenticator, userID, email, role string, tenant int16) *LocalAPI {
	if role == "" {
		role = "user"
	}
	return &LocalAPI{
		handler: handler,
		auth:    authenticator,
		userID:  userID,
		email:   email,
		role:    role,
		tenant:  tenant,
	}
}

// APIError 保留状态码与后端 code，供 Runtime 决定"重试 / 提示用户 / 停止"。
type APIError struct {
	Status     int
	Code       string
	Message    string
	RetryAfter int
}

func (e *APIError) Error() string {
	if e.Code != "" {
		return fmt.Sprintf("%s (%s)", e.Message, e.Code)
	}
	return e.Message
}

type apiEnvelope struct {
	Success bool            `json:"success"`
	Data    json.RawMessage `json:"data"`
	Error   string          `json:"error"`
	Code    string          `json:"code"`
	Retry   int             `json:"retry_after_seconds"`
}

func (a *LocalAPI) CreateSession(ctx context.Context, title string) (string, error) {
	var out struct {
		ID string `json:"id"`
	}
	if err := a.do(ctx, http.MethodPost, "/v1/conversations", map[string]any{"title": title}, &out); err != nil {
		return "", err
	}
	if out.ID == "" {
		return "", fmt.Errorf("im: create conversation returned empty id")
	}
	return out.ID, nil
}

func (a *LocalAPI) BindProject(ctx context.Context, projectID, sessionID string) error {
	if strings.TrimSpace(projectID) == "" {
		return nil
	}
	return a.do(ctx, http.MethodPut,
		"/v1/session-map/projects/"+urlPath(projectID)+"/sessions/"+urlPath(sessionID), nil, nil)
}

func (a *LocalAPI) Submit(ctx context.Context, sessionID, text string, llmConfig map[string]any, workbenchCtx map[string]any, attachments []map[string]any) error {
	body := map[string]any{
		"content":    text,
		"session_id": sessionID,
		"llm_config": llmConfig,
	}
	if len(workbenchCtx) > 0 {
		body["context"] = workbenchCtx
	}
	if len(attachments) > 0 {
		body["attachments"] = attachments
	}
	return a.do(ctx, http.MethodPost, "/v1/agent/submit", body, nil)
}

func (a *LocalAPI) Approval(ctx context.Context, sessionID, toolCallID string, approved bool, reason string) error {
	body := map[string]any{
		"session_id":   sessionID,
		"tool_call_id": toolCallID,
		"approved":     approved,
	}
	if reason != "" {
		body["reason"] = reason
	}
	return a.do(ctx, http.MethodPost, "/v1/agent/approval", body, nil)
}

func (a *LocalAPI) Answer(ctx context.Context, sessionID, toolCallID, answer string) error {
	return a.do(ctx, http.MethodPost, "/v1/agent/answer", map[string]any{
		"session_id":   sessionID,
		"tool_call_id": toolCallID,
		"answer":       answer,
	}, nil)
}

func (a *LocalAPI) Interrupt(ctx context.Context, sessionID string) error {
	return a.do(ctx, http.MethodPost, "/v1/agent/interrupt", map[string]any{
		"session_id": sessionID,
	}, nil)
}

func (a *LocalAPI) Steer(ctx context.Context, sessionID, text string) error {
	return a.do(ctx, http.MethodPost, "/v1/agent/steer", map[string]any{
		"session_id": sessionID,
		"text":       text,
	}, nil)
}

func (a *LocalAPI) do(ctx context.Context, method, path string, body any, out any) error {
	if a.handler == nil || a.auth == nil {
		return fmt.Errorf("im: local API is not configured")
	}
	token, err := a.auth.GenerateToken(a.userID, a.email, a.role, a.tenant, auth.RolePermissions[a.role])
	if err != nil {
		return fmt.Errorf("im: generate token: %w", err)
	}
	var reader io.Reader
	if body != nil {
		raw, err := json.Marshal(body)
		if err != nil {
			return err
		}
		reader = bytes.NewReader(raw)
	}
	req, err := http.NewRequestWithContext(ctx, method, "http://chiron.local"+path, reader)
	if err != nil {
		return err
	}
	req.RemoteAddr = "127.0.0.1:0"
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("X-Chiron-IM", "1")
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	rec := newCapture()
	a.handler.ServeHTTP(rec, req)
	status := rec.statusCode()
	payload := rec.body.Bytes()
	if status >= http.StatusBadRequest {
		var env apiEnvelope
		_ = json.Unmarshal(payload, &env)
		msg := strings.TrimSpace(env.Error)
		if msg == "" {
			msg = strings.TrimSpace(string(payload))
		}
		if msg == "" {
			msg = http.StatusText(status)
		}
		return &APIError{Status: status, Code: env.Code, Message: msg, RetryAfter: env.Retry}
	}
	if out == nil || len(payload) == 0 {
		return nil
	}
	var env apiEnvelope
	if err := json.Unmarshal(payload, &env); err != nil {
		return nil // 少数端点返回裸对象；调用方不需要时无需失败
	}
	if len(env.Data) == 0 || string(env.Data) == "null" {
		return nil
	}
	return json.Unmarshal(env.Data, out)
}

type captureWriter struct {
	header http.Header
	body   bytes.Buffer
	code   int
}

func newCapture() *captureWriter {
	return &captureWriter{header: make(http.Header)}
}

func (c *captureWriter) Header() http.Header { return c.header }

func (c *captureWriter) WriteHeader(status int) {
	if c.code == 0 {
		c.code = status
	}
}

func (c *captureWriter) Write(p []byte) (int, error) {
	if c.code == 0 {
		c.code = http.StatusOK
	}
	return c.body.Write(p)
}

func (c *captureWriter) Flush() {}

func (c *captureWriter) statusCode() int {
	if c.code == 0 {
		return http.StatusOK
	}
	return c.code
}

func urlPath(v string) string {
	return strings.ReplaceAll(strings.ReplaceAll(v, "%", "%25"), "/", "%2F")
}

// 编译期确认：APIError 属于普通 error。
var _ error = (*APIError)(nil)

// 保持 time 在文件内被使用（重试提示由调用方读取 RetryAfter）。
var _ = time.Second
