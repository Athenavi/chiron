"""运行期 provider 刷新决策（纯逻辑 + 依赖注入，便于单测）。

管理端改了 provider 的 base_url / key 后，网关会发 `llm:keys:changed`（见
internal/api/llm_keys.go::broadcastLLMProviderConfigChanged）；引擎收到广播后：

1. 重新拉取 `/v1/internal/engine-config` 的 provider_overrides（见 app.config）；
2. 对未注册且已具备条件的 provider 补注册；
3. 对**已注册但端点/协议/种子 key 发生变化**的 provider 重建实例。

第 3 条是这里的核心：旧实现 `if pid in providers: continue` 把"已注册"当成了
"配置没变" —— 用户改 base_url 后引擎仍把请求打到旧地址，表现就是
「新配置的提供商要重启引擎才可用」。registry 层（`GatewayRouter.register_provider`）
已保证重复注册保留熔断/延迟表，因此这里可以安全地用新实例覆盖旧实例。
"""
from __future__ import annotations

from collections.abc import Awaitable, Callable, Mapping
from typing import Any

from app.providers.catalog import provider_api_key, provider_base_url, provider_kind

ProviderSignature = tuple[str, str, str]


def provider_signature(preset: Mapping[str, Any]) -> ProviderSignature:
    """决定是否必须重建 provider 实例的配置指纹（协议、端点、env 种子 key）。"""
    data = dict(preset)
    return (provider_kind(data), provider_base_url(data), provider_api_key(data))


async def reconcile_providers(
        *,
        providers: Mapping[str, Any],
        presets: list[dict[str, Any]],
        signatures: dict[str, ProviderSignature],
        build: Callable[[dict[str, Any]], Awaitable[Any | None]],
        register: Callable[[str, Any, dict[str, Any]], None],
) -> int:
    """按 *presets* 补注册/重建 provider，返回新增或重建的数量。

    - 未注册：`build` 返回非 None 才注册（与启动同一道闸门 `_build_provider`）；
    - 已注册且签名一致：跳过（不重复构造客户端）；
    - 已注册但签名变化：重新 `build`；成功则覆盖注册（保留熔断状态），失败则保留旧实例。
    """
    changed = 0
    for preset in presets:
        pid = str(preset.get("id") or "")
        if not pid:
            continue
        signature = provider_signature(preset)
        if pid in providers and signatures.get(pid) == signature:
            continue
        provider = await build(preset)
        if provider is None:
            continue
        register(pid, provider, preset)
        signatures[pid] = signature
        changed += 1
    return changed
