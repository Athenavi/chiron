"""组合（Composition）声明记录的解析与校验。

S0 只做**声明层**：把「内核 + 工具组 + persona + 上下文/压缩开关」表达成一份
纯数据记录，解析与校验都是纯函数，不接入运行时（零行为变化）。

安全边界（设计约束 K1）：租户/用户的组合是**声明式数据**，字段白名单之外一律
拒绝（未知字段直接报错，不静默忽略）；不存在脚本、命令、hook、模板或内核代码。
可执行贡献（插件包）只属于部署级，由 ``app/plugins`` 的部署白名单管理。
"""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

SCHEMA_VERSION = 1
MAX_NAME = 120
MAX_DESCRIPTION = 2000
MAX_PERSONA = 8000
MAX_LIST_ITEMS = 64
MAX_KERNEL = 64
MAX_REVISION = 1_000_000_000

#: 组合 id 与工具组 id：小写开头，仅字母数字下划线连字符。
ID_RE = re.compile(r"^[a-z0-9][a-z0-9_-]{0,63}$")
#: 工具名/组引用：工具名允许 ``.``/``:``/``-``（MCP 命名空间常见），长度受限。
REF_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.:-]{0,79}$")
KERNEL_RE = re.compile(r"^[a-z][a-z0-9_]{0,63}$")

#: 声明层识别的内核名。已识别 ≠ 可用：实际可用性由解析器的 ``available_kernels``
#: （S2 起由内核注册表提供）判定，未安装/能力不匹配时输出 ``capability_unsupported``。
KNOWN_KERNELS: frozenset[str] = frozenset({"native", "deepagents"})

#: 组合声明的字段白名单。新增字段必须同时更新解析、校验与测试。
ALLOWED_FIELDS: frozenset[str] = frozenset(
    {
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
)


class CompositionError(ValueError):
    """组合声明记录不合法（fail-closed）。``code`` 可被解析器映射为诊断码。"""

    def __init__(self, code: str, message: str, field: str = "") -> None:
        self.code = code
        self.field = field
        super().__init__(f"{field}: {message}" if field else message)


@dataclass(frozen=True)
class CompositionSpec:
    """解析后的声明记录（尚未解析继承/组）。

    缺省（``None``）字段的语义：有 ``extends`` 时**继承基座**，没有基座时取内置默认。
    以下取值是显式的「清空/覆盖」：

    - 列表字段 ``[]`` = 显式覆盖为空（不继承基座）；
    - ``persona=""`` = 显式清空基座 persona（解析后为 ``None``）。

    ``revision`` 属于存储层元数据（不进 JSON 字段白名单）：内置为 1，派生记录由
    存储层在每次保存时递增；``base_revision`` 用于判断派生记录是否落后于基座。
    """

    id: str
    schema_version: int = SCHEMA_VERSION
    name: str | None = None
    description: str | None = None
    extends: str | None = None
    base_revision: int | None = None
    kernel: str | None = None
    persona: str | None = None
    include_context: bool | None = None
    enable_compaction: bool | None = None
    tool_groups: tuple[str, ...] | None = None
    tool_include: tuple[str, ...] | None = None
    tool_exclude: tuple[str, ...] | None = None
    revision: int = 1


@dataclass(frozen=True)
class ResolvedComposition:
    """解析后的生效组合（工具面已按组计算并对齐加/排除）。

    ``fingerprint`` 只覆盖**影响模型行为**的字段（内核、persona、上下文/压缩开关、
    排序后的工具名），不含 id/name/description 等展示字段与时间戳 —— 这样它既能
    作为步级快照的摘要（K9），也不会因为改名导致 KV 前缀缓存无谓失效（K11）。
    """

    id: str
    name: str
    description: str
    kernel: str
    persona: str | None
    include_context: bool
    enable_compaction: bool
    tool_groups: tuple[str, ...]
    tool_include: tuple[str, ...]
    tool_exclude: tuple[str, ...]
    tools: frozenset[str]
    extends: str | None = None
    base_revision: int | None = None
    source: str = "builtin"
    revision: int = 1

    def tool_names(self) -> tuple[str, ...]:
        """排序后的有效工具名（确定性，便于快照与比较）。"""
        return tuple(sorted(self.tools))

    @property
    def fingerprint(self) -> str:
        payload: dict[str, Any] = {
            "schema_version": SCHEMA_VERSION,
            "kernel": self.kernel,
            "persona": self.persona,
            "include_context": self.include_context,
            "enable_compaction": self.enable_compaction,
            "tools": sorted(self.tools),
        }
        blob = json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
        return hashlib.sha256(blob.encode("utf-8")).hexdigest()


def _string_field(raw: Mapping[str, Any], key: str, *, max_len: int) -> str | None:
    value = raw.get(key)
    if value is None:
        return None
    if not isinstance(value, str):
        raise CompositionError("invalid_type", "必须是字符串", key)
    if len(value) > max_len:
        raise CompositionError("too_long", f"超过 {max_len} 字符上限", key)
    return value


def _bool_field(raw: Mapping[str, Any], key: str) -> bool | None:
    value = raw.get(key)
    if value is None:
        return None
    if not isinstance(value, bool):
        raise CompositionError("invalid_type", "必须是布尔值", key)
    return value


def _revision_field(raw: Mapping[str, Any], key: str) -> int | None:
    value = raw.get(key)
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int):
        raise CompositionError("invalid_type", "必须是正整数", key)
    if value < 1 or value > MAX_REVISION:
        raise CompositionError("invalid_value", f"必须在 1..{MAX_REVISION} 之间", key)
    return value


def _list_field(
        raw: Mapping[str, Any], key: str, *, pattern: re.Pattern[str], label: str
) -> tuple[str, ...] | None:
    value = raw.get(key)
    if value is None:
        return None
    if not isinstance(value, list):
        raise CompositionError("invalid_type", "必须是数组", key)
    if len(value) > MAX_LIST_ITEMS:
        raise CompositionError("too_many_items", f"最多 {MAX_LIST_ITEMS} 项", key)
    out: list[str] = []
    seen: set[str] = set()
    for item in value:
        if not isinstance(item, str) or not pattern.fullmatch(item):
            raise CompositionError("invalid_value", f"含非法{label}: {item!r}", key)
        if item not in seen:
            seen.add(item)
            out.append(item)
    return tuple(out)


def parse_composition(raw: Mapping[str, Any]) -> CompositionSpec:
    """把声明数据解析为 :class:`CompositionSpec`；任何不合规都抛 :class:`CompositionError`。"""
    if not isinstance(raw, Mapping):
        raise CompositionError("invalid_type", "组合声明必须是 JSON 对象")

    unknown = [str(key) for key in raw if not isinstance(key, str) or key not in ALLOWED_FIELDS]
    if unknown:
        raise CompositionError("unknown_field", f"不支持的字段: {', '.join(sorted(unknown))}")

    composition_id = raw.get("id")
    if not isinstance(composition_id, str) or not ID_RE.fullmatch(composition_id):
        raise CompositionError("invalid_id", "id 必须匹配 ^[a-z0-9][a-z0-9_-]{0,63}$", "id")

    if "schema_version" in raw:
        version = raw["schema_version"]
        if isinstance(version, bool) or not isinstance(version, int):
            raise CompositionError("invalid_type", "必须是整数", "schema_version")
        if version != SCHEMA_VERSION:
            raise CompositionError(
                "unsupported_schema_version",
                f"仅支持 schema_version={SCHEMA_VERSION}，收到 {version}",
                "schema_version",
            )

    extends = _string_field(raw, "extends", max_len=64)
    if extends is not None and not ID_RE.fullmatch(extends):
        raise CompositionError("invalid_value", "extends 必须是合法组合 id", "extends")

    base_revision = _revision_field(raw, "base_revision")
    if base_revision is not None and extends is None:
        raise CompositionError("invalid_value", "base_revision 只能与 extends 同时出现", "base_revision")

    kernel = _string_field(raw, "kernel", max_len=MAX_KERNEL)
    if kernel is not None:
        if not KERNEL_RE.fullmatch(kernel):
            raise CompositionError("invalid_value", "内核名格式不合法", "kernel")
        if kernel not in KNOWN_KERNELS:
            raise CompositionError("unknown_kernel", f"未知内核: {kernel}", "kernel")

    return CompositionSpec(
        id=composition_id,
        name=_string_field(raw, "name", max_len=MAX_NAME),
        description=_string_field(raw, "description", max_len=MAX_DESCRIPTION),
        extends=extends,
        base_revision=base_revision,
        kernel=kernel,
        persona=_string_field(raw, "persona", max_len=MAX_PERSONA),
        include_context=_bool_field(raw, "include_context"),
        enable_compaction=_bool_field(raw, "enable_compaction"),
        tool_groups=_list_field(raw, "tool_groups", pattern=ID_RE, label="工具组 id"),
        tool_include=_list_field(raw, "tool_include", pattern=REF_RE, label="工具名"),
        tool_exclude=_list_field(raw, "tool_exclude", pattern=REF_RE, label="工具名"),
    )
