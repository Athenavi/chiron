"""旁路（auxiliary）LLM 调用的**统一计量入口**。

## 为什么需要它

主对话循环的每一次模型调用都有一条完整的记账链：`GatewayRouter.chat` /
`chat_stream` 拿 `tenant_id` → `budget_reserve.reserve()` 原子预占 →
`commit()` 按实际 token 落账 → `TokenQuota.add()` 计入分钟配额 →
runtime 把 token 并进 `done` 事件交给 Go 写 `usage_events`。

**旁路调用不在那条链上**。它们替主循环做一次独立判断或生成（安全评审
`guardian`、自评 `rubric`、候选选优 `best-of-n`、消息精炼 `prompt-refine`、
上下文压缩摘要、记忆蒸馏、图像描述、技能生成、会话标题、提交信息……），
调用形态各异，而它们中的绝大多数有两个共同点：

1. **不带 `tenant_id`**：`chat()` / `chat_stream()` 里 `if self._budget and tenant_id`
   直接短路 → 既不预占也不落账；
2. **token 被丢弃**：`ChatResponse.input_tokens / output_tokens` 就在返回值上，
   但调用方只读 `content`，于是那一次调用的花费在预算与配额里**完全不可见**。

后果不是"少记一点统计"，而是**预算作为控制手段失效**：一个把 `guardian` 开得很
激进、或用超大上下文反复触发压缩摘要的租户，`budget.used` 依然接近 0，月度限额
永远撞不到。这比"预算不准"更糟 —— 它是"闸门在，但旁路绕过了闸门"。

## 这个入口做什么

把"这次旁路调用花了多少"这件事收成一个函数：**给定 token → 记进预算轴与 TPM 配额**。

* 只做**记账**，不做预占：调用已经发生，`reserve()/commit()` 那套原子预占在这里既
  没有意义（无法回退已经烧掉的 token）也不需要（旁路本身有 `max_tokens` 上限）。
  直接走 `TokenBudget.deduct()` 累加 `used`，并顺带触发 80% 告警。
* **归属只信运行时上下文**：`tenant_id` / `user_id` 默认从 `app.tools.context` 的
  contextvar 取（与 `GatewayRouter._model_rate_reason` 同口径）。旁路调用**不新增**
  `tenant_id` 参数：调用点有二十多处，逐个透传既易漏也容易在子 Agent 里传丢。
* **fail-soft**：旁路记账失败绝不能让旁路调用失败（`call_bounded` 的契约是"永不
  抛异常"）。任何异常只记一条 warning 并返回 0。
* **零用量不写**：`input + output <= 0` 直接返回 0 —— 与 Go 侧
  `RecordUsageEvent` 的空行守卫、`IngestUsageEvents` 的 `stored=0` 同口径。
  "不知道花了多少"与"没花钱"必须能区分，所以宁可什么都不写。

## 为什么放在 gateway 包

预算（`budget.py` / `budget_reserve.py`）与配额（`token_quota.py`）都在这里，这里是
"token 花在哪儿"这一域的归属地。放在 `app/agent/` 会让 `context/`、`memory/`、
`media/`、`tools/` 这些非 agent 消费者反向依赖 agent 层。

## 与 `done` 记账的分工

本入口只**汇入预算轴**（`budget.used` + TPM）。`usage_events` 的逐行明细来自 Go 侧
消费的 `usage` / `done` 事件，按 `turn_id` 归集；绝大多数旁路调用发生在回合之外
（后台压缩、标题、提交信息）或不属于该回合的 token 轴（`subagent_runner` 的抽取），
硬塞进 `done` 会污染"这一回合花了多少"的口径。已并进 `total_*_tokens` 的调用点
（如 `memory/distill` 在 `runtime` 收尾处）**不得**再走本入口，否则同一批 token 计两遍。
"""

from __future__ import annotations

import logging
from typing import Any

logger = logging.getLogger(__name__)


def _int(value: Any) -> int:
    """宽容地取一个非负整数（负值/非数一律归 0，不当成"负花费"）。"""
    try:
        return max(int(value or 0), 0)
    except (TypeError, ValueError):
        return 0


def _runtime_tenant_id() -> int:
    """当前运行时租户（整数域）；无上下文时为 0。"""
    try:
        from app.tools.context import get_tenant_id_int

        return int(get_tenant_id_int() or 0)
    except Exception:  # noqa: BLE001 — 取不到就是 0（不归属任何租户）
        return 0


def _runtime_user_id() -> str:
    try:
        from app.tools.context import get_user_id

        return str(get_user_id() or "")
    except Exception:  # noqa: BLE001
        return ""


def _resolve_budget(gateway: Any, budget: Any) -> Any:
    """优先用显式传入的 budget，否则从 gateway 上取（`GatewayRouter._budget`）。

    鸭子类型读取而不是 `isinstance(GatewayRouter)`：测试里的 gateway 替身只实现
    `chat()`，导入真类会给单测加一条不必要的依赖。
    """
    if budget is not None:
        return budget
    if gateway is None:
        return None
    return getattr(gateway, "_budget", None)


def _resolve_quota(gateway: Any, quota: Any) -> Any:
    if quota is not None:
        return quota
    if gateway is None:
        return None
    return getattr(gateway, "_token_quota", None)


async def observe_auxiliary_usage(
    gateway: Any = None,
    *,
    purpose: str,
    model: str = "",
    input_tokens: int = 0,
    output_tokens: int = 0,
    cached_tokens: int = 0,
    tenant_id: int | None = None,
    user_id: str | None = None,
    budget: Any = None,
    quota: Any = None,
) -> int:
    """把一次旁路 LLM 调用的 token 汇入预算轴与 TPM 配额。

    Args:
        gateway: 持有 `_budget` / `_token_quota` 的对象（通常是 `GatewayRouter`）。
            显式给了 ``budget``（或 ``quota``）时可省略。
        purpose: 目的标签（与 `call_bounded(purpose=...)` 同一套词表），只进日志 ——
            审计"旁路一共花了多少、都花在哪一类调用上"时靠它。
        cached_tokens: 命中提示词缓存的输入 token。**不**计入预算：
            它是输入的一部分，加进 `used` 就是重复计数（与
            `takeover_job.UsageAccumulator.totals()` 同一口径）。这里只收下用于日志。
        tenant_id: 归属租户。``None``（默认）表示从运行时上下文取；取不到即 0。
            传 0 时 `TokenBudget.deduct` 会跳过（不往假租户上记账），
            `TokenQuota.add` 也只记用户维度 —— 两者都已有 `if not tenant_id` 守卫。

    Returns:
        实际计入预算的 token 数（``input + output``）。0 表示没记（零用量 / 无预算 /
        无租户 / 记账失败），调用方可据此判断"这次有没有被算进去"。
    """
    tokens = _int(input_tokens) + _int(output_tokens)
    if tokens <= 0:
        # 零用量不写：见模块文档"零用量不写"。
        return 0

    if tenant_id is None:
        tenant = _runtime_tenant_id()
    else:
        try:
            from app.tools.context import to_tenant_int

            tenant = to_tenant_int(tenant_id)
        except Exception:  # noqa: BLE001
            tenant = _int(tenant_id)
    if user_id is None:
        user = _runtime_user_id()
    else:
        user = str(user_id or "")

    recorded = 0

    # ── 预算轴（月度 token 上限）──
    _budget = _resolve_budget(gateway, budget)
    if _budget is not None:
        try:
            await _budget.deduct(tenant, tokens)
            if tenant:
                recorded = tokens
        except Exception as exc:  # noqa: BLE001 — 旁路计量失败不能影响旁路调用
            logger.warning(
                "auxiliary usage: budget deduct failed (purpose=%s tenant=%s): %s",
                purpose,
                tenant,
                str(exc)[:160],
            )

    # ── 分钟配额（TPM）──
    _quota = _resolve_quota(gateway, quota)
    if _quota is not None:
        try:
            await _quota.add(tenant, user, tokens)
        except Exception as exc:  # noqa: BLE001
            logger.warning(
                "auxiliary usage: token quota add failed (purpose=%s tenant=%s): %s",
                purpose,
                tenant,
                str(exc)[:160],
            )

    if recorded:
        logger.info(
            "auxiliary usage recorded: purpose=%s model=%s tokens=%d (in=%d out=%d cached=%d) tenant=%s",
            purpose,
            model or "-",
            tokens,
            _int(input_tokens),
            _int(output_tokens),
            _int(cached_tokens),
            tenant,
        )
    return recorded
