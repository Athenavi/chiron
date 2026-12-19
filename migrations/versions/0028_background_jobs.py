"""后台作业历史持久化（BG-4）。

## 为什么新增表

此前 `run_in_background` 的作业元数据、结果与按会话索引只存在 Redis，并统一设置 24h
TTL；Redis 重启、逐出或超过 TTL 后历史就消失。把作业历史落到 PostgreSQL 后，列表与
单条查询可跨引擎重启继续返回，Redis 只保留热缓存、实时索引与 kill 标志，不再承担
长期保存职责。

## 归属与清理

`background_jobs.session_id` 外键指向 `sessions(id)` 且 `ON DELETE CASCADE`：删会话时
同步移除其作业历史，避免孤儿数据被后续查询绕过归属检查。`tenant_id`、`user_id` 记录
实际发起者，不建用户外键；读取仍由网关先校验会话访问权。清理只按
`COALESCE(finished_at, created_at)` 的 retention 口径执行，并为该表达式建索引。
"""

from __future__ import annotations

from alembic import op

revision: str = "0028_background_jobs"
down_revision: str = "0027_session_collaboration"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        """
        CREATE TABLE IF NOT EXISTS public.background_jobs
        (
            job_id
            character
            varying
        (
            64
        ) NOT NULL,
            tenant_id smallint DEFAULT 0 NOT NULL,
            session_id character varying
        (
            36
        ) NOT NULL,
            user_id character varying
        (
            36
        ) DEFAULT '':: character varying NOT NULL,
            command text DEFAULT '' NOT NULL,
            status character varying
        (
            16
        ) DEFAULT 'running' NOT NULL,
            exit_code integer,
            output text DEFAULT '' NOT NULL,
            output_truncated boolean DEFAULT false NOT NULL,
            error text DEFAULT '' NOT NULL,
            created_at timestamp with time zone DEFAULT now() NOT NULL,
            updated_at timestamp
                                 with time zone DEFAULT now() NOT NULL,
            finished_at timestamp
                                 with time zone,
                                     CONSTRAINT background_jobs_pkey PRIMARY KEY (job_id),
            CONSTRAINT background_jobs_session_fk FOREIGN KEY
        (
            session_id
        )
            REFERENCES public.sessions
        (
            id
        )
                                 ON DELETE CASCADE
            )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_background_jobs_session_created "
        "ON public.background_jobs (session_id, created_at DESC)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_background_jobs_retention "
        "ON public.background_jobs ((COALESCE(finished_at, created_at)))"
    )


def downgrade() -> None:
    op.execute("DROP TABLE IF EXISTS public.background_jobs")
