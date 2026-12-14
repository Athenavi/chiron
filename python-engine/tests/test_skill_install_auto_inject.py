"""市场安装：技能定义自带的 `auto_inject` 必须被尊重。

为什么单列一条：安装请求来自市场条目（`payload` 原样作为 `inline` 传进来）。一次性命令型
技能在 payload 里写 `auto_inject: false`，若安装端只认 `inert`、把其余字段一律按缺省值
落盘，那么"装了但每轮注入"会让省上下文的意图当场失效，而且没有任何报错。
"""

from __future__ import annotations

import json

import httpx
from httpx import ASGITransport

from app.skill.store import SkillStore


def _inline(**extra: object) -> str:
    return json.dumps(
        {
            "name": "on_demand_demo",
            "description": "一次性命令",
            "version": "0.1.0",
            "exec": {"type": "prompt", "source": "body"},
            **extra,
        }
    )


async def _client() -> httpx.AsyncClient:
    from app.main import create_app

    return httpx.AsyncClient(
        transport=ASGITransport(app=create_app()), base_url="http://t"
    )


async def _install(payload: str) -> dict:
    async with await _client() as client:
        resp = await client.post(
            "/v1/skills/install",
            params={"scope": "private", "tenant_id": "1", "user_id": "u1"},
            json={"inline": payload, "origin": "market:builtin/skill:on_demand_demo"},
        )
    assert resp.status_code == 200, resp.text
    return resp.json()


def _store() -> SkillStore:
    return SkillStore(tenant_id="1", user_id="u1")


async def test_payload_auto_inject_false_is_kept(tmp_path, monkeypatch):
    monkeypatch.setenv("SKILL_STORE_PATH", str(tmp_path))

    body = await _install(_inline(auto_inject=False))

    assert body["skill"]["auto_inject"] is False
    skill = _store().get("on_demand_demo")
    assert skill is not None and skill.auto_inject is False


async def test_default_stays_auto_injected(tmp_path, monkeypatch):
    """没写这个字段的老条目行为不变（仍注入），不能被"顺手统一"成 false。"""
    monkeypatch.setenv("SKILL_STORE_PATH", str(tmp_path))

    body = await _install(_inline())

    assert body["skill"]["auto_inject"] is True


async def test_inert_still_wins_over_payload(tmp_path, monkeypatch):
    """外部内容的 inert 是更强的关闸：payload 说 true 也不得把它打开。"""
    monkeypatch.setenv("SKILL_STORE_PATH", str(tmp_path))

    async with await _client() as client:
        resp = await client.post(
            "/v1/skills/install",
            params={"scope": "private", "tenant_id": "1", "user_id": "u1"},
            json={"inline": _inline(auto_inject=True), "origin": "market:team/skill:x", "inert": True},
        )

    assert resp.status_code == 200, resp.text
    payload = resp.json()["skill"]
    assert payload["enabled"] is False
    assert payload["auto_inject"] is False, "inert 必须压过 payload 的 auto_inject"
