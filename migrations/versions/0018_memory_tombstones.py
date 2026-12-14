"""记忆软删 + 到期硬删（N10）。

删除不再是即时 `DELETE`：先把行标成 `status='deleted'` 并记下 `deleted_at` /
`purge_after`。所有列表与检索只读 `status='active'`，因此 tombstone 在写入瞬间
就退出召回；到期后由清除路径（或下次列表时的机会式清理）真正删行。

`purge_after` 必须可索引：清除任务按 `(tenant_id, user_id, purge_after)` 扫描，
没有索引就会退化成全表扫。用部分索引只覆盖 tombstone，成本与表大小解耦。

之所以把 `deleted_at` 与 `purge_after` 分开：前者是审计事实（什么时候删的），
后者是策略（保留多久）。保留期调整只改 `purge_after`，不会篡改"删除时间"。
"""

from __future__ import annotations

from alembic import op

revision: str = "0018_memory_tombstones"
down_revision: str = "0017_git_credentials"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE user_memory_entries "
        "ADD COLUMN IF NOT EXISTS deleted_at timestamp with time zone"
    )
    op.execute(
        "ALTER TABLE user_memory_entries "
        "ADD COLUMN IF NOT EXISTS purge_after timestamp with time zone"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_user_memory_entries_purge_after "
        "ON user_memory_entries (tenant_id, user_id, purge_after) "
        "WHERE status = 'deleted'"
    )


def downgrade() -> None:
    op.execute("DROP INDEX IF EXISTS ix_user_memory_entries_purge_after")
    op.execute(
        "ALTER TABLE user_memory_entries DROP COLUMN IF EXISTS purge_after"
    )
    op.execute(
        "ALTER TABLE user_memory_entries DROP COLUMN IF EXISTS deleted_at"
    )
