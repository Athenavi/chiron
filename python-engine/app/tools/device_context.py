"""按本次运行的 ``project_locator`` 绑定桌面设备能力（浏览器 / cua-driver）。

远程模式下 ``browser_*`` 与 ``cua-driver_*`` 只能在用户桌面上执行（见
``docs/desktop-local/contracts.md`` §1.1 第 7 条）。绑定的输入是 Go 网关注入的
``context.project_locator``；所有会执行工具的入口（SSE 主循环、统一链路
``submit_task`` / SubAgent、TaskRouter 子任务）都必须调用同一个函数 —— 漏掉
任何一个，那条链路上的 client 项目就会悄悄落到服务端自己的 Playwright /
本机 cua-driver 上。
"""

from __future__ import annotations

import logging
import os
from typing import Any

logger = logging.getLogger(__name__)

_LOCATOR_KEYS = ("id", "provider", "device_id", "root", "root_key")


def desktop_local_allowed() -> bool:
    """本进程是否与用户桌面同机（Electron local-stack 注入 ``CHIRON_DESKTOP_LOCAL=1``）。

    只有这种形态允许直接拉起本机浏览器 / ``cua-driver``。远程/服务端引擎里两者都
    必须经设备桥在用户桌面上执行（``docs/desktop-local/contracts.md`` §1.1 第 7 条）；
    默认关闭（fail-closed）。
    """
    raw = (os.getenv("CHIRON_DESKTOP_LOCAL") or "").strip().lower()
    return raw in {"1", "true", "yes", "on"}


def project_locator_of(workbench_context: Any) -> dict[str, str]:
    """读 ``context.project_locator``，只收非空字符串（形状不对返回空 dict）。"""
    if not isinstance(workbench_context, dict):
        return {}
    raw = workbench_context.get("project_locator")
    if not isinstance(raw, dict):
        return {}
    out: dict[str, str] = {}
    for key in _LOCATOR_KEYS:
        value = raw.get(key)
        if isinstance(value, str) and value.strip():
            out[key] = value.strip()
    return out


async def apply_device_binding(locator: dict[str, str] | None) -> dict[str, str]:
    """按 locator 设置本次运行的浏览器归属并同步桌面端 cua-driver 工具清单。

    不抛出：浏览器归属设置失败会在工具调用点由 ``browser._mgr()`` fail-closed；
    cua 发现失败只记日志（注册表里没有设备代理工具，模型无法在服务端调用它）。
    """
    loc = locator if isinstance(locator, dict) else {}
    project_id = str(loc.get("id") or "").strip()
    provider = str(loc.get("provider") or "").strip()
    try:
        from app.tools.browser import set_device_project

        set_device_project(project_id, provider)
    except Exception:  # noqa: BLE001 — 绑定失败不该阻断整场 run
        logger.debug("set_device_project failed", exc_info=True)
    try:
        from app.tools.cua_device import ensure_device_cua_tools

        await ensure_device_cua_tools(loc)
    except Exception:  # noqa: BLE001 — 设备发现失败不阻断整场 run
        logger.debug("ensure_device_cua_tools failed", exc_info=True)
    return loc
