"""IM 机器人行为 Profile（N15 精细化配置）。

机器人连接只保留平台/凭据/owner/项目；行为配置落到一条 `agents` 行：
`kind='im_bot'`、`visibility='private'`。这样模型、工具、技能、插件、知识库、
人格与对话设置都能复用现有 Agent 数据面，而不会出现在「我的 Agent」列表里
（现有列表只查 `kind IS NULL OR kind='chat'`）。

`agent_id` 先允许为空：现有连接由应用侧懒回填（`EnsureProfile`），迁移不在 SQL
里生成 UUID —— 这样迁移可重复执行，也不会在迁移失败时留下半套 Profile。
"""

from __future__ import annotations

from alembic import op

revision: str = "0020_im_bot_profiles"
down_revision: str = "0019_im_bots"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE im_bot_connections "
        "ADD COLUMN IF NOT EXISTS agent_id varchar(36)"
    )
    op.execute(
        """
        DO $$
        BEGIN
            IF NOT EXISTS (
                SELECT 1 FROM pg_constraint
                 WHERE conname = 'im_bot_connections_agent_id_fkey'
            ) THEN
                ALTER TABLE im_bot_connections
                    ADD CONSTRAINT im_bot_connections_agent_id_fkey
                    FOREIGN KEY (agent_id) REFERENCES agents(id) ON DELETE SET NULL;
            END IF;
        END
        $$
        """
    )
    op.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS ux_im_bot_connections_agent "
        "ON im_bot_connections(agent_id) WHERE agent_id IS NOT NULL"
    )


def downgrade() -> None:
    op.execute("DROP INDEX IF EXISTS ux_im_bot_connections_agent")
    op.execute(
        "ALTER TABLE im_bot_connections "
        "DROP CONSTRAINT IF EXISTS im_bot_connections_agent_id_fkey"
    )
    op.execute("ALTER TABLE im_bot_connections DROP COLUMN IF EXISTS agent_id")
