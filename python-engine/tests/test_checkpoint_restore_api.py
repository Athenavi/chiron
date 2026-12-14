"""检查点恢复 API：本地普通目录与 client 镜像根的端到端回归。"""

from __future__ import annotations

from pathlib import Path

import pytest

from app.agent import checkpoint_service as cs
from app.api import checkpoints


class _Request:
    pass


class _DB:
    def __init__(self, checkpoint: dict, manifest: list[dict]) -> None:
        self.checkpoint = checkpoint
        self.manifest = manifest
        self.applied = False

    async def fetch_one(self, _query: str, _args: object) -> dict:
        return self.checkpoint

    async def fetch_all(self, _query: str, _args: object) -> list[dict]:
        return self.manifest

    async def execute(self, _query: str, _args: object) -> None:
        self.applied = True


@pytest.mark.asyncio
@pytest.mark.parametrize("client_mirror", [False, True])
async def test_restore_plain_checkpoint_uses_trusted_mirror_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, client_mirror: bool
) -> None:
    monkeypatch.setenv("GIT_CEILING_DIRECTORIES", str(tmp_path))
    root = tmp_path / "workspace"
    root.mkdir()
    (root / "a.txt").write_text("before\n", encoding="utf-8")
    state = tmp_path / "state"
    record = cs.create_checkpoint(
        root, session_id="s1", seq=1, kind="pre_turn", state_dir=state
    )
    assert record is not None

    (root / "a.txt").write_text("after\n", encoding="utf-8")
    (root / "new.txt").write_text("new\n", encoding="utf-8")
    fake_db = _DB(
        {
            "state": "ok",
            "session_id": "s1",
            "tree_sha": record.tree_sha,
            # client 项目库里存的是设备路径，恢复时不能把它当服务端 root。
            "root_path": r"D:\device\project" if client_mirror else str(root),
        },
        [{"path": path, "sha256": digest} for path, digest in record.untracked],
    )
    monkeypatch.setattr(checkpoints, "_verify_gateway_key", lambda _request: None)
    monkeypatch.setattr("app.db_client.get_db_client", lambda: fake_db)
    monkeypatch.setenv("CHIRON_CHECKPOINT_STATE_DIR", str(state))

    body = checkpoints.RestoreRequest(
        checkpoint_id="cp1",
        root=str(root) if client_mirror else None,
        allow_delete=True,
    )
    result = await checkpoints.restore_checkpoint(_Request(), body)

    assert result["ok"] is True, result["failed"]
    assert (root / "a.txt").read_text(encoding="utf-8") == "before\n"
    assert not (root / "new.txt").exists()
    assert fake_db.applied is True
    assert not (root / ".git").exists()


class _NullManifestDB(_DB):
    """模拟网关对**空结果集**的真实响应：``{"rows": null}``。

    `UnifiedDBClient.fetch_all` 曾经把它原样返回成 `None`，端点遍历时抛
    `TypeError` → 500 → 前端只剩"请求失败，请稍后重试"。这个替身把那个形状
    固定在测试里：**该点没有未跟踪文件**是完全正常的状态（真实故障就是它）。
    """

    async def fetch_all(self, _query: str, _args: object) -> None:  # type: ignore[override]
        return None


@pytest.mark.asyncio
async def test_restore_tolerates_null_manifest_from_gateway(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """空清单（rows=null）必须被当成"没有未跟踪文件"，而不是 500。"""
    monkeypatch.setenv("GIT_CEILING_DIRECTORIES", str(tmp_path))
    root = tmp_path / "workspace"
    root.mkdir()
    state = tmp_path / "state"
    record = cs.create_checkpoint(
        root, session_id="s1", seq=1, kind="pre_turn", state_dir=state
    )
    assert record is not None
    assert not record.untracked
    assert record.file_count == 0

    fake_db = _NullManifestDB(
        {
            "state": "ok",
            "session_id": "s1",
            "tree_sha": record.tree_sha,
            "file_count": 0,
            "root_path": str(root),
        },
        None,  # 网关 {"rows": null} → fetch_all 修复前返回 None
    )
    monkeypatch.setattr(checkpoints, "_verify_gateway_key", lambda _request: None)
    monkeypatch.setattr("app.db_client.get_db_client", lambda: fake_db)
    monkeypatch.setenv("CHIRON_CHECKPOINT_STATE_DIR", str(state))

    result = await checkpoints.restore_checkpoint(
        _Request(), checkpoints.RestoreRequest(checkpoint_id="cp1")
    )

    assert result["ok"] is True, result["failed"]
    assert fake_db.applied is True


def _git(root: Path, *args: str) -> None:
    import subprocess

    proc = subprocess.run(
        ["git", "-C", str(root), *args], capture_output=True, text=True, check=False
    )
    assert proc.returncode == 0, proc.stderr


@pytest.mark.asyncio
async def test_index_endpoint_exports_patch_before_staging(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """改索引前必须导出旧暂存补丁；stage 只处理给定路径。"""
    monkeypatch.setenv("GIT_CEILING_DIRECTORIES", str(tmp_path))
    root = tmp_path / "repo"
    root.mkdir()
    _git(root, "init", "-q")
    _git(root, "config", "user.email", "t@t")
    _git(root, "config", "user.name", "t")
    _git(root, "config", "commit.gpgsign", "false")
    (root / "a.txt").write_text("one\n", encoding="utf-8")
    _git(root, "add", "a.txt")
    _git(root, "commit", "-qm", "base")

    # 回滚前用户已暂存的内容：补丁里必须出现它。
    (root / "a.txt").write_text("staged\n", encoding="utf-8")
    _git(root, "add", "a.txt")

    fake_db = _DB({"backend": "git", "root_path": str(root)}, [])
    monkeypatch.setattr(checkpoints, "_verify_gateway_key", lambda _request: None)
    monkeypatch.setattr("app.db_client.get_db_client", lambda: fake_db)

    out = await checkpoints.checkpoint_index(
        _Request(),
        checkpoints.IndexRequest(checkpoint_id="cp1", mode="stage", paths=["a.txt"]),
    )

    assert out["ok"] is True, out["failed"]
    assert out["done"] == ["a.txt"]
    assert "+staged" in out["patch_text"]
    assert out["patch_truncated"] is False
