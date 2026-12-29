"""文件 / 执行后端的统一协议（批 B）。

**为什么需要它**：现在 `read_file` / `write_file` / `glob_files` 等工具**直接操作本地目录**
（`sandbox.safe_join` + `Path.read_text`），于是"文件到底放在哪里"这件事散落在每个工具里 ——
想接对象存储 / 共享卷 / 远端沙箱就得逐个改工具，而多副本下会"间歇性失忆"
（`app/tools/sandbox.py` 的注释已自陈该风险）。

抽象之后：工具只依赖协议，**换后端 = 换一个实现类**。

两条硬约束（都来自 deepagents 的踩坑）：

1. **`execute` 与 `read`/`write` 必须解析到同一文件系统** —— 否则"工具结果落盘"与"命令能看到
   的文件"不一致，大输出卸载（capture/offload）会路由到错的地方。
2. **`truncated` 必须由产生截断的那一层给出**，不能靠调用方扫文本猜测 ——
   命令输出里可能正好含一段长得像截断标记的文本。
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Protocol, runtime_checkable


@dataclass(frozen=True)
class ReadResult:
    """读文件的结果。

    约定：`limit <= 0` 表示**读全文**（不截断）—— `edit_file` 这类需要完整内容的调用方
    用它，而不是"先猜一个够大的 limit"。
    """

    path: str
    content: str = ""
    total_lines: int = 0
    offset: int = 0
    limit: int = 0
    truncated: bool = False
    error: str | None = None


@dataclass(frozen=True)
class ReadBytesResult:
    """读原始字节的结果（图片等二进制资源用）。"""

    path: str
    data: bytes = b""
    error: str | None = None


@dataclass(frozen=True)
class FileStat:
    """文件元信息（`glob` 结果只给路径，大小需要单独问）。

    ``mtime``（G29）：修改时间，Unix 秒。`grep_files` 的默认超上限策略是"保留最新命中"，
    顺序契约也以它为首要键 —— 后端不提供时留 ``0.0``，调用方据此**退化为路径序**
    并如实说明（见 `app/tools/core.py`），而不是把 0 当成"1970 年最新"。
    """

    path: str
    size: int = 0
    is_file: bool = True
    mtime: float = 0.0


@dataclass(frozen=True)
class WriteResult:
    """写文件的结果。"""

    path: str
    bytes_written: int = 0
    error: str | None = None


@dataclass(frozen=True)
class EditResult:
    """替换式编辑的结果（`occurrences` 便于调用方判断是否唯一命中）。"""

    path: str
    occurrences: int = 0
    error: str | None = None


@dataclass(frozen=True)
class DeleteResult:
    """删除文件的结果。

    `deleted=False` 且 `error=None` = "路径本来就不存在"（幂等删除**不算失败**）——
    与 `EditResult` 把 "old text not found" 当 error 不同：删除的目标状态（不存在）
    已经达成，调用方需要的是**区分"删掉了"与"本来就没有"**，而不是二值成功/失败。
    """

    path: str
    deleted: bool = False
    error: str | None = None


@dataclass(frozen=True)
class LsResult:
    """列目录的结果。"""

    entries: list[str] = field(default_factory=list)
    error: str | None = None


@dataclass(frozen=True)
class GlobResult:
    """按模式匹配路径的结果。"""

    paths: list[str] = field(default_factory=list)
    truncated: bool = False
    #: 截断原因：`budget`（命中数上限）/ `unreadable` / `transport`
    reason: str | None = None
    error: str | None = None


@dataclass(frozen=True)
class GrepMatch:
    """一条搜索命中。"""

    path: str
    line_number: int
    line: str


@dataclass(frozen=True)
class GrepResult:
    """搜索的结果。

    ``engine`` 记录**实际执行**搜索的后端（``xerj`` / ``ripgrep`` / ``python``）；
    老调用方（自定义替身后端）不填时为空串。``fallback_reason`` 非空表示本次实际
    结果来自降级链的后一级（如 xerj 索引未就绪 → ripgrep，或 rg 不可用 → Python）。
    """

    matches: list[GrepMatch] = field(default_factory=list)
    truncated: bool = False
    reason: str | None = None
    error: str | None = None
    engine: str = ""
    fallback_reason: str = ""


@dataclass(frozen=True)
class ExecuteResult:
    """执行命令的结果。

    注意：`exit_code` 非 0 **不代表**调用失败 —— 命令跑起来了就是"成功执行"，
    是否算失败由调用方读输出决定（对位 deepagents 的 `ExecuteArtifact` 注释）。
    """

    output: str = ""
    exit_code: int | None = None
    truncated: bool = False
    error: str | None = None


@runtime_checkable
class BackendProtocol(Protocol):
    """文件操作后端。"""

    async def read(self, path: str, *, offset: int = 0, limit: int = 200) -> ReadResult:
        """读文本。`limit <= 0` = 读全文。"""
        ...

    async def read_bytes(self, path: str) -> ReadBytesResult:
        """读原始字节（图片 / 二进制）。"""
        ...

    async def stat(self, path: str) -> FileStat | None:
        """取文件元信息；不存在返回 `None`。"""
        ...

    async def write(self, path: str, content: str) -> WriteResult: ...

    async def edit(self, path: str, old: str, new: str) -> EditResult: ...

    async def delete(self, path: str) -> DeleteResult: ...

    async def ls(self, path: str = ".") -> LsResult: ...

    async def glob(self, pattern: str, *, path: str = ".") -> GlobResult: ...

    async def grep(
            self,
            pattern: str,
            *,
            path: str = ".",
            max_results: int = 100,
            glob: str = "",
    ) -> GrepResult:
        """按行搜索。`glob` 非空时只搜相对路径匹配该模式的文件（如 `*.py`）。"""
        ...

    def supports_execution(self) -> bool:
        """该后端能否执行命令（不能时调用方应把执行类工具从工具面剔除）。"""
        ...


@runtime_checkable
class ExecutingBackendProtocol(BackendProtocol, Protocol):
    """带执行能力的后端（容器 / 远端沙箱 / 独立 sandbox 服务都实现它）。"""

    async def execute(self, command: str, *, timeout: float | None = None) -> ExecuteResult: ...


@runtime_checkable
class AppendingBackendProtocol(Protocol):
    """**可选**能力：原子追加（不带这个能力时调用方回退到"读全文→拼接→整写"）。

    为什么单独成协议而不是给 `write` 加参数：加参数会让**每个**实现都要改 ——
    本地 / 远端 / FileStore / skill / 三个测试替身。而这是纯优化，缺了它系统仍然
    正确，只是慢。用能力探测表达"可选的加速路径"，扩散面就只剩真正实现它的那一个。

    为什么值得做：分片写入 `N` 片，旧的"读全文再拼"是 O(N²) 字节搬运 ——
    写一个 10 片的大文件要搬 1+2+…+10 份内容，且每片都拍一次 undo 快照（也是全文复制）。
    真追加是 O(N)：每片只把自己写到文件末尾。
    """

    async def append(self, path: str, content: str) -> WriteResult: ...
