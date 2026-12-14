package api

import (
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
)

func TestJobIDReRejectsPathInjection(t *testing.T) {
	valid := []string{"job_0123456789", "job_abcdef"}
	for _, id := range valid {
		if !jobIDRe.MatchString(id) {
			t.Fatalf("expected valid job id %q", id)
		}
	}
	invalid := []string{"job_../../etc/passwd", "job_", "task_0123456789", "job_XYZ"}
	for _, id := range invalid {
		if jobIDRe.MatchString(id) {
			t.Fatalf("expected invalid job id %q", id)
		}
	}
}

func TestJobsRequireSessionIDAndClaims(t *testing.T) {
	h := NewJobsHandler(nil, nil)

	// 没有 claims：401。
	rec := httptest.NewRecorder()
	r := httptest.NewRequest(http.MethodGet, "/v1/jobs?session_id=s1", nil)
	if _, _, ok := h.require(rec, r); ok {
		t.Fatal("expected unauthenticated request to be rejected")
	}
	if rec.Code != http.StatusUnauthorized {
		t.Fatalf("status = %d, want 401", rec.Code)
	}

	// 有 claims 但没有 session_id：400。
	rec = httptest.NewRecorder()
	r = httptest.NewRequest(http.MethodGet, "/v1/jobs", nil)
	r = r.WithContext(auth.WithClaims(r.Context(), &auth.Claims{UserID: "u1"}))
	if _, _, ok := h.require(rec, r); ok {
		t.Fatal("expected missing session_id to be rejected")
	}
	if rec.Code != http.StatusBadRequest {
		t.Fatalf("status = %d, want 400", rec.Code)
	}

	// nil session manager 时 ensureSessionOwner 会 warn 并放行（降级/测试形态）。
	rec = httptest.NewRecorder()
	r = httptest.NewRequest(http.MethodGet, "/v1/jobs?session_id=s1", nil)
	r = r.WithContext(auth.WithClaims(r.Context(), &auth.Claims{UserID: "u1"}))
	sid, uid, ok := h.require(rec, r)
	if !ok || sid != "s1" || uid != "u1" {
		t.Fatalf("require() = (%q, %q, %v), want (s1, u1, true)", sid, uid, ok)
	}
}
