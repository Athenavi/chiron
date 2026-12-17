"""skill_list 默认只回元数据，正文与附件清单按需读取。

背景：内置技能全量带 `exec.source` / `attachments` 时，单次 `skill_list` 输出可达 13 万字符，
模型每轮重读会直接放大上下文与 token 消耗；需要正文的只有 `build_skill_catalog` 在注入
选中技能时（`include_source=True`）。
"""

from __future__ import annotations

import json

from app.skill.store import SkillDef, SkillStore
from app.tools import skill as skill_tool


def _store_with_bloat(tmp_path) -> SkillStore:
    store = SkillStore(root=tmp_path)
    store.save(
        SkillDef(
            name="bloated",
            description="大技能",
            version="1.0.0",
            source="BODY-" + "x" * 20000,
            attachments=["a.md", "b.md"],
        )
    )
    return store


async def test_skill_list_default_omits_body_and_attachments(tmp_path, monkeypatch):
    store = _store_with_bloat(tmp_path)
    monkeypatch.setattr(skill_tool, "_get_store", lambda: store)

    payload = await skill_tool.skill_list()

    item = payload["skills"][0]
    assert item["exec"] == {"type": "prompt"}
    assert "attachments" not in item
    assert item["name"] == "bloated"
    assert "bloated" in payload["output"]
    assert len(json.dumps(payload, ensure_ascii=False)) < 5000


async def test_skill_list_include_source_keeps_body_and_attachments(tmp_path, monkeypatch):
    store = _store_with_bloat(tmp_path)
    monkeypatch.setattr(skill_tool, "_get_store", lambda: store)

    payload = await skill_tool.skill_list(include_source=True)

    item = payload["skills"][0]
    assert item["exec"]["source"].startswith("BODY-")
    assert item["attachments"] == ["a.md", "b.md"]


async def test_skill_catalog_requests_body_when_injecting_selected(tmp_path, monkeypatch):
    """目录注入选中技能正文时必须能拿到 `exec.source`（走 include_source=True）。"""
    import app.tools  # noqa: F401 — 确保 registry 中已注册 skill_list
    from app.tools.skill_catalog import build_skill_catalog

    store = _store_with_bloat(tmp_path)
    monkeypatch.setattr(skill_tool, "_get_store", lambda: store)

    catalog = await build_skill_catalog(selected=["bloated"], with_bodies=True)

    assert "<selected_skills>" in catalog
    assert "BODY-" in catalog
