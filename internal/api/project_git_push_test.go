package api

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/pem"
	"os"
	"strings"
	"testing"
	"time"

	"golang.org/x/crypto/ssh"
)

func TestParseGitRemoteURL(t *testing.T) {
	cases := []struct {
		in     string
		scheme string
		host   string
		path   string
		ok     bool
	}{
		{"https://github.com/acme/repo.git", "https", "github.com", "acme/repo", true},
		{"https://gitlab.com/group/sub/repo.git", "https", "gitlab.com", "group/sub/repo", true},
		{"git@github.com:acme/repo.git", "ssh", "github.com", "acme/repo", true},
		{"ssh://git@gitlab.com:2222/group/repo.git", "ssh", "gitlab.com:2222", "group/repo", true},
		{"https://user:pass@github.com/acme/repo.git", "", "", "", false},
		{"file:///tmp/repo", "", "", "", false},
		{"ext::sh -c evil", "", "", "", false},
		{"http://github.com/acme/repo.git", "", "", "", false},
		{"git://github.com/acme/repo.git", "", "", "", false},
		{"/tmp/repo", "", "", "", false},
		{`C:\repo`, "", "", "", false},
	}
	for _, tc := range cases {
		got, err := parseGitRemoteURL(tc.in)
		if tc.ok {
			if err != nil || got.Scheme != tc.scheme || got.Host != tc.host || got.Path != tc.path {
				t.Errorf("parseGitRemoteURL(%q) = %+v, %v", tc.in, got, err)
			}
			if strings.Contains(got.SanitizedURL, "pass") || strings.Contains(got.SanitizedURL, "@") {
				t.Errorf("sanitized URL leaked userinfo: %q", got.SanitizedURL)
			}
		} else if err == nil {
			t.Errorf("parseGitRemoteURL(%q) should fail", tc.in)
		}
	}
}

func TestSameGitHost(t *testing.T) {
	cases := []struct {
		cred, remote, scheme string
		want                 bool
	}{
		{"github.com", "github.com", "https", true},
		{"github.com", "GitHub.com", "https", true},
		{"github.com", "github.com:443", "https", true},
		{"github.com:22", "github.com", "ssh", true},
		{"github.com:2222", "github.com", "ssh", false},
		{"gitlab.com", "github.com", "https", false},
	}
	for _, tc := range cases {
		if got := sameGitHost(tc.cred, tc.remote, tc.scheme); got != tc.want {
			t.Errorf("sameGitHost(%q,%q,%q) = %v, want %v", tc.cred, tc.remote, tc.scheme, got, tc.want)
		}
	}
}

func TestBuildPushPlanHTTPSKeepsSecretOutOfArgs(t *testing.T) {
	root := gitTestRepo(t)
	old := gitAskpassCommand
	gitAskpassCommand = func() (string, error) { return "C:\\fake\\chiron.exe", nil }
	t.Cleanup(func() { gitAskpassCommand = old })

	target, err := parseGitRemoteURL("https://github.com/acme/repo.git")
	if err != nil {
		t.Fatal(err)
	}
	plan, err := buildPushPlan(context.Background(), root, "origin", "feature/x", target,
		gitCredentialRow{GitCredential: GitCredential{Kind: gitCredentialKindHTTPSToken, Username: "x-access-token"}},
		gitCredentialSecret{Token: "ghp_super_secret"})
	if err != nil {
		t.Fatal(err)
	}
	defer plan.cleanup()

	if plan.env["CHIRON_GIT_PASSWORD"] != "ghp_super_secret" {
		t.Fatal("password not placed in the child env")
	}
	if plan.env["GIT_ASKPASS"] == "" || plan.env["CHIRON_GIT_ASKPASS"] != "1" {
		t.Fatal("askpass not configured")
	}
	for _, arg := range plan.args {
		if strings.Contains(arg, "ghp_super_secret") {
			t.Fatalf("secret leaked into argv: %q", arg)
		}
	}
	if !hasArg(plan.args, "credential.helper=") || !hasArg(plan.args, "http.sslVerify=true") {
		t.Fatalf("push overrides missing: %v", plan.args)
	}
}

func TestBuildPushPlanSSHWritesPinnedKeyAndCleansUp(t *testing.T) {
	root := gitTestRepo(t)
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	block, err := ssh.MarshalPrivateKey(priv, "")
	if err != nil {
		t.Fatal(err)
	}
	keyPEM := string(pem.EncodeToMemory(block))
	target, err := parseGitRemoteURL("git@github.com:acme/repo.git")
	if err != nil {
		t.Fatal(err)
	}
	plan, err := buildPushPlan(context.Background(), root, "origin", "main", target,
		gitCredentialRow{
			GitCredential: GitCredential{Kind: gitCredentialKindSSHKey, Username: "git"},
			SSHHostKey:    "github.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIKtest",
		},
		gitCredentialSecret{PrivateKey: keyPEM})
	if err != nil {
		t.Fatal(err)
	}
	cmd := plan.env["GIT_SSH_COMMAND"]
	if !strings.Contains(cmd, "StrictHostKeyChecking=yes") || !strings.Contains(cmd, "IdentitiesOnly=yes") {
		t.Fatalf("SSH command not hardened: %s", cmd)
	}
	if !hasArg(plan.args, "remote.origin.pushurl=ssh://git@github.com/acme/repo") {
		t.Fatalf("SSH pushurl must carry the credential username: %v", plan.args)
	}
	keyPath := extractSSHKeyPath(cmd)
	if keyPath == "" {
		t.Fatalf("could not find key path in %q", cmd)
	}
	if _, err := os.Stat(keyPath); err != nil {
		t.Fatalf("temp key missing before cleanup: %v", err)
	}
	plan.cleanup()
	if _, err := os.Stat(keyPath); !os.IsNotExist(err) {
		t.Fatalf("temp key was not cleaned up: %v", err)
	}
}

// 真实 push 到本地 bare 仓：验证 runner、--set-upstream、覆盖项与清理链路。
// 生产 push 不允许 file://，这里只为在离线环境验证"命令真的能把 ref 送到远端"。
func TestPushPlanPushesToLocalBareRepo(t *testing.T) {
	root := gitTestRepo(t)
	ctx := context.Background()
	writeFile(t, root, "README.md", "hello\n")
	if _, err := gitWrite(ctx, root, "add", "-A"); err != nil {
		t.Fatal(err)
	}
	if _, err := gitWrite(ctx, root, "commit", "-m", "init"); err != nil {
		t.Fatal(err)
	}
	bare := t.TempDir()
	if _, err := gitWrite(ctx, bare, "init", "--bare"); err != nil {
		t.Fatal(err)
	}
	target, err := parseGitRemoteURL("https://example.com/acme/repo.git")
	if err != nil {
		t.Fatal(err)
	}
	branch, err := currentGitBranch(ctx, root)
	if err != nil {
		t.Fatal(err)
	}
	plan, err := buildPushPlan(ctx, root, "origin", branch, target,
		gitCredentialRow{GitCredential: GitCredential{Kind: gitCredentialKindHTTPSToken, Username: "x-access-token"}},
		gitCredentialSecret{Token: "t"})
	if err != nil {
		t.Fatal(err)
	}
	defer plan.cleanup()
	// 测试专用：把 pushurl 改成本地 bare，并允许 file 协议（生产只允许 https/ssh）。
	args := make([]string, 0, len(plan.args)+3)
	for _, arg := range plan.args {
		if strings.HasPrefix(arg, "remote.origin.pushurl=") {
			arg = "remote.origin.pushurl=" + bare
		}
		if arg == "push" {
			args = append(args, "-c", "protocol.file.allow=always")
		}
		args = append(args, arg)
	}
	if _, stderr, err := gitRunTimeoutEnv(ctx, root, 30*time.Second, plan.env, args...); err != nil {
		t.Fatalf("push failed: %v (%s)", err, stderr)
	}
	sha, _, err := gitRunTimeoutEnv(ctx, root, 10*time.Second, nil,
		"--git-dir", bare, "rev-parse", "--verify", "refs/heads/"+branch)
	if err != nil || strings.TrimSpace(sha) == "" {
		t.Fatalf("bare repo has no main ref: %v (%q)", err, sha)
	}
}

func TestGitPushOverridesClearRepoCredentialAndTLSConfig(t *testing.T) {
	root := gitTestRepo(t)
	ctx := context.Background()
	for _, kv := range [][2]string{
		{"credential.helper", "store"},
		{"http.sslVerify", "false"},
		{"core.sshCommand", "evil-ssh"},
	} {
		if _, err := gitWrite(ctx, root, "config", kv[0], kv[1]); err != nil {
			t.Fatal(err)
		}
	}
	overrides, err := gitPushOverrides(ctx, root)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"credential.helper=", "http.sslVerify=true", "core.sshCommand="} {
		if !hasArg(overrides, want) {
			t.Fatalf("push overrides missing %q: %v", want, overrides)
		}
	}
}

func TestRedactGitOutputRemovesSecrets(t *testing.T) {
	secret := gitCredentialSecret{Token: "ghp_secret", Password: "p@ss", PrivateKey: "PRIVATE"}
	out := redactGitOutput("fatal: unable to access https://user:ghp_secret@github.com/x Authorization: Bearer p@ss PRIVATE", secret)
	for _, needle := range []string{"ghp_secret", "p@ss", "PRIVATE"} {
		if strings.Contains(out, needle) {
			t.Fatalf("redaction left %q in %q", needle, out)
		}
	}
}

func hasArg(args []string, value string) bool {
	for _, arg := range args {
		if arg == value || strings.HasSuffix(arg, value) {
			return true
		}
	}
	return false
}

func extractSSHKeyPath(command string) string {
	const marker = `-i "`
	start := strings.Index(command, marker)
	if start < 0 {
		return ""
	}
	rest := command[start+len(marker):]
	end := strings.Index(rest, `"`)
	if end < 0 {
		return ""
	}
	return rest[:end]
}
