"""组合（Composition）运行准入 —— 把会话选择的组合映射为运行时 ``ModeConfig``（S1）。

准入本身是纯函数（不触碰 DB，便于单测与复用）；会话已持久化三列的读取收敛在
``hydrate_task_composition`` 里，由 ``AgentRuntime.run`` 在准入前调用：网关路径已有
快照时直接沿用，其它入口（直连引擎、自动续跑、接管等）按会话归属作用域补合成同一
形状的快照。准入仍是三步：

1. 开关关闭（``composition_switch_enabled=False``）或会话未选组合 → 原样返回旧
   ``ModeConfig``（零行为变化，旧会话继续走 ``llm_config.mode`` 兼容路径）；
2. 用服务端分层声明重新解析 ``composition_id``，并重算 fingerprint / revision / kernel，
   与调用方带来的会话快照逐项比对（约束 K2：不信任快照里的展示字段）；
3. 任何诊断（未知 id、冲突、内核不可用、快照不一致）→ 拒绝本轮（fail-closed），由
   runtime 产出终态 ``error`` 事件，而不是静默降级到更宽的旧模式。

工具面以组合解析结果为准（``include_tools = composition.tools``，``extra_tools`` 清空）。
``_get_core_tools`` 在该基础上固定附加平台交互工具（``tool_search`` / ``ask_user``），并把
组合工具面作为硬上限写入工具上下文（``composition_tool_ceiling``）：``tool_search`` 只在上限
内发现，按需激活集合在过滤时再与上限取交集（内置 standard/code 仍与旧 mode 等价）。
"""

from __future__ import annotations

import logging
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from typing import Any

from app.agent.modes import AgentMode, ModeConfig, get_mode_config
from app.composition import kernels
from app.composition.resolver import Diagnostic, resolve_composition
from app.composition.schema import CompositionSpec, ResolvedComposition
from app.config import settings

logger = logging.getLogger(__name__)

#: 工作台上下文中携带会话组合快照的键（网关解析后注入；客户端同名伪造字段由网关删除）。
WORKBENCH_KEY = "composition"


@dataclass(frozen=True)
class Admission:
    """准入结果。``mode_cfg`` 为 None 表示拒绝本轮（诊断非空）。"""

    mode_cfg: ModeConfig | None
    composition: ResolvedComposition | None = None
    diagnostics: tuple[Diagnostic, ...] = ()
    fingerprint: str = ""

    @property
    def ok(self) -> bool:
        """True 表示本轮可继续执行（含开关关闭/未选组合的直通）。"""
        return self.mode_cfg is not None and not self.diagnostics


def _reject(diagnostics: tuple[Diagnostic, ...]) -> Admission:
    return Admission(mode_cfg=None, composition=None, diagnostics=diagnostics)


def _int_or_none(value: Any) -> int | None:
    if value is None or isinstance(value, bool):
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def apply_to_mode_cfg(mode_cfg: ModeConfig, composition: ResolvedComposition) -> ModeConfig:
    """把已解析组合投影成管线上既有的 ``ModeConfig``（persona / 上下文 / 工具 / 压缩）。

    ``mode`` 枚举只用于事件、日志与旧字段兼容：只有内置 ``code`` 组合映射到
    ``AgentMode.CODE``，其余（含未来的自定义组合）映射到 ``NORMAL``；真正生效的是
    组合的工具面、persona 与开关。``compaction`` 策略沿用原 ``mode_cfg``（组合 schema
    尚未表达该字段）。
    """
    return replace(
        mode_cfg,
        mode=AgentMode.CODE if composition.id == "code" else AgentMode.NORMAL,
        persona=composition.persona,
        include_context=composition.include_context,
        include_tools=frozenset(composition.tools),
        extra_tools=frozenset(),
        enable_compaction=composition.enable_compaction,
    )


def admit_selection(
        mode_cfg: ModeConfig,
        selection: Any,
        *,
        deployment: Sequence[CompositionSpec] = (),
        tenant: Sequence[CompositionSpec] = (),
        user: Sequence[CompositionSpec] = (),
        available_kernels: frozenset[str] | None = None,
) -> Admission:
    """按分层声明解析 ``selection["id"]`` 并重算摘要；任何不一致都拒绝本轮。"""
    if available_kernels is None:
        available_kernels = kernels.available_kernels()
    if not isinstance(selection, Mapping):
        return _reject((Diagnostic("unknown_composition", "会话组合快照不是对象", ref="composition"),))
    raw_id = selection.get("id")
    if not isinstance(raw_id, str) or not raw_id.strip():
        return _reject((Diagnostic("unknown_composition", "会话组合快照缺少 id", ref="composition"),))
    cid = raw_id.strip()
    resolution = resolve_composition(
        cid,
        deployment=deployment,
        tenant=tenant,
        user=user,
        available_kernels=available_kernels,
    )
    comp = resolution.composition
    if comp is None or not resolution.ok:
        diags = resolution.diagnostics or (
            Diagnostic("unknown_composition", "组合无法解析", ref=cid),
        )
        return _reject(tuple(diags))
    problems: list[Diagnostic] = []
    revision = _int_or_none(selection.get("composition_revision"))
    if revision is not None and revision != comp.revision:
        problems.append(
            Diagnostic("conflict", "快照 revision 与服务端解析不一致", ref="composition_revision")
        )
    kernel = selection.get("kernel")
    if isinstance(kernel, str) and kernel and kernel != comp.kernel:
        problems.append(Diagnostic("conflict", "快照 kernel 与服务端解析不一致", ref="kernel"))
    expected_fp = selection.get("fingerprint")
    if isinstance(expected_fp, str) and expected_fp and expected_fp != comp.fingerprint:
        problems.append(
            Diagnostic("conflict", "快照 fingerprint 与服务端重算结果不一致", ref="fingerprint")
        )
    if problems:
        return _reject(tuple(problems))
    return Admission(
        mode_cfg=apply_to_mode_cfg(mode_cfg, comp),
        composition=comp,
        fingerprint=comp.fingerprint,
    )


def admit_task_mode_cfg(task: Any, mode_cfg: ModeConfig | None = None) -> Admission:
    """``AgentRuntime.run`` 的入口：读工作台上下文里的会话组合快照并准入。

    返回 ``mode_cfg=None`` 时调用方必须产出终态拒绝事件并结束本轮（fail-closed）。
    """
    if mode_cfg is None:
        mode_cfg = get_mode_config((getattr(task, "llm_config", None) or {}).get("mode"))
    if not settings.composition_switch_enabled:
        return Admission(mode_cfg=mode_cfg)
    wb = getattr(task, "workbench_context", None)
    if not isinstance(wb, Mapping):
        return Admission(mode_cfg=mode_cfg)
    selection = wb.get(WORKBENCH_KEY)
    if selection is None:
        # 旧会话没有组合选择：继续走 mode 兼容路径（K8 / K15）。
        return Admission(mode_cfg=mode_cfg)
    return admit_selection(mode_cfg, selection)


async def hydrate_task_composition(task: Any, *, pool: Any | None = None) -> bool:
    """无 Go 快照的入口：按会话已持久化的三列合成 ``workbench_context['composition']``。

    返回 True 表示注入了快照（任务工作台上下文已被替换为带快照的新 dict）。以下情况
    一律不改动：开关关闭、子代理（``subagent_depth > 0``，继承父级快照）、已有快照
    （网关路径，客户端伪造字段已在网关侧删除）、缺会话归属、未选组合、会话不存在、
    读库失败。读取按完整归属作用域（tenant + user + session）过滤，跨租户读不到。
    """
    if not settings.composition_switch_enabled:
        return False
    depth = getattr(task, "subagent_depth", 0)
    if isinstance(depth, int) and depth > 0:
        return False
    wb = getattr(task, "workbench_context", None)
    if not isinstance(wb, Mapping) or WORKBENCH_KEY in wb:
        return False
    session_id = str(getattr(task, "session_id", "") or "")
    user_id = str(getattr(task, "user_id", "") or "")
    raw_tenant = getattr(task, "tenant_id", 0)
    if isinstance(raw_tenant, bool):
        return False
    try:
        tenant_id = int(raw_tenant or 0)
    except (TypeError, ValueError):
        return False
    if not session_id or not user_id or tenant_id <= 0:
        return False
    try:
        if pool is None:
            from app.db import get_pool

            pool = get_pool()
        if pool is None:
            return False
        from app.composition.store import load_session_composition

        selected = await load_session_composition(
            pool, session_id=session_id, tenant_id=tenant_id, user_id=user_id
        )
    except Exception as exc:  # noqa: BLE001 — 读库失败与网关口径一致：按未选择处理
        logger.warning("Composition hydrate skipped (session=%s): %s", session_id, exc)
        return False
    if selected is None or not selected.composition_id:
        return False
    selection: dict[str, Any] = {"id": selected.composition_id}
    if selected.composition_revision:
        selection["composition_revision"] = selected.composition_revision
    if selected.kernel:
        selection["kernel"] = selected.kernel
    hydrated = dict(wb)
    hydrated[WORKBENCH_KEY] = selection
    task.workbench_context = hydrated
    return True
