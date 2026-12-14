"""P0.5 回归：git 检查点原语（snapshot / diff / restore）。

这里验证的都是**用实测换来的**结论，
每一条都对应一个真实踩过的坑，因此不是"补充覆盖率"的凑数用例：

* 密钥：pathspec 排除 vs ``add`` 后 ``rm --cached`` 的泄漏差异；
* ``-z``：不用它中文路径会被八进制转义；
* CRLF：``git show`` 静默改行尾，``cat-file --filters`` 才保真；
* 三分类：``removed`` 默认不删（安全默认）；
* 两阶段：失败必须逐文件报告，且不回退已落地的文件。

另外三条是本次落地时**新发现**的缺陷（都有实测样本），单独立了回归用例：
已提交的 ``.env`` 随 ``read-tree HEAD`` 漏进树；用户已 ``git add`` 的新文件
被三处机制同时漏掉；已跟踪的超限文件同样漏进树。
"""

from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

import pytest

from app.agent import git_checkpoint as gc

# ---------------------------------------------------------------------------
# 脚手架
# ---------------------------------------------------------------------------


def _git(root: Path, *args: str) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", "-C", str(root), *args],
        capture_output=True,
        check=False,
    )


def _init(path: Path, *, autocrlf: str = "false") -> Path:
    path.mkdir(parents=True, exist_ok=True)
    assert _git(path, "init", "-q").returncode == 0
    for key, value in (
        ("user.email", "t@t"),
        ("user.name", "t"),
        ("commit.gpgsign", "false"),
        ("core.autocrlf", autocrlf),
    ):
        assert _git(path, "config", key, value).returncode == 0
    return path


def _commit_all(path: Path, msg: str = "base") -> None:
    assert _git(path, "add", "-A").returncode == 0
    proc = _git(path, "commit", "-qm", msg)
    assert proc.returncode == 0, proc.stderr


class Env:
    """一个仓库 + 工作区之外的 index / CAS 目录。"""

    def __init__(self, tmp_path: Path, *, autocrlf: str = "false") -> None:
        # index 必须与工作区分离：放进工作区会被 add 收进快照，
        # 于是 write-tree 每次都不同（模块头部第 1 条）。
        self.root = _init(tmp_path / "repo", autocrlf=autocrlf)
        self.state = tmp_path / "state"
        self.state.mkdir(parents=True, exist_ok=True)
        self.index = self.state / "snap.idx"
        self.store = self.state / "untracked"

    def write(self, rel: str, data: bytes | str) -> Path:
        path = self.root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data.encode() if isinstance(data, str) else data)
        return path

    def snap(self, **kwargs: object) -> gc.Snapshot:
        return gc.snapshot(
            self.root,
            index_file=self.index,
            store_root=self.store,
            **kwargs,  # type: ignore[arg-type]
        )

    def restore(self, target: gc.Snapshot, **kwargs: object) -> gc.RestoreResult:
        return gc.restore(
            self.root,
            target=target,
            store_root=self.store,
            index_file=self.index,
            **kwargs,  # type: ignore[arg-type]
        )

    def status(self) -> str:
        return _git(self.root, "status", "--porcelain").stdout.decode()


@pytest.fixture()
def env(tmp_path: Path) -> Env:
    return Env(tmp_path)


# ---------------------------------------------------------------------------
# 排除规则
# ---------------------------------------------------------------------------


def test_is_excluded_matches_basename_dir_and_glob() -> None:
    assert gc._is_excluded(".env", gc.SECRET_GLOBS)
    assert gc._is_excluded("sub/.env", gc.SECRET_GLOBS)
    assert gc._is_excluded("sub/deep/.env.local", gc.SECRET_GLOBS)
    assert gc._is_excluded("node_modules/pkg/index.js", gc.NOISE_GLOBS)
    assert gc._is_excluded("a/b/node_modules/x.js", gc.NOISE_GLOBS)
    assert gc._is_excluded("package.pem", gc.SECRET_GLOBS)
    assert not gc._is_excluded("src/app.py", gc.SECRET_GLOBS + gc.NOISE_GLOBS)


def test_is_excluded_does_not_eat_dot_prefix() -> None:
    """``rel.lstrip("./")`` 按字符集剥离，会把 ``.env`` 变成 ``env``。

    这是落地时差点写进去的真实缺陷：密钥排除在 Python 侧整个失效，
    而 git 侧仍然排除 —— 于是清单与树对不上，用户看不到任何异常。
    """
    assert gc._is_excluded("./.env", gc.SECRET_GLOBS)
    assert gc._is_excluded("./sub/.env", gc.SECRET_GLOBS)


def test_exclude_spec_covers_root_and_nested() -> None:
    spec = gc._exclude_spec(["node_modules/**"])
    assert ":(exclude,glob)node_modules/**" in spec
    assert ":(exclude,glob)**/node_modules/**" in spec


# ---------------------------------------------------------------------------
# snapshot：基本语义
# ---------------------------------------------------------------------------


def test_snapshot_is_idempotent(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    first = env.snap()
    second = env.snap()
    assert first.tree == second.tree
    assert first.tree == _git(env.root, "rev-parse", "HEAD^{tree}").stdout.decode().strip()


def test_snapshot_sees_uncommitted_edits(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    head_tree = env.snap().tree
    env.write("a.py", "print(2)\n")
    snap = env.snap()
    assert snap.tree != head_tree
    assert gc._read_blob(env.root, snap.tree, "a.py") == b"print(2)\n"


def test_snapshot_without_any_commit(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    snap = env.snap()  # read-tree HEAD 失败 → --empty，不应抛
    assert snap.tree
    assert "a.py" not in snap.tree_paths  # 无 HEAD，未跟踪走 CAS
    assert "a.py" in snap.untracked


def test_snapshot_keeps_tracked_dir_named_dist(env: Env) -> None:
    """噪声排除不能作用于**已跟踪**文件。

    若按 ``dist/**`` 排除已跟踪路径，用户那个叫 ``dist`` 的源码目录会被静默剔掉 ——
    这类丢失最难排查，因为 git 自己认为一切正常。
    """
    env.write("dist/lib.py", "VALUE = 1\n")
    _commit_all(env.root)
    snap = env.snap()
    assert "dist/lib.py" in snap.tree_paths


def test_snapshot_handles_non_ascii_and_space_paths(env: Env) -> None:
    """``-z`` 解析：默认 ``core.quotepath`` 会把中文转成八进制转义。"""
    env.write("中文 文件名.py", "x = 1\n")
    _commit_all(env.root)
    snap = env.snap()
    assert "中文 文件名.py" in snap.tree_paths


# ---------------------------------------------------------------------------
# snapshot：密钥
# ---------------------------------------------------------------------------


def test_untracked_secret_is_not_written_anywhere(env: Env) -> None:
    """未跟踪的 ``.env`` 既不进树，也不进对象库，也不进 CAS。"""
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write(".env", "TOPSECRET=1\n")
    snap = env.snap()

    assert ".env" not in snap.tree_paths
    assert ".env" not in snap.untracked
    assert snap.skipped_secrets >= 1

    # 对象库里不能有任何 blob 含明文。这是 pathspec 排除与
    # "add 后 rm --cached" 的分水岭：后者会留下可被 fsck 捞出的 blob。
    objects = _git(env.root, "cat-file", "--batch-all-objects", "--batch")
    assert b"TOPSECRET" not in objects.stdout


def test_committed_secret_is_removed_from_tree(env: Env) -> None:
    """用户**提交过** ``.env`` 时，``read-tree HEAD`` 会把它带进索引。

    pathspec 排除只作用于"这次要 add 的路径"，管不到索引里已有的条目。
    实测（$TMPDIR/headenv）确认：只加 pathspec 时树里仍然有 ``.env``。
    因此快照必须额外 ``update-index --force-remove``。
    """
    env.write("a.py", "print(1)\n")
    env.write(".env", "TOPSECRET=1\n")
    _commit_all(env.root)
    assert ".env" in _git(env.root, "ls-tree", "-r", "--name-only", "HEAD").stdout.decode()

    snap = env.snap()
    assert ".env" not in snap.tree_paths
    # 工作区文件不能被删掉 —— 我们只摘索引条目。
    assert (env.root / ".env").exists()


def test_oversized_tracked_file_is_excluded(env: Env) -> None:
    """已跟踪的超限文件同样会随 ``read-tree HEAD`` 漏进来，机理与密钥一致。"""
    env.write("small.py", "x = 1\n")
    env.write("big.bin", "y" * 64)
    _commit_all(env.root)

    snap = env.snap(limits=gc.Limits(max_file_bytes=10))
    assert "big.bin" not in snap.tree_paths
    assert "small.py" in snap.tree_paths
    assert snap.skipped_oversized >= 1


# ---------------------------------------------------------------------------
# snapshot：用户已暂存的新文件（落地时新发现的缺陷）
# ---------------------------------------------------------------------------


def test_staged_new_file_is_included(env: Env) -> None:
    """用户 ``git add`` 过、但还没提交的新文件，三处机制都不管。

    * ``read-tree HEAD`` 里没有它；
    * ``add -u`` 只更新"已跟踪"，它不叫已跟踪；
    * ``ls-files -o`` 因为它已进索引，也不算未跟踪。

    实测（$TMPDIR/staged）确认它会**整个消失**。这是最坏的一类丢失：用户已经
    明确表达过"这个文件要留下"。
    """
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write("new.py", "print('new')\n")
    assert _git(env.root, "add", "new.py").returncode == 0

    snap = env.snap()
    assert "new.py" in snap.tree_paths
    assert gc._read_blob(env.root, snap.tree, "new.py") == b"print('new')\n"


def test_staged_secret_new_file_is_still_excluded(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write(".env.production", "TOPSECRET=1\n")
    assert _git(env.root, "add", "-f", ".env.production").returncode == 0

    snap = env.snap()
    assert ".env.production" not in snap.tree_paths
    # 用户自己 `add -f` 时 blob 已经落盘，我们无权也不该阻止这个显式操作；
    # 但检查点**不能**再把它引用进树或清单。
    assert ".env.production" not in snap.untracked
    assert ".env.production" not in snap.tree_paths


# ---------------------------------------------------------------------------
# 未跟踪文件：CAS（D4）
# ---------------------------------------------------------------------------


def test_untracked_goes_to_cas_not_objects(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write("notes.txt", "agent note UNIQUE_MARKER\n")

    snap = env.snap()
    assert "notes.txt" in snap.untracked
    digest = snap.untracked["notes.txt"]
    store = gc.UntrackedStore(env.store)
    assert store.get(digest) == b"agent note UNIQUE_MARKER\n"
    # 哈希分片：<2 字符>/<剩余 62 字符>
    assert (env.store / digest[:2] / digest[2:]).exists()
    assert len(digest) == 64
    # 不进 git 对象库 —— 这是 D4 选 CAS 而非 add -A 的理由
    objects = _git(env.root, "cat-file", "--batch-all-objects", "--batch")
    assert b"UNIQUE_MARKER" not in objects.stdout


def test_untracked_dedup_by_content(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write("one.txt", "same\n")
    env.write("two.txt", "same\n")
    snap = env.snap()
    assert snap.untracked["one.txt"] == snap.untracked["two.txt"]


def test_untracked_includes_ignored_but_not_blacklisted(env: Env) -> None:
    """产品决策：ignored 文件要保护；内置黑名单仍排除。"""
    env.write("a.py", "print(1)\n")
    env.write(".gitignore", "ignored.txt\nnode_modules/\n")
    _commit_all(env.root)
    env.write("ignored.txt", "x\n")
    env.write("node_modules/x.js", "x\n")
    snap = env.snap()
    assert "ignored.txt" in snap.untracked
    assert "node_modules/x.js" not in snap.untracked


def test_untracked_store_detects_corruption(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write("notes.txt", "payload\n")
    digest = env.snap().untracked["notes.txt"]
    target = env.store / digest[:2] / digest[2:]
    target.write_bytes(b"tampered\n")
    with pytest.raises(gc.GitError, match="corrupt"):
        gc.UntrackedStore(env.store).get(digest)


# ---------------------------------------------------------------------------
# diff：三分类
# ---------------------------------------------------------------------------


def test_diff_three_classes(env: Env) -> None:
    env.write("keep.py", "v1\n")
    env.write("gone.py", "bye\n")
    _commit_all(env.root)
    env.write("note.txt", "keep me\n")
    target = env.snap()

    env.write("keep.py", "v2\n")
    (env.root / "gone.py").unlink()
    env.write("fresh.py", "hello\n")
    _commit_all(env.root, "second")
    (env.root / "note.txt").unlink()
    env.write("other.txt", "drop\n")
    current = env.snap()

    plan = gc.diff(env.root, current=current, target=target)
    assert "keep.py" in plan.restored
    assert "gone.py" in plan.added
    assert "note.txt" in plan.added
    assert "fresh.py" in plan.removed
    assert "other.txt" in plan.removed
    assert not plan.is_empty()


def test_diff_protected_paths_never_become_removable(env: Env) -> None:
    """命中保护列表的路径只进 ``protected_removed``，绝不进 ``removed``。

    否则回滚 UI 会诱导非技术用户勾选"删除 node_modules"。
    """
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    env.write("cache/x.txt", "temp\n")
    current = env.snap()
    # 手工构造一个"不含 cache/x.txt"的目标快照
    target = gc.Snapshot(tree=current.tree, tree_paths=current.tree_paths, mode="store")

    plan = gc.diff(env.root, current=current, target=target, protected=("cache/**",))
    assert "cache/x.txt" in plan.protected_removed
    assert "cache/x.txt" not in plan.removed


def test_diff_empty_when_unchanged(env: Env) -> None:
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    snap = env.snap()
    assert gc.diff(env.root, current=snap, target=snap).is_empty()


# ---------------------------------------------------------------------------
# restore
# ---------------------------------------------------------------------------


def test_restore_rewrites_modified_file(env: Env) -> None:
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("a.py", "v2\n")
    result = env.restore(target)
    assert result.ok
    assert "a.py" in result.written
    assert (env.root / "a.py").read_bytes() == b"v1\n"
    assert env.status() == ""


def test_restore_recreates_deleted_directory(env: Env) -> None:
    """恢复 ``added`` 类必须先 ``mkdir -p`` 父目录（实测）。"""
    env.write("sub/deep/a.py", "deep\n")
    _commit_all(env.root)
    target = env.snap()

    shutil.rmtree(env.root / "sub")
    result = env.restore(target)
    assert result.ok
    assert "sub/deep/a.py" in result.added
    assert (env.root / "sub/deep/a.py").read_bytes() == b"deep\n"


def test_restore_does_not_delete_by_default(env: Env) -> None:
    """D5 未定案时的安全默认：``removed`` 只报告，不动手。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("new.py", "agent created\n")
    result = env.restore(target)
    assert (env.root / "new.py").exists()
    assert "new.py" in result.skipped_removed
    assert result.deleted == ()


def test_restore_deletes_when_explicitly_allowed(env: Env) -> None:
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("new.py", "agent created\n")
    result = env.restore(target, allow_delete=True)
    assert result.deleted == ("new.py",)
    assert not (env.root / "new.py").exists()


def test_restore_single_path(env: Env) -> None:
    env.write("a.py", "v1\n")
    env.write("b.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("a.py", "v2\n")
    env.write("b.py", "v2\n")
    result = env.restore(target, paths=["a.py"])
    assert result.written == ("a.py",)
    assert (env.root / "a.py").read_bytes() == b"v1\n"
    assert (env.root / "b.py").read_bytes() == b"v2\n"


def test_restore_untracked_from_cas(env: Env) -> None:
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    env.write("note.txt", "original note\n")
    target = env.snap()

    env.write("note.txt", "agent rewrote this\n")
    result = env.restore(target)
    assert result.ok
    assert "note.txt" in result.written
    assert (env.root / "note.txt").read_bytes() == b"original note\n"


def test_restore_preserves_crlf(env: Env, tmp_path: Path) -> None:
    """``git show`` 会静默把 CRLF 改成 LF；``cat-file --filters`` 才保真。"""
    crlf_env = Env(tmp_path, autocrlf="true")
    crlf_env.write("f.txt", b"line1\r\nline2\r\n")
    _commit_all(crlf_env.root)
    # 仓库内存的是规范化后的 LF
    assert _git(crlf_env.root, "cat-file", "blob", "HEAD:f.txt").stdout == b"line1\nline2\n"

    target = crlf_env.snap()
    crlf_env.write("f.txt", b"line1\r\nline2\r\nMOD\r\n")

    result = crlf_env.restore(target)
    assert result.ok
    assert (crlf_env.root / "f.txt").read_bytes() == b"line1\r\nline2\r\n"
    assert crlf_env.status() == ""


def test_restore_replays_capture_time_eol_config(tmp_path: Path) -> None:
    """建点后用户改了 ``core.autocrlf``：回滚仍按建点时刻的规则还原字节。

    ``cat-file --filters`` 读的是**当前**配置。不重放时，同一棵树会在改过设置的
    仓库里还原出不同换行符 —— ``git status`` 立刻变脏，且不是用户改的。
    """
    env = Env(tmp_path, autocrlf="true")
    env.write("f.txt", b"line1\nline2\n")
    _commit_all(env.root)
    # 让工作区变成真正的 "autocrlf=true 检出" 结果（CRLF）。
    (env.root / "f.txt").unlink()
    checkout = _git(env.root, "checkout", "--", "f.txt")
    assert checkout.returncode == 0, checkout.stderr
    assert (env.root / "f.txt").read_bytes() == b"line1\r\nline2\r\n"

    target = env.snap()
    assert target.git_config.get("core.autocrlf") == "true"

    # 用户在建点之后改了 EOL 设置。
    assert _git(env.root, "config", "core.autocrlf", "false").returncode == 0
    env.write("f.txt", b"changed\n")
    result = env.restore(target)

    assert not result.failed, result.failed
    assert (env.root / "f.txt").read_bytes() == b"line1\r\nline2\r\n"


def test_restore_reports_partial_failure(
    env: Env, monkeypatch: pytest.MonkeyPatch
) -> None:
    """落地阶段失败必须逐文件报告，且**不回退**已落地的文件。

    真实样本是只读文件让 ``cp`` 报 ``Permission denied``，其余文件已经落地。
    这里用注入失败来稳定复现同一分支 —— 反转已落地的文件风险更大。
    """
    env.write("a.py", "v1\n")
    env.write("b.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()
    env.write("a.py", "v2\n")
    env.write("b.py", "v2\n")

    real_replace = os.replace
    calls = {"n": 0}

    def flaky(src: str, dst: str) -> None:
        calls["n"] += 1
        if calls["n"] == 2:
            raise OSError("Permission denied")
        return real_replace(src, dst)

    monkeypatch.setattr(gc.os, "replace", flaky)
    result = env.restore(target)

    assert not result.ok
    assert len(result.failed) == 1
    assert len(result.written) + len(result.added) == 1
    landed = {*result.written, *result.added}
    assert landed <= {"a.py", "b.py"}
    assert (env.root / next(iter(landed))).read_bytes() == b"v1\n"


def test_restore_does_not_clobber_caller_index(env: Env) -> None:
    """``restore`` 只用一个派生的探测 index，不动调用方的热态 index。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    sentinel = b"SENTINEL-INDEX-BYTES"
    env.index.write_bytes(sentinel)
    env.write("a.py", "v2\n")

    env.restore(target)
    assert env.index.read_bytes() == sentinel


def test_monorepo_subdir_snapshot_only_contains_subtree(tmp_path: Path) -> None:
    """项目根嵌在父仓库里时：**只快照子目录子树**，绝不把父仓库文件卷进来。

    缺陷形态（实测）：``git -C <子目录>`` 会向上找到父仓库，``read-tree HEAD`` 是
    **仓库全局**口径。若不做前缀裁剪，``write-tree`` 会把父仓库的所有文件写进快照，
    而 ``ls-tree`` 在子目录里又按前缀过滤，读回来只剩子目录那几条 —— 用户看到
    "保护了 3 个文件"，实际整个 monorepo（含别的项目的密钥）都被复制进了对象库。

    判据：树里只有项目根口径的路径；镜子（``sibling/``）里的文件一个都不在。
    """
    repo = _init(tmp_path / "repo")
    proj = repo / "packages" / "foo"
    proj.mkdir(parents=True)
    (proj / "a.py").write_bytes(b"v1\n")
    (proj / "src").mkdir()
    (proj / "src" / "b.py").write_bytes(b"b\n")
    sibling = repo / "packages" / "sibling"
    sibling.mkdir(parents=True)
    (sibling / "secret.py").write_bytes(b"SIBLING\n")
    (repo / "root_only.py").write_bytes(b"ROOT\n")
    _commit_all(repo)

    state = tmp_path / "state"
    state.mkdir()
    snap = gc.snapshot(proj, index_file=state / "snap.idx", store_root=state / "untracked")

    # 项目根口径：只有子目录里的这两个文件。
    assert snap.tree_paths == {"a.py", "src/b.py"}
    # 树本身（仓库根口径）也只含前缀下的路径。
    full = _git(repo, "ls-tree", "-r", "--name-only", "--full-name", snap.tree)
    listed = full.stdout.decode().split()
    assert sorted(listed) == ["packages/foo/a.py", "packages/foo/src/b.py"]


def test_monorepo_restore_lands_in_subdir_and_spares_siblings(tmp_path: Path) -> None:
    """子目录项目的回滚落在子目录里，且一个字节都不碰兄弟目录。

    这是"路径口径"最容易错的地方：``diff-tree`` / ``ls-tree`` 是仓库根口径，
    而 ``restore`` 用 ``root / path`` 落地。口径混一次，文件就会写进
    ``packages/foo/packages/foo/...``，而 ``ok=True``。
    """
    repo = _init(tmp_path / "repo")
    proj = repo / "packages" / "foo"
    proj.mkdir(parents=True)
    (proj / "a.py").write_bytes(b"v1\n")
    sibling = repo / "packages" / "sibling"
    sibling.mkdir(parents=True)
    (sibling / "keep.py").write_bytes(b"KEEP\n")
    _commit_all(repo)

    state = tmp_path / "state"
    state.mkdir()
    index = state / "snap.idx"
    store = state / "untracked"
    target = gc.snapshot(proj, index_file=index, store_root=store)

    # 两边都改：子目录里改内容 + 新建文件，兄弟目录也改（回滚不该动它）。
    (proj / "a.py").write_bytes(b"v2\n")
    (proj / "new.py").write_bytes(b"agent\n")
    (sibling / "keep.py").write_bytes(b"CHANGED-BY-USER\n")

    result = gc.restore(proj, target=target, store_root=store, index_file=index)

    assert result.ok, result.failed
    assert (proj / "a.py").read_bytes() == b"v1\n"
    # new.py 是 agent 新建的：目标里没有 ⇒ 只进 removed 清单，默认不删。
    assert "new.py" in result.skipped_removed
    assert (proj / "new.py").exists()
    # 兄弟目录原样（哪怕内容脏了，也不该被"回滚"成别的东西）。
    assert (sibling / "keep.py").read_bytes() == b"CHANGED-BY-USER\n"
    # 没有把仓库根路径重复拼进子目录。
    assert not (proj / "packages").exists()


def test_nested_root_does_not_contribute_other_sessions_refs(tmp_path: Path) -> None:
    """父仓库里**别的会话**的检查点 ref 不参与子目录会话的序号计算。

    monorepo 支持后，子目录项目的 ref 也写在父仓库里（既定设计），因此
    "父仓库有 ref" 本身不再是否决条件；隔离靠 ref 名里的 session_id。
    这里钉住两点：别的会话不影响本会话；本会话自己写下的 ref 要能数到。
    """
    repo = _init(tmp_path / "repo")
    proj = repo / "packages" / "foo"
    proj.mkdir(parents=True)
    (proj / "a.py").write_bytes(b"v1\n")
    _commit_all(repo)
    # 父仓库里存在一个"别的会话"的检查点 ref
    tree = _git(repo, "write-tree").stdout.decode().strip()
    sha = gc.commit_tree(repo, tree=tree)
    gc.write_ref(repo, "refs/chiron/checkpoints/parent-session/000001-pre_turn", sha)

    assert gc.next_checkpoint_seq(proj, "child-session") == 1

    # 子目录项目写下的 ref 落在同一个仓库，并且参与**本会话**的序号计算。
    state = tmp_path / "state"
    state.mkdir()
    snap = gc.snapshot(proj, index_file=state / "snap.idx", store_root=state / "untracked")
    child = gc.commit_tree(proj, tree=snap.tree)
    gc.write_ref(proj, gc.checkpoint_ref("child-session", 1, "pre_turn"), child)

    assert gc.next_checkpoint_seq(proj, "child-session") == 2
    # 别的会话仍然不受影响。
    assert gc.next_checkpoint_seq(proj, "parent-session") == 2
    assert gc.next_checkpoint_seq(proj, "third-session") == 1


def test_monorepo_snapshot_records_gitlink_without_content(tmp_path: Path) -> None:
    """边界：工作区里有 submodule / 内嵌仓库（gitlink）时，只记指针、不记内容。

    实测（本用例即样本）：父仓库里嵌一个已提交的内嵌仓库，父仓库 ``git add``
    记下的是 ``160000`` 的 gitlink。快照里它只有**指针**（子仓库内容不在树里），
    因此：

    * ``tree_paths`` 不含它（不是普通文件），``non_regular`` 含它（项目根口径）；
    * 回滚把它报进 ``unsupported`` —— 不是"忘了恢复"，而是**结构上无法恢复**
      （要由用户自己 ``git submodule update``）。静默跳过才是不可接受的。

    前缀裁剪也必须处理它：gitlink 在项目根子树之外时同样要被摘掉。
    """
    repo = _init(tmp_path / "repo")
    lib = repo / "packages" / "foo" / "vendor" / "lib"
    lib.mkdir(parents=True)
    lib_self = _init(lib)
    (lib_self / "x.py").write_bytes(b"x\n")
    _commit_all(lib_self, "lib")
    proj = repo / "packages" / "foo"
    (proj / "a.py").write_bytes(b"a\n")
    sibling = repo / "packages" / "sibling"
    sibling.mkdir(parents=True)
    (sibling / "s.py").write_bytes(b"s\n")
    _commit_all(repo)

    state = tmp_path / "state"
    state.mkdir()
    snap = gc.snapshot(proj, index_file=state / "snap.idx", store_root=state / "untracked")

    assert snap.tree_paths == {"a.py"}
    assert snap.non_regular == {"vendor/lib"}
    assert _git(repo, "ls-tree", "-r", "--name-only", snap.tree).stdout.decode().split() == [
        "packages/foo/a.py",
        "packages/foo/vendor/lib",
    ]
    result = gc.restore(proj, target=snap, store_root=state / "untracked", index_file=state / "snap.idx")
    assert result.unsupported == ("vendor/lib",)
    assert result.ok, result.failed


def test_monorepo_untracked_subdir_falls_back_to_cas(tmp_path: Path) -> None:
    """子目录在父仓库里**还没有任何已跟踪文件**时：走 CAS，而不是"快照为空"。

    真实场景：monorepo 里新建的包（还没 commit）被当项目根。此时
    ``read-tree HEAD`` 里根本没有该前缀下的条目，``add -u`` 什么也更新不了 ——
    若不把文件收进 CAS，时间线会显示"这一刻保护了 0 个文件"，而回滚也无从取回。
    """
    repo = _init(tmp_path / "repo")
    (repo / "root_only.py").write_bytes(b"ROOT\n")
    _commit_all(repo)
    proj = repo / "packages" / "fresh"
    proj.mkdir(parents=True)
    (proj / "main.py").write_bytes(b"print(1)\n")

    state = tmp_path / "state"
    state.mkdir()
    snap = gc.snapshot(proj, index_file=state / "snap.idx", store_root=state / "untracked")

    assert snap.tree_paths == frozenset()
    assert set(snap.untracked) == {"main.py"}
    # 树是空的（项目里没有已跟踪文件），但树上**不能**出现父仓库的根层文件。
    assert _git(repo, "ls-tree", "-r", "--name-only", snap.tree).stdout == b""


def test_resolve_layout_reports_prefix_and_rejects_non_repo(tmp_path: Path) -> None:
    """布局解析：顶层项目 prefix 为空；子目录给出前缀；非仓库给可行动错误。"""
    repo = _init(tmp_path / "repo")
    proj = repo / "packages" / "foo"
    proj.mkdir(parents=True)
    (proj / "a.py").write_bytes(b"v1\n")
    _commit_all(repo)

    top_layout = gc.resolve_layout(repo)
    assert top_layout.prefix == "" and not top_layout.nested
    assert top_layout.contains("any/path.py")

    nested = gc.resolve_layout(proj)
    assert nested.prefix == "packages/foo/"
    assert nested.nested
    assert nested.contains("packages/foo/a.py")
    assert not nested.contains("packages/sibling/b.py")
    assert nested.relative("packages/foo/a.py") == "a.py"

    plain = tmp_path / "plain"
    plain.mkdir()
    with pytest.raises(gc.GitError) as exc:
        gc.resolve_layout(plain)
    assert "not a git repository" in str(exc.value)
    assert "git init" in str(exc.value)


# ---------------------------------------------------------------------------
# commit / ref（P1 的接口，但纯函数可测）
# ---------------------------------------------------------------------------


def test_commit_tree_parents_previous_checkpoint(env: Env) -> None:
    """父提交是上一个检查点，不是 HEAD。

    用 HEAD 做父会让检查点链与用户分支纠缠：用户 rebase 之后，
    检查点的祖先关系就代表不了"会话的时间顺序"。
    """
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    tree = env.snap().tree

    first = gc.commit_tree(env.root, tree=tree, head_sha="deadbeef")
    second = gc.commit_tree(env.root, tree=tree, parent=first)

    parent = _git(env.root, "rev-parse", f"{second}^").stdout.decode().strip()
    assert parent == first
    body = _git(env.root, "log", "-1", "--format=%B", first).stdout.decode()
    assert "Chiron-Head: deadbeef" in body


def test_checkpoint_ref_is_hidden_from_branches(env: Env) -> None:
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    tree = env.snap().tree
    sha = gc.commit_tree(env.root, tree=tree)

    ref = gc.checkpoint_ref("sess-1", 1, "turn")
    assert ref == "refs/chiron/checkpoints/sess-1/000001-turn"
    gc.write_ref(env.root, ref, sha)

    assert gc.read_ref(env.root, ref) == sha
    branches = _git(env.root, "for-each-ref", "refs/heads").stdout.decode()
    assert "chiron" not in branches


def test_write_ref_refuses_to_overwrite(env: Env) -> None:
    """CAS 写入：旧值必须是空，因此物理上不可能覆盖已有检查点。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    tree = env.snap().tree
    first = gc.commit_tree(env.root, tree=tree)
    second = gc.commit_tree(env.root, tree=tree, message="second")

    ref = gc.checkpoint_ref("sess-1", 1, "turn")
    gc.write_ref(env.root, ref, first)
    with pytest.raises(gc.GitError, match="update-ref"):
        gc.write_ref(env.root, ref, second)
    assert gc.read_ref(env.root, ref) == first


def test_read_ref_returns_none_when_missing(env: Env) -> None:
    """ref 缺失是**正常**的修复场景，不能抛异常。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    assert gc.read_ref(env.root, "refs/chiron/checkpoints/nope/000001-turn") is None


def test_checkpoint_survives_gc(env: Env) -> None:
    """refs/chiron/** 是真实 ref，因此 gc 不会回收它（实测 SURVIVED_GC）。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    tree = env.snap().tree
    sha = gc.commit_tree(env.root, tree=tree)
    ref = gc.checkpoint_ref("sess-1", 1, "turn")
    gc.write_ref(env.root, ref, sha)

    _git(env.root, "reflog", "expire", "--expire=now", "--all")
    _git(env.root, "gc", "--prune=now", "--quiet")

    assert gc.read_ref(env.root, ref) == sha
    assert _git(env.root, "cat-file", "-e", f"{sha}^{{commit}}").returncode == 0


# ---------------------------------------------------------------------------
# D7 预算
# ---------------------------------------------------------------------------


def test_min_budget_is_4gb() -> None:
    """D7 下限是 4 GB —— 4 GB 从"上限"变成了"下限"。"""
    assert gc.MIN_CHECKPOINT_BYTES == 4 * 1024**3
    assert gc.Limits().max_checkpoint_bytes == 4 * 1024**3


def test_adaptive_limits_never_below_4gb() -> None:
    gb4 = 4 * 1024**3
    assert gc.adaptive_limits(0).max_checkpoint_bytes == gb4
    assert gc.adaptive_limits(1024).max_checkpoint_bytes == gb4
    # 64 MB 级仓库按 ×10 = 640 MB，低于下限 → 抬到 4 GB
    assert gc.adaptive_limits(64 * 1024 * 1024).max_checkpoint_bytes == gb4
    # 大仓库可以超过下限：1 GB 对象 → 10 GB 预算
    assert gc.adaptive_limits(1024**3).max_checkpoint_bytes == 10 * 1024**3


def test_adaptive_limits_override_respects_floor() -> None:
    gb4 = 4 * 1024**3
    # 用户配 1 GB → 抬到 4 GB（下限不是建议值）
    assert gc.adaptive_limits(0, override=1024**3).max_checkpoint_bytes == gb4
    # 用户配 8 GB → 用 8 GB
    assert gc.adaptive_limits(0, override=8 * 1024**3).max_checkpoint_bytes == 8 * 1024**3
    # 非法 override 回退自适应
    assert gc.adaptive_limits(0, override=None).max_checkpoint_bytes == gb4


def test_limits_resolve_from_settings() -> None:
    gb4 = 4 * 1024**3
    assert gc.Limits.resolve(None).max_checkpoint_bytes == gb4
    assert gc.Limits.resolve({}).max_checkpoint_bytes == gb4
    # 人类可读写法必须认：用户填 "8GB" 却被静默忽略是最难解释的失效
    assert gc.Limits.resolve({"max_checkpoint_bytes": "8gb"}).max_checkpoint_bytes == 8 * 1024**3
    assert gc.Limits.resolve({"max_checkpoint_bytes": "8192 MB"}).max_checkpoint_bytes == 8 * 1024**3
    # 低于下限被抬到 4 GB
    assert gc.Limits.resolve({"max_checkpoint_bytes": "1gb"}).max_checkpoint_bytes == gb4
    # 非法值回退默认，而不是抛异常
    assert gc.Limits.resolve({"max_checkpoint_bytes": "lots"}).max_checkpoint_bytes == gb4

    assert gc.Limits.resolve({"max_file_bytes": "1mb"}).max_file_bytes == 1024**2
    assert gc.Limits.resolve({"max_file_bytes": 4096}).max_file_bytes == 4096


def test_limits_resolve_rejects_bool_and_negative() -> None:
    """``bool`` 是 ``int`` 的子类，不先排除会把 ``True`` 当成 1 字节。"""
    default = gc.Limits().max_file_bytes
    assert gc.Limits.resolve({"max_file_bytes": True}).max_file_bytes == default
    assert gc.Limits.resolve({"max_file_bytes": -5}).max_file_bytes == default
    assert gc.Limits.resolve({"max_file_bytes": "abc"}).max_file_bytes == default


def test_limits_skip_oversized_untracked(env: Env) -> None:
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write("huge.bin", "z" * 64)
    snap = env.snap(limits=gc.Limits(max_file_bytes=10))
    assert "huge.bin" not in snap.untracked
    assert snap.skipped_oversized >= 1


# ---------------------------------------------------------------------------
# D5：删除型回滚「可自定义，但默认禁止」
# ---------------------------------------------------------------------------


def test_rollback_policy_defaults_to_forbidden() -> None:
    assert gc.RollbackPolicy().allow_delete is False
    assert gc.RollbackPolicy.from_settings(None).allow_delete is False
    assert gc.RollbackPolicy.from_settings({}).allow_delete is False


def test_rollback_policy_accepts_explicit_opt_in() -> None:
    assert gc.RollbackPolicy.from_settings({"allow_delete": True}).allow_delete is True
    assert gc.RollbackPolicy.from_settings({"allow_delete": "true"}).allow_delete is True
    assert gc.RollbackPolicy.from_settings({"allow_delete": "1"}).allow_delete is True
    assert gc.RollbackPolicy.from_settings({"allow_delete": "off"}).allow_delete is False


def test_rollback_policy_fails_safe_on_garbage() -> None:
    """解析不了的配置一律当作"没配置"，因此落在"禁止删除"。"""
    assert gc.RollbackPolicy.from_settings({"allow_delete": "maybe"}).allow_delete is False
    assert gc.RollbackPolicy.from_settings({"allow_delete": 42}).allow_delete is False
    assert gc.RollbackPolicy.from_settings({"allow_delete": None}).allow_delete is False


def test_restore_honours_settings_opt_in(env: Env) -> None:
    """用户在设置里打开后，``restore`` 才真的删除。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("agent_new.py", "created by agent\n")
    result = env.restore(target, settings={"allow_delete": True})
    assert result.deleted == ("agent_new.py",)
    assert not (env.root / "agent_new.py").exists()


def test_restore_ignores_garbage_settings(env: Env) -> None:
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("agent_new.py", "created by agent\n")
    result = env.restore(target, settings={"allow_delete": "yes-please"})
    assert result.deleted == ()
    assert (env.root / "agent_new.py").exists()
    assert "agent_new.py" in result.skipped_removed


def test_explicit_argument_beats_settings(env: Env) -> None:
    """内部 API 传显式值时以它为准，不被用户设置悄悄反转。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("agent_new.py", "created by agent\n")
    result = env.restore(target, allow_delete=True, settings={"allow_delete": False})
    assert result.deleted == ("agent_new.py",)


def test_delete_prunes_empty_parent_dirs(env: Env) -> None:
    """删完文件要收空目录：git 不跟踪空目录，``status`` 干净但用户看到空壳。"""
    env.write("a.py", "v1\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("scratch/deep/tmp.txt", "temp\n")
    result = env.restore(target, allow_delete=True)

    assert result.deleted == ("scratch/deep/tmp.txt",)
    assert not (env.root / "scratch").exists()
    assert "scratch/deep" in result.pruned_dirs
    # 仓库根绝不能被删
    assert env.root.exists()



def test_untracked_mode_tree_puts_everything_in_tree(env: Env) -> None:
    """``untracked_mode="tree"`` 是 D4 的另一条路（并入 git 对象库）。"""
    env.write("a.py", "print(1)\n")
    _commit_all(env.root)
    env.write("notes.txt", "in tree mode\n")

    snap = env.snap(untracked_mode="tree")
    assert "notes.txt" in snap.tree_paths
    assert snap.untracked == {}
    assert gc._read_blob(env.root, snap.tree, "notes.txt") == b"in tree mode\n"


def test_restore_refuses_to_move_file_into_directory(tmp_path: Path) -> None:
    """目标路径当前是目录：不能 shutil.move 把文件塞进去。"""
    env = Env(tmp_path)
    env.write("a.py", "one\n")
    _commit_all(env.root)
    target = env.snap()

    (env.root / "a.py").unlink()
    (env.root / "a.py").mkdir()
    (env.root / "a.py" / "keep.txt").write_text("keep\n", encoding="utf-8")

    result = env.restore(target)
    assert any(path == "a.py" for path, _ in result.failed), result
    assert (env.root / "a.py" / "keep.txt").exists()
    # 绝不能把临时 blob 变成 a.py/0.bin
    assert not list((env.root / "a.py").glob("*.bin"))


def test_restore_rejects_symlink_parent_escape(tmp_path: Path) -> None:
    """父目录被换成指向项目外的 symlink 时，回滚必须拒绝写入。"""
    env = Env(tmp_path)
    env.write("sub/x.txt", "one\n")
    _commit_all(env.root)
    target = env.snap()

    outside = tmp_path / "outside"
    outside.mkdir()
    (outside / "x.txt").write_text("outside\n", encoding="utf-8")
    import shutil

    shutil.rmtree(env.root / "sub")
    try:
        (env.root / "sub").symlink_to(outside, target_is_directory=True)
    except (OSError, NotImplementedError) as exc:
        pytest.skip(f"symlink unavailable: {exc}")

    result = env.restore(target)
    assert any(path == "sub/x.txt" for path, _ in result.failed), result
    assert (outside / "x.txt").read_text(encoding="utf-8") == "outside\n"


def test_unborn_head_staged_file_is_captured(tmp_path: Path) -> None:
    """`git init` 后只 add、还没 commit 的文件必须进 tree。"""
    root = tmp_path / "repo"
    root.mkdir()
    assert _git(root, "init", "-q").returncode == 0
    (root / "a.txt").write_text("hello\n", encoding="utf-8")
    assert _git(root, "add", "a.txt").returncode == 0

    state = tmp_path / "state"
    state.mkdir()
    snap = gc.snapshot(
        root,
        index_file=state / "snap.idx",
        store_root=state / "untracked",
    )
    assert "a.txt" in snap.tree_paths
    assert gc._read_blob(root, snap.tree, "a.txt").startswith(b"hello")


def test_sparse_checkout_captures_existing_out_of_cone_edit(tmp_path: Path) -> None:
    env = Env(tmp_path)
    env.write("a/keep.txt", "keep\n")
    env.write("b/other.txt", "other\n")
    _commit_all(env.root)
    proc = _git(env.root, "sparse-checkout", "set", "a")
    if proc.returncode != 0:
        pytest.skip("sparse-checkout unavailable")

    # cone 外文件被直接修改（agent 通过绝对路径写入的典型场景）。
    (env.root / "b").mkdir(exist_ok=True)
    (env.root / "b" / "other.txt").write_text("changed\n", encoding="utf-8")

    snap = env.snap()
    assert "b/other.txt" in snap.tree_paths
    assert gc._read_blob(env.root, snap.tree, "b/other.txt").startswith(b"changed")

    # 缺失的 cone 外文件不能因为未加 --sparse 而丢失（这里先删除再快照）。
    (env.root / "b" / "other.txt").unlink()
    (env.root / "b").rmdir()
    snap2 = env.snap()
    assert "b/other.txt" in snap2.tree_paths


def test_restore_overwrites_readonly_file(tmp_path: Path) -> None:
    env = Env(tmp_path)
    env.write("a.txt", "one\n")
    _commit_all(env.root)
    target = env.snap()

    env.write("a.txt", "two\n")
    import os as _os
    import stat as _stat

    _os.chmod(env.root / "a.txt", _stat.S_IREAD)
    result = env.restore(target)
    assert not result.failed, result.failed
    assert (env.root / "a.txt").read_text(encoding="utf-8") == "one\n"


def test_restore_skips_paths_outside_sparse_cone(tmp_path: Path) -> None:
    """cone 外的目标路径不写回：写了也会被 reapply 删掉，只会造成"假成功"。"""
    env = Env(tmp_path)
    env.write("a/keep.txt", "keep\n")
    env.write("b/other.txt", "other\n")
    _commit_all(env.root)
    if _git(env.root, "sparse-checkout", "set", "a").returncode != 0:
        pytest.skip("sparse-checkout unavailable")
    target = env.snap()

    env.write("a/keep.txt", "changed\n")
    env.write("b/other.txt", "changed\n")
    result = env.restore(target)

    assert not result.failed, result.failed
    assert "a/keep.txt" in result.written
    assert "b/other.txt" in result.sparse_skipped
    assert "b/other.txt" not in result.written + result.added
    # cone 外文件保持回滚前的字节：没有被"回滚成功"的假象覆盖。
    assert (env.root / "b" / "other.txt").read_text(encoding="utf-8") == "changed\n"


def test_untrusted_filter_is_not_executed(tmp_path: Path) -> None:
    """未受信任的自定义 smudge 不执行；文件仍按 blob 落盘。

    smudge 命令来自本机配置、由仓库的 ``.gitattributes`` 选中 —— 恢复一个旧检查点
    时不该顺带执行它。这里用一条**不存在**的命令 + ``required=true`` 做探针：
    只要它被执行，``cat-file --filters`` 必然失败。
    """
    env = Env(tmp_path)
    env.write(".gitattributes", "f.txt filter=evil\n")
    env.write("f.txt", "hello\n")
    for key, value in (
        ("filter.evil.clean", "cat"),
        ("filter.evil.smudge", "definitely-not-a-real-command-xyz"),
        ("filter.evil.required", "true"),
    ):
        assert _git(env.root, "config", key, value).returncode == 0
    _commit_all(env.root)
    tree = env.snap().tree

    # 默认路径：共享 guard 中和所有仓库 filter，命令不存在也能读出原始内容。
    assert b"hello" in gc._read_blob(env.root, tree, "f.txt")

    overrides, neutralized = gc.filter_override_args(env.root, trust_all=False)
    assert "evil" in neutralized
    assert b"hello" in gc._read_blob(
        env.root, tree, "f.txt", filter_overrides=overrides
    )


def test_trusted_filters_and_lfs_are_never_neutralized(tmp_path: Path) -> None:
    env = Env(tmp_path)
    for key in ("filter.lfs.smudge", "filter.custom.smudge"):
        assert _git(env.root, "config", key, "cat").returncode == 0

    overrides, neutralized = gc.filter_override_args(env.root, trust_all=False)
    pairs = dict(overrides)
    assert neutralized == ["custom"]
    # LFS 永远受信任：恢复到真实命令，而不是被 guard 中和成空。
    assert pairs["filter.lfs.smudge"] == "cat"
    assert pairs["filter.custom.smudge"] == ""

    all_overrides, all_neutralized = gc.filter_override_args(env.root, trust_all=True)
    assert all_neutralized == []
    assert dict(all_overrides)["filter.custom.smudge"] == "cat"


def test_lfs_pointer_detection_and_non_lfs_retry_is_noop(tmp_path: Path) -> None:
    assert gc.is_lfs_pointer(
        b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 3\n"
    )
    assert not gc.is_lfs_pointer(b"hello\n")

    env = Env(tmp_path)
    env.write("f.txt", "hello\n")
    _commit_all(env.root)
    target = env.snap()
    # 普通 blob 不该触发任何 fetch 尝试。
    assert gc._retry_after_lfs_fetch(env.root, target.tree, "f.txt") is None


def test_index_actions_backup_stage_and_reset(tmp_path: Path) -> None:
    """回滚后的 index 修正：先导出补丁，再 stage/reset。"""
    env = Env(tmp_path)
    env.write("f.txt", "one\n")
    _commit_all(env.root)

    # 造一个暂存改动，回滚会把它覆盖掉。
    env.write("f.txt", "staged\n")
    assert _git(env.root, "add", "f.txt").returncode == 0
    patch = gc.index_patch(env.root, ["f.txt"])
    assert b"+staged" in patch

    done, failed = gc.apply_index_action(env.root, mode="reset", paths=["f.txt"])
    assert done == ["f.txt"] and not failed
    assert _git(env.root, "diff", "--cached", "--name-only").stdout == b""
    # reset 只动索引：工作区内容保持原样，等用户决定。
    assert (env.root / "f.txt").read_text(encoding="utf-8") == "staged\n"

    done, failed = gc.apply_index_action(env.root, mode="stage", paths=["f.txt"])
    assert done == ["f.txt"] and not failed
    assert _git(env.root, "diff", "--cached", "--name-only").stdout.decode().strip() == "f.txt"





def test_fs_metadata_captures_empty_dir_and_mtime(tmp_path: Path) -> None:
    """空目录与 mtime 按层级采集，并在回滚时恢复。"""
    import os as _os

    env = Env(tmp_path)
    env.write("f.txt", "one\n")
    _commit_all(env.root)
    (env.root / "empty-dir").mkdir()
    fixed = 1_600_000_000_000_000_000
    _os.utime(env.root / "f.txt", ns=(fixed, fixed))

    target = env.snap()
    meta = gc.collect_fs_metadata(env.root, target.paths(), tier=2)

    assert any(e.kind == "empty_dir" and e.path == "empty-dir" for e in meta)
    entry = next(e for e in meta if e.path == "f.txt")
    assert entry.mtime_ns is not None and entry.mode

    env.write("f.txt", "two\n")
    (env.root / "empty-dir").rmdir()
    result = env.restore(target, fs_metadata=meta)

    assert not result.failed, result.failed
    assert (env.root / "empty-dir").is_dir()
    assert "empty-dir" in result.metadata_dirs
    # Windows/POSIX 文件系统的时间精度不同，给 2ms 容差。
    assert abs((env.root / "f.txt").stat().st_mtime_ns - fixed) <= 2_000_000


def test_fs_metadata_hardlink_group_is_restored(tmp_path: Path) -> None:
    """同一 inode 的两个快照路径在回滚后仍是硬链接。"""
    import os as _os

    env = Env(tmp_path)
    env.write("a.txt", "same\n")
    _commit_all(env.root)
    os_link = getattr(_os, "link", None)
    if os_link is None:
        pytest.skip("hardlinks unavailable")
    try:
        os_link(env.root / "a.txt", env.root / "b.txt")
    except OSError:
        pytest.skip("hardlinks not supported on this filesystem")

    target = env.snap()
    meta = gc.collect_fs_metadata(
        env.root, target.paths(), tier=3, store=gc.UntrackedStore(env.store)
    )
    groups = {e.link_group for e in meta if e.path in ("a.txt", "b.txt")}
    assert len(groups) == 1 and "" not in groups

    # 打断链接：b 变成独立文件（内容相同，但 inode 不同）。
    (env.root / "b.txt").unlink()
    env.write("b.txt", "same\n")
    assert (env.root / "a.txt").stat().st_ino != (env.root / "b.txt").stat().st_ino

    result = env.restore(target, fs_metadata=meta)
    assert not result.failed, result.failed
    assert (env.root / "a.txt").stat().st_ino == (env.root / "b.txt").stat().st_ino


def test_fs_metadata_acl_is_captured_and_reapplied(tmp_path: Path) -> None:
    """层级 3 采集 ACL（Windows 安全描述符 / POSIX ACL xattr）并能幂等写回。"""
    env = Env(tmp_path)
    env.write("f.txt", "one\n")
    _commit_all(env.root)

    store = gc.UntrackedStore(env.store)
    meta = gc.collect_fs_metadata(env.root, ["f.txt"], tier=3, store=store)
    entry = next(e for e in meta if e.path == "f.txt")
    if not entry.acl_sha256:
        pytest.skip("ACL capture unavailable on this platform/filesystem")
    assert store.exists(entry.acl_sha256)

    dirs, failed = gc.apply_fs_metadata(env.root, [entry], store=store, affected={"f.txt"})
    assert not failed
