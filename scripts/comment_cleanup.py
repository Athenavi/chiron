#!/usr/bin/env python3
"""Comment audit and dry-run cleanup for the Rust rewrite.

Default is read-only: it writes JSON/Markdown reports and unified diffs to
--report-dir. Pass --apply to rewrite files (whole-line comments only).
"""
from __future__ import annotations

import argparse
import ast
import difflib
import io
import json
import re
import subprocess
import tokenize
from dataclasses import asdict, dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SELF = Path(__file__).resolve()

EXCLUDE_DIRS = {
    ".git", ".hg", ".svn", "node_modules", "vendor", "target", "dist", "build",
    "coverage", ".venv", "venv", "__pycache__", "bundled", "market", "licenses",
    "public", "docs",
}
CODE_EXT = {
    ".go": "go", ".py": "python", ".ts": "ts", ".tsx": "ts", ".js": "ts",
    ".cjs": "ts", ".mjs": "ts", ".vue": "vue", ".rs": "rust",
}

re_template = re.compile(r"<template[^>]*>(.*?)</template>", re.S)
re_html_comment = re.compile(r"<!--.*?-->", re.S)
re_script = re.compile(r"<script[^>]*>(.*?)</script>", re.S)
re_style = re.compile(r"<style[^>]*>(.*?)</style>", re.S)
re_css_comment = re.compile(r"/\*.*?\*/", re.S)

KEEP_MARKERS = (
    "go:build", "go:generate", "go:embed", "go:linkname", "go:noescape",
    "go:nosplit", "go:nowritebarrier", "go:systemstack", "go:uintptrescapes",
    "go:registerparams", "go:wasmimport", "go:wasmexport", "//export",
    "//line ", "//nolint", "+build", "#cgo", "#include", "#define", "#if",
    "#!", "coding:", "type: ignore", "noqa", "fmt:", "isort:", "pragma",
    "pylint:", "ruff:", "mypy:", "pyright:", "nosec", "coverage:",
    "eslint-", "prettier-", "@ts-", "@__pure__", "vite-ignore",
    "webpackchunkname", "istanbul ignore", "c8 ignore", "@preserve",
    "@license", "spdx-license-identifier", "copyright", "licensed under",
)


@dataclass
class Comment:
    path: str
    start_line: int
    end_line: int
    kind: str
    text: str
    keep: bool = False
    reason: str = ""
    inline: bool = False


def keep_reason(text: str) -> str:
    low = text.lower()
    for marker in KEEP_MARKERS:
        if marker in low:
            return marker
    return ""


def iter_files() -> list[Path]:
    try:
        out = subprocess.run(
            ["git", "ls-files", "-z"], cwd=ROOT, check=True, capture_output=True
        ).stdout.decode("utf-8")
        names = [n for n in out.split("\0") if n]
    except Exception:
        names = [str(p.relative_to(ROOT)) for p in ROOT.rglob("*") if p.is_file()]
    files: list[Path] = []
    for name in names:
        rel = Path(name)
        if rel.suffix.lower() not in CODE_EXT:
            continue
        if any(part in EXCLUDE_DIRS for part in rel.parts):
            continue
        if "tests" in rel.parts and "fixtures" in rel.parts:
            continue
        path = ROOT / rel
        if path.resolve() == SELF or not path.is_file():
            continue
        files.append(rel)
    return sorted(files)


def scan_go(text: str) -> list[Comment]:
    out: list[Comment] = []
    i, line, n = 0, 1, len(text)
    while i < n:
        ch = text[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch in ('"', "'", "`"):
            quote = ch
            i += 1
            while i < n:
                if quote != "`" and text[i] == "\\":
                    i += 2
                    continue
                if text[i] == quote:
                    i += 1
                    break
                if text[i] == "\n":
                    line += 1
                i += 1
            continue
        if text.startswith("//", i):
            end = text.find("\n", i)
            end = n if end < 0 else end
            raw = text[i:end]
            inline = bool(text[text.rfind("\n", 0, i) + 1:i].strip())
            out.append(Comment("", line, line, "line", raw.rstrip(), inline=inline))
            i = end
            continue
        if text.startswith("/*", i):
            end = text.find("*/", i + 2)
            end = n - 2 if end < 0 else end
            raw = text[i:end + 2]
            inline = bool(text[text.rfind("\n", 0, i) + 1:i].strip())
            out.append(Comment("", line, line + raw.count("\n"), "block", raw.rstrip(), inline=inline))
            line += raw.count("\n")
            i = end + 2
            continue
        i += 1
    return out


def scan_python(text: str) -> list[Comment]:
    out: list[Comment] = []
    try:
        for tok in tokenize.generate_tokens(io.StringIO(text).readline):
            if tok.type == tokenize.COMMENT:
                out.append(Comment("", tok.start[0], tok.end[0], "line", tok.string.rstrip()))
    except (tokenize.TokenError, IndentationError, SyntaxError):
        pass
    try:
        tree = ast.parse(text)
    except SyntaxError:
        return out
    for node in ast.walk(tree):
        if not isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
            continue
        body = getattr(node, "body", [])
        if not body:
            continue
        first = body[0]
        if isinstance(first, ast.Expr) and isinstance(first.value, ast.Constant) and isinstance(first.value.value, str):
            out.append(Comment("", first.lineno, first.end_lineno or first.lineno, "docstring",
                               first.value.value.strip()[:120], keep=True, reason="docstring"))
    return out


def scan_c_like(text: str) -> list[Comment]:
    out: list[Comment] = []
    i, line, n = 0, 1, len(text)
    while i < n:
        ch = text[i]
        if ch == "\n":
            line += 1
            i += 1
            continue
        if ch in ('"', "'", "`"):
            quote = ch
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                    continue
                if text[i] == quote:
                    i += 1
                    break
                if text[i] == "\n":
                    line += 1
                i += 1
            continue
        if text.startswith("//", i):
            end = text.find("\n", i)
            end = n if end < 0 else end
            raw = text[i:end]
            inline = bool(text[text.rfind("\n", 0, i) + 1:i].strip())
            out.append(Comment("", line, line, "line", raw.rstrip(), inline=inline))
            i = end
            continue
        if text.startswith("/*", i):
            end = text.find("*/", i + 2)
            end = n - 2 if end < 0 else end
            raw = text[i:end + 2]
            inline = bool(text[text.rfind("\n", 0, i) + 1:i].strip())
            out.append(Comment("", line, line + raw.count("\n"), "block", raw.rstrip(), inline=inline))
            line += raw.count("\n")
            i = end + 2
            continue
        i += 1
    return out


def scan_vue(text: str) -> list[Comment]:
    out: list[Comment] = []
    for match in re_template.finditer(text):
        base = text.count("\n", 0, match.start(1))
        body = match.group(1)
        for cm in re_html_comment.finditer(body):
            start = base + body.count("\n", 0, cm.start())
            out.append(Comment("", start, start + cm.group(0).count("\n"), "template", cm.group(0).strip()))
    for match in re_script.finditer(text):
        base = text.count("\n", 0, match.start(1))
        for c in scan_c_like(match.group(1)):
            c.start_line += base
            c.end_line += base
            out.append(c)
    for match in re_style.finditer(text):
        base = text.count("\n", 0, match.start(1))
        body = match.group(1)
        for cm in re_css_comment.finditer(body):
            start = base + body.count("\n", 0, cm.start())
            out.append(Comment("", start, start + cm.group(0).count("\n"), "block", cm.group(0).strip()))
    return out


def scan_file(rel: Path) -> list[Comment]:
    text = rel.read_text(encoding="utf-8", errors="replace")
    lang = CODE_EXT[rel.suffix.lower()]
    if lang == "go":
        comments = scan_go(text)
    elif lang == "python":
        comments = scan_python(text)
    elif lang == "vue":
        comments = scan_vue(text)
    else:
        comments = scan_c_like(text)
    for c in comments:
        c.path = rel.as_posix()
        if not c.keep:
            reason = keep_reason(c.text)
            if reason:
                c.keep = True
                c.reason = reason
    return comments


def build_clean_text(text: str, comments: list[Comment]) -> tuple[str, int]:
    lines = text.splitlines(keepends=True)
    remove: set[int] = set()
    for c in comments:
        if c.keep or c.kind == "docstring" or c.inline:
            continue
        for no in range(c.start_line, c.end_line + 1):
            remove.add(no)
    kept = [line for no, line in enumerate(lines, start=1) if no not in remove]
    return "".join(kept), len(remove)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--report-dir", type=Path, required=True)
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--top", type=int, default=25)
    args = parser.parse_args()

    report_dir: Path = args.report_dir
    patch_dir = report_dir / "patches"
    report_dir.mkdir(parents=True, exist_ok=True)
    patch_dir.mkdir(parents=True, exist_ok=True)

    files = iter_files()
    records: list[Comment] = []
    per_file: dict[str, dict[str, int]] = {}
    total_lines = 0
    for rel in files:
        try:
            text = rel.read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        comments = scan_file(rel)
        records.extend(comments)
        total_lines += text.count("\n") + 1
        removable = sum(1 for c in comments if not c.keep and c.kind != "docstring" and not c.inline)
        per_file[rel.as_posix()] = {
            "comments": len(comments),
            "removable": removable,
            "kept": sum(1 for c in comments if c.keep),
            "docstrings": sum(1 for c in comments if c.kind == "docstring"),
            "inline": sum(1 for c in comments if c.inline),
        }
        clean, removed = build_clean_text(text, comments)
        if removed and clean != text:
            diff = difflib.unified_diff(
                text.splitlines(keepends=True), clean.splitlines(keepends=True),
                fromfile=rel.as_posix(), tofile=rel.as_posix() + " (cleaned)",
            )
            (patch_dir / (rel.as_posix().replace("/", "__") + ".diff")).write_text(
                "".join(diff), encoding="utf-8",
            )

    by_lang: dict[str, dict[str, int]] = {}
    for c in records:
        lang = CODE_EXT.get(Path(c.path).suffix.lower(), "other")
        bucket = by_lang.setdefault(lang, {"comments": 0, "removable": 0, "kept": 0, "inline": 0})
        bucket["comments"] += 1
        if c.keep:
            bucket["kept"] += 1
        elif c.kind != "docstring" and not c.inline:
            bucket["removable"] += 1
        if c.inline:
            bucket["inline"] += 1

    summary = {
        "files": len(files),
        "lines": total_lines,
        "comments": len(records),
        "removable_whole_line": sum(1 for c in records if not c.keep and c.kind != "docstring" and not c.inline),
        "kept_tool_directives": sum(1 for c in records if c.keep and c.kind != "docstring"),
        "docstrings": sum(1 for c in records if c.kind == "docstring"),
        "inline_skipped": sum(1 for c in records if c.inline),
        "by_language": by_lang,
    }

    (report_dir / "report.json").write_text(
        json.dumps({"summary": summary, "files": per_file, "comments": [asdict(c) for c in records]},
                   ensure_ascii=False, indent=2),
        encoding="utf-8",
    )

    lines = ["# Comment cleanup audit", "", "## Summary", ""]
    for key, value in summary.items():
        if key != "by_language":
            lines.append(f"- {key}: {value}")
    lines += ["", "## By language", "", "| language | comments | removable | kept | inline |",
              "|---|---:|---:|---:|---:|"]
    for lang, b in sorted(by_lang.items()):
        lines.append(f"| {lang} | {b['comments']} | {b['removable']} | {b['kept']} | {b['inline']} |")
    lines += ["", f"## Top {args.top} files by removable comments", "",
              "| file | comments | removable | kept |", "|---|---:|---:|---:|"]
    for path, b in sorted(per_file.items(), key=lambda kv: kv[1]["removable"], reverse=True)[:args.top]:
        lines.append(f"| {path} | {b['comments']} | {b['removable']} | {b['kept']} |")
    (report_dir / "report.md").write_text("\n".join(lines) + "\n", encoding="utf-8")

    if args.apply:
        applied = 0
        for rel in files:
            text = rel.read_text(encoding="utf-8", errors="replace")
            clean, _ = build_clean_text(text, scan_file(rel))
            if clean != text:
                rel.write_text(clean, encoding="utf-8")
                applied += 1
        print(f"applied to {applied} files")

    print(json.dumps(summary, ensure_ascii=False, indent=2))
    print(f"report: {report_dir}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
