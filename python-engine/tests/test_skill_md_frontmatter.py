"""frontmatter 解析：YAML 块标量（`>` 折叠 / `|` 字面）。

为什么单独钉一条：Claude Skills / deepagents 生态惯用 `description: >` 折行写长描述
（`market/skills` 下的 ponytail 全家桶六个技能全是这种写法）。此前 `_parse_block` 不认
块标量指示符，会把 `>` 当成普通标量、把续行逐行当新键，首个无冒号的行直接抛
`SkillMdError` —— 于是整份技能被 `SkillStore` 静默跳过，表现是「装了但没生效」。
"""

from __future__ import annotations

from app.skill.skillmd import parse_frontmatter
from app.skill.store import SCOPE_BUILTIN, SkillStore

FOLDED = """---
name: demo
description: >
  first line
  second line.
---

body
"""

LITERAL = """---
name: demo
description: |
  first line
  second line.
---

body
"""


def test_folded_block_scalar_joins_lines_with_spaces():
    frontmatter, body = parse_frontmatter(FOLDED)
    assert frontmatter["description"] == "first line second line."
    assert body.strip() == "body"


def test_literal_block_scalar_keeps_newlines():
    frontmatter, _ = parse_frontmatter(LITERAL)
    assert frontmatter["description"] == "first line" + chr(10) + "second line."


def test_folded_block_keeps_paragraph_break():
    text = """---
description: >
  para one
  continues.

  para two
---

"""
    frontmatter, _ = parse_frontmatter(text)
    description = frontmatter["description"]
    assert "para one continues." in description
    assert "para two" in description


def test_block_scalar_ends_at_next_key():
    text = """---
description: >
  folded text
license: MIT
---

"""
    frontmatter, _ = parse_frontmatter(text)
    assert frontmatter["description"] == "folded text"
    assert frontmatter["license"] == "MIT"


def test_nested_mapping_still_parses():
    """回归：空值仍按嵌套映射解析，不被块标量分支抢走。"""
    text = """---
name: demo
metadata:
  version: 2
---

"""
    frontmatter, _ = parse_frontmatter(text)
    assert frontmatter["metadata"] == {"version": 2}


def test_ponytail_skills_are_loaded_from_builtin_source():
    """真实用例：ponytail 六个技能必须都出现在内置技能列表里（而不是被静默跳过）。"""
    names = {
        skill.name
        for skill in SkillStore(tenant_id="t1", user_id="u1").list()
        if skill.scope == SCOPE_BUILTIN
    }
    expected = {
        "ponytail",
        "ponytail-audit",
        "ponytail-debt",
        "ponytail-gain",
        "ponytail-help",
        "ponytail-review",
    }
    assert expected <= names, f"未加载的内置技能：{sorted(expected - names)}"
