"""检查点 v2：分支车道、段、转移边、D+ raw 与文件系统元数据。

实现与不变量见 `internal/api/checkpoint_restore.go` 与 `python-engine/app/agent/git_checkpoint.py`。
本迁移只做结构与回填，不改变现有读写路径：

- `checkpoint_lanes`：按 `(workspace, repo_key, branch, detached_sha)` 分支车道；
- `checkpoint_transitions`：lane 之间的切换边；
- `project_checkpoints` 扩列：lane/segment/trigger/parent/branch/head；
- `checkpoint_raw_files`：D+ 敏感文件原始字节；
- `checkpoint_fs_metadata`：空目录/mtime/ACL/ADS/硬链接；
- `project_checkpoint_settings`：暂存区偏好、filter 信任、额外黑名单、元数据层级。

老数据回填：
- lane 由 `repo_key + branch_name` 派生；
- `segment_id=0`、`trigger=kind`、`head_before/head_after=head_sha`；
- `parent_node_id` 按同 lane 内 `created_at, seq` 的前一个节点；
- 不同 lane 的相邻节点补一条 `detected_switch` 边。
"""

from __future__ import annotations

from alembic import op

revision: str = "0022_checkpoint_lanes"
down_revision: str = "0021_checkpoint_repo_identity"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        """
        CREATE TABLE IF NOT EXISTS checkpoint_lanes (
            id varchar(64) PRIMARY KEY,
            tenant_id smallint NOT NULL,
            user_id varchar(36),
            workspace_id varchar(64) NOT NULL,
            repo_key varchar(64) NOT NULL DEFAULT '',
            branch_name varchar(255) NOT NULL DEFAULT '',
            detached_sha varchar(64) NOT NULL DEFAULT '',
            created_at timestamptz NOT NULL DEFAULT now(),
            last_seen_at timestamptz NOT NULL DEFAULT now(),
            UNIQUE (workspace_id, repo_key, branch_name, detached_sha)
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_lanes_workspace "
        "ON checkpoint_lanes (workspace_id, created_at DESC)"
    )

    op.execute(
        """
        CREATE TABLE IF NOT EXISTS checkpoint_transitions (
            id varchar(64) PRIMARY KEY,
            tenant_id smallint NOT NULL,
            workspace_id varchar(64) NOT NULL,
            from_node_id varchar(64),
            to_node_id varchar(64),
            kind varchar(32) NOT NULL,
            from_branch varchar(255) NOT NULL DEFAULT '',
            to_branch varchar(255) NOT NULL DEFAULT '',
            from_head varchar(64) NOT NULL DEFAULT '',
            to_head varchar(64) NOT NULL DEFAULT '',
            detected_by varchar(16) NOT NULL DEFAULT '',
            created_at timestamptz NOT NULL DEFAULT now()
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_transitions_project "
        "ON checkpoint_transitions (workspace_id, created_at DESC)"
    )

    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS lane_id varchar(64)"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS segment_id integer NOT NULL DEFAULT 0"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS trigger varchar(32) NOT NULL DEFAULT 'pre_turn'"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS parent_node_id varchar(64)"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS branch_from varchar(255) NOT NULL DEFAULT ''"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS head_before varchar(64) NOT NULL DEFAULT ''"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS head_after varchar(64) NOT NULL DEFAULT ''"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS branch_changed boolean NOT NULL DEFAULT false"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS exactness varchar(16) NOT NULL DEFAULT 'legacy'"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_nodes_lane "
        "ON project_checkpoints (lane_id, created_at DESC)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_nodes_project "
        "ON project_checkpoints (workspace_id, created_at DESC)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_nodes_parent "
        "ON project_checkpoints (parent_node_id)"
    )

    op.execute(
        """
        CREATE TABLE IF NOT EXISTS checkpoint_raw_files (
            checkpoint_id varchar(64) NOT NULL
                REFERENCES project_checkpoints(id) ON DELETE CASCADE,
            path varchar(1024) NOT NULL,
            sha256 varchar(64) NOT NULL,
            mode varchar(8) NOT NULL DEFAULT '100644',
            size bigint NOT NULL DEFAULT 0,
            PRIMARY KEY (checkpoint_id, path)
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_raw_sha "
        "ON checkpoint_raw_files (sha256)"
    )

    op.execute(
        """
        CREATE TABLE IF NOT EXISTS checkpoint_fs_metadata (
            checkpoint_id varchar(64) NOT NULL
                REFERENCES project_checkpoints(id) ON DELETE CASCADE,
            path varchar(1024) NOT NULL,
            kind varchar(16) NOT NULL,
            mode integer NOT NULL DEFAULT 0,
            size bigint NOT NULL DEFAULT 0,
            mtime_ns bigint,
            acl_sha256 varchar(64),
            ads_manifest jsonb,
            link_group varchar(64),
            PRIMARY KEY (checkpoint_id, path)
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_checkpoint_fs_link_group "
        "ON checkpoint_fs_metadata (link_group)"
    )

    op.execute(
        """
        CREATE TABLE IF NOT EXISTS project_checkpoint_settings (
            workspace_id varchar(64) PRIMARY KEY,
            index_mode varchar(24) NOT NULL DEFAULT 'ask',
            trust_filters boolean NOT NULL DEFAULT false,
            extra_blacklist jsonb NOT NULL DEFAULT '[]'::jsonb,
            metadata_tier smallint NOT NULL DEFAULT 1,
            updated_at timestamptz NOT NULL DEFAULT now()
        )
        """
    )

    # ── 回填 ─────────────────────────────────────────────────────────────
    op.execute(
        """
        INSERT INTO checkpoint_lanes
            (id, tenant_id, user_id, workspace_id, repo_key, branch_name, detached_sha,
             created_at, last_seen_at)
        SELECT md5(concat_ws('|', workspace_id, coalesce(repo_key,''),
                             coalesce(branch_name,''),
                             CASE WHEN coalesce(branch_name,'') = ''
                                       AND coalesce(head_sha,'') <> ''
                                  THEN coalesce(head_sha,'') ELSE '' END)),
               min(tenant_id), min(user_id), workspace_id, coalesce(repo_key,''),
               coalesce(branch_name,''),
               CASE WHEN coalesce(branch_name,'') = ''
                         AND coalesce(head_sha,'') <> ''
                    THEN coalesce(head_sha,'') ELSE '' END,
               min(created_at), max(created_at)
          FROM project_checkpoints
         GROUP BY workspace_id, repo_key, branch_name,
                  CASE WHEN coalesce(branch_name,'') = ''
                            AND coalesce(head_sha,'') <> ''
                       THEN coalesce(head_sha,'') ELSE '' END
        ON CONFLICT (workspace_id, repo_key, branch_name, detached_sha) DO NOTHING
        """
    )
    op.execute(
        """
        UPDATE project_checkpoints c
           SET lane_id = md5(concat_ws('|', c.workspace_id, coalesce(c.repo_key,''),
                                       coalesce(c.branch_name,''),
                                       CASE WHEN coalesce(c.branch_name,'') = ''
                                                 AND coalesce(c.head_sha,'') <> ''
                                            THEN coalesce(c.head_sha,'') ELSE '' END)),
               trigger = CASE c.kind
                             WHEN 'pre_turn' THEN 'pre_turn'
                             WHEN 'post_turn' THEN 'post_turn'
                             WHEN 'pre_restore' THEN 'pre_restore'
                             ELSE c.kind
                         END,
               head_before = coalesce(c.head_sha,''),
               head_after = coalesce(c.head_sha,'')
         WHERE c.lane_id IS NULL
        """
    )

    # 同 lane 的父节点
    op.execute(
        """
        WITH ordered AS (
            SELECT id,
                   lag(id) OVER (
                       PARTITION BY lane_id
                       ORDER BY created_at, seq
                   ) AS prev_id
              FROM project_checkpoints
             WHERE lane_id IS NOT NULL
        )
        UPDATE project_checkpoints c
           SET parent_node_id = o.prev_id
          FROM ordered o
         WHERE c.id = o.id
           AND c.parent_node_id IS NULL
           AND o.prev_id IS NOT NULL
        """
    )

    # 不同 lane 的相邻节点补一条 detected_switch 边
    op.execute(
        """
        WITH ordered AS (
            SELECT id, lane_id, branch_name, coalesce(head_sha,'') AS head_sha,
                   tenant_id, workspace_id, created_at,
                   lag(id) OVER (
                       PARTITION BY session_id
                       ORDER BY created_at, seq
                   ) AS prev_id,
                   lag(lane_id) OVER (
                       PARTITION BY session_id
                       ORDER BY created_at, seq
                   ) AS prev_lane,
                   lag(branch_name) OVER (
                       PARTITION BY session_id
                       ORDER BY created_at, seq
                   ) AS prev_branch,
                   lag(coalesce(head_sha,'')) OVER (
                       PARTITION BY session_id
                       ORDER BY created_at, seq
                   ) AS prev_head
              FROM project_checkpoints
             WHERE lane_id IS NOT NULL
        )
        INSERT INTO checkpoint_transitions
            (id, tenant_id, workspace_id, from_node_id, to_node_id, kind,
             from_branch, to_branch, from_head, to_head, detected_by, created_at)
        SELECT md5(concat_ws('|', prev_id, id, 'detected_switch')),
               tenant_id, workspace_id, prev_id, id, 'detected_switch',
               coalesce(prev_branch,''), coalesce(branch_name,''),
               coalesce(prev_head,''), head_sha, 'external', created_at
          FROM ordered
         WHERE prev_id IS NOT NULL
           AND prev_lane IS DISTINCT FROM lane_id
        ON CONFLICT (id) DO NOTHING
        """
    )


def downgrade() -> None:
    op.execute("DROP TABLE IF EXISTS project_checkpoint_settings")
    op.execute("DROP TABLE IF EXISTS checkpoint_fs_metadata")
    op.execute("DROP TABLE IF EXISTS checkpoint_raw_files")
    op.execute("DROP TABLE IF EXISTS checkpoint_transitions")
    op.execute("DROP TABLE IF EXISTS checkpoint_lanes")
    op.execute("DROP INDEX IF EXISTS ix_checkpoint_nodes_parent")
    op.execute("DROP INDEX IF EXISTS ix_checkpoint_nodes_project")
    op.execute("DROP INDEX IF EXISTS ix_checkpoint_nodes_lane")
    for column in (
        "exactness",
        "branch_changed",
        "head_after",
        "head_before",
        "branch_from",
        "parent_node_id",
        "trigger",
        "segment_id",
        "lane_id",
    ):
        op.execute(
            f"ALTER TABLE project_checkpoints DROP COLUMN IF EXISTS {column}"
        )
