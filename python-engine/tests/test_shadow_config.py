"""影子根配置（D3）与卷探测：配置校验、作用域、卷事实。

三个契约：
1. `validate_shadow_root` 只放行"能安全当根用"的绝对路径，并且必须拒绝
   落在项目根/项目 `.git` 内的路径；
2. `shadow_root_scope` 是**请求作用域**的（contextvar），并发两个根不会互相踩；
3. `volume_info` 探测失败时返回空事实而不是抛异常 —— 探测是增强信息，不能拖垮创建。
"""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from app.shadow import clone, paths


@pytest.fixture(autouse=True)
def _no_scope():
    with paths.shadow_root_scope(""):
        yield
    clone.reset_cache()


def test_validate_accepts_absolute_writable_dir(tmp_path: Path) -> None:
    target = tmp_path / "shadows"
    assert paths.validate_shadow_root(str(target)) is None
    assert target.is_dir()
    # 探针文件不该留下
    assert not (target / ".chiron-write-probe").exists()


def test_validate_rejects_relative_path() -> None:
    assert "absolute" in str(paths.validate_shadow_root("relative/shadows"))


def test_validate_rejects_path_inside_project(tmp_path: Path) -> None:
    project = tmp_path / "proj"
    project.mkdir()
    inside = project / "shadows"
    problem = paths.validate_shadow_root(str(inside), project_root=project)
    assert problem and "inside the project root" in problem


def test_validate_rejects_path_inside_dot_git(tmp_path: Path) -> None:
    project = tmp_path / "proj"
    (project / ".git").mkdir(parents=True)
    inside = project / ".git" / "shadow"
    problem = paths.validate_shadow_root(str(inside), project_root=project)
    assert problem and ".git" in problem


def test_invalid_scope_is_ignored_and_reason_kept(tmp_path: Path) -> None:
    """非法配置不静默生效：回落到默认根，同时把原因留给 status 显示。"""
    default_root = paths.shadow_root()
    with paths.shadow_root_scope("relative/not/allowed"):
        assert paths.shadow_root() == default_root
        assert "absolute" in paths.invalid_scope_reason()


def test_scope_switches_root_and_restores(tmp_path: Path) -> None:
    first, second = tmp_path / "a", tmp_path / "b"
    first.mkdir()
    second.mkdir()
    default_root = paths.shadow_root()
    with paths.shadow_root_scope(str(first)):
        assert paths.shadow_root() == first
        with paths.shadow_root_scope(str(second)):
            assert paths.shadow_root() == second
        assert paths.shadow_root() == first
    assert paths.shadow_root() == default_root


def test_scope_is_isolated_between_tasks(tmp_path: Path) -> None:
    """两个"请求"用不同根时不能互相踩（这正是用 contextvar 而不是全局变量的原因）。"""
    import asyncio

    one, two = tmp_path / "one", tmp_path / "two"
    one.mkdir()
    two.mkdir()
    seen: dict[str, Path] = {}

    async def worker(name: str, root: Path) -> None:
        with paths.shadow_root_scope(str(root)):
            await asyncio.sleep(0.01)
            seen[name] = paths.shadow_root()

    async def main() -> None:
        await asyncio.gather(worker("a", one), worker("b", two))

    asyncio.run(main())
    assert seen["a"] == one
    assert seen["b"] == two


def test_volume_info_reports_fs_and_free(tmp_path: Path) -> None:
    info = clone.volume_info(tmp_path, tmp_path)
    assert info.fs  # 至少能认出文件系统名（Windows: ntfs/refs；POSIX: btrfs/xfs/apfs/…）
    assert info.free_bytes > 0
    assert info.same_volume_as_source is True
    payload = info.as_dict()
    assert payload["root"]
    assert "tight_free" in payload


def test_volume_info_tolerates_missing_path(tmp_path: Path) -> None:
    """影根首次创建前并不存在：必须用最近的存在祖先探测，而不是报"不可用"。"""
    missing = tmp_path / "does" / "not" / "exist"
    info = clone.volume_info(missing, tmp_path)
    assert info.free_bytes > 0


def test_choose_strategy_is_serial_by_default(tmp_path: Path) -> None:
    """默认策略必须是串行复制：同机实测线程池/checkout 都更慢（见 clone.py 模块头）。"""
    info = clone.volume_info(tmp_path, tmp_path)
    assert clone.choose_strategy(info) == clone.STRATEGY_SERIAL


def test_projfs_probe_never_raises(tmp_path: Path) -> None:
    """能力探测是增强信息：本机没装 ProjFS 也必须给出确定的 False，而不是异常。

    notes 的口径是**平台正确**：ProjFS 是 Windows 可选功能，只有 Windows 该给
    `Enable-WindowsOptionalFeature ... Client-ProjFS`；在 POSIX 上给这条命令是错的
    （用户照做会失败），那里要说明的是"零拷贝靠 reflink/clonefile，而当前 fs 不支持"。
    """
    available = clone.projfs_available()
    assert isinstance(available, bool)
    payload = clone.volume_info(tmp_path, tmp_path).as_dict()
    assert payload["projfs"] is available
    notes = " ".join(payload["notes"])
    if os.name == "nt":
        if not available:
            # 没有 ProjFS 时 notes 必须说明启用方式，否则用户不知道为什么"零拷贝"没生效。
            assert "Client-ProjFS" in notes
    else:
        assert "Client-ProjFS" not in notes, "POSIX 上不该出现 Windows 的启用命令"
        if payload["cow"] == "none":
            assert "ProjFS is Windows-only" in notes


def test_scope_root_env_fallback(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """没下发配置时退回 `CHIRON_SHADOW_ROOT`（部署级 env）。"""
    monkeypatch.setenv("CHIRON_SHADOW_ROOT", str(tmp_path))
    assert paths.shadow_root() == Path(os.path.realpath(tmp_path))
