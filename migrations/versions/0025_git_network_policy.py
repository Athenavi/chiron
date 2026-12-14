"""git 网络命令独立成项。

``git clone/fetch/pull/push`` 曾经**不是**设置：引擎在 sandbox 的 git 分支里无条件
拒绝，而设置页文案把它写成 ``network=default`` 的一部分。两者语义并不相同 ——
``network=offline`` 说的是"Agent 的工具与子进程不要外呼"，而 git 的网络子命令是
一次以**项目**为单位、用户可见的同步动作，被离线策略顺带干掉会让"禁外网"变成
"连同步代码都做不到"的开关。

所以它单独一挡 ``allow`` / ``deny``，作用域与网络/凭证一致（全局默认 + 项目覆盖
+ 会话覆盖），默认 ``allow``：

- ``session_map_workspaces.git_network_policy``：``inherit`` = 跟全局默认；
- ``sessions.git_network_policy``：NULL = 跟项目默认。

默认值与"剥离前的可用性"对齐的是**用户预期**而不是历史硬编码：历史硬编码是 deny，
那是个缺陷（文案反复强调"默认保留 git 禁网"，用户以为那是设计）。

Revision ID: 0025_git_network_policy
Revises: 0024_workspace_isolation
"""

from __future__ import annotations

from alembic import op

revision: str = "0025_git_network_policy"
down_revision: str = "0024_workspace_isolation"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.execute(
        "ALTER TABLE session_map_workspaces "
        "ADD COLUMN IF NOT EXISTS git_network_policy varchar(16) NOT NULL DEFAULT 'inherit'"
    )
    op.execute(
        "ALTER TABLE sessions "
        "ADD COLUMN IF NOT EXISTS git_network_policy varchar(16)"
    )


def downgrade() -> None:
    op.execute("ALTER TABLE sessions DROP COLUMN IF EXISTS git_network_policy")
    op.execute(
        "ALTER TABLE session_map_workspaces DROP COLUMN IF EXISTS git_network_policy"
    )
