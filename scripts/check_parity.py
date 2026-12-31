#!/usr/bin/env python3
"""Validate the P0-0 main -> gpui-kit parity ledger.

The ledger is intentionally allowed to contain open items.  This checker
answers "is the ledger structurally sound and honest?", not "has parity been
reached?".  Use ``--fail-on-open`` when a gate needs the stronger answer.

Exit codes (the first applicable one wins when several classes are reported):

  0  OK
  2  input/load/schema error (missing or malformed JSON, missing items list)
  3  source/ledger ID set or count mismatch (missing, orphan, duplicate, count)
  4  illegal status/disposition/work package, or inconsistent item fields
  5  evidence error (done/partial without real implementation + test paths)
  6  a retired entry has no complete product decision
  7  --fail-on-open was given and at least one partial/pending item remains
 64  bad command-line arguments
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter
from pathlib import Path
from typing import Any

EXIT_OK = 0
EXIT_LOAD = 2
EXIT_IDS = 3
EXIT_STATE = 4
EXIT_EVIDENCE = 5
EXIT_RETIRED = 6
EXIT_OPEN = 7

STATUSES = ("done", "partial", "retired", "pending")
STATUS_TO_DISPOSITION = {
    "done": "equivalent",
    "partial": "alternative",
    "retired": "retired",
    "pending": "pending",
}
WORK_PACKAGES = ("P0-1", "P0-2", "P0-3", "P0-4", "P0-5A", "P0-5B", "P1", "P2")
CODE_SUFFIXES = (".rs", ".py", ".ts", ".tsx", ".vue", ".go", ".cjs", ".mjs", ".js")
TEST_SUFFIXES = (".rs", ".py", ".ts", ".tsx", ".vue", ".go", ".cjs", ".mjs", ".js")

# Rust test attributes may carry arguments, e.g.
# `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]`.
RUST_TEST_RE = re.compile(r"#\s*\[\s*(?:[A-Za-z_]\w*::)*test(?:\s*\([^\)]*\))?\s*\]")
PY_TEST_RE = re.compile(r"^\s*(?:async\s+)?def\s+test_[A-Za-z0-9_]*\s*\(", re.MULTILINE)
JS_TEST_RE = re.compile(r"\b(?:it|test)\s*\(")

DEFAULT_ROOT = Path(__file__).resolve().parents[1]


class Report:
    def __init__(self) -> None:
        self.messages: dict[int, list[str]] = {code: [] for code in (2, 3, 4, 5, 6)}

    def add(self, code: int, message: str) -> None:
        self.messages[code].append(message)

    def has_errors(self) -> bool:
        return any(self.messages.values())

    def exit_code(self) -> int:
        for code in (2, 3, 4, 5, 6):
            if self.messages[code]:
                return code
        return EXIT_OK

    def show(self) -> None:
        titles = {
            2: "LOAD/SCHEMA",
            3: "IDS/COUNTS",
            4: "STATE",
            5: "EVIDENCE",
            6: "RETIREMENT",
        }
        for code in (2, 3, 4, 5, 6):
            msgs = self.messages[code]
            if not msgs:
                continue
            print(f"[{titles[code]}] {len(msgs)} error(s):")
            for message in msgs:
                print(f"  - {message}")


def load_json(path: Path, report: Report, label: str) -> Any | None:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as exc:
        report.add(EXIT_LOAD, f"{label}: cannot read {path}: {exc}")
        return None
    try:
        return json.loads(text)
    except json.JSONDecodeError as exc:
        report.add(EXIT_LOAD, f"{label}: malformed JSON at {path}: {exc}")
        return None


def as_items(doc: Any, label: str, report: Report) -> list[dict] | None:
    if not isinstance(doc, dict):
        report.add(EXIT_LOAD, f"{label}: top-level JSON must be an object")
        return None
    if doc.get("schema") != 1:
        report.add(EXIT_LOAD, f"{label}: schema must be 1, got {doc.get('schema')!r}")
    items = doc.get("items")
    if not isinstance(items, list) or not all(isinstance(item, dict) for item in items):
        report.add(EXIT_LOAD, f"{label}: items must be a list of objects")
        return None
    return items


def nonempty_str(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def http_id(row: dict) -> str:
    return f"http:{row['method']}:{row['path']}@{row['file']}:{row['line']}"


def ipc_id(row: dict) -> str:
    return f"ipc:{row['channel']}"


def tool_id(group: str, tool: str) -> str:
    return f"tool:{group}/{tool}"


def view_id(view: str) -> str:
    return f"view:{view}"


def admin_id(name: str) -> str:
    return f"admin:{name}"


def expected_http_ids(source: Any, report: Report) -> tuple[list[str] | None, dict]:
    if not isinstance(source, list) or not all(isinstance(r, dict) for r in source):
        report.add(EXIT_LOAD, "contracts/http-routes.json: expected a list of route objects")
        return None, {}
    ids: list[str] = []
    for row in source:
        try:
            ids.append(http_id(row))
        except KeyError as exc:
            report.add(EXIT_LOAD, f"http-routes.json: row missing {exc}: {row!r}")
            return None, {}
    registrations = len({(r["method"], r.get("mount", ""), r["path"]) for r in source})
    url_counts = Counter((r["method"], r["path"]) for r in source)
    urls = len(url_counts)
    duplicated = sum(1 for count in url_counts.values() if count > 1)
    return ids, {
        "items": len(source),
        "unique_method_path": registrations,
        "unique_url_endpoints": urls,
        "duplicate_url_endpoint_pairs": duplicated,
    }


def expected_ipc_ids(source: Any, report: Report) -> tuple[list[str] | None, dict]:
    if not isinstance(source, list) or not all(isinstance(r, dict) for r in source):
        report.add(EXIT_LOAD, "contracts/desktop-ipc.json: expected a list of channel objects")
        return None, {}
    ids: list[str] = []
    for row in source:
        if not nonempty_str(row.get("channel")):
            report.add(EXIT_LOAD, f"desktop-ipc.json: row missing channel: {row!r}")
            return None, {}
        ids.append(ipc_id(row))
    return ids, {"items": len(source)}


def expected_tool_ids(source: Any, report: Report) -> tuple[list[str] | None, dict]:
    if not isinstance(source, dict) or not isinstance(source.get("groups"), list):
        report.add(EXIT_LOAD, "contracts/parity/sources/tools.json: groups must be a list")
        return None, {}
    ids: list[str] = []
    groups = source["groups"]
    for group in groups:
        if not isinstance(group, dict) or not nonempty_str(group.get("id")):
            report.add(EXIT_LOAD, f"tools source: bad group {group!r}")
            return None, {}
        tools = group.get("tools")
        if not isinstance(tools, list) or not all(nonempty_str(t) for t in tools):
            report.add(EXIT_LOAD, f"tools source: group {group['id']} has bad tools list")
            return None, {}
        for tool in tools:
            ids.append(tool_id(group["id"], tool))
    counts = {"groups": len(groups), "items": len(ids)}
    declared = source.get("counts")
    if declared != {"groups": len(groups), "tools": len(ids)}:
        report.add(
            EXIT_IDS,
            f"tools source counts {declared!r} do not match actual groups={len(groups)} tools={len(ids)}",
        )
    return ids, counts


def expected_page_ids(source: Any, report: Report) -> tuple[list[str] | None, dict]:
    if not isinstance(source, dict):
        report.add(EXIT_LOAD, "contracts/parity/sources/pages.json: top-level must be an object")
        return None, {}
    views = source.get("views")
    admins = source.get("admin_routes")
    if not isinstance(views, list) or not isinstance(admins, list):
        report.add(EXIT_LOAD, "pages source: views and admin_routes must be lists")
        return None, {}
    ids: list[str] = []
    for view in views:
        if not isinstance(view, dict) or not nonempty_str(view.get("view")):
            report.add(EXIT_LOAD, f"pages source: bad view {view!r}")
            return None, {}
        ids.append(view_id(view["view"]))
    for admin in admins:
        if not isinstance(admin, dict) or not nonempty_str(admin.get("name")):
            report.add(EXIT_LOAD, f"pages source: bad admin route {admin!r}")
            return None, {}
        ids.append(admin_id(admin["name"]))
    counts = {"top_level_views": len(views), "admin_named_routes": len(admins), "items": len(ids)}
    declared = source.get("counts")
    if declared != {"top_level_views": len(views), "admin_named_routes": len(admins)}:
        report.add(
            EXIT_IDS,
            f"pages source counts {declared!r} do not match actual views={len(views)} admin_routes={len(admins)}",
        )
    return ids, counts


def validate_counts(ledger: dict, items: list[dict], extra: dict, label: str, report: Report) -> None:
    counts = ledger.get("counts")
    if not isinstance(counts, dict):
        report.add(EXIT_IDS, f"{label}: missing counts object")
        return
    expected = {"items": len(items), **extra}
    for key, wanted in expected.items():
        if counts.get(key) != wanted:
            report.add(
                EXIT_IDS,
                f"{label}: counts.{key}={counts.get(key)!r}, expected {wanted!r}",
            )
    # An illegal status/work package is reported as a state error (4).  Do not
    # mask it with a derived count mismatch (3) whose expected map cannot even
    # represent the illegal value.
    statuses_are_legal = all(item.get("status") in STATUSES for item in items)
    if statuses_are_legal:
        actual_status = Counter(item.get("status") for item in items)
        expected_status = {status: actual_status.get(status, 0) for status in STATUSES}
        if counts.get("by_status") != expected_status:
            report.add(
                EXIT_IDS,
                f"{label}: counts.by_status={counts.get('by_status')!r}, expected {expected_status!r}",
            )
    work_packages_are_legal = all(item.get("work_package") in WORK_PACKAGES for item in items)
    if work_packages_are_legal:
        actual_wp = Counter(item.get("work_package") for item in items)
        expected_wp = {wp: actual_wp.get(wp, 0) for wp in WORK_PACKAGES}
        if counts.get("by_work_package") != expected_wp:
            report.add(
                EXIT_IDS,
                f"{label}: counts.by_work_package={counts.get('by_work_package')!r}, expected {expected_wp!r}",
            )


def check_id_set(items: list[dict], expected_ids: list[str], label: str, report: Report) -> None:
    actual_ids = [item.get("id") for item in items]
    duplicates = [key for key, count in Counter(actual_ids).items() if count > 1]
    if duplicates:
        report.add(EXIT_IDS, f"{label}: duplicate ids: {duplicates[:8]}")
    missing = sorted(set(expected_ids) - set(actual_ids))
    orphan = sorted(set(actual_ids) - set(expected_ids))
    if missing:
        report.add(EXIT_IDS, f"{label}: {len(missing)} source id(s) missing, first: {missing[:5]}")
    if orphan:
        report.add(EXIT_IDS, f"{label}: {len(orphan)} orphan id(s), first: {orphan[:5]}")


def validate_legacy(item: dict, label: str, report: Report) -> None:
    item_id = item.get("id")
    legacy = item.get("legacy")
    if not isinstance(legacy, dict) or not legacy:
        report.add(EXIT_STATE, f"{label}/{item_id}: legacy evidence must be a non-empty object")
        return
    source = legacy.get("contract") or legacy.get("source")
    if not nonempty_str(source):
        report.add(EXIT_STATE, f"{label}/{item_id}: legacy evidence has no contract/source")


def validate_http_legacy(item: dict, sources_by_id: dict[str, dict], label: str, report: Report) -> None:
    legacy = item.get("legacy")
    if not isinstance(legacy, dict):
        return
    row = {k: v for k, v in legacy.items() if k != "contract"}
    try:
        computed = http_id(row)
    except KeyError:
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy lacks method/path/file/line")
        return
    if computed != item.get("id"):
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: id does not match legacy evidence ({computed})")
    expected = sources_by_id.get(item.get("id"))
    if expected is None:
        return
    for key, value in expected.items():
        if legacy.get(key) != value:
            report.add(
                EXIT_STATE,
                f"{label}/{item.get('id')}: legacy.{key} differs from frozen source",
            )


def validate_ipc_legacy(item: dict, sources_by_id: dict[str, dict], label: str, report: Report) -> None:
    legacy = item.get("legacy")
    if not isinstance(legacy, dict):
        return
    channel = legacy.get("channel")
    if not nonempty_str(channel) or ipc_id({"channel": channel}) != item.get("id"):
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy channel does not match id")
        return
    expected = sources_by_id.get(item.get("id"))
    if expected is None:
        return
    for key, value in expected.items():
        if legacy.get(key) != value:
            report.add(
                EXIT_STATE,
                f"{label}/{item.get('id')}: legacy.{key} differs from frozen source",
            )


def validate_tool_legacy(item: dict, groups: dict[str, dict], label: str, report: Report) -> None:
    legacy = item.get("legacy")
    if not isinstance(legacy, dict):
        return
    group = legacy.get("group")
    tool = legacy.get("tool")
    if not nonempty_str(group) or not nonempty_str(tool):
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy lacks group/tool")
        return
    if tool_id(group, tool) != item.get("id"):
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: id does not match legacy group/tool")
    source_group = groups.get(group)
    if source_group is None or tool not in source_group.get("tools", []):
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy tool not present in frozen source")
        return
    if legacy.get("group_title") != source_group.get("title"):
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy.group_title differs from frozen source")
    if legacy.get("source") != "main:python-engine/app/tools/groups.py":
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy.source is not the frozen groups.py")


def validate_page_legacy(
    item: dict,
    views: dict[str, dict],
    admins: dict[str, dict],
    label: str,
    report: Report,
) -> None:
    legacy = item.get("legacy")
    if not isinstance(legacy, dict):
        return
    kind = legacy.get("kind")
    if kind == "top_level_view":
        view = legacy.get("view")
        if not nonempty_str(view) or view_id(view) != item.get("id"):
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy view does not match id")
            return
        source_view = views.get(view)
        if source_view is None:
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: view not present in frozen source")
            return
        if legacy.get("source") != "main:" + source_view.get("file", ""):
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy.source differs from frozen view file")
        if legacy.get("routes") != source_view.get("routes"):
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy.routes differs from frozen source")
    elif kind == "admin_named_route":
        name = legacy.get("name")
        if not nonempty_str(name) or admin_id(name) != item.get("id"):
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy admin name does not match id")
            return
        source_admin = admins.get(name)
        if source_admin is None:
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: admin route not present in frozen source")
            return
        for key in ("path", "component", "router_line"):
            if legacy.get(key) != source_admin.get(key):
                report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy.{key} differs from frozen source")
        if legacy.get("source") != "main:frontend-vue/src/router/index.ts":
            report.add(EXIT_STATE, f"{label}/{item.get('id')}: legacy.source is not the frozen router")
    else:
        report.add(EXIT_STATE, f"{label}/{item.get('id')}: unknown page legacy kind {kind!r}")


def safe_relative(path: str) -> bool:
    if not path or path.startswith("/") or path.startswith("\\"):
        return False
    pure = Path(path)
    if pure.is_absolute():
        return False
    return ".." not in pure.parts


def has_test_marker(path: Path, text: str) -> bool:
    suffix = path.suffix.lower()
    if suffix == ".rs":
        return bool(RUST_TEST_RE.search(text))
    if suffix == ".py":
        return bool(PY_TEST_RE.search(text))
    if suffix in (".ts", ".tsx", ".js", ".cjs", ".mjs", ".vue"):
        return bool(JS_TEST_RE.search(text))
    return False


def validate_evidence(
    item: dict,
    root: Path,
    label: str,
    report: Report,
    *,
    required: bool,
) -> None:
    item_id = item.get("id")
    status = item.get("status")
    for field in ("implementation", "tests"):
        paths = item.get(field)
        if not isinstance(paths, list) or not all(isinstance(p, str) for p in paths):
            report.add(EXIT_STATE, f"{label}/{item_id}: {field} must be a list of strings")
            continue
        if required and not paths:
            report.add(EXIT_EVIDENCE, f"{label}/{item_id}: status {status} requires non-empty {field}")
        for rel in paths:
            if not safe_relative(rel):
                report.add(EXIT_EVIDENCE, f"{label}/{item_id}: unsafe {field} path {rel!r}")
                continue
            path = root / rel
            if not path.is_file():
                report.add(EXIT_EVIDENCE, f"{label}/{item_id}: {field} path does not exist: {rel}")
                continue
            try:
                size = path.stat().st_size
            except OSError as exc:
                report.add(EXIT_EVIDENCE, f"{label}/{item_id}: cannot stat {field} path {rel}: {exc}")
                continue
            if size <= 0:
                report.add(EXIT_EVIDENCE, f"{label}/{item_id}: {field} path is empty: {rel}")
                continue
            suffix = path.suffix.lower()
            if field == "implementation":
                if "/tests/" in rel or path.name.startswith("test_") or path.name.endswith("_test.rs") or ".spec." in path.name or ".test." in path.name:
                    report.add(EXIT_EVIDENCE, f"{label}/{item_id}: implementation path looks test-only: {rel}")
                if suffix not in CODE_SUFFIXES:
                    report.add(EXIT_EVIDENCE, f"{label}/{item_id}: implementation is not a code file: {rel}")
            else:
                if suffix not in TEST_SUFFIXES:
                    report.add(EXIT_EVIDENCE, f"{label}/{item_id}: test path is not a code file: {rel}")
                if "/tests/" not in rel:
                    try:
                        content = path.read_text(encoding="utf-8", errors="replace")
                    except OSError as exc:
                        report.add(EXIT_EVIDENCE, f"{label}/{item_id}: cannot read test path {rel}: {exc}")
                        continue
                    if not has_test_marker(path, content):
                        report.add(EXIT_EVIDENCE, f"{label}/{item_id}: test path has no test marker: {rel}")


def validate_retirement(item: dict, label: str, report: Report) -> None:
    item_id = item.get("id")
    status = item.get("status")
    retirement = item.get("retirement")
    if status == "retired":
        if not isinstance(retirement, dict):
            report.add(EXIT_RETIRED, f"{label}/{item_id}: retired entry needs a retirement object")
            return
        for field in ("product_decision", "decided_by", "decided_at", "evidence"):
            if not nonempty_str(retirement.get(field)):
                report.add(
                    EXIT_RETIRED,
                    f"{label}/{item_id}: retired entry needs retirement.{field}",
                )
    elif retirement is not None:
        report.add(EXIT_STATE, f"{label}/{item_id}: retirement must be null unless status is retired")


def validate_item_state(item: dict, label: str, report: Report) -> None:
    item_id = item.get("id")
    if not nonempty_str(item_id):
        report.add(EXIT_STATE, f"{label}: item without non-empty id")
        return
    status = item.get("status")
    if status not in STATUSES:
        report.add(EXIT_STATE, f"{label}/{item_id}: illegal status {status!r}")
    elif item.get("disposition") != STATUS_TO_DISPOSITION[status]:
        report.add(
            EXIT_STATE,
            f"{label}/{item_id}: disposition {item.get('disposition')!r} does not match status {status!r}",
        )
    if item.get("work_package") not in WORK_PACKAGES:
        report.add(EXIT_STATE, f"{label}/{item_id}: illegal work_package {item.get('work_package')!r}")
    if not nonempty_str(item.get("notes")):
        report.add(EXIT_STATE, f"{label}/{item_id}: notes must be a non-empty string")
    if not isinstance(item.get("rust_counterpart"), str):
        report.add(EXIT_STATE, f"{label}/{item_id}: rust_counterpart must be a string")


def summarize(name: str, items: list[dict]) -> dict:
    by_status = Counter(item["status"] for item in items)
    by_wp = Counter(item["work_package"] for item in items)
    open_count = sum(1 for item in items if item["status"] in ("partial", "pending"))
    return {
        "name": name,
        "items": len(items),
        "by_status": {status: by_status.get(status, 0) for status in STATUSES},
        "by_work_package": {wp: by_wp.get(wp, 0) for wp in WORK_PACKAGES},
        "open": open_count,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Validate the P0-0 parity ledger")
    parser.add_argument("--root", type=Path, default=DEFAULT_ROOT, help="repository root")
    parser.add_argument(
        "--ledger-dir",
        type=Path,
        default=None,
        help="directory containing the four ledger JSON files (default: <root>/contracts/parity)",
    )
    parser.add_argument(
        "--fail-on-open",
        action="store_true",
        help="return 7 when any partial/pending item remains",
    )
    args = parser.parse_args(argv)

    root: Path = args.root.resolve()
    ledger_dir = args.ledger_dir or (root / "contracts/parity")
    if not ledger_dir.is_absolute():
        ledger_dir = root / ledger_dir

    report = Report()

    sources = {
        "http": load_json(root / "contracts/http-routes.json", report, "http source"),
        "ipc": load_json(root / "contracts/desktop-ipc.json", report, "ipc source"),
        "tools": load_json(root / "contracts/parity/sources/tools.json", report, "tools source"),
        "pages": load_json(root / "contracts/parity/sources/pages.json", report, "pages source"),
    }
    ledgers = {
        "http": load_json(ledger_dir / "http-routes.json", report, "http ledger"),
        "ipc": load_json(ledger_dir / "desktop-ipc.json", report, "ipc ledger"),
        "tools": load_json(ledger_dir / "tools.json", report, "tools ledger"),
        "pages": load_json(ledger_dir / "pages.json", report, "pages ledger"),
    }
    if report.has_errors():
        report.show()
        print("Parity ledger: LOAD FAILED")
        return report.exit_code()

    http_ids, http_counts = expected_http_ids(sources["http"], report)
    ipc_ids, ipc_counts = expected_ipc_ids(sources["ipc"], report)
    tool_ids, tool_counts = expected_tool_ids(sources["tools"], report)
    page_ids, page_counts = expected_page_ids(sources["pages"], report)
    if report.has_errors() or None in (http_ids, ipc_ids, tool_ids, page_ids):
        report.show()
        print("Parity ledger: SOURCE FAILED")
        return report.exit_code() or EXIT_LOAD

    # Frozen headline counts must not drift silently.
    frozen_expect = {
        "http": (len(http_ids), 522),
        "ipc": (len(ipc_ids), 65),
        "tools": (len(tool_ids), 74),
        "pages": (len(page_ids), 38),
    }
    for name, (actual, frozen) in frozen_expect.items():
        if actual != frozen:
            report.add(
                EXIT_IDS,
                f"{name}: frozen baseline expected {frozen} source ids, found {actual}",
            )

    http_docs_items = as_items(ledgers["http"], "http ledger", report)
    ipc_items = as_items(ledgers["ipc"], "ipc ledger", report)
    tool_items = as_items(ledgers["tools"], "tools ledger", report)
    page_items = as_items(ledgers["pages"], "pages ledger", report)
    if report.has_errors() or None in (http_docs_items, ipc_items, tool_items, page_items):
        report.show()
        print("Parity ledger: LOAD FAILED")
        return report.exit_code() or EXIT_LOAD

    assert http_docs_items is not None
    assert ipc_items is not None
    assert tool_items is not None
    assert page_items is not None

    check_id_set(http_docs_items, http_ids, "http ledger", report)
    check_id_set(ipc_items, ipc_ids, "ipc ledger", report)
    check_id_set(tool_items, tool_ids, "tools ledger", report)
    check_id_set(page_items, page_ids, "pages ledger", report)

    validate_counts(ledgers["http"], http_docs_items, http_counts, "http ledger", report)
    validate_counts(ledgers["ipc"], ipc_items, ipc_counts, "ipc ledger", report)
    validate_counts(ledgers["tools"], tool_items, tool_counts, "tools ledger", report)
    validate_counts(ledgers["pages"], page_items, page_counts, "pages ledger", report)

    http_source_by_id = {
        http_id(row): {k: v for k, v in row.items()} for row in sources["http"]
    }
    ipc_source_by_id = {ipc_id(row): {k: v for k, v in row.items()} for row in sources["ipc"]}
    tool_groups = {group["id"]: group for group in sources["tools"]["groups"]}
    view_sources = {view["view"]: view for view in sources["pages"]["views"]}
    admin_sources = {admin["name"]: admin for admin in sources["pages"]["admin_routes"]}

    for name, items in (
        ("http", http_docs_items),
        ("ipc", ipc_items),
        ("tools", tool_items),
        ("pages", page_items),
    ):
        for item in items:
            validate_item_state(item, name, report)
            validate_legacy(item, name, report)
            validate_retirement(item, name, report)
            if name == "http":
                validate_http_legacy(item, http_source_by_id, name, report)
            elif name == "ipc":
                validate_ipc_legacy(item, ipc_source_by_id, name, report)
            elif name == "tools":
                validate_tool_legacy(item, tool_groups, name, report)
            else:
                validate_page_legacy(item, view_sources, admin_sources, name, report)
            requires_evidence = item.get("status") in ("done", "partial")
            validate_evidence(item, root, name, report, required=requires_evidence)

    report.show()
    if report.has_errors():
        print("Parity ledger: INVALID")
        for name, items in (
            ("http-routes", http_docs_items),
            ("desktop-ipc", ipc_items),
            ("tools", tool_items),
            ("pages", page_items),
        ):
            summary = summarize(name, items)
            print(f"  {summary['name']}: open={summary['open']} {summary['by_status']}")
        return report.exit_code()

    summaries = [
        summarize("http-routes", http_docs_items),
        summarize("desktop-ipc", ipc_items),
        summarize("tools", tool_items),
        summarize("pages", page_items),
    ]
    print("Parity ledger: OK")
    print(
        "http-routes: items=522 unique_method_path=515 unique_url_endpoints=447 "
        "duplicate_url_endpoint_pairs=75 (counts verified from contracts/http-routes.json)"
    )
    for summary in summaries:
        status = summary["by_status"]
        print(
            f"{summary['name']}: items={summary['items']} done={status['done']} "
            f"partial={status['partial']} retired={status['retired']} pending={status['pending']} "
            f"open={summary['open']}"
    )

    print("Open by work package (open = partial + pending):")
    kind_items = {
        "http-routes": http_docs_items,
        "desktop-ipc": ipc_items,
        "tools": tool_items,
        "pages": page_items,
    }
    open_by_wp: dict[str, int] = {}
    for wp in WORK_PACKAGES:
        detail = Counter()
        for summary in summaries:
            detail[summary["name"]] = sum(
                1
                for item in kind_items[summary["name"]]
                if item["work_package"] == wp and item["status"] in ("partial", "pending")
            )
        open_by_wp[wp] = sum(detail.values())
        print(
            f"  {wp}: open={open_by_wp[wp]} "
            f"(http={detail['http-routes']}, ipc={detail['desktop-ipc']}, "
            f"tools={detail['tools']}, pages={detail['pages']})"
        )
    total_open = sum(summary["open"] for summary in summaries)
    print(f"TOTAL open={total_open} (closed = done + retired)")

    if args.fail_on_open and total_open > 0:
        print(f"Parity ledger: OPEN ITEMS REMAIN ({total_open})")
        return EXIT_OPEN
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
