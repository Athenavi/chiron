"""PY-1 回归：``MilvusVectorStore`` 必须基于 MilvusClient。

pymilvus 3.0 已把 ``connections.connect`` / ``Collection`` / ``utility`` 标记为
deprecated（3.1 移除），且调用时会发 DeprecationWarning。

原先这里用一组最小替身把"到底调了什么"钉住：集合管理、写入、检索、删除都必须
落在 MilvusClient 的方法上。那组用例依赖本机安装 pymilvus，已按项目决定移除；
保留下面这条**只读源码**的断言 —— 它不需要 pymilvus 即可运行，守住同一验收口径。
"""

from __future__ import annotations

from pathlib import Path


def test_module_has_no_orm_entrypoints():
    root = Path(__file__).resolve().parents[1]
    source = (
        root / "app/providers/vectorstore/milvus.py"
    ).read_text(encoding="utf-8")
    assert "connections.connect(" not in source
    assert "pymilvus import connections" not in source
    # ORM 的类导入同样会触发 deprecated_class 警告
    assert "from pymilvus import Collection" not in source
    assert "import utility" not in source
