"""许可证收口守卫（LIC-1）：扫描生产依赖清单，报告阻断 / 未知许可证。

**为什么需要它**：`THIRD_PARTY_NOTICES.md` 是人工维护的清单，它能说明"现在有什么"，
但挡不住"新增依赖时顺手引入一个 GPL/AGPL/SSPL/Commons Clause，而没人发现"。这个脚本把
清单变成可执行门禁：每个生产依赖都必须能落到一条许可证证据上。

扫描范围（生产依赖，不含 dev/test extras）：
* `go.mod`
* `python-engine/requirements.txt`
* `pageindex-service/requirements.txt`
* `desktop-local/pyproject.toml`（只取 `[project].dependencies`）
* `bundled/zcode-plugins/manifest.json`

证据来源（按顺序）：
* Go：本机 `tmp/go-licenses.txt`（CSV：package,url,license）
* Python：本机 `tmp/python-licenses.json`（`pip-licenses --format=json`），
  否则退回当前解释器已安装包的 metadata（`importlib.metadata`）。
* 插件：`manifest.json` 自己的 `license` / `license_status` / `blocked_reason`。

判定：
* **BLOCKED**：命中 GPL / AGPL / SSPL / Commons Clause / Proprietary，退出 1；
* **UNKNOWN**：许可证字段为空、`UNKNOWN`、`NOASSERTION`、`OTHER` 等，退出 1；
* **SKIP**：没有证据（证据文件缺失、包不在证据里、未安装且无 metadata），退出 **2**
  —— "没查"不等于"通过"，所以不能当 0 处理；
* **EXCLUDED**：manifest 明确标记 blocked 且 `path=null`（不打包），只展示不计数；
* **OK**：有证据且未命中阻断规则。

用法：
    python scripts/check_licenses.py            # 人类可读报告
    python scripts/check_licenses.py --json     # 机器可读（退出码语义不变）
"""

from __future__ import annotations

import argparse
import csv
import importlib.metadata as importlib_metadata
import json
import pathlib
import re
import sys
import tomllib
from dataclasses import asdict, dataclass
from typing import Any

REPO = pathlib.Path(__file__).resolve().parent.parent

GO_MOD = "go.mod"
GO_EVIDENCE = pathlib.Path("tmp/go-licenses.txt")
PY_EVIDENCE = pathlib.Path("tmp/python-licenses.json")
PY_REQUIREMENTS = (
    "python-engine/requirements.txt",
    "pageindex-service/requirements.txt",
)
PY_PROJECT = "desktop-local/pyproject.toml"
PLUGIN_MANIFEST = "bundled/zcode-plugins/manifest.json"
OVERRIDES_FILE = pathlib.Path("licenses/overrides.json")


def load_overrides(root: pathlib.Path) -> dict[str, dict[str, str]]:
    """人工确认过的许可证映射（测试专用依赖 / 未安装但已核对的包）。

    只允许放**已核对上游 LICENSE** 的条目；新增条目必须在 `licenses/README.md`
    写明来源与核对日期，否则等同把 SKIP 偷改成 OK。
    """
    path = root / OVERRIDES_FILE
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {"go": {}, "python": {}}
    return {
        "go": {str(k): str(v) for k, v in (data.get("go") or {}).items()},
        "python": {str(k): str(v) for k, v in (data.get("python") or {}).items()},
    }


OVERRIDES = load_overrides(REPO)


#: `\bGPL` 不会误伤 `LGPL` / `AGPL`（前一个字符是单词字符，没有词边界）。
BLOCKED_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("AGPL", re.compile(r"\bAGPL(?:[- ]?v?[0-9](?:\.[0-9])?)?\b", re.IGNORECASE)),
    ("SSPL", re.compile(r"\bSSPL(?:[- ]?v?[0-9](?:\.[0-9])?)?\b", re.IGNORECASE)),
    ("GPL", re.compile(r"\bGPL(?:[- ]?v?[0-9](?:\.[0-9])?)?\b", re.IGNORECASE)),
    ("Commons Clause", re.compile(r"Commons\s+Clause", re.IGNORECASE)),
    ("Proprietary", re.compile(r"\bProprietary\b", re.IGNORECASE)),
)

#: 这些值等于"没有可用结论"，按 UNKNOWN 处理，而不是放行。
UNKNOWN_VALUES = {"", "unknown", "noassertion", "other", "none", "n/a"}

REQUIREMENT_RE = re.compile(
    r"^(?P<name>[A-Za-z0-9][A-Za-z0-9._-]*)"
    r"(?:\[[^\]]*\])?"
    r"\s*(?:==\s*(?P<version>[^\s;#]+))?"
)

STATUS_ORDER = ("BLOCKED", "UNKNOWN", "MISSING", "SKIP", "EXCLUDED", "OK")


@dataclass
class Finding:
    manifest: str
    package: str
    version: str
    license: str
    status: str
    reason: str = ""


def canonical(name: str) -> str:
    """PEP 503 归一：`PyJWT` / `py_jwt` / `py-jwt` 是同一个包。"""
    return re.sub(r"[-_.]+", "-", name or "").strip().lower()


def evaluate_license(value: Any) -> tuple[str, str]:
    """返回 ``(status, reason)``；只有 OK 与 BLOCKED/UNKNOWN 两种结论。"""
    text = "" if value is None else str(value).strip()
    if not text:
        return "UNKNOWN", "许可证字段为空"
    normalized = text.lower()
    if normalized in UNKNOWN_VALUES:
        return "UNKNOWN", f"无法识别的许可证值 {text!r}"
    for label, pattern in BLOCKED_PATTERNS:
        if pattern.search(text):
            return "BLOCKED", f"命中 {label}: {text}"
    return "OK", text


# ── Go ────────────────────────────────────────────────────────────────────


def parse_go_mod(path: pathlib.Path) -> list[tuple[str, str]]:
    modules: list[tuple[str, str]] = []
    in_block = False
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("//"):
            continue
        if line.startswith("require ("):
            in_block = True
            continue
        if in_block and line == ")":
            in_block = False
            continue
        if in_block:
            parts = line.split()
            if len(parts) >= 2:
                modules.append((parts[0], parts[1]))
        elif line.startswith("require "):
            parts = line[len("require ") :].split()
            if len(parts) >= 2:
                modules.append((parts[0], parts[1]))
    return modules


def load_go_evidence(root: pathlib.Path) -> list[tuple[str, str, str]] | None:
    path = root / GO_EVIDENCE
    if not path.is_file():
        return None
    rows: list[tuple[str, str, str]] = []
    with path.open(newline="", encoding="utf-8") as handle:
        for row in csv.reader(handle):
            if len(row) >= 3:
                rows.append((row[0].strip(), row[1].strip(), row[2].strip()))
    return rows


def check_go(root: pathlib.Path) -> list[Finding]:
    go_mod = root / GO_MOD
    if not go_mod.is_file():
        return [Finding(GO_MOD, "-", "", "", "MISSING", "清单不存在")]

    rows = load_go_evidence(root)
    findings: list[Finding] = []
    for module, version in parse_go_mod(go_mod):
        if rows is None:
            findings.append(
                Finding(
                    GO_MOD,
                    module,
                    version,
                    "",
                    "SKIP",
                    f"缺少证据文件 {GO_EVIDENCE.as_posix()}",
                )
            )
            continue

        matched = [
            row for row in rows if row[0] == module or row[0].startswith(f"{module}/")
        ]
        if not matched:
            override = OVERRIDES["go"].get(module)
            if override:
                status, reason = evaluate_license(override)
                findings.append(
                    Finding(
                        GO_MOD,
                        module,
                        version,
                        override,
                        status,
                        "" if status == "OK" else reason,
                    )
                )
                continue
            findings.append(
                Finding(
                    GO_MOD,
                    module,
                    version,
                    "",
                    "SKIP",
                    f"{GO_EVIDENCE.as_posix()} 未覆盖（通常是仅测试/未链接依赖）",
                )
            )
            continue

        licenses = sorted({row[2] for row in matched if row[2]})
        if not licenses:
            findings.append(
                Finding(GO_MOD, module, version, "", "UNKNOWN", "证据里许可证为空")
            )
            continue

        blocked: list[str] = []
        unknown: list[str] = []
        for license_text in licenses:
            status, reason = evaluate_license(license_text)
            if status == "BLOCKED":
                blocked.append(reason)
            elif status == "UNKNOWN":
                unknown.append(reason)

        joined = "; ".join(licenses)
        if blocked:
            findings.append(
                Finding(GO_MOD, module, version, joined, "BLOCKED", "; ".join(blocked))
            )
        elif unknown:
            findings.append(
                Finding(GO_MOD, module, version, joined, "UNKNOWN", "; ".join(unknown))
            )
        else:
            findings.append(Finding(GO_MOD, module, version, joined, "OK"))

    return findings


# ── Python ────────────────────────────────────────────────────────────────


def parse_requirement(line: str) -> tuple[str, str] | None:
    text = line.split("#", 1)[0].strip()
    if not text or text.startswith("-"):
        return None
    text = text.split(";", 1)[0].strip()  # 环境 marker
    if not text:
        return None
    match = REQUIREMENT_RE.match(text)
    if match is None:
        return None
    return match.group("name"), (match.group("version") or "")


def parse_requirements(path: pathlib.Path) -> list[tuple[str, str]]:
    requirements: list[tuple[str, str]] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        parsed = parse_requirement(line)
        if parsed is not None:
            requirements.append(parsed)
    return requirements


def parse_pyproject(path: pathlib.Path) -> list[tuple[str, str]]:
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    dependencies = data.get("project", {}).get("dependencies", [])
    requirements: list[tuple[str, str]] = []
    for dependency in dependencies:
        parsed = parse_requirement(str(dependency))
        if parsed is not None:
            requirements.append(parsed)
    return requirements


def load_python_evidence(root: pathlib.Path) -> dict[str, list[dict[str, Any]]] | None:
    path = root / PY_EVIDENCE
    if not path.is_file():
        return None
    raw = json.loads(path.read_text(encoding="utf-8"))
    index: dict[str, list[dict[str, Any]]] = {}
    for item in raw:
        name = canonical(str(item.get("Name", "")))
        if name:
            index.setdefault(name, []).append(item)
    return index


def installed_metadata() -> dict[str, list[dict[str, str]]]:
    """当前解释器里已安装包的许可证 metadata（JSON 证据缺失时的兜底）。"""
    index: dict[str, list[dict[str, str]]] = {}
    for distribution in importlib_metadata.distributions():
        try:
            metadata = distribution.metadata
            name = metadata.get("Name") or ""
            key = canonical(name)
            if not key:
                continue
            license_text = (
                metadata.get("License-Expression") or metadata.get("License") or ""
            )
            classifiers = [
                item
                for item in (metadata.get_all("Classifier") or [])
                if item.startswith("License ::")
            ]
            if not license_text and classifiers:
                license_text = "; ".join(classifiers)
            index.setdefault(key, []).append(
                {
                    "Name": name,
                    "Version": distribution.version or "",
                    "License": license_text,
                }
            )
        except Exception:  # pragma: no cover - 损坏的 dist-info 不应中断扫描
            continue
    return index


def lookup(
    index: dict[str, list[dict[str, Any]]], name: str, version: str
) -> dict[str, Any] | None:
    entries = index.get(canonical(name))
    if not entries:
        return None
    if version:
        for entry in entries:
            if str(entry.get("Version", "")) == version:
                return entry
    return entries[0]


def check_python_manifest(
    root: pathlib.Path,
    relative: str,
    requirements: list[tuple[str, str]],
    evidence: dict[str, list[dict[str, Any]]] | None,
    metadata: dict[str, list[dict[str, str]]],
) -> list[Finding]:
    findings: list[Finding] = []
    for name, version in requirements:
        entry = None
        source = ""
        if evidence is not None:
            entry = lookup(evidence, name, version)
            source = PY_EVIDENCE.as_posix()
        if entry is None:
            entry = lookup(metadata, name, version)
            source = "已安装 metadata"
        if entry is None:
            override = OVERRIDES["python"].get(canonical(name))
            if override:
                entry = {"License": override}
                source = "licenses/overrides.json"
        if entry is None:
            findings.append(
                Finding(
                    relative,
                    name,
                    version,
                    "",
                    "SKIP",
                    "无许可证证据（tmp/python-licenses.json 与已安装 metadata 均未命中）",
                )
            )
            continue

        license_text = str(entry.get("License") or "").strip()
        status, reason = evaluate_license(license_text)
        findings.append(
            Finding(
                relative,
                name,
                version,
                license_text,
                status,
                "" if status == "OK" else f"{reason}（来源：{source}）",
            )
        )
    return findings


# ── Bundled plugins ───────────────────────────────────────────────────────


def check_plugins(root: pathlib.Path) -> list[Finding]:
    path = root / PLUGIN_MANIFEST
    if not path.is_file():
        return [Finding(PLUGIN_MANIFEST, "-", "", "", "MISSING", "清单不存在")]

    data = json.loads(path.read_text(encoding="utf-8"))
    findings: list[Finding] = []
    for plugin in data.get("plugins", []):
        name = str(plugin.get("name", "?"))
        version = str(plugin.get("version", ""))
        license_text = str(plugin.get("license") or "")
        declared = str(plugin.get("license_status") or "")
        bundled = plugin.get("path") is not None

        if declared == "blocked":
            reason = str(plugin.get("blocked_reason") or "manifest 标记 blocked")
            if bundled:
                findings.append(
                    Finding(
                        PLUGIN_MANIFEST,
                        name,
                        version,
                        license_text,
                        "BLOCKED",
                        f"manifest 标记 blocked 且仍会打包：{reason}",
                    )
                )
            else:
                findings.append(
                    Finding(
                        PLUGIN_MANIFEST,
                        name,
                        version,
                        license_text,
                        "EXCLUDED",
                        f"未打包（{reason}）",
                    )
                )
            continue

        status, reason = evaluate_license(license_text)
        findings.append(
            Finding(
                PLUGIN_MANIFEST,
                name,
                version,
                license_text,
                status,
                "" if status == "OK" else reason,
            )
        )
    return findings


# ── 报告 ──────────────────────────────────────────────────────────────────


def render_text(findings: list[Finding]) -> None:
    current: str | None = None
    for finding in findings:
        if finding.manifest != current:
            current = finding.manifest
            print(f"\n=== {current} ===")
        version = f"@{finding.version}" if finding.version else ""
        license_text = finding.license or "-"
        line = f"[{finding.status:<8}] {finding.package}{version}  {license_text}"
        if finding.reason and finding.status != "OK":
            line += f"  ({finding.reason})"
        print(line)


def summarize(findings: list[Finding]) -> tuple[int, dict[str, int]]:
    counts = {status: 0 for status in STATUS_ORDER}
    for finding in findings:
        counts[finding.status] = counts.get(finding.status, 0) + 1

    failed = counts["BLOCKED"] + counts["UNKNOWN"]
    missing = counts["MISSING"] + counts["SKIP"]
    if failed:
        code = 1
    elif missing:
        code = 2
    else:
        code = 0
    return code, counts


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="扫描生产依赖清单的许可证")
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=REPO,
        help="仓库根目录（默认：脚本所在仓库）",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="以 JSON 输出（退出码语义不变）",
    )
    args = parser.parse_args(argv)
    root: pathlib.Path = args.root.resolve()

    findings: list[Finding] = []
    findings.extend(check_go(root))

    evidence = load_python_evidence(root)
    metadata = installed_metadata()
    for relative in PY_REQUIREMENTS:
        path = root / relative
        if not path.is_file():
            findings.append(Finding(relative, "-", "", "", "MISSING", "清单不存在"))
            continue
        findings.extend(
            check_python_manifest(
                root, relative, parse_requirements(path), evidence, metadata
            )
        )

    project = root / PY_PROJECT
    if project.is_file():
        findings.extend(
            check_python_manifest(
                root, PY_PROJECT, parse_pyproject(project), evidence, metadata
            )
        )
    else:
        findings.append(Finding(PY_PROJECT, "-", "", "", "MISSING", "清单不存在"))

    findings.extend(check_plugins(root))

    if args.json:
        print(
            json.dumps(
                [asdict(finding) for finding in findings],
                ensure_ascii=False,
                indent=2,
            )
        )
    else:
        render_text(findings)

    code, counts = summarize(findings)
    if not args.json:
        print(
            "\n汇总："
            + "，".join(f"{status}={count}" for status, count in counts.items())
        )
        if code == 0:
            print("RESULT: PASS（全部有证据且无阻断许可证）")
        elif code == 1:
            print("RESULT: FAIL（存在 BLOCKED/UNKNOWN 许可证）")
        else:
            print(
                "RESULT: SKIP（存在缺少证据的依赖 —— 不能视为通过；"
                "补齐 tmp/go-licenses.txt / tmp/python-licenses.json 或安装依赖后重跑）"
            )
    return code


if __name__ == "__main__":
    sys.exit(main())
