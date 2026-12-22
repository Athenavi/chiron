"""组合解析器：继承叠加、单项收窄校验与 fail-closed 诊断。

解析顺序（每来源先按 id 找**整条**记录，先命中者胜）：
``builtin → deployment → tenant → user``，即越靠近用户的层优先级越高。

继承语义（用户确认）：
- **单层 extends**：基座自身不得再 extends（否则 ``extends_depth``）；
- **字段整替**：派生记录只覆盖自己声明的字段，不做列表合并；
- **收窄校验**：派生组合的工具面必须是基座工具面的子集，内核不得更换，否则
  ``policy_widening``；
- **显式同步**：``base_revision`` 与基座当前 revision 不一致时标 ``outdated``
  （S3 存储层在显式同步前保留旧快照；S0 解析层只报告，不静默改行为）。

未知引用一律 fail-closed：有诊断时 ``composition`` 为 ``None``，不返回半成品。
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from types import MappingProxyType

from app.composition.builtin import BUILTIN_COMPOSITIONS
from app.composition.schema import (
    KNOWN_KERNELS,
    SCHEMA_VERSION,
    CompositionSpec,
    ResolvedComposition,
)
from app.tools.groups import GROUPS, tools_covered, tools_in_groups

SOURCE_BUILTIN = "builtin"
SOURCE_DEPLOYMENT = "deployment"
SOURCE_TENANT = "tenant"
SOURCE_USER = "user"

#: 从低到高优先级；查同名记录时反向遍历（先命中者胜）。
LAYER_ORDER: tuple[str, ...] = (SOURCE_BUILTIN, SOURCE_DEPLOYMENT, SOURCE_TENANT, SOURCE_USER)

#: S0 默认只有原生内核可用；S2 起可用集合由内核注册表给出。
DEFAULT_AVAILABLE_KERNELS: frozenset[str] = frozenset({"native"})

#: 诊断码全集（供 API/UI 与测试共用）。
DIAGNOSTIC_CODES: Mapping[str, str] = MappingProxyType(
    {
        "unknown_composition": "组合或 extends 基座不存在",
        "unknown_group": "引用了未注册的工具组",
        "unknown_tool": "引用了未知工具",
        "unknown_kernel": "内核名不在声明层识别范围内",
        "capability_unsupported": "内核已识别但当前部署不可用或能力不匹配",
        "conflict": "同一来源层存在重复的组合 id，或同一工具同时出现在 tool_include 与 tool_exclude",
        "extends_cycle": "组合继承成环（自己继承自己，或两层互指）",
        "extends_depth": "超过单层 extends 限制",
        "policy_widening": "派生组合相对基座放宽了工具面或更换了内核",
    }
)


@dataclass(frozen=True)
class Diagnostic:
    """一条阻塞性诊断；``ref`` 指向出问题的 id/名称（可为空）。"""

    code: str
    message: str
    ref: str = ""


@dataclass(frozen=True)
class Resolution:
    """一次解析的结果。``ok`` 为真当且仅当没有诊断且有生效组合。"""

    composition: ResolvedComposition | None
    diagnostics: tuple[Diagnostic, ...] = ()
    outdated: bool = False

    @property
    def ok(self) -> bool:
        return self.composition is not None and not self.diagnostics


_Index = Mapping[str, Mapping[str, tuple[CompositionSpec, ...]]]


def _build_index(
        deployment: Sequence[CompositionSpec],
        tenant: Sequence[CompositionSpec],
        user: Sequence[CompositionSpec],
) -> _Index:
    buckets: dict[str, dict[str, list[CompositionSpec]]] = {source: {} for source in LAYER_ORDER}
    for spec in BUILTIN_COMPOSITIONS.values():
        buckets[SOURCE_BUILTIN].setdefault(spec.id, []).append(spec)
    for source, specs in (
            (SOURCE_DEPLOYMENT, deployment),
            (SOURCE_TENANT, tenant),
            (SOURCE_USER, user),
    ):
        for spec in specs:
            buckets[source].setdefault(spec.id, []).append(spec)
    return {
        source: {cid: tuple(items) for cid, items in ids.items()}
        for source, ids in buckets.items()
    }


def _pick(
        index: _Index, composition_id: str
) -> tuple[CompositionSpec | None, str, Diagnostic | None]:
    """按优先级查 id：返回 (记录, 来源层, 诊断)。同层重复视为冲突。"""
    for source in reversed(LAYER_ORDER):
        records = index[source].get(composition_id)
        if not records:
            continue
        if len(records) > 1:
            return (
                None,
                source,
                Diagnostic("conflict", f"来源层 {source} 存在重复的组合 id: {composition_id}", composition_id),
            )
        return records[0], source, None
    return None, "", None


def _validate_kernel(
        kernel: str, available_kernels: frozenset[str]
) -> list[Diagnostic]:
    if kernel not in KNOWN_KERNELS:
        return [Diagnostic("unknown_kernel", f"未知内核: {kernel}", kernel)]
    if kernel not in available_kernels:
        return [
            Diagnostic(
                "capability_unsupported",
                f"内核 {kernel} 在当前部署不可用（未安装或能力不匹配）",
                kernel,
            )
        ]
    return []


def _validate_refs(
        spec: CompositionSpec, known_tools: frozenset[str]
) -> tuple[list[Diagnostic], tuple[str, ...], tuple[str, ...], tuple[str, ...]]:
    """校验工具组/工具引用并返回规整后的 (groups, include, exclude)。"""
    diags: list[Diagnostic] = []
    groups = spec.tool_groups or ()
    include = spec.tool_include or ()
    exclude = spec.tool_exclude or ()

    for group_id in groups:
        if group_id not in GROUPS:
            diags.append(Diagnostic("unknown_group", f"未知工具组: {group_id}", group_id))
    for name in include:
        if name not in known_tools:
            diags.append(Diagnostic("unknown_tool", f"tool_include 引用了未知工具: {name}", name))
    for name in exclude:
        if name not in known_tools:
            diags.append(Diagnostic("unknown_tool", f"tool_exclude 引用了未知工具: {name}", name))
    # 工具面按「组 ∪ include，再减 exclude」计算；同一工具两边都出现时 exclude 会静默吞掉
    # include（尤其是派生记录继承了基座的 exclude 又显式 include 该工具）。这种自相矛盾的
    # 声明直接判冲突，而不是悄悄忽略——想重新启用被基座排除的工具，必须整替 tool_exclude。
    for name in sorted(set(include) & set(exclude)):
        diags.append(
            Diagnostic(
                "conflict",
                f"工具 {name} 同时出现在 tool_include 与 tool_exclude",
                name,
            )
        )
    return diags, groups, include, exclude


def _resolve_leaf(
        spec: CompositionSpec,
        source: str,
        *,
        available_kernels: frozenset[str],
        known_tools: frozenset[str],
) -> tuple[ResolvedComposition | None, list[Diagnostic]]:
    """解析没有 extends 的单条记录（根或已叠加的派生记录）。"""
    kernel = spec.kernel or "native"
    persona = None if spec.persona in (None, "") else spec.persona
    include_context = bool(spec.include_context) if spec.include_context is not None else True
    enable_compaction = (
        bool(spec.enable_compaction) if spec.enable_compaction is not None else True
    )

    diags = _validate_kernel(kernel, available_kernels)
    ref_diags, groups, include, exclude = _validate_refs(spec, known_tools)
    diags.extend(ref_diags)

    tools: frozenset[str] = frozenset()
    if not any(d.code in {"unknown_group"} for d in diags):
        tools = (tools_in_groups(groups) | frozenset(include)) - frozenset(exclude)

    if diags:
        return None, diags

    return (
        ResolvedComposition(
            id=spec.id,
            name=spec.name or spec.id,
            description=spec.description or "",
            kernel=kernel,
            persona=persona,
            include_context=include_context,
            enable_compaction=enable_compaction,
            tool_groups=groups,
            tool_include=include,
            tool_exclude=exclude,
            tools=tools,
            extends=spec.extends,
            base_revision=spec.base_revision,
            source=source,
            revision=spec.revision,
        ),
        [],
    )


def resolve_composition(
        composition_id: str,
        *,
        deployment: Sequence[CompositionSpec] = (),
        tenant: Sequence[CompositionSpec] = (),
        user: Sequence[CompositionSpec] = (),
        available_kernels: frozenset[str] = DEFAULT_AVAILABLE_KERNELS,
        known_tools: frozenset[str] | None = None,
) -> Resolution:
    """解析一个组合 id；失败时返回带诊断的 :class:`Resolution`（绝不抛异常）。"""
    known = known_tools if known_tools is not None else tools_covered()
    index = _build_index(deployment, tenant, user)

    spec, source, pick_diag = _pick(index, composition_id)
    if pick_diag is not None:
        return Resolution(None, (pick_diag,))
    if spec is None:
        return Resolution(
            None,
            (Diagnostic("unknown_composition", f"未知组合: {composition_id}", composition_id),),
        )

    if spec.extends is None:
        resolved, diags = _resolve_leaf(
            spec, source, available_kernels=available_kernels, known_tools=known
        )
        return Resolution(resolved, tuple(diags))

    # ── 单层 extends ─────────────────────────────────────────────────────────
    if spec.extends == spec.id:
        return Resolution(
            None,
            (Diagnostic("extends_cycle", f"组合 {spec.id} 不能继承自己", spec.id),),
        )

    base_spec, base_source, base_pick_diag = _pick(index, spec.extends)
    if base_pick_diag is not None:
        return Resolution(None, (base_pick_diag,))
    if base_spec is None:
        return Resolution(
            None,
            (
                Diagnostic(
                    "unknown_composition",
                    f"extends 指向未知组合: {spec.extends}",
                    spec.extends,
                ),
            ),
        )
    if base_spec.extends is not None:
        code = "extends_cycle" if base_spec.extends in (spec.id, base_spec.id) else "extends_depth"
        message = (
            f"组合继承成环: {spec.id} → {spec.extends} → {base_spec.extends}"
            if code == "extends_cycle"
            else f"仅支持单层 extends: 基座 {base_spec.id} 自身还继承自 {base_spec.extends}"
        )
        return Resolution(None, (Diagnostic(code, message, base_spec.id),))

    base_resolved, base_diags = _resolve_leaf(
        base_spec, base_source, available_kernels=available_kernels, known_tools=known
    )
    if base_resolved is None:
        return Resolution(
            None,
            tuple(base_diags) or (Diagnostic("conflict", f"基座 {base_spec.id} 解析失败", base_spec.id),),
        )

    # 字段整替：只有派生记录显式声明的字段才覆盖基座。
    merged = CompositionSpec(
        id=spec.id,
        schema_version=SCHEMA_VERSION,
        name=spec.name,
        description=spec.description,
        extends=spec.extends,
        base_revision=spec.base_revision,
        kernel=spec.kernel if spec.kernel is not None else base_resolved.kernel,
        persona=spec.persona if spec.persona is not None else base_resolved.persona,
        include_context=(
            spec.include_context if spec.include_context is not None else base_resolved.include_context
        ),
        enable_compaction=(
            spec.enable_compaction
            if spec.enable_compaction is not None
            else base_resolved.enable_compaction
        ),
        tool_groups=(
            spec.tool_groups if spec.tool_groups is not None else base_resolved.tool_groups
        ),
        tool_include=(
            spec.tool_include if spec.tool_include is not None else base_resolved.tool_include
        ),
        tool_exclude=(
            spec.tool_exclude if spec.tool_exclude is not None else base_resolved.tool_exclude
        ),
        revision=spec.revision,
    )
    resolved, diags = _resolve_leaf(
        merged, source, available_kernels=available_kernels, known_tools=known
    )
    if resolved is None:
        return Resolution(None, tuple(diags))

    # 收窄校验：内核不得更换；工具面必须是基座工具面的子集。
    narrow_diags: list[Diagnostic] = []
    if resolved.kernel != base_resolved.kernel:
        narrow_diags.append(
            Diagnostic(
                "policy_widening",
                f"派生组合不得更换内核（{base_resolved.kernel} → {resolved.kernel}）",
                "kernel",
            )
        )
    for name in sorted(resolved.tools - base_resolved.tools):
        narrow_diags.append(
            Diagnostic(
                "policy_widening",
                f"派生组合不能放宽工具面: {name} 不在基座 {base_resolved.id} 的工具集内",
                name,
            )
        )
    outdated = spec.base_revision is not None and spec.base_revision != base_spec.revision
    if narrow_diags:
        return Resolution(None, tuple(narrow_diags), outdated=outdated)
    return Resolution(resolved, (), outdated=outdated)
