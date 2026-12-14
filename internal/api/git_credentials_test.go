package api

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/settings"
)

// fakeCredDB 是最小 DB 面：只回答 handler 会问的几类查询。
type fakeCredDB struct {
	listRows  []map[string]interface{}
	oneRow    map[string]interface{}
	queries   []string
	execs     []string
	execArgs  [][]interface{}
	execCount int64
}

func (f *fakeCredDB) FetchOne(_ context.Context, sql string, _ ...interface{}) (map[string]interface{}, error) {
	f.queries = append(f.queries, sql)
	switch {
	case strings.Contains(sql, "COUNT(*)"):
		return map[string]interface{}{"n": int64(0)}, nil
	case strings.Contains(sql, "session_map_workspaces"):
		return map[string]interface{}{"ok": int64(1)}, nil
	default:
		return f.oneRow, nil
	}
}

func (f *fakeCredDB) FetchAll(_ context.Context, sql string, _ ...interface{}) ([]map[string]interface{}, error) {
	f.queries = append(f.queries, sql)
	return f.listRows, nil
}

func (f *fakeCredDB) Execute(_ context.Context, sql string, args ...interface{}) (int64, error) {
	f.execs = append(f.execs, sql)
	f.execArgs = append(f.execArgs, args)
	if f.execCount == 0 {
		return 1, nil
	}
	return f.execCount, nil
}

func newCredTestHandler(db gitCredentialDB) *GitCredentialHandler {
	return &GitCredentialHandler{
		store: db,
		enc:   settings.New(nil, "test-app-secret-for-credentials"),
		scanHostKey: func(context.Context, string) (string, string, error) {
			return "host ssh-ed25519 AAAA", "SHA256:test", nil
		},
	}
}

func credRequest(method, target, body, userID string, apiKey bool) *http.Request {
	var r *http.Request
	if body == "" {
		r = httptest.NewRequest(method, target, nil)
	} else {
		r = httptest.NewRequest(method, target, strings.NewReader(body))
		r.Header.Set("Content-Type", "application/json")
	}
	r = r.WithContext(auth.WithClaims(r.Context(), &auth.Claims{
		UserID: userID, TenantID: 1, Role: "user", APIKey: apiKey,
	}))
	return r
}

func TestGitCredentialCreateNeverReturnsSecret(t *testing.T) {
	db := &fakeCredDB{}
	h := newCredTestHandler(db)
	rec := httptest.NewRecorder()
	h.Create(rec, credRequest(http.MethodPost, "/v1/git/credentials",
		`{"label":"github-work","kind":"https_token","host":"github.com","token":"ghp_supersecret"}`,
		"u1", false))

	if rec.Code != http.StatusCreated {
		t.Fatalf("status = %d, body = %s", rec.Code, rec.Body.String())
	}
	if strings.Contains(rec.Body.String(), "ghp_supersecret") {
		t.Fatal("create response leaked the token")
	}
	if len(db.execs) == 0 {
		t.Fatal("credential was not inserted")
	}
	// 第 0 条 INSERT 的参数里第 8 个（index 8）是密文；必须不等于明文。
	var cipher string
	for _, arg := range db.execArgs[0] {
		if s, ok := arg.(string); ok && strings.HasPrefix(s, "v") {
			cipher = s
		}
	}
	if cipher == "" || cipher == "ghp_supersecret" {
		t.Fatalf("secret was not encrypted before insert: %q", cipher)
	}
}

func TestGitCredentialListNeverSelectsSecret(t *testing.T) {
	db := &fakeCredDB{listRows: []map[string]interface{}{{
		"id": "c1", "label": "work", "kind": "https_token", "host": "github.com",
		"username": "x-access-token", "status": "active", "project_ids": []interface{}{"p1"},
	}}}
	h := newCredTestHandler(db)
	rec := httptest.NewRecorder()
	h.List(rec, credRequest(http.MethodGet, "/v1/git/credentials", "", "u1", false))

	if rec.Code != http.StatusOK {
		t.Fatalf("status = %d, body = %s", rec.Code, rec.Body.String())
	}
	if len(db.queries) == 0 || strings.Contains(db.queries[0], "secret_cipher") {
		t.Fatalf("list query must not select secret_cipher: %s", strings.Join(db.queries, " | "))
	}
	if strings.Contains(rec.Body.String(), "cipher") || strings.Contains(rec.Body.String(), `"token":"`) {
		t.Fatalf("list response leaked secret material: %s", rec.Body.String())
	}
}

func TestGitCredentialMutationsRejectAPIKeySessions(t *testing.T) {
	h := newCredTestHandler(&fakeCredDB{})
	for _, tc := range []struct {
		name string
		body string
		call func(http.ResponseWriter, *http.Request)
	}{
		{"create", `{"label":"x","kind":"https_token","host":"github.com","token":"t"}`, h.Create},
		{"update", `{}`, h.Update},
		{"rotate", `{"token":"t"}`, h.Rotate},
		{"delete", ``, h.Delete},
	} {
		t.Run(tc.name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			req := credRequest(http.MethodPost, "/v1/git/credentials/c1", tc.body, "u1", true)
			req.SetPathValue("id", "c1")
			tc.call(rec, req)
			if rec.Code != http.StatusForbidden {
				t.Fatalf("status = %d, want 403 (body=%s)", rec.Code, rec.Body.String())
			}
		})
	}
}

func TestGitCredentialForeignUserGets404(t *testing.T) {
	db := &fakeCredDB{oneRow: nil}
	h := newCredTestHandler(db)
	rec := httptest.NewRecorder()
	req := credRequest(http.MethodDelete, "/v1/git/credentials/c1", "", "u2", false)
	req.SetPathValue("id", "c1")
	h.Delete(rec, req)
	if rec.Code != http.StatusNotFound {
		t.Fatalf("status = %d, want 404 (body=%s)", rec.Code, rec.Body.String())
	}
}

func TestNormalizeGitHost(t *testing.T) {
	valid := map[string]string{
		"github.com":        "github.com",
		"GitHub.com":        "github.com",
		"gitlab.local:8443": "gitlab.local:8443",
	}
	for in, want := range valid {
		got, err := normalizeGitHost(in)
		if err != nil || got != want {
			t.Errorf("normalizeGitHost(%q) = %q, %v; want %q", in, got, err, want)
		}
	}
	for _, in := range []string{"", "https://github.com", "git@github.com:x/y", "github.com/a", "github.com:abc", "a:b:c"} {
		if _, err := normalizeGitHost(in); err == nil {
			t.Errorf("normalizeGitHost(%q) should fail", in)
		}
	}
}

func TestGitCredentialKindAndSecretValidation(t *testing.T) {
	h := newCredTestHandler(&fakeCredDB{})
	cases := []struct {
		name string
		body string
	}{
		{"unknown kind", `{"label":"x","kind":"pat","host":"github.com","token":"t"}`},
		{"token missing", `{"label":"x","kind":"https_token","host":"github.com"}`},
		{"basic without username", `{"label":"x","kind":"https_basic","host":"github.com","password":"p"}`},
		{"ssh key missing", `{"label":"x","kind":"ssh_key","host":"github.com"}`},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			h.Create(rec, credRequest(http.MethodPost, "/v1/git/credentials", tc.body, "u1", false))
			if rec.Code != http.StatusBadRequest {
				t.Fatalf("status = %d, want 400 (body=%s)", rec.Code, rec.Body.String())
			}
		})
	}
}

func TestGitCredentialCreateResponseShape(t *testing.T) {
	db := &fakeCredDB{}
	h := newCredTestHandler(db)
	rec := httptest.NewRecorder()
	h.Create(rec, credRequest(http.MethodPost, "/v1/git/credentials",
		`{"label":"work","kind":"https_token","host":"github.com","token":"t","project_ids":["p1","p1"]}`,
		"u1", false))
	var envelope struct {
		Data GitCredential `json:"data"`
	}
	if err := json.Unmarshal(rec.Body.Bytes(), &envelope); err != nil {
		t.Fatalf("decode: %v", err)
	}
	if envelope.Data.ID == "" || envelope.Data.Kind != "https_token" || envelope.Data.Host != "github.com" {
		t.Fatalf("unexpected create response: %+v", envelope.Data)
	}
	if len(envelope.Data.ProjectIDs) != 1 || envelope.Data.ProjectIDs[0] != "p1" {
		t.Fatalf("project ids not normalized: %+v", envelope.Data.ProjectIDs)
	}
}
