"""纯静态分析缓存与工具调用上下文作用域快速路径的回归测试。"""

from __future__ import annotations

from app.tools.code_guard import (
    _CHECK_STATIC_CACHE_LIMIT,
    _check_static_cache,
    _check_static_uncached,
    check_static,
    clear_check_static_cache,
)
from app.tools.context import (
    _current_context,
    get_tool_context,
    restore_context,
    set_tool_context,
    tool_call_scope,
)

_SAMPLES = [
    "print(1)",
    "import os\nprint(1)",
    "import asyncio\nawait asyncio.subprocess.run(['cmd'])",
    "def broken(:\n  pass",
    "x = getattr(obj, 'x')",
]


def test_check_static_cache_preserves_exact_results_and_round_trip() -> None:
    clear_check_static_cache()
    try:
        first = [check_static(code) for code in _SAMPLES]
        second = [check_static(code) for code in _SAMPLES]
        assert first == second
        assert first == [_check_static_uncached(code) for code in _SAMPLES]
        clear_check_static_cache()
        assert [check_static(code) for code in _SAMPLES] == first
    finally:
        clear_check_static_cache()


def test_check_static_cache_is_bounded() -> None:
    clear_check_static_cache()
    try:
        for index in range(_CHECK_STATIC_CACHE_LIMIT + 8):
            assert check_static(f"value = {index}") is None
        assert len(_check_static_cache) <= _CHECK_STATIC_CACHE_LIMIT
    finally:
        clear_check_static_cache()


def test_tool_call_scope_restores_without_copy_when_unmodified() -> None:
    before = _current_context.get()
    try:
        restore_context({"session_id": "s", "keep": "v"})
        snapshot = _current_context.get()
        with tool_call_scope("call-1", span_id="span-1"):
            assert get_tool_context("tool_call_id") == "call-1"
            assert get_tool_context("tool_span_id") == "span-1"
        assert _current_context.get() is snapshot
        assert get_tool_context("tool_call_id") is None
    finally:
        restore_context({} if before is None else before)


def test_tool_call_scope_preserves_writes_inside_scope() -> None:
    before = _current_context.get()
    try:
        restore_context({"session_id": "s"})
        with tool_call_scope("outer"):
            with tool_call_scope("inner"):
                set_tool_context(todos=["x"], tool_call_id="overwritten")
                assert get_tool_context("todos") == ["x"]
            assert get_tool_context("tool_call_id") == "outer"
            assert get_tool_context("todos") == ["x"]
        assert get_tool_context("tool_call_id") is None
        assert get_tool_context("todos") == ["x"]
    finally:
        restore_context({} if before is None else before)
