package api

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/auth"
	"github.com/JulyZ0/chiron-desktop/internal/engine"
	"github.com/JulyZ0/chiron-desktop/internal/im"
)

func testProfileCatalog() *imProfileCatalog {
	return &imProfileCatalog{
		providers:       map[string]struct{}{"openai": {}, "ollama": {}, "closed": {}},
		usableProviders: map[string]struct{}{"openai": {}, "ollama": {}},
		models: map[string]map[string]struct{}{
			"openai": {"gpt-4o": {}},
			"ollama": {"llama3": {}},
		},
		tools:   map[string]struct{}{"read_file": {}},
		skills:  map[string]struct{}{"review": {}},
		plugins: map[string]struct{}{"github": {}},
	}
}

func TestValidateProfileBindingsRejectsUnknownRefs(t *testing.T) {
	cat := testProfileCatalog()
	cases := []struct {
		name    string
		profile im.Profile
		want    string
	}{
		{
			name:    "unknown provider",
			profile: im.Profile{Provider: "nope", Model: "x"},
			want:    `provider "nope"`,
		},
		{
			name:    "provider without usable key",
			profile: im.Profile{Provider: "closed"},
			want:    `provider "closed" has no usable key`,
		},
		{
			name:    "unknown model",
			profile: im.Profile{Provider: "openai", Model: "gpt-3"},
			want:    `model "gpt-3"`,
		},
		{
			name:    "model without provider and unknown",
			profile: im.Profile{Model: "mystery"},
			want:    `model "mystery"`,
		},
		{
			name:    "model without provider and available",
			profile: im.Profile{Model: "gpt-4o"},
			want:    "",
		},
		{
			name:    "unknown tool",
			profile: im.Profile{Tools: json.RawMessage(`[{"name":"shell_exec"}]`)},
			want:    `tools: unknown tool "shell_exec"`,
		},
		{
			name:    "tool object without name",
			profile: im.Profile{Tools: json.RawMessage(`[{"description":"x"}]`)},
			want:    "tools[0].name is required",
		},
		{
			name:    "unknown skill",
			profile: im.Profile{Skills: []string{"missing"}},
			want:    `skills: unknown skill "missing"`,
		},
		{
			name:    "unknown plugin",
			profile: im.Profile{Plugins: []string{"missing"}},
			want:    `plugins: unknown plugin "missing"`,
		},
		{
			name: "valid bindings",
			profile: im.Profile{
				Provider: "openai", Model: "gpt-4o",
				Tools:  json.RawMessage(`[{"name":"read_file"}]`),
				Skills: []string{"review"}, Plugins: []string{"github"},
			},
			want: "",
		},
	}
	for _, tt := range cases {
		t.Run(tt.name, func(t *testing.T) {
			err := validateProfileBindings(&tt.profile, cat)
			if tt.want == "" {
				if err != nil {
					t.Fatalf("validateProfileBindings() = %v, want nil", err)
				}
				return
			}
			if err == nil || !strings.Contains(err.Error(), tt.want) {
				t.Fatalf("error = %v, want it to contain %q", err, tt.want)
			}
		})
	}
}

func TestValidateProfileBindingsReturns400AndNamesField(t *testing.T) {
	cat := testProfileCatalog()
	h := &IMHandler{
		profileCatalogLoader: func(context.Context, *auth.Claims, *im.Profile) (*imProfileCatalog, error) {
			return cat, nil
		},
	}
	cases := []struct {
		name    string
		profile im.Profile
		want    []string
	}{
		{
			name:    "unknown model names model field",
			profile: im.Profile{Provider: "openai", Model: "gpt-3"},
			want:    []string{"model", "gpt-3"},
		},
		{
			name:    "unknown tool names tools field",
			profile: im.Profile{Tools: json.RawMessage(`[{"name":"shell_exec"}]`)},
			want:    []string{"tools", "shell_exec"},
		},
	}
	for _, tt := range cases {
		t.Run(tt.name, func(t *testing.T) {
			rec := httptest.NewRecorder()
			r := httptest.NewRequest(http.MethodPut, "/v1/im/connections/c1/profile", nil)
			ok := h.validateProfileBindingsForSave(rec, r, &auth.Claims{UserID: "u1", TenantID: 7}, &tt.profile)
			if ok {
				t.Fatal("validateProfileBindingsForSave accepted invalid bindings")
			}
			if rec.Code != http.StatusBadRequest {
				t.Fatalf("status = %d, want 400 (body=%s)", rec.Code, rec.Body.String())
			}
			for _, needle := range tt.want {
				if !strings.Contains(rec.Body.String(), needle) {
					t.Fatalf("body = %s, want it to name %q", rec.Body.String(), needle)
				}
			}
		})
	}
}

func TestLoadIMProfileCatalogUsesUserScopedRegistries(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v1/tools":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"tools": []map[string]any{
					{"type": "function", "function": map[string]any{"name": "read_file"}},
				},
			})
		case "/v1/skills":
			if got := r.URL.Query().Get("user_id"); got != "u1" {
				t.Errorf("skills user_id = %q, want u1", got)
			}
			if got := r.URL.Query().Get("tenant_id"); got != "7" {
				t.Errorf("skills tenant_id = %q, want 7", got)
			}
			_ = json.NewEncoder(w).Encode(map[string]any{
				"skills": []map[string]any{{"name": "review"}},
			})
		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	h := &IMHandler{python: engine.NewPythonClient(srv.URL)}
	cat, err := h.loadIMProfileCatalog(context.Background(), &auth.Claims{UserID: "u1", TenantID: 7}, &im.Profile{
		Tools:  json.RawMessage(`[{"name":"read_file"}]`),
		Skills: []string{"review"},
	})
	if err != nil {
		t.Fatalf("loadIMProfileCatalog: %v", err)
	}
	if _, ok := cat.tools["read_file"]; !ok {
		t.Fatalf("tools = %v, want read_file", cat.tools)
	}
	if _, ok := cat.skills["review"]; !ok {
		t.Fatalf("skills = %v, want review", cat.skills)
	}
}

func TestPluginNamesForUserUsesPerUserFile(t *testing.T) {
	root := t.TempDir()
	t.Setenv("PLUGIN_DATA_DIR", root)
	dir := filepath.Join(root, "u1")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	doc := `{"mcp_servers":[{"name":"github"},{"name":"filesystem"},{"name":""}]}`
	if err := os.WriteFile(filepath.Join(dir, "plugins.json"), []byte(doc), 0o600); err != nil {
		t.Fatal(err)
	}
	names, err := imPluginNamesForUser("u1")
	if err != nil {
		t.Fatalf("imPluginNamesForUser: %v", err)
	}
	for _, want := range []string{"github", "filesystem"} {
		if _, ok := names[want]; !ok {
			t.Fatalf("plugin names = %v, want %q", names, want)
		}
	}
	if _, ok := names["other"]; ok {
		t.Fatalf("plugin names = %v, unexpected other", names)
	}
}
