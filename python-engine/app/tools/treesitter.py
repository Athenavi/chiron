"""tree-sitter 语法树代码骨架（``outline_file`` 的可选后端）。

默认关闭（``Settings.tree_sitter_enabled`` / ``TREE_SITTER_ENABLED``）；关闭时
``outline_file`` 继续走 ``core.py`` 的 ``OUTLINE_PATTERNS`` 正则表，行为逐字不变。

开启后，受支持的扩展名用语法树遍历提取定义节点的**行号**，条目形状
（``line`` / ``depth`` / ``text`` / 截断）仍由 ``core.outline_file`` 统一生成；
``.vue`` / ``.sql`` / 未知扩展名继续走正则并保留 ``fallback`` 标记。

语法包按语言单独固定（见 ``requirements.txt``），避免为了一个语言把整套 grammar
打进安装包。grammar 导入或解析失败时**抛异常**，由调用方回退正则并在 note 里注明
—— 不静默换成另一份实现。
"""

from __future__ import annotations

import importlib
import logging

logger = logging.getLogger(__name__)

#: 扩展名 → 定义节点类型集合。只覆盖 ``OUTLINE_PATTERNS`` 里已有的语言；
#: ``.vue`` / ``.sql`` 不在其中（没有固定对应 grammar 包，继续走正则）。
#: 节点类型来自各 grammar 的 node-types，改版本时必须核对
#: ``tests/test_treesitter_outline.py`` 的样例。
_DEFINITION_NODES: dict[str, frozenset[str]] = {
    ".py": frozenset({"function_definition", "class_definition"}),
    ".js": frozenset(
        {
            "function_declaration",
            "generator_function_declaration",
            "class_declaration",
            "method_definition",
        }
    ),
    ".ts": frozenset(
        {
            "function_declaration",
            "class_declaration",
            "interface_declaration",
            "type_alias_declaration",
            "enum_declaration",
            "method_definition",
        }
    ),
    ".go": frozenset({"function_declaration", "method_declaration", "type_declaration", "var_declaration"}),
    ".rs": frozenset({"function_item", "struct_item", "enum_item", "trait_item", "impl_item"}),
    ".java": frozenset({"class_declaration", "interface_declaration", "enum_declaration", "record_declaration"}),
    ".rb": frozenset({"class", "module", "method", "singleton_method"}),
    ".sh": frozenset({"function_definition"}),
}

#: js/ts 的 ``const f = (…) => …`` / ``const f = function (…) {…}`` 才算定义
#: （与正则只认 ``const x = (`` 的意图一致，不把普通常量声明算进骨架）。
_FUNCTION_VALUES = frozenset({"arrow_function", "function_expression", "function"})

#: 扩展名 → (grammar 模块名, 取 language 的函数名)。
_LANGUAGE_MODULES: dict[str, tuple[str, str]] = {
    ".py": ("tree_sitter_python", "language"),
    ".js": ("tree_sitter_javascript", "language"),
    ".ts": ("tree_sitter_typescript", "language_typescript"),
    ".go": ("tree_sitter_go", "language"),
    ".rs": ("tree_sitter_rust", "language"),
    ".java": ("tree_sitter_java", "language"),
    ".rb": ("tree_sitter_ruby", "language"),
    ".sh": ("tree_sitter_bash", "language"),
}


def is_enabled() -> bool:
    """是否启用 tree-sitter（每次现读 Settings，测试可直接 monkeypatch）。"""
    from app.config import settings

    return bool(getattr(settings, "tree_sitter_enabled", False))


def supports(suffix: str) -> bool:
    """这个扩展名是否有对应的 grammar 与节点规则。"""
    return suffix.lower() in _DEFINITION_NODES


def _language_ptr(suffix: str) -> object:
    module_name, attr = _LANGUAGE_MODULES[suffix]
    module = importlib.import_module(module_name)
    return getattr(module, attr)()


def definition_lines(content: str, suffix: str) -> list[int]:
    """返回定义所在的行号（1-based、升序去重）。

    未知扩展名返回空列表；grammar 缺失/版本不兼容/解析失败**抛异常**，由调用方
    回退正则并注明失败原因。
    """
    key = suffix.lower()
    node_types = _DEFINITION_NODES.get(key)
    if not node_types:
        return []
    import tree_sitter

    language = tree_sitter.Language(_language_ptr(key))
    parser = tree_sitter.Parser(language)
    tree = parser.parse(content.encode("utf-8", errors="replace"))
    is_js_like = key in (".js", ".ts")

    lines: set[int] = set()
    stack = [tree.root_node]
    while stack:
        node = stack.pop()
        if node.type in node_types:
            lines.add(node.start_point[0] + 1)
        elif is_js_like and node.type == "variable_declarator":
            value = node.child_by_field_name("value")
            if value is not None and value.type in _FUNCTION_VALUES:
                lines.add(node.start_point[0] + 1)
        stack.extend(node.children)
    return sorted(lines)
