"""内置组合：``standard``（原 normal）与 ``code``。

逐字节等价（用户确认的 S0 门槛）：两份内置组合解析出的工具面与 ``modes.py`` 的
``CORE_TOOL_NAMES`` / ``CODE_TOOL_NAMES`` 完全一致，persona / 上下文 / 压缩开关与
``get_mode_config("normal"|"code")`` 完全一致。S0 不改 ``modes.py`` 的行为，
由 ``tests/test_composition_s0.py`` 的等价测试守门，防止两处声明漂移。

``mode_overrides.json`` 是部署级叠加层（出现在诊断里），**不进入**等价基线：
等价比较的是没有被覆盖时的内置默认。
"""

from __future__ import annotations

from collections.abc import Mapping
from types import MappingProxyType

from app.composition.schema import CompositionSpec

#: 编码组合的 persona —— 与 app/agent/modes.py 的 CODE persona 文本逐字节一致。
CODE_PERSONA = (
    "You are a coding agent working inside a sandboxed workspace.\n\n"
    "Work in small verified steps: locate (grep_files/glob_files) → read → edit → "
    "run the check → inspect the diff with git_diff. Never claim a change works "
    "without running the relevant command; if you cannot verify it, say so plainly.\n\n"
    "Prefer edit_file for surgical changes and write_file only for new or fully "
    "rewritten files. Batch mechanical multi-file edits in one run_code program "
    "instead of many separate round trips.\n\n"
    "When a command fails, read the actual error before changing anything, and fix "
    "the root cause rather than the symptom."
)

# ── standard（历史 normal / minimal）──────────────────────────────────────────
# 工具组按领域整组启用，再用工具级 exclude 精确对齐历史 CORE_TOOL_NAMES。
# 为什么不用更细的组来表达差异：组是给用户看的可开关单位，粒度应保持领域语义；
# 历史上「normal 有、code 没有」的个别工具（如 delete_file / execute_python）用
# exclude 表达更直观，也避免把一个领域拆成十几个只有单个工具的组。
_STANDARD_GROUPS: tuple[str, ...] = (
    "memory",
    "skills",
    "web",
    "fs_read",
    "fs_write",
    "shell",
    "jobs",
    "git",
    "delegation",
    "browser",
    "media",
    "planning",
    "capability",
    "utilities",
)
_STANDARD_EXCLUDES: tuple[str, ...] = (
    # fs_read：normal 只保留 read_file / outline_file / ls / grep_files / search_files
    "glob_files",
    "read_image",
    "read_archive",
    # fs_write：normal 没有精确编辑用的 edit_file
    "edit_file",
    # shell：normal 没有常驻 shell
    "persistent_shell",
    # git：normal 只看状态
    "git_diff",
    "git_log",
    "git_commit",
    "git_branch",
    # delegation：normal 不主动重跑/恢复历史子代理
    "rerun_subagent",
    "resume_subagent",
    # media：normal 只保留产物生成 media_create
    "image_generate",
    "vision_analyze",
    "video_analyze",
    "speech_to_text",
    "text_to_speech",
    "file_analyzer",
    # skills：normal 只列与运行已装技能
    "skill_install",
    "skill_generate",
    "skill_discover",
    # memory：normal 只召回与记住
    "forget",
    "memory_search",
    # capability：tool_search / ask_user 由运行时平台固定附加，不属于静态组合面
    "tool_search",
    # utilities：normal 保留 best_of_n；ask_user 同样由运行时固定附加
    "ask_user",
    "read_tool_result",
)

# ── code ─────────────────────────────────────────────────────────────────────
# 与 standard 的差别不是「工具更多」，而是编码闭环：定位 → 读 → 改 → 跑 → 看差异。
# 刻意不含 delete_file（删除不可逆，需要切回 standard 走人工确认）。
_CODE_GROUPS: tuple[str, ...] = (
    "skills",
    "web",
    "fs_read",
    "fs_write",
    "shell",
    "jobs",
    "code_exec",
    "git",
    "delegation",
    "planning",
    "capability",
)
_CODE_EXCLUDES: tuple[str, ...] = (
    # fs_read：code 用 glob_files 定位，但没有 search_files / read_image / read_archive
    "search_files",
    "read_image",
    "read_archive",
    # fs_write：编码模式刻意不含 delete_file
    "delete_file",
    # shell：code 用 persistent_shell 而不是一次性的 execute_python
    "execute_python",
    # git：code 看状态与差异，不做 commit/branch/日志
    "git_log",
    "git_commit",
    "git_branch",
    # delegation：不主动重跑/恢复历史子代理
    "rerun_subagent",
    "resume_subagent",
    # skills：只列与运行
    "skill_install",
    "skill_generate",
    "skill_discover",
    # capability：tool_search 由运行时固定附加
    "tool_search",
)

BUILTIN_IDS: tuple[str, ...] = ("standard", "code")

#: 内置组合声明（revision 固定为 1）。解析请走 ``app.composition.resolver``。
BUILTIN_COMPOSITIONS: Mapping[str, CompositionSpec] = MappingProxyType(
    {
        "standard": CompositionSpec(
            id="standard",
            name="标准",
            description="通用助手：日常问答、文件与联网工具、浏览器、媒体与后台作业。",
            kernel="native",
            include_context=True,
            enable_compaction=True,
            tool_groups=_STANDARD_GROUPS,
            tool_include=(),
            tool_exclude=_STANDARD_EXCLUDES,
        ),
        "code": CompositionSpec(
            id="code",
            name="编码",
            description="编码闭环：定位 → 读取 → 编辑 → 运行验证 → 查看差异。",
            kernel="native",
            persona=CODE_PERSONA,
            include_context=True,
            enable_compaction=True,
            tool_groups=_CODE_GROUPS,
            tool_include=(),
            tool_exclude=_CODE_EXCLUDES,
        ),
    }
)

#: 历史 ``mode`` 字符串 → 组合 id 的兼容映射（未知/空回落 standard，与旧行为一致）。
LEGACY_MODE_ALIASES: Mapping[str, str] = MappingProxyType(
    {
        "normal": "standard",
        "minimal": "standard",
        "standard": "standard",
        "code": "code",
    }
)


def legacy_mode_to_composition_id(mode: str | None) -> str:
    """把旧客户端/旧会话的 ``mode`` 映射到组合 id；未知值安全回落到 standard。"""
    return LEGACY_MODE_ALIASES.get((mode or "").strip().lower(), "standard")
