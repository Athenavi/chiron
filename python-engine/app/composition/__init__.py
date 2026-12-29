"""组合（Composition）声明层 —— 「万物皆插件」S0 的基础。

术语分层：
- **插件包**（部署级可执行，见 ``app/plugins``）→
- **贡献**（contribution：工具组 / 提示段 / 组合 / 内核 的部署级延伸，S3）→
- **组合**（composition：本包，声明式数据，用户/租户可切换）→
- **配置档**（profile：组合的命名预设，后续再定）。

S0 只提供纯函数解析与内置 ``standard`` / ``code`` 组合，运行时开关默认关闭。
"""

from app.composition.builtin import (
    BUILTIN_COMPOSITIONS,
    BUILTIN_IDS,
    CODE_PERSONA,
    LEGACY_MODE_ALIASES,
    legacy_mode_to_composition_id,
)
from app.composition.resolver import (
    DEFAULT_AVAILABLE_KERNELS,
    DIAGNOSTIC_CODES,
    LAYER_ORDER,
    SOURCE_BUILTIN,
    SOURCE_DEPLOYMENT,
    SOURCE_TENANT,
    SOURCE_USER,
    Diagnostic,
    Resolution,
    resolve_composition,
)
from app.composition.schema import (
    ALLOWED_FIELDS,
    KNOWN_KERNELS,
    SCHEMA_VERSION,
    CompositionError,
    CompositionSpec,
    ResolvedComposition,
    parse_composition,
)

__all__ = [
    "ALLOWED_FIELDS",
    "BUILTIN_COMPOSITIONS",
    "BUILTIN_IDS",
    "CODE_PERSONA",
    "DEFAULT_AVAILABLE_KERNELS",
    "DIAGNOSTIC_CODES",
    "KNOWN_KERNELS",
    "LAYER_ORDER",
    "LEGACY_MODE_ALIASES",
    "SCHEMA_VERSION",
    "SOURCE_BUILTIN",
    "SOURCE_DEPLOYMENT",
    "SOURCE_TENANT",
    "SOURCE_USER",
    "CompositionError",
    "CompositionSpec",
    "Diagnostic",
    "Resolution",
    "ResolvedComposition",
    "legacy_mode_to_composition_id",
    "parse_composition",
    "resolve_composition",
]
