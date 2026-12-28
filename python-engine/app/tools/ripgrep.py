"""ripgrep 后端（``grep`` 的可选实现）。

默认关闭（``Settings.ripgrep_enabled`` / ``RIPGREP_ENABLED``）；关闭时
``LocalWorkspaceBackend.grep`` 走本模块之外的纯 Python 逐行匹配，行为逐字不变。

开启后，``LocalWorkspaceBackend.grep`` 把每个搜索根交给 ``rg --json`` 子进程：

- 二进制查找顺序：``CHIRON_RG_BIN`` → ``<CHIRON_RESOURCES_DIR>/ripgrep/<platform_key>/rg[.exe]``
  （安装包随包提供）→ ``PATH`` 里的 ``rg``；都找不到时返回明确 error，不静默回退。
- 参数口径：``--no-config``（不读用户配置）、``--no-ignore --hidden``（不读 .gitignore、
  仍搜隐藏文件，保持原语义）、``--sort path``（确定性顺序）；同时用
  ``EXCLUDED_DIR_NAMES`` 生成一组 ``--glob '!**/<dir>/**'`` 排除依赖/构建/缓存目录
  （``.git`` / ``node_modules`` / ``dist`` / ``build`` / ``release`` 等）。Python 回退
  （``local._grep_sync``）使用同一名单剪枝，两条路径搜索范围一致。
- 不传 ``--pcre2``：Rust 正则不支持 look-around / 反向引用时 rg 以退出码 2 报
  ``regex parse error`` —— 此时返回 ``None``，由调用方回退到 Python ``re``（保持既有
  正则语义可用），而不是把一个"rg 不支持"的正则误报成用户输入错误。
- 达到 ``max_results`` 后终止子进程，``truncated=True, reason="budget"`` ——
  截断由产生它的这一层给出。
"""

from __future__ import annotations

import base64
import json
import logging
import os
import platform
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any

from app.backends.protocol import GrepMatch, GrepResult

logger = logging.getLogger(__name__)

_RESOURCE_SUBDIR = "ripgrep"

#: grep 统一跳过的目录名（Python 回退与 ripgrep 两条路径共用同一名单）。
#: 此前只排除 `.chiron`，而 ripgrep 开着 ``--no-ignore --hidden`` ⇒ 一次
#: ``grep_files`` 会扫 ``node_modules``（GB 级）、``.git`` 与构建/缓存产物；
#: 这正是「开了 ripgrep 代码搜索还是很慢」的主因。这些目录不是源码事实来源。
EXCLUDED_DIR_NAMES: frozenset[str] = frozenset(
    {
        ".chiron",
        ".git",
        "node_modules",
        "__pycache__",
        ".venv",
        "venv",
        ".tox",
        ".mypy_cache",
        ".pytest_cache",
        ".ruff_cache",
        ".next",
        ".nuxt",
        "dist",
        "build",
        "release",
        "target",
        "coverage",
    }
)
#: ripgrep 排除 glob：``--glob '!**/<dir>/**'``（任意层级都排除）。
_EXCLUDE_GLOBS = tuple(f"!**/{name}/**" for name in sorted(EXCLUDED_DIR_NAMES))


def is_enabled() -> bool:
    """是否启用 ripgrep（每次现读 Settings，测试可直接 monkeypatch）。"""
    from app.config import settings

    return bool(getattr(settings, "ripgrep_enabled", False))


def platform_key() -> str:
    """与 ``desktop-local/scripts/prepare_ripgrep.py`` / ``verify_after_build_lib._platform_key`` 同名。"""
    system = platform.system().lower()
    machine = platform.machine().lower()
    if machine in {"arm64", "aarch64"}:
        cpu = "arm64"
    elif machine in {"amd64", "x86_64"}:
        cpu = "x64"
    else:
        return ""
    if system == "windows":
        return f"win32-{cpu}"
    if system == "darwin":
        return f"darwin-{cpu}"
    if system == "linux":
        return f"linux-{cpu}"
    return ""


def find_rg() -> str | None:
    """按优先级找 rg 可执行文件：显式环境变量 → 随包资源 → PATH。"""
    explicit = os.environ.get("CHIRON_RG_BIN", "").strip()
    if explicit:
        return explicit
    key = platform_key()
    resources = os.environ.get("CHIRON_RESOURCES_DIR", "").strip()
    if key and resources:
        exe = "rg.exe" if os.name == "nt" else "rg"
        candidate = Path(resources) / _RESOURCE_SUBDIR / key / exe
        if candidate.is_file():
            return str(candidate)
    return shutil.which("rg")


def build_command(rg: str, base: Path, pattern: str, include_glob: str = "") -> list[str]:
    cmd = [rg, "--json", "--no-config", "--no-ignore", "--hidden", "--sort", "path"]
    for glob in _EXCLUDE_GLOBS:
        cmd.extend(["--glob", glob])
    if include_glob:
        cmd.extend(["--glob", include_glob])
    cmd.extend(["-e", pattern, "--", str(base)])
    return cmd


def _decode_path(obj: dict[str, Any]) -> str:
    text = obj.get("text")
    if isinstance(text, str):
        return text
    raw = base64.b64decode(obj.get("bytes", "")) if obj.get("bytes") else b""
    return os.fsdecode(raw)


def _decode_line(lines: dict[str, Any]) -> str:
    text = lines.get("text")
    if isinstance(text, str):
        return text.rstrip("\r\n")
    raw = base64.b64decode(lines.get("bytes", "")) if lines.get("bytes") else b""
    return raw.decode("utf-8", errors="replace").rstrip("\r\n")


def _unsupported_regex(stderr: str) -> bool:
    """rg 因正则语法超出 Rust regex 能力而退出时，调用方应回退 Python re。"""
    lower = stderr.lower()
    return "regex parse error" in lower or "look-around" in lower or "backreference" in lower


def grep(
        base: Path, pattern: str, max_results: int, include_glob: str = ""
) -> GrepResult | None:
    """对 ``base`` 做一次 ripgrep 搜索。

    返回 ``GrepResult`` 表示本次已给出结论（含错误）；返回 ``None`` 表示"rg 不支持这个
    正则，请调用方回退 Python ``re``"。``include_glob`` 非空时追加一条包含 glob
    （`grep_files(..., glob=...)` 下推），仍是一次子进程扫描。
    """
    rg = find_rg()
    if not rg:
        # 不写 "RIPGREP_ENABLED=true"：编码模式的路由链会在开关关闭时也强制尝试 rg，
        # 缺二进制只应说明「找不到 rg」，由调用方决定是否回退 Python。
        return GrepResult(
            engine="ripgrep",
            error=(
                "no rg binary found; install ripgrep, set CHIRON_RG_BIN, "
                "or bundle resources/ripgrep/<platform>"
            ),
        )
    if not base.exists():
        # 与原 Python 遍历一致：不存在的路径不是错误，只是零命中。
        return GrepResult(engine="ripgrep")

    cmd = build_command(rg, base, pattern, include_glob=include_glob)
    creationflags = subprocess.CREATE_NO_WINDOW if os.name == "nt" else 0
    matches: list[GrepMatch] = []
    truncated = False
    with tempfile.TemporaryFile() as err:
        try:
            proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=err, creationflags=creationflags)
        except OSError as exc:
            return GrepResult(engine="ripgrep", error=f"ripgrep failed to start ({rg}): {exc}")
        assert proc.stdout is not None
        try:
            for raw in proc.stdout:
                try:
                    event = json.loads(raw)
                except (ValueError, UnicodeDecodeError):
                    continue
                if event.get("type") != "match":
                    continue
                if len(matches) >= max_results:
                    truncated = True
                    break
                data = event.get("data") or {}
                matches.append(
                    GrepMatch(
                        path=_decode_path(data.get("path") or {}),
                        line_number=int(data.get("line_number", 0)),
                        line=_decode_line(data.get("lines") or {}),
                    )
                )
        finally:
            if truncated:
                proc.terminate()
            try:
                rc = proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                proc.kill()
                rc = proc.wait()
            proc.stdout.close()
        err.seek(0)
        stderr = err.read().decode("utf-8", errors="replace").strip()

    if truncated:
        return GrepResult(matches=matches, truncated=True, reason="budget", engine="ripgrep")
    if rc in (0, 1):
        return GrepResult(matches=matches, engine="ripgrep")
    if rc == 2 and _unsupported_regex(stderr):
        logger.info("ripgrep rejected pattern; falling back to Python re: %s", stderr[:200])
        return None
    return GrepResult(
        engine="ripgrep",
        error=f"ripgrep failed (exit {rc}): {stderr[:300] or 'no stderr'}",
    )
