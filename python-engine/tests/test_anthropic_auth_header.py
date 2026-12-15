"""Anthropic SDK 2.x 的认证头回归：OpenCode Go Anthropic 端点只认 ``x-api-key``。

真实故障：anthropic SDK 2.8.0 把构造参数 ``api_key=`` 发成 ``Authorization: Bearer``，
而 ``https://opencode.ai/zen/go/v1/messages`` 只读取 ``x-api-key``。请求只带 Bearer 时
上游返回 401 ``OpenCode Go requires an API key``，用户看到的是“key 有效但说没 key”。

修复：构造 client 时在 ``default_headers`` 里显式带 ``x-api-key``，并且多 key 路径里
它必须随当前解析出的 key 覆盖（不能残留构造期的 placeholder）。
"""

from __future__ import annotations

from typing import Any

from app.providers.anthropic import AnthropicProvider
from app.providers.named import NamedAnthropicProvider

PLACEHOLDER = "sk-chiron-keyset-managed"


class _OneKeyRing:
    def __init__(self, key: str) -> None:
        self.key = key

    async def get_key(self, provider: str) -> dict[str, Any]:
        return {"key": self.key, "id": "digest000000"}

    async def diagnose(self, provider: str) -> dict[str, Any]:
        return {"configured": 1, "blocked": 0, "cooling": 0, "retry_after": 0.0}

    async def report_failure(self, provider: str, key: str) -> None:  # pragma: no cover
        return None


def _headers(client: Any) -> dict[str, str]:
    raw = getattr(client, "default_headers", {}) or {}
    return {str(k).lower(): str(v) for k, v in dict(raw).items()}


async def test_initial_client_sends_x_api_key() -> None:
    provider = AnthropicProvider(
        api_key="sk-seed-key",
        base_url="https://opencode.ai/zen/go",
    )
    headers = _headers(provider._client)  # noqa: SLF001
    assert headers.get("x-api-key") == "sk-seed-key"


async def test_resolved_client_uses_current_key_for_x_api_key() -> None:
    provider = NamedAnthropicProvider(
        "opencode-go-anthropic",
        api_key=PLACEHOLDER,
        base_url="https://opencode.ai/zen/go",
        key_ring=_OneKeyRing("sk-ring-key"),
    )
    client, item = await provider._resolve_client()  # noqa: SLF001
    assert item is not None and item["key"] == "sk-ring-key"
    headers = _headers(client)
    assert headers.get("x-api-key") == "sk-ring-key", "不能把 placeholder 当 x-api-key 发上游"
    assert headers.get("user-agent")
