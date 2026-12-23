"""统一任务执行处理器 (Unified Task Executor)

整合对话、Agent、工作流的所有能力,通过 TaskRouter 自动编排执行

API 路由:
- POST /v1/chat/submit       提交自然语言任务 (自动编排)
- GET  /v1/chat/sessions     获取会话列表
- GET  /v1/chat/sessions/{id}/messages 获取消息历史
"""

from __future__ import annotations

import json
import logging
import time
from dataclasses import dataclass, field
from datetime import datetime
from typing import Any

from app.agent.workbench_context import (
    MAX_CONTEXT_KBS,
    context_ids,
    merge_by_quota,
)
from app.core.context_bus import publish_result
from app.core.task_router import TaskPriority, TaskRouter, TaskStatus
from app.db import get_pool

logger = logging.getLogger(__name__)


class _SessionNotFoundError(Exception):
    """The session does not exist in the caller's owner scope."""


SessionOwnerKey = tuple[str, str, str]


def _session_owner_key(tenant_id: int, user_id: str, session_id: str) -> SessionOwnerKey:
    return (str(tenant_id), user_id, session_id)


def _session_not_found(session_id: str, trace_id: str = "") -> dict[str, Any]:
    result: dict[str, Any] = {
        "success": False,
        "error_code": "not_found",
        "error": "Session not found",
        "session_id": session_id,
    }
    if trace_id:
        result["trace_id"] = trace_id
    return result


def _session_unavailable(session_id: str, trace_id: str = "") -> dict[str, Any]:
    result: dict[str, Any] = {
        "success": False,
        "error_code": "session_unavailable",
        "error": "Session unavailable",
        "session_id": session_id,
    }
    if trace_id:
        result["trace_id"] = trace_id
    return result


def _session_matches_owner(
    row: dict[str, Any], tenant_id: int, user_id: str
) -> bool:
    return (
        str(row.get("tenant_id")) == str(tenant_id)
        and str(row.get("user_id") or "") == user_id
    )


@dataclass
class ChatSession:
    """对话会话"""

    session_id: str
    tenant_id: int
    # 会话归属是用户级的：内存兜底路径也要能校验 user，否则 DB 不可用时会
    # 退化成"同租户内任意用户可读别人会话"。
    user_id: str = ""
    title: str = ""
    mode: str = "auto"
    messages: list[dict[str, Any]] = field(default_factory=list)
    created_at: float = field(default_factory=time.time)
    updated_at: float = 0

    # 会话级组合选择（S1，由 PUT /v1/sessions/{id}/composition 写入；可空 = 未选）。
    composition_id: str | None = None
    composition_revision: int | None = None
    kernel: str | None = None

    # 共享上下文 (跨工作台状态)
    shared_context: dict[str, Any] = field(default_factory=dict)


def _dt_to_ts(value: Any) -> float:
    """timestamptz → Unix 秒 (datetime / None / 数值兼容)。"""
    if value is None:
        return time.time()
    if isinstance(value, datetime):
        return value.timestamp()
    return float(value)


class UnifiedChatHandler:
    """统一聊天处理器 (整合所有工作台能力)

    功能:
    1. 接收用户自然语言输入
    2. 调用 TaskRouter 自动编排执行
    3. 发布结果到 ContextBus
    4. 维护会话历史和共享上下文
    """

    def __init__(self) -> None:
        self.sessions: dict[SessionOwnerKey, ChatSession] = {}
        self.router = TaskRouter()
        self._db_warned = False  # DB 降级仅告警一次

    # L1 会话缓存上限(S 资源修复: 原 self.sessions 无界,消息无限 append → 内存线性增长)
    _MAX_L1_SESSIONS = 200

    def _evict_l1_sessions(self) -> None:
        """超出上限时淘汰最久未更新的会话,防止内存无限增长。"""
        while len(self.sessions) > self._MAX_L1_SESSIONS:
            oldest_id = min(self.sessions, key=lambda k: self.sessions[k].updated_at)
            self.sessions.pop(oldest_id, None)

    # ── PostgreSQL 持久化层 (统一任务会话) ──────────────────────────
    # 写策略: 先写库,再更新内存 L1 缓存 (写穿透)。
    # 读策略: 读库为准 (多实例一致),内存仅作 DB 不可用时的兜底。
    # 所有 DB 操作独立 try/except: 池未初始化 / 表缺失 / 连接异常均
    # 降级为纯内存模式并 warn 一次,绝不阻断主任务执行。

    def _warn_db(self, exc: Exception) -> None:
        """DB 不可用时仅告警一次,避免日志刷屏。"""
        if not self._db_warned:
            self._db_warned = True
            logger.warning(
                "Unified session DB unavailable, falling back to in-memory mode: %s",
                exc,
            )

    async def _db_get_session(
        self, session_id: str, tenant_id: int, user_id: str
    ) -> dict[str, Any] | None:
        """Read a session only within the caller's complete owner scope."""
        pool = get_pool()
        row = await pool.fetchrow(
            "SELECT id, tenant_id, user_id, title, mode, shared_context, "
            "composition_id, composition_revision, kernel, "
            "created_at, updated_at FROM unified_sessions "
            "WHERE id = $1 AND tenant_id = $2 AND user_id = $3",
            session_id,
            tenant_id,
            user_id,
        )
        return dict(row) if row else None

    async def _db_ensure_session(
        self,
        session_id: str,
        tenant_id: int,
        user_id: str,
        title: str,
        mode: str,
        shared_context: dict[str, Any],
    ) -> bool:
        """Ensure the session row exists in the caller's owner scope.

        Return False for DB degradation and raise on a foreign ID conflict.
        """
        try:
            pool = get_pool()
            await pool.execute(
                "INSERT INTO unified_sessions (id, tenant_id, user_id, title, mode, shared_context) "
                "VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (id) DO NOTHING",
                session_id,
                tenant_id,
                user_id,
                title,
                mode,
                dict(shared_context),
            )
            row = await pool.fetchrow(
                "SELECT tenant_id, user_id FROM unified_sessions "
                "WHERE id = $1 AND tenant_id = $2 AND user_id = $3",
                session_id,
                tenant_id,
                user_id,
            )
            if row is None:
                raise _SessionNotFoundError
            return True
        except _SessionNotFoundError:
            raise
        except Exception as e:  # noqa: BLE001
            self._warn_db(e)
            return False

    async def _db_append_message(
        self,
        session_id: str,
        tenant_id: int,
        user_id: str,
        role: str,
        content: str,
        metadata: dict[str, Any],
        error: str = "",
    ) -> None:
        """Append a message only when the session still belongs to the caller."""
        try:
            pool = get_pool()
            row = await pool.fetchrow(
                "INSERT INTO unified_messages (session_id, role, content, metadata, error) "
                "SELECT $1, $4, $5, $6::json, $7 WHERE EXISTS ("
                "SELECT 1 FROM unified_sessions "
                "WHERE id = $1 AND tenant_id = $2 AND user_id = $3) RETURNING id",
                session_id,
                tenant_id,
                user_id,
                role,
                content,
                dict(metadata),
                error,
            )
            if row is None:
                raise _SessionNotFoundError
        except _SessionNotFoundError:
            raise
        except Exception as e:  # noqa: BLE001
            self._warn_db(e)

    async def _db_touch_session(
        self,
        session_id: str,
        tenant_id: int,
        user_id: str,
        mode: str,
        shared_context: dict[str, Any],
    ) -> None:
        """Update context only when the session still belongs to the caller."""
        try:
            pool = get_pool()
            row = await pool.fetchrow(
                "UPDATE unified_sessions "
                "SET mode = $4, shared_context = shared_context || $5::jsonb, "
                "updated_at = NOW() WHERE id = $1 AND tenant_id = $2 AND user_id = $3 "
                "RETURNING id",
                session_id,
                tenant_id,
                user_id,
                mode,
                dict(shared_context),
            )
            if row is None:
                raise _SessionNotFoundError
        except _SessionNotFoundError:
            raise
        except Exception as e:  # noqa: BLE001
            self._warn_db(e)

    async def submit_task(
        self,
        user_input: str,
        tenant_id: int,
        session_id: str | None = None,
        mode: str = "auto",  # "auto" / "agent"
        trace_id: str = "",
        context: dict[str, Any] | None = None,
        user_id: str = "",
        llm_config: dict[str, Any] | None = None,  # P1-d：会话运行时状态（模型/provider/模式）
        attachments: list[Any] | None = None,  # 媒体库附件（与 SSE 链路同字段）
    ) -> dict[str, Any]:
        """提交任务 (自动编排)

        流程:
        1. 创建/获取会话
        2. 调用 TaskRouter 编排执行
        3. 将结果写入共享上下文
        4. 发布结果到 ContextBus
        5. 返回给用户

        Args:
            context: 可选会话上下文 (跨工作台注入):
                - kb_id (str): 知识库 ID,执行前做 RAG 检索,片段拼接到 user_input 前
                - agent (dict): mode=agent 时的 SubAgent 配置覆盖
                  (system_prompt / model / max_turns / name,缺省保持现有默认值)
                - skill_names (list[str]): 透传给 TaskRouter.route_task 的 context,
                  供能力匹配阶段作提示 (不改变现有匹配逻辑)
            user_id: 会话归属用户标识 (Go 网关经 ?user_id=<claims.UserID> 注入;
                缺省以 tenant_id 兜底),持久化到 unified_sessions.user_id。

        持久化: 会话与每轮消息写 PostgreSQL (unified_sessions / unified_messages),
        DB 不可用时降级为内存模式 (见 get_session_messages 同款策略)。
        """
        import uuid

        owner_user_id = str(user_id or tenant_id)
        session_id = str(session_id) if session_id else ""
        has_requested_session = bool(session_id)

        if not trace_id:
            # R9：优先复用网关传下来的 trace id（X-Chiron-Trace-Id → contextvar），
            # 否则才自行生成；两条链路的日志/事件因此可对齐。
            from app.observability.trace_context import current_trace_id

            trace_id = current_trace_id() or uuid.uuid4().hex[:12]

        context = context or {}
        ctx_agent = (
            context.get("agent") if isinstance(context.get("agent"), dict) else None
        )
        # 只带 agent_id 时按 id 补全配置。SSE 链路由 Go 网关的 resolveAgentContext
        # 补全（internal/api/agents.go:722），而统一链路的 /v1/chat/submit 是直通
        # 代理、不经那道补全 —— 不在这里补，前端"带 Agent 进对话"在统一模式下会
        # 静默退化成"没带 Agent"。
        if not ctx_agent:
            agent_ids = context_ids(context, "agent")
            if agent_ids:
                payload = await load_agent_payload(agent_ids[0], tenant_id, owner_user_id)
                if payload:
                    ctx_agent = payload
                    context["agent"] = payload
                    # Agent 自带的 kb/skill/plugin 绑定提升到顶层（用户显式选择优先）。
                    # 必须在下面解析 kb 之前做，否则绑定的知识库不生效。
                    apply_agent_bindings(context, payload)

        # 多值优先、单值回退（老客户端与手写 URL 只发单值）。读取口径见
        # app/agent/workbench_context.py —— 三条链路共用同一套，避免"在首页多选
        # 生效、在侧栏多选不生效"这类行为分歧。
        ctx_kb_ids = context_ids(context, "kb")

        # P1-d：会话运行时状态（模式/模型/provider）并入本链路 context ——
        # 前端组装的 context 不含这些字段；并入后 session.shared_context（持久化，
        # 刷新/重开会话不丢）与下游 route_task（意图理解、任务拆解）取同一个口径。
        context = {**(context or {}), "llm_config": dict(llm_config or {})}

        # ── 创建/获取会话 (内存 L1 缓存 + PostgreSQL 写穿透持久化) ──
        if not session_id:
            session_id = f"session_{int(time.time())}_{tenant_id}_{uuid.uuid4().hex[:8]}"

        # quick-execute 是 chat/submit 的别名；两条入口都必须把**实际会话 ID**
        # 交给 TaskRouter。provider 只读 ContextVar，不读这里的 llm_config，因此
        # 仅透传模型/provider 仍会导致 OpenCode 请求缺少 x-opencode-session。
        context["session_id"] = session_id

        owner_key = _session_owner_key(tenant_id, owner_user_id, session_id)
        session = self.sessions.get(owner_key)
        restored_from_db = False
        created_session = False
        if session is not None:
            if (
                str(session.tenant_id) != str(tenant_id)
                or session.user_id != owner_user_id
            ):
                return _session_not_found(session_id, trace_id)
        elif any(cached.session_id == session_id for cached in self.sessions.values()):
            return _session_not_found(session_id, trace_id)
        elif has_requested_session:
            try:
                db_row = await self._db_get_session(
                    session_id, tenant_id, owner_user_id
                )
            except Exception as e:  # noqa: BLE001
                self._warn_db(e)
                db_row = None
            if db_row is not None:
                if not _session_matches_owner(db_row, tenant_id, owner_user_id):
                    return _session_not_found(session_id, trace_id)
                session = ChatSession(
                    session_id=session_id,
                    tenant_id=db_row["tenant_id"],
                    user_id=db_row["user_id"] or "",
                    title=db_row["title"] or "",
                    mode=db_row["mode"] or mode,
                    created_at=_dt_to_ts(db_row.get("created_at")),
                    updated_at=_dt_to_ts(db_row.get("updated_at")),
                    composition_id=db_row.get("composition_id"),
                    composition_revision=db_row.get("composition_revision"),
                    kernel=db_row.get("kernel"),
                    shared_context=dict(db_row.get("shared_context") or {}),
                )
                restored_from_db = True
            else:
                session = ChatSession(
                    session_id=session_id,
                    tenant_id=tenant_id,
                    user_id=owner_user_id,
                    title=user_input[:50],
                    mode=mode,
                    shared_context=dict(context),
                )
                created_session = True
        else:
            session = ChatSession(
                session_id=session_id,
                tenant_id=tenant_id,
                user_id=owner_user_id,
                title=user_input[:50],
                mode=mode,
                shared_context=dict(context),
            )
            created_session = True

        # Restored and cached sessions require a fresh owner check before writing.
        if not created_session:
            try:
                current_row = await self._db_get_session(
                    session_id, tenant_id, owner_user_id
                )
            except Exception as e:  # noqa: BLE001
                self._warn_db(e)
                if restored_from_db:
                    return _session_unavailable(session_id, trace_id)
            else:
                if current_row is None or not _session_matches_owner(
                    current_row, tenant_id, owner_user_id
                ):
                    return _session_not_found(session_id, trace_id)

        try:
            db_ok = await self._db_ensure_session(
                session_id=session_id,
                tenant_id=tenant_id,
                user_id=owner_user_id,
                title=session.title,
                mode=mode,
                shared_context=session.shared_context,
            )
        except _SessionNotFoundError:
            return _session_not_found(session_id, trace_id)

        self.sessions[owner_key] = session
        self._evict_l1_sessions()
        session.updated_at = time.time()
        session.mode = mode

        if db_ok:
            try:
                await self._db_append_message(
                    session_id,
                    tenant_id,
                    owner_user_id,
                    "user",
                    user_input,
                    {},
                )
            except _SessionNotFoundError:
                return _session_not_found(session_id, trace_id)
        session.messages.append(
            {
                "role": "user",
                "content": user_input,
                "timestamp": time.time(),
            }
        )

        logger.info(
            "User submitted task (session=%s, tenant=%s, mode=%s, trace_id=%s)",
            session_id,
            tenant_id,
            mode,
            trace_id,
        )

        try:
            # 桌面设备归属：统一链路（/v1/chat/submit、/v1/quick-execute）此前完全不设
            # 浏览器归属 / cua-driver 设备工具 —— client 项目在这里的 browser_* 会落到
            # 服务端自己的 Playwright 上，cua-driver_* 也没有桌面代理工具可用。与 SSE
            # 主循环（AgentRuntime.run）共用同一个绑定函数。
            from app.tools.context import set_tool_context
            from app.tools.device_context import apply_device_binding, project_locator_of

            locator = project_locator_of(context)
            raw_root = context.get("root_path")
            raw_plugin_names = context.get("plugin_names")
            set_tool_context(
                session_id=session_id,
                user_id=owner_user_id,
                tenant_id=tenant_id,
                project_locator=locator,
                project_root=raw_root.strip() if isinstance(raw_root, str) else "",
                project=(
                    str(context.get("project") or "")
                    if isinstance(context.get("project"), str)
                    else ""
                ),
                plugin_names=(
                    [str(n) for n in raw_plugin_names if str(n).strip()]
                    if isinstance(raw_plugin_names, (list, tuple))
                    else []
                ),
            )
            await apply_device_binding(locator)

            # 会话上下文注入: context.kb_id / kb_ids → 执行前 RAG 检索,片段拼接到 user_input 前
            kb_hits = 0
            kb_citations: list[dict[str, Any]] = []
            effective_input = user_input
            if ctx_kb_ids:
                kb_block, kb_hits, kb_citations = await self._retrieve_kb_context(
                    kb_ids=ctx_kb_ids,
                    query=user_input,
                    tenant_id=tenant_id,
                    user_id=str(user_id or ""),
                    trace_id=trace_id,
                )
                if kb_block:
                    effective_input = f"{kb_block}\n{user_input}"
                logger.info(
                    "KB context injected (kb_ids=%s, hits=%d, session=%s)",
                    ctx_kb_ids,
                    kb_hits,
                    session_id,
                )

            # 调用 TaskRouter (带模式选择)
            if mode == "agent":
                # Agent 直连 gateway，不经过 TaskRouter；OpenCode 的会话头仍须由
                # 这里设置。用实际 session_id，并在返回后精确复位，避免并发串线。
                from app.providers.session_context import reset_llm_session_id, set_llm_session_id

                session_token = set_llm_session_id(session_id)
                try:
                    result = await self._execute_via_agent(
                        effective_input,
                        tenant_id,
                        trace_id,
                        agent_config=ctx_agent,
                        attachments=attachments,
                        session_id=session_id,
                        user_id=owner_user_id,
                        llm_config=llm_config,
                        workbench_context=context,
                    )
                finally:
                    reset_llm_session_id(session_token)
            else:
                # 自动模式 (默认)
                if context:
                    # context (含 skill_names) 透传给 route_task,供意图/能力匹配阶段参考
                    result = await self.router.route_task(
                        user_input=effective_input,
                        tenant_id=tenant_id,
                        priority=TaskPriority.NORMAL,
                        trace_id=trace_id,
                        context=context,
                    )
                else:
                    result = await self.router.route_task(
                        user_input=effective_input,
                        tenant_id=tenant_id,
                        priority=TaskPriority.NORMAL,
                        trace_id=trace_id,
                    )

            # 提取最终输出
            # Fail loud: 执行器返回 status=error (如 gateway 未初始化) 时,
            # 不得包装成 success=True 响应,必须转入异常路径返回明确错误。
            if result.get("status") == "error":
                output_data = result.get("output")
                error_msg = (
                    output_data.get("error", "execution failed")
                    if isinstance(output_data, dict)
                    else "execution failed"
                )
                # auto 链路失败前的调用也是真实花掉的：把 TaskRouter 汇总的用量
                # 挂在异常上带到回包（与 `_execute_via_agent` 的失败路径同口径）。
                err = RuntimeError(str(error_msg))
                if isinstance(result.get("usage"), dict):
                    err.usage = result.get("usage")  # type: ignore[attr-defined]
                raise err

            # 聚合层只看"跑完没跑完"，全部子任务失败时仍会给出 status=completed。
            # 对调用方这必须是一次失败：否则首页快捷执行拿到的是 success=true +
            # 一段 subtasks_failed 的 JSON，界面把它当正常回答展示 —— 用户看到的就是
            # "点了执行，跳过去一堆 JSON / 像卡死了"。有成功子任务时保留部分结果。
            subtasks = result.get("subtasks") or []
            failed = [
                s
                for s in subtasks
                if str(s.get("status") or "") == TaskStatus.FAILED.value
            ]
            completed = [
                s
                for s in subtasks
                if str(s.get("status") or "") == TaskStatus.COMPLETED.value
            ]
            if failed and not completed:
                first_error = ""
                aggregated = result.get("output")
                if isinstance(aggregated, dict):
                    for item in aggregated.get("outputs") or []:
                        if isinstance(item, dict) and item.get("error"):
                            first_error = str(item["error"])
                            break
                err = RuntimeError(first_error or "所有子任务执行失败")
                if isinstance(result.get("usage"), dict):
                    err.usage = result.get("usage")  # type: ignore[attr-defined]
                raise err

            final_output = self._extract_output(result)

            # 结果元数据: 基础字段 + 上下文注入的可选字段 (kb_hits/kb_id/agent_name)
            meta: dict[str, Any] = {
                "task_id": result.get("task_id"),
                "duration_ms": result.get("total_duration_ms"),
                "subtasks": result.get("subtasks", []),
            }
            # 用量（agent 模式由 `_execute_via_agent` 带回；auto 模式由 TaskRouter
            # 的 UsageAccumulator 汇总意图理解 + agent:* 能力的调用）。**顶层与
            # metadata 各放一份**：网关两处都认（见 internal/api/unified_usage.go），
            # 这样老/新网关都能记账，不会因为"字段挪了个位置"就静默丢账。
            usage_block = result.get("usage")
            usage_missing = not isinstance(usage_block, dict)
            if not usage_missing:
                meta["usage"] = usage_block
            else:
                # 引擎没回报用量（纯工具链路 / 老版本）：显式标注，让网关"只记一次
                # 调用"而不是把 0 当成"已知无用量"。表里没有 usage_missing 列，持久化
                # 口径仍由 token 全 0 派生（计费接口的 zero_token_events）。
                meta["usage_missing"] = True
            # 多值用 kb_ids 呈现；同时保留单值的首个，避免既有前端
            # （metadata.kb_id 驱动的知识库引用标签）失效。
            if ctx_kb_ids:
                meta["kb_hits"] = kb_hits
                meta["kb_id"] = ctx_kb_ids[0]
                meta["kb_ids"] = ctx_kb_ids
                # 可点击的引用条目（P1-1）：kb_id/doc_id/doc_name/page 齐备时前端能把
                # 每条引用点回 `/knowledge/:kbId?doc=:docId`；缺 id 的条目仍可读。
                if kb_citations:
                    meta["kb_citations"] = kb_citations
            if mode == "agent":
                meta["agent_name"] = (ctx_agent or {}).get(
                    "name"
                ) or "unified_chat_agent"

            next_shared_context = {
                **session.shared_context,
                "last_output": final_output,
                "last_trace_id": trace_id,
            }
            if db_ok:
                try:
                    await self._db_append_message(
                        session_id,
                        tenant_id,
                        owner_user_id,
                        "assistant",
                        final_output,
                        dict(meta),
                    )
                    await self._db_touch_session(
                        session_id,
                        tenant_id,
                        owner_user_id,
                        mode,
                        next_shared_context,
                    )
                except _SessionNotFoundError:
                    return _session_not_found(session_id, trace_id)

            session.messages.append(
                {
                    "role": "assistant",
                    "content": final_output,
                    "timestamp": time.time(),
                    "metadata": dict(meta),
                }
            )
            session.shared_context.update(next_shared_context)

            # 发布结果到 ContextBus (publish_result 默认即 RESULT_PUBLISH)
            await publish_result(
                topic=f"chat.sessions.{session_id}",
                data={
                    "output": final_output,
                    "task_id": result.get("task_id"),
                    "trace_id": trace_id,
                },
                tenant_id=tenant_id,
            )

            logger.info(
                "Task completed (session=%s, task_id=%s, duration=%dms)",
                session_id,
                result.get("task_id"),
                result.get("total_duration_ms", 0),
            )

            return {
                "success": True,
                "session_id": session_id,
                "trace_id": trace_id,
                "output": final_output,
                # 顶层 usage：网关据此写 `usage_events`（引擎不记账）。
                "usage": usage_block if isinstance(usage_block, dict) else None,
                # 无用量时显式标注（见上面 meta["usage_missing"] 的注释）：
                # 网关记录调用、token 记 0，而不是把这次调用整个丢掉。
                "usage_missing": usage_missing,
                "metadata": {
                    **meta,
                    "subtasks_completed": result.get("output", {}).get(
                        "subtasks_completed", 0
                    ),
                },
            }

        except _SessionNotFoundError:
            return _session_not_found(session_id, trace_id)
        except Exception as e:
            logger.error(f"Task execution failed: {e}", exc_info=True)

            error_content = f"抱歉,执行失败: {str(e)}"
            if db_ok:
                try:
                    await self._db_append_message(
                        session_id,
                        tenant_id,
                        owner_user_id,
                        "assistant",
                        error_content,
                        {},
                        error=str(e),
                    )
                    await self._db_touch_session(
                        session_id,
                        tenant_id,
                        owner_user_id,
                        mode,
                        session.shared_context,
                    )
                except _SessionNotFoundError:
                    return _session_not_found(session_id, trace_id)
            session.messages.append(
                {
                    "role": "assistant",
                    "content": error_content,
                    "timestamp": time.time(),
                    "error": str(e),
                }
            )

            return {
                "success": False,
                "error": str(e),
                "session_id": session_id,
                "trace_id": trace_id,
                # 失败回合也可能已经消耗了 token（见 `_execute_via_agent` 的异常附件）。
                # 没有就是 None —— 不编一个 0 出来冒充"已知无用量"。
                "usage": getattr(e, "usage", None),
                "usage_missing": not isinstance(getattr(e, "usage", None), dict),
            }

    async def _execute_via_agent(
        self,
        user_input: str,
        tenant_id: int,
        trace_id: str,
        agent_config: dict[str, Any] | None = None,
        attachments: list[Any] | None = None,
            session_id: str = "",
            user_id: str = "",
            llm_config: dict[str, Any] | None = None,
            workbench_context: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        """通过 Agent 工作台执行

        agent_config (来自 context.agent) 可覆盖 SubAgent 的
        name / system_prompt / model / max_turns,缺省时保持现有默认值。
        """
        from types import SimpleNamespace

        from app.agent.guards import resolve_tools_mode
        from app.agent.multi_agent import SubAgent
        from app.agent.runtime import AgentRuntime
        from app.agent.subagent_execution import make_guarded_subagent_executor
        from app.composition.admission import admit_task_mode_cfg
        from app.main import get_gateway

        # 组合准入（S1）：与 /v1/agent/submit 共用同一套服务端裁决（admission.py）。
        # 开关关闭或未选组合时原样放行；选中但解析失败时 fail-closed，绝不降级到旧 mode。
        admission = admit_task_mode_cfg(
            SimpleNamespace(
                llm_config=llm_config or {},
                workbench_context=workbench_context or {},
            )
        )
        if admission.mode_cfg is None:
            logger.warning(
                "Composition admission rejected (unified chat, session=%s): %s",
                session_id,
                "; ".join(f"{d.code}:{d.ref}" for d in admission.diagnostics),
            )
            return {
                "status": "error",
                "output": {
                    "error": "composition_rejected",
                    "diagnostics": [
                        {"code": d.code, "message": d.message, "ref": d.ref}
                        for d in admission.diagnostics
                    ],
                },
            }
        mode_cfg = admission.mode_cfg
        composition = admission.composition
        if composition is not None:
            logger.info(
                "Unified chat composition: id=%s revision=%s kernel=%s fingerprint=%s",
                composition.id,
                composition.revision,
                composition.kernel,
                composition.fingerprint[:12],
            )

        try:
            gateway = await get_gateway()
        except RuntimeError:
            return {
                "status": "error",
                "output": {"error": "LLM gateway not initialized"},
            }

        agent_config = agent_config or {}

        # name 覆盖
        agent_name = str(agent_config.get("name") or "unified_chat_agent")

        # system_prompt 覆盖 (缺省保持现有默认)
        default_prompt = """你是一个多功能 AI 助手。请帮助用户完成各种任务,包括:
1. 数据分析和问题解答
2. 代码生成和调试
3. 文档编写和翻译
4. 知识库检索和信息查询

如果用户需要执行具体操作(如运行 Python 代码),请使用相应的工具。"""
        system_prompt = str(
            agent_config.get("system_prompt")
            or (mode_cfg.persona if composition is not None and mode_cfg.persona else "")
            or default_prompt
        )

        # model 覆盖 (缺省保持现有默认 gpt-4o-mini)
        model = str(agent_config.get("model") or "gpt-4o-mini")

        # max_turns 覆盖 (缺省与主路径一致，见 settings.max_turns)
        try:
            max_turns = int(agent_config.get("max_turns", 40) or 40)
        except (TypeError, ValueError):
            max_turns = 40
        if max_turns <= 0:
            max_turns = 40

        # Agent 自带的工具集：与 main.py 的 submit 路径同一语义 —— 非空就只放这些工具
        agent_tools = agent_config.get("tools")
        tools = (
            [t for t in agent_tools if isinstance(t, dict)]
            if isinstance(agent_tools, list)
            else None
        )
        if composition is not None:
            # 组合工具面是上限（K3/K4）：Agent 自带工具只能收窄；未带工具时按组合
            # 给出与 SSE 链路同口径的工具面（交互入口与执行能力协商）。
            from app.agent.runtime import EXECUTION_TOOL_NAMES
            from app.backends.context import get_backend
            from app.tools.registry import registry as local_tool_registry

            allowed_tools = (
                    set(mode_cfg.include_tools)
                    | set(mode_cfg.extra_tools)
                    | {"tool_search", "ask_user"}
            )
            if not get_backend().supports_execution():
                allowed_tools -= EXECUTION_TOOL_NAMES
            if tools is None:
                tools = [
                    {
                        "name": fn.get("name", ""),
                        "description": fn.get("description", ""),
                        "parameters": fn.get("parameters", {}),
                    }
                    for item in local_tool_registry.to_openai_tools()
                    if (fn := item.get("function") or {}).get("name") in allowed_tools
                ]
            else:
                tools = [t for t in tools if str(t.get("name") or "") in allowed_tools]

        # 子 Agent 的工具执行走主 Agent 同一条 guard 链（ToolGuard / 授权 / 审批 /
        # 副作用账本），不能直连注册表。会话身份显式带入；缺席时执行器从工具上下文兜底。
        runtime = AgentRuntime(gateway=gateway)
        runtime._current_mode = resolve_tools_mode((llm_config or {}).get("tools_mode"))
        tool_executor = make_guarded_subagent_executor(
            runtime,
            tenant_id=tenant_id,
            user_id=user_id,
            session_id=session_id,
        )

        agent = SubAgent(
            name=agent_name,
            description="通用助手 Agent",
            system_prompt=system_prompt,
            tools=tools,
            gateway=gateway,
            model=model,
            max_turns=max_turns,
            tool_executor=tool_executor,
        )

        # 附件 → 模型可见内容：与 SSE 链路**同一个判定**（app/media/attachments.py）。
        # 产出 OpenAI 风格 content parts 交给 SubAgent（它现在接收 parts，见
        # multi_agent.SubAgent.run），所以图片是真的交给模型看图，而不是退化成
        # 一句"请调用 vision_analyze"。
        task_input: str | list[dict[str, Any]] = user_input
        if attachments:
            from app.media.attachments import to_content_parts

            parts = await to_content_parts(attachments, model=model)
            if parts:
                content: list[dict[str, Any]] = []
                if user_input.strip():
                    content.append({"type": "text", "text": user_input})
                content.extend(parts)
                task_input = content

        # SubAgent.run 已实现: 真实调用并透传结果 (绝不返回伪造输出)
        agent_result = await agent.run(task=task_input, tenant_id=tenant_id)
        if not agent_result.success:
            # Fail loud: Agent 执行失败必须向上抛出,由 submit_task 返回 success=False
            #
            # 但**用量不能跟着丢**：失败前那几次 LLM 调用是真实花掉的。把用量挂在
            # 异常上带到回包里，网关照样记账（与 takeover 的"异常路径也要上报"同口径）。
            err = RuntimeError(
                f"Agent execution failed: {agent_result.error or 'unknown error'}"
            )
            err.usage = {  # type: ignore[attr-defined]
                "model": model,
                "input_tokens": int(agent_result.token_usage.get("input_tokens", 0) or 0),
                "output_tokens": int(agent_result.token_usage.get("output_tokens", 0) or 0),
                "cached_tokens": int(agent_result.token_usage.get("cached_tokens", 0) or 0),
            }
            raise err

        return {
            "status": "completed",
            "output": {
                "result": agent_result.output,
                "tool_calls": agent_result.tool_calls,
            },
            "total_duration_ms": int(agent_result.duration * 1000),
            # 用量随回包交给网关记账（`usage_events` 的唯一事实源在 Go 侧）。
            # 引擎不记账：这里只报**事实**，价格与归属由网关决定（见 openai_compat 的
            # 同一口径）。缺了它，统一任务模式的回合在计费页里**一行都没有** ——
            # 与 SSE 链路"有行无 token"是两种不同形态的漏账，都表现为"用量看起来是 0"。
            "usage": {
                "model": model,
                "input_tokens": int(agent_result.token_usage.get("input_tokens", 0) or 0),
                "output_tokens": int(agent_result.token_usage.get("output_tokens", 0) or 0),
                # SubAgent 的流式累计里没有单列缓存命中；显式写 0 而不是省略，
                # 让网关侧"没有这个字段"与"确实是 0"不会混淆。
                "cached_tokens": int(agent_result.token_usage.get("cached_tokens", 0) or 0),
            },
        }

    async def _retrieve_kb_context(
        self,
        kb_ids: list[str],
        query: str,
        tenant_id: int,
        trace_id: str,
        user_id: str = "",
        top_k: int = 5,
        limit: int = 12,
    ) -> tuple[str, int, list[dict[str, Any]]]:
        """基于 context.kb_id / kb_ids 做 RAG 检索 (复用 knowledge:kb_search 的 kb_search 工具)

        多选知识库时逐库检索，再按**轮询配额**合并（workbench_context.merge_by_quota），
        **结果按 kb 分组去重后**再拼成注入块：

        * 分组：不同库的 embedding/索引不同，分数不可比，混在一起模型也说不清
          "这句话出自哪个库"。注入块按库分节（``### 库名``），引用标签形如
          ``[库名 · 文件名 第 3 页]``；
        * 去重：同一份文档常被导入多个库（个人库 + 团队库），两库检索会返回**同一段文字**，
          不去重时它会在提示词里出现两遍，白占预算、还会让模型重复引用；
        * ``limit`` 是合并后的硬上限（保护多选时的首字节延迟）。

        返回 ``(引用块, 命中数, 引用列表)``；引用列表供上层写进 assistant metadata
        （``kb_citations``），前端据此渲染可点击的引用条目（``/knowledge/:kbId?doc=:docId``）。
        任何失败 (DB 不可用 / kb 不存在 / 无命中) 都降级为 ``("", 0, [])``，不阻断主任务。

        **身份必须传真实 user_id**：``kb_search`` 用工具上下文里的 user_id 做
        ``kb_access_allowed`` 归属校验。此前这里把 ``user_id`` 写成 ``tenant_id``，
        于是"自己的私有库"也判成越权、检索恒 0 命中（表现为"选了知识库但回答里没有
        任何引用"）。缺省时退回空串，由 kb_access_allowed 判为无权，而不是误认成
        某个用户的身份。

        **上限 5 个库**（与前端 ``contextChips.MAX_CONTEXT_KBS`` 对齐）：每个库都是一次
        分钟级的 LLM 推理，库数不设上限等于让一次对话的首字节等待变成库数的倍数。
        """
        # 去重保序 + 截断到上限（后端也做一遍：URL 里手写 20 个 kb 参数不该拖垮整轮对话）
        ordered = [k for k in dict.fromkeys(kb_ids or []) if k][:MAX_CONTEXT_KBS]
        if not ordered:
            return "", 0, []
        from app.tools.context import (
            get_all,
            get_tool_context,
            restore_context,
            set_tool_context,
        )

        prev_tool_ctx = get_all()
        try:
            from app.tools.kb import kb_search

            # kb_search 依赖工具上下文做归属校验。这里是在已有会话上下文里检索：
            # 只补缺失身份，不覆盖调用方已经写入的 session_id / user_id / tenant_id ——
            # 统一链路已用真实会话身份初始化工具上下文，改写成 task_<trace> / 空
            # user_id 会让检索归属校验对不上（或在并发请求间串会话）。
            kb_ctx: dict[str, Any] = {}
            if not str(get_tool_context("session_id", "") or "").strip():
                kb_ctx["session_id"] = f"task_{trace_id}" if trace_id else "chat_context_rag"
            if user_id and not str(get_tool_context("user_id", "") or "").strip():
                kb_ctx["user_id"] = user_id
            if tenant_id and not get_tool_context("tenant_id", None):
                kb_ctx["tenant_id"] = tenant_id
            if kb_ctx:
                set_tool_context(**kb_ctx)

            kb_names = await self._kb_display_names(ordered)
            # 每个库一组（组内保序），元素是"待注入的一行"; merge_by_quota 只认列表，
            # 因此分组信息挂在元素本身，渲染时再按 kb 聚合。
            groups: list[list[dict[str, Any]]] = []
            citations_out: list[dict[str, Any]] = []
            total_hits = 0
            seen: set[str] = set()

            def _remember(key: str) -> bool:
                """跨库去重：True 表示首次出现（该注入），False 表示重复。"""
                if key in seen:
                    return False
                seen.add(key)
                return True

            for kb_id in ordered:
                kb_name = kb_names.get(kb_id) or ""
                try:
                    result = await kb_search(kb_id=kb_id, query=query, top_k=top_k)
                except Exception as exc:  # noqa: BLE001 — 单库异常不得拖垮其余库
                    # kb_search 自己只吞 KnowledgeError；DB 抖动等仍会抛。多选场景下
                    # 让一个坏库把整轮 RAG 打空，比"少一个库的引用"糟得多。
                    logger.warning(
                        "KB context retrieval errored (kb_id=%s): %s", kb_id, exc
                    )
                    continue
                if not isinstance(result, dict) or "error" in result:
                    # 单个库失败不拖垮其余库：多选场景下不该因为一个坏 id 全盘降级
                    error = result.get("error") if isinstance(result, dict) else result
                    logger.warning(
                        "KB context retrieval skipped (kb_id=%s): %s", kb_id, error
                    )
                    continue
                # PageIndex 返回"答案 + 引用"而不是片段：答案本身就是要注入的上下文，
                # 引用提供可追溯来源（仍截断到 300 字符，与旧的片段注入同一预算口径）
                answer = str(result.get("answer") or "").strip()
                citations = [c for c in (result.get("citations") or []) if isinstance(c, dict)]
                total_hits += len(citations) or (1 if answer else 0)
                group: list[dict[str, Any]] = []
                # 答案也要去重：同一份文档在多个库里导过时，两个库的答案往往一字不差
                if answer and _remember(f"answer:{answer[:200]}"):
                    group.append(
                        {"kb_id": kb_id, "kb_name": kb_name, "text": answer[:300]}
                    )
                for cite in citations[: top_k or 3]:
                    doc_name = str(cite.get("doc_name") or "").strip() or "文档"
                    page = cite.get("page")
                    page_no = page if isinstance(page, int) and page > 0 else None
                    text = str(cite.get("snippet") or "").strip()[:300]
                    doc_id = str(cite.get("doc_id") or "")
                    # 去重键优先用稳定坐标（文档 + 页 + 块），缺失时退回文本内容
                    key = (
                        f"cite:{doc_id or doc_name}:{page_no or ''}:{cite.get('block_id') or ''}"
                        if (doc_id or doc_name)
                        else f"text:{text[:160]}"
                    )
                    if not _remember(key):
                        continue
                    prefix = f"{kb_name} · " if kb_name else ""
                    label = f"{prefix}{doc_name}"
                    if page_no:
                        label = f"{label} 第 {page_no} 页"
                    group.append(
                        {
                            "kb_id": kb_id,
                            "kb_name": kb_name,
                            "text": f"[{label}] {text}" if text else f"[{label}]",
                            "citation": {
                                "kb_id": kb_id,
                                "kb_name": kb_name,
                                "doc_id": doc_id,
                                "doc_name": doc_name,
                                "page": page_no,
                                "block_id": str(cite.get("block_id") or ""),
                                "snippet": text,
                            },
                        }
                    )
                group = [item for item in group if item.get("text")]
                if group:
                    groups.append(group)

            merged = merge_by_quota(groups, limit)
            if not merged:
                return "", 0, []

            # 按 kb 分组渲染：轮询配额保证"每个库都有代表"，分组只是呈现方式
            sections: list[tuple[str, list[str]]] = []
            for item in merged:
                kb_id = str(item.get("kb_id") or "")
                title = str(item.get("kb_name") or kb_id)
                for name, group_lines in sections:
                    if name == title:
                        group_lines.append(str(item.get("text") or ""))
                        break
                else:
                    sections.append((title, [str(item.get("text") or "")]))

            lines: list[str] = []
            for title, items in sections:
                # 单库且已有名字时也分节：模型据此能回答"分别出自哪些库"
                lines.append(f"### {title}")
                lines.extend(f"- {text}" for text in items)
            block = "【知识库引用】\n" + "\n".join(lines)

            for item in merged:
                citation = item.get("citation")
                if isinstance(citation, dict):
                    citations_out.append(citation)
            return block, total_hits, citations_out

        except Exception as e:  # noqa: BLE001 — 检索失败不阻断主任务
            logger.warning("KB context retrieval failed (kb_ids=%s): %s", kb_ids, e)
            return "", 0, []
        finally:
            restore_context(prev_tool_ctx)

    async def _kb_display_names(self, kb_ids: list[str]) -> dict[str, str]:
        """批量取库名（注入块与引用标签用）。

        取不到就返回空表：库名是**展示**信息，缺了用 id 顶替即可，绝不能因此让
        检索本身失败。用 ``id::text = ANY($1)`` 而不是 uuid 数组：调用方传进来的是
        从 URL/context 来的字符串，让 PG 做类型转换比在 Python 侧校验更省事。
        """
        if not kb_ids:
            return {}
        try:
            rows = await get_pool().fetch(
                "SELECT id::text AS id, name FROM knowledge_bases WHERE id::text = ANY($1)",
                list(kb_ids),
            )
        except Exception as exc:  # noqa: BLE001
            logger.debug("KB display names unavailable: %s", exc)
            return {}
        return {str(row["id"]): str(row["name"] or "") for row in rows}

    def _extract_output(self, result: dict[str, Any]) -> str:
        """从执行结果中提取最终输出"""
        output_data = result.get("output", {})

        if isinstance(output_data, dict):
            # 查找最后一个成功的子任务输出
            outputs = output_data.get("outputs", [])
            for output_item in reversed(outputs):
                if output_item.get("output"):
                    return json.dumps(
                        output_item["output"], ensure_ascii=False, indent=2
                    )[:4000]

            # 降级: 返回摘要
            return json.dumps(output_data, ensure_ascii=False, indent=2)[:2000]

        elif isinstance(output_data, str):
            return output_data[:4000]

        else:
            return str(output_data)

    async def get_session_messages(
        self,
        session_id: str,
        tenant_id: int | None = None,
        user_id: str | None = None,
        limit: int = 50,
    ) -> dict[str, Any]:
        """获取会话消息历史 (DB 优先,内存兜底)

        S 安全修复:必须提供 tenant_id 并校验会话归属,杜绝跨租户读取消息。

        返回结构保持兼容:
        {success, session_id, messages: [{role, content, timestamp, metadata?, error?}], shared_context}
        timestamp 为 Unix 秒 (由 DB created_at 转换)。
        """
        if not tenant_id:
            return {"success": False, "error": "tenant_id is required"}
        # 只校验 tenant 不够：同租户的其他用户拿到 session_id 就能读别人的消息。
        # 会话归属是用户级的，租户只是它的外边界。空白身份（"   "）不是身份：
        # 它会把不同调用者塞进同一个"空白"域，因此先规约再判空。
        user_id = str(user_id or "").strip()
        if not user_id:
            return {"success": False, "error": "user_id is required"}
        owner_key = _session_owner_key(tenant_id, user_id, session_id)

        # 1) DB 优先: 读库为准,保证多实例一致
        try:
            pool = get_pool()
        except RuntimeError:
            pool = None

        if pool is not None:
            try:
                row = await pool.fetchrow(
                    "SELECT tenant_id, title, mode, shared_context "
                    "FROM unified_sessions "
                    "WHERE id = $1 AND tenant_id = $2 AND user_id = $3",
                    session_id,
                    tenant_id,
                    user_id,
                )
                if row is None:
                    return _session_not_found(session_id)
                rows = await pool.fetch(
                    "SELECT m.role, m.content, m.metadata, m.error, m.created_at "
                    "FROM unified_messages AS m "
                    "JOIN unified_sessions AS s ON s.id = m.session_id "
                    "WHERE m.session_id = $1 AND s.tenant_id = $2 AND s.user_id = $3 "
                    "ORDER BY m.created_at, m.id LIMIT $4",
                    session_id,
                    tenant_id,
                    user_id,
                    limit,
                )
                messages: list[dict[str, Any]] = []
                for m in rows:
                    msg: dict[str, Any] = {
                        "role": m["role"],
                        "content": m["content"],
                        "timestamp": _dt_to_ts(m["created_at"]),
                    }
                    if m.get("metadata"):
                        msg["metadata"] = m["metadata"]
                    if m.get("error"):
                        msg["error"] = m["error"]
                    messages.append(msg)
                shared_context = dict(row["shared_context"] or {})
                # 回填 L1 缓存 (DB 不可用时内存兜底仍可读到最新)
                cache = self.sessions.get(owner_key)
                if (
                    cache is not None
                    and str(cache.tenant_id) == str(tenant_id)
                    and cache.user_id == user_id
                ):
                    cache.messages = messages
                    cache.shared_context = shared_context
                return {
                    "success": True,
                    "session_id": session_id,
                    "messages": messages,
                    "shared_context": shared_context,
                }
            except Exception as e:  # noqa: BLE001 — 表缺失/连接异常 → 降级内存
                self._warn_db(e)

        # 2) 内存兜底 (DB 不可用,维持旧版行为)
        session = self.sessions.get(owner_key)
        # 与 DB 路径保持同一套归属规则：tenant 与 user 都要匹配。
        if (
            not session
            or getattr(session, "tenant_id", None) != tenant_id
            or getattr(session, "user_id", None) != user_id
        ):
            return _session_not_found(session_id)

        return {
            "success": True,
            "session_id": session_id,
            "messages": session.messages[-limit:],
            "shared_context": session.shared_context,
        }


# ── 全局单例 ───────────────────────────────────────────────────────
_global_chat_handler: UnifiedChatHandler | None = None


def get_chat_handler() -> UnifiedChatHandler:
    """获取全局聊天处理器 (单例模式)"""
    global _global_chat_handler
    if _global_chat_handler is None:
        _global_chat_handler = UnifiedChatHandler()
    return _global_chat_handler


# ── FastAPI 路由（六大工作台统一对话入口） ──────────────────────────
from fastapi import APIRouter, Request  # noqa: E402

router = APIRouter(tags=["chat"])


# ── Agent 关联目标的补全（模块级：统一链路专用）─────────────────────────────
#
# SSE 链路（/v1/agent/submit）经 Go 网关的 resolveAgentContext 补全
# （internal/api/agents.go:722）；统一链路的 /v1/chat/submit 是直通代理，不经那道
# 补全，所以必须在这里做 —— 否则前端"带 Agent 进对话"在统一模式下静默退化成
# "没带 Agent"：无报错、无日志，只是人格与工具都没了。


def _decode_json_column(value: Any) -> Any:
    """解析 json / jsonb 列（pgx 对 json 列可能给 str，对 jsonb 可能给 list/dict）。"""
    if value is None:
        return None
    if isinstance(value, (list, dict)):
        return value
    if isinstance(value, (str, bytes, bytearray)):
        try:
            return json.loads(value)
        except (json.JSONDecodeError, TypeError, ValueError):
            return None
    return None


def _string_list(value: Any) -> list[str]:
    """把 jsonb 字符串数组收敛成去空列表（非字符串项丢弃）。"""
    decoded = _decode_json_column(value)
    if not isinstance(decoded, list):
        return []
    return [item.strip() for item in decoded if isinstance(item, str) and item.strip()]


def agent_payload_from_row(row: Any) -> dict[str, Any]:
    """把 agents 表的一行转成 context.agent 的形态。

    字段口径与 Go 网关的 agentContextPayload（internal/api/agents.go:652）一致：
    name / system_prompt / max_turns / model / tools / kb_id / skills / plugins。
    两者必须同步 —— 否则同一条前端请求走不同链路，Agent 的能力会不一样。
    """
    data = dict(row)
    payload: dict[str, Any] = {}

    name = str(data.get("name") or "").strip()
    if name:
        payload["name"] = name
    prompt = str(data.get("system_prompt") or "").strip()
    if prompt:
        payload["system_prompt"] = prompt

    max_turns = data.get("max_turns")
    if isinstance(max_turns, int) and max_turns > 0:
        payload["max_turns"] = max_turns

    # model 存在 llm_config 里（与 Go 侧 agentModel 同口径）
    llm_config = _decode_json_column(data.get("llm_config"))
    if isinstance(llm_config, dict) and llm_config.get("model"):
        payload["model"] = str(llm_config["model"])

    tools = _decode_json_column(data.get("tools"))
    if isinstance(tools, list):
        dict_tools = [t for t in tools if isinstance(t, dict)]
        if dict_tools:
            payload["tools"] = dict_tools

    kb_id = str(data.get("kb_id") or "").strip()
    if kb_id:
        payload["kb_id"] = kb_id
    skills = _string_list(data.get("skills"))
    if skills:
        payload["skills"] = skills
    plugins = _string_list(data.get("plugins"))
    if plugins:
        payload["plugins"] = plugins

    return payload


def apply_agent_bindings(context: dict[str, Any], payload: dict[str, Any]) -> None:
    """把 Agent 自带的绑定提升到 context 顶层；已有显式选择时不覆盖。

    与 Go 网关的 applyAgentBindings（internal/api/agents.go）同口径：用户显式带了
    知识库/技能/插件就以用户的选择为准，Agent 的绑定只补空缺。
    """
    if not context_ids(context, "kb") and payload.get("kb_id"):
        context["kb_id"] = payload["kb_id"]
    if not context.get("skill_names") and payload.get("skills"):
        context["skill_names"] = payload["skills"]
    if not context.get("plugin_names") and payload.get("plugins"):
        context["plugin_names"] = payload["plugins"]


async def load_agent_payload(
    agent_id: str, tenant_id: int, user_id: str
) -> dict[str, Any] | None:
    """按 id 取 Agent 配置；不存在/非本人/DB 不可用时返回 None（不阻断对话）。"""
    if not agent_id.strip():
        return None
    try:
        pool = get_pool()
        row = await pool.fetchrow(
            "SELECT name, system_prompt, max_turns, llm_config, tools, kb_id, skills, plugins "
            "FROM agents WHERE id::text = $1 AND tenant_id = $2 AND user_id = $3",
            agent_id,
            tenant_id,
            user_id,
        )
    except Exception as exc:  # noqa: BLE001 — 降级为"这次没带 Agent"
        logger.warning("workbench: agent context fallback unavailable: %s", exc)
        return None
    if row is None:
        logger.warning(
            "workbench: agent not found for context fallback (id=%s)", agent_id
        )
        return None
    return agent_payload_from_row(row)


@router.post("/v1/chat/submit")
async def submit_chat(request: Request) -> dict[str, Any]:
    """统一任务提交入口：TaskRouter 自动编排六大工作台能力

    Body: {message/user_input, tenant_id?, session_id?, mode?, context?}
    context (可选 dict): 跨工作台会话上下文注入 —
        kb_id (str): 执行前 RAG 检索,片段以【知识库引用】拼接到输入前
        agent (dict): mode=agent 时覆盖 SubAgent 配置 (system_prompt/model/max_turns/name)
        skill_names (list[str]): 透传 TaskRouter 作能力匹配提示
    Go 网关代理时追加 ?user_id=<claims.UserID>，作为 tenant_id 兜底。
    """
    body = await request.json()
    user_input = str(body.get("message") or body.get("user_input") or "")
    if not user_input.strip():
        return {"success": False, "error": "message is required"}

    # 多租户隔离:query 的 tenant_id 由 Go 网关从已验证 JWT claims 可信注入,
    # 必须优先于 body 中客户端可伪造的 tenant_id(S 安全修复,防止跨租户)。
    # 两者都存在且不一致时直接拒绝,绝不允许以客户端 body 覆盖可信身份。
    query_tid = str(request.query_params.get("tenant_id") or "")
    body_tid = str(body.get("tenant_id") or "")
    if query_tid and body_tid and query_tid != body_tid:
        return {"success": False, "error": "tenant_id mismatch"}
    tenant_id = query_tid or body_tid
    if not tenant_id:
        return {"success": False, "error": "tenant_id is required"}

    handler = get_chat_handler()
    context = body.get("context")
    if context is not None and not isinstance(context, dict):
        return {"success": False, "error": "context must be an object"}
    # user_id 持久化标识 (Go 网关代理时追加 ?user_id=<claims.UserID>)。
    # 同 tenant_id 逻辑:query 可信优先,防止客户端伪造 user_id 冒充他人。
    query_uid = str(request.query_params.get("user_id") or "")
    body_uid = str(body.get("user_id") or "")
    if query_uid and body_uid and query_uid != body_uid:
        return {"success": False, "error": "user_id mismatch"}
    # H26：鉴权中间件把"完全不带 query 身份"的请求当作 body 身份端点放行
    # （见 app/middleware/auth.py 分支①）—— 于是本入口此前只凭 body 里的
    # tenant_id 就能进 submit_task，而 submit_task 在 user_id 为空时把所有者
    # 退化成 tenant_id（"同租户公共域"）。结果：所有不带身份的调用者共享一个
    # owner 域，可以互相续写/读取对方的会话。写入路径必须 fail-closed：
    # 身份只从可信来源取（query、body；两者一致性已校验，middleware 已验证的
    # request.state 兜底），取不到就拒绝，绝不退化成 tenant 级公共会话。
    state_uid = str(getattr(request.state, "user_id", "") or "")
    user_id = (query_uid or body_uid or state_uid).strip()
    if not user_id:
        return {"success": False, "error": "user_id is required"}
    # P1-d：此前完全忽略 body.llm_config → 界面上切换模型/模式对这条链路
    # （ChatView 的 sendUnified 走的正是它）完全无效。这里读出来交给 ChatHandler
    # 落进会话 shared_context 并透传给 TaskRouter（意图理解等步骤的模型/provider 由此决定）。
    llm_config = body.get("llm_config")
    if not isinstance(llm_config, dict):
        llm_config = {}
    # 媒体库附件（与 SSE 链路同名字段）。统一链路的执行端（SubAgent）只吃字符串，
    # 所以这里带上后由 `submit_task` 渲染成文本 —— 渲染口径与 SSE 链路共用一处
    # （app/media/attachments.py）。
    attach_raw = body.get("attachments")
    attachments = attach_raw if isinstance(attach_raw, list) else []
    # tenant_id 列已收窄为 smallint（int），在请求边界把字符串规约到整数域。
    from app.tools.context import to_tenant_int

    # tenant 0 不是有效归属（DB 里是"无租户"桶），与 app/api/memory.py 的
    # _conflict_scope 同口径：没有可信租户时拒绝写入，而不是落进公共桶。
    tenant = to_tenant_int(tenant_id)
    if tenant <= 0:
        return {"success": False, "error": "tenant_id is required"}

    return await handler.submit_task(
        user_input=user_input,
        tenant_id=tenant,
        session_id=body.get("session_id"),
        mode=str(body.get("mode", "auto")),
        context=context,
        user_id=user_id,
        llm_config=llm_config,
        attachments=attachments,
    )


@router.get("/v1/chat/sessions/{session_id}/messages")
async def get_messages(
    request: Request, session_id: str, limit: int = 50
) -> dict[str, Any]:
    """获取会话消息历史（含跨工作台共享上下文）

    S 安全修复:强制租户校验。tenant_id 优先取 Go 网关可信注入的
    ?tenant_id= 查询参数,缺省尝试 request.state.tenant_id(中间件设置时)。
    """
    _raw_tid = request.query_params.get("tenant_id") or getattr(request.state, "tenant_id", "") or ""
    try:
        tenant_id = int(_raw_tid) if _raw_tid else 0
    except (TypeError, ValueError):
        tenant_id = 0
    # 会话归属是用户级的：网关注入的 ?user_id= 与 tenant 一样必须透传下来，
    # 否则同租户内可跨用户读取他人会话消息。空白值等同缺失（见 handler 侧判定）。
    user_id = (
        str(request.query_params.get("user_id") or "")
        or str(getattr(request.state, "user_id", "") or "")
    ).strip()
    handler = get_chat_handler()
    return await handler.get_session_messages(
        session_id, tenant_id=tenant_id, user_id=user_id, limit=limit
    )
