"""MCP OAuth（PKCE + 加密存储 + 刷新 + 接入 HTTPSSEConnection）的回归。"""

from __future__ import annotations

import base64
import json

import httpx
import pytest

from app.knowledge.crypto import decrypt_secret
from app.mcp.oauth import (
    OAuthError,
    OAuthStore,
    OAuthToken,
    _assert_public_https,
    access_token,
    authorization_header,
    begin_authorization,
    code_challenge,
    discover,
    exchange_code,
    new_code_verifier,
    refresh,
    revoke_token,
)

SECRET = "dev-only-please-change-0123456789abcdef"


# ── PKCE ────────────────────────────────────────────────────────────────


def test_code_challenge_matches_rfc7636_vector() -> None:
    """RFC 7636 附录 B 的已知向量 —— challenge 算法不能"看起来对"。"""
    verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
    assert code_challenge(verifier) == "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"


def test_new_code_verifier_is_url_safe_and_long_enough() -> None:
    v = new_code_verifier()
    assert 43 <= len(v) <= 128
    # URL-safe：只用 [A-Za-z0-9-_]
    assert all(c.isalnum() or c in "-_" for c in v)
    assert base64.urlsafe_b64decode(v + "=" * (-len(v) % 4))


def test_begin_authorization_carries_pkce_and_state() -> None:
    pending = begin_authorization(
        authorization_endpoint="https://as.example.com/authorize",
        client_id="chiron",
        redirect_uri="http://127.0.0.1:8765/callback",
        scope="mcp:tools",
        resource="https://mcp.example.com",
    )
    assert "code_challenge_method=S256" in pending.url
    assert "response_type=code" in pending.url
    assert f"state={pending.state}" in pending.url
    assert "resource=" in pending.url
    assert f"code_challenge={code_challenge(pending.code_verifier)}" in pending.url


def test_begin_authorization_requires_client_id() -> None:
    with pytest.raises(OAuthError, match="client_id"):
        begin_authorization(
            authorization_endpoint="https://as.example.com/authorize",
            client_id="",
            redirect_uri="http://127.0.0.1:1/cb",
        )


# ── SSRF ────────────────────────────────────────────────────────────────


@pytest.mark.parametrize(
    "url",
    ["http://as.example.com/authorize", "https://127.0.0.1/token", "https://10.0.0.5/token"],
)
def test_oauth_endpoints_must_be_public_https(url: str) -> None:
    with pytest.raises(OAuthError):
        _assert_public_https(url)


# ── token 存储：加密、不解密就看不到明文 ────────────────────────────────


def _store(tmp_path) -> OAuthStore:
    return OAuthStore(data_dir=tmp_path)


def _token(**kw) -> OAuthToken:
    base = dict(
        server="github",
        access_token="at-plain-value-1234",
        refresh_token="rt-plain-value-5678",
        client_id="chiron",
        token_endpoint="https://as.example.com/token",
    )
    base.update(kw)
    return OAuthToken(**base)


def test_tokens_are_encrypted_at_rest(tmp_path) -> None:
    """凭据落盘必须是密文：明文出现即视为泄漏。"""
    store = _store(tmp_path)
    store.save("u1", _token())

    raw = (tmp_path / "u1" / "mcp_oauth.json").read_text(encoding="utf-8")
    assert "at-plain-value-1234" not in raw
    assert "rt-plain-value-5678" not in raw
    # 但仍能原样读回（信封自洽）
    loaded = store.load("u1", "github")
    assert loaded is not None
    assert loaded.access_token == "at-plain-value-1234"
    assert loaded.refresh_token == "rt-plain-value-5678"


def test_sealed_field_decrypts_with_same_app_secret(tmp_path, monkeypatch) -> None:
    """与 Go `internal/settings` 同构：同一 APP_SECRET 能解开。

    这里必须把 `settings.app_secret` 钉成测试自己的 `SECRET`：`save()` 用
    `settings.app_secret` 加密，而本用例拿硬编码的 `SECRET` 去解。CI 注入的
    `APP_SECRET`（`ci-python-app-secret-…`）与它不同，于是"加密一把钥匙、解密另一把"，
    AES-GCM 直接 `InvalidTag` —— 本机没设 APP_SECRET 时反而跑绿，是典型的
    "本机绿、CI 红"。钉死之后两边必然是同一把钥匙，这条断言才真的在验证
    "密文由 APP_SECRET 派生的密钥产生"；跨语言同构本身由
    `test_knowledge_crypto.py` 的固定向量锚定，不靠本用例。
    """
    from app.config import settings

    monkeypatch.setattr(settings, "app_secret", SECRET, raising=False)
    store = _store(tmp_path)
    store.save("u1", _token())
    data = json.loads((tmp_path / "u1" / "mcp_oauth.json").read_text(encoding="utf-8"))
    assert decrypt_secret(data["github"]["access_token"], SECRET) == "at-plain-value-1234"


def test_other_servers_are_preserved_on_save(tmp_path) -> None:
    store = _store(tmp_path)
    store.save("u1", _token())
    store.save("u1", _token(server="gitlab", access_token="gl-at-9999"))
    assert store.load("u1", "github") is not None
    assert store.load("u1", "gitlab").access_token == "gl-at-9999"


def test_delete_removes_only_target(tmp_path) -> None:
    store = _store(tmp_path)
    store.save("u1", _token())
    store.save("u1", _token(server="gitlab"))
    store.delete("u1", "github")
    assert store.load("u1", "github") is None
    assert store.load("u1", "gitlab") is not None


def test_refuses_to_store_without_app_secret(tmp_path, monkeypatch) -> None:
    """没有 APP_SECRET 时必须失败，而不是明文落盘。"""
    from app.config import settings

    monkeypatch.setattr(settings, "app_secret", "", raising=False)
    with pytest.raises(OAuthError, match="APP_SECRET"):
        _store(tmp_path).save("u1", _token())


def test_undecryptable_entry_is_treated_as_absent(tmp_path, monkeypatch) -> None:
    """APP_SECRET 轮换后解不开 ⇒ 当未授权（让用户重新授权），不抛异常。"""
    store = _store(tmp_path)
    store.save("u1", _token())
    from app.config import settings

    monkeypatch.setattr(settings, "app_secret", "an-entirely-different-secret-000000", raising=False)
    loaded = store.load("u1", "github")
    assert loaded is not None
    assert loaded.access_token == ""


# ── 交换 / 刷新 ─────────────────────────────────────────────────────────


def _mock_client(handler) -> httpx.Client:
    return httpx.Client(transport=httpx.MockTransport(handler))


def test_exchange_code_posts_pkce_verifier() -> None:
    seen: dict = {}

    def handler(request: httpx.Request) -> httpx.Response:
        seen.update(dict(httpx.QueryParams(request.content.decode())))
        return httpx.Response(200, json={"access_token": "at-1", "expires_in": 3600, "refresh_token": "rt-1"})

    token = exchange_code(
        token_endpoint="https://as.example.com/token",
        code="the-code",
        code_verifier="the-verifier",
        client_id="chiron",
        redirect_uri="http://127.0.0.1:8765/callback",
        client=_mock_client(handler),
        now=1000.0,
    )
    assert seen["grant_type"] == "authorization_code"
    assert seen["code_verifier"] == "the-verifier"
    assert token.access_token == "at-1"
    assert token.expires_at == 4600.0
    assert token.token_endpoint == "https://as.example.com/token"


def test_token_error_surfaces_without_leaking_token() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(400, json={"error": "invalid_grant", "error_description": "code expired"})

    with pytest.raises(OAuthError, match="invalid_grant"):
        exchange_code(
            token_endpoint="https://as.example.com/token",
            code="c", code_verifier="v", client_id="chiron",
            redirect_uri="http://127.0.0.1:1/cb", client=_mock_client(handler),
        )


def test_refresh_keeps_old_refresh_token_when_server_omits_it() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={"access_token": "at-2", "expires_in": 60})

    old = _token(expires_at=1.0, refresh_token="rt-keep")
    fresh = refresh(old, client=_mock_client(handler), now=500.0)
    assert fresh.access_token == "at-2"
    assert fresh.refresh_token == "rt-keep"
    assert fresh.client_id == "chiron"


def test_refresh_without_refresh_token_is_an_error() -> None:
    with pytest.raises(OAuthError, match="refresh_token"):
        refresh(_token(refresh_token=""))


# ── access_token：过期才刷、刷完写回 ────────────────────────────────────


def test_access_token_returns_empty_when_unauthorized(tmp_path) -> None:
    assert access_token("u1", "github", store=_store(tmp_path)) == ""


def test_access_token_refreshes_and_persists(tmp_path) -> None:
    store = _store(tmp_path)
    store.save("u1", _token(expires_at=1.0))

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={"access_token": "at-refreshed", "expires_in": 3600})

    got = access_token("u1", "github", store=store, client=_mock_client(handler))
    assert got == "at-refreshed"
    assert store.load("u1", "github").access_token == "at-refreshed"


def test_access_token_reuses_valid_token(tmp_path) -> None:
    import time

    store = _store(tmp_path)
    store.save("u1", _token(expires_at=time.time() + 3600))

    def handler(request: httpx.Request) -> httpx.Response:  # pragma: no cover
        raise AssertionError("未过期不该刷新")

    assert access_token("u1", "github", store=store, client=_mock_client(handler)) == "at-plain-value-1234"


def test_authorization_header_omits_empty_token() -> None:
    assert authorization_header("") == {}
    assert authorization_header("abc") == {"Authorization": "Bearer abc"}


# ── discovery ───────────────────────────────────────────────────────────


def test_discover_reads_protected_resource_then_as_metadata() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        if url.endswith("/.well-known/oauth-protected-resource/mcp"):
            return httpx.Response(200, json={"authorization_servers": ["https://as.example.com"]})
        if url.endswith("/.well-known/oauth-authorization-server"):
            return httpx.Response(
                200,
                json={
                    "issuer": "https://as.example.com",
                    "authorization_endpoint": "https://as.example.com/authorize",
                    "token_endpoint": "https://as.example.com/token",
                    "scopes_supported": ["mcp:tools", "offline_access"],
                },
            )
        return httpx.Response(404)

    got = discover("https://mcp.example.com/mcp", client=_mock_client(handler))
    assert got is not None
    assert got.token_endpoint == "https://as.example.com/token"
    assert got.scopes_supported == ["mcp:tools", "offline_access"]


def test_discover_returns_none_when_no_metadata() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(404)

    assert discover("https://mcp.example.com/mcp", client=_mock_client(handler)) is None


# ── 接入 HTTPSSEConnection ──────────────────────────────────────────────


def test_http_sse_connection_sends_bearer_header() -> None:
    from app.mcp.client import HTTPSSEConnection

    conn = HTTPSSEConnection("https://mcp.example.com/mcp", "srv", access_token="tok-123")
    assert conn._headers()["Authorization"] == "Bearer tok-123"

    bare = HTTPSSEConnection("https://mcp.example.com/mcp", "srv")
    assert "Authorization" not in bare._headers()


def test_connect_http_sse_injects_stored_token(tmp_path, monkeypatch) -> None:
    """端到端：已存 token ⇒ 建连时带上 Authorization（不必改 ServerDef 形状）。"""
    import asyncio

    from app.mcp import oauth as oauth_mod
    from app.mcp.client import MCPClient, ServerDef

    store = _store(tmp_path)
    store.save("u1", _token(access_token="from-store"))
    monkeypatch.setattr(oauth_mod, "OAuthStore", lambda *a, **kw: store)

    captured: dict = {}

    class _FakeConn:
        def __init__(self, url: str, name: str, *, access_token: str = "") -> None:
            captured["token"] = access_token

        async def close(self) -> None:
            return None

    monkeypatch.setattr("app.mcp.client.HTTPSSEConnection", _FakeConn)

    client = MCPClient(
        [ServerDef(name="github", command="", transport="http_sse", url="https://mcp.example.com/mcp")],
        role="broker",
        oauth_user_id="u1",
    )

    async def _run() -> None:
        # 只验证 token 注入这一段：握手会因 _FakeConn 缺方法而失败，属预期。
        try:
            await client._connect_http_sse(client._servers[0])  # noqa: SLF001
        except Exception:
            pass

    asyncio.run(_run())
    assert captured["token"] == "from-store"


# ── 撤销（RFC 7009）─────────────────────────────────────────────────────

REVOKE_ENDPOINT = "https://as.example.com/revoke"


def test_revoke_token_accepts_empty_200_body() -> None:
    """RFC 7009 §2.2：成功是 200 + **空**响应体，不能按 JSON 解析。"""
    seen: dict = {}

    def handler(request: httpx.Request) -> httpx.Response:
        seen.update(dict(httpx.QueryParams(request.content.decode())))
        return httpx.Response(200)

    revoke_token(
        revocation_endpoint=REVOKE_ENDPOINT,
        token="at-1",
        token_type_hint="access_token",
        client_id="chiron",
        client=httpx.Client(transport=httpx.MockTransport(handler)),
    )
    assert seen["token"] == "at-1"
    assert seen["token_type_hint"] == "access_token"
    assert seen["client_id"] == "chiron"


def test_revoke_token_treats_400_as_already_gone() -> None:
    """400（unsupported_token_type）意味着远端已无该授权，不该当成失败。"""

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(400, json={"error": "unsupported_token_type"})

    revoke_token(
        revocation_endpoint=REVOKE_ENDPOINT,
        token="at-1",
        client=httpx.Client(transport=httpx.MockTransport(handler)),
    )


def test_revoke_token_raises_on_server_error() -> None:
    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(503, text="upstream down")

    with pytest.raises(OAuthError, match="status=503"):
        revoke_token(
            revocation_endpoint=REVOKE_ENDPOINT,
            token="at-1",
            client=httpx.Client(transport=httpx.MockTransport(handler)),
        )


def test_revoke_token_rejects_private_endpoint() -> None:
    """端点必须过 SSRF 检查 —— 否则撤销端点会变成内网探测入口。"""
    with pytest.raises(OAuthError):
        revoke_token(revocation_endpoint="https://127.0.0.1/revoke", token="at-1")


def test_revoke_token_requires_token() -> None:
    with pytest.raises(OAuthError):
        revoke_token(revocation_endpoint=REVOKE_ENDPOINT, token="")
