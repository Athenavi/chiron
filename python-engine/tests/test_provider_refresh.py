"""运行期刷新 provider 配置的回归测试。

复现的问题：管理端新配置 / 修改一个提供商（base_url、api_key）后，对话仍打到旧地址或
提示无可用 provider —— 必须重启引擎才生效。根因两条：
  1. 引擎只在启动时拉一次 `/v1/internal/engine-config` 的 provider_overrides，运行期不重拉；
  2. provider 注册表把「已注册」当「配置没变」：`if pid in providers: continue`，改 base_url
     后旧 provider 实例继续用旧端点。
"""
from __future__ import annotations

import pytest

from app import config as engine_config
from app.config import refresh_engine_config_from_gateway, settings
from app.gateway.key_ring import KeyRing
from app.gateway.provider_refresh import provider_signature, reconcile_providers
from app.providers.catalog import provider_base_url


def test_refresh_engine_config_updates_provider_overrides_and_catalog(monkeypatch):
    monkeypatch.setattr(settings, "provider_overrides", {}, raising=False)
    monkeypatch.setattr(settings, "llm_provider_catalog", [], raising=False)
    catalog = [{"id": "custom", "kind": "openai", "base_url": ""}]
    monkeypatch.setattr(
        engine_config,
        "_load_gateway_config",
        lambda: {
            "custom_base_url": "https://new-gateway.example/v1/",
            "custom_api_key": "sk-new",
            "unrelated_note": "ignored",
            "llm_provider_catalog": catalog,
        },
    )

    assert refresh_engine_config_from_gateway() is True
    assert settings.provider_overrides == {
        "custom_base_url": "https://new-gateway.example/v1/",
        "custom_api_key": "sk-new",
    }
    assert settings.llm_provider_catalog == catalog
    assert provider_base_url({"id": "custom", "base_url": ""}) == "https://new-gateway.example/v1"


def test_refresh_engine_config_keeps_previous_overrides_when_gateway_unreachable(monkeypatch):
    monkeypatch.setattr(
        settings,
        "provider_overrides",
        {"custom_base_url": "https://kept.example/v1"},
        raising=False,
    )
    monkeypatch.setattr(engine_config, "_load_gateway_config", lambda: None)

    assert refresh_engine_config_from_gateway() is False
    assert settings.provider_overrides == {"custom_base_url": "https://kept.example/v1"}


async def test_reconcile_providers_registers_then_rebuilds_on_base_url_change(monkeypatch):
    monkeypatch.setattr(
        settings,
        "provider_overrides",
        {"custom_base_url": "https://old-gateway.example/v1"},
        raising=False,
    )
    preset = {"id": "custom", "kind": "openai", "base_url": "", "requires_key": False}
    providers: dict[str, object] = {}
    signatures: dict[str, tuple[str, str, str]] = {}
    builds: list[str] = []

    async def build(item):
        builds.append(provider_base_url(item))
        return {"id": item["id"], "base_url": provider_base_url(item)}

    def register(pid, provider, _preset):
        providers[pid] = provider

    changed = await reconcile_providers(
        providers=providers,
        presets=[preset],
        signatures=signatures,
        build=build,
        register=register,
    )
    assert changed == 1
    assert providers["custom"]["base_url"] == "https://old-gateway.example/v1"
    first_signature = provider_signature(preset)
    assert signatures["custom"] == first_signature

    # 配置没变：不重复构造客户端。
    changed = await reconcile_providers(
        providers=providers,
        presets=[preset],
        signatures=signatures,
        build=build,
        register=register,
    )
    assert changed == 0
    assert builds == ["https://old-gateway.example/v1"]

    # 管理端改了 base_url：即使 pid 已注册也必须按新端点重建实例。
    monkeypatch.setattr(
        settings,
        "provider_overrides",
        {"custom_base_url": "https://new-gateway.example/v1"},
        raising=False,
    )
    changed = await reconcile_providers(
        providers=providers,
        presets=[preset],
        signatures=signatures,
        build=build,
        register=register,
    )
    assert changed == 1
    assert builds == ["https://old-gateway.example/v1", "https://new-gateway.example/v1"]
    assert providers["custom"]["base_url"] == "https://new-gateway.example/v1"
    assert signatures["custom"] != first_signature


@pytest.mark.asyncio
async def test_keyring_set_env_seeds_refreshes_runtime_seed(monkeypatch):
    ring = KeyRing(env_seeds={})
    ring.set_env_seeds({"custom": ["sk-runtime"]})
    assert ring._env == {"custom": ["sk-runtime"]}
    ring.set_env_seeds({})
    assert ring._env == {}
