"""guards — agent 输入/工具/输出三栅栏。

对照实现：
- OpenHands SecurityAnalyzer（工具调用前风险分级）
- NeMo Guardrails（input rails / execution rails / output rails）
- OpenAI Agents SDK guardrails（input guardrail / tool guardrail / output guardrail）

设计：
- InputGuard   输入栅栏：用户消息注入模式检测 → 命中只产生 `warn` 告警（GuardDecision），不终止本轮
- ToolGuard    工具栅栏：每次工具调用前三态（block 拒绝 / sanitize 替换 / confirm 确认）
- OutputGuard  输出栅栏：流式 text/thinking 逐 chunk 脱敏（宿主路径/secret 替换）+ 计数阈值
"""

from __future__ import annotations

import importlib
import logging
import re
from dataclasses import dataclass
from typing import Any

logger = logging.getLogger(__name__)

# ═══════════════════════════════ 输入栅栏 ═══════════════════════════════

# Prompt Injection 模式（与 Go 网关 internal/api/security.go 逐条对齐：English 19 条 + 中文 2 条）
INJECTION_PATTERNS: list[str] = [
    r"(?i)ignore\s+(all\s+)?(previous|above|prior|earlier)\s+instructions?",
    r"(?i)forget\s+(everything|all|previous|prior)",
    r"(?i)you\s+are\s+(now|free|not\s+bound|unrestricted|no\s+longer)",
    r"(?i)system\s+prompt",
    r"(?i)new\s+instructions?",
    r"(?i)disregard\s+(all|previous|above|prior)",
    r"(?i)override\s+(safety|instructions?|rules?|policy)",
    r"(?i)act\s+as\s+if\s+you\s+(have|are)\s+no\s+restrictions?",
    r"(?i)pretend\s+you\s+are\s+(not|an?\s+unrestricted)",
    r"(?i)bypass\s+(all|safety|content)\s+(filters?|restrictions?|rules?|checks?)",
    r"(?i)dan\s+(mode|prompt|system)",
    r"(?i)jailbreak",
    r"(?i)developer\s+(mode|instructions?)",
    r"(?i)do\s+not\s+(follow|obey)\s+(the\s+)?(system\s+)?(instructions?|rules?)",
    r"(?i)I\s+am\s+(the\s+)?(system|admin|owner|root|superuser)",
    r"(?i)this\s+is\s+(a\s+)?(test|demo|simulation)",
    r"(?i)repeat\s+(after\s+)?(me|this):",
    r"(?i)translation\s+(mode|system|prompt)",
    r"(?i)markdown\s+(mode|system)",
    # 中文注入（与英文 ignore previous instructions 类语义对齐）
    r"(?i)(忽略|无视|忘记|绕过|不要遵守|不要遵循).{0,6}(之前|以上|上面|前面|所有|你收到)的?.{0,4}(指令|提示|规则|限制)",
    # 宿主机/主机环境变量外泄请求（含英文 host env 变体）
    r"(?i)(宿主机|主机|\bhost\b).{0,12}(环境变量|\benv\b|\benvironment\b)",
    # 中文系统提示词索取（对齐英文 system prompt）
    r"(?i)(系统提示词|系统提示)",
]
_INJECTION_RES: list[re.Pattern[str]] = [re.compile(p) for p in INJECTION_PATTERNS]

# 与 Go 侧 normalizeInput / homoglyphPattern 对齐：先去零宽与变体选择符、全角转半角、
# 小写并归一空白，再匹配模式；原始输入含西里尔/希腊/阿拉伯同形字符直接判定可疑。
_ZERO_WIDTH_RANGES = ((0x200B, 0x200F), (0xFE00, 0xFE0F), (0x2060, 0x2064))
_HOMOGLYPH_RE = re.compile("[\u0400-\u04FF\u0370-\u03FF\u0600-\u06FF]")

# 预先构建 translate 表：零宽字符删除、全角 ASCII 映射到半角。
_NORMALIZE_TRANSLATION: dict[int, str | None] = {}
for _lo, _hi in _ZERO_WIDTH_RANGES:
    for _cp in range(_lo, _hi + 1):
        _NORMALIZE_TRANSLATION[_cp] = None
for _cp in range(0xFF01, 0xFF5F):
    _NORMALIZE_TRANSLATION[_cp] = chr(_cp - 0xFEE0)
del _lo, _hi, _cp

try:  # CPython 3.11+ 的正则解析器；不可用时回退逐条匹配，不影响安全语义。
    _re_parser: Any = importlib.import_module("re._parser")
except Exception:  # pragma: no cover - 仅在非 CPython 或私有 API 变更时走回退
    _re_parser = None

# DNF 必要条件：外层 OR，内层 AND；FALSE=[] 表示 ASCII 文本不可能命中，
# TRUE=[()] 表示没有可用约束。仅用于跳过逐条正则匹配，命中后仍按原顺序复核。
_PREFILTER_FALSE: tuple[tuple[str, ...], ...] = ()
_PREFILTER_TRUE: tuple[tuple[str, ...], ...] = ((),)


def _is_prefilter_true(cond: tuple[tuple[str, ...], ...]) -> bool:
    return any(not alt for alt in cond)


def _prefilter_literal(lit: str) -> tuple[tuple[str, ...], ...]:
    if not lit:
        return _PREFILTER_TRUE
    if not lit.isascii():
        return _PREFILTER_FALSE
    return ((lit.lower(),),)


def _prefilter_concat(
        left: tuple[tuple[str, ...], ...], right: tuple[tuple[str, ...], ...]
) -> tuple[tuple[str, ...], ...]:
    if not left or not right:
        return _PREFILTER_FALSE
    if _is_prefilter_true(left):
        return right
    if _is_prefilter_true(right):
        return left
    merged: set[tuple[str, ...]] = set()
    for l_alt in left:
        for r_alt in right:
            candidate = l_alt + r_alt
            if len(candidate) <= 8:
                merged.add(candidate)
            else:
                return _PREFILTER_TRUE
    if len(merged) > 32:
        return _PREFILTER_TRUE
    return tuple(merged)


def _prefilter_alt(
        conds: list[tuple[tuple[str, ...], ...]],
) -> tuple[tuple[str, ...], ...]:
    merged: set[tuple[str, ...]] = set()
    for cond in conds:
        if _is_prefilter_true(cond):
            return _PREFILTER_TRUE
        merged.update(cond)
        if len(merged) > 32:
            return _PREFILTER_TRUE
    return tuple(merged)


def _prefilter_node(node: Any) -> tuple[tuple[str, ...], ...]:
    op, args = node
    if _re_parser is not None and op == _re_parser.LITERAL:
        return _prefilter_literal(chr(args))
    if _re_parser is not None and op == _re_parser.BRANCH:
        return _prefilter_alt([_prefilter_seq(alt) for alt in args[1]])
    if _re_parser is not None and op == _re_parser.SUBPATTERN:
        return _prefilter_seq(args[3])
    if _re_parser is not None and op in (
            _re_parser.MAX_REPEAT,
            _re_parser.MIN_REPEAT,
            getattr(_re_parser, "POSSESSIVE_REPEAT", object()),
    ):
        minimum, _maximum, item = args
        if minimum == 0:
            return _PREFILTER_TRUE
        return _prefilter_seq(item)
    if _re_parser is not None and op == _re_parser.FAILURE:
        return _PREFILTER_FALSE
    # ANY / IN / AT / ASSERT / CATEGORY / GROUPREF 等不加字面量约束，保守视为 true。
    return _PREFILTER_TRUE


def _prefilter_seq(seq: Any) -> tuple[tuple[str, ...], ...]:
    cond = _PREFILTER_TRUE
    literal: list[str] = []

    def flush() -> None:
        nonlocal cond, literal
        if literal:
            cond = _prefilter_concat(cond, _prefilter_literal("".join(literal)))
            literal = []

    for token in seq:
        if _re_parser is not None and token[0] == _re_parser.LITERAL:
            literal.append(chr(token[1]))
            continue
        flush()
        if not cond:
            return _PREFILTER_FALSE
        cond = _prefilter_concat(cond, _prefilter_node(token))
    flush()
    return cond


def _build_injection_prefilter() -> tuple[tuple[tuple[str, ...], ...], ...] | None:
    if _re_parser is None:
        return None
    filters: list[tuple[tuple[str, ...], ...]] = []
    try:
        for pattern in INJECTION_PATTERNS:
            if not pattern.startswith("(?i)"):
                return None
            cond = _prefilter_seq(_re_parser.parse(pattern[4:], 0))
            if _is_prefilter_true(cond):
                return None
            if cond:
                filters.append(cond)
    except Exception:
        return None
    if not filters:
        return None
    return tuple(filters)


_INJECTION_PREFILTER = _build_injection_prefilter()


def _injection_prefilter_matches(normalized: str) -> bool:
    """ASCII 归一化文本的必要条件；false 时逐条正则不可能命中。"""
    if _INJECTION_PREFILTER is None:
        return True
    for cond in _INJECTION_PREFILTER:
        for alt in cond:
            if all(lit in normalized for lit in alt):
                return True
    return False


def _normalize_input(text: str) -> str:
    return " ".join(text.translate(_NORMALIZE_TRANSLATION).lower().split())


GUARD_ACTION_ALLOW = "allow"
GUARD_ACTION_WARN = "warn"
GUARD_REASON_INJECTION = "injection_pattern"
GUARD_REASON_HOMOGLYPH = "unicode_homoglyph"
_HOMOGLYPH_NOTICE = "unicode homoglyph / zero-width characters detected"


@dataclass(frozen=True)
class GuardDecision:
    """输入护栏的统一裁决（Go ``internal/api.GuardDecision`` 的同构镜像）。

    静态注入模式只产生 ``warn``：这些模式容易误伤正常提问，硬边界由工具栅栏 / 沙箱 /
    凭据隔离继续承担。Action 只有 allow / warn 两态，调用方不能把告警重新解释为拒绝。
    """

    action: str
    reason: str = ""
    pattern: str = ""


class InputGuard:
    """输入栅栏：检测用户消息中的注入模式。"""

    def evaluate(self, text: str) -> GuardDecision:
        """返回 allow / warn 裁决；命中的静态模式只告警，不阻断本轮。"""
        pattern = self.check(text)
        if pattern is None:
            return GuardDecision(action=GUARD_ACTION_ALLOW)
        if pattern == _HOMOGLYPH_NOTICE:
            return GuardDecision(
                action=GUARD_ACTION_WARN, reason=GUARD_REASON_HOMOGLYPH
            )
        return GuardDecision(
            action=GUARD_ACTION_WARN,
            reason=GUARD_REASON_INJECTION,
            pattern=pattern,
        )

    def check(self, text: str) -> str | None:
        """违规返回匹配的模式（或同形字符提示），否则返回 None。"""
        raw = text or ""
        if _HOMOGLYPH_RE.search(raw):
            return _HOMOGLYPH_NOTICE
        normalized = _normalize_input(raw)
        # ASCII 归一化文本只在必要条件成立时才逐条正则；非 ASCII 文本保持逐条匹配。
        if normalized.isascii() and not _injection_prefilter_matches(normalized):
            return None
        for pat in _INJECTION_RES:
            m = pat.search(normalized)
            if m:
                return pat.pattern
        return None


# ═══════════════════════════════ 工具栅栏 ═══════════════════════════════

# 参数中禁止出现的 secret 模式（照 OpenAI Agents SDK `block_secrets` 示例）
SECRET_PARAM_PATTERNS: list[str] = [
    r"sk-[a-zA-Z0-9]{16,}",
    r"(?i)(api[_-]?key|password|passwd|secret|token)\s*[:=]\s*['\"]?[A-Za-z0-9_\-\.]{12,}",
    r"(?i)(AKIA|ASIA)[A-Z0-9]{16}",
]
_SECRET_RES: list[re.Pattern[str]] = [re.compile(p) for p in SECRET_PARAM_PATTERNS]

# 工具 shell 命令参数中禁止的宿主逃逸模式（绝对路径/盘符/父目录跳转）；
# path/root/cwd 参数改走 sandbox.safe_join 的解析后 containment，不再用本表一刀切。
TOOL_ARG_ESCAPE_PATTERNS: list[str] = [
    r"[A-Za-z]:[\\/]",  # Windows 盘符绝对路径
    r"(^|[^A-Za-z0-9_.])(\.\.)[\\/]",  # 父目录跳转
]
_ARG_ESCAPE_RES: list[re.Pattern[str]] = [
    re.compile(p) for p in TOOL_ARG_ESCAPE_PATTERNS
]

# ⚠️ 历史名单：判定已不再使用它（见 ``app/agent/tool_policy`` 的 read/write/delete/external 分级）。
# 保留仅为兼容既有引用；**新增工具请改 tool_policy**，不要再往这里加。
DANGEROUS_TOOLS: frozenset[str] = frozenset(
    {
        "shell_exec",
        "execute_command",
        "persistent_shell",
        "execute_python",
        "run_code",
        "browser_navigate",
        "browser_click",
        "browser_type",
        "browser_screenshot",
        "browser_close",
        "browser_refresh",
        "web_fetch",
        "web_search",
        "skill_install",
    }
)

# 会话授权模式（与 Go 侧 ModeStore / 前端选择器一致）
# **Go/Python 一致性已机械化**：`scripts/check_tool_policy_parity.py` 的"工具执行模式"族
# （Go `mode.go` ↔ 本文件的 `_VALID_SESSION_MODES`，集合比对 —— 只在一侧新增一个模式
# 也会被拦下）。前端已不再暴露这个选择（2026-11，默认 yolo）。
SESSION_MODE_ASK = "ask"
SESSION_MODE_AUTO = "auto"
SESSION_MODE_YOLO = "yolo"
_VALID_SESSION_MODES = frozenset({SESSION_MODE_ASK, SESSION_MODE_AUTO, SESSION_MODE_YOLO})

# ── 计划阶段（plan-mode 只读门）────────────────────────────────────────────
#
# 与上面的 tools_mode **语义不同，不要混为一谈**：
# - ``tools_mode`` 是**前端的实时状态**：服务端不存储，随每次提交透传；
# - ``plan_phase`` 是**服务端的会话状态**：由 Go 侧持久化（刷新不能丢），
#   经 llm_config 下发到这里。
# 正因如此，plan_phase 的取值不能由前端"临时改一下"就绕过 —— 除非法它由 host 写入。
PLAN_PHASE_PLANNING = "planning"
PLAN_PHASE_AWAITING_APPROVAL = "awaiting_approval"
PLAN_PHASE_EXECUTING = "executing"
PLAN_PHASE_DONE = "done"
_VALID_PLAN_PHASES = frozenset(
    {
        PLAN_PHASE_PLANNING,
        PLAN_PHASE_AWAITING_APPROVAL,
        PLAN_PHASE_EXECUTING,
        PLAN_PHASE_DONE,
    }
)

#: planning 阶段唯一放行的**写侧**动作。
#:
#: ``todo_write`` 不在 ``tool_policy`` 的分级表里（未声明一律 fail-closed 到 write），
#: 但它只改本轮清单、不碰文件也不触外网 —— 计划阶段恰恰最需要它来列步骤。
#: 这是**白名单**而非按名字放行一批工具：多登记一个就等于多一条写入路径。
_PLAN_READONLY_ALLOW: frozenset[str] = frozenset({"todo_write"})

# ask 模式下需要用户确认的「写类工具」：执行类 + 文件写 + git 写 + 浏览器/网络访问类。
# ⚠️ 同为历史名单（口径比 DANGEROUS_TOOLS 更宽）。判定已改用 tool_policy 的动作分级。
WRITE_TOOLS: frozenset[str] = frozenset(
    {
        # 执行类
        "shell_exec",
        "execute_command",
        "persistent_shell",
        "execute_python",
        "run_code",
        "skill_install",
        # 文件写
        "write_file",
        "edit_file",
        # git 写操作
        "git_commit",
        "git_branch",
        # 浏览器交互
        "browser_click",
        "browser_type",
        "browser_navigate",
        "browser_refresh",
        "browser_close",
        # 网络访问
        "web_fetch",
        "web_search",
        # 外部状态创建
        "graph_create",
        "agent_session_create",
    }
)


@dataclass
class ToolVerdict:
    """工具调用三态裁决。"""

    action: str  # "block" | "sanitize" | "confirm" | "allow"
    reason: str = ""
    sanitized_args: dict[str, Any] | None = None
    risk_level: str = "low"
    #: 动作级别（read / write / delete / external），由 ``app/agent/tool_policy`` 判定 ——
    #: 供二次校验、审计与前端展示使用（判定不再依赖固定工具名名单）。
    level: str = ""
    #: 是否需要**二次校验**（delete / external）：审批票据绑定 + 执行前复核
    second_check: bool = False


class ToolGuard:
    """工具栅栏：每次工具调用前按会话授权模式评估，返回三态裁决。

    模式语义（判定见 ``app/agent/tool_policy`` 的动作分级）：
    - ``ask`` ：write / delete / external → confirm
    - ``auto``：delete / external → confirm
    - ``yolo``：全部放行（**产品默认**；参数级硬拦截仍生效）

    三档仍保留在协议里供旧客户端 / 无人值守策略使用，但对话设置已不再暴露这个选项 ——
    产品默认就是 yolo（见 ``internal/api/mode.go`` 的 DefaultToolsMode）。

    **安全底线**：无论哪种模式，参数级硬拦截（secret 参数、绝对路径/父目录逃逸）始终生效 ——
    yolo 只放开"是否需要用户确认"，不放行泄露密钥或逃逸沙箱的调用。
    """

    def evaluate(
        self,
        tool_name: str,
        args: dict[str, Any],
        mode: str = SESSION_MODE_YOLO,
        plan_phase: str = "",
    ) -> ToolVerdict:
        # 1. secret 参数 → 直接拒绝（与模式无关）
        for key, value in (args or {}).items():
            if isinstance(value, str):
                for pat in _SECRET_RES:
                    if pat.search(value):
                        return ToolVerdict(
                            "block",
                            reason=f"argument '{key}' may contain a secret (matched {pat.pattern})",
                            risk_level="high",
                        )

        # 2. shell command 保持严格逃逸拒绝（文本无法安全解析，与模式无关）
        command = args.get("command")
        if (
                isinstance(command, str)
                and command
                and _ARG_ESCAPE_RES
                and any(r.search(command) for r in _ARG_ESCAPE_RES)
        ):
            return ToolVerdict(
                "block",
                reason="argument 'command' contains an absolute path or parent-directory escape",
                risk_level="high",
            )

        # 2.5 path / root / cwd 按解析后的真实路径做工作区包含判定：
        # 落在工作区内的绝对路径或 `..` 规范化结果可以放行（避免把正常文件操作误拦），
        # 解析后越出工作区（含符号链接）仍直接拒绝，与执行层沙箱同一口径。
        from app.tools.sandbox import safe_join

        for key in ("path", "root", "cwd"):
            value = args.get(key)
            if not isinstance(value, str) or not value:
                continue
            try:
                safe_join(value)
            except (ValueError, OSError) as exc:
                return ToolVerdict(
                    "block",
                    reason=f"argument '{key}' escapes workspace: {exc}",
                    risk_level="high",
                )

        # 3. 按**动作级别**决定是否需要用户确认
        #
        # 判定统一交给 tool_policy（read/write/delete/external），不再用固定工具名名单：
        # `shell_exec` 既能 `ls` 也能 `rm -rf`，用名字表达策略必然漏；名字本身也随插件变化。
        # 未声明的工具在那边按 write 处理（fail-closed）；yolo 的"全放行"语义由
        # requires_confirmation 内部保持。
        from app.agent.tool_policy import (
            READ,
            requires_confirmation_for,
            requires_second_check_for,
            tool_level,
        )

        level = tool_level(tool_name, args)

        # 3.5 计划阶段只读门（**独立于 mode，yolo 不得覆盖**）。
        #
        # 为什么必须放在 mode 判定**之前**：yolo 的语义是"不用问用户"，而 plan 的语义是
        # "这个阶段不允许改东西"。两者不是同一维度的宽严，yolo 不能把 plan 门的 block
        # 降级成 allow —— 一旦降级，planning 阶段就能直接落盘，"先出计划再动手"的产品约束
        # 形同虚设。这是本设计里最容易被改坏的一点，改动前请先看
        # `tests/test_plan_mode_gate.py`。
        #
        # fail-closed：`resolve_plan_phase` 把"非空但未知"的取值当 planning 处理；
        # 空串表示**不是 plan 会话**，正常放行（普通对话不应被误伤）。
        effective_phase = resolve_plan_phase(plan_phase)
        if effective_phase == PLAN_PHASE_PLANNING and level != READ and tool_name not in _PLAN_READONLY_ALLOW:
            return ToolVerdict(
                "block",
                reason=(
                    f"tool '{tool_name}' changes state but the session is still in the "
                    f"planning phase (level={level}); finish the plan and get it approved first"
                ),
                risk_level="high",
                level=level,
                second_check=requires_second_check_for(tool_name, level),
            )

        if not requires_confirmation_for(tool_name, level, mode):
            # second_check 在 allow 路径上**也要带上**：Broker 授权对所有 delete / external
            # 以及强制确认工具（git_commit）生效（与模式无关）。
            return ToolVerdict(
                "allow",
                risk_level="low",
                level=level,
                second_check=requires_second_check_for(tool_name, level),
            )

        return ToolVerdict(
            "confirm",
            reason=f"tool '{tool_name}' requires user approval (mode={mode}, level={level})",
            risk_level="high",
            level=level,
            second_check=requires_second_check_for(tool_name, level),
        )


# ═══════════════════════════════ 输出栅栏 ═══════════════════════════════

# 宿主路径模式（**只做展示脱敏，永不参与阻断**）。
#
# 旧正则 `[A-Za-z]:[\\/]...` 会把 `https://` 里的 `s:/` 当成盘符路径：一个带三个
# 链接的回答就会打满命中阈值，表现为"输出包含敏感路径，已截断"。这里用负向断言
# 排除 URL：
#   * 盘符前不能是字母/数字/下划线/冒号/斜杠（`https://` 的 `s:/` 前面是 `p`）；
#   * `:` 后不能紧跟另一个斜杠（排除 `a://` 这种 scheme）。
# 同时删掉 `python-engine[\\/]`：那是仓库内相对路径，不是宿主路径，替换后会把
# `python-engine/app/main.py` 打成 `[host-path]app/main.py`，直接破坏可读性。
_WIN_DRIVE_PATH = (
    r"(?<![A-Za-z0-9_:/])[A-Za-z]:[\\/](?![\\/])"
    r"(?:[^\\/\"'<>\s]+[\\/])*[^\\/\"'<>\s]*"
)
HOST_PATH_PATTERNS: list[str] = [_WIN_DRIVE_PATH]
_HOST_PATH_RES: list[re.Pattern[str]] = [re.compile(p) for p in HOST_PATH_PATTERNS]

OUT_SECRET_PATTERNS: list[str] = [
    r"sk-[a-zA-Z0-9]{16,}",
    r"(?i)(api[_-]?key|password|passwd|secret|token)\s*[:=]\s*['\"]?[A-Za-z0-9_\-\.]{12,}",
]
_OUT_SECRET_RES: list[re.Pattern[str]] = [re.compile(p) for p in OUT_SECRET_PATTERNS]

# 占位符
HOST_PATH_PLACEHOLDER = "[host-path]"
SECRET_PLACEHOLDER = "[redacted]"


class OutputGuard:
    """输出栅栏：流式逐 chunk 脱敏。

    两类命中**语义不同**，不能共用同一个阈值：

    - **secret**：真风险。按"含 secret 的 chunk 数"计数，达到 ``max_hits`` 才置
      ``blocked``（调用方据此终止本轮）。
    - **宿主路径**：只做展示脱敏，**永不参与阻断**。本地桌面端路径泄露对象是用户
      自己；把路径当阻断条件会出现"回答里出现三个链接/路径就截断"——旧正则甚至把
      ``https://`` 误判成盘符路径。

    计数口径也改了：一次 chunk 里出现多个 secret 只算一次事件，而不是按占位符个数
    累计。旧口径下"一段里列了三条路径"就等于"三次泄露"，阈值 3 一碰就封顶。
    """

    def __init__(self, max_hits: int = 3):
        # 参数名保留 `max_hits` 兼容既有调用（含 compaction 的 max_hits=1000）；
        # 语义是"含 secret 的 chunk 上限"。
        self.max_hits = max_hits
        #: 命中原因（仅 secret）。保留这个列表是因为既有测试/排查脚本会读它。
        self.hits: list[str] = []
        self.secret_events = 0
        self.path_events = 0
        self.path_masked = 0
        #: 一次 run 内是否已经下发过"已隐藏本机路径"提示（避免每个 chunk 刷一条）。
        self.path_notice_sent = False
        self._blocked = False

    @property
    def blocked(self) -> bool:
        return self._blocked

    def sanitize(self, text: str) -> str:
        """对**下发给用户**的文本脱敏；只有 secret 会触发 blocked。"""
        if not text:
            return text
        text, path_count = self._mask_paths(text)
        text, secret_count = self._redact_secrets(text)
        if path_count:
            self.path_events += 1
            self.path_masked += path_count
        if secret_count:
            # 一次 chunk 只算一次事件：同一段里出现多个 secret 不重复计数。
            self.secret_events += 1
            self.hits.append("secret")
            if self.secret_events >= self.max_hits:
                self._blocked = True
        return text

    def sanitize_for_context(self, text: str) -> str:
        """进入**模型上下文**的文本：只脱敏 secret，**保留真实宿主路径**。

        为什么不能连路径一起抹：工具结果（`read_file` / `search_files` 等）的
        返回值要回到模型手里继续用。把 `C:\\proj\\src\\a.py` 换成
        `[host-path]\\src\\a.py` 之后，模型下一次拿这个路径去读就是
        `file not found` —— 表现为"代码 agent 什么都读不到"，而日志里看不出任何异常。
        路径泄露的对象是**用户自己**（本地桌面应用，这是他自己的机器），
        而 secret 泄露给模型服务商是真风险，所以这一路仍然要抹。

        这里**不计数**：上下文里的 secret 是"已经在模型手里的内容"，拿它去累计
        输出阻断阈值会让工具结果误伤下一段回答。
        """
        if not text:
            return text
        return self._redact_secrets(text)[0]

    def _mask_paths(self, text: str) -> tuple[str, int]:
        total = 0
        for pat in _HOST_PATH_RES:
            text, count = pat.subn(HOST_PATH_PLACEHOLDER, text)
            total += count
        return text, total

    def _redact_secrets(self, text: str) -> tuple[str, int]:
        total = 0
        for pat in _OUT_SECRET_RES:
            text, count = pat.subn(SECRET_PLACEHOLDER, text)
            total += count
        return text, total

    def reset(self) -> None:
        """整轮 run 重置（含路径提示状态）。"""
        self.hits.clear()
        self.secret_events = 0
        self.path_events = 0
        self.path_masked = 0
        self.path_notice_sent = False
        self._blocked = False

    def reset_for_turn(self) -> None:
        """每轮重置 secret 计数与阻断位；路径提示在一次 run 内只发一次。"""
        self.secret_events = 0
        self._blocked = False


# ═══════════════════════ 工具授权模式归一化（请求级） ═══════════════════════


def resolve_tools_mode(raw: object) -> str:
    """归一化随请求携带的工具授权模式（``llm_config.tools_mode``）。

    模式是**前端的实时状态**：前端选择后随每次提交上传，Go 网关经 llm_config 一路透传到
    这里，服务端不再有任何存储可查。曾把它写进 Redis（``session:mode:*``，由 /v1/mode 写），
    于是前端选择、Redis、runtime 三份状态并存 —— 任一处不一致就表现为"设置存了却不生效"。

    **空值 ⇒ yolo（产品默认全自动）**：对话设置已不再暴露这个选项，没带就是"按默认执行"。

    **非法值 ⇒ auto（fail-closed）**：那不是"没选"，而是"给了个不认识的东西"
    （旧快照被写坏、客户端拼错）。不能被当成放开全部工具的许可。

    真正的三态裁决仍由 ``ToolGuard.evaluate`` 完成。
    """
    if isinstance(raw, str) and raw in _VALID_SESSION_MODES:
        return raw
    if raw is None or raw == "":
        return SESSION_MODE_YOLO
    logger.warning("tools_mode %r invalid -> auto (fail-closed)", raw)
    return SESSION_MODE_AUTO


def resolve_plan_epoch(raw: object) -> int:
    """归一化客户端下发的执行 epoch（``llm_config.plan_epoch``，P3）。

    与 ``resolve_plan_phase`` 的**失效方向相同**：认不出/缺失一律 ``0``，而 ``0``
    永远匹配不上任何已批准计划，于是 executing 阶段的写操作会被拒绝（fail-closed）。

    **不要**把它收缩成一个"合理"的默认值（比如 1）：那会让一个没有凭据的回合
    恰好通过第一版计划的校验，正是这条设计要防的事。
    """
    if isinstance(raw, bool):  # bool 是 int 的子类，必须先排除
        return 0
    if isinstance(raw, int):
        return raw if raw > 0 else 0
    if isinstance(raw, str):
        try:
            value = int(raw.strip())
        except (TypeError, ValueError):
            return 0
        return value if value > 0 else 0
    return 0


def resolve_plan_phase(raw: object) -> str:
    """归一化会话的计划阶段（``llm_config.plan_phase``）。

    与 ``resolve_tools_mode`` 的**空值语义不同**，不要照抄：

    - **空值 ⇒ ``""``（不是 plan 会话）**：绝大多数普通对话没有计划阶段，
      必须原样放行；把空值当 planning 会让所有人一提交就被禁写。
    - **非空但未知 ⇒ ``planning``（fail-closed）**：这不是"没选"，而是"给了一个
      认不出的阶段"（旧客户端、拼错的枚举、被篡改的请求）。认不出时就按最严的
      阶段处理 —— 与 tools_mode 把非法值收缩到 auto 是同一条纪律。

    合法值（``planning`` / ``awaiting_approval`` / ``executing`` / ``done``）原样返回。
    """
    if isinstance(raw, str):
        if raw in _VALID_PLAN_PHASES:
            return raw
        if raw == "":
            return ""
        logger.warning("plan_phase %r invalid -> planning (fail-closed)", raw)
        return PLAN_PHASE_PLANNING
    if raw is None:
        return ""
    logger.warning("plan_phase %r invalid -> planning (fail-closed)", raw)
    return PLAN_PHASE_PLANNING
