package api

import (
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
)

// ── 索引修正端点的输入校验 ──
//
// 这个端点改的是用户的 `.git/index`：必须**显式**给出 mode 与 paths，
// 缺省或非法一律在碰数据库/引擎之前拒绝。空 `{}` 请求绝不能被解释成
// "某种默认动作" —— 那可能是把整个暂存区丢掉。

func TestCheckpointIndexRejectsUnauthenticated(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/v1/checkpoints/cp-1/index",
		strings.NewReader(`{"mode":"stage","paths":["a.txt"]}`))
	req.SetPathValue("cid", "cp-1")
	rec := httptest.NewRecorder()

	CheckpointIndexHandler(&engine.PythonClient{})(rec, req)

	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("未鉴权应当 401，实际 %d：%s", rec.Code, rec.Body.String())
	}
}

func TestCheckpointIndexRejectsMissingMode(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/v1/checkpoints/cp-1/index",
		strings.NewReader(`{"paths":["a.txt"]}`))
	req.SetPathValue("cid", "cp-1")
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1", TenantID: 1}))
	rec := httptest.NewRecorder()

	CheckpointIndexHandler(&engine.PythonClient{})(rec, req)

	if rec.Code != http.StatusBadRequest {
		t.Fatalf("缺 mode 应当 400，实际 %d：%s", rec.Code, rec.Body.String())
	}
}

func TestCheckpointIndexRejectsUnknownMode(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/v1/checkpoints/cp-1/index",
		strings.NewReader(`{"mode":"nuke","paths":["a.txt"]}`))
	req.SetPathValue("cid", "cp-1")
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1", TenantID: 1}))
	rec := httptest.NewRecorder()

	CheckpointIndexHandler(&engine.PythonClient{})(rec, req)

	if rec.Code != http.StatusBadRequest {
		t.Fatalf("未知 mode 应当 400，实际 %d：%s", rec.Code, rec.Body.String())
	}
}

func TestCheckpointIndexRejectsEmptyPaths(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/v1/checkpoints/cp-1/index",
		strings.NewReader(`{"mode":"reset","paths":[]}`))
	req.SetPathValue("cid", "cp-1")
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1", TenantID: 1}))
	rec := httptest.NewRecorder()

	CheckpointIndexHandler(&engine.PythonClient{})(rec, req)

	if rec.Code != http.StatusBadRequest {
		t.Fatalf("空 paths 应当 400，实际 %d：%s", rec.Code, rec.Body.String())
	}
}
