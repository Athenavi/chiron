#!/usr/bin/env python3
"""CI 门禁存在性检查（PRD 9.3 / H18）。

为什么需要它：H18 的核心抱怨不是"某条检查红了"，而是"这条检查**可以不存在**"——
lint 步骤缺失、跨 OS job 缺失、sandbox-service / PageIndex 没有 job，CI 依然一片绿。
那种失败模式在任何一次运行里都看不出来，只能在**配置层**核对。

本脚本读 `.github/workflows/ci.yml`，按"必须存在的门禁"逐条断言，并把结果打印成
可粘贴的证据。它是**纯静态**的：不联网、不跑构建，因此可以放进任何门禁流水线的前置。

判定口径：

* 匹配前先剥掉**整行注释**。注释里引用 `gofmt -l` / `-race` 这类字面量不算门禁——
  否则"把 step 删掉、注释留住"照样让自检变绿，而这正是本脚本要堵的假通过。
* job 断言只在 `jobs:` 段的**一层键**里找，不是全文撞名字。
* `.go-version` 必须是补丁级版本，否则"固定版本"这句话本身没落地。

退出码：

* 0 = PASS，所有门禁都在；
* 1 = FAIL，有缺项或结构问题（含 `jobs:` 段解析为空这种"判据失效"）。

**没有 SKIP 档**：这是纯静态文件断言，不存在"环境不具备"；把"没查"映射成 SKIP
就等于开了一条静默放行的路（与 `check_licenses.py` 的 2=SKIP 不同，那里取证确实
依赖本机产物）。调用方按 0/非 0 判定即可。

用法：
    python scripts/check_ci_gates.py            # 通过 exit 0，缺项 exit 1
"""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CI = ROOT / ".github" / "workflows" / "ci.yml"
GO_VERSION = ROOT / ".go-version"

#: 必须出现在 CI 里的 step / 工具口径。每项 = (说明, 正则)。
#: 正则都写得**具体**（带命令、版本段或归档名），避免"注释里提了一嘴"就算通过 ——
#: 匹配前还会剥掉整行注释，见 strip_comments。
GATES: list[tuple[str, str]] = [
    ("Go 版本从 .go-version 取（不跟 go.mod 的次要版本漂移）", r"go-version-file:\s*\.go-version"),
    ("gofmt 门禁（干净才通过）", r"gofmt -l"),
    ("golangci-lint（版本显式固定）", r"GOLANGCI_LINT_VERSION:\s*v?\d+\.\d+\.\d+"),
    ("govulncheck（版本显式固定）", r"GOVULNCHECK_VERSION:\s*v?\d+\.\d+\.\d+"),
    ("go test -race（并发重的包）", r"go test[^\n]*-race"),
    ("单元测试跳过 Live/Diag 的口径", r"-skip 'Live\|Diag'"),
    ("跨 OS job（Windows）", r"runs-on:\s*windows-latest"),
    # 钉住**行为**（扫描 pytest 的 skipped 行并失败），不钉报错文案：
    # 文案改一次措辞不该让门禁自检红，而 `grep -qE '^[0-9]+ skipped'` 被删掉才是真缺失。
    ("沙箱隔离用例不许静默 skip", r"-qE '\^\[0-9\]\+ skipped'"),
    # ── H21：文档必须被 CI 守住 ──
    ("文档断链检查", r"run:\s*python scripts/check_doc_links\.py"),
    ("Markdown 表格结构检查", r"run:\s*python scripts/check_md_tables\.py"),
    # ── L29：供应链 ──
    ("pip-audit（版本显式固定）", r"pip-audit==\d+\.\d+\.\d+"),
    ("SBOM 工具（syft，版本显式固定）", r"anchore/syft/main/install\.sh[\s\S]{0,120}v\d+\.\d+\.\d+"),
    ("SBOM / 审计报告归档", r"supply-chain-reports"),
    ("镜像扫描（可修复 CRITICAL 阻塞）", r"--severity CRITICAL --exit-code 1"),
    # 自指：把 CI 里那一步删掉之后，本脚本在 CI 里就跑不到（自然也不会红），
    # 所以这条只在**另一个入口**上生效 —— `make check` / 本地直接运行。
    # 两个入口都接线的价值就在这里：删 CI step 会被 `make check` 抓住。
    ("门禁自检自身被 CI 调用", r"run:\s*python scripts/check_ci_gates\.py"),
]

#: 必须有独立 job 的服务 / 关注面。写成 job 名而不是"撞全文"：
#: 注释里提到 pageindex 不算，被删掉的 job 必须让这条红。
JOBS: list[str] = ["pageindex", "sandbox-service", "supply-chain"]


def strip_comments(text: str) -> str:
    """把**整行**注释替换成空行（行数不变，便于对照原文件）。

    只剥整行注释：行尾注释可能落在引号里（`run: echo "a # b"`），机械剥离会改语义；
    而假通过的来源恰好是"把命令抄进注释"的整行说明。
    """
    return "\n".join("" if line.lstrip().startswith("#") else line for line in text.splitlines())


def jobs_section(text: str) -> str:
    """`jobs:` 段的正文：`jobs:` 之后到下一个顶层键之前。"""
    start = re.search(r"^jobs:[ \t]*$", text, re.MULTILINE)
    if start is None:
        return ""
    rest = text[start.end():]
    end = re.search(r"^\S", rest, re.MULTILINE)
    return rest[:end.start()] if end else rest


def job_ids(text: str) -> set[str]:
    """`jobs:` 下缩进 2 空格的一层键 = job id（与仓内 workflow 的缩进一致）。"""
    return set(re.findall(r"""^ {2}["']?([A-Za-z0-9_-]+)["']?:[ \t]*$""", jobs_section(text), re.MULTILINE))


def main() -> int:
    problems: list[str] = []

    if not CI.is_file():
        print(f"[FAIL] 缺少 {CI.relative_to(ROOT)}")
        return 1
    text = strip_comments(CI.read_text(encoding="utf-8"))

    if not GO_VERSION.is_file():
        problems.append(".go-version 不存在（Go 门禁没有固定版本可依）")
    else:
        version = GO_VERSION.read_text(encoding="utf-8").strip()
        if not re.fullmatch(r"1\.\d+\.\d+", version):
            problems.append(f".go-version 内容不是补丁级版本：{version!r}")

    # 结构层先判：解析不到任何 job 说明判据本身失效，此时下面三条会对空集合"通过"。
    jobs = job_ids(text)
    if not jobs:
        problems.append("jobs: 段解析不到任何 job —— 判据失效（workflow 结构或 job 缩进变了？）")
    for job in JOBS:
        if job in jobs:
            print(f"[ OK ] 独立 job：{job}")
        else:
            problems.append(f"缺少独立 job：{job}（jobs: 段里没有这个键）")

    for label, pattern in GATES:
        if re.search(pattern, text, re.MULTILINE):
            print(f"[ OK ] {label}")
        else:
            problems.append(f"缺少门禁：{label}（正则 {pattern}）")

    if problems:
        print()
        for p in problems:
            print(f"[FAIL] {p}")
        return 1
    print(f"\n全部 {len(GATES) + len(JOBS)} 条 CI 门禁存在。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
