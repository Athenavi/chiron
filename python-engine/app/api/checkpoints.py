"""还原点：查询与回滚（内部端点，沿用 ``/v1/system/isolation`` 的凭据校验）。

## 为什么回滚放在引擎侧

回滚要动的是**用户磁盘上的工作区**：把一批文件改回快照里的内容、删掉快照之后
新增的文件、清掉因此变空的目录。这件事只有引擎能做对，因为：

* 快照的 CAS blob 存在引擎自己算出的 ``checkpoint_state_dir()`` 里；
* ``git_checkpoint.restore()`` 的两阶段落地（先全部取到临时目录，再逐个落地）
  是**唯一**被实测验证过的实现，网关侧另写一份必然与它行为不一致。

网关的职责只是鉴权与转发，前端只需要给一个 ``checkpoint_id``。

## 归属与路径都由可信调用方确定

请求体通常只有 ``checkpoint_id``（以及可选的路径子集与 ``allow_delete``）。
本地项目根从数据库取；client 项目的设备 Windows 路径不能直接在服务端使用，因此
网关在完成 tenant/user 归属校验后可传可信的 ``root``（实际服务端镜像）。该字段
只接受内部令牌调用，外部客户端不能借它指定任意写目录。

## ``allow_delete`` 默认 False

这是 ``git_checkpoint`` 的既有契约（D5：可配置，但默认禁止删除）。
"回滚"在用户心里的默认含义常常是"把改过的文件改回去"，而不是"删掉我之后新建
的文件"。默认不删、并在响应的 ``skipped_removed`` 里如实列出"这些没有删"，
比自作主张删掉更安全，也让用户能带着知情再点一次。
"""

from __future__ import annotations

import json
import logging
from collections.abc import Mapping
from pathlib import Path
from typing import Any, cast

from fastapi import APIRouter, HTTPException, Request
from pydantic import BaseModel, Field

from app.agent import checkpoint_hooks
from app.agent import checkpoint_maintenance as cm
from app.agent import checkpoint_service as cs
from app.agent import git_checkpoint as gc
from app.api.internal_auth import _verify_gateway_key

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/v1/checkpoints", tags=["checkpoints"])

#: ``paths`` 的上限。逐文件回滚是给人用的，上千条只可能是脚本出了错。
MAX_RESTORE_PATHS = 2000

#: 随 index 操作返回的补丁上限。超过时只回报大小、不下发内容 ——
#: 一个把整个仓库暂存进去的用户不该让响应变成几十 MB。
MAX_INDEX_PATCH_BYTES = 2 * 1024 * 1024


class IndexRequest(BaseModel):
    checkpoint_id: str = Field(..., min_length=1, max_length=64)
    root: str | None = Field(
        None,
        max_length=4096,
        description="可信网关为 client 项目传入的服务端镜像根；本地项目不要传",
    )
    mode: str = Field(..., description="stage = 同步到快照；reset = 丢弃暂存改动")
    paths: list[str] = Field(
        default_factory=list, description="要处理的路径（通常是回滚结果里的 index_stale）"
    )


class RestoreRequest(BaseModel):
    checkpoint_id: str = Field(..., min_length=1, max_length=64)
    root: str | None = Field(
        None,
        max_length=4096,
        description="可信网关为 client 项目传入的服务端镜像根；本地项目不要传",
    )
    allow_delete: bool = Field(
        False, description="是否删除快照之后新增的文件（默认否）"
    )
    paths: list[str] | None = Field(
        None, description="只回滚这些路径；None = 全部"
    )
    skip_backup: bool = Field(
        False,
        description="跳过回滚前自动备份；仅供网关撤回 client 镜像时使用",
    )


def _as_int(value: object) -> int:
    """把 DB 里取回的计数转成 int；``None``/不可解析按 0（不抛，DB 驱动可能是 Decimal/str）。"""
    try:
        return int(cast(Any, value))
    except (TypeError, ValueError):
        return 0


def _git_config(raw: object) -> dict[str, str]:
    """把库里的 ``git_config`` 规整成 ``{key: value}``。

    asyncpg 的 jsonb 一般已解码成 dict；老驱动/测试替身可能给字符串或 None。
    任何无法解析的形状都退回空字典 —— 回滚不该因为一项"记录配置"而失败，
    缺了它只是退回升级前的行为（按当前配置解释 EOL）。
    """
    if isinstance(raw, Mapping):
        return {str(k): str(v) for k, v in raw.items() if str(k) and v is not None}
    if isinstance(raw, (str, bytes)):
        try:
            parsed = json.loads(raw)
        except (TypeError, ValueError):
            return {}
        if isinstance(parsed, Mapping):
            return {str(k): str(v) for k, v in parsed.items() if str(k) and v is not None}
    return {}


def _fs_metadata_of(rows: list[dict[str, Any]]) -> list[gc.FsMetadata]:
    """把 ``checkpoint_fs_metadata`` 行还原成引擎类型；坏行跳过。

    ``ads_manifest`` 是 jsonb，按 ``::text`` 取回再解析；解析失败只丢这一项的流
    信息，文件内容与 mtime 仍然生效。
    """
    out: list[gc.FsMetadata] = []
    for row in rows:
        path = str(row.get("path") or "")
        if not path:
            continue
        ads: list[tuple[str, str, int]] = []
        raw_ads = row.get("ads_manifest")
        if isinstance(raw_ads, str) and raw_ads:
            try:
                parsed = json.loads(raw_ads)
            except ValueError:
                parsed = []
            if isinstance(parsed, list):
                for item in parsed:
                    if isinstance(item, dict) and item.get("name") and item.get("sha256"):
                        ads.append((
                            str(item["name"]),
                            str(item["sha256"]),
                            _as_int(item.get("size")),
                        ))
        out.append(gc.FsMetadata(
            path=path,
            kind=str(row.get("kind") or "file"),
            mode=_as_int(row.get("mode")),
            size=_as_int(row.get("size")),
            mtime_ns=None if row.get("mtime_ns") is None else _as_int(row.get("mtime_ns")),
            link_group=str(row.get("link_group") or ""),
            acl_sha256=str(row.get("acl_sha256") or ""),
            ads=tuple(ads),
        ))
    return out


def _split_paths(paths: list[str] | None) -> list[str] | None:
    if paths is None:
        return None
    if len(paths) > MAX_RESTORE_PATHS:
        raise HTTPException(
            status_code=400,
            detail=f"too many paths (max {MAX_RESTORE_PATHS})",
        )
    # 拒绝绝对路径与上跳：``restore`` 内部是 ``root / path``，绝对路径会让它写到
    # 工作区之外。这不是可以靠调用方自律的事。
    out: list[str] = []
    for raw in paths:
        p = raw.replace("\\", "/").strip()
        if not p or p.startswith("/") or (len(p) > 1 and p[1] == ":"):
            raise HTTPException(status_code=400, detail=f"invalid path: {raw}")
        if ".." in p.split("/"):
            raise HTTPException(status_code=400, detail=f"invalid path: {raw}")
        out.append(p)
    return out


@router.post("/restore")
async def restore_checkpoint(request: Request, body: RestoreRequest) -> dict[str, Any]:
    """把一个还原点重新应用到工作区。"""
    _verify_gateway_key(request)

    from app.db_client import get_db_client

    db = get_db_client()
    row = await db.fetch_one(
        """SELECT c.ref_name, c.tree_sha, c.commit_sha, c.session_id, c.state,
                  COALESCE(c.file_count, 0) AS file_count,
                  COALESCE(c.backend,'') AS backend,
                  COALESCE(c.repo_key,'') AS repo_key,
                  c.git_config,
                  c.workspace_id, w.root_path AS root_path,
                  COALESCE(s.trust_filters, false) AS trust_filters
             FROM project_checkpoints c
             JOIN session_map_workspaces w ON w.id = c.workspace_id
             LEFT JOIN project_checkpoint_settings s ON s.workspace_id = c.workspace_id
            WHERE c.id = $1""",
        [body.checkpoint_id],
    )
    if not row:
        raise HTTPException(status_code=404, detail="checkpoint not found")
    if str(row.get("state") or "ok") != "ok":
        # 状态不是 ok 的快照本身就没完整写出来，拿它回滚会得到半截工作区。
        raise HTTPException(
            status_code=409,
            detail=f"checkpoint state is {row.get('state')!r}, not 'ok'",
        )
    root_raw = str(body.root or row.get("root_path") or "").strip()
    if not root_raw:
        raise HTTPException(status_code=409, detail="workspace has no root path")
    root = Path(root_raw)
    if body.root is not None and not root.is_absolute():
        raise HTTPException(status_code=400, detail="trusted root must be absolute")
    if not root.is_dir():
        raise HTTPException(status_code=409, detail="workspace root no longer exists")

    tree = str(row.get("tree_sha") or "")
    if not tree:
        raise HTTPException(status_code=409, detail="checkpoint has no tree")

    manifest = await db.fetch_all(
        "SELECT path, sha256 FROM checkpoint_untracked WHERE checkpoint_id = $1",
        [body.checkpoint_id],
    ) or []
    untracked = {
        str(r.get("path") or ""): str(r.get("sha256") or "") for r in manifest
    }
    untracked.pop("", None)

    raw_rows = await db.fetch_all(
        "SELECT path, sha256, mode FROM checkpoint_raw_files WHERE checkpoint_id = $1",
        [body.checkpoint_id],
    ) or []
    raw_files = {
        str(r.get("path") or ""): str(r.get("sha256") or "")
        for r in raw_rows
    }
    raw_files.pop("", None)
    raw_modes = {
        str(r.get("path") or ""): str(r.get("mode") or "100644")
        for r in raw_rows
        if str(r.get("path") or "")
    }

    # 文件系统元数据（空目录/mtime/硬链接/ADS）。表在迁移 0022 才出现；
    # 老库/测试替身读不到时按"没有元数据"处理，不能让整个回滚 500。
    try:
        fs_rows = await db.fetch_all(
            """SELECT path, kind, COALESCE(mode,0) AS mode, COALESCE(size,0) AS size,
                      mtime_ns, COALESCE(link_group,'') AS link_group,
                      COALESCE(acl_sha256,'') AS acl_sha256,
                      COALESCE(ads_manifest,'[]'::jsonb)::text AS ads_manifest
                 FROM checkpoint_fs_metadata
                WHERE checkpoint_id = $1""",
            [body.checkpoint_id],
        ) or []
    except Exception as exc:  # noqa: BLE001 — 元数据是增强项
        logger.warning("checkpoint fs metadata unavailable id=%s: %s", body.checkpoint_id, exc)
        fs_rows = []
    fs_metadata = _fs_metadata_of(fs_rows)

    state_dir = checkpoint_hooks.checkpoint_state_dir()
    session_id = str(row.get("session_id") or "")
    index_file = state_dir / f"snap-{session_id}.idx"
    backend = str(row.get("backend") or "")
    stored_repo_key = str(row.get("repo_key") or "")

    restore_paths = _split_paths(body.paths)
    shadow = cs.shadow_git_dir(root, state_dir)
    # 回滚意图：写在动手之前。它唯一的用途场景是**进程被杀/断电**——那种情况下
    # `finally` 不会执行，记录留在磁盘上，下次启动 `pending_restore_intent()` 就能
    # 发现"上次回滚没走完"，提示用户核对工作区（可能一半旧一半新）。
    # 正常返回与可捕获异常都会走到 `finally`，那时回滚已有结论，记录该清掉。
    cs.begin_restore_intent(
        state_dir,
        checkpoint_id=str(body.checkpoint_id),
        root=root,
    )
    try:
        try:
            gc.resolve_layout(root)
            current_is_git = True
            plain = False
        except gc.GitError:
            current_is_git = False
            # 只有确实创建过影子仓库的普通目录才能走 CAS 恢复；真实 Git 仓库
            # 若因 git 缺失/损坏而解析失败，绝不能退化成"只恢复未跟踪文件"。
            if not (shadow / "HEAD").exists():
                raise
            plain = True

        # 创建时的后端优先：普通目录后来 `git init` 之后，旧快照仍在影子仓库里，
        # 不能因为现在有 `.git` 就跑去新仓库找 tree。
        if backend == "plain":
            # 普通目录的恢复完全由 DB 清单 + 全局 CAS 承载，不依赖影子仓库的
            # commit/ref：项目目录被移动后仍能恢复（影子 ref 只是预览/审计锚点）。
            plain = True
        elif backend == "git":
            if not current_is_git:
                raise HTTPException(
                    status_code=409,
                    detail="checkpoint repository not found: checkpoint was created in a git repo "
                           "but this directory is no longer one",
                )
            plain = False
            cur_backend, cur_key = cs._repo_identity(
                root, plain=False, state_dir=state_dir, index_file=index_file
            )
            if stored_repo_key and cur_key and stored_repo_key != cur_key:
                raise HTTPException(
                    status_code=409,
                    detail="checkpoint belongs to a different repository (project was moved or re-initialized)",
                )
        else:
            # 旧数据没有 backend：git 优先；若 commit 在新仓库里不存在（普通目录
            # 后来 git init 的老快照），再退回影子仓库。
            plain = not current_is_git
            commit_sha = str(row.get("commit_sha") or "")
            if not plain and commit_sha:
                exists = gc._run_git(
                    root, "rev-parse", "--verify", "--quiet", f"{commit_sha}^{{commit}}"
                )
                if exists.returncode != 0 and (shadow / "HEAD").exists():
                    shadow_exists = gc._run_git(
                        shadow, "rev-parse", "--verify", "--quiet", f"{commit_sha}^{{commit}}"
                    )
                    if shadow_exists.returncode == 0:
                        plain = True

        # 回滚前自动留一个“回滚前”还原点：误点回滚后仍能从这里回来。
        # 只对**整点回滚**做（paths/allow_delete 的后续动作不重复建点，避免噪音）。
        pre_restore: dict[str, Any] | None = None
        if session_id and body.paths is None and not body.allow_delete and not body.skip_backup:
            try:
                pre_seq = checkpoint_hooks._next_seq(root, session_id)
                pre_rec = cs.attempt_checkpoint(
                    root,
                    session_id=session_id,
                    seq=pre_seq,
                    kind="pre_restore",
                    state_dir=state_dir,
                )
                if pre_rec is not None and pre_rec.succeeded:
                    # 尽力上报；网关不可用时回滚仍继续（fail-open）。
                    reported = await checkpoint_hooks.report_checkpoint(
                        pre_rec, session_id=session_id
                    )
                    if reported:
                        pre_restore = {
                            "session_id": session_id,
                            "seq": pre_rec.seq,
                            "kind": pre_rec.kind,
                            "repo_key": pre_rec.repo_key,
                            "commit_sha": pre_rec.commit_sha,
                        }
            except Exception as exc:  # noqa: BLE001 — 备份失败不能阻断回滚
                logger.warning("pre-restore checkpoint failed id=%s: %s", body.checkpoint_id, exc)

        # 暂存区在回滚后不会自动更新；记录受影响的暂存路径，前端据此警告。
        staged_before: set[str] = set()
        if not plain:
            try:
                staged_before = set(gc.staged_paths(root))
            except Exception:  # noqa: BLE001
                staged_before = set()

        if plain:
            # 普通目录的**整个快照**就是这份清单（没有 git 树）。清单短于建点时
            # 上报的文件数，说明 `checkpoint_untracked` 没落全（上报被截断/写库失败）。
            # 此时恢复只会写出其中一部分，却仍然返回 ``ok=True`` —— 用户看到"回滚成功"
            # 而工作区只回来一半。宁可明确失败，也不假成功。
            expected = _as_int(row.get("file_count"))
            if expected > len(untracked):
                raise HTTPException(
                    status_code=409,
                    detail=(
                        f"checkpoint file manifest is incomplete: "
                        f"{len(untracked)} of {expected} files known; "
                        "refusing to restore a partial snapshot"
                    ),
                )
            result = cs.restore_plain_directory(
                root,
                manifest=untracked,
                store_root=state_dir / "untracked",
                paths=restore_paths,
                allow_delete=body.allow_delete,
                fs_metadata=fs_metadata,
                precheck=True,
            )
        else:
            tree_paths, non_regular = gc._tree_entries(root, tree)
            target = gc.Snapshot(
                tree=tree,
                untracked=untracked,
                tree_paths=frozenset(tree_paths),
                non_regular=frozenset(non_regular),
                raw=raw_files,
                raw_modes=raw_modes,
                git_config=_git_config(row.get("git_config")),
            )
            result = gc.restore(
                root,
                target=target,
                store_root=state_dir / "untracked",
                paths=restore_paths,
                allow_delete=body.allow_delete,
                trust_filters=bool(row.get("trust_filters")),
                index_file=index_file,
                fs_metadata=fs_metadata,
                precheck=True,
            )
    except gc.GitError as exc:
        logger.warning("checkpoint restore failed id=%s: %s", body.checkpoint_id, exc)
        raise HTTPException(status_code=409, detail=str(exc)) from exc
    except OSError as exc:
        logger.warning("checkpoint restore io failed id=%s: %s", body.checkpoint_id, exc)
        raise HTTPException(status_code=409, detail=str(exc)) from exc
    finally:
        # 走到这里说明回滚已有结论（成功或可捕获的失败），记录该清掉。
        # 只有进程被杀/断电这类 `finally` 不执行的情况才会留下记录——那正是
        # 启动时 `pending_restore_intent()` 要发现的东西。
        cs.finish_restore_intent(state_dir)

    # 记账：回滚成功才记 ``applied_at``，让时间线能标出"这个点被用过"。
    # 失败**不记** —— 记了会让用户以为它已经生效。
    if result.ok:
        try:
            await db.execute(
                "UPDATE project_checkpoints SET applied_at = NOW() WHERE id = $1",
                [body.checkpoint_id],
            )
        except Exception as exc:  # noqa: BLE001 — 记账失败不该让回滚看起来失败
            logger.warning("checkpoint applied_at update failed id=%s: %s",
                           body.checkpoint_id, exc)

    affected = set(result.written) | set(result.added) | set(result.deleted)
    index_stale = sorted(staged_before & affected)

    # 影子基线失效（P2/C3）：`gc.restore()` 只写工作区、**不动 HEAD**，而影子的漂移
    # 检测看的是 HEAD/branch —— 于是回滚之后影子检测不到任何变化，用户点「应用」只会
    # 看到一堆"文件冲突"。这里显式标记，让 status 能直说原因、apply 能给出重建/丢弃。
    shadow_stale: dict[str, Any] | None = None
    if result.ok and affected:
        try:
            from app.shadow import manager as shadow_manager

            workspace = str(row.get("workspace_id") or "")
            if workspace and shadow_manager.mark_stale(
                workspace, "checkpoint_restore", sorted(affected)
            ):
                shadow_stale = {
                    "project_id": workspace,
                    "reason": "checkpoint_restore",
                    "affected": len(affected),
                }
        except Exception as exc:  # noqa: BLE001 — 标记失败不该让回滚看起来失败
            logger.warning("shadow stale mark failed workspace=%s: %s",
                           row.get("workspace_id"), exc)

    return {
        "ok": result.ok,
        "written": list(result.written),
        "added": list(result.added),
        "deleted": list(result.deleted),
        "pruned_dirs": list(result.pruned_dirs),
        "failed": [{"path": p, "error": e} for p, e in result.failed],
        "skipped_removed": list(result.skipped_removed),
        "protected_removed": list(result.protected_removed),
        "sparse_skipped": list(result.sparse_skipped),
        # 项目未信任的自定义 filter 被中和（不执行仓库里的脚本）；文件仍按 blob 落盘。
        "filters_neutralized": list(result.filters_neutralized),
        # 快照里的空目录（git 不跟踪）与元数据恢复情况。
        "metadata_dirs": list(result.metadata_dirs),
        "metadata_failed": [{"path": p, "error": e} for p, e in result.metadata_failed],
        # 本机没有、通过 git lfs fetch 懒加载后恢复成功的路径。
        "lfs_fetched": list(result.lfs_fetched),
        "unsupported": list(result.unsupported),
        # 回滚不会更新 .git/index：这些路径回滚前有暂存改动，之后直接提交会
        # 提交回滚前的旧内容。前端必须显示出来，而不是让用户误以为工作区=暂存区。
        "index_stale": index_stale,
        # 回滚前自动创建的还原点（整点回滚时）。客户端项目回写失败时，网关
        # 用它把服务端镜像恢复到回滚前，避免"失败的回滚"在下次同步时才生效。
        "pre_restore": pre_restore,
        # 该项目若开着影子，回滚已让它的基线失效（非空时前端要提示"重建/丢弃影子"）。
        "shadow_stale": shadow_stale,
        # 逐路径冲突预检：回滚**会覆盖哪些用户手改**。非空时前端必须先弹确认，
        # 而不是等用户发现自己的改动没了才追问。
        "conflicts": [
            {"path": v.path, "kind": v.kind, "risky": v.risky, "detail": v.detail}
            for v in result.verdicts
        ],
        "conflict_coverage": result.coverage,
        "has_conflicts": result.has_conflicts,
    }


@router.post("/index")
async def checkpoint_index(request: Request, body: IndexRequest) -> dict[str, Any]:
    """把回滚后"过期"的暂存区同步到工作区（``stage``）或退回 HEAD（``reset``）。

    回滚只写工作区、不动 ``.git/index``。被覆盖的路径如果本来有暂存改动，用户之后
    直接 ``git commit`` 会提交**回滚前**的内容。这里按用户选择修正索引，并在改动前
    把旧暂存内容导出成补丁 —— 反悔时能 ``git apply --cached`` 装回去。
    """
    _verify_gateway_key(request)

    mode = (body.mode or "").strip().lower()
    if mode not in ("stage", "reset"):
        raise HTTPException(status_code=400, detail="mode must be 'stage' or 'reset'")
    paths = _split_paths(body.paths)
    if not paths:
        raise HTTPException(status_code=400, detail="paths is required")

    from app.db_client import get_db_client

    row = await get_db_client().fetch_one(
        """SELECT COALESCE(c.backend,'') AS backend,
                  COALESCE(c.workspace_id,'') AS workspace_id,
                  w.root_path AS root_path
             FROM project_checkpoints c
             JOIN session_map_workspaces w ON w.id = c.workspace_id
            WHERE c.id = $1""",
        [body.checkpoint_id],
    )
    if not row:
        raise HTTPException(status_code=404, detail="checkpoint not found")
    if str(row.get("backend") or "") == "plain":
        raise HTTPException(
            status_code=409,
            detail="plain checkpoint: the project has no git index to update",
        )

    root_raw = str(body.root or row.get("root_path") or "").strip()
    if not root_raw:
        raise HTTPException(status_code=409, detail="workspace has no root path")
    root = Path(root_raw)
    if body.root is not None and not root.is_absolute():
        raise HTTPException(status_code=400, detail="trusted root must be absolute")
    if not root.is_dir():
        raise HTTPException(status_code=409, detail="workspace root no longer exists")

    try:
        gc.resolve_layout(root)
    except gc.GitError as exc:
        raise HTTPException(status_code=409, detail=str(exc)) from exc

    try:
        # 先备份再改：补丁生成失败时**不动**索引（否则用户丢了暂存内容又没有备份）。
        patch = gc.index_patch(root, paths)
        truncated = len(patch) > MAX_INDEX_PATCH_BYTES
        # 无论大小都落盘：超过内联上限时前端仍能凭 patch_sha 下载。
        patch_sha = cm.put_patch(
            checkpoint_hooks.checkpoint_state_dir() / "patches",
            body.checkpoint_id,
            patch,
        )
        done, failed = gc.apply_index_action(root, mode=mode, paths=paths)
    except gc.GitError as exc:
        logger.warning("checkpoint index failed id=%s: %s", body.checkpoint_id, exc)
        raise HTTPException(status_code=409, detail=str(exc)) from exc

    return {
        "ok": not failed,
        "mode": mode,
        "done": done,
        "failed": [{"path": p, "error": e} for p, e in failed],
        "patch_bytes": len(patch),
        # 超限时不下发内容，只告诉用户补丁多大；前端据此提示"补丁过大，未下载"。
        "patch_truncated": truncated,
        # 服务端留存的摘要：内联内容超限时用它走 /patch 端点下载。
        "patch_sha": patch_sha,
        "patch_text": "" if truncated else patch.decode("utf-8", errors="replace"),
    }


class PatchRequest(BaseModel):
    checkpoint_id: str = Field(..., min_length=1, max_length=64)
    sha: str = Field(..., min_length=64, max_length=64)


@router.post("/patch")
async def checkpoint_patch(request: Request, body: PatchRequest) -> dict[str, Any]:
    """取回改索引前导出的暂存补丁（按 checkpoint 归属校验后由网关调用）。"""
    _verify_gateway_key(request)
    data = cm.get_patch(
        checkpoint_hooks.checkpoint_state_dir() / "patches",
        body.checkpoint_id,
        body.sha,
    )
    if data is None:
        raise HTTPException(status_code=404, detail="patch not found")
    return {
        "sha": body.sha.lower(),
        "bytes": len(data),
        "text": data.decode("utf-8", errors="replace"),
    }
