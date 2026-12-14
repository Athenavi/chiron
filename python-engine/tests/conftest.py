"""pytest 收集配置。

历史上这里用 ``collect_ignore`` 隔离过 5 个"无法被收集"的文件；它们现已**全部修复**，
隔离清单因此清空（保留本说明以免后人重复踩坑）：

**一、编码损坏（4 个，已修复）** —— 中文注释在历史上某次 UTF-8/GBK 混转中损坏
（部分字符变成私用区码位、行尾换行与个别引号被吞）。经确认这类乱码**可逆向还原**
（``line.encode('gbk').decode('utf-8')``），据此按原文修复，未改动断言逻辑：

- test_guards.py                      三引号未闭合
- test_sandbox_isolation.py           非法不可打印字符（U+E195）
- test_security_tenant_isolation.py   缩进损坏（注释与代码挤在同一行）
- test_trace_writer.py                同上

**二、引用已移除的符号（1 个，已清理）** —— test_engine.py 曾 import ``AgentSession`` /
``ToolApprovalRequest`` / ``ToolApprovalResponse``；这些符号随旧版引擎重构一并移除
（全仓无定义）。测这些已删除 API 的类整体移除，其余保留。原覆盖能力见
tests/test_runtime.py、tests/test_context.py、tests/test_prompt_engine.py。

> 教训：这 5 个文件合计约 52KB 的测试代码**从未执行**，其中包含 sandbox 逃逸、租户隔离
> 等安全用例。``collect_ignore`` 让其余测试能跑起来，但也掩盖了它们长期失效 ——
> 今后新增隔离项时，请同时写清"何时、按什么条件解除"。

> 附记：``test_memory_profile.py`` 原先也在此列（它 import 的 ``recency_decay`` 当时不存在）。
> 该函数与 ``rerank_score`` 已在 ``app/memory/layers.py`` 补齐，因此它已回到常规收集范围。
"""


# ── 测试客户端默认携带"网关注入的身份头" ──
#
# 引擎的 AuthMiddleware 现在真的挂上了。此前它只存在于 `_setup_middleware()` ——
# 一条**从未被调用**的旧路径，于是引擎 HTTP 面完全没有认证（详见 app/main.py 的说明）。
#
# 任何带 `?user_id=&tenant_id=` 的请求都必须带 `X-Internal-Token`，而真实链路上
# 这个头是 Go 网关自动注入的（internal/engine/python_client.go:289），并且网关会
# 剥离客户端伪造的同名头（:786）。走 ASGITransport 的测试应当模拟网关的这一行为，
# 否则它验证的就不是真实调用方式 —— 这类"测试自造调用姿势"正是认证缺口长期
# 没被发现的原因之一。
#
# 需要覆盖该头的测试（例如断言 401）在请求上显式传 `headers=` 即可。
import importlib.util as _importlib_util
import os as _os

import pytest as _pytest  # noqa: E402 — 紧接上方的 fixture 说明

# ── 可选 SDK 缺失时不要在**收集阶段**整轮中断 ──────────────────────────────
#
# `test_chiron_client_sdk*.py` import 的 `chiron_client` 在本仓的 `clients/python/`
# （**不在** python-engine 的依赖里）。干净检出 / 只装引擎依赖的机器上它不存在，
# 两个文件会在收集阶段抛 ModuleNotFoundError —— pytest 的处置是
# `Interrupted: 2 errors during collection`：**一条用例都不跑**，
# 连"稳定子集"都拿不到（这与"某条用例失败"是完全不同的形态）。
#
# 判据用 `find_spec` 而不是 try/except import：后者会把模块内部的真实 import 错误
# （依赖装了但代码坏了）一起吞掉。包在，就让 pytest 正常收集并在导入时暴露真错；
# 包不在，才排除这两个文件。
if _importlib_util.find_spec("chiron_client") is None:
    collect_ignore_glob = ["test_chiron_client_sdk*.py"]



@_pytest.fixture(autouse=True)
def _inject_gateway_internal_token(monkeypatch):
    """让走 ASGITransport 的请求带上网关注入的 `X-Internal-Token`。

    真实链路上这个头由 Go 网关自动注入（internal/engine/python_client.go:289），
    并会剥离客户端伪造的同名头（:786）。测试模拟它是必要的 —— 否则验证的不是
    真实调用方式，而"测试自造调用姿势"正是认证缺口长期没被发现的原因之一。

    注意这里**只注入 header、不注入 query 身份**：带 `?user_id=&tenant_id=` 的
    请求应由测试自己显式构造（那才是"代表某个用户"的语义），统一注入会把身份
    变成写死的 test-user，反而让依赖真实身份的测试失真。

    取值的来源必须是**引擎自己实际使用的那个 token**（`settings.internal_token`），
    而不是 `os.getenv("INTERNAL_TOKEN")`：pytest 进程的环境里通常没有这个变量
    （`.env` 由 pydantic 读进 settings，不改 `os.environ`），拿 env 只会注入一个
    空头 —— 中间件 fail-close，于是所有走 ASGITransport 的请求都 401。
    这批"测试自己带错 token"造成的红，正是认证中间件长期没被发现的原因之一。
    """
    import httpx

    from app.config import settings

    token = settings.internal_token
    original_init = httpx.AsyncClient.__init__

    def patched(self, *args, **kwargs):
        headers = dict(kwargs.pop("headers", None) or {})
        headers.setdefault("X-Internal-Token", token)
        original_init(self, *args, headers=headers, **kwargs)

    monkeypatch.setattr(httpx.AsyncClient, "__init__", patched)


# 网关路径 = `?user_id=&tenant_id=` 加上 `X-Internal-Token`，两者缺一不可。
# 构造"以某个用户身份经由网关发起"的请求时用这个常量。
GATEWAY_IDENTITY_PARAMS = {"user_id": "test-user", "tenant_id": "test-tenant"}


@_pytest.fixture(autouse=True)
def _isolate_plugin_data_dir(tmp_path, monkeypatch):
    """把 `PLUGIN_DATA_DIR` 指到临时目录。

    `command_allowed` 现在还会读 `{PLUGIN_DATA_DIR}/command_allowlist.json`（后台可编辑
    白名单，与 Go 网关共用同一份文件）。不隔离的话，开发机上真实存在的白名单会让
    "未配置即 fail-closed"的断言随环境飘 —— 本机绿、CI 红，反之亦然。
    """
    monkeypatch.setenv("PLUGIN_DATA_DIR", str(tmp_path / "plugins"))
    yield


@_pytest.fixture(autouse=True)
def _isolate_taskboard_local_store():
    """清空 taskboard 的进程内板子副本。

    它按 `(tenant, session)` 键存活、跨 task 可见（工具跑在独立 task 里），是**进程级**
    状态；不清的话，前一个用例写的 revision 会被后一个用例看到（`load()` 先读它），
    表现为"同一份断言单独跑绿、全量跑红"。
    """
    from app.agent import taskboard

    taskboard.clear_local_boards()
    yield
    taskboard.clear_local_boards()


@_pytest.fixture(autouse=True)
def _reset_tool_context():
    """每个用例前后清空工具上下文（contextvars）。

    `set_tool_context` 写的是 ContextVar，pytest 把所有用例跑在**同一个线程/上下文**里，
    于是它变成进程级全局状态：前一个用例设的 `session_id` / `user_id` 会被后一个看到。
    两个具体后果（都是"单独跑绿、全量或并行跑红"）：
      * `test_tools_context.py::test_defaults_empty` 断言默认全空，被上游残留污染即红；
      * `skill.py::_get_store()` 一旦读到残留的 `user_id`/`tenant_id`，就走身份分支
        构造真实 `SkillStore()`，绕过测试注入的 `skill_mod._store`，表现为 KeyError。
    并行（xdist）下同一 worker 承接的用例顺序不确定，这个泄漏因此更容易撞上。
    """
    from app.tools.context import set_tool_context

    def _clear() -> None:
        # 显式覆盖成空值（而非 reset token）：`set_tool_context` 是 merge 语义，
        # 不覆盖就清不掉已存在的键。
        set_tool_context(session_id="", user_id="", tenant_id="", gateway=None)

    _clear()
    yield
    _clear()


@_pytest.fixture(autouse=True)
async def _integration_pg_pool(request):
    """``integration`` 用例直连 PostgreSQL：按应用启动流程把连接池建起来。

    单元测试集合（``-m "not integration"``）完全不碰库：本 fixture 只对打了
    ``integration`` 标记的用例生效。

    为什么需要它：``app.db.get_pool()`` 拿到的是**显式初始化**的池（``init_pool``），
    应用启动时由 ``main.py`` 的 lifespan 建；pytest 里没有人跑 lifespan，于是所有
    "要真实库"的用例只会以 ``RuntimeError: PostgreSQL pool not initialized`` 变红 ——
    那是"测试环境没接上"，不是"代码坏了"。两者必须能区分，所以这里要么把池接上，
    要么显式 skip 并写清理由。
    """
    if request.node.get_closest_marker("integration") is None:
        yield
        return

    dsn = _os.getenv("POSTGRES_DSN", "").strip()
    if not dsn:
        _pytest.skip("POSTGRES_DSN 未设置：integration 用例需要真实 PostgreSQL")

    from app.db import close_pool, init_pool

    await init_pool(dsn)
    try:
        yield
    finally:
        await close_pool()
        # `app.redis_client.get_redis()` 的实例是**模块级单例**，绑定在创建它的事件
        # 循环上；pytest-asyncio 每个用例一个新 loop，不复位就会在下一个用例里抛
        # "Event loop is closed"。这里连同连接一起收掉，下个用例重新懒建。
        from app import redis_client as _redis_client_mod

        instance = _redis_client_mod._redis_instance
        if instance is not None:
            try:
                await instance.aclose()
            except Exception:  # noqa: BLE001 - 清理失败不该让用例变红
                pass
            _redis_client_mod._redis_instance = None
