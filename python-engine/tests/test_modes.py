"""Tests for agent modes — ModeConfig 配置表与回退行为。"""
from __future__ import annotations

import dataclasses
import json

import pytest

from app.agent.modes import (
    CORE_TOOL_NAMES,
    AgentMode,
    ModeConfig,
    get_mode_config,
)


class TestGetModeConfig:
    def test_unknown_mode_falls_back_to_normal(self):
        cfg = get_mode_config("bogus-mode")
        assert cfg.mode is AgentMode.NORMAL
        assert cfg.include_context is True
        assert cfg.enable_compaction is True

    def test_empty_mode_falls_back_to_normal(self):
        cfg = get_mode_config(None)
        assert cfg.mode is AgentMode.NORMAL

    def test_normal_mode_defaults(self):
        cfg = get_mode_config("normal")
        assert cfg.persona is None
        assert cfg.include_context is True
        assert cfg.include_tools == CORE_TOOL_NAMES
        assert cfg.extra_tools == frozenset()
        assert cfg.enable_compaction is True

    def test_minimal_mode_maps_to_normal(self):
        # 极简模式已移除：旧客户端/旧会话传 "minimal" 必须安全降级到 normal，
        # 而不是报错或拿到一份意外配置。
        cfg = get_mode_config("minimal")
        normal = get_mode_config("normal")
        assert cfg.mode is AgentMode.NORMAL
        assert cfg == normal

    def test_ptc_mode_is_gone(self):
        # PTC 已移除：旧客户端仍可能传 "ptc"，必须安静回退到 normal 而不是报错。
        cfg = get_mode_config("ptc")
        assert cfg.mode is AgentMode.NORMAL

    def test_creative_mode_is_gone(self):
        cfg = get_mode_config("creative")
        assert cfg.mode is AgentMode.NORMAL
        assert cfg.extra_tools == frozenset()

    def test_overrides_are_applied(self, tmp_path, monkeypatch):
        overrides = {
            "normal": {
                "include_tools": ["read_file", "edit_file", "grep_files"],
                "enable_compaction": False,
            }
        }
        p = tmp_path / "mode_overrides.json"
        p.write_text(json.dumps(overrides), encoding="utf-8")
        monkeypatch.setattr("app.agent.modes._overrides_path", lambda: p)

        cfg = get_mode_config("normal")
        assert cfg.include_tools == frozenset({"read_file", "edit_file", "grep_files"})
        assert cfg.enable_compaction is False
        # 未覆盖字段保持基值
        assert cfg.persona is None

    def test_broken_overrides_ignore(self, tmp_path, monkeypatch):
        p = tmp_path / "mode_overrides.json"
        p.write_text("{invalid json", encoding="utf-8")
        monkeypatch.setattr("app.agent.modes._overrides_path", lambda: p)

        cfg = get_mode_config("normal")
        assert cfg.enable_compaction is True  # 回退基值

    def test_configs_are_frozen(self):
        cfg = get_mode_config("normal")
        assert isinstance(cfg, ModeConfig)
        with pytest.raises(dataclasses.FrozenInstanceError):
            cfg.include_tools = frozenset()  # frozen dataclass 禁止赋值


class TestCodeMode:
    """编码模式：改代码 → 跑验证的最小闭环。

    这组断言的目的是防止「切了没变化」：若 code 与 normal 的工具集/上下文/压缩
    完全相同，用户界面上就感知不到差异，模式选择器等于虚设。
    """

    def test_mode_is_resolved(self):
        cfg = get_mode_config("code")
        assert cfg.mode is AgentMode.CODE

    def test_has_coding_loop_tools(self):
        cfg = get_mode_config("code")
        # 定位 → 读 → 改 → 跑 → 看差异，缺任何一环都退化成"盲改"
        for name in (
            "grep_files",  # 按内容定位（缺这个，改多文件只能全量重读）
            "glob_files",  # 按文件名定位
            "read_file",
            "edit_file",
            "write_file",
            "shell_exec",
            "persistent_shell",  # cwd/环境跨调用保持，跑连续命令不必重复 cd
            "run_code",  # 批量机械改动一次跑完，省往返
            "git_status",
            "git_diff",  # 改完要能自己看到改了什么
        ):
            assert name in cfg.include_tools, f"code 模式缺少 {name}"

    def test_excludes_delete_file(self):
        """删除不可逆，是编码模式里最容易被"清理"名义误用的操作。

        需要删除时应显式切到 normal 走人工确认，而不是让编码模式顺手删掉。
        """
        assert "delete_file" not in get_mode_config("code").include_tools

    def test_keeps_context_and_compaction(self):
        """编码任务必须知道项目约定与历史教训；长任务还必须有压缩，否则中途爆上下文。"""
        cfg = get_mode_config("code")
        assert cfg.include_context is True
        assert cfg.enable_compaction is True

    def test_has_persona(self):
        cfg = get_mode_config("code")
        assert cfg.persona
        # persona 要真的指导行为，不是占位符
        assert "edit_file" in cfg.persona or "sandbox" in cfg.persona.lower()

    def test_differs_from_normal(self):
        """normal 与 code 必须有可感知差异 —— 否则"切了看不出区别"。"""
        normal = get_mode_config("normal")
        code = get_mode_config("code")
        assert code.include_tools != normal.include_tools
        assert code.persona != normal.persona


class TestPlanningToolsAreVisible:
    """规划类工具必须**真的出现在工具面里**。

    这是"不能规划长线任务"的真实根因：`todo_write` 早已在 `app/tools/todo.py` 注册，
    却不在任何模式的 `include_tools` 里，于是 `_get_core_tools` 按白名单把它过滤掉 ——
    模型根本看不到这个工具。所有"任务复杂时先写计划"的提示词因此全是空话。

    **注册 ≠ 可见**：这条测试守的就是这个区别。之前也踩过同一个坑（`media_create`、
    `web_fetch` 都出现过"注册了但白名单里没有，等于不存在"）。
    """

    def test_todo_write_is_visible_in_normal_mode(self):
        cfg = get_mode_config("normal")
        assert "todo_write" in cfg.include_tools, (
            "normal 模式看不到 todo_write —— 模型无法规划多步任务"
        )

    def test_todo_write_is_visible_in_code_mode(self):
        cfg = get_mode_config("code")
        assert "todo_write" in cfg.include_tools, (
            "code 模式看不到 todo_write —— 编码任务最容易在多轮后忘记最初的目标"
        )

    def test_todo_write_is_actually_registered(self):
        """白名单里写了、但没注册，同样等于不存在（反向的同一个坑）。"""
        from app.tools import registry

        names = {
            t.get("function", {}).get("name")
            for t in registry.to_openai_tools()
        }
        assert "todo_write" in names


class TestBackgroundJobToolsAreVisible:
    """后台作业工具必须默认可见。

    之前 `run_in_background` / `job_output` / `job_kill` 只注册、不在任何模式的
    `include_tools` 里，模型只能看到 `use_capability`，于是出现
    “用 use_capability 代理 browser_navigate / 后台命令”的必然误用。
    `job_list` 则是模型丢失 job_id 后恢复清单的入口。
    """

    NAMES = ("run_in_background", "job_output", "job_kill", "job_list")

    @pytest.mark.parametrize("mode", ["normal", "code"])
    def test_visible_in_mode(self, mode):
        cfg = get_mode_config(mode)
        for name in self.NAMES:
            assert name in cfg.include_tools, f"{mode} 模式缺少 {name}"

    def test_actually_registered(self):
        from app.tools import registry

        names = {
            t.get("function", {}).get("name")
            for t in registry.to_openai_tools()
        }
        for name in self.NAMES:
            assert name in names, f"{name} 未注册，白名单写了也不存在"


class TestNetworkToolsAreVisible:
    """联网工具必须默认可见 —— "能不能上网"取决于这里，而不是隔离策略。

    用户把网络策略调成 `default` 之后仍然上不了网，根因不在策略判定，而在
    **模型根本看不到这两个工具**：`web_fetch` / `web_search` 确实在
    `app/tools/web.py` 里 `registry.register` 过，但不在任何模式的
    `include_tools` 里，于是被 `_get_core_tools` 按白名单过滤掉。

    这个坑此前踩过两次（`media_create`、`todo_write`），当时给 `modes.py` 留下的
    注释是"web_fetch 从未注册，等于白列" —— **那句话是错的**，注释骗过了后来的人，
    于是这两个工具被静默移出白名单，联网能力整块消失。测试守的就是"注册 ≠ 可见"。
    """

    NAMES = ("web_search", "web_fetch")

    @pytest.mark.parametrize("mode", ["normal", "code"])
    def test_visible_in_mode(self, mode):
        cfg = get_mode_config(mode)
        for name in self.NAMES:
            assert name in cfg.include_tools, (
                f"{mode} 模式看不到 {name} —— 模型不会调用一个不存在的工具，"
                f"用户即使把 network 调成 default 也无法上网"
            )

    def test_actually_registered(self):
        """反向的同一个坑：白名单写了、但没注册，同样等于不存在。"""
        from app.tools import registry

        names = {t.get("function", {}).get("name") for t in registry.to_openai_tools()}
        for name in self.NAMES:
            assert name in names, f"{name} 未注册，白名单写了也不存在"

    def test_not_gated_by_default_network_policy(self):
        """默认策略下工具本身不得被网络闸门拦 —— 拦的是地址，不是工具。

        回归点：`browser_*` 曾在 offline 下被整块禁掉，后来改成 URL 级判定；
        `web_*` 是真正的出网工具，offline 下应当被拦、default 下应当放行。
        """
        from app.isolation_policy import network_tool_denial, set_policy_context

        set_policy_context({"network": "default", "credentials": "standard"})
        for name in self.NAMES:
            assert network_tool_denial(name) is None, f"default 策略下 {name} 不该被拦"

        set_policy_context({"network": "offline", "credentials": "standard"})
        try:
            for name in self.NAMES:
                assert network_tool_denial(name) is not None, (
                    f"offline 策略下 {name} 必须被拦 —— 否则网络策略形同虚设"
                )
        finally:
            set_policy_context(None)


def test_outline_file_and_subagent_result_tools_are_visible():
    """注册 ≠ 可见：tree-sitter 的唯一入口 `outline_file` 与后台子代理的结果读取
    工具必须出现在 normal / code 的可见工具集里，否则模型永远看不到它们
    （tree-sitter 从不参与、委派没有读取闭环）。"""
    from app.agent.modes import CODE_TOOL_NAMES

    for tool_set in (CORE_TOOL_NAMES, CODE_TOOL_NAMES):
        for name in ("outline_file", "list_subagent_runs", "read_subagent_result"):
            assert name in tool_set, f"缺少可见工具 {name}"


def test_glob_files_is_the_single_visible_file_glob_tool():
    """文件模式匹配只暴露 `glob_files`；`search_files` 仅作兼容别名留在注册表。"""
    from app.agent.modes import CODE_TOOL_NAMES

    for tool_set in (CORE_TOOL_NAMES, CODE_TOOL_NAMES):
        assert "glob_files" in tool_set
        assert "search_files" not in tool_set
