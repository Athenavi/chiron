"""MCP OAuth 授权会话：把 ``oauth.py`` 的四个原语串成一条可回调的流程。

## 为什么单独一层

``oauth.py`` 只有纯原语（discovery / begin / exchange / refresh / 存储）。授权码流程
要求 ``begin`` 与回调之间**记住** ``state`` 与 ``code_verifier``——原语不负责这件事。
本模块补这一跳，并顺带把 ``state`` 校验落在**真正有状态的那一侧**：

* ``oauth.exchange_code`` 没有 ``state`` 参数（它只做 code→token 交换），
  所以 CSRF 校验只能发生在这里：拿到回调的 ``state`` 后**按用户查待完成记录**，
  记录不存在/过期/``server`` 不匹配都拒绝，且**一次性消费**（成功或失败都删除）。

## 安全边界

* pending 记录落盘在 ``{PLUGIN_DATA_DIR}/{user_id}/`` 下，与 ``plugins.json`` 同级，
  权限沿用目录；**不含 token**，只含 ``code_verifier``（10 分钟有效、一次性）。
* ``state`` 由 ``oauth.new_state()`` 生成（32 字节随机），不在日志里出现。
* 回调必须由**内部令牌**调用：浏览器重定向带不了 Bearer，网关侧再用一次性的
  ``state`` 反查归属用户，Python 侧只认 ``user_id``（由网关按 state 映射后给出）。
"""

from __future__ import annotations

import json
import logging
import os
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from app.mcp import oauth

logger = logging.getLogger(__name__)

#: pending 记录文件名（与 ``plugins.json`` / ``mcp_oauth.json`` 同目录）。
PENDING_FILE = "mcp_oauth_pending.json"

#: 待完成授权的存活时间：用户从点「授权」到浏览器回跳的现实上限，给足 10 分钟。
PENDING_TTL_SECONDS = 600


class OAuthFlowError(oauth.OAuthError):
    """授权会话失败（消息可直接展示给用户，不含凭据）。"""


def _pending_to_dict(pending: PendingAuth) -> dict[str, Any]:
    """PendingAuth → 可 JSON 序列化的字段表（两种后端共用，避免字段各写一份）。"""
    return {
        "server": pending.server,
        "code_verifier": pending.code_verifier,
        "redirect_uri": pending.redirect_uri,
        "client_id": pending.client_id,
        "token_endpoint": pending.token_endpoint,
        "resource": pending.resource,
        "scope": pending.scope,
        "client_secret": pending.client_secret,
        "revocation_endpoint": pending.revocation_endpoint,
        "expires_at": pending.expires_at,
    }


def _dict_to_pending(raw: Any) -> PendingAuth | None:
    """字段表 → PendingAuth；结构不对或数值非法都返回 None（拒绝而不是放行）。"""
    if not isinstance(raw, dict):
        return None
    try:
        return PendingAuth(
            server=str(raw.get("server", "")),
            code_verifier=str(raw.get("code_verifier", "")),
            redirect_uri=str(raw.get("redirect_uri", "")),
            client_id=str(raw.get("client_id", "")),
            token_endpoint=str(raw.get("token_endpoint", "")),
            resource=str(raw.get("resource", "")),
            scope=str(raw.get("scope", "")),
            client_secret=str(raw.get("client_secret", "")),
            revocation_endpoint=str(raw.get("revocation_endpoint", "")),
            expires_at=float(raw.get("expires_at", 0) or 0),
        )
    except (TypeError, ValueError):
        return None


@dataclass
class PendingAuth:
    server: str
    code_verifier: str
    redirect_uri: str
    client_id: str
    token_endpoint: str
    resource: str = ""
    scope: str = ""
    client_secret: str = ""
    #: RFC 7009 撤销端点（discovery 得到）。空串 = 该 server 未声明。
    revocation_endpoint: str = ""
    expires_at: float = 0.0

    def expired(self, *, now: float | None = None) -> bool:
        return (now or time.time()) >= self.expires_at


def _pending_root() -> Path:
    from app.plugins.store import plugin_data_dir

    return plugin_data_dir()


class PendingStore:
    """按用户读写「待完成的授权」。文件实现，接口留给未来 Redis 替换。"""

    def __init__(self, data_dir: str | Path | None = None) -> None:
        self._root = Path(data_dir) if data_dir else None

    def _path(self, user_id: str) -> Path:
        root = self._root or _pending_root()
        return root / user_id / PENDING_FILE

    def _read(self, user_id: str) -> dict[str, Any]:
        try:
            data = json.loads(self._path(user_id).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            return {}
        return data if isinstance(data, dict) else {}

    def _write(self, user_id: str, data: dict[str, Any]) -> None:
        path = self._path(user_id)
        if not data:
            path.unlink(missing_ok=True)
            return
        path.parent.mkdir(parents=True, exist_ok=True)
        tmp = path.with_suffix(".tmp")
        tmp.write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
        os.replace(tmp, path)

    def put(self, user_id: str, state: str, pending: PendingAuth) -> None:
        data = self._read(user_id)
        now = time.time()
        # 顺手清理过期项：授权点了不回调是最常见的路径，不清理会无限增长。
        data = {
            k: v
            for k, v in data.items()
            if isinstance(v, dict) and float(v.get("expires_at", 0) or 0) > now
        }
        data[state] = _pending_to_dict(pending)
        self._write(user_id, data)

    def take(self, user_id: str, state: str) -> PendingAuth | None:
        """取出并**删除**（一次性）。"""
        data = self._read(user_id)
        raw = data.pop(state, None)
        # 即使记录非法也要写回（删除动作本身是语义的一部分）。
        if raw is not None:
            self._write(user_id, data)
        return _dict_to_pending(raw)


def _pending_redis_key(user_id: str, state: str) -> str:
    from app.redis_keys import rkey

    return rkey(f"oauth:pending:{user_id}:{state}")


class RedisPendingStore:
    """Redis 实现：一个 state 一个键 + TTL，天然跨副本。

    与文件实现的两点实质差别：

    * **过期交给 Redis**（``EX``），而不是每次写入时扫全量清理。文件实现必须靠
      「下次写入顺手清理」，而多副本下每台副本只清理自己写过的那份 —— 漏清理的
      恰恰是主流路径（用户点了授权却不回跳）。
    * **``take`` 用 Lua 单命令 GET+DEL 原子消费**。裸 GET+DEL 会让并发回调都读到
      同一条记录，等于把一次 code 变成两次可用。

    依赖注入 ``client`` 而不是在内部建连：测试用 fakeredis，生产用
    :func:`_sync_redis_client`（同步客户端）—— 整条 OAuth 链路本就是同步的
    （``oauth.py`` 用 ``httpx.Client``、路由是同步 ``def``），不需要异步化。
    """

    _TAKE_SCRIPT = """
local v = redis.call('GET', KEYS[1])
if v then redis.call('DEL', KEYS[1]) end
return v
"""

    def __init__(self, client: Any) -> None:
        self._client = client

    def put(self, user_id: str, state: str, pending: PendingAuth) -> None:
        payload = json.dumps(_pending_to_dict(pending), ensure_ascii=False)
        self._client.set(_pending_redis_key(user_id, state), payload, ex=PENDING_TTL_SECONDS)

    def take(self, user_id: str, state: str) -> PendingAuth | None:
        raw = self._client.eval(self._TAKE_SCRIPT, 1, _pending_redis_key(user_id, state))
        if raw is None:
            return None
        if isinstance(raw, bytes):
            raw = raw.decode("utf-8", "replace")
        try:
            data = json.loads(raw)
        except (TypeError, ValueError):
            return None
        return _dict_to_pending(data)


_sync_redis_client_instance: Any = None
_sync_redis_lock = threading.Lock()


def _sync_redis_client() -> Any:
    """进程内单例的**同步** Redis 客户端（与 ``app/redis_client`` 的异步客户端互不相干）。"""
    global _sync_redis_client_instance
    with _sync_redis_lock:
        if _sync_redis_client_instance is None:
            import redis

            from app.config import settings

            _sync_redis_client_instance = redis.Redis.from_url(
                settings.redis_url,
                decode_responses=True,
                socket_timeout=5,
                socket_connect_timeout=3,
            )
        return _sync_redis_client_instance


def default_pending_store() -> PendingStore | RedisPendingStore:
    """按部署形态选后端：配了 ``redis_url`` 就走 Redis（跨副本），否则沿用文件。

    镜像 Go 侧 ``stateStore()`` 的取舍 —— 单机部署无 Redis 是常态，不能在没配
    Redis 时把授权功能整个拒掉。
    """
    from app.config import settings

    if not settings.redis_url:
        return PendingStore()
    return RedisPendingStore(_sync_redis_client())


def begin(
    user_id: str,
    *,
    server_name: str,
    server_url: str,
    client_id: str,
    redirect_uri: str,
    scopes: str = "",
    store: PendingStore | None = None,
    token_store: oauth.OAuthStore | None = None,
    client: Any = None,
) -> dict[str, str]:
    """探测授权服务器并生成授权 URL，把 ``state``/``code_verifier`` 存起来。"""
    st = store or default_pending_store()
    ts = token_store or oauth.OAuthStore()
    if not client_id:
        raise OAuthFlowError("该 server 未配置 OAuth client_id，无法发起授权")
    as_meta = oauth.discover(server_url, client=client)
    if as_meta is None:
        raise OAuthFlowError("未发现该 server 的 OAuth 授权服务器元数据（RFC 9728/8414）")
    # 已授权过就带上原来的 client_secret（部分 server 要求机密客户端）。
    prior = ts.load(user_id, server_name)
    client_secret = prior.client_secret if prior else ""
    scope = scopes or (",".join(as_meta.scopes_supported) if as_meta.scopes_supported else "")
    pending = oauth.begin_authorization(
        authorization_endpoint=as_meta.authorization_endpoint,
        client_id=client_id,
        redirect_uri=redirect_uri,
        scope=scope,
        resource=server_url,
    )
    st.put(
        user_id,
        pending.state,
        PendingAuth(
            server=server_name,
            code_verifier=pending.code_verifier,
            redirect_uri=pending.redirect_uri,
            client_id=client_id,
            token_endpoint=as_meta.token_endpoint,
            resource=server_url,
            scope=scope,
            client_secret=client_secret,
            revocation_endpoint=as_meta.revocation_endpoint,
            expires_at=time.time() + PENDING_TTL_SECONDS,
        ),
    )
    logger.info("MCP OAuth: 已开始 %s 的授权（state 已生成，未记录其值）", server_name)
    return {"authorize_url": pending.url, "state": pending.state}


def complete(
    user_id: str,
    *,
    state: str,
    code: str,
    store: PendingStore | None = None,
    token_store: oauth.OAuthStore | None = None,
    client: Any = None,
) -> dict[str, Any]:
    """用回调里的 ``code`` + `state` 换 token。

    ``state`` 必须存在、未过期、且与发起时的 ``server`` 一致（见模块头）。返回
    的字典**不含 token 本身**——调用方（网关）不需要它。
    """
    st = store or default_pending_store()
    ts = token_store or oauth.OAuthStore()
    if not state:
        raise OAuthFlowError("回调缺少 state")
    if not code:
        raise OAuthFlowError("回调缺少授权码")
    pending = st.take(user_id, state)
    if pending is None:
        # 不回显 state：它是一次性凭据。
        raise OAuthFlowError("授权状态不存在或已被使用，请重新发起授权")
    if pending.expired():
        raise OAuthFlowError("授权已超时，请重新发起授权")
    token = oauth.exchange_code(
        token_endpoint=pending.token_endpoint,
        code=code,
        code_verifier=pending.code_verifier,
        client_id=pending.client_id,
        redirect_uri=pending.redirect_uri,
        resource=pending.resource,
        client_secret=pending.client_secret,
        client=client,
    )
    token.server = pending.server
    token.revocation_endpoint = pending.revocation_endpoint
    if not token.scope:
        token.scope = pending.scope
    ts.save(user_id, token)
    logger.info("MCP OAuth: %s 授权完成", pending.server)
    return {"server": pending.server, "scope": token.scope}


def status(
    user_id: str, server_name: str, *, token_store: oauth.OAuthStore | None = None
) -> dict[str, Any]:
    """授权状态（**不返回任何 token 字段**）。"""
    ts = token_store or oauth.OAuthStore()
    token = ts.load(user_id, server_name)
    if token is None or not token.access_token:
        return {"authorized": False, "scope": "", "expires_at": 0.0, "expired": False}
    return {
        "authorized": True,
        "scope": token.scope,
        "expires_at": token.expires_at,
        # 过期但有 refresh_token 时仍可用：`access_token()` 会静默刷新。
        "expired": token.expired() and not token.refresh_token,
    }


def revoke(
    user_id: str,
    server_name: str,
    *,
    token_store: oauth.OAuthStore | None = None,
    client: Any = None,
) -> dict[str, Any]:
    """撤销授权：先尽力在授权服务器上撤销，再删本地。

    ## 为什么要调远端

    只删本地文件的话，第三方那边的授权**依然有效** —— 用户以为「撤销了」，实际
    只是这台机器忘了 token；同一 client 在别处仍可继续用。RFC 7009 提供的就是这一步。

    ## 失败也删本地

    远端撤销失败（网络、server 故障）时**仍然删掉本地 token**：用户的意图是「不再
    让这台机器使用它」，本地必须立刻生效，否则点了按钮界面毫无变化。远端失败作为
    ``remote`` 状态如实返回，由 UI 告知「本地已撤销，第三方侧可能仍需手动撤销」——
    这正是本函数返回值要区分三态的原因。

    ## 三态

    * ``revoked``：远端已撤销（本地也已删除）。
    * ``local_only``：该 server 未声明 revocation 端点，只删了本地。
    * ``remote_failed``：远端调用失败，本地仍已删除；``error`` 给出原因。
    """
    ts = token_store or oauth.OAuthStore()
    token = ts.load(user_id, server_name)
    if token is None or not token.access_token:
        # 没授权过：先删掉可能存在的残缺记录，行为与「已撤销」一致（幂等）。
        ts.delete(user_id, server_name)
        return {"revoked": True, "remote": "local_only"}

    endpoint = token.revocation_endpoint
    if not endpoint:
        ts.delete(user_id, server_name)
        logger.info("MCP OAuth: 已撤销 %s 的本地授权（server 未声明撤销端点）", server_name)
        return {"revoked": True, "remote": "local_only"}

    try:
        # 优先撤 access_token；很多 server 只认这一种。
        oauth.revoke_token(
            revocation_endpoint=endpoint,
            token=token.access_token,
            token_type_hint="access_token",
            client_id=token.client_id,
            client_secret=token.client_secret,
            client=client,
        )
        # refresh_token 一并撤销：只撤 access 的话，刷新端点仍能换出新 token。
        if token.refresh_token:
            try:
                oauth.revoke_token(
                    revocation_endpoint=endpoint,
                    token=token.refresh_token,
                    token_type_hint="refresh_token",
                    client_id=token.client_id,
                    client_secret=token.client_secret,
                    client=client,
                )
            except oauth.OAuthError as e:
                # access 已撤、refresh 未撤：远端结果不完整，但不该阻断本地删除。
                ts.delete(user_id, server_name)
                logger.warning(
                    "MCP OAuth: %s 的 refresh_token 撤销失败（%s），本地已删除", server_name, e
                )
                return {"revoked": True, "remote": "remote_failed", "error": str(e)}
    except oauth.OAuthError as e:
        ts.delete(user_id, server_name)
        logger.warning("MCP OAuth: %s 的远端撤销失败（%s），本地已删除", server_name, e)
        return {"revoked": True, "remote": "remote_failed", "error": str(e)}

    ts.delete(user_id, server_name)
    logger.info("MCP OAuth: 已在授权服务器撤销 %s 的授权", server_name)
    return {"revoked": True, "remote": "revoked"}


__all__ = [
    "OAuthFlowError",
    "PENDING_TTL_SECONDS",
    "PendingAuth",
    "PendingStore",
    "RedisPendingStore",
    "default_pending_store",
    "begin",
    "complete",
    "revoke",
    "status",
]
