package api

import "testing"

func TestIsolationPolicyDefaultsAndValidation(t *testing.T) {
	cfg := defaultIsolation()
	if cfg.WorkspaceMode != WorkspaceModeNone {
		t.Fatalf("默认工作区模式应为 none，实际 %q", cfg.WorkspaceMode)
	}
	if cfg.NetworkPolicy != NetworkPolicyDefault {
		t.Fatalf("默认网络策略应为 default，实际 %q", cfg.NetworkPolicy)
	}
	if cfg.CredentialPolicy != CredentialPolicyStandard {
		t.Fatalf("默认凭证策略应为 standard，实际 %q", cfg.CredentialPolicy)
	}

	for _, value := range []string{WorkspaceModeNone, WorkspaceModeShadow} {
		if !validWorkspaceMode(value) {
			t.Fatalf("%q 应为合法工作区模式", value)
		}
	}
	if validWorkspaceMode("job") || validWorkspaceMode("low_il") {
		t.Fatal("旧的四挡值不应再被接受")
	}
	if !validNetworkPolicy(NetworkPolicyOffline) || validNetworkPolicy("allowlist") {
		t.Fatal("网络策略只接受 default/offline（allowlist 属 P2）")
	}
	if !validCredentialPolicy(CredentialPolicyIsolated) || validCredentialPolicy("strict") {
		t.Fatal("凭证策略只接受 standard/isolated（strict 属 P2）")
	}
}

func TestIsolationContextShape(t *testing.T) {
	ctx := isolationContext(isolationConfig{
		NetworkPolicy:     NetworkPolicyOffline,
		CredentialPolicy:  CredentialPolicyIsolated,
		SourceNetwork:     "project",
		SourceCredentials: "session",
	})
	if ctx["network"] != NetworkPolicyOffline {
		t.Fatalf("network 未透传: %#v", ctx["network"])
	}
	if ctx["credentials"] != CredentialPolicyIsolated {
		t.Fatalf("credentials 未透传: %#v", ctx["credentials"])
	}
	if ctx["source_network"] != "project" || ctx["source_credentials"] != "session" {
		t.Fatalf("来源字段未透传: %#v", ctx)
	}
}

// git 网络命令是独立一挡：默认 allow，且不吃 network 策略的影响。
//
// 这条守在"默认值"上，因为它是这次剥离的**唯一约定**：如果哪天有人把
// defaultIsolation 的 GitNetwork 改回 deny（历史行为），用户会在完全没改设置的情况下
// 发现 `git fetch` 又开始失败 —— 而界面上的"网络：默认"毫无变化。
func TestGitNetworkDefaultsToAllowAndStaysIndependent(t *testing.T) {
	cfg := defaultIsolation()
	if cfg.GitNetwork != GitNetworkAllow {
		t.Fatalf("git 网络命令默认应为 allow，实际 %q", cfg.GitNetwork)
	}
	if cfg.SourceGitNetwork != "global" {
		t.Fatalf("来源应默认 global，实际 %q", cfg.SourceGitNetwork)
	}

	for _, value := range []string{GitNetworkAllow, GitNetworkDeny} {
		if !validGitNetwork(value) {
			t.Fatalf("%q 应为合法的 git 网络取值", value)
		}
	}
	if validGitNetwork("never") || validGitNetwork("") {
		t.Fatal("git 网络只接受 allow/deny")
	}

	// offline + git=allow 必须同时成立：两者互不影响是这次改造的核心。
	ctx := isolationContext(isolationConfig{
		NetworkPolicy:     NetworkPolicyOffline,
		CredentialPolicy:  CredentialPolicyStandard,
		GitNetwork:        GitNetworkAllow,
		SourceNetwork:     "global",
		SourceCredentials: "global",
		SourceGitNetwork:  "project",
	})
	if ctx["network"] != NetworkPolicyOffline {
		t.Fatalf("network 未透传: %#v", ctx["network"])
	}
	if ctx["git_network"] != GitNetworkAllow {
		t.Fatalf("git_network 未透传: %#v", ctx["git_network"])
	}
	if ctx["source_git_network"] != "project" {
		t.Fatalf("source_git_network 未透传: %#v", ctx["source_git_network"])
	}
}
