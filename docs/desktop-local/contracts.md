# 本地模式契约

这份文档是桌面端与本地后端之间的**事实约定**。代码里用 `contracts.md §N` 引用的地方，指的就是下面编号对应的小节：改这里的约定等于改契约，两侧要同时改。

## 一句话概括

默认（本地）形态是**单机、单用户的本地 agent**：Electron 外壳负责拉起数据栈与后端，Go 网关是**唯一业务入口**，Python 引擎承担对话/知识库/技能等重业务。桌面端也可以切到**远程模式**，只保留界面、把同一套 `/v1` 请求发给自托管/团队服务端（执行链见 §1.1）。

```
Electron 主进程（local）
  ├─ spawn → chiron-launcher（数据栈引导器，无端口）
  │             └─ embedded PostgreSQL + bundled Redis
  ├─ spawn → chiron.exe（Go 网关，唯一业务入口）
  └─ spawn → python-engine（FastAPI，重业务）
```

## §1 运行模式与设备级设置

桌面端有两种运行形态，模式是**设备级设置**，真相在 `config.json`：

| 模式 | 谁在执行业务 | 本机启动的进程 | 数据位置 | 身份 |
|---|---|---|---|---|
| `local` | 本机 | Electron + 引导器（PG/Redis）+ Go 网关 + Python 引擎 | 本机数据目录 | OS 账户，按回环免口令签发会话 |
| `cloud`（远程） | 服务地址那台主机 | **只有 Electron 界面** | 服务端 | 账号密码或 API Key |

`config.json` 是**设备级设置的真相**，位于数据目录根下。渲染进程的 `localStorage` 只是镜像，用于首屏快速读取，不作为判据。

设备级设置包含：运行模式、服务地址、本地数据目录与上次启动时间、界面偏好（语言/主题）、以及老版本迁移状态。

### §1.1 远程模式（`cloud`）的执行逻辑

远程模式的边界只有一句：**桌面壳不再运行业务后端，只把界面发出去**。

```
Electron（file:// 上的 dist/ 界面）
  └─ 所有 /v1 请求 ──► http(s)://<服务地址>
                          └─ Go 网关（唯一业务入口）
                               └─ Python 引擎 + PostgreSQL + Redis
```

1. **建窗分流**：`mode=cloud` 时不探测、不拉起本地后端；地址缺失、刚切过来未确认、或用户显式点「打开连接设置」时进配置页（`setup.html`），否则直接进主界面（`shared.cjs::resolveStartupWindow`）。
2. **请求去向**：渲染层拿 preload 注入的 `apiUrl` 作为 axios `baseURL`，会话、知识库、模型调用、上传文件全部落在远端；本机不启动 PG/Redis/引擎。
3. **身份**：本地模式的"OS 账户免口令会话"只属于回环，远程必须用账号密码或 API Key 登录。桌面页面是 `file://`，跨站拿不到 `SameSite=Lax` cookie，因此登录后的 token 由主进程用 safeStorage 加密持久化，请求走 `Authorization: Bearer`。
4. **本机路径**：`@文件` 引用等**本机绝对路径**按会话项目的 provider 分流：`server` 项目由服务端校验与读取；桌面端在远程模式下选择文件夹创建的是
   `provider=client` 项目，根目录属于当前设备，由设备桥在桌面上校验与读取（见 §1.2）。连到另一台主机时，server
   项目看不到桌面路径，应改用服务端可访问的位置或上传为附件。
5. **切换**：保存服务地址即从本地切到远程（`desktop:set-api-url` → `switchMode('cloud')`），流程是「停本地后端 → 清离开模式的分区存储与 token → 写盘 → 重启」，与切回本地对称。配置页里始终保留「改用本地模式」的出口。
6. **失败边界**：远端不可达时，登录页负责提示并允许改地址；主界面各数据块独立降级，不能因为远端 401/断网把设置页也打挂。远程模式下只对当前 `apiUrl` 补 CORS 响应头（`main.cjs::configureSession`）。
7. **设备桥边界**：远程模式下 `browser_*` 与 `cua-driver_*` 仍必须在用户桌面上执行。引擎经内部令牌保护的
   `POST /v1/device-browser/<projectID>`、`POST /v1/device-cua/<projectID>` 转发到桌面设备桥（`/ws/device-fs`）；端点只接受
   `provider=client` 项目，非 client 项目返回 409，设备不可用返回 502，引擎拒绝执行且**不回落**服务端无头浏览器或本机
   `cua-driver`。服务端禁止直接拉起两者。

### §1.2 Agent 循环、工具与文件在哪执行

同一套后端代码，运行位置由模式决定。**Agent 循环、工具调用、文件读取都不在桌面渲染进程里**：

| 环节                       | 本地模式                                                    | 远程模式                                                                                                         |
|--------------------------|---------------------------------------------------------|--------------------------------------------------------------------------------------------------------------|
| Agent 循环（推理 / 规划 / 工具编排） | 本机 `python-engine` 的 `AgentRuntime.run`                 | 服务地址主机上的 `python-engine`                                                                                     |
| 工具调用（读文件、编辑、执行代码、MCP…）   | 本机工具注册表 + 沙箱；工作根 = 会话项目目录，否则 `<data>/sandbox/workspace` | 服务端工具注册表 + 服务端沙箱；server 项目工作根 = 服务端目录；client 项目按回合镜像到服务端临时目录；浏览器 / cua-driver 设备操作经设备桥回到桌面执行（见 §1.1 第 7 条）   |
| `@路径` 文件引用               | Go 网关在**本机**按会话项目根读取并内联进请求                              | server 项目在服务端读取；client 项目经设备桥（`/ws/device-fs`）回到桌面读取                                                         |
| 附件 / 媒体                  | 上传到本机媒体库（`local/media` 或配置的存储）                          | 上传到服务端媒体库                                                                                                    |
| 桌面客户端                    | 渲染界面 + 拉本地后端                                            | **只渲染界面并转发 `/v1` 请求**；cloud 模式额外维持设备桥，仅执行 client 项目的设备桥操作（文件读写、`browser_*`、`cua-driver_*`），不运行 Agent 循环或通用工具 |

两个直接后果：

1. **项目根目录属于"执行端"还是"设备端"由 provider 决定**。`server` 项目根在服务端校验；`client` 项目的根是**桌面设备上的路径**，以 `ProjectLocator{project_id, provider, device_id, root_key}` 为身份，跨机器不再要求服务端能看到该路径。
2. **client 项目的本地文件经设备桥读写**：浏览/搜索/读取与 git 视图（vcs/changes/init）都回到设备执行；回合内按镜像读写，回写默认关闭（项目级写租约），未授权时本轮修改不保存。非 client 路径上的"本地文件"仍等同于服务端文件。
3. **设备桥只在远程模式启动**：本地模式桌面壳不连接 `/ws/device-fs`（本机引擎 + 本机工具即执行端，项目默认
   `provider=server`）；`provider=client` 始终属于某台桌面设备，设备不可用时 `browser_*` / `cua-driver_*` 明确失败（非
   client 409 / 设备不可用 502），不回落本机。

> 历史注释里「云端模式已废除」的说法只对**旧的 SaaS 云端**成立；连接自托管/团队服务的远程形态仍然受支持，入口就是「运行模式 → 打开连接设置」。

### §1.3 工作台上下文注入（SSE 与统一链路共用）

两条引擎链路（SSE `POST /submit` → `HandleSubmit`、统一链路 `POST /v1/chat/submit` 与
`POST /v1/quick-execute` → `InjectSessionRuntime`）以及 `POST /v1/agents/dispatch`
（`injectDispatchWorkbenchContext`）共用 `internal/api/turn_context.go::buildTurnWorkbenchContext`，
保证字段与降级口径一致。客户端自报的身份与上下文一律不采信：

- **身份**：引擎无鉴权，Go 网关必须用 JWT claims 覆盖透传的 `tenant_id` / `user_id`。
- **项目归属**：`root_path` / `project` / `project_locator` 只按服务端会话归属解析写入；
  客户端自报的同名字段一律覆盖，不满足条件时删除。未归组会话显式清掉 `project` ⇒ 全局范围。
- **server 项目**：服务端路径，经隔离校验后直接下发。
- **client 项目**：按需镜像到服务端临时目录，`root_path` 指向镜像（工具可用），
  `project_locator` 仍保留设备身份。镜像失败必须**明确拒绝本轮**（`503
  project_mirror_unavailable`），不能静默退回沙箱或服务端本地工具执行。
- **人格**：客户端只传 `persona_id`，文案与范围由服务端按租户解析。
- **隔离策略**：`workspace_mode` / `isolation` **每轮必下发**，即使请求没有 `session_id`
  也先注入；否则引擎 `policy_from_context()` 回落默认策略（`network=default` ⇒ 允许联网），
  用户在设置里选的「禁止外网」会被绕过。

## §2 preload 契约

渲染进程**只能**通过 `window.chironDesktop` 访问主进程能力，不暴露 `require`，也不暴露任意 `ipcRenderer` 通道。

暴露面分两类：

- **只读信息**：平台、是否桌面壳、服务地址、运行模式、设备设置快照、当前 OS 账户、设备 id/设备桥状态、挂载依赖状态
- **明确动作**：重启、改服务地址、读写设备 token、选目录、安装挂载依赖（rclone 下载校验 / WinFsp 交由系统 UAC）

每条能力都必须能在 Web 端优雅降级：`window.chironDesktop` 不存在时，判据返回 `false`、动作返回 `false` 或空值，**不允许抛错**把设置页打挂。

新增成员时同步三处：`preload.cjs` 的暴露对象、`src/stores/device.ts` 的可选接口、以及 `main.cjs` 的 `ipcMain.handle`。三者漏一处**不会**在类型检查里报错（接口成员是可选的），只会在运行时静默失效。

## §3 组件

本地组件是**可选能力包**，当前有两个：

| 组件 | 作用 |
|---|---|
| `pageindex` | 文档索引服务，供知识库页面级检索 |
| `langextract` | 结构化抽取 |

组件的安装源**由用户提供**，本仓库不内置任何下载地址。`CHIRON_COMPONENT_BASE_URL` 指向一个本地目录（`<源>/<name>/manifest.json`）或一个 HTTP 基址。**未配置时安装直接失败**并报 `component_source_unconfigured`，绝不静默成功。

安装产物只落在 `<data-dir>/components/<name>/<version>`，全程在 `.tmp` 临时目录完成、校验通过后才迁移过去，失败不留残骸。

**安全口径**：路径穿越（`..`、绝对路径、盘符、符号链接）在解压前逐条目拦下；每个待安装文件都必须有 sha256 校验值。这两条不依赖 `extractall` 的默认行为，因为它的默认行为随 Python 版本变过。

组件的 CLI 入口是引导器的子命令，不是 HTTP 端点 —— 引导器刻意没有端口，加一条 HTTP 面会与"打印一行就绪 JSON、靠 stdin EOF 存活"的生命周期冲突。

### §3.1 环境变量

- `CHIRON_*` —— **契约名**，跨端共享的正式名称
- `CHIRON_LOCAL_*` —— 当前实现使用的具体名
- `CHIRON_DESKTOP_LOCAL` —— 由 Electron `local-stack` 启动本机引擎时注入 `1`，表示引擎与用户桌面同机：允许内置
  `cua-driver` 直连，也允许没有 `client` 项目归属时使用服务端本地 Playwright（`frontend-vue/electron/local-stack.cjs`、
  `python-engine/app/tools/device_context.py::desktop_local_allowed`）；远程模式与服务端不设置，缺失或非真值时
  fail-closed，`cua-driver` 只走 `/v1/device-cua/<projectID>` 设备桥，非 `client` 项目的 `browser_*` 直接拒绝
  （`BrowserUnavailableError`），不回落服务端无头浏览器

共享常量集中在 `frontend-vue/electron/shared.cjs`，两侧都从那里读，读不到才用同一个兜底字面量。这样把常量搬家时两边同时生效，不会单边漂移。

## §4 本地身份

本地模式**没有注册、没有登录页**。身份来自 OS 账户：

> 一个 Windows 用户 = 一个应用用户。

会话由网关按请求来源**免口令签发**：`POST /v1/auth/session`，仅当 `LOCAL_BOOTSTRAP` 开启时注册该路由。请求必须是 **loopback 来源**（只看 `RemoteAddr`，不看任何转发头 —— 转发头是客户端可自填的，拿它判"是不是本机"等于把闸门交给请求方）。

引导账号固定为 `owner@chiron.local`、角色 `owner`。用固定值而非随机值有两个理由：一是唯一索引天然幂等，每次重启命中同一行，不会积累出一堆本地账号；二是局域网设备登录时得知道该输哪个邮箱。该账号的口令**不由系统生成**，必须由本机用户自己在「设置 → 账户」里首设。

`POST /v1/auth/register` 在桌面端被**无条件关闭**：本地栈强制注入 `DISABLE_REGISTRATION=1`，且不保留"调用方显式传值就能打开"的口径。理由是本地模式不存在"新账号"这个概念，留着这条端点等于给本机留一条凭空造出第二个账号的路。

> 注意区分作用范围：这个开关只在**桌面壳**注入。源码态 `python run.py start` 不注入，开发环境仍可注册首个管理员账号。

## §5 数据目录与隔离

数据目录默认为 `%APPDATA%\gh_Athenavi_chiron`。不用包名 `frontend-vue`：那是安装后默认会得到的目录名，用户既认不出也不敢删。

目录名可配置：`CHIRON_DESKTOP_USER_DATA_DIR_NAME` 只接受**单段**目录名（拒绝 `/`、`\`、`.`、`..`）；需要完全自定义绝对路径时用 `CHIRON_DESKTOP_USER_DATA`（隔离模式下仍必须位于当前用户的 appData 之内）。从旧默认名 `gh_Athenavi_chiron` 升级时，主进程会尝试一次性 rename；失败则继续使用旧目录，不会让用户看到“数据丢了”。

隔离靠**两层**，缺一层都不够：

1. **路径层**：`CHIRON_DESKTOP_USER_DATA` 的覆盖值必须落在当前用户的 `appData` 之内，越界即回落到默认根。判据是路径包含关系，不是在字符串上比前缀。
2. **权限层**：启动时对数据目录根跑一次 `icacls`，移除继承并只授予当前账户完全控制。`local/` 子树后续创建时会继承根的权限，所以不必逐层递归。

`chmod 0700` 在 Windows 上**被忽略**，不能作为隔离依据。权限操作失败只记日志、不阻断启动——组策略或网络盘都可能让它失败，那不该让应用起不来。

Electron 的 session 分区是 `persist:chiron-local`。它只隔离渲染进程的存储，**不保护数据目录里的文件**，两者是不同层的机制。

## §8 推理代理

组件与引擎的模型调用统一经过主进程的推理代理，**不直连上游**。这样凭据只在主进程内存里，渲染进程与组件进程都拿不到。

硬约束：

- 代理只接受 loopback 连接
- 上游地址与密钥由主进程注入，不接受子进程自报
- 任何"跳过代理直连"的实现都视为破坏契约

## §9 用量

本地只做**用量统计**，不做计费：没有套餐、没有额度、没有发票。

推理代理在转发时记录 token 用量与会话归属，作为对账与后续自动计费的输入。这条链路**只记账、不扣费**。

## 启动失败时的行为

本地后端拉起失败时，界面**不能白屏**。分流规则：

- 数据栈没起来 → 错误页，写清原因，提供重试
- 数据栈已起但网关/引擎失败 → 错误页，可重试或退出
- 安装未完成 → 进度窗口，装完自动进主界面

失败一律**非零退出**并记日志。装作起来了只会把错误推迟到更难看懂的地方。

## Windows Hello 二次确认

身份来自 OS 账户，意味着"能坐到这台机器前的人自动就是账户主人"。共用工作站上，登录 Windows 的人走开而屏幕未锁时，回来的是另一个人。

所以启动后加一道 `UserConsentVerifier`（PIN / 指纹 / 人脸）。它验证不了"是谁"，但能证明"还是同一个已通过 OS 登录的人在场"。

| 情况 | 行为 |
|---|---|
| 设备可用且验证通过 | 放行 |
| 设备可用但用户取消 / 重试耗尽 | 退出应用 |
| 设备不可用（无 TPM、无生物识别） | 跳过确认 |
| 探测或调用本身失败 | 跳过确认并记日志 |

**为什么设备不可用要跳过**：这道确认是加固，不是访问控制前提。让它拦住启动，等于让一部分机器永远进不去应用。

这道确认挡不住"账户本人主动点了通过"，它防的是**旁人**。

## §10 工作区影子与隔离属性

工作区隔离只有两挡：`none` / `shadow`（设备级）。影子按项目创建，落在
`SANDBOX_ROOT/{tenant}/{user}/shadows/{project_id}`，不放进 `workspace/` ——
画布会话的 `safe_join` 以 `workspace` 为边界，影子放进去会跨项目可读。

v1 影子只支持 **Git 仓库根且有至少一个提交**。创建时用
`git worktree add --no-checkout` + 逐字节复制 tracked/untracked/小型 ignored
配置；`credential=isolated` 时项目密钥文件在影子里只保留脱敏占位。
`apply` 先做基线漂移检测，再两阶段写入并支持回滚；`discard` 只删影子，
真实项目不变。

### 强制点（不是文案，都在执行点）

| 约束               | 位置                                                                       | 说明                                                                                                                                                                                                                   |
|------------------|--------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| 项目级回合互斥          | `shadow.manager.claim_turn/release_turn`                                 | 一个项目同一时刻只允许**一个会话**写影子；第二个会话直接拒绝（`shadow_busy`），不是排队                                                                                                                                                                 |
| 真实仓库漂移中止         | `shadow.manager.repo_drift` + `apply_shadow`                             | 影子基线（`base_head`/`base_branch`）与真实仓库不一致时 apply 中止（`shadow_repo_drift`）；`force=true` 是唯一的放行口                                                                                                                          |
| 文件权限保持           | `shadow.apply._apply_mode`                                               | apply/回滚按 manifest 的 mode 恢复（可执行位、只读位不再被 `mkstemp` 的 0600 带坏）                                                                                                                                                        |
| git 子命令护栏        | `shadow.git_guard`                                                       | 影子的 `.git` 是真实仓库的：`worktree`/`gc`/`branch -D`/`tag -d`/`checkout`/`reset`/`stash` 一律拒；`credential=isolated` 下再拒 `show`/`cat-file`/`config`/`reflog` 与 `log -p`/历史 `diff`                                             |
| git_commit 确认与凭据 | `tools.git_tools.git_commit` + `internal/api/project_git_commit_push.go` | 绑定项目的 `git_commit` 必须人工确认（`ALWAYS_CONFIRM_TOOLS` / `alwaysConfirmTools`，yolo 也不跳过）；确认后先 `apply_shadow` 同步到真实项目，再由服务端用已保存的 Git 凭据提交并推送；缺凭据/不可用直接拒绝且真实仓库零副作用；不回退环境变量/ssh-agent/credential helper/匿名；push 失败保留提交并返回部分成功 |
| 凭证工具闸门           | `isolation_policy.credential_tool_denial`                                | `isolated` 下禁用 `browser_*`、`use_capability` 与**未声明只读**的 MCP 工具（只读检索插件仍可用）                                                                                                                                            |
| 受控开发命令           | `tools.sandbox._DEV_EXECUTABLES`                                         | 绑定项目/影子里允许 npm/pnpm/pip/pytest/cargo/go/make…；`offline` 下只拦"必须联网"的子命令（`install`/`add`/`npx`…），`python -m pip install` 同样受控                                                                                           |
| 策略切换保护           | `shadow.manager._reconcile_credentials_locked`                           | 影子里有密钥文件的未应用改动时，拒绝切换 `credential_policy`（否则会静默覆盖）                                                                                                                                                                    |
| 模型知道自己在影子里       | `agent.shadow_context`                                                   | system 段独立消息：改动不会自动进真实项目，需要用户点「应用」                                                                                                                                                                                   |

### 边界（必须继续对用户说清）

* 影子共享真实仓库的 `.git`：护栏是**策略级**，能绕过命令白名单的进程仍可直接读对象库；
  彻底做法是 shadow-local clone（未做）。
* `credential=isolated` 只覆盖项目文件与工具面，**不覆盖** Windows 凭据管理器/DPAPI。
* 影子只保证"文件不进真实项目"；未绑定项目的沙箱里 Agent 的本地 `git commit` 历史不会自动迁移 ——
  `apply` 会把它导出成 patch（`journal/patch/<token>/`），"应用并迁移提交"才会把历史
  搬到当前分支（会移动真实 HEAD，且只能在未 apply 时使用）。项目绑定会话的 `git_commit`
  则先在用户确认后同步影子，再由服务端在真实仓库提交并推送。
* 影子只在**本地单引擎进程**下成立：`ENGINE_REPLICA=true` 时引擎直接拒绝创建。
* 容量：单项目上限 5 GB（`SHADOW_QUOTA_MB`）、全局 20 GB（`SHADOW_GLOBAL_QUOTA_MB`）、
  14 天未使用回收（`SHADOW_TTL_DAYS`）、创建前要求剩余空间 ≥ `2 × 预估 + 2 GB`。
  回收**不删有待应用改动的影子** —— 那是用户的劳动成果。
* `network=offline` 的子进程出网边界是**协作式**的，不是强制隔离：引擎在每次 `shell_exec` 的 offline 会话内起 loopback 代理（
  `127.0.0.1:0`），只向该子进程注入带一次性 token 的 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY` 与
  `NO_PROXY=localhost,127.0.0.1`；静态列表取 `CHIRON_EGRESS_ALLOW` / `CHIRON_EGRESS_DENY`（支持 `*.example.com`，deny
  优先），代理解析目标后复用 `ssrf._is_blocked` 拒绝 loopback / 链路本地 / 元数据地址，拒绝回执带 `X-Proxy-Error`。无 token
  请求返回 407；越界或地址被拒返回 403 且 `X-Proxy-Error: blocked-by-allowlist`
  。守规矩的客户端（pip/npm/curl/git/httpx）因此走代理并受列表约束；直接 `socket.connect()` 仍能绕过，强制出网边界见 EG-2。
  `network=default` 不注入代理变量、行为不变；git 子进程通过 `_GIT_ENV_KEYS` 保留这些代理变量。

### 已废弃：`SANDBOX_ISOLATION_LEVEL`

历史四挡（`none`/`job`/`low_il`/`container`）的用户入口已移除，界面只剩
`none`/`shadow` 两挡工作区模式。引擎内部仍会读该变量，而且**取值会改变执行路径**：
Windows 上写 `container` 会让所有命令 fail-closed（表面"隔离更强"，实际什么都不跑）；
拼错的值会在不同调用点得到不同处置。**新部署不要写它**，旧 `.env` 里的这一行请删掉。
彻底收敛（固定基线 + 删档位机制 + 清理 `verify_isolation_level` 死代码）仍是待办。

### 影子根的存放位置（管理员可配）

优先级：**后台设置（`workspace_isolation.shadow_root`）> `CHIRON_SHADOW_ROOT` > 默认沙箱根**。
引擎会校验绝对路径、可写、不在项目根/`.git` 内，并把**卷的事实**（文件系统、剩余空间、
是否与项目同卷、CoW 能力、ProjFS 运行时是否存在）回吐给界面。

同机实测（2410 文件 / 88 MB）：健康卷创建约 **6–9 秒**，近满卷约 **11–12 秒**，瓶颈在
目标卷而不是复制算法。默认策略是**串行复制 + 顺手哈希**；线程池/块克隆只做探测，不静默
启用（块克隆仅 ReFS 且小文件反而更慢）。

**零拷贝（ProjFS）已决策：不做**，只保留能力探测：`status.volume.projfs` 表示
`System32\ProjectedFSLib.dll` 是否存在（不需要提权），不代表已接 provider。

结论与理由（PF-1 已关闭，不要再排期）：判据是「典型回合跑不跑构建」。

* **跑构建** ⇒ 不做：水合会把零拷贝退化成全量复制，成本只会更高；
* **不跑构建** ⇒ 懒拷贝已经够用：`CHIRON_SHADOW_LAZY=1` 实测把创建从
  5.29 s / 90.1 MB 降到 3.64 s / 1.5 MB，而 ProjFS 的四条门禁
  （≤0.5 s / ≤1 MB 创建、git 正常、manifest 语义不变、provider 生命周期干净）
  一条都未验证，本机也没有 ProjFS DLL。为一个收益未证实的方案引入系统可选功能
  与签名原生 provider，不划算。

启用脚本 `scripts/projfs_enable.ps1`（管理员）仅用于准备环境，不代表产品支持。
若将来真实使用数据表明"创建耗时"重新成为瓶颈，再拿实测数据重开这个话题。

### 懒拷贝（`CHIRON_SHADOW_LAZY=1`）

不复制 tracked 文件，**读穿透**到真实仓库，写才落影子（`app/shadow/lazy.py`）。
本机实测：创建 5.29 s / 90.1 MB → **3.64 s / 1.5 MB**。

硬边界：**懒模式下 shell/git 命令被拒**（外部进程看不到未物化文件，跑构建会得到假失败），
`status.mode` 为 `lazy`；用户点「物化全部文件」（`POST .../shadow/materialize`）后模式转
`full`，shell 恢复。语义不变量是「未物化 ⇒ 影子内容 == 真实内容 == base 内容」，所以
`manifest.scan(fallback_root=...)` 把未物化路径按真实仓库读，`apply` 只搬真正改过的文件。

### 影子的体积口径（配额按磁盘判）

同一个影子有**两个**体积，含义不同，界面与配额各用各的，不能混：

| 字段 | 口径 | 含义 |
|---|---|---|
| `size_bytes` | manifest 求和（`entry.size`） | **逻辑大小**：影子代表的内容有多大。懒模式下含**未落盘**的 tracked 条目 |
| `disk_bytes` | `dir_bytes(影子里)`，剪掉 `.git` | **磁盘占用**：影子实际吃了多少盘，含 `meta.json`/`manifest.json`/`journal` |

`usage()` / `list_shadows()` / 全局配额一直用磁盘口径；`status()` 此前只有 `size_bytes`
且 `over_quota` 也按它判 —— 懒模式下两者实测差 **80 倍**（8.0 MB vs 0.1 MB），于是同一个
影子在 ShadowBar 与管理页显示不同占用，懒影子还会被误报超配额。现在 `status` 同时给出两个
字段，`over_quota` **一律按 `disk_bytes`** 判（配额挡的是磁盘，不是逻辑大小）。前端展示
占用优先读 `disk_bytes`，缺失时回退 `size_bytes`（老引擎/老数据）。

创建前的估算也按同一口径对齐：`estimate_bytes` 会**排除复制时必然被跳过**的字节（单文件超过
`UNTRACKED_MAX_BYTES` 64 MB、ignored 配置超过 256 KB），由 `worktree.oversize_reason()` 与
复制路径共用同一判定。此前不过滤，一个 100 MB 的 untracked 文件让懒模式估算虚高到 100 MB
（真实落盘 0.1 MB），用户看到"空间不足"而那个文件根本不会进影子。`estimate_breakdown()`
额外回吐被排除的字节数，配额错误文案会说明这部分。

`sweep_shadows()` 的 `freed_bytes` 也是磁盘口径 —— 它回答的是"删掉这个影子能腾出多少盘"。

### 没进影子的文件（必须看得见）

影子是**副本**，创建时有些文件复制不进去，或者被有意跳过：

| 原因（`reason`） | 触发条件 | 默认行为 |
|---|---|---|
| `tracked_too_large` | tracked 单文件 > `TRACKED_MAX_BYTES`（64 MB） | 跳过，不复制 |
| `untracked_too_large` | untracked 单文件 > `UNTRACKED_MAX_BYTES`（64 MB） | 跳过，不复制 |
| `ignored_config_too_large` | ignored 配置 > `IGNORED_CONFIG_MAX_BYTES`（256 KB） | 跳过，不复制 |
| `symlink_or_dir` | 符号链接 / submodule（gitlink） | 跳过，v1 不展开 |
| `unsafe_path` | 相对路径越出项目根 | 跳过 |
| `read_failed` | 复制时读取失败 | 跳过 |

tracked 与 untracked 各有一个上限（当前同值 64 MB），原因词分开：tracked 文件是仓库里
**有版本**的内容，跳过它更该被显式告知。**被跳过的 tracked 文件不写进清单**，因此
`diff()` 不会把它报成"已删除"，`apply(allow_delete=true)` 也不会去删用户仓库里的原文件 ——
跳过只影响影子，不反向影响真实仓库。

这些文件在影子里**就是不存在**：Agent 读它们会得到"没有这个文件"，构建也可能因此失败，
而现象与"文件真的被删了"完全一样。所以 `create_worktree` 会逐条记录
`skipped_paths`（`path`/`reason`/`size`）与总数 `skipped_total`，存进 `meta.json`，
由 `status()` 以 `skipped: {total, truncated, items}` 回吐；ShadowBar 在头部显示
"影子缺少 N 个文件"，展开后列出路径与可读原因。

两个约束：

- **最多记 200 条**（`MAX_SKIPPED_RECORDS`）。`node_modules` 级别的跳过可能有几十万条，
  全写进 `meta.json` 会让它变成几 MB，而每次 `load_meta()` 都要读它。超出部分只计数，
  `truncated=true` 时 `total` 才是完整数量。
- **老影子没有这两个字段**。它们的创建早于该机制，确实无从得知，`status()` 返回空结构
  而不是报错 —— 重建影子即可获得明细。

### 大文件在影子链路里的处理

影子会遇到的"大文件"分两种，对应的处理不同，都不能靠一次整块读写解决：

| 环节 | 阈值 | 处理 |
|---|---|---|
| 创建 | untracked > 64 MB / ignored 配置 > 256 KB | 不复制进影子，记 `skipped_paths`（见上一节） |
| 读取（`read_window`） | 无（分窗） | 本来就不整块 |
| **apply 落盘** | **无上限，大文件也照常应用** | 从 staged 文件**流式**复制到临时文件再原子替换（`_atomic_write_from`） |
| **apply 回滚** | 同上 | 同上，从 backup 流式复制 |
| **diff** | > `MAX_DIFF_BYTES`（2 MB） | 先探大小（`stat` + `git cat-file -s`），超限返回 `too_large` + `size`，前端提示"太大未展开" |

两条规则的理由：

- **apply 不能跳过**。apply 的语义是"把影子里的内容写回真实项目"，文件大不是拒绝的
  理由；要防的是**内存**，而内容在 staged/backup 里已经是磁盘文件，流式复制即可，
  原子性与权限恢复（`mode`）都保持不变。
- **diff 必须跳过**。展开需要同时持有 base 与当前两份完整文本，再交给纯 Python 的
  `difflib` —— 这既是内存问题也是几十秒级的 CPU 问题，而几百 MB 的 unified diff
  在界面上也没人读。探测大小时用 `git cat-file -s` 而**不是** `git show`：后者会把
  整个 blob 读进来，等于白做短路。基线侧也要探 —— 影子删掉一个 200 MB 文件时当前侧
  是 0 字节，只按当前大小判会漏掉最贵的那一类。

### 影子与检查点的边界（薄合并）

两者**共用检查点的存储与回滚**，但 diff 各管一段：影子用 `manifest`（噪声过滤、密钥占位、
untracked 口径都由它定），检查点用 git tree + CAS。硬规则只有三条：

| 规则 | 行为 | 为什么 |
|---|---|---|
| apply 前必建 `pre_apply` | 建不出来就**中止**（`checkpoint_unavailable`），除非显式 `skip_checkpoint=true` | apply 是写真实项目的动作；"以为有还原点其实没有"比"这次没应用"严重得多 |
| 真实项目被改写后影子标 `stale` | 检查点回滚成功后写 `stale`，`status` 直说原因，`apply` 返回 `shadow_stale` 并提示重建/丢弃 | `git_checkpoint.restore()` 只写工作区、**不动 HEAD**，影子的漂移检测（看 HEAD/branch）抓不到；不标记的话用户只会看到"N 个文件冲突" |
| 影子回合不按回合建点 | 影子模式的 `pre_turn` 仍然跳过 | 改动在副本里，按回合给真实项目建点只会产生"有保护但没改动"的噪声 |

`pre_apply` 会落到**最近用过该影子的会话**（`meta.last_session`）的时间线上，否则用户
点完「应用」在时间线里找不到那个还原点。

网络与凭证是两个**独立属性**，作用域是「项目默认 + 会话覆盖」：

| 属性 | 值 | 说明 |
|---|---|---|
| `network_policy` | `default` / `offline` | offline 禁用网页、浏览器、MCP 与云端知识库；引擎自身模型调用始终可用 |
| `credential_policy` | `standard` / `isolated` | isolated 需要影子；影子内 `.env`/密钥只保留 key + `[redacted]`，apply 不写回 |

生效值由 Go 网关解析（`session > project > global`）后放进
`workbench_context.isolation`；引擎不信任客户端自报值。切换只影响后续回合，
运行中的 shell/LSP 不受影响。

## §11 后台任务（跨本地/团队模式）

后台命令不是内嵌终端，也不是子 Agent；它是一个**会话级的一次性作业**，由队列 worker
在独立子进程执行，结果写 Redis 并在会话 SSE 上发生命周期事件。

### 工具面

| 工具 | 语义 |
|---|---|
| `run_in_background` | 提交一条命令，立即返回 `job_id`；单条最长 1 小时，输出上限 8MB |
| `job_output` | 取作业状态/结果；运行中返回 `running` |
| `job_list` | 列出当前会话的作业（命令、状态、退出码、输出预览）；丢失 `job_id` 时用它恢复 |
| `job_kill` | 终止运行中的作业；已完成作业返回 `job already finished`，不会伪造 `cancelled` |

normal / code 模式默认暴露这四个工具；`job_list`、`job_output` 为只读，
`run_in_background` 按命令内容分级，`job_kill` 为 delete 级（需人工确认）。

### 数据与事件

- Redis 索引：`job:index:{session_id}`（ZSET，score=创建时间）；
- 元数据：`job:meta:{job_id}`（status / command / session_id / created_at / updated_at）；
- 结果：`job:result:{job_id}`（status / output / exit_code），TTL 24h；
- 事件：`job.started` / `job.settled`，字段
  `{type, job_id, task_type, status, session_id, error, ts, tenant_id}`；
- status：`running` / `completed` / `failed` / `cancelled` / `blocked` /
  `deferred` / `discarded`。`deferred` 是“本次尝试结束、等待重投”，不是终态；
- Redis 不可用时降级为**本进程** asyncio 任务：`job_list` / `job_output` / `job_kill`
  仍可用，但不跨实例、不发队列 worker 事件。

### 网关 API

| 方法 | 路径 | 说明 |
|---|---|---|
| `GET` | `/v1/jobs?session_id=&limit=` | 会话作业列表（最新在前，输出预览 4KB） |
| `GET` | `/v1/jobs/{job_id}?session_id=` | 单个作业（完整输出） |
| `POST` | `/v1/jobs/{job_id}/kill?session_id=` | 终止运行中的作业 |

三条路由都要求登录，并由 `ensureSessionOwner` 校验会话归属；引擎内部端点
（`/internal/jobs*`）只接受 `X-Internal-Token`，并再次复核 job 的 session 归属。

### 前端

- 聊天顶栏“后台任务”入口打开右侧面板；运行中显示黄点；
- 面板打开时 2.5s 轮询，页面级 8s 兜底轮询（覆盖 `turn_done` 后会话流关闭）；
- 面板展示命令、状态、退出码、输出预览；展开时拉完整输出；终止需二次确认；
- 作业完成/失败会给一次通知；首次加载的历史作业不补发通知。
