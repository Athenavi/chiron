"""
Milvus Vector Store — 基于 MilvusClient 的实现，对接 VectorStore Protocol

不再使用 pymilvus 的 ORM 入口（``connections.connect`` / ``Collection`` /
``utility``）：3.0 起已标记 deprecated，3.1 会移除。``MilvusClient`` 一个对象同时负责
建连、建集合、写入与检索，与 ``app/memory/manager.py`` 的迁移口径一致。
"""

from __future__ import annotations

import logging
from typing import Any

logger = logging.getLogger(__name__)


class MilvusVectorStore:
    """Milvus 向量存储 — 实现 VectorStore Protocol"""

    def __init__(
        self,
        address: str = "",
        collection_prefix: str = "",
    ):
        self._address = address
        self._collection_prefix = collection_prefix
        self._client: Any = None
        self._connected = False

    def _ensure_connected(self) -> Any:
        """确保连接已建立，返回 MilvusClient。"""
        if self._client is None:
            from pymilvus import MilvusClient

            address = (self._address or "127.0.0.1:19530").strip()
            if not address.startswith(("http://", "https://")):
                address = f"http://{address}"
            self._client = MilvusClient(uri=address)
            self._connected = True
            logger.info("Milvus connected: %s", address)
        return self._client

    def _get_collection_name(self, name: str) -> str:
        """获取带前缀的集合名"""
        if self._collection_prefix:
            return f"{self._collection_prefix}_{name}"
        return name

    async def insert(
        self,
        collection: str,
        ids: list[str],
        vectors: list[list[float]],
        payloads: list[dict[str, Any]],
    ) -> int:
        """插入向量数据"""
        if not ids:
            return 0
        client = self._ensure_connected()

        col_name = self._get_collection_name(collection)

        # 集合 schema 只声明 id/embedding/content/tenant_id；MilvusClient.insert
        # 关闭了 dynamic field，多出来的 payload 字段必须在这里投影掉。
        data = [
            {
                "id": str(vec_id),
                "embedding": vector,
                "content": payload.get("content", "") or "",
                "tenant_id": str(payload.get("tenant_id", "") or ""),
            }
            for vec_id, vector, payload in zip(
                ids, vectors, payloads, strict=True
            )
        ]
        if data:
            client.insert(col_name, data)
            client.flush(col_name)

        logger.info("Inserted %d vectors into %s", len(data), col_name)
        return len(data)

    async def search(
        self,
        collection: str,
        query_vector: list[float],
        top_k: int = 5,
        threshold: float = 0.5,
        filter_expr: str | None = None,
    ) -> list[dict[str, Any]]:
        """搜索相似向量"""
        client = self._ensure_connected()

        col_name = self._get_collection_name(collection)
        client.load_collection(col_name)

        results = client.search(
            collection_name=col_name,
            data=[query_vector],
            anns_field="embedding",
            search_params={"metric_type": "COSINE", "params": {"nprobe": 10}},
            limit=top_k,
            filter=filter_expr or "",
            output_fields=["content", "tenant_id"],
        )

        return [
            {
                "id": hit.get("id"),
                "content": (hit.get("entity") or {}).get("content", ""),
                "score": float(hit.get("distance", 0.0)),
                "tenant_id": (hit.get("entity") or {}).get("tenant_id", ""),
            }
            for hits in results
            for hit in hits
            if float(hit.get("distance", 0.0)) >= threshold
        ]

    async def delete(
        self,
        collection: str,
        ids: list[str],
    ) -> int:
        """删除向量数据"""
        if not ids:
            return 0
        client = self._ensure_connected()

        col_name = self._get_collection_name(collection)
        client.delete(collection_name=col_name, ids=list(ids))

        logger.info("Deleted %d vectors from %s", len(ids), col_name)
        return len(ids)

    async def ensure_collection(
        self,
        name: str,
        dim: int,
        index_type: str = "IVF_FLAT",
    ) -> None:
        """确保集合存在"""
        client = self._ensure_connected()

        col_name = self._get_collection_name(name)

        if client.has_collection(col_name):
            logger.info("Collection %s already exists", col_name)
            return

        # 创建集合
        from pymilvus import DataType

        schema = client.create_schema(auto_id=False, enable_dynamic_field=False)
        schema.add_field("id", DataType.VARCHAR, is_primary=True, max_length=64)
        schema.add_field("embedding", DataType.FLOAT_VECTOR, dim=dim)
        schema.add_field("content", DataType.VARCHAR, max_length=65535)
        schema.add_field("tenant_id", DataType.VARCHAR, max_length=64)

        # 创建索引
        index_params = client.prepare_index_params()
        index_params.add_index(
            field_name="embedding",
            index_type=index_type,
            metric_type="COSINE",
            params={"nlist": 1024},
        )
        client.create_collection(col_name, schema=schema, index_params=index_params)

        logger.info(
            "Created collection %s (dim=%d, index=%s)", col_name, dim, index_type
        )

    async def close(self) -> None:
        """关闭连接"""
        if self._client is not None:
            self._client.close()
            self._client = None
        if self._connected:
            self._connected = False
            logger.info("Milvus connection closed")
