"""``desktop-local/scripts/prepare_browsers.py`` 的单元测试。

**为什么这些用例值得写**：这个脚本决定安装包里那套 Chromium **在不在**。
它出错的方式都很安静 —— 平台键拼错、跳过判断看错目录、playwright 装失败却返回 0 ——
表现为"浏览器工具装了但不可用"，而系统 Chrome/Edge 回退会把它伪装成"能用但奇慢"。
构建期不红，就只能等用户撞上。

所有用例**不联网**：`subprocess.run` 一律 monkeypatch，playwright 用假模块注入。
"""

from __future__ import annotations

import importlib.util
import sys
import types
from pathlib import Path

import pytest

SCRIPTS_DIR = Path(__file__).resolve().parents[1] / "scripts"


def _load_prepare_browsers():
    """``scripts/`` 不是包，按文件路径加载。"""
    spec = importlib.util.spec_from_file_location(
        "prepare_browsers", SCRIPTS_DIR / "prepare_browsers.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules["prepare_browsers"] = module
    spec.loader.exec_module(module)
    return module


prepare_browsers = _load_prepare_browsers()


def _pin(monkeypatch, system: str, machine: str = "x86_64") -> None:
    monkeypatch.setattr(prepare_browsers.platform, "system", lambda: system)
    monkeypatch.setattr(prepare_browsers.platform, "machine", lambda: machine)


def _fake_playwright(monkeypatch) -> None:
    """注入一个假 ``playwright`` 模块，让"已安装"分支可达而不真装浏览器。"""
    module = types.ModuleType("playwright")
    monkeypatch.setitem(sys.modules, "playwright", module)


class _Proc:
    def __init__(self, returncode: int = 0) -> None:
        self.returncode = returncode


def _forbid_subprocess(monkeypatch) -> None:
    def _boom(*_args, **_kwargs):
        raise AssertionError("已有产物时不该真的去装浏览器")

    monkeypatch.setattr(prepare_browsers.subprocess, "run", _boom)


# ---------------------------------------------------------------- 平台键


@pytest.mark.parametrize(
    ("system", "machine", "expected"),
    [
        ("Windows", "AMD64", "win32-x64"),
        ("Darwin", "arm64", "darwin-arm64"),
        ("Darwin", "x86_64", "darwin-x64"),
        ("Linux", "x86_64", "linux-x64"),
    ],
)
def test_platform_key_matches_extra_resources_layout(monkeypatch, system, machine, expected):
    """平台键必须与 ``resources/playwright-browsers/<key>/chromium-*`` 的布局一致。

    ``local-stack.cjs`` 按 ``<resources>/playwright-browsers/<key>``（键由同一套
    ``win32-x64``/``darwin-*``/``linux-x64`` 规则算出）注入
    ``PLAYWRIGHT_BROWSERS_PATH``，键拼错 ⇒ 注入了一个不存在的目录 ⇒ 回退到系统
    Chrome，浏览器工具"能用但不可控"。
    """
    _pin(monkeypatch, system, machine)
    assert prepare_browsers.platform_key() == expected


def test_platform_key_rejects_unknown_os(monkeypatch):
    """未知 OS 必须失败。

    早先这里直接 fallback 成 ``linux-x64``，于是在任何非三大平台上都会把这批
    产物写进 ``linux-x64/``，构建期完全正常，运行时才"浏览器不可用"。
    """
    _pin(monkeypatch, "Plan9")
    with pytest.raises(SystemExit) as exc:
        prepare_browsers.platform_key()
    assert "unsupported OS" in str(exc.value)


# ---------------------------------------------------------------- 幂等跳过


def test_existing_chromium_is_skipped(tmp_path, monkeypatch, capsys):
    """已有 ``<key>/chromium-*`` 时必须直接返回 0，不再触发安装。

    这条是 ``desktop:pack`` 每次都串它的原因 —— 否则每次打包都会重下一次
    ≈150 MB 的浏览器运行时。
    """
    _pin(monkeypatch, "Windows")
    _forbid_subprocess(monkeypatch)

    present = tmp_path / "win32-x64" / "chromium-1234"
    present.mkdir(parents=True)

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 0
    assert "already present" in capsys.readouterr().out


def test_force_reinstalls_even_when_present(tmp_path, monkeypatch):
    """``--force`` 必须绕过跳过判断（版本升级路径）。"""
    _pin(monkeypatch, "Windows")
    _fake_playwright(monkeypatch)

    present = tmp_path / "win32-x64" / "chromium-1234"
    present.mkdir(parents=True)

    calls: list[list[str]] = []

    def _run(cmd, **_kwargs):
        calls.append(cmd)
        (tmp_path / "win32-x64" / "chromium-5678").mkdir(parents=True, exist_ok=True)
        return _Proc(0)

    monkeypatch.setattr(prepare_browsers.subprocess, "run", _run)

    monkeypatch.setattr(
        sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path), "--force"]
    )
    assert prepare_browsers.main() == 0
    assert calls, "带 --force 时必须真的执行安装"
    assert "--force" in calls[0]


# ---------------------------------------------------------------- 失败路径


def test_missing_playwright_package_returns_nonzero(tmp_path, monkeypatch):
    """解释器里没有 playwright 时必须给出可照做的提示并返回非零。"""
    _pin(monkeypatch, "Windows")
    # 注入 None 会让 `import playwright` 抛 ImportError。
    monkeypatch.setitem(sys.modules, "playwright", None)

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 1


def test_install_failure_propagates_returncode(tmp_path, monkeypatch):
    """playwright 装失败时把它的退出码传出去，不能被当成成功。"""
    _pin(monkeypatch, "Windows")
    _fake_playwright(monkeypatch)
    monkeypatch.setattr(prepare_browsers.subprocess, "run", lambda *_a, **_k: _Proc(7))

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 7


def test_install_succeeds_but_no_directory_found_returns_nonzero(tmp_path, monkeypatch):
    """装完却找不到任何浏览器目录，必须报错而不是产出空目录。

    这是最容易漏的一档：``subprocess`` 返回 0、脚本返回 0、包里却什么都没有。
    """
    _pin(monkeypatch, "Windows")
    _fake_playwright(monkeypatch)
    monkeypatch.setattr(prepare_browsers.subprocess, "run", lambda *_a, **_k: _Proc(0))

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 1


def test_headless_shell_layout_is_accepted(tmp_path, monkeypatch):
    """Playwright 在部分平台把浏览器放在 ``chromium_headless_shell-*`` 下。

    脚本对此有兜底（扫全部子目录），这里钉住它 —— 否则新版 Playwright 一升级，
    构建就从"装好了"变成"找不到浏览器"。
    """
    _pin(monkeypatch, "Windows")
    _fake_playwright(monkeypatch)

    def _run(_cmd, **_kwargs):
        (tmp_path / "win32-x64" / "chromium_headless_shell-5678").mkdir(
            parents=True, exist_ok=True
        )
        return _Proc(0)

    monkeypatch.setattr(prepare_browsers.subprocess, "run", _run)

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 0


def test_install_targets_platform_keyed_directory(tmp_path, monkeypatch):
    """``PLAYWRIGHT_BROWSERS_PATH`` 必须指向 ``<dest>/<key>``，而不是 ``<dest>``。

    这是"产物在哪"与"检查在哪"必须同一口径的地方。早先安装指向 ``<dest>``、
    幂等检查却看 ``<dest>/<key>/chromium-*``，于是每次打包都判定"没有浏览器"，
    重下约 150 MB；出包校验按 ``resources/playwright-browsers/<key>/chromium-*``
    找也必然落空。这条用例直接钉住安装目标本身。
    """
    _pin(monkeypatch, "Windows")
    _fake_playwright(monkeypatch)

    seen: dict[str, str] = {}

    def _run(_cmd, **kwargs):
        seen.update(kwargs.get("env") or {})
        (tmp_path / "win32-x64" / "chromium-5678").mkdir(parents=True, exist_ok=True)
        return _Proc(0)

    monkeypatch.setattr(prepare_browsers.subprocess, "run", _run)

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 0
    assert Path(seen["PLAYWRIGHT_BROWSERS_PATH"]) == tmp_path / "win32-x64"


def test_platform_keyed_layout_is_skipped_without_reinstall(tmp_path, monkeypatch):
    """已有 ``<key>/chromium-*`` 时必须直接跳过 —— 与安装目标同一路径。

    与 ``test_existing_chromium_is_skipped`` 的区别：那条只断言"跳过"，
    这条钉住"跳过看的位置 == 安装写的位置"，两个路径一分开就会静默重下。
    """
    _pin(monkeypatch, "Windows")
    _forbid_subprocess(monkeypatch)

    (tmp_path / "win32-x64" / "chromium-1234").mkdir(parents=True)

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 0


def test_browser_at_dest_root_is_not_treated_as_installed(tmp_path, monkeypatch):
    """**不带平台键**的旧布局不能被当成"已安装"。

    若把 ``<dest>/chromium-*`` 也认作已就位，就会保留一个运行时永远找不到的
    （``local-stack.cjs`` 注入的是 ``<resources>/playwright-browsers/<key>``）
    目录，症状比重新下载更隐蔽：打包不再报警，浏览器工具却回退系统 Chrome。
    """
    _pin(monkeypatch, "Windows")
    _fake_playwright(monkeypatch)

    (tmp_path / "chromium-1234").mkdir(parents=True)

    def _run(_cmd, **_kwargs):
        (tmp_path / "win32-x64" / "chromium-5678").mkdir(parents=True, exist_ok=True)
        return _Proc(0)

    monkeypatch.setattr(prepare_browsers.subprocess, "run", _run)

    monkeypatch.setattr(sys, "argv", ["prepare_browsers.py", "--dest", str(tmp_path)])
    assert prepare_browsers.main() == 0
