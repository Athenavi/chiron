package api

import (
	"encoding/json"
	"testing"

	"github.com/JulyZ0/chiron-desktop/internal/im"
)

func validProfile() im.Profile {
	return im.Profile{
		Name: "Bot", Mode: "normal", OutputStyle: "default",
		Language: "auto", ReasoningLanguage: "auto", Effort: "",
		ToolsMode: "ask", MaxTurns: 40, TimeoutSeconds: 120,
		Tools: json.RawMessage(`[{"name":"read_file"}]`),
	}
}

func TestNormalizeProfileFillsDefaults(t *testing.T) {
	p := im.Profile{}
	normalizeProfile(&p, "fallback")
	if p.Name != "fallback" || p.Mode != "normal" || p.OutputStyle != "default" {
		t.Fatalf("normalized = %+v", p)
	}
	if p.Language != "auto" || p.ReasoningLanguage != "auto" || p.ToolsMode != "ask" {
		t.Fatalf("normalized = %+v", p)
	}
	if p.MaxTurns != 40 || p.TimeoutSeconds != 900 || string(p.Tools) != "[]" {
		t.Fatalf("normalized = %+v", p)
	}
}

func TestValidateProfileRejectsBadSettings(t *testing.T) {
	cases := []im.Profile{
		func() im.Profile { p := validProfile(); p.Mode = "bad"; return p }(),
		func() im.Profile { p := validProfile(); p.OutputStyle = "bad"; return p }(),
		func() im.Profile { p := validProfile(); p.Language = "fr"; return p }(),
		func() im.Profile { p := validProfile(); p.Effort = "medium"; return p }(),
		func() im.Profile { p := validProfile(); p.ToolsMode = "always"; return p }(),
		func() im.Profile {
			p := validProfile()
			p.ToolsLocked = true
			p.Tools = json.RawMessage(`[]`)
			return p
		}(),
		func() im.Profile { p := validProfile(); p.MaxTurns = 0; return p }(),
		func() im.Profile { p := validProfile(); p.Tools = json.RawMessage(`{}`); return p }(),
	}
	for i, p := range cases {
		if msg := validateProfile(&p); msg == "" {
			t.Fatalf("case %d should fail", i)
		}
	}
	valid := validProfile()
	if msg := validateProfile(&valid); msg != "" {
		t.Fatalf("valid profile rejected: %s", msg)
	}
}
