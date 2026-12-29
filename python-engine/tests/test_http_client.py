"""共享 HTTP client 的两个通道：外部请求加固、运维配置的内部服务直连。"""

from __future__ import annotations

import pytest

from app.http_client import aclose_all, get_internal_client, get_shared_client
from app.tools import ssrf


@pytest.mark.asyncio
async def test_shared_client_is_ssrf_hardened() -> None:
    await aclose_all()
    try:
        client = get_shared_client()
        backend = client._transport._pool._network_backend
        assert getattr(backend, ssrf._PINNED_MARKER, False) is True
    finally:
        await aclose_all()


@pytest.mark.asyncio
async def test_internal_client_is_not_ssrf_hardened() -> None:
    await aclose_all()
    try:
        client = get_internal_client()
        backend = client._transport._pool._network_backend
        assert getattr(backend, ssrf._PINNED_MARKER, False) is False
    finally:
        await aclose_all()
