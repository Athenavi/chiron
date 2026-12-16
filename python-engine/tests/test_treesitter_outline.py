"""tree-sitter 代码骨架（``outline_file`` 的可选后端）的回归测试。

钉住三件事：
  1. 显式关闭时行为不变：``outline_file`` 仍走正则（字符串里的 ``def`` 会被正则当成定义）；
  2. 开启后各受支持语言的条目行号来自语法树，未覆盖的扩展名（.vue/.sql/未知）行为不变；
  3. grammar 缺失/解析失败时明确回退正则并在 ``note`` 里注明，不是静默换成另一份实现。

默认值现为开启（``settings.tree_sitter_enabled``）：tree-sitter 是 ``outline_file`` 的
增强后端，缺包时自动回退正则；若默认关，即使语法包已安装、工具已可见，语法树也不会参与。
"""

from __future__ import annotations

import pytest

from app.backends.context import set_backend
from app.backends.protocol import ReadResult
from app.config import settings
from app.tools import treesitter
from app.tools.core import outline_file


class _StubBackend:
    """只实现 read 的内存后端：outline_file 只依赖 backend.read。"""

    def __init__(self, files: dict[str, str]) -> None:
        self.files = files

    async def read(self, path: str, *, offset: int = 0, limit: int = 200) -> ReadResult:
        if path not in self.files:
            return ReadResult(path=path, error=f"file not found: {path}")
        text = self.files[path]
        lines = text.splitlines()
        return ReadResult(
            path=path,
            content=text,
            total_lines=len(lines),
            offset=0,
            limit=0,
            truncated=False,
        )


@pytest.fixture(autouse=True)
def _reset_backend():
    yield
    set_backend(None)


def _require_grammars() -> None:
    pytest.importorskip("tree_sitter")
    for name in (
            "tree_sitter_python",
            "tree_sitter_javascript",
            "tree_sitter_typescript",
            "tree_sitter_go",
            "tree_sitter_rust",
            "tree_sitter_java",
            "tree_sitter_bash",
            "tree_sitter_ruby",
    ):
        pytest.importorskip(name)


def _enable(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(settings, "tree_sitter_enabled", True)


def test_switch_defaults_to_on() -> None:
    assert settings.tree_sitter_enabled is True


@pytest.mark.asyncio
async def test_switch_off_keeps_regex_behavior(monkeypatch: pytest.MonkeyPatch) -> None:
    """显式关 = 正则路径（保留作对照/回退）：docstring 里的 ``def`` 仍会被正则当成定义行。"""
    monkeypatch.setattr(settings, "tree_sitter_enabled", False)
    content = '"""\ndef fake_in_string():\n    pass\n"""\n\ndef real():\n    pass\n'
    set_backend(_StubBackend({"mod.py": content}))

    out = await outline_file("mod.py")

    assert [e["line"] for e in out["entries"]] == [2, 6]
    assert out["fallback"] is False


@pytest.mark.asyncio
async def test_enabled_python_skips_docstring_and_uses_definition_lines(monkeypatch: pytest.MonkeyPatch) -> None:
    _require_grammars()
    _enable(monkeypatch)
    content = (
        '"""\n'
        "def fake_in_string():\n"
        "    pass\n"
        '"""\n'
        "\n"
        "@dec\n"
        "def foo(x):\n"
        "    return x\n"
        "\n"
        "class Bar:\n"
        "    async def meth(self):\n"
        "        pass\n"
    )
    set_backend(_StubBackend({"mod.py": content}))

    out = await outline_file("mod.py")

    # 装饰器行（@dec）不是定义行；函数体/字符串里的 def 不算。
    assert [e["line"] for e in out["entries"]] == [7, 10, 11]
    assert out["fallback"] is False
    assert out["count"] == 3
    assert all("return x" not in e["text"] for e in out["entries"])
    # 条目形状与正则路径一致
    assert set(out["entries"][0]) == {"line", "depth", "text"}
    assert out["entries"][2]["depth"] == 2


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("filename", "content", "expected"),
    [
        (
                "mod.js",
                "export function foo() {}\nconst bar = (x) => x;\nconst BAZ = 1;\nclass C {\n  m() {}\n}\n",
                [1, 2, 4, 5],
        ),
        (
                "mod.ts",
                "export interface I { a: string }\ntype T = number;\nexport function foo(x: T): void {}\n"
                "class C { m() {} }\nenum E { A }\nconst f = (x: number) => x;\nconst K = 1;\n",
                [1, 2, 3, 4, 5, 6],
        ),
        (
                "mod.go",
                "package main\ntype S struct{}\nfunc Foo() {}\nfunc (s S) Bar() {}\nvar X = 1\n",
                [2, 3, 4, 5],
        ),
        (
                "mod.rs",
                "pub struct S;\nenum E { A }\ntrait T {}\nimpl S { pub fn foo(&self) {} }\n"
                "async fn bar() {}\nmod m {}\n",
                [1, 2, 3, 4, 5],
        ),
        (
                "Mod.java",
                "public class A { void m() {} }\ninterface I {}\nenum E { A }\nrecord R(int x) {}\n",
                [1, 2, 3, 4],
        ),
        (
                "mod.rb",
                "class A\n  def foo\n  end\n  def self.bar\n  end\nend\nmodule M\nend\n",
                [1, 2, 4, 7],
        ),
        (
                "mod.sh",
                "# comment\nfoo() {\n  echo hi\n}\nfunction bar {\n  :\n}\n",
                [2, 5],
        ),
    ],
)
async def test_enabled_language_definition_lines(
        monkeypatch: pytest.MonkeyPatch, filename: str, content: str, expected: list[int]
) -> None:
    _require_grammars()
    _enable(monkeypatch)
    set_backend(_StubBackend({filename: content}))

    out = await outline_file(filename)

    assert [e["line"] for e in out["entries"]] == expected
    assert out["fallback"] is False


@pytest.mark.asyncio
async def test_unsupported_extensions_still_use_regex(monkeypatch: pytest.MonkeyPatch) -> None:
    _enable(monkeypatch)
    set_backend(
        _StubBackend(
            {
                "App.vue": "<template><div /></template>\n<script>\nexport function f() {}\n</script>\n",
                "q.sql": "CREATE TABLE t (id int);\n",
                "weird.zzz": "function alpha() {}\n",
            }
        )
    )

    vue = await outline_file("App.vue")
    sql = await outline_file("q.sql")
    weird = await outline_file("weird.zzz")

    assert [e["line"] for e in vue["entries"]] == [3]
    assert vue["fallback"] is False
    assert [e["line"] for e in sql["entries"]] == [1]
    assert sql["fallback"] is False
    assert [e["line"] for e in weird["entries"]] == [1]
    assert weird["fallback"] is True
    assert "incomplete" in weird["note"]


@pytest.mark.asyncio
async def test_missing_grammar_falls_back_to_regex_with_note(monkeypatch: pytest.MonkeyPatch) -> None:
    """开启但 grammar 缺失：仍返回正则骨报，同时在 note 里说明回退，不静默。"""
    _enable(monkeypatch)

    def _boom(_content: str, _suffix: str) -> list[int]:
        raise ImportError("No module named 'tree_sitter_python'")

    monkeypatch.setattr(treesitter, "definition_lines", _boom)
    set_backend(_StubBackend({"mod.py": "def foo():\n    pass\n"}))

    out = await outline_file("mod.py")

    assert [e["line"] for e in out["entries"]] == [1]
    assert out["fallback"] is False
    assert "tree-sitter unavailable" in out["note"]
    assert "ImportError" in out["note"]


@pytest.mark.asyncio
async def test_enabled_path_respects_max_lines(monkeypatch: pytest.MonkeyPatch) -> None:
    _require_grammars()
    _enable(monkeypatch)
    body = "\n".join(f"def f{i}(): pass" for i in range(10))
    set_backend(_StubBackend({"many.py": body}))

    out = await outline_file("many.py", max_lines=3)

    assert out["count"] == 3
    assert out.get("truncated") is True
    assert "stopped at 3 entries" in out["note"]
    assert out["fallback"] is False


@pytest.mark.asyncio
@pytest.mark.parametrize(
    ("filename", "content", "expected"),
    [
        (
                "mod.tsx",
                "export interface I { a: string }\n"
                "export function Foo(): JSX.Element { return <div/>; }\n"
                "const Bar = () => <span/>;\n"
                "const K = 1;\n",
                [1, 2, 3],
        ),
        (
                "mod.jsx",
                "export function Foo() { return <div/>; }\n"
                "const Bar = () => <span/>;\n"
                "const K = 1;\n",
                [1, 2],
        ),
        ("mod.mjs", "export function foo() {}\nclass C { m() {} }\n", [1, 2]),
        ("mod.pyi", "def f(x: int) -> int: ...\nclass C: ...\n", [1, 2]),
    ],
)
async def test_enabled_extended_extensions(
        monkeypatch: pytest.MonkeyPatch, filename: str, content: str, expected: list[int]
) -> None:
    _require_grammars()
    _enable(monkeypatch)
    set_backend(_StubBackend({filename: content}))

    out = await outline_file(filename)

    assert [e["line"] for e in out["entries"]] == expected
    assert out["fallback"] is False
