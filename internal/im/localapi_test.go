package im

import (
	"context"
	"encoding/json"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
)

func TestLocalAPICallsHandlerWithOwnerClaims(t *testing.T) {
	authn := auth.NewAuthenticator("test-secret-test-secret-test-secret", time.Hour)
	var gotAuth string
	var gotPath string
	handler := http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotAuth = r.Header.Get("Authorization")
		gotPath = r.URL.Path
		_ = json.NewEncoder(w).Encode(map[string]any{"success": true, "data": map[string]any{"id": "s1"}})
	})
	api := NewLocalAPI(handler, authn, "u1", "u1@example.com", "user", 1)
	id, err := api.CreateSession(context.Background(), "test")
	if err != nil {
		t.Fatal(err)
	}
	if id != "s1" || gotPath != "/v1/conversations" {
		t.Fatalf("id=%q path=%q", id, gotPath)
	}
	if !strings.HasPrefix(gotAuth, "Bearer ") {
		t.Fatalf("missing bearer token: %q", gotAuth)
	}
	claims, err := authn.ValidateToken(strings.TrimPrefix(gotAuth, "Bearer "))
	if err != nil {
		t.Fatal(err)
	}
	if claims.UserID != "u1" || claims.TenantID != 1 {
		t.Fatalf("claims = %+v", claims)
	}
}

func TestLocalAPIReturnsStructuredError(t *testing.T) {
	handler := http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusTooManyRequests)
		_ = json.NewEncoder(w).Encode(map[string]any{
			"success": false, "error": "rate limit exceeded", "code": "rate_limited", "retry_after_seconds": 7,
		})
	})
	api := NewLocalAPI(handler, auth.NewAuthenticator("test-secret-test-secret-test-secret", time.Hour), "u1", "", "user", 1)
	err := api.Submit(context.Background(), "s1", "hi", nil, nil, nil)
	apiErr, ok := err.(*APIError)
	if !ok {
		t.Fatalf("err = %T %v", err, err)
	}
	if apiErr.Status != http.StatusTooManyRequests || apiErr.Code != "rate_limited" || apiErr.RetryAfter != 7 {
		t.Fatalf("apiErr = %+v", apiErr)
	}
}
