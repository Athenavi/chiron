"""统一的扩展描述符 —— 三种清单共用一套**字段语义**，不共用文件格式。

为什么需要它
------------
仓库里现在有三种互不相通的"扩展清单"，各自的字段名、来源标注方式、能否执行都不同：

===================  =========================  ====================  ==========
清单                  谁读                        来源字段              能执行代码
===================  =========================  ====================  ==========
部署级 extensions.json  引擎，启动期            无（默认受信）        是
内置 manifest.json     引擎，内置目录            无（默认受信）        否
市场 catalog Item       Go 网关                   有（加载层填）        否（分发元数据）
===================  =========================  ====================  ==========

于是"这个扩展到底从哪来、贡献了什么、有没有完整性校验"在三个页面里三种答案。
本模块只统一个**描述**：同样的字段名、同样的含义、同样的取值。

三条硬规则
----------
1. **来源不可自报**：``source`` 由**读取方**填写，清单里的同名字段一律忽略。
   市场侧早已这么做（``internal/market/catalog.go`` 的 ``Item.Source`` 注释），
   这里把同一条规则推广到另外两处 —— 否则一份清单可以自称属于别的源。
2. **``provides`` 是事实，不是声明**：调用方必须从**实际注册结果**反推
   （工具进了注册表、路由进了 CompositeBackend、技能挂进了技能源……）。
   照抄清单里的声明会让"配了但没生效"看起来像"生效了"。
3. **不可执行 ≠ 不重要**：市场条目只映射元数据，``executable=False``。
   它和市场页的展示字段是同一批事实，只是不能被当作"能加载的扩展"。
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any

# ── 描述符来源（由读取方填写，不接受清单自报） ────────────────────────────

#: 部署级：部署目录里的 ``extensions.json``（部署者受信域）。
SOURCE_DEPLOYMENT = "deployment"
#: 内置：随二进制发布的 ``bundled/zcode-plugins/manifest.json``。
SOURCE_BUILTIN = "builtin"
#: 市场目录：网关侧的 ``internal/market`` 条目（纯分发元数据）。
SOURCE_CATALOG = "catalog"

SOURCES: tuple[str, ...] = (SOURCE_DEPLOYMENT, SOURCE_BUILTIN, SOURCE_CATALOG)

# ── 能力取值 ──────────────────────────────────────────────────────────────

#: 注册一个工具（``ToolRegistry``）。
PROVIDE_TOOL = "tool"
#: 挂载一个后端虚拟路由（``CompositeBackend``）。
PROVIDE_ROUTE = "route"
#: 贡献技能（内置技能源里的 ``skills/``）。
PROVIDE_SKILL = "skill"
#: 贡献提示词命令（``/v1/commands``）。
PROVIDE_COMMAND = "command"
#: 提供 MCP server 声明。
PROVIDE_MCP = "mcp"
#: 提供前端 UI 面。
PROVIDE_UI = "ui"

#: 引擎**有登记点**、因而可被部署清单声明并真正接上的能力。
#:
#: 这个集合是 P1 ``provides`` 校验的白名单：声明了集合外的能力（provider /
#: interceptor / theme）在引擎里**没有登记点**，必须启动期报错，不能静默忽略 ——
#: 静默会让扩展作者以为部署成功。
EXECUTABLE_PROVIDES: frozenset[str] = frozenset({PROVIDE_TOOL, PROVIDE_ROUTE})

#: 全部已知能力名（含引擎当前只做声明、不做运行时接入的几类）。
#:
#: ``mcp`` / ``ui`` 出现在这里是因为内置清单确实这么写、页面也这么展示；
#: 它们**不会**被反推进 ``provides`` —— 见 ``app/plugins/extension_registry.py``
#: 里对"只有真正接上的能力才算数"的说明。
KNOWN_PROVIDES: frozenset[str] = frozenset(
    {PROVIDE_TOOL, PROVIDE_ROUTE, PROVIDE_SKILL, PROVIDE_COMMAND, PROVIDE_MCP, PROVIDE_UI}
)


@dataclass(frozen=True)
class ExtensionIntegrity:
    """完整性信息。空字符串表示**该载体不提供**这一类校验，而不是"校验通过"。"""

    #: 内容哈希（内置包为目录树哈希，市场条目为 manifest 原始字节哈希）。
    sha256: str = ""
    #: 发布方签名（base64）。空 = 未签名。
    signature: str = ""
    #: 签名对应的公钥 id。签名脱离 key id 无法验证，所以两者必须一起出现。
    key_id: str = ""

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.sha256:
            out["sha256"] = self.sha256
        if self.signature:
            out["signature"] = self.signature
        if self.key_id:
            out["key_id"] = self.key_id
        return out


@dataclass(frozen=True)
class ExtensionRequires:
    """安装/启用前可读的前提（键名，绝不含密钥本身）。"""

    env: tuple[str, ...] = ()
    model: bool = False
    approval: bool = False
    fs: tuple[str, ...] = ()
    net: tuple[str, ...] = ()
    shell: bool = False

    def to_dict(self) -> dict[str, Any]:
        out: dict[str, Any] = {}
        if self.env:
            out["env"] = list(self.env)
        if self.model:
            out["model"] = True
        if self.approval:
            out["approval"] = True
        if self.fs:
            out["fs"] = list(self.fs)
        if self.net:
            out["net"] = list(self.net)
        if self.shell:
            out["shell"] = True
        return out


@dataclass(frozen=True)
class ExtensionDescriptor:
    """一种字段语义，三种载体。

    ``source`` 与 ``provides`` 请用本模块的构造入口填写 —— 不要从清单原地拷贝：
    前者必须由读取方决定，后者必须由实际注册结果反推。
    """

    id: str
    version: str
    source: str
    #: 实际贡献的能力，按 ``KNOWN_PROVIDES`` 的稳定顺序排列。
    provides: tuple[str, ...] = ()
    #: 入口：部署级为 ``relative/path.py:attr``，内置为包目录，市场条目为空。
    entry: str = ""
    integrity: ExtensionIntegrity = field(default_factory=ExtensionIntegrity)
    requires: ExtensionRequires = field(default_factory=ExtensionRequires)
    #: 是否**可被引擎加载执行**。市场目录条目只提供分发元数据，恒为 False。
    executable: bool = True

    def __post_init__(self) -> None:
        if self.source not in SOURCES:
            raise ValueError(f"unknown extension source {self.source!r}")
        unknown = [p for p in self.provides if p not in KNOWN_PROVIDES]
        if unknown:
            raise ValueError(f"unknown extension capability(ies): {unknown!r}")
        # 能力集合是**集合语义**：去重 + 稳定排序，避免同一份事实因清单顺序不同
        # 而在诊断表里呈现为两份不同结果。
        ordered = tuple(p for p in sorted(set(self.provides), key=_provide_rank))
        object.__setattr__(self, "provides", ordered)

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.id,
            "version": self.version,
            "source": self.source,
            "provides": list(self.provides),
            "entry": self.entry,
            "integrity": self.integrity.to_dict(),
            "requires": self.requires.to_dict(),
            "executable": self.executable,
        }


#: ``provides`` 的展示顺序：运行时能力在前，声明式能力在后。
_PROVIDE_ORDER: dict[str, int] = {
    PROVIDE_TOOL: 0,
    PROVIDE_ROUTE: 1,
    PROVIDE_SKILL: 2,
    PROVIDE_COMMAND: 3,
    PROVIDE_MCP: 4,
    PROVIDE_UI: 5,
}


def _provide_rank(capability: str) -> int:
    return _PROVIDE_ORDER.get(capability, len(_PROVIDE_ORDER))


__all__ = [
    "EXECUTABLE_PROVIDES",
    "KNOWN_PROVIDES",
    "PROVIDE_COMMAND",
    "PROVIDE_MCP",
    "PROVIDE_ROUTE",
    "PROVIDE_SKILL",
    "PROVIDE_TOOL",
    "PROVIDE_UI",
    "SOURCES",
    "SOURCE_BUILTIN",
    "SOURCE_CATALOG",
    "SOURCE_DEPLOYMENT",
    "ExtensionDescriptor",
    "ExtensionIntegrity",
    "ExtensionRequires",
]
