package api

import "testing"

func TestGitProviderForHost(t *testing.T) {
	cases := map[string]string{
		"github.com":         "github",
		"GitHub.com":         "github",
		"github.com:443":     "github",
		"gitlab.com":         "gitlab",
		"gitlab.com:22":      "gitlab",
		"gitlab.example.com": "",
		"github.example.com":  "",
	}
	for host, want := range cases {
		if got := gitProviderForHost(host); got != want {
			t.Errorf("gitProviderForHost(%q) = %q, want %q", host, got, want)
		}
	}
}

func TestCompareURLFor(t *testing.T) {
	gh, err := parseGitRemoteURL("https://github.com/acme/repo.git")
	if err != nil {
		t.Fatal(err)
	}
	if got, want := compareURLFor(gh, "main", "feature/x"),
		"https://github.com/acme/repo/compare/main...feature/x?expand=1"; got != want {
		t.Fatalf("github compare = %q, want %q", got, want)
	}
	gl, err := parseGitRemoteURL("git@gitlab.com:group/sub/repo.git")
	if err != nil {
		t.Fatal(err)
	}
	got := compareURLFor(gl, "main", "feature/x")
	want := "https://gitlab.com/group/sub/repo/-/merge_requests/new?merge_request[source_branch]=feature%2Fx&merge_request[target_branch]=main"
	if got != want {
		t.Fatalf("gitlab compare = %q, want %q", got, want)
	}
}

func TestEscapeCompareRefKeepsSlash(t *testing.T) {
	if got := escapeCompareRef("feature/x"); got != "feature/x" {
		t.Fatalf("slash must be preserved, got %q", got)
	}
	if got := escapeCompareRef("a b?c#d%"); got != "a%20b%3Fc%23d%25" {
		t.Fatalf("unexpected escape: %q", got)
	}
}

func TestDefaultBaseBranchFallsBackToMain(t *testing.T) {
	root := gitTestRepo(t)
	// 没有 remote 时走 main/master 检查，最终回落 main。
	if got := defaultBaseBranch(t.Context(), root, "origin"); got != "main" {
		t.Fatalf("default base = %q, want main", got)
	}
}
