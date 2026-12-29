"""xerj 会话自动索引 —— 打开项目时在后台把工作区喂给 xerj。

此前全仓库没有任何 ``xerj autoindex`` 调用：xerj 服务能起来、``use_capability`` 能列出
25 项能力，但 catalog 为空，编码模式下的 ``xerj_code_search`` / ``xerj_def`` 永远返回空。
这里在会话绑定项目根（runtime 每轮设置工具上下文）时补上这一步：

* **后台线程**：不阻塞回合；同一目录在进程内只尝试一次，失败按冷却退避；
* **稳定前缀**：``--prefix`` 默认是全局共享的 ``ax``，xerj 拒绝同一 prefix 指向不同
  目录（见 ``xerj autoindex --help``），因此按目录路径哈希派生 ``chiron-<hash>``，
  一个项目一个前缀；
* **只读边界**：``--disable-feedback`` + ``XERJ_DISABLE_FEEDBACK=true``，与内置插件
  同一口径，不触发 field report 出站；Windows 上不弹控制台窗口；
* **失败隔离**：找不到二进制、端点不可达、退出码非 0 都只记日志，不影响对话主链。
  退出码 0 / 3（completed-with-junk）都算已完成；4（待决策）等其余情况退避重试。
"""

from __future__ import annotations

import hashlib
import logging
import os
import socket
import subprocess
import threading
import time
from pathlib import Path
from urllib.parse import urlparse

from app.config import settings
from app.plugins.builtin import XERJ_DEFAULT_URL, builtin_plugins

logger = logging.getLogger(__name__)

#: 进程内状态：进行中的 key、已成功的 key、最近一次失败时间（单调时钟）。
#: key 用 normcase 后的路径，Windows 下大小写不同视为同一目录。
#: ``_dirty``：索引完成后又发生写入的根（或 build 期间被写入的根），``is_index_ready``
#: 会因它返回 False，worker 退出前会看到它并再排一次增量索引。
#: ``_epoch``：forget 时自增，旧线程完成后据此丢弃自己的状态更新。
_lock = threading.Lock()
_inflight: set[str] = set()
_indexed: set[str] = set()
_dirty: set[str] = set()
_failed_at: dict[str, float] = {}
_epoch: dict[str, int] = {}

#: 失败（端点不可达 / 退出码非 0 / 异常）后的冷却秒数，避免每轮都起一次 CLI。
_RETRY_BACKOFF_SECS = 300.0
#: 端点探测超时；只在后台线程里阻塞。
_PROBE_TIMEOUT_SECS = 1.0
#: CLI 自身有 10 分钟预算门（默认 ``--max-minutes 10``），这里给一个宽松的兜底上限。
_AUTOINDEX_TIMEOUT_SECS = 3600.0
#: xerj 的退出码：0 = 正常完成；3 = completed-with-junk / completed-with-files-removed，
#: ``autoindex --help`` 明确要求「Treat 0 and 3 alike as a finished run」。
_SUCCESS_CODES = frozenset({0, 3})


def _autoindex_enabled() -> bool:
    return bool(getattr(settings, "xerj_autoindex_enabled", True))


def _normalize_root(project_root: str) -> str:
    """把项目根规约为真实目录的绝对路径；空串 / 不存在 / 非目录一律返回 ""。"""
    raw = str(project_root or "").strip()
    if not raw:
        return ""
    try:
        resolved = Path(raw).expanduser().resolve()
    except OSError:
        return ""
    return str(resolved) if resolved.is_dir() else ""


def _state_key(root: str) -> str:
    return os.path.normcase(root)


def _prefix_for(root: str) -> str:
    """按目录派生稳定且互不为前缀的 xerj 索引前缀（只含 ``[a-z0-9-]``）。"""
    digest = hashlib.sha1(_state_key(root).encode("utf-8", errors="replace")).hexdigest()[:12]
    return f"chiron-{digest}"


def prefix_for_root(root: str) -> str:
    """公开的 prefix 派生入口：自动索引与查询注入必须用同一算法。

    ``use_capability`` 在调用 xerj 查询工具（xerj_def/xerj_search/...）且未显式给
    ``prefix``/``index`` 时，会补上当前项目根的 prefix —— 否则 xerj 默认搜 ``ax-*``，
    而 ``_run_autoindex`` 写的是 ``chiron-<hash>``，索引永远查不到。
    空串/不存在/非目录返回 ``""``。
    """
    normalized = _normalize_root(root)
    return _prefix_for(normalized) if normalized else ""


def _xerj_command() -> str | None:
    """复用内置插件的二进制解析顺序：``CHIRON_XERJ_BIN`` → 随包 resources → PATH。"""
    for plugin in builtin_plugins():
        if plugin.name == "xerj":
            return plugin.resolve_command()
    return None


def _endpoint_reachable(url: str) -> bool:
    """TCP 探活 xerj 的 ES-compat 端点；解析失败/连接失败只当不可达。"""
    try:
        parsed = urlparse(url)
        host = parsed.hostname or "127.0.0.1"
        port = parsed.port or (443 if parsed.scheme == "https" else 80)
        with socket.create_connection((host, port), timeout=_PROBE_TIMEOUT_SECS):
            return True
    except (OSError, ValueError):
        return False


def _is_lazy_shadow_root() -> bool:
    """当前上下文指向未物化的懒拷贝影子时返回 True。

    懒拷贝影子的 tracked 文件只在读时从真实仓库回退，磁盘上并没有整棵树；
    ``xerj autoindex`` 只能看到写到影子里的那几个文件，索引出来是残的，因此跳过
    这次索引，等 ``materialize_all`` 转 full 后再由会话排程。
    """
    try:
        from app.tools.context import get_tool_context

        shadow_root = str(get_tool_context("shadow_root", "") or "")
        if not shadow_root:
            return False
        project_id = str(get_tool_context("project_id", "") or "")
        if not project_id:
            return False
        from app.shadow import lazy as shadow_lazy
        from app.shadow.manager import load_meta

        meta = load_meta(project_id)
        return bool(meta) and shadow_lazy.is_lazy(meta)
    except Exception:  # noqa: BLE001 — 判定失败按“不是懒影子”处理，走原逻辑
        return False


def _remember_failure(key: str) -> None:
    with _lock:
        _failed_at[key] = time.monotonic()


def is_lazy_shadow_root() -> bool:
    """对外公开的懒拷贝影子判定：未物化的影子根不建索引、也不路由 xerj。"""
    return _is_lazy_shadow_root()


def is_index_ready(project_root: str) -> bool:
    """该根在本进程内是否已完成一次索引且此后没有写入（dirty）。

    编码模式的 ``grep_files`` 只在 ready 时把查询路由到 xerj；正在进行/失败/脏的根
    直接回退 ripgrep/Python，避免对着过期索引返回假“无匹配”。
    """
    root = _normalize_root(project_root)
    if not root:
        return False
    key = _state_key(root)
    with _lock:
        return key in _indexed and key not in _dirty


def mark_dirty(project_root: str) -> bool:
    """写操作之后把当前根标脏并排一次增量重建；返回是否起了后台任务。

    仅对**已经被跟踪过**的根生效（已索引 / 正在索引 / 已标脏）：普通写操作不应该
    顺手给任意目录建索引。未跟踪的根返回 False，路径由会话启动时的
    ``maybe_schedule_autoindex`` 负责首次建立。
    """
    if not _autoindex_enabled():
        return False
    root = _normalize_root(project_root)
    if not root:
        return False
    key = _state_key(root)
    with _lock:
        if key not in _indexed and key not in _inflight and key not in _dirty:
            return False
        _indexed.discard(key)
        _dirty.add(key)
    return maybe_schedule_autoindex(root)


def _forget_key(root: str, key: str) -> None:
    """清掉一个根的进程内状态（不删远端索引）。"""
    with _lock:
        _epoch[key] = _epoch.get(key, 0) + 1
        _indexed.discard(key)
        _dirty.discard(key)
        _failed_at.pop(key, None)


def _remove_index_worker(root: str, key: str, epoch: int) -> None:
    """后台调用 ``xerj autoindex remove`` 清掉该根的索引；失败只记日志。"""
    try:
        exe = _xerj_command()
        if not exe:
            return
        url = (getattr(settings, "xerj_mcp_url", "") or "").strip() or XERJ_DEFAULT_URL
        if not _endpoint_reachable(url):
            return
        cmd = [
            exe,
            "--disable-feedback",
            "autoindex",
            "remove",
            "--prefix",
            _prefix_for(root),
            "--root",
            root,
            "--yes",
            "--url",
            url,
            "--quiet",
        ]
        proc = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=120.0,
            env={**os.environ, "XERJ_DISABLE_FEEDBACK": "true"},
            check=False,
            creationflags=(
                int(getattr(subprocess, "CREATE_NO_WINDOW", 0)) if os.name == "nt" else 0
            ),
        )
        if proc.returncode not in _SUCCESS_CODES:
            detail = str(getattr(proc, "stderr", "") or getattr(proc, "stdout", "") or "")
            logger.warning(
                "xerj autoindex remove 失败：root=%s code=%s detail=%s",
                root,
                proc.returncode,
                detail.strip()[-300:] or "(no output)",
            )
    except Exception as exc:  # noqa: BLE001 — 清理是旁路，不能影响影子操作
        logger.warning(
            "xerj autoindex remove 异常：root=%s %s: %s",
            root,
            type(exc).__name__,
            str(exc)[:200],
        )


def forget_root(project_root: str, *, remove_remote: bool = True) -> bool:
    """丢弃某个根的索引状态；可选后台清理该根的 xerj 索引。

    影子被丢弃 / 重建 / 被 GC 时调用：旧索引不能继续留在 xerj 里被查到，
    ``prefix_for_root`` 同路径复用时会读到过期文档。路径不要求仍然存在。
    """
    raw = str(project_root or "").strip()
    if not raw:
        return False
    try:
        resolved = Path(raw).expanduser().resolve()
    except OSError:
        return False
    if not resolved.is_dir():
        # 影子目录可能已经被移除；仍用原始路径参与哈希（不能因不存在就放弃清理）。
        resolved = Path(raw).expanduser().absolute()
    root = str(resolved)
    key = _state_key(root)
    with _lock:
        tracked = key in _indexed or key in _dirty or key in _inflight
    _forget_key(root, key)
    if remove_remote and tracked and _autoindex_enabled():
        epoch = _epoch.get(key, 0)
        try:
            threading.Thread(
                target=_remove_index_worker,
                args=(root, key, epoch),
                name="xerj-remove-index",
                daemon=True,
            ).start()
        except Exception as exc:  # noqa: BLE001 — 起线程失败只记日志
            logger.warning("xerj autoindex remove 线程启动失败：root=%s %s", root, exc)
    return True


def _run_autoindex(root: str, key: str, *, epoch: int | None = None) -> None:
    """后台线程主体：执行一次 ``xerj autoindex``；任何失败都不向外抛。

    开始时清掉 ``_dirty``（本次构建覆盖调用时刻的磁盘状态）；构建期间发生的新写入
    会再次把它加回 ``_dirty``，由 worker 在 finally 里看到并再排一轮。
    """
    with _lock:
        _dirty.discard(key)
    try:
        exe = _xerj_command()
        if not exe:
            logger.info("xerj autoindex 跳过：未找到 xerj 可执行文件（root=%s）", root)
            _remember_failure(key)
            return
        url = (getattr(settings, "xerj_mcp_url", "") or "").strip() or XERJ_DEFAULT_URL
        if not _endpoint_reachable(url):
            logger.info("xerj autoindex 跳过：端点不可达 %s（root=%s）", url, root)
            _remember_failure(key)
            return
        prefix = _prefix_for(root)
        cmd: list[str] = [
            exe,
            "--disable-feedback",
            "autoindex",
            root,
            "--url",
            url,
            "--prefix",
            prefix,
            # 无人值守：只输出错误和最终结果，遇到需要决策的规模门时输出 JSON 并 exit 4。
            "--quiet",
        ]
        env = os.environ.copy()
        env["XERJ_DISABLE_FEEDBACK"] = "true"
        creationflags = (
            int(getattr(subprocess, "CREATE_NO_WINDOW", 0)) if os.name == "nt" else 0
        )
        logger.info("xerj autoindex 开始：root=%s prefix=%s", root, prefix)
        # 显式关键字调用（不用 dict[str, object] 解包）：mypy 无法验证解包后的
        # 参数类型，会报 run() 的 overload 不匹配；同时保持各参数类型可见。
        proc = subprocess.run(
            cmd,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=_AUTOINDEX_TIMEOUT_SECS,
            env=env,
            check=False,
            creationflags=creationflags,
        )
        if proc.returncode in _SUCCESS_CODES:
            with _lock:
                current = _epoch.get(key, 0)
                if epoch is None or epoch == current:
                    _indexed.add(key)
                    _failed_at.pop(key, None)
            logger.info(
                "xerj autoindex 完成：root=%s code=%s",
                root,
                proc.returncode,
            )
            if str(getattr(proc, "stdout", "") or "").strip():
                logger.debug("xerj autoindex stdout: %s", str(proc.stdout).strip()[:400])
            return
        detail = str(getattr(proc, "stderr", "") or getattr(proc, "stdout", "") or "").strip()
        logger.warning(
            "xerj autoindex 失败：root=%s code=%s detail=%s",
            root,
            proc.returncode,
            detail[-400:] or "(no output)",
        )
        _remember_failure(key)
    except Exception as exc:  # noqa: BLE001 — 自动索引是能力增强，不能影响主流程
        logger.warning(
            "xerj autoindex 异常：root=%s %s: %s",
            root,
            type(exc).__name__,
            str(exc)[:200],
        )
        _remember_failure(key)


def maybe_schedule_autoindex(project_root: str, *, force: bool = False) -> bool:
    """会话绑定项目根时排程一次后台索引；返回是否真的启动了任务。

    幂等且非阻塞：同一目录已索引且未标脏 / 正在索引 / 冷却中都直接返回 False。
    ``force=True`` 跳过“已索引”与冷却判定（只给显式重建用，不绕过 inflight 去重）。
    """
    if not _autoindex_enabled():
        return False
    root = _normalize_root(project_root)
    if not root:
        return False
    if not force and _is_lazy_shadow_root():
        logger.debug("xerj autoindex 跳过：影子仍是懒拷贝（未物化）root=%s", root)
        return False
    key = _state_key(root)
    now = time.monotonic()
    with _lock:
        if key in _inflight:
            return False
        if not force and key in _indexed and key not in _dirty:
            return False
        failed_at = _failed_at.get(key)
        if not force and failed_at is not None and now - failed_at < _RETRY_BACKOFF_SECS:
            return False
        _inflight.add(key)
        epoch = _epoch.get(key, 0)

    def _worker() -> None:
        # 本次构建即将开始：清掉此前累积的 dirty（这次构建覆盖调用时刻的磁盘状态）。
        # 在 worker 入口清，而不是只依赖 _run_autoindex 入口清，保证 finally 的重排
        # 判定不依赖被调用实现（测试替身/未来替换）是否执行了清理，避免无限重排。
        with _lock:
            _dirty.discard(key)
        try:
            _run_autoindex(root, key, epoch=epoch)
        finally:
            with _lock:
                _inflight.discard(key)
                reschedule = key in _dirty and _epoch.get(key, 0) == epoch
            if reschedule:
                # build 期间又有写入：立刻补一轮增量，而不是等下个回合。
                maybe_schedule_autoindex(root)

    try:
        threading.Thread(
            target=_worker,
            name="xerj-autoindex",
            daemon=True,
        ).start()
    except Exception as exc:  # noqa: BLE001 — 起线程失败只记日志
        with _lock:
            _inflight.discard(key)
        logger.warning("xerj autoindex 线程启动失败：root=%s %s", root, exc)
        return False
    return True
