"""会话协作成员与作者归属（F11）。

## 为什么不复制会话

协作会话是同一个 `sessions.id` 上的多人视图：对话、SSE、工具调用与运行锁都沿用原会话，
不生成 fork/快照。公开只读分享仍走 `conversation_shares`，两者互不复用。

## 成员与 owner

`sessions.user_id` 仍是唯一 owner，不写入 `session_members`。成员表只存被邀请的协作者，
角色限定 `editor` / `viewer`；owner 永远拥有管理权。`sessions.collab_enabled` 是单个会话的
开关，默认关闭；全局后台开关缺失或读取失败时由 API 按关闭处理（fail-closed）。

## 消息作者

`messages.author_user_id` 记录发起该消息的**实际操作者**。此前消息只靠角色区分，
多人提交后无法判断是谁写的；历史行默认空串，前端按“未知/旧数据”降级展示。
不建外键：消息是高频写入表，用户注销后仍要保留历史作者 id 供审计对账。
"""

from __future__ import annotations

from alembic import op

revision: str = "0027_session_collaboration"
down_revision: str = "0026_sessions_list_indexes"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE public.sessions "
        "ADD COLUMN IF NOT EXISTS collab_enabled boolean NOT NULL DEFAULT false"
    )
    op.execute(
        "ALTER TABLE public.messages "
        "ADD COLUMN IF NOT EXISTS author_user_id character varying(36) "
        "NOT NULL DEFAULT ''::character varying"
    )
    op.execute(
        """
        CREATE TABLE IF NOT EXISTS public.session_members
        (
            session_id
            character
            varying
        (
            36
        ) NOT NULL,
            user_id character varying
        (
            36
        ) NOT NULL,
            role character varying
        (
            16
        ) NOT NULL,
            invited_by character varying
        (
            36
        ) DEFAULT '':: character varying NOT NULL,
            joined_at timestamp with time zone DEFAULT now() NOT NULL,
            updated_at timestamp
                                with time zone DEFAULT now() NOT NULL,
            CONSTRAINT session_members_pkey PRIMARY KEY
        (
            session_id,
            user_id
        ),
            CONSTRAINT session_members_session_fk
            FOREIGN KEY
        (
            session_id
        ) REFERENCES public.sessions
        (
            id
        )
                                ON DELETE CASCADE,
            CONSTRAINT session_members_role_check CHECK
        (
            role
            IN
        (
            'editor',
            'viewer'
        ))
            )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_session_members_user_session "
        "ON public.session_members (user_id, session_id)"
    )


def downgrade() -> None:
    op.execute("DROP TABLE IF EXISTS public.session_members")
    op.execute("ALTER TABLE public.messages DROP COLUMN IF EXISTS author_user_id")
    op.execute("ALTER TABLE public.sessions DROP COLUMN IF EXISTS collab_enabled")
