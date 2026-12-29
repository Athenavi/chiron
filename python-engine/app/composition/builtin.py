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
from app.tools.groups import (
    CODE_TOOL_EXCLUDES,
    CODE_TOOL_GROUPS,
    STANDARD_TOOL_EXCLUDES,
    STANDARD_TOOL_GROUPS,
)

#: 编码组合的 persona —— 与 app/agent/modes.py 的 CODE persona 文本逐字节一致。
CODE_PERSONA = (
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
)

# 组开关与工具级 exclude 的声明见 app/tools/groups.py（单一来源）；此处只组装
# CompositionSpec，modes.py 用同一份声明派生 CORE/CODE_TOOL_NAMES。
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
            tool_groups=STANDARD_TOOL_GROUPS,
            tool_include=(),
            tool_exclude=STANDARD_TOOL_EXCLUDES,
        ),
        "code": CompositionSpec(
            id="code",
            name="编码",
            description="编码闭环：定位 → 读取 → 编辑 → 运行验证 → 查看差异。",
            kernel="native",
            persona=CODE_PERSONA,
            include_context=True,
            enable_compaction=True,
            tool_groups=CODE_TOOL_GROUPS,
            tool_include=(),
            tool_exclude=CODE_TOOL_EXCLUDES,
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
