"""sessions 列表查询的复合索引。

`sessions` 是会话列表、最近活动、项目未归属会话这几个高频入口的事实源，但基线只
建了 ``ix_sessions_parent_session_id`` 与 ``ix_sessions_tag`` 两个索引 —— 上面三处
查询全部退化成「按条件扫全表 + 排序」，会话数一涨就是最先被感知到的慢接口。

补两个索引，分别贴各自的查询形态：

- ``ix_sessions_tenant_user_updated``（tenant_id, user_id, updated_at DESC）
  服务 ``WHERE tenant_id = $1 AND user_id = $2 ORDER BY updated_at DESC``：
  ``internal/api/activities.go`` 的最近活动 UNION 子查询、
  ``internal/api/sessionmap_projects.go`` 的未归属会话列表。
- ``ix_sessions_user_pinned_updated``（user_id, pinned DESC, updated_at DESC）
  服务 ``WHERE user_id = $1 ORDER BY pinned DESC, updated_at DESC``：
  ``internal/session/manager_crud.go`` 的 ``ListSessions``（会话列表主查询）。
  pinned 放进索引不是为了过滤（它只有两个值），而是作为**排序键**让「置顶的在前」
  直接由索引顺序给出，省掉一次 Sort。

两个索引不能合并成一个：PostgreSQL 只认最左前缀，``(user_id, ...)`` 喂不了
``WHERE tenant_id = ... AND user_id = ...`` 的组合，反过来也一样。而 ``ListSessions``
的 WHERE 里没有 tenant_id（老接口只按 user_id 查），所以它需要自己的那个。

不用 ``CONCURRENTLY``：迁移整体跑在事务里（见 ``migrations/env.py`` 的
``begin_transaction``），而 ``CREATE INDEX CONCURRENTLY`` 不能进事务块；首发部署在
空库上建索引也不存在锁表时长问题。

Revision ID: 0026_sessions_list_indexes
Revises: 0025_git_network_policy
"""

from __future__ import annotations

from alembic import op

revision: str = "0026_sessions_list_indexes"
down_revision: str = "0025_git_network_policy"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_sessions_tenant_user_updated "
        "ON sessions (tenant_id, user_id, updated_at DESC)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_sessions_user_pinned_updated "
        "ON sessions (user_id, pinned DESC, updated_at DESC)"
    )


def downgrade() -> None:
    op.execute("DROP INDEX IF EXISTS ix_sessions_user_pinned_updated")
    op.execute("DROP INDEX IF EXISTS ix_sessions_tenant_user_updated")
