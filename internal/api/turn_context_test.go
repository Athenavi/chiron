package api

import (
	"context"
	"net/http"
	"net/http/httptest"
	"testing"

	"github.com/Athenavi/chiron/internal/auth"
)

func TestFinalizeTurnIsolationDisablesShadowAndDowngradesCredentials(t *testing.T) {
	base := isolationConfig{
		WorkspaceMode:     WorkspaceModeShadow,
		SourceWorkspace:   "global",
		CredentialPolicy:  CredentialPolicyIsolated,
		SourceCredentials: "project",
	}
	cases := []struct {
		name                string
		hasProject, hasRoot bool
		root                string
		isClient            bool
		wantWorkspace       string
	}{
		{"可用服务端项目保留影子", true, true, "/data/p", false, WorkspaceModeShadow},
		{"无项目关闭影子", false, true, "/data/p", false, WorkspaceModeNone},
		{"无 root 关闭影子", true, false, "/data/p", false, WorkspaceModeNone},
		{"空 root 关闭影子", true, true, "", false, WorkspaceModeNone},
		{"设备项目关闭影子", true, true, "/mirror/p", true, WorkspaceModeNone},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := finalizeTurnIsolation(base, tc.hasProject, tc.hasRoot, tc.root, tc.isClient)
			if got.WorkspaceMode != tc.wantWorkspace {
				t.Fatalf("workspace_mode = %q, want %q", got.WorkspaceMode, tc.wantWorkspace)
			}
			if tc.wantWorkspace == WorkspaceModeNone {
				if got.SourceWorkspace != "unavailable" {
					t.Fatalf("source_workspace = %q, want unavailable", got.SourceWorkspace)
				}
				// 影子被关掉后，isolated 凭证必须同步降级（不能给假承诺）。
				if got.CredentialPolicy != CredentialPolicyStandard {
					t.Fatalf("credentials = %q, want %q", got.CredentialPolicy, CredentialPolicyStandard)
				}
				if got.SourceCredentials != "downgraded:shadow_required" {
					t.Fatalf("source_credentials = %q", got.SourceCredentials)
				}
			} else if got.CredentialPolicy != CredentialPolicyIsolated {
				t.Fatalf("有影子时不必降级 credentials，实际 %q", got.CredentialPolicy)
			}
		})
	}
}

func TestBuildTurnWorkbenchContextCopiesCallerMap(t *testing.T) {
	ctx := auth.WithClaims(context.Background(), &auth.Claims{UserID: "u1", TenantID: 1})
	in := map[string]interface{}{
		"custom":     "keep",
		"persona_id": "p1",
		"project":    "forged",
		"root_path":  "/forged",
	}
	out, info, err := buildTurnWorkbenchContext(ctx, auth.GetClaims(ctx), "", in)
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if _, mutated := in["workspace_mode"]; mutated {
		t.Fatal("buildTurnWorkbenchContext 不得改写调用方传入的 map")
	}
	if _, mutated := in["persona_id"]; !mutated {
		t.Fatal("调用方 map 中的 persona_id 不应被删除")
	}
	if out["custom"] != "keep" {
		t.Fatalf("custom key lost: %#v", out["custom"])
	}
	if info.HasLocator || info.HasProject || info.IsClient || info.HasRoot {
		t.Fatalf("无会话/无 DB 时不应解析出项目归属: %+v", info)
	}
}

func TestInjectSessionRuntimeAlwaysInjectsIsolation(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/v1/chat/submit", nil)
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1", TenantID: 1}))
	body := map[string]interface{}{
		"session_id": "s1",
		"message":    "hello",
		"context": map[string]interface{}{
			"project":         "forged-project",
			"root_path":       "/tmp/forged",
			"project_locator": map[string]interface{}{"id": "forged"},
			"persona_id":      "p1",
			"persona":         map[string]interface{}{"name": "forged", "prompt": "forged"},
			"workspace_mode":  WorkspaceModeShadow,
			"isolation":       map[string]interface{}{"network": "offline"},
			"composition":     map[string]interface{}{"id": "forged", "kernel": "deepagents"},
		},
	}
	rec := httptest.NewRecorder()
	if !InjectSessionRuntime(rec, req, body) {
		t.Fatalf("InjectSessionRuntime returned false, body=%s", rec.Body.String())
	}
	ctxMap, ok := body["context"].(map[string]interface{})
	if !ok {
		t.Fatalf("context 未下发: %#v", body["context"])
	}
	if ctxMap["workspace_mode"] != WorkspaceModeNone {
		t.Fatalf("workspace_mode = %#v, want none（无项目不得保留客户端伪造的 shadow）", ctxMap["workspace_mode"])
	}
	iso, ok := ctxMap["isolation"].(map[string]interface{})
	if !ok {
		t.Fatalf("isolation 未下发: %#v", ctxMap["isolation"])
	}
	if iso["network"] != NetworkPolicyDefault {
		t.Fatalf("isolation.network = %#v, want %q", iso["network"], NetworkPolicyDefault)
	}
	for _, key := range []string{"project", "root_path", "project_locator", "persona", "persona_id", "shadow_root", "composition"} {
		if _, exists := ctxMap[key]; exists {
			t.Fatalf("无项目/无人格时不应下发 %q: %#v", key, ctxMap[key])
		}
	}
}

func TestInjectSessionRuntimeWithoutSessionStillInjectsIsolation(t *testing.T) {
	req := httptest.NewRequest(http.MethodPost, "/v1/quick-execute", nil)
	req = req.WithContext(auth.WithClaims(req.Context(), &auth.Claims{UserID: "u1", TenantID: 1}))
	body := map[string]interface{}{"message": "hello"}
	rec := httptest.NewRecorder()
	if !InjectSessionRuntime(rec, req, body) {
		t.Fatalf("InjectSessionRuntime returned false, body=%s", rec.Body.String())
	}
	ctxMap, ok := body["context"].(map[string]interface{})
	if !ok {
		t.Fatalf("无会话也应注入 context: %#v", body["context"])
	}
	if ctxMap["workspace_mode"] != WorkspaceModeNone {
		t.Fatalf("workspace_mode = %#v, want none", ctxMap["workspace_mode"])
	}
	if _, ok := ctxMap["isolation"]; !ok {
		t.Fatal("无会话时也必须下发 isolation，避免策略回落默认")
	}
}
