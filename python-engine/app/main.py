# Python AI 引擎入口 — 无状态 FastAPI + 连接池 + 健康检查 + 依赖注入
from __future__ import annotations

import asyncio
import logging
import re
import time
from collections.abc import AsyncIterator
from contextlib import asynccontextmanager
from typing import TYPE_CHECKING, Any

import redis.asyncio as aioredis
import uvicorn
from fastapi import Depends, FastAPI, Request
from fastapi.responses import JSONResponse, Response, StreamingResponse

from app import crash_forensics
from app.config import settings
from app.deps import (
    verify_media_store,
    verify_sandbox_backend,
    verify_sandbox_root,
)

# run 所有权围栏：`agent_submit` 里 `activate_run_fence/deactivate_run_fence` 是**模块级**
# 使用点（SSE 生成器的开头与 finally 都要用）。此前只在 `_pump_runtime` 内部局部导入，
# 于是这两个名字在 `agent_submit` 作用域里根本不存在 —— 只要带了 session_id（几乎总是）
# 就会在建连后的第一行抛 NameError，把整轮 run 打断（H8：围栏必须真正生效，而不是
# 因为名字解析失败而根本没启用）。
from app.run_registry import activate_run_fence, deactivate_run_fence
from app.session_store import SessionStore

if TYPE_CHECKING:
    # 仅第 25 行的模块级注解引用；运行时不需要（from __future__ import annotations
    # 已把注解字符串化），而 app.main 是被大量模块导入的入口，直接导入
    # app.agent.runtime 会形成循环导入。
    from app.agent.runtime import AgentRuntime
    from app.plugins.pool import MCPClientPool

# 全局会话消息缓存（lifespan 中接入 Redis 实现多实例共享）
_session_cache = SessionStore(max_sessions=200)
# 活跃 AgentRuntime 注册表（S 安全修复：工具确认端点按 session_id 定位 runtime；
# 值为 (runtime, owner_user_id, run_token)：owner 用于确认时校验来电者身份，
# run_token 用于校验审批属于当前 run（批次 4：归属另镜像到 Redis，见 app/run_registry.py）
_ACTIVE_RUNTIMES: dict[str, tuple[AgentRuntime, str, str]] = {}

def _drop_active_runtime(session_id: str, run_token: str) -> None:
    """只注销**自己这个 run** 的注册项。

    旧实现无条件 `pop(session_id)`：同会话出现第二个 run（互斥失效/快速重跑）时，
    先结束的那个会把后者的注册项删掉，于是审批/回答端点回 "no active agent"，
    用户点了批准却等到超时。比对 run_token 才能保证"谁注册的谁注销"。
    """
    current = _ACTIVE_RUNTIMES.get(session_id)
    if current is not None and current[2] != run_token:
        logger.warning(
            "skip unregistering active runtime for session %s: owned by %s, finishing %s",
            session_id, current[2][:8], run_token[:8],
        )
        return
    _ACTIVE_RUNTIMES.pop(session_id, None)

# 客户端断开后仍在后台跑完的回合任务。必须持有强引用：asyncio 只保留任务的弱引用，
# 没有这个集合，回合走到一半就可能被 GC 掉（表现为"后台跑完了但什么都没落库"）。
_BACKGROUND_TURNS: set[asyncio.Task[Any]] = set()

logger = logging.getLogger(__name__)

# 全局引用（lifespan 中初始化）
_start_time = time.monotonic()
_redis: aioredis.Redis | None = None
_gateway = None  # GatewayRouter
_queue_worker = None  # asyncio.Task（后台协程句柄）
# QueueWorker 实例：关机时必须先调它的 stop() 优雅排空（停 PEL reclaim、等待进行中任务），
# 再取消上面的 Task。只 cancel Task 会跳过 stop()——start() 内部捕获取消后正常返回。
_queue_worker_instance = None
# BG-3：周期后台任务调度常驻协程（cron/错过补偿/并发策略，见 app/tools/scheduled_jobs.py）。
_scheduler_task = None
_mcp_client = None  # MCPClient
# MCPClientPool 实例。必须在这里声明：模块级函数 `touch_user()` 会读它，而赋值发生在
# lifespan 内部（那里用 global）—— 缺这个声明时，任何**早于** lifespan 完成的调用
# （测试、启动早期、初始化失败分支）都会在 touch_user 里 NameError。
_plugin_pool = None


def get_plugin_pool() -> MCPClientPool | None:
    """插件池访问器（供 `/v1/plugins/*` 内部端点读状态 / 触发 reconcile）。

    实例在 lifespan 里按 `mcp_pool_enabled` 建：未启用、或 lifespan 尚未跑完时为 None
    —— 调用方必须自己判空。此前 `app/api/plugins.py` 直接
    `from app.main import get_plugin_pool` 引用一个不存在的函数，两个端点必然 ImportError。
    """
    return _plugin_pool


# ── FastAPI 依赖注入 ──


async def get_redis() -> aioredis.Redis:
    """获取 Redis 连接（FastAPI Depends）"""
    if _redis is None:
        raise RuntimeError("Redis not initialized")
    return _redis


async def get_gateway() -> Any:
    """获取 Gateway Router（FastAPI Depends）"""
    if _gateway is None:
        raise RuntimeError("Gateway not initialized")
    return _gateway


def touch_user(user_id: str) -> None:
    """标记用户活跃（有会话/工具/Agent 请求时调用），驱动 MCP 轮询范围。"""
    if _plugin_pool is not None and user_id:
        _plugin_pool._tracker.touch(user_id)  # noqa: SLF001 — 池内专用入口


async def _auto_resume_runner(task: Any) -> None:
    """reconciler 自动续跑的**执行体**（C1 批 3+）—— 一个**无人值守回合**。

    与 `/v1/agent/submit` 那条路径**同源**（同样的 gateway / session_store / memory 依赖）；
    区别是这里**没有 SSE 订阅者**：用户早已离开，所以他回来时看到的是**会话消息**
    （runtime 收尾会写 `session_store`），而不是实时流。

    因此这一轮**不能等人**：审批与 `ask_user` 的回答都只经 `_ACTIVE_RUNTIMES`（只有
    submit 流会注册）定位，续跑的 runtime 不在其中 —— 等下去就是每条 300s 的白等，
    而 reconciler 是 `await runner(task)` 串行的，一次等待把该实例的整轮巡检钉住，
    用户回来还只看到一条没有任何上下文的中断。`unattended=True` 让交互闸门直接
    fail-closed（与用户点"拒绝"同一条收口，理由进审计与工具结果）。
    """
    from app.agent.event_sink import EventSink
    from app.agent.runtime import AgentRuntime
    from app.memory.service import get_service as get_memory_service
    from app.run_registry import RunLease, activate_run_fence, deactivate_run_fence, resolve_run_fence
    from app.tools.context import set_tool_context

    gateway = await get_gateway()
    if gateway is None:
        logger.warning("auto-resume skipped: gateway unavailable")
        return
    set_tool_context(
        event_sink=EventSink(session_id=getattr(task, "session_id", "") or ""),
        unattended=True,
    )
    resume_runtime = AgentRuntime(
        gateway=gateway,
        session_store=_session_cache,
        memory=get_memory_service(),
        unattended=True,
    )
    token = getattr(task, "run_token", "") or ""
    fence = resolve_run_fence(token)
    lease = None
    context_token = None
    if fence is not None:
        lease = RunLease(
            _redis, task.session_id, _get_instance_id(), fence.run_token,
            owner_uid=getattr(task, "user_id", "") or "",
            url=settings.engine_advertise_url, generation=fence.generation,
        )
        if not await lease.start():
            logger.warning("auto-resume skipped: run ownership already replaced")
            return
        context_token = activate_run_fence(fence)
    # 实例级并发闸：拿不到槽位就**跳过本轮**（不排队 —— reconciler 是串行的，
    # 等槽位会把它钉住）。直连提交在超限时直接 429，见 agent_submit。
    from app.run_gate import instance_run_gate

    gate = instance_run_gate()
    if not gate.try_acquire():
        logger.warning("auto-resume skipped: engine concurrency limit reached")
        return
    try:
        async for _ev in resume_runtime.run(task):
            pass  # 事件无人订阅；结论经 session_store / subagent_runs 落库
    finally:
        gate.release()
        if context_token is not None:
            deactivate_run_fence(context_token)
        if lease is not None:
            await lease.stop()




@asynccontextmanager
async def lifespan(app: FastAPI) -> AsyncIterator[None]:
    """应用生命周期：启动初始化 + 关闭清理"""
    global _redis, _gateway, _queue_worker
    # 关闭段要用的句柄：**显式初始化**（此前它们只在条件分支里赋值，关闭段靠 `'x' in locals()`
    # 探测——那种写法会让"把启动段抽成函数"的纯移动重构静默跳过清理）
    _metrics_task: Any = None
    _retention_task: Any = None
    #: M28：按模型的价格同步（默认关，见 app/pricing/sync.py 的 sync_enabled）。
    _price_sync_task: Any = None
    _engine_registry: Any = None

    # ── 0. 全局异常处理 ──
    await _install_global_exception_handler()
    # 崩溃取证：uvicorn 在 `Server.run()` 里**后**装 SIGTERM/SIGINT 处理者，会盖掉
    # `main()` 阶段装的那份；lifespan 启动时（此时它已在位）再套一层，才能既记录
    # 退出原因、又保留它的优雅关停。asyncio 钩子只能挂在已运行的事件循环上。
    crash_forensics.install_signal_handlers()
    crash_forensics.install_asyncio_hook(asyncio.get_running_loop())
    crash_forensics.record_event("engine-startup", port=settings.http_port)
    # ── 1. 可观测性 ──
    _start_observability()

    # ── 1.5 部署前置校验：多副本安全前置（沙箱根 + 媒体后端）──
    _verify_deployment_preconditions()

    # ── 1.6 文件后端选择（批 B 片 4）──
    await _start_file_backend()

    # ── 1.7 部署级扩展（批 H）──
    await _start_deployment_extensions()

    # ── 2. Redis 连接池 ──
    await _start_redis()
    # ── 2.5. PostgreSQL ──
    await _start_postgres()
    # ── 3. LLM Gateway ──
    # 返回的是它的密钥变更订阅任务句柄：关闭段靠**显式传入**取消（不用模块全局，
    # 见 `_shutdown_lifespan` 的 docstring 与 lifespan 的 locals() 护栏）。
    _llm_keys_task = await _start_gateway()

    # ── 3.4. 工具/工作流 gateway 注入（六大互通：对话/agent 可调用工作流） ──
    _bind_gateways()

    # ── 3.45 记忆服务（L2 档案卡：跨会话长期记忆 + 语义检索）──
    await _start_memory_service()

    # ── 3.6. 六大工作台能力注册（互通基础：TaskRouter 依赖能力注册中心） ──
    await _register_workbench_capabilities()
    # ── 4. 限流器（middleware 需要） ──
    _start_rate_limiter(app)

    # ── 5. MCP Plugin System（用户级连接池：25s 轮询活跃用户配置） ──
    await _start_mcp_pool()
    # ── 6. 子 Agent 运行期治理：必须独立于 Redis 可用性启动 ──
    await _start_subagent_governance()
    # ── 7. 启动 Queue Worker ──
    await _start_queue_worker()
    # ── 7.1 启动周期后台任务调度（BG-3）──
    _start_scheduler()

    # ── 6.2 幂等表保留策略（A7/C1）──
    _retention_task = _start_retention_cleaner()

    # ── 6.5. 启动进程指标收集器 ──
    _metrics_task = _start_process_metrics()
    # P1-④ 批 B：订阅 harness 配置变更（Go 侧写入后广播），收到即清进程内缓存 ——
    # 把"最多滞后一个 TTL"变成即时生效。Redis 不可用时它自己退避重试，不影响启动。
    _harness_task = _start_harness_watch()

    # C4：存储配置变更订阅 —— 后台「存储」配置此前只对**网关**生效，引擎媒体后端由 env 在
    # 启动时确定，改后台对引擎无效（网关写 S3、引擎写本地盘 ⇒ 多副本媒体"间歇性 404"）。
    # 订阅同一广播，storage 分类到达即热切换媒体后端（app/media/reload.py）。
    _storage_task = _start_storage_watch()

    # 后台「知识库」配置：本地模式 ↔ 外部 pageindex 服务，随时切换、即时生效。
    # 先补拉一次（覆盖重启），再订阅广播（覆盖运行期保存）——见 app/knowledge/runtime.py。
    _knowledge_task = _start_knowledge_watch()

    # 后台「全局配置 → Agent 运行配置」：计划批准 / 提问超时 / 回合间叙述 / 无进展提醒
    # / token 后备线倍数。同一条"先补拉再订阅"路径（见 app/agent/runtime_config.py）——
    # 这些值此前要么硬编码在引擎里、要么只能靠 env 在启动时确定，改后台对运行中的引擎无效。
    _agent_config_task = _start_agent_config_watch()

    # M28：按模型的公开价格同步（多源 + 交叉验证）。`start_price_sync()` 自己判开关，
    # 未启用时立刻返回 ⇒ 这里可以无条件创建（默认关 = 什么都不做）。
    _price_sync_task = _start_price_sync()
    logger.info("Process metrics collector started (interval=10s)")

    # ── 8. 实例注册（批 E1：引擎动态发现）──
    # 网关 StartEngineDiscovery 每 15s 消费本注册表并动态更新引擎地址（替代静态清单）。
    # 需 ENGINE_ADVERTISE_URL（引擎网络可达地址）;Redis 不可用/未配置时跳过,网关回退静态地址。
    # A4：run 归属路由（engine:run:*，批 4）依赖本注册表才能把 instance_id 解析成地址——
    # 未配置时归属映射会被写入但网关查不到地址，审批/取消仍按一致性哈希漂移。
    # 这不是故障，但必须让部署者知道"亲和是尽力而为"，而不是以为已按归属路由。
    _engine_registry = await _start_engine_registry()

    # ── 8b. 实例存活心跳（M17）──
    # 线账靠它判断"某个在途预留的持有者是不是已经死了"（``engine:alive:{instance_id}``，
    # 见 app/instance_liveness.py）。**刻意不复用上面那个注册表键**：它只在配了
    # ENGINE_ADVERTISE_URL 时才写，用它当存活判据 ⇒ 未配置的部署里清扫会静默地把全站预留删空
    # （读不到键 = 判定所有人都死了）。没 Redis 时 start() 返回 False，清扫随之禁用。
    _liveness = await _start_instance_liveness()

    # 批 G：用户自定义 hook 误开必须可见
    # 批 G+（钩子协议批次 1）：部署级声明文件（`hooks_config_path` 为空 ⇒ 零行为变化）。
    # 只接受部署级声明；解析失败只记 error + 审计并**不注册任何 hook**，绝不拖垮启动。
    _apply_hook_config()

    # ── C1 批 3：僵尸 run 巡检（启动一次 + 周期 60s + 每实例抖动）──
    # 它只修正"旧主已死"的 run 状态（`running` → `checkpointed`；快照超冷窗口 → `abandoned`），
    # **不触发续跑** —— 自动续跑需要重建 AgentTask，而配置只存在于提交请求里
    # 。巡检起不来不该拖垮引擎启动，故 try 包住。
    # 续跑的执行体是模块级的 `_auto_resume_runner`（无人值守回合，见其注释）。
    _reconciler_task = await _start_run_reconciler()

    # ── 8c. 池副本空闲自停（S3 空闲回收）──
    # 只对启动器拉起的额外副本生效：连续 idle 秒没有业务请求 → SIGTERM。
    # primary（ENGINE_REPLICA 未开）永不自停。
    _idle_task: Any = None
    if settings.engine_replica and settings.engine_idle_shutdown_seconds > 0:
        from app.idle_shutdown import idle_shutdown_watch

        def _engine_busy() -> bool:
            """非 HTTP 的活跃工作：后台回合 / 队列任务 / 运行中的子 Agent。"""
            if _BACKGROUND_TURNS:
                return True
            if _queue_worker_instance is not None and getattr(
                _queue_worker_instance, "in_flight_count", False
            ):
                return True
            try:
                from app.subagent import registry as _subagent_registry

                return bool(_subagent_registry.list_active())
            except Exception:  # noqa: BLE001 - 探针坏了按"忙"处理，宁可晚缩容
                return True

        _idle_task = asyncio.create_task(
            idle_shutdown_watch(settings.engine_idle_shutdown_seconds, busy_probe=_engine_busy)
        )

    logger.info("=" * 60)
    logger.info("Ready. HTTP port: %d", settings.http_port)
    logger.info("=" * 60)
    crash_forensics.record_event("engine-ready", port=settings.http_port)

    yield  # ── 应用运行中 ──

    # ── 关闭 ──
    if _idle_task is not None:
        _idle_task.cancel()
    # 句柄显式传递（不用 `'x' in locals()` 探测）
    await _shutdown_lifespan(
        reconciler_task=_reconciler_task,
        metrics_task=_metrics_task,
        retention_task=_retention_task,
        harness_task=_harness_task,
        storage_task=_storage_task,
        knowledge_task=_knowledge_task,
        agent_config_task=_agent_config_task,
        price_sync_task=_price_sync_task,
        engine_registry=_engine_registry,
        liveness=_liveness,
        llm_keys_task=_llm_keys_task,
    )


async def _install_global_exception_handler() -> None:
    """安装全局异常处理器（从 `lifespan` 抽出；必须在最早期）。

    顺序有讲究：**先**装崩溃取证钩子（`crash_forensics.install()` 会把写报告的
    hook 挂到 `sys.excepthook`），**再**把这里的结构化日志 handler 包在它外面。
    反过来（先赋值 `sys.excepthook`）会让取证 hook 被直接覆盖 —— 真机事故里
    日志一条 traceback 都没留下，正是因为原实现把 `sys.excepthook` 独占成了
    "只写 logger"。
    """

    import sys
    import traceback

    crash_forensics.install()
    previous_hook = sys.excepthook

    def global_exception_handler(exc_type: Any, exc_value: Any, exc_tb: Any) -> None:
        if issubclass(exc_type, KeyboardInterrupt):
            return
        logger.critical(
            "Unhandled exception",
            exc_info=(exc_type, exc_value, exc_tb),
            extra={
                "traceback": "".join(traceback.format_exception(exc_type, exc_value, exc_tb))
            },
        )
        # 链式调用：取证 hook 负责落盘，缺了它就只有日志（而日志可能正是坏的那一环）。
        try:
            if previous_hook is not None and previous_hook is not global_exception_handler:
                previous_hook(exc_type, exc_value, exc_tb)
        except Exception:  # pragma: no cover — 收尾路径不允许再抛
            pass

    sys.excepthook = global_exception_handler


def _start_observability() -> None:
    """启动可观测性：日志 / tracing / 引擎信息（从 `lifespan` 抽出）。

    **无局部状态耦合**：只读 `settings`，不产生关闭段要用的句柄 —— 纯移动。
    """
    from app.observability.logging import configure_logging
    from app.observability.metrics import ENGINE_INFO
    from app.observability.tracing import configure_tracing

    configure_logging(settings.log_level)
    configure_tracing(
        service_name="python-engine", otlp_endpoint=settings.otel_endpoint
    )
    ENGINE_INFO.info({"version": "3.0.0", "instance_id": _get_instance_id()})

    logger.info("=" * 60)
    logger.info("Chiron Python AI Engine v3.0 — Enterprise Edition")
    logger.info("=" * 60)

    _log_resource_layout()


def _log_resource_layout() -> None:
    """启动 banner：把本次启动**实际解析到**的资产/数据路径按绝对路径打出来。

    打包态引擎的 CWD 是只读的 ``resources/python-engine``，而资产在它的父目录
    （``resources/migrations``、``resources/app.asar.unpacked/dist``、``resources/uv``）。以前 banner
    里没有任何路径，排查"迁移/前端产物去哪了"只能靠猜；相对路径写进日志又会被
    误读成"相对于当前目录"。这里统一走 ``app/paths.py``（与 Go 侧
    ``config/resources.go`` 同优先级），找不到就明说 ``<not found>`` 而不是沉默。
    """
    from app import paths

    root = paths.resource_root()
    migrations = paths.migrations_dir()
    web = paths.web_root()
    logger.info(
        "Resource root: %s", root or "<not found — set CHIRON_RESOURCES_DIR>"
    )
    logger.info("Migrations dir: %s", migrations or "<not found>")
    logger.info("Web root: %s", web or "<none>")
    logger.info(
        "Data dir: %s | Log dir: %s",
        paths.data_dir(settings.data_dir),
        paths.log_dir(settings.log_dir, settings.data_dir),
    )


def _verify_deployment_preconditions() -> None:
    """部署前置校验：多副本安全前置（沙箱根 + 媒体后端），从 `lifespan` 抽出。

    与下方 Redis 门禁同一策略：多副本下状态必须共享，否则在运行期以
    "文件工具间歇性失忆"/"媒体下载 404"的形式暴露；这里提前到启动时暴露。
    **无局部状态耦合**：纯移动。
    """
    verify_sandbox_backend()
    verify_sandbox_root()
    verify_media_store()
    # 工作区隔离改为“无/影子”两挡；影子在每回合开始时按项目按需创建，
    # 不再需要启动期校验旧的 SANDBOX_ISOLATION_LEVEL 档位。


async def _start_file_backend() -> None:
    """选择文件后端（local / filestore）并按需把执行分流到 sandbox 服务（从 `lifespan` 抽出）。

    **通过 `set_default_backend` 造成进程级副作用**，不返回句柄：后续的部署扩展段与所有工具
    都从 `app.backends.context.get_backend()` 取，所以这里是纯装配。
    """
    # ── 1.6 文件后端选择（批 B 片 4）──
    # 默认 `local`：agent 文件工具直接读写 per-user workspace（行为与历史完全一致）。
    # `filestore`：改为经网关 `/v1/internal/storage/*` 读写部署级 FileStore（共享卷 / S3），
    # 多副本下不再"写 A 副本、读 B 副本"失忆。**显式开关**，不猜部署形态。
    from app.backends.context import set_default_backend
    from app.backends.filestore import build_filestore_backend_from_settings

    file_backend = build_filestore_backend_from_settings()
    # D2：把**技能目录**挂到虚拟路径 `/skills/`（**只读**）—— 这样目录注入给出的路径才**真能**
    # 被 `read_file` 读到（技能目录在 `data/skills/**`，本不在 agent 沙箱工作区内）。
    # 复用批 B 的 `CompositeBackend`：非 `/skills/` 前缀一律透传默认后端，行为不变。
    from app.backends.composite import CompositeBackend
    from app.backends.local import LocalWorkspaceBackend
    from app.backends.protocol import BackendProtocol
    from app.backends.skill import MOUNT as SKILLS_MOUNT
    from app.backends.skill import SkillBackend

    base_backend: BackendProtocol = (
        file_backend if file_backend is not None else LocalWorkspaceBackend()
    )
    # ── S5-(e)：把**执行**分流到独立 sandbox 服务（默认 `local` ⇒ 这里整段是恒等替换）──
    #
    # 包在**默认后端**这一层（而不是最外层）：`CompositeBackend.execute` 本来就"只代理默认
    # 后端"，包在这里语义最清楚，文件面（挂载路由）也不受影响。
    #
    # ⚠️ 部署前提：服务必须与引擎**共享同一工作区**。`CompositeBackend` 的注释点明了这条约束
    # （"`execute` 与 `read`/`write` 必须落在**同一文件系统**上，否则命令写出的文件与工具读到的
    # 文件会分叉"）—— 服务侧若看不到引擎的工作区，分叉就会**真实发生**。
    # 启动门禁：backend=service 时先探测独立沙箱服务健康，再决定是否分流。
    # 不可达时由 `_apply_sandbox_service_branch` 按 DEGRADED_MODE 决定拒绝启动/回退。
    _sandbox_healthy: bool | None = None
    if (
        (settings.sandbox_backend or "").strip().lower() == "service"
        and settings.sandbox_service_url
    ):
        _sandbox_healthy = await _probe_sandbox_service(
            settings.sandbox_service_url, settings.internal_token
        )
    base_backend = _apply_sandbox_service_branch(
        base_backend, service_healthy=_sandbox_healthy
    )
    # 用 set_default_backend（进程级）而不是 set_backend（contextvar）：lifespan 里设置的
    # contextvar 不会被后续请求任务继承（请求任务由 ASGI server 派生）—— 那会变成
    # "配了 filestore 但请求里仍走 local"，而日志看起来一切正常。
    set_default_backend(CompositeBackend(base_backend, {SKILLS_MOUNT: SkillBackend()}))
    if file_backend is not None:
        logger.info(
            "file backend: filestore via %s", settings.gateway_internal_url
        )
    elif (settings.backend_kind or "local") == "filestore":
        # 声明了 filestore 却拿不到网关地址：回落而不是拒绝启动 —— 但必须告警，
        # 否则"以为共享、实际本地"会在多副本下重新变成失忆。
        logger.warning(
            "BACKEND_KIND=filestore but GATEWAY_INTERNAL_URL is empty — "
            "falling back to the local workspace backend; multi-replica deployments "
            "will lose agent file writes across replicas"
        )


def _bind_gateways() -> None:
    """把 gateway 注入工具 / LLM client（从 `lifespan` 抽出；六大互通基础）。

    只经各模块的 `bind_gateway(...)` 设置进程级单例，不返回句柄。
    """
    from app.tools.pm import bind_gateway as bind_pm_gateway

    # `_gateway` 在 lifespan 里初始化；这里断言收窄类型，让 mypy 知道它非 None。
    # 如果走到这里还是 None，说明 lifespan 没被正常执行 —— 直接失败比静默把 None
    # 绑进各个模块、等到第一次真正调用 LLM 时才炸要好。
    assert _gateway is not None
    bind_pm_gateway(_gateway)
    # LLM client（RAG 检索嵌入）同样接入 gateway
    from app.llm.client import llm_client

    llm_client.bind_gateway(_gateway)
    logger.info("Tool gateways bound")


async def _start_queue_worker() -> None:
    """启动 Queue Worker（从 `lifespan` 抽出）。

    `_queue_worker` 是模块全局（关闭段按它取消任务），故声明 `global`；
    `_redis` / `_gateway` 只读，无需声明。
    """
    global _queue_worker

    if _redis is not None:
        _queue_worker = asyncio.create_task(_run_queue_worker(_redis, _gateway))
        logger.info(
            "Queue worker started (concurrency=%d)", settings.queue_worker_concurrency
        )
    else:
        logger.info("Queue worker skipped (Redis not available)")


def _start_scheduler() -> None:
    """启动周期后台任务调度（BG-3）：cron 定时 + 错过补偿 + 并发策略。

    不依赖 Redis 可用性：无 Redis 时 Scheduler 自动退化为进程内存存储（单实例语义）；
    多实例时靠 Redis SET NX 租约保证同一 tick 只有一个实例投递。句柄保存在模块全局，
    由 `_shutdown_lifespan` 取消。
    """
    global _scheduler_task

    if _scheduler_task is not None and not _scheduler_task.done():
        return
    from app.tools.scheduled_jobs import run_forever

    _scheduler_task = asyncio.create_task(run_forever())
    logger.info("Background scheduler started (interval=30s)")


async def _start_memory_service() -> None:
    """装配记忆服务：L2 档案卡 / 冲突登记 / L3 摘要与巩固投递（从 `lifespan` 抽出）。

    依赖 PostgreSQL 连接池与嵌入链路；任一不可用则记忆服务不启用（API 返回 503 fail-loud）。
    结果经 `set_memory_service` / `bind_prompt_memory` 注册为**进程级单例**（关闭段与 worker
    都从 `get_memory_service()` 取），段内其余局部变量无后续引用，故**不返回句柄**。

    注：`llm_client` 原本由上面的 3.4 注入段导入，抽成独立函数后必须自带 import。
    """
    try:
        from app.agent.prompt_engine import bind_memory_service as bind_prompt_memory
        from app.db import get_pool
        from app.llm.client import llm_client
        from app.memory.conflict_manager import ConflictManager
        from app.memory.consolidator import Consolidator
        from app.memory.profile import ProfileStore
        from app.memory.profile_card import ProfileCard
        from app.memory.service import MemoryService, set_memory_service
        from app.memory.session_meta import SessionMetaStore
        from app.memory.summaries import SummaryStore as SummaryWriteStore
        from app.memory.summariser import build_summariser
        from app.memory.summary_store import SummaryStore as SummaryRecallStore
        from app.queue.producer import QueueProducer

        pool = get_pool()

        # 四层装配各归其位。此前这里把 ProfileStore 装到了 session_meta_store 参数上、
        # 把 Consolidator 装到了 summary_store 参数上 —— 前者导致 L2 条目 API 全走
        # ProfileCard（没有 access_count/status 等列），后者导致 recall/list_summaries
        # 调用的方法在 Consolidator 上根本不存在。
        profile_store = ProfileStore(pool)
        session_meta_store = SessionMetaStore()

        # 两个同名 SummaryStore 职责不同，且操作同一张 memory_summaries 表：
        # - app.memory.summaries.SummaryStore：写入侧，Consolidator 依赖它的
        #   get_by_hash / insert(entry, embedding)
        # - app.memory.summary_store.SummaryStore：读取侧，带查询缓存与向量召回
        # 因此「写入用前者、召回用后者」不会造成数据分裂。
        summary_write = SummaryWriteStore(pool)
        # 摘要正文由模型生成（A3）。关不掉网关时它自己返回空串 ⇒ Consolidator 退回
        # 抽取式正文，所以这里无条件装配、由 `memory_summariser_enabled` 决定行为。
        # 全进程**只建这一个** Consolidator：worker 的两个 handler 经 save_summary 复用它，
        # 否则装配口径会分裂（此前正是 worker 就地新建了一个只有 store 的裸 Consolidator）。
        consolidator = Consolidator(
            store=summary_write,
            embedder=llm_client.embed,
            summariser=build_summariser(_gateway),
        )
        # Redis 不可用时降级到写入侧（它也有 list_active，只是没有缓存的 recall）——
        # 让 L3 列表仍能看到数据，而不是整块变成空。
        summary_store = (
            SummaryRecallStore(_redis, embedding_fn=llm_client.embed)
            if _redis is not None
            else summary_write
        )

        # 冲突落 Redis：多副本下任一副本登记的冲突，其余副本都看得到。
        # 进程内那份只是 Redis 不可用时的降级视图。
        conflict_manager = ConflictManager(_redis)
        # 巩固任务的投递口。此前**从未注入**，于是 `_enqueue_consolidate` /
        # `_enqueue_rollup` / `on_session_end` 三处 `if not self._producer: return`
        # 全部静默返回，全库唯一的 `memory_consolidate` 生产者一次都没跑过 —— L3 摘要
        # 在生产里一条也没写过。Redis 不可用时仍然不注入：那时连消费者都没有
        #（启动序列第 7 步按 `_redis is not None` 起 worker），投进去只会堆到流上限被裁掉。
        mem_svc = MemoryService(
            store=profile_store,
            embedder=llm_client.embed,
            summary_store=summary_store,
            consolidator=consolidator,
            session_meta_store=session_meta_store,
            profile_card=ProfileCard(redis=_redis),
            conflict_manager=conflict_manager,
            producer=QueueProducer(_redis) if _redis is not None else None,
        )
        set_memory_service(mem_svc)
        bind_prompt_memory(mem_svc)

        # N1：把"空闲会话结束"接到记忆的会话级收尾上。
        #
        # 此前 `start_periodic_cleanup` **从未被调用** —— 空闲会话既不清理也不通知，于是
        # `on_session_end`（会话级 L3 rollup 入队 + 丢 L1）只在"异常/中断退出"那条路径上
        # 被触发过，**会话级 rollup 永不入队**。
        await session_meta_store.start_periodic_cleanup(on_expired=mem_svc.on_session_end)
        logger.info(
            "Memory service initialized (L2 entries + profile card + L3 summaries; "
            "consolidation enqueue %s)",
            "on" if _redis is not None else "OFF — Redis unavailable, L3 不会入队",
        )
    except Exception as e:
        # 整段装配是**全有或全无**：任何一步失败，`get_service()` 就是 `None`，
        # runtime 里所有记忆分支随之静默跳过。所以这里不能只留一行 warning ——
        # 必须把原因存下来，让健康检查/记忆 API 能回答"为什么没有记忆"。
        from app.memory.service import set_memory_init_error

        set_memory_init_error(f"{type(e).__name__}: {e}")
        logger.warning("Memory service not available: %s", e)


async def _start_gateway() -> Any:
    """装配 LLM Gateway：注册 provider、语义缓存 / 预算、同步租户模型路由（从 `lifespan` 抽出）。

    结果写进**模块全局 `_gateway`**（`get_gateway()`、3.4 注入段与关闭段都从这里取），
    故声明 `global`。段内其余变量（providers / cache / budget / key_ring / catalog）都是
    本段私有的，后续段只经 `_gateway` 访问。
    **返回**密钥变更订阅任务句柄：它是本段唯一需要关闭段清理的长驻任务。
    """
    global _gateway

    from app.gateway.budget import TokenBudget
    from app.gateway.cache import SemanticCache
    from app.gateway.provider import LLMProvider
    from app.gateway.provider_refresh import reconcile_providers
    from app.gateway.ratelimit import TenantRateLimiter
    from app.gateway.router import GatewayRouter

    providers: dict[str, LLMProvider] = {}
    # 服务提供商目录（权威源在 Go 网关 internal/api/llm_providers.go，经
    # /v1/internal/engine-config 下发）：provider 注册、端点解析、路由匹配全部目录驱动，
    # 新增提供商无需改引擎代码（见 app/providers/catalog.py 的兜底目录）。
    from app.providers.catalog import (
        provider_api_key,
        provider_base_url,
        provider_catalog,
        provider_kind,
        provider_requires_key,
    )

    _catalog = provider_catalog()
    # KeyRing(DR 集中派 V2):管理端密钥的 Redis 原子池(单键 Lua 取 key)+ env 种子降级兜底。
    # provider 在 key_ring 模式下按活跃 key 轮换调用并上报失败。
    from app.gateway.key_ring import KeyRing

    _key_ring = KeyRing(
        redis=_redis,
        env_seeds={
            str(preset["id"]): [seed]
            for preset in _catalog
            if (seed := provider_api_key(preset))
        },
        # H20：keyset 里的 `k` 是密文，解 envelope 需要与网关共享的 KEK 材料。
        app_secret=settings.app_secret,
    )
    # DR 集中派(管理端 /v1/admin/api-keys 添加的 key 经网关写入 Redis keyset
    # llm:keys:{provider}):provider 注册条件 = env 种子非空 或 keyset 已存在该 provider 的 key
    # 或 目录标记免 key（Ollama/vLLM 等本地端点）。
    # 仅凭 keyset 时以占位 key 构造(调用时 _resolve_client 会用 keyset 活跃 key 建真实 client)。
    placeholder = "sk-chiron-keyset-managed"

    async def _keyset_has(provider: str) -> bool:
        try:
            return len(await _key_ring.active_keys(provider)) > 0
        except Exception:
            return False

    from app.providers.named import (
        NamedAnthropicProvider,
        NamedOpenAIProvider,
        NamedResponsesProvider,
    )

    # router 在 provider 注册**之前**就构造好（见下面的 GatewayRouter 段），于是
    # "注册一个 provider" 只有一条路径：`router.register_provider`。
    # 这个顺序是 M52 的关键：打包桌面态里桌面壳**先起引擎、再起网关**，网关把 PG 里的
    # key 回填进 Redis keyset 时，引擎的 lifespan 早就跑完了 —— 注册必须能在运行期发生。
    router: GatewayRouter | None = None
    # 已注册 provider 的配置签名（kind / base_url / 种子 key）：运行期配置变了就重建实例，
    # 不能沿用启动时构造的旧客户端（旧 base_url）。见 app/gateway/provider_refresh.py。
    provider_signatures: dict[str, tuple[str, str, str]] = {}

    def _custom_preset(provider_id: str) -> dict[str, Any]:
        """目录外 provider 的合成目录项（管理端给任意名字配了 key）。

        模型名带 provider 前缀时（`provider/model`）可被路由命中；按 OpenAI 兼容协议接入，
        端点取 DB/env 覆盖（缺 base_url 时调用方会跳过并说明去哪儿配）。
        """
        return {
            "id": provider_id,
            "label": provider_id,
            "kind": "openai",
            "base_url": "",
            "api_key_env": "",
            "model_prefixes": [f"{provider_id}/"],
            "cost": 5.0,
            "quality": 0.80,
            "requires_key": True,
            "model_discovery": True,
        }

    # 目录外的自定义 provider 也要能工作：管理端可为任意 provider 名（如 my-gateway）
    # 添加 key，写入 keyset llm:keys:{provider}。这里扫描 keyset 补齐目录未收录的 provider。
    async def _keyset_provider_ids() -> list[str]:
        """扫描 Redis keyset 中已配置 key 的 provider 名。"""
        if _redis is None:
            return []
        from app.redis_keys import rkey

        prefix = rkey("llm:keys:")
        ids: list[str] = []
        try:
            async for key in _redis.scan_iter(match=f"{prefix}*", count=100):
                name = key.decode() if isinstance(key, bytes) else str(key)
                provider = name[len(prefix) :] if name.startswith(prefix) else ""
                if provider and provider != "ver" and provider not in ids:
                    ids.append(provider)
        except Exception as exc:  # noqa: BLE001 - 扫描失败不阻断启动
            logger.warning("keyset provider scan failed: %s", exc)
        return ids

    async def _build_provider(_preset: dict[str, Any]) -> LLMProvider | None:
        """目录项 → provider 实例；不满足注册条件返回 None。

        **闸门只留这一份**：启动首跑与运行期补注册必须同判据。两份闸门一定会漂，
        漂了就是"重启后能用、当场不能用"（或反过来）——而打包桌面态几乎总走运行期那条路。
        """
        _pid = str(_preset.get("id") or "")
        if not _pid:
            return None
        _seed = provider_api_key(_preset)
        if not _seed and provider_requires_key(_preset) and not await _keyset_has(_pid):
            return None
        _base_url = provider_base_url(_preset)
        # 免 key 的**本地自托管** provider（Ollama / vLLM / LM Studio）默认 **不注册**：
        # 它们带的是目录里的本地默认地址（vLLM 是 http://localhost:8000/v1），一旦无条件注册
        # 就会参与路由并在候选里抢走请求，把正常对话打到本机空端口上 ——
        # 表现就是 `provider vllm stream failed: 404 Not Found`（用户明明配的是别的 provider）。
        # 只有用户**显式配置**过（写了 base_url 覆盖，或配了 key/keyset）才注册。
        if not provider_requires_key(_preset):
            _default_base = str(_preset.get("base_url") or "")
            _configured = await _keyset_has(_pid) or (
                _base_url != "" and _base_url != _default_base
            )
            if not _configured:
                logger.info(
                    "skip unconfigured local provider: %s (default base_url=%s)",
                    _pid,
                    _default_base or "<none>",
                )
                return None
        _kind = provider_kind(_preset)
        # 显式标注三类具名 provider 的并集：不标注时 mypy 只按**第一个分支**推断，
        # 于是 Responses / OpenAI 两条分支既没被检查构造签名，也没被检查能否塞进
        # `providers: dict[str, LLMProvider]`（这正是上一轮"Responses 不继承 LLMProvider"
        # 那个洞一直没被发现的原因）。三者的构造签名一致，见 app/providers/named.py。
        _provider_cls: (
            type[NamedAnthropicProvider] | type[NamedResponsesProvider] | type[NamedOpenAIProvider]
        )
        if _kind == "anthropic":
            _provider_cls = NamedAnthropicProvider
        elif _kind == "responses":
            # D2：Responses API 是**另一套请求/响应形状**（不是"换个 URL"），
            # 所以走独立 provider，而不是塞进 OpenAI 兼容那一份里分叉。
            _provider_cls = NamedResponsesProvider
        else:
            _provider_cls = NamedOpenAIProvider
        return _provider_cls(
            _pid,
            api_key=_seed or placeholder,
            base_url=_base_url,
            key_ring=_key_ring,
        )

    def _register(_pid: str, _provider: LLMProvider, _preset: dict[str, Any]) -> None:
        """把一个 provider 交给 router（补上熔断/延迟/目录这三张运行期表）。"""
        if router is None:
            # 正常不会走到：router 在首次注册前就已就位。留这一支是为了让"回调早于 router"
            # 这种误用在**日志**里现形，而不是变成 KeyError 或静默不进路由。
            logger.error("provider %s registered before GatewayRouter exists", _pid)
            providers[_pid] = _provider
            return
        router.register_provider(_pid, _provider, _preset)
        logger.info(
            "LLM provider registered: %s (kind=%s, base_url=%s)",
            _pid,
            provider_kind(_preset),
            provider_base_url(_preset) or "<sdk-default>",
        )

    async def _register_missing_providers() -> int:
        """重拉网关配置 → 补注册 / 重建 provider（管理端改 key / base_url 后立即生效）。"""
        # 1) 运行期重拉 engine-config：新保存的 {provider}_base_url / {provider}_api_key
        #    只存在于网关 DB；不重拉则 provider_base_url()/provider_api_key() 仍是启动快照。
        try:
            from app.config import refresh_engine_config_from_gateway

            await asyncio.to_thread(refresh_engine_config_from_gateway)
        except Exception as exc:  # noqa: BLE001 - 刷新失败保留现有配置
            logger.debug("provider config refresh failed: %s", exc)

        # 2) 目录跟随网关最新下发（原地替换：router 构造时拿的是这个列表）。
        _catalog[:] = provider_catalog()
        seen = {str(p.get("id") or "") for p in _catalog if p.get("id")}

        # 3) 目录外的自定义 provider：keyset 里有 key 且配了 base_url 才纳入。
        for _pid in await _keyset_provider_ids():
            if not _pid or _pid in seen:
                continue
            _preset = _custom_preset(_pid)
            if not provider_base_url(_preset):
                logger.warning(
                    "custom provider %s skipped: no base_url (set it in 管理端「服务提供商」或 %s_BASE_URL)",
                    _pid,
                    _pid.upper().replace("-", "_"),
                )
                continue
            _catalog.append(_preset)
            seen.add(_pid)

        # 4) env 种子随 provider_overrides 刷新（新配置的 {provider}_api_key 不在启动快照里）。
        try:
            _key_ring.set_env_seeds(
                {
                    str(preset["id"]): [seed]
                    for preset in _catalog
                    if (seed := provider_api_key(preset))
                }
            )
        except Exception as exc:  # noqa: BLE001
            logger.debug("key ring env seed refresh failed: %s", exc)

        # 5) 补注册 + 对「已有但端点/协议/种子变了」的 provider 重建实例。
        return await reconcile_providers(
            providers=providers,
            presets=list(_catalog),
            signatures=provider_signatures,
            build=_build_provider,
            register=_register,
        )

    # 创建 embedding 函数（用于语义缓存）
    async def _embed_for_cache(text: str) -> list[float]:
        if "openai" in providers:
            resp = await providers["openai"].embed(text, settings.embedding_model)
            return resp.embedding
        return []

    if _redis is not None:
        cache = SemanticCache(
            redis=_redis,
            embed_fn=_embed_for_cache,
            l1_capacity=settings.cache_l1_capacity,
            l2_ttl=settings.cache_l2_ttl,
            l3_ttl=settings.cache_l3_ttl,
            semantic_threshold=settings.semantic_cache_threshold,
            semantic_prefix_dims=settings.semantic_cache_prefix_dims,
        )
        budget = TokenBudget(_redis)
    else:
        cache = None
        budget = None

    # R7：模型调用限流（租户级）。默认关闭（0/0）；只有显式配置才建桶，
    # 且与 HTTP 请求限流分开计数（key 前缀不同），避免一次回合的多次模型调用
    # 把用户的普通请求额度吃光。
    model_limiter: Any = None
    if _redis is not None and (settings.gateway_model_rpm > 0 or settings.gateway_model_rps > 0):
        model_limiter = TenantRateLimiter(
            redis=_redis,
            requests_per_minute=max(0, settings.gateway_model_rpm),
            requests_per_second=max(0, settings.gateway_model_rps),
            key_prefix="ratelimit:llm",
        )
    user_model_limiter: Any = None
    if _redis is not None and (
        settings.gateway_model_user_rpm > 0 or settings.gateway_model_user_rps > 0
    ):
        user_model_limiter = TenantRateLimiter(
            redis=_redis,
            requests_per_minute=max(0, settings.gateway_model_user_rpm),
            requests_per_second=max(0, settings.gateway_model_user_rps),
            key_prefix="ratelimit:llm:user",
        )
    token_quota: Any = None
    if _redis is not None and (
        settings.gateway_model_tpm > 0 or settings.gateway_model_user_tpm > 0
    ):
        from app.gateway.token_quota import TokenQuota

        token_quota = TokenQuota(
            _redis,
            tenant_tpm=settings.gateway_model_tpm,
            user_tpm=settings.gateway_model_user_tpm,
        )

    # router **先于** provider 注册构造：往路由表里加 provider 的唯一入口是
    # `router.register_provider`（它同时补熔断/延迟/目录三张表，见其注释）。
    # 这样同一份 `_register_missing_providers()` 既是启动首跑，也是运行期的补注册回调 ——
    # 闸门只有一份，不会"重启能用、当场不能用"。
    router = GatewayRouter(
        providers=providers,
        cache=cache,
        budget=budget,
        rate_limiter=model_limiter,
        user_rate_limiter=user_model_limiter,
        token_quota=token_quota,
        gateway_url=settings.gateway_internal_url,
        internal_token=settings.internal_token,
        provider_catalog=_catalog,
        provider_refresh=_register_missing_providers,
    )
    _gateway = router

    await _register_missing_providers()
    if not providers:
        logger.warning(
            "No LLM providers configured: 目录里没有任何 provider 够格（既没有 env 密钥、keyset 里也没有 key，"
            "且没有免 key 的本地端点被显式配置）。管理端「API 密钥」保存后会自动补注册（llm:keys:changed 广播），"
            "不必重启；env 部署则设置 ANTHROPIC_API_KEY / OPENAI_API_KEY / DEEPSEEK_API_KEY / LLM_API_KEY 后重启"
        )

    # 同步租户模型路由配置（不阻断启动）
    try:
        routes_count = await _gateway.sync_routes()
        if routes_count > 0:
            logger.info("Tenant model routes synced: %d routes", routes_count)
    except Exception as e:
        logger.warning("Model route sync failed (non-blocking): %s", e)
    logger.info("LLM Gateway: %s providers", ", ".join(providers.keys()) or "none")

    # M52：订阅密钥变更广播 —— 网关回填/管理端保存 key 后即时补注册。
    return _start_llm_keys_watch()


async def _start_deployment_extensions() -> None:
    """装载部署级扩展：登记工具、把后端虚拟路由装配进默认后端（从 `lifespan` 抽出）。

    **默认关**：`deploy_extensions_enabled=false` 时 `load_*_from_settings` 直接返回
    `None`，连后端都不触碰 —— 零行为变化。开启时从**部署目录**读 `extensions.json`：
    工具登记进注册表，后端虚拟路由装配进默认后端（**重启生效**，不做热切换）。

    失败方向分两层：**条目级**故障（handler 路径写错、工厂返回 None）fail-soft ——
    记日志、跳过该条、引擎照常启动；**契约级**非法（清单 ``provides`` 要求了引擎
    没有登记点的能力）fail-closed —— `UnsupportedProvideError` 直接冒泡到 lifespan，
    让启动失败。理由是后者没有"跳过就没问题"的子集：作者预期那个能力会被接入，
    静默跳过只会让他以为部署成功。

    只经 `set_default_backend` 产生进程级副作用，**不返回句柄**：扩展登记的工具与路由都落在
    全局注册表 / 默认后端里，后续的关闭段无需再持有 `deploy_extensions`。
    """
    from app.plugins.extension_registry import record_deployment_descriptors
    from app.plugins.extensions import (
        DeploymentExtensions,
        load_deployment_extensions_from_settings,
    )
    from app.plugins.ipc_extensions import start_deployment_processes
    from app.tools.registry import registry as tool_registry

    deploy_extensions = DeploymentExtensions()
    deploy_report = load_deployment_extensions_from_settings(
        tool_registry, extensions=deploy_extensions
    )
    if deploy_report is not None:
        # 进程外扩展先启动并注册工具：描述符只来自实际注册成功的结果，握手失败
        # 不会产生工具，也不会回退到进程内实现。
        if deploy_report.pending_processes and deploy_report.root is not None:
            await start_deployment_processes(
                deploy_report, tool_registry, root=deploy_report.root
            )
        # 诊断端点读的是这份登记（`LoadReport.descriptors` 只在注册成功后才有条目），
        # 所以必须在日志之前登记 —— 否则"加载成功但表里没有"会误导排查。
        record_deployment_descriptors(deploy_report.descriptors)
        if deploy_report.ok:
            logger.info(
                "deployment extensions loaded: tools=%s",
                deploy_report.loaded_tools or "none",
            )
        else:
            # 部分成功也要可见：`ok` 为假说明清单里有被拒条目（越界 / 非法引用），
            # 静默会让"配了扩展却没生效"难以排查。
            logger.warning(
                "deployment extensions: %d entry(ies) rejected: %s",
                len(deploy_report.errors),
                "; ".join(deploy_report.errors),
            )
        routes = deploy_extensions.routes
        if routes:
            # 基于**当前**默认后端再包一层（它此刻已含 `/skills/` 挂载）——
            # 不能让这次装配把上一次的挂载覆盖掉。
            from app.backends.context import get_backend, set_default_backend

            set_default_backend(deploy_extensions.build_backend(get_backend()))
            logger.info("deployment backend routes mounted: %s", sorted(routes))


async def _start_redis() -> None:
    """建立 Redis 连接池并探活（从 `lifespan` 抽出）。"""
    global _redis  # 段内给模块全局赋值，必须自己声明

    # 依赖门禁：Redis 是生产必需依赖。未显式开启 DEGRADED_MODE 时，
    # 未配置与连接失败都直接拒绝启动(fail fast)——进程内降级会让多副本看到不同的
    # 会话/限流/队列/事件，问题会在运行期以不一致形式暴露而不是启动时暴露。
    # 仅单机开发允许显式 DEGRADED_MODE=true 走进程内降级。
    if not settings.redis_url:
        if not settings.degraded_mode:
            logger.error(
                "REDIS_URL not configured — refusing to start "
                "(set REDIS_URL, or DEGRADED_MODE=true for single-instance development)"
            )
            raise RuntimeError("REDIS_URL is required unless DEGRADED_MODE=true")
        logger.warning(
            "Redis URL not configured — degraded mode (session cache in-process, distributed features disabled)"
        )
        _redis = None
    else:
        _redis = aioredis.from_url(
            settings.redis_url,
            decode_responses=False,
            max_connections=settings.redis_max_connections,
        )
        try:
            await _redis.ping()
            logger.info(
                "Redis connected: %s (pool=%d)",
                settings.redis_url,
                settings.redis_max_connections,
            )
            # 将 SessionStore 接入 Redis，实现多实例共享
            _session_cache._redis = _redis
            logger.info("SessionStore switched to Redis backend")
        except Exception as e:
            if not settings.degraded_mode:
                logger.error(
                    "Redis unavailable — refusing to start (%s); "
                    "set DEGRADED_MODE=true only for single-instance development",
                    e,
                )
                raise RuntimeError("Redis is required but unavailable") from e
            # 显式降级模式：SessionStore 回退进程内内存模式，依赖 Redis 的功能
            #（分布式限流/会话多实例共享/队列）返回 503（就绪探针见 /readyz）。
            logger.warning(
                "Redis unavailable — degraded mode (session cache in-process, distributed features disabled): %s",
                e,
            )
            _redis = None

async def _start_postgres() -> None:
    """初始化 PostgreSQL 连接池（从 `lifespan` 抽出）。"""

    if settings.postgres_dsn:
        from app.db import ensure_tables, init_pool

        try:
            await init_pool(settings.postgres_dsn)
            await ensure_tables()
            logger.info("PostgreSQL connected and tables ensured")
        except Exception as e:
            logger.warning("PostgreSQL not available: %s", e)


async def _register_workbench_capabilities() -> None:
    """注册六大工作台能力（从 `lifespan` 抽出）。"""

    from app.core.capabilities import preload_default_capabilities

    await preload_default_capabilities()


async def _start_mcp_pool() -> None:
    """按开关建立 MCP 插件池（从 `lifespan` 抽出）。"""
    global _plugin_pool  # 段内给模块全局赋值，必须自己声明

    # mcp_pool_enabled=False 时本实例不建立 MCP 连接（多实例部署按节点启用，
    # 避免 N 实例 × 活跃用户 × server 的连接放大；默认开 = 保持单机现状）。
    if settings.mcp_pool_enabled:
        from app.plugins.pool import MCPClientPool
        from app.plugins.store import PluginStore

        # redis 两用：MCP owner 租约（B1a，默认关闭）+ 活跃标记跨实例共享（见 RedisActiveTracker）
        _plugin_pool = MCPClientPool(store=PluginStore(), redis=_redis)
        await _plugin_pool.start()
        logger.info("MCP plugin pool started (poll=%ds)", 25)
    else:
        _plugin_pool = None
        logger.info("MCP plugin pool disabled on this instance (mcp_pool_enabled=false)")


async def _start_subagent_governance() -> None:
    """启动子 Agent 运行期治理（从 `lifespan` 抽出；**不依赖 Redis 可用性**）。"""

    #
    # 看门狗（空闲/超时自动中止）治理的是**进程内注册表**，不需要 Redis；
    # 此前它挂在 _run_queue_worker 里，于是 Redis 不可用时连"本进程的子 Agent 卡住了"
    # 都没人管 —— 而卡住恰恰是 Redis 抖动时最容易发生的事。
    # 取消订阅需要 Redis（跨实例广播），单独在可用时启动。
    from app.subagent import registry as _subagent_registry

    _subagent_registry.start_watchdog()
    if _redis is not None:
        _subagent_registry.start_cancel_subscriber()
    else:
        logger.warning(
            "subagent cancel subscriber NOT started (no Redis): 跨实例取消不可用，"
            "本实例的子 Agent 只能靠看门狗按空闲/超时收口"
        )


async def _metrics_collector() -> None:
    """定期收集进程资源指标（从 `lifespan` 内的局部 `metrics_collector` 原样提出）。"""
    from app.observability.metrics import record_process_metrics

    while True:
        try:
            record_process_metrics()
        except Exception as e:
            logger.warning(f"Failed to record process metrics: {e}")
        await asyncio.sleep(10)


def _start_process_metrics() -> Any:
    """启动进程指标收集器（从 `lifespan` 抽出）；**返回句柄**供关闭段取消。"""
    return asyncio.create_task(_metrics_collector())


def _start_harness_watch() -> Any:
    """订阅 harness 配置变更（从 `lifespan` 抽出）；**返回句柄**供关闭段取消。

    P1-④ 批 B：Go 侧写入后广播，收到即清进程内缓存 —— 把"最多滞后一个 TTL"
    变成即时生效。Redis 不可用时它自己退避重试，不影响启动。
    """
    from app.agent.harness_store import listen_for_changes as _listen_harness_changes

    return asyncio.create_task(_listen_harness_changes())


def _start_storage_watch() -> Any:
    """订阅存储配置变更、热切换媒体后端（从 `lifespan` 抽出）；**返回句柄**。

    C4：后台「存储」配置此前只对**网关**生效，引擎媒体后端由 env 在启动时确定，
    改后台对引擎无效（网关写 S3、引擎写本地盘 ⇒ 多副本媒体"间歇性 404"）。
    """
    from app.media.reload import listen_for_storage_changes as _listen_storage_changes

    return asyncio.create_task(_listen_storage_changes())


def _start_knowledge_watch() -> Any:
    """订阅设置变更广播、热切换知识库索引服务地址（从 `lifespan` 抽出）；**返回句柄**。

    后台「知识库」页要能"随时"在本地模式与外部 pageindex 服务之间切换 —— 而索引
    地址在历史上是启动 env 定死的，改后台对引擎无效（页面上是新值、检索仍打旧服务）。
    本任务先补拉一次配置（覆盖重启），再订阅广播（覆盖运行期保存），见
    `app/knowledge/runtime.py` 的模块文档。

    Redis 不可用时退避重试，不影响启动；取消即退出（与 harness/storage 同一范式）。
    """
    from app.knowledge.runtime import listen_for_changes as _listen_knowledge_changes

    return asyncio.create_task(_listen_knowledge_changes())


def _start_agent_config_watch() -> Any:
    """订阅设置变更广播、热更 Agent 运行配置（从 `lifespan` 抽出）；**返回句柄**。

    「计划批准 / 提问超时 / 回合间叙述 / 无进展提醒 / token 后备线倍数」此前要么硬编码在
    引擎里、要么只能靠 env 在启动时确定 —— 改后台对运行中的引擎无效，表现为"页面上是
    新值、行为还是旧的"。本任务先补拉一次（覆盖重启），再订阅广播（覆盖运行期保存），
    见 `app/agent/runtime_config.py` 的模块文档。

    Redis 不可用时退避重试，不影响启动；取消即退出（与 harness/storage/knowledge 同一范式）。
    """
    from app.agent.runtime_config import listen_for_changes as _listen_agent_config

    task = asyncio.create_task(_listen_agent_config())
    task.add_done_callback(_log_watcher_exit("agent-config"))
    return task


def _log_watcher_exit(label: str) -> Any:
    """配置监听任务的退出可见化：静默死掉的监听曾让"后台保存不生效"像玄学。"""

    def _cb(task: asyncio.Task[Any]) -> None:
        if task.cancelled():
            return
        exc = task.exception()
        if exc is not None:
            logger.error("%s watcher exited unexpectedly: %s", label, exc, exc_info=exc)

    return _cb


#: 密钥变更订阅断线后的重连间隔（与 harness / storage watcher 同一范式）。
_LLM_KEYS_RECONNECT_SECONDS = 5.0


def _start_llm_keys_watch() -> Any:
    """订阅 provider 密钥变更广播：网关回填 / 管理端保存 key 后立刻补注册 provider（M52）。

    为什么必须有这条订阅（而不是"启动时扫一次"或"路由未命中时惰性刷"就够了）：
    打包桌面态里桌面壳**先起引擎、再起网关**（`local-stack.cjs`），等网关把 PG 里的密钥
    镜像进 Redis keyset，引擎的 provider 表早就成型了 —— 只有广播能让它当场补上，
    否则用户配完 key 必须重启进程才能发出第一条消息。
    路由未命中的惰性刷新是**兜底**（广播丢了也要能自己回来），但它要先失败一次、
    还被去抖挡着，不能当主路径。
    Redis 不可用时退避重试；取消即退出（与 reconciler / retention 同一生命周期范式）。

    **返回句柄**：PubSub 循环必须被关闭段取消，否则退出时连接悬着、任务永不结束。
    """
    return asyncio.create_task(_listen_llm_keys_changes())


async def _listen_llm_keys_changes() -> None:
    """`llm:keys:changed` 订阅循环：每条消息都 force 刷新一次 provider 注册表。

    `force=True` 是有意的：用户点完保存就立刻发消息，两次变更常常挤在 2 秒里去抖窗口里，
    按去抖处理就成了"我明明配了 key，第一条还是失败"。刷新本身是单飞的（router 里的锁），
    且没有新东西时只是一次目录遍历 + 一次 SCAN，代价可控。
    """
    from app.redis_client import aclose_pubsub, get_redis
    from app.redis_keys import rkey

    channel = rkey("llm:keys:changed")
    while True:
        pubsub = None
        try:
            redis = await get_redis()
            if redis is None:
                await asyncio.sleep(_LLM_KEYS_RECONNECT_SECONDS)
                continue
            pubsub = redis.pubsub()
            await pubsub.subscribe(channel)
            logger.info("llm keyset listener subscribed: %s", channel)
            async for message in pubsub.listen():
                if message.get("type") != "message":
                    continue
                if _gateway is None:
                    continue
                payload = message.get("data")
                if isinstance(payload, bytes):
                    payload = payload.decode("utf-8", errors="replace")
                # 刷新本身已在 router 里记了「+%d (total=%d, reason=…)」，这里不再重复播报
                await _gateway.refresh_providers(
                    force=True, reason=f"keyset-changed:{payload}"
                )
        except asyncio.CancelledError:
            raise
        except Exception as exc:  # noqa: BLE001 - 订阅断了要能自己回来
            logger.warning("llm keyset listener error, retrying: %s", exc)
            await asyncio.sleep(_LLM_KEYS_RECONNECT_SECONDS)
        finally:
            if pubsub is not None:
                try:
                    await aclose_pubsub(pubsub)
                except Exception:  # noqa: BLE001 - 关连接失败不该盖住上面的异常
                    logger.debug("llm keyset pubsub close failed", exc_info=True)


def _start_price_sync() -> Any:
    """启动按模型的公开价格同步（从 `lifespan` 抽出）；**返回句柄**供关闭段取消。

    M28：多源 + 交叉验证。`start_price_sync()` 自己判开关，未启用时立刻返回
    ⇒ 这里可以无条件创建（默认关 = 什么都不做）。
    """
    from app.pricing.sync import start_price_sync

    return asyncio.create_task(start_price_sync())


def _start_rate_limiter(app: FastAPI) -> None:
    """建立租户限流器并挂到 ``app.state.limiter``（从 `lifespan` 抽出）。

    Redis 可用：分布式租户限流；Redis 不可用：本地限流兑底（避免裸奔/None 崩溃）。
    """
    from app.gateway.ratelimit import LocalTenantRateLimiter, TenantRateLimiter

    # 两个实现（Redis 版 / 进程内降级版）接口一致但无共同基类，故按 Any 收。
    limiter: Any
    if _redis is not None:
        limiter = TenantRateLimiter(
            redis=_redis,
            requests_per_minute=settings.rate_limit_rpm,
            requests_per_second=settings.rate_limit_rps,
        )
    else:
        # 降级**必须可见**：多副本下进程内限流的额度会放大 N 倍，即全局限流已失效。
        # 日志给人看，指标给告警用 —— 两者都要，否则这次降级只会静静躺在某行日志里。
        from app.observability.metrics import RATE_LIMIT_DEGRADED

        RATE_LIMIT_DEGRADED.inc()
        logger.warning(
            "Redis unavailable: falling back to in-process tenant rate limiter "
            "(single-instance semantics) — global limit is NOT enforced across replicas"
        )
        limiter = LocalTenantRateLimiter(
            requests_per_minute=settings.rate_limit_rpm,
            requests_per_second=settings.rate_limit_rps,
        )
    app.state.limiter = limiter


def _start_retention_cleaner() -> Any:
    """启动幂等表保留清理（从 `lifespan` 抽出）；**返回句柄**供关闭段取消。

    A7/C1：`task_idempotency` 每任务一行，长期运行必须清理；`turns` 由网关侧
    `src: internal/api/retention.go` 的 `StartRetentionCleaner` 负责。
    """
    return asyncio.create_task(_run_retention_cleaner(_redis))


async def _start_engine_registry() -> Any:
    """启动引擎实例注册（从 `lifespan` 抽出）；**返回句柄**供关闭段注销。

    批 E1：网关 `StartEngineDiscovery` 每 15s 消费本注册表并动态更新引擎地址
    （替代静态清单）。A4：run 归属路由（`engine:run:*`）依赖本注册表才能把
    `instance_id` 解析成地址 —— 未配 `ENGINE_ADVERTISE_URL` 时归属映射会被写入
    但网关查不到地址，审批/取消仍按一致性哈希漂移。这不是故障，但必须让部署者
    知道"亲和是尽力而为"，而不是以为已按归属路由。
    """
    if _redis is not None and not settings.engine_advertise_url:
        logger.warning(
            "ENGINE_ADVERTISE_URL not set: engine will not register, so run-owner "
            "affinity falls back to session hash (approvals/cancel may drift after "
            "scale-out or instance restart)"
        )
    from app.engine_registry import EngineRegistry

    registry = EngineRegistry(
        redis=_redis,
        instance_id=_get_instance_id(),
        advertise_url=settings.engine_advertise_url,
        version="3.0.0",
    )
    await registry.start()
    return registry


async def _start_instance_liveness() -> Any:
    """启动实例存活心跳（从 `lifespan` 抽出）；**返回句柄**供关闭段停止。

    M17：线账靠它判断"某个在途预留的持有者是不是已经死了"
    （``engine:alive:{instance_id}``，见 app/instance_liveness.py）。**刻意不复用
    注册表键**：它只在配了 `ENGINE_ADVERTISE_URL` 时才写，用它当存活判据 ⇒
    未配置的部署里清扫会静默地把全站预留删空。没 Redis 时 start() 返回 False。
    """
    from app.instance_liveness import InstanceLiveness

    liveness = InstanceLiveness(redis=_redis, instance_id=_get_instance_id())
    await liveness.start()
    return liveness


def _apply_hook_config() -> None:
    """应用部署级 hook 配置（从 `lifespan` 抽出）。

    批 G：用户自定义 hook 误开必须可见。
    批 G+：部署级声明文件（`hooks_config_path` 为空 ⇒ 零行为变化）；只接受
    部署级声明，解析失败只记 error + 审计并**不注册任何 hook**，绝不拖垮启动。
    """
    from app.hooks import load_hooks_config, warn_if_user_defined_enabled

    warn_if_user_defined_enabled()
    load_hooks_config()


async def _start_run_reconciler() -> Any:
    """启动僵尸 run 巡检（从 `lifespan` 抽出）；**返回句柄**（失败时返回 None）。

    C1 批 3：启动一次 + 周期 60s + 每实例抖动。它只修正"旧主已死"的 run 状态
    （`running` → `checkpointed`；快照超冷窗口 → `abandoned`），**不触发续跑** ——
    自动续跑需要重建 AgentTask，而配置只存在于提交请求里。
    巡检起不来不该拖垮引擎启动，故 try 包住。续跑的执行体是模块级的
    `_auto_resume_runner`（无人值守回合，见其注释）。
    """
    try:
        from app.agent.resume import start_reconciler

        return await start_reconciler(runner=_auto_resume_runner)
    except Exception as e:  # noqa: BLE001
        logger.warning("run reconciler failed to start: %s", e)
        return None


async def _probe_sandbox_service(url: str, token: str, *, timeout: float = 3.0) -> bool:
    """探测独立 sandbox 服务是否可达（`GET /v1/internal/exec/health`）。

    用于**启动门禁**：`backend=service` 时服务不可达 ⇒ 生产拒绝启动（fail-closed）；
    仅 `DEGRADED_MODE=true`（单机开发）才告警并回退进程内执行。
    """
    from app.http_client import internal_client

    probe = f"{url.rstrip('/')}/v1/internal/exec/health"
    try:
        async with internal_client(timeout=timeout) as client:
            resp = await client.get(probe, headers={"X-Internal-Token": token})
        return resp.status_code == 200
    except Exception as exc:  # noqa: BLE001 — 不可达即"不健康"
        logger.warning("sandbox service probe failed (%s): %s", probe, exc)
        return False


def _apply_sandbox_service_branch(base: Any, *, service_healthy: bool | None = None) -> Any:
    """按 `SANDBOX_BACKEND` / `SANDBOX_SERVICE_*` 决定是否把**执行**分流到独立服务。

    `local` / 空 / 没配 URL ⇒ **恒等返回**，一行行为都不变。

    `service_healthy` 是调用方（lifespan）探测到的服务健康状态：
    * `None`（默认）= 未探测 ⇒ 不做门禁（单测直接调用走这条）；
    * `False` ⇒ `DEGRADED_MODE=true` 时告警并回退进程内执行，否则**抛错拒绝启动**
      （静默回退会让"隔离已生效"这个判断失真，见 config.py 同段说明）。

    抽成函数是为了**可测**：这段"配置 → 运行期生效"的接线此前内联在 `lifespan` 里，
    没有任何用例 —— 而"配置里写了却没人用"正是这个仓库反复踩的坑。
    """
    if (settings.sandbox_backend or "local").strip().lower() != "service" or not settings.sandbox_service_url:
        return base

    # 启动门禁（fail-closed，P0-1 根治的一部分）：沙箱服务不可达时绝不静默降级。
    if service_healthy is False:
        if settings.degraded_mode:
            logger.warning(
                "sandbox service at %s unreachable; DEGRADED_MODE=true ⇒ 回退进程内执行"
                "（隔离降级，仅限单机开发）",
                settings.sandbox_service_url,
            )
            return base
        raise RuntimeError(
            f"sandbox service at {settings.sandbox_service_url} is unreachable and "
            "DEGRADED_MODE=false. 请修好服务，或显式设 SANDBOX_BACKEND=local 退出隔离，"
            "或 DEGRADED_MODE=true 允许进程内降级（仅限单机开发）。"
        )

    from app.backends.remote_exec import RemoteExecBackend

    # 默认后端不一定能执行（例如 filestore 只做存储）。配了 service 却指到这种后端是**配置
    # 错误**，记 warning 而不是静默 —— 否则会得到一个"每次都失败"的包装。
    if not base.supports_execution():
        logger.warning(
            "SANDBOX_BACKEND=service 但默认后端不支持执行（supports_execution=false）；"
            "执行不会走服务，请检查 SANDBOX_BACKEND 与 filestore 配置"
        )
        return base

    from typing import cast

    from app.backends.protocol import ExecutingBackendProtocol

    tenants = [t.strip() for t in (settings.sandbox_service_tenants or "").split(",") if t.strip()]
    wrapped = RemoteExecBackend(
        cast(ExecutingBackendProtocol, base),
        url=settings.sandbox_service_url,
        token=settings.internal_token,
        tenants=tenants,
        max_concurrency=int(settings.sandbox_service_max_concurrency or 0),
    )
    logger.info(
        "exec backend: remote sandbox service at %s (tenants=%s)",
        settings.sandbox_service_url,
        tenants or "* (all tenants — an empty whitelist routes everyone)",
    )
    return wrapped


async def _shutdown_lifespan(
    *,
    reconciler_task: Any = None,
    metrics_task: Any = None,
    retention_task: Any = None,
    harness_task: Any = None,
    storage_task: Any = None,
    knowledge_task: Any = None,
    agent_config_task: Any = None,
    price_sync_task: Any = None,
    engine_registry: Any = None,
    liveness: Any = None,
    llm_keys_task: Any = None,
) -> None:
    """关闭清理（从 `lifespan` 提出，句柄**显式传入**）。

    ⚠ 这里刻意**不用** `'x' in locals()` 探测"启动时到底建没建"：那种写法一旦把启动段抽成
    函数就会**静默跳过**清理（任务不取消、实例不注销，还不报错）。判据与实测见
    启动段的句柄必须显式传递。
    """
    global _plugin_pool, _scheduler_task  # 关闭后置空，避免关闭完成后仍被读成"可用"

    # ── 关闭 ──
    logger.info("Shutting down...")

    # 进程外部署扩展持有子进程与临时目录：lifespan 结束时终止并回收，避免孤儿进程。
    from app.plugins.ipc_extensions import shutdown_deployment_processes

    await shutdown_deployment_processes()

    # C1 批 3：停 reconciler（它是周期任务，取消即可 —— 没有"进行中的批"需要排空）
    if reconciler_task is not None:
        reconciler_task.cancel()
        try:
            await reconciler_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("run reconciler shutdown failed: %s", e)

    # M28：停按模型的价格同步（周期任务，取消即可 —— 一轮没跑完不影响别的清理）
    if price_sync_task is not None:
        price_sync_task.cancel()
        try:
            await price_sync_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("model price sync shutdown failed: %s", e)

    # P1-④ 批 B：停 harness 配置订阅（PubSub 循环，取消即断开）
    if harness_task is not None:
        harness_task.cancel()
        try:
            await harness_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("harness profile listener shutdown failed: %s", e)

    # C4：停存储配置订阅（同上，PubSub 循环，取消即断开）
    if storage_task is not None:
        storage_task.cancel()
        try:
            await storage_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("storage settings listener shutdown failed: %s", e)

    # 知识库索引服务地址订阅（同上）。取消即断开 —— 悬着的 pubsub 会拖到事件循环销毁之后。
    if knowledge_task is not None:
        knowledge_task.cancel()
        try:
            await knowledge_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("knowledge settings listener shutdown failed: %s", e)

    # Agent 运行配置订阅（同上）。取消即断开 —— 悬着的 pubsub 会拖到事件循环销毁之后。
    if agent_config_task is not None:
        agent_config_task.cancel()
        try:
            await agent_config_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("agent runtime config listener shutdown failed: %s", e)

    # M52：停 provider 密钥变更订阅（`_start_gateway` 起的后台任务）。
    # 与 harness/storage 同一范式：取消后 await 一次，让 CancelledError 走完 finally 里的
    # pubsub 关闭，别把连接留到事件循环销毁之后。
    if llm_keys_task is not None:
        llm_keys_task.cancel()
        try:
            await llm_keys_task
        except asyncio.CancelledError:
            pass
        except Exception as e:  # noqa: BLE001
            logger.warning("llm keyset listener shutdown failed: %s", e)

    # N1：停 L1 的周期清理任务（它现在会回调记忆的会话级收尾 —— 停机时不该留悬着的 task）
    try:
        from app.memory.service import get_memory_service

        _mem_svc = get_memory_service()
        if _mem_svc is not None:
            await _mem_svc.stop_periodic_session_cleanup()
    except Exception as e:  # noqa: BLE001
        logger.warning("L1 session cleanup shutdown failed: %s", e)

    # 停止队列 worker：先优雅排空，再取消后台协程。
    # 不能只 cancel：QueueWorker.start() 内部捕获 CancelledError 后正常返回，
    # 因此 stop()（停止领取新任务、停止 PEL reclaim loop、最多等待 30s 进行中任务）
    # 会被整体跳过，进行中的任务随事件循环被直接取消、消息滞留在 PEL 等待 reclaim。
    if _queue_worker:
        if _queue_worker_instance is not None:
            try:
                await _queue_worker_instance.stop()
            except Exception as e:  # noqa: BLE001 - 排空失败不应阻断后续关闭步骤
                logger.warning("Queue worker drain failed: %s", e)
        _queue_worker.cancel()
        try:
            await _queue_worker
        except asyncio.CancelledError:
            pass

    # ── BG-3 周期调度：取消常驻循环（tick 本身无"进行中的批"需要排空）──
    if _scheduler_task is not None:
        _scheduler_task.cancel()
        try:
            await _scheduler_task
        except asyncio.CancelledError:
            pass
        _scheduler_task = None

    # 停止进程指标收集器
    if metrics_task is not None:
        metrics_task.cancel()
        try:
            await metrics_task
        except asyncio.CancelledError:
            pass

    # 停止保留策略清理（A7/C1）
    if retention_task is not None:
        retention_task.cancel()
        try:
            await retention_task
        except asyncio.CancelledError:
            pass

    # 等待后台任务完成（上下文巩固等）
    from app.context.manager import wait_background_tasks

    await wait_background_tasks(timeout=10.0)

    # 关闭 PostgreSQL
    from app.db import close_pool

    await close_pool()

    # 停止实例注册心跳（批 E1；优雅退出时主动注销）
    if engine_registry is not None:
        await engine_registry.stop()

    # ── M17：释放本实例的线账预留，再注销存活键 ──
    # 顺序有意义：存活键是本进程在这套协议里**最后一个**撤掉的东西 —— 键还在时别的实例不会
    # 误判我们已经走了，等它下次核对到键消失，我们的预留早就自己还干净了（不用等一个冷却周期）。
    # 放在这里（而不是队列 worker 的 finally）是因为 `_shutdown_lifespan` 是唯一保证执行的路径。
    from app.subagent.line_ledger import release_instance_reservations

    await release_instance_reservations()
    if liveness is not None:
        await liveness.stop()

    # 关闭 MCP 插件池
    if _plugin_pool:
        await _plugin_pool.stop()
        _plugin_pool = None

    # 关闭 Broker 共享 HTTP 会话（lib 级资源，避免进程退出/重启泄漏连接）
    from app.tools.broker import aclose_broker_sessions

    try:
        await aclose_broker_sessions()
    except Exception as e:
        logger.warning("Broker session close error: %s", e)

    # 关闭 Gateway
    if _gateway:
        try:
            await _gateway.close()
        except Exception as e:
            logger.warning("Gateway close error: %s", e)

    # 关闭 Redis（redis-py ≥5.0.1 起 `close()` 已废弃，用 `aclose()`；
    # 这条只有进了 `lifespan` 的冒烟用例才会暴露 —— 见 tests/test_lifespan_smoke.py）
    if _redis:
        await _redis.aclose()

    logger.info("Shutdown complete")


def _get_instance_id() -> str:
    """本实例标识。

    唯一实现是 ``app/subagent/affinity.py``（P4）：它必须**进程内稳定** —— 归属映射按它
    区分实例，若每次调用都换名字（兜底分支带随机后缀），网关看到的映射会自相矛盾。
    这里只做转发，避免"两处各算一次"漂移。
    """
    from app.subagent.affinity import cached_instance_id

    return cached_instance_id()


# ── 附件内容注入：自动下载文件并注入到 LLM 上下文中 ──

_MEDIA_URL_RE = re.compile(r"(!?)\[([^\]]+)\]\(([^)]+)\)")


async def _resolve_attachments(content: str) -> str:
    """解析用户消息中的附件 Markdown 链接，下载文件内容并注入到消息文本中。

    支持：
    - Markdown 图片 ![](url) 和普通链接 [name](url)
    - 文本类文件（.txt, .md, .csv, .json, .py 等）：自动下载并注入内容
    - PDF 文件：提取文本内容
    - 图片文件：保留原链接并添加说明

    失败时优雅退化——保留原始链接，LLM 仍可通过 web_fetch 工具访问。
    """
    if not content:
        return content

    matches = _MEDIA_URL_RE.findall(content)
    if not matches:
        return content

    from app.config import settings
    from app.http_client import shared_client
    from app.tools.ssrf import fetch_url_safe

    # 附件只用于"前 8000 字符"的上下文注入；下载 4MB 已经远超需要。
    # 不设上限时一个超大 text/plain 链接就能把进程内存打满（含 PDF 整包进解析器）。
    attachment_max_bytes = 4 << 20

    # S 安全修复：禁用自动重定向，改用 ssrf.fetch_url_safe 逐跳校验
    # scheme/端口/DNS/IP（含重定向绕过）后再获取，防止附件 URL 打内网/云元数据。
    async with shared_client(timeout=settings.http_timeout_web, follow_redirects=False) as client:
        for is_image, name, url in matches:
            try:
                resp = await fetch_url_safe(client, url, max_bytes=attachment_max_bytes)
                if resp.status_code != 200:
                    continue

                content_type = resp.headers.get("content-type", "") or ""
                file_ext = name.rsplit(".", 1)[-1].lower() if "." in name else ""

                # ── 文本类文件：直接注入内容 ──
                if content_type.startswith("text/") or file_ext in (
                    "txt",
                    "md",
                    "csv",
                    "json",
                    "xml",
                    "yaml",
                    "yml",
                    "py",
                    "js",
                    "ts",
                    "go",
                    "java",
                    "c",
                    "cpp",
                    "h",
                    "rs",
                    "sh",
                    "bat",
                    "ps1",
                    "sql",
                    "html",
                    "css",
                    "toml",
                    "ini",
                    "cfg",
                    "conf",
                    "log",
                ):
                    text = resp.text
                    MAX_CHARS = 8000  # noqa: N806 — 局部阈值常量，沿用大写惯例
                    snippet = text[:MAX_CHARS]
                    file_block = (
                        f"\n\n===== 附件「{name}」内容 ({(len(text))} 字符) ====\n"
                        f"{snippet}"
                    )
                    if len(text) > MAX_CHARS:
                        file_block += f"\n... (已截断，仅显示前 {MAX_CHARS} 字符)"
                    file_block += "\n===== 附件结束 ====="
                    content = content.replace(
                        f"{'!' if is_image else ''}[{name}]({url})", file_block
                    )

                # ── PDF：尝试提取文本 ──
                elif content_type == "application/pdf" or file_ext == "pdf":
                    try:
                        from app.media.pdf_text import extract_text as extract_pdf_text

                        pdf_text = extract_pdf_text(resp.content)
                        MAX_PDF_CHARS = 8000  # noqa: N806 — 同上
                        snippet = pdf_text[:MAX_PDF_CHARS]
                        file_block = (
                            f"\n\n===== 附件「{name}」内容 (PDF, {len(pdf_text)} 字符) ====\n"
                            f"{snippet}"
                        )
                        if len(pdf_text) > MAX_PDF_CHARS:
                            file_block += (
                                f"\n... (PDF 较长，已截断前 {MAX_PDF_CHARS} 字符)"
                            )
                        file_block += "\n===== 附件结束 ====="
                        content = content.replace(
                            f"{'!' if is_image else ''}[{name}]({url})", file_block
                        )
                    except Exception:
                        # PDF 解析失败，保留原始链接
                        pass

                # ── 图片：保留 Markdown 格式，添加说明 ──
                elif content_type.startswith("image/"):
                    content = content.replace(
                        f"![{name}]({url})",
                        f"![{name}]({url})\n[图片附件：{name}]",
                    )

                # ── 其他二进制文件：尝试作为文本读取 ──
                else:
                    try:
                        text = resp.text
                        if text and len(text) > 20:
                            MAX_CHARS = 4000  # noqa: N806 — 同上
                            snippet = text[:MAX_CHARS]
                            file_block = (
                                f"\n\n===== 附件「{name}」内容 ====\n" f"{snippet}"
                            )
                            if len(text) > MAX_CHARS:
                                file_block += "\n... (已截断)"
                            file_block += "\n===== 附件结束 ====="
                            content = content.replace(f"[{name}]({url})", file_block)
                    except Exception:
                        pass

            except Exception as e:
                logger.warning("解析附件失败: %s — %s", url, e)
                continue

    return content


def _setup_middleware(app: FastAPI, redis: aioredis.Redis, limiter: Any) -> None:
    """注册中间件链（注意：FastAPI 后注册的先执行）"""
    from app.middleware.auth import AuthMiddleware
    from app.middleware.error_handler import ErrorHandlerMiddleware
    from app.middleware.metrics import MetricsMiddleware
    from app.middleware.rate_limit import RateLimitMiddleware
    from app.middleware.request_context import RequestContextMiddleware

    # 执行顺序: RequestContext → Auth → RateLimit → Metrics → ErrorHandler → handler
    app.add_middleware(ErrorHandlerMiddleware)
    app.add_middleware(MetricsMiddleware)
    app.add_middleware(RateLimitMiddleware, limiter=limiter)
    app.add_middleware(
        AuthMiddleware,
        redis_client=redis,
        jwt_secret=settings.jwt_secret,
        internal_token=settings.internal_token,
    )
    app.add_middleware(RequestContextMiddleware)
    from app.observability.trace_context import TraceHeaderMiddleware

    app.add_middleware(TraceHeaderMiddleware)
    # 空闲回收（S3）：只记录业务请求；健康探针不算活动。放最后注册 = 最外层执行。
    from app.idle_shutdown import IdleTrackingMiddleware

    app.add_middleware(IdleTrackingMiddleware)


def _setup_routes(app: FastAPI) -> None:
    """注册所有 HTTP 路由"""
    import time as _time

    # ── 健康检查 ──

    @app.get("/healthz")
    async def healthz() -> dict[str, Any]:
        return {"status": "ok"}

    @app.get("/metrics")
    async def metrics() -> Response:
        """Prometheus 抓取端点。

        此前指标只在 `app/observability/metrics.py` 里**定义**，没有任何导出路由 ——
        于是 `queue_depth` / `queue_dlq_total` / `token_budget_*` 等全部没有采集入口，
        多实例压测时看不到队列积压与吞吐，等于盲测；而 `prometheus_alerts.yml` 里
        已经引用了 `up{job="python-engine"}`，那条规则一直不可能成立。

        鉴权：`/metrics` 已在 middleware 白名单里（`app/middleware/auth.py`），
        因此这里不需要额外令牌 —— 生产环境请用网络策略/仅内网暴露来隔离。
        """
        from fastapi import Response
        from prometheus_client import CONTENT_TYPE_LATEST, generate_latest

        return Response(content=generate_latest(), media_type=CONTENT_TYPE_LATEST)

    @app.get("/readyz")
    async def readyz() -> Any:
        """就绪探测：Redis + （配置了 DSN 时）PostgreSQL。

        Provider 不在这里查：**没配 key 是合法的待配置状态**（打包桌面态首次启动
        必然如此），因缺 provider 回 503 会让用户连配置界面都进不去。Provider 的
        真实可用性由 `/healthz/providers` 与熔断指标回答。

        PG 必须查：/healthz 恒 200 只说明"进程在"，而 PG 不可用时历史/记忆/审批/续跑
        全部静默降级（旧实现只 warn 后继续 ready）。编排器要能据此摘流量/重启。
        """
        if _redis is None:
            return JSONResponse(
                {"status": "not_ready", "reason": "redis not available"},
                status_code=503,
            )
        try:
            await _redis.ping()
        except Exception:
            return JSONResponse(
                {"status": "not_ready", "reason": "redis ping failed"}, status_code=503
            )

        from app.config import settings as _settings

        if _settings.postgres_dsn:
            try:
                from app import db as _db

                pool = _db.get_pool()
                await asyncio.wait_for(pool.fetchval("SELECT 1"), timeout=2.0)
            except Exception as exc:  # noqa: BLE001 - 就绪探测只回答布尔
                return JSONResponse(
                    {"status": "not_ready", "reason": f"postgres unavailable: {type(exc).__name__}"},
                    status_code=503,
                )

        return {"status": "ready"}

    @app.get("/info")
    async def info() -> dict[str, Any]:
        from app.observability.metrics import get_active_requests, get_process_resources

        cpu_percent, memory_mb = get_process_resources()
        return {
            "version": "3.0.0",
            "instance_id": _get_instance_id(),
            "uptime_seconds": int(_time.monotonic() - _start_time),
            "active_tasks": get_active_requests(),
            "cpu_percent": round(cpu_percent, 2),
            "memory_mb": round(memory_mb, 2),
            "gateway": _gateway.stats() if _gateway else None,
        }

    @app.get("/healthz/providers")
    async def healthz_providers() -> Any:
        """Provider 健康检查：逐个调用 probe 并返回状态"""
        if _gateway is None:
            return JSONResponse(
                {"status": "not_ready", "reason": "gateway not initialized"},
                status_code=503,
            )
        try:
            provider_health = await _gateway.health_check()
            all_ok = all(v["status"] == "ok" for v in provider_health.values())
            status = "ok" if all_ok else "degraded"
            return {"status": status, "providers": provider_health}
        except Exception as e:
            return JSONResponse(
                {"status": "error", "message": str(e)}, status_code=500
            )

    # ── Agent 推理（模块级路由函数） ──
    app.post("/v1/agent/submit")(agent_submit)
    app.post("/v1/agent/approval")(agent_approval)
    app.post("/v1/agent/interrupt")(agent_interrupt)
    app.post("/v1/agent/steer")(agent_steer)
    app.post("/v1/agent/answer")(agent_answer)

    # ── 网关管理（模型热切换、熔断器重置） ──
    @app.post("/v1/gateway/sync-routes")
    async def gateway_sync_routes() -> Any:
        """运行时热同步租户模型路由配置（从 Go 网关拉取）。

        不阻断调用，失败时保留上次同步的配置。
        """
        if _gateway is None:
            return JSONResponse(
                {"status": "error", "message": "gateway not initialized"},
                status_code=503,
            )
        try:
            count = await _gateway.sync_routes()
            return {"status": "ok", "routes_synced": count}
        except Exception as e:
            return JSONResponse(
                {"status": "error", "message": str(e)}, status_code=500
            )

    @app.post("/v1/gateway/reset-breaker")
    async def gateway_reset_breaker(request: Request) -> Any:
        """重置指定 Provider 的熔断器。

        Request body: {"provider": "openai"}
        常用于管理端手动恢复因网络抖动而熔断的 Provider。
        """
        if _gateway is None:
            return JSONResponse(
                {"status": "error", "message": "gateway not initialized"},
                status_code=503,
            )
        try:
            body = await request.json()
            provider = body.get("provider", "")
            if not provider:
                return JSONResponse(
                    {"status": "error", "message": "provider is required"},
                    status_code=400,
                )
            ok = await _gateway.reset_breaker(provider)
            if not ok:
                return JSONResponse(
                    {"status": "error", "message": f"provider '{provider}' not found"},
                    status_code=404,
                )
            return {"status": "ok", "provider": provider}
        except Exception as e:
            return JSONResponse(
                {"status": "error", "message": str(e)}, status_code=500
            )

    # ── Tools API（Phase 1） ──
    from app.api import api_router

    app.include_router(api_router)

    # ── Admin API Keys（模块级路由函数） ──
    # DR 集中派：管理端密钥管理已迁移至 Go 网关本地实现(/v1/admin/api-keys)。
    # 引擎侧 admin_* 函数保留(兼容旧测试)但不再注册路由，避免与网关 keyset 双写分裂。


# ── 模块级路由处理函数（FastAPI 需在模块作用域才能正确推断 body 类型） ──


def _event_payload(event: Any) -> dict[str, Any]:
    """把引擎的 `AgentEvent` 折成一条 SSE 帧的 payload（主对话事件的**唯一**出口）。

    为什么抽成函数：这里原本是一行内联字典，字段全靠手抄 —— `revision` 就这么漏了。
    而漏掉的表现不是报错，是"清单面板偶尔倒退一格然后永远差一格"，没人会想到去查
    SSE 帧。帧形状集中在一处，才谈得上"引擎发出的字段不会在路上悄悄消失"。

    字段必须与网关 `internal/engine.PythonEvent` **一一对齐**：那边没声明的字段会在
    重新序列化时被丢掉（引擎 → PythonEvent → broadcast.Event → SSE 三段序列化，
    任何一段漏字段都只在最后一段表现为"某个字段莫名其妙没了"）。加字段要两边一起加。

    空值照原样发（不做 omitempty 裁剪）：网关侧用 `omitempty` 决定要不要出现在最终
    帧里，这里提前裁会让"零值"与"没有这个字段"在链路上混为一谈。
    """
    return {
        "type": event.type,
        # content 兜 error：引擎把失败原因放在 `error` 上，而前端只认 content 一条通道。
        # 这是既有约定，改掉会破坏所有错误提示的渲染。
        "content": event.content or event.error,
        "id": event.tool_call_id,
        "name": event.tool_name,
        "arguments": event.tool_arguments,
        "options": event.options,
        "input_tokens": event.input_tokens,
        "output_tokens": event.output_tokens,
        "cached_tokens": event.cached_tokens,
        "model": event.model,
        "budget": event.budget,
        "context": event.context,
        "cache": event.cache,
        # 本轮验证结论（仅 done）：passed / failed / unverified / not-needed。
        # 与 budget/context/cache 同属"引擎决定字段集合"的快照，用对象整体转发。
        "verification": event.verification,
        # 任务清单修订号（仅 todo_updated 非 0）：前端据此**丢弃**乱序到达的旧事件。
        # 漏掉它，前端的 shouldApply 收到 undefined 就退化成"永远接受"，
        # 重连补发 / 多副本接力时面板倒退一格。
        "revision": event.revision,
        # 本步耗时（trace_span 等）：前端的 turn_stats 汇总它显示本轮耗时；
        # 漏掉时 `mergeTurnStats` 的 `durationMs > 0` 守卫直接跳过，耗时恒不显示。
        "duration_ms": event.duration_ms,
        # 宿主 broker 效应（仅 host_effect）：供网关侧证据归因与 agentgoal 判定。
        "effect_kind": event.effect_kind,
        "effect_ok": event.effect_ok,
        "effect_target": event.effect_target,
    }


async def _inject_subagent_reports(task: Any) -> None:
    """把"自上次交互以来结束的后台子 Agent"挂到本轮 task 上（**永不抛**）。

    为什么不能只靠 followup：那条链是"队列 → 网关 → 新一轮"，每一跳都能静默丢
    （速率上限 / 级联保护 / Redis 不可用 / deadline 进 DLQ）。这里改走**查询**：
    终态在 DB（唯一权威），父会话下一轮开始时按游标增量取回 —— 即使 followup 全丢，
    结论也不会消失。详见 `app/subagent/reporting.py`。

    报告的**落点是 `task.report_context`，不是 `task.system_prompt`**。依据
    `app/agent/runtime_types.py::AgentTask.memory_context` 那条原则：`system_prompt`
    （系统提示 + 技能目录）是逐字稳定的前缀，各家 provider 的前缀缓存都靠它命中；
    "自上次交互以来结束的子任务"**每轮都会变**，拼进前缀会让**整段前缀**的缓存一起失效。
    旧实现正是直接 `task.system_prompt = f"{task.system_prompt}\n\n{block}"`，与本仓库
    自己写下的缓存原则直接矛盾。

    `report_context` 由 `runtime._apply_system_prefix`（system 段的**唯一定形点**）作为
    一条**独立的 system 消息**插在稳定前缀之后 —— 与记忆、hook 上下文同款处置；因此
    session cache 分支（生产路径）同样生效，那条分支不经过 `_build_messages`。

    失败绝不影响本轮（报告是增强，不是前提），但必须**可见**（记 warning，不静默降级）。
    """
    try:
        from app.agent.runtime_types import AgentTask
        from app.subagent.reporting import consume_pending_reports, format_reports
        from app.tools.context import to_tenant_int  # 函数内导入，避免与 app.tools 循环导入

        if not isinstance(task, AgentTask):
            # 不是 AgentTask ⇒ 没有可挂的字段。与 `app/hooks/inject.py::collect` 同款处置：
            # **不猜、不抛**（凭空给别的对象加属性会让"注入"变成静默失败）。
            logger.debug(
                "subagent reports: task is %s, not AgentTask; skipped",
                type(task).__name__,
            )
            return

        reports = await consume_pending_reports(
            session_id=getattr(task, "session_id", "") or "",
            # task.tenant_id 已是 int：getattr 默认值取 0 与属性类型一致，
            # 再经 to_tenant_int 收口（缺失/不可解析 → 0），供 smallint 列使用。
            tenant_id=to_tenant_int(getattr(task, "tenant_id", 0)),
            user_id=getattr(task, "user_id", "") or "",
        )
        if not reports:
            return
        block = format_reports(reports)
        if not block:
            # 有条目却渲染出空块 ⇒ 是上游形态变了，不是"没有要报的"。显式说出来。
            logger.warning(
                "subagent reports: %d item(s) rendered to an empty block; skipped",
                len(reports),
            )
            return
        # 用现有值做前缀拼接而非覆盖：将来若有多处产出汇报块，不该互相吞掉
        # （当前只有这一处调用方）。
        current = task.report_context
        task.report_context = f"{current}\n\n{block}" if current else block
        logger.info(
            "subagent reports queued: session=%s count=%d",
            task.session_id, len(reports),
        )
    except Exception as exc:  # noqa: BLE001 - 注入失败不阻断对话
        logger.warning("subagent reports injection failed: %s", str(exc)[:160])


async def agent_submit(
    request: Request,
    gateway: Any = Depends(get_gateway),
) -> Any:
    """Go 网关代理端点 — 完整 ReAct 循环，SSE 输出"""
    import json

    body = await request.json()

    # 网关取消时是"作废这一轮"还是"转后台继续跑"：默认 true（兼容旧调用方 / 直连引擎
    # 的"关窗后继续"语义）。网关的 `/submit` 显式传 false —— 它的取消只来自单轮
    # deadline / 用户停止 / 停机，此时旧 run 必须真正停下并释放 session 租约。
    detach_on_cancel = body.get("detach_on_cancel", True)
    if not isinstance(detach_on_cancel, bool):
        detach_on_cancel = True

    # ── 六大工作台互联互通：注册各工作台工具，使 CHAT 的 LLM 可通过 function-calling 调用 ──
    #
    # 注册清单**只有一处**：`app/tools/__init__.py`。这里原先另有一份（且与 __init__ 的
    # 那份都不完整，两份并集才是全部）—— 结果是"哪些工具存在"取决于从哪个入口进来：
    # web / subagent_list / subagent_rerun 只在对话路径注册过。
    # 保留这一句只为确保对话路径一定触达该模块（import 幂等）。
    import app.tools  # noqa: F401
    from app.agent.runtime import AgentRuntime, AgentTask

    # PLUGINS 工作台: MCP 工具由 app.plugins.pool / app.mcp.registry 动态注册,启动时已加载

    # ── 解析附件文件内容并注入到用户消息中 ──
    raw_content = body.get("content", "")
    resolved_content = await _resolve_attachments(raw_content)
    body["content"] = resolved_content

    # ── 身份：优先信任网关注入的 X-User-ID（S2 安全修复） ──
    # Python 端口仅应经 Go 网关可达；直连时若缺失 header 才回退 body（不信任 body 伪造）
    gw_user = request.headers.get("x-user-id", "")

    task = AgentTask(
        id=f"submit_{int(time.time())}",
        tenant_id=body.get("tenant_id", ""),
        user_id=gw_user or body.get("user_id", ""),
        session_id=body.get("session_id", ""),
        content=body.get("content", ""),
        # M19：网关这一轮的 turn id（用于把 run 与 `turns` 里已计费的回合对应起来）。
        # 直连引擎的调用方可以不带；缺席时 checkpoint 的 `turn_ids` 只保留历史。
        turn_id=str(body.get("turn_id", "") or ""),
        history=body.get("history", []),
        max_turns=max(
            1, min(body.get("max_turns") or settings.max_turns, settings.max_turns)
        ),
        # 工作台上下文（网关透传）：知识库 / Agent / 技能 / 工作流
        workbench_context=body.get("context") or {},
        # 媒体库附件（网关透传）：由 runtime 变成模型可见内容（见 AgentTask.attachments）
        attachments=body.get("attachments") or [],
    )

    # ── 工作台上下文：Agent 覆盖 system_prompt / max_turns / model ──
    # 用户在对话里显式选了 Agent，就以它的设定为准（prompt_engine 会把
    # task.system_prompt 当 base，再把工具/技能/RAG 段落追加在后面）。
    workbench_context = body.get("context") or {}
    agent_conf = workbench_context.get("agent") if isinstance(workbench_context.get("agent"), dict) else None
    if agent_conf:
        if agent_conf.get("system_prompt"):
            task.system_prompt = str(agent_conf["system_prompt"])
        max_turns_override = agent_conf.get("max_turns")
        if isinstance(max_turns_override, (int, float)) and max_turns_override > 0:
            task.max_turns = max(1, min(int(max_turns_override), settings.max_turns))
        # Agent 自带的工具集。runtime 见 task.tools 非空就只放这些工具
        # （runtime.py 的 _convert_tools 替换核心工具集），所以这一步让
        # "带 Agent 进对话"不再只带人格、不带能力。
        agent_tools = agent_conf.get("tools")
        if isinstance(agent_tools, list):
            task.tools = [t for t in agent_tools if isinstance(t, dict)]
        # 多选的其余 Agent → 可委派专家：写进 system prompt，让模型知道能请教谁
        # （具体怎么用见 app/tools/subagent.py 的 expert 参数）。这里只做描述，
        # 真正的授权在 subagent 工具里按清单名字校验。
        experts = agent_conf.get("experts")
        if isinstance(experts, list):
            roster = [
                f"- {item.get('name')}：{item.get('description') or '（无描述）'}"
                for item in experts
                if isinstance(item, dict) and item.get("name")
            ]
            if roster:
                task.system_prompt = (
                    f"{task.system_prompt}\n\n## 可委派的专家\n"
                    "需要时用 subagent 工具并指定 expert 参数向下列专家请教：\n"
                    + "\n".join(roster)
                )

    # ── 深度推理模式：设置 system_prompt 要求输出思考过程 ──
    llm_config = body.get("llm_config", {}) or {}
    if agent_conf and agent_conf.get("model"):
        llm_config["model"] = str(agent_conf["model"])
    # Agent 的采样参数**只在该字段真的配了时**才覆盖：网关只在非空时下发
    # （见 internal/api/agent_context.go 的 agentContextPayload），这里再守一次，
    # 直连引擎的调用方也不会把 0/None 当成"改成 0"。
    if agent_conf:
        agent_temperature = agent_conf.get("temperature")
        if isinstance(agent_temperature, (int, float)) and agent_temperature > 0:
            llm_config["temperature"] = float(agent_temperature)
    if llm_config.get("deep_reasoning"):
        reasoning_note = (
            "First output your reasoning process inside "
            "[thinking]...[/thinking] tags, then output your final concise answer.\n"
            "Example: [thinking]I need to analyze...[/thinking]The answer is..."
        )
        # Agent 已定义角色时追加而非覆盖，避免把用户 Agent 的提示词冲掉
        task.system_prompt = (
            f"{task.system_prompt}\n\n{reasoning_note}"
            if task.system_prompt
            else f"You are Chiron. {reasoning_note}"
        )
        # 深度模式需要更大的输出 token 预算以容纳思考过程
        if "max_tokens" not in llm_config:
            llm_config["max_tokens"] = 8192
        task.llm_config = llm_config
    else:
        if not task.system_prompt:
            task.system_prompt = (
                "You are Chiron. Reply briefly in Chinese. "
                "When the user says 'this code' / '这段代码' / '上面的代码', they mean "
                "the code you generated in previous turns of this conversation — use it "
                "directly, don't ask them to re-paste it. "
                "You can save files with the write_file tool. "
                "When the user says '媒体库' / 'media library', they mean the "
                "media directory inside your sandbox workspace (create it with "
                "mkdir if needed); you only have access to your own sandbox "
                "workspace — never use absolute paths or try to access "
                "directories outside it (they are blocked). "
                "Code or text files can be saved there too — just save the file, "
                "don't refuse because it isn't an image/video/audio."
            )
        task.llm_config = llm_config

    # ── 子 Agent 主动汇报：把"自上次交互以来结束的后台子任务"注入本轮上下文 ──
    #
    # 为什么不能只靠 followup：那条链是"队列 → 网关 → 新一轮"，每一跳都能静默丢
    # （速率上限 / 级联保护 / Redis 不可用 / deadline 进 DLQ）。这里改走**查询**：
    # 终态在 DB（唯一权威），父会话下一轮开始时按游标增量取回 —— 即使 followup 全丢，
    # 结论也不会消失。详见 app/subagent/reporting.py。
    #
    # 注入失败绝不影响本轮（报告是增强，不是前提）；但必须可见（记 warning）。
    await _inject_subagent_reports(task)

    # ── 运行模式（常规/编码）：前端下拉 → body.mode 或 llm_config.mode ──
    # runtime 内 get_mode_config 兜底未知值回退 NORMAL
    mode = body.get("mode") or llm_config.get("mode")
    if mode:
        task.llm_config = {**task.llm_config, "mode": mode}

    # 注入记忆服务（L2 档案卡 + L3 摘要），不可用时 None（行为不变）
    from app.memory.service import get_service as get_memory_service

    runtime = AgentRuntime(
        gateway=gateway,
        session_store=_session_cache,
        memory=get_memory_service(),
    )
    session_id = task.session_id
    run_lease = None
    run_generation = 1
    if session_id:
        import uuid

        from app.run_registry import RunLease

        run_token = uuid.uuid4().hex
        _previous = _ACTIVE_RUNTIMES.get(session_id)
        if _previous and _previous[2] != run_token:
            # 正常不该出现：claim_new 的会话级唯一索引已挡住第二个 run。
            # 真出现了说明互斥某层失效 —— 必须留日志，否则审批会被悄悄改道。
            logger.warning(
                "replacing active runtime for session %s (previous token %s, new %s)",
                session_id, _previous[2][:8], run_token[:8],
            )
        _ACTIVE_RUNTIMES[session_id] = (runtime, task.user_id, run_token)
        # 崩溃取证：报告要能回答"崩的时候谁在跑"。session 与 run token 前 8 位够定位，
        # 不落 user_id（报告可能被用户原样贴进反馈渠道）。
        crash_forensics.set_active_run(session_id, run_token)
        crash_forensics.record_event("run-start", session=session_id)
        # C1 批 3+：token 交给 task —— 落盘进 checkpoint 后，接管 CAS 才能判定
        # "要接管的正是这个 run"（而不是一个已经换了主的 run）。
        task.run_token = run_token
        # run 归属映射（Redis）：网关据此把该 session 的请求路由到本实例，
        # 审批端点据此校验归属与 run_token。实例故障后映射随 TTL(300s) 过期，
        # 用户重试即在新实例重建 run（现场状态不迁移，明确中断而非静默错路由）。
        run_lease = RunLease(
            _redis,
            session_id,
            _get_instance_id(),
            run_token,
            owner_uid=task.user_id or "",
            url=settings.engine_advertise_url,
        )

    async def event_generator() -> AsyncIterator[Any]:
        total_in = 0
        total_out = 0
        started = time.monotonic()

        # ── 子 Agent 事件旁路（app/agent/event_sink.py）──
        # 子 Agent 在工具调用内部运行，其进度需"穿透"到这条父 SSE 流：经 contextvar
        # 暴露 EventSink，再把 runtime 事件与旁路事件合并输出。旁路有界+限流，绝不阻塞子 Agent。
        from app.agent.event_sink import EventSink
        from app.tools.context import set_tool_context

        # session_id 注入到每条事件里：前端 SSE 按会话过滤，缺了会被投给所有订阅者（串扰）
        sink = EventSink(session_id=getattr(task, "session_id", "") or "")
        set_tool_context(event_sink=sink)
        merged: asyncio.Queue[Any] = asyncio.Queue(maxsize=1024)

        async def _pump_runtime() -> None:
            try:
                async for ev in runtime.run(task):
                    await merged.put(("runtime", ev))
            finally:
                if str((task.workbench_context or {}).get("workspace_mode") or "none").lower() == "shadow":
                    project = (task.workbench_context or {}).get("project_locator") or {}
                    pid = project.get("id") if isinstance(project, dict) else ""
                    if pid:
                        # release_turn 而不是 mark_turn_inactive：项目影子的占用是
                        # "会话 → 项目"的一把锁，释放必须只清自己的那把（与 claim 成对）。
                        from app.shadow.manager import release_turn

                        release_turn(str(pid), getattr(task, "session_id", "") or "")
                await merged.put(("eof", None))

        def _frame(payload: dict[str, Any]) -> str:
            return f"data: {json.dumps(payload, ensure_ascii=False)}\n\n"

        # 运行期缓存（Redis，TTL 1h）：写入的事件与发给前端的完全一致 —— 既保证
        # "侧边栏回放 == 实时流"，也天然复用了旁路的限流（不产生写放大）。
        runtime_cache = None
        try:
            from app.subagent.runtime_cache import get_runtime_cache

            runtime_cache = await get_runtime_cache()
        except Exception as cache_err:  # noqa: BLE001 - 缓存不可用不影响主流程
            logger.debug("subagent runtime cache unavailable: %s", cache_err)
        cache_tenant = getattr(task, "tenant_id", "") or "default"

        # 运行期缓存（Redis）的写入改由**常驻投递器**负责：它挂在 sink 身上，父 turn 结束后
        # （后台委派的典型场景）仍在投递 —— 否则 `run_in_background=True` 的子 Agent 在父
        # 生成器退出后的所有事件都无处可去，前端面板与 /events 端点永远空白。
        from app.subagent import registry as subagent_registry

        async def _persist_subagent_event(payload: Any) -> None:
            run_id = payload.get("run_id") or ""
            if run_id:
                # 事件即心跳：看门狗据此认定"仍在产出内容的 run"没有卡死
                subagent_registry.touch(run_id)
            if runtime_cache is not None:
                if run_id:
                    # ① Stream：供**历史回放**（Redis 过期后由 DB steps 兜底）
                    await runtime_cache.push_event(run_id=run_id,
                                                   tenant=cache_tenant, payload=payload)
                # ② pub/sub：供**实时**推送 —— 网关订阅后转投 SSE hub。
                #    缺了它，前端只剩"选中某个 run 时 3s 轮询"这一条路。
                #    带上 `event_id`：多实例下**每个**网关实例都会把这条事件追加进共享重放流，
                #    网关侧据此按"逻辑身份"去重（否则断线重连补发会看到 N 份，见
                #    internal/broadcast/hub.go 的 logicalEventID）。
                await runtime_cache.publish_live_event(payload={**payload, "event_id": uuid.uuid4().hex})

        # 无论 Redis 是否可用都注册投递器：心跳不能因为缓存不可用就停
        sink.attach_persistent(_persist_subagent_event)

        async def _sink_frames() -> AsyncIterator[str]:
            """把旁路事件转成 SSE 帧（落缓存已交给上面的常驻投递器，避免双写）。"""
            for sub_event in sink.drain():
                yield _frame(sub_event.to_payload())

        pump: asyncio.Task[Any] | None = None
        context_token = None

        # 客户端断开后**不取消这一轮**：置位后由 finally 把它转成后台任务跑完。
        # 见 except asyncio.CancelledError 分支的说明。
        detached = False

        def _spawn_detached_finisher() -> None:
            """客户端已断开：把这一轮跑完并落库，事件不再有接收方。

            为什么要留一个"空转"的消费者：pump 往 merged(1024) 里写事件，没人读就会
            在队列满时卡住，回合等于被冻结 —— 那不是"后台继续跑"，是"后台挂着"。
            """

            async def _finish() -> None:
                in_tokens = 0
                out_tokens = 0
                try:
                    while True:
                        try:
                            kind, event = merged.get_nowait()
                        except asyncio.QueueEmpty:
                            if pump is None or pump.done():
                                break
                            await asyncio.wait({pump}, timeout=0.1)
                            continue
                        if kind == "eof":
                            break
                        if getattr(event, "input_tokens", 0):
                            in_tokens += event.input_tokens
                        if getattr(event, "output_tokens", 0):
                            out_tokens += event.output_tokens
                except Exception as drain_err:  # noqa: BLE001 - 后台收尾失败不能外抛
                    logger.debug("detached turn drain failed: %s", drain_err)
                finally:
                    if session_id:
                        try:
                            from app.event_bus import emit_agent_complete

                            await emit_agent_complete(
                                session_id, task.user_id or "", task.tenant_id or 0,
                                tokens_used=in_tokens + out_tokens,
                                duration_ms=int((time.monotonic() - started) * 1000),
                            )
                        except Exception as wh_err:  # noqa: BLE001
                            logger.debug("agent webhook emit failed: %s", wh_err)
                    # 归属映射与注册表**等回合真正跑完**才清：断开期间用户可能重连并审批，
                    # 那两个结构正是审批端点定位 runtime 的依据。
                    if run_lease is not None:
                        try:
                            await run_lease.stop()
                        except Exception as lease_err:  # noqa: BLE001
                            logger.debug("run lease stop failed: %s", lease_err)
                    if session_id:
                        _drop_active_runtime(session_id, run_token)
                        crash_forensics.clear_active_run(session_id)
                        from app.run_registry import clear_active_token

                        clear_active_token(session_id, run_token)

            bg = asyncio.create_task(_finish())
            _BACKGROUND_TURNS.add(bg)
            bg.add_done_callback(_BACKGROUND_TURNS.discard)

        try:
            if run_lease is not None:
                if not await run_lease.start():
                    raise RuntimeError("run ownership replaced before start")
                from app.agent import checkpoint as checkpoint_mod

                _claimed = await checkpoint_mod.claim_new(
                    tenant_id=task.tenant_id or 0, session_id=session_id,
                    run_token=run_token, generation=run_generation,
                )
                if not _claimed:
                    # 会话级唯一索引是 Redis run 租约之外的第二层互斥。旧实现丢弃
                    # 返回值，一旦租约键缺失/过期，同会话两个 run 会并行写历史、
                    # 重复执行工具、互相覆盖审批归属。
                    #
                    # 但"一律 fail-closed"会造出一个**永久死锁**：`claim_new` 的冲突
                    # 分支只放行"同一个 run 幂等重入"（run_token + generation 双匹配），
                    # 而每个新 run 都是新 uuid + generation=1。于是上一轮进程被杀
                    # （桌面版直接关窗口就是这条路）留下的 `running` 行会永久占住
                    # `ux_agent_runs_session_active` —— 该会话从此再也提交不了新 run，
                    # 用户只看到这句"another run is active"，重试多少次都一样。
                    #
                    # 所以先分辨撞上的是活人还是尸体：该 token 在本进程已不再活跃
                    # ⇒ 旧主已死。Redis 更早的一步同样已经排除活主 ——
                    # `run_lease.start()` 刚刚拿到了归属键（`_CLAIM_LUA` 只在键不存在、
                    # 或 token+generation 相同时才成功），正是 reconciler
                    # `_lock_is_held()` 判定的反面。此时**接管**该行并保留快照，
                    # 让本轮接着续跑，而不是让用户对着一个不会自愈的 409 干等。
                    from app import run_registry as _run_registry

                    _existing = await checkpoint_mod.active_row(
                        tenant_id=task.tenant_id or 0, session_id=session_id
                    )
                    if _existing and not _run_registry.is_active_token(
                        session_id, _existing["run_token"]
                    ):
                        _claimed = await checkpoint_mod.adopt(
                            tenant_id=task.tenant_id or 0,
                            session_id=session_id,
                            expected_run_token=_existing["run_token"],
                            expected_generation=_existing["generation"],
                            new_run_token=run_token,
                            new_generation=run_generation,
                        )
                        if _claimed:
                            logger.warning(
                                "adopted stale run row for session %s "
                                "(status=%s, previous token %s) — 上一轮没有画句号",
                                session_id,
                                _existing["status"],
                                _existing["run_token"][:8],
                            )
                if not _claimed:
                    raise RuntimeError(
                        "another run is active for this session (or the run store is unavailable)"
                    )
                context_token = activate_run_fence(run_lease.fence)
            assert pump is None
            pump = asyncio.create_task(_pump_runtime())
            terminal_seen = False  # G1：本条流是否已发终态
            while True:
                # 1) 先冲刷子 Agent 旁路（保证进度实时性）
                async for frame in _sink_frames():
                    yield frame
                # 2) 取下一个来源事件；两处都空则短等，避免忙等
                try:
                    kind, event = merged.get_nowait()
                except asyncio.QueueEmpty:
                    await asyncio.wait({pump}, timeout=0.1)
                    async for frame in _sink_frames():
                        yield frame
                    try:
                        kind, event = merged.get_nowait()
                    except asyncio.QueueEmpty:
                        continue
                if kind == "eof":
                    break
                if event.input_tokens:
                    total_in += event.input_tokens
                if event.output_tokens:
                    total_out += event.output_tokens
                if getattr(event, "type", "") in ("done", "error", "cancelled"):
                    terminal_seen = True
                yield _frame(_event_payload(event))
            # 收尾：把旁路中剩余的预览与唯一终态送出
            # G1：走到这里说明运行时**没有**发出终态（被拦截的分支、未来新增的
            # 早退路径，或异常吞掉了收尾）。补一个终态并告警 —— 否则消费方只能靠
            # 连接关闭判断"结束了"，而这与"断了"无法区分。
            if not terminal_seen:
                logger.warning(
                    "stream ended without a terminal event (session=%s); synthesizing",
                    session_id,
                )
                yield _frame(
                    {
                        "type": "done",
                        "error": "terminal_missing",
                        "content": "",
                        "session_id": session_id,
                    }
                )
            async for frame in _sink_frames():
                yield frame
            # 正常收尾 → Webhook agent.complete（主对话收尾统一出口；失败不影响主流程）
            if session_id:
                try:
                    from app.event_bus import emit_agent_complete

                    await emit_agent_complete(
                        session_id, task.user_id or "", task.tenant_id or 0,
                        tokens_used=total_in + total_out,
                        duration_ms=int((time.monotonic() - started) * 1000),
                    )
                except Exception as wh_err:  # noqa: BLE001
                    logger.debug("agent webhook emit failed: %s", wh_err)
        except asyncio.CancelledError:
            # 客户端断开/网关取消：ASGI 取消流式生成器。
            #
            # **网关明确要求"取消即作废"时（detach_on_cancel=false）必须中止**，不能
            # 转后台续跑。网关的单轮 deadline 就属于这种：旧 run 若继续在后台活着，
            # 它会一直占着 session 的 run 租约，而续跑链下一轮立刻 claim 失败 ——
            # 现场就是 `run ownership replaced before start`。前端断开 SSE **不会**
            # 取消这里（HandleSubmit 跑在 WithoutCancel 的后台链里），所以"关窗后
            # 继续跑"不受影响。
            if not detach_on_cancel:
                logger.info(
                    "Agent submit cancelled by gateway (turn deadline/stop) → aborting turn",
                    extra={"session_id": session_id},
                )
                raise
            detached = True
            logger.info(
                "Agent submit stream cancelled (client disconnected) → turn keeps running in background",
                extra={"session_id": session_id},
            )
            # ⚠️ 这里**不再**连带停掉后台子 Agent。
            #
            # 这条分支分不清两种完全不同的来源：
            #   ① 用户显式点了"停止"（意图：这一轮连同它的子任务都停）；
            #   ② 回合被 300s 硬超时截断 / 浏览器断流（意图**不是**"杀掉后台子任务"）。
            # 此前两者一律连带取消，于是"父回合超时 → 后台子 Agent 被杀 → 它的结论永远
            # 回不到对话"成了常态（`submit turn truncated by deadline; this session's
            # sub-agents were cancelled, so their conclusions will NOT reach the conversation`）。
            #
            # 现在：①由**网关**在显式停止路径上直接广播 `subagent:cancel`（它知道用户意图，
            # 见 internal/api 的 BroadcastSubagentSessionCancel）；②让子 Agent 继续跑完 ——
            # 它们本就跑在独立任务里，终态会落库、结果可由 read_subagent_result 取回。
            active = 0
            if session_id:
                try:
                    from app.subagent import registry as subagent_registry

                    active = len(subagent_registry.list_active(session_id))
                except Exception as exc:  # noqa: BLE001 - 诊断失败不影响取消语义
                    logger.debug("list_active on parent cancel failed: %s", str(exc)[:160])
            if active:
                logger.info(
                    "parent turn ended without explicit stop → %d background subagent run(s) keep "
                    "running; the gateway stops them only on an explicit user stop",
                    active,
                )
            raise
        except Exception as e:
            logger.error("Agent submit error: %s", e)
            yield f"data: {json.dumps({'type': 'error', 'content': str(e)})}\n\n"
            # 异常收尾 → Webhook agent.error
            if session_id:
                try:
                    from app.event_bus import emit_agent_error

                    await emit_agent_error(
                        session_id, task.user_id or "", task.tenant_id or 0,
                        error=str(e),
                        tokens_used=total_in + total_out,
                        duration_ms=int((time.monotonic() - started) * 1000),
                    )
                except Exception as wh_err:  # noqa: BLE001
                    logger.debug("agent webhook emit failed: %s", wh_err)
        finally:
            if detached:
                # 客户端已经走了，但这一轮还要跑完：**不能**取消 pump（那正是中止 agent
                # 循环的动作），改由后台任务消费事件直到回合自然结束。
                # 归属映射与注册表也由它收尾 —— 断开期间用户可能重连并审批。
                _spawn_detached_finisher()
            else:
                if pump is not None:
                    # 停掉 runtime 泵：其余路径（正常结束/异常）都不需要它继续跑
                    pump.cancel()
                    try:
                        await pump
                    except asyncio.CancelledError:
                        pass
                    except Exception as pump_err:  # noqa: BLE001
                        logger.debug("runtime pump cleanup failed: %s", pump_err)
                # 先注销 Redis 归属映射（仅当仍属于本次 run_token），再清进程内注册表。
                #
                # **不能**嵌在 `pump is not None` 里面：`claim_new` / `adopt` 失败时
                # 是在 `pump = asyncio.create_task(...)` **之前**就抛出的，泵从未存在，
                # 而 `run_lease.start()` 已经抢到了 Redis 归属键。旧写法把清理挂在泵
                # 的分支下 ⇒ 归属键残留满 TTL(5min)，用户重试只会撞上
                # "run ownership replaced before start"，又是一次"重试也没用"。
                if run_lease is not None:
                    await run_lease.stop()
                if session_id:
                    _drop_active_runtime(session_id, run_token)
                    crash_forensics.clear_active_run(session_id)
                    from app.run_registry import clear_active_token

                    clear_active_token(session_id, run_token)
            if context_token is not None:
                deactivate_run_fence(context_token)

    # 实例级并发闸：直连提交与自动续跑共享同一计数（队列 worker 另有自己的并发配置）。
    # 超限立即 429 而不是排队：SSE 客户端拿到 200 后才发现被排队，超时语义会更糟。
    from app.run_gate import instance_run_gate

    gate = instance_run_gate()
    if not gate.try_acquire():
        return JSONResponse(
            status_code=429,
            content={
                "code": "engine_busy",
                "detail": "engine concurrency limit reached",
                "limit": gate.limit,
            },
            headers={"Retry-After": "2"},
        )

    async def _guarded_stream() -> AsyncIterator[str]:
        try:
            async for chunk in event_generator():
                yield chunk
        finally:
            gate.release()

    return StreamingResponse(
        _guarded_stream(),
        media_type="text/event-stream",
        headers={"Cache-Control": "no-cache", "X-Accel-Buffering": "no"},
    )


async def agent_approval(
    request: Request,
) -> Any:
    """工具确认端点：解决 agent 循环中等待用户确认的工具调用（S 安全修复；C5 起支持 `edit`）。

    三态：`decision` 为 `approve` / `reject` / `edit`（`edit` 必带 `arguments` —— 编辑后的
    完整参数对象）。`decision` 缺省时由 `approved` 推导，**不破坏已发布前端**。
    `edit` 的安全约束（重跑分级、级别升高不执行、票据重写、双份参数落审计）由
    `runtime._await_approval` 实施；本端点只负责把决策如实投递。

    注意：`app/api/agents.py::submit_agent_approval` 是同路径的另一份实现（后注册，
    因此当前不生效），二者共用 `parse_approval_payload` 以保持语义一致。
    """
    body = await request.json()
    session_id = body.get("session_id", "")
    tool_call_id = body.get("tool_call_id", "")
    # approved 传**原始值**（None = 未提供）：让 parse_approval_payload 能区分
    # "显式 false" 与"没发这个字段"，后者才报错。
    from app.agent.runtime import parse_approval_payload

    decision = parse_approval_payload(
        approved=body.get("approved"),
        decision=body.get("decision", ""),
        arguments=body.get("arguments", ""),
        reason=body.get("reason", ""),
    )
    if isinstance(decision, str):
        return {"ok": False, "error": decision}
    entry = _ACTIVE_RUNTIMES.get(session_id)
    if entry is None:
        # 本地没有该 run：查 Redis 归属，区分「run 在别的实例」与「没有活动 run」。
        # 前者此前只得到含糊的 "no active agent"，前端/运维无法判断该不该重试。
        from app.run_registry import owner_of

        owner = await owner_of(_redis, session_id)
        if owner and owner.get("instance_id"):
            logger.warning(
                "approval rejected: run owned by another instance (session=%s owner=%s self=%s)",
                session_id,
                owner.get("instance_id"),
                _get_instance_id(),
            )
            return {
                "ok": False,
                "error": "run owned by another engine instance",
                "owner_instance_id": owner.get("instance_id"),
            }
        return {"ok": False, "error": "no active agent for this session"}

    # S 安全修复：校验来电者是否为会话 owner，防止他人代批/拒批危险工具。
    # 可信 user_id 由 Go 网关从已验证 JWT claims 写入 body(或 X-User-ID 头)，
    # 直连路径无该身份时不得放行他人。
    runtime, owner_uid, run_token = entry
    caller = request.headers.get("x-user-id", "") or body.get("user_id", "")
    if owner_uid and caller and owner_uid != caller:
        logger.warning(
            "approval rejected: caller %s != owner %s (session=%s)",
            caller,
            owner_uid,
            session_id,
        )
        return {"ok": False, "error": "not session owner"}
    # run token 校验（批次 4）：网关从 Redis 归属映射取出当前 run_token 注入，
    # 防止陈旧 run 的审批命中新 run（session 复用场景）。缺失时不强制
    # （兼容未启用归属映射的网关/直连调用）；带上且不匹配则一律拒绝。
    given_token = body.get("run_token") or request.headers.get("x-run-token", "")
    if given_token and given_token != run_token:
        logger.warning(
            "approval rejected: stale run token (session=%s given=%.8s expected=%.8s)",
            session_id,
            given_token,
            run_token,
        )
        return {"ok": False, "error": "stale run token"}
    resolved = await runtime.submit_approval(tool_call_id, decision, owner_uid)
    return {"ok": resolved, "decision": decision.decision}


async def _authorize_run_input(
    session_id: str, caller: str, given_token: str
) -> str:
    """外部输入注入通道的准入校验（interrupt / steer 共用）。

    返回空串表示放行，否则是回给调用方的拒绝原因。三条一起才成立：会话归属、
    run token（防重放已结束的 run）、以及"本副本或 Redis 里确实有这个活跃 run"。

    顺序是先查本副本：命中时信息最新，省一次 Redis 往返；未命中才查 `run_registry`
    —— run 可能正跑在别的副本上，那里才是唯一知道它存在的地方。
    """
    entry = _ACTIVE_RUNTIMES.get(session_id)
    if entry is not None:
        _, owner_uid, run_token = entry
        if owner_uid and caller and owner_uid != caller:
            logger.warning(
                "run input rejected: caller %s != owner %s (session=%s)",
                caller,
                owner_uid,
                session_id,
            )
            return "not session owner"
        if given_token and given_token != run_token:
            return "stale run token"
        return ""

    from app.run_registry import owner_of

    owner = await owner_of(_redis, session_id)
    if owner is None:
        return "no active agent for this session"
    owner_uid = str(owner.get("owner_uid") or "")
    if owner_uid and caller and owner_uid != caller:
        return "not session owner"
    expected = str(owner.get("run_token") or "")
    if given_token and expected and given_token != expected:
        return "stale run token"
    return ""


async def agent_steer(request: Request) -> Any:
    """把用户的追加指令注入正在跑的 run（**不终止**）。

    interrupt 让 run 停下来，steer 只让下一步多一条约束 —— 但准入校验完全相同，
    都必须证明"你确实是这个会话的所有者，且这条是发给当前这一次 run 的"。少一层，
    别人就能往你的 run 里塞指令，比打断更危险（那是内容注入，不只是成本攻击）。

    没有活跃 run 时**报错而不是入队**：队列里的指令要等下一次 run 才会被消费，
    用户会以为话已经带到了，实际到了另一个上下文里。宁可显式失败。
    """
    body = await request.json()
    session_id = body.get("session_id", "")
    if not session_id:
        return {"ok": False, "error": "session_id is required"}

    caller = request.headers.get("x-user-id", "") or body.get("user_id", "")
    given_token = body.get("run_token") or request.headers.get("x-run-token", "")

    err = await _authorize_run_input(session_id, caller, given_token)
    if err:
        return {"ok": False, "error": err}

    from app.agent.steer import push_steer

    ok, reason = await push_steer(
        session_id,
        str(body.get("text") or ""),
        source=str(body.get("source") or "user"),
        redis=_redis,
    )
    if not ok:
        return {"ok": False, "error": reason}
    logger.info("Steer accepted (session=%s caller=%s delivery=%s)", session_id, caller, reason or "shared")
    # `delivery` 把"只落到本副本"这件事告诉调用方（PRD 9.7 / H37）：Redis 写入没成功时
    # `ok=True` 只代表本副本已入队，跨副本投递**没有得到保证**，不能让界面当成"话已带到"。
    return {"ok": True, "session_id": session_id, "delivery": reason or "shared"}


async def agent_interrupt(
    request: Request,
) -> Any:
    """中断正在跑的 run（**真取消**）—— ACP `session/cancel` 的引擎侧落点。

    **与"客户端停止读 SSE"的区别**：那样引擎仍在跑、仍在烧 token、仍可能写文件。这里置的是一个
    引擎自己会在**轮次边界**检查的信号（`app/agent/interrupt.py`），所以 run 是真的停下来。

    校验与 approval / answer **同一套**：会话归属 + 调用者身份 + run token。三者都是"外部输入
    注入到正在运行的 agent 循环"的通道 —— 少任何一条，别人就能反复打断你的 run（既是骚扰，
    也是成本攻击：一直取消让你永远跑不完）。

    与它们唯一的语义差别：**本副本没有该 run 时也要置信号**（run 可能在其他副本，信号落 Redis
    由那边的循环读到），而 approval 没有本地 run 就只能报错 —— 它必须投递到具体对象。
    """
    body = await request.json()
    session_id = body.get("session_id", "")
    if not session_id:
        return {"ok": False, "error": "session_id is required"}

    caller = request.headers.get("x-user-id", "") or body.get("user_id", "")
    given_token = body.get("run_token") or request.headers.get("x-run-token", "")

    entry = _ACTIVE_RUNTIMES.get(session_id)
    if entry is not None:
        _, owner_uid, run_token = entry
        if owner_uid and caller and owner_uid != caller:
            logger.warning(
                "interrupt rejected: caller %s != owner %s (session=%s)",
                caller,
                owner_uid,
                session_id,
            )
            return {"ok": False, "error": "not session owner"}
        if given_token and given_token != run_token:
            return {"ok": False, "error": "stale run token"}
    else:
        # 本地没有该 run ⇒ 它可能在别的副本。归属信息在 Redis（run_registry）。
        from app.run_registry import owner_of

        owner = await owner_of(_redis, session_id)
        if owner is None:
            return {"ok": False, "error": "no active agent for this session"}
        owner_uid = str(owner.get("owner_uid") or "")
        if owner_uid and caller and owner_uid != caller:
            return {"ok": False, "error": "not session owner"}
        expected = str(owner.get("run_token") or "")
        if given_token and expected and given_token != expected:
            return {"ok": False, "error": "stale run token"}

    from app.agent.interrupt import request_interrupt
    from app.run_registry import owner_of, resolve_run_fence

    redis_ok = await request_interrupt(session_id, redis=_redis)
    if not redis_ok:
        owner = await owner_of(_redis, session_id)
        if owner is not None:
            fence = resolve_run_fence(
                str(owner.get("run_token") or ""), int(owner.get("generation") or 0)
            )
            if fence is not None:
                redis_ok = await request_interrupt(
                    session_id, redis=_redis, run_token=fence.run_token,
                    generation=fence.generation,
                )
    logger.info(
        "Interrupt requested (session=%s caller=%s redis=%s)",
        session_id,
        caller,
        redis_ok,
    )
    return {"ok": True, "session_id": session_id, "redis": redis_ok}


async def agent_answer(
    request: Request,
) -> Any:
    """结构化提问端点：把用户答案回填给等待中的 ask_user 调用。

    校验流程与审批端点完全一致 —— 二者都是「外部输入注入到正在运行的 agent 循环」
    的通道：会话归属、调用者身份、run token 缺一不可。
    """
    body = await request.json()
    session_id = body.get("session_id", "")
    tool_call_id = body.get("tool_call_id", "")
    answer = str(body.get("answer", ""))
    if body.get("declined"):
        # 显式拒绝：是一条**有效答复**（模型能区分"拒绝"与"超时/没看见"），所以不走
        # 下面的空答案校验，而是用哨兵回填、由 `_await_answer` 转成结构化结果。
        from app.agent.runtime import ASK_DECLINED

        answer = ASK_DECLINED
    elif not answer.strip():
        return {"ok": False, "error": "answer is required"}
    entry = _ACTIVE_RUNTIMES.get(session_id)
    if entry is None:
        from app.run_registry import owner_of

        owner = await owner_of(_redis, session_id)
        if owner and owner.get("instance_id"):
            logger.warning(
                "answer rejected: run owned by another instance (session=%s owner=%s self=%s)",
                session_id,
                owner.get("instance_id"),
                _get_instance_id(),
            )
            return {
                "ok": False,
                "error": "run owned by another engine instance",
                "owner_instance_id": owner.get("instance_id"),
            }
        return {"ok": False, "error": "no active agent for this session"}

    runtime, owner_uid, run_token = entry
    caller = request.headers.get("x-user-id", "") or body.get("user_id", "")
    if owner_uid and caller and owner_uid != caller:
        logger.warning(
            "answer rejected: caller %s != owner %s (session=%s)",
            caller,
            owner_uid,
            session_id,
        )
        return {"ok": False, "error": "not session owner"}
    given_token = body.get("run_token") or request.headers.get("x-run-token", "")
    if given_token and given_token != run_token:
        logger.warning(
            "answer rejected: stale run token (session=%s given=%.8s expected=%.8s)",
            session_id,
            given_token,
            run_token,
        )
        return {"ok": False, "error": "stale run token"}
    resolved = await runtime.submit_answer(tool_call_id, answer)
    return {"ok": resolved}


async def _run_retention_cleaner(redis: aioredis.Redis | None = None) -> None:
    """定期清理 task_idempotency 历史记录（A7/C1：长期运行防表膨胀）。

    保留期 TASK_IDEMPOTENCY_RETENTION_DAYS（默认 30 天），
    间隔 RETENTION_INTERVAL_HOURS（默认 6 小时）；清理失败只告警，不影响主链路。

    多副本互斥（P1）：此前每个引擎副本都会各自跑一遍 DELETE，N 个副本就是 N 倍
    扫描与行锁争用。这里用 Redis `SET NX EX` 选出一个执行者 —— 与 Go 侧
    internal/api/retention.go 的 `retention:lock` 同一做法，但**用不同键**：
    两者清理的是不同表，共用一把锁会让其中一个长期被跳过。
    """
    import os as _os

    from app.redis_keys import rkey

    days = int(_os.getenv("TASK_IDEMPOTENCY_RETENTION_DAYS", "30") or 30)
    hours = int(_os.getenv("RETENTION_INTERVAL_HOURS", "6") or 6)
    lock_key = rkey("retention:lock:idempotency")
    lock_ttl = 1800  # 30 分钟：远超一次清理耗时，下次循环（默认 6h）前必然过期
    from app.queue.idempotency import purge_older_than

    logger.info(
        "idempotency retention cleaner started (days=%d, interval=%dh)", days, hours
    )
    while True:
        try:
            await asyncio.sleep(hours * 3600)
            if redis is not None:
                try:
                    got = await redis.set(lock_key, "1", nx=True, ex=lock_ttl)
                except Exception as lock_err:  # noqa: BLE001 - Redis 抖动：跳过本轮
                    logger.warning(
                        "idempotency retention lock failed, skipping: %s", lock_err
                    )
                    continue
                if not got:
                    logger.debug(
                        "idempotency retention skipped: another instance holds the lock"
                    )
                    continue
            removed = await purge_older_than(days)
            if removed:
                logger.info(
                    "task_idempotency retention: removed %d rows (>%dd)", removed, days
                )
        except asyncio.CancelledError:
            logger.info("idempotency retention cleaner stopped")
            return
        except Exception as e:  # noqa: BLE001 - 清理失败不影响主链路
            logger.warning("idempotency retention failed: %s", e)


async def _run_queue_worker(redis: aioredis.Redis, gateway: Any = None) -> None:
    """后台队列消费者。"""
    global _queue_worker_instance
    from app.memory.service import get_service as get_memory_service
    from app.queue.worker import QueueWorker

    # 注意：子 Agent 的看门狗与取消订阅**不在这里**启动。它们由 lifespan 直接启动，
    # 否则"Redis 不可用"会连带导致子 Agent 完全无治理（看门狗本不需要 Redis）。
    # 见 app/main.py 启动序列第 6 步。

    worker = QueueWorker(
        redis=redis,
        concurrency=settings.queue_worker_concurrency,
        gateway=gateway,
        # 同样漏过：`memory_consolidate` / `memory_rollup` 的 handler 一进门就
        # `raise RuntimeError("… 需要 memory_service 支持")`，任务烧完 3 次重试进 DLQ。
        # 这里取启动序列前一步绑定的实例（`set_memory_service`），与 HTTP 侧同源。
        memory_service=get_memory_service(),
        global_concurrency=settings.queue_worker_global_concurrency,
    )
    _queue_worker_instance = worker
    try:
        await worker.start()
    finally:
        # start() 内部会捕获 CancelledError 后正常返回，故不能只在 except 分支清理：
        # 这里兜底执行优雅停止（停 PEL reclaim loop、排空进行中任务）。
        # 关机路径已先调用 stop() 并清空 _queue_worker_instance，因此不会重复排空。
        if _queue_worker_instance is worker:
            _queue_worker_instance = None
            await worker.stop()
        # 停掉看门狗与取消订阅，并注销本实例持有的作业归属（P4-3）。
        # 注意这里必须**就地导入**：该函数（worker 常驻循环）在模块加载后才被调用，
        # 而此前这里引用的是一个从未导入的名字 —— 一旦走到这条 finally 就会 NameError，
        # 也就是说"关机时的收尾"其实一次都没成功执行过。
        from app.subagent import registry as subagent_registry

        await subagent_registry.stop()


def main() -> None:
    """主函数"""
    # 取证必须早于任何可能失败的初始化：uvicorn 起不来、前置校验 sys.exit 都走不到
    # `create_app()`，而那些恰恰是最常见的"无声退出"。
    crash_forensics.install()
    crash_forensics.record_event("engine-main", port=settings.http_port)
    uvicorn.run(
        "app.main:create_app",
        factory=True,
        host=settings.http_host,
        port=settings.http_port,
        log_level="warning",  # 我们用 structlog，不需要 uvicorn 的日志
        access_log=False,
    )


def create_app() -> FastAPI:
    """创建 FastAPI 应用实例（供 uvicorn factory 模式使用）"""
    crash_forensics.install()
    # API 文档默认**关闭**：`/docs` 与 `/openapi.json` 在 `app/middleware/auth.py` 的
    # `PUBLIC_PATHS` 里是**免认证**的 —— 端口一旦被反向代理误暴露，就等于公开整个 API 契约。
    # 本地调试用 `DOCS_ENABLED=true` 打开。
    from app.config import settings as _settings

    docs_enabled = bool(getattr(_settings, "docs_enabled", False))
    app = FastAPI(
        title="Chiron Python AI Engine",
        version="3.0.0",
        lifespan=lifespan,
        docs_url="/docs" if docs_enabled else None,
        redoc_url="/redoc" if docs_enabled else None,
        openapi_url="/openapi.json" if docs_enabled else None,
    )
    _setup_middleware_early(app)
    _setup_routes(app)
    return app


def _setup_middleware_early(app: FastAPI) -> None:
    """注册中间件（在 app 创建时调用，lifespan 中补充 redis 依赖）"""
    from opentelemetry import trace
    from opentelemetry.propagate import extract

    from app.middleware.error_handler import ErrorHandlerMiddleware
    from app.middleware.metrics import MetricsMiddleware
    from app.middleware.privacy_middleware import PrivacyModeMiddleware
    from app.middleware.request_context import RequestContextMiddleware

    # Trace context propagation middleware
    @app.middleware("http")
    async def trace_context_middleware(request: Request, call_next: Any) -> Any:
        """从HTTP头提取trace context"""
        carrier = dict(request.headers)
        ctx = extract(carrier)

        tracer = trace.get_tracer(__name__)
        span = tracer.start_span(
            request.url.path,
            context=ctx,
            kind=trace.SpanKind.SERVER,
        )

        try:
            response = await call_next(request)
            span.set_status(trace.Status(trace.StatusCode.OK))
            return response
        except Exception as e:
            span.set_status(trace.Status(trace.StatusCode.ERROR, str(e)))
            raise
        finally:
            span.end()

    # 执行顺序(FastAPI 后注册先执行): PrivacyMode → RequestContext → Auth → Metrics → ErrorHandler → handler
    app.add_middleware(ErrorHandlerMiddleware)
    app.add_middleware(MetricsMiddleware)

    # ⚠️ 认证中间件必须挂上。此前它只存在于 _setup_middleware()——那是一条**从未被调用**
    # 的旧路径，create_app() 走的是本函数。后果是引擎 HTTP 面**完全没有认证**：
    # 任何能访问 8000 端口的人都能自报 ?user_id=&tenant_id= 冒充任意用户/租户，
    # 而 config.allow_direct_jwt 那层"唯一防线"也因此从未生效。
    #
    # 挂上不会中断正常链路：Go 网关对所有出站请求注入 X-Internal-Token
    # (internal/engine/python_client.go:289)，并剥离客户端伪造的同名头(:786)；
    # 容器探针走 /healthz、/readyz，均在 PUBLIC_PATHS 内。
    from app.config import settings as _settings
    from app.middleware.auth import AuthMiddleware

    app.add_middleware(
        AuthMiddleware,
        internal_token=_settings.internal_token,
        jwt_secret=_settings.jwt_secret,
    )
    app.add_middleware(RequestContextMiddleware)
    # R9：把网关传入的 X-Chiron-Trace-Id 放进 contextvar（供 submit/日志复用）。
    from app.observability.trace_context import TraceHeaderMiddleware

    app.add_middleware(TraceHeaderMiddleware)
    app.add_middleware(PrivacyModeMiddleware)

    # 混沌工程注入（默认关闭，见 settings.chaos_enabled）。
    #
    # 挂在**最后** = FastAPI 里**最先执行**：它要在认证之前就能生效 —— 注入模拟的是
    # 基础设施/整站故障，而不是某个用户的问题；实验的**创建**才需要 chaos:manage 权限
    # （网关把关）。关闭时中间件第一个判断就放行，几乎零开销。
    from app.chaos.injector import ChaosInjectionMiddleware

    app.add_middleware(ChaosInjectionMiddleware)


if __name__ == "__main__":
    # `sys.excepthook` 收不到 `SystemExit`（解释器把它当正常退出），而真机上
    # `sys.exit(非零)` 是最常见的无声退出成因，所以入口自己包一层取证。
    crash_forensics.install()
    crash_forensics.run_guarded(main)
