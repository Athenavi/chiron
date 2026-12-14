# 记忆管理 — 使用接口注入
from __future__ import annotations

import json
import logging
import time
import uuid
from typing import Any

import redis.asyncio as aioredis

from app.config import settings
from app.gateway.router import GatewayRouter
from app.interfaces.cache import CacheClient
from app.interfaces.vectorstore import VectorStore
from app.redis_keys import rkey

logger = logging.getLogger(__name__)


class MemoryManager:
    """记忆管理器：短期记忆(Redis) + 长期记忆(Milvus)"""

    def __init__(
        self,
        llm_gateway: GatewayRouter,
        redis: aioredis.Redis,
        vector_store: VectorStore | None = None,
        cache_client: CacheClient | None = None,
    ):
        self._gateway = llm_gateway
        self._redis = redis
        self._vector_store = vector_store
        self._cache_client = cache_client
        self._milvus_client: Any = None
        self._milvus_ready = False

    def _ensure_milvus(self) -> Any:
        if self._milvus_client is None:
            from pymilvus import MilvusClient

            address = (settings.milvus_address or "127.0.0.1:19530").strip()
            if not address.startswith(("http://", "https://")):
                address = f"http://{address}"
            self._milvus_client = MilvusClient(uri=address)
        return self._milvus_client

    def _get_milvus_collection(self) -> Any:
        """确保集合存在并返回 MilvusClient。

        不再使用 pymilvus 的 ORM 入口（`connections.connect` / `Collection`）：
        3.0 起已标记为 deprecated，3.1 会移除；MilvusClient 同时负责建连、建集合与检索。
        """
        if self._milvus_ready and self._milvus_client is not None:
            return self._milvus_client
        from pymilvus import DataType

        client = self._ensure_milvus()
        try:
            if not client.has_collection("memory_store"):
                schema = client.create_schema(auto_id=False, enable_dynamic_field=False)
                schema.add_field("id", DataType.VARCHAR, is_primary=True, max_length=64)
                schema.add_field("tenant_id", DataType.VARCHAR, max_length=64)
                schema.add_field("user_id", DataType.VARCHAR, max_length=64)
                schema.add_field("session_id", DataType.VARCHAR, max_length=64)
                schema.add_field("content", DataType.VARCHAR, max_length=65535)
                schema.add_field("memory_type", DataType.VARCHAR, max_length=32)
                schema.add_field(
                    "embedding", DataType.FLOAT_VECTOR, dim=settings.embedding_dim
                )
                schema.add_field("created_at", DataType.VARCHAR, max_length=32)
                schema.add_field("metadata_json", DataType.VARCHAR, max_length=65535)
                index_params = client.prepare_index_params()
                index_params.add_index(
                    field_name="embedding",
                    index_type="IVF_FLAT",
                    metric_type="COSINE",
                    params={"nlist": 256},
                )
                client.create_collection(
                    "memory_store", schema=schema, index_params=index_params
                )
            client.load_collection("memory_store")
            self._milvus_ready = True
            return client
        except Exception:
            # 连接失败不缓存半成品：下一次调用要能重新建连。
            self._milvus_client = None
            self._milvus_ready = False
            raise

    async def save_memory(
        self,
        tenant_id: int,
        user_id: str,
        session_id: str,
        content: str,
        memory_type: str = "short_term",
        metadata: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """保存记忆"""
        memory_id = str(uuid.uuid4())
        created_at = str(int(time.time()))
        try:
            if memory_type == "short_term":
                return await self._save_short_term(
                    memory_id,
                    tenant_id,
                    user_id,
                    session_id,
                    content,
                    created_at,
                    metadata,
                )
            else:
                return await self._save_long_term(
                    memory_id,
                    tenant_id,
                    user_id,
                    session_id,
                    content,
                    created_at,
                    metadata,
                )
        except Exception as e:
            logger.error("保存记忆失败: %s", e)
            return {"memory_id": memory_id, "status": "failed", "error": str(e)}

    async def _save_short_term(
        self,
        memory_id: str,
        tenant_id: int,
        user_id: str,
        session_id: str,
        content: str,
        created_at: str,
        metadata: dict[str, Any] | None,
    ) -> dict[str, Any]:
        """保存短期记忆"""
        if self._cache_client:
            # 使用 CacheClient 接口
            key = rkey(f"memory:{tenant_id}:{user_id}:{session_id}")
            data = {
                "id": memory_id,
                "content": content,
                "created_at": created_at,
                "metadata": metadata or {},
            }
            await self._cache_client.rpush(key, json.dumps(data))
            await self._cache_client.expire(key, settings.short_term_ttl)
        else:
            # 直接使用 Redis
            key = rkey(f"memory:{tenant_id}:{user_id}:{session_id}")
            data = {
                "id": memory_id,
                "content": content,
                "created_at": created_at,
                "metadata": metadata or {},
            }
            await self._redis.rpush(key, json.dumps(data))
            await self._redis.expire(key, settings.short_term_ttl)
        return {"memory_id": memory_id, "status": "saved"}

    async def _save_long_term(
        self,
        memory_id: str,
        tenant_id: int,
        user_id: str,
        session_id: str,
        content: str,
        created_at: str,
        metadata: dict[str, Any] | None,
    ) -> dict[str, Any]:
        """保存长期记忆"""
        # 计算嵌入向量
        resp = await self._gateway.embed(content, settings.embedding_model)
        if not resp.embedding:
            return {
                "memory_id": memory_id,
                "status": "failed",
                "error": "Embedding failed",
            }

        if self._vector_store:
            # 使用 VectorStore 接口
            collection = "memory_store"
            await self._vector_store.ensure_collection(collection, len(resp.embedding))
            await self._vector_store.insert(
                collection=collection,
                ids=[memory_id],
                vectors=[resp.embedding],
                payloads=[
                    {
                        "tenant_id": tenant_id,
                        "user_id": user_id,
                        "session_id": session_id,
                        "content": content,
                        "memory_type": "long_term",
                        "created_at": created_at,
                        "metadata_json": json.dumps(metadata or {}),
                    }
                ],
            )
        else:
            # 直接使用 Milvus
            client = self._get_milvus_collection()
            client.insert(
                "memory_store",
                [
                    {
                        "id": memory_id,
                        "tenant_id": str(tenant_id),
                        "user_id": user_id,
                        "session_id": session_id,
                        "content": content,
                        "memory_type": "long_term",
                        "embedding": resp.embedding,
                        "created_at": created_at,
                        "metadata_json": json.dumps(metadata or {}),
                    }
                ],
            )
            client.flush("memory_store")
        return {"memory_id": memory_id, "status": "saved"}

    async def query_memory(
        self,
        tenant_id: int,
        user_id: str,
        query: str,
        top_k: int = 5,
        memory_type: str = "all",
    ) -> list[Any]:
        """查询记忆"""
        results = []
        try:
            if memory_type in ("short_term", "all"):
                results.extend(await self._query_short_term(tenant_id, user_id, top_k))
            if memory_type in ("long_term", "all"):
                results.extend(
                    await self._query_long_term(tenant_id, user_id, query, top_k)
                )
            results.sort(key=lambda x: x.get("relevance", 0), reverse=True)
            return results[:top_k]
        except Exception as e:
            logger.error("查询记忆失败: %s", e)
            return []

    async def _query_short_term(
        self, tenant_id: int, user_id: str, top_k: int
    ) -> list[Any]:
        """查询短期记忆"""
        if self._cache_client:
            # 使用 CacheClient 接口
            pattern = rkey(f"memory:{tenant_id}:{user_id}:*")
            keys = []
            async for key in self._cache_client.scan_iter(match=pattern):
                keys.append(key)
            results = []
            for key in keys[:5]:
                memories: list[Any] = await self._cache_client.lrange(key, -top_k, -1)
                for mem_str in memories:
                    try:
                        mem = json.loads(mem_str)
                        results.append(
                            {
                                "memory_id": mem["id"],
                                "content": mem["content"],
                                "relevance": 0.8,
                                "created_at": mem.get("created_at", ""),
                                "memory_type": "short_term",
                                "metadata": mem.get("metadata", {}),
                            }
                        )
                    except (json.JSONDecodeError, KeyError):
                        continue
            return results
        else:
            # 直接使用 Redis
            pattern = rkey(f"memory:{tenant_id}:{user_id}:*")
            keys = []
            async for key in self._redis.scan_iter(match=pattern):
                keys.append(key if isinstance(key, str) else key.decode())
            results = []
            for key in keys[:5]:
                memories = await self._redis.lrange(key, -top_k, -1)
                for mem_str in memories:
                    try:
                        mem = json.loads(
                            mem_str if isinstance(mem_str, str) else mem_str.decode()
                        )
                        results.append(
                            {
                                "memory_id": mem["id"],
                                "content": mem["content"],
                                "relevance": 0.8,
                                "created_at": mem.get("created_at", ""),
                                "memory_type": "short_term",
                                "metadata": mem.get("metadata", {}),
                            }
                        )
                    except (json.JSONDecodeError, KeyError):
                        continue
            return results

    async def _query_long_term(
        self, tenant_id: int, user_id: str, query: str, top_k: int
    ) -> list[Any]:
        """查询长期记忆"""
        # 计算查询向量
        resp = await self._gateway.embed(query, settings.embedding_model)
        if not resp.embedding:
            return []

        # 过滤必须同时含 tenant 与 user：写入侧明明存了 user_id，只按 tenant 过滤
        # 会让同租户的其他用户检索到本用户的长期记忆原文并注入自己的上下文 ——
        # 字段有、查询没用，是漏写而不是设计取舍。
        if not user_id:
            # 宁可查不到，也不要退化成"整个租户可见"
            logger.warning(
                "long-term memory query without user_id — refusing unscoped search (tenant=%s)",
                tenant_id,
            )
            return []
        # 转义引号，避免 tenant/user 中的引号破坏 Milvus 表达式
        safe_tenant = str(tenant_id).replace('"', '\\"')
        safe_user = str(user_id).replace('"', '\\"')
        scope_expr = f'tenant_id == "{safe_tenant}" and user_id == "{safe_user}"'

        if self._vector_store:
            # 使用 VectorStore 接口
            collection = "memory_store"
            results = await self._vector_store.search(
                collection=collection,
                query_vector=resp.embedding,
                top_k=top_k,
                threshold=0.5,
                filter_expr=scope_expr,
            )
            memories = []
            for r in results:
                memories.append(
                    {
                        "memory_id": r["id"],
                        "content": r.get("content", ""),
                        "relevance": r.get("score", 0),
                        "created_at": r.get("created_at", ""),
                        "memory_type": "long_term",
                        "metadata": json.loads(r.get("metadata_json", "{}")),
                    }
                )
            return memories
        else:
            # 直接使用 Milvus
            try:
                client = self._get_milvus_collection()
                results = client.search(
                    collection_name="memory_store",
                    data=[resp.embedding],
                    anns_field="embedding",
                    search_params={"metric_type": "COSINE", "params": {"nprobe": 10}},
                    limit=top_k,
                    filter=scope_expr,
                    output_fields=["content", "created_at", "metadata_json"],
                )
                memories = []
                for hits in results:
                    for hit in hits:
                        score = float(hit.get("distance", 0.0))
                        if score < 0.5:
                            continue
                        entity = hit.get("entity", {}) or {}
                        memories.append(
                            {
                                "memory_id": hit.get("id"),
                                "content": entity.get("content", ""),
                                "relevance": score,
                                "created_at": entity.get("created_at", ""),
                                "memory_type": "long_term",
                                "metadata": json.loads(
                                    entity.get("metadata_json", "{}")
                                ),
                            }
                        )
                return memories
            except Exception as e:
                logger.error("长期记忆查询失败: %s", e)
                return []
