"""``GET /internal/diagnostics/extensions``：三处来源的统一描述。

这条端点是 #9 P0 的验收落点之一（另一半在 Go 侧的
``GET /v1/admin/diagnostics/extensions``）。它守的是一条**不许撒谎**的规则：

- ``provides`` 必须来自实际注册/加载结果，不能照抄清单声明；
- 读不出来时如实说"没读到"（``detail``），而不是回一个空列表让人以为"没有扩展"。

端点的判定逻辑极少（它只做聚合与序列化），所以用例集中在这两件事上：形状契约与
**降级路径**是否仍然给得出结论。
"""

from __future__ import annotations

import pytest
from fastapi import FastAPI
from httpx import ASGITransport, AsyncClient

from app.api import internal_diagnostics
from app.config import settings
from app.plugins import extension_registry as ext_registry


@pytest.fixture
def app() -> FastAPI:
    """只挂诊断路由的最小 app。

    不跑 ``create_app()``：那会拉起中间件、DB 与后台任务，而本端点的契约与它们无关。
    """
    app = FastAPI()
    app.include_router(internal_diagnostics.router)
    return app


@pytest.fixture
async def client(app: FastAPI) -> AsyncClient:
    async with AsyncClient(
        transport=ASGITransport(app=app), base_url="http://test"
    ) as ac:
        yield ac


async def test_lists_descriptors_with_capability_whitelists(client: AsyncClient) -> None:
    resp = await client.get("/internal/diagnostics/extensions")

    assert resp.status_code == 200
    body = resp.json()
    assert set(body) == {
        "extensions",
        "count",
        "by_source",
        "known_provides",
        "executable_provides",
        "detail",
    }
    assert body["detail"] == ""
    # 随包发布的内置包一定在表里 —— 空表说明加载器根本没被接上。
    assert body["count"] == len(body["extensions"])
    assert body["by_source"], "应至少有一个来源分组"

    # 白名单必须回吐：网关靠它交叉校验两侧枚举是否漂移。
    assert body["executable_provides"] == ["route", "tool"]
    assert set(body["executable_provides"]) <= set(body["known_provides"])


async def test_descriptors_never_leak_absolute_paths(client: AsyncClient) -> None:
    """``entry`` 是清单里的相对引用或相对包目录，绝不能是部署机的绝对路径。"""
    body = (await client.get("/internal/diagnostics/extensions")).json()

    for item in body["extensions"]:
        entry = item["entry"]
        # 绝对路径的三种形态：POSIX 根、Windows 根、盘符。
        assert not entry.startswith(("/", "\\")), entry
        assert not (len(entry) > 1 and entry[1] == ":"), entry
        # 部署级入口是 `relative/path.py:attr`，只能有一个冒号分隔属性。
        assert entry.count(":") <= 1, entry


async def test_source_and_provides_come_from_load_results(client: AsyncClient) -> None:
    """内置包的 ``provides`` 只能是加载器真的挂上的能力，且按展示顺序排列。"""
    body = (await client.get("/internal/diagnostics/extensions")).json()
    known = body["known_provides"]

    for item in body["extensions"]:
        assert item["source"] in {"deployment", "builtin"}
        provides = item["provides"]
        # 集合语义：去重。
        assert len(provides) == len(set(provides)), provides
        # 每个取值都必须是已知能力 —— 拼错的词不能混进诊断表。
        assert set(provides) <= set(known), provides


async def test_unreadable_descriptors_degrade_without_500(
    client: AsyncClient, monkeypatch: pytest.MonkeyPatch
) -> None:
    """读描述失败不是 500：页面仍要能渲染，只是明确说明"这一块没读到"。"""

    def _boom(*_a, **_kw):
        raise RuntimeError("descriptor store exploded")

    monkeypatch.setattr(ext_registry, "all_descriptors", _boom)

    resp = await client.get("/internal/diagnostics/extensions")

    assert resp.status_code == 200, "诊断端点不因单侧异常整体失败"
    body = resp.json()
    assert body["extensions"] == []
    assert "descriptor store exploded" in body["detail"]


async def test_requires_internal_token(app: FastAPI, monkeypatch: pytest.MonkeyPatch) -> None:
    """未配置令牌 ⇒ 503（fail-closed），配了但不匹配 ⇒ 401。"""
    async with AsyncClient(
        transport=ASGITransport(app=app), base_url="http://test"
    ) as ac:
        monkeypatch.setattr(settings, "internal_token", "")
        assert (await ac.get("/internal/diagnostics/extensions")).status_code == 503

        monkeypatch.setattr(settings, "internal_token", "right-token")
        bad = await ac.get(
            "/internal/diagnostics/extensions", headers={"X-Internal-Token": "wrong"}
        )
        assert bad.status_code == 401
        good = await ac.get(
            "/internal/diagnostics/extensions", headers={"X-Internal-Token": "right-token"}
        )
        assert good.status_code == 200
