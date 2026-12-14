#!/usr/bin/env python3
"""compose 必填环境变量 ↔ `.env.example` 的守卫。

**判据**：compose 里的变量引用按"有没有默认值"分两类 ——

* `${VAR}` / `${VAR:?msg}`：没有默认值，缺失时要么展开为空、要么直接报错 ⇒ **必须有文档**；
* `${VAR:-default}` / `${VAR-default}`：有回退值，属于**可选覆盖** ⇒ 不强制出现在模板里
  （`.env.example` 已写明"业务/基础设施配置已迁移至后台「系统设置」"，强求会惩罚
  正确的文档）。

历史判据只认 `${VAR:?…}`；当前 `docker-compose.integration.yml` 的所有变量都带
`:-默认值`（集成栈刻意硬编码/可覆盖），一条 `:?` 都没有，于是触发"判据过期"自检。
把判据扩展到"无默认值的引用"后，守卫仍然能拦住真正会因缺变量而坏掉的配置，同时
不会对可选覆盖项报假阳性。

**自检**：一份 compose 引用都没解析到 ⇒ 判据已和 compose 的写法脱节，直接失败
（否则守卫会静默退化成永远通过）。

退出码：0 = 必填项都有文档；1 = 有遗漏或判据失效。
"""

from __future__ import annotations

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
ENV_EXAMPLE = ROOT / ".env.example"

#: compose 变量引用：`${NAME}`、`${NAME:?msg}`、`${NAME:-default}` …
#: group(1) 是变量名，group(2) 是冒号/分隔符之后的修饰段（可能为空）。
REF = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)([^}]*)\}")
#: `.env.example` 的条目（**含注释行** —— 模板里可选变量是注释形态）
ENTRY = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*\s*=")


def compose_files() -> list[pathlib.Path]:
    found = []
    for pattern in ("docker-compose*.yml", "docker-compose*.yaml", "*/docker-compose*.yml",
                    "*/docker-compose*.yaml"):
        for p in ROOT.glob(pattern):
            if "node_modules" in p.parts or "vendor" in p.parts or ".git" in p.parts:
                continue
            if p not in found:
                found.append(p)
    return sorted(found)


def has_default(modifier: str) -> bool:
    """`${VAR:-x}` / `${VAR-x}` 有回退值；`${VAR}` / `${VAR:?…}` 没有。"""
    return modifier.startswith(":-") or modifier.startswith("-")


def main() -> int:
    files = compose_files()
    if not files:
        print("守卫自身失效：没找到 docker-compose 文件")
        return 1

    required: dict[str, set[str]] = {}
    seen_refs = 0
    for p in files:
        for m in REF.finditer(p.read_text(encoding="utf-8", errors="replace")):
            seen_refs += 1
            if not has_default(m.group(2)):
                required.setdefault(m.group(1), set()).add(p.name)

    if not seen_refs:
        # 防失效：一条变量引用都没解析到 ⇒ 判据已经和 compose 的写法脱节了
        print("守卫自身失效：compose 里一条 `${VAR…}` 引用都没找到（判据已过期？）")
        return 1

    if not ENV_EXAMPLE.exists():
        print(f"守卫自身失效：找不到 {ENV_EXAMPLE}")
        return 1

    documented = set()
    for line in ENV_EXAMPLE.read_text(encoding="utf-8", errors="replace").splitlines():
        s = line.strip().lstrip("#").strip()
        if ENTRY.match(s):
            documented.add(s.split("=", 1)[0].strip())

    missing = sorted(set(required) - documented)
    if missing:
        print(f"compose 必填但 .env.example 没写：{len(missing)} 个")
        for name in missing:
            print(f"  [X] {name}  ← {', '.join(sorted(required[name]))}")
        print("\n修法：在 .env.example 的「compose 必填」区块补一行"
              "（可写成注释形态，与既有风格一致）")
        return 1

    if required:
        detail = f"（{'/'.join(sorted(required))}）"
    else:
        detail = "（当前 compose 全部变量都带默认值）"
    print(
        f"compose 必填变量全部有文档：{len(required)} 个{detail}；"
        f"共解析 {seen_refs} 处引用；.env.example 条目（含注释）{len(documented)} 个"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
