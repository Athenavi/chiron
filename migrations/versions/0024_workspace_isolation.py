"""工作区/网络/凭证隔离属性。

影子工作区按项目创建，但开关是设备级设置（``system_settings`` 的
``workspace_isolation`` 分类），所以本迁移不新增 ``workspace_mode`` 列。

网络/凭证是**项目默认 + 会话覆盖**的两个独立属性：

- ``session_map_workspaces.network_policy`` / ``credential_policy``：
  ``inherit`` = 跟全局默认；
- ``sessions.network_policy`` / ``credential_policy``：NULL = 跟项目默认。

默认值刻意与升级前行为一致（``inherit`` → 全局 ``default`` / ``standard``）。

Revision ID: 0024_workspace_isolation
Revises: 0023_checkpoint_git_config
"""

from __future__ import annotations

from alembic import op

revision: str = "0024_workspace_isolation"
down_revision: str = "0023_checkpoint_git_config"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE session_map_workspaces "
        "ADD COLUMN IF NOT EXISTS network_policy varchar(16) NOT NULL DEFAULT 'inherit'"
    )
    op.execute(
        "ALTER TABLE session_map_workspaces "
        "ADD COLUMN IF NOT EXISTS credential_policy varchar(16) NOT NULL DEFAULT 'inherit'"
    )
    op.execute(
        "ALTER TABLE sessions "
        "ADD COLUMN IF NOT EXISTS network_policy varchar(16)"
    )
    op.execute(
        "ALTER TABLE sessions "
        "ADD COLUMN IF NOT EXISTS credential_policy varchar(16)"
    )


def downgrade() -> None:
    op.execute("ALTER TABLE sessions DROP COLUMN IF EXISTS credential_policy")
    op.execute("ALTER TABLE sessions DROP COLUMN IF EXISTS network_policy")
    op.execute(
        "ALTER TABLE session_map_workspaces DROP COLUMN IF EXISTS credential_policy"
    )
    op.execute(
        "ALTER TABLE session_map_workspaces DROP COLUMN IF EXISTS network_policy"
    )
