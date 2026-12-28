"""S2.2：KernelHost 契约、native 内核包装与按组合内核分派。"""

from __future__ import annotations

import asyncio
import json
from types import SimpleNamespace
from typing import Any

import pytest

from app.kernel import (
    KernelApprovalRequiredError,
    KernelHostError,
    KernelToolCall,
    KernelUnavailableError,
    NativeKernel,
    RuntimeKernelHost,
    build_kernel,
    register_kernel,
    registered_kernels,
    run_kernel,
    unregister_kernel,
)
from app.kernel.host import KernelToolResult


def _task(**overrides: Any) -> SimpleNamespace:
    values: dict[str, Any] = {
        "id": "t1",
        "session_id": "s1",
        "user_id": "u1",
        "tenant_id": 7,
        "llm_config": {},
    }
    values.update(overrides)
    return SimpleNamespace(**values)


class _StubRuntime:
    def __init__(
            self,
            *,
            events: list[str] | None = None,
            result: Any = None,
            approval: Any = None,
    ) -> None:
        self._events = events or []
        self._result = result if result is not None else {"content": "ok"}
        self._approval = approval
        self._gateway: Any = None
        self.tool_calls: list[tuple[dict[str, Any], Any, bool]] = []

    async def run(self, task: Any):
        for event in self._events:
            yield event

    async def _guarded_execute_tool(
            self, tool_call: dict[str, Any], task: Any, *, allow_approval: bool = True
    ) -> tuple[Any, Any]:
        self.tool_calls.append((tool_call, task, allow_approval))
        return self._result, self._approval


def _collect(iterator: Any) -> list[Any]:
    async def _run() -> list[Any]:
        return [event async for event in iterator]

    return asyncio.run(_run())


class TestNativeKernel:
    def test_wraps_runtime_run_without_changes(self):
        runtime = _StubRuntime(events=["a", "b"])
        kernel = build_kernel("native", runtime)
        assert isinstance(kernel, NativeKernel)
        assert kernel.kernel_id == "native"
        assert _collect(kernel.run(_task(), None)) == ["a", "b"]

    def test_unknown_kernel_not_built(self):
        assert build_kernel("ghost-kernel", _StubRuntime()) is None
        kernel = build_kernel("deepagents", _StubRuntime())
        assert kernel is not None and kernel.kernel_id == "deepagents"

    def test_native_cannot_be_unregistered(self):
        with pytest.raises(ValueError):
            unregister_kernel("native")


class TestKernelDispatch:
    def test_unregistered_kernel_is_unavailable(self):
        with pytest.raises(KernelUnavailableError) as exc:
            _collect(run_kernel("ghost-kernel", _StubRuntime(), _task()))
        assert exc.value.kernel_id == "ghost-kernel"

    def test_registered_kernel_receives_host_with_task_identity(self):
        seen: dict[str, Any] = {}

        class _FakeKernel:
            kernel_id = "fake-kernel"

            def __init__(self, runtime: Any) -> None:
                self.runtime = runtime

            async def run(self, task: Any, host: Any):
                seen["host"] = host
                seen["task"] = task
                yield "ev-1"
                yield "ev-2"

        register_kernel("fake-kernel", _FakeKernel)
        try:
            assert "fake-kernel" in registered_kernels()
            task = _task()
            assert _collect(run_kernel("fake-kernel", _StubRuntime(), task)) == ["ev-1", "ev-2"]
            host = seen["host"]
            assert isinstance(host, RuntimeKernelHost)
            assert seen["task"] is task
            assert (host.session_id, host.user_id, host.tenant_id) == ("s1", "u1", 7)
        finally:
            unregister_kernel("fake-kernel")
        assert "fake-kernel" not in registered_kernels()


class TestRuntimeKernelHost:
    def test_execute_tools_uses_guarded_tool_chain(self):
        runtime = _StubRuntime(result={"content": "hello"})
        task = _task()
        host = RuntimeKernelHost(runtime=runtime, task=task)
        results = asyncio.run(
            host.execute_tools(
                [KernelToolCall(id="c1", name="read_file", arguments={"path": "a.txt"})]
            )
        )
        assert len(results) == 1
        assert isinstance(results[0], KernelToolResult)
        assert (results[0].id, results[0].name, results[0].is_error) == (
            "c1",
            "read_file",
            False,
        )
        assert "hello" in results[0].content
        tool_call, passed_task, allow = runtime.tool_calls[0]
        assert passed_task is task
        assert allow is True
        assert tool_call["name"] == "read_file"
        assert tool_call["id"] == "c1"
        assert json.loads(tool_call["arguments"]) == {"path": "a.txt"}

    def test_execute_tools_marks_error_results(self):
        runtime = _StubRuntime(result={"error": "boom"})
        host = RuntimeKernelHost(runtime=runtime, task=_task())
        results = asyncio.run(
            host.execute_tools([KernelToolCall(id="c2", name="write_file", arguments={})])
        )
        assert results[0].is_error is True
        assert "boom" in results[0].content

    def test_execute_tools_raises_on_approval_required(self):
        approval_event = object()
        runtime = _StubRuntime(result=None, approval=approval_event)
        host = RuntimeKernelHost(runtime=runtime, task=_task())
        with pytest.raises(KernelApprovalRequiredError) as exc:
            asyncio.run(
                host.execute_tools([KernelToolCall(id="c3", name="delete_file", arguments={})])
            )
        assert exc.value.event is approval_event

    def test_call_model_streams_from_gateway_with_task_config(self):
        class _Gateway:
            def __init__(self) -> None:
                self.kwargs: dict[str, Any] | None = None

            async def chat_stream(self, **kwargs: Any):
                self.kwargs = kwargs
                yield "chunk-1"
                yield "chunk-2"

        gateway = _Gateway()
        runtime = _StubRuntime()
        runtime._gateway = gateway
        task = _task(
            llm_config={
                "model": "m1",
                "provider": "p1",
                "temperature": 0.2,
                "max_tokens": 123,
            }
        )
        host = RuntimeKernelHost(runtime=runtime, task=task)
        chunks = _collect(host.call_model([{"role": "user", "content": "hi"}]))
        assert chunks == ["chunk-1", "chunk-2"]
        assert gateway.kwargs is not None
        assert gateway.kwargs["model"] == "m1"
        assert gateway.kwargs["provider_hint"] == "p1"
        assert gateway.kwargs["tenant_id"] == 7
        assert gateway.kwargs["max_tokens"] == 123
        assert gateway.kwargs["temperature"] == 0.2
        assert gateway.kwargs["tools"] is None
        assert gateway.kwargs["messages"]

    def test_call_model_without_gateway_raises(self):
        host = RuntimeKernelHost(runtime=_StubRuntime(), task=_task())
        with pytest.raises(KernelHostError):
            _collect(host.call_model([{"role": "user", "content": "hi"}]))
