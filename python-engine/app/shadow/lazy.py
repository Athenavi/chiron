"""用户态懒拷贝（P3 的替代路线）：读穿透到真实仓库，写才落影子。

## 为什么是"用户态"，而不是 ProjFS

ProjFS 需要系统可选功能 + 签名原生 provider；而我们的典型回合是"读一堆文件、改几个"。
既然后端**只有一个文件访问入口**（`LocalWorkspaceBackend` 全部经 `safe_join`），
就能在用户态做出同样的效果：

* **读**：未物化的路径直接读**真实仓库**里的那份 —— 内容与影子基线逐字节相同，
  所以结果等价，且零复制；
* **写**：写入落在影子 worktree（写本身就是物化），`apply` 逻辑完全不变；
* **枚举**：`ls`/`glob`/`grep` 取「真实仓库 ∪ 影子」的并集，影子优先。

## 边界（必须显式，不能假装支持）

* **shell / git 命令**在懒模式下会被拒绝：外部进程看不到未物化的文件，
  跑 `npm test` 会得到"文件不存在"的假失败。用户点「物化全部」后模式转 full，
  shell 恢复可用。
* **恒等式**：未物化 ⇒ 影子内容 == 真实内容 == base 内容。一旦真实仓库在同期被改
  （用户手改/回滚检查点），这条恒等式就破了 —— 所以 `manifest.scan` 会把这类路径
  报成"改动"，`apply` 侧按冲突处理，而不是静默用真实内容覆盖。

## 延迟哈希（SH-1）

创建影子时**不读 tracked 文件内容**：未物化条目只记 `(size, mtime_ns)`，sha256 留空
（`FileEntry.sha256 == ""`）。这一项就是创建成本的大头（2410 文件 / 88MB ≈ 3.6s）。

* `status()` 轮询：指纹没变 ⇒ 条目继续保持未哈希，零 I/O（只有 stat）；
* 指纹变了（真实仓库同期被改）⇒ `diff()` 用指纹把差异报成改动，**不会静默忽略**；
* `apply`：只为真正要应用的路径算内容，并用 `entry_matches_target` 做冲突判定；
* 物化全部 / 写入影子 ⇒ 条目补上真实 sha256（字节已经流过一遍，顺手算）。

明确取舍：内容变了但 `size + mtime_ns` 完全不变的情况无法在未哈希状态下察觉 ——
这是"创建 ≤1s"换来的；一旦该路径被写入/物化/apply，就会变回内容级判等。
"""

from __future__ import annotations

import logging
from pathlib import Path

logger = logging.getLogger(__name__)

#: 影子工作模式。写进 `meta["mode"]`。
MODE_FULL = "full"
MODE_LAZY = "lazy"


def is_lazy(meta: dict[str, object] | None) -> bool:
    return str((meta or {}).get("mode") or MODE_FULL) == MODE_LAZY


def materialized(meta: dict[str, object] | None) -> bool:
    """显式标记：所有 tracked 文件都已在影子里落地（用于提示与 shell 判定）。"""
    return not is_lazy(meta)


def real_of(meta: dict[str, object] | None) -> Path | None:
    raw = str((meta or {}).get("real_root") or "").strip()
    if not raw:
        return None
    return Path(raw)


def fallback_for(meta: dict[str, object] | None) -> Path | None:
    """`scan`/`diff` 的兜底根：懒模式下未物化的文件按真实仓库读。

    非懒模式返回 ``None``（行为与之前完全一致，零风险）。
    """
    if not is_lazy(meta):
        return None
    return real_of(meta)


def shell_denial() -> str | None:
    """懒模式下拒绝 shell/git 执行的统一文案；``None`` = 不拦。

    外部进程按真实文件系统看目录，未物化的文件在影子里**不存在** —— 跑 `npm test`
    会得到"文件不存在"的假失败，比明确拒绝坏得多（假失败会被当成"代码是坏的"）。
    """
    from app.shadow import manager
    from app.tools.context import get_tool_context

    raw_root = get_tool_context("shadow_root")
    if not raw_root or not str(raw_root).strip():
        return None
    project_id = str(get_tool_context("project_id") or "").strip()
    if not project_id:
        return None
    meta = manager.load_meta(project_id)
    if not meta or not is_lazy(meta):
        return None
    return (
        "shadow_lazy_shell: 这个影子是懒拷贝模式（文件按需读取，未物化到磁盘），"
        "外部命令会把未物化的文件当成不存在，跑构建/测试会得到假失败。"
        "请先在影子工具栏点「物化全部文件」（6–9 s），或改用文件工具读写。"
    )

