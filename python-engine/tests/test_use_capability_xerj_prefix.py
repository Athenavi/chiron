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
