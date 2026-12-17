# Chiron

<p align="center"><img src="assets/chiron-logo-detail.svg" width="180" alt="Chiron"></p>

[![CI](https://github.com/Athenavi/chiron/actions/workflows/ci.yml/badge.svg)](https://github.com/Athenavi/chiron/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Go](https://img.shields.io/badge/Go-1.26-00ADD8?logo=go&logoColor=white)
![Python](https://img.shields.io/badge/Python-3.11+-3776AB?logo=python&logoColor=white)
![Vue](https://img.shields.io/badge/Vue-3-4FC08D?logo=vue.js&logoColor=white)
![Electron](https://img.shields.io/badge/Electron-desktop-47848F?logo=electron&logoColor=white)

**Chiron 是一个可私有化部署的 AI Agent 工作台。** 桌面端以 Windows 账户为身份，在本机拉起
完整的「网关 + 引擎 + 数据栈」；同一套后端也可以作为团队服务运行，成员用浏览器访问。

项目仍在快速演进，接口、配置与数据目录可能随版本调整；升级前请阅读 Release 说明并备份。

## 适合谁

- 想在自己的机器上跑一个**可审计、可离线、数据不出本机**的编码/知识工作 Agent。
- 需要**项目级影子工作区**：Agent 的改动先落在影子里，确认后再应用到真实仓库。
- 想研究或扩展 Agent 运行时：工具、子 Agent、技能、MCP 插件、上下文压缩、检查点回滚。
- 愿意参与一个还在早期、需要一起把边界和文档做扎实的项目。

**不适合**：公有 SaaS 多租户、需要 HA 的生产平台、不可信第三方代码执行市场。完整边界见
[范围与非目标](#范围与非目标)。

## 核心能力

- **深度 Agent 循环**：多轮规划与工具调用、运行中追加指令、预算/轮次/时长门禁、断流恢复、
  上下文压缩与压缩后回读。
- **子 Agent 协作**：模型自主委派或用户手动委派；支持并行、独立预算、只读回放、停止/重试。
- **影子工作区**：每个 Git 项目可创建影子；Agent 改动先落影子，支持 diff、应用、丢弃、重建、
  分支漂移检测与同步。网络与凭证策略按项目默认 + 会话覆盖。
- **工作台**：文件树/预览、改动与单文件 diff、提交历史、项目搜索、还原点回滚；Git 暂存/提交/
  丢弃/分支切换，以及受控 push/PR（凭据只传 id）。
- **知识与记忆**：PageIndex 自托管或 Cloud；批量导入、去重、页码深链；结构化记忆、整理与摘要。
- **扩展与协作**：技能、Agent Profile、MCP 插件、资源市场；飞书/Lark/钉钉/QQ/微信机器人。
- **团队与安全**：账号/邀请/角色、会话分享、会话地图、后台运维；Provider 密钥信封加密 +
  可插拔 KMS + 轮换、审计日志、`no_retention` 隐私模式、敏感操作审批。

## 架构

```
Electron（Windows 桌面）
  ├─ Go 网关（唯一业务入口，默认 :8080）
  ├─ Python 引擎（FastAPI，Agent/工具/知识库/记忆，默认 :8000）
  ├─ PageIndex 服务（文档索引与检索，默认 :8100）
  └─ 本地数据栈（embedded PostgreSQL + bundled Redis）

团队模式：浏览器 ──TLS/反代──► Go 网关 ──► Python 引擎 + PostgreSQL + Redis
```

- **Go 网关**：认证、租户隔离、路由、SSE、用量与配额、管理端 API。
- **Python 引擎**：Agent 循环、工具执行、子 Agent、知识库、记忆、队列消费者。
- **Vue 3 + Pinia + Ant Design Vue**：桌面与 Web 共用同一套前端。
- **PostgreSQL** 是权威存储；**Redis** 承担队列、限流、事件扇出与会话运行态。

模块职责、请求路径与“想改某功能该看哪里”见 [架构说明](docs/architecture.md)。

## 快速开始（源码开发）

### 前置条件

| 依赖 | 版本 | 说明 |
|---|---|---|
| Go | 1.26+ | 网关与 CLI |
| Python | 3.14（桌面端固定 3.14.4） | 引擎；建议使用独立 venv。CI 与哈希锁均按 3.14 生成 |
| Node.js + pnpm | Node 22+ / pnpm 10+ | 前端与 Electron |
| PostgreSQL | 16+（建议） | 权威存储；需先建库 |
| Redis | 7+（建议） | 队列、限流、SSE 扇出 |
| Git | 2.40+ | 还原点、影子工作区、Git 工具 |

### 1. 获取代码并准备 Python 环境

```bash
git clone https://github.com/Athenavi/chiron.git
cd chiron

python -m venv .venv
# Windows PowerShell: .\.venv\Scripts\Activate.ps1
# macOS/Linux:        source .venv/bin/activate

pip install -r requirements-migrate.txt   # alembic / psycopg2，迁移步骤需要
```

### 2. 起 PostgreSQL / Redis

**方式 A：本机已安装**——自行创建数据库与用户，然后准备连接串。

**方式 B：用仓库自带的集成测试 compose 只起基础设施**（仅本地开发，不要用于部署）：

```bash
docker compose -f docker-compose.integration.yml up -d postgres redis
# PostgreSQL: postgresql://chiron:chiron@127.0.0.1:15432/chiron
# Redis:      127.0.0.1:16379
```

### 3. 写入配置并迁移

```bash
cp .env.example .env

# 交互式：生成 APP_SECRET、填写 DSN、做连通性自检，并在末尾执行迁移
python scripts/init.py --migrate

# 或非交互：
# python scripts/init.py \
#   --set POSTGRES_DSN=postgresql://chiron:chiron@127.0.0.1:15432/chiron \
#   --set REDIS_ADDR=127.0.0.1:16379 \
#   --migrate

# 也可以单独迁移（注意：alembic 读 DATABASE_DSN，不读 POSTGRES_DSN）：
# DATABASE_DSN="$POSTGRES_DSN" python -m alembic upgrade head
```

### 4. 安装依赖并启动后端

```bash
python run.py setup    # 编译 Go；安装引擎依赖；创建 PageIndex 独立 venv
python run.py start    # 网关 + 引擎 + PageIndex（+ 可选 MCP Broker / Xerj）
```

源码态首次注册的账号自动成为 owner。没有沙箱服务时需在 `.env` 设
`SANDBOX_BACKEND=local`：默认 `service` 且不可用会**拒绝启动**（有意的 fail-closed）。

### 5. 启动前端

```bash
cd frontend-vue
pnpm install
pnpm dev               # http://localhost:5173
```

浏览器直连 Vite 时需要开发登录绕过：`http://localhost:5173/?devAuthBypass=1`
（仅 DEV 构建生效，生产构建会移除）。Electron 壳与打包见
[本地模式契约](docs/desktop-local/contracts.md)。

> 不想手动起服务？Windows 桌面安装包会把网关、引擎、PG、Redis 一起拉起；
> 发行包从 [Releases](https://github.com/Athenavi/chiron/releases) 获取，
> 部署与备份见 [运维手册](docs/ops-runbook.md)。

## 参与贡献

不需要先成为核心开发者。以下贡献同样重要：

- **Bug 报告**：最小复现、版本/提交、预期与实际、已脱敏的日志。
- **文档与翻译**：README、架构图、错误信息；中文 / English / العربية（RTL）。
- **场景测试**：在你的机器、项目、IM 平台上跑真实任务并记录失败模式。
- **技能 / 插件 / MCP**：把可复用的工作流做成技能或插件，附权限声明与示例。
- **UI / UX**：布局、可访问性、窄屏与 RTL；附截图或录屏。
- **代码**：从 [`good first issue`](https://github.com/Athenavi/chiron/labels/good%20first%20issue)
  或 [`help wanted`](https://github.com/Athenavi/chiron/labels/help%20wanted) 开始。

先读：

- [贡献指南](CONTRIBUTING.md)：开发环境、分支/提交/PR、评审与合并规则、成为 Maintainer 的路径。
- [治理规则](GOVERNANCE.md)：角色、lazy consensus、投票、BDFL 与退出条件。
- [行为准则](CODE_OF_CONDUCT.md)：社区互动标准与私密举报方式。
- [安全策略](SECURITY.md)：**不要公开提交漏洞 Issue**，走 GitHub Security Advisories。

讨论入口：GitHub [Discussions](https://github.com/Athenavi/chiron/discussions)
（公告 / 想法 / 问答 / 展示）。不要在多个渠道重复刷同一诉求；一个 Issue 或 Discussion
足够，维护者会同步结论。

## 质量门禁

```bash
make check          # Go build/vet/test + 文档守卫（提交前快检）
make check-all      # 再加 Python(pytest/ruff/mypy) 与前端(build/test)
make smoke          # 与 CI 同口径的冒烟（可加 --fast）
make integration    # 需要 docker：submit→usage→checkpoint→分享→知识库→隔离档
make dep-audit      # govulncheck / pip-audit / pnpm audit（缺工具记 SKIP）
```

前端另有 `pnpm run check:ui`：主题 token、z-index、动效、字号棘轮、i18n、a11y、RTL。
提交前请至少跑 `make check`；改到 Python/前端时跑 `make check-all`。

## 范围与非目标

- 部署：Windows 桌面是唯一承诺形态；同一程序可作团队 Web（浏览器 + 本机反代）；
  容器/WSL/Kiri 真机编排不承诺。
- 单机无副本冗余：宕机即中断，保障靠备份/恢复演练，不做 HA。
- Git 只提供**人触发**的本地写（暂存/提交/丢弃/分支）与受控 push/PR；不提供
  `reset --hard`、rebase、merge、冲突解决或历史改写；无内嵌终端。
- 不做公有 SaaS 多租户、第三方代码的不可信执行市场。
- 发布只校验同一仓库清单的 SHA-512（传输完整性），安装包另带 Ed25519 签名：客户端内嵌公钥
  （`frontend-vue/electron/update-pubkey.cjs`）校验 Release 上的 `<installer>.sig`；
  未配置签名密钥的发布流水线拒绝出包。升级前仍建议自行核对 Release。

## 文档

| 想知道 | 去哪 |
|---|---|
| 模块地图、请求路径、改代码从哪看起 | [架构说明](docs/architecture.md) |
| 开发环境、配置、常用命令、注释/迁移约定 | [CONTRIBUTING.md](CONTRIBUTING.md) |
| 角色、决策、投票、Maintainer 晋升 | [GOVERNANCE.md](GOVERNANCE.md) |
| 社区行为标准与举报 | [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) |
| 漏洞私密披露与支持范围 | [SECURITY.md](SECURITY.md) |
| 接下来的开发任务与验收判据 | [开发计划](docs/plan.md) |
| 本地模式契约（运行模式、preload、数据隔离、组件、推理代理） | [desktop-local/contracts.md](docs/desktop-local/contracts.md) |
| 团队 Web 部署 / 备份恢复 / 升级回滚 / 告警 / 故障处置 | [ops-runbook.md](docs/ops-runbook.md) |
| 第三方组件与许可证 | [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) |

前端主题 token、i18n/RTL 等约定以 `frontend-vue/src/style.css` 的分节注释、
`src/i18n/languages.ts` 与 `pnpm run check:ui` 的守卫为准（不单独维护说明文档）。

## 致谢

设计思想或开源代码参考：

- deepseek-harness:super-agents — <https://www.bilibili.com/opus/1265361021143351318>
- ZCode — <https://github.com/zai-org/ZCode>
- DeepSeek-Reasonix — <https://github.com/esengine/DeepSeek-Reasonix>
- 会话地图 — <https://github.com/liangmianya/dsh-synapse>

## 许可

MIT（见 [LICENSE](LICENSE)）。第三方组件许可清单见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
