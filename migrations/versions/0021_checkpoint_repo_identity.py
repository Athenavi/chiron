"""检查点仓库身份：backend + repo_key。

- ``backend``：``git``（用户仓库）或 ``plain``（普通目录的影子裸仓库）。
  普通目录后来执行 ``git init`` 时，旧快照仍在影子仓库里；回滚必须按建点时的
  backend 找对象库，否则所有旧还原点会突然不可用。
- ``repo_key``：对象库位置的散列。项目被移到另一个仓库/目录后，回滚可以明确
  拒绝，而不是去新仓库里找一个不存在的 tree；网关也用它区分同名会话在不同
  仓库里的检查点，避免 seq 重排时互相覆盖。

两列都允许为空：升级前创建的检查点没有这些信息，读取端保持旧探测逻辑。
"""

from __future__ import annotations

from alembic import op

revision: str = "0021_checkpoint_repo_identity"
down_revision: str = "0020_im_bot_profiles"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS backend varchar(16) DEFAULT ''::varchar NOT NULL"
    )
    op.execute(
        "ALTER TABLE project_checkpoints "
        "ADD COLUMN IF NOT EXISTS repo_key varchar(64)"
    )


def downgrade() -> None:
    op.execute("ALTER TABLE project_checkpoints DROP COLUMN IF EXISTS repo_key")
    op.execute("ALTER TABLE project_checkpoints DROP COLUMN IF EXISTS backend")
