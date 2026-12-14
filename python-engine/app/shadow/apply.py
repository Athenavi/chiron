"""把影子改动事务性应用回真实项目。

规则：

1. **只应用 Agent 改过的路径**（base manifest 与当前影子清单的差异）；
2. 每个路径先做**基线漂移检测**：真实文件当前 hash 必须等于 base manifest；
3. 先 staging 全部新内容，再备份真实文件，最后逐个原子替换；
4. 任一步失败 → 逆序回滚，真实项目保持原样；
5. ``credential=isolated`` 下密钥路径永不应用（影子里的只是脱敏占位）；
6. 删除默认不应用，需要显式 ``allow_delete``。
"""

from __future__ import annotations

import logging
import os
import shutil
import stat
import tempfile
import time
from collections.abc import Iterable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from app.isolation_policy import CredentialPolicy
from app.shadow import manifest as mf
from app.shadow.worktree import _base_commit  # 同包内部复用 base commit 逻辑

logger = logging.getLogger(__name__)

#: 流式复制块大小。1 MB 与 manifest 的哈希读取保持一致；再大对小文件没有收益，
#: 再小会让大文件多几百次系统调用（apply 是逐文件串行的）。
_COPY_CHUNK = 1024 * 1024


@dataclass
class ApplyResult:
    applied: list[str] = field(default_factory=list)
    skipped_sensitive: list[str] = field(default_factory=list)
    skipped_delete: list[str] = field(default_factory=list)
    conflicts: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    rolled_back: bool = False
    #: 回滚失败时备份目录的绝对路径。**必须回给用户**：日志里写一句没人看得到，
    #: 而"回滚也失败了"正是最需要人工介入的状态，路径是唯一的恢复入口。
    rollback_backup_dir: str = ""
    #: 影子里尚未迁移的提交数与导出的 patch（B3）：apply 只迁移**文件内容**，
    #: Agent 在影子里做的提交历史不会跟着来 —— 不导出就等于静默丢掉。
    shadow_commits: int = 0
    patch_dir: str = ""
    patch_files: list[str] = field(default_factory=list)
    #: 被导出的提交区间 `(from, to)`。apply 结束时会推进影子 HEAD（新的 base commit），
    #: 之后 `base..HEAD` 就空了 —— 迁移要用这个**当时记下的**区间，否则永远迁不了。
    commit_from: str = ""
    commit_to: str = ""

    def as_dict(self) -> dict[str, Any]:
        return {
            "applied": self.applied,
            "skipped_sensitive": self.skipped_sensitive,
            "skipped_delete": self.skipped_delete,
            "conflicts": self.conflicts,
            "errors": self.errors,
            "rolled_back": self.rolled_back,
            "rollback_backup_dir": self.rollback_backup_dir,
            "shadow_commits": self.shadow_commits,
            "patch_dir": self.patch_dir,
            "patch_files": self.patch_files,
            "commit_from": self.commit_from,
            "commit_to": self.commit_to,
        }


def _norm(rel: str) -> str:
    return rel.replace("\\", "/").strip("/")


def _target(root: Path, rel: str) -> Path:
    normalized = _norm(rel)
    if not normalized or normalized.startswith("../") or normalized == "..":
        raise ValueError(f"unsafe relative path: {rel!r}")
    candidate = (root / normalized).resolve()
    try:
        candidate.relative_to(root.resolve())
    except ValueError:
        raise ValueError(f"path escapes project root: {rel!r}") from None
    return candidate


def _hash(path: Path) -> str | None:
    try:
        if not path.is_file():
            return None
        return mf._sha256(path)
    except OSError:
        return None


def _apply_mode(target: Path, mode: int | None) -> None:
    """按 manifest 里记的权限恢复目标文件。

    为什么必须做：``mkstemp`` 建出来的临时文件是 ``0600``，``os.replace`` 之后目标
    就变成了 ``0600`` —— 用 ``apply`` 一次，可执行脚本的可执行位、只读配置的只读位
    全都会消失（Windows 上表现为 ``.bat``/``.ps1`` 不再可执行、"只读"文件可写）。
    这是"应用改动"顺手改坏了用户仓库的元数据，属于必须修的静默副作用。

    Windows 的 ``os.chmod`` 只认只读位（``S_IWRITE``），其余位被忽略 —— 因此这里
    按"写位在不在"映射成只读/可写，POSIX 上则原样恢复 ``0o777`` 部分。
    """
    if mode is None:
        return
    try:
        if os.name == "nt":
            writable = bool(mode & stat.S_IWRITE)
            os.chmod(target, stat.S_IWRITE | stat.S_IREAD if writable else stat.S_IREAD)
        else:
            os.chmod(target, stat.S_IMODE(mode) & 0o777)
    except OSError as exc:  # pragma: no cover — 无权限改属性时不该让 apply 失败
        logger.warning("shadow apply: restore mode failed for %s: %s", target, exc)


def _atomic_write_from(target: Path, source: Path, mode: int | None = None) -> None:
    """原子写入：内容从 ``source`` **流式**复制，不整块读进内存。

    为什么必须流式：影子里的文件可能是几百 MB 的构建产物/数据集。此前是
    ``_atomic_write(target, staged.read_bytes())`` —— apply 每个文件都把整块字节读进
    内存，大文件能直接把引擎内存打满；而同一份内容刚刚才被 ``shutil.copy2`` 写过一遍，
    本来就在磁盘上。回滚（``_restore``）同理，且回滚发生在出错路径上，更要少一次分配。

    原子性不变：仍然写同目录临时文件 → fsync → ``os.replace`` 覆盖。
    """
    target.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{target.name}.", suffix=".tmp", dir=str(target.parent))
    try:
        with os.fdopen(fd, "wb") as out:
            with source.open("rb") as src:
                shutil.copyfileobj(src, out, length=_COPY_CHUNK)
            out.flush()
            os.fsync(out.fileno())
        if target.exists():
            # Windows 上 ``os.replace`` 覆盖只读文件会失败（MoveFileEx 被拒），
            # 所以先摘掉只读位；最终权限在替换之后按 mode 统一恢复。
            try:
                os.chmod(target, stat.S_IWRITE | stat.S_IREAD)
            except OSError:
                pass
        os.replace(tmp_name, target)
        _apply_mode(target, mode)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def _restore(backup: Path, target: Path, *, existed: bool) -> None:
    if existed and backup.exists():
        target.parent.mkdir(parents=True, exist_ok=True)
        try:
            mode = stat.S_IMODE(backup.stat().st_mode)
        except OSError:
            mode = None
        # 回滚也要还原权限：备份是 copy2 出来的，权限就在备份文件上。
        # 流式复制而不是 read_bytes()：回滚发生在出错路径上，大文件不该再吃一次内存。
        _atomic_write_from(target, backup, mode)
    elif not existed:
        try:
            target.unlink()
        except FileNotFoundError:
            pass


def apply_changes(
    *,
    real_root: Path,
    worktree: Path,
    project_id: str,
    base: mf.Manifest,
    credential_policy: CredentialPolicy,
    allow_delete: bool = False,
    only_paths: Iterable[str] | None = None,
    fallback_root: Path | None = None,
    lazy: bool = False,
) -> ApplyResult:
    real_root = Path(real_root).resolve()
    worktree = Path(worktree).resolve()
    # 懒模式：未物化路径按真实仓库读，否则它们会被报成"已删除"（与 status 口径不一致）。
    # `lazy=True` 同时让未哈希条目继续保持未哈希 —— apply 只需要给真正改动的路径算内容。
    current = mf.scan(
        worktree,
        _tracked_paths(real_root),
        previous=base,
        fallback_root=fallback_root,
        lazy=lazy,
    )
    changes = mf.diff(base, current)
    wanted = {_norm(rel) for rel in only_paths} if only_paths else None
    if wanted is not None:
        changes = [change for change in changes if change.path in wanted]

    result = ApplyResult()
    actionable: list[mf.Change] = []
    for change in changes:
        if change.sensitive and credential_policy is CredentialPolicy.ISOLATED:
            result.skipped_sensitive.append(change.path)
            continue
        if change.kind == "deleted" and not allow_delete:
            result.skipped_delete.append(change.path)
            continue
        target = _target(real_root, change.path)
        # 只有 modified/deleted 需要内容判等；base 条目可能是**未哈希**的懒拷贝条目，
        # 此时 `entry_matches_target` 退化为 (size, mtime_ns) 指纹判等。指纹也不一致
        # ⇒ 冲突（真实仓库同期被改），而不是静默用影子内容覆盖。
        old = base.files.get(change.path)
        real_hash = _hash(target) if change.kind != "added" else None
        if change.kind == "added":
            if target.exists():
                result.conflicts.append(change.path)
                continue
        elif change.kind == "modified":
            if old is None or not mf.entry_matches_target(old, target, digest=real_hash):
                result.conflicts.append(change.path)
                continue
        else:  # deleted
            if target.exists() and (
                old is None or not mf.entry_matches_target(old, target, digest=real_hash)
            ):
                result.conflicts.append(change.path)
                continue
        actionable.append(change)

    if result.conflicts:
        return result

    journal = worktree.parent / "journal"
    token = f"{int(time.time() * 1000)}-{os.getpid()}"
    stage_dir = journal / "stage" / token
    backup_dir = journal / "backup" / token

    staged: dict[str, Path] = {}
    modes: dict[str, int] = {}
    backups: dict[str, tuple[Path, bool]] = {}
    applied: list[tuple[str, str, bool]] = []  # (rel, kind, existed)

    def _mode_of(rel: str) -> int | None:
        """写入时要恢复的权限。

        * **已有文件（modified）**：用 base manifest 里记的**原始权限** —— 权限变化不在
          影子的 diff 面里（manifest 只比 hash），所以"影子里的当前 mode"可能已经被
          Agent 顺手 chmod 过；apply 的语义是"内容更新，元数据不动"。
        * **新增文件（added）**：用影子里的 mode —— 新建的可执行脚本应当保留 +x。
        """
        old = base.files.get(rel)
        if old is not None:
            return old.mode
        entry = current.files.get(rel)
        return entry.mode if entry is not None else None

    try:
        stage_dir.mkdir(parents=True, exist_ok=True)
        for change in actionable:
            if change.kind == "deleted":
                continue
            source = worktree / change.path
            if not source.is_file():
                raise OSError(f"shadow file disappeared: {change.path}")
            staged_path = stage_dir / change.path
            staged_path.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, staged_path)
            staged[change.path] = staged_path
            resolved = _mode_of(change.path)
            if resolved is not None:
                modes[change.path] = resolved

        backup_dir.mkdir(parents=True, exist_ok=True)
        for change in actionable:
            target = _target(real_root, change.path)
            if target.exists():
                backup = backup_dir / change.path
                backup.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(target, backup)
                backups[change.path] = (backup, True)
            else:
                backups[change.path] = (backup_dir / change.path, False)

        for change in actionable:
            target = _target(real_root, change.path)
            if change.kind == "deleted":
                target.unlink(missing_ok=True)
                applied.append((change.path, "deleted", True))
            else:
                # 流式：staged 内容本来就在磁盘上，没必要整块读进内存再整块写出。
                _atomic_write_from(target, staged[change.path], modes.get(change.path))
                applied.append((change.path, change.kind, change.kind == "modified"))
            result.applied.append(change.path)
    except Exception as exc:  # noqa: BLE001 — 任何失败都要回滚
        logger.error("shadow apply failed, rolling back: %s", exc)
        for rel, _kind, _existed in reversed(applied):
            try:
                backup, had_original = backups.get(rel, (backup_dir / rel, False))
                _restore(backup, _target(real_root, rel), existed=had_original)
            except Exception as rollback_exc:  # noqa: BLE001
                logger.error("shadow apply rollback failed for %s: %s", rel, rollback_exc)
                result.errors.append(f"rollback {rel}: {rollback_exc}")
        result.applied.clear()
        result.rolled_back = True
        result.errors.append(str(exc))
        return result
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)
        # 成功（或无需回滚）时删除备份；回滚失败时**保留**备份，便于人工恢复。
        # 静默删除会让“回滚也失败”变成真正不可恢复。
        if not result.errors:
            shutil.rmtree(backup_dir, ignore_errors=True)
        elif backup_dir.exists():
            result.rollback_backup_dir = str(backup_dir)
            logger.error("shadow apply rollback left backups at %s", backup_dir)

    # 更新 base：已应用的路径以影子当前内容为准；未应用的（跳过/冲突）保留旧 base。
    for rel in result.applied:
        entry = current.files.get(rel)
        if entry is None:
            base.files.pop(rel, None)
        else:
            base.files[rel] = entry
    mf.save_manifest(worktree.parent / "manifest.json", base)

    # B3：先导出影子侧的提交历史，**再**推进 base commit（推进后 base..HEAD 就空了）。
    _export_shadow_commits(worktree, journal, token, result)

    # 让影子回到“干净起点”：Agent 下一轮看到的 git status 只包含新的改动。
    # 只提交**已应用**的路径：把所有 tracked 变化一次提交会把 `allow_delete=false`
    # 拦下的删除也吃进 HEAD，下一轮 diff 的基准就与 manifest 不一致了。
    try:
        new_base = _base_commit(
            real_root, worktree, paths=[path for path, _kind, _existed in applied]
        )
        _update_meta_base(worktree.parent / "meta.json", new_base)
    except Exception as exc:  # noqa: BLE001 — apply 已成功；base commit 失败只影响下次 diff 的基线
        logger.warning("shadow apply: base commit refresh failed: %s", exc)

    return result


def _tracked_paths(real_root: Path) -> list[str]:
    from app.shadow.worktree import tracked_paths

    return tracked_paths(real_root)


def _export_shadow_commits(
    worktree: Path, journal: Path, token: str, result: ApplyResult
) -> None:
    """把影子里"base 之后"的提交导出成 patch 文件（B3）。

    为什么必须做：`apply` 只搬**文件内容**。Agent 在影子里 `git commit` 过的历史不会
    跟着来，而对象已经在用户仓库的 `.git` 里（影子共享对象库）—— 不导出的话，
    用户既拿不到提交信息，也不知道有多少提交被静默丢弃了。

    为什么是 patch 而不是直接迁移：迁移会移动真实仓库的 HEAD。默认路径不能替用户
    做这个决定，所以这里只导出，迁移由 `manager.migrate_commits` 显式触发。
    """
    from app.shadow.worktree import _git  # noqa: SLF001 — 同包内部复用受控 git 调用

    repo = worktree.parent / "meta.json"
    base_commit = ""
    try:
        import json

        raw = json.loads(repo.read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            base_commit = str(raw.get("base_commit") or "")
    except (OSError, ValueError):
        return
    if not base_commit:
        return
    count = _git(worktree, "rev-list", "--count", f"{base_commit}..HEAD", check=False)
    if count.returncode != 0:
        return
    try:
        ahead = int(count.stdout.decode("ascii", errors="replace").strip() or 0)
    except ValueError:
        return
    if ahead <= 0:
        return
    patch_dir = journal / "patch" / token
    try:
        proc = _git(
            worktree, "format-patch", "-q", f"{base_commit}..HEAD", "-o", str(patch_dir), check=False
        )
    except Exception as exc:  # noqa: BLE001 — 导出失败不该让已成功的 apply 变成失败
        logger.warning("shadow apply: export commits failed: %s", exc)
        return
    if proc.returncode != 0:
        logger.warning(
            "shadow apply: format-patch failed: %s",
            proc.stderr.decode("utf-8", errors="replace").strip(),
        )
        return
    result.shadow_commits = ahead
    result.patch_dir = str(patch_dir)
    result.commit_from = base_commit
    result.commit_to = _git(worktree, "rev-parse", "HEAD", check=False).stdout.decode(
        "ascii", errors="replace"
    ).strip()
    try:
        result.patch_files = sorted(item.name for item in patch_dir.iterdir() if item.is_file())
    except OSError:
        result.patch_files = []


def _update_meta_base(meta_path: Path, base_commit: str) -> None:
    import json

    try:
        raw = json.loads(meta_path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return
    if isinstance(raw, dict):
        raw["base_commit"] = base_commit
        raw["updated_at"] = time.time()
        tmp = meta_path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(raw, ensure_ascii=False, indent=2), encoding="utf-8")
        os.replace(tmp, meta_path)
