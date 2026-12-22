"""内置工具分组 —— 组合（Composition）声明层的单一事实来源。

「工具组」是用户可自由开关的可见性单位；组合（见 ``app/composition``）用
「组 + include/exclude」表达自己的工具面。这里的静态清单必须：

1. **互不重叠** —— 一个内置工具只属于一个组（exclude 是工具级微调，不是第二个归属）；
2. **覆盖全部静态注册的内置工具** —— 新增内置工具时同步登记（测试守门）；
3. **不参与安全判定** —— group 只是可见性/组织元数据（设计约束 K5）。真正的
   权限分级在 ``app/tools/tool_policy.py``（fail-closed），审批、并发、隔离、
   网络/凭证闸门各自独立；组合只能**收窄**工具面，不能放宽任何策略。

动态注册的工具（MCP、插件、cua 设备代理）不在静态分组里，``group_for`` 返回空串。
"""

from __future__ import annotations

import re
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from types import MappingProxyType

_GROUP_ID_RE = re.compile(r"^[a-z][a-z0-9_]{0,63}$")

# browser_* 的 11 个工具名与 modes.py 的历史清单一致；这里写死是为了让分组本身
# 不依赖 app.tools.browser 的注册副作用（groups 是被 registry 与 composition 共同
# 引用的最底层模块，不应反向 import 任何工具实现）。
_BROWSER_TOOLS: tuple[str, ...] = (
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
)


@dataclass(frozen=True)
class ToolGroup:
    """一个可整体开关的工具组。"""

    id: str
    title: str
    description: str
    tools: tuple[str, ...]


_GROUP_LIST: tuple[ToolGroup, ...] = (
    ToolGroup(
        id="memory",
        title="记忆",
        description="跨会话记忆的检索、写入与清理",
        tools=("recall", "remember", "forget", "memory_search"),
    ),
    ToolGroup(
        id="skills",
        title="技能",
        description="技能的发现、安装、生成与执行",
        tools=("skill_list", "skill_run", "skill_install", "skill_generate", "skill_discover"),
    ),
    ToolGroup(
        id="web",
        title="联网",
        description="联网搜索与 URL 正文抓取",
        tools=("web_search", "web_fetch"),
    ),
    ToolGroup(
        id="fs_read",
        title="文件读取",
        description="目录列举、文件读取、骨架与内容检索",
        tools=(
            "read_file",
            "outline_file",
            "ls",
            "grep_files",
            "search_files",
            "glob_files",
            "read_image",
            "read_archive",
        ),
    ),
    ToolGroup(
        id="fs_write",
        title="文件写入",
        description="新建、整体覆盖、精确编辑与跨文件替换",
        tools=("write_file", "edit_file", "replace_in_files", "delete_file"),
    ),
    ToolGroup(
        id="shell",
        title="命令执行",
        description="一次性命令、常驻 shell 与 Python 执行",
        tools=("shell_exec", "execute_python", "persistent_shell"),
    ),
    ToolGroup(
        id="jobs",
        title="后台作业",
        description="长命令后台运行、轮询、终止与清单",
        tools=("run_in_background", "job_output", "job_kill", "job_list"),
    ),
    ToolGroup(
        id="code_exec",
        title="程序化执行",
        description="在受限沙箱内运行批量脚本（run_code）",
        tools=("run_code",),
    ),
    ToolGroup(
        id="git",
        title="版本控制",
        description="工作区状态、差异、日志、提交与分支（本地写操作受策略约束）",
        tools=("git_status", "git_diff", "git_log", "git_commit", "git_branch"),
    ),
    ToolGroup(
        id="delegation",
        title="委派",
        description="子代理派发、运行列表、结果读取、重跑与恢复",
        tools=(
            "subagent",
            "list_subagent_runs",
            "read_subagent_result",
            "rerun_subagent",
            "resume_subagent",
        ),
    ),
    ToolGroup(
        id="browser",
        title="浏览器",
        description="Playwright 后端的浏览器自动化",
        tools=_BROWSER_TOOLS,
    ),
    ToolGroup(
        id="media",
        title="多媒体",
        description="产物生成、图像/视频/语音理解与本地语音合成",
        tools=(
            "media_create",
            "image_generate",
            "vision_analyze",
            "video_analyze",
            "speech_to_text",
            "text_to_speech",
            "file_analyzer",
        ),
    ),
    ToolGroup(
        id="kb",
        title="知识库",
        description="知识库条目列举与检索",
        tools=("kb_list", "kb_search"),
    ),
    ToolGroup(
        id="pm",
        title="需求工程",
        description="PRD、技术设计、任务拆解与需求校验",
        tools=("prd_generate", "tech_design", "task_decompose", "requirement_validate"),
    ),
    ToolGroup(
        id="lsp",
        title="语言服务",
        description="代码跳转定义与诊断",
        tools=("lsp_definition", "lsp_diagnostics"),
    ),
    ToolGroup(
        id="planning",
        title="规划与上下文",
        description="任务清单与模型自主整理上下文",
        tools=("compact_conversation", "todo_write"),
    ),
    ToolGroup(
        id="capability",
        title="能力入口",
        description="外部能力代理与按需工具发现",
        tools=("use_capability", "tool_search"),
    ),
    ToolGroup(
        id="utilities",
        title="通用辅助",
        description="并排择优、向用户提问、取回工具结果原文",
        tools=("best_of_n", "ask_user", "read_tool_result"),
    ),
)


def _build_index(groups: tuple[ToolGroup, ...]) -> dict[str, ToolGroup]:
    index: dict[str, ToolGroup] = {}
    seen_tools: dict[str, str] = {}
    for group in groups:
        if not _GROUP_ID_RE.fullmatch(group.id):
            raise ValueError(f"非法工具组 id: {group.id!r}")
        if group.id in index:
            raise ValueError(f"重复的工具组 id: {group.id}")
        if not group.tools:
            raise ValueError(f"工具组不能为空: {group.id}")
        for name in group.tools:
            if name in seen_tools:
                raise ValueError(
                    f"工具 {name!r} 同时属于 {seen_tools[name]} 与 {group.id}（分组必须互不重叠）"
                )
            seen_tools[name] = group.id
        index[group.id] = group
    return index


_INDEX = _build_index(_GROUP_LIST)
_TOOL_TO_GROUP: Mapping[str, str] = MappingProxyType(
    {name: group.id for group in _GROUP_LIST for name in group.tools}
)

#: 只读视图：group id -> ToolGroup（保持声明顺序）。
GROUPS: Mapping[str, ToolGroup] = MappingProxyType(_INDEX)


def group_ids() -> tuple[str, ...]:
    """全部工具组 id（声明顺序）。"""
    return tuple(_INDEX)


def group_for(tool_name: str) -> str:
    """工具所属的静态分组 id；未分组（MCP/插件/动态工具）返回空串。"""
    return _TOOL_TO_GROUP.get(tool_name, "")


def tools_covered() -> frozenset[str]:
    """全部静态分组覆盖到的工具名。"""
    return frozenset(_TOOL_TO_GROUP)


def tools_in_groups(group_ids_wanted: Iterable[str]) -> frozenset[str]:
    """若干工具组的工具并集；含未知组时抛 ``KeyError``（调用方应先做诊断）。"""
    names: set[str] = set()
    for group_id in group_ids_wanted:
        group = _INDEX.get(group_id)
        if group is None:
            raise KeyError(group_id)
        names.update(group.tools)
    return frozenset(names)
