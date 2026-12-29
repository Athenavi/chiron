"""带 glob 的 grep_files 必须只调用一次 backend.grep。

修前实现先 `backend.glob("**/" + glob)` 列候选，再对每个候选单独调用
`backend.grep` —— 开启 ripgrep 时等于每个文件 spawn 一个 rg 进程，文件多了
代码搜索极慢。现在把 glob 下推给后端，一次扫描完成。
"""

from __future__ import annotations

import pytest

from app.backends.context import set_backend
from app.backends.protocol import FileStat, GlobResult, GrepMatch, GrepResult
from app.tools.core import GREP_COLLECT_MAX_HITS, grep_files


class _CountingBackend:
    def __init__(self) -> None:
        self.calls: list[tuple] = []

    async def grep(self, pattern: str, *, path: str = ".", max_results: int = 100, glob: str = ""):
        self.calls.append((pattern, path, max_results, glob))
        return GrepResult(matches=[GrepMatch(path="src/a.py", line_number=1, line="needle")])

    async def stat(self, path: str):
        return FileStat(path=path, size=1, is_file=True, mtime=1.0)

    async def glob(self, pattern: str, *, path: str = "."):
        return GlobResult(paths=["src/a.py"])

    def supports_execution(self) -> bool:
        return False


@pytest.mark.asyncio
async def test_glob_is_pushed_down_to_single_backend_grep_call():
    backend = _CountingBackend()
    set_backend(backend)
    try:
        out = await grep_files("needle", glob="*.py")
    finally:
        set_backend(None)

    assert out["count"] == 1
    assert backend.calls == [("needle", ".", GREP_COLLECT_MAX_HITS, "*.py")]
