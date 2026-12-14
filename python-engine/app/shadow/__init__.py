"""影子工作区（project shadow workspace）。

对外入口集中在 :mod:`app.shadow.manager`：创建、状态、apply、discard、rebuild。
"""

from app.shadow.manager import (  # noqa: F401
    active_root,
    apply_shadow,
    discard_shadow,
    ensure_shadow,
    rebuild_shadow,
    status,
)
from app.shadow.worktree import ShadowError  # noqa: F401

__all__ = [
    "ShadowError",
    "active_root",
    "apply_shadow",
    "discard_shadow",
    "ensure_shadow",
    "rebuild_shadow",
    "status",
]
