"""P2：编码模式 ``grep_files`` 的搜索路由（xerj → ripgrep → Python）。

覆盖：

1. 非编码模式 ``auto`` 保持 legacy（不触发 xerj / 不强制 ripgrep）；
2. 编码模式 xerj 就绪：命中映射为 path/line/text，标记 ``approximate`` /
   ``exhaustive: false``，请求带当前根派生的 ``chiron-`` prefix；
3. xerj 零命中 / 出错 → 降级 ripgrep 并写 ``fallback_reason``；
4. xerj 不适用（索引未就绪 / 正则元字符 / glob / 非默认 root / offset>0）→ 跳过并写明原因；
5. 显式 ``engine`` 校验与 ``python`` 引擎；
6. ripgrep 缺二进制 / 不支持正则 → 降到 Python 并写 ``fallback_reason``。
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from app.backends.context import set_backend
from app.backends.local import LocalWorkspaceBackend
from app.backends.protocol import GrepMatch, GrepResult
from app.config import settings
from app.tools import grep_router
from app.tools import ripgrep as ripgrep_mod
from app.tools import xerj_autoindex as xa
from app.tools.context import get_all, restore_context, set_tool_context
from app.tools.core import grep_files
from app.tools.registry import SOURCE_MCP, registry
from app.tools.sandbox import workspace_dir


@pytest.fixture()
def routed(tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    monkeypatch.setenv("SANDBOX_ROOT", str(tmp_path / "sbx"))
    workspace = workspace_dir()
    workspace.mkdir(parents=True, exist_ok=True)
    (workspace / "src").mkdir(exist_ok=True)
    (workspace / "src" / "a.py").write_text("needle = 1\n", encoding="utf-8")

    saved = get_all()
    set_backend(LocalWorkspaceBackend())
    monkeypatch.setattr(settings, "xerj_autoindex_enabled", True)
    monkeypatch.setattr(settings, "ripgrep_enabled", False)
    monkeypatch.setattr(
        "app.tools.sandbox.effective_search_root", lambda: workspace
    )

    ready = {"ok": True}
    monkeypatch.setattr(xa, "is_index_ready", lambda root: ready["ok"])
    monkeypatch.setattr(xa, "is_lazy_shadow_root", lambda: False)

    xerj_calls: list[dict] = []
    xerj_reply: dict = {"payload": {"hits": {"total": {"value": 0}, "hits": []}}}

    async def xerj_handler(**kwargs):
        xerj_calls.append(dict(kwargs))
        reply = xerj_reply.get("raw")
        if reply is not None:
            return reply
        payload = xerj_reply.get("payload", {"hits": {"total": {"value": 0}, "hits": []}})
        return {"content": [{"type": "text", "text": json.dumps(payload)}]}

    registry.register(
        name="xerj_search",
        description="fake xerj search",
        parameters={
            "type": "object",
            "properties": {
                "prefix": {"type": "string"},
                "query": {"type": "string"},
                "size": {"type": "integer"},
                "max_tokens": {"type": "integer"},
                "_source": {"type": "array", "items": {"type": "string"}},
            },
            "required": [],
        },
        handler=xerj_handler,
        source=SOURCE_MCP,
        read_only=True,
    )

    rg_calls: list[dict] = []
    rg_reply: dict = {}

    def fake_rg(base, pattern, max_results, include_glob=""):
        rg_calls.append(
            {
                "base": str(base),
                "pattern": pattern,
                "max_results": max_results,
                "include_glob": include_glob,
            }
        )
        if "result" in rg_reply:
            result = rg_reply["result"]
            if isinstance(result, Exception):
                raise result
            return result
        return GrepResult(
            matches=[GrepMatch(path="src/a.py", line_number=1, line="needle = 1")],
            engine="ripgrep",
        )

    monkeypatch.setattr(ripgrep_mod, "grep", fake_rg)

    def set_mode(mode: str) -> None:
        set_tool_context(
            agent_mode=mode,
            shadow_root="",
            project_id="",
            project_root="",
            plugin_names=(),
        )

    try:
        yield {
            "workspace": workspace,
            "set_mode": set_mode,
            "xerj_calls": xerj_calls,
            "xerj_reply": xerj_reply,
            "rg_calls": rg_calls,
            "rg_reply": rg_reply,
            "ready": ready,
        }
    finally:
        registry.unregister("xerj_search")
        set_backend(None)
        restore_context(saved)


def _xerj_payload(path: str = "src/a.py", line: int = 1, text: str = "needle = 1", total: int = 1):
    return {
        "hits": {
            "total": {"value": total},
            "hits": [
                {
                    "_source": {"path": path, "start_line": line},
                    "fields": {"_passage": [{"text": text}]},
                }
            ],
        }
    }


async def test_auto_in_code_mode_uses_xerj_and_marks_approximate(routed):
    routed["set_mode"]("code")
    routed["xerj_reply"]["payload"] = _xerj_payload(total=3)

    out = await grep_files("needle")

    assert out["engine"] == "xerj"
    assert out["approximate"] is True
    assert out["exhaustive"] is False
    assert out["xerj_total"] == 3
    assert out["count"] == 1
    assert out["matches"] == [{"path": "src/a.py", "line": 1, "text": "needle = 1"}]
    assert out["eof"] is True
    assert routed["xerj_calls"], "xerj_search should have been invoked"
    assert routed["xerj_calls"][-1]["prefix"] == xa.prefix_for_root(str(routed["workspace"]))
    assert routed["xerj_calls"][-1]["query"] == "needle"
    assert "fields" not in routed["xerj_calls"][-1]
    assert routed["rg_calls"] == []
    assert "engine=\"ripgrep\"" in out["note"]


async def test_xerj_zero_hits_falls_back_to_ripgrep(routed):
    routed["set_mode"]("code")
    routed["xerj_reply"]["payload"] = {"hits": {"total": {"value": 0}, "hits": []}}

    out = await grep_files("needle")

    assert out["engine"] == "ripgrep"
    assert out["fallback_reason"] == "xerj_no_results"
    assert out["matches"][0]["path"] == "src/a.py"
    assert len(routed["xerj_calls"]) == 1
    assert len(routed["rg_calls"]) == 1


async def test_xerj_error_falls_back_to_ripgrep(routed):
    routed["set_mode"]("code")
    routed["xerj_reply"]["raw"] = {
        "content": [{"type": "text", "text": "upstream exploded"}],
        "isError": True,
    }

    out = await grep_files("needle")

    assert out["engine"] == "ripgrep"
    assert out["fallback_reason"] == "xerj_error"


async def test_xerj_not_ready_skips_xerj_with_reason(routed):
    routed["set_mode"]("code")
    routed["ready"]["ok"] = False

    out = await grep_files("needle")

    assert out["engine"] == "ripgrep"
    assert out["fallback_reason"] == "xerj_index_not_ready"
    assert routed["xerj_calls"] == []
    assert len(routed["rg_calls"]) == 1


async def test_regex_query_and_nondefault_args_skip_xerj(routed):
    routed["set_mode"]("code")

    out = await grep_files("needle.*x")
    assert out["fallback_reason"] == "xerj_query_not_plain_text"
    assert routed["xerj_calls"] == []

    out = await grep_files("needle", glob="*.py")
    assert out["fallback_reason"] == "xerj_no_glob_support"
    assert routed["xerj_calls"] == []

    out = await grep_files("needle", root="src")
    assert out["fallback_reason"] == "xerj_default_root_only"
    assert routed["xerj_calls"] == []

    out = await grep_files("needle", offset=1)
    assert out["fallback_reason"] == "xerj_first_page_only"
    assert routed["xerj_calls"] == []


async def test_non_code_mode_auto_keeps_legacy_shape(routed):
    routed["set_mode"]("normal")

    out = await grep_files("needle")

    assert "engine" not in out
    assert "fallback_reason" not in out
    assert routed["xerj_calls"] == []
    assert routed["rg_calls"] == []
    assert out["count"] == 1


async def test_explicit_python_engine_skips_xerj_and_ripgrep(routed):
    routed["set_mode"]("code")

    out = await grep_files("needle", engine="python")

    assert out["engine"] == "python"
    assert routed["xerj_calls"] == []
    assert routed["rg_calls"] == []
    assert out["count"] == 1


async def test_invalid_engine_returns_grep_failure(routed):
    routed["set_mode"]("code")

    out = await grep_files("needle", engine="elastic")

    assert "unknown grep engine" in out["error"]
    for key in ("count", "matches", "offset", "next_offset", "eof", "total"):
        assert key in out


async def test_ripgrep_error_falls_back_to_python_with_reason(routed):
    routed["set_mode"]("code")
    routed["ready"]["ok"] = False
    routed["rg_reply"]["result"] = GrepResult(
        error="no rg binary found", engine="ripgrep"
    )

    out = await grep_files("needle")

    assert out["engine"] == "python"
    assert out["fallback_reason"] == "xerj_index_not_ready;ripgrep_error"
    assert out["count"] == 1


async def test_ripgrep_unsupported_regex_falls_back_to_python(routed):
    routed["set_mode"]("code")
    routed["ready"]["ok"] = False
    routed["rg_reply"]["result"] = None  # None = regex unsupported → Python re

    out = await grep_files("(?=needle)needle")

    assert out["engine"] == "python"
    assert "ripgrep_unsupported_regex" in out["fallback_reason"]
    assert out["count"] == 1


def test_map_hits_prefers_hit_match_line_over_source_start_line():
    payload = {
        "hits": {
            "total": {"value": 1},
            "hits": [
                {
                    "match_line": 42,
                    "_source": {"path": "src/a.py", "start_line": 1},
                    "fields": {"_passage": [{"text": "needle"}]},
                }
            ],
        }
    }

    rows, total = grep_router.map_hits(payload)

    assert rows == [("src/a.py", 42, "needle")]
    assert total == 1


def test_router_resolve_route_is_pure_for_invalid_engine():
    assert grep_router.resolve_route("bogus", query="x", root=".", glob="", offset=0) is None
