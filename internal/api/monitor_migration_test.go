package api

// monitor_migration_test.go —— 迁移链的静态校验（不连库）。
//
// 为什么能在 Go 里测 Python 迁移：alembic 在这里只是一组**文本契约** ——
// revision/down_revision 必须构成单链、0003 必须建出网关实际读写的列。
// 破坏这两点的代价是部署时 `alembic upgrade head` 直接失败（或更糟：起来了
// 但表缺列，rollup 写入一直报错而没人发现）。CI 里跑不起 PG，静态校验是
// 能做的最有价值的那一层。
//
// 只断言"网关用到的列都在"和"链无分叉"，不去比对 DDL 逐字 —— 后者会让
// 任何格式调整都变红，反而促使人改测试而不是看迁移。

import (
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"github.com/Athenavi/chiron/internal/db"
)

// migrationsDir 走与生产同一条解析（config/resources.go）：以前写死
// `../../migrations/versions`，把"测试恰好从 internal/api 运行"当成了前提。
var migrationsDir = db.MigrationsDir()

var (
	migRevisionRe = regexp.MustCompile(`(?m)^revision:\s*str\s*=\s*"([^"]+)"`)
	migDownRe     = regexp.MustCompile(`(?m)^down_revision:[^=\n]*=\s*(?:"([^"]+)"|None)`)
)

// migrationFiles 读出所有迁移文件的 revision / down_revision / 正文。
func migrationFiles(t *testing.T) map[string]struct {
	down string
	body string
} {
	t.Helper()
	files, err := filepath.Glob(filepath.Join(migrationsDir, "*.py"))
	if err != nil || len(files) == 0 {
		t.Fatalf("找不到迁移文件（目录 %s）: %v", migrationsDir, err)
	}
	out := make(map[string]struct {
		down string
		body string
	}, len(files))
	for _, f := range files {
		raw, err := os.ReadFile(f)
		if err != nil {
			t.Fatalf("读迁移 %s 失败: %v", f, err)
		}
		body := string(raw)
		rev := migRevisionRe.FindStringSubmatch(body)
		if rev == nil {
			t.Fatalf("%s 缺少 revision 声明", f)
		}
		downRef := migDownRe.FindStringSubmatch(body)
		down := ""
		if downRef != nil {
			down = downRef[1] // None 时为空
		}
		out[rev[1]] = struct {
			down string
			body string
		}{down: down, body: body}
	}
	return out
}

func TestMonitorMigrationChainSingleHead(t *testing.T) {
	migs := migrationFiles(t)

	downs := make(map[string]bool, len(migs))
	for _, m := range migs {
		if m.down != "" {
			if _, ok := migs[m.down]; !ok {
				t.Fatalf("down_revision 指向不存在的 revision: %q", m.down)
			}
			downs[m.down] = true
		}
	}
	heads := make([]string, 0, 1)
	for rev := range migs {
		if !downs[rev] {
			heads = append(heads, rev)
		}
	}
	if len(heads) != 1 {
		t.Fatalf("迁移链有 %d 个 head（应为 1）: %v", len(heads), heads)
	}
	// 单链：… → 0017_git_credentials → 0018_memory_tombstones
	//       → 0019_im_bots → 0020_im_bot_profiles
	//       → 0021_checkpoint_repo_identity → 0022_checkpoint_lanes
	//       → 0023_checkpoint_git_config → 0024_workspace_isolation
	//       → 0025_git_network_policy → 0026_sessions_list_indexes
	//       → 0027_session_collaboration → 0028_background_jobs
	//       → 0029_retention_indexes → 0030_composition。
	//
	// 这里断言的是**链尾**（head）与关键环节的父子关系。新增迁移时只改这一处 head 断言，
	// 不要退化成"有且仅有一个 head"就收工 —— 那样链在某处被接错时仍然会绿。
	if heads[0] != "0030_composition" {
		t.Fatalf("链头应为 0030_composition，实际 %q", heads[0])
	}
	if migs["0030_composition"].down != "0029_retention_indexes" {
		t.Fatalf("0030 必须接在 0029_retention_indexes 之后，实际 %q", migs["0030_composition"].down)
	}
	if migs["0029_retention_indexes"].down != "0028_background_jobs" {
		t.Fatalf("0029 必须接在 0028_background_jobs 之后，实际 %q", migs["0029_retention_indexes"].down)
	}
	if migs["0028_background_jobs"].down != "0027_session_collaboration" {
		t.Fatalf("0028 必须接在 0027_session_collaboration 之后，实际 %q", migs["0028_background_jobs"].down)
	}
	if migs["0027_session_collaboration"].down != "0026_sessions_list_indexes" {
		t.Fatalf("0027 必须接在 0026_sessions_list_indexes 之后，实际 %q", migs["0027_session_collaboration"].down)
	}
	if migs["0026_sessions_list_indexes"].down != "0025_git_network_policy" {
		t.Fatalf("0026 必须接在 0025_git_network_policy 之后，实际 %q", migs["0026_sessions_list_indexes"].down)
	}
	if migs["0025_git_network_policy"].down != "0024_workspace_isolation" {
		t.Fatalf("0025 必须接在 0024_workspace_isolation 之后，实际 %q", migs["0025_git_network_policy"].down)
	}
	if migs["0024_workspace_isolation"].down != "0023_checkpoint_git_config" {
		t.Fatalf("0024 必须接在 0023_checkpoint_git_config 之后，实际 %q", migs["0024_workspace_isolation"].down)
	}
	if migs["0023_checkpoint_git_config"].down != "0022_checkpoint_lanes" {
		t.Fatalf("0023 必须接在 0022_checkpoint_lanes 之后，实际 %q", migs["0023_checkpoint_git_config"].down)
	}
	if migs["0022_checkpoint_lanes"].down != "0021_checkpoint_repo_identity" {
		t.Fatalf("0022 必须接在 0021_checkpoint_repo_identity 之后，实际 %q", migs["0022_checkpoint_lanes"].down)
	}
	if migs["0021_checkpoint_repo_identity"].down != "0020_im_bot_profiles" {
		t.Fatalf("0021 必须接在 0020_im_bot_profiles 之后，实际 %q", migs["0021_checkpoint_repo_identity"].down)
	}
	if migs["0020_im_bot_profiles"].down != "0019_im_bots" {
		t.Fatalf("0020 必须接在 0019_im_bots 之后，实际 %q", migs["0020_im_bot_profiles"].down)
	}
	if migs["0019_im_bots"].down != "0018_memory_tombstones" {
		t.Fatalf("0019 必须接在 0018_memory_tombstones 之后，实际 %q", migs["0019_im_bots"].down)
	}
	if migs["0018_memory_tombstones"].down != "0017_git_credentials" {
		t.Fatalf("0018 必须接在 0017_git_credentials 之后，实际 %q", migs["0018_memory_tombstones"].down)
	}
	if migs["0017_git_credentials"].down != "0016_kb_content_hash" {
		t.Fatalf("0017 必须接在 0016_kb_content_hash 之后，实际 %q", migs["0017_git_credentials"].down)
	}
	if migs["0016_kb_content_hash"].down != "0015_kb_status_normalize" {
		t.Fatalf("0016 必须接在 0015_kb_status_normalize 之后，实际 %q", migs["0016_kb_content_hash"].down)
	}
	if migs["0015_kb_status_normalize"].down != "0014_kb_index_engine" {
		t.Fatalf("0015 必须接在 0014_kb_index_engine 之后，实际 %q", migs["0015_kb_status_normalize"].down)
	}
	if migs["0014_kb_index_engine"].down != "0013_tenant_identity" {
		t.Fatalf("0014 必须接在 0013_tenant_identity 之后，实际 %q", migs["0014_kb_index_engine"].down)
	}
	if migs["0013_tenant_identity"].down != "0012_session_fold_lineage" {
		t.Fatalf("0013 必须接在 0012_session_fold_lineage 之后，实际 %q", migs["0013_tenant_identity"].down)
	}
	if migs["0012_session_fold_lineage"].down != "0011_project_locator" {
		t.Fatalf("0012 必须接在 0011_project_locator 之后，实际 %q", migs["0012_session_fold_lineage"].down)
	}
	if migs["0011_project_locator"].down != "0010_user_invites" {
		t.Fatalf("0011 必须接在 0010_user_invites 之后，实际 %q", migs["0011_project_locator"].down)
	}
	if migs["0010_user_invites"].down != "0009_personas" {
		t.Fatalf("0010 必须接在 0009_personas 之后，实际 %q", migs["0010_user_invites"].down)
	}
	if migs["0009_personas"].down != "0008_team_accounts" {
		t.Fatalf("0009 必须接在 0008_team_accounts 之后，实际 %q", migs["0009_personas"].down)
	}
	if migs["0008_team_accounts"].down != "0007_metrics_rollup_instance" {
		t.Fatalf("0008 必须接在 0007_metrics_rollup_instance 之后，实际 %q", migs["0008_team_accounts"].down)
	}
	if migs["0006_price_backfill"].down != "0005_share_ops" {
		t.Fatalf("0006_price_backfill 的 down_revision 应为 0005_share_ops，实际 %q", migs["0006_price_backfill"].down)
	}
	if migs["0003_metrics_rollup"].down != "0002_inapp_notifications" {
		t.Fatalf("0003 的 down_revision 被改动了: %q", migs["0003_metrics_rollup"].down)
	}
	if migs["0007_metrics_rollup_instance"].down != "0006_price_backfill" {
		t.Fatalf("0007 必须接在 0006_price_backfill 之后，实际 %q", migs["0007_metrics_rollup_instance"].down)
	}
}

// TestTeamAccountsMigrationShape 钉住 0008：团队模式依赖的状态列必须真的在。
//
// 少任何一列，登录/禁用/首登改密都会在运行期报 "column ... does not exist"，
// 而错误只会出现在日志里 —— 用户看到的是"登录失败"。
func TestTeamAccountsMigrationShape(t *testing.T) {
	migs := migrationFiles(t)
	m, ok := migs["0008_team_accounts"]
	if !ok {
		t.Fatalf("缺少 0008_team_accounts 迁移")
	}
	body := m.body
	for _, frag := range []string{
		"ALTER TABLE public.users",
		"username character varying(64)",
		"nickname character varying(128)",
		"ux_users_tenant_username",
		"status character varying(16)",
		"must_change_password boolean NOT NULL DEFAULT false",
		"password_changed_at timestamp with time zone",
		"last_login_at timestamp with time zone",
		"ix_users_tenant_status",
	} {
		if !strings.Contains(body, frag) {
			t.Fatalf("0008 upgrade 缺少 %q", frag)
		}
	}
	if !strings.Contains(body, "DROP COLUMN IF EXISTS") {
		t.Fatalf("0008 downgrade 必须可重复执行地删列")
	}
}

func TestMonitorMigrationRollupTableShape(t *testing.T) {
	migs := migrationFiles(t)
	m, ok := migs["0003_metrics_rollup"]
	if !ok {
		t.Fatalf("缺少 0003_metrics_rollup 迁移")
	}
	body := m.body
	// upgrade 必须建出网关读写的表与列。
	required := []string{
		"CREATE TABLE public.metrics_rollup_minute",
		"ts_minute timestamp with time zone NOT NULL",
		"route_class text NOT NULL",
		"count bigint NOT NULL",
		"errors bigint NOT NULL",
		"p95_ms double precision",
		"PRIMARY KEY (ts_minute, route_class)",
	}
	for _, frag := range required {
		if !strings.Contains(body, frag) {
			t.Fatalf("0003 upgrade 缺少 %q", frag)
		}
	}
	// downgrade 必须能回滚（可重复执行用 IF EXISTS）。
	if !strings.Contains(body, "DROP TABLE IF EXISTS public.metrics_rollup_minute") {
		t.Fatalf("0003 downgrade 必须 DROP TABLE IF EXISTS metrics_rollup_minute")
	}
	// revision 标识本身不能被改动 —— 后续迁移依赖它。
	if !strings.Contains(body, `revision: str = "0003_metrics_rollup"`) {
		t.Fatalf("0003 的 revision 标识被改动了")
	}
}

// TestMonitorMigrationRollupInstanceColumn 钉住 0007：instance 列存在、默认空串
// （存量行不必回填），且 downgrade 可重复执行。
//
// 该迁移原编号 0006，与价格回填的 0006 撞号后重编号为 0007（见提交
// "迁移 0006 重编号为 0007 保持单链"）。测试必须跟着 revision 走，
// 否则链本身是对的、门禁却永远红着。
//
// 少这一列时 rollup 写入会在运行期报 "column instance does not exist" ——
// 表现为监控历史永远为空，而错误只出现在日志里。
func TestMonitorMigrationRollupInstanceColumn(t *testing.T) {
	migs := migrationFiles(t)
	m, ok := migs["0007_metrics_rollup_instance"]
	if !ok {
		t.Fatalf("缺少 0007_metrics_rollup_instance 迁移")
	}
	body := m.body
	for _, frag := range []string{
		"ALTER TABLE public.metrics_rollup_minute",
		"ADD COLUMN IF NOT EXISTS instance text NOT NULL DEFAULT ''",
	} {
		if !strings.Contains(body, frag) {
			t.Fatalf("0007 upgrade 缺少 %q", frag)
		}
	}
	if !strings.Contains(body, "DROP COLUMN IF EXISTS instance") {
		t.Fatalf("0007 downgrade 必须可重复执行地删列")
	}
	if !strings.Contains(body, `revision: str = "0007_metrics_rollup_instance"`) {
		t.Fatalf("0007 的 revision 标识被改动了")
	}
}
