"""ZCode 插件包加载器：许可证门禁、哈希校验与技能接线。"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path

from app.plugins import zcode_packages as zp
from app.skill.skillmd import iter_skill_dirs, load_skill_dir
from app.skill.store import SCOPE_BUILTIN, SkillStore


def test_tree_hash_sorts_by_posix_path_not_platform_path(tmp_path) -> None:
    """`LICENSE` 必须排在 `calendar.txt` 前，Windows 与 Linux 才能算出同一哈希。

    直接 `sorted(Path)` 在 Windows 上按大小写不敏感比较，Linux 上按字节比较；
    包内大小写混合时顺序会漂移。这里用固定期望锁定“按 POSIX 字符串排序”。
    """
    package = tmp_path / "package"
    package.mkdir()
    (package / "LICENSE").write_text("license\n", encoding="utf-8")
    (package / "calendar.txt").write_text("calendar\n", encoding="utf-8")

    expected = hashlib.sha256()
    for name in ("LICENSE", "calendar.txt"):
        expected.update(name.encode("utf-8"))
        expected.update(b"\0")
        expected.update((package / name).read_bytes().replace(b"\r\n", b"\n"))
        expected.update(b"\0")

    assert zp.tree_hash(package) == expected.hexdigest()


def test_manifest_has_expected_packages() -> None:
    packages = {pkg.name: pkg for pkg in zp.load_packages()}

    assert {"visualize", "design", "skill-creator"} <= set(packages)
    for name in ("visualize", "design", "skill-creator"):
        assert packages[name].loadable, f"{name} 应可加载：{packages[name].load_error}"
        assert packages[name].license_status == "ok"

    # office 四件套被许可证门禁挡住：保留描述，但不进入运行面。
    for name in ("pdf", "documents", "presentations", "spreadsheets"):
        assert name in packages
        assert not packages[name].loadable
        assert packages[name].license_status == "blocked"
        assert packages[name].blocked_reason


def test_bundled_skill_roots_parse() -> None:
    names: set[str] = set()
    for root in zp.enabled_skill_roots():
        for skill_dir in iter_skill_dirs(root):
            names.add(load_skill_dir(skill_dir).name)

    assert {"visualize", "design", "skill-creator"} <= names
    assert not ({"pdf", "docx", "pptx", "xlsx"} & names)


def test_skill_store_lists_bundled_skills(tmp_path, monkeypatch) -> None:
    monkeypatch.setenv("SKILL_STORE_PATH", str(tmp_path / "store"))
    monkeypatch.delenv("CHIRON_BUILTIN_SKILLS_PATH", raising=False)

    names = {
        skill.name
        for skill in SkillStore(tenant_id=0, user_id="").list()
        if skill.scope == SCOPE_BUILTIN
    }
    assert {"visualize", "design", "skill-creator"} <= names


def _write_package(
    root: Path, name: str, version: str, *, hash_ok: bool, hash_missing: bool = False
) -> None:
    package = root / name / version
    (package / ".zcode-plugin").mkdir(parents=True)
    (package / ".zcode-plugin" / "plugin.json").write_text(
        json.dumps({"name": name, "version": version}), encoding="utf-8"
    )
    (package / "skills" / name).mkdir(parents=True)
    (package / "skills" / name / "SKILL.md").write_text(
        f"---\nname: {name}\ndescription: demo\n---\n\nbody\n",
        encoding="utf-8",
    )
    digest = zp.tree_hash(package)
    manifest = {
        "schema_version": 1,
        "plugins": [
            {
                "name": name,
                "version": version,
                "license": "MIT",
                "license_status": "ok",
                "tier": "skill",
                "path": f"{name}/{version}",
                "skills": "skills",
                "commands": None,
                "mcp": None,
                "ui": None,
                "sha256": None if hash_missing else (digest if hash_ok else "deadbeef"),
            }
        ],
    }
    (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")


def test_bad_hash_fails_closed(tmp_path, monkeypatch) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    _write_package(root, "demo", "0.1.0", hash_ok=False)
    monkeypatch.setenv(zp.BUNDLED_PLUGINS_ENV, str(root))

    packages = zp.load_packages(root)
    assert len(packages) == 1
    assert not packages[0].loadable
    assert "sha256 mismatch" in packages[0].load_error
    assert zp.enabled_skill_roots(root) == []


def test_missing_hash_with_content_warns_but_still_loads(tmp_path, monkeypatch, caplog) -> None:
    """有内容目录但缺 `sha256` ⇒ 告警并照常加载，**不**拒绝（EXT-2 已决策）。

    这条钉的是刻意选择，不是疏忽：内置清单里缺摘要的四个条目
    （pdf/documents/presentations/spreadsheets）都是 `license_status: blocked`
    且没有 `path`，走不到这个分支。真走到这里，说明有人新加了一个有内容却忘了
    算摘要的包 —— 此时拒绝加载会让它从插件列表里消失，UI 连「为什么没启用」都
    没法展示；静默加载又等于完全没校验。折中是：加载 + 日志告警。
    """
    root = tmp_path / "bundled"
    root.mkdir()
    _write_package(root, "demo", "0.1.0", hash_ok=True, hash_missing=True)
    monkeypatch.setenv(zp.BUNDLED_PLUGINS_ENV, str(root))

    with caplog.at_level("WARNING"):
        packages = zp.load_packages(root)

    assert len(packages) == 1
    assert packages[0].loadable, "缺摘要不应让包变得不可加载"
    assert packages[0].load_error == "", "缺摘要不是校验失败，不能写进 load_error"
    assert packages[0].sha256 is None
    assert any("缺 sha256" in record.message for record in caplog.records), (
        "缺摘要必须留下可查的告警，否则等于静默放行"
    )


def test_env_override_loads_temp_package(tmp_path, monkeypatch) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    _write_package(root, "demo", "0.1.0", hash_ok=True)
    monkeypatch.setenv(zp.BUNDLED_PLUGINS_ENV, str(root))

    roots = zp.enabled_skill_roots(root)
    assert roots
    names = {
        load_skill_dir(skill_dir).name
        for skill_root in roots
        for skill_dir in iter_skill_dirs(skill_root)
    }
    assert names == {"demo"}
