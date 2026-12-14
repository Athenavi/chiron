"""检查点服务：把 `git_checkpoint` 的原语串成"一次会话节点快照"。

**fail-open 是这里唯一不可协商的语义**

检查点是**辅助能力**，不是对话的前置条件。任何一次检查点失败——磁盘满、索引被占用、
用户把 `.git` 删了、权限不足——都只能记录并放行，绝不能中断用户这一轮对话。
因此本模块所有公开函数都不抛异常，失败返回 ``None`` 并留下日志。

这与 `git_checkpoint` 的取向**相反**：那层的 ``GitError`` 必须抛出，因为它是被单测
与回滚逻辑直接依赖的原语，静默失败会让上层拿到一个"看起来成功其实没有"的结果。

**seq 由调用方给，不在这里自增**

序号必须落库且单调（``project_checkpoints.seq``），自增只能有一个权威来源。
服务层若自己数``refs/chiron/checkpoints/<session>/`` 下的条目，会把"ref 被 gc 掉"
误判成"序号回退"，进而覆盖已有检查点。调用方（DB 事务里已拿到 ``max(seq)+1``）
传进来即可。

**父提交是上一个检查点，不是 HEAD**

理由：用 HEAD 做父会让检查点链与用户分支历史纠缠，用户 rebase 之后
祖先关系就不代表会话的时间顺序了。当前 HEAD 另存 ``head_sha`` 供审计。
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
import shutil
import stat
import tempfile
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path

from app.agent import git_checkpoint as gc

logger = logging.getLogger(__name__)


class BranchChangedError(RuntimeError):
    """快照执行期间 branch/head 发生变化。"""


class TrackedBlacklistedError(RuntimeError):
    """已跟踪文件命中内置黑名单：按产品决策阻止建点，而不是静默排除。"""

    def __init__(self, paths: list[str]) -> None:
        preview = ", ".join(paths[:20])
        if len(paths) > 20:
            preview += f" ... (+{len(paths) - 20})"
        super().__init__(
            "已跟踪文件命中检查点黑名单，已停止建点；请先取消跟踪并加入忽略规则，"
            f"或移出项目：{preview}"
        )
        self.paths = paths


@dataclass(frozen=True)
class CheckpointRecord:
    """一次检查点**尝试**的结果（成功或失败），字段与 ``project_checkpoints`` 一一对应。

    ``state`` 非 ``"ok"`` 时表示这次没能保护成功：``commit_sha`` / ``tree_sha`` /
    ``ref_name`` 为空，``error`` 里是可读原因。这类记录**必须上报**——列表端刻意
    不过滤 ``state``，时间线要能显示"这一刻没保护成功"，否则用户会以为还原点是完整的。
    """

    seq: int
    kind: str
    commit_sha: str
    tree_sha: str
    parent_sha: str | None
    head_sha: str | None
    ref_name: str
    file_count: int
    skipped_count: int
    untracked_count: int
    #: ``"ok"`` | ``"failed"``。失败态由 :func:`create_checkpoint` 填。
    state: str = "ok"
    #: 快照创建时工作区所在的分支（detached HEAD / 非 git 目录为空）。
    #:
    #: 为什么必须记：回滚只覆盖文件、**不切换 HEAD**。会话中途切过分支时，
    #: 用旧分支的快照覆盖新分支的工作区会得到"当前分支 + 另一分支内容"的混合体。
    #: 网关据此在回滚前比对，前端据此在时间线上显示还原点属于哪个分支。
    branch_name: str = ""
    #: 快照所属后端：``git`` | ``plain``（普通目录的影子仓库）。
    #: 回滚必须按创建时的后端找对象库：用户后来给普通目录 `git init` 之后，
    #: 旧快照的 tree/commit 仍在影子仓库里，去新仓库找必然失败。
    backend: str = ""
    #: 仓库身份（路径散列）。用于识别"项目被移到另一个仓库/目录"以及在
    #: 网关侧区分同名会话在不同仓库里的检查点。
    repo_key: str = ""
    #: 快照覆盖的字节数（树内 blob + 未跟踪文件）。此前恒为 0，统计面板失真。
    byte_size: int = 0
    #: 未跟踪文件的 ``(路径, 字节数)``。``checkpoint_untracked.size`` 用它落库。
    untracked_sizes: tuple[tuple[str, int], ...] = ()
    #: D+ 敏感文件的 ``(路径, sha256, mode, size)``；回滚直接写 CAS，绕过 filter。
    raw_files: tuple[tuple[str, str, str, int], ...] = ()
    #: 建点触发：pre_turn / post_turn / pre_restore / manual。
    trigger: str = ""
    #: 快照前后观察到的 HEAD/分支；用于识别"快照期间切了分支"。
    head_before: str = ""
    head_after: str = ""
    branch_before: str = ""
    branch_after: str = ""
    branch_changed: bool = False
    #: 内容保真级别：code（Git 语义）| selective（D+ 敏感文件 raw）| legacy。
    exactness: str = "code"
    #: 建点时刻影响工作区字节的 Git 配置（``core.autocrlf`` / ``core.eol`` /
    #: ``core.safecrlf``）。回滚用 ``cat-file --filters`` 还原，而它会读当前配置 ——
    #: 不重放的话，用户改过一次换行设置就会让回滚结果与建点那一刻不一致。
    git_config: dict[str, str] = field(default_factory=dict)
    #: 文件系统元数据行：``(path, kind, mode, size, mtime_ns, link_group,
    #: acl_sha256, ads_json)``。层级由项目设置 ``metadata_tier`` 决定。
    fs_metadata: tuple[tuple[str, str, int, int, int | None, str, str, str], ...] = ()
    #: 失败原因（人类可读）。成功时为空。
    error: str = ""
    #: 稳定错误码，供前端分类/翻译（``git`` / ``io`` / ``unknown``）。
    error_code: str = ""
    #: 未跟踪文件的 ``(相对路径, sha256)`` 清单，按路径排序。
    #:
    #: 这个清单必须跟记录一起带走：网关的 `checkpoint_untracked` 表靠它落库，
    #: 而回滚未跟踪文件时要从 CAS 按 sha256 取回内容。只带 `untracked_count`
    #: （一个数字）看起来够用，实际会让"快照里有这些文件、回滚时一个也找不回"。
    untracked: tuple[tuple[str, str], ...] = ()

    @property
    def succeeded(self) -> bool:
        return self.state == "ok"


def _classify_error(exc: BaseException) -> str:
    """把异常归到一个稳定错误码。前端据此分类，比解析自然语言可靠。"""

    if isinstance(exc, BranchChangedError):
        return "branch_changed"
    if isinstance(exc, TrackedBlacklistedError):
        return "tracked_blacklisted"
    if isinstance(exc, gc.GitError):
        return "git"
    if isinstance(exc, OSError):
        return "io"
    return "unknown"


#: 项目偏好缓存目录（在 state_dir 下）。引擎的建点钩子是**同步**的，而偏好存在
#: PG 里 —— 只能在异步的上报路径上预热，建点时同步读文件。读不到就用默认值：
#: 检查点不能因为"偏好没缓存"而失败。
_SETTINGS_CACHE_DIR = "project-settings"


def _settings_cache_path(root: Path, state_dir: Path) -> Path:
    digest = hashlib.sha256(str(Path(root).resolve()).encode("utf-8", errors="replace"))
    return Path(state_dir) / _SETTINGS_CACHE_DIR / (digest.hexdigest()[:32] + ".json")


def cached_project_settings(root: Path, state_dir: Path) -> dict[str, object]:
    """同步读取项目偏好缓存；缺失/损坏返回空字典。"""
    import json

    path = _settings_cache_path(root, state_dir)
    try:
        raw = path.read_text(encoding="utf-8")
        data = json.loads(raw)
    except (OSError, ValueError):
        return {}
    return data if isinstance(data, dict) else {}


async def cache_project_settings(session_id: str, root: Path, state_dir: Path) -> None:
    """按会话反查项目偏好并写成本地缓存（供同步建点路径使用）。

    与网关 ingest 用同一张映射表（`session_map_nodes` → `session_map_workspaces`），
    所以偏好缓存与"这个会话属于哪个项目"不会出现两套口径。
    失败只记日志 —— 这只是优化，不是建检查点的前提。
    """
    import json

    from app.db_client import get_db_client

    try:
        row = await get_db_client().fetch_one(
            """SELECT w.root_path,
                      COALESCE(s.extra_blacklist, '[]'::jsonb)::text AS extra_blacklist,
                      COALESCE(s.metadata_tier, 1) AS metadata_tier,
                      COALESCE(s.trust_filters, false) AS trust_filters
                 FROM session_map_nodes n
                 JOIN session_map_workspaces w ON w.id = n.workspace_id
                 LEFT JOIN project_checkpoint_settings s ON s.workspace_id = w.id
                WHERE n.session_id = $1 AND n.edge_kind = 'project'
                LIMIT 1""",
            [session_id],
        )
    except Exception as exc:  # noqa: BLE001 — 缓存失败不影响检查点
        logger.warning("checkpoint settings cache lookup failed session=%s: %s", session_id, exc)
        return
    if not row:
        return
    raw_list = row.get("extra_blacklist")
    blacklist: list[str] = []
    if isinstance(raw_list, str) and raw_list:
        try:
            parsed = json.loads(raw_list)
            if isinstance(parsed, list):
                blacklist = [str(x) for x in parsed if str(x).strip()]
        except ValueError:
            blacklist = []
    payload = {
        "extra_blacklist": blacklist,
        "metadata_tier": int(row.get("metadata_tier") or 1),
        "trust_filters": bool(row.get("trust_filters")),
    }
    path = _settings_cache_path(root, state_dir)
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(payload, ensure_ascii=False), encoding="utf-8")
        os.replace(tmp, path)
    except OSError as exc:
        logger.warning("checkpoint settings cache write failed root=%s: %s", root, exc)


def _head_sha(root: Path, index_file: Path) -> str | None:
    """当前 HEAD；空仓库或非 git 仓库返回 None（不是错误）。"""
    try:
        proc = gc._run_git(root, "rev-parse", "--verify", "--quiet", "HEAD", env=gc._git_env(index_file))
        if proc.returncode != 0:
            return None
        sha = proc.stdout.decode("ascii", errors="replace").strip()
        return sha or None
    except (OSError, ValueError):
        return None


def _current_branch(root: Path, index_file: Path) -> str:
    """当前分支名；detached HEAD、空仓库或非 git 目录返回空串。

    不能用 ``rev-parse --abbrev-ref HEAD`` 的 ``HEAD`` 结果当分支名 —— 那是
    detached HEAD 的占位，拿它去和另一个 detached 状态比较会误判成"同一分支"。
    """
    try:
        proc = gc._run_git(
            root, "rev-parse", "--abbrev-ref", "HEAD", env=gc._git_env(index_file)
        )
        if proc.returncode != 0:
            return ""
        name = proc.stdout.decode("utf-8", errors="replace").strip()
        return "" if not name or name == "HEAD" else name
    except (OSError, ValueError):
        return ""


def _repo_identity(root: Path, *, plain: bool, state_dir: Path, index_file: Path) -> tuple[str, str]:
    """返回 ``(backend, repo_key)``。

    `repo_key` 用**对象库位置**散列：git 项目取 ``--git-common-dir``（worktree
    共享同一对象库时会相同），普通目录取影子裸仓库路径。这样：

    * 项目被移到另一个目录/另一个仓库 → key 改变，回滚可以明确拒绝；
    * 普通目录后来 `git init` → backend 仍是 ``plain``，回滚继续去影子仓库找；
    * 会话在同一仓库内移动 → key 不变，检查点仍可识别。
    """
    if plain:
        shadow = shadow_git_dir(root, state_dir)
        return "plain", hashlib.sha256(os.fsencode(str(shadow.resolve()))).hexdigest()
    try:
        proc = gc._run_git(root, "rev-parse", "--git-common-dir", env=gc._git_env(index_file))
        raw = proc.stdout.decode("utf-8", errors="replace").strip()
        if proc.returncode != 0 or not raw:
            return "git", ""
        common = Path(raw)
        if not common.is_absolute():
            common = (Path(root) / common).resolve()
        return "git", hashlib.sha256(os.fsencode(str(common))).hexdigest()
    except (OSError, ValueError):
        return "git", ""


def _manifest_sizes(root: Path, untracked: Mapping[str, str]) -> tuple[tuple[str, int], ...]:
    """未跟踪文件的 ``(路径, 字节数)``；读不到按 0（只是统计，不阻断检查点）。"""
    out: list[tuple[str, int]] = []
    for path in untracked:
        try:
            out.append((path, (Path(root) / path).stat().st_size))
        except OSError:
            out.append((path, 0))
    return tuple(sorted(out))


def _sensitive_paths(root: Path, tree: str, prefix: str) -> tuple[dict[str, str], dict[str, str]]:
    """D+ 敏感路径：返回 ``(path -> attr_value, path -> mode)``。

    只处理 tree 里的常规文件；属性来源用 ``GIT_ATTR_SOURCE=<tree>``，避免用户在
    建点后改了工作区 `.gitattributes` 导致判定漂移。
    """
    import os as _os

    try:
        paths = sorted(gc._tree_entries(root, tree, prefix=prefix)[0])
    except Exception:  # noqa: BLE001
        return {}, {}
    if not paths:
        return {}, {}
    env = gc._git_env()
    env["GIT_ATTR_SOURCE"] = tree
    payload = b"".join(_os.fsencode(p) + b"\0" for p in paths)
    proc = gc._run_git(
        root, "check-attr", "-z", "--stdin",
        "filter", "working-tree-encoding", "ident",
        env=env, stdin=payload,
    )
    if proc.returncode != 0:
        return {}, {}
    fields = [f for f in proc.stdout.split(b"\0")]
    sensitive: dict[str, str] = {}
    for i in range(0, len(fields) - 2, 3):
        path = _os.fsdecode(fields[i]).replace(_os.sep, "/")
        attr = fields[i + 1].decode("ascii", errors="replace")
        value = _os.fsdecode(fields[i + 2])
        if value in ("", "unspecified", "unset", "false"):
            continue
        if attr in ("filter", "working-tree-encoding"):
            sensitive[path] = value
        elif attr == "ident" and value == "set":
            sensitive[path] = "ident"
    modes = gc._tree_modes(root, tree, prefix=prefix)
    return sensitive, modes


def _capture_raw(
    root: Path,
    tree: str,
    *,
    prefix: str,
    store_root: Path,
    settings: Mapping[str, object] | None,
) -> tuple[tuple[tuple[str, str, str, int], ...], int]:
    """把敏感路径的工作区原始字节写进 CAS，返回 ``((path,sha,mode,size), bytes)``。

    LFS pointer **不存**：它不是真实内容，回滚时由 LFS 策略处理；存 pointer 只会
    让“精确覆盖层”给出一个错误内容。
    """
    sensitive, modes = _sensitive_paths(root, tree, prefix)
    if not sensitive:
        return (), 0
    store = gc.UntrackedStore(Path(store_root))
    limits = gc.Limits.resolve(settings)
    out: list[tuple[str, str, str, int]] = []
    total = 0
    for path in sorted(sensitive):
        full = Path(root) / path
        try:
            if not full.is_file():
                continue
            size = full.stat().st_size
            if size > limits.max_file_bytes or total + size > limits.max_checkpoint_bytes:
                continue
            data = full.read_bytes()
        except OSError:
            continue
        if data.startswith(b"version https://git-lfs.github.com/spec/"):
            continue
        digest = store.put(data)
        out.append((path, digest, modes.get(path, "100644"), size))
        total += size
    return tuple(out), total


def shadow_git_dir(root: Path, state_dir: Path) -> Path:
    """普通目录专用的、位于检查点状态目录中的裸 Git 仓库。

    用户目录里绝不创建 ``.git``。路径按解析后的项目根散列，保证同一项目在重启后
    仍能命中原来的检查点链，同时避免把用户路径直接暴露在目录名里。
    """
    key = hashlib.sha256(os.fsencode(str(Path(root).resolve()))).hexdigest()
    return Path(state_dir) / "shadow" / key


def _plain_manifest(
    root: Path,
    *,
    limits: gc.Limits,
    store: gc.UntrackedStore | None = None,
) -> tuple[dict[str, str], int, int, int]:
    """扫描非 Git 目录，返回 ``(路径->sha256, 密钥跳过数, 超大跳过数, 总字节)``。

    这里复用 Git 快照的密钥、噪音与容量规则，但不调用 ``git add``，因此不会在
    用户目录留下索引或对象。符号链接/junction 不跟随，避免把工作区外内容收进来。
    """
    root = Path(root)
    manifest: dict[str, str] = {}
    skipped_secrets = skipped_oversized = total = 0
    for dirpath, dirnames, filenames in os.walk(root, topdown=True, followlinks=False):
        current = Path(dirpath)
        kept: list[str] = []
        for name in dirnames:
            child = current / name
            rel = child.relative_to(root).as_posix()
            # junction 在 Windows 上不是 symlink，但 os.walk 仍可能进入它：
            # 不挡会把项目外内容读进 CAS，allow_delete 时还可能删到项目外。
            if child.is_symlink() or gc._is_junction(child) or gc._is_excluded(f"{rel}/.chiron-probe", gc.NOISE_GLOBS + gc.CHECKPOINT_BLACKLIST_GLOBS):
                continue
            kept.append(name)
        dirnames[:] = kept
        for name in filenames:
            path = current / name
            rel = path.relative_to(root).as_posix()
            if len(os.fsencode(rel)) > gc.MAX_CHECKPOINT_PATH_BYTES:
                skipped_oversized += 1
                continue
            if path.is_symlink() or not path.is_file():
                continue
            if gc._is_excluded(rel, gc.SECRET_GLOBS):
                skipped_secrets += 1
                continue
            if rel == ".git" or gc._is_excluded(rel, gc.NOISE_GLOBS + gc.CHECKPOINT_BLACKLIST_GLOBS):
                continue
            try:
                size = path.stat().st_size
                if size > limits.max_file_bytes or total + size > limits.max_checkpoint_bytes:
                    skipped_oversized += 1
                    continue
                data = path.read_bytes()
                if len(data) > limits.max_file_bytes or total + len(data) > limits.max_checkpoint_bytes:
                    skipped_oversized += 1
                    continue
            except OSError:
                skipped_oversized += 1
                continue
            total += len(data)
            manifest[rel] = store.put(data) if store is not None else hashlib.sha256(data).hexdigest()
    return manifest, skipped_secrets, skipped_oversized, total


def _ensure_shadow_tree(root: Path, git_dir: Path, index_file: Path) -> str:
    """初始化影子裸仓库并返回空 tree；提交/ref 的读写都不碰用户仓库。"""
    if not (git_dir / "HEAD").exists():
        git_dir.parent.mkdir(parents=True, exist_ok=True)
        gc._must(
            gc._run_git(root, "init", "--bare", "-q", "--template=", str(git_dir)),
            "git init shadow",
        )
    index_file.parent.mkdir(parents=True, exist_ok=True)
    env = gc._git_env(index_file)
    gc._must(gc._run_git(git_dir, "read-tree", "--empty", env=env), "read-tree empty shadow")
    return gc._must(gc._run_git(git_dir, "write-tree", env=env), "write-tree empty shadow").decode(
        "ascii"
    ).strip()


def _next_shadow_seq(git_dir: Path, session_id: str) -> int:
    """影子仓库里的下一序号。

    ``gc.next_checkpoint_seq`` 会先要求 ``--show-toplevel``，裸仓库不满足；钩子又看不到
    影子 ref，因而会重复传 1。必须直接读影子 ref，才能避免 CAS 写入同一次序号失败。
    """
    prefix = gc.checkpoint_ref_prefix(session_id)
    proc = gc._run_git(git_dir, "for-each-ref", "--format=%(refname)", prefix)
    if proc.returncode != 0:
        raise gc.GitError("cannot list shadow checkpoint refs: " + proc.stderr.decode(errors="replace"))
    best = 0
    for ref in proc.stdout.decode("utf-8", errors="replace").splitlines():
        tail = ref[len(prefix):] if ref.startswith(prefix) else ""
        head, _, _ = tail.partition("-")
        if head.isdigit():
            best = max(best, int(head))
    return best + 1


def _normal_manifest_path(path: str) -> str:
    text = str(path).replace("\\", "/").strip()
    parts = text.split("/")
    if (
        not text
        or text.startswith("/")
        or (len(text) > 1 and text[1] == ":")
        or any(part in {"", ".", ".."} for part in parts)
    ):
        raise gc.GitError(f"invalid checkpoint path: {path!r}")
    return text


def _plain_destination(root: Path, rel: str) -> Path:
    """安全创建普通目录恢复的父目录，拒绝符号链接/junction 逃逸。

    返回值是 ``root/<rel>`` 本身 —— 注意必须拼在**逐级下钻后的** ``current`` 上，
    而不是 ``root / parts[-1]``：后者会把 ``sub/b.txt`` 落到 ``root/b.txt``，
    同时 ``added`` 里报的仍是 ``sub/b.txt``（"看起来恢复了、文件却在别处"）。
    """
    root_real = Path(root).resolve()
    parts = rel.split("/")
    current = root_real
    for part in parts[:-1]:
        current = current / part
        if current.is_symlink():
            raise gc.GitError(f"restore path escapes project root through symlink: {rel}")
        current.mkdir(exist_ok=True)
        if not current.resolve().is_relative_to(root_real):
            raise gc.GitError(f"restore path escapes project root: {rel}")
    dest = current / parts[-1]
    if not dest.parent.resolve().is_relative_to(root_real):
        raise gc.GitError(f"restore path escapes project root: {rel}")
    return dest


def _plain_delete_target(root: Path, rel: str) -> Path:
    """普通目录回滚删除前的安全解析（不创建父目录）。

    与 :func:`_plain_destination` 同一条判据：父目录不得是 symlink/junction，
    解析后必须仍在 root 内。删除路径同样不能穿过 junction 删到项目外。
    """
    rel = _normal_manifest_path(rel)
    root_real = Path(root).resolve()
    parts = rel.split("/")
    current = root_real
    for part in parts[:-1]:
        current = current / part
        if current.is_symlink() or gc._is_junction(current):
            raise gc.GitError(f"delete path escapes project root through symlink: {rel}")
        if not current.exists():
            raise FileNotFoundError(rel)
        if not current.is_dir():
            raise gc.GitError(f"delete parent is not a directory: {rel}")
    dest = current / parts[-1]
    if not dest.parent.resolve().is_relative_to(root_real):
        raise gc.GitError(f"delete path escapes project root: {rel}")
    return dest


def restore_plain_directory(
    root: Path,
    *,
    manifest: Mapping[str, str],
    store_root: Path,
    paths: Sequence[str] | None = None,
    allow_delete: bool = False,
    fs_metadata: Sequence[gc.FsMetadata] = (),
    precheck: bool = False,
) -> gc.RestoreResult:
    """把普通目录恢复到 CAS 清单；两阶段取回/落地，默认不删除新增文件。

    ``precheck=True`` 时在动文件之前逐路径判定"这次恢复会不会盖掉用户手改"，
    结果进 :attr:`gc.RestoreResult.verdicts` / ``coverage``。默认 ``False``：
    既有调用方拿到的结果不变。判定走 :func:`gc.precheck_manifest` —— 与 git
    路径共用同一套规则，不另写一份。
    """
    root = Path(root)
    store = gc.UntrackedStore(Path(store_root))
    target = {_normal_manifest_path(path): str(digest) for path, digest in manifest.items() if str(digest)}
    current, _, _, _ = _plain_manifest(root, limits=gc.Limits.resolve(), store=None)
    wanted = set(paths) if paths is not None else None

    removed: list[str] = []
    protected: list[str] = []
    for rel in current.keys() - target.keys():
        if gc._is_excluded(rel, gc.PROTECTED_GLOBS):
            protected.append(rel)
        else:
            removed.append(rel)

    todo = sorted(
        rel
        for rel, digest in target.items()
        if (wanted is None or rel in wanted) and current.get(rel) != digest
    )
    verdicts: tuple[gc.PathVerdict, ...] = ()
    coverage: gc.CoverageLevel = gc.COVERAGE_NONE
    if precheck:
        verdicts = gc.precheck_manifest(target, current, paths=todo)
        coverage = gc.precheck_coverage(verdicts)
    written: list[str] = []
    added: list[str] = []
    failed: list[tuple[str, str]] = []
    stage = Path(tempfile.mkdtemp(prefix="chiron-restore-plain-"))
    staged: list[tuple[str, Path, bool]] = []
    try:
        # 第一阶段只读 CAS 并全部落临时区；缺失/损坏 blob 不触发工作区写入。
        for i, rel in enumerate(todo):
            try:
                blob = store.get(target[rel])
                staged_path = stage / f"{i}.bin"
                staged_path.write_bytes(blob)
                staged.append((rel, staged_path, rel in current))
            except (gc.GitError, OSError) as exc:
                failed.append((rel, str(exc)))
        # 第二阶段才改用户文件，逐文件报告占用/权限错误。
        for rel, staged_blob, existed in staged:
            try:
                dest = _plain_destination(root, rel)
                fd, tmp_name = tempfile.mkstemp(dir=str(dest.parent), prefix=".chiron-restore-")
                try:
                    with os.fdopen(fd, "wb") as fh:
                        fh.write(staged_blob.read_bytes())
                    # mkstemp 固定 0600；覆盖现有文件时保留其权限位，新增文件
                    # 使用普通源码文件权限，避免 POSIX 下回滚把 0755 脚本变成 0600。
                    mode = stat.S_IMODE(dest.stat().st_mode) if dest.is_file() else 0o644
                    os.chmod(tmp_name, mode)
                    if dest.is_file():
                        # Windows 只读目标会让 os.replace 失败；先加写位，替换后
                        # 临时文件本身仍按目标 mode 落位。
                        try:
                            os.chmod(dest, mode | stat.S_IWRITE)
                        except OSError:
                            pass
                    os.replace(tmp_name, dest)
                except BaseException:
                    try:
                        os.unlink(tmp_name)
                    except OSError:
                        pass
                    raise
                (written if existed else added).append(rel)
            except (OSError, gc.GitError) as exc:
                failed.append((rel, str(exc)))
    finally:
        shutil.rmtree(stage, ignore_errors=True)

    deleted: list[str] = []
    skipped: list[str] = []
    if allow_delete:
        for rel in sorted(removed):
            if wanted is not None and rel not in wanted:
                continue
            try:
                _plain_delete_target(root, rel).unlink()
                deleted.append(rel)
            except FileNotFoundError:
                continue
            except (OSError, gc.GitError) as exc:
                failed.append((rel, str(exc)))
        pruned = gc._prune_empty_dirs(root, deleted)
    else:
        skipped = sorted(rel for rel in removed if wanted is None or rel in wanted)
        pruned = []

    metadata_dirs, metadata_failed = gc.apply_fs_metadata(
        root,
        fs_metadata,
        store=store,
        affected=set(written) | set(added),
    )

    return gc.RestoreResult(
        written=tuple(written),
        added=tuple(added),
        deleted=tuple(deleted),
        pruned_dirs=tuple(pruned),
        failed=tuple(failed),
        skipped_removed=tuple(skipped),
        protected_removed=tuple(sorted(protected)),
        metadata_dirs=tuple(metadata_dirs),
        metadata_failed=tuple(metadata_failed),
        verdicts=verdicts,
        coverage=coverage,
    )


# 回滚意图（intent）：崩溃后可判定的"未完成回滚"
#
# 本模块的契约是 **fail-open**（见模块头）：检查点失败不能阻断对话。但这条规则
# 只适用于**建点**。回滚 intent 恰恰相反 —— 它的唯一价值是"崩溃之后还能知道
# 自己崩过"，写不进去就意味着那个能力静默消失。因此这里的选择是：
#
# * 写入失败**只记日志并返回 None**（不能让回滚因为记账问题而拒绝执行 ——
#   用户点的是"回滚"，他真正要的是文件回来）；
# * 但返回值如实反映"记没记上"，调用方可以在意就在意。


def begin_restore_intent(
    state_dir: Path,
    *,
    checkpoint_id: str | None = None,
    started_head: str = "",
    root: Path | str = "",
    target_tree: str = "",
) -> gc.RestoreIntent | None:
    """回滚前写 intent 记录；返回记录，写失败返回 ``None``（不抛）。

    位置：``<state_dir>/restore-intent/pending.json``，原子写入（临时文件 +
    ``os.replace``）。上层在**真正动文件之前**调一次。
    """
    try:
        return gc.begin_restore_intent(
            state_dir,
            checkpoint_id=checkpoint_id,
            started_head=started_head,
            root=root,
            target_tree=target_tree,
        )
    except OSError as exc:
        logger.warning("restore intent write failed state_dir=%s: %s", state_dir, exc)
        return None


def finish_restore_intent(state_dir: Path) -> bool:
    """回滚结束后清掉 intent 记录；返回是否真的删掉了。失败不抛。"""
    try:
        return gc.finish_restore_intent(state_dir)
    except OSError as exc:
        logger.warning("restore intent cleanup failed state_dir=%s: %s", state_dir, exc)
        return False


def pending_restore_intent(state_dir: Path) -> gc.RestoreIntent | None:
    """探测"有没有未完成的回滚"。

    供引擎启动路径调用（例如 §``checkpoint_hooks`` 里启动后的一次性自检，或
    ``app/api/checkpoints.py`` 的 status 接口）：返回非 ``None`` 意味着**上次回滚
    没有走到收尾**，工作区可能一半旧一半新，应当提示用户核对。

    本身不抛异常，也不做任何写入 —— 它会在自检路径上跑，任何副作用都是负担。

    注意它只回答问题、不做补救：真正的补偿动作（重放剩余路径 / 告知用户放弃）
    属于策略，应交由上层决定。
    """
    return gc.pending_restore_intent(state_dir)


def create_checkpoint(
    root: Path,
    *,
    session_id: str,
    seq: int,
    kind: str,
    state_dir: Path,
    parent_sha: str | None = None,
    settings: Mapping[str, object] | None = None,
) -> CheckpointRecord | None:
    """在 ``root`` 上创建一次检查点；失败返回 None，**从不抛异常**。

    ``state_dir`` 必须位于工作区**之外**（模块头部第 1 条硬约束：索引文件若落在
    仓库里，会被自己的 ``git add`` 收进快照，于是每次 write-tree 都不同）。
    索引按 ``<session_id>`` 分开，避免多会话并发时互相覆盖暂存状态。

    需要**知道失败原因**（要落库成"这一刻没保护成功"）的调用方用
    :func:`attempt_checkpoint` —— 本函数保持"失败即 None"的既有契约。
    """
    rec = attempt_checkpoint(
        root,
        session_id=session_id,
        seq=seq,
        kind=kind,
        state_dir=state_dir,
        parent_sha=parent_sha,
        settings=settings,
    )
    return rec if rec is not None and rec.succeeded else None


def attempt_checkpoint(
    root: Path,
    *,
    session_id: str,
    seq: int,
    kind: str,
    state_dir: Path,
    parent_sha: str | None = None,
    settings: Mapping[str, object] | None = None,
) -> CheckpointRecord | None:
    """同 :func:`create_checkpoint`，但**失败也返回记录**（``state='failed'``）。

    为什么需要两种返回值：时间线必须能显示"这一刻没能保护成功"，那要求失败也上报一行；
    而既有调用方与测试依赖"失败 = None"这个更简单的契约。分成两个函数，两边都不迁就。

    返回 ``None`` 只剩两种情况：参数不成立（空 ``session_id``），或不是"建点失败"
    而是压根没有可报的东西 —— 这些都不该在时间线上留一行。

    **普通目录也受支持**：项目不在任何 Git 仓库中时，文件内容仍进入既有 CAS，
    提交/ref 则写入 ``state_dir`` 下的影子裸仓库。用户目录不会新增 ``.git``、索引或
    对象，已有仓库也仍走原路径（包括 monorepo 子目录前缀裁剪）。
    """
    if not session_id:
        logger.warning("checkpoint skipped: empty session_id")
        return None

    index_file = state_dir / f"snap-{session_id}.idx"
    store_root = state_dir / "untracked"
    branch_name = ""
    backend = ""
    repo_key = ""
    byte_size = 0
    untracked_sizes: tuple[tuple[str, int], ...] = ()
    raw_files: tuple[tuple[str, str, str, int], ...] = ()
    exactness = "code"
    git_config: dict[str, str] = {}
    head_before = ""
    head_after = ""
    branch_before = ""
    branch_after = ""
    branch_changed = False
    trigger = kind
    fs_metadata: tuple[tuple[str, str, int, int, int | None, str, str, str], ...] = ()

    # 项目偏好（额外黑名单 / 元数据层级）只在异步上报时预热进本地缓存；
    # 同步建点路径读不到就用默认值，绝不因此失败。
    cached = cached_project_settings(root, state_dir)
    raw_blacklist = cached.get("extra_blacklist") or []
    if not isinstance(raw_blacklist, (list, tuple)):
        raw_blacklist = []
    extra_blacklist = [
        str(item) for item in raw_blacklist if str(item).strip()
    ]
    try:
        metadata_tier = int(str(cached.get("metadata_tier") or 1))
    except (TypeError, ValueError):
        metadata_tier = 1
    effective_settings: Mapping[str, object] = {
        **(settings or {}),
        "extra_blacklist": extra_blacklist,
    }

    try:
        state_dir.mkdir(parents=True, exist_ok=True)
        try:
            gc.resolve_layout(root)
            plain = False
        except gc.GitError:
            plain = True
        backend, repo_key = _repo_identity(
            root, plain=plain, state_dir=state_dir, index_file=index_file
        )
        if not plain:
            blocked = gc.tracked_blacklisted(root, extra=extra_blacklist)
            if blocked:
                raise TrackedBlacklistedError(blocked)

        if plain:
            if state_dir.resolve().is_relative_to(Path(root).resolve()):
                raise gc.GitError("checkpoint state directory must be outside the project root")
            git_dir = shadow_git_dir(root, state_dir)
            shadow_index = state_dir / "shadow-index" / f"snap-{session_id}.idx"
            tree = _ensure_shadow_tree(root, git_dir, shadow_index)
            seq = max(seq, _next_shadow_seq(git_dir, session_id))
            manifest, skipped_secrets, skipped_oversized, plain_bytes = _plain_manifest(
                root,
                limits=gc.Limits.resolve(effective_settings),
                store=gc.UntrackedStore(store_root),
            )
            snap = gc.Snapshot(
                tree=tree,
                untracked=manifest,
                skipped_secrets=skipped_secrets,
                skipped_oversized=skipped_oversized,
            )
            head_sha = None
            commit_root = git_dir
            commit_index = shadow_index
            byte_size = plain_bytes
            untracked_sizes = _manifest_sizes(root, manifest)
        else:
            head_before = _head_sha(root, index_file) or ""
            branch_before = _current_branch(root, index_file)
            head_sha = head_before or None
            branch_name = branch_before
            snap = gc.snapshot(
                root,
                index_file=index_file,
                store_root=store_root,
                settings=effective_settings,
            )
            head_after = _head_sha(root, index_file) or ""
            branch_after = _current_branch(root, index_file)
            commit_root = root
            commit_index = index_file
            if head_before != head_after or branch_before != branch_after:
                branch_changed = True
                raise BranchChangedError(
                    "branch/HEAD changed during checkpoint snapshot: "
                    f"{branch_before or 'detached'}@{head_before[:8]} -> "
                    f"{branch_after or 'detached'}@{head_after[:8]}"
                )
            untracked_sizes = _manifest_sizes(root, snap.untracked)
            try:
                prefix = gc.resolve_layout(root).prefix
            except gc.GitError:
                prefix = ""
            raw_files, _raw_bytes = _capture_raw(
                root, snap.tree,
                prefix=prefix,
                store_root=store_root,
                settings=effective_settings,
            )
            if raw_files:
                exactness = "selective"
            git_config = dict(snap.git_config)
            byte_size = gc.tree_size_bytes(root, snap.tree, prefix=prefix) + sum(
                size for _, size in untracked_sizes
            )

        # 元数据采集放在快照之后：只需要 stat 已在快照里的路径，不额外扫描工作区。
        try:
            fs_meta = gc.collect_fs_metadata(
                root,
                snap.paths(),
                tier=metadata_tier,
                store=gc.UntrackedStore(store_root) if metadata_tier >= 3 else None,
                extra_blacklist=extra_blacklist,
            )
            fs_metadata = tuple(
                (
                    item.path,
                    item.kind,
                    item.mode,
                    item.size,
                    item.mtime_ns,
                    item.link_group,
                    item.acl_sha256,
                    json.dumps(
                        [{"name": n, "sha256": h, "size": sz} for n, h, sz in item.ads],
                        ensure_ascii=False,
                    ),
                )
                for item in fs_meta
            )
        except OSError as exc:  # noqa: BLE001 — 元数据是增强项，失败不阻断建点
            logger.warning("checkpoint fs metadata failed root=%s: %s", root, exc)

        # 父提交默认取本会话上一个检查点：模块头承诺的检查点链此前从未真正建立。
        if parent_sha is None:
            parent_sha = gc.latest_checkpoint_commit(
                commit_root,
                session_id,
                before_seq=seq,
                index_file=commit_index,
            )

        commit = gc.commit_tree(
            commit_root,
            tree=snap.tree,
            parent=parent_sha,
            message=f"chiron checkpoint {session_id} #{seq} ({kind})",
            head_sha=head_sha,
            index_file=commit_index,
        )
        ref = gc.checkpoint_ref(session_id, seq, kind)
        gc.write_ref(commit_root, ref, commit, index_file=commit_index)
    except Exception as exc:  # noqa: BLE001 — fail-open 是本模块的契约
        # 宽泛捕获是刻意的：这里的失败原因几乎无穷（OSError、GitError、权限、
        # 编码），而**每一种**的处理方式都相同 —— 记录后放行，让对话继续。
        #
        # 但"放行"不等于"当作没发生"：返回一条 ``state='failed'`` 的记录让调用方
        # 照常上报，时间线才能显示"这一刻没能保护成功"。此前直接返回 None，失败
        # 只留在引擎日志里 —— 用户的时间线上什么都不缺，反而更难发现。
        logger.warning("checkpoint failed session=%s seq=%s kind=%s: %s", session_id, seq, kind, exc)
        return CheckpointRecord(
            seq=seq,
            kind=kind,
            commit_sha="",
            tree_sha="",
            parent_sha=parent_sha,
            head_sha=None,
            ref_name="",
            file_count=0,
            skipped_count=0,
            untracked_count=0,
            state="failed",
            branch_name=branch_name,
            backend=backend,
            repo_key=repo_key,
            trigger=trigger,
            head_before=head_before,
            head_after=head_after,
            branch_before=branch_before,
            branch_after=branch_after,
            branch_changed=branch_changed,
            # 截断到 500 字符：网关侧 error_msg 是 text，但一条完整 traceback 对用户
            # 没有行动价值，真正的定位线索在引擎日志里。
            error=str(exc)[:500],
            error_code=_classify_error(exc),
        )

    return CheckpointRecord(
        seq=seq,
        kind=kind,
        commit_sha=commit,
        tree_sha=snap.tree,
        parent_sha=parent_sha,
        head_sha=head_sha,
        ref_name=ref,
        file_count=len(snap.untracked) if plain else len(snap.tree_paths),
        # 两类"没被收进快照"的路径分开报：秘密是**主动排除**（用户不该见到它进快照
        # 的提示），超大文件是**容量所限**（用户需要知道自己的文件没被保护）。
        # 注意这两个字段是**计数**（int），不是路径集合。
        skipped_count=snap.skipped_secrets + snap.skipped_oversized,
        untracked_count=len(snap.untracked),
        branch_name=branch_name,
        backend=backend,
        repo_key=repo_key,
        trigger=trigger,
        head_before=head_before,
        head_after=head_after,
        branch_before=branch_before,
        branch_after=branch_after,
        branch_changed=branch_changed,
        byte_size=byte_size,
        untracked_sizes=untracked_sizes,
        raw_files=raw_files,
        exactness=exactness,
        git_config=git_config,
        fs_metadata=fs_metadata,
        # 按路径排序后带走：网关落表不关心顺序，但固定顺序让重复上报的清单
        # 在测试与日志里可比对，也让"同一快照两次上报"的 diff 干净。
        untracked=tuple(sorted(snap.untracked.items())),
    )
