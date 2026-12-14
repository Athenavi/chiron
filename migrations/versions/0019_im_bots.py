"""IM 机器人连接与聊天映射（N15）。

单用户定位：**每个连接只属于一个 Chiron 用户，并且只服务一个绑定后的远端 owner**。
因此没有多用户 allowlist 表，也没有租户级共享连接。

## 两张表

- `im_bot_connections`：凭据（信封加密）、非敏感配置、owner 绑定、运行状态快照。
- `im_bot_chats`：远端 chat/thread → Chiron session 的稳定映射。映射在连接删除时
  级联删除，但会话本身保留（用户仍可在桌面端查看历史）。

## 为什么不存消息正文

IM 消息最终都写进 Chiron 的 `messages`；这里再存一份会形成第二个事实源，
既增加隐私面，也让"删除会话"无法真正删干净。消息 ID 去重放 Redis（TTL），
只保存映射与连接元数据。
"""

from __future__ import annotations

from alembic import op

revision: str = "0019_im_bots"
down_revision: str = "0018_memory_tombstones"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        """
        CREATE TABLE IF NOT EXISTS im_bot_connections (
            id varchar(36) PRIMARY KEY,
            tenant_id smallint NOT NULL,
            user_id varchar(36) NOT NULL,
            provider varchar(16) NOT NULL,
            domain varchar(16) NOT NULL DEFAULT '',
            label varchar(120) NOT NULL DEFAULT '',
            enabled boolean NOT NULL DEFAULT true,
            status varchar(24) NOT NULL DEFAULT 'disabled',
            secret_cipher text NOT NULL DEFAULT '',
            config jsonb NOT NULL DEFAULT '{}'::jsonb,
            owner_remote_id varchar(255) NOT NULL DEFAULT '',
            owner_display_name varchar(255) NOT NULL DEFAULT '',
            bound_at timestamp with time zone,
            last_error text NOT NULL DEFAULT '',
            last_connected_at timestamp with time zone,
            created_at timestamp with time zone NOT NULL DEFAULT now(),
            updated_at timestamp with time zone NOT NULL DEFAULT now()
        )
        """
    )
    op.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS ux_im_bot_connections_label "
        "ON im_bot_connections (tenant_id, user_id, provider, domain, label)"
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_im_bot_connections_user "
        "ON im_bot_connections (tenant_id, user_id)"
    )
    op.execute(
        """
        CREATE TABLE IF NOT EXISTS im_bot_chats (
            connection_id varchar(36) NOT NULL
                REFERENCES im_bot_connections(id) ON DELETE CASCADE,
            tenant_id smallint NOT NULL,
            user_id varchar(36) NOT NULL,
            remote_chat_id varchar(255) NOT NULL,
            remote_thread_id varchar(255) NOT NULL DEFAULT '',
            chat_type varchar(16) NOT NULL DEFAULT 'dm',
            remote_user_id varchar(255) NOT NULL DEFAULT '',
            session_id varchar(128) NOT NULL,
            project_id varchar(64) NOT NULL DEFAULT '',
            model varchar(128) NOT NULL DEFAULT '',
            created_at timestamp with time zone NOT NULL DEFAULT now(),
            updated_at timestamp with time zone NOT NULL DEFAULT now(),
            last_active_at timestamp with time zone NOT NULL DEFAULT now(),
            PRIMARY KEY (connection_id, remote_chat_id, remote_thread_id)
        )
        """
    )
    op.execute(
        "CREATE INDEX IF NOT EXISTS ix_im_bot_chats_session "
        "ON im_bot_chats (tenant_id, user_id, session_id)"
    )


def downgrade() -> None:
    op.execute("DROP TABLE IF EXISTS im_bot_chats")
    op.execute("DROP INDEX IF EXISTS ix_im_bot_connections_user")
    op.execute("DROP INDEX IF EXISTS ux_im_bot_connections_label")
    op.execute("DROP TABLE IF EXISTS im_bot_connections")
