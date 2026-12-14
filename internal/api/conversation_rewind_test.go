package api

import (
	"errors"
	"net/http"
	"net/http/httptest"
	"strconv"
	"strings"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
)

// TestRewindRejectsInvalidKeep 钉住「参数错误必须是 400」。
//
// 这一层刻意放在查库之前：keep 是非正数时连会话都不用查，越早拒绝越好。
// 反过来，如果它落到存储层的 errors.New 里，用户参数写错会收到 500 ——
// 客户端会把 500 当成服务端故障去重试，而重试永远不会成功。
func TestRewindRejectsInvalidKeep(t *testing.T) {
	for _, keep := range []int{0, -1, -100} {
		rec := httptest.NewRecorder()
		req := httptest.NewRequest(http.MethodPost, "/v1/conversations/s1/rewind",
			strings.NewReader(`{"keep":`+strconv.Itoa(keep)+`}`))
		req.SetPathValue("id", "s1")
		req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1"}))

		// sessionMgr 故意留空：参数校验必须在触碰它之前返回，否则这里会 panic。
		h := &ConversationHandler{}
		h.Rewind(rec, req)

		if rec.Code != http.StatusBadRequest {
			t.Fatalf("keep=%d: status = %d, want 400 (body=%s)", keep, rec.Code, rec.Body.String())
		}
	}
}

// TestRewindRequiresAuth 钉住「没有鉴权上下文就不往下走」。
func TestRewindRequiresAuth(t *testing.T) {
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPost, "/v1/conversations/s1/rewind",
		strings.NewReader(`{"keep":3}`))
	req.SetPathValue("id", "s1")

	h := &ConversationHandler{}
	h.Rewind(rec, req)

	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("status = %d, want 401 (body=%s)", rec.Code, rec.Body.String())
	}
}

// TestRewindRequiresID 钉住「缺路径参数直接 400」。
func TestRewindRequiresID(t *testing.T) {
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPost, "/v1/conversations//rewind",
		strings.NewReader(`{"keep":3}`))
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1"}))

	h := &ConversationHandler{}
	h.Rewind(rec, req)

	if rec.Code != http.StatusBadRequest {
		t.Fatalf("status = %d, want 400 (body=%s)", rec.Code, rec.Body.String())
	}
}

// TestRewindRejectsMalformedBody 钉住「坏 JSON 是 400 而不是 500」。
func TestRewindRejectsMalformedBody(t *testing.T) {
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPost, "/v1/conversations/s1/rewind",
		strings.NewReader(`{"keep":`))
	req.SetPathValue("id", "s1")
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1"}))

	h := &ConversationHandler{}
	h.Rewind(rec, req)

	if rec.Code != http.StatusBadRequest {
		t.Fatalf("status = %d, want 400 (body=%s)", rec.Code, rec.Body.String())
	}
}

// TestRestoreCheckpointForRewindNeedsEngine 钉住「没有引擎就不能回滚工作区」。
//
// 这一条比看起来重要：回滚由 Python 引擎执行，引擎不在时若继续往下走，就会
// 出现「对话被截断了、代码却没回去」—— 用户丢掉历史又留在脏工作区上。
func TestRestoreCheckpointForRewindNeedsEngine(t *testing.T) {
	rec := httptest.NewRecorder()
	req := httptest.NewRequest(http.MethodPost, "/v1/conversations/s1/rewind", nil)
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1"}))

	applied, err := restoreCheckpointForRewind(req, rec, nil, auth.GetClaims(req.Context()), "cp1", rewindRequest{})
	if applied {
		t.Fatal("applied must be false when the engine is unavailable")
	}
	if !errors.Is(err, errRewindRestoreFailed) {
		t.Fatalf("err = %v, want errRewindRestoreFailed", err)
	}
	if rec.Code != http.StatusServiceUnavailable {
		t.Fatalf("status = %d, want 503", rec.Code)
	}
}

// TestCaptureResponseBuffers 钉住缓冲写入器的基本行为 ——
// 它是「回滚失败时原样转发原因」的唯一载体，写坏会让用户只能看到空响应。
func TestCaptureResponseBuffers(t *testing.T) {
	c := &captureResponse{header: http.Header{}}
	c.Header().Set("Content-Type", "application/json")
	c.WriteHeader(http.StatusConflict)
	if _, err := c.Write([]byte(`{"success":false}`)); err != nil {
		t.Fatalf("write: %v", err)
	}
	if c.status != http.StatusConflict {
		t.Fatalf("status = %d, want 409", c.status)
	}
	if got := c.body.String(); got != `{"success":false}` {
		t.Fatalf("body = %q", got)
	}
	if got := c.Header().Get("Content-Type"); got != "application/json" {
		t.Fatalf("header = %q", got)
	}
}
