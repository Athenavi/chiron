"""MCP OAuth 授权会话（begin / complete / status / revoke）的回归。

重点覆盖三件容易做错的事：

1. ``state`` 必须**一次性消费**，重复回调拒绝（否则 code 可被重放）；
2. 过期的 pending 记录不能换 token；
3. 状态查询**不返回任何 token 字段**（授权状态 ≠ 凭据）。
"""

from __future__ import annotations

import json
import time

import httpx
import pytest

from app.mcp import oauth_flow
from app.mcp.oauth import OAuthStore, OAuthToken
from app.mcp.oauth_flow import PENDING_FILE, OAuthFlowError, PendingAuth, PendingStore

SECRET = "dev-only-please-change-0123456789abcdef"
SERVER = "https://mcp.example.com/mcp"


def _store(tmp_path) -> PendingStore:
    return PendingStore(tmp_path)


def _token_store(tmp_path) -> OAuthStore:
    return OAuthStore(tmp_path)


def _mock_client(handler) -> httpx.Client:
    return httpx.Client(transport=httpx.MockTransport(handler))


def _discovery_handler(seen: dict) -> object:
    """模拟 RFC 9728 + 8414：PRM 指向 AS，AS 给出 authorize/token 端点。"""

    def handler(request: httpx.Request) -> httpx.Response:
        url = str(request.url)
        if url.endswith("/.well-known/oauth-protected-resource/mcp"):
            return httpx.Response(
                200, json={"authorization_servers": ["https://as.example.com"]}
            )
        if url.endswith("/.well-known/oauth-authorization-server"):
            return httpx.Response(
                200,
                json={
                    "issuer": "https://as.example.com",
                    "authorization_endpoint": "https://as.example.com/authorize",
                    "token_endpoint": "https://as.example.com/token",
                    "scopes_supported": ["mcp.read", "mcp.write"],
                },
            )
        return httpx.Response(404)

    return handler


# ── PendingStore ────────────────────────────────────────────────────────


def test_pending_take_is_one_shot(tmp_path) -> None:
    st = _store(tmp_path)
    st.put(
        "u1",
        "st-1",
        PendingAuth(
            server="srv",
            code_verifier="v",
            redirect_uri="http://127.0.0.1:1/cb",
            client_id="chiron",
            token_endpoint="https://as.example.com/token",
            expires_at=time.time() + 60,
        ),
    )
    assert st.take("u1", "st-1") is not None
    assert st.take("u1", "st-1") is None, "state 只能消费一次"


def test_pending_put_prunes_expired(tmp_path) -> None:
    st = _store(tmp_path)
    st.put(
        "u1",
        "old",
        PendingAuth(
            server="srv",
            code_verifier="v",
            redirect_uri="http://127.0.0.1:1/cb",
            client_id="chiron",
            token_endpoint="https://as.example.com/token",
            expires_at=time.time() - 1,
        ),
    )
    st.put(
        "u1",
        "new",
        PendingAuth(
            server="srv",
            code_verifier="v2",
            redirect_uri="http://127.0.0.1:1/cb",
            client_id="chiron",
            token_endpoint="https://as.example.com/token",
            expires_at=time.time() + 60,
        ),
    )
    data = json.loads((tmp_path / "u1" / PENDING_FILE).read_text(encoding="utf-8"))
    assert set(data) == {"new"}, "过期的 pending 应在下次写入时被清掉"


# ── RedisPendingStore ───────────────────────────────────────────────────
#
# 多副本部署下 pending 记录必须跨副本可见，且 take 必须原子。本机没有 Redis，
# 用 fakeredis 覆盖这些语义。


def _fake_redis():
    fakeredis = pytest.importorskip("fakeredis")
    return fakeredis.FakeRedis(decode_responses=True)


def _pending(**kwargs) -> PendingAuth:
    base = {
        "server": "srv",
        "code_verifier": "v",
        "redirect_uri": "http://127.0.0.1:1/cb",
        "client_id": "chiron",
        "token_endpoint": "https://as.example.com/token",
        "expires_at": time.time() + 60,
    }
    base.update(kwargs)
    return PendingAuth(**base)


def test_redis_pending_take_is_one_shot() -> None:
    st = oauth_flow.RedisPendingStore(_fake_redis())
    st.put("u1", "st-1", _pending())
    assert st.take("u1", "st-1") is not None
    assert st.take("u1", "st-1") is None, "state 只能消费一次"


def test_redis_pending_key_is_deleted_on_take() -> None:
    client = _fake_redis()
    st = oauth_flow.RedisPendingStore(client)
    st.put("u1", "st-1", _pending())
    st.take("u1", "st-1")
    assert client.get(oauth_flow._pending_redis_key("u1", "st-1")) is None


def test_redis_pending_expiry_is_delegated_to_redis() -> None:
    """过期交给 Redis 的 EX，而不是靠下次写入时扫全量。"""
    client = _fake_redis()
    oauth_flow.RedisPendingStore(client).put("u1", "st-1", _pending())
    ttl = client.ttl(oauth_flow._pending_redis_key("u1", "st-1"))
    assert 0 < ttl <= oauth_flow.PENDING_TTL_SECONDS


def test_redis_pending_is_visible_across_store_instances() -> None:
    """两个 store 实例（模拟两台副本）共享同一份 Redis。"""
    client = _fake_redis()
    oauth_flow.RedisPendingStore(client).put("u1", "st-1", _pending())
    assert oauth_flow.RedisPendingStore(client).take("u1", "st-1") is not None


def test_redis_pending_round_trips_all_fields() -> None:
    """字段不能在 Redis 往返中丢失 —— 尤其是 revocation_endpoint。"""
    st = oauth_flow.RedisPendingStore(_fake_redis())
    st.put(
        "u1",
        "st-1",
        _pending(client_secret="s3cret", revocation_endpoint="https://as.example.com/revoke"),
    )
    got = st.take("u1", "st-1")
    assert got is not None
    assert got.server == "srv"
    assert got.client_secret == "s3cret"
    assert got.revocation_endpoint == "https://as.example.com/revoke"


def test_redis_pending_ignores_malformed_payload() -> None:
    """脏数据只能拒绝，不能构造出半个 PendingAuth。"""
    client = _fake_redis()
    client.set(oauth_flow._pending_redis_key("u1", "st-1"), "not-json")
    assert oauth_flow.RedisPendingStore(client).take("u1", "st-1") is None


def test_default_pending_store_falls_back_to_file_without_redis(monkeypatch) -> None:
    """没配 Redis 的单机部署必须继续用文件 —— 换后端不能让既有安装功能倒退。"""
    from app.config import settings

    monkeypatch.setattr(settings, "redis_url", "")
    assert isinstance(oauth_flow.default_pending_store(), PendingStore)


# ── begin ───────────────────────────────────────────────────────────────


def test_begin_returns_authorize_url_and_persists_verifier(tmp_path) -> None:
    out = oauth_flow.begin(
        "u1",
        server_name="srv",
        server_url=SERVER,
        client_id="chiron",
        redirect_uri="http://127.0.0.1:8765/callback",
        store=_store(tmp_path),
        token_store=_token_store(tmp_path),
        client=_mock_client(_discovery_handler({})),
    )
    url = out["authorize_url"]
    assert url.startswith("https://as.example.com/authorize?")
    assert "code_challenge_method=S256" in url
    assert "state=" in url
    # scope 来自 AS 元数据
    assert "mcp.read" in url


def test_begin_requires_client_id(tmp_path) -> None:
    with pytest.raises(OAuthFlowError, match="client_id"):
        oauth_flow.begin(
            "u1",
            server_name="srv",
            server_url=SERVER,
            client_id="",
            redirect_uri="http://127.0.0.1:1/cb",
            store=_store(tmp_path),
            token_store=_token_store(tmp_path),
        )


def test_begin_fails_when_no_metadata(tmp_path) -> None:
    with pytest.raises(OAuthFlowError, match="元数据"):
        oauth_flow.begin(
            "u1",
            server_name="srv",
            server_url=SERVER,
            client_id="chiron",
            redirect_uri="http://127.0.0.1:1/cb",
            store=_store(tmp_path),
            token_store=_token_store(tmp_path),
            client=_mock_client(lambda request: httpx.Response(404)),
        )


# ── complete ────────────────────────────────────────────────────────────


def _seed_pending(tmp_path, *, expires_in: float = 60.0) -> str:
    st = _store(tmp_path)
    state = "st-abc"
    st.put(
        "u1",
        state,
        PendingAuth(
            server="srv",
            code_verifier="the-verifier",
            redirect_uri="http://127.0.0.1:8765/callback",
            client_id="chiron",
            token_endpoint="https://as.example.com/token",
            resource=SERVER,
            scope="mcp.read",
            expires_at=time.time() + expires_in,
        ),
    )
    return state


def test_complete_exchanges_and_saves_token(tmp_path) -> None:
    state = _seed_pending(tmp_path)
    seen: dict = {}

    def handler(request: httpx.Request) -> httpx.Response:
        seen.update(dict(httpx.QueryParams(request.content.decode())))
        return httpx.Response(
            200, json={"access_token": "at-1", "expires_in": 3600, "refresh_token": "rt-1"}
        )

    out = oauth_flow.complete(
        "u1",
        state=state,
        code="the-code",
        store=_store(tmp_path),
        token_store=_token_store(tmp_path),
        client=_mock_client(handler),
    )
    assert out["server"] == "srv"
    assert "access_token" not in out, "complete 不该把 token 回传给网关"
    assert seen["code_verifier"] == "the-verifier"
    assert seen["grant_type"] == "authorization_code"

    token = _token_store(tmp_path).load("u1", "srv")
    assert token is not None and token.access_token == "at-1"
    assert token.token_endpoint == "https://as.example.com/token"


def test_complete_rejects_replayed_state(tmp_path) -> None:
    state = _seed_pending(tmp_path)

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(200, json={"access_token": "at-1"})

    kwargs = dict(
        store=_store(tmp_path),
        token_store=_token_store(tmp_path),
        client=_mock_client(handler),
    )
    oauth_flow.complete("u1", state=state, code="c1", **kwargs)
    with pytest.raises(OAuthFlowError, match="已被使用"):
        oauth_flow.complete("u1", state=state, code="c2", **kwargs)


def test_complete_rejects_expired_pending(tmp_path) -> None:
    state = _seed_pending(tmp_path, expires_in=-1)

    def handler(request: httpx.Request) -> httpx.Response:  # pragma: no cover
        raise AssertionError("过期记录不该走到换 token 这一步")

    with pytest.raises(OAuthFlowError, match="超时"):
        oauth_flow.complete(
            "u1",
            state=state,
            code="c",
            store=_store(tmp_path),
            token_store=_token_store(tmp_path),
            client=_mock_client(handler),
        )


def test_complete_rejects_unknown_state(tmp_path) -> None:
    with pytest.raises(OAuthFlowError, match="不存在"):
        oauth_flow.complete(
            "u1",
            state="nope",
            code="c",
            store=_store(tmp_path),
            token_store=_token_store(tmp_path),
        )


# ── status / revoke ─────────────────────────────────────────────────────


def test_status_never_leaks_token(tmp_path) -> None:
    ts = _token_store(tmp_path)
    ts.save("u1", OAuthToken(server="srv", access_token="at-secret", scope="mcp.read"))

    out = oauth_flow.status("u1", "srv", token_store=ts)
    assert out["authorized"] is True
    assert out["scope"] == "mcp.read"
    assert "at-secret" not in json.dumps(out)


def test_status_unauthorized_when_missing(tmp_path) -> None:
    out = oauth_flow.status("u1", "srv", token_store=_token_store(tmp_path))
    assert out == {"authorized": False, "scope": "", "expires_at": 0.0, "expired": False}


def test_status_expired_without_refresh_is_unusable(tmp_path) -> None:
    ts = _token_store(tmp_path)
    ts.save("u1", OAuthToken(server="srv", access_token="at", expires_at=time.time() - 10))
    out = oauth_flow.status("u1", "srv", token_store=ts)
    assert out["authorized"] is True and out["expired"] is True


def test_status_expired_with_refresh_stays_usable(tmp_path) -> None:
    ts = _token_store(tmp_path)
    ts.save(
        "u1",
        OAuthToken(
            server="srv", access_token="at", refresh_token="rt", expires_at=time.time() - 10
        ),
    )
    out = oauth_flow.status("u1", "srv", token_store=ts)
    assert out["expired"] is False, "有 refresh_token 时 access_token() 会静默刷新"


def test_revoke_deletes_token(tmp_path) -> None:
    ts = _token_store(tmp_path)
    ts.save("u1", OAuthToken(server="srv", access_token="at"))
    # server 未声明 revocation 端点 ⇒ 只删本地，返回 local_only。
    out = oauth_flow.revoke("u1", "srv", token_store=ts)
    assert out["revoked"] is True
    assert out["remote"] == "local_only"
    assert ts.load("u1", "srv") is None


def _token_with_revocation(tmp_path, **kwargs) -> OAuthStore:
    ts = _token_store(tmp_path)
    ts.save(
        "u1",
        OAuthToken(
            server="srv",
            access_token="at",
            revocation_endpoint="https://as.example.com/revoke",
            **kwargs,
        ),
    )
    return ts


def test_revoke_calls_remote_when_endpoint_known(tmp_path) -> None:
    """有端点就必须真去撤 —— 否则用户以为撤销了，第三方那边还活着。"""
    ts = _token_with_revocation(tmp_path)
    seen: list[dict] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(dict(httpx.QueryParams(request.content.decode())))
        return httpx.Response(200)

    out = oauth_flow.revoke(
        "u1", "srv", token_store=ts, client=_mock_client(handler)
    )
    assert out["remote"] == "revoked"
    assert ts.load("u1", "srv") is None
    assert [s["token"] for s in seen] == ["at"]


def test_revoke_also_revokes_refresh_token(tmp_path) -> None:
    """只撤 access_token 的话，刷新端点仍能换出新 token —— 必须两个都撤。"""
    ts = _token_with_revocation(tmp_path, refresh_token="rt")
    seen: list[dict] = []

    def handler(request: httpx.Request) -> httpx.Response:
        seen.append(dict(httpx.QueryParams(request.content.decode())))
        return httpx.Response(200)

    out = oauth_flow.revoke(
        "u1", "srv", token_store=ts, client=_mock_client(handler)
    )
    assert out["remote"] == "revoked"
    assert [s["token"] for s in seen] == ["at", "rt"]
    assert [s["token_type_hint"] for s in seen] == ["access_token", "refresh_token"]


def test_revoke_deletes_locally_even_if_remote_fails(tmp_path) -> None:
    """远端失败也要删本地：用户点了按钮，界面必须立刻生效。"""
    ts = _token_with_revocation(tmp_path)

    def handler(request: httpx.Request) -> httpx.Response:
        return httpx.Response(503)

    out = oauth_flow.revoke(
        "u1", "srv", token_store=ts, client=_mock_client(handler)
    )
    assert out["revoked"] is True
    assert out["remote"] == "remote_failed"
    assert "status=503" in out["error"]
    assert ts.load("u1", "srv") is None, "远端失败也不能把本地留着"


def test_revoke_is_idempotent_without_token(tmp_path) -> None:
    ts = _token_store(tmp_path)
    out = oauth_flow.revoke("u1", "srv", token_store=ts)
    assert out["revoked"] is True
    assert out["remote"] == "local_only"
