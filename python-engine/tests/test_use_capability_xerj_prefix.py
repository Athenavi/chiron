"""xerj MCP 查询工具默认注入当前项目 autoindex 的 prefix。

回归「索引写 chiron-<hash>、查询默认搜 ax-* 永不命中」：use_capability 代理在
调用 xerj 的 prefix 范围工具时，若参数里没有显式 prefix/index，就补上由当前
project_root 派生的 prefix，与 xerj_autoindex 使用同一算法。
"""

from __future__ import annotations

import pytest

from app.tools import use_capability as uc
from app.tools import xerj_autoindex as xa
from app.tools.context import get_all, restore_context, set_tool_context
from app.tools.registry import SOURCE_MCP, registry


@pytest.fixture
def captured(tmp_path):
    saved = get_all()
    calls: list[dict] = []

    async def handler(**kwargs: object) -> dict[str, object]:
        calls.append(dict(kwargs))
        return {"ok": True}

    registry.register(
        name="xerj_def",
        description="fake xerj def",
        parameters={
            "type": "object",
            "properties": {
                "symbol": {"type": "string"},
                "prefix": {"type": "string"},
                "index": {"type": "string"},
            },
            "required": ["symbol"],
        },
        handler=handler,
        source=SOURCE_MCP,
        read_only=True,
    )
    try:
        yield calls
    finally:
        registry.unregister("xerj_def")
        restore_context(saved)


async def test_xerj_query_omitting_prefix_uses_current_project_prefix(tmp_path, captured):
    project = tmp_path / "proj"
    project.mkdir()
    set_tool_context(project_root=str(project))

    out = await uc.use_capability("xerj_def", {"symbol": "Foo"})

    assert out.get("ok") is True
    assert captured[-1] == {"symbol": "Foo", "prefix": xa.prefix_for_root(str(project))}
    assert captured[-1]["prefix"].startswith("chiron-")


async def test_explicit_prefix_or_index_is_not_overridden(tmp_path, captured):
    project = tmp_path / "proj"
    project.mkdir()
    set_tool_context(project_root=str(project))

    await uc.use_capability("xerj_def", {"symbol": "Foo", "prefix": "custom"})
    assert captured[-1] == {"symbol": "Foo", "prefix": "custom"}

    await uc.use_capability("xerj_def", {"symbol": "Foo", "index": "other-*"})
    assert captured[-1] == {"symbol": "Foo", "index": "other-*"}


async def test_no_project_root_leaves_arguments_unchanged(captured):
    set_tool_context(project_root="")

    await uc.use_capability("xerj_def", {"symbol": "Foo"})

    assert captured[-1] == {"symbol": "Foo"}


async def test_shadow_root_wins_over_real_project_root(tmp_path, captured):
    """影子模式下自动索引建在影子上，查询注入也必须用影子根的 prefix。"""
    real = tmp_path / "real"
    real.mkdir()
    shadow = tmp_path / "shadow"
    shadow.mkdir()
    set_tool_context(project_root=str(real), shadow_root=str(shadow))

    await uc.use_capability("xerj_def", {"symbol": "Foo"})

    assert captured[-1]["prefix"] == xa.prefix_for_root(str(shadow))
    assert captured[-1]["prefix"] != xa.prefix_for_root(str(real))


async def test_references_and_map_get_project_scope(tmp_path, captured):
    """注入以真实 schema 为准：xerj_references 接受 prefix 要注入；xerj_map 只接受 index。"""
    project = tmp_path / "proj"
    project.mkdir()
    set_tool_context(project_root=str(project))

    def _register(name: str, properties: dict) -> None:
        async def handler(**kwargs: object) -> dict[str, object]:
            captured.append(dict(kwargs))
            return {"ok": True}

        registry.register(
            name=name,
            description="fake",
            parameters={"type": "object", "properties": properties},
            handler=handler,
            source=SOURCE_MCP,
            read_only=True,
        )

    _register(
        "xerj_references",
        {"symbol": {"type": "string"}, "prefix": {"type": "string"}, "index": {"type": "string"}},
    )
    _register(
        "xerj_map",
        {"index": {"type": "string"}, "offset": {"type": "integer"}},
    )
    _register("xerj_autoindex_remove", {"prefix": {"type": "string"}})
    try:
        prefix = xa.prefix_for_root(str(project))
        await uc.use_capability("xerj_references", {"symbol": "Foo"})
        assert captured[-1] == {"symbol": "Foo", "prefix": prefix}

        await uc.use_capability("xerj_map", {"offset": 0})
        assert captured[-1] == {"offset": 0, "index": f"{prefix}-*"}

        await uc.use_capability("xerj_autoindex_remove", {"prefix": "legacy"})
        assert captured[-1] == {"prefix": "legacy"}
    finally:
        registry.unregister("xerj_references")
        registry.unregister("xerj_map")
        registry.unregister("xerj_autoindex_remove")
