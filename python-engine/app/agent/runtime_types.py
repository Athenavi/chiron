"""Agent run 的数据类型与审批决策取值（从 `app/agent/runtime.py` 纯移动而来）。

为什么单独立一个模块：这些类型是 run 的**数据面**，被 runtime、测试与若干旁路模块引用；
它们与那个 3000+ 行的状态机放在同一文件里，任何读者都要先翻过半屏代码才能找到类型定义。

⚠️ 这里**只放类型与取值**：不含任何逻辑、不含 `AgentRuntime`。`runtime.py` 通过
`from app.agent.runtime_types import ...` 再导出，**既有 import 路径一律不变**。

再导出的写法说明：`runtime.py` 里那些逐条的 `X as X` 看着啰嗦，但它是两份约束的交集 ——
mypy 的 `no-implicit-reexport` 要求 `as` 别名才算"显式导出"；本仓库 ruff 的 isort 配置
（`combine-as-imports=false`）会把带别名的再导出拆成逐条。**不要合并成一行。**
"""

from __future__ import annotations

import json
import time
from dataclasses import dataclass, field
from typing import Any


@dataclass
class AgentTask:
    """Agent 任务定义"""

    id: str
    tenant_id: int
    user_id: str
    session_id: str
    content: str
    #: M19：**网关侧这一轮的 turn id**（提交载荷 `turn_id` 透传）。引擎自己生成的
    #: `id` 是内部任务标识，与 `turns` 表无关；只有这个字段能把一次 run 与网关已经
    #: 计过费的回合对应起来。无人值守的续跑段没有它（那一整段正是要对账补的缺口）。
    turn_id: str = ""
    system_prompt: str = ""
    history: list[dict[str, Any]] = field(default_factory=list)
    tools: list[dict[str, Any]] = field(default_factory=list)
    llm_config: dict[str, Any] = field(default_factory=dict)
    #: 轮数上限。与 `settings.max_turns` 同一基准：各入口（主对话 / 工作台 Agent /
    #: 子 Agent）不该各有各的默认值 —— 那些 5 与 10 让"读→改→测→修"的闭环连
    #: 定位都跑不完，表现为任务做到一半就停。真正的止损由预算轴与 wall 上限负责。
    max_turns: int = 40
    subagent_depth: int = 0  # S3: 委派深度（subagent 递归限制，MAX_DEPTH=3）
    #: M15b：本次 run 归属的**任务线根**（`subagent_runs.root_run_id`，见迁移 0021）。
    #: 只有子 Agent 有它 —— 线账统计的是委派树的 token（主 run 自己那一份不在 `subagent_runs`
    #: 里），runtime 据此在每轮开头判"这条线是不是已经花到上限"。空串 = 不做线账判定。
    subagent_line: str = ""
    #: 本次 run 的唯一凭据（由入口生成，与 Go 侧运行锁 / Redis 归属租约同源）。
    #: C1 批 3+ 的**接管 CAS** 靠它判定"要接管的那一行是不是我看到的那个 run"。
    run_token: str = ""
    #: 工作台上下文（前端 ChatView.buildContext 组装并经 Go 透传）：
    #: kb_id / agent / agent_id / skill_names[] / workflow_id。引擎侧按需消费。
    workbench_context: dict[str, Any] = field(default_factory=dict)
    #: C2：本轮召回的**记忆块**。它**不拼进 `system_prompt`**，而是作为一条独立的 system
    #: 消息插在稳定前缀之后 —— `system_prompt`（系统提示 + 技能目录）是逐字稳定的前缀，
    #: 各家 provider 的前缀缓存（OpenAI/DeepSeek 自动、Anthropic 显式）都靠它命中；
    #: 把每轮可能变化的记忆拼进去，会让**整段前缀**的缓存一起失效。
    memory_context: str = ""
    #: 批 G+ 批次 4：本次 run 里 hook 通过 `additional_context` 提供的**参考资料**。
    #: 与 `memory_context` 同款处置 —— 不拼进 `system_prompt`，而是作为**独立的 system 消息**
    #: 插在记忆之后（`_apply_system_prefix` 是 system 段的唯一定形点）。
    #: 默认空列表 ⇒ 不开 `hooks_allow_context_injection` 时它永远是空的（零行为变化）。
    hook_contexts: list[str] = field(default_factory=list)
    #: 子 Agent 的**主动汇报**块（`app/subagent/reporting.py::format_reports` 的产物）。
    #: 与 `memory_context` 同款处置：**不拼进 `system_prompt`**，而是作为**独立的 system
    #: 消息**插在稳定前缀之后（`_apply_system_prefix` 是 system 段的唯一定形点）。
    #:
    #: 为什么必须如此：汇报内容是"自上次交互以来结束的子任务"，**每轮都会变**；
    #: 而 `system_prompt`（系统提示 + 技能目录）是逐字稳定的前缀，各家 provider 的
    #: 前缀缓存（OpenAI/DeepSeek 自动、Anthropic 显式）都靠它命中。把它拼进前缀，
    #: 等于每轮换一次前缀 —— **整段缓存一起失效**（旧实现在 `app/main.py` 里正是这么做的，
    #: 与本文件这条原则直接矛盾）。
    #:
    #: 默认空串 ⇒ 没有待汇报条目时零行为变化；它**不进** checkpoint 快照
    #: （`_resume_task_meta` 不含它）—— 汇报是"这一轮取回一次的增量"，续跑应重新取。
    report_context: str = ""
    #: 本轮**知识库检索结果**（`app/agent/knowledge_context.py::collect` 的产物）。
    #:
    #: 为什么必须有这个字段：对话实际走 `POST /v1/agent/submit → AgentRuntime.run()`，
    #: 而这条路上过去没有任何地方读 `workbench_context.kb_ids` —— 用户在 `@` 里选了库、
    #: 网关也透传了，模型却看不到任何资料（实测：回答里完全没有库内容）。
    #: 与 `memory_context` 同款处置：**不拼进 `system_prompt`**（那是逐字稳定的前缀，
    #: 拼进去会让整段前缀缓存失效），而是作为独立 system 消息插在记忆之后。
    #: 空串 = 本轮没选库；非空但写着"没有命中" = 选了库但 0 命中（两者**不能混同**）。
    knowledge_context: str = ""
    #: 本轮用户消息附带的**媒体库附件**（`{id,name,mime_type,url,is_image}`，由 Go 网关
    #: 从请求体透传）。引擎侧把它们变成模型可见内容：图片→`image_url` 块（尺寸/格式走
    #: `app.media.image_fit`、能力判定走 `app.agent.model_capabilities`）；docx/pdf→文本
    #: 提取；其余→提示模型用对应工具取回。空列表 = 无附件（行为与迁移前一致）。
    attachments: list[dict[str, Any]] = field(default_factory=list)

    @classmethod
    def parse(cls, data: dict[str, Any]) -> AgentTask:
        """从字典解析任务"""
        return cls(
            id=data.get("task_id", ""),
            tenant_id=data.get("tenant_id", ""),
            user_id=data.get("user_id", ""),
            session_id=data.get("session_id", ""),
            content=data.get("content", ""),
            turn_id=str(data.get("turn_id", "") or ""),
            system_prompt=data.get("system_prompt", ""),
            history=data.get("history", []),
            tools=data.get("tools", []),
            llm_config=data.get("llm_config", {}),
            max_turns=data.get("max_turns", 40),
            attachments=data.get("attachments") or [],
        )


@dataclass
class AgentEvent:
    """Agent 事件 - 支持链路追踪 (SaaS: 跨实例无状态扩展)"""

    type: str
    content: str = ""
    tool_call_id: str = ""
    tool_name: str = ""
    tool_arguments: str = ""
    #: ask_user 的建议答案（仅 type="ask" 事件使用）
    options: list[str] = field(default_factory=list)
    input_tokens: int = 0
    output_tokens: int = 0
    #: 命中提示词缓存的输入 token 数（会话统计里"缓存命中率"的分子）。
    cached_tokens: int = 0
    #: 本回合实际使用的模型名（供按轮记录模型；空 = 未取到）。
    model: str = ""
    #: 任务预算快照：每轴 `{used, limit}`（`limit=0` = 该轴不限）。只在 `done` 上带 ——
    #: 让前端能显示"还能跑多少"，而不是等到 `budget_exceeded` 才知道有上限。
    budget: dict[str, Any] = field(default_factory=dict)
    #: 上下文占用快照：`{used, limit, compact_ratio}`。`compact_ratio` 由引擎给出（租户/模式
    #: 可覆盖），前端据此标出"到多少会被压缩"，不自己写死一个会漂移的常量。
    context: dict[str, Any] = field(default_factory=dict)
    #: 前缀缓存诊断：`{prefix_changed: ["system"|"tools", ...]}`。命中率掉下来时回答"为什么" ——
    #: 稳定前缀被打断通常就是这两处之一（空列表 = 与上一轮逐字相同，缓存应当命中）。
    cache: dict[str, Any] = field(default_factory=dict)
    #: 本轮验证结论（仅 `done`）：`{status, command, kind, exit_code, wrote_files}`。
    #: status = passed | failed | unverified | not-needed；由 `agent/verification.py`
    #: 从本轮**真实执行过**的 shell_exec 结果里记账得出。前端据此显示"验证通过/失败/
    #: 未验证"，而不是只看模型自己说"改完了"。
    verification: dict[str, Any] = field(default_factory=dict)
    error: str = ""
    timestamp: float = field(default_factory=time.time)
    # ── Trace ID (新增: 支持分布式链路追踪) ──
    trace_id: str = ""  # 单次用户请求的唯一标识
    span_name: str = ""  # 当前 span 名称 (llm_call / tool_execution / workflow_node)
    duration_ms: int = 0  # span 耗时 (毫秒)
    #: 任务清单的修订号（仅 type="todo_updated"）。写入方每改一次板子就 +1。
    #: 前端**必须**据此丢弃乱序到达的旧事件：SSE 重连补发、多副本接力都会让事件
    #: 不按产生顺序抵达，没有版本号时表现是面板"倒退一格"然后永远差一格 ——
    #: 而且不报错，只在用户眼里像"卡住了"。
    revision: int = 0
    #: 宿主 broker 真实完成工作区操作后的效应事件字段（仅 type="host_effect"）。
    #: 扩展返回的 JSON 文本不携带也不能伪造这些字段，供网关侧做证据归因。
    effect_kind: str = ""
    effect_ok: bool = False
    effect_target: str = ""


@dataclass
class ApprovalTicket:
    """审批票据 —— **批准的必须是"这一次操作"**，而不是"这个 id"。

    ``tool_call_id`` 由模型生成（常见 ``call_1`` / ``call_2`` 这类可预测 id），跨轮次可能重复。
    只按 id 记决策就会出现这样的场景：第 1 轮请求批准 ``call_1``（用户未响应，决策键在 TTL 内
    残留），第 2 轮模型又发来 ``call_1``（这次是危险调用）—— 残留决策被它吃掉并执行。

    票据在**发起审批时**写入 Redis（``approval_req:{tool_call_id}``），在**执行前**读回复核
    （见 ``_second_check_approval``）：turn_id 或参数哈希对不上就拒绝（fail-closed）。
    """

    tool_call_id: str
    tool_name: str
    args_hash: str
    turn_id: str

    def to_json(self) -> str:
        return json.dumps(
            {
                "tool_call_id": self.tool_call_id,
                "tool_name": self.tool_name,
                "args_hash": self.args_hash,
                "turn_id": self.turn_id,
            },
            ensure_ascii=False,
            sort_keys=True,
        )

    @classmethod
    def from_json(cls, raw: str) -> ApprovalTicket | None:
        try:
            data = json.loads(raw or "{}")
        except Exception:  # noqa: BLE001 - 票据损坏按"无票据"处理（fail-closed）
            return None
        if not isinstance(data, dict) or not data.get("tool_call_id"):
            return None
        return cls(
            tool_call_id=str(data.get("tool_call_id", "")),
            tool_name=str(data.get("tool_name", "")),
            args_hash=str(data.get("args_hash", "")),
            turn_id=str(data.get("turn_id", "")),
        )


# ── 审批决策（C5：审批三态 approve / reject / **edit**）────────────────────

#: 决策取值。`edit` = "编辑后批准"（对位 deepagents `interrupt_on` 的 approve/edit/reject）。
DECISION_APPROVE = "approve"
DECISION_REJECT = "reject"
DECISION_EDIT = "edit"
VALID_DECISIONS: frozenset[str] = frozenset({DECISION_APPROVE, DECISION_REJECT, DECISION_EDIT})


@dataclass
class ApprovalDecision:
    """一次审批决策（跨副本经 Redis 决策键传递，见 `_write_approval_decision`）。

    `edit` 时 `arguments` 是**编辑后的完整参数对象**（整份替换，不是补丁）—— 用户改的是
    "将要执行的那一次调用"，因此二次校验与执行都以它为准（"批准的就是执行的"）。
    """

    decision: str
    arguments: dict[str, Any] | None = None
    #: 用户备注 / 拒绝理由（随决策一起跨副本传递，供审计留痕）
    reason: str = ""
    #: 决策归属的用户（跨副本通道的归属校验用；空 = 未携带，兼容旧写入方）。
    user_id: str = ""

    @property
    def approved(self) -> bool:
        """`edit` 也是批准（只是参数变了）。"""
        return self.decision in (DECISION_APPROVE, DECISION_EDIT)

    def to_json(self) -> str:
        payload: dict[str, Any] = {"decision": self.decision}
        if self.arguments is not None:
            payload["arguments"] = self.arguments
        if self.reason:
            payload["reason"] = self.reason
        if self.user_id:
            payload["user_id"] = self.user_id
        return json.dumps(payload, ensure_ascii=False)

    @classmethod
    def from_raw(cls, raw: Any) -> ApprovalDecision | None:
        """解析决策载荷；**兼容旧格式**。

        已发布的前端只发 `approved: bool`，跨副本通道上写的是 `"1"` / `"0"` —— 那些键在
        TTL 内仍可能被读到，因此这里必须同时接受两种形态（否则升级期间的审批会被吞掉）。
        """
        if raw is None:
            return None
        text = raw.decode() if isinstance(raw, (bytes, bytearray)) else str(raw)
        text = text.strip()
        if not text:
            return None
        if text[0] == "{":
            try:
                data = json.loads(text)
            except (json.JSONDecodeError, TypeError):
                return None
            if not isinstance(data, dict):
                return None
            decision = str(data.get("decision", "") or "")
            if decision not in VALID_DECISIONS:
                return None
            args = data.get("arguments")
            return cls(
                decision=decision,
                arguments=args if isinstance(args, dict) else None,
                reason=str(data.get("reason", "") or ""),
                user_id=str(data.get("user_id", "") or ""),
            )
        lowered = text.lower()
        if lowered in ("1", "true"):
            return cls(decision=DECISION_APPROVE)
        if lowered in ("0", "false"):
            return cls(decision=DECISION_REJECT)
        return None
