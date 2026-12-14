"""网关 DB 客户端的取值契约。

回归背景（2026-11 实测）：网关 `/v1/internal/db/query` 对空结果集返回
``{"count": 0, "rows": null}``（Go 的 nil slice → JSON null）。客户端原先写
``result.get("rows", [])`` —— 键存在、值是 null，默认值不生效，于是 `fetch_all`
返回 `None`。检查点回滚在"该点没有未跟踪文件"时会遍历它，抛 `TypeError`，
端点 500，用户在界面上只看到"请求失败，请稍后重试"。

本组断言锁死：**空结果必须是 `[]`**，与类型注解一致；调用方不需要各自判空。
"""

from __future__ import annotations

import pytest

from app.db_client import UnifiedDBClient


class _StubDB(UnifiedDBClient):
    """跳过 HTTP，只回放网关响应体。"""

    def __init__(self, payload: dict) -> None:
        super().__init__(base_url="http://gateway.invalid", internal_token="t")
        self.payload = payload

    async def _request(self, _method: str, _path: str, _data: dict | None = None) -> dict:
        return self.payload


@pytest.mark.asyncio
@pytest.mark.parametrize(
    "payload",
    [
        {"rows": None, "count": 0},  # 网关空结果集的真实形状
        {"count": 0},  # 字段缺失（老网关 / 异常响应）
        {"rows": [], "count": 0},  # 已经是空数组
        {"rows": "not-a-list", "count": 0},  # 脏数据：宁可当空，也不要让调用方迭代字符串
    ],
)
async def test_fetch_all_empty_result_is_always_a_list(payload: dict) -> None:
    db = _StubDB(payload)
    rows = await db.fetch_all("SELECT 1")
    assert rows == []
    assert isinstance(rows, list)


@pytest.mark.asyncio
async def test_fetch_all_keeps_rows() -> None:
    db = _StubDB({"rows": [{"path": "a.txt", "sha256": "abc"}], "count": 1})
    rows = await db.fetch_all("SELECT 1")
    assert rows == [{"path": "a.txt", "sha256": "abc"}]


@pytest.mark.asyncio
async def test_fetch_one_null_rows_is_none() -> None:
    db = _StubDB({"rows": None, "count": 0})
    assert await db.fetch_one("SELECT 1") is None
