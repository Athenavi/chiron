"""检查点：记录建点时刻的 EOL 相关 Git 配置（D+ 配置重放）。

## 为什么需要

回滚用 ``git cat-file --filters`` 把 blob 还原成"工作区应有的字节"，这一步会读
**当前**仓库配置。用户在两次检查点之间改了 ``core.autocrlf`` 之后，同一棵树会
还原出不同的换行符 —— ``git status`` 立刻变脏，且不是用户改的。

因此建点时把 ``core.autocrlf`` / ``core.eol`` / ``core.safecrlf`` 记下来，回滚时
用 ``git -c`` 重放。用 jsonb 而不是三列：后续要补 ``core.symlinks`` 等配置时不必
再加迁移。

老数据留空对象，表示"没有记录"——回滚退回当前配置，行为与升级前一致。

Revision ID: 0023_checkpoint_git_config
Revises: 0022_checkpoint_lanes
"""

from __future__ import annotations

from alembic import op

revision: str = "0023_checkpoint_git_config"
down_revision: str = "0022_checkpoint_lanes"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS git_config jsonb NOT NULL DEFAULT '{}'::jsonb"
    )


def downgrade() -> None:
    op.execute("ALTER TABLE project_checkpoints DROP COLUMN IF EXISTS git_config")
