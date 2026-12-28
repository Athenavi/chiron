"""本地工作区后端（今天的默认行为，等价实现）。

**这一层刻意不做横切逻辑**：

- read-before-write 观测（`app/tools/fs_guard.py`）
- 写入前 undo 快照（`app/agent/undo_stack.py`）
- 动作分级与审批（`app/agent/tool_policy.py`）

它们留在**工具层**。理由：这样"引入后端抽象"就是纯粹的**内部实现替换** —— 对外返回契约与
安全语义都不动，现有工具测试即成为回归网（批 B 的验收标准就是"零行为漂移"）。

> 片 1 只把 `read` / `write` 接到工具上（`read_file` / `write_file`）；`ls` / `glob` / `grep`
> 的实现在片 2 迁移工具时与现有实现逐条对齐后再启用 —— 先定义协议、后迁移，避免一次改太多。

**并发约束（P1 修复）**：本类是 `async` 契约，但底层 `pathlib` 是**阻塞 I/O**。
此前直接在 event loop 里调用 `read_text` / `write_text` / `rglob` / `stat`，一旦并发
（尤其 `grep` 会遍历整个工作区并逐文件读取）就会冻结该 event loop 上的**所有**请求。
现统一经 `asyncio.to_thread` 下沉到线程池；返回契约与安全语义保持不变。
"""

from __future__ import annotations

import asyncio
import os
import re
import tempfile
import threading
from dataclasses import replace
from pathlib import Path

from app.backends.protocol import (
    DeleteResult,
    EditResult,
    ExecuteResult,
    FileStat,
    GlobResult,
    GrepMatch,
    GrepResult,
    LsResult,
    ReadBytesResult,
    ReadResult,
    WriteResult,
)
from app.tools.sandbox import safe_join


def _notify_xerj_dirty() -> None:
    """写操作成功后通知 xerj 自动索引把当前搜索根标脏（按需增量重建）。

    只对已被跟踪的根生效（``mark_dirty`` 内部判定），未索引的目录/普通测试无操作；
    xerj 是旁路能力，任何异常都不能影响写操作本身。``effective_search_root`` 在影子
    模式返回影子根、真实项目返回项目根，不返回沙箱目录。
    """
    try:
        from app.tools import xerj_autoindex
        from app.tools.sandbox import effective_search_root

        root = effective_search_root()
        if root is not None:
            xerj_autoindex.mark_dirty(str(root))
    except Exception:  # noqa: BLE001 — 旁路通知失败不改变写操作结果
        return


def _grep_skip_dir_names() -> frozenset[str]:
    """grep 跳过的目录名——与 ripgrep 后端共用同一份 ``EXCLUDED_DIR_NAMES``。

    此前这里只跳过搜索根下的 ``.chiron``；ripgrep 开启时又带 ``--no-ignore --hidden``，
    于是 `grep_files` 会把 `node_modules`（GB 级）、`.git`、构建产物一起扫一遍。
    两边改用同一名单，Python 回退也按目录剪枝，不再先 ``rglob`` 全量再逐行过滤。
    """
    from app.tools.ripgrep import EXCLUDED_DIR_NAMES

    return EXCLUDED_DIR_NAMES


def _grep_candidates(base: Path, skip_dirs: frozenset[str]) -> list[Path]:
    """按路径序返回待搜文件；遍历期直接剪掉排除目录。"""
    if not base.is_dir():
        return [base]
    files: list[Path] = []
    for dirpath, dirnames, filenames in os.walk(base):
        dirnames[:] = sorted(name for name in dirnames if name not in skip_dirs)
        files.extend(Path(dirpath) / name for name in filenames)
    return sorted(files)


def _glob_matches(path: Path, base: Path, pattern: str) -> bool:
    """``grep_files(..., glob=...)`` 的单文件过滤（与 ``Path.glob('**/<glob>')`` 同口径）。"""
    if not pattern:
        return True
    try:
        rel = path.relative_to(base).as_posix()
    except ValueError:
        rel = path.as_posix()
    try:
        return Path(rel).match(pattern)
    except ValueError:
        return False


def _atomic_write_bytes(target: Path, data: bytes) -> None:
    """同目录临时文件 + `os.replace`：观察者只可能看到完整旧内容或完整新内容。

    临时文件必须与目标**同一目录** —— 跨文件系统的 `os.replace` 会退化成
    copy+delete，原子性随之消失（Windows 上直接抛 OSError）。
    任何一步失败都要清掉临时文件，否则长任务会在workspace 里堆一地 `.tmp`。
    """
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{target.name}.", suffix=".tmp", dir=str(target.parent)
    )
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
            handle.flush()
            # fsync 之后再 replace：否则崩溃时可能"目录项已换、数据块未落盘"，
            # 得到一个长度正确但内容是旧块的全零文件。
            os.fsync(handle.fileno())
        os.replace(tmp_name, target)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def _append_bytes(target: Path, data: bytes) -> None:
    """`O_APPEND` 追加：不需要读回已有内容，代价与文件大小无关。"""
    with open(target, "ab") as handle:
        handle.write(data)


def _grep_sync(
        base: Path, regex: re.Pattern[str], max_results: int, include_glob: str = ""
) -> GrepResult:
    """`grep` 的同步实现（在工作线程中运行）：目录遍历 + **逐行流式**匹配。

    此前是 `read_text()` 读全文再 `splitlines()`：大仓库里一次 grep 会把每个候选
    文件的完整内容读进内存；后来改成流式读，但仍然是 ``base.rglob("*")`` 全量遍历
    且只跳过 ``.chiron`` —— ``node_modules`` / ``.git`` / 构建产物照样扫。现在遍历
    期按 ``EXCLUDED_DIR_NAMES`` 剪枝（与 ripgrep 同一名单），并支持 ``include_glob``
    单次扫描过滤，避免带 glob 时逐文件重复调用。
    """
    skip_dirs = _grep_skip_dir_names()
    candidates = _grep_candidates(base, skip_dirs)
    matches: list[GrepMatch] = []
    truncated = False
    for file in candidates:
        if not file.is_file():
            continue
        if include_glob and not _glob_matches(file, base, include_glob):
            continue
        try:
            with open(file, encoding="utf-8", errors="replace") as handle:
                for number, raw in enumerate(handle, start=1):
                    # NUL 意味着这是二进制（图片/字体/压缩包）。全文读取时它会变成
                    # 一长串替换字符，既浪费预算又不可能命中；当场放弃这个文件。
                    if "\x00" in raw:
                        break
                    line = raw.rstrip("\n").rstrip("\r")
                    if not regex.search(line):
                        continue
                    if len(matches) >= max_results:
                        truncated = True
                        break
                    matches.append(
                        GrepMatch(path=str(file), line_number=number, line=line)
                    )
        except OSError:  # 不可读文件跳过，不让整次搜索失败
            continue
        if truncated:
            break
    return GrepResult(
        matches=matches,
        truncated=truncated,
        reason="budget" if truncated else None,
        engine="python",
    )


def _ripgrep_enabled() -> bool:
    """惰性导入：避免 `backends.local` 在导入期拉起 `app.tools` 的注册链。"""
    from app.tools import ripgrep

    return ripgrep.is_enabled()


def _search_sync(
        base: Path,
        pattern: str,
        regex: re.Pattern[str] | None,
        max_results: int,
        include_glob: str = "",
        engine: str = "",
) -> GrepResult:
    """单目录搜索分发：``engine`` 选择后端，出错时按链降级。

    * ``""``（默认/legacy）：`RIPGREP_ENABLED` 开时先走 rg，rg 不支持该正则再回退
      Python re；开关关闭或 rg 报错（含缺二进制）时保持原行为（返回 rg 的结论/错误）。
    * ``"ripgrep"``：编码模式的显式链首。**不依赖** `RIPGREP_ENABLED`；rg 不支持该
      正则 / 缺二进制 / 退出出错时回退 Python re，并在结果里写明 ``fallback_reason``。
    * ``"python"``：只用 Python re（``regex`` 为 None 时在此编译）。

    `include_glob` 是 `grep_files(..., glob=...)` 下推的包含过滤（一次扫描完成）。
    """
    if engine == "python":
        if regex is None:
            try:
                regex = re.compile(pattern)
            except re.error as exc:
                return GrepResult(error=f"invalid pattern: {exc}", engine="python")
        return _grep_sync(base, regex, max_results, include_glob=include_glob)

    if engine not in ("", "ripgrep"):
        return GrepResult(error=f"unknown grep engine: {engine!r}")

    use_ripgrep = engine == "ripgrep" or regex is None
    if not use_ripgrep:
        assert regex is not None
        return _grep_sync(base, regex, max_results, include_glob=include_glob)

    from app.tools import ripgrep

    result = ripgrep.grep(base, pattern, max_results, include_glob=include_glob)
    if engine == "":
        # legacy：rg 给出了结论（含错误）就用它；None 才表示"不支持该正则"。
        if result is not None:
            return result
        fallback_reason = "ripgrep_unsupported_regex"
    else:
        if result is not None and (not result.error or result.matches):
            return result
        if result is None:
            fallback_reason = "ripgrep_unsupported_regex"
        else:
            fallback_reason = "ripgrep_error"

    try:
        compiled = regex if regex is not None else re.compile(pattern)
    except re.error as exc:
        return GrepResult(error=f"invalid pattern: {exc}", engine="python", fallback_reason=fallback_reason)
    fallback = _grep_sync(base, compiled, max_results, include_glob=include_glob)
    return replace(fallback, fallback_reason=fallback_reason)


#: 判二进制时探测的头部字节数（与 Reasonix 的 `readFileBinaryPeek` 同值）。
_BINARY_PEEK = 8 * 1024
#: UTF-16 的每个 ASCII 字符都含 0x00 —— 带 BOM 的 UTF-16 不是二进制（Reasonix 同款教训：
#: 先查 BOM 再查 NUL，否则 Windows 源文件会被整片误判）。
_UTF16_BOMS = (b"\xff\xfe", b"\xfe\xff")


def _looks_binary(target: Path) -> bool:
    """头部含 NUL 即判二进制；带 BOM 的 UTF-16 除外。"""
    try:
        with open(target, "rb") as handle:
            head = handle.read(_BINARY_PEEK)
    except OSError:  # 读不到头部就不拦，让真正的读取给出确切错误
        return False
    if head.startswith(_UTF16_BOMS):
        return False
    return b"\x00" in head


#: 行数缓存：绝对路径 → (mtime_ns, size, total_lines)。
#:
#: 为什么值得缓存：`total_lines` 是给前端的既有承诺（显示「N 行」/「还有 N 行未渲染」），
#: 但**每翻一屏都要重新数一遍整个文件**，于是翻 N 屏的代价是 O(N × 文件行数)。
#: 文件没变时行数当然没变，重数纯粹是浪费。
_TOTAL_CACHE: dict[str, tuple[int, int, int]] = {}
_TOTAL_CACHE_LOCK = threading.Lock()
#: 缓存条数上限。长任务会读几百个文件，不设上限就是慢性内存泄漏。
#: 满了直接清空而不是做 LRU：缓存只影响快慢，清空一次只是下一次多扫一遍。
_TOTAL_CACHE_MAX = 256


def _stamp(target: Path) -> tuple[int, int] | None:
    """取 (mtime_ns, size) 作为缓存键；读不到元信息返回 `None`（不缓存）。"""
    try:
        info = target.stat()
    except OSError:
        return None
    return info.st_mtime_ns, info.st_size


def _cached_total(target: Path, stamp: tuple[int, int] | None) -> int | None:
    if stamp is None:
        return None
    with _TOTAL_CACHE_LOCK:
        hit = _TOTAL_CACHE.get(str(target))
    if hit is None:
        return None
    mtime_ns, size, total = hit
    # 指纹不一致 = 文件被改过，旧行数作废（否则前端会把"还剩几行"算错）
    if (mtime_ns, size) != stamp:
        return None
    return total


def _remember_total(target: Path, stamp: tuple[int, int], total: int) -> None:
    with _TOTAL_CACHE_LOCK:
        if len(_TOTAL_CACHE) >= _TOTAL_CACHE_MAX:
            _TOTAL_CACHE.clear()
        _TOTAL_CACHE[str(target)] = (stamp[0], stamp[1], total)


def _read_window(target: Path, offset: int, limit: int) -> tuple[list[str], int]:
    """流式取窗口，并把总行数数完 —— 只有窗口内容驻留内存。

    数完 `total_lines` 是为了它对前端的既有承诺（`ToolResultBlock.vue` 显示「N 行」）；
    代价是要扫一遍文件，换来的收益是内存从 O(文件大小) 降到 O(窗口)。

    R2：行数按 `(mtime, size)` 缓存，且**已知总数时扫到窗口末尾就停**。
    大文件上连续翻页因此从 O(N × 行长) 降到 O(窗口)；文件一被改，指纹变化即失效。
    """
    page: list[str] = []
    total = 0
    before = _stamp(target)
    known = _cached_total(target, before)
    stop_at = offset + limit if known is not None else None
    with open(target, encoding="utf-8", errors="replace") as handle:
        for raw in handle:
            total += 1
            if total <= offset:
                continue
            if len(page) < limit:
                page.append(raw.rstrip("\n").rstrip("\r"))
            # 总数已知且窗口已填满：后面的行不影响返回值，不必再读。
            if stop_at is not None and total >= stop_at:
                break
    if known is not None and stop_at is not None and total >= stop_at:
        return page, known
    # 只有"读前读后指纹一致"才缓存：读的过程中文件被改，`total` 是旧快照的数，
    # 缓存它会让前端一直按错误的总行数计算剩余行数。
    if before is not None and _stamp(target) == before:
        _remember_total(target, before, total)
    return page, total



def _shadow_read_roots() -> tuple[Path, Path | None]:
    """当前影子根与懒拷贝的兜底根（非懒模式时兜底根为 None，行为完全不变）。"""
    from app.shadow import read_through

    try:
        root = safe_join(".")
    except Exception:  # noqa: BLE001 — 没有工作区时按"无兜底"处理
        return Path("."), None
    return read_through.read_roots(root)


def _read_target(path: Path) -> Path:
    """读操作的目标：懒拷贝下未物化的路径穿透到真实仓库（零复制）。"""
    root, fallback = _shadow_read_roots()
    if fallback is None:
        return path
    from app.shadow import read_through

    return read_through.resolve_read(path, worktree_root=root, fallback=fallback)


def _mirror_path(path: Path, root: Path, fallback: Path) -> Path | None:
    """把影子内路径映射到真实仓库的同名路径（不在影子根下时返回 None）。"""
    try:
        rel = path.resolve().relative_to(root.resolve())
    except (OSError, ValueError):
        return None
    return fallback / rel


class LocalWorkspaceBackend:
    """`sandbox.safe_join` + 本地文件系统。"""

    async def read(self, path: str, *, offset: int = 0, limit: int = 200) -> ReadResult:
        target = _read_target(safe_join(path))
        if not await asyncio.to_thread(target.exists):
            return ReadResult(path=str(target), error=f"file not found: {path}")

        if limit <= 0:
            # `limit <= 0` = 读**全文原文**（忽略 offset）：`edit_file` 需要逐字节精确的内容
            # 做唯一性校验与 diff —— 若这里做行归一化（`"\n".join(splitlines())`），
            # 原文末尾的换行会丢、CRLF 会被改写，替换语义随之漂移。
            text = await asyncio.to_thread(target.read_text, encoding="utf-8", errors="replace")
            return ReadResult(
                path=str(target),
                content=text,
                total_lines=len(text.splitlines()),
                offset=0,
                limit=0,
                truncated=False,
            )

        # 分页路径：先探头部判二进制，再**流式**取窗口 —— 文件不进内存，大文件才读得动。
        # `total_lines` 仍然数完整文件（前端 `ToolResultBlock.vue` 要显示「N 行」），
        # 但内容只驻留窗口。
        if await asyncio.to_thread(_looks_binary, target):
            return ReadResult(
                path=str(target),
                error=(
                    f"{path} looks like a binary file (NUL byte in its first "
                    f"{_BINARY_PEEK} bytes); read_file reads text"
                ),
            )
        page, total_lines = await asyncio.to_thread(_read_window, target, offset, limit)
        # 截断由**产生截断的这一层**给出，不由调用方扫文本猜测（协议约束 2）
        truncated = (offset + len(page)) < total_lines
        return ReadResult(
            path=str(target),
            content="\n".join(page),
            total_lines=total_lines,
            offset=offset,
            limit=limit,
            truncated=truncated,
        )

    async def read_bytes(self, path: str) -> ReadBytesResult:
        target = _read_target(safe_join(path))
        if not await asyncio.to_thread(target.exists):
            return ReadBytesResult(path=str(target), error=f"file not found: {path}")
        try:
            data = await asyncio.to_thread(target.read_bytes)
            return ReadBytesResult(path=str(target), data=data)
        except OSError as exc:
            # 目录 / 权限 / 占用：把 OS 错误变成结构化错误，而不是让调用方接异常
            return ReadBytesResult(path=str(target), error=str(exc))

    async def stat(self, path: str) -> FileStat | None:
        target = _read_target(safe_join(path))
        try:
            info = await asyncio.to_thread(target.stat)
            is_file = await asyncio.to_thread(target.is_file)
        except OSError:
            return None
        # G29：`mtime` 必须带出去 —— `grep_files` 的默认超上限策略与稳定顺序都以它为首要键。
        return FileStat(
            path=str(target), size=info.st_size, is_file=is_file, mtime=float(info.st_mtime)
        )

    async def write(self, path: str, content: str) -> WriteResult:
        """原子覆盖写：先写同目录临时文件，再 `os.replace` 换上去。

        **为什么必须原子**：长任务里进程被 kill（超时、OOM、用户关窗口）是常态。
        `write_text` 直接在目标文件上截断再写 —— 中途死掉就留下**半截文件**，
        而且 undo 快照也随之失去意义（文件既不是旧的也不是新的）。`os.replace`
        在同一文件系统内是原子的：观察者要么看到旧内容，要么看到新内容。

        临时文件必须落在**同目录**：`os.replace` 跨文件系统会退化成 copy+delete，
        原子性就没了。用 `tempfile.mkstemp` 的 `dir` 参数保证这一点。
        """
        target = safe_join(path)
        data = content.encode("utf-8")
        await asyncio.to_thread(target.parent.mkdir, parents=True, exist_ok=True)
        await asyncio.to_thread(_atomic_write_bytes, target, data)
        _notify_xerj_dirty()
        return WriteResult(path=str(target), bytes_written=len(data))

    async def append(self, path: str, content: str) -> WriteResult:
        """真追加：只在文件末尾追加，不读回已有内容（O(1) 而非 O(文件大小)）。

        这是 `AppendingBackendProtocol` 的实现。分片写大文件时，旧路径"读全文→拼→
        整写"是 O(N²)，这里每片只把自己写进去。

        追加模式本身是原子的（内核保证 `O_APPEND` 的写入不覆盖他人数据），但
        **它会绕过 `_atomic_write_bytes`** —— 这是有意的：追加的语义就是"在末尾加"，
        不存在"旧内容还是新内容"的二选一。中途失败只会留下**前缀**，而前缀正是
        分片追加可以接着续写的状态。
        """
        target = safe_join(path)
        data = content.encode("utf-8")
        await asyncio.to_thread(target.parent.mkdir, parents=True, exist_ok=True)
        await asyncio.to_thread(_append_bytes, target, data)
        _notify_xerj_dirty()
        return WriteResult(path=str(target), bytes_written=len(data))

    async def edit(self, path: str, old: str, new: str) -> EditResult:
        target = safe_join(path)
        if not await asyncio.to_thread(target.exists):
            return EditResult(path=str(target), error=f"file not found: {path}")
        text = await asyncio.to_thread(
            target.read_text, encoding="utf-8", errors="replace"
        )
        occurrences = text.count(old)
        if occurrences == 0:
            return EditResult(path=str(target), error="old text not found")
        # 原地替换也必须走原子写：`edit` 是"读全文→改→写回"，中途被 kill
        # 留下的半截文件与 `write` 的后果完全一样。这里原先直接 `write_text`，
        # 成了原子写的唯一缺口。
        await asyncio.to_thread(
            _atomic_write_bytes, target, text.replace(old, new).encode("utf-8")
        )
        _notify_xerj_dirty()
        return EditResult(path=str(target), occurrences=occurrences)

    async def delete(self, path: str) -> DeleteResult:
        """删除**文件**（不递归删目录 —— 那是更危险的动作，不做隐式扩展）。"""
        target = safe_join(path)
        if not await asyncio.to_thread(target.exists):
            return DeleteResult(path=str(target), deleted=False)
        if await asyncio.to_thread(target.is_dir):
            return DeleteResult(
                path=str(target),
                error="path is a directory; delete_file only removes files",
            )
        try:
            await asyncio.to_thread(target.unlink)
        except OSError as exc:
            # 权限 / 占用：把 OS 错误变成结构化错误，而不是让调用方接异常
            return DeleteResult(path=str(target), error=str(exc))
        _notify_xerj_dirty()
        return DeleteResult(path=str(target), deleted=True)

    async def ls(self, path: str = ".") -> LsResult:
        target = safe_join(path)
        root, fallback = _shadow_read_roots()
        mirror = _mirror_path(target, root, fallback) if fallback is not None else None
        if not await asyncio.to_thread(target.exists) and (
            mirror is None or not await asyncio.to_thread(mirror.exists)
        ):
            return LsResult(error=f"path not found: {path}")
        if await asyncio.to_thread(target.is_file):
            return LsResult(entries=[str(target)])
        if mirror is not None and await asyncio.to_thread(mirror.is_file):
            return LsResult(entries=[str(mirror)])

        def _list() -> list[str]:
            seen: set[str] = set()
            for base in (target, mirror):
                if base is None or not base.is_dir():
                    continue
                for entry in base.iterdir():
                    seen.add(str(entry))
            return sorted(seen)

        # 懒拷贝下目录里大部分文件还没物化，只列影子目录会让 Agent 看到"空仓库"。
        entries = await asyncio.to_thread(_list)
        return LsResult(entries=entries)

    async def glob(self, pattern: str, *, path: str = ".") -> GlobResult:
        base = safe_join(path)
        root, fallback = _shadow_read_roots()
        mirror = _mirror_path(base, root, fallback) if fallback is not None else None

        def _collect() -> list[str]:
            found: set[str] = set()
            for candidate in (base, mirror):
                if candidate is None or not candidate.exists():
                    continue
                found.update(str(p) for p in candidate.glob(pattern))
            return sorted(found)

        paths = await asyncio.to_thread(_collect)
        return GlobResult(paths=paths)

    async def grep(
            self,
            pattern: str,
            *,
            path: str = ".",
            max_results: int = 100,
            glob: str = "",
            engine: str = "",
    ) -> GrepResult:
        """按正则搜索文件内容。

        ``engine`` 留给 ``grep_files`` 的编码模式路由链使用：
        ``""``（默认/legacy，遵循 ``RIPGREP_ENABLED``）、``"ripgrep"``（强制先 rg，
        不可用时回退 Python 并写 ``fallback_reason``）、``"python"``（只用 Python re）。
        """
        if engine not in ("", "ripgrep", "python"):
            return GrepResult(error=f"unknown grep engine: {engine!r}")
        base = safe_join(path)
        regex: re.Pattern[str] | None = None
        need_python_regex = engine == "python" or (engine == "" and not _ripgrep_enabled())
        if need_python_regex:
            try:
                regex = re.compile(pattern)
            except re.error as exc:
                return GrepResult(error=f"invalid pattern: {exc}", engine="python")

        # 目录遍历 + 逐文件读取下沉到线程池：这是本层最重的阻塞点。
        root, fallback = _shadow_read_roots()
        mirror = _mirror_path(base, root, fallback) if fallback is not None else None
        if mirror is None:
            return await asyncio.to_thread(
                _search_sync,
                base,
                pattern,
                regex,
                max_results,
                include_glob=glob,
                engine=engine,
            )

        # 懒拷贝：未物化的文件只在真实仓库里，必须两边都搜（影子优先、按路径去重）。
        def _grep_both() -> GrepResult:
            primary = (
                _search_sync(
                    base, pattern, regex, max_results, include_glob=glob, engine=engine
                )
                if base.exists()
                else GrepResult()
            )
            secondary = _search_sync(
                mirror, pattern, regex, max_results, include_glob=glob, engine=engine
            )
            merged = list(primary.matches)
            seen = {match.path for match in primary.matches}
            used_engine = primary.engine or secondary.engine
            used_fallback = primary.fallback_reason or secondary.fallback_reason
            for match in secondary.matches:
                if match.path in seen:
                    continue
                merged.append(match)
                if len(merged) >= max_results:
                    return GrepResult(
                        matches=merged,
                        truncated=True,
                        reason="budget",
                        engine=used_engine,
                        fallback_reason=used_fallback,
                    )
            return GrepResult(
                matches=merged,
                truncated=primary.truncated,
                reason=primary.reason,
                engine=used_engine,
                fallback_reason=used_fallback,
            )

        return await asyncio.to_thread(_grep_both)

    def supports_execution(self) -> bool:
        return True

    async def execute(self, command: str, *, timeout: float | None = None) -> ExecuteResult:
        from app.tools.sandbox import run_in_sandbox

        result = await run_in_sandbox(command, timeout=int(timeout) if timeout else 120)
        if "error" in result:
            return ExecuteResult(output=str(result["error"]), error=str(result["error"]))
        output = f"{result.get('stdout', '')}{result.get('stderr', '')}"
        exit_code = result.get("exit_code")
        # 片 5：`run_in_sandbox` 已按上限截断，这里把"是否截断"如实带出来 ——
        # 让上层不必扫文本猜测（协议约束 2）
        return ExecuteResult(
            output=output,
            exit_code=exit_code if isinstance(exit_code, int) else None,
            truncated=bool(result.get("truncated")),
        )
