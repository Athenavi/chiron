"""Agents API endpoints."""

from __future__ import annotations

import logging
from typing import TYPE_CHECKING, Any

from fastapi import APIRouter
from pydantic import BaseModel

if TYPE_CHECKING:  # 仅注解用；运行期在函数内延迟导入（避免 runtime ↔ api 的导入环）
    from app.agent.runtime import ApprovalDecision

logger = logging.getLogger(__name__)

router = APIRouter(tags=["agents"])


class AgentDispatchRequest(BaseModel):
    task: str
    agent_type: str = ""
    # 完整 Agent 配置（Go 从 DB agents 表读取后传入）→ SubAgent 真执行
    name: str = ""
    description: str = ""
    system_prompt: str = ""
    tools: list[dict[str, Any]] = []
    model: str = ""
    max_turns: int = 40
    max_tokens: int = 0
    temperature: float = 0.7
    tenant_id: int = 0
    user_id: str = ""
    session_id: str = ""
    # 工作台上下文（Go 网关注入）：root_path / project / project_locator / isolation 等，
    # 与 /v1/chat/submit 同形。client 项目的 browser_* / cua-driver_* 按其中的
    # project_locator 路由到用户桌面，不能在服务端本地执行。
    context: dict[str, Any] = {}
    # 工作台绑定（Go 的 agents 表新增列）：Agent 自带的知识库与技能
    kb_id: str = ""
    skills: list[str] = []


@router.post("/v1/agents/dispatch")
async def dispatch_agent(body: AgentDispatchRequest) -> dict[str, Any]:
    """
    派发 Agent 任务。

    - 携带 system_prompt（Go 传入 DB 配置）：用 SubAgent 执行完整 agent loop
      （LLM 流式 + 工具调用 + 多轮），返回真实结果。
    - 否则（工具链调用）：回退到内存 registry 的假派发。
    """
    if body.system_prompt.strip():
        # 标记用户活跃（驱动 MCP 插件轮询范围）
        from app.main import touch_user

        touch_user(str(body.tenant_id))

        # 延迟导入：避免 app.main ↔ app.api 循环依赖
        from app.agent.multi_agent import SubAgent
        from app.main import get_gateway

        try:
            gateway = await get_gateway()
        except RuntimeError:
            gateway = None
        if gateway is None:
            return {
                "success": False,
                "error": "LLM gateway not initialized",
                "output": "",
            }

        # 工作台绑定：Agent 自带的知识库与技能。
        # SubAgent 只接受一个 system_prompt（没有 skills/rag 注入口），所以先转成文本附上；
        # 这样"给这个 Agent 配好知识库/技能"在派发链路里才真正生效。
        binding = await _workbench_binding(body, gateway)
        system_prompt = f"{body.system_prompt}\n\n{binding}" if binding else body.system_prompt

        from app.agent.guards import resolve_tools_mode
        from app.agent.runtime import AgentRuntime
        from app.agent.subagent_execution import make_guarded_subagent_executor
        from app.tools.device_context import project_locator_of

        workbench_context = body.context if isinstance(body.context, dict) else {}
        locator = project_locator_of(workbench_context)

        # 子 Agent 的工具执行必须与主 Agent 共用同一条 guard 链（ToolGuard /
        # 服务端授权 / 审批 / 副作用账本），不能直连注册表；请求级派发没有人
        # 盯着，需要确认的工具会被显式拒绝而不是静默执行。
        runtime = AgentRuntime(gateway=gateway)
        raw_llm_config = workbench_context.get("llm_config")
        runtime._current_mode = resolve_tools_mode(
            raw_llm_config.get("tools_mode") if isinstance(raw_llm_config, dict) else None
        )
        tool_executor = make_guarded_subagent_executor(
            runtime,
            tenant_id=body.tenant_id,
            user_id=str(body.user_id or ""),
            session_id=str(body.session_id or ""),
        )

        agent = SubAgent(
            name=body.name or body.agent_type or "agent",
            description=body.description or "",
            system_prompt=system_prompt,
            tools=body.tools or None,
            gateway=gateway,
            model=body.model or "deepseek-chat",
            max_turns=body.max_turns or 40,
            max_tokens=body.max_tokens,
            temperature=body.temperature or 0.7,
            tool_executor=tool_executor,
        )
        # 这条派发是请求级的旁路（不在某个 run 的 task 里）：显式设置会话标识，
        # 让 multi_agent 的 chat_stream 与主链路一样有稳定的 provider 路由。
        from app.providers.session_context import (
            reset_llm_session_id,
            set_llm_session_id,
            stable_key,
        )

        # 项目/设备绑定：Go 网关注入的 context 决定本轮的项目根与设备归属。
        # 与主循环 / 统一链路共用 apply_device_binding：client 项目的 browser_*
        # 与 cua-driver_* 必须在用户桌面执行，不能落到服务端本地实现。
        from app.tools.browser import set_device_project
        from app.tools.context import (
            get_all,
            get_project_locator,
            restore_context,
            set_tool_context,
        )
        from app.tools.device_context import apply_device_binding

        raw_root = workbench_context.get("root_path")
        raw_project = workbench_context.get("project")
        raw_plugins = workbench_context.get("plugin_names")
        prev_tool_ctx = get_all()
        prev_locator = get_project_locator()

        _session_token = set_llm_session_id(
            str(body.session_id or f"agent-dispatch:{body.tenant_id}:{stable_key(body.task)}")
        )
        try:
            set_tool_context(
                session_id=body.session_id or "",
                user_id=str(body.user_id or "") or str(body.tenant_id or "anonymous"),
                tenant_id=body.tenant_id,
                project_locator=locator,
                project_root=raw_root.strip() if isinstance(raw_root, str) else "",
                project=raw_project if isinstance(raw_project, str) else "",
                plugin_names=(
                    [str(n) for n in raw_plugins if str(n).strip()]
                    if isinstance(raw_plugins, (list, tuple))
                    else []
                ),
            )
            await apply_device_binding(locator)
            result = await agent.run(
                task=body.task,
                context={
                    "session_id": body.session_id,
                    "user_id": body.user_id,
                    "project_locator": locator,
                },
                tenant_id=body.tenant_id,
            )
        finally:
            reset_llm_session_id(_session_token)
            restore_context(prev_tool_ctx)
            set_device_project(
                str(prev_locator.get("id") or ""),
                str(prev_locator.get("provider") or ""),
            )
        return {
            "success": result.success,
            "output": result.output,
            "error": result.error,
            "tool_calls": result.tool_calls,
            "token_usage": result.token_usage,
            "duration": result.duration,
            "session_id": body.session_id,
        }

    # 没有 system_prompt ⇒ 拿不到 Agent 的真实配置（Go 从 DB agents 表读出后随请求传入）。
    # 此前这里回退到一个"内存 registry 的假派发"：返回 status=dispatched，但**什么都没做** ——
    # 调用方与模型都会以为任务已经派出去了。宁可显式失败，也不谎报成功
    # （「失败要显式」）。
    return {
        "success": False,
        "error": (
            "agent dispatch needs a configured agent: system_prompt is empty. "
            "Supply the agent configuration (the gateway reads it from the agents table), "
            "or use the `subagent` tool for ad-hoc delegation."
        ),
        "output": "",
    }


async def _workbench_binding(body: AgentDispatchRequest, gateway: Any) -> str:
    """把 Agent 自带的知识库与技能转成 system_prompt 的补充段落。

    SubAgent 只接受一个 system_prompt —— 没有 skills/rag 注入口。所以这里在派发前
    把它们变成文本：技能列成清单（让模型知道有哪些手段），知识库做一次检索并把
    命中片段附上。任何一步失败都只丢那一段，不影响 Agent 正常执行。
    """
    sections: list[str] = []

    if body.skills:
        try:
            from app.skill.store import SkillStore

            store = SkillStore(tenant_id=body.tenant_id, user_id=body.user_id)
            wanted = {s.strip() for s in body.skills if isinstance(s, str) and s.strip()}
            lines = [
                f"- {skill.name}: {skill.description}" if skill.description else f"- {skill.name}"
                for skill in store.list()
                if skill.name in wanted
            ]
            if lines:
                sections.append("## 可用技能\n\n" + "\n".join(lines))
        except Exception as exc:  # pragma: no cover - 降级路径
            logger.warning("agent binding: skill lookup failed: %s", exc)

    if body.kb_id:
        try:
            from app.db import get_pool
            from app.knowledge.service import answer_question

            # H77：先授权，再检索。
            #
            # 此前这里按 kb_id 直接查库、拿**库主**的 user_id 去 `answer_question`：
            # 于是 Agent 的 `kb_id` 可以填任意人的私有库，派发时用库主身份检索，
            # 答案与引用原样注入到调用者的对话里 —— 授权被"以所有者身份调用"绕过去了。
            # 现在：库主的 user_id 只用于**解析 provider（Cloud key 是用户级的）**，
            # 调用者身份单独传入 `answer_question`，由 service 层统一校验可见性。
            pool = get_pool()
            kb_row = await pool.fetchrow(
                "SELECT id, tenant_id, user_id, COALESCE(visibility, '') AS visibility "
                "FROM knowledge_bases WHERE id = $1",
                body.kb_id,
            )
            if kb_row is not None:
                from app.kb_access import kb_access_allowed

                caller_tenant = int(body.tenant_id or 0)
                if not kb_access_allowed(kb_row, str(body.user_id or ""), caller_tenant):
                    # 不区分"没有这个库"与"无权访问"：两者都只能看到同一句话，
                    # 否则 kb_id 就成了一个存在性探针。
                    logger.warning(
                        "agent binding: knowledge base not accessible (kb_id=%s caller=%s)",
                        body.kb_id,
                        body.user_id,
                    )
                else:
                    answer, _provider = await answer_question(
                        kb_id=body.kb_id,
                        user_id=str(kb_row["user_id"]),
                        question=body.task,
                        caller_user_id=str(body.user_id or ""),
                        caller_tenant_id=caller_tenant,
                    )
                text = (answer.answer or "").strip()
                if text:
                    if len(text) > 1500:
                        text = text[:1500] + "…"
                    section = "## 知识库参考\n\n" + text
                    # 引用（文件名 / 页码）一并给出：没有出处的答案在对话里无法核对。
                    refs = [
                        f"- {c.doc_name}"
                        + (f" 第 {c.page} 页" if isinstance(c.page, int) and c.page > 0 else "")
                        for c in (answer.citations or [])[:5]
                        if c.doc_name or c.page
                    ]
                    if refs:
                        section += "\n\n引用：\n" + "\n".join(refs)
                    sections.append(section)
        except Exception as exc:  # pragma: no cover - 降级路径
            logger.warning("agent binding: knowledge query failed: %s", exc)

    return "\n\n".join(sections)


class AgentApprovalRequest(BaseModel):
    """工具审批决策请求（Go 网关 /v1/agent/approval 转发而来）。

    **兼容两种形态**（C5）：
    * 旧（已发布前端）：只发 `approved: bool`；
    * 新：发 `decision: approve|reject|edit`，`edit` 时 `arguments` 必填。

    `decision` 缺省视同现有语义（由 `approved` 推导）—— 不破坏已发布前端。
    """

    tool_call_id: str
    approved: bool | None = None
    decision: str = ""
    #: `decision=edit` 时必填：**编辑后的完整参数对象**（JSON 字符串，整份替换而非补丁）
    arguments: str = ""
    reason: str = ""
    session_id: str = ""
    user_id: str = ""


def _parse_approval_decision(body: AgentApprovalRequest) -> ApprovalDecision | str:
    """归一成 `ApprovalDecision` —— **委托** `runtime.parse_approval_payload`。

    不在这里重复实现解析：同路径的两个端点（见 `AgentApprovalRequest` 的说明）必须同源，
    否则"哪份生效"就会变成行为差异。
    """
    from app.agent.runtime import parse_approval_payload

    return parse_approval_payload(
        approved=body.approved,
        decision=body.decision,
        arguments=body.arguments,
        reason=body.reason,
    )


@router.post("/v1/agent/approval")
async def submit_agent_approval(body: AgentApprovalRequest) -> dict[str, Any]:
    """处理工具审批决策（三态栅栏"确认"态的回调；C5 起支持 `edit`）。

    多副本语义：优先唤醒**本实例**正在等待的 runtime（零延迟）；若本实例无人等待
    （决策被路由到其它副本），则写 Redis 决策键，由正在等待的副本取走 ——
    这样审批不再依赖会话亲和路由，副本扩缩容期间也能正确送达。

    `edit` 的**安全约束**（重跑 `tool_policy` 分级、级别升高则不执行、票据重写为编辑后
    参数、双份参数落审计）全部由 runtime 侧实施 —— 本条路径只负责把决策**如实**投递。
    """
    from app.agent.runtime import submit_approval_global

    if not body.tool_call_id:
        return {"ok": False, "error": "tool_call_id is required"}

    decision = _parse_approval_decision(body)
    if isinstance(decision, str):
        return {"ok": False, "error": decision}

    ok = await submit_approval_global(body.tool_call_id, decision, body.user_id)
    return {
        "ok": ok,
        "tool_call_id": body.tool_call_id,
        "decision": decision.decision,
        "approved": decision.approved,
    }
