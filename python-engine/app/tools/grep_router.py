"""编码模式搜索路由：xerj 索引 → ripgrep → Python grep（带原因降级）。

设计要点：

- 只走 ``grep_files`` 这一条入口，不新增模型可见工具。路由**只在本地工作区后端**
  生效；远端/沙箱/复合挂载在 ``/skills/`` 等路径上的查询保持原样委托。
- 默认 ``engine="auto"``：非编码模式维持旧行为（``legacy``，遵循
  ``RIPGREP_ENABLED``）；编码模式按 ``xerj → ripgrep → Python`` 依次尝试，任何
  一级不可用 / 出错 / 超时 / 零命中都会落到下一级，并在结果里写明
  ``fallback_reason``，避免把「索引没有」误报成「没有匹配」。
- xerj 只在**索引就绪且未脏**时参与：写入会触发 ``xerj_autoindex.mark_dirty``，
  懒拷贝影子不建索引（``is_index_ready`` 为假）。
- xerj 是近似检索：只接受无正则元字符的普通查询、默认 root/glob/offset，结果标记
  ``approximate=True`` / ``exhaustive=False``，不承诺逐行全集。
"""

from __future__ import annotations

import asyncio
import json
import logging
import re
from dataclasses import dataclass
from typing import Any

logger = logging.getLogger(__name__)

GREP_ENGINES = ("auto", "xerj", "ripgrep", "python")

# 单次 xerj_search 的边界：既要满足「近似检索能给出靠前候选」，又必须让 MCP 返回的
# JSON 文本留在 spill 阈值（16KB）以下，否则 text 会被裁剪成非 JSON，直接降级。
_XERJ_TIMEOUT_SECS = 10.0
_XERJ_MAX_HITS = 30
_XERJ_MAX_TOKENS = 2000
_XERJ_SOURCE_FIELDS = [
    "path",
    "ax_path",
    "line",
    "start_line",
    "title",
    "name",
    "kind",
    "language",
]

# 出现任何一个正则元字符的查询都不交给 xerj：它是全文/符号检索，不保证逐行语义。
_REGEX_META = re.compile(r"[\\^$.*+?{}\[\]|()]")


@dataclass(frozen=True)
class GrepRoute:
    """本地后端的引擎决策。

    ``engine`` 取值 ``"xerj" | "ripgrep" | "python" | "legacy"``；``legacy`` 表示
    保持旧调用（不传 ``engine`` 关键字，行为与引入路由前完全一致）。
    """

    engine: str
    fallback_reason: str = ""


def is_local_search_backend(backend: Any) -> bool:
    """该后端是否落到本地 ``LocalWorkspaceBackend``（或其默认路由指向本地）。"""
    from app.backends.composite import CompositeBackend
    from app.backends.local import LocalWorkspaceBackend

    if isinstance(backend, LocalWorkspaceBackend):
        return True
    if isinstance(backend, CompositeBackend):
        resolved, inner = backend.resolve_route(".")
        return inner in (".", "") and isinstance(resolved, LocalWorkspaceBackend)
    return False


def _is_code_mode() -> bool:
    from app.tools.context import get_tool_context

    return str(get_tool_context("agent_mode", "") or "").strip().lower() == "code"


def _xerj_eligible(query: Any, root: Any, glob: Any, offset: int) -> tuple[bool, str]:
    """xerj 是否适合承接这次查询；不适用时返回稳定的原因码。"""
    from app.config import settings
    from app.tools import xerj_autoindex
    from app.tools.context import get_plugin_names
    from app.tools.registry import SOURCE_MCP, registry
    from app.tools.sandbox import effective_search_root

    if not settings.xerj_autoindex_enabled:
        return False, "xerj_autoindex_disabled"
    selected = get_plugin_names()
    if selected and "xerj" not in selected:
        return False, "xerj_plugin_not_selected"
    tool = registry.get("xerj_search")
    if tool is None or tool.source != SOURCE_MCP:
        return False, "xerj_tool_unavailable"
    if root not in ("", "."):
        return False, "xerj_default_root_only"
    if glob:
        return False, "xerj_no_glob_support"
    if offset != 0:
        return False, "xerj_first_page_only"
    if not isinstance(query, str) or not query.strip() or _REGEX_META.search(query):
        return False, "xerj_query_not_plain_text"
    if getattr(xerj_autoindex, "is_lazy_shadow_root", lambda: False)():
        return False, "xerj_lazy_shadow"
    root_path = effective_search_root()
    if root_path is None:
        return False, "no_search_root"
    if not xerj_autoindex.is_index_ready(str(root_path)):
        return False, "xerj_index_not_ready"
    return True, ""


def resolve_route(
        engine: str,
        *,
        query: Any,
        root: Any,
        glob: Any,
        offset: int,
) -> GrepRoute | None:
    """把 ``engine`` 参数解析成本地后端的实际引擎；非法 engine 返回 ``None``。"""
    value = (engine or "auto").strip().lower() if isinstance(engine, str) else ""
    if value not in GREP_ENGINES:
        return None
    if value == "python":
        return GrepRoute("python")
    if value == "ripgrep":
        return GrepRoute("ripgrep")
    if not _is_code_mode():
        # 非编码模式不改变既有搜索行为；显式 xerj 也只在编码模式生效。
        return GrepRoute("legacy", "not_code_mode" if value == "xerj" else "")
    ok, reason = _xerj_eligible(query, root, glob, offset)
    if ok:
        return GrepRoute("xerj")
    return GrepRoute("ripgrep", reason or "xerj_unavailable")


def _int_or_zero(value: Any) -> int:
    try:
        return int(value)
    except (TypeError, ValueError):
        return 0


def _extract_payload(result: Any) -> tuple[dict[str, Any] | None, str]:
    """从 ``registry.execute`` 的返回值里取出 xerj_search 的 ES 响应对象。"""
    if isinstance(result, dict):
        if result.get("error"):
            return None, str(result["error"])
        if "hits" in result:
            return result, ""
        text = ""
        content = result.get("content")
        if isinstance(content, list):
            text = "\n".join(
                str(item.get("text") or "")
                for item in content
                if isinstance(item, dict) and item.get("text")
            )
        elif isinstance(result.get("text"), str):
            text = result["text"]
        is_error = bool(result.get("isError"))
    elif isinstance(result, str):
        text = result
        is_error = False
    else:
        return None, "xerj returned an unexpected response"

    if not text:
        return None, "xerj returned an empty response"
    try:
        parsed = json.loads(text)
    except (TypeError, ValueError) as exc:
        return None, f"xerj response is not JSON: {exc}"
    if not isinstance(parsed, dict):
        return None, "xerj response is not a JSON object"
    if parsed.get("error") and "hits" not in parsed:
        return None, str(parsed["error"])
    if is_error and "hits" not in parsed:
        return None, "xerj returned an error"
    return parsed, ""


def map_hits(payload: dict[str, Any]) -> tuple[list[tuple[str, int, str]], int]:
    """把 xerj_search 的 ``hits`` 映射成 grep 的 ``(path, line, text)`` 三元组。

    返回 ``(rows, xerj_total)``；``xerj_total`` 是索引报告的总命中数（可能大于
    返回的 rows，因为请求了 size 上限）。
    """
    hits_block = payload.get("hits")
    if not isinstance(hits_block, dict):
        return [], 0
    total_obj = hits_block.get("total")
    if isinstance(total_obj, dict):
        xerj_total = _int_or_zero(total_obj.get("value"))
    else:
        xerj_total = _int_or_zero(total_obj)

    rows: list[tuple[str, int, str]] = []
    for hit in hits_block.get("hits") or []:
        if not isinstance(hit, dict):
            continue
        raw_src = hit.get("_source")
        src: dict[str, Any] = raw_src if isinstance(raw_src, dict) else {}
        path = str(src.get("path") or src.get("ax_path") or "").strip()
        if not path:
            continue
        line = _int_or_zero(
            hit.get("match_line")
            or (hit.get("match_lines") or [None])[0]
            or src.get("line")
            or src.get("start_line")
        )
        text = ""
        fields_block = hit.get("fields")
        if isinstance(fields_block, dict):
            passages = fields_block.get("_passage")
            if isinstance(passages, list) and passages and isinstance(passages[0], dict):
                text = str(passages[0].get("text") or "")
        if not text:
            text = str(src.get("name") or src.get("title") or "")
        if not text:
            continue
        rows.append((path, line, text))
    if xerj_total < len(rows):
        xerj_total = len(rows)
    return rows, xerj_total


async def search_xerj(
        query: str,
        max_results: int,
        *,
        root: str = "",
) -> tuple[list[tuple[str, int, str]] | None, int, str]:
    """调用 MCP ``xerj_search`` 检索项目索引。

    成功返回 ``(rows, xerj_total, "")``；失败返回 ``(None, 0, 原因码)``。零命中返回
    ``([], total, "")``，由调用方决定是否降级（调用方会降级，避免过期索引假阴性）。
    """
    from app.tools import xerj_autoindex
    from app.tools.registry import registry
    from app.tools.sandbox import effective_search_root

    search_root = root or str(effective_search_root() or "")
    if not search_root:
        return None, 0, "no_search_root"
    prefix = xerj_autoindex.prefix_for_root(search_root)
    if not prefix:
        return None, 0, "xerj_no_prefix"

    size = max(1, min(int(max_results), _XERJ_MAX_HITS))
    args: dict[str, Any] = {
        "prefix": prefix,
        "query": query,
        "size": size,
        "max_tokens": _XERJ_MAX_TOKENS,
        "_source": list(_XERJ_SOURCE_FIELDS),
    }
    try:
        result = await asyncio.wait_for(
            registry.execute("xerj_search", args), timeout=_XERJ_TIMEOUT_SECS
        )
    except TimeoutError:
        logger.info("xerj_search timed out after %.1fs; falling back", _XERJ_TIMEOUT_SECS)
        return None, 0, "xerj_timeout"
    except Exception as exc:  # noqa: BLE001 — 旁路检索失败必须降级，不能打断 grep
        logger.debug("xerj_search failed: %s", exc)
        return None, 0, "xerj_error"

    payload, error = _extract_payload(result)
    if payload is None:
        logger.info("xerj_search unavailable (%s); falling back", error)
        return None, 0, "xerj_error"
    rows, total = map_hits(payload)
    return rows, total, ""
