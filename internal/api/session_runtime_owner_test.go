package api

import (
	"errors"
	"fmt"
	"net/http"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/model"
	"github.com/JulyZ0/chiron-desktop/internal/session"
)

// 会话归属判定的三条分支必须彼此独立 —— 尤其是"查询失败"绝不能滑向放行。
func TestSessionOwnershipVerdict(t *testing.T) {
	const me = "user-a"
	own := &model.Session{ID: "s1", UserID: me}
	other := &model.Session{ID: "s2", UserID: "user-b"}

	cases := []struct {
		name   string
		s      *model.Session
		err    error
		status int
	}{
		{"本人会话放行", own, nil, 0},
		{"他人会话 403", other, nil, http.StatusForbidden},
		{"新会话放行", nil, fmt.Errorf("%w: s3", session.ErrSessionNotFound), 0},
		// 关键：DB 抖动不能被当成"没有归属限制"。
		{"数据库故障 503", nil, errors.New("connection refused"), http.StatusServiceUnavailable},
		{"连接池耗尽 503", nil, errors.New("pool exhausted"), http.StatusServiceUnavailable},
		{"超时 503", nil, fmt.Errorf("query: %w", errors.New("context deadline exceeded")), http.StatusServiceUnavailable},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			status, msg := sessionOwnershipVerdict(tc.s, tc.err, me)
			if status != tc.status {
				t.Fatalf("status = %d, want %d", status, tc.status)
			}
			if status != 0 && msg == "" {
				t.Fatal("拒绝时必须带可读原因，否则前端只能显示空错误")
			}
		})
	}
}

// 回归：曾经 `err == nil && s != nil` 的写法让 error 分支直接落到放行。
func TestSessionOwnershipVerdictNeverFailsOpen(t *testing.T) {
	for _, err := range []error{
		errors.New("boom"),
		errors.New(""),
		fmt.Errorf("wrapped: %w", session.ErrSessionForbidden),
	} {
		status, _ := sessionOwnershipVerdict(nil, err, "u")
		if status == 0 {
			t.Fatalf("err=%v 被判为放行，归属校验重新变成 fail-open", err)
		}
	}
}

// 查询成功但返回空对象：无法确认归属，同样不放行。
func TestSessionOwnershipVerdictNilSessionWithoutError(t *testing.T) {
	status, _ := sessionOwnershipVerdict(nil, nil, "u")
	if status == http.StatusForbidden {
		t.Fatal("空结果不该报 403 —— 403 的语义是确定属于别人")
	}
	if status == 0 {
		t.Fatal("空结果 + 无错误应视为不可确认，而不是放行")
	}
}
