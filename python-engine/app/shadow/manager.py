"""影子工作区生命周期：创建、状态、应用、丢弃、重建。

一个项目一份影子（``shadows/{project_id}``），跨会话复用。并发由项目级
``asyncio.Lock`` 串行化：同一时刻只允许一个 Agent 回合/一次 apply 操作。
"""

from __future__ import annotations

import asyncio
import json
import logging
import os
import shutil
import subprocess
import time
from pathlib import Path
from typing import Any

from app.isolation_policy import CredentialPolicy, is_secret_path
from app.shadow import lazy, paths
from app.shadow import manifest as mf
from app.shadow import worktree as wt
from app.shadow.apply import apply_changes
from app.shadow.paths import (
    project_shadow_dir,
    shadow_manifest_path,
    shadow_meta_path,
    shadow_root,
    shadow_worktree,
)

logger = logging.getLogger(__name__)

_locks: dict[str, asyncio.Lock] = {}
#: 正在使用影子的回合计数。apply/discard/rebuild 必须等所有回合退出，
#: 否则会删掉 Agent 正在写的目录。进程内即可：桌面端单引擎进程。
_active_turns: dict[str, int] = {}
#: 项目 → 占用它的会话 id。**回合级互斥**，不是文件级。
#:
#: 为什么需要：`write_claim` 只裁决"单个文件写"，管不住"两个会话同时在同一目录里
#: 跑 shell / 装依赖 / 跑测试"。此前 busy 只挡 apply/discard/rebuild，于是两个顶层
#: 回合可以同时往同一个影子里写 —— 一个在 apply、另一个还在写，或者两边各跑一次
#: `npm install` 把缓存搅坏。这里把"一个项目同一时刻只有一个会话在写"变成硬约束。
_turn_owner: dict[str, str] = {}


def claim_turn(project_id: str, session_id: str) -> str | None:
    """占用项目影子；成功返回 ``None``，被别的会话占着返回错误文本（fail-closed）。

    同一会话重复占用是幂等的（同一会话连发两轮不该互相阻塞）。
    """
    if not project_id:
        return None
    owner = _turn_owner.get(project_id)
    if owner and session_id and owner != session_id:
        return (
            "shadow_busy: this project's shadow workspace is in use by another session "
            f"({owner}). 影子同一时刻只允许一个会话写入 —— 请等那一轮结束，"
            "或在该会话里 apply/discard 之后再试"
        )
    _turn_owner[project_id] = session_id or owner or ""
    # 记住"最近用过这个影子的会话"：apply 的 `pre_apply` 还原点要落到这个会话的时间线上，
    # 否则用户点「应用」之后会在时间线里找不到那个还原点（它属于谁？）。
    if session_id:
        meta = load_meta(project_id)
        if meta and meta.get("last_session") != session_id:
            meta["last_session"] = session_id
            _save_meta(project_id, meta)
    mark_turn_active(project_id)
    return None


def release_turn(project_id: str, session_id: str) -> None:
    """释放占用：只清理属于自己的那把锁。

    * 没占过（例如 claim 被别的会话挡下、或本回合不是影子模式）⇒ **不动计数**，
      否则会把别人的回合计数减掉，`busy` 就提前消失了；
    * 占着的是别的会话 ⇒ 同样不动 —— 释放不是"抢锁"。
    """
    if not project_id:
        return
    owner = _turn_owner.get(project_id)
    if owner is None:
        return
    if session_id and owner and owner != session_id:
        return
    _turn_owner.pop(project_id, None)
    mark_turn_inactive(project_id)


def shadow_unsupported_reason() -> str:
    """影子只在**本地单引擎进程**里有语义；不满足时返回原因（fail-closed）。

    为什么引擎侧也要判一遍：`workspace_mode` 是**全局设置**，Go 那边只对设备项目
    （`smProviderClient`）禁用了影子。团队/远程模式的服务端项目仍会走影子，而
    `SANDBOX_ROOT` 在多副本下"可能共享、也可能不共享"——影子目录不在共享卷上时，
    同一项目的不同回合落到不同副本就互相看不见，表现是"改动时有时无"。

    判据刻意保守（宁可拒绝）：

    * `ENGINE_REPLICA=true`（引擎池的额外副本）⇒ 直接拒绝；
    * 影子目录必须落在 `SANDBOX_ROOT` 之内（构造上成立，这里作为不变量校验）。

    Go 侧"团队模式整体禁用"仍是最终开关，这里挡住的是"配置漏了也不至于错得没边"。
    """
    try:
        from app.config import settings

        replica = bool(getattr(settings, "engine_replica", False))
    except Exception:  # noqa: BLE001 — 配置读不到时不额外拦
        replica = False
    if replica:
        return (
            "shadow mode is not available on a pooled engine replica "
            "(ENGINE_REPLICA=true): replicas may not share SANDBOX_ROOT, so the same "
            "project's shadow can be invisible to another replica. "
            "请把工作区模式切回 none"
        )
    return ""


def turn_owner(project_id: str) -> str:
    return _turn_owner.get(project_id, "")


def mark_stale(project_id: str, reason: str, paths: list[str] | None = None) -> bool:
    """把影子标记为"基线已失效"（P2/C3）。

    触发点：检查点回滚（`restore` 只写工作区、不动 HEAD，`repo_drift` 抓不到）、
    检查点索引重建、以及用户手工改真实项目后我们检测到基线不可达。

    为什么必须显式标记而不是靠冲突数量：`apply` 在失配时只会报告"N 个文件冲突"，
    用户看到的是症状，不是原因（"你刚回滚了检查点"）。标记后 `status` 能直说原因，
    `apply` 也能直接给出"重建/丢弃"两个动作。
    """
    meta = load_meta(project_id)
    if not meta:
        return False
    meta["stale"] = {
        "reason": reason,
        "at": time.time(),
        "paths": [str(item) for item in (paths or [])][:50],
    }
    _save_meta(project_id, meta)
    logger.info("shadow marked stale project=%s reason=%s", project_id, reason)
    return True


def clear_stale(project_id: str) -> None:
    """基线重建/丢弃后清掉 stale 标记（幂等）。"""
    meta = load_meta(project_id)
    if meta and meta.pop("stale", None) is not None:
        _save_meta(project_id, meta)


def materialize_all(real_root: Path, project_id: str) -> dict[str, Any]:
    """把懒拷贝的影子**物化全部**（tracked 文件落到影子目录），模式转 full。

    为什么必须有这个动作：懒模式下 `shell`/`git` 看不到未物化文件，跑构建会得到
    "文件不存在"的假失败。用户需要一条明确的出口 —— 物化一次（6–9 s，本仓库实测），
    之后与完整模式完全一致。
    """
    meta = load_meta(project_id)
    if not meta:
        return {"ok": False, "error": "shadow_not_ready"}
    if not lazy.is_lazy(meta):
        return {"ok": True, "materialized": 0, "mode": lazy.MODE_FULL, "already_full": True}
    worktree = _worktree_of(project_id, meta)
    if not worktree.is_dir():
        return {"ok": False, "error": "shadow_not_ready"}
    if turn_active(project_id):
        return {"ok": False, "error": "shadow_busy"}
    entries: dict[str, mf.FileEntry] = {}
    base = mf.load_manifest(shadow_manifest_path(project_id))
    entries.update(base.files)
    copied, skipped = wt._copy_tracked(
        Path(real_root),
        worktree,
        credential_policy=CredentialPolicy(str(meta.get("credential_policy") or "standard")),
        entries=entries,
    )
    # 复制时字节已经流过一遍，顺手拿到的 sha256 必须落盘：否则懒模式留下的
    # "未哈希"基线在转 full 后会让 `diff()` 把每个文件都报成 modified。
    # 同时剔掉影子里没有落地的条目（符号链接 / 不可读文件 / 已被删除）：full 模式
    # 没有 fallback，留着它们会永久显示成"已删除"。
    entries = {rel: entry for rel, entry in entries.items() if (worktree / rel).is_file()}
    mf.save_manifest(shadow_manifest_path(project_id), mf.Manifest(files=entries))
    meta["mode"] = lazy.MODE_FULL
    meta["materialized_at"] = time.time()
    _save_meta(project_id, meta)
    # 懒影子物化后磁盘上才有完整 tracked 文件；此前 maybe_schedule 因 lazy 跳过，
    # 这里转 full 后立刻补排一次索引。
    _xerj_schedule(worktree)
    return {
        "ok": True,
        "materialized": copied,
        "skipped": skipped,
        "mode": lazy.MODE_FULL,
    }


# ── 容量：预估、配额、GC（B2）─────────────────────────────────────────────

#: 上次清扫时间（进程内）。清扫要 walk 所有影子目录，不能每个回合都做。
_last_sweep: float = 0.0
_SWEEP_INTERVAL_SECONDS = 3600.0

#: 单文件 diff 的上限。超过就不展开 unified diff。
#:
#: 三个理由，都不是审美问题：
#: 1. 内存 —— 展开需要**同时**持有 base 与当前两份完整文本（外加 difflib 的行列表），
#:    一个 200 MB 的构建产物就能把引擎进程打满；
#: 2. CPU —— ``difflib`` 是纯 Python，大文件上是秒级到分钟级，而这是同步调用
#:    （``asyncio.to_thread`` 只挪了线程，仍占着一个工作线程）；
#: 3. 界面 —— 几 MB 的文本塞进 ``<pre>`` 只会卡住渲染，没人会读。
#:
#: 2 MB 足够覆盖正常源码；再大的文件本来也不该靠 unified diff 来审阅。
MAX_DIFF_BYTES = 2 * 1024 * 1024


def _settings_int(name: str, fallback: int) -> int:
    try:
        from app.config import settings

        value = getattr(settings, name, fallback)
        return int(value)
    except Exception:  # noqa: BLE001 — 配置读不到时用默认值，不让配额组件阻断创建
        return fallback


def quota_bytes() -> int:
    return max(0, _settings_int("shadow_quota_mb", 5120)) * 1024 * 1024


def global_quota_bytes() -> int:
    return max(0, _settings_int("shadow_global_quota_mb", 20480)) * 1024 * 1024


def ttl_seconds() -> float:
    return max(0, _settings_int("shadow_ttl_days", 14)) * 86400.0


def dir_bytes(path: Path) -> int:
    """目录占用（**不跟随符号链接**，跳过影子自己的 journal）。"""
    total = 0
    for dirpath, dirnames, filenames in os.walk(path):
        dirnames[:] = [name for name in dirnames if name not in {".git"}]
        for name in filenames:
            try:
                total += (Path(dirpath) / name).lstat().st_size
            except OSError:
                continue
    return total


def estimate_breakdown(
    real_root: Path, *, tracked_content: bool = True
) -> tuple[int, int]:
    """创建前的体积预估，返回 ``(会落盘的字节, 体积超限被排除的字节)``。

    为什么不用扫盘：实测影子内容 ≈ tracked 字节 × 1.01，而 `git ls-tree -r -l` 由 git
    直接给出 blob 尺寸（0.2 秒），比遍历整个项目快两个数量级。

    ``tracked_content=False`` 给**懒拷贝**用：懒模式不复制 tracked 内容，按它估配额
    会高估两个数量级，而且 `git ls-tree -r -l` 在 2410 文件上实测 ~0.47s —— 正好把
    "创建 ≤1s" 吃掉。此时只统计真正会落盘的 untracked 字节。

    **排除口径必须与复制一致**：判定统一走 ``wt.oversize_reason``，它就是
    `_copy_untracked` / `_copy_ignored_configs` 用的那个函数。此前这里只过滤噪声目录
    与配置名，没过滤体积 —— 一个 100 MB 的 untracked 文件（复制时必然跳过）让懒模式
    估算虚高到 100 MB（真实落盘 0.1 MB），直接撞上配额或剩余空间闸门，用户看到
    "空间不足"，而那个文件根本不会进影子。

    第二个返回值就是这些被排除的字节：配额放得进、但有文件进不来时，调用方可以据此
    告诉用户"**有 N MB 因体积超限不会复制**"，而不是让影子悄悄缺文件。
    """
    total = 0
    excluded = 0
    if tracked_content:
        try:
            proc = wt._git(real_root, "ls-tree", "-r", "-l", "HEAD", check=False)  # noqa: SLF001
            if proc.returncode == 0:
                for line in proc.stdout.decode("utf-8", errors="replace").splitlines():
                    parts = line.split("\t", 1)
                    if len(parts) != 2:
                        continue
                    fields = parts[0].split()
                    if len(fields) >= 4 and fields[3].isdigit():
                        size = int(fields[3])
                        # 与 `_copy_tracked` 同一判定：tracked 的单文件上限同样生效。
                        # 口径不一致的后果实测过 —— 一个 128 MB 的 tracked 文件在这里
                        # 被计入配额，创建在**复制之前**就以 "quota exceeded" 失败，
                        # 用户拿到的信息是"空间不足"，而真正的原因是单个文件过大。
                        if wt.oversize_reason(parts[1], size, tracked=True) is not None:
                            excluded += size
                            continue
                        total += size
        except Exception as exc:  # noqa: BLE001 — 预估失败不阻断创建（退化成"只查剩余空间"）
            logger.warning("shadow estimate failed: %s", exc)
    try:
        for rel in wt.untracked_paths(real_root):
            if mf.is_noise(rel):
                continue
            try:
                size = (real_root / rel).stat().st_size
            except OSError:
                continue
            # 与复制同一判定：会被跳过的字节不算进配额估算。
            if wt.oversize_reason(rel, size) is not None:
                excluded += size
                continue
            total += size
    except Exception:  # noqa: BLE001
        pass
    return total, excluded


def estimate_bytes(real_root: Path, *, tracked_content: bool = True) -> int:
    """创建前会落盘的字节数（不含因体积超限被跳过的部分）。"""
    return estimate_breakdown(real_root, tracked_content=tracked_content)[0]


def check_create_space(
    real_root: Path, project_id: str, *, lazy: bool | None = None
) -> str | None:
    """创建前的硬校验；返回错误文本（`None` = 通过）。

    三道：① 单项目配额 ② 全局配额（先清 TTL 过期项）③ 剩余磁盘空间。
    数字都写进错误文本 —— "空间不足"这种话对用户没有可操作性。

    ``lazy`` 为 ``None`` 时按当前配置判断（`CHIRON_SHADOW_LAZY`）：懒模式不复制
    tracked 内容，配额估算也只算会落盘的 untracked 字节。
    """
    if lazy is None:
        lazy = lazy_enabled()
    estimate, excluded = estimate_breakdown(real_root, tracked_content=not lazy)
    quota = quota_bytes()
    if quota and estimate > quota:
        # 提到被排除的字节：配额放不下的判定基于"真正会落盘的",如果用户以为是大文件
        # 撑爆了配额，这句话能立刻纠正方向。
        extra = (
            f" ({excluded / 1024 / 1024:.0f} MB more was excluded: individual files over "
            f"the copy limit are skipped, not copied)"
            if excluded
            else ""
        )
        return (
            f"shadow quota exceeded: this project needs about "
            f"{estimate / 1024 / 1024:.0f} MB but the per-project quota is "
            f"{quota / 1024 / 1024:.0f} MB (see settings.shadow_quota_mb){extra}"
        )

    sweep_shadows()  # 先回收过期/超额的影子，再判断全局配额
    used = sum(dir_bytes(project_shadow_dir(pid)) for pid in _known_projects() if pid != project_id)
    global_quota = global_quota_bytes()
    if global_quota and used + estimate > global_quota:
        return (
            f"shadow global quota exceeded: shadows already use "
            f"{used / 1024 / 1024:.0f} MB of {global_quota / 1024 / 1024:.0f} MB "
            f"(settings.shadow_global_quota_mb). 清理旧项目影子后再试"
        )

    try:
        free = shutil.disk_usage(shadow_root()).free
    except OSError:
        return None
    need = 2 * estimate + _settings_int("shadow_min_free_mb", 2048) * 1024 * 1024
    if free < need:
        return (
            f"not enough disk space for a shadow: need about "
            f"{need / 1024 / 1024:.0f} MB free, only {free / 1024 / 1024:.0f} MB available "
            f"on the shadow volume ({shadow_root()})"
        )
    return None


def _known_projects() -> list[str]:
    root = shadow_root()
    try:
        return [item.name for item in root.iterdir() if item.is_dir()]
    except OSError:
        return []


def sweep_shadows(now: float | None = None) -> dict[str, Any]:
    """GC：清 TTL 过期与超额影子；返回 `{removed: [...], freed_bytes, reasons}`。

    只删**没有回合在跑、没有待应用改动**的影子：有改动的影子是用户的劳动成果，
    TTL 再久也不能自动删（那是数据丢失，不是清理）。
    """
    global _last_sweep
    current = time.time() if now is None else now
    _last_sweep = current
    ttl = ttl_seconds()
    removed: list[dict[str, Any]] = []
    freed = 0
    for pid in _known_projects():
        meta = load_meta(pid)
        if not meta:
            continue
        state = str(meta.get("state") or "")
        if state == "creating" or turn_active(pid):
            continue
        updated = float(meta.get("updated_at") or meta.get("created_at") or 0)
        if ttl and current - updated > ttl:
            size = dir_bytes(project_shadow_dir(pid))
            worktree = _worktree_of(pid, meta)
            real = Path(str(meta.get("real_root") or ""))
            try:
                wt.remove_worktree(real if real.is_dir() else None, worktree)
            except Exception as exc:  # noqa: BLE001 — 清理失败不该让 GC 中断其余项
                logger.warning("shadow gc remove failed %s: %s", pid, exc)
                continue
            _xerj_forget_root(worktree)
            shutil.rmtree(project_shadow_dir(pid), ignore_errors=True)
            removed.append({"project_id": pid, "reason": "ttl", "bytes": size})
            freed += size
    return {"removed": removed, "freed_bytes": freed, "at": current}


def maybe_sweep() -> None:
    """节气阀：保证每小时内最多扫一次（清扫要 walk 所有影子）。"""
    if time.time() - _last_sweep < _SWEEP_INTERVAL_SECONDS:
        return
    try:
        sweep_shadows()
    except Exception as exc:  # noqa: BLE001 — GC 失败不影响创建
        logger.warning("shadow sweep failed: %s", exc)


def usage(project_id: str) -> dict[str, Any]:
    meta = load_meta(project_id)
    size = dir_bytes(project_shadow_dir(project_id)) if meta else 0
    quota = quota_bytes()
    return {
        "size_bytes": size,
        "quota_bytes": quota,
        "over_quota": bool(quota) and size > quota,
    }


def list_shadows() -> dict[str, Any]:
    """列出当前影子根下的所有影子（设置页「影子管理」的数据源）。

    为什么需要它：TTL/配额是"事后清理"，用户还需要"事前看得见"——哪个项目占了多少、
    多久没动过、有没有待应用改动。没有这层，配额只会变成一条突然出现的错误。
    """
    items: list[dict[str, Any]] = []
    root = shadow_root()
    for pid in _known_projects():
        meta = load_meta(pid)
        if not meta:
            continue
        worktree = _worktree_of(pid, meta)
        updated = float(meta.get("updated_at") or meta.get("created_at") or 0)
        change_count = 0
        try:
            base = mf.load_manifest(shadow_manifest_path(pid))
            tracked = _tracked(Path(str(meta.get("real_root") or "")))
            if tracked is None:
                # -1 = "读不到"，与 0（确实没有改动）区分开：列表里不能把未知显示成干净。
                change_count = -1
            else:
                # 懒模式同样要 fallback，否则列表里每个影子都显示几千条"已删除"。
                current = mf.scan(
                    worktree,
                    tracked,
                    previous=base,
                    fallback_root=lazy.fallback_for(meta),
                    lazy=lazy.is_lazy(meta),
                )
                change_count = len(mf.diff(base, current))
        except Exception:  # noqa: BLE001 — 单个影子读失败不影响列表
            change_count = -1
        items.append(
            {
                "project_id": pid,
                "real_root": str(meta.get("real_root") or ""),
                "worktree": str(worktree),
                "state": str(meta.get("state") or ""),
                "created_at": float(meta.get("created_at") or 0),
                "updated_at": updated,
                "size_bytes": dir_bytes(project_shadow_dir(pid)),
                "changes": change_count,
                "busy": turn_active(pid),
                "volume": meta.get("volume") or {},
            }
        )
    items.sort(key=lambda item: item["updated_at"])
    return {
        "root": str(root),
        "volume": _volume_payload(Path(items[0]["real_root"]) if items else root),
        "quota_bytes": quota_bytes(),
        "global_quota_bytes": global_quota_bytes(),
        "ttl_seconds": ttl_seconds(),
        "total_bytes": sum(int(item["size_bytes"]) for item in items),
        "items": items,
    }


def mark_turn_active(project_id: str) -> None:
    if not project_id:
        return
    _active_turns[project_id] = _active_turns.get(project_id, 0) + 1


def mark_turn_inactive(project_id: str) -> None:
    if not project_id:
        return
    remaining = _active_turns.get(project_id, 0) - 1
    if remaining > 0:
        _active_turns[project_id] = remaining
    else:
        _active_turns.pop(project_id, None)


def turn_active(project_id: str) -> bool:
    return _active_turns.get(project_id, 0) > 0


def _lock(project_id: str) -> asyncio.Lock:
    key = project_id or "default"
    lock = _locks.get(key)
    if lock is None:
        lock = asyncio.Lock()
        _locks[key] = lock
    return lock


def _norm_root(value: str | Path) -> str:
    try:
        return os.path.normcase(str(Path(value).resolve()))
    except OSError:
        return os.path.normcase(str(value))


def load_meta(project_id: str) -> dict[str, Any] | None:
    path = shadow_meta_path(project_id)
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return raw if isinstance(raw, dict) else None


def _save_meta(project_id: str, meta: dict[str, Any]) -> None:
    path = shadow_meta_path(project_id)
    path.parent.mkdir(parents=True, exist_ok=True)
    raw = dict(meta)
    raw["updated_at"] = time.time()
    tmp = path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(raw, ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(tmp, path)


def _xerj_forget_root(root: Path | str | None, *, remove_remote: bool = True) -> None:
    """影子被删/重建前通知 xerj：清掉该根的索引状态（可选后台删远端索引）。

    xerj 是旁路增强，任何失败都只记 debug，不能影响影子生命周期。
    """
    if not root:
        return
    try:
        from app.tools import xerj_autoindex

        xerj_autoindex.forget_root(str(root), remove_remote=remove_remote)
    except Exception:  # noqa: BLE001
        logger.debug("xerj forget_root skipped for %s", root, exc_info=True)


def _xerj_mark_dirty(root: Path | str | None) -> None:
    """影子内容/真实项目被改写后把已跟踪的 xerj 索引标脏。"""
    if not root:
        return
    try:
        from app.tools import xerj_autoindex

        xerj_autoindex.mark_dirty(str(root))
    except Exception:  # noqa: BLE001
        logger.debug("xerj mark_dirty skipped for %s", root, exc_info=True)


def _xerj_schedule(root: Path | str | None) -> None:
    """为某个根排一次自动索引（幂等；懒影子会在 maybe_schedule 内被跳过）。"""
    if not root:
        return
    try:
        from app.tools import xerj_autoindex

        xerj_autoindex.maybe_schedule_autoindex(str(root))
    except Exception:  # noqa: BLE001
        logger.debug("xerj schedule skipped for %s", root, exc_info=True)


def _worktree_of(project_id: str, meta: dict[str, Any] | None = None) -> Path:
    raw = (meta or {}).get("worktree") if isinstance(meta, dict) else ""
    if raw:
        return Path(str(raw))
    return shadow_worktree(project_id)


def _tracked(real_root: Path) -> list[str] | None:
    """真实仓库的 tracked 清单；读不到返回 ``None``（**不再伪装成空清单**）。

    为什么这个区别很要紧：清单为空时 `manifest.scan()` 会把整个 worktree 当成
    "全是未跟踪文件"，于是 `diff()` 得到的是"改动全部消失"——用户看到的是
    "我改的东西没了"，而不是"仓库读不到"。调用方必须显式处理 ``None``。
    """
    try:
        return wt.tracked_paths(real_root)
    except Exception as exc:  # noqa: BLE001 — 交给调用方决定（status 报错、创建 fail-closed）
        logger.warning("shadow: cannot read tracked paths for %s: %s", real_root, exc)
        return None


def lazy_enabled() -> bool:
    """是否默认用懒拷贝建影子（`CHIRON_SHADOW_LAZY=1`）。

    默认关闭：懒模式下 shell 不可用，这是**行为差异**，不该由升级静默改变。
    """
    return (os.environ.get("CHIRON_SHADOW_LAZY") or "").strip().lower() in {"1", "true", "yes"}


async def _reset_runtime_handles() -> None:
    """apply/discard/rebuild 前停掉持有旧影子 cwd 的 shell 与 LSP。"""
    try:
        from app.tools.terminal import _terminal

        await _terminal.close_all()
    except Exception as exc:  # noqa: BLE001
        logger.warning("shadow reset: persistent shell close failed: %s", exc)
    try:
        from app.tools.lsp.tools import manager as lsp_manager

        await lsp_manager().unload_all()
    except Exception as exc:  # noqa: BLE001
        logger.warning("shadow reset: LSP unload failed: %s", exc)


def repo_drift(real_root: Path, meta: dict[str, Any]) -> dict[str, str]:
    """真实仓库相对影子基线（``meta.base_head/base_branch``）漂移了没有。

    为什么不能只靠逐文件 hash：文件内容可能**碰巧没变**（用户只提交、只切分支、
    只 amend），drift 检测就完全看不出来，而 apply 会落到错误的上下文里 ——
    例如用户切到 release 分支后，影子里的改动被写进 release 的 worktree。

    返回 ``{字段: 说明}``；空 dict = 未漂移。读不到真实仓库状态时按"无法校验"
    处理（同样返回一项），因为"校验不了"和"校验通过"不是一回事。
    """
    head, branch = wt.repo_state(real_root)
    base_head = str(meta.get("base_head") or "")
    base_branch = str(meta.get("base_branch") or "")
    drift: dict[str, str] = {}
    if not head:
        if not base_head:
            # 创建时真实仓库就没有提交（`git init` 后尚未首次提交），现在也还没有：
            # 上下文没变，不是漂移。当成漂移会让"刚启用版本跟踪的项目"创建成功之后
            # 每次 apply 都被拦下 —— 症状与创建失败一样，只是晚了一步。
            return drift
        drift["head"] = "cannot read the real repository HEAD (repo moved or not readable)"
        return drift
    if base_branch and branch and base_branch != branch:
        drift["branch"] = f"{base_branch} -> {branch}"
    if base_head and base_head != head:
        drift["head"] = f"{base_head[:12]} -> {head[:12]}"
    return drift


def _git_lines_utf8(cwd: Path, *args: str) -> list[str]:
    """按 UTF-8 解码的 `git` 行输出（分支名/文件名可能是非 ASCII）。

    `_git_lines()` 走的是 ascii + errors=replace，用来读 sha/分支名够用；冲突路径
    要原样回给前端，必须用 UTF-8，否则中文路径会变成一串 `?`。
    """
    proc = wt._git(cwd, *args, check=False)  # noqa: SLF001
    if proc.returncode != 0:
        return []
    return [
        line
        for line in proc.stdout.decode("utf-8", errors="replace").splitlines()
        if line.strip()
    ]


def _checkout_overrides(real_root: Path) -> tuple[tuple[str, str], ...]:
    """读取真实仓库的 checkout EOL 配置，供影子 sync 复用。

    影子的工作区是真实工作区的**字节副本**。sync 时如果换一套 EOL 配置 checkout，
    `a.txt` 会从 CRLF 变成 LF（或反之），manifest 会把整棵树误报成"已修改"。
    这里只 `git config --get`，不执行任何写操作；读不到就不加覆盖（沿用 git 默认）。
    """
    env = wt._git_env()  # noqa: SLF001 — 与影子所有 git 命令同一套最小环境
    # 临时放开 global/system 配置：真实工作区就是按用户这套配置 checkout 的。
    env.pop("GIT_CONFIG_GLOBAL", None)
    env.pop("GIT_CONFIG_NOSYSTEM", None)
    overrides: list[tuple[str, str]] = []
    for key in ("core.autocrlf", "core.eol"):
        try:
            proc = subprocess.run(
                ["git", "-C", str(real_root), "config", "--get", key],
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
        except OSError:
            continue
        value = proc.stdout.strip()
        if proc.returncode == 0 and value:
            overrides.append((key, value))
    return tuple(overrides)


def _is_ancestor(cwd: Path, ancestor: str, descendant: str) -> bool:
    """`ancestor` 是否 `descendant` 的祖先（判断影子历史有没有分叉）。"""
    if not ancestor or not descendant:
        return False
    proc = wt._git(cwd, "merge-base", "--is-ancestor", ancestor, descendant, check=False)  # noqa: SLF001
    return proc.returncode == 0


def _conflicted_paths(worktree: Path) -> list[str]:
    """rebase 冲突文件列表（在 `rebase --abort` 之前采集）。"""
    return _git_lines_utf8(worktree, "diff", "--name-only", "--diff-filter=U")[:100]


def _rewrite_sync_baseline(
    real_root: Path,
    project_id: str,
    meta: dict[str, Any],
    *,
    head: str,
    branch: str,
    previous: mf.Manifest,
    tracked: list[str] | None = None,
) -> bool:
    """把基线改写到真实仓库当前 HEAD；返回是否成功。

    基线分两部分：

    * **tracked**：以真实仓库当前工作区为准（sync 前已要求 tracked 干净）。
      只收 `entry.tracked`，避免把真实仓库新出现的 untracked 文件当成基线 ——
      它们在影子里不存在，收进来会让 diff 报一堆假删除。
    * **untracked / ignored**：保留创建时的旧基线条目。它们是**从真实仓库复制进来
      的配置**，不是 agent 改动；保留在基线里，apply 就不会把它们写回真实项目。

    这样 sync 之后 diff 仍然只显示"agent 相对新基线做了什么"，不会把分支差异或
    旧分支配置误报成改动。
    """
    if tracked is None:
        tracked = _tracked(real_root)
    if tracked is None:
        return False
    scanned = mf.scan(real_root, tracked, previous=previous, lazy=False)
    entries = {rel: entry for rel, entry in scanned.files.items() if entry.tracked}
    for rel, entry in previous.files.items():
        if not entry.tracked and rel not in entries:
            # 旧基线里的 untracked/ignored 配置：保留，避免被当成 agent 改动写回。
            # `rel not in entries` 表示它在新 HEAD 里仍未被跟踪；若已转为 tracked，
            # 上面扫描到的新条目才是权威。
            entries[rel] = entry
    mf.save_manifest(shadow_manifest_path(project_id), mf.Manifest(files=entries))
    meta["base_head"] = head
    meta["base_branch"] = branch
    # `apply` / `diff_file` 都以 base_commit 为对照：sync 后它就是新 HEAD。
    meta["base_commit"] = head
    meta.pop("stale", None)
    _save_meta(project_id, meta)
    return True


def _dirty_secret_paths(project_id: str, real_root: Path, worktree: Path) -> list[str]:
    """影子里有 Agent 改动（相对 base manifest）的密钥路径。

    清单读不到时返回空：调用方的目的是"切策略前确认不会覆盖用户改动"，读不到清单
    并不等于"没有改动"，所以调用方（`_reconcile_credentials_locked`）会先自己判
    ``_tracked() is None`` 并直接拒绝切换。
    """
    base = mf.load_manifest(shadow_manifest_path(project_id))
    tracked = _tracked(real_root)
    if tracked is None:
        return []
    meta = load_meta(project_id)
    # 懒模式：不给 fallback 会把所有未物化的 tracked 文件报成"已删除"，其中密钥路径
    # 会被误判成 Agent 改动，从而无谓地拒绝切换凭证策略。
    current = mf.scan(
        worktree,
        tracked,
        previous=base,
        fallback_root=lazy.fallback_for(meta),
        lazy=lazy.is_lazy(meta),
    )
    # 依赖缓存（如 go/pkg/mod 里的第三方测试 *.pem）不算 Agent 对项目密钥的改动：
    # 它们是生成物/第三方夹具，切换 credential policy 覆盖它们不会丢用户编辑。
    return [
        change.path
        for change in mf.diff(base, current)
        if change.sensitive and not mf.is_noise(change.path)
    ]


def _conflicts(real_root: Path, base: mf.Manifest, changes: list[mf.Change]) -> list[str]:
    conflicts: list[str] = []
    for change in changes:
        if change.sensitive:
            continue
        target = real_root / change.path
        try:
            real_hash = mf._sha256(target) if target.is_file() else None
        except OSError:
            real_hash = None
        old = base.files.get(change.path)
        if change.kind == "added":
            if target.exists():
                conflicts.append(change.path)
        elif change.kind == "modified" and old is not None:
            # base 可能是懒拷贝的**未哈希**条目：此时按 (size, mtime_ns) 判等。
            if not mf.entry_matches_target(old, target, digest=real_hash):
                conflicts.append(change.path)
        elif change.kind == "deleted" and old is not None:
            if target.exists() and not mf.entry_matches_target(old, target, digest=real_hash):
                conflicts.append(change.path)
    return conflicts


async def status(real_root: Path, project_id: str) -> dict[str, Any]:
    real_root = Path(real_root)
    meta = load_meta(project_id)
    if not meta:
        return {
            "state": "missing",
            "project_id": project_id,
            "real_root": str(real_root),
            "shadow_root": str(shadow_worktree(project_id)),
            "changes": {"modified": 0, "added": 0, "deleted": 0, "sensitive": 0},
            "change_list": [],
            "conflicts": [],
        }
    worktree = _worktree_of(project_id, meta)
    if not worktree.is_dir():
        # 正在创建：worktree 还没落地，但进度已经写进 meta。前端据此显示进度与取消按钮
        # —— 创建是"首字之前"的重活（本仓库实测 13 秒级），没有这一条用户只会看到沉默。
        if str(meta.get("state") or "") == "creating":
            progress = meta.get("progress") if isinstance(meta.get("progress"), dict) else {}
            return {
                "state": "creating",
                "project_id": project_id,
                "real_root": str(real_root),
                "shadow_root": str(worktree),
                "changes": {"modified": 0, "added": 0, "deleted": 0, "sensitive": 0},
                "change_list": [],
                "conflicts": [],
                "repo_drift": {},
                "progress": progress,
                "cancelable": True,
            }
        return {
            "state": "missing",
            "project_id": project_id,
            "real_root": str(real_root),
            "shadow_root": str(worktree),
            "changes": {"modified": 0, "added": 0, "deleted": 0, "sensitive": 0},
            "change_list": [],
            "conflicts": [],
        }
    base = mf.load_manifest(shadow_manifest_path(project_id))
    tracked = _tracked(real_root)
    if tracked is None:
        # 仓库读不到：**不能**按"空 tracked"扫描 —— 那会把整树当未跟踪，`diff()` 得出
        # "改动全部消失"，用户看到的是"我改的东西没了"而不是"仓库读不到"。直接报错。
        return {
            "state": "error",
            "project_id": project_id,
            "real_root": str(real_root),
            "shadow_root": str(worktree),
            "changes": {"modified": 0, "added": 0, "deleted": 0, "sensitive": 0},
            "change_list": [],
            "conflicts": [],
            "repo_drift": {},
            "error": "tracked_unavailable",
            "hint": (
                "无法读取真实仓库的跟踪文件清单（仓库被移动/权限变化/磁盘异常）。"
                "影子状态暂时不可信，请修复仓库后重试"
            ),
            "stale": meta.get("stale") or None,
            "volume": _volume_payload(real_root),
            # 即便仓库读不到，也要告诉用户影子缺了哪些文件（那是创建时的事实）。
            "skipped": _skipped_payload(meta),
        }
    current = mf.scan(
        worktree,
        tracked,
        previous=base,
        # 懒拷贝：未物化的路径按真实仓库读（内容 == base，语义不变）。
        fallback_root=lazy.fallback_for(meta),
        # 未物化条目保持"未哈希"：轮询不再为整树算 sha256，只比 (size, mtime_ns)。
        lazy=lazy.is_lazy(meta),
    )
    changes = mf.diff(base, current)
    conflicts = _conflicts(real_root, base, changes)
    counts = {
        "modified": sum(1 for item in changes if item.kind == "modified"),
        "added": sum(1 for item in changes if item.kind == "added"),
        "deleted": sum(1 for item in changes if item.kind == "deleted"),
        "sensitive": sum(1 for item in changes if item.sensitive),
    }
    # 逻辑大小：manifest 口径，即"影子里这些文件有多大的内容"。
    # 懒模式下未物化的 tracked 条目也在这里（它们没落盘），所以它**不等于**磁盘占用。
    size_bytes = sum(entry.size for entry in current.files.values())
    # 磁盘口径：目录实际占用，与 `usage()` / `list_shadows()` / 全局配额**同一个数**。
    # 此前 status 只有 manifest 口径，而 over_quota 又按它判 —— 懒模式下两者实测差
    # 80 倍（8.0 MB vs 0.1 MB），于是同一个影子在 ShadowBar 和管理页显示不同占用，
    # 且懒影子会被误报超配额。
    # 代价实测：2942 文件 69 ms，相对本轮 scan 的 2165 ms 只多 3%。
    disk_bytes = dir_bytes(project_shadow_dir(project_id))
    quota = quota_bytes()
    return {
        "state": "dirty" if changes else "ready",
        "project_id": project_id,
        "real_root": str(real_root),
        "shadow_root": str(worktree),
        "strategy": meta.get("strategy", "git-worktree"),
        # 懒拷贝：读穿透到真实仓库、shell 不可用，直到「物化全部」。
        "mode": lazy.MODE_LAZY if lazy.is_lazy(meta) else lazy.MODE_FULL,
        "base_commit": meta.get("base_commit", ""),
        "base_head": meta.get("base_head", ""),
        "base_branch": meta.get("base_branch", ""),
        "credential_policy": meta.get("credential_policy", "standard"),
        "created_at": meta.get("created_at", 0),
        "changes": counts,
        "change_list": [
            {
                "path": item.path,
                "kind": item.kind,
                "tracked": item.tracked,
                "sensitive": item.sensitive,
                "size": item.size,
            }
            for item in changes
        ],
        "conflicts": conflicts,
        # 真实仓库漂移：apply 会因此中止（除非 force）。放在 status 里让前端能在
        # 用户点"应用"之前就提示，而不是点完才发现。
        "repo_drift": repo_drift(real_root, meta),
        "turn_owner": turn_owner(project_id),
        # 基线失效（P2/C3）：真实项目被检查点回滚过、或基线对象不可达。非空时 apply 会
        # 直接回 `shadow_stale`，而不是让用户面对一堆"文件冲突"。
        "stale": meta.get("stale") or None,
        # size_bytes = 逻辑大小（manifest 口径，含懒模式下未落盘的 tracked 条目）；
        # disk_bytes = 目录实际占用（与 usage()/list_shadows()/全局配额同源）。
        # 前端展示占用应优先用 disk_bytes —— 用户关心的是"它占了我多少盘"。
        "size_bytes": size_bytes,
        "disk_bytes": disk_bytes,
        "quota_bytes": quota,
        # over_quota 必须按**磁盘口径**判：配额挡的是磁盘占用，不是逻辑大小。
        # 按 size_bytes 判会让懒影子被误报超配额（未物化条目根本没占盘）。
        "over_quota": bool(quota) and disk_bytes > quota,
        # 影子里还有多少个提交没进真实仓库：前端据此决定要不要给"应用并迁移提交"入口。
        "unmigrated_commits": unmigrated_commits(worktree, str(meta.get("base_commit") or "")),
        # 影子根所在卷的事实（D3）：卷类型/剩余空间/CoW 能力/管理员配置是否被拒。
        # 创建慢、配额兑现不了，根因大多在这里，而不是复制算法。
        "volume": _volume_payload(real_root),
        # 没进影子的文件：体积超限的 untracked、符号链接/submodule、读失败。
        # 之前这些只记在 `copied.skipped` 计数里，用户看不到**哪些**文件缺了，
        # Agent 在影子里读到"不存在"时也无从判断是它没进影子还是真被删了。
        "skipped": _skipped_payload(meta),
        "busy": _lock(project_id).locked() or turn_active(project_id),
    }


def _skipped_payload(meta: dict[str, Any]) -> dict[str, Any]:
    """meta 里"没进影子的文件"→ 界面/Agent 可直接用的结构。

    ``truncated`` 为真时说明还有更多被跳过的文件只是没记路径（`MAX_SKIPPED_RECORDS`
    上限），此时 ``total`` 才是完整数量。老影子没有这两个字段，返回空而不是报错 ——
    它们的创建发生在 P0 之前，确实无从得知。
    """
    raw = meta.get("skipped_paths")
    items = raw if isinstance(raw, list) else []
    total_raw = meta.get("skipped_total")
    total = total_raw if isinstance(total_raw, int) else len(items)
    return {
        "total": total,
        "truncated": total > len(items),
        "items": items,
    }


def _volume_payload(real_root: Path) -> dict[str, Any]:
    from app.shadow import clone as clone_mod

    payload = clone_mod.volume_info(shadow_root(), real_root).as_dict()
    invalid = paths.invalid_scope_reason()
    if invalid:
        payload["config_error"] = invalid
    quota = quota_bytes()
    free_raw = payload.get("free_bytes")
    free_bytes = int(free_raw) if isinstance(free_raw, int) else 0
    payload["quota_exceeds_free"] = bool(quota and free_bytes and free_bytes < quota)
    return payload


def _reconcile_credentials_locked(
    project_id: str,
    real_root: Path,
    worktree: Path,
    meta: dict[str, Any],
    credential_policy: CredentialPolicy,
) -> None:
    current = str(meta.get("credential_policy") or "standard")
    if current == credential_policy.value:
        return
    # 切换策略会**重写影子里的密钥文件**（standard→占位，isolated→真实值）。
    # 如果 Agent 已经改过这些文件，重写就是一次静默覆盖：用户看不到、也找不回。
    # 因此 dirty 时拒绝切换，让调用方先 apply/discard（显式二选一）。
    dirty_secrets = _dirty_secret_paths(project_id, real_root, worktree)
    if dirty_secrets:
        listed = ", ".join(dirty_secrets[:5])
        more = "" if len(dirty_secrets) <= 5 else f" 等 {len(dirty_secrets)} 个"
        raise wt.ShadowError(
            "shadow has pending edits to secret files ("
            f"{listed}{more}); switching credential policy would overwrite them — "
            "apply or discard the shadow first"
        )
    tracked = _tracked(real_root)
    if tracked is None:
        # 切策略要重写密钥文件、并重算清单基线：清单读不到就不做（半途重写更危险）。
        raise wt.ShadowError(
            "cannot switch credential policy: tracked file list is unavailable "
            "(real repository unreadable)"
        )
    wt.refresh_secret_files(
        real_root,
        worktree,
        credential_policy=credential_policy,
        tracked=tracked,
    )
    base = mf.load_manifest(shadow_manifest_path(project_id))
    scanned = mf.scan(
        worktree,
        tracked,
        previous=base,
        fallback_root=lazy.fallback_for(meta),
        lazy=lazy.is_lazy(meta),
    )
    # 密钥文件的“基线”跟着当前策略走：切换策略本身不应被当成 Agent 改动。
    for rel in list(base.files) + list(scanned.files):
        if is_secret_path(rel):
            entry = scanned.files.get(rel)
            if entry is None:
                base.files.pop(rel, None)
            else:
                base.files[rel] = entry
    mf.save_manifest(shadow_manifest_path(project_id), base)
    meta["credential_policy"] = credential_policy.value
    _save_meta(project_id, meta)


#: 请求取消创建的项目集合（创建在**线程里**跑，取消只能靠标志位，不能中断线程）。
_cancel_requested: set[str] = set()


def request_cancel(project_id: str) -> bool:
    """请求取消正在进行的创建；返回"是否真的有一个创建在跑"。"""
    meta = load_meta(project_id)
    if not meta or str(meta.get("state") or "") != "creating":
        return False
    _cancel_requested.add(project_id)
    return True


def _write_progress_meta(
    project_id: str,
    real_root: Path,
    worktree: Path,
    *,
    phase: str,
    done: int,
    total: int,
    created_at: float,
) -> None:
    """把创建进度写进 meta：`status()` 在首字之前就能读到它。

    节流到 0.5 秒一次 —— 进度条不需要更细，而 2410 次写盘本身就是 2 秒开销。
    """
    now = time.monotonic()
    last = _progress_written.get(project_id, 0.0)
    if now - last < 0.5 and done < total:
        return
    _progress_written[project_id] = now
    _save_meta(
        project_id,
        {
            "version": 1,
            "project_id": project_id,
            "state": "creating",
            "real_root": str(real_root),
            "worktree": str(worktree),
            "created_at": created_at,
            "progress": {"phase": phase, "done": done, "total": total},
        },
    )


_progress_written: dict[str, float] = {}


def _create_locked(
    real_root: Path,
    project_id: str,
    credential_policy: CredentialPolicy,
) -> Path:
    shadow_dir = project_shadow_dir(project_id)
    worktree = shadow_worktree(project_id)
    if shadow_dir.exists():
        # 残留目录（meta 缺失/损坏）可以安全删除；它不是用户数据。
        wt.remove_worktree(real_root, worktree)
        try:
            import shutil

            shutil.rmtree(shadow_dir, ignore_errors=True)
        except OSError:
            pass
    _cancel_requested.discard(project_id)
    created_at = time.time()
    _write_progress_meta(
        project_id,
        real_root,
        worktree,
        phase="prepare",
        done=0,
        total=0,
        created_at=created_at,
    )

    def _progress(phase: str, done: int, total: int) -> None:
        _write_progress_meta(
            project_id,
            real_root,
            worktree,
            phase=phase,
            done=done,
            total=total,
            created_at=created_at,
        )

    try:
        info = wt.create_worktree(
            real_root,
            worktree,
            project_id,
            credential_policy=credential_policy,
            progress=_progress,
            cancelled=lambda: project_id in _cancel_requested,
            # 懒拷贝：默认关闭（行为不变），由调用方/配置开启。开启后创建只需建索引
            # 与清单（本仓库实测 6–9 s → 约 2 s），代价是 shell 不可用直到物化。
            lazy=lazy_enabled(),
        )
    except wt.ShadowError as exc:
        # 半成品必须清掉：留着会让下一次创建卡在"already exists"，也会占着磁盘配额。
        wt.remove_worktree(real_root, worktree)
        try:
            import shutil

            shutil.rmtree(shadow_dir, ignore_errors=True)
        except OSError:
            pass
        _progress_written.pop(project_id, None)
        cancelled = project_id in _cancel_requested
        _cancel_requested.discard(project_id)
        raise wt.ShadowError("shadow creation cancelled" if cancelled else str(exc)) from exc
    _progress_written.pop(project_id, None)
    _cancel_requested.discard(project_id)
    meta = {
        "version": 1,
        "project_id": project_id,
        "state": "ready",
        "created_at": created_at,
        # 创建时把卷的事实落盘：以后换盘/换配置时，能回答"这个影子当初建在哪、为什么慢"。
        "volume": info.get("volume") or {},
        **info,
    }
    _save_meta(project_id, meta)
    return worktree


async def ensure_shadow(
    real_root: Path,
    project_id: str,
    *,
    credential_policy: CredentialPolicy = CredentialPolicy.STANDARD,
) -> Path:
    """确保影子存在并返回 worktree；失败抛 ShadowError（调用方 fail-closed）。"""
    if not project_id:
        raise wt.ShadowError("shadow mode requires a project id")
    unsupported = shadow_unsupported_reason()
    if unsupported:
        raise wt.ShadowError(unsupported)
    real_root = Path(real_root).resolve()
    maybe_sweep()
    async with _lock(project_id):
        meta = load_meta(project_id)
        worktree = _worktree_of(project_id, meta)
        if meta and worktree.is_dir():
            if _norm_root(str(meta.get("real_root") or "")) != _norm_root(real_root):
                raise wt.ShadowError(
                    "shadow belongs to a different project root; discard or rebuild it first"
                )
            # 旧式影子（git worktree，.git 指向真实仓库 .git/worktrees/...）就地升级为
            # 私有 gitdir：否则影子内 commit 写真实 .git 的 index.lock，在 low_il
            # 隔离下 Permission denied。
            if wt.is_legacy_worktree(worktree):
                await asyncio.to_thread(wt.upgrade_legacy_worktree, real_root, worktree)
            _reconcile_credentials_locked(
                project_id, real_root, worktree, meta, credential_policy
            )
            return worktree
        # 新建之前先算容量/配额/剩余空间：宁可当场拒绝并说清数字，也不要在复制到
        # 一半时把数据盘写满（那时现场已经被污染，清理也需要空间）。
        blocked = check_create_space(real_root, project_id)
        if blocked:
            raise wt.ShadowError(blocked)
        return await asyncio.to_thread(
            _create_locked, real_root, project_id, credential_policy
        )


async def apply_shadow(
    real_root: Path,
    project_id: str,
    *,
    credential_policy: CredentialPolicy = CredentialPolicy.STANDARD,
    allow_delete: bool = False,
    only_paths: list[str] | None = None,
    force: bool = False,
    skip_checkpoint: bool = False,
        allow_active_session: str = "",
) -> dict[str, Any]:
    real_root = Path(real_root).resolve()
    async with _lock(project_id):
        meta = load_meta(project_id)
        worktree = _worktree_of(project_id, meta)
        if not meta or not worktree.is_dir():
            return {"ok": False, "error": "shadow_not_ready", "state": "missing"}
        if turn_active(project_id):
            # 回合级互斥：只有占用该项目的**本会话**可以继续 —— git_commit 在自身回合
            # 内需要把影子同步到真实仓库再做提交推送；未声明会话或其他会话仍然 shadow_busy。
            owner = _turn_owner.get(project_id) or ""
            if not allow_active_session or owner != allow_active_session:
                return {"ok": False, "error": "shadow_busy"}
        if _norm_root(str(meta.get("real_root") or "")) != _norm_root(real_root):
            return {"ok": False, "error": "shadow_root_mismatch"}
        # 基线已失效（检查点回滚过 / 基线对象不可达）：直接说原因并给出两个可执行动作，
        # 而不是让用户面对"N 个文件冲突"——那是症状，不是原因。
        stale = meta.get("stale") if isinstance(meta.get("stale"), dict) else None
        if stale:
            return {
                "ok": False,
                "error": "shadow_stale",
                "stale": stale,
                "hint": (
                    "真实项目在这一轮之后被改写过（例如回滚了检查点），影子的基线已失效。"
                    "请选择「重建影子」（保留不了本次改动）或「丢弃影子」，"
                    "再重新生成本轮改动"
                ),
            }
        # 真实仓库在这期间切了分支/提交过？逐文件 hash 检查看不出来（内容可能没变），
        # 但"应用到哪个上下文"已经变了 ⇒ 默认中止，`force` 才是用户明确的"我知道"。
        drift = repo_drift(real_root, meta)
        if drift and not force:
            return {
                "ok": False,
                "error": "shadow_repo_drift",
                "drift": drift,
                "hint": (
                    "真实仓库的分支/HEAD 与影子基线不一致。请在真实项目里确认当前分支，"
                    "然后 discard 重建影子；或带 force=true 显式接受这个上下文"
                ),
            }
        # 安全不变量：影子创建时若是 isolated，apply 必须继续按 isolated 跳过密钥路径。
        # 否则调用方传 standard 就会把 `[redacted]` 占位写回真实 `.env`。
        meta_policy = str(meta.get("credential_policy") or "standard")
        if meta_policy == CredentialPolicy.ISOLATED.value:
            credential_policy = CredentialPolicy.ISOLATED

        # P2/C2：apply 是**写真实项目**的动作，之前没有任何还原点（备份在成功后即删）。
        # 先建 `pre_apply` 检查点：它进同一条时间线，用户可直接回滚。
        # 建点失败默认**中止**（与 restore 的 fail-open 不同：restore 有 DB 事务兜底，
        # apply 没有；"以为有还原点其实没有"比"这次没应用"严重得多）。
        pre_apply: dict[str, Any] | None = None
        if not skip_checkpoint:
            from app.shadow import checkpoints as shadow_cp

            pre_apply = await asyncio.to_thread(
                shadow_cp.capture,
                real_root,
                kind=shadow_cp.KIND_PRE_APPLY,
                session_id=str(meta.get("last_session") or project_id),
            )
            if pre_apply is None or not pre_apply.get("succeeded"):
                return {
                    "ok": False,
                    "error": "checkpoint_unavailable",
                    "hint": (
                        "无法在写入真实项目前建立还原点，已中止本次应用。"
                        "修好检查点（设置页可看状态）后重试；确实不需要还原点时用 skip_checkpoint=true"
                    ),
                    "pre_apply": pre_apply,
                }

        await _reset_runtime_handles()
        base = mf.load_manifest(shadow_manifest_path(project_id))
        result = await asyncio.to_thread(
            apply_changes,
            real_root=real_root,
            worktree=worktree,
            project_id=project_id,
            base=base,
            credential_policy=credential_policy,
            allow_delete=allow_delete,
            only_paths=only_paths,
            # 懒模式必须给 fallback：否则未物化的 tracked 文件全被 diff 当成"已删除"。
            fallback_root=lazy.fallback_for(meta),
            lazy=lazy.is_lazy(meta),
        )
        # **必须重新读盘**：`apply_changes` 自己会更新 meta 里的 base_commit，
        # 若拿手上这份旧 dict 回写（下方 `_save_meta`），新 base_commit 会被旧值覆盖，
        # 之后 `diff_file` 一直对着上一个提交做比较。
        fresh = load_meta(project_id) or meta
        fresh["state"] = "ready" if not result.conflicts and not result.errors else "dirty"
        # 影子里有未迁移的提交：把**当时的**区间记进 meta。apply 之后影子 HEAD 已被推进
        # （新的 base commit），`base..HEAD` 就空了 —— 不记下来就再也迁不了。
        if result.shadow_commits and result.commit_from and result.commit_to:
            fresh["unmigrated"] = {
                "from": result.commit_from,
                "to": result.commit_to,
                "commits": result.shadow_commits,
                "patch_dir": result.patch_dir,
                "at": time.time(),
            }
        else:
            fresh.pop("unmigrated", None)
        head, branch = wt.repo_state(real_root)
        if head:
            # 漂移基线跟着本次 apply 走：用户之后在真实仓库里的提交不会再误报 drift。
            fresh["base_head"] = head
            fresh["base_branch"] = branch
        _save_meta(project_id, fresh)
        # apply 改的是真实仓库：若它此前被索引过，旧文档立刻过期，标脏并排重建。
        _xerj_mark_dirty(real_root)
        payload = result.as_dict()
        payload["ok"] = not result.errors and not result.conflicts
        # 还原点回给前端：bar 上要能直接说"可以在时间线回滚到应用前"。
        if pre_apply is not None:
            payload["pre_apply"] = pre_apply
        if drift:
            payload["forced_drift"] = drift
        # 应用成功 ⇒ 基线已与真实项目对齐，任何旧的 stale 标记都过期了。
        if payload["ok"] and fresh.get("stale"):
            fresh.pop("stale", None)
            _save_meta(project_id, fresh)
        return payload


async def sync_shadow(
    real_root: Path,
    project_id: str,
    *,
    mode: str = "rebase",
) -> dict[str, Any]:
    """把影子基线移动到真实仓库当前 HEAD，并可把 agent 改动一并重放过去。

    ## 为什么需要它

    `apply` 在检测到漂移时默认中止，`rebuild` 会丢掉 agent 改动 —— 用户本地提交或
    切分支后没有任何"继续用"的出口。sync 补的就是这一步：

    * ``mode="follow"``：只更新基线。影子里**没有**改动/提交时才允许；有改动会拒绝，
      避免"以为跟随了、其实改动被留在了旧上下文"。
    * ``mode="rebase"``：把影子里的提交/工作区改动 rebase 到新 HEAD 上。冲突时整段
      回滚，影子保持 sync 前的状态。

    ## 安全边界

    * 只读真实仓库的 HEAD/对象库，**不写真实工作区、不动真实 ref**。
    * 真实仓库有未提交的 tracked 改动时拒绝（基线会歧义）；要求先提交/stash。
    * 懒拷贝影子要求先物化：未物化的 tracked 文件不在磁盘上，rebase 会把它们当成
      "全部删除"。
    * 快照提交排除密钥路径，且成功后会被 `reset --mixed` 还原成工作区改动，不会在
      影子历史里留下一个含敏感内容的提交。
    """
    real_root = Path(real_root).resolve()
    mode = "follow" if str(mode or "").strip().lower() == "follow" else "rebase"
    async with _lock(project_id):
        meta = load_meta(project_id)
        worktree = _worktree_of(project_id, meta)
        if not meta or not worktree.is_dir():
            return {"ok": False, "error": "shadow_not_ready"}
        if turn_active(project_id):
            return {"ok": False, "error": "shadow_busy"}
        if _norm_root(str(meta.get("real_root") or "")) != _norm_root(real_root):
            return {"ok": False, "error": "shadow_root_mismatch"}
        if lazy.is_lazy(meta):
            return {
                "ok": False,
                "error": "shadow_lazy_requires_materialize",
                "hint": "懒拷贝影子需要先「物化全部文件」，否则 rebase 会把未物化的 tracked 文件当成已删除",
            }

        head, branch = wt.repo_state(real_root)
        if not head:
            return {"ok": False, "error": "repo_unreadable"}
        base_head = str(meta.get("base_head") or "")
        base_branch = str(meta.get("base_branch") or "")
        if head == base_head and branch == base_branch:
            return {"ok": True, "mode": mode, "noop": True, "replayed_commits": 0}
        # 影子工作区是真实工作区的字节副本：checkout 必须沿用同一套 EOL 配置，
        # 否则 CRLF/LF 差异会让整棵树看起来"被改过"。
        eol = _checkout_overrides(real_root)
        # 真实工作区的未提交改动会进入"新基线"的歧义：到底算用户的改动还是分支内容？
        # 明确要求先提交/stash，比事后把责任推给冲突列表清楚。
        # 传 eol 覆盖：`_git_env` 屏蔽了 global config，不带覆盖会把 CRLF 误判成改动。
        if wt.dirty_tracked_paths(real_root, extra_config=eol):
            return {
                "ok": False,
                "error": "repo_dirty",
                "hint": "真实仓库有未提交的 tracked 改动；请先提交或 stash，再同步影子",
            }

        tracked = _tracked(real_root)
        if tracked is None:
            return {"ok": False, "error": "tracked_unavailable"}
        base = mf.load_manifest(shadow_manifest_path(project_id))
        current = mf.scan(worktree, tracked, previous=base, lazy=False)
        changes = mf.diff(base, current)
        base_commit = str(meta.get("base_commit") or "")
        shadow_head = _git_out(worktree, "rev-parse", "HEAD")
        if not shadow_head:
            return {"ok": False, "error": "shadow_head_unreadable"}
        has_commits = bool(base_commit) and shadow_head != base_commit

        # 纯跟随：影子里没有内容要搬，直接把 detached HEAD/工作区移到新 HEAD。
        if not changes and not has_commits:
            wt._git(  # noqa: SLF001
                worktree, "reset", "--hard", head, check=False, extra_config=eol
            )
            ok = _rewrite_sync_baseline(
                real_root,
                project_id,
                meta,
                head=head,
                branch=branch,
                previous=base,
                tracked=tracked,
            )
            if not ok:
                return {"ok": False, "error": "tracked_unavailable"}
            _xerj_mark_dirty(worktree)
            return {
                "ok": True,
                "mode": "follow",
                "from": {"head": base_head, "branch": base_branch},
                "to": {"head": head, "branch": branch},
                "replayed_commits": 0,
            }

        if mode == "follow":
            return {
                "ok": False,
                "error": "shadow_has_changes",
                "hint": "影子里有未处理改动/提交；请用「同步并保留改动」或先 apply/discard",
                "changes": len(changes),
                "commits": _git_count(worktree, f"{base_commit}..{shadow_head}")
                if base_commit
                else 0,
            }

        if not base_commit:
            return {"ok": False, "error": "no_base_commit"}
        if not _is_ancestor(worktree, base_commit, shadow_head):
            return {
                "ok": False,
                "error": "shadow_history_diverged",
                "hint": "影子 HEAD 不是基线的后代（曾被 reset/checkout 改写）；请 apply 或 discard 后重建",
            }

        orig_head = shadow_head
        snapshot = ""
        if changes:
            # 只暂存 tracked 改动；密钥路径排除，避免快照提交里出现真实密钥。
            staged = wt._git(  # noqa: SLF001
                worktree,
                "add",
                "-u",
                "--",
                ".",
                *(wt._SECRET_EXCLUDES),  # noqa: SLF001
                check=False,
                extra_config=eol,
            )
            if staged.returncode != 0:
                return {
                    "ok": False,
                    "error": "shadow_sync_stage_failed",
                    "detail": staged.stderr.decode("utf-8", errors="replace").strip(),
                }
            has_staged = wt._git(worktree, "diff", "--cached", "--quiet", check=False)  # noqa: SLF001
            if has_staged.returncode != 0:
                committed = wt._git(  # noqa: SLF001
                    worktree,
                    "commit",
                    "-m",
                    "chiron: shadow sync snapshot",
                    "--no-verify",
                    check=False,
                    extra_config=(
                        *eol,
                        ("user.name", "Chiron"),
                        ("user.email", "chiron@localhost"),
                    ),
                )
                if committed.returncode != 0:
                    # 快照失败时把索引恢复原状：`add -u` 已经把改动暂存了，
                    # 留着会让后续 diff/status 看到一份不是用户/agent 造成的索引态。
                    wt._git(  # noqa: SLF001
                        worktree,
                        "reset",
                        "--mixed",
                        orig_head,
                        check=False,
                        extra_config=eol,
                    )
                    return {
                        "ok": False,
                        "error": "shadow_sync_snapshot_failed",
                        "detail": committed.stderr.decode("utf-8", errors="replace").strip(),
                    }
                snapshot = _git_out(worktree, "rev-parse", "HEAD")

        rebased = wt._git(  # noqa: SLF001
            worktree,
            "rebase",
            "--onto",
            head,
            base_commit,
            check=False,
            # 影子的 base/快照 blob 可能是 CRLF（字节副本），真实提交通常是 LF。
            # `merge.renormalize` 让 3-way 合并先按索引规范化再比较，避免"内容一样
            # 但换行符不同"被误判成冲突。
            extra_config=(*eol, ("merge.renormalize", "true")),
        )
        if rebased.returncode != 0:
            conflicts = _conflicted_paths(worktree)
            detail = rebased.stderr.decode("utf-8", errors="replace").strip()
            # 整段回滚：先 abort rebase，再把快照提交还原成工作区改动。
            wt._git(  # noqa: SLF001
                worktree, "rebase", "--abort", check=False, extra_config=eol
            )
            wt._git(  # noqa: SLF001
                worktree, "reset", "--mixed", orig_head, check=False, extra_config=eol
            )
            return {
                "ok": False,
                "error": "shadow_sync_conflict",
                "conflicts": conflicts,
                "detail": detail,
                "hint": "冲突已中止，影子保持同步前状态。请手动处理冲突，或 apply/discard 后重建",
            }

        if snapshot:
            # 快照只是"把工作区改动带过 rebase"的载体；成功后还原成未暂存改动，
            # 不把 `chiron: shadow sync snapshot` 留在影子历史里。
            wt._git(  # noqa: SLF001
                worktree, "reset", "--mixed", "HEAD^", check=False, extra_config=eol
            )

        ok = _rewrite_sync_baseline(
            real_root,
            project_id,
            meta,
            head=head,
            branch=branch,
            previous=base,
            tracked=tracked,
        )
        if not ok:
            return {"ok": False, "error": "tracked_unavailable"}
        _xerj_mark_dirty(worktree)
        return {
            "ok": True,
            "mode": "rebase",
            "from": {"head": base_head, "branch": base_branch},
            "to": {"head": head, "branch": branch},
            "replayed_commits": _git_count(worktree, f"{head}..HEAD"),
            "carried_changes": len(changes),
        }


async def discard_shadow(real_root: Path, project_id: str) -> dict[str, Any]:
    real_root = Path(real_root).resolve()
    # 正在创建时不能删目录（那会留下半成品），只能先发取消；创建流程在文件/阶段边界
    # 收尾并自行清理，这里如实返回"已请求取消"。
    if request_cancel(project_id):
        return {"ok": True, "discarded": False, "cancelling": True, "project_id": project_id}
    async with _lock(project_id):
        if turn_active(project_id):
            return {"ok": False, "error": "shadow_busy", "discarded": False}
        await _reset_runtime_handles()
        meta = load_meta(project_id)
        worktree = _worktree_of(project_id, meta)
        # 删除前先通知 xerj 清理该影子根的索引（此时目录还在，path hash 与建索引时一致）。
        _xerj_forget_root(worktree)
        real = Path(str(meta.get("real_root") or real_root)) if meta else real_root
        await asyncio.to_thread(wt.remove_worktree, real, worktree)
        shadow_dir = project_shadow_dir(project_id)
        try:
            import shutil

            shutil.rmtree(shadow_dir, ignore_errors=True)
        except OSError:
            pass
        # 目录都删了，stale 标记随之消失（meta 也在里面）；这里只是让意图显式。
        clear_stale(project_id)
        return {"ok": True, "discarded": True, "project_id": project_id}


async def rebuild_shadow(
    real_root: Path,
    project_id: str,
    *,
    credential_policy: CredentialPolicy = CredentialPolicy.STANDARD,
) -> Path:
    real_root = Path(real_root).resolve()
    async with _lock(project_id):
        unsupported = shadow_unsupported_reason()
        if unsupported:
            raise wt.ShadowError(unsupported)
        if turn_active(project_id):
            raise wt.ShadowError("shadow is busy: a turn is still running")
        await _reset_runtime_handles()
        meta = load_meta(project_id)
        worktree = _worktree_of(project_id, meta)
        _xerj_forget_root(worktree)
        await asyncio.to_thread(wt.remove_worktree, real_root, worktree)
        shadow_dir = project_shadow_dir(project_id)
        try:
            import shutil

            shutil.rmtree(shadow_dir, ignore_errors=True)
        except OSError:
            pass
        return await asyncio.to_thread(
            _create_locked, real_root, project_id, credential_policy
        )


def unmigrated_commits(worktree: Path, base_commit: str) -> int:
    """影子里 base 之后还有多少个提交没进真实仓库（`status` 用它给按钮做判据）。"""
    if not base_commit:
        return 0
    return _git_count(worktree, f"{base_commit}..HEAD")


async def migrate_commits(
    real_root: Path,
    project_id: str,
    *,
    force: bool = False,
) -> dict[str, Any]:
    """把影子里 base 之后的提交**连同内容**搬到真实仓库当前分支（B3 的可选动作）。

    机制（已实测）：影子与真实仓库共享对象库，影子 HEAD 的对象在真实仓库里已经存在 ——
    `git branch <tmp> <range_to>` + `git cherry-pick <base>..<tmp>` 即可，不需要
    fetch/clone，也不 rebase 改写历史。

    ## 与 apply 的关系（必须说清，否则用户会撞墙）

    这是 apply 的**替代路径**，不是它的后续动作：apply 已经把内容写进真实工作区之后，
    cherry-pick 同一批改动会因为"文件已存在/已改写"直接中止（实测）。所以：

    * 影子里有未应用改动时 → 可以"应用并迁移提交"，一次拿到内容 + 历史；
    * 已经 apply 过 → 提交历史已在导出的 patch 里（`meta.unmigrated.patch_dir`），
      此时返回 `already_applied` 并指出 patch 位置，而不是让 cherry-pick 撞一半。

    四道闸门：① 没有回合在跑 ② 真实仓库分支/HEAD 未漂移（除非 force）
    ③ 待迁移提交碰到的文件没有未提交改动/未跟踪同名文件 ④ 提交不得触碰密钥路径。
    """
    real_root = Path(real_root).resolve()
    async with _lock(project_id):
        meta = load_meta(project_id)
        worktree = _worktree_of(project_id, meta)
        if not meta or not worktree.is_dir():
            return {"ok": False, "error": "shadow_not_ready"}
        if turn_active(project_id):
            return {"ok": False, "error": "shadow_busy"}
        drift = repo_drift(real_root, meta)
        if drift and not force:
            return {"ok": False, "error": "shadow_repo_drift", "drift": drift}

        recorded = meta.get("unmigrated") if isinstance(meta.get("unmigrated"), dict) else None
        if recorded:
            # 已经 apply 过：内容已在项目里，历史在 patch 里。硬迁只会冲突。
            return {
                "ok": False,
                "error": "already_applied",
                "patch_dir": str(recorded.get("patch_dir") or ""),
                "commits": int(recorded.get("commits") or 0),
                "hint": (
                    "内容已经应用到项目，提交历史已导出为 patch；"
                    "用 `git am`（或 `git apply`）把它们接到你的分支上"
                ),
            }

        base_commit = str(meta.get("base_commit") or "")
        if not base_commit:
            return {"ok": False, "error": "no_base_commit"}
        shadow_head = _git_out(worktree, "rev-parse", "HEAD")
        if not shadow_head:
            return {"ok": False, "error": "shadow_head_unreadable"}
        range_from, range_to = base_commit, shadow_head
        ahead = _git_count(worktree, f"{range_from}..{range_to}")
        if ahead <= 0:
            return {"ok": False, "error": "no_commits", "commits": 0}

        touched = _git_lines(worktree, "diff", "--name-only", f"{range_from}..{range_to}")
        secret_touched = [rel for rel in touched if is_secret_path(rel)]
        if secret_touched:
            return {
                "ok": False,
                "error": "secret_paths_in_commits",
                "paths": secret_touched[:20],
                "hint": (
                    "待迁移的提交里含密钥文件；迁移会把它们写进真实仓库历史。"
                    "请先在影子里改写/移除这些提交，或放弃迁移改用 patch 自行处理"
                ),
            }

        # 真实工作区必须"不挡路"：只要求**待迁移提交碰到的文件**没有未提交改动、
        # 也没有同名未跟踪文件（cherry-pick 会因为"文件已存在"直接中止）。
        blocked_paths: set[str] = set(touched)
        dirty = set(wt.dirty_tracked_paths(real_root))
        overlap = sorted(dirty & blocked_paths)
        untracked_overlap = sorted(set(wt.untracked_paths(real_root)) & blocked_paths)
        if overlap or untracked_overlap:
            return {
                "ok": False,
                "error": "dirty_worktree",
                "paths": sorted(set(overlap) | set(untracked_overlap))[:20],
                "hint": (
                    "真实项目里这些文件有未提交改动（或未跟踪同名文件），与待迁移的提交冲突；"
                    "先提交/stash/清理它们，或改用导出的 patch"
                ),
            }
        if _cherry_pick_in_progress(real_root):
            return {
                "ok": False,
                "error": "cherry_pick_in_progress",
                "hint": "上一次迁移停在冲突处；先 `git cherry-pick --continue` 或调用 abort",
            }

        token = f"{int(time.time() * 1000)}-{os.getpid()}"
        branch = f"chiron/shadow-{token}"
        before_head, before_branch = wt.repo_state(real_root)
        journal_dir = project_shadow_dir(project_id) / "journal" / "migrate" / token
        try:
            journal_dir.mkdir(parents=True, exist_ok=True)
            (journal_dir / "before.json").write_text(
                json.dumps(
                    {
                        "token": token,
                        "branch": branch,
                        "before_head": before_head,
                        "before_branch": before_branch,
                        "shadow_head": shadow_head,
                        "range_from": range_from,
                        "range_to": range_to,
                        "commits": ahead,
                        "at": time.time(),
                    },
                    ensure_ascii=False,
                    indent=2,
                ),
                encoding="utf-8",
            )
        except OSError as exc:
            return {"ok": False, "error": f"journal_write_failed: {exc}"}

        # 影子私有 gitdir：alternates 只读取真实对象库，影子内新提交的对象写在
        # 影子自己的 objects 里，真实仓库还看不到。先用本地 fetch 把对象搬进真实
        # 仓库（写临时 ref 以便 upload-pack 发送，随后清理），再建临时分支。
        fetch_ref = f"refs/chiron/fetch-{token}"
        fetched = wt._git(  # noqa: SLF001
            real_root,
            "fetch",
            "--no-tags",
            str(worktree),
            f"HEAD:{fetch_ref}",
            check=False,
            # _git_env 默认禁用所有协议（GIT_ALLOW_PROTOCOL=""）；本地路径 fetch
            # 走 file 协议，这里只对这一次对象搬运显式放开。
            extra_config=(("protocol.file.allow", "always"),),
            # _git_env 的 GIT_ALLOW_PROTOCOL="" 是协议白名单上限（优先于 config），
            # 这里只在这一次本地对象搬运中放开 file 协议。
            extra_env={"GIT_ALLOW_PROTOCOL": "file"},
        )
        if fetched.returncode != 0:
            return {
                "ok": False,
                "error": "fetch_failed",
                "detail": fetched.stderr.decode("utf-8", errors="replace").strip(),
            }
        have = wt._git(  # noqa: SLF001
            real_root, "cat-file", "-e", f"{range_to}^{{commit}}", check=False
        )
        if have.returncode != 0:
            wt._git(real_root, "update-ref", "-d", fetch_ref, check=False)  # noqa: SLF001
            return {
                "ok": False,
                "error": "fetch_failed",
                "detail": "shadow commit objects are not visible in real repo after fetch",
            }
        wt._git(real_root, "update-ref", "-d", fetch_ref, check=False)  # noqa: SLF001

        # 临时分支指向**区间末端**（不是当前影子 HEAD：HEAD 可能已被 apply 推进）。
        created = wt._git(real_root, "branch", branch, range_to, check=False)  # noqa: SLF001
        if created.returncode != 0:
            return {
                "ok": False,
                "error": "branch_failed",
                "detail": created.stderr.decode("utf-8", errors="replace").strip(),
            }
        pick = wt._git(  # noqa: SLF001
            real_root,
            "-c",
            "user.name=Chiron",
            "-c",
            "user.email=chiron@localhost",
            "cherry-pick",
            f"{range_from}..{branch}",
            check=False,
        )
        if pick.returncode != 0:
            conflicts = [
                line
                for line in _git_lines(real_root, "diff", "--name-only", "--diff-filter=U")
                if line
            ]
            meta["migration"] = {
                "token": token,
                "branch": branch,
                "before_head": before_head,
                "at": time.time(),
            }
            _save_meta(project_id, meta)
            return {
                "ok": False,
                "error": "cherry_pick_conflict",
                "branch": branch,
                "token": token,
                "conflicts": conflicts,
                "detail": pick.stderr.decode("utf-8", errors="replace").strip()[:2000],
                "hint": "解决冲突后自行 `git cherry-pick --continue`，或调用 abort 放弃（临时分支会保留）",
            }

        # 成功：临时分支没用了（内容已经在当前分支上），删掉；漂移基线跟着真实 HEAD 走。
        wt._git(real_root, "branch", "-D", branch, check=False)  # noqa: SLF001
        head, branch_now = wt.repo_state(real_root)
        meta["base_head"] = head
        meta["base_branch"] = branch_now
        # 迁移把内容也搬过来了 ⇒ 影子 diff 的基准（`diff_file` 读 base_commit:path）
        # 应该指向迁移后的真实 HEAD，否则影子会一直显示"这些改动还没应用"。
        meta["base_commit"] = head
        meta.pop("unmigrated", None)
        meta.pop("migration", None)
        _save_meta(project_id, meta)
        try:
            base = mf.load_manifest(shadow_manifest_path(project_id))
            tracked = _tracked(real_root)
            if tracked is None:
                raise wt.ShadowError("tracked file list unavailable after migration")
            current = mf.scan(
                worktree,
                tracked,
                previous=base,
                fallback_root=lazy.fallback_for(meta),
                lazy=lazy.is_lazy(meta),
            )
            for rel in touched:
                entry = current.files.get(rel)
                if entry is None:
                    base.files.pop(rel, None)
                else:
                    base.files[rel] = entry
            mf.save_manifest(shadow_manifest_path(project_id), base)
        except Exception as exc:  # noqa: BLE001 — 基线同步失败只影响下一轮 diff 的显示
            logger.warning("shadow migrate: baseline refresh failed: %s", exc)
        return {"ok": True, "commits": ahead, "head": head, "branch": branch_now, "token": token}


async def abort_migration(real_root: Path, project_id: str) -> dict[str, Any]:
    """放弃一次失败的迁移：中止 cherry-pick 状态，删掉临时分支。

    **不做 `reset --hard`**：那会丢用户自己的提交。这里只收拾迁移自己留下的东西
    （cherry-pick 中间状态 + 临时分支），真实历史保持原样。
    """
    real_root = Path(real_root).resolve()
    async with _lock(project_id):
        meta = load_meta(project_id)
        if not meta:
            return {"ok": False, "error": "shadow_not_ready"}
        info = meta.get("migration") if isinstance(meta.get("migration"), dict) else None
        if not info:
            return {"ok": False, "error": "no_pending_migration"}
        branch = str(info.get("branch") or "")
        wt._git(real_root, "cherry-pick", "--abort", check=False)  # noqa: SLF001
        if branch:
            wt._git(real_root, "branch", "-D", branch, check=False)  # noqa: SLF001
        meta.pop("migration", None)
        _save_meta(project_id, meta)
        return {"ok": True, "branch": branch}


def _cherry_pick_in_progress(real_root: Path) -> bool:
    """真实仓库是否停在一次未完成的 cherry-pick 上。"""
    path = _git_out(real_root, "rev-parse", "--git-path", "CHERRY_PICK_HEAD")
    if not path:
        return False
    candidate = Path(path)
    if not candidate.is_absolute():
        candidate = real_root / candidate
    return candidate.exists()


def _git_out(cwd: Path, *args: str) -> str:
    proc = wt._git(cwd, *args, check=False)  # noqa: SLF001
    if proc.returncode != 0:
        return ""
    return proc.stdout.decode("ascii", errors="replace").strip()


def _git_lines(cwd: Path, *args: str) -> list[str]:
    proc = wt._git(cwd, *args, check=False)  # noqa: SLF001
    if proc.returncode != 0:
        return []
    return [
        line
        for line in proc.stdout.decode("utf-8", errors="replace").splitlines()
        if line.strip()
    ]


def _git_count(cwd: Path, revision_range: str) -> int:
    raw = _git_out(cwd, "rev-list", "--count", revision_range)
    try:
        return int(raw or 0)
    except ValueError:
        return 0


async def active_root(real_root: Path, project_id: str, *, workspace_mode: str) -> str:
    """返回工具实际应该使用的根：shadow 就绪时是 worktree，否则真实项目根。"""
    if (workspace_mode or "").strip().lower() != "shadow":
        return str(real_root)
    meta = load_meta(project_id)
    worktree = _worktree_of(project_id, meta)
    if meta and worktree.is_dir():
        return str(worktree)
    return str(real_root)


def diff_file(real_root: Path, project_id: str, rel: str) -> dict[str, Any]:
    """返回单个文件的 unified diff（基于 base commit / 空文件）。"""
    import difflib

    meta = load_meta(project_id)
    worktree = _worktree_of(project_id, meta)
    if not meta or not worktree.is_dir():
        return {"error": "shadow_not_ready"}
    normalized = rel.replace("\\", "/").strip("/")
    if not normalized or normalized.startswith("../"):
        return {"error": "unsafe path"}
    current_path = worktree / normalized
    if not current_path.is_file() and lazy.is_lazy(meta):
        # 懒模式未物化：影子目录里没有这个文件，但"当前内容"就是真实仓库那份。
        real = lazy.real_of(meta)
        if real is not None and (real / normalized).is_file():
            current_path = real / normalized
    base_commit = str(meta.get("base_commit") or "")

    # 先**只问大小**，不读内容：这是可以避免大文件把内存打满的唯一时机。
    # 当前侧 stat、基线侧 `cat-file -s`（只回字节数，不回 blob）。
    current_size = 0
    if current_path.is_file():
        try:
            current_size = current_path.stat().st_size
        except OSError as exc:
            return {"error": str(exc)}
    base_size = 0
    if base_commit:
        try:
            sized = wt._git(  # noqa: SLF001 — 同包内部复用受控 git 调用
                worktree, "cat-file", "-s", f"{base_commit}:{normalized}", check=False
            )
            if sized.returncode == 0:
                base_size = int(sized.stdout.decode("ascii", errors="replace").strip() or 0)
        except Exception:  # noqa: BLE001 — 探测失败就按 0 处理，后面还有二进制检测兜底
            base_size = 0
    oversized = max(current_size, base_size)
    if oversized > MAX_DIFF_BYTES:
        return {
            "path": normalized,
            "binary": False,
            "diff": "",
            "too_large": True,
            "size": oversized,
            "limit": MAX_DIFF_BYTES,
            "sensitive": is_secret_path(normalized),
        }

    base_text = ""
    if base_commit:
        try:
            proc = wt._git(  # noqa: SLF001 — 同包内部复用受控 git 调用
                worktree,
                "show",
                f"{base_commit}:{normalized}",
                check=False,
            )
            if proc.returncode == 0:
                base_text = proc.stdout.decode("utf-8", errors="replace")
        except Exception:  # noqa: BLE001
            base_text = ""
    try:
        current_bytes = current_path.read_bytes() if current_path.is_file() else b""
    except OSError as exc:
        return {"error": str(exc)}
    if b"\0" in current_bytes or b"\0" in base_text.encode("utf-8", errors="replace"):
        return {"path": normalized, "binary": True, "diff": ""}
    current_text = current_bytes.decode("utf-8", errors="replace")
    diff = "".join(
        difflib.unified_diff(
            base_text.splitlines(keepends=True),
            current_text.splitlines(keepends=True),
            fromfile=f"a/{normalized}",
            tofile=f"b/{normalized}",
        )
    )
    return {
        "path": normalized,
        "binary": False,
        "diff": diff,
        "sensitive": is_secret_path(normalized),
    }
