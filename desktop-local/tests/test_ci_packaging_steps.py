"""钉住「发布流水线必须真的把 xerj、Chromium、ripgrep 与 cua-driver 装进安装包」。

**为什么值得写**：这几样东西的缺失方式都极安静。`frontend-vue/assets/{xerj,playwright-browsers,ripgrep,cua-driver}/`
都不进 git，CI checkout 上根本不存在；而
`electron-builder.yml` 对 `extraResources.from` 缺目录**只 warn 不报错**
（app-builder-lib `out/fileMatcher.js` 的 `statOrNull` 为 null 时直接 return）。
于是少跑一个 prepare 脚本，构建照样成功、安装包照样产出，只是里面没有它们 ——
用户装完发现"插件页写着内置 xerj，实际没有二进制"、"浏览器工具回退系统 Chrome"。

当时的真实原因有两条，都已修好，这里逐条钉住：

1. `desktop.yml` 只手动跑了 uv / python / redis 三个 prepare，漏了
   `prepare_browsers.py` 与 `prepare_xerj.py`（本地 `desktop:pack` 是串全的，
   CI 却是手写步骤 —— 两边一旦分叉就没人发现）；
2. 出包后的 `Verify packaged runtime assets` 只断言了 uv/python/redis，
   没有断言 xerj 与 chromium，所以残包能一路绿到发版。

判定口径参照 `check_ci_gates.py`：**先剥掉整行注释再断言**。否则"把命令抄进注释、
把 step 删掉"这种假通过照样绿，而这正是本测试要堵的东西。
"""

from __future__ import annotations

import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "desktop.yml"
BUILDER = REPO_ROOT / "frontend-vue" / "electron-builder.yml"


def _workflow_code() -> list[str]:
    """workflow 的行，整行注释替换成空行（行号与原文一致）。"""
    lines = WORKFLOW.read_text(encoding="utf-8").splitlines()
    return ["" if line.lstrip().startswith("#") else line for line in lines]


def _index_of(pattern: str) -> int:
    """第一个匹配该正则的**代码行**行号（0 基）。找不到就断言失败。"""
    for index, line in enumerate(_workflow_code()):
        if re.search(pattern, line):
            return index
    raise AssertionError(f"desktop.yml 里没有匹配 {pattern!r} 的步骤")


def _step_text(name: str) -> str:
    """取出某个 `- name:` 步骤的完整文本（到下一个同级 `- name:` 为止）。"""
    lines = _workflow_code()
    start = None
    for index, line in enumerate(lines):
        if re.fullmatch(rf"\s*-\s*name:\s*{re.escape(name)}\s*", line):
            start = index
            break
    assert start is not None, f"desktop.yml 里没有名为 {name!r} 的步骤"
    for end in range(start + 1, len(lines)):
        if re.match(r"\s*-\s*(name|uses):", lines[end]):
            return "\n".join(lines[start:end])
    return "\n".join(lines[start:])


def test_ci_runs_both_bundle_prepare_scripts_before_packaging():
    """四个 prepare 脚本都必须在 electron-builder 之前跑到。

    顺序是硬的：`extraResources` 在打包那一刻读目录，晚了就等于没跑。
    """
    pack = _index_of(r"electron-builder")
    for script in ("prepare_browsers.py", "prepare_xerj.py", "prepare_ripgrep.py", "prepare_cuadriver.py"):
        step = _index_of(rf"python scripts/{script}")
        assert step < pack, (
            f"{script} 排在 electron-builder 之后（步骤行 {step} vs {pack}）—— "
            "打包时才读目录，晚跑等于没跑"
        )


def test_ci_installs_playwright_before_prepare_browsers():
    """`prepare_browsers.py` 要 `import playwright` 并跑 `-m playwright install`。

    CI 的构建依赖是手写的最小集（不 `pip install -e .`），漏了 playwright 就会在
    prepare 步骤里 ImportError —— 或者更糟，脚本打印提示后返回 1，看起来像
    "浏览器装不上"，真实原因却是 CI 少装了一个包。
    """
    pip_line = ""
    for line in _workflow_code():
        if "pip install" in line:
            pip_line = line
            break
    assert pip_line, "desktop.yml 里没有 pip install 行"
    assert "playwright" in pip_line, (
        f"CI 构建依赖里没有 playwright，prepare_browsers.py 会 ImportError：{pip_line.strip()}"
    )
    # 与引擎侧钉同一个版本，否则两边装出的 Chromium 修订号对不上。
    engine = (REPO_ROOT / "python-engine" / "requirements.txt").read_text(encoding="utf-8")
    pinned = re.search(r"^playwright==(\S+)$", engine, re.MULTILINE)
    assert pinned, "python-engine/requirements.txt 里没有钉住 playwright 版本"
    assert f"playwright=={pinned.group(1)}" in pip_line, (
        f"CI 装的 playwright 版本与 python-engine/requirements.txt 不一致"
        f"（应为 {pinned.group(1)}）：{pip_line.strip()}"
    )


def test_packaged_assets_step_asserts_xerj_and_chromium():
    """出包后的断言必须覆盖 xerj 与 chromium，否则残包能绿到发版。"""
    step = _step_text("Verify packaged runtime assets")
    assert "xerj" in step, "产物断言没有检查 xerj —— 缺了它只读检索整体不可用"
    assert "playwright-browsers" in step, "产物断言没有检查 playwright-browsers"
    assert "chromium" in step, "产物断言没有检查 chromium-* 目录"
    assert "ripgrep" in step, "产物断言没有检查 ripgrep —— 开启 RIPGREP_ENABLED 后 grep 不可用"
    assert "cua-driver" in step, "产物断言没有检查 cua-driver —— 开启 CUA_DRIVER_ENABLED 后 computer_* 不可用"
    assert "cua-driver-uia" in step, "产物断言没有检查 cua-driver-uia 配套"
    # 光提到路径还不够：必须真的进 fail 分支。
    assert "fail=1" in step, "产物断言里没有 fail=1，缺件也不会让 CI 红"


def test_extra_resources_still_ship_both_assets():
    """prepare 到位了，`extraResources` 也必须还在收这两个目录。

    这两条一起才构成闭环：脚本把文件放到 `assets/<area>/`，builder 再从那里
    收进 `resources/<area>/`。任一端退化，包里都是空的。
    """
    builder = BUILDER.read_text(encoding="utf-8")
    for source, target in (
        ("assets/playwright-browsers", "playwright-browsers"),
        ("assets/xerj", "xerj"),
        ("assets/ripgrep", "ripgrep"),
        ("assets/cua-driver", "cua-driver"),
    ):
        assert f"from: {source}" in builder, f"electron-builder.yml 不再收 {source}"
        assert f"to: {target}" in builder, f"electron-builder.yml 不再把它落到 {target}"
