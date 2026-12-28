"""执行内核（S2）：组合 ``kernel`` 字段的实现层。

- :class:`KernelHost` —— 内核访问 Chiron 模型网关、工具执行链与会话身份的唯一门面；
- :class:`NativeKernel` —— 包装现有 ``AgentRuntime.run`` 循环（行为不变）；
- :func:`build_kernel` / :func:`run_kernel` —— 按组合解析出的内核 id 分派已注册实现。

内核实现不得直接访问 ``gateway`` / 工具注册表 / 会话存储；只经 ``KernelHost``。
"""

from app.kernel.host import (
    KernelApprovalRequiredError,
    KernelHost,
    KernelHostError,
    KernelToolCall,
    KernelToolResult,
    RuntimeKernelHost,
)
from app.kernel.native import (
    AgentKernel,
    KernelUnavailableError,
    NativeKernel,
    build_kernel,
    register_kernel,
    registered_kernels,
    run_kernel,
    unregister_kernel,
)

__all__ = [
    "AgentKernel",
    "KernelApprovalRequiredError",
    "KernelHost",
    "KernelHostError",
    "KernelToolCall",
    "KernelToolResult",
    "KernelUnavailableError",
    "NativeKernel",
    "RuntimeKernelHost",
    "build_kernel",
    "register_kernel",
    "registered_kernels",
    "run_kernel",
    "unregister_kernel",
]
