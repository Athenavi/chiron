package api

import (
	"context"
	"testing"
	"time"

	"github.com/Athenavi/chiron/internal/auth"
	"github.com/Athenavi/chiron/internal/model"
)

func TestCapabilitiesForCollabRole(t *testing.T) {
	tests := []struct {
		role string
		want collabCapabilities
	}{
		{role: model.CollabRoleOwner, want: collabCapabilities{Read: true, Submit: true, Cancel: true, WriteProject: true, ReadProject: true, Manage: true, Presence: true}},
		{role: model.CollabRoleEditor, want: collabCapabilities{Read: true, Submit: true, Cancel: true, WriteProject: true, ReadProject: true, Presence: true}},
		{role: model.CollabRoleViewer, want: collabCapabilities{Read: true, ReadProject: true, Presence: true}},
		{role: "", want: collabCapabilities{}},
		{role: "admin", want: collabCapabilities{}},
	}
	for _, tc := range tests {
		if got := capabilitiesForCollabRole(tc.role); got != tc.want {
			t.Fatalf("capabilitiesForCollabRole(%q) = %+v, want %+v", tc.role, got, tc.want)
		}
	}
}

func TestCollabRoleFromInput(t *testing.T) {
	for input, want := range map[string]string{
		"editor": "editor", " Viewer ": "viewer", "EDITOR": "editor",
		"owner": "", "admin": "", "": "",
	} {
		if got := collabRoleFromInput(input); got != want {
			t.Fatalf("collabRoleFromInput(%q) = %q, want %q", input, got, want)
		}
	}
}

func TestResolveCollabSessionFailClosed(t *testing.T) {
	if _, err := resolveCollabSession(context.Background(), nil, nil, "s-1", nil); err == nil {
		t.Fatal("nil claims must fail")
	}
	claims := &auth.Claims{UserID: "u-1"}
	if _, err := resolveCollabSession(context.Background(), nil, nil, "s-1", claims); err == nil {
		t.Fatal("nil session manager must fail")
	}
}

func TestNormalizeCollabPresenceState(t *testing.T) {
	for input, ok := range map[string]bool{
		"": true, "active": true, "idle": true,
		"editing": false, "ACTIVE": false,
	} {
		if _, got := normalizeCollabPresenceState(input); got != ok {
			t.Fatalf("normalizeCollabPresenceState(%q) ok = %v, want %v", input, got, ok)
		}
	}
}

func TestPruneCollabPresence(t *testing.T) {
	now := time.Unix(1_800_000_000, 0)
	entries := map[string]collabPresenceEntry{
		"fresh": {UserID: "fresh", LastSeen: now.Add(-5 * time.Second).UnixMilli()},
		"stale": {UserID: "stale", LastSeen: now.Add(-31 * time.Second).UnixMilli()},
	}
	pruneCollabPresence(entries, now)
	if _, ok := entries["fresh"]; !ok {
		t.Fatal("fresh presence must be kept")
	}
	if _, ok := entries["stale"]; ok {
		t.Fatal("stale presence must be pruned")
	}
	if views := presenceViews(entries); len(views) != 1 || views[0].UserID != "fresh" {
		t.Fatalf("presenceViews() = %+v, want fresh only", views)
	}
}

func TestCollabSettingsCategoryRegistered(t *testing.T) {
	if !validSettingsCategory("collab") {
		t.Fatal("collab must be a valid admin settings category")
	}
}
