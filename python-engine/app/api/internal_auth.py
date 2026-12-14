"""引擎内部端点的网关凭据校验。

从 ``app/api/isolation.py`` 抽出来：旧的四挡 isolation 路由要移除，但检查点、
依赖管理、内部 Git、子 Agent 等端点一直复用同一个校验函数。把它放在独立叶子
模块，删除旧路由时不会连带破坏这些端点。
"""

from __future__ import annotations

import hmac

from fastapi import HTTPException, Request

from app.config import settings


def verify_gateway_key(request: Request) -> None:
    """校验调用方凭据。两条合法路径，缺一不可拒绝。

    * ``X-API-Key``：直连引擎（运维脚本）；
    * ``X-Internal-Token``：网关代理的主路径。

    两者都未配置时返回 503：这些端点能改安全边界，宁可不可用也不可放开。
    """
    internal = settings.internal_token
    provided_internal = request.headers.get("X-Internal-Token", "")
    if internal and provided_internal and hmac.compare_digest(provided_internal, internal):
        return

    gateway_key = settings.llm_gateway_key
    provided_key = request.headers.get("X-API-Key", "")
    if gateway_key and provided_key and hmac.compare_digest(provided_key, gateway_key):
        return

    if not internal and not gateway_key:
        raise HTTPException(
            status_code=503,
            detail="neither INTERNAL_TOKEN nor LLM_GATEWAY_KEY configured",
        )
    raise HTTPException(status_code=401, detail="invalid gateway credentials")


#: 兼容旧导入名。
_verify_gateway_key = verify_gateway_key
