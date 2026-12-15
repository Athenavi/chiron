# 贡献指南

感谢你愿意参与 Chiron。这个项目同时包含 Electron 桌面壳、Go 网关、Python Agent 引擎与
本地数据栈；你不需要一次理解全部，按下面的路径从一个小切口进入即可。

参与本项目即表示你同意遵守 [行为准则](CODE_OF_CONDUCT.md)。安全漏洞请**不要**开公开
Issue，按 [SECURITY.md](SECURITY.md) 私密报告。

## 1. 你可以贡献什么

| 类型      | 具体例子                                            | 入口                                                            |
|---------|-------------------------------------------------|---------------------------------------------------------------|
| Bug 报告  | 可复现的崩溃、错误提示、回归；附版本/提交、最小复现、脱敏日志                 | [Issue](https://github.com/Athenavi/chiron/issues/new/choose) |
| 文档      | README、架构图、错误文案、部署/开发说明；中英阿三语                   | 直接 PR，或先开 Issue 讨论结构                                          |
| 翻译      | `frontend-vue/src/locales/` 的 en-US / ar（RTL）文案 | 先读 `pnpm run check:ui` 的 i18n 规则                              |
| 场景测试    | 在你的项目、Windows 版本、IM 平台上跑真实任务并记录失败模式             | Issue / Discussions「展示」                                       |
| 技能 / 插件 | 可复用的工作流、MCP server、技能（含权限声明与示例）                 | `market/`、`python-engine/app/plugins/`                        |
| UI / UX | 布局、可访问性、窄屏、RTL；附截图/录屏与前后对比                      | 先开 Issue 对齐范围                                                 |
| 代码      | 修 bug、补测试、性能、平台适配                               | `good first issue` / `help wanted`                            |
| 社区      | 回答问题、复现别人的 bug、整理 FAQ、主持路线图讨论                   | GitHub Discussions                                            |

**什么样的贡献会被接受**：范围清晰、有测试或可验证证据、不引入未声明的安全/许可风险、
尊重现有架构边界。**不会被接受**：批量格式化/重命名式 PR、夹带无关改动、把真实密钥或
个人路径写进仓库、引入与项目许可证不兼容的代码或资产。

## 2. 开发环境

完整前置依赖与首次启动见根 [README 的快速开始](README.md#快速开始源码开发)。最短路径：

```bash
python -m venv .venv
# Windows: .\.venv\Scripts\Activate.ps1；macOS/Linux: source .venv/bin/activate
pip install -r requirements-migrate.txt
cp .env.example .env
python scripts/init.py --migrate       # 生成 APP_SECRET、配置 DSN、自检并迁移
python run.py setup                    # Go build + 引擎依赖 + PageIndex venv
python run.py start
```

前端：

```bash
cd frontend-vue
pnpm install
pnpm dev          # http://localhost:5173
```

浏览器直连 Vite 时需要 `?devAuthBypass=1`（仅 DEV 构建；撤销用 `?devAuthBypass=0`）。
Electron 壳与打包见 [本地模式契约](docs/desktop-local/contracts.md)。

### 关键配置

| 变量 | 说明 |
|---|---|
| `APP_SECRET` | **必须**：≥32 字符的部署级主密钥；派生 JWT/INTERNAL_TOKEN 并加密后台敏感配置 |
| `POSTGRES_DSN` / `REDIS_ADDR`（引擎用 `REDIS_URL`） | 基础设施连接串 |
| `BIND_HOST` | 网关监听地址；桌面壳默认 `127.0.0.1`，需要局域网/反代时显式设 `0.0.0.0` |
| `SANDBOX_BACKEND` | `service`（默认，独立容器）或 `local`（进程内，仅本机开发） |
| `DEGRADED_MODE` | 默认 `false`：Redis 不可用时拒绝启动；仅本机开发可设 `true` |
| `ALLOW_SCHEMA_DRIFT` | 默认 `false`：迁移版本不一致时拒绝启动 |

`.env.example` 只是模板，**不要提交自己的 `.env`**。

## 3. 找到第一个任务

1. 优先看 [`good first issue`](https://github.com/Athenavi/chiron/labels/good%20first%20issue)：
   边界清晰、不涉及核心架构，维护者会给出文件位置与验收方式。
2. 看 [`help wanted`](https://github.com/Athenavi/chiron/labels/help%20wanted)：
   确实需要外部帮助、维护者短期不会做的方向。
3. 想改新功能：**先开 Issue 说清问题与方案**，得到方向确认后再写代码，避免大 PR 白做。
4. 不确定从哪开始：在 Discussions「问答」里描述你的背景与兴趣，维护者会帮你找切口。

领取 Issue 时在下面留言“我来做”，避免多人重复。超过两周无进展会被礼貌回收。

## 4. 分支、提交与 PR

- 从 `main` 切分支：`fix/<short-desc>`、`feat/<short-desc>`、`docs/<short-desc>`。
- 提交信息用 Conventional Commits：`fix(api): ...`、`feat(workbench): ...`、`docs: ...`。
- **一个 PR 只解决一个问题**；不夹带无关格式化、重命名、依赖升级。
- 新行为要有测试；修 bug 先写能复现的测试。不能跑测试时在 PR 里说明原因与手工验证步骤。
- 改到数据库：必须提供 Alembic 迁移，保证单一 head，并说明旧副本/滚动升级的兼容性。
- 改到配置/默认值：同步 `.env.example`、文档与测试。
- 改到 UI 文案：先写 `frontend-vue/src/locales/zh-CN/`，再补 en-US / ar；不得硬编码中文。
- 改到安全边界（认证、租户隔离、沙箱、凭据、路径、命令执行）：在 PR 描述里单列一节。

PR 描述请使用仓库模板，至少回答：做了什么、为什么、影响面、实际跑过的验证命令。
CI 必须绿；提交前至少跑 `make check`，改到 Python/前端再加 `make check-all`。
命令清单只维护在 [README 的质量门禁](README.md#质量门禁) 一处，本文不重复列出。

## 5. 评审与合并

- **日常技术变更**：lazy consensus。PR 发出后 72 小时内无人反对，且至少 1 名 Reviewer
  批准，Maintainer 可合并。反对必须给出可执行的理由或替代方案。
- **治理层变更**（LICENSE、角色任免、项目拆分、重大破坏性变更）：按
  [GOVERNANCE.md](GOVERNANCE.md) 发起正式投票。
- **破坏性变更**：先在 Issue 中说明迁移路径、兼容窗口与回滚方案；必要时先加弃用警告。
- 评审意见以“可执行”为准：指出文件/行为/期望，不要求作者猜测。
- 争议升级：由 Maintainer 指定第一响应人；当事人回避。

## 6. 成为 Reviewer / Maintainer

路径与投票规则见 [GOVERNANCE.md](GOVERNANCE.md)。简要标准：

- **Reviewer**：在某一模块有持续、高质量的贡献记录（代码/文档/评审均可），由 Maintainer
  提名，现有 Maintainer lazy consensus 通过。职责是审阅该模块 PR、复现 bug、给出边界判断。
- **Maintainer**：持续参与至少 3 个月、熟悉至少一个子系统、能独立评审与发布，由现有
  Maintainer 提名并投票通过。职责包括合并 PR、管理标签、处理安全报告、参与版本发布。
- **非代码贡献同样计入**：长期维护文档、翻译、场景测试、社区答疑都可以作为提名依据。

## 7. 代码与文档约定

### Go

- `gofmt` + `go vet`；错误信息带上下文，不用 `panic` 处理可恢复错误。
- 数据库访问必须参数化；新增查询考虑索引与租户过滤。
- 网关不直接发起任意外部 HTTP；出站走既有受控客户端。

### Python

- `ruff` + `mypy`；异步路径不要放同步阻塞 IO。
- 工具结果进入上下文前必须脱敏 secret；宿主路径保留给本地模型使用。
- 新增工具要在 `tool_policy.py` 声明动作级别（read/write/delete/external）。

### 前端

- `vue-tsc` + `pnpm test` + `pnpm run check:ui`。
- 使用主题 token，不新增硬编码颜色/字号；RTL 使用逻辑属性。
- 组件按现有目录分层：`components/chat`、`components/workbench`、`views/admin` 等。

### 注释

注释解释**为什么**，不复述代码。提交前自查：只写代码看不出的取舍/约束/失败模式；
引用必须能落地（不引已删除文档）；不保留注释掉的代码与无主 TODO。
`make docs-check` 会检查注释里的文档引用与本次改动的注释卫生。

### 数据库迁移

应用启动只做只读 schema 校验，**不自动迁移**：

```bash
pip install -r requirements-migrate.txt
python scripts/init.py --migrate  # 或单独执行（alembic 读 DATABASE_DSN，不读 POSTGRES_DSN）：
# DATABASE_DSN="$POSTGRES_DSN" python -m alembic upgrade head
python -m alembic heads          # 必须只有一个 head（同样需要 DATABASE_DSN）
```

## 8. 安全与隐私

- 不提交真实 token、密码、私钥、`.env`、个人绝对路径、内部服务地址。
- 测试密钥只放在测试 fixture 中，并在 `.gitleaks.toml` 的路径白名单内。
- 发现漏洞按 [SECURITY.md](SECURITY.md) 私密报告；不要在 Issue/PR/日志里粘贴可利用细节。
- 涉及用户数据的改动要说明保留期、删除路径与 `no_retention` 行为。

## 9. 沟通

- GitHub Discussions：公告、想法、问答、展示。
- Issue：可复现 bug、明确的功能请求、文档缺口。
- 不要同时开 Issue + Discussion + 私信催同一件事；维护者会同步结论。
- 响应时间以尽力而为为准；没有 SLA。紧急安全问题走 SECURITY 流程。

再次感谢。你不需要“很懂 Chiron”才能贡献——从一个可复现的 bug、一段文档或一个
`good first issue` 开始就很好。
