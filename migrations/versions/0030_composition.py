"""组合（Composition）持久化 —— 「万物皆插件」S1。

## 为什么现在建表

S0 只落了声明层与解析器（纯函数）。S1 要让会话记住自己选中的组合，并给 S3 的
声明管理面留出落点：

- `unified_sessions` 与 `sessions` 各追加三个**可空**列：`composition_id` /
  `composition_revision` / `kernel`。前者是统一执行器会话，后者是桌面/对话会话
  （`/v1/conversations` 创建）——两套表不互相同步，组合选择必须两边都落。旧会话
  保持 NULL，运行时继续按历史 `mode` 列映射（`code` → `code`，其余 → `standard`）；
  不回填、不改写既有 `mode`，开关关闭时零行为变化。
- `compositions` 按作用域存放声明式记录：`deployment`（tenant/user 为 NULL）、
  `tenant`、`user`。`spec` 存声明 JSON（字段白名单由 `app/composition/schema.py`
  解析时校验）；`revision` 用于派生组合的 `base_revision` 显式同步与 `outdated`
  判定。内置 `standard` / `code` 不入库 —— 它们随代码发布，库里的记录只做覆盖/派生。

## 作用域与唯一性

`tenant_id` / `user_id` 可空，PG 的唯一约束默认不把 NULL 视作相等；因此同一作用域内
`id` 的唯一性用表达式唯一索引 `ux_compositions_scope_id` 保证（NULL 归一成 0 / ''）。
`compositions_scope_shape_check` 把三种作用域的 (tenant_id, user_id) 组合钉死，避免
出现「部署级却带 tenant_id」这类无法解释的行。

## 回滚

只删除本次新增的索引/列/表；已有会话数据不动。
"""

from __future__ import annotations

from alembic import op

revision: str = "0030_composition"
down_revision: str = "0029_retention_indexes"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        """CREATE TABLE IF NOT EXISTS public.compositions
        (
            row_id
            character
            varying
           (
            36
           ) NOT NULL DEFAULT gen_random_uuid
           (
           )::text,
            id character varying
           (
               64
           ) NOT NULL,
            scope character varying
           (
               16
           ) NOT NULL,
            tenant_id smallint,
            user_id character varying
           (
               36
           ),
            name character varying
           (
               120
           ) NOT NULL DEFAULT '',
            description character varying
           (
               2000
           ) NOT NULL DEFAULT '',
            spec jsonb NOT NULL DEFAULT '{}'::jsonb,
            revision integer NOT NULL DEFAULT 1,
            enabled boolean NOT NULL DEFAULT true,
            created_at timestamp with time zone NOT NULL DEFAULT now(),
            updated_at timestamp
                                 with time zone NOT NULL DEFAULT now(),
            CONSTRAINT compositions_pkey PRIMARY KEY
           (
               row_id
           ),
            CONSTRAINT compositions_scope_check CHECK
           (
               scope
               IN
           (
               'deployment',
               'tenant',
               'user'
           )),
            CONSTRAINT compositions_scope_shape_check CHECK
           (
           (
               scope =
               'deployment'
               AND
               tenant_id
               IS
               NULL
               AND
               user_id
               IS
               NULL
           )
            OR
           (
               scope =
               'tenant'
               AND
               tenant_id
               IS
               NOT
               NULL
               AND
               user_id
               IS
               NULL
           )
            OR
           (
               scope =
               'user'
               AND
               tenant_id
               IS
               NOT
               NULL
               AND
               user_id
               IS
               NOT
               NULL
           )
            ),
            CONSTRAINT compositions_tenant_id_fkey FOREIGN KEY
           (
               tenant_id
           )
            REFERENCES public.tenants
           (
               id
           )
                                 ON DELETE CASCADE
            )"""
    )
    op.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS ux_compositions_scope_id "
        "ON public.compositions (scope, COALESCE(tenant_id, 0::smallint), "
        "COALESCE(user_id, ''::character varying), id)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_compositions_tenant_scope "
        "ON public.compositions (tenant_id, scope)"
    )
    op.execute(
        "ALTER TABLE public.unified_sessions "
        "ADD COLUMN IF NOT EXISTS composition_id character varying(64)"
    )
    op.execute(
        "ALTER TABLE public.unified_sessions "
        "ADD COLUMN IF NOT EXISTS composition_revision integer"
    )
    op.execute(
        "ALTER TABLE public.unified_sessions "
        "ADD COLUMN IF NOT EXISTS kernel character varying(64)"
    )
    op.execute(
        "ALTER TABLE public.sessions "
        "ADD COLUMN IF NOT EXISTS composition_id character varying(64)"
    )
    op.execute(
        "ALTER TABLE public.sessions "
        "ADD COLUMN IF NOT EXISTS composition_revision integer"
    )
    op.execute(
        "ALTER TABLE public.sessions "
        "ADD COLUMN IF NOT EXISTS kernel character varying(64)"
    )


def downgrade() -> None:
    op.execute("ALTER TABLE public.sessions DROP COLUMN IF EXISTS kernel")
    op.execute("ALTER TABLE public.sessions DROP COLUMN IF EXISTS composition_revision")
    op.execute("ALTER TABLE public.sessions DROP COLUMN IF EXISTS composition_id")
    op.execute("ALTER TABLE public.unified_sessions DROP COLUMN IF EXISTS kernel")
    op.execute("ALTER TABLE public.unified_sessions DROP COLUMN IF EXISTS composition_revision")
    op.execute("ALTER TABLE public.unified_sessions DROP COLUMN IF EXISTS composition_id")
    op.execute("DROP INDEX IF EXISTS public.ix_compositions_tenant_scope")
    op.execute("DROP INDEX IF EXISTS public.ux_compositions_scope_id")
    op.execute("DROP TABLE IF EXISTS public.compositions")
