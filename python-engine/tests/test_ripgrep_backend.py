"""ripgrep 后端（``grep`` 的可选实现）的回归测试。

用一个最小的 fake ``rg``（Python 脚本 + 平台 shim）验证协议接线：
1. 默认关 = 原有 Python 行为（即使找不到 rg 也不受影响）；
2. 开启后走 ``rg --json``：隐藏文件/子目录命中、跳过 ``.chiron`` 内部目录、CRLF 去尾；
3. 达到预算由后端层给出 ``truncated``；
4. rg 不支持的正则（look-around）自动回退 Python ``re``；
5. 找不到二进制时给出明确错误；查找优先级 CHIRON_RG_BIN → 随包资源 → PATH。
"""

from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path

import pytest

from app.backends.local import LocalWorkspaceBackend
from app.config import settings
from app.tools import ripgrep
from app.tools.sandbox import workspace_dir

_FAKE_RG = r'''
import json, os, sys
from pathlib import Path

argv = sys.argv[1:]
pattern = None
root = None
i = 0
while i < len(argv):
    a = argv[i]
    if a == "-e":
        pattern = argv[i + 1]
        i += 2
        continue
    if a == "--":
        root = argv[i + 1]
        break
    i += 1
if pattern and pattern.startswith("(?="):
    sys.stderr.write("rg: regex parse error:\n    " + pattern + "\nerror: look-around, including look-ahead and look-behind, is not supported\n")
    raise SystemExit(2)
rp = Path(root)
files = []
if rp.is_file():
    files = [rp]
else:
    for dirpath, dirnames, filenames in os.walk(rp):
        rel = os.path.relpath(dirpath, rp)
        if rel == ".":
            dirnames[:] = [d for d in dirnames if d != ".chiron"]
        for fn in filenames:
            files.append(Path(dirpath) / fn)
found = False
for f in sorted(files, key=lambda p: str(p)):
    try:
        data = f.read_bytes()
    except OSError:
        continue
    if b"\x00" in data:
        continue
    text = data.decode("utf-8", errors="replace")
    for n, line in enumerate(text.splitlines(keepends=True), start=1):
        if pattern in line:
            found = True
            print(json.dumps({"type": "match", "data": {
                "path": {"text": str(f)},
                "lines": {"text": line},
                "line_number": n,
            }}))
print(json.dumps({"type": "summary", "data": {}}))
raise SystemExit(0 if found else 1)
'''


def _fake_rg(tmp_path: Path) -> str:
    script = tmp_path / "fake_rg.py"
    script.write_text(_FAKE_RG, encoding="utf-8")
    if os.name == "nt":
        shim = tmp_path / "fake_rg.cmd"
        shim.write_text(f'@"{sys.executable}" "{script}" %*\r\n', encoding="ascii")
        return str(shim)
    shim = tmp_path / "fake_rg"
    shim.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n', encoding="ascii")
    shim.chmod(0o755)
    return str(shim)


@pytest.fixture()
def workspace(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    monkeypatch.setenv("SANDBOX_ROOT", str(tmp_path / "sbx"))
    return workspace_dir()


def _rel(match_path: str) -> str:
    return Path(match_path).relative_to(workspace_dir()).as_posix()


def test_switch_defaults_to_off() -> None:
    assert settings.ripgrep_enabled is False


@pytest.mark.asyncio
async def test_switch_off_keeps_python_behavior(workspace: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(settings, "ripgrep_enabled", False)
    # 故意指向不存在的二进制：关闭时根本不该尝试启动 rg。
    monkeypatch.setenv("CHIRON_RG_BIN", str(workspace / "no-such-rg"))
    backend = LocalWorkspaceBackend()
    await backend.write("a.py", "def foo():\r\n    pass\r\n")

    result = await backend.grep(r"(?=def)def", path=".")

    assert result.error is None
    assert [(m.line_number, m.line) for m in result.matches] == [(1, "def foo():")]


@pytest.mark.asyncio
async def test_enabled_greps_via_rg_json(workspace: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(settings, "ripgrep_enabled", True)
    monkeypatch.setenv("CHIRON_RG_BIN", _fake_rg(tmp_path))
    backend = LocalWorkspaceBackend()
    await backend.write("src/a.py", "def foo():\r\n    pass\r\n# def notdef\r\n")
    await backend.write(".hidden", "def secret\n")
    await backend.write("b.txt", "x = 1\n")
    await backend.write(".chiron/out.log", "def internal\n")
    await backend.write("sub/b.py", "def bar():\n")
    (workspace / "bin.dat").write_bytes(b"\x00def\x00")

    result = await backend.grep("def", path=".")

    assert result.error is None
    assert result.truncated is False
    got = sorted((_rel(m.path), m.line_number, m.line) for m in result.matches)
    assert got == [
        (".hidden", 1, "def secret"),
        ("src/a.py", 1, "def foo():"),
        ("src/a.py", 3, "# def notdef"),
        ("sub/b.py", 1, "def bar():"),
    ]


@pytest.mark.asyncio
async def test_enabled_truncates_at_budget(workspace: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(settings, "ripgrep_enabled", True)
    monkeypatch.setenv("CHIRON_RG_BIN", _fake_rg(tmp_path))
    backend = LocalWorkspaceBackend()
    await backend.write("many.txt", "\n".join(f"hit {i}" for i in range(20)) + "\n")

    result = await backend.grep("hit", path=".", max_results=3)

    assert result.error is None
    assert len(result.matches) == 3
    assert result.truncated is True
    assert result.reason == "budget"


@pytest.mark.asyncio
async def test_unsupported_regex_falls_back_to_python_re(
        workspace: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(settings, "ripgrep_enabled", True)
    monkeypatch.setenv("CHIRON_RG_BIN", _fake_rg(tmp_path))
    backend = LocalWorkspaceBackend()
    await backend.write("a.txt", "x=1\ny=2\n")

    result = await backend.grep("(?=x)x", path=".")

    assert result.error is None
    assert [(m.line_number, m.line) for m in result.matches] == [(1, "x=1")]


@pytest.mark.asyncio
async def test_enabled_errors_when_binary_missing(
        workspace: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(settings, "ripgrep_enabled", True)
    monkeypatch.setattr(ripgrep, "find_rg", lambda: None)
    backend = LocalWorkspaceBackend()
    await backend.write("a.txt", "x\n")

    result = await backend.grep("x", path=".")

    assert result.error is not None
    assert "no rg binary" in result.error
    assert result.matches == []


def test_find_rg_precedence(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("CHIRON_RG_BIN", raising=False)
    monkeypatch.setattr(ripgrep, "platform_key", lambda: "win32-x64")
    resources = tmp_path / "resources"
    exe = "rg.exe" if os.name == "nt" else "rg"
    bundled = resources / "ripgrep" / "win32-x64" / exe
    bundled.parent.mkdir(parents=True)
    bundled.write_bytes(b"x")
    monkeypatch.setenv("CHIRON_RESOURCES_DIR", str(resources))
    monkeypatch.setattr(shutil, "which", lambda name: "/from/path/rg")

    # 1) 随包资源优先于 PATH
    assert ripgrep.find_rg() == str(bundled)
    # 2) 显式 CHIRON_RG_BIN 优先于随包资源
    monkeypatch.setenv("CHIRON_RG_BIN", "/custom/rg")
    assert ripgrep.find_rg() == "/custom/rg"
    # 3) 去掉显式变量与资源目录 → 落到 PATH
    monkeypatch.delenv("CHIRON_RG_BIN")
    monkeypatch.delenv("CHIRON_RESOURCES_DIR")
    assert ripgrep.find_rg() == "/from/path/rg"
    # 4) 都没有 → None
    monkeypatch.setattr(shutil, "which", lambda name: None)
    assert ripgrep.find_rg() is None


def test_build_command_flags(tmp_path: Path) -> None:
    cmd = ripgrep.build_command("/path/rg", tmp_path, "needle")

    assert cmd[0] == "/path/rg"
    for flag in ("--json", "--no-config", "--no-ignore", "--hidden", "--sort", "--glob"):
        assert flag in cmd
    assert "--pcre2" not in cmd
    assert "!**/.chiron/**" in cmd
    assert cmd[cmd.index("--sort") + 1] == "path"
    assert cmd[cmd.index("-e") + 1] == "needle"
    assert cmd[-2:] == ["--", str(tmp_path)]


def test_build_command_excludes_vendor_and_build_dirs(tmp_path: Path) -> None:
    cmd = ripgrep.build_command("/path/rg", tmp_path, "needle")
    for name in (".git", "node_modules", "dist", "build", "release", "target"):
        assert f"!**/{name}/**" in cmd
    assert "!**/.chiron/**" in cmd


@pytest.mark.asyncio
async def test_python_fallback_skips_excluded_dirs_and_honours_glob(
        workspace: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(settings, "ripgrep_enabled", False)
    backend = LocalWorkspaceBackend()
    await backend.write("src/hit.py", "needle here\n")
    await backend.write("src/other.js", "needle here too\n")
    await backend.write("node_modules/pkg/hit.js", "needle\n")
    await backend.write("sub/node_modules/nested.js", "needle\n")
    await backend.write(".git/hooks/hit", "needle\n")
    await backend.write("dist/hit.js", "needle\n")
    await backend.write("release/hit.txt", "needle\n")

    all_hits = await backend.grep("needle", path=".")
    assert sorted(_rel(m.path) for m in all_hits.matches) == ["src/hit.py", "src/other.js"]

    py_hits = await backend.grep("needle", path=".", glob="*.py")
    assert [_rel(m.path) for m in py_hits.matches] == ["src/hit.py"]
