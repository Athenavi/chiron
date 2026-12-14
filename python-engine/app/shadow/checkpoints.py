"""影子与检查点的**薄合并**（P2）：只复用检查点的"存储 + 回滚"，不重写它的 diff 逻辑。

## 为什么需要这一层

影子与检查点原本各管一段、互不相识，于是有三个真实冲突：

1. **影子回合在时间线上是空的** —— 改动都在副本里，按回合建点没意义（设计如此），
   但用户看到"这个会话没有任何还原点"，会以为影子模式下没有保护；
2. **`apply` 是"没有还原点的写操作"** —— 它把影子内容原子写进真实项目，成功后备份即删。
   用户 apply 之后发现不对，只能靠 git 或 discard（已删）自救；
3. **检查点回滚会让影子静默失配** —— `git_checkpoint.restore()` 只写工作区、**不动 HEAD**，
   而影子的漂移检测（`repo_drift`）看的正是 HEAD/branch，于是检测不到；用户点「应用」
   只会得到一堆"文件冲突"，不知道原因是"你刚回滚了检查点"。

本模块负责 1 和 2；3 由 `manager.mark_stale` + `apply_shadow` 的 `shadow_stale` 处理。

## 边界：不碰 `git_checkpoint`

这里只调用 `checkpoint_service.attempt_checkpoint`（快照/存储/GC 都是它的事），
影子自己的 diff 仍是 `manifest` 的职责。**两套 diff 不合并**，因为影子的清单语义
（噪声目录过滤、密钥占位、untracked 口径）已经被大量用例钉住，换掉它风险远大于收益。
"""

from __future__ import annotations

import logging
import time
from pathlib import Path
from typing import Any

logger = logging.getLogger(__name__)

#: 检查点种类：写在时间线上，用来区分"回合起点"与"写真实项目之前"。
KIND_PRE_APPLY = "pre_apply"
KIND_SHADOW_TURN = "shadow_turn"


def _state_dir() -> Path:
    from app.agent import checkpoint_hooks

    return checkpoint_hooks.checkpoint_state_dir()


def capture(
    root: Path,
    *,
    kind: str,
    session_id: str,
    state_dir: Path | None = None,
) -> dict[str, Any] | None:
    """在 ``root`` 上建一个检查点，返回可回传前端的摘要；失败返回 ``None``。

    失败语义刻意与 `turn_checkpoint` 一致：**不抛异常**。调用方（apply）自己决定
    "没有还原点还能不能继续写" —— 那是产品决策，不该埋在这一层。
    """
    from app.agent import checkpoint_service as cs
    from app.agent import git_checkpoint as gc

    if not session_id:
        logger.warning("shadow checkpoint skipped: empty session id (kind=%s)", kind)
        return None
    state = state_dir or _state_dir()
    try:
        seq = gc.next_checkpoint_seq(root, session_id)
        record = cs.attempt_checkpoint(
            root,
            session_id=session_id,
            seq=seq,
            kind=kind,
            state_dir=state,
        )
    except Exception as exc:  # noqa: BLE001 — 建点失败不该让调用方崩
        logger.warning("shadow checkpoint failed kind=%s: %s", kind, exc)
        return None
    if record is None:
        return None
    return {
        "kind": kind,
        "seq": getattr(record, "seq", 0),
        "ref_name": getattr(record, "ref_name", ""),
        "commit_sha": getattr(record, "commit_sha", ""),
        "state": getattr(record, "state", ""),
        "succeeded": bool(getattr(record, "succeeded", False)),
        "file_count": int(getattr(record, "file_count", 0) or 0),
        "at": time.time(),
    }
