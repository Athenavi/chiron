package api

import "testing"

// 仓库身份必须参与 id：seq 是会话内序号，普通目录 git init / 项目迁移后
// 序号会从 1 重来；不带 repo_key 会与旧检查点撞主键，UPSERT 随后覆盖旧点。
func TestCheckpointIDIncludesRepoKey(t *testing.T) {
	base := checkpointID("s1", 1, "pre_turn", "")
	withKey := checkpointID("s1", 1, "pre_turn", "abc123")
	otherKey := checkpointID("s1", 1, "pre_turn", "def456")

	if base == withKey {
		t.Fatal("repo_key must change the checkpoint id")
	}
	if withKey == otherKey {
		t.Fatal("different repos must produce different ids")
	}
	// 同一输入必须稳定：重复上报要命中同一行。
	if checkpointID("s1", 1, "pre_turn", "abc123") != withKey {
		t.Fatal("checkpoint id must be deterministic")
	}
	// 老引擎不传 repo_key 时保持旧格式（升级前的失败记录重试仍能命中）。
	legacy := checkpointID("s1", 1, "pre_turn", "")
	if legacy != checkpointID("s1", 1, "pre_turn", "") {
		t.Fatal("legacy id must be stable")
	}
}

func TestCheckpointLaneIDStableAndBranchScoped(t *testing.T) {
	base := checkpointLaneID("ws", "repo", "main", "")
	if len(base) != 32 {
		t.Fatalf("lane id length = %d, want 32", len(base))
	}
	if checkpointLaneID("ws", "repo", "main", "") != base {
		t.Fatal("lane id must be deterministic")
	}
	if checkpointLaneID("ws", "repo", "feature", "") == base {
		t.Fatal("different branches must have different lanes")
	}
	if checkpointLaneID("ws", "repo2", "main", "") == base {
		t.Fatal("different repos must have different lanes")
	}
	if checkpointLaneID("ws", "repo", "", "abc") == base {
		t.Fatal("detached HEAD must be a separate lane")
	}
}

func TestCheckpointTransitionIDStable(t *testing.T) {
	a := checkpointTransitionID("from", "to")
	if a != checkpointTransitionID("from", "to") {
		t.Fatal("transition id must be deterministic")
	}
	if a == checkpointTransitionID("to", "from") {
		t.Fatal("direction must be part of the transition id")
	}
}
