"""ponytail 子技能：加入内置目录，但**不**每轮注入（按需发现和加载）。

一次性命令型技能（audit / debt / gain / help / review）每轮把「名字 + 描述」塞进 system
prompt 只是噪声：它们只有在用户明确要求时才该出现。因此三件事必须同时成立，缺一条就是
"看起来加了其实没用上"或"省了上下文却再也找不到"：

1. **可发现**：`SkillStore.list()` 里能看到它们（前端技能列表、`skill_list` 工具）；
2. **不注入**：`build_skill_catalog()` 默认输出里**没有**它们，正文也不预置；
3. **可按需加载**：显式选中（`selected`）后正文能注入，且 `/skills/<name>/SKILL.md`
   这条读路径真的通（`source_dir` 非空）。

另外钉住两个载体的一致性：`internal/market/catalog/skills.json` 的 payload 与
`market/skills/<name>/SKILL.md` 是**两份独立副本**，漂移了下场是"市场装的正文与仓库里的
不一样"，而两边都不会报错。
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest

from app.skill import skillmd
from app.skill.skillmd import META_FILE, load_skill_dir
from app.skill.store import SCOPE_BUILTIN, SkillStore
from app.tools.registry import registry
from app.tools.skill_catalog import build_skill_catalog

#: 这五个是一次性命令，不该进每轮上下文。
ON_DEMAND = (
    "ponytail-audit",
    "ponytail-debt",
    "ponytail-gain",
    "ponytail-help",
    "ponytail-review",
)


@pytest.fixture(autouse=True)
def _isolated_skill_root(tmp_path, monkeypatch):
    """读内置源即可，但 SkillStore 会 mkdir 写根 —— 指到临时目录，绝不碰 data/skills。"""
    monkeypatch.setenv("SKILL_STORE_PATH", str(tmp_path))
    return tmp_path


def _store() -> SkillStore:
    return SkillStore(tenant_id="t1", user_id="u1")


def _repo_root() -> Path:
    root = skillmd.builtin_skills_root()
    assert root is not None, "仓库检出下必须解析出内置技能源"
    return root.parent.parent


def _catalog_items() -> list[dict[str, Any]]:
    path = _repo_root() / "internal" / "market" / "catalog" / "skills.json"
    return json.loads(path.read_text(encoding="utf-8"))


def _patch_skill_list(monkeypatch: pytest.MonkeyPatch, skills: list[dict[str, Any]]) -> None:
    payload = {"skills": skills, "count": len(skills), "load_warnings": []}

    async def fake_handler(*_args: Any, **_kwargs: Any) -> dict[str, Any]:
        return payload

    monkeypatch.setattr(
        registry, "get", lambda name: type("T", (), {"handler": fake_handler})()
    )


# ── 1. 可发现 ──────────────────────────────────────────────────────────


def test_on_demand_skills_are_discoverable_builtin_skills():
    """五个技能都在内置源里、且被 `list()` 收进来（否则前端与 skill_list 都看不到）。"""
    listed = {s.name: s for s in _store().list() if s.scope == SCOPE_BUILTIN}

    missing = sorted(set(ON_DEMAND) - set(listed))
    assert not missing, f"这些内置技能没被加载：{missing}"


def test_on_demand_skills_are_not_auto_injected():
    """`auto_inject=false` 是"按需"的开关；主技能 ponytail 仍然每轮可见。"""
    store = _store()

    for name in ON_DEMAND:
        skill = store.get(name)
        assert skill is not None, f"{name} 未加载"
        assert skill.auto_inject is False, f"{name} 不该每轮自动注入"

    main = store.get("ponytail")
    assert main is not None and main.auto_inject is True, "ponytail 本身应保持每轮可见"


# ── 2. 不注入 ──────────────────────────────────────────────────────────


async def test_catalog_omits_on_demand_skills_by_default(monkeypatch):
    """默认目录段里一个都不该出现 —— 这是"省上下文"的实际含义。"""
    _patch_skill_list(
        monkeypatch, [s.to_dict() for s in _store().list() if s.scope == SCOPE_BUILTIN]
    )

    catalog = await build_skill_catalog()

    for name in ON_DEMAND:
        assert f"- {name}:" not in catalog, f"{name} 不该出现在每轮目录里"
    assert "- ponytail:" in catalog, "主技能仍应在目录里"


# ── 3. 可按需加载 ──────────────────────────────────────────────────────


async def test_selected_on_demand_skill_body_is_injected(monkeypatch):
    """显式选中后正文必须进上下文，否则"加进来"没有意义。"""
    _patch_skill_list(
        monkeypatch, [s.to_dict() for s in _store().list() if s.scope == SCOPE_BUILTIN]
    )

    catalog = await build_skill_catalog(selected=["ponytail-debt"], with_bodies=True)

    skill = _store().get("ponytail-debt")
    assert skill is not None
    needle = skill.source.strip().splitlines()[0]
    assert 'name="ponytail-debt"' in catalog
    assert needle in catalog, "选中技能的正文首行应出现在上下文里"


async def test_on_demand_skill_is_readable_through_skills_mount():
    """`/skills/<name>/SKILL.md` 是模型按需读取的入口，必须真的读得到。"""
    from app.backends.skill import SkillBackend

    for name in ON_DEMAND:
        result = await SkillBackend().read(f"/skills/{name}/SKILL.md")
        assert not result.error, f"{name} 的 SKILL.md 读不到：{result.error}"
        assert result.content.strip(), f"{name} 的 SKILL.md 是空的"


# ── 载体一致性 + 元数据不许混进附件 ─────────────────────────────────────


def test_catalog_payload_matches_disk_skill_md():
    """catalog payload 与磁盘 SKILL.md 必须一致（两份副本，漂移了谁都不报错）。"""
    by_id = {item["id"]: item for item in _catalog_items()}

    for name in ON_DEMAND:
        item = by_id.get(f"skill:{name}")
        assert item is not None, f"内置目录里缺少 skill:{name}"
        disk = load_skill_dir(Path(skillmd.builtin_skills_root()) / name)

        assert item["name"] == disk.name
        assert item["description"] == disk.description, f"{name} 的描述与磁盘不一致"
        assert item["payload"]["exec"]["source"] == disk.source.lstrip("\n"), (
            f"{name} 的正文与磁盘不一致"
        )


def test_catalog_payload_declares_no_auto_inject():
    """目录条目要自带 `auto_inject: false`，否则市场装上后又变成每轮注入。"""
    by_id = {item["id"]: item for item in _catalog_items()}

    for name in ON_DEMAND:
        assert by_id[f"skill:{name}"]["payload"]["auto_inject"] is False

    assert by_id["skill:ponytail"]["payload"].get("auto_inject", True) is True, (
        "主技能不该被顺手关掉注入"
    )


def test_meta_sidecar_is_not_an_attachment(tmp_path):
    """`.skill.json` 是本机开关，不是技能内容；列进附件会让模型去读一份 JSON。"""
    skill_dir = tmp_path / "demo"
    skill_dir.mkdir()
    (skill_dir / "SKILL.md").write_text(
        "---\nname: demo\ndescription: demo skill\n---\n\nbody\n", encoding="utf-8"
    )
    (skill_dir / META_FILE).write_text('{"auto_inject": false}', encoding="utf-8")
    (skill_dir / "notes.md").write_text("real attachment", encoding="utf-8")

    skill = load_skill_dir(skill_dir)

    assert META_FILE not in skill.attachments
    assert "notes.md" in skill.attachments, "真正的附件不该被一起过滤掉"
