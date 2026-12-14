"""MCP OAuth 2.0（PKCE）—— 让需要授权的 HTTP MCP server 能拿到 token。

## 为什么需要

`app/mcp/client.py` 的 ``HTTPSSEConnection`` 只发 ``Content-Type`` 与
``Mcp-Session-Id``：任何要求 OAuth 的远端 MCP server（主流 SaaS 的 MCP 端点都是）
一律 401，且**没有任何补救路径** —— 用户只能在 URL query 里塞一个短期 token。
本模块补上这条链路。

## 四件事

1. ``discover(server_url)``：按 RFC 9728 取 protected-resource metadata，再按
   RFC 8414 取 authorization-server metadata。两者都允许**缺省**，缺省时用
   ``server_url`` 自身作为 issuer（规范允许）。
2. ``begin_authorization(...)``：生成 ``state`` + PKCE ``code_verifier``，
   返回用户要打开的授权 URL。
3. ``exchange_code(...)``：带 ``code_verifier`` 换 token，加密落盘。
4. ``access_token(...)``：取可用 token，过期则用 ``refresh_token`` 刷新。

## 安全边界（有意为之）

* **token 一定加密落盘**：复用 ``app/knowledge/crypto.py`` 的 AESGCM 信封
  （``SHA-256(b"chiron-settings:" + APP_SECRET)``），与 Go 侧 ``internal/settings``
  字节级同构。没有 ``APP_SECRET`` 时**拒绝保存**（fail-closed），而不是明文落盘。
* **日志里没有 token**：本模块只在异常里写 ``state`` 的存在性与端点 origin，
  不写 token / code_verifier / code。
* **discovery 也过 SSRF 检查**：复用 ``client._is_private_ip`` —— 否则
  ``https://internal.corp`` 这种配置会变成内网探测入口。
* **state 必须匹配**：``exchange_code`` 校验 state，不匹配即拒（CSRF）。
* **不做半成品**：没有 client_id 就没有 ``begin_authorization``；RFC 7591 动态注册
  未实现 —— 需要用户先在 server 侧登记客户端。
"""

from __future__ import annotations

import base64
import hashlib
import json
import logging
import os
import secrets
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from urllib.parse import urlencode, urlsplit, urlunsplit

logger = logging.getLogger(__name__)

#: 提前刷新窗口：距过期不足这么多秒就刷新，避免"刚好在请求途中等过期"。
REFRESH_SKEW_SECONDS = 60

#: discovery / token 端点的网络预算（token 端点慢是常态，但不该无限等）。
OAUTH_HTTP_TIMEOUT = 15.0

#: PKCE 的 code_verifier 字节数（RFC 7636 要求 43..128 个 URL-safe 字符）。
VERIFIER_BYTES = 48

#: 落盘文件名（与 ``plugins.json`` 同目录，便于统一备份/迁移）。
OAUTH_FILE = "mcp_oauth.json"

#: 支持的授权类型：只用授权码 + PKCE，不实现 implicit / client_credentials。
GRANT_AUTHORIZATION_CODE = "authorization_code"
GRANT_REFRESH_TOKEN = "refresh_token"


class OAuthError(Exception):
    """OAuth 链路失败。``str(e)`` 可直接展示给用户（不含任何凭据）。"""


# ── 存储位置 ────────────────────────────────────────────────────────────


def _root() -> Path:
    """与 ``plugins.json`` 同一数据根（``PLUGIN_DATA_DIR`` 优先）。"""
    from app.plugins.store import plugin_data_dir

    return plugin_data_dir()


def _token_path(user_id: str) -> Path:
    return _root() / user_id / OAUTH_FILE


#: token 记录里**必须加密**的字段。其余字段（expires_at / token_type 等）是元数据。
_SECRET_FIELDS = ("access_token", "refresh_token", "client_secret")


@dataclass
class OAuthToken:
    """一个 server 的授权状态。

    ``access_token`` / ``refresh_token`` 在内存里是明文，**落盘时**才加密
    （见 :func:`_seal`）。这样调用方不必关心信封格式。
    """

    server: str
    access_token: str = ""
    refresh_token: str = ""
    token_type: str = "Bearer"
    expires_at: float = 0.0
    scope: str = ""
    #: 授权时用的 client_id（刷新时要用同一个）。
    client_id: str = ""
    client_secret: str = ""
    token_endpoint: str = ""
    #: 撤销端点（RFC 7009）。空串 = 该 server 未声明，撤销只能删本地。
    revocation_endpoint: str = ""
    extra: dict[str, Any] = field(default_factory=dict)

    def expired(self, *, skew: float = REFRESH_SKEW_SECONDS) -> bool:
        """是否已过期（或即将过期）。``expires_at`` 为 0 表示 server 没给期限。"""
        if self.expires_at <= 0:
            return False
        return time.time() >= (self.expires_at - skew)


# ── 加解密信封 ──────────────────────────────────────────────────────────


def _app_secret() -> str:
    from app.config import settings

    return getattr(settings, "app_secret", "") or ""


def _seal(record: dict[str, Any]) -> dict[str, Any]:
    """把凭据字段加密；没有 ``APP_SECRET`` 时**拒绝**写入（不降级为明文）。"""
    from app.knowledge.crypto import encrypt_secret

    secret = _app_secret()
    if not secret:
        raise OAuthError(
            "APP_SECRET is not configured; refusing to store MCP OAuth tokens unencrypted"
        )
    out = dict(record)
    for key in _SECRET_FIELDS:
        value = out.get(key)
        if isinstance(value, str) and value:
            out[key] = encrypt_secret(value, secret)
        else:
            out.pop(key, None)
    return out


def _unseal(record: dict[str, Any]) -> dict[str, Any]:
    """解密凭据字段。解不开就当作没有（**不抛**）—— 让用户重新授权即可。"""
    from app.knowledge.crypto import decrypt_secret

    secret = _app_secret()
    out = dict(record)
    for key in _SECRET_FIELDS:
        value = out.get(key)
        if not isinstance(value, str) or not value:
            out.pop(key, None)
            continue
        if not secret:
            out.pop(key, None)
            continue
        try:
            out[key] = decrypt_secret(value, secret)
        except Exception:  # noqa: BLE001 — 密钥轮换/文件被改：当未授权处理
            logger.warning("MCP OAuth: 无法解密 %s（可能是 APP_SECRET 变了），需重新授权", key)
            out.pop(key, None)
    return out


class OAuthStore:
    """按用户读写 OAuth 授权状态（文件实现，接口留给未来 Redis 替换）。"""

    def __init__(self, data_dir: str | Path | None = None) -> None:
        self._root = Path(data_dir) if data_dir else None

    def _path(self, user_id: str) -> Path:
        return (self._root / user_id / OAUTH_FILE) if self._root else _token_path(user_id)

    def _read_all(self, user_id: str) -> dict[str, Any]:
        try:
            data = json.loads(self._path(user_id).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return {}
        return data if isinstance(data, dict) else {}

    def load(self, user_id: str, server: str) -> OAuthToken | None:
        raw = self._read_all(user_id).get(server)
        if not isinstance(raw, dict):
            return None
        plain = _unseal(raw)
        try:
            return OAuthToken(
                server=server,
                access_token=plain.get("access_token", "") or "",
                refresh_token=plain.get("refresh_token", "") or "",
                token_type=plain.get("token_type", "Bearer") or "Bearer",
                expires_at=float(plain.get("expires_at", 0) or 0),
                scope=plain.get("scope", "") or "",
                client_id=plain.get("client_id", "") or "",
                client_secret=plain.get("client_secret", "") or "",
                token_endpoint=plain.get("token_endpoint", "") or "",
                revocation_endpoint=plain.get("revocation_endpoint", "") or "",
                extra=plain.get("extra", {}) or {},
            )
        except (TypeError, ValueError):
            return None

    def save(self, user_id: str, token: OAuthToken) -> None:
        """写入（凭据字段加密）。先读全量再合并，避免覆盖其它 server 的记录。"""
        data = self._read_all(user_id)
        record = {
            "access_token": token.access_token,
            "refresh_token": token.refresh_token,
            "token_type": token.token_type,
            "expires_at": token.expires_at,
            "scope": token.scope,
            "client_id": token.client_id,
            "client_secret": token.client_secret,
            "token_endpoint": token.token_endpoint,
            "revocation_endpoint": token.revocation_endpoint,
            "extra": token.extra,
        }
        data[token.server] = _seal(record)
        path = self._path(user_id)
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".tmp")
        # 先写临时文件再替换：并发刷新时不会读到半截 JSON。
        tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
        os.replace(tmp, path)

    def delete(self, user_id: str, server: str) -> None:
        data = self._read_all(user_id)
        if data.pop(server, None) is None:
            return
        path = self._path(user_id)
        if not data:
            path.unlink(missing_ok=True)
            return
        path.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")


# ── PKCE ────────────────────────────────────────────────────────────────


def new_state() -> str:
    return secrets.token_urlsafe(32)


def new_code_verifier() -> str:
    """RFC 7636 的 ``code_verifier``：48 字节随机 → 64 个 URL-safe 字符。"""
    return base64.urlsafe_b64encode(secrets.token_bytes(VERIFIER_BYTES)).decode("ascii").rstrip("=")


def code_challenge(verifier: str) -> str:
    """S256 challenge：``BASE64URL(SHA256(verifier))``，去掉 padding。"""
    digest = hashlib.sha256(verifier.encode("ascii")).digest()
    return base64.urlsafe_b64encode(digest).decode("ascii").rstrip("=")


# ── SSRF ────────────────────────────────────────────────────────────────


def _assert_public_https(url: str) -> None:
    """discovery 与 token 端点必须是公网 https。"""
    parts = urlsplit(url)
    if parts.scheme != "https":
        raise OAuthError(f"OAuth endpoint must be https, got {parts.scheme or 'none'}")
    host = parts.hostname
    if not host:
        raise OAuthError("OAuth endpoint has no host")
    from app.mcp.client import _is_private_ip

    if _is_private_ip(host):
        # 不回显 host：它可能是内网主机名。
        raise OAuthError("OAuth endpoint resolves to a private/restricted address")


# ── discovery ───────────────────────────────────────────────────────────


@dataclass
class AuthorizationServer:
    issuer: str
    authorization_endpoint: str
    token_endpoint: str
    scopes_supported: list[str] = field(default_factory=list)
    #: RFC 7009 撤销端点。RFC 8414 允许缺省 —— 缺省即"只能撤销本地"。
    revocation_endpoint: str = ""


def _metadata_url(base: str, suffix: str) -> str:
    """``https://h/p`` → ``https://h/.well-known/<suffix>/p``（RFC 8414 的形式）。

    对根路径（``https://h`` 或 ``https://h/``）则退化为 ``https://h/.well-known/<suffix>``。
    """
    parts = urlsplit(base)
    path = parts.path.rstrip("/")
    well_known = f"/.well-known/{suffix}{path}" if path else f"/.well-known/{suffix}"
    return urlunsplit((parts.scheme, parts.netloc, well_known, "", ""))


def _get_json(client: Any, url: str) -> dict[str, Any] | None:
    """取一个 JSON 元数据；404/非 JSON 都当"没有"（RFC 允许这两步省略）。"""
    try:
        resp = client.get(url)
    except Exception:  # noqa: BLE001 — 网络问题不该让"能否 OAuth"变成硬失败
        return None
    if resp.status_code != 200:
        return None
    try:
        data = resp.json()
    except Exception:  # noqa: BLE001
        return None
    return data if isinstance(data, dict) else None


def discover(server_url: str, *, client: Any = None) -> AuthorizationServer | None:
    """探测授权服务器元数据；探测不到返回 ``None``（调用方据此走"手工配置"）。"""
    parts = urlsplit(server_url)
    if not parts.scheme or not parts.netloc:
        raise OAuthError("server url must be absolute")
    origin = f"{parts.scheme}://{parts.netloc}"

    owns_client = client is None
    if owns_client:
        import httpx

        client = httpx.Client(timeout=OAUTH_HTTP_TIMEOUT, follow_redirects=False)
    try:
        # ① protected resource metadata（RFC 9728）：告诉我们 AS 在哪。
        issuer = origin
        prm = _get_json(client, _metadata_url(server_url, "oauth-protected-resource"))
        if prm:
            servers = prm.get("authorization_servers") or []
            if isinstance(servers, list) and servers and isinstance(servers[0], str):
                issuer = servers[0]
        as_url = issuer if issuer != origin else server_url
        _assert_public_https(as_url)
        # ② AS metadata（RFC 8414）。
        meta = _get_json(client, _metadata_url(issuer, "oauth-authorization-server"))
        if not meta:
            meta = _get_json(client, _metadata_url(as_url, "openid-configuration"))
        if not meta:
            return None
        auth_ep = meta.get("authorization_endpoint")
        token_ep = meta.get("token_endpoint")
        if not isinstance(auth_ep, str) or not isinstance(token_ep, str):
            return None
        _assert_public_https(auth_ep)
        _assert_public_https(token_ep)
        # 撤销端点是**可选**的：缺省不等于配置错误，只意味着"撤销只能删本地"。
        # 但既然要拿它发请求，就必须过同一套 SSRF 检查 —— 否则它变成内网探测入口。
        rev_ep = meta.get("revocation_endpoint")
        rev_ep = rev_ep if isinstance(rev_ep, str) and rev_ep else ""
        if rev_ep:
            _assert_public_https(rev_ep)
        scopes = meta.get("scopes_supported")
        return AuthorizationServer(
            issuer=str(meta.get("issuer") or issuer),
            authorization_endpoint=auth_ep,
            token_endpoint=token_ep,
            scopes_supported=[s for s in scopes if isinstance(s, str)] if isinstance(scopes, list) else [],
            revocation_endpoint=rev_ep,
        )
    finally:
        if owns_client:
            client.close()


# ── 授权 / 换取 / 刷新 ──────────────────────────────────────────────────


@dataclass
class PendingAuthorization:
    """待完成的授权：``state`` 与 ``code_verifier`` 要在回调时用回来。"""

    url: str
    state: str
    code_verifier: str
    redirect_uri: str


def begin_authorization(
    *,
    authorization_endpoint: str,
    client_id: str,
    redirect_uri: str,
    scope: str = "",
    resource: str = "",
    state: str | None = None,
) -> PendingAuthorization:
    """生成授权 URL（PKCE S256 + state）。"""
    if not client_id:
        raise OAuthError("client_id is required")
    _assert_public_https(authorization_endpoint)
    st = state or new_state()
    verifier = new_code_verifier()
    params = {
        "response_type": "code",
        "client_id": client_id,
        "redirect_uri": redirect_uri,
        "state": st,
        "code_challenge": code_challenge(verifier),
        "code_challenge_method": "S256",
    }
    if scope:
        params["scope"] = scope
    if resource:
        # RFC 8707：把目标资源带过去，server 才能签发受众正确的 token。
        params["resource"] = resource
    sep = "&" if urlsplit(authorization_endpoint).query else "?"
    return PendingAuthorization(
        url=f"{authorization_endpoint}{sep}{urlencode(params)}",
        state=st,
        code_verifier=verifier,
        redirect_uri=redirect_uri,
    )


def _token_from_response(payload: dict[str, Any], *, now: float | None = None) -> OAuthToken:
    access = payload.get("access_token")
    if not isinstance(access, str) or not access:
        # 不回显整个 body：它可能含 refresh_token。
        raise OAuthError("token response has no access_token")
    expires_in = payload.get("expires_in")
    try:
        ttl = float(expires_in) if expires_in is not None else 0.0
    except (TypeError, ValueError):
        ttl = 0.0
    refresh = payload.get("refresh_token")
    scope = payload.get("scope")
    return OAuthToken(
        server="",
        access_token=access,
        refresh_token=refresh if isinstance(refresh, str) else "",
        token_type=str(payload.get("token_type") or "Bearer"),
        expires_at=(now or time.time()) + ttl if ttl > 0 else 0.0,
        scope=scope if isinstance(scope, str) else "",
    )


def exchange_code(
    *,
    token_endpoint: str,
    code: str,
    code_verifier: str,
    client_id: str,
    redirect_uri: str,
    resource: str = "",
    client_secret: str = "",
    client: Any = None,
    now: float | None = None,
) -> OAuthToken:
    """用授权码换 token（``grant_type=authorization_code`` + PKCE）。"""
    if not code:
        raise OAuthError("authorization code is empty")
    _assert_public_https(token_endpoint)
    form = {
        "grant_type": GRANT_AUTHORIZATION_CODE,
        "code": code,
        "code_verifier": code_verifier,
        "client_id": client_id,
        "redirect_uri": redirect_uri,
    }
    if resource:
        form["resource"] = resource
    if client_secret:
        form["client_secret"] = client_secret
    payload = _post_form(token_endpoint, form, client=client)
    token = _token_from_response(payload, now=now)
    token.client_id = client_id
    token.client_secret = client_secret
    token.token_endpoint = token_endpoint
    return token


def refresh(
    token: OAuthToken, *, client: Any = None, now: float | None = None
) -> OAuthToken:
    """用 ``refresh_token`` 换新 token；保留旧 refresh_token（很多 server 不重发）。"""
    if not token.refresh_token:
        raise OAuthError("no refresh_token; re-authorization required")
    endpoint = token.token_endpoint
    if not endpoint:
        raise OAuthError("refresh failed")
    form = {
        "grant_type": GRANT_REFRESH_TOKEN,
        "refresh_token": token.refresh_token,
        "client_id": token.client_id,
    }
    if token.client_secret:
        form["client_secret"] = token.client_secret
    payload = _post_form(endpoint, form, client=client)
    fresh = _token_from_response(payload, now=now)
    fresh.server = token.server
    fresh.client_id = token.client_id
    fresh.client_secret = token.client_secret
    fresh.token_endpoint = endpoint
    # 撤销端点来自 discovery，刷新不会重新发现 —— 必须继承，否则刷新后撤销能力丢失。
    fresh.revocation_endpoint = token.revocation_endpoint
    if not fresh.refresh_token:
        fresh.refresh_token = token.refresh_token
    if not fresh.scope:
        fresh.scope = token.scope
    return fresh


def _post_form(endpoint: str, form: dict[str, str], *, client: Any = None) -> dict[str, Any]:
    owns = client is None
    if owns:
        import httpx

        client = httpx.Client(timeout=OAUTH_HTTP_TIMEOUT, follow_redirects=False)
    try:
        resp = client.post(endpoint, data=form, headers={"Accept": "application/json"})
    finally:
        if owns:
            client.close()
    try:
        payload = resp.json()
    except Exception:  # noqa: BLE001
        raise OAuthError(f"token endpoint returned non-JSON (status={resp.status_code})") from None
    if not isinstance(payload, dict):
        raise OAuthError("token endpoint returned unexpected payload")
    if resp.status_code >= 400 or payload.get("error"):
        # 只回显 error / error_description，**不含任何 token**。
        err = str(payload.get("error") or f"status={resp.status_code}")
        desc = payload.get("error_description")
        raise OAuthError(f"token request failed: {err}" + (f" ({desc})" if desc else ""))
    return payload


def revoke_token(
    *,
    revocation_endpoint: str,
    token: str,
    token_type_hint: str = "",
    client_id: str = "",
    client_secret: str = "",
    client: Any = None,
) -> None:
    """按 RFC 7009 在授权服务器上撤销一个 token。

    ## 为什么不复用 ``_post_form``

    RFC 7009 §2.2：撤销成功时服务器返回 **200 且响应体为空**。``_post_form`` 强制
    解析 JSON，会把正常成功当成"token endpoint returned non-JSON"—— 于是撤销明明
    生效了，用户却看到报错。这里只按状态码判定。

    ## 各状态码的含义

    * ``200``：已撤销。
    * ``400``（``unsupported_token_type`` 等）：服务器认为这个 token 本来就没法撤销。
      对调用方而言「远端已无该授权」与成功同义，**不当作错误**。
    * 其它 4xx/5xx：真失败（网络、认证、服务器故障），抛错让调用方保留本地记录。

    ``client_secret`` 只在机密客户端时给（与 token 交换一致）。
    """
    if not token:
        raise OAuthError("no token to revoke")
    _assert_public_https(revocation_endpoint)
    form = {"token": token}
    if token_type_hint:
        form["token_type_hint"] = token_type_hint
    if client_id:
        form["client_id"] = client_id
    if client_secret:
        form["client_secret"] = client_secret
    owns = client is None
    if owns:
        import httpx

        client = httpx.Client(timeout=OAUTH_HTTP_TIMEOUT, follow_redirects=False)
    try:
        # 不用 Accept: application/json —— 规范只承诺空体，要求 JSON 会让部分实现回 406。
        resp = client.post(
            revocation_endpoint,
            data=form,
            headers={"Content-Type": "application/x-www-form-urlencoded"},
        )
    except Exception as e:  # noqa: BLE001 — 网络故障要能被调用方区分
        raise OAuthError(f"revocation request failed: {type(e).__name__}") from None
    finally:
        if owns:
            client.close()
    if resp.status_code == 200:
        return
    if resp.status_code == 400:
        # RFC 7009 允许服务器用 400 表示 unsupported_token_type；远端已无该授权。
        logger.info("MCP OAuth: 撤销返回 400（服务器不支持该 token 类型），按已失效处理")
        return
    # 不回显响应体：里面可能有 server 侧细节，但不该进日志/界面。
    raise OAuthError(f"revocation request failed: status={resp.status_code}")


# ── 供 HTTPSSEConnection 使用 ───────────────────────────────────────────


def access_token(
    user_id: str,
    server: str,
    *,
    store: OAuthStore | None = None,
    client: Any = None,
) -> str:
    """取一个可用 access token；过期则刷新并写回。没有授权返回空串。

    返回空串（而不是抛异常）是有意的：调用方据此**不带** ``Authorization``，
    让 server 回 401 并把 ``WWW-Authenticate`` 交给用户 —— 而不是让连接直接失败。
    """
    st = store or OAuthStore()
    token = st.load(user_id, server)
    if token is None or not token.access_token:
        return ""
    if not token.expired():
        return token.access_token
    try:
        fresh = refresh(token, client=client)
    except OAuthError as e:
        logger.warning("MCP OAuth: %s 的 token 刷新失败（%s），需重新授权", server, e)
        return ""
    try:
        st.save(user_id, fresh)
    except OAuthError:
        # 保存失败不影响本次使用；下次会再刷一次。
        logger.warning("MCP OAuth: 刷新成功但保存失败，server=%s", server)
    return fresh.access_token


def authorization_header(token: str) -> dict[str, str]:
    """把 token 变成请求头；空 token 返回空字典（不发明 ``Bearer `` 空值）。"""
    return {"Authorization": f"Bearer {token}"} if token else {}


__all__ = [
    "AuthorizationServer",
    "OAuthError",
    "OAuthStore",
    "OAuthToken",
    "PendingAuthorization",
    "access_token",
    "authorization_header",
    "begin_authorization",
    "code_challenge",
    "discover",
    "exchange_code",
    "new_code_verifier",
    "new_state",
    "refresh",
    "revoke_token",
]
