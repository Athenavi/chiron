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

logger = logging.getLogger(__name__)

# ── 核心工具列表（Token Economy：只暴露这些给 LLM，其余按需激活） ──
#
# `media_create` 的加入理由：它是 agent 产出**用户能打开/下载的文件**的唯一正道
# （媒体库 = 对象存储 + media_assets，与用户直传同一条落库路径）。此前它不在核心集里，
# 模型默认看不见它，于是遇到"帮我建个 word/CSV/报告文件"就去用 `execute_python` /
# `write_file` 写宿主路径 —— 前者被沙箱拒绝，后者写出的文件用户根本拿不到。
# "工具注册了但默认不可见"在这里的代价是**模型必然走错路**，不是偶发。
CORE_TOOL_NAMES = frozenset(
    {
        "recall",  # 检索记忆（用户偏好/事实）
        "remember",  # 保存新事实
        "skill_list",  # 列出可用技能
        "skill_run",  # 执行技能
        # 联网：搜索与抓取是"获取外部信息"的唯一正道。
        #
        # 这里曾把它俩拿掉，注解说 "web_fetch 从未注册，等于白列" —— **那句话是错的**：
        # `app/tools/web.py` 用 `registry.register` 注册了同名工具，`app/tools/__init__.py`
        # 也 import 了该模块。移除的直接后果是模型完全看不见联网能力，用户即便把网络
        # 策略调成 default 也无法上网（工具不在声明表里，模型不会调用一个不存在的工具）。
        # 教训与 `todo_write` / `media_create` 同源：**注册 ≠ 可见**，判断"有没有"要看
        # registry，不是看注释。
        "web_search",  # 联网搜索（返回标题/摘要/来源）
        "web_fetch",  # 抓取指定 URL 的正文（HTML → markdown）
        # 本地文件检索。它和上面两个不是替代关系：一个查磁盘，一个查网络。
        "search_files",  # 按文件名/内容在项目里检索
        "shell_exec",  # 执行命令
        "execute_python",  # 执行 Python
        "git_status",  # 查看项目状态
        "read_file",  # 读取文件
        # 文件骨架：先 outline 再按行 read，比整文件读取省往返。它也是 tree-sitter
        # 后端（app/tools/treesitter.py）的唯一消费方 —— 此前它只出现在
        # `nested_scope.RUN_CODE_CAPABILITIES` 里，顶层模型看不见 ⇒ 注册了却从未被
        # 调用（"注册 ≠ 可见"的同一类坑）。
        "outline_file",
        "ls",  # 列目录（非递归）
        "write_file",  # 写入/保存文件
        "replace_in_files",  # 跨文件查找替换（多处/多文件的同一处改动）
        "delete_file",  # 删除文件（delete 级：需人工确认 + 二次校验）
        "grep_files",  # 搜索文件
        "media_create",  # 产出可下载的资产（媒体库；含二进制——见 app/tools/media.py）
        "subagent",  # 子 agent 委派（多 agent 协作核心）
        # 委派闭环：subagent 默认 run_in_background=true，只立即返回 run_id。
        # 没有读取/列表工具，模型无法取回结果，也就不愿派发 —— 此前它们注册却不在
        # 任何模式可见清单里（同 "注册 ≠ 可见"）。
        "list_subagent_runs",
        "read_subagent_result",
        "run_in_background",  # 长命令后台执行（构建/测试/服务），立即拿 job_id
        "job_output",  # 轮询后台作业状态/结果
        "job_kill",  # 终止后台作业（delete 级，需人工确认）
        "job_list",  # 恢复本会话的后台作业清单（job_id 丢失时）
        "use_capability",  # P7：外部能力（MCP / 插件）的单一代理入口
        # 浏览器（Playwright 后端）。旧实现藏在 use_capability 后面，模型要先
        # “发现再代理”才能用；browser-use skill 直接调用这些名字，必须默认可见。
        "browser_navigate",
        "browser_click",
        "browser_type",
        "browser_read",
        "browser_screenshot",
        "browser_scroll",
        "browser_get_state",
        "browser_tab_list",
        "browser_tab_create",
        "browser_tab_switch",
        "browser_tab_close",
        "best_of_n",  # 差距D：多条路并排比较后选优（重构/修 bug/设计取舍）
        # 模型自主整理上下文。注册了却不可见 = 这条能力等于不存在（`media_create` 踩过
        # 同一个坑）。它只在模型主动调用时才占上下文，平时零成本。
        "compact_conversation",
        # 任务清单：长线任务唯一的"可观测计划"载体。
        #
        # **注册 ≠ 可见**：它早已在 `app/tools/todo.py` 注册，但不在任何模式的白名单里，
        # 于是 `_get_core_tools` 把它过滤掉了 —— 模型根本看不到这个工具，"先写计划"
        # 的提示词因此全是空话。这正是"不能规划长线任务"的真正原因。
        "todo_write",
    }
)

# 编码模式：改代码 + 跑验证的闭环，外加检索、委派与版本控制。
#
# 与 normal 的差别不是"工具更多"，而是**能形成闭环**：定位（grep/glob/ls）→ 读
# （read_file）→ 改（edit_file/write_file）→ 跑（shell_exec/persistent_shell）→
# 看差异（git_diff/git_status）。同时保留 `use_capability`（Xerj/MCP 检索入口）、
# `subagent`（委派规则按工具存在性渲染）与技能执行，避免"编码 agent 反而不能
# 用项目里的技能/检索"这种能力倒挂。
#
# 刻意**不含** `delete_file`：删除不可逆，编码模式里模型最容易在"清理"的
# 名义下误删；需要删除时用户切到 normal 并走人工确认。
# `run_code` 保留 —— 批量改动（重命名、跨文件替换）用它一次跑完，比逐个
# edit_file 省往返，且它在受限沙箱里执行。
CODE_TOOL_NAMES = frozenset(
    {
        "read_file",  # 读文件
        # 先看骨架再按行 read：编码任务最常见的往返是"为了找一个函数把整文件读进来"；
        # 它也是 tree-sitter 后端的入口（此前不在本清单 → 编码模式从不触发语法树）。
        "outline_file",
        "write_file",  # 新建/整体覆盖
        "edit_file",  # 精确替换（改代码主力）
        "replace_in_files",  # 跨文件批量替换（重命名符号/改签名——edit_file 的唯一性在这里是障碍）
        "ls",  # 列目录
        "grep_files",  # 按内容定位
        "glob_files",  # 按文件名定位
        "shell_exec",  # 一次性命令（编译、测试）
        "persistent_shell",  # 长驻 shell（cwd/环境跨调用保持）
        "run_in_background",  # 长构建/长测试放后台，避免阻塞回合
        "job_output",  # 后台作业状态/结果
        "job_kill",  # 终止后台作业（delete 级，需人工确认）
        "job_list",  # 恢复本会话的后台作业清单
        "run_code",  # 程序化批量操作（沙箱内执行）
        "git_status",  # 看工作区状态
        "git_diff",  # 看改动内容
        # Xerj/MCP 是 hidden source：只有经 `use_capability` 代理才可见。
        # 编码模式缺了它，Xerj 即使连着也永远调不到（这是"预置了却从未工作"的硬原因）。
        "use_capability",
        # 委派：planning_guidance 按"工具是否存在"渲染委派规则；缺了它，
        # 编码模式的长任务只能单线程做，且提示词里的委派规范不会出现。
        "subagent",
        # 委派闭环：后台子代理返回 run_id，模型必须能查运行列表并读回结果。
        "list_subagent_runs",
        "read_subagent_result",
        # 技能：项目里的 TDD/debug/迁移技能是编码闭环的一部分，不能只在 normal 可见。
        "skill_list",
        "skill_run",
        # 编码任务最容易撑爆上下文（读一堆文件 → 改 → 跑测试）。允许模型在"定位结束、
        # 准备动手"这个自然的阶段边界主动整理，比等阈值触发被动裁剪更可控。
        "compact_conversation",
        # 编码任务是**典型的多步骤长线任务**（定位 → 改 → 跑 → 修）。清单在这里的价值
        # 最高：没有它，跑到第三四轮就容易忘记最初要改哪几处。
        "todo_write",
        # 查文档/查报错/查 API 是编码闭环的常规一环。缺了它们，模型遇到不熟悉的库只能
        # 靠猜（或去跑必然被沙箱拦下的 urllib/requests），而这正是"能上网却不用"的来源。
        "web_search",
        "web_fetch",
    }
)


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
            "without running the relevant command; if you cannot verify it, say so plainly.\n\n"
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
