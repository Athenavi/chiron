"""S0：组合声明层 / 工具分组 / 内置逐字节等价 / 解析器诊断。

守门目标：
1. 内置组合 standard/code 的工具面、persona、上下文/压缩开关与历史
   ``modes.py`` 的 normal/code 逐字节一致（用户确认的 S0 门槛）；
2. 声明记录只接受字段白名单，任何未知字段/非法类型 fail-closed；
3. 工具分组互不重叠并覆盖全部静态内置工具；
4. 单层 extends + 字段整替 + 收窄校验 + 诊断码按设计工作；
5. 开关默认关闭（S0 不接线运行时）。
"""

from __future__ import annotations

import dataclasses
import json
from typing import Any

import pytest

from app.agent.modes import CODE_TOOL_NAMES, CORE_TOOL_NAMES, get_mode_config
from app.composition import (
    BUILTIN_COMPOSITIONS,
    BUILTIN_IDS,
    CODE_PERSONA,
    DIAGNOSTIC_CODES,
    Diagnostic,
    Resolution,
    ResolvedComposition,
    legacy_mode_to_composition_id,
    parse_composition,
    resolve_composition,
)
from app.composition.schema import (
    ALLOWED_FIELDS,
    KNOWN_KERNELS,
    MAX_LIST_ITEMS,
    MAX_PERSONA,
    SCHEMA_VERSION,
    CompositionError,
    CompositionSpec,
)
from app.config import Settings
from app.tools import registry
from app.tools.groups import GROUPS, group_for, tools_covered, tools_in_groups
from app.tools.registry import SOURCE_BUILTIN, ToolRegistry


async def _noop(**_kwargs: Any) -> dict[str, Any]:
    return {"ok": True}


def _err_code(raw: dict[str, Any]) -> str:
    with pytest.raises(CompositionError) as exc:
        parse_composition(raw)
    return exc.value.code


# ── 1. 声明 schema ──────────────────────────────────────────────────────────


class TestParseComposition:
    def test_minimal_defaults(self):
        spec = parse_composition({"id": "my-comp"})
        assert spec.id == "my-comp"
        assert spec.schema_version == SCHEMA_VERSION
        assert spec.kernel is None
        assert spec.persona is None
        assert spec.include_context is None
        assert spec.enable_compaction is None
        assert spec.tool_groups is None
        assert spec.revision == 1

    def test_full_record(self):
        spec = parse_composition(
            {
                "schema_version": 1,
                "id": "reader",
                "name": "只读",
                "description": "只看不改",
                "extends": "standard",
                "base_revision": 1,
                "kernel": "native",
                "persona": "You read files.",
                "include_context": False,
                "enable_compaction": False,
                "tool_groups": ["fs_read"],
                "tool_include": ["read_file"],
                "tool_exclude": ["glob_files"],
            }
        )
        assert spec.extends == "standard"
        assert spec.base_revision == 1
        assert spec.tool_groups == ("fs_read",)
        assert spec.tool_include == ("read_file",)
        assert spec.tool_exclude == ("glob_files",)
        assert spec.include_context is False
        assert spec.enable_compaction is False

    @pytest.mark.parametrize(
        "bad",
        ["script", "command", "hooks", "kernel_code", "template", "plugin", "extra", "python"],
    )
    def test_unknown_field_rejected(self, bad: str):
        assert _err_code({"id": "x", bad: "anything"}) == "unknown_field"

    def test_allowed_fields_is_allowlist(self):
        for field in ALLOWED_FIELDS:
            assert field in {
                "schema_version",
                "id",
                "name",
                "description",
                "extends",
                "base_revision",
                "kernel",
                "persona",
                "include_context",
                "enable_compaction",
                "tool_groups",
                "tool_include",
                "tool_exclude",
            }

    @pytest.mark.parametrize("bad_id", ["", "UPPER", "-dash", "has space", "a" * 65, 123, None])
    def test_invalid_id(self, bad_id: Any):
        assert _err_code({"id": bad_id}) == "invalid_id"

    def test_schema_version_rejected(self):
        assert _err_code({"id": "x", "schema_version": 2}) == "unsupported_schema_version"
        assert _err_code({"id": "x", "schema_version": "1"}) == "invalid_type"
        assert _err_code({"id": "x", "schema_version": True}) == "invalid_type"

    def test_kernel_validation(self):
        assert parse_composition({"id": "x", "kernel": "deepagents"}).kernel == "deepagents"
        assert _err_code({"id": "x", "kernel": "nosuchkernel"}) == "unknown_kernel"
        assert _err_code({"id": "x", "kernel": "Bad Kernel"}) == "invalid_value"
        assert _err_code({"id": "x", "kernel": "no-such-kernel"}) == "invalid_value"
        assert set(KNOWN_KERNELS) == {"native", "deepagents"}

    def test_persona_length_limit(self):
        assert _err_code({"id": "x", "persona": "a" * (MAX_PERSONA + 1)}) == "too_long"
        assert _err_code({"id": "x", "persona": 123}) == "invalid_type"

    def test_boolean_strict(self):
        assert _err_code({"id": "x", "include_context": "yes"}) == "invalid_type"
        assert _err_code({"id": "x", "enable_compaction": 1}) == "invalid_type"

    def test_list_validation(self):
        assert _err_code({"id": "x", "tool_groups": "fs_read"}) == "invalid_type"
        assert (
                _err_code({"id": "x", "tool_groups": [f"g{i}" for i in range(MAX_LIST_ITEMS + 1)]})
                == "too_many_items"
        )
        assert _err_code({"id": "x", "tool_groups": ["Bad Group"]}) == "invalid_value"
        assert _err_code({"id": "x", "tool_include": ["bad tool"]}) == "invalid_value"

    def test_lists_are_deduped_in_order(self):
        spec = parse_composition(
            {"id": "x", "tool_groups": ["web", "memory", "web"], "tool_include": ["ls", "ls"]}
        )
        assert spec.tool_groups == ("web", "memory")
        assert spec.tool_include == ("ls",)

    def test_extends_and_base_revision(self):
        assert parse_composition({"id": "x", "extends": "standard", "base_revision": 2}).base_revision == 2
        assert _err_code({"id": "x", "base_revision": 1}) == "invalid_value"
        assert _err_code({"id": "x", "extends": "standard", "base_revision": 0}) == "invalid_value"
        assert _err_code({"id": "x", "extends": "standard", "base_revision": True}) == "invalid_type"
        assert _err_code({"id": "x", "extends": "Bad Base"}) == "invalid_value"

    def test_non_mapping_rejected(self):
        with pytest.raises(CompositionError) as exc:
            parse_composition(["not", "a", "mapping"])  # type: ignore[arg-type]
        assert exc.value.code == "invalid_type"


# ── 2. 工具分组 ─────────────────────────────────────────────────────────────


class TestToolGroups:
    def test_groups_are_well_formed(self):
        assert tuple(GROUPS) == (
            "memory",
            "skills",
            "web",
            "fs_read",
            "fs_write",
            "shell",
            "jobs",
            "code_exec",
            "git",
            "delegation",
            "browser",
            "media",
            "kb",
            "pm",
            "lsp",
            "planning",
            "capability",
            "utilities",
        )
        seen: set[str] = set()
        for group in GROUPS.values():
            assert group.tools, group.id
            for name in group.tools:
                assert name not in seen, f"{name} 同时属于多个组"
                seen.add(name)
        assert tools_covered() == seen

    def test_tools_in_groups_and_unknown(self):
        assert tools_in_groups(["web"]) == {"web_search", "web_fetch"}
        with pytest.raises(KeyError):
            tools_in_groups(["no_such_group"])

    def test_all_static_builtin_tools_are_grouped(self):
        # 动态注册（MCP/cua 设备代理）不在静态分组内；静态内置必须全部有归属。
        static_names = {
            name
            for name in registry.list_names()
            if registry.get(name) is not None
               and registry.get(name).source == SOURCE_BUILTIN  # type: ignore[union-attr]
               and not name.startswith("cua_")
        }
        assert static_names, "应能读出已注册的内置工具"
        missing = sorted(name for name in static_names if group_for(name) == "")
        assert missing == [], f"以下内置工具未登记到 app/tools/groups.py: {missing}"

    def test_group_derived_on_register(self):
        reg = ToolRegistry()
        reg.register(name="read_file", description="d", parameters={}, handler=_noop)
        reg.register(name="custom_plugin_tool", description="d", parameters={}, handler=_noop)
        reg.register(name="my_extra", description="d", parameters={}, handler=_noop, group="web")
        assert reg.get("read_file").group == "fs_read"
        assert reg.get("custom_plugin_tool").group == ""
        assert reg.get("my_extra").group == "web"

    def test_explicit_unknown_group_rejected_and_existing_preserved(self):
        reg = ToolRegistry()
        reg.register(name="my_extra", description="d", parameters={}, handler=_noop, group="web")
        # 重注册省略 group：保留已有分组
        reg.register(name="my_extra", description="d2", parameters={}, handler=_noop)
        assert reg.get("my_extra").group == "web"
        with pytest.raises(ValueError):
            reg.register(name="other", description="d", parameters={}, handler=_noop, group="nope")

    def test_builtin_registry_instances_carry_group(self):
        assert registry.get("read_file").group == "fs_read"
        assert registry.get("browser_navigate").group == "browser"
        assert registry.get("use_capability").group == "capability"
        assert registry.get("todo_write").group == "planning"


# ── 3. 内置组合：逐字节等价 ──────────────────────────────────────────────────


def _tool_payload_bytes(names: frozenset[str]) -> str:
    tools = [
        tool
        for tool in registry.to_openai_tools()
        if tool.get("function", {}).get("name") in names
    ]
    return json.dumps(tools, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


class TestBuiltinEquivalence:
    @pytest.mark.parametrize(
        ("composition_id", "mode"),
        [("standard", "normal"), ("code", "code")],
    )
    def test_composition_matches_legacy_mode(self, composition_id: str, mode: str):
        res = resolve_composition(composition_id)
        assert res.ok, res.diagnostics
        comp = res.composition
        assert comp is not None
        cfg = get_mode_config(mode)

        # 工具面逐字节等价：集合、排序后的名字、注册表导出的 OpenAI schema 字节串
        assert comp.tools == cfg.include_tools | cfg.extra_tools
        if composition_id == "standard":
            assert comp.tools == CORE_TOOL_NAMES
        else:
            assert comp.tools == CODE_TOOL_NAMES
        assert _tool_payload_bytes(comp.tools) == _tool_payload_bytes(
            cfg.include_tools | cfg.extra_tools
        )

        # persona / 上下文 / 压缩与历史 ModeConfig 一致
        assert comp.persona == cfg.persona
        assert comp.include_context is cfg.include_context
        assert comp.enable_compaction is cfg.enable_compaction
        assert comp.kernel == "native"

    def test_builtin_ids_match_modes(self):
        assert BUILTIN_IDS == ("standard", "code")
        assert set(BUILTIN_COMPOSITIONS) == {"standard", "code"}

    def test_code_persona_matches_modes(self):
        cfg = get_mode_config("code")
        assert cfg.persona == CODE_PERSONA
        resolved = resolve_composition("code").composition
        assert resolved is not None
        assert resolved.persona == cfg.persona

    def test_standard_and_code_differ(self):
        standard = resolve_composition("standard").composition
        code = resolve_composition("code").composition
        assert standard is not None and code is not None
        assert standard.tools != code.tools
        assert standard.persona != code.persona
        assert standard.fingerprint != code.fingerprint
        assert "edit_file" in code.tools
        assert "delete_file" not in code.tools
        assert "delete_file" in standard.tools

    def test_legacy_mode_aliases(self):
        assert legacy_mode_to_composition_id("normal") == "standard"
        assert legacy_mode_to_composition_id("minimal") == "standard"
        assert legacy_mode_to_composition_id("standard") == "standard"
        assert legacy_mode_to_composition_id("code") == "code"
        assert legacy_mode_to_composition_id("bogus") == "standard"
        assert legacy_mode_to_composition_id(None) == "standard"
        assert legacy_mode_to_composition_id("") == "standard"

    def test_fingerprint_ignores_cosmetic_fields(self):
        comp = resolve_composition("code").composition
        assert comp is not None
        renamed = dataclasses.replace(comp, name="改名", description="新描述")
        assert renamed.fingerprint == comp.fingerprint
        changed_persona = dataclasses.replace(comp, persona="different")
        assert changed_persona.fingerprint != comp.fingerprint
        changed_tools = dataclasses.replace(comp, tools=comp.tools - {"read_file"})
        assert changed_tools.fingerprint != comp.fingerprint
        # 同一组合两次解析指纹稳定
        assert resolve_composition("code").composition.fingerprint == comp.fingerprint  # type: ignore[union-attr]

    def test_resolved_is_frozen(self):
        comp: ResolvedComposition = resolve_composition("standard").composition  # type: ignore[assignment]
        with pytest.raises(dataclasses.FrozenInstanceError):
            comp.kernel = "x"  # type: ignore[misc]


# ── 4. 解析器：继承 / 收窄 / 诊断 ────────────────────────────────────────────


class TestResolverDiagnostics:
    def test_unknown_composition(self):
        res = resolve_composition("ghost")
        assert not res.ok
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["unknown_composition"]

    def test_unknown_group(self):
        spec = parse_composition({"id": "x", "tool_groups": ["no_such_group"]})
        res = resolve_composition("x", user=[spec])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["unknown_group"]
        assert res.diagnostics[0].ref == "no_such_group"

    def test_unknown_tools(self):
        spec = parse_composition(
            {"id": "x", "tool_include": ["nope_tool"], "tool_exclude": ["missing_tool"]}
        )
        res = resolve_composition("x", user=[spec])
        assert res.composition is None
        assert {d.code for d in res.diagnostics} == {"unknown_tool"}
        assert {d.ref for d in res.diagnostics} == {"nope_tool", "missing_tool"}

    def test_capability_unsupported_for_deepagents_kernel(self):
        spec = parse_composition({"id": "x", "kernel": "deepagents", "tool_groups": ["web"]})
        res = resolve_composition("x", user=[spec])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["capability_unsupported"]
        assert res.diagnostics[0].ref == "deepagents"

        ok_res = resolve_composition(
            "x", user=[spec], available_kernels=frozenset({"native", "deepagents"})
        )
        assert ok_res.ok
        assert ok_res.composition is not None
        assert ok_res.composition.kernel == "deepagents"

    def test_unknown_kernel_on_programmatic_spec(self):
        spec = CompositionSpec(id="x", kernel="homebrew", tool_groups=("web",))
        res = resolve_composition("x", user=[spec])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["unknown_kernel"]

    def test_known_tools_injection(self):
        spec = parse_composition({"id": "x", "tool_include": ["mcp_custom"]})
        assert resolve_composition("x", user=[spec]).diagnostics[0].code == "unknown_tool"
        res = resolve_composition(
            "x", user=[spec], known_tools=tools_covered() | {"mcp_custom"}
        )
        assert res.ok
        assert res.composition is not None
        assert res.composition.tools == frozenset({"mcp_custom"})

    def test_diagnostic_codes_documented(self):
        for code in (
                "unknown_composition",
                "unknown_group",
                "unknown_tool",
                "unknown_kernel",
                "capability_unsupported",
                "conflict",
                "extends_cycle",
                "extends_depth",
                "policy_widening",
        ):
            assert code in DIAGNOSTIC_CODES
        assert isinstance(Diagnostic("x", "m"), Diagnostic)
        assert isinstance(resolve_composition("ghost"), Resolution)


class TestResolverExtends:
    def test_narrowing_derived_composition(self):
        derived = parse_composition(
            {
                "id": "reader",
                "extends": "standard",
                "tool_groups": ["fs_read"],
                "tool_exclude": ["glob_files", "read_image", "read_archive"],
            }
        )
        res = resolve_composition("reader", user=[derived])
        assert res.ok, res.diagnostics
        comp = res.composition
        assert comp is not None
        assert comp.tools == {
            "read_file",
            "outline_file",
            "ls",
            "grep_files",
            "search_files",
        }
        # 未声明字段继承基座
        assert comp.kernel == "native"
        assert comp.include_context is True
        assert comp.enable_compaction is True
        assert comp.persona is None
        assert comp.tool_include == ()
        assert comp.extends == "standard"
        assert comp.source == "user"

    def test_field_whole_override_not_merge(self):
        # tool_groups 整替为 memory，但 tool_exclude 未声明 ⇒ 继承基座的 exclude。
        derived = parse_composition({"id": "mem", "extends": "standard", "tool_groups": ["memory"]})
        res = resolve_composition("mem", user=[derived])
        assert res.ok, res.diagnostics
        assert res.composition is not None
        # standard 的 exclude 排除了 forget / memory_search，所以只剩 recall / remember
        assert res.composition.tools == {"recall", "remember"}

    def test_persona_clear_with_empty_string(self):
        derived = parse_composition({"id": "plain", "extends": "code", "persona": ""})
        res = resolve_composition("plain", user=[derived])
        assert res.ok, res.diagnostics
        assert res.composition is not None
        assert res.composition.persona is None

    def test_persona_override(self):
        derived = parse_composition({"id": "custom", "extends": "code", "persona": "Just code."})
        res = resolve_composition("custom", user=[derived])
        assert res.ok, res.diagnostics
        assert res.composition is not None
        assert res.composition.persona == "Just code."

    def test_tool_widening_rejected(self):
        base = parse_composition({"id": "base_web", "tool_groups": ["web"]})
        derived = parse_composition(
            {"id": "wide", "extends": "base_web", "tool_include": ["read_file"]}
        )
        res = resolve_composition("wide", user=[base, derived])
        assert res.composition is None
        assert [(d.code, d.ref) for d in res.diagnostics] == [("policy_widening", "read_file")]

    def test_include_shadowed_by_inherited_exclude_is_conflict(self):
        # 派生显式 include 一个被基座 exclude 的工具（且未整替 tool_exclude）：
        # 不能静默吞掉，fail-closed 报 conflict。
        derived = parse_composition(
            {"id": "shadowed", "extends": "standard", "tool_include": ["edit_file"]}
        )
        res = resolve_composition("shadowed", user=[derived])
        assert res.composition is None
        assert [(d.code, d.ref) for d in res.diagnostics] == [("conflict", "edit_file")]

    def test_reenabling_by_rewriting_exclude_is_widening(self):
        # 重新启用被基座排除的工具必须整替 tool_exclude；这确实放宽了工具面 ⇒ policy_widening。
        derived = parse_composition(
            {
                "id": "reenable",
                "extends": "standard",
                "tool_include": ["edit_file"],
                "tool_exclude": [],
            }
        )
        res = resolve_composition("reenable", user=[derived])
        assert res.composition is None
        # 整替 tool_exclude 同时放开了基座原本排除的全部工具，因此是多条 widening；
        # 但基座工具面是上限，任何重新启用都必然被拒（edit_file 在内）。
        assert {d.code for d in res.diagnostics} == {"policy_widening"}
        assert {"edit_file", "git_commit", "skill_install"} <= {d.ref for d in res.diagnostics}

    def test_kernel_change_rejected(self):
        derived = parse_composition(
            {"id": "swap", "extends": "standard", "kernel": "deepagents"}
        )
        res = resolve_composition(
            "swap",
            user=[derived],
            available_kernels=frozenset({"native", "deepagents"}),
        )
        assert res.composition is None
        assert [(d.code, d.ref) for d in res.diagnostics] == [("policy_widening", "kernel")]

    def test_self_extends_cycle(self):
        spec = parse_composition({"id": "loop", "extends": "loop"})
        res = resolve_composition("loop", user=[spec])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["extends_cycle"]

    def test_two_layer_cycle(self):
        a = parse_composition({"id": "a", "extends": "b"})
        b = parse_composition({"id": "b", "extends": "a"})
        res = resolve_composition("a", user=[a, b])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["extends_cycle"]

    def test_multi_level_rejected(self):
        a = parse_composition({"id": "a", "extends": "standard", "tool_groups": ["web"]})
        b = parse_composition({"id": "b", "extends": "a"})
        res = resolve_composition("b", user=[a, b])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["extends_depth"]

    def test_missing_base(self):
        spec = parse_composition({"id": "orphan", "extends": "missing_base"})
        res = resolve_composition("orphan", user=[spec])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["unknown_composition"]
        assert res.diagnostics[0].ref == "missing_base"

    def test_base_invalid_propagates(self):
        bad = parse_composition({"id": "bad", "tool_groups": ["nope"]})
        derived = parse_composition({"id": "child", "extends": "bad"})
        res = resolve_composition("child", user=[bad, derived])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["unknown_group"]

    def test_outdated_when_base_revision_moved(self):
        base = dataclasses.replace(
            parse_composition({"id": "base", "tool_groups": ["skills"]}), revision=2
        )
        derived = parse_composition(
            {"id": "child", "extends": "base", "base_revision": 1, "tool_groups": ["skills"]}
        )
        res = resolve_composition("child", deployment=[base, derived])
        assert res.ok, res.diagnostics
        assert res.outdated is True
        assert res.composition is not None

        synced = parse_composition(
            {"id": "child", "extends": "base", "base_revision": 2, "tool_groups": ["skills"]}
        )
        res2 = resolve_composition("child", deployment=[base, synced])
        assert res2.ok
        assert res2.outdated is False


class TestResolverLayers:
    def test_layer_precedence_user_gt_tenant_gt_deployment_gt_builtin(self):
        dep = parse_composition({"id": "code", "name": "deploy", "tool_groups": ["web"]})
        ten = parse_composition({"id": "code", "name": "tenant", "tool_groups": ["memory"]})
        usr = parse_composition({"id": "code", "name": "user", "tool_groups": ["skills"]})

        top = resolve_composition("code", deployment=[dep], tenant=[ten], user=[usr])
        assert top.ok and top.composition is not None
        assert top.composition.name == "user"
        assert top.composition.source == "user"
        assert top.composition.tools == tools_in_groups(["skills"])

        mid = resolve_composition("code", deployment=[dep], tenant=[ten])
        assert mid.composition is not None
        assert mid.composition.name == "tenant"
        assert mid.composition.source == "tenant"

        low = resolve_composition("code", deployment=[dep])
        assert low.composition is not None
        assert low.composition.name == "deploy"
        assert low.composition.source == "deployment"

        builtin = resolve_composition("code")
        assert builtin.composition is not None
        assert builtin.composition.source == "builtin"
        assert builtin.composition.tools == CODE_TOOL_NAMES

    def test_duplicate_in_same_layer_conflict(self):
        a = parse_composition({"id": "dup", "tool_groups": ["web"]})
        b = parse_composition({"id": "dup", "tool_groups": ["memory"]})
        res = resolve_composition("dup", tenant=[a, b])
        assert res.composition is None
        assert [d.code for d in res.diagnostics] == ["conflict"]

    def test_lower_layer_duplicate_not_conflict_when_shadowed(self):
        dep = parse_composition({"id": "x", "name": "deploy", "tool_groups": ["web"]})
        usr = parse_composition({"id": "x", "name": "user", "tool_groups": ["memory"]})
        res = resolve_composition("x", deployment=[dep], user=[usr])
        assert res.ok
        assert res.composition is not None
        assert res.composition.name == "user"


class TestFlagsDefaultOff:
    def test_composition_flags_exist_and_default_false(self):
        assert Settings.model_fields["composition_switch_enabled"].default is False
        assert Settings.model_fields["composition_shadow"].default is False
