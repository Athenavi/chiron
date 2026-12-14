"""检查点维护原语：**回滚差异预览** 与 **未跟踪 CAS 回收（GC）**。

这两件事都需要同一份"外部事实"——PG 里的 `project_checkpoints` /
`checkpoint_untracked`——所以放在一层，但**本模块不连数据库**：引用集合由调用方
（``app/api/internal_checkpoints.py``）查出来传进来。理由与 ``git_checkpoint``
一致：纯函数才能在临时目录里完整单测，而"GC 删错东西"是这类代码里唯一不可接受的
缺陷，必须有能在没有 PG、没有网关的机器上跑起来的回归测试。

## 差异预览为什么不能用 ``restore()``

``restore()`` 会**先对当前工作区做一次快照**再落地 —— 快照这一步本身没问题，
但它写的是持久化 CAS（``state_dir/untracked``）。预览是**只读**操作：用户可能点开
五个还原点的差异再关掉，不该因此往磁盘里写五个快照的 blob。所以这里用**临时目录**
里的索引与 CAS，``finally`` 里整个删掉：工作区一个字节都不动，磁盘上也不留痕。

## GC 的引用集合为什么必须**全局**取

``checkpoint_state_dir()/untracked`` 是**所有项目共享**的一个内容寻址存储
（``%LOCALAPPDATA%/chiron/checkpoints/untracked``）。若只按"当前 root 里的会话"
算引用，另一个项目正在用的 blob 就会因为"在我这次扫描里没人引用"被删掉 ——
表现为另一个项目的还原点回滚时报找不到 blob，而现场已经远离真因。

因此：**引用集合 = 全库 `checkpoint_untracked` 的 sha256**，与 root 无关。
root 只用来枚举 `refs/chiron/checkpoints/**` 做扫描统计（"扫了多少个点"）。

## 读不到引用集合 ⇒ 放弃，不删

数据库不可用、查询失败时**必须中止**：把"查不到"当成"没人引用"等于把整个 CAS
清空。这条在 :func:`gc_plan` 的调用契约里写成硬要求（调用方查失败就不调它），
并在 HTTP 层显式返回 503。

## 原子性

逐文件 ``unlink``，没有事务。安全性来自**引用集合在删除前一次性冻结**：删掉的
永远是"冻结时刻未被引用"的摘要，而 CAS 是内容寻址的 —— 同一摘要不会因为删除
顺序而变成"新的引用"。单个文件删除失败（占用/权限）只记入 ``failed``，不影响
其它文件；重复执行是幂等的（已经不存在的文件直接跳过）。
"""

from __future__ import annotations

import hashlib
import os
import re
import shutil
import tempfile
import time
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

from app.agent import checkpoint_service as cs
from app.agent import git_checkpoint as gc

# ---------------------------------------------------------------------------
# 差异预览
# ---------------------------------------------------------------------------

#: commit / tree 的校验。**必须**校验再拼进 git 命令：这个值虽然来自数据库，
#: 但形状校验是唯一能挡住"``--output=/etc/passwd`` 被当成 revision"的一层。
_SHA_RE = re.compile(r"^[0-9a-f]{7,64}$")


@dataclass(frozen=True)
class PreviewResult:
    """回滚前的前瞻：**只描述**，不落地。

    字段与 ``restore`` 的返回对齐（``restored`` / ``added`` / ``removed`` /
    ``protected_removed`` / ``unsupported``），前端因此可以用同一套渲染逻辑。
    """

    restored: tuple[str, ...] = ()
    added: tuple[str, ...] = ()
    removed: tuple[str, ...] = ()
    protected_removed: tuple[str, ...] = ()
    unsupported: tuple[str, ...] = ()
    #: 目标里有、但位于 sparse-checkout cone 之外 —— 回滚会跳过它们，
    #: 预览因此不能算进 ``restored``/``added``。
    sparse_skipped: tuple[str, ...] = ()
    #: ``True`` = 这个检查点的未跟踪清单在库里读不到（或没有 checkpoint_id）。
    #: 此时预览**只覆盖 git 跟踪的文件**，未跟踪那部分既不算 added 也不算 removed。
    #: 必须如实告诉用户：否则"预览看起来没有差异"会被理解成"回滚不会动任何东西"。
    untracked_omitted: bool = False
    #: 当前工作区快照的规模（文件数 / 字节数）。预览抽屉头部显示它，
    #: 用户点之前就知道自己面对多大的工作区。
    current_files: int = 0
    current_bytes: int = 0
    #: 目标快照的规模。null 表示读不到（tree 不存在等）。
    target_files: int = 0
    target_bytes: int = 0

    def as_dict(self) -> dict[str, object]:
        return {
            "restored": list(self.restored),
            "added": list(self.added),
            "removed": list(self.removed),
            "protected_removed": list(self.protected_removed),
            "unsupported": list(self.unsupported),
            "sparse_skipped": list(self.sparse_skipped),
            "untracked_omitted": self.untracked_omitted,
            "current_files": self.current_files,
            "current_bytes": self.current_bytes,
            "target_files": self.target_files,
            "target_bytes": self.target_bytes,
        }


def _tree_entry_sizes(root: Path, tree: str, *, prefix: str = "") -> dict[str, int]:
    """``ls-tree -r -l`` 的 ``path -> size``（只含普通文件）。

    ``-l`` 给出 blob 体积；symlink 的 size 是链接目标长度、gitlink 是 ``-``，
    两者都不算"工作区字节"，因此只取 ``100644`` / ``100755``（口径与
    :func:`git_checkpoint._tree_entries` 一致）。

    ``prefix`` 非空时按 ``--full-name`` 列出并剥前缀（monorepo 子目录），
    否则默认输出会被 cwd 过滤成只剩子目录 —— 而这里只用于求和，过滤与否都会
    让"当前工作区有多大"这个数字失真。键与 :func:`git_checkpoint._tree_entries`
    同为项目根口径，调用方可以互换。
    """
    args = ["ls-tree", "-r", "-l", "-z"]
    if prefix:
        args.append("--full-name")
    proc = gc._run_git(root, *args, tree)
    if proc.returncode != 0:
        return {}
    out: dict[str, int] = {}
    for item in proc.stdout.split(b"\0"):
        if not item:
            continue
        meta, _, raw_path = item.partition(b"\t")
        parts = meta.split()
        if len(parts) < 4:
            continue
        if parts[0].decode("ascii", errors="replace") not in ("100644", "100755"):
            continue
        try:
            size = int(parts[3])
        except ValueError:
            continue
        path = os.fsdecode(raw_path).replace(os.sep, "/")
        if prefix:
            if not path.startswith(prefix):
                continue
            path = path[len(prefix):]
        out[path] = size
    return out


def _store_bytes(store_root: Path, digests: Iterable[str]) -> int:
    """CAS 里这些摘要的体积合计；缺失的按 0 计（不抛）。"""
    total = 0
    for digest in digests:
        try:
            total += (Path(store_root) / digest[:2] / digest[2:]).stat().st_size
        except OSError:
            continue
    return total


def preview_diff(
    root: Path,
    *,
    commit_sha: str,
    untracked: Mapping[str, str] | None,
    state_dir: Path,
    session_id: str = "",
    settings: Mapping[str, object] | None = None,
    expected_files: int | None = None,
    backend: str = "",
    repo_key: str = "",
    raw_files: Mapping[str, str] | None = None,
) -> PreviewResult:
    """算出"回到 ``commit_sha``"需要动哪些文件；**绝不修改工作区**。

    ``untracked`` 是**目标快照**的 ``path -> sha256``（来自 PG 的
    ``checkpoint_untracked``）。传 ``None`` 表示读不到清单 —— 此时
    ``untracked_omitted=True``，预览只覆盖 git 跟踪的文件。

    ``expected_files`` 是建点时上报的文件数（``project_checkpoints.file_count``）。
    普通目录的**整个快照**就是这份清单，因此"清单条数 < 建点文件数"意味着清单没落全。
    这种点绝不能预览成"只会改这几个文件"：它会让用户以为回滚是完整的。直接报错。

    只读性由三点保证：

    * 索引与 CAS 都落在 ``tempfile.mkdtemp()``（工作区之外，且非持久化 CAS）；
    * 不调用 ``restore()`` / 任何写文件的 git 命令；
    * ``finally`` 里整体删除临时目录。

    ``state_dir`` 只用于**确定仓库位置的口径提示**（当 ``session_id`` 为空时给
    临时索引命名），不写入它 —— 预览不该污染持久化 CAS。
    """
    root = Path(root)
    commit = (commit_sha or "").strip().lower()
    if not _SHA_RE.match(commit):
        raise gc.GitError(f"invalid commit sha: {commit_sha!r}")

    # Git 项目用工作区仓库；普通目录用 create_checkpoint 写入的影子裸仓库。
    # `backend` 来自建点时的记录：普通目录后来 `git init` 之后，旧快照仍在影子
    # 仓库里，不能因为现在有 `.git` 就去新仓库找 commit。
    shadow_root = cs.shadow_git_dir(root, state_dir)
    try:
        layout = gc.resolve_layout(root)
        current_is_git = True
    except gc.GitError:
        current_is_git = False

    if backend == "plain":
        # 普通目录的差异完全由 DB 清单驱动；影子仓库只用来验证 commit 存在。
        # 项目目录被移动后影子 ref 找不到，但清单 + 全局 CAS 仍足以预览。
        git_root, prefix, plain = shadow_root, "", True
    elif backend == "git":
        if not current_is_git:
            raise gc.GitError("checkpoint repository not found: this directory is no longer a git work tree")
        if repo_key:
            try:
                _, cur_key = cs._repo_identity(
                    root, plain=False, state_dir=state_dir, index_file=Path(state_dir) / "preview.idx"
                )
            except Exception:  # noqa: BLE001 — 计算不出来就不做这项阻断
                cur_key = ""
            if cur_key and cur_key != repo_key:
                raise gc.GitError(
                    "checkpoint belongs to a different repository (project was moved or re-initialized)"
                )
        git_root, prefix, plain = root, layout.prefix, False
    elif current_is_git:
        git_root, prefix, plain = root, layout.prefix, False
    else:
        git_root, prefix, plain = shadow_root, "", True
        if not git_root.exists():
            raise gc.GitError("checkpoint repository not found for this project")

    if plain and backend == "plain" and not (shadow_root / "HEAD").exists():
        # 普通目录移动后影子仓库不在：清单仍然完整，按空树继续（plain 分支
        # 不使用 tree）。
        tree = ""
        proc = None
    else:
        proc = gc._run_git(git_root, "rev-parse", "--verify", "--quiet", f"{commit}^{{commit}}")
    # 旧数据（没有 backend）在普通目录后来 git init 之后会走到这里：commit 在
    # 新仓库里不存在，但仍在影子仓库里。退回影子仓库，别让旧还原点凭空失效。
    if proc is not None and proc.returncode != 0 and not backend and (shadow_root / "HEAD").exists():
        shadow_probe = gc._run_git(
            shadow_root, "rev-parse", "--verify", "--quiet", f"{commit}^{{commit}}"
        )
        if shadow_probe.returncode == 0:
            git_root, prefix, plain = shadow_root, "", True
            proc = shadow_probe
    if proc is not None and proc.returncode != 0:
        raise gc.GitError(
            f"checkpoint commit not found in this repository: {commit_sha}"
        )
    # 普通目录的快照完全由清单承载：清单不全就是预览不准（会声称"删掉你的文件"
    # 或"没有差异"）。只对普通目录做这条校验 —— git 项目的 file_count 还包含树内
    # 已跟踪文件，与清单条数本来就不相等。
    if plain and expected_files and len(untracked or {}) < expected_files:
        raise gc.GitError(
            f"checkpoint file manifest is incomplete: {len(untracked or {})} of "
            f"{expected_files} files known; preview would be inaccurate"
        )
    tree = gc._must(
        gc._run_git(git_root, "rev-parse", "--verify", f"{commit}^{{tree}}"), "rev-parse tree"
    ).decode("ascii").strip()

    workdir = Path(tempfile.mkdtemp(prefix="chiron-preview-"))
    try:
        if plain:
            manifest, _, _, current_total = cs._plain_manifest(
                root, limits=gc.Limits.resolve(settings), store=None
            )
            current = gc.Snapshot(tree="", untracked=manifest)
            current_files = len(manifest)
            # 当前字节数**直接取磁盘扫描的总量**：``_plain_manifest`` 只算 sha256、
            # 不落 CAS，用摘要去 CAS 里找体积会恒得 0（改过的文件根本不在里面）。
            current_bytes = current_total
            target_paths: frozenset[str] = frozenset()
            target_special: frozenset[str] = frozenset()
            target_sizes: dict[str, int] = {}
        else:
            current = gc.snapshot(
                root,
                # 临时索引：既满足"索引必须在工作区之外"，又不会覆盖热态快照索引。
                index_file=workdir / "preview.idx",
                store_root=workdir / "untracked",
                settings=settings,
            )
            current_files = len(current.tree_paths) + len(current.untracked)
            current_bytes = sum(
                _tree_entry_sizes(root, current.tree, prefix=prefix).values()
            ) + _store_bytes(workdir / "untracked", current.untracked.values())
            target_paths, target_special = gc._tree_entries(root, tree, prefix=prefix)
            target_sizes = _tree_entry_sizes(root, tree, prefix=prefix)
        omitted = untracked is None
        # 清单读不到时把**当前**清单当成目标：未跟踪那部分因此既不 added 也不
        # removed。用空字典代替会让每个当前存在的未跟踪文件都进 ``removed`` ——
        # 预览会声称"回滚会删掉你的草稿"，而真相只是清单没读到。
        target_untracked = dict(current.untracked) if omitted else dict(untracked or {})
        target = gc.Snapshot(
            tree=tree,
            untracked=target_untracked,
            tree_paths=target_paths,
            non_regular=target_special,
        )
        if plain:
            # 影子仓库是裸库，``git diff-tree`` 不能以工作区 root 为 cwd；普通目录的
            # 快照本身全部在 untracked 清单里，直接按摘要比较即可。
            restored: list[str] = []
            added: list[str] = []
            removed: list[str] = []
            protected: list[str] = []
            current_files_map = dict(current.untracked)
            for rel, digest in dict(target.untracked).items():
                if rel not in current_files_map:
                    added.append(rel)
                elif current_files_map[rel] != digest:
                    restored.append(rel)
            for rel in current_files_map:
                if rel in target.untracked:
                    continue
                if gc._is_excluded(rel, gc.PROTECTED_GLOBS):
                    protected.append(rel)
                else:
                    removed.append(rel)
            plan = gc.DiffPlan(
                restored=tuple(sorted(restored)),
                added=tuple(sorted(added)),
                removed=tuple(sorted(removed)),
                protected_removed=tuple(sorted(protected)),
            )
        else:
            plan = gc.merge_raw_plan(
                root, gc.diff(root, current=current, target=target), raw_files or {}
            )

        # sparse-checkout：cone 外的目标路径回滚时不会写（写了也会被 reapply 删掉），
        # 预览必须同样排除，否则用户会以为它们会回来。
        sparse_skipped: tuple[str, ...] = ()
        if not plain:
            outside = gc.cone_outside(root, (*plan.restored, *plan.added), prefix=prefix)
            if outside:
                sparse_skipped = tuple(
                    p for p in (*plan.restored, *plan.added) if p in outside
                )
                plan = gc.DiffPlan(
                    restored=tuple(p for p in plan.restored if p not in outside),
                    added=tuple(p for p in plan.added if p not in outside),
                    removed=plan.removed,
                    protected_removed=plan.protected_removed,
                    unsupported=plan.unsupported,
                )

        raw = raw_files or {}
        target_bytes = sum(target_sizes.values()) + (
            0
            if omitted
            else _store_bytes(Path(state_dir) / "untracked", target_untracked.values())
        ) + _store_bytes(Path(state_dir) / "untracked", raw.values())

        return PreviewResult(
            restored=plan.restored,
            added=plan.added,
            removed=plan.removed,
            protected_removed=plan.protected_removed,
            unsupported=plan.unsupported,
            sparse_skipped=sparse_skipped,
            untracked_omitted=omitted,
            current_files=current_files,
            current_bytes=current_bytes,
            # 清单读不到时目标规模**不含**未跟踪部分：那是未知，不该算成已知。
            target_files=len(target_paths) + (0 if omitted else len(target_untracked)) + len(raw),
            target_bytes=target_bytes,
        )
    finally:
        shutil.rmtree(workdir, ignore_errors=True)


# ---------------------------------------------------------------------------
# 引用计数与 GC
# ---------------------------------------------------------------------------

#: 分片文件名的形状：``<2 位 hex>/<62 位 hex>``，也就是 sha256 的十六进制。
_DIGEST_RE = re.compile(r"^[0-9a-f]{2}/[0-9a-f]{62}$")

_DEFAULT_RETENTION_DAYS = 90
_MAX_RETENTION_DAYS = 3650
#: 未引用分片的**最小保留窗口**（秒）。
#:
#: 快照先写 CAS、后上报清单，两者之间有窗口。`retention_days=0` 时 cutoff 就是
#: "现在"，刚写好的 blob mtime 必然略早于 now，会被立刻判成过期并删除 ——
#: 那个检查点就永远找不回未跟踪文件。留 1 小时的硬下限，比"相信调用方不会传 0"可靠。
_MIN_UNREFERENCED_AGE_SECONDS = 3600


def clamp_retention_days(value: object) -> int:
    """保留期（天）：默认 90，范围 0..3650。

    ``0`` 是**合法**值（"不设保留期，未引用即删"），但不接受负数 —— 负数会让
    ``cutoff`` 落到未来，于是所有文件都被判成"还年轻"，GC 静默什么都不做。
    """
    if not isinstance(value, (str, int, float)):
        return _DEFAULT_RETENTION_DAYS
    try:
        days = int(value)
    except (TypeError, ValueError):
        return _DEFAULT_RETENTION_DAYS
    if days < 0:
        return _DEFAULT_RETENTION_DAYS
    return min(days, _MAX_RETENTION_DAYS)


@dataclass(frozen=True)
class RefScan:
    """一次 ``refs/chiron/checkpoints/**`` 扫描的结果（仅用于统计与自检）。"""

    refs: int = 0
    sessions: tuple[str, ...] = ()
    commits: int = 0
    #: 所有 commit 的 tree 路径去重后的数量。它是"索引覆盖了多少路径"的量级指标，
    #: 不参与引用计数（见模块头：CAS 是 sha256，git 树是 sha1，两者不可互推）。
    tree_paths: int = 0
    #: ref 指向的 commit 已不存在（被外部 gc 掉 / 强推）。这些点无法回滚，
    #: 单独报出来比静默跳过有用。
    dangling: tuple[str, ...] = ()


def scan_checkpoint_refs(
    roots: Sequence[Path],
    *,
    index_file: Path | None = None,
) -> RefScan:
    """枚举这些仓库里所有检查点 ref，返回扫描统计。

    ``git for-each-ref`` 而不是遍历 ``.git/refs``（理由见
    :func:`git_checkpoint.list_checkpoint_refs`：打包 ref 与 worktree）。
    ``roots`` 里不存在的目录 / 不是仓库的目录**跳过**（不抛）：项目被用户挪走或
    删掉是完全正常的事，GC 不该因此整体失败。

    monorepo 子目录项目同样参与扫描：ref 写在父仓库里（既定设计），
    ``-C <子目录>`` 的 ``for-each-ref`` 照样读得到。``tree_paths`` 只用于统计，
    因此树路径按仓库根口径计数（不剥前缀）不会影响任何删除决策。
    """
    prefix = "refs/chiron/checkpoints/"
    sessions: set[str] = set()
    commits: set[str] = set()
    paths: set[str] = set()
    dangling: list[str] = []
    ref_count = 0
    for raw_root in roots:
        root = Path(raw_root)
        if not root.is_dir():
            continue
        try:
            layout = gc.resolve_layout(root)
        except gc.GitError:
            continue
        proc = gc._run_git(
            root,
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            prefix,
            env=gc._git_env(index_file),
        )
        if proc.returncode != 0:
            continue
        for line in proc.stdout.decode("utf-8", errors="replace").splitlines():
            name, _, sha = line.strip().partition(" ")
            if not name.startswith(prefix) or not sha:
                continue
            ref_count += 1
            tail = name[len(prefix):]
            session = tail.split("/", 1)[0]
            if session:
                sessions.add(session)
            exist = gc._run_git(root, "cat-file", "-e", f"{sha}^{{commit}}")
            if exist.returncode != 0:
                dangling.append(name)
                continue
            commits.add(sha)
            # 每个 commit 的 tree 路径集合：用于"索引覆盖了多少路径"这一统计，
            # 以及验证 tree 可读（读不出来说明对象库已经损坏，值得在报告里体现）。
            # 口径按该 root 的项目根（monorepo 下剥前缀），与快照口径一致。
            tree_paths, _special = gc._tree_entries(
                root, f"{sha}^{{tree}}", prefix=layout.prefix
            )
            paths.update(tree_paths)
    return RefScan(
        refs=ref_count,
        sessions=tuple(sorted(sessions)),
        commits=len(commits),
        tree_paths=len(paths),
        dangling=tuple(dangling),
    )


@dataclass(frozen=True)
class StoreFile:
    digest: str
    path: Path
    size: int
    mtime: float


def iter_store_files(store_root: Path) -> list[StoreFile]:
    """列出 CAS 里的分片文件；**只认形状合法的摘要路径**。

    任何不符合 ``<2 hex>/<62 hex>`` 的文件都被忽略：``.tmp-*`` 残留、用户手动放进
    去的备份、杀毒软件写的隔离文件 —— 它们都不该被 GC 当成"垃圾"删掉，也不该
    被算成引用。忽略比猜测安全。
    """
    root = Path(store_root)
    out: list[StoreFile] = []
    if not root.is_dir():
        return out
    try:
        shards = [d for d in root.iterdir() if d.is_dir()]
    except OSError:
        return out
    for shard in shards:
        name = shard.name
        if len(name) != 2:
            continue
        try:
            files = [f for f in shard.iterdir() if f.is_file()]
        except OSError:
            continue
        for f in files:
            rel = f"{name}/{f.name}"
            if not _DIGEST_RE.match(rel):
                continue
            try:
                st = f.stat()
            except OSError:
                continue
            out.append(StoreFile(digest=name + f.name, path=f, size=st.st_size, mtime=st.st_mtime))
    out.sort(key=lambda item: item.digest)
    return out


@dataclass(frozen=True)
class GcReport:
    """GC 的结果。``deleted`` / ``freed_bytes`` 在 dry-run 下是**计划值**。"""

    scanned: int = 0
    referenced: int = 0
    deleted: int = 0
    freed_bytes: int = 0
    dry_run: bool = True
    #: 未被引用、且已过保留期的文件（真正会被删的那批）。
    expired: int = 0
    #: 未被引用、且**从未**出现在任何检查点清单里的文件（无主碎片）。
    #: ``expired`` 的超集口径不同：orphan 指"库里连清单行都没有"。
    orphan: int = 0
    #: 未被引用但还年轻（保留期内）—— 保留，可能正在被一次未完成的上报使用。
    kept_young: int = 0
    store_files: int = 0
    store_bytes: int = 0
    refs: int = 0
    commits: int = 0
    tree_paths: int = 0
    dangling_refs: tuple[str, ...] = ()
    failed: tuple[tuple[str, str], ...] = ()
    #: 计划删除的摘要（截断到 200 条，够排查，不会把响应撑爆）。
    planned: tuple[str, ...] = ()

    def as_dict(self) -> dict[str, object]:
        return {
            "scanned": self.scanned,
            "referenced": self.referenced,
            "deleted": self.deleted,
            "freed_bytes": self.freed_bytes,
            "dry_run": self.dry_run,
            "expired": self.expired,
            "orphan": self.orphan,
            "kept_young": self.kept_young,
            "store_files": self.store_files,
            "store_bytes": self.store_bytes,
            "refs": self.refs,
            "commits": self.commits,
            "tree_paths": self.tree_paths,
            "dangling_refs": list(self.dangling_refs),
            "failed": [{"path": p, "error": e} for p, e in self.failed],
            "planned": list(self.planned),
        }


@dataclass
class _Candidates:
    expired: list[StoreFile] = field(default_factory=list)
    kept_young: int = 0


def gc_plan(
    store_root: Path,
    *,
    referenced: Iterable[str],
    manifest_digests: Iterable[str] | None = None,
    retention_days: int = _DEFAULT_RETENTION_DAYS,
    now: float | None = None,
) -> _Candidates:
    """挑出可删的分片文件。

    ``referenced`` 是**活引用**（``checkpoint_untracked`` 里、且父检查点行还在的
    sha256）。``manifest_digests`` 是**所有**清单摘要（含父行已消失的历史）：
    用来把"过期快照留下的 blob"（``expired``）与"库里连清单都没有的无主碎片"
    （``orphan``）区分开 —— 两者都删，但报告里分开，排查时能看出是哪一种垃圾。

    两者都过同一条保留期闸门：年轻的分片一律保留。理由：一个刚写进 CAS、
    但清单上报失败（网络抖动）的 blob 在库里看起来"无人引用"，而它恰恰是那次
    回滚唯一的数据来源；等到保留期过了再删，代价只是多留几天。
    """
    live = {d for d in referenced if d}
    all_manifest = {d for d in (manifest_digests or ()) if d}
    cutoff = (now if now is not None else time.time()) - (
        clamp_retention_days(retention_days) * 86400
    )
    out = _Candidates()
    current = now if now is not None else time.time()
    floor_cutoff = current - _MIN_UNREFERENCED_AGE_SECONDS
    for item in iter_store_files(store_root):
        if item.digest in live:
            continue
        if item.mtime >= cutoff or item.mtime >= floor_cutoff:
            out.kept_young += 1
            continue
        out.expired.append(item)
    _ = all_manifest  # 只用于调用方统计；保留参数便于将来做分栏报告
    return out


# ---------------------------------------------------------------------------
# 暂存补丁留存（改索引前导出的 ``git diff --cached``）
# ---------------------------------------------------------------------------

_PATCH_SHA_RE = re.compile(r"^[0-9a-f]{64}$")


def patch_dir(patch_root: Path, checkpoint_id: str) -> Path:
    """一个检查点一份目录：网关按 checkpoint 归属校验后才能取回。

    不能只用全局 sha 平铺：那会让"知道摘要"变成读取他人补丁的全部条件。
    """
    safe = re.sub(r"[^0-9a-zA-Z_-]", "", checkpoint_id or "")[:64]
    if not safe:
        raise gc.GitError("invalid checkpoint id for patch store")
    return Path(patch_root) / safe


def put_patch(patch_root: Path, checkpoint_id: str, data: bytes) -> str:
    """把补丁写进 CAS（按内容寻址）；返回 sha256。空补丁返回空串。"""
    if not data:
        return ""
    digest = hashlib.sha256(data).hexdigest()
    folder = patch_dir(patch_root, checkpoint_id)
    folder.mkdir(parents=True, exist_ok=True)
    dest = folder / digest
    if dest.exists():
        return digest
    tmp = folder / (digest + ".tmp")
    try:
        tmp.write_bytes(data)
        os.replace(tmp, dest)
    finally:
        try:
            tmp.unlink()
        except OSError:
            pass
    return digest


def get_patch(patch_root: Path, checkpoint_id: str, sha: str) -> bytes | None:
    """按 (checkpoint, sha) 取回补丁；不存在返回 None（不抛）。"""
    digest = (sha or "").strip().lower()
    if not _PATCH_SHA_RE.match(digest):
        return None
    try:
        return (patch_dir(patch_root, checkpoint_id) / digest).read_bytes()
    except OSError:
        return None


def gc_patches(
    patch_root: Path,
    *,
    retention_days: int = 30,
    dry_run: bool = True,
    now: float | None = None,
) -> dict[str, int]:
    """删除超过保留期的暂存补丁；返回统计。

    补丁不被数据库引用（用户可能从没下载过它），所以不能按引用集合判断死活；
    过期即删。空目录顺手清掉。
    """
    root = Path(patch_root)
    if not root.is_dir():
        return {"scanned": 0, "deleted": 0, "freed_bytes": 0}
    cutoff = (now if now is not None else time.time()) - max(0, retention_days) * 86400
    scanned = deleted = freed = 0
    for path in root.rglob("*"):
        if not path.is_file():
            continue
        scanned += 1
        try:
            stat_result = path.stat()
        except OSError:
            continue
        if stat_result.st_mtime >= cutoff:
            continue
        freed += stat_result.st_size
        if dry_run:
            continue
        try:
            path.unlink()
            deleted += 1
        except OSError:
            continue
    if not dry_run:
        for folder in sorted(root.rglob("*"), key=lambda p: len(p.parts), reverse=True):
            if folder.is_dir():
                try:
                    folder.rmdir()  # 只删空目录
                except OSError:
                    pass
    return {"scanned": scanned, "deleted": deleted, "freed_bytes": freed}


def gc_execute(
    store_root: Path,
    *,
    roots: Sequence[Path],
    referenced: Iterable[str],
    manifest_digests: Iterable[str] | None = None,
    retention_days: int = _DEFAULT_RETENTION_DAYS,
    dry_run: bool = True,
    now: float | None = None,
) -> GcReport:
    """执行（或预演）一次回收，返回报告。

    ``referenced`` 由调用方在**调用本函数之前**查好；本函数不再读数据库，
    因此不会出现"边删边查"的竞态。

    ``dry_run=True`` 时只统计，不动文件（默认值，前端确认后才传 ``False``）。
    """
    store_root = Path(store_root)
    live = {d for d in referenced if d}
    all_manifest = {d for d in (manifest_digests or ()) if d}
    scan = scan_checkpoint_refs(roots)
    files = iter_store_files(store_root)
    store_bytes = sum(f.size for f in files)
    plan = gc_plan(
        store_root,
        referenced=live,
        manifest_digests=all_manifest,
        retention_days=retention_days,
        now=now,
    )

    orphan_count = sum(1 for f in plan.expired if f.digest not in all_manifest)
    expired = plan.expired
    deleted = 0
    freed = 0
    failed: list[tuple[str, str]] = []

    if not dry_run:
        for item in expired:
            try:
                item.path.unlink()
            except FileNotFoundError:
                # 已经被另一次 GC 删掉：幂等，不计入 deleted。
                continue
            except OSError as exc:
                failed.append((item.digest, str(exc)))
                continue
            deleted += 1
            freed += item.size
        _prune_shard_dirs(store_root)
    else:
        freed = sum(f.size for f in expired)

    return GcReport(
        scanned=scan.refs,
        referenced=len(live),
        deleted=deleted if not dry_run else len(expired),
        freed_bytes=freed,
        dry_run=dry_run,
        expired=len(expired),
        orphan=orphan_count,
        kept_young=plan.kept_young,
        store_files=len(files),
        store_bytes=store_bytes,
        refs=scan.refs,
        commits=scan.commits,
        tree_paths=scan.tree_paths,
        dangling_refs=scan.dangling,
        failed=tuple(failed),
        planned=tuple(f.digest for f in expired[:200]),
    )


def prune_orphan_refs(
    roots: Sequence[Path],
    *,
    live_keys: set[tuple[str, int, str]],
    older_than_days: int = 7,
    dry_run: bool = True,
    now: float | None = None,
    assume_repo: bool = False,
) -> tuple[list[str], list[str]]:
    """删除数据库里已经不存在的检查点 ref（返回 ``(planned, deleted)``）。

    会话删除只删 `project_checkpoints` 行，`refs/chiron/checkpoints/**` 会永久
    留在用户仓库里；对象因此一直被 ref 可达，`git gc` 也回收不了。这里用
    数据库里的 ``(session_id, seq, kind)`` 做活引用集合，删掉：
      * 不在集合里、且提交时间早于安全窗口的 ref；
      * 悬空 ref（commit 已不存在）同样按"没有可用数据"处理。

    **安全窗口 7 天**：刚建的检查点可能因为网关暂时不可用还没入库，不能立刻删。
    """
    cutoff = (now if now is not None else time.time()) - older_than_days * 86400
    planned: list[str] = []
    deleted: list[str] = []
    for raw_root in roots:
        root = Path(raw_root)
        if not root.is_dir():
            continue
        if not assume_repo:
            try:
                gc.resolve_layout(root)
            except gc.GitError:
                continue
        proc = gc._run_git(
            root,
            "for-each-ref",
            "--format=%(refname) %(committerdate:unix)",
            "refs/chiron/checkpoints/",
        )
        if proc.returncode != 0:
            continue
        for line in proc.stdout.decode("utf-8", errors="replace").splitlines():
            name, _, raw_ts = line.strip().partition(" ")
            tail = name[len("refs/chiron/checkpoints/"):] if name.startswith("refs/chiron/checkpoints/") else ""
            if not tail:
                continue
            session, _, leaf = tail.rpartition("/")
            seq_text, _, kind = leaf.partition("-")
            if not session or not seq_text.isdigit() or not kind:
                continue
            try:
                ts = int(raw_ts)
            except ValueError:
                ts = 0  # 悬空 ref：committerdate 读不出来
            if (session, int(seq_text), kind) in live_keys:
                continue
            if ts and ts > cutoff:
                continue
            planned.append(name)
            if dry_run:
                continue
            proc_del = gc._run_git(root, "update-ref", "-d", name)
            if proc_del.returncode == 0:
                deleted.append(name)
    return planned, deleted


def _prune_shard_dirs(store_root: Path) -> None:
    """删掉清空后的两字符分片目录（不删存储根）。失败静默。"""
    root = Path(store_root)
    try:
        shards = [d for d in root.iterdir() if d.is_dir() and len(d.name) == 2]
    except OSError:
        return
    for shard in shards:
        try:
            shard.rmdir()  # 仅空目录成功
        except OSError:
            continue
