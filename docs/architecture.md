# 架构说明

本文回答三个问题：请求怎么走、代码放在哪、想改某个功能应该看哪里。部署细节与本地模式
契约分别见 [运维手册](ops-runbook.md) 与 [desktop-local/contracts.md](desktop-local/contracts.md)；
未完成项见 [开发计划](plan.md)。

## 1. 形态与进程

### 桌面端（唯一承诺的发布形态）

```
Electron 壳（frontend-vue/electron）
  ├─ Go 网关 chiron.exe          唯一业务入口，默认 127.0.0.1:随机端口
  ├─ Python 引擎 python-engine    Agent / 工具 / 知识库 / 记忆，默认 127.0.0.1:8000
  ├─ PageIndex 服务              文档索引与检索，默认 127.0.0.1:8100
  ├─ Xerj（可选）                只读代码检索节点，默认 127.0.0.1:9200
  └─ 本地数据栈                  embedded PostgreSQL + bundled Redis
```

`desktop-local/` 是引导器：拉起 PG/Redis、做迁移前校验、把 DSN/端口/密钥交给网关与引擎。
桌面壳负责窗口、userData、单实例锁、在线升级与本地栈生命周期；业务请求一律经网关。

### 团队 Web

```
浏览器 ──TLS/反代──► Go 网关 ──► Python 引擎
                         ├─ PostgreSQL（权威存储）
                         └─ Redis（队列/限流/SSE 扇出/运行态）
```

网关与引擎都可多副本，但会话亲和、run 锁与 SSE 重放依赖 Redis；当前不承诺 HA 编排。

## 2. 一次对话的请求路径

1. 前端 `ChatView` 组装 `session_id`、`workbench_context`、`llm_config`，调用
   `POST /v1/agent/submit`（或统一执行器入口）。
2. Go 网关做认证、租户校验、限流、回合落库（`turns` / `messages`），然后经
   `internal/engine` 调 Python 引擎；网关是**唯一业务入口**。
3. Python `AgentRuntime.run()` 进入多轮循环：选模型 → 流式 LLM → 收集工具调用 →
   执行工具 → 把结果回灌上下文。事件类型见 `python-engine/app/contract/__init__.py`。
4. 网关把 SSE 事件转发给前端，同时把关键节点落库；刷新/断线后靠 `GET /v1/conversations/{id}`
   与 SSE 重放恢复。
5. 工具执行落在工作区：普通模式是项目目录；影子模式是 `shadows/{project}/worktree`；
   命令类工具经独立的 `sandbox-service/` 或引擎侧 `python-engine/app/isolation` 执行。

## 3. 模块地图

| 路径 | 职责 | 典型改动 |
|---|---|---|
| `cmd/chiron` | 网关进程入口、启动校验、信号收尾 | 启动顺序、配置注入、HTTP server |
| `cmd/chiron-cli` | 本地 CLI（start/stop/status/health） | 运维命令 |
| `cmd/chiron-acp` | ACP 适配入口 | 编辑器/外部协议集成 |
| `internal/api` | 路由、认证中间件、SSE、会话/项目/工作台/管理端 | 新端点、鉴权、错误码 |
| `internal/auth` | JWT、密码哈希、本地 owner、邀请/团队 | 登录、权限、会话 cookie |
| `internal/session` | 会话/消息/回合的 PG 读写与 Redis 缓存 | 历史、标题、分页、租户守卫 |
| `internal/engine` | Go → Python 的客户端与事件模型 | 上游调用、超时、SSE 帧 |
| `internal/db` | PG/Redis 连接池、审计、迁移校验 | 连接参数、健康检查 |
| `internal/storage` | 媒体/对象存储（local/S3） | 上传、下载、保留期 |
| `internal/settings` | 系统设置加密存储、KMS 信封 | 新增配置项 |
| `internal/market` | 资源市场与内置目录 | 新市场条目、安装器 |
| `internal/im` | 飞书/钉钉/QQ/微信机器人适配 | 平台消息、绑定、群聊门控 |
| `internal/agentgoal` | host 证据判定、续跑预算 | 完成判定、停止条件 |
| `python-engine/app/agent` | Agent 循环、模式、压缩、预算、子 Agent、续跑 | 提示词、工具编排、上下文 |
| `python-engine/app/tools` | 工具实现、策略分级、沙箱/终端/LSP/浏览器 | 新工具、权限级别 |
| `python-engine/app/api` | 引擎内部/对外 HTTP 端点 | 新增能力接口 |
| `python-engine/app/gateway` | 多 Provider 路由、缓存、计费口径 | 新 Provider、模型能力 |
| `python-engine/app/knowledge` | 知识库、索引 worker、PageIndex 客户端 | 导入、检索、引用 |
| `python-engine/app/memory` | 记忆条目、摘要、冲突裁决 | 记忆策略 |
| `python-engine/app/plugins` | MCP 插件池、内置插件、沙箱 | 新内置插件 |
| `python-engine/app/shadow` | 影子 worktree、manifest、apply/sync | 隔离与同步 |
| `python-engine/app/isolation` | 本机执行隔离、凭证策略 | 安全边界 |
| `frontend-vue/src/views` | 页面级组件（Chat/Workbench/Market/Settings/Admin） | 页面结构与数据流 |
| `frontend-vue/src/components` | 复用组件（chat/workbench/settings/plugins） | UI 组件 |
| `frontend-vue/src/composables` | 会话流、SSE、项目工作区、交互票据 | 前端状态机 |
| `frontend-vue/src/api` | 网关 API 客户端与类型 | 新端点封装 |
| `frontend-vue/electron` | 主进程、preload、本地栈、更新、IPC | 桌面能力 |
| `desktop-local` | 本地 PG/Redis 引导、组件安装 | 数据栈生命周期 |
| `pageindex-service` | 文档索引服务与 worker | 索引实现 |
| `sandbox-service` | 独立执行沙箱服务 | 命令隔离 |
| `migrations/versions` | Alembic 迁移（单一 head） | schema 变更 |

## 4. 想改 X，从哪看

| 目标 | 起点 |
|---|---|
| 改聊天消息渲染 / 工具卡 | `frontend-vue/src/components/chat/`，历史投影在 `chat-history.ts` |
| 改工作台（文件/改动/时间线） | `frontend-vue/src/components/workbench/`，后端 `internal/api/project_*` |
| 加一个 HTTP 端点 | `internal/api/routes_*.go` + 对应 handler；错误码 `error_codes.go` |
| 改 Agent 行为/提示词 | `python-engine/app/agent/runtime.py`、`modes.py`、`planning_guidance.py` |
| 加一个工具 | `python-engine/app/tools/` + `registry` + `tool_policy.py` 动作级别 |
| 加一个模型 Provider | `python-engine/app/providers/` + `gateway/router.py` |
| 改知识库/索引 | `python-engine/app/knowledge/`、`pageindex-service/` |
| 改记忆 | `python-engine/app/memory/` |
| 加内置插件/MCP | `python-engine/app/plugins/builtin.py`、`internal/api/plugin_handler.go` |
| 改影子工作区 | `python-engine/app/shadow/` |
| 改数据库 | `migrations/versions/`（单一 head，先读 CONTRIBUTING 的迁移约定） |
| 改桌面壳/本地栈 | `frontend-vue/electron/`、`desktop-local/` |
| 改 IM 平台 | `internal/im/<platform>/` |

## 5. 数据与状态

| 存储 | 内容 |
|---|---|
| PostgreSQL | 用户/租户、会话/消息/回合、项目与地图、知识库元数据、记忆、审计、计费、设置 |
| Redis | 队列/Stream、SSE 扇出、限流、运行态、会话缓存、幂等键 |
| 本地文件 | 媒体对象、上传原件、日志、组件、两套 venv、影子 worktree |
| Git 对象库 | 检查点（`refs/chiron/...`）、影子基线、工作台 diff 的对照 |
| 浏览器/Electron | token、草稿、UI 偏好；敏感设置由服务端加密后落 PG |

**权威原则**：PG 是权威存储；Redis 是可重建的运行态。应用启动只做只读 schema 校验，
迁移是发布流程的一次性步骤。

## 6. 安全边界

- **入口唯一**：浏览器/桌面只访问网关；引擎只接受网关内部 token。
- **租户隔离**：查询必须带 tenant/user 过滤；本地 owner 免口令仅对回环来源生效。
- **执行隔离**：`credentials=isolated` 禁用浏览器/代理类工具；`network=offline` 拦截外呼；
  shell/git 走沙箱或本机隔离层。
- **影子工作区**：Agent 默认写影子；apply 前做漂移检测与还原点；密钥路径不应用。
- **凭据**：Provider key 信封加密；Git 凭据只传 id，push runner 在服务端解密。
- **输出栅栏**：secret 脱敏/阻断；宿主路径只做展示脱敏，不作为阻断条件。
- **SSRF/路径**：出站走受控客户端；文件工具经 `safe_join`；设备项目路径经批准根校验。

安全漏洞报告流程见 [SECURITY.md](../SECURITY.md)。

## 7. 测试地图

命令字面量只维护在 [README 的质量门禁](../README.md#质量门禁)；下表说明各层该跑什么、盯什么。

| 层 | 命令 | 重点 |
|---|---|---|
| Go | `go test ./...` | 路由、鉴权、租户、SSE、Git、影子 |
| Python | `cd python-engine && pytest -q` | Agent、工具、护栏、知识库、记忆、影子 |
| 前端 | `cd frontend-vue && pnpm test` | 组件、SSE 分发、历史投影、工作台 |
| 静态 | `make check` / `make check-all` | gofmt/vet、ruff/mypy、vue-tsc、i18n、a11y、文档守卫 |
| 集成 | `make integration` | PG/Redis/网关/引擎/PageIndex/假 LLM 全链路 |
| 桌面 | `make verify-after-build` | 打包后本地栈、端口、健康、登录 |

新增模块时，至少补一个能描述“边界行为”的测试；只测 happy path 的 PR 会在评审中被要求补全。
