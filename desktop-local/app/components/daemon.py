"""组件管理守护进程（stdio JSON-RPC 行协议，**不占端口**）。

为什么是常驻 stdio 守护进程，而不是给 launcher 加 HTTP 端点：

* ``desktop-local`` 的 launcher 刻意没有端口（它打印一行就绪 JSON、靠 stdin EOF 存活）；
  在这里补一个 HTTP 面会引入第二套生命周期与鉴权面。
* 组件管理需要跨请求的进程表（同一批组件要能被多次 ``start``/``stop``/``status``
  看到，且监督线程要在请求之间继续运行）。一次性 CLI 子进程退出后进程表就丢了。
* Electron 主进程通过 stdin/stdout 的 JSON 行与这里通信（见
  ``frontend-vue/electron/component-control.cjs`` 的 ``createDaemonClient``），
  stdout 只允许出现协议响应；日志一律走 stderr 或组件日志文件。

协议（每行一个 JSON）：

请求  ``{"id": 1, "method": "list" | "status" | "install" | "start" | "stop" | "remove",
         "params": {"name": "<组件名>"}}``
响应  ``{"id": 1, "ok": true, "result": {...}}``
      ``{"id": 1, "ok": false, "error": {"code": "...", "message": "...",
         "retryable": false, "status": 409}}``

EOF 即退出：先停监督线程再停掉所有组件进程，避免留下孤儿。
"""

from __future__ import annotations

import argparse
import json
import sys
from collections.abc import Sequence
from pathlib import Path
from typing import Any, TextIO

from app.components import ComponentError, ComponentManager
from app.config import Settings

PROTOCOL_VERSION = 1
METHODS = ("list", "status", "install", "start", "stop", "remove")

#: ComponentManager 的异常 code → 控制面统一的稳定错误码。
#:
#: 两套命名各有历史（manager 的 code 带 ``component_`` 前缀，面向 API/测试；控制面
#: 的 code 更短，与前端/网关共享）。在这里做一次显式翻译，避免两边悄悄漂移。
ERROR_CODE_ALIASES: dict[str, str] = {
    "component_source_unconfigured": "source_unconfigured",
    "component_source_unavailable": "source_unavailable",
    "component_not_in_source": "not_in_source",
    "component_manifest_invalid": "manifest_invalid",
    "component_integrity_failed": "integrity_failed",
    "component_unsafe_path": "unsafe_entry",
    "component_not_installed": "not_installed",
    "component_running": "already_running",
    "component_start_failed": "start_timeout",
    "component_entry_unsupported": "unsupported_entry",
}


def _error_payload(exc: BaseException) -> dict[str, Any]:
    """把异常转成协议错误对象；未知异常不泄漏栈，只留类型与消息。"""
    if isinstance(exc, ComponentError):
        raw_code = str(getattr(exc, "code", "") or "component_error")
        payload: dict[str, Any] = {
            "code": ERROR_CODE_ALIASES.get(raw_code, raw_code),
            "message": str(exc) or raw_code,
            "retryable": bool(getattr(exc, "retryable", False)),
        }
        status = getattr(exc, "status", 0)
        if isinstance(status, int) and status >= 400:
            payload["status"] = status
        return payload
    return {
        "code": "internal_error",
        "message": f"{type(exc).__name__}: {exc}",
        "retryable": False,
        "status": 500,
    }


def _error_response(req_id: Any, code: str, message: str) -> dict[str, Any]:
    return {"id": req_id, "ok": False, "error": {"code": code, "message": message, "retryable": False}}


def handle_request(manager: ComponentManager, request: Any) -> dict[str, Any]:
    """处理一条请求并返回响应 dict（纯函数，测试无需启动子进程）。"""
    if not isinstance(request, dict):
        return _error_response(None, "invalid_request", "请求必须是 JSON 对象")
    req_id = request.get("id")
    method = str(request.get("method") or "")
    raw_params = request.get("params")
    params = raw_params if isinstance(raw_params, dict) else {}
    if method not in METHODS:
        return _error_response(req_id, "unknown_method", f"不支持的方法：{method or '(空)'}")
    try:
        if method == "list":
            result = {"source": manager.source_summary(), "components": manager.list()}
            return {"id": req_id, "ok": True, "result": result}
        name = str(params.get("name") or "")
        if not name:
            return _error_response(req_id, "invalid_request", f"{method} 需要 params.name")
        if method == "status":
            result = manager.status(name)
        elif method == "install":
            result = manager.install(name)
        elif method == "start":
            raw_env = params.get("env")
            if raw_env is not None:
                if not isinstance(raw_env, dict):
                    return _error_response(req_id, "invalid_config", "params.env 必须是对象")
                try:
                    manager.set_component_env(name, raw_env)
                except ComponentError as exc:
                    return _error_response(req_id, "invalid_config", str(exc))
            result = manager.start(name)
        elif method == "stop":
            result = manager.stop(name)
        else:  # remove
            result = manager.remove(name)
        return {"id": req_id, "ok": True, "result": result}
    except Exception as exc:  # noqa: BLE001 — 守护进程不能因单条请求异常退出
        return {"id": req_id, "ok": False, "error": _error_payload(exc)}


def serve(manager: ComponentManager, stdin: TextIO, stdout: TextIO) -> None:
    """按行读请求、写响应，直到 stdin EOF。"""
    for raw in stdin:
        line = raw.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            response = _error_response(None, "invalid_json", "请求不是合法 JSON")
        else:
            response = handle_request(manager, request)
        stdout.write(json.dumps(response, ensure_ascii=False) + "\n")
        stdout.flush()


def _parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="chiron-component-daemon",
        description="desktop-local 组件管理守护进程（stdio JSON 行协议，无端口）",
    )
    parser.add_argument("--data-dir", default=None, help="数据目录（默认使用 Settings 的平台默认值）")
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = _parse_args(argv)
    overrides: dict[str, Any] = {}
    if args.data_dir:
        overrides["data_dir"] = Path(args.data_dir)
    settings = Settings(**overrides)
    manager = ComponentManager(settings)
    # 监督线程负责已启动组件崩溃后的有限重启（退避/预算与 Electron supervisor 同口径）。
    manager.start_supervisor()
    try:
        serve(manager, sys.stdin, sys.stdout)
    except KeyboardInterrupt:
        pass
    finally:
        # 与启动相反：先拆监督（否则 stop 时会被当成崩溃再拉起来），再停组件。
        manager.stop_supervisor()
        manager.stop_all()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
