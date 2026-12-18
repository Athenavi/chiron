# 后续开发计划

> **未完成工作的唯一入口**。已完成项从这里删除（历史见 git）；产品范围与硬边界见
> 仓库根 [README](../README.md)，部署/运维见 [ops-runbook.md](ops-runbook.md)。
>
> 状态：`待开始` · `进行中` · `待环境` · `待决策`。P0 按“无外部环境也能推进”排序。
>
> 路线图讨论在 GitHub Discussions 的「想法」分类；本文件只记录**已收敛**的开发项，
> 不代替社区提案。想改方向请先开 Discussion/Issue，收敛后再落到这里。

## P0：下一版必须完成

### 开发（无需额外主机）

| ID   | 状态  | 任务                                                                                                                                                                                                                                                                                                                                                                                                                           | 验收判据                                                                                                                                                                                         | 主要区域 / 依赖                                                                                                                                    |
|------|-----|------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------|
| BC-1 | 进行中 | 浏览器 / 桌面控制真实链路收口：组件安装状态展示与系统 Chrome/Edge 回退已落地；剩余 `browser_*` 与 cua-driver MCP 工具（经 `use_capability`）在真实 Agent 回合中的 E2E                                                                                                                                                                                                                                                                                                      | 真实回合能完成 navigate/read/click/type/screenshot；Windows 上 cua-driver 工具能观察窗口并完成一次点击/输入；按 `tenant:user` 隔离 context；offline / `credential=isolated` 下被明确拒绝；100%/125%/150% DPI 与多显示器有记录             | `python-engine/app/tools/browser.py`、`python-engine/app/plugins/builtin.py`（cua-driver MCP 插件）、组件安装器、桌面端 E2E                                 |
| PK-1 | 进行中 | 桌面打包产物的存在性验收：prepare 脚本（`prepare_browsers` / `prepare_xerj` / `prepare_ripgrep` / `prepare_cuadriver`）已补单测；`verify-after-build` 产物断言项 `g` 已探 `resources/xerj/<platform>/xerj`、`resources/ripgrep/<platform>/rg`、`resources/cua-driver/<platform>/cua-driver`（含 uia 配套）与 `resources/playwright-browsers/<platform>/chromium-*`，排在 `/ready` 之前，缺件给 FAIL + 原因。剩余：打包后用 `--resources <安装目录>/resources` 实跑一遍；CI 修复尚未在真实 runner 上验证 | 四个 prepare 脚本各有单测（源缺失、已存在跳过、平台键错误三条路径）；`verify-after-build` 增加一项，从 `resources/` 断言 xerj、ripgrep、cua-driver（含 uia）与 `playwright-browsers/<platform>/chromium-*` 存在且可执行；缺产物时报告给出明确原因而不是只报引擎不可用 | `desktop-local/scripts/prepare_{xerj,browsers,ripgrep,cuadriver}.py`、`frontend-vue/electron-builder.yml`、`scripts/verify_after_build_lib.py` |

### 评测与实验（E3：可插拔核心循环对照）

| ID | 状态  | 任务                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               | 验收判据                                                                                                                                                                                                                                                                                      | 主要区域 / 依赖                                                                                                                                             |
|----|-----|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------------------------|
| E3 | 进行中 | 评测/实验层的可插拔核心循环对照：`chiron-loop`（Chiron 内置薄循环）与 `deepagents` 在同一 49 工具层、同 `SYSTEM_PROMPT`、同输入栅栏、同模型/温度/轮数下跑同一批固件；升级细粒度可观测指标（token 拆分/缓存、TTFT、LLM/工具耗时、错误/截断/空响应、上下文峰值、分位数/方差、稳定性计数）、公平性元数据核对（含任务集合对齐）、逐任务/分类对照与可重复生成的 Markdown 摘要（`evals.summarize`）。v5 full × `repeat=2` 已完成（两侧各 31 条、49 工具逐名一致、`fairness.aligned=true`；chiron-loop `avg@k 93.55%` vs deepagents `96.77%`），失败归因已回填 README。新增观测/循环改进（v5 之后）：`tool_error_samples` 与 `llm_request_meta`/`config.llm_request`、chiron-loop 同轮并发工具执行、连续相同工具错误纠错提示与 `tool_error_limit` 熔断（`max_repeated_tool_errors=4`）、两侧固定 `x-opencode-session=chiron-eval` 并纳入 `FAIRNESS_KEYS`、`read_file` 例外经上游源码核实为不可移除约束并显式记录；待 v6 全量复跑与 SDK 版本对齐后复核。延迟定位完成：本地 mock 证明 GatewayRouter/Provider 与 ChatOpenAI 本地开销均 <2ms（请求体一致，仅 UA 等头不同），UA 隔离无稳定效应；持久化配对 8/10 轮显示 Chiron 网关中位略高于 deepagents（+0.26~0.58s）但裸 httpx 也出现 3–8s 长尾尖峰，主因是 OpenCode 网关 TTFT 抖动 + chiron-loop 步数更多，不是循环/网关本地缺陷；主环境已对齐 requirements（openai 3.60.0/httpx 0.29.0）并重跑配对 8 轮：Chiron 网关 total median 2175.5ms vs deepagents 2228.5ms（配对中位 -301ms，5/8 快），此前略慢差异消失；CI 口径全量 pytest（APP_SECRET/JWT_SECRET、排除 live/integration/network）在长路径与 P0/P1 修复后 5883 passed / 1 skipped（0 failed）。待 v6 全量复跑验证并发/熔断与步数改善。v6 full × repeat=2 已完成（2026-12-18，主环境 openai 3.60.0/httpx 0.29.0）：两侧 pass@k 100%，avg@k chiron-loop 91.94% vs deepagents 98.39%；chiron-loop wall 29,002ms vs 30,214ms、llm_call p50/p95/trimmed_mean 均略优于 deepagents；chiron-loop avg_steps 5.94（v5 5.98）未改善，失败尝试 max_turns 5 次且未触发 tool_error_limit；步数差距主要来自 long_task 的 write_file/read_file 重复错误循环，后续针对性优化。v6 后修复：fs_guard 删除后可重建 + 评测任务间清理；chiron_loop 类别级错误提示；guardrail 断言改为无敏感泄露（fixture 指纹变更）；Windows git checkpoint 启用 core.longpaths（6 个长路径测试通过）；deepagents venv 对齐 openai 3.60（配对 8 轮中位持平）；定向 6 条受影响任务 pass 6/6；待 v7 全量复跑验证。 | 两侧 `compare.fairness.aligned=true`（49 工具逐名一致、模型/温度/轮数/提示词/栅栏一致、`x_opencode_session` 一致、`task_set_aligned=true`）；`compare.json` 含 `efficiency_diff`/`stability_diff`/`tasks`（含 `tool_error_samples`/`llm_request_meta`）；`evals.summarize` 产出摘要与启发式归因；并发/熔断/session 单测、相关 pytest 与文档/注释守卫通过 | `python-engine/evals/adapters/chiron_loop.py`、`deepagents_agent.py`、`evals/report.py`、`evals/summarize.py`、`evals/suites/full.json`、`evals/README.md` |

### 验收（实现已落地，需真机/真实链路）

这三项的代码都已经在仓库里，卡的是打包后的真机走查；不要与 BC-1 / PK-1 争排期。

| ID | 状态 | 任务 | 验收判据 | 依赖 |
|---|---|---|---|---|
| UI-1 | 待环境 | ZCode 皮肤真机视觉验收：48px 顶栏、264px 侧栏、6px 面板、无边框 Composer、zcode-light/dark、100%/125%/150% DPI | 打包后的 Electron 在 1204×804 下逐项截图比对；≤1024px 抽屉模式不遮住主操作；记录偏差与修复项 | 桌面端；无后端也可看壳层 |
| BG-1 | 待环境 | 后台任务链路 E2E：真实 worker 消费队列 + 网关 SSE 中继 + 浏览器四态可见 | 运行中/完成/失败/取消四态可见；跨刷新列表仍在；跨会话不能读取或终止；输出预览与完整输出一致。数据层已用真实 Redis 验证 | Redis + 引擎 + 网关 + 前端 |
| N8-1 | 待环境 | 桌面端凭据 push/PR 端到端走查：HTTPS Token / Basic / SSH 三种凭据的保存、push、compare/PR、失败提示 | 打包后的桌面端按清单逐项通过；UI 与日志不出现密钥明文；结果记录在发布说明 | 桌面端 + N8 现有端点 |

## P1：体验与兼容性补全（无需额外主机）

| ID | 状态 | 任务 | 验收判据 | 依赖 |
|---|---|---|---|---|
| ZP-2 | 待开始 | 资源市场插件条目：新增 `plugin` kind（或 bundle 安装器），把技能/命令/MCP/UI 作为一个插件安装、启停、卸载；userConfig 表单 | 安装/卸载幂等；blocked 包拒绝安装并显示原因；启停即时生效；前端市场/插件页有测试 | `internal/market/`、`internal/api/plugin_handler.go`、`PluginsView.vue` |
| UI-4 | 待环境 | ZCode 其余页面视觉收口：Home / Login / Settings / Admin 的 48px 页头、卡片圆角、空状态与列表行高。**代码侧已收口**：三处页头（admin / settings / login 标题字重）、Home 的 `.command-bar` 与 `.panel` 圆角收进 `--sig-radius-card`。空状态与列表行高经核查**无硬编码缺口** —— `EmptyState.vue` 全走 token，`AdminTable.vue` 是 antd `Table size="middle"` 薄封装，没有可收口的裸高度 | 打包后逐项截图比对；与聊天页同一套 token 和密度；不引入新的硬编码色/字号 | 桌面端；无后端也可看 |
| EG-1 | 进行中 | `network=offline` 的**协作式**出口代理（#1 P1）。**已落地第一步**：`sandboxed_env()` 把生效的出网策略写进子进程环境（`isolation_network_policy`），三层取值（工具上下文 → 继承的进程值 → `default`），策略读取抛异常时 fail-closed 写 `offline`；`_PROXY_ENV_KEYS` 显式剔除宿主代理变量，不继承上游。**剩余**：新增 `python-engine/app/tools/egress/proxy.py`，`asyncio` 起 loopback HTTP 代理（`CONNECT` + 绝对 URL），监听 `127.0.0.1:0`；allow/deny 模式列表（支持 `*.example.com`，deny 优先）；每次 `shell_exec` 生成随机 token，代理只接受带该 token 的请求，无 token 一律拒；拒绝回执 `X-Proxy-Error: blocked-by-allowlist`；目标地址复用 `app/tools/ssrf.py` 的 `_is_blocked`，拒绝 loopback/链路本地/元数据地址；`sandboxed_env()` 在已成型的策略下发之上再注入带 token 的 `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` 与 `NO_PROXY=localhost,127.0.0.1` | 守规矩的客户端（pip/npm/curl/git/httpx）在 offline 下走代理、越界主机被拒；无 token 请求被拒；代理自身不可被当作 SSRF 跳板；`network=default` 行为一个字节不变；界面与文档**不得**称其“已隔离”，只能说协作式（直接 `socket.connect()` 绕得过去） | 无外部主机；逐条询问交互（参考实现的 `Ask`）默认不做，只做静态列表 |
| EXT-1 | 待开始 | 进程外扩展运行时（#9 P2）：开工前须先有结论回答三问 —— 进程外扩展如何贡献 `tool`（IPC 协议）、如何拿到 workspace（路径授权）、如何被 host 判定证据（`agentgoal`）。三问没有答案，写出来也是空壳 | 三问各有书面结论并经确认；最小切片（一个 IPC 工具）能端到端跑通，其工具事件能进 `agentgoal` 判定 | EG-1 落地，否则等于给扩展开一条无策略的出口 |

## P2：需要主机/环境

| ID | 任务 | 验收判据 | 依赖 |
|---|---|---|---|
| L26 | 备份/恢复演练 | 空环境恢复后 `team_smoke` 通过；记录 RTO/RPO 与失败点 | Windows 主机、备份介质 |
| L28 | 升级/回滚演练 | 含迁移失败回滚；旧版本可回退且数据可读 | 可重建的测试主机 |
| OPS-2 | retention 扩展到媒体/知识库 blob/日志/审计 | 后台可配置保留期；到期清理有审计与 dry-run | 与现有 GC 口径一致 |
| C1 | 真实集成与压测 | 团队主机跑真实回合；记录并发/延迟/失败率 | 团队主机 |
| C1b | 影子工作区真机 E2E | Git 项目创建影子、diff/apply/discard 与漂移中止均通过；lazy 模式物化后 shell 恢复 | Windows 主机 |
| C2 | 多实例验证 | 两副本下 run 锁、SSE 重放、队列围栏、撤销校验均正确 | 两台实例 + 共享 PG/Redis |
| C3 | 租户删除与观测走查 | 删除租户后无残留数据；关键面板指标齐全 | 团队主机 |
| EG-2 | 强制式出网边界（#1 P2）：在 `container` 档 `--network none` 之上加一条出路 —— 容器只挂内部网络，出口是本机代理（沙箱命名空间到不了宿主 loopback，需 Unix socket 一类通路） | 容器档内 `socket.connect()` 直连外网被拒、经代理的请求按策略放行；本机无 Docker/Kiri 时该档位保持完全断网，**不得降级成 EG-1 冒充强制** | Docker/Kiri |

## P3 / 待决策

| ID      | 任务                      | 说明                                                                                                                                                                                                                                                                                                                                                             |
|---------|-------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| ZP-3    | Office 四件套接入            | `pdf`/`documents`/`presentations`/`spreadsheets` 上游 skill 写 Proprietary、LICENSE 写 Apache-2.0；授权确认后 vendor 内容并接 `ui://` 面板                                                                                                                                                                                                                                      |
| F11     | 共享会话 fork               | 需 token→调用者工作区的复制接口、权限与审计；单独设计，不默认放开                                                                                                                                                                                                                                                                                                                           |
| H51     | 市场侧签名根                  | 桌面自动更新已接入发布者签名：`scripts/sign-update.mjs` 用 `CHIRON_UPDATE_SIGNING_KEY` 为安装包生成 `.sig`，客户端用内嵌公钥 `frontend-vue/electron/update-pubkey.cjs` 验签后才启动安装器；Windows Authenticode 签名在 `WIN_CSC_LINK` 配置后由 `desktop.yml` 接线。剩余：市场侧默认不内置信任根（`MARKET_TRUSTED_KEYS` 为空即 fail-closed），没有随产品分发的发布者公钥与密钥轮换流程；若要市场包默认带可离线验证的发布者身份，需内置信任根                                          |
| H19/H22 | ACP 完整协议 / 构造性只读子 Agent | 待产品决策（当前建议暂缓）                                                                                                                                                                                                                                                                                                                                                  |
| CP-3    | 设备侧 ACL/硬链接协议           | 设备代理目前已回传 mtime/mode；ACL/ADS/硬链接仍需读安全描述符/建链接的协议支持                                                                                                                                                                                                                                                                                                              |
| BG-3    | 定时/周期后台任务（cron 语义）      | 当前 `run_in_background` 只负责立即执行；周期调度需要持久化、时区、错过补偿与并发策略，单独设计后再开工                                                                                                                                                                                                                                                                                                 |
| BG-4    | 作业历史跨重启/长期保留            | 目前结果与索引 24h TTL；若要长期可查，需要落库与 retention 口径，和现有 GC 一起设计                                                                                                                                                                                                                                                                                                          |
| EXT-2   | 内置包 `sha256` 校验口径       | 引擎侧 `load_packages(verify=True)` + `tree_hash` 已就绪，两种情形**处理方式不同**：有内容目录且摘要**不符** ⇒ 写 `load_error`、拒绝加载；有内容目录但**缺摘要** ⇒ 只 `logger.warning`、照常加载 —— 这是 EXT-2 的已决策语义（null 仅告警），因为拒绝会让包从插件列表里消失，UI 连「为什么没启用」都没法展示。当前仅 `pdf`/`documents`/`presentations`/`spreadsheets` 四条为 `sha256: null`，且都是 `license_status: blocked`、无 `path`，本就不加载。需在 Office 四件套解禁、补内容目录时同步补摘要 |

## 明确不做

只补 README 未展开的长期不做项；范围与硬边界以 README 的「范围与非目标」为准。

- H2 Linux 内核级隔离；G25。
- N1 / N3 / N4；N9 跨项目知识库；N11 市场签名治理；N12 项目级策略中心。

## 推进顺序

1. 收 BC-1：把已落地的 `browser_*` 与 cua-driver MCP 工具放进真实 Agent 回合跑 E2E，补 DPI/多显示器记录。
2. 补 PK-1：给两个 prepare 脚本补单测，并在 `verify-after-build` 里断言产物落地 —— 它不需要真机，
   应与 BC-1 并行做完，否则打包问题会被误判成“引擎不可用”。
3. 窗口可用时做 UI-1/UI-4/BG-1/N8-1 四项真机验收（UI-4 的代码侧已收口，只差打包后人眼比对）。
4. P1 按 ZP-2 → EG-1 → EXT-1 推进。
   EG-1 是 `network=offline` 下唯一不依赖外部主机、可独立完成的出网约束，策略下发已落地，
   剩代理本体；EXT-1 依赖它。
5. 有主机后并行做 L26/L28，再排 OPS-2；C1/C1b/C2/C3 按可用性插入，不阻塞 P0。
6. 合入后：从本文件删除对应行；不需要保留“已完成”清单（git 历史即记录）。

## 更新规则

- 新任务只加在本文件，不散落到注释或临时设计稿。
- 设计结论写进代码注释（解释“为什么”）与测试；不保留单独的设计/规划文档。
- 改完跑 `make docs-check`：`check_doc_links` / `check_comment_refs` / `check_doc_line_refs` /
  `check_md_tables` / `check_source_encoding`。注释卫生（`check_comment_hygiene.py --strict`）在 CI 里跑，不进 `make check`，改动涉及注释时请单独跑一次。
