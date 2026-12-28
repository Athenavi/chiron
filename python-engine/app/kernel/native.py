"""内核实现注册表与分派（S2）。

``native`` 内核包装现有 ``AgentRuntime.run`` 循环（行为不变）；``deepagents`` 等
可选内核在适配层完成后通过 :func:`register_kernel` 注册。未注册实现的内核在运行
时 fail-closed（:class:`KernelUnavailableError`），不会静默退回 native。

注意：``AgentRuntime.run`` 自身就是 native 循环本体，因此运行时对 native 不会
再回调 :class:`NativeKernel`（避免递归）；``NativeKernel`` 是给注册表与外部调用
方的统一内核对接口。
"""

from __future__ import annotations

from collections.abc import AsyncIterator, Callable
from typing import Any, Protocol

from app.kernel.host import KernelHost, RuntimeKernelHost

KERNEL_NATIVE = "native"


class KernelUnavailableError(RuntimeError):
    """组合声明了内核，但该内核在当前构建/部署没有可执行的适配器。"""

    def __init__(self, kernel_id: str) -> None:
        self.kernel_id = kernel_id
        super().__init__(f"kernel is not executable in this deployment: {kernel_id}")


class AgentKernel(Protocol):
    """可切换执行内核的统一接口。"""

    kernel_id: str

    def run(self, task: Any, host: KernelHost) -> AsyncIterator[Any]: ...


class NativeKernel:
    """native 内核：薄包装现有 ``AgentRuntime.run`` 循环，输出事件不变。"""

    kernel_id = KERNEL_NATIVE

    def __init__(self, runtime: Any) -> None:
        self._runtime = runtime

    async def run(self, task: Any, host: KernelHost | None = None) -> AsyncIterator[Any]:
        async for event in self._runtime.run(task):
            yield event


def _build_deepagents_kernel(runtime: Any) -> AgentKernel:
    from app.kernel.deepagents import DeepAgentsKernel

    return DeepAgentsKernel(runtime)


_KERNEL_FACTORIES: dict[str, Callable[[Any], AgentKernel]] = {
    KERNEL_NATIVE: NativeKernel,
    "deepagents": _build_deepagents_kernel,
}


def register_kernel(kernel_id: str, factory: Callable[[Any], AgentKernel]) -> None:
    """注册内核实现工厂（S2.3 deepagents 适配层使用；测试可注册假内核）。"""
    if not kernel_id:
        raise ValueError("kernel_id must not be empty")
    _KERNEL_FACTORIES[kernel_id] = factory


def unregister_kernel(kernel_id: str) -> None:
    """注销内核实现（native 不可注销）。"""
    if kernel_id == KERNEL_NATIVE:
        raise ValueError("native kernel cannot be unregistered")
    _KERNEL_FACTORIES.pop(kernel_id, None)


def registered_kernels() -> frozenset[str]:
    return frozenset(_KERNEL_FACTORIES)


def build_kernel(kernel_id: str, runtime: Any) -> AgentKernel | None:
    factory = _KERNEL_FACTORIES.get(kernel_id)
    return factory(runtime) if factory is not None else None


async def run_kernel(
        kernel_id: str, runtime: Any, task: Any, *, mode_cfg: Any = None
) -> AsyncIterator[Any]:
    """为非 native 内核构造 KernelHost 并运行；未注册实现抛 ``KernelUnavailableError``。"""
    kernel = build_kernel(kernel_id, runtime)
    if kernel is None:
        raise KernelUnavailableError(kernel_id)
    host = RuntimeKernelHost(runtime=runtime, task=task, mode_cfg=mode_cfg)
    async for event in kernel.run(task, host):
        yield event
