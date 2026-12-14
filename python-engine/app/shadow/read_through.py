"""懒拷贝的**读穿透**：后端读操作把未物化路径改指向真实仓库。

挂载点在 `LocalWorkspaceBackend`（所有文件工具的**唯一**入口）。这里只做"路径解析"，
不搬任何字节 —— 未物化的文件内容与真实仓库那份逐字节相同（`.gitignore` 之外由
`manifest` 的 sha256 保证；懒拷贝创建时用 `(size, mtime_ns)` 指纹延迟哈希，见
`lazy.py`），所以直接读真实那份等价且零复制。

## 恒等式的破坏点（必须报错而不是静默）

未物化 ⇒ 影子内容 == base 内容。如果真实仓库在同期被改（用户手改文件、回滚检查点），
这条恒等式就破了。此时**读真实那份**会把"用户的新内容"当成影子内容展示出去，
进而让 `apply` 用旧影子覆盖新内容。所以：

* `stat`/`read` 发现"未物化但真实内容与 base 不同"时，按**真实内容**读（它就是用户
  当前看到的东西），而 `status()` 侧由 `manifest.scan(fallback_root=...)` 把这条差异
  报成改动，`apply` 则按冲突处理；
* 两者口径一致：谁都不会把差异吞掉。
"""

from __future__ import annotations

import logging
from pathlib import Path

logger = logging.getLogger(__name__)


def _active_meta() -> dict[str, object] | None:
    """当前回合的影子 meta（懒模式才需要，其它情况返回 None，调用方原路返回）。"""
    try:
        from app.tools.context import get_tool_context
    except Exception:  # noqa: BLE001
        return None
    raw_root = get_tool_context("shadow_root")
    if not raw_root or not str(raw_root).strip():
        return None
    from app.shadow import lazy as lazy_mod
    from app.shadow import manager

    project_id = str(get_tool_context("project_id") or "").strip()
    if not project_id:
        return None
    meta = manager.load_meta(project_id)
    if not meta or not lazy_mod.is_lazy(meta):
        return None
    return meta


def read_roots(worktree_root: Path) -> tuple[Path, Path | None]:
    """返回 ``(影子根, 兜底根)``；兜底根只在该影子处于懒模式时非空。"""
    meta = _active_meta()
    if not meta:
        return worktree_root, None
    raw = str(meta.get("real_root") or "").strip()
    if not raw:
        return worktree_root, None
    real = Path(raw)
    if not real.is_dir():
        return worktree_root, None
    return worktree_root, real


def resolve_read(path: Path, *, worktree_root: Path, fallback: Path | None) -> Path:
    """读操作的目标路径：影子里有就用影子，没有就穿透到真实仓库。"""
    if fallback is None:
        return path
    try:
        if path.exists():
            return path
        rel = path.resolve().relative_to(worktree_root.resolve())
    except (OSError, ValueError):
        return path
    candidate = fallback / rel
    if candidate.exists():
        return candidate
    return path


def resolve_list_roots(worktree_root: Path) -> list[Path]:
    """枚举类操作（ls/glob/grep）要看的根：影子 + 真实（影子优先）。"""
    _base, fallback = read_roots(worktree_root)
    return [worktree_root] if fallback is None else [worktree_root, fallback]
