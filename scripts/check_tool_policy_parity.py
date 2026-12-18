#!/usr/bin/env python3
"""Go ↔ Python 判定表的同构检查（**两族**：工具动作分级 + 对话模式）。

背景
----
服务端（Go，``internal/api/tool_policy.go``）是**权威判定**，引擎侧（Python，
``python-engine/app/agent/tool_policy.py``）是同构的**保守镜像**（给前端展示级别 +
本地快速拒绝）。两者语言不同、无法共享代码，只能各写一份 —— 于是两边都写着
"改动其一必须同步另一个"，但这条不变量**此前没有任何机械化断言**，并且**已经漂移**
（``list_subagent_runs`` / ``read_tool_result`` / ``rerun_subagent`` 三处）。

**第二族（2026-10-09 补）**：对话模式。``internal/api/session_runtime.go`` 声称
Go 的 ``validAgentModes``（``internal/api/session_runtime.go``）与引擎
``app/agent/modes.py`` 的 ``AgentMode`` **对齐** —— 同一种"跨语言各写一份"的结构，
此前同样**没有断言**（漂移的表现会很隐蔽：前端能选一个引擎不认的模式，
或引擎支持的模式在服务端被 400 掉）。

**第三族（2026-10-09 补）**：**模型服务提供商目录**。``app/providers/catalog.py`` 写着
"新增提供商 = 在 `llmProviderCatalog` 追加一项 **+ 同步 Python 兜底目录**，否则网关认得、引擎不认"
—— 又是"跨语言各写一份"，此前同样没有断言（漂移的表现是"目录里有、调用时没有"）。

本脚本把那些注释变成断言：按源码解析这几张表，逐项比对集合。
不做运行期的事（不 import 任何一侧），因此 Go 侧与 Python 侧都能跑。

**关于文件名**：本脚本已覆盖三族（分级表 / 对话模式 / 提供商目录），名字里的 "tool_policy"
是历史遗留 —— 共同的不变量其实是"**两侧各写一份的表必须同构**"。

用法
----
    python scripts/check_tool_policy_parity.py

退出码 0 = 两侧一致；1 = 有漂移（打印差异）。
规格化：仓库根（本文件的上两级）。

维护提示：断言失败时**不要**改这里的解析规则去迁就漂移 —— 要么补齐那一侧，
要么在两侧同时把某个名字移进"有意保留"的注释区（并在
``python-engine/tests/test_tool_policy_coverage.py`` 里点名）。
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
GO_FILE = ROOT / "internal" / "api" / "tool_policy.go"
PY_FILE = ROOT / "python-engine" / "app" / "agent" / "tool_policy.py"
GO_MODES_FILE = ROOT / "internal" / "api" / "session_runtime.go"
PY_MODES_FILE = ROOT / "python-engine" / "app" / "agent" / "modes.py"
GO_CATALOG_FILE = ROOT / "internal" / "api" / "llm_providers.go"
PY_CATALOG_FILE = ROOT / "python-engine" / "app" / "providers" / "catalog.py"
GO_TOOLS_MODE_FILE = ROOT / "internal" / "api" / "mode.go"
PY_TOOLS_MODE_FILE = ROOT / "python-engine" / "app" / "agent" / "guards.py"
#: 第九族：**计划阶段（plan-mode 只读门）**。Go 是 `plan_mode.go` 的 `validPlanPhases`，
#: 引擎是 `guards.py` 的 `_VALID_PLAN_PHASES`。
#:
#: 漂移的代价是**门默默失效**：Go 侧多一个引擎不认的阶段 ⇒ `resolve_plan_phase`
#: fail-closed 收缩成 `planning`，用户以为自己在执行阶段却被禁写；反过来引擎少一个
#: 合法阶段 ⇒ 那个阶段下写入门形同虚设。两侧必须同集，且**权威在 Go**（阶段由 host 写）。
#: 第七族（工具执行模式）**只剩 Go ↔ Python 两侧**：对话设置已移除"询问/自动/全自动"
#: 选择（2026-11），前端不再携带 `tools_mode`，因此没有 TS 侧可取。``ask`` / ``auto``
#: 仍保留在协议里供旧客户端与无人值守策略使用，两侧仍必须同集。
#: 第八族：子 Agent run 的**终态集合**。Go 侧是取消端点的幂等判定（`subagent_cancel.go`），
#: 引擎侧是指标标签白名单（`subagent/store.py`）—— 两处注释都写着"与引擎侧保持一致"。
GO_TERMINAL_FILE = ROOT / "internal" / "api" / "subagent_cancel.go"
PY_TERMINAL_FILE = ROOT / "python-engine" / "app" / "subagent" / "store.py"
#: 引擎侧第二处终态集合（"哪些终态要回传给父会话"），与 `_TERMINAL_STATUSES` 必须同集。
PY_REPORT_FILE = ROOT / "python-engine" / "app" / "subagent" / "reporting.py"
#: 第九族：**计划阶段**. Go 是 `plan_mode.go` 的 `validPlanPhases`，
#: 引擎是 `guards.py` 的 `_VALID_PLAN_PHASES`（权威在 Go：阶段由 host 写入并持久化）。
GO_PLAN_PHASE_FILE = ROOT / "internal" / "api" / "plan_mode.go"
PY_PLAN_PHASE_FILE = ROOT / "python-engine" / "app" / "agent" / "guards.py"

#: **跨语言共享的 Redis 键前缀**。两侧各写一份字面量，且**各自都有测试钉住自己的那一份** ——
#: 危险正在这里：改了 Go 侧、被自己的测试拦下、顺手把 Go 的测试也改了，**Python 侧却忘了改**
#: ⇒ 两边测试都绿，漂移照样上线（跨实例协作静默失效：归属查不到、取消回执没人认领）。
#:
#: 条目是 ``(键, Go 文件, Go 正则, Python 文件, Python 正则)``：
#:
#: * **必须比对"赋值/调用"这种代码形态，不能只比裸字面量** —— 这些键在两侧的**模块 docstring
#:   里也写着**（`affinity.py` / `run_registry.py` 都有 `{REDIS_KEY_PREFIX}engine:run:{...}`），
#:   只比裸字面量会被注释满足 ⇒ 改名照样漏过（2026-10-09 实测踩到）。
#: * **必须容忍空白** —— Go 的 `const` 块是 gofmt 对齐的（`runRecordPrefix   = "..."`），
#:   写死单空格的片段会假红（同日实测踩到）。
SHARED_REDIS_KEY_PREFIXES: tuple[tuple[str, str, str, str, str], ...] = (
    (
        "subagent:run:",
        "internal/engine/run_affinity.go",
        r'subagentRunPrefix\s*=\s*"subagent:run:"',
        "python-engine/app/subagent/affinity.py",
        r'OWNER_KEY_PREFIX\s*=\s*"subagent:run:"',
    ),
    (
        "subagent:cancel:ack:",
        "internal/api/subagent_cancel.go",
        r'db\.RedisKey\("subagent:cancel:ack:"\)',
        "python-engine/app/subagent/affinity.py",
        r'ACK_KEY_PREFIX\s*=\s*"subagent:cancel:ack:"',
    ),
    (
        "engine:instance:",
        "internal/engine/run_affinity.go",
        r'instanceKeyPrefix\s*=\s*"engine:instance:"',
        "python-engine/app/subagent/remote.py",
        r'rkey\("engine:instance:"\)',
    ),
    # 生产者/消费者形态：引擎写、网关读（`run_affinity.go` 只 `Get`）。
    # 一侧改名 ⇒ 另一侧读不到 ⇒ 回退"无映射"（**静默**降级），所以更要拦。
    (
        "engine:run:",
        "internal/engine/run_affinity.go",
        r'runRecordPrefix\s*=\s*"engine:run:"',
        "python-engine/app/run_registry.py",
        r'rkey\("engine:run:"\)',
    ),
)

#: **跨语言共享的数值常量**（名字不同、值必须相同）。同样各写一份、同样各自有测试 ——
#: 同样有"只改一侧并顺手改该侧测试"的陷阱。这里直接比 `变量 = 值` 的字面出现。
SHARED_CONSTANTS: tuple[tuple[str, str, str, str, str], ...] = (
    # (Go 变量, 值, Go 文件, Python 变量, Python 文件)
    (
        "defaultBranchKeepTail",
        "4",
        "internal/session/manager_branch.go",
        "DEFAULT_KEEP_TAIL",
        "python-engine/app/context/branch_condense.py",
    ),
    (
        "minCondenseMessages",
        "3",
        "internal/session/manager_branch.go",
        "MIN_COMPRESSIBLE_MESSAGES",
        "python-engine/app/context/branch_condense.py",
    ),
)

LEVELS = ("READ", "WRITE", "DELETE", "EXTERNAL")
_NAME_RE = re.compile(r'"([A-Za-z_][A-Za-z0-9_]*)"')


def _strip_comment(line: str, marker: str) -> str:
    """去掉行内注释。工具名里不会出现 marker，因此不必处理字符串内的 marker。"""
    idx = line.find(marker)
    return line[:idx] if idx >= 0 else line


def parse_go_table(text: str) -> tuple[dict[str, set[str]], set[str]]:
    """解析 ``add(ToolLevelX, ...)``（常量是 ``ToolLevelRead`` 这种驼峰）与 ``commandTools``。"""
    table: dict[str, set[str]] = {lvl: set() for lvl in LEVELS}
    command: set[str] = set()

    lines = [_strip_comment(raw, "//") for raw in text.splitlines()]
    current: str | None = None
    depth = 0
    for line in lines:
        if current is not None:
            depth += line.count("(") - line.count(")")
            table[current].update(_NAME_RE.findall(line))
            if depth <= 0:
                current = None
            continue
        match = re.search(r"\badd\(ToolLevel(Read|Write|Delete|External)\s*,", line)
        if match:
            current = match.group(1).upper()
            depth = line.count("(") - line.count(")")
            table[current].update(_NAME_RE.findall(line[match.end():]))
            if depth <= 0:
                current = None

    block = re.search(r"var commandTools = map\[string\]bool\{(.*?)\n\}", text, re.S)
    if block:
        body = "\n".join(_strip_comment(raw, "//") for raw in block.group(1).splitlines())
        command = set(re.findall(r'"([A-Za-z_][A-Za-z0-9_]*)"\s*:\s*true', body))
    return table, command


def parse_py_table(text: str) -> tuple[dict[str, set[str]], set[str]]:
    """解析 ``_X_TOOLS: frozenset(...)`` 与 ``COMMAND_TOOLS: frozenset(...)``。

    同一个按括号深度推进的状态机同时覆盖多行块与单行块（``_DELETE_TOOLS`` 是单行）。
    """
    table: dict[str, set[str]] = {lvl: set() for lvl in LEVELS}
    command: set[str] = set()

    lines = [_strip_comment(raw, "#") for raw in text.splitlines()]
    bucket: set[str] | None = None
    depth = 0
    for line in lines:
        if bucket is not None:
            depth += line.count("(") - line.count(")")
            bucket.update(_NAME_RE.findall(line))
            if depth <= 0:
                bucket = None
            continue
        match = re.match(
            r"(_?(?:READ|WRITE|DELETE|EXTERNAL)_TOOLS|COMMAND_TOOLS)\s*:.*?frozenset\(",
            line.strip(),
        )
        if not match:
            continue
        key = match.group(1)
        bucket = command if key == "COMMAND_TOOLS" else table[key.lstrip("_").split("_")[0]]
        depth = line.count("(") - line.count(")")
        bucket.update(_NAME_RE.findall(line[line.index("frozenset(") :]))
        if depth <= 0:
            bucket = None
    return table, command


def parse_go_modes(text: str) -> set[str]:
    """解析 ``var validAgentModes = map[string]bool{...}``（服务端认可的对话模式）。"""
    block = re.search(r"var validAgentModes\s*=\s*map\[string\]bool\{(.*?)\}", text, re.S)
    if not block:
        return set()
    return set(re.findall(r'"([a-z][a-z0-9_]*)"\s*:\s*true', block.group(1)))


def parse_py_modes(text: str) -> tuple[set[str], set[str]]:
    """返回 `(AgentMode 枚举取值, _BASE_MODES 实际覆盖的取值)`。

    两个都解析，是因为 `internal/api/session_runtime.go` 的注释说的是"与 `_BASE_MODES` 对齐"：
    只比枚举的话，"**加了枚举成员却忘了写 base 配置**"这种漂移仍然漏网 —— 那种情况下
    模式只有在被真正选中时才会以 `KeyError` 暴露（`_BASE_MODES[AgentMode(mode)]`）。
    """
    block = re.search(
        r"class AgentMode\([^)]*\):(.*?)(?=\nclass |\n_BASE_MODES|\Z)", text, re.S
    )
    pairs = (
        re.findall(r'(?m)^\s+([A-Z][A-Z0-9_]*)\s*=\s*"([a-z][a-z0-9_]*)"', block.group(1))
        if block
        else []
    )
    values = {value for _name, value in pairs}
    name_to_value = dict(pairs)

    base_block = re.search(r"_BASE_MODES[^=]*=\s*\{(.*?)\n\}", text, re.S)
    covered: set[str] = set()
    if base_block:
        for name in re.findall(r"(?m)^\s+AgentMode\.([A-Z][A-Z0-9_]*)\s*:", base_block.group(1)):
            covered.add(name_to_value.get(name, name.lower()))
    return values, covered


def parse_go_catalog(text: str) -> set[str]:
    """解析 ``llmProviderCatalog`` 里每个 preset 的 ``ID``（服务端目录）。"""
    block = re.search(
        r"llmProviderCatalog\s*=\s*\[\]llmProviderPreset\{(.*?)\n\}", text, re.S
    )
    if not block:
        return set()
    return set(re.findall(r'(?m)^\s*ID:\s*"([a-z0-9-]+)"', block.group(1)))


def parse_py_catalog(text: str) -> set[str]:
    """解析引擎兜底目录 ``catalog.py`` 里的 ``"id"``（Python 侧）。"""
    return set(re.findall(r'"id":\s*"([a-z0-9-]+)"', text))


def parse_go_bool_map(text: str, name: str) -> set[str]:
    """解析 ``var <name> = map[string]bool{...}`` 里为 true 的键。"""
    block = re.search(rf"{name}\s*=\s*map\[string\]bool\{{(.*?)\}}", text, re.S)
    return set(re.findall(r'"([a-z_]+)"\s*:\s*true', block.group(1))) if block else set()


def parse_py_frozenset(text: str, name: str) -> set[str]:
    """解析 ``<name> = frozenset({...})`` 里的字符串元素（容忍 ``: frozenset[str]`` 类型注解）。"""
    block = re.search(rf"{name}\s*(?::[^=\n]+)?=\s*frozenset\(\{{(.*?)\}}\)", text, re.S)
    return set(re.findall(r'"([a-z_]+)"', block.group(1))) if block else set()


def parse_py_tuple(text: str, name: str) -> set[str]:
    """解析 ``<name> = ("a", "b", ...)`` 里的字符串元素（容忍多行）。"""
    block = re.search(rf"{name}\s*=\s*\((.*?)\)", text, re.S)
    return set(re.findall(r'"([a-z_]+)"', block.group(1))) if block else set()


def parse_go_tools_modes(text: str) -> set[str]:
    """解析 ``mode.go``：``ModeX = "value"`` 常量 + ``validModes`` 的键 ⇒ 取值集合。"""
    consts = dict(re.findall(r'(?m)^\s*(Mode[A-Za-z0-9_]*)\s*=\s*"([a-z]+)"', text))
    block = re.search(r"validModes\s*=\s*map\[string\]bool\{(.*?)\}", text, re.S)
    if not block:
        return set()
    return {
        consts.get(key, key)
        for key in re.findall(r"([A-Za-z0-9_]+)\s*:\s*true", block.group(1))
    }


def parse_py_session_modes(text: str) -> set[str]:
    """解析 ``guards.py``：``SESSION_MODE_X = "value"`` 常量 + ``_VALID_SESSION_MODES`` 的成员。"""
    consts = dict(re.findall(r'(?m)^(SESSION_MODE_[A-Z]+)\s*=\s*"([a-z]+)"', text))
    block = re.search(r"_VALID_SESSION_MODES\s*=\s*frozenset\(\{(.*?)\}\)", text, re.S)
    if not block:
        return set()
    return {
        consts.get(name, name)
        for name in re.findall(r"([A-Z][A-Z0-9_]*)", block.group(1))
    }


def parse_go_plan_phases(text: str) -> set[str]:
    """解析 ``plan_mode.go``：``PlanPhaseX = "value"`` 常量 + ``validPlanPhases`` 的键。

    与 ``parse_go_tools_modes`` 同理：map 的键是**常量名**而不是字面量，
    所以要先建常量到取值的映射，再把键翻译成取值。
    """
    consts = dict(re.findall(r'(?m)^\s*(PlanPhase[A-Za-z0-9_]*)\s*=\s*"([a-z_]+)"', text))
    block = re.search(r"validPlanPhases\s*=\s*map\[string\]bool\{(.*?)\}", text, re.S)
    if not block:
        return set()
    return {
        consts.get(key, key)
        for key in re.findall(r"([A-Za-z0-9_]+)\s*:\s*true", block.group(1))
    }


def parse_py_plan_phases(text: str) -> set[str]:
    """解析 ``guards.py``：``PLAN_PHASE_X = "value"`` 常量 + ``_VALID_PLAN_PHASES`` 的成员。"""
    # 常量名里含下划线（PLAN_PHASE_AWAITING_APPROVAL），所以字符类是 [A-Z0-9_]+ 而不是 [A-Z]+。
    consts = dict(re.findall(r'(?m)^(PLAN_PHASE_[A-Z0-9_]+)\s*=\s*"([a-z_]+)"', text))
    block = re.search(r"_VALID_PLAN_PHASES\s*=\s*frozenset\(\s*\{(.*?)\}\s*\)", text, re.S)
    if not block:
        return set()
    return {
        consts.get(name, name)
        for name in re.findall(r"([A-Z][A-Z0-9_]*)", block.group(1))
    }


# 前端不再暴露工具执行模式，故不再有 TS 侧解析器（见 TS_TOOLS_MODE_FILE 处的说明）。


def _code_lines(text: str) -> str:
    """只保留**非注释行**（粗粒度：跳过以 ``//`` / ``#`` / ``*`` / ``/*`` 开头的行）。

    为什么需要：本轮（2026-10-09）实测发现"字面量 / 赋值是否出现"这类判据会被
    **注释与 docstring 满足** —— 键名在模块 docstring 里也写着，于是改名后守卫仍然绿。
    对这类判据，先剥注释再匹配；判据本身则**锚定代码形态**并**容忍空白**。
    """
    keep = [
        line
        for line in text.splitlines()
        if not line.strip().startswith(("//", "#", "*", "/*"))
    ]
    return "\n".join(keep)


#: 第十族：**扩展描述符契约**。Go `internal/market/descriptor.go` ↔ 引擎
#: `app/plugins/descriptor.py`。
#:
#: 两侧各写一份「来源 / 能力」枚举，且**两侧都有测试钉住自己那一份** —— 与共享常量
#: 是同一个陷阱：只改一侧时两边测试都绿。而诊断端点按 Go 侧的枚举解释引擎送来的
#: 字符串，漂移的表现是 ``provides`` 里出现网关不认识的词，页面静默不显示。
#:
#: `SourceBuiltin` 定义在 `catalog.go`（它同时是市场目录的源 id），因此 Go 侧要把
#: 那个文件也读进来才能解析出完整来源集合。
GO_DESCRIPTOR_FILE = ROOT / "internal" / "market" / "descriptor.go"
GO_MARKET_CONST_FILE = ROOT / "internal" / "market" / "catalog.go"
PY_DESCRIPTOR_FILE = ROOT / "python-engine" / "app" / "plugins" / "descriptor.py"


def _go_string_consts(text: str) -> dict[str, str]:
    """解析 Go 里 ``Name = "value"`` 形态的字符串常量（含 ``const Name = ...`` 单行）。"""
    return dict(
        re.findall(r'(?m)^\s*(?:const\s+)?([A-Z][A-Za-z0-9_]*)\s*=\s*"([a-z_]+)"', text)
    )


def _go_string_slice(text: str, name: str, consts: dict[str, str]) -> set[str]:
    """解析 ``var <name> = []string{...}``，把常量名翻译成取值（容忍多行与字面量）。"""
    block = re.search(rf"var\s+{name}\s*=\s*\[\]string\{{(.*?)\}}", text, re.S)
    if not block:
        return set()
    return {
        consts.get(item, item)
        for item in re.findall(r"[A-Za-z_][A-Za-z0-9_]*", block.group(1))
    }


def parse_go_descriptor(text: str) -> dict[str, set[str]]:
    """解析 Go 描述符契约：来源 / 已知能力 / 有登记点的能力。"""
    code = _code_lines(text)
    consts = _go_string_consts(code)
    return {
        "sources": _go_string_slice(code, "Sources", consts),
        "provides": _go_string_slice(code, "KnownProvides", consts),
        "executable": _go_string_slice(code, "ExecutableProvides", consts),
    }


def _py_string_consts(text: str) -> dict[str, str]:
    return dict(re.findall(r'(?m)^([A-Z][A-Z0-9_]*)\s*=\s*"([a-z_]+)"', text))


def _py_name_set(text: str, pattern: str, consts: dict[str, str]) -> set[str]:
    """从一段代码里收集大写名字并翻译成取值（用于 frozenset / tuple 字面量）。"""
    block = re.search(pattern, text, re.S)
    if not block:
        return set()
    return {
        consts.get(item, item)
        for item in re.findall(r"[A-Z][A-Z0-9_]*", block.group(1))
    }


def parse_py_descriptor(text: str) -> dict[str, set[str]]:
    """解析引擎描述符契约：`SOURCES` / `KNOWN_PROVIDES` / `EXECUTABLE_PROVIDES`。"""
    code = _code_lines(text)
    consts = _py_string_consts(code)
    return {
        "sources": _py_name_set(code, r"(?m)^SOURCES[^=\n]*=\s*\((.*?)\)", consts),
        # 两个能力表都带类型注解（`KNOWN_PROVIDES: frozenset[str] = ...`），
        # 所以 `=` 之前要允许任意非等号字符，不能假设 `名字 =` 紧贴。
        "provides": _py_name_set(
            code, r"KNOWN_PROVIDES[^=\n]*=\s*frozenset\(\s*\{(.*?)\}\s*\)", consts
        ),
        "executable": _py_name_set(
            code, r"EXECUTABLE_PROVIDES[^=\n]*=\s*frozenset\(\s*\{(.*?)\}\s*\)", consts
        ),
    }


def main() -> int:
    if not GO_FILE.exists() or not PY_FILE.exists():
        print(f"FAIL: 找不到策略表文件（{GO_FILE} / {PY_FILE}）", file=sys.stderr)
        return 1

    go_table, go_command = parse_go_table(GO_FILE.read_text(encoding="utf-8"))
    py_table, py_command = parse_py_table(PY_FILE.read_text(encoding="utf-8"))

    problems: list[str] = []
    for level in LEVELS:
        go, py = go_table[level], py_table[level]
        if go != py:
            only_go = sorted(go - py)
            only_py = sorted(py - go)
            problems.append(
                f"{level}: 只在 Go {only_go or '—'}；只在 Python {only_py or '—'}"
            )
    if go_command != py_command:
        problems.append(
            f"COMMAND: 只在 Go {sorted(go_command - py_command) or '—'}；"
            f"只在 Python {sorted(py_command - go_command) or '—'}"
        )

    # 第二族：对话模式（internal/api/session_runtime.go 声称两侧对齐）
    go_modes = (
        parse_go_modes(GO_MODES_FILE.read_text(encoding="utf-8"))
        if GO_MODES_FILE.exists()
        else set()
    )
    py_modes, py_modes_covered = (
        parse_py_modes(PY_MODES_FILE.read_text(encoding="utf-8"))
        if PY_MODES_FILE.exists()
        else (set(), set())
    )
    if not go_modes or not py_modes:
        problems.append(
            f"MODES: 解析为空（Go {sorted(go_modes) or '—'} / Python {sorted(py_modes) or '—'}）"
            " —— 表名或文件位置变了，请更新本脚本的解析规则"
        )
    elif go_modes != py_modes:
        problems.append(
            f"MODES: 只在 Go {sorted(go_modes - py_modes) or '—'}；"
            f"只在 Python {sorted(py_modes - go_modes) or '—'}"
        )
    if py_modes and py_modes != py_modes_covered:
        problems.append(
            f"MODES: 引擎枚举有但 `_BASE_MODES` 没有配置 "
            f"{sorted(py_modes - py_modes_covered) or '—'}（选中该模式会 KeyError）"
        )

    # 第三族：模型服务提供商目录（app/providers/catalog.py 要求两侧同步）
    go_catalog = (
        parse_go_catalog(GO_CATALOG_FILE.read_text(encoding="utf-8"))
        if GO_CATALOG_FILE.exists()
        else set()
    )
    py_catalog = (
        parse_py_catalog(PY_CATALOG_FILE.read_text(encoding="utf-8"))
        if PY_CATALOG_FILE.exists()
        else set()
    )
    if not go_catalog or not py_catalog:
        problems.append(
            f"CATALOG: 解析为空（Go {len(go_catalog)} / Python {len(py_catalog)} 条）"
            " —— 表名或文件位置变了，请更新本脚本的解析规则"
        )
    elif go_catalog != py_catalog:
        problems.append(
            f"CATALOG: 只在 Go {sorted(go_catalog - py_catalog) or '—'}；"
            f"只在 Python {sorted(py_catalog - go_catalog) or '—'}"
        )

    # 已退役的检查（随 Go 侧实现一并删除，保留说明避免"为什么没有这一族"的疑问）：
    #   - 混沌实验作用面/故障类型：Go 的 ent_chaos_handler.go 已不在本分支；
    #   - 计价字段 cost_per_1k_*：**曾经**是"Go 不下发、Python 只做兼容读取"，
    #     现已反过来 —— Go 在两条提交链路（submit_handler / InjectSessionRuntime）
    #     经 applyResolvedLLMConfig → applyCostDefaults 统一下发，Python 侧会读取。
    #     因此这里仍不做逐字比对（两侧字段名由 llm_config 协议约束，且价格查不到时
    #     Go 故意不写该键），但不要再按"Go 不下发"去理解缺失；
    #   - MaxHarnessSuffixChars：harness_profiles 写入口已由「人格管理」取代。

    # 第五族：跨语言共享的 Redis 键前缀（比对**代码形态的正则**，且先剥注释）
    for literal, go_rel, go_pat, py_rel, py_pat in SHARED_REDIS_KEY_PREFIXES:
        go_path, py_path = ROOT / go_rel, ROOT / py_rel
        go_text = _code_lines(go_path.read_text(encoding="utf-8")) if go_path.exists() else ""
        py_text = _code_lines(py_path.read_text(encoding="utf-8")) if py_path.exists() else ""
        if not re.search(go_pat, go_text):
            problems.append(f"KEY {literal!r}: Go 侧 {go_rel} 匹配不到 /{go_pat}/（改名了？）")
        if not re.search(py_pat, py_text):
            problems.append(f"KEY {literal!r}: Python 侧 {py_rel} 匹配不到 /{py_pat}/（改名了？）")

    # 第六族：跨语言共享的数值常量（同样：剥注释 + 容忍空白）
    for go_var, value, go_rel, py_var, py_rel in SHARED_CONSTANTS:
        go_path, py_path = ROOT / go_rel, ROOT / py_rel
        go_text = _code_lines(go_path.read_text(encoding="utf-8")) if go_path.exists() else ""
        py_text = _code_lines(py_path.read_text(encoding="utf-8")) if py_path.exists() else ""
        if not re.search(rf"\b{go_var}\s*=\s*{value}\b", go_text):
            problems.append(
                f"CONST {go_var}: {go_rel} 匹配不到 `{go_var} = {value}`（值被改了？）"
            )
        if not re.search(rf"\b{py_var}\s*=\s*{value}\b", py_text):
            problems.append(
                f"CONST {py_var}: {py_rel} 匹配不到 `{py_var} = {value}`（值被改了？）"
            )

    # 第七族：**工具执行模式（ask/auto/yolo）** —— Go `mode.go` ↔ 引擎 `guards.py`。
    # 前端已不再暴露这个选择（2026-11），所以只比对这两侧。
    # 注意它与第二族的"对话模式"是**两张不同的表**：这里管"要不要问用户"，
    # 那边管"用哪套工具/人设档案"。用**集合比对**而非"字面量出现"，因为
    # "只在一侧新增一个模式"正是最需要拦的方向。
    go_tm = (
        parse_go_tools_modes(GO_TOOLS_MODE_FILE.read_text(encoding="utf-8"))
        if GO_TOOLS_MODE_FILE.exists()
        else set()
    )
    py_tm = (
        parse_py_session_modes(PY_TOOLS_MODE_FILE.read_text(encoding="utf-8"))
        if PY_TOOLS_MODE_FILE.exists()
        else set()
    )
    if not go_tm or not py_tm:
        problems.append(
            f"TOOLS_MODE: 解析为空（Go {sorted(go_tm) or '—'} / Python {sorted(py_tm) or '—'}）"
            " —— 文件或写法变了，请更新本脚本的解析规则"
        )
    elif go_tm != py_tm:
        problems.append(
            f"TOOLS_MODE: 两侧不一致 —— Go {sorted(go_tm)} / Python {sorted(py_tm)}"
        )

    # 第十一族：**强制人工确认工具名单**（git_commit 在 yolo 下也不能跳过确认）。
    #
    # 漂移的代价是**静默跳过确认**：只在一侧加工具名，另一侧仍按旧 level→mode 矩阵放行，
    # 真实仓库提交/推送就会在全自动模式下绕过用户确认。两侧必须同集，权威在 Go。
    go_always = parse_go_bool_map(GO_FILE.read_text(encoding="utf-8"), "alwaysConfirmTools")
    py_always = parse_py_frozenset(
        PY_FILE.read_text(encoding="utf-8"), "ALWAYS_CONFIRM_TOOLS"
    )
    if not go_always or not py_always:
        problems.append(
            f"ALWAYS_CONFIRM: 解析为空（Go {sorted(go_always) or '—'} / Python {sorted(py_always) or '—'}）"
            " —— 名单写法变了，请更新本脚本的解析规则"
        )
    elif go_always != py_always:
        problems.append(
            f"ALWAYS_CONFIRM: 只在 Go {sorted(go_always - py_always) or '—'}；"
            f"只在 Python {sorted(py_always - go_always) or '—'}"
        )

    # 第八族：**子 Agent run 的终态集合**（Go 取消端点的幂等判定 ↔ 引擎的指标标签白名单）。
    #
    # 漂移的代价是**假成功**：Go 少了某个终态，取消一个**已完成**的 run 时就不会走
    # `not_running` 幂等分支，而是照发取消广播 —— 前端显示"已请求停止"而状态永不变化，
    # 正是 `subagent_cancel.go` 那段注释说"此前无条件 accepted 是典型假成功"的那类问题。
    #
    # 2026-10-09 实测：Go 侧漏了 `partial`（引擎 `subagent_runner.py` 在"有产出的失败"时
    # **真的会写** `status = "partial"`），而两侧注释都写着"与引擎侧保持一致"。
    go_term = (
        parse_go_bool_map(GO_TERMINAL_FILE.read_text(encoding="utf-8"), "terminalRunStatuses")
        if GO_TERMINAL_FILE.exists()
        else set()
    )
    py_term = (
        parse_py_frozenset(PY_TERMINAL_FILE.read_text(encoding="utf-8"), "_TERMINAL_STATUSES")
        if PY_TERMINAL_FILE.exists()
        else set()
    )
    # 引擎侧还有第二处"终态集合"：`reporting.REPORTABLE`（哪些终态要回传给父会话）。
    # 它与 `_TERMINAL_STATUSES` 必须**同集** —— 少了某项 ⇒ 该状态的 run 永远不被汇报
    # （2026-10-09：`partial` 两处都漏，其中这一处的后果是"有产出的部分完成永不上报"）。
    py_report = (
        parse_py_tuple(PY_REPORT_FILE.read_text(encoding="utf-8"), "REPORTABLE")
        if PY_REPORT_FILE.exists()
        else set()
    )
    if not go_term or not py_term:
        problems.append(
            f"TERMINAL: 解析为空（Go {sorted(go_term) or '—'} / Python {sorted(py_term) or '—'}）"
            " —— 表名或文件位置变了，请更新本脚本的解析规则"
        )
    elif go_term != py_term:
        problems.append(
            f"TERMINAL: 只在 Go {sorted(go_term - py_term) or '—'}；"
            f"只在 Python {sorted(py_term - go_term) or '—'}（少一个 ⇒ 取消已终态的 run 会假成功）"
            " —— 本族**权威在引擎**（状态是引擎写的，Go 只做幂等判定）"
        )
    if py_term and not py_report:
        problems.append(
            "TERMINAL REPORTABLE: 解析为空 —— `reporting.REPORTABLE` 的写法变了，请更新本脚本"
        )
    elif py_term and py_report != py_term:
        problems.append(
            f"TERMINAL REPORTABLE: 与 `_TERMINAL_STATUSES` 不一致 —— "
            f"只在 REPORTABLE {sorted(py_report - py_term) or '—'}；"
            f"只在终态白名单 {sorted(py_term - py_report) or '—'}"
            "（漏项 ⇒ 该状态的 run 永远不会回传给父会话）"
        )

    total = sum(len(v) for v in go_table.values())
    # 第九族：**计划阶段（plan-mode 只读门）** —— Go `plan_mode.go` ↔ 引擎 `guards.py`。
    #
    # 与第七族（tools_mode）同样用**集合比对**，理由也一样：只在一侧新增一个阶段
    # 正是最需要拦的方向。但两族的**权威侧相反** —— tools_mode 的取值是前端/请求带来的，
    # 引擎与 Go 都得认；plan_phase 由 host 写入并持久化，所以**权威在 Go**。
    #
    # 漂移后果：Go 多一个引擎不认的阶段 ⇒ 引擎 fail-closed 收缩成 planning，
    # 用户以为在 executing 却被禁写；引擎少一个 ⇒ 那个阶段的写入门形同虚设。
    go_plan = (
        parse_go_plan_phases(GO_PLAN_PHASE_FILE.read_text(encoding="utf-8"))
        if GO_PLAN_PHASE_FILE.exists()
        else set()
    )
    py_plan = (
        parse_py_plan_phases(PY_PLAN_PHASE_FILE.read_text(encoding="utf-8"))
        if PY_PLAN_PHASE_FILE.exists()
        else set()
    )
    if not go_plan or not py_plan:
        problems.append(
            f"PLAN_PHASE: 解析为空（Go {sorted(go_plan) or '—'} / Python {sorted(py_plan) or '—'}）"
            " —— 表名或文件位置变了，请更新本脚本的解析规则"
        )
    elif go_plan != py_plan:
        problems.append(
            f"PLAN_PHASE: 两侧不一致 —— 只在 Go {sorted(go_plan - py_plan) or '-'}；"
            f"只在 Python {sorted(py_plan - go_plan) or '-'}"
            "（Go 多一个: 引擎收缩成 planning 把用户卡住；Python 少一个: 该阶段写入门失效）"
            " —— 本族**权威在 Go**（阶段由 host 写入并持久化）"
        )

    # 第十族：扩展描述符契约（来源 / 已知能力 / 有登记点的能力）。
    #
    # 三张表都参与比对，理由不同：
    # * sources —— 诊断表按 `source` 分组，多一个取值就多一组没人解释的记录；
    # * provides —— P1 的校验白名单两侧共用，Go 多一个会让引擎拒掉合法声明；
    # * executable —— 决定"声明了是否真的接上"，少一个就是一次静默失效。
    go_desc: dict[str, set[str]] = {"sources": set(), "provides": set(), "executable": set()}
    if GO_DESCRIPTOR_FILE.exists():
        go_desc = parse_go_descriptor(
            GO_DESCRIPTOR_FILE.read_text(encoding="utf-8")
            + "\n"
            + (
                GO_MARKET_CONST_FILE.read_text(encoding="utf-8")
                if GO_MARKET_CONST_FILE.exists()
                else ""
            )
        )
    py_desc: dict[str, set[str]] = {"sources": set(), "provides": set(), "executable": set()}
    if PY_DESCRIPTOR_FILE.exists():
        py_desc = parse_py_descriptor(PY_DESCRIPTOR_FILE.read_text(encoding="utf-8"))

    if not all(go_desc.values()) or not all(py_desc.values()):
        problems.append(
            f"EXTENSION_DESCRIPTOR: 解析为空（Go {go_desc} / Python {py_desc}）"
            " —— 表名或文件位置变了，请更新本脚本的解析规则"
        )
    else:
        for key, label in (
            ("sources", "来源"),
            ("provides", "已知能力"),
            ("executable", "可执行能力"),
        ):
            if go_desc[key] != py_desc[key]:
                problems.append(
                    f"EXTENSION_DESCRIPTOR[{key}]: {label}两侧不一致 —— "
                    f"只在 Go {sorted(go_desc[key] - py_desc[key]) or '-'}；"
                    f"只在 Python {sorted(py_desc[key] - go_desc[key]) or '-'}"
                )
        # provides 必须是 executable 的超集：有登记点的能力一定属于已知能力。
        if not go_desc["executable"] <= go_desc["provides"]:
            problems.append(
                "EXTENSION_DESCRIPTOR: Go 的 ExecutableProvides 不在 KnownProvides 内："
                f"{sorted(go_desc['executable'] - go_desc['provides'])}"
            )
        if not py_desc["executable"] <= py_desc["provides"]:
            problems.append(
                "EXTENSION_DESCRIPTOR: Python 的 EXECUTABLE_PROVIDES 不在 KNOWN_PROVIDES 内："
                f"{sorted(py_desc['executable'] - py_desc['provides'])}"
            )

    if problems:
        print("FAIL: Go 与 Python 的判定/目录/键约定已漂移（两侧必须同构）：")
        for problem in problems:
            print("  - " + problem)
        print("\n同步规则见两个文件开头的注释；权威侧是 Go。")
        return 1

    print(
        f"OK: 两侧同构 —— read/write/delete/external 共 {total} 条，"
        f"命令类 {len(go_command)} 个，对话模式 {len(go_modes)} 个"
        f"（{'/'.join(sorted(go_modes))}），提供商目录 {len(go_catalog)} 条，"
        f"共享键前缀 {len(SHARED_REDIS_KEY_PREFIXES)} 个，共享常量 {len(SHARED_CONSTANTS)} 个，"
        f"工具执行模式 {len(go_tm)} 个（{'/'.join(sorted(go_tm))}，Go/Python 一致），"
        f"子 Agent 终态 {len(go_term)} 个（{'/'.join(sorted(go_term))}），"
        f"计划阶段 {len(go_plan)} 个（{'/'.join(sorted(go_plan))}，Go/Python 一致）。"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
