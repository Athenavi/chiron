package api

import (
	"context"
	"testing"

	"github.com/Athenavi/chiron/internal/auth"
)

func TestInjectDispatchWorkbenchContextStripsClientSuppliedIdentity(t *testing.T) {
	ctx := auth.WithClaims(context.Background(), &auth.Claims{UserID: "u1", TenantID: 1})
	body := map[string]interface{}{
		"session_id": "",
		"context": map[string]interface{}{
			"project_locator": map[string]interface{}{
				"id":        "stolen-project",
				"provider":  "client",
				"device_id": "dev-other",
			},
			"root_path":    "/etc",
			"project":      "forged-memory-key",
			"persona":      map[string]interface{}{"name": "x", "prompt": "y"},
			"shadow_root":  "/tmp/shadow",
			"plugin_names": []interface{}{"p1"},
			"custom":       "keep",
		},
	}

	if err := injectDispatchWorkbenchContext(ctx, auth.GetClaims(ctx), body); err != nil {
		t.Fatalf("inject: %v", err)
	}
	wb, ok := body["context"].(map[string]interface{})
	if !ok {
		t.Fatalf("context not injected: %#v", body["context"])
	}
	for _, key := range []string{"project_locator", "root_path", "project", "persona", "shadow_root"} {
		if _, exists := wb[key]; exists {
			t.Errorf("client-supplied %s must be stripped, got %#v", key, wb[key])
		}
	}
	if wb["custom"] != "keep" {
		t.Errorf("non-identity context key should be preserved, got %#v", wb["custom"])
	}
	if wb["workspace_mode"] == nil || wb["isolation"] == nil {
		t.Errorf("workspace_mode/isolation must always be injected: %#v", wb)
	}
}

func TestInjectDispatchWorkbenchContextNoSessionNoDeviceBinding(t *testing.T) {
	ctx := auth.WithClaims(context.Background(), &auth.Claims{UserID: "u1", TenantID: 1})
	body := map[string]interface{}{"session_id": "missing-session"}

	if err := injectDispatchWorkbenchContext(ctx, auth.GetClaims(ctx), body); err != nil {
		t.Fatalf("inject: %v", err)
	}
	wb, ok := body["context"].(map[string]interface{})
	if !ok {
		t.Fatalf("context not injected: %#v", body["context"])
	}
	if _, exists := wb["project_locator"]; exists {
		t.Fatalf("unknown session must not get project_locator: %#v", wb["project_locator"])
	}
	if wb["workspace_mode"] == nil || wb["isolation"] == nil {
		t.Errorf("workspace_mode/isolation must still be injected: %#v", wb)
	}
}
