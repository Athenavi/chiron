"""ZCode 插件命令（commands/*.md）：解析、命名、准入与去重。"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from app.plugins import zcode_commands as zc
from app.plugins import zcode_packages as zp

FIXTURE = Path(__file__).parent / "fixtures" / "zcode-plugin-commands"


def _write_plugin(
    root: Path,
    name: str,
    version: str,
    commands: dict[str, str],
    *,
    license_status: str = "ok",
) -> dict[str, Any]:
    """构造一个插件包目录并返回 manifest 条目（sha256 按真实树算）。"""
    package = root / name / version
    (package / ".zcode-plugin").mkdir(parents=True)
    (package / ".zcode-plugin" / "plugin.json").write_text(
        json.dumps({"name": name, "version": version}), encoding="utf-8"
    )
    for rel, text in commands.items():
        target = package / "commands" / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
    return {
        "name": name,
        "version": version,
        "license": "MIT",
        "license_status": license_status,
        "tier": "skill",
        "path": f"{name}/{version}",
        "skills": None,
        "commands": "commands",
        "mcp": None,
        "ui": None,
        "sha256": zp.tree_hash(package),
    }


def _write_manifest(root: Path, entries: list[dict[str, Any]]) -> None:
    (root / "manifest.json").write_text(json.dumps({"schema_version": 1, "plugins": entries}), encoding="utf-8")


def test_fixture_manifest_loads() -> None:
    packages = zp.load_packages(FIXTURE)
    assert len(packages) == 1
    assert packages[0].name == "demo-plugin"
    assert packages[0].loadable, packages[0].load_error
    assert packages[0].commands == "commands"


def test_fixture_commands_parse() -> None:
    commands = {cmd.name: cmd for cmd in zc.load_commands(FIXTURE)}

    assert set(commands) == {"greet", "nested:status"}

    greet = commands["greet"]
    assert greet.plugin == "demo-plugin"
    assert greet.argument_hint == "[name]"
    assert greet.skills == ("demo-skill",)
    assert "$ARGUMENTS" in greet.template
    assert greet.template.startswith("Say hello to $1")

    # 没有 frontmatter 里的 description 时用正文首行
    assert commands["nested:status"].description == "Show the fixture status."
    assert commands["nested:status"].skills == ()


def test_descriptor_has_no_absolute_path() -> None:
    descriptors = zc.command_descriptors(FIXTURE)
    raw = json.dumps(descriptors, ensure_ascii=False)
    assert str(FIXTURE) not in raw
    assert {d["name"] for d in descriptors} == {"greet", "nested:status"}
    greet = next(d for d in descriptors if d["name"] == "greet")
    assert greet["skills"] == ["demo-skill"]
    assert greet["source"] == "greet.md"


def test_blocked_package_contributes_no_commands(tmp_path: Path) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    entry = _write_plugin(
        root,
        "blocked-demo",
        "1.0.0",
        {"hello.md": "---\ndescription: hi\n---\n\nhello\n"},
        license_status="blocked",
    )
    _write_manifest(root, [entry])

    assert zc.load_commands(root) == []


def test_bad_files_are_skipped_without_dropping_good_ones(tmp_path: Path) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    entry = _write_plugin(
        root,
        "mixed",
        "1.0.0",
        {
            # 大写字母不是合法命令名
            "Upper.md": "---\ndescription: upper\n---\n\nbody\n",
            # 动态 shell 是执行入口，必须拒绝
            "shell.md": "---\ndescription: shell\n---\n\nrun !`whoami`\n",
            "fenced.md": "---\ndescription: fenced\n---\n\n```!\necho hi\n```\n",
            # 只有空白正文、也没有 description
            "empty.md": '---\nargument-hint: "[x]"\n---\n\n   \n',
            "good.md": "---\ndescription: good\n---\n\nhello $ARGUMENTS\n",
        },
    )
    _write_manifest(root, [entry])

    commands = zc.load_commands(root)
    assert [c.name for c in commands] == ["good"]
    assert commands[0].template == "hello $ARGUMENTS"


def test_duplicate_names_keep_first_plugin(tmp_path: Path) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    first = _write_plugin(root, "first", "1.0.0", {"same.md": "---\ndescription: first\n---\n\none\n"})
    second = _write_plugin(root, "second", "1.0.0", {"same.md": "---\ndescription: second\n---\n\ntwo\n"})
    _write_manifest(root, [first, second])

    commands = zc.load_commands(root)
    assert len(commands) == 1
    assert commands[0].plugin == "first"
    assert commands[0].description == "first"


def test_commands_dir_outside_package_is_ignored(tmp_path: Path) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    entry = _write_plugin(root, "escape", "1.0.0", {"hello.md": "---\ndescription: hi\n---\n\nhi\n"})
    entry["commands"] = "../outside"
    (root / "outside").mkdir()
    (root / "outside" / "oops.md").write_text("---\ndescription: oops\n---\n\nx\n", encoding="utf-8")
    _write_manifest(root, [entry])

    assert zc.load_commands(root) == []


def test_missing_commands_dir_is_not_fatal(tmp_path: Path) -> None:
    root = tmp_path / "bundled"
    root.mkdir()
    entry = _write_plugin(root, "no-commands", "1.0.0", {})
    _write_manifest(root, [entry])

    assert zc.load_commands(root) == []


def test_parse_without_frontmatter_uses_body() -> None:
    cmd = zc.parse_command_text(
        "Just a plain prompt about $ARGUMENTS.",
        name="plain",
        plugin="demo",
        version="1.0.0",
        source="plain.md",
    )
    assert cmd.description == "Just a plain prompt about $ARGUMENTS."
    assert cmd.argument_hint == ""
    assert cmd.skills == ()
