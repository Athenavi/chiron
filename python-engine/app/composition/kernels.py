"""执行内核注册表与部署可用性探测（S2）。

「允许声明」与「当前部署可用」是两件事：``schema.KNOWN_KERNELS`` 只决定声明是否被
识别，真正能否被目录/切换/准入接受由本模块的 ``available_kernels()`` 决定。

可用性判定顺序（fail-closed）：

1. 内核适配器已在本进程注册/就绪（``EXECUTABLE_KERNELS``）；
2. 部署探测通过（依赖已安装、版本固定且能力契约满足）。

任何一项不满足，内核就不出现在可用集合里，解析器会在目录/切换/准入处输出
``capability_unsupported``，不会静默退回别的内核。``deepagents`` 适配器尚未随
S2.1 落地时，它不在 ``EXECUTABLE_KERNELS`` 中——即使本机装了依赖也不可选。
"""

from __future__ import annotations

import importlib
import importlib.metadata
from dataclasses import dataclass
from typing import Any

KERNEL_NATIVE = "native"
KERNEL_DEEPAGENTS = "deepagents"

#: deepagents 部署级可选依赖固定版本（升级必须同步适配层与探测契约）。
DEEPAGENTS_PINNED_VERSION = "0.7.53"

#: 需要探测的 deepagents 能力契约：入口、后端协议、待替换/收口的中间件。
_DEEPAGENTS_CAPABILITIES: tuple[tuple[str, str], ...] = (
    ("deepagents", "create_deep_agent"),
    ("deepagents.backends.protocol", "BackendProtocol"),
    ("deepagents.middleware.filesystem", "FilesystemMiddleware"),
    ("deepagents.middleware.subagents", "SubAgentMiddleware"),
)

#: 当前已就绪的内核适配器：native 与 deepagents（S2.3 适配层已完成）。
#: deepagents 还必须同时通过依赖/版本/能力探测才进入 available_kernels()。
EXECUTABLE_KERNELS: frozenset[str] = frozenset({KERNEL_NATIVE, KERNEL_DEEPAGENTS})


@dataclass(frozen=True)
class KernelProbe:
    """一个内核的探测结果；``reason`` 只用于日志/诊断，不直接暴露给客户端。"""

    id: str
    available: bool
    reason: str = ""


_PROBE_CACHE: dict[str, KernelProbe] = {}


def reset_kernel_probe_cache() -> None:
    """清空探测缓存（部署配置变化或单测替换探测输入时使用）。"""
    _PROBE_CACHE.clear()


def _package_version(name: str) -> str:
    return importlib.metadata.version(name)


def _import_module(name: str) -> Any:
    return importlib.import_module(name)


def _probe_deepagents() -> KernelProbe:
    try:
        version = _package_version("deepagents")
    except importlib.metadata.PackageNotFoundError:
        return KernelProbe(KERNEL_DEEPAGENTS, False, "deepagents is not installed")
    except Exception as exc:  # noqa: BLE001 — 探测失败一律按不可用处理
        return KernelProbe(KERNEL_DEEPAGENTS, False, f"deepagents version probe failed: {exc}")
    if version != DEEPAGENTS_PINNED_VERSION:
        return KernelProbe(
            KERNEL_DEEPAGENTS,
            False,
            f"deepagents version {version} is not pinned {DEEPAGENTS_PINNED_VERSION}",
        )
    for module_name, symbol in _DEEPAGENTS_CAPABILITIES:
        try:
            module = _import_module(module_name)
        except Exception as exc:  # noqa: BLE001 — 依赖缺失/损坏按不可用处理
            return KernelProbe(KERNEL_DEEPAGENTS, False, f"cannot import {module_name}: {exc}")
        if not hasattr(module, symbol):
            return KernelProbe(
                KERNEL_DEEPAGENTS, False, f"{module_name} is missing {symbol}"
            )
    return KernelProbe(KERNEL_DEEPAGENTS, True, "")


def probe_kernel(kernel_id: str) -> KernelProbe:
    """探测单个内核（结果缓存）；未知内核返回不可用，不抛异常。"""
    cached = _PROBE_CACHE.get(kernel_id)
    if cached is not None:
        return cached
    if kernel_id == KERNEL_NATIVE:
        result = KernelProbe(KERNEL_NATIVE, True, "")
    elif kernel_id == KERNEL_DEEPAGENTS:
        result = _probe_deepagents()
    else:
        result = KernelProbe(kernel_id, False, f"unknown kernel: {kernel_id}")
    _PROBE_CACHE[kernel_id] = result
    return result


def available_kernels() -> frozenset[str]:
    """当前部署可选内核 = 已就绪适配器 ∩ 探测通过（fail-closed）。"""
    return frozenset(
        kernel_id for kernel_id in EXECUTABLE_KERNELS if probe_kernel(kernel_id).available
    )
