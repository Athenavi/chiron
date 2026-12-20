#!/usr/bin/env python3
"""输入护栏 Go/Python 同构检查。

对照的跨语言不变量（Go 是权威判定，Python 是保守镜像）：

- ``internal/api/security.go`` 的 ``InputSanitizer`` 注入模式表与
  ``python-engine/app/agent/guards.py`` 的 ``INJECTION_PATTERNS`` 必须逐条、
  同序一致；
- 同形字（homoglyph）正则一致；
- ``GuardDecision`` 的字段、JSON 标签与默认值一致，action / reason / 通知文案
  常量一致，保证两侧对同一输入给出同一份 allow / warn 裁决。

只解析源码，不启动 Go 进程、不 import 引擎，因此两侧工作区都能直接跑。

用法：
    python scripts/check_input_guard_parity.py

退出码 0 = 两侧一致；1 = 有漂移（打印差异）。
"""

from __future__ import annotations

import ast
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
GO_SECURITY = ROOT / "internal" / "api" / "security.go"
PY_GUARDS = ROOT / "python-engine" / "app" / "agent" / "guards.py"

_CONST_PAIRS: tuple[tuple[str, str], ...] = (
    ("GuardActionAllow", "GUARD_ACTION_ALLOW"),
    ("GuardActionWarn", "GUARD_ACTION_WARN"),
    ("GuardReasonInjection", "GUARD_REASON_INJECTION"),
    ("GuardReasonHomoglyph", "GUARD_REASON_HOMOGLYPH"),
    ("homoglyphDetectNotice", "_HOMOGLYPH_NOTICE"),
)


def _go_patterns(text: str) -> list[str]:
    patterns: list[str] = []
    in_block = False
    for line in text.splitlines():
        if not in_block:
            if re.search(r"\bpatterns\s*:=\s*\[\]string\{", line):
                in_block = True
            continue
        if line.strip() == "}":
            break
        patterns.extend(re.findall(r"`([^`]*)`", line))
    return patterns


def _py_patterns(tree: ast.Module) -> list[str]:
    for node in tree.body:
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            target = node.target.id
        elif isinstance(node, ast.Assign) and len(node.targets) == 1 and isinstance(node.targets[0], ast.Name):
            target = node.targets[0].id
        else:
            continue
        if target == "INJECTION_PATTERNS" and node.value is not None:
            value = ast.literal_eval(node.value)
            if isinstance(value, list):
                return [str(item) for item in value]
    return []


def _go_homoglyph(text: str) -> str | None:
    match = re.search(
        r'homoglyph\s*:=\s*regexp\.MustCompile\(("(?:[^"\\]|\\.)*")\)', text
    )
    if not match:
        return None
    return str(ast.literal_eval(match.group(1)))


def _py_homoglyph(tree: ast.Module) -> str | None:
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            target = node.targets[0]
            if isinstance(target, ast.Name) and target.id == "_HOMOGLYPH_RE":
                call = node.value
                if isinstance(call, ast.Call) and call.args:
                    return str(ast.literal_eval(call.args[0]))
    return None


def _go_decision_fields(text: str) -> tuple[list[str], dict[str, str]]:
    block = re.search(r"type GuardDecision struct \{(.*?)\n\}", text, re.S)
    if not block:
        return [], {}
    fields: list[str] = []
    tags: dict[str, str] = {}
    for line in block.group(1).splitlines():
        match = re.match(r"\s*([A-Za-z_][A-Za-z0-9_]*)\s+string\b(.*)$", line)
        if not match:
            continue
        name = match.group(1)
        fields.append(name)
        tag = re.search(r'json:"([^",]+)', match.group(2))
        if tag:
            tags[name] = tag.group(1)
    return fields, tags


def _py_decision_fields(tree: ast.Module) -> tuple[list[str], dict[str, str]]:
    for node in tree.body:
        if isinstance(node, ast.ClassDef) and node.name == "GuardDecision":
            fields: list[str] = []
            defaults: dict[str, str] = {}
            for stmt in node.body:
                if isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name):
                    name = stmt.target.id
                    fields.append(name)
                    if stmt.value is not None:
                        defaults[name] = name
            return fields, defaults
    return [], {}


def _py_string_constants(tree: ast.Module) -> dict[str, str]:
    out: dict[str, str] = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and len(node.targets) == 1:
            target = node.targets[0]
            if isinstance(target, ast.Name) and isinstance(node.value, ast.Constant) and isinstance(node.value.value,
                                                                                                    str):
                out[target.id] = node.value.value
    return out


def _py_decision_defaults(tree: ast.Module) -> dict[str, str]:
    for node in tree.body:
        if isinstance(node, ast.ClassDef) and node.name == "GuardDecision":
            defaults: dict[str, str] = {}
            for stmt in node.body:
                if not (isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name)):
                    continue
                if stmt.value is None:
                    continue
                if isinstance(stmt.value, ast.Constant) and isinstance(stmt.value.value, str):
                    defaults[stmt.target.id] = stmt.value.value
                else:
                    defaults[stmt.target.id] = "<non-literal>"
            return defaults
    return {}


def _go_string_constants(text: str) -> dict[str, str]:
    out: dict[str, str] = {}
    pattern = r"(?m)^\s*([A-Za-z_][A-Za-z0-9_]*)\s*=\s*\"((?:[^\"\\]|\\.)*)\""
    for name, raw in re.findall(pattern, text):
        if name in {go_name for go_name, _ in _CONST_PAIRS}:
            out[name] = str(ast.literal_eval(f'"{raw}"'))
    return out


def main() -> int:
    go_text = GO_SECURITY.read_text(encoding="utf-8")
    py_text = PY_GUARDS.read_text(encoding="utf-8")
    try:
        py_tree = ast.parse(py_text)
    except SyntaxError as exc:
        print(f"无法解析 {PY_GUARDS.relative_to(ROOT)}: {exc}")
        return 1

    errors: list[str] = []
    go_patterns = _go_patterns(go_text)
    py_patterns = _py_patterns(py_tree)
    if not go_patterns:
        errors.append("无法从 Go security.go 提取输入注入模式表")
    if len(go_patterns) != len(py_patterns):
        errors.append(
            f"注入模式数量不一致：Go={len(go_patterns)} Python={len(py_patterns)}"
        )
    for index, (go_pat, py_pat) in enumerate(zip(go_patterns, py_patterns, strict=False)):
        if go_pat != py_pat:
            errors.append(
                f"注入模式第 {index} 条漂移：\n  Go    : {go_pat!r}\n  Python: {py_pat!r}"
            )

    go_homo = _go_homoglyph(go_text)
    py_homo = _py_homoglyph(py_tree)
    if go_homo != py_homo:
        errors.append(f"同形字正则漂移：Go={go_homo!r} Python={py_homo!r}")

    go_fields, go_tags = _go_decision_fields(go_text)
    py_fields, py_seen = _py_decision_fields(py_tree)
    # Go 导出字段用 PascalCase，JSON 标签（小写）必须与 Python dataclass 字段同序同名。
    go_json_fields = [go_tags.get(field, field.lower()) for field in go_fields]
    if go_json_fields != py_fields:
        errors.append(
            f"GuardDecision JSON 字段顺序/名称漂移：Go={go_json_fields} Python={py_fields}"
        )

    go_consts = _go_string_constants(go_text)
    py_consts = _py_string_constants(py_tree)
    for go_name, py_name in _CONST_PAIRS:
        go_val = go_consts.get(go_name)
        py_val = py_consts.get(py_name)
        if go_val is None or py_val is None:
            errors.append(f"缺少护栏常量：Go {go_name}={go_val!r} Python {py_name}={py_val!r}")
        elif go_val != py_val:
            errors.append(f"护栏常量漂移：Go {go_name}={go_val!r} != Python {py_name}={py_val!r}")

    py_defaults = _py_decision_defaults(py_tree)
    for field in ("reason", "pattern"):
        if field in py_fields and py_defaults.get(field, "") != "":
            errors.append(f"GuardDecision.{field} Python 默认值必须为空串")

    if errors:
        print("输入护栏 Go/Python 同构检查失败：")
        for item in errors:
            print(f"- {item}")
        return 1

    print(
        "输入护栏 Go/Python 同构检查通过："
        f"{len(go_patterns)} 条注入模式、同形字正则、GuardDecision 字段与常量一致"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
