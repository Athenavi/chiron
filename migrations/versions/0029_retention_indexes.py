"""保留期清理索引（OPS-2）。

## 为什么新增

retention 清理按时间范围扫描三张业务表，先核对既有索引：

- `audit_logs` 已有 `ix_audit_logs_created (created_at DESC)`（0001 基线），
  `WHERE created_at < $1` 的范围扫描可复用，不重复建；
- `media_assets` 只有 `(user_id, parent_id)`，`DELETE ... WHERE created_at < $1` 会全表扫描
  —— 新增 `ix_media_assets_created (created_at)`；
- `knowledge_documents` 只有 `(knowledge_base_id, status)`，引擎 GC 的
  `WHERE created_at < $1 ORDER BY created_at LIMIT $2` 需要按时间有序取批
  —— 新增 `ix_knowledge_documents_created (created_at)`。

索引不改变“只按时间”的清理口径，也不加任何约束。

## 幂等与回滚

`CREATE INDEX IF NOT EXISTS` / `DROP INDEX IF EXISTS`；回滚只删这两个索引，不动数据。
"""

from __future__ import annotations

from alembic import op

revision: str = "0029_retention_indexes"
down_revision: str = "0028_background_jobs"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_media_assets_created "
        "ON public.media_assets USING btree (created_at)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_knowledge_documents_created "
        "ON public.knowledge_documents USING btree (created_at)"
    )


def downgrade() -> None:
    op.execute("DROP INDEX IF EXISTS public.ix_knowledge_documents_created")
    op.execute("DROP INDEX IF EXISTS public.ix_media_assets_created")
