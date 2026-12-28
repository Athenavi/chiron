"""Agent 运行模式 — 声明式配置表（基于 deepseek-harness agent-presets 语义）

两种模式：normal(常规) / code(编码)。
模式 = ModeConfig（persona 策略 + 工具集 + 特殊能力 + 上下文/压缩开关），
新增模式只需在 _BASE_MODES 加一条条目。mode_overrides.json（运维手工维护）在加载时叠加覆盖。

── 两种模式的明确差异（前端 ChatView 的模式选择器按此口径呈现）──

| 模式 | 一句话定位 | 工具集 | 注入记忆/技能/RAG | 压缩 | 输出参数 |
| --- | --- | --- | --- | --- | --- |
| normal 常规 | 通用助手：日常问答 + 轻任务 | 核心工具全量 | 是 | 开 | temp 0.6 / max_tokens 按模型 |
| code 编码 | 编码闭环：定位→读→改→验证→看 diff | 编码工具 + 检索/委派 | 是 | 开 | temp 0.1 / max_tokens 按模型 |

历史：minimal（极简）已移除。旧客户端/旧会话传 `minimal` 会显式映射到 `normal`
（见 `get_mode_config`），不会因为枚举消失而报错。PTC 与 creative 两种模式更早移除。

差异必须**可感知**：切换模式后，模型看到的工具清单、persona、注入的上下文与压缩策略
都应随之改变（见 runtime.py 的 _get_core_tools / persona 覆盖 / include_context /
enable_compaction）。若某模式在这些维度上与 normal 完全相同，用户在界面上就会觉得
"切了没变化"—— 这正是 2026-09 实测暴露的问题。

历史：PTC（run_code persona）与 creative（mode_list/mode_edit）两种模式已移除。
max_tokens 不再按模式硬编码 —— 输出上限是**按模型**的属性（见 model_window.max_output_tokens），
同一模式换模型时上限本就该变（例如 DeepSeek chat 与 reasoner 的输出/窗口比相差 8 倍）。
"""

from __future__ import annotations

import json
import logging
from dataclasses import dataclass
from enum import StrEnum
from pathlib import Path
from typing import Any, cast

from app.tools.groups import (
    CODE_TOOL_NAMES,
    STANDARD_TOOL_NAMES,
)

# CORE_TOOL_NAMES 在 modes 模块内显式定义（而非只用 as 别名转发），
# 这样 `from app.agent.modes import CORE_TOOL_NAMES` 是公开导出（mypy no_implicit_reexport）。
CORE_TOOL_NAMES = STANDARD_TOOL_NAMES

logger = logging.getLogger(__name__)


# ── 核心/编码工具清单（单一来源：app/tools/groups.py） ─────────────────────────
#
# CORE_TOOL_NAMES / CODE_TOOL_NAMES 由 groups.py 的 STANDARD_TOOL_NAMES /
# CODE_TOOL_NAMES 派生（见顶部 import）；组划分与工具级 exclude 只在
# groups.py 维护，避免 modes.py 与 groups.py 两份清单漂移。
# 历史上逐项说明的取舍（media_create / todo_write / web_search 等“注册 ≠ 可见”
# 的坑）随分组定义迁入 groups.py。


class AgentMode(StrEnum):
    NORMAL = "normal"
    CODE = "code"


@dataclass(frozen=True)
class ModeConfig:
    mode: AgentMode
    persona: str | None = None  # None = 用现有默认 persona；str = 固定完整 persona
    include_context: bool = True  # 是否注入记忆/skills/RAG/git 上下文段
    include_tools: frozenset[str] = frozenset(CORE_TOOL_NAMES)  # 模式可见工具
    extra_tools: frozenset[str] = frozenset()  # 模式额外注册的工具
    enable_compaction: bool = True  # 是否启用上下文压缩
    compaction: dict[str, Any] | None = (
        None  # SaaS：截断策略配置（strategy/max_messages/max_context_tokens/
    )
    #        threshold_ratio/snipe_ratio/tool_result_max_chars 等），
    #        租户/模式可手动确认；None = 默认策略


_BASE_MODES: dict[AgentMode, ModeConfig] = {
    AgentMode.NORMAL: ModeConfig(mode=AgentMode.NORMAL),
    AgentMode.CODE: ModeConfig(
        mode=AgentMode.CODE,
        persona=(
            "You are a coding agent working inside a sandboxed workspace.\n\n"
            "Work in small verified steps: locate (grep_files/glob_files) → read → edit → "
            "run the check → inspect the diff with git_diff. Never claim a change works "
            "without running the relevant command; if you cannot verify it, say so plainly. "
            "In code mode grep_files searches the project xerj index first (approximate, "
            "relevance-ranked: inspect `approximate`/`exhaustive`/`fallback_reason`), then "
            "falls back to ripgrep and Python; re-run with engine=\"ripgrep\" when you need "
            "an exact exhaustive line scan.\n\n"
            "Prefer edit_file for surgical changes and write_file only for new or fully "
            "rewritten files. Batch mechanical multi-file edits in one run_code program "
            "instead of many separate round trips.\n\n"
            "When a command fails, read the actual error before changing anything, and fix "
            "the root cause rather than the symptom."
        ),
        # 保留上下文注入：编码任务必须知道项目约定、既有决策与历史教训，
        # 否则会在同一个坑里反复踩。
        include_context=True,
        include_tools=frozenset(CODE_TOOL_NAMES),
        enable_compaction=True,
    ),
}


def _overrides_path() -> Path:
    return Path(__file__).resolve().parent / "mode_overrides.json"


def _load_overrides() -> dict[str, Any]:
    try:
        return cast("dict[str, Any]", json.loads(_overrides_path().read_text(encoding="utf-8")))
    except (FileNotFoundError, json.JSONDecodeError):
        return {}


def _apply_overrides(cfg: ModeConfig, overrides: dict[str, Any]) -> ModeConfig:
    """按 overrides 字段合并（persona/include_context/include_tools/extra_tools/enable_compaction/compaction）。"""
    o = overrides.get(cfg.mode.value)
    if not isinstance(o, dict) or not o:
        return cfg
    return ModeConfig(
        mode=cfg.mode,
        persona=o.get("persona", cfg.persona),
        include_context=o.get("include_context", cfg.include_context),
        include_tools=frozenset(o.get("include_tools", list(cfg.include_tools))),
        extra_tools=frozenset(o.get("extra_tools", list(cfg.extra_tools))),
        enable_compaction=o.get("enable_compaction", cfg.enable_compaction),
        compaction=o.get("compaction", cfg.compaction),
    )


def get_mode_config(mode: str | None) -> ModeConfig:
    """未知/空模式回退 NORMAL；叠加 mode_overrides.json。

    兼容：已发布的会话/子 Agent 可能在 `llm_config.mode` 里留着 `"minimal"`。
    它现在不是一个合法枚举，但**不能**因此报错或让调用方拿到一份意外配置 ——
    显式映射到 normal，行为与"极简模式被移除后回落到常规"一致。
    """
    raw = (mode or "normal").strip().lower()
    if raw == "minimal":
        raw = "normal"
    try:
        base = _BASE_MODES[AgentMode(raw)]
    except (ValueError, KeyError):
        base = _BASE_MODES[AgentMode.NORMAL]
    try:
        return _apply_overrides(base, _load_overrides())
    except Exception as e:
        logger.warning("mode overrides load failed: %s", e)
        return base
