#!/usr/bin/env python3
"""Extract machine-readable contracts for the Rust rewrite.

Reads the existing Go gateway, Electron preload and Vue API client and writes
JSON under contracts/. --check compares against the files on disk.
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "contracts"

HTTP_RE = re.compile(
    r'\.(?:HandleFunc|Handle)\(\s*"(GET|POST|PUT|DELETE|PATCH|HEAD|OPTIONS)\s+([^"]+)"\s*,\s*([^\n]+)',
    re.M,
)
IPC_METHOD_RE = re.compile(
    r'(\w+)\s*:\s*(?:async\s*)?\([^)]*\)\s*=>\s*ipcRenderer\.(invoke|send|on)\(\s*[\'"](desktop:[^\'"]+)[\'"]',
    re.S,
)
IPC_ANY_RE = re.compile(r'ipcRenderer\.(invoke|send|on)\(\s*[\'"](desktop:[^\'"]+)[\'"]')
API_RE = re.compile(r'''['"`](/v1/[A-Za-z0-9_/{}$:.\-]+)''')


def write(name: str, data, check: bool) -> bool:
    target = OUT / name
    text = json.dumps(data, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    if check:
        if not target.exists() or target.read_text(encoding="utf-8") != text:
            print(f"DRIFT {name}")
            return False
        print(f"OK {name}")
        return True
    target.write_text(text, encoding="utf-8")
    print(f"wrote {name}")
    return True


def extract_http() -> list[dict]:
    rows: list[dict] = []
    for path in sorted((ROOT / "internal" / "api").glob("*.go")):
        if path.name.endswith("_test.go"):
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        mount = "/v1/admin" if path.name.startswith("admin") else ""
        for m in HTTP_RE.finditer(text):
            method, raw_path, handler = m.groups()
            line = text.count("\n", 0, m.start()) + 1
            if mount and not raw_path.startswith("/v1"):
                full = mount + raw_path
            else:
                full = raw_path
            rows.append({
                "method": method,
                "path": full,
                "source_path": raw_path,
                "mount": mount,
                "handler": handler.strip().rstrip(",")[:200],
                "file": path.relative_to(ROOT).as_posix(),
                "line": line,
            })
    rows.sort(key=lambda r: (r["path"], r["method"]))
    return rows


def extract_ipc() -> list[dict]:
    path = ROOT / "frontend-vue" / "electron" / "preload.cjs"
    text = path.read_text(encoding="utf-8", errors="replace")
    methods: dict[str, dict] = {}
    for m in IPC_METHOD_RE.finditer(text):
        name, call, channel = m.groups()
        methods.setdefault(channel, {"channel": channel, "method": name, "call": call})
    rows = []
    for channel in sorted(set(c for _, c in IPC_ANY_RE.findall(text)) | set(methods)):
        row = methods.get(channel, {"channel": channel, "method": None, "call": None})
        rows.append(row)
    return rows


def extract_api_paths() -> list[str]:
    paths: set[str] = set()
    for path in (ROOT / "frontend-vue" / "src" / "api").rglob("*.ts"):
        text = path.read_text(encoding="utf-8", errors="replace")
        for found in API_RE.findall(text):
            paths.add(found.rstrip("/"))
    return sorted(paths)


def extract_sse() -> dict:
    versioned = json.loads((OUT / "versioned.json").read_text(encoding="utf-8"))
    return {
        "contract": versioned.get("contract"),
        "version": versioned.get("version"),
        "families": versioned.get("families", {}),
    }


def main() -> int:
    check = "--check" in sys.argv[1:]
    OUT.mkdir(exist_ok=True)
    http = extract_http()
    ipc = extract_ipc()
    api = extract_api_paths()
    sse = extract_sse()
    index = {
        "generated_by": "scripts/extract_contracts.py",
        "sources": {
            "http": "internal/api/*.go (HandleFunc/Handle)",
            "ipc": "frontend-vue/electron/preload.cjs",
            "frontend_api": "frontend-vue/src/api/**/*.ts",
            "sse": "contracts/versioned.json",
        },
        "counts": {
            "http_routes": len(http),
            "desktop_ipc": len(ipc),
            "frontend_api_paths": len(api),
            "sse_families": len(sse["families"]),
        },
    }
    ok = True
    for name, data in (
        ("http-routes.json", http),
        ("desktop-ipc.json", ipc),
        ("frontend-api-paths.json", api),
        ("sse-families.json", sse),
        ("contract-index.json", index),
    ):
        ok = write(name, data, check) and ok
    print(json.dumps(index["counts"], ensure_ascii=False, indent=2))
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
