# Chiron Rust/GPUI 重写交接文档

日期：2026-12-15
分支：`gpui-kit`
当前 HEAD：`03aafb9 feat(gpui-kit): 重试落地网关、引擎与 WASM 骨架`
工作区：干净（本轮收尾时 `git status --short` 无输出）

> 说明：此文件是用户明确要求新增的交接文档；此前按要求删除旧项目文档时，`docs/` 下的旧文档已移除（备份 tag：`pre-gpui-kit-cleanup` → `2952853`）。合规/运行时 Markdown（`LICENSE`、`THIRD_PARTY_NOTICES.md`、`SECURITY.md`、`licenses/`、`bundled/zcode-plugins/**`、`market/skills/**`、`python-engine/tests/fixtures/**` 等）仍保留。

## 1. 目标与已确认决策

目标：在 `gpui-kit` 分支使用 Rust + `gpui-kit 1.0.0` 重写 Chiron，先并行搭建新应用、按里程碑切换；旧 Electron/Vue 仅作为参考基线，旧 Go/Python 栈迁移期间保持可用。

用户已确认的范围决策：

- 重写边界：**连 Go/Python 后端一起 Rust 重写**（全栈 Rust）；Python 短期保留为 sidecar（尤其 PageIndex/文档解析等 ML 生态），逐步替换。
- 迁移策略：**并行新 app，按里程碑切换**（不原地删除旧栈；P0/P1 parity、灰度稳定、回滚演练后再退役旧栈）。
- Web 版：**也重写为 Rust/GPUI wasm**（`chiron-web`）。
- 文档清理：删项目文档，保留合规与运行时资源（已执行）。
- 注释清理：先出脚本与报告，**暂不实际删除**（当前仍为 dry-run）。
- 下一步顺序：先做 M0 运行时 spike，再搭骨架（已完成编译/部分运行验证与骨架）；团队假设 2–3 名 Rust 工程师。

## 2. 提交记录（gpui-kit，自旧到新）

| 提交 | 说明 |
| --- | --- |
| `82dac41` | `chore(docs): 移除项目文档并退役文档守卫`：删除 15 个项目文档 + 4 个文档守卫脚本与对应 CI 步骤/Makefile 调用/`check_ci_gates.py` 断言，修复脚本/模板对已删文档的残留引用 |
| `cc304ec` | `chore(gpui-kit): 添加注释审计与契约提取`：新增 `scripts/comment_cleanup.py`、`scripts/extract_contracts.py` 与 `contracts/` 快照 |
| `d70ba07` | `chore(gpui-kit): 归档注释审计摘要`：`reports/comment-audit-summary.json` |
| `e7a71cc` | `chore(gpui-kit): 记录 M0 运行时 spike 结论`：`reports/m0-spike-report.md` |
| `1e85239` | `feat(gpui-kit): 搭建 Rust/GPUI 骨架与契约校验`：rust workspace + `chiron-contract`/`chiron-desktop`/`chiron-web` + `.github/workflows/rust.yml` |
| `f89dc68` | `feat(gpui-kit): 桌面配置集中化与安全加固`：`chiron-desktop` 的 config 模块、硬编码提取、原子写/备份/路径校验/测试 |
| `03aafb9` | `feat(gpui-kit): 重试落地网关、引擎与 WASM 骨架`：补齐 `chiron-gateway`、`chiron-engine`、`chiron-web` 常量与构建脚本，父代理修复编译/测试 |

## 3. 关键目录与文件

- Rust workspace：`rust/Cargo.toml`（members：`chiron-contract`、`chiron-desktop`、`chiron-engine`、`chiron-gateway`、`chiron-web`），`rust/rust-toolchain.toml` 固定 `1.100.1`（rustfmt/clippy 已安装）。
- `rust/crates/chiron-contract/`：`include_str!` 内嵌 5 份契约 JSON，校验计数一致/路由格式/SSE 7 族/version=2；2 个测试。
- `rust/crates/chiron-desktop/`：gpui-kit 1.0.0 最小窗口；`src/config.rs` 集中常量与配置（`APP_TITLE`、`HELLO_BUTTON_LABEL`、`DEFAULT_API_BASE_URL`、超时、路径、环境变量名），支持 `CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR`/`CHIRON_API_BASE_URL`/`CHIRON_REQUEST_TIMEOUT_SECS`；原子写、损坏备份回退、拒绝对/相对路径与 `..`、URL/超时校验；4 个测试。
- `rust/crates/chiron-gateway/`：axum 0.8 骨架；`src/config.rs` 集中全部地址/端口/限额/超时/心跳/路径/CORS/错误码文案与环境变量解析（`CHIRON_GATEWAY_*`）；`router` 提供 `GET /healthz`、`GET /v1/events` SSE（ready + 心跳 + broadcast 多订阅者）、`POST /v1/auth/session` 501 占位、JSON 404；`RequestBodyLimitLayer` + Content-Length JSON 413、TimeoutLayer（只套有限响应，不套 SSE）、TraceLayer 不记录请求头、CORS 仅配置非空时启用、`serve` 优雅关闭；8 单元 + 9 集成测试。
- `rust/crates/chiron-engine/`：SSE 事件契约骨架（无网络客户端）；`src/config.rs` 集中字段名/事件类型/终态/审批枚举/字节上限/错误文案/重连参数；`run_event` 15 种类型（未知 type 报错、未知 data 字段忽略）、`error` 族（消息必填/非空/≤4096 字节）、`terminal` 族与 `TerminalTracker`（单一终态、error 必填、done 不得带 error）、`tool_approval` 校验（decision/approved 至少一个、edit 必须带对象 arguments、reason 落库截断 2000 字节）；37 测试 + 1 doctest。
- `rust/crates/chiron-web/`：wasm 入口（`#[wasm_bindgen(start)]` 仅安装 `console_error_panic_hook::set_once` + 日志，尚未接 `gpui_kit::application().run`），`src/config.rs` 集中页面标题/DOM id/输出目录/产物名/目标/日志前缀；`web/index.html`、`scripts/build-wasm.ps1`；`cargo check --target wasm32-unknown-unknown` 通过。
- CI：`.github/workflows/rust.yml`（Windows runner，fmt/clippy/test/`chiron-web` wasm check，rust-cache；尚未在 GitHub 实跑）。
- 契约与报告：`contracts/{contract-index,http-routes,desktop-ipc,frontend-api-paths,sse-families,versioned}.json`；`reports/m0-spike-report.md`；`reports/comment-audit-summary.json`；`scripts/comment_cleanup.py`；`scripts/extract_contracts.py`。

## 4. 已完成的准备工作与验证结果

### 4.1 文档清理与守卫退役
- 已删除 15 个项目文档（`README.md`、`CONTRIBUTING.md`、`GOVERNANCE.md`、`CODE_OF_CONDUCT.md`、`docs/*`、`deploy/windows/README.md`、`python-engine/acp_adapter/README.md`、`python-engine/evals/README.md`、`sandbox-service/README.md` 等）。
- 已删除 4 个文档守卫脚本（`check_doc_links.py`、`check_comment_refs.py`、`check_doc_line_refs.py`、`check_md_tables.py`）与 `doc_link_baseline.txt`，并同步移除 CI 步骤、`Makefile` 调用与 `check_ci_gates.py` 断言；`python scripts/check_ci_gates.py` 输出 16 条门禁全部存在。
- 保留合规/运行时 Markdown 与 `licenses/`、`internal/im/THIRD_PARTY_NOTICES.md`、`frontend-vue/public/wasm/typst/fonts/README.md`、`bundled/zcode-plugins/**`、`market/skills/**`、`python-engine/tests/fixtures/**`。

### 4.2 注释审计（dry-run，未删除任何注释）
- `scripts/comment_cleanup.py` 按 AST/词法保留 `//go:build`、`//go:generate`、cgo 指令、`# type: ignore`、`@ts-expect-error`、`/* @__PURE__ */`、shebang 等工具指令；Python docstring 单独统计、不视为可删注释。
- 归档摘要 `reports/comment-audit-summary.json`：2,339 文件 / 609,008 行 / 59,596 条注释 / 可删整行 48,771 / 保留工具指令 1,775 / docstring 8,068 / 行内跳过 983。
- 完整 34MB 报告曾生成在会话临时目录（`comment-audit`），随会话结束可能不可用；需要时重跑脚本生成即可。

### 4.3 契约快照（重写事实源）
- `contracts/http-routes.json`：496 条路由（475 条以 `/v1` 开头）；`contracts/desktop-ipc.json`：54 个 `desktop:*` channel（其中 23 个未映射到 preload 方法名）；`contracts/frontend-api-paths.json`：192 条；`contracts/sse-families.json`：7 族（`checkpoint`、`error`、`mcp`、`queue`、`run_event`、`terminal`、`tool_approval`），`versioned.json` `VERSION=2`、`_MAX_MESSAGE_BYTES=4096`。
- `python scripts/extract_contracts.py --check` 可用于检测契约漂移；`chiron-contract` 在 Rust 编译期内嵌并校验这些 JSON。

### 4.4 M0 Spike（详见 `reports/m0-spike-report.md`）
- 环境：Windows amd64，rustc/cargo `1.100.1`，rustfmt/clippy 可用；`wasm32-unknown-unknown` 已安装；`sccache`、`cargo-nextest` 未安装；`make`、`rg` 不可用。
- 编译工期：冷 `cargo check` 约 2m48s；含 WebView 依赖的增量 `cargo build` 约 2m27s（debug exe 61,634,560 字节）；wasm `cargo check` 约 2m25s；gpui-webview 首次 check 约 3m20s。
- 运行：gpui-kit 最小窗口可启动并存活（日志 `Clicked!`）；`chiron-desktop` 骨架窗口同样启动成功。
- 平台能力：gpui-kit 源码不内置 tray / 全局快捷键 / 单实例 / 系统通知 API，需接 `tray-icon`、`global-hotkey`、`single-instance`、`notify-rust` 或 Windows toast，以及 `windows` crate（尚未集成）。
- 文本输入：gpui-base input 有 `ime_marked_range` 与 IME underline 处理；组件按 `LayoutDirection::global` / `is_rtl` 处理 RTL；中文 IME/RTL/选择/撤销**仍需人工验证**。
- 富媒体：examples 有 `markdown`、`markdown_table`、`stream-markdown`、`editor`、`syntect`、`html`、`webview`、`speech`、`system_monitor` 等；无 Mermaid/KaTeX/ECharts/Three.js 原生组件，需 WebView2 或自研。
- WebView2：`gpui-webview 1.0.0` + `wry 0.57.4` 在 Windows 编译通过；README 明确 Windows 上 WebView 覆盖其边界内 GPUI 内容，**不支持 GPUI overlay 位于页面之上**，必须使用独立窗口或 Popup；`inspector` feature 可开 devtools；页面加载/OAuth/CDP 运行时未验证。
- wasm：`chiron-web` 使用 gpui-kit 关闭默认 features、启用 `gpui-pre/component/assets`（不启用需 nightly build-std 的 `web-threads`），`cargo check --target wasm32-unknown-unknown` 通过；尚未接 gpui 应用启动、尚未打包/浏览器运行。

### 4.5 当前验证命令与结果（03aafb9 后）
在 `rust/` 下、`CARGO_TARGET_DIR=/tmp/gpui-spike/target`（wasm 用 `/tmp/gpui-wasm-spike/target`）：

- `cargo fmt --all -- --check`：通过
- `cargo test -p chiron-gateway -p chiron-engine -p chiron-desktop`：desktop 4 passed；engine 37 passed + 1 doctest；gateway 8 unit + 9 integration passed
- `cargo clippy -p chiron-gateway -p chiron-engine -p chiron-desktop --all-targets -- -D warnings`：通过
- `cargo check -p chiron-web --target wasm32-unknown-unknown`：通过
- 更早验证：`chiron-contract` 2 tests passed；`cargo test -p chiron-desktop` 4 tests passed；`python scripts/check_ci_gates.py` 16 gates OK；`go build ./...`（Go 侧）历史上通过（本轮未改 Go）。

## 5. 子代理使用经验（重要）

- `fleet-12`（第一次）：5 个任务（gateway/engine/desktop/web/go-hardening）——4 个 Rust 子代理在 25–35 步耗尽、无产出；`go-hardening` 因**子代理无 shell 且 `D:\desket\compare\chiron` 不在可写白名单** blocked（但返回了高价值只读调查）。
- `fleet-13`（重试）：3 个任务（gateway/engine/web）均写出代码，但带 `write_paths` 的子代理**不能执行 bash/cargo/go**，全部分析与编译验证需父代理完成；父代理修复了 engine 3 个测试、gateway 1 个 CORS 校验 + 2 个集成测试 + 4 个 clippy，并完成提交。
- 结论：子代理适合“小范围、规格明确、只写文件”的并行任务；验证、编译修复、跨 crate 集成由父代理做。Go 任务需要用户把工作区加入可写白名单/提供 shell，或由父代理直接修改。不要把子代理未验证的 `partial` 当作完成。

## 6. 未完成事项（按优先级）

### P0：Go 关键路径安全/性能重构（子代理只读调查，代码尚未修改）
允许范围仅这两个文件及其测试（此前子代理报告的约束）：

1. `internal/engine/python_client.go`
   - `HealthCheck`（约 176–228 行）：注释声称 5 秒超时但实际没有 `context.WithTimeout`；`resp.Body.Close()` 前未排空（连接无法复用）；`status.Error = err.Error()` 会把 `Get "http://127.0.0.1:8000/healthz": dial tcp ...` 原样写入结果，该结果被 `internal/api/system_handler.go:298/463` 直接返回给 HTTP 调用方（内部地址泄漏）。建议：加超时、`io.Copy(io.Discard, io.LimitReader(resp.Body, maxDrainBodyBytes))`、脱敏地址（注意保留 `TransportError.Err` 原文以免破坏 `IsTimeout`/`FailureKindOf`/`isConnectFailure` 分类）。
   - `doWith`（约 345–455 行）：`o.timeout > 0` 时只新建 `&http.Client{Timeout:…, Transport: httpClient.Transport}`（Transport 已复用）；**不要**改成 ctx 超时（body 尚未读完会被取消，违背 `IsTimeout`/`FailureKindOf` 语义）。
   - `IsConnected`（约 632–645 行）：2s 硬编码、未排空 body。
   - `NewPythonClientWithTimeout` 中 `http://localhost:8000`、`MaxIdleConns:100`、`MaxIdleConnsPerHost:10`、`90s`、`10s` 等字面量；`RunSSE` 中 `64`、`1<<20`、`16<<20`；`ForwardRequest` 的 `skipHeaders` map 与日志地址；`GetJSON/GetText/PostJSON/PatchJSON/PutJSON/DeleteJSON` 非 2xx 的 `io.ReadAll` 无上限、`GetText` 成功路径无上限（使用已有 `maxUpstreamErrBody`）。
   - 注意 `internal/engine/python_client_addr.go:114` 仍有 `"http://localhost:8000"` 字面量（不在允许修改范围，标注重复即可）。
2. `internal/api/media_upload.go`
   - 已有 `http.MaxBytesReader(w, r.Body, 50<<20)` 与 `ParseMultipartForm(4<<20)`，但都是函数内字面量；成功后从未调用 `r.MultipartForm.RemoveAll()`（磁盘临时文件泄漏）。
   - `name` 来自 `FormValue("name")` 或 `header.Filename`，未净化即入库/回显（`uploads.go:63` 的 `sanitizeUploadName` 只用于 `mediaObjectKey`）；建议入库前净化，空则回退到净化后的文件名，再空回退 `"file"`。
   - 直传仅检查 `isExecutableMIME`，未调用 `isActiveContentMIME`，与 `CompleteUpload`（261 行）口径不一致（`image/svg+xml` 可绕过）。
   - `truncateMIME` 的 `64`、`head` 的 `512`、字段名、`PresignUpload` 的 `15*time.Minute`/`"900"`/默认值、`0o644`、错误文案、MIME/扩展名列表均为散落字面量。
   - 可测性建议：抽出未导出的 `parseInlineUpload(w, r) (*inlineUpload, bool)`（不碰 `db.GlobalDBManager`），保持原状态码/文案：`BadRequest(w, "file too large or invalid form")`、`"file is required"`、`"file type not allowed: "+mime`、500 `"read file failed"`。
3. 验证：`go test` 针对新增/相关测试（整包测试可能依赖 PG/Redis，用 `-run` 精确定位并如实说明），`go build ./...` 或受影响包；不要改 `contracts/`。

### P1：Rust crates 未完成部分
- `chiron-gateway`：`EventBus` 未从 `router` 暴露注入点（当前路由内自建）；无真实鉴权（`/v1/auth/session` 为 501 占位）、无 TLS、无二进制入口（只有 `serve(config)` 库函数）；默认只绑 `127.0.0.1:8080`；`TimeoutLayer::new` 已弃用，目前 `#[allow(deprecated)] pub fn router`，应迁移到 `tower-http 0.6.11` 的 `TimeoutLayer::with_status_code`（注意 SSE 不能套超时）；`router` 里仍有少量日志文本/JSON key 字面量可继续收敛。下一步可对照 `internal/api/routes_auth.go`、`contracts/http-routes.json` 实现真实 auth/session + 路由组。
- `chiron-engine`：只有事件契约模型/校验，**没有** HTTP/SSE 客户端、取消、指数退避重连、Last-Event-ID、tracing/OTel；`Cargo.toml` 已移除 `chiron-contract` 依赖，枚举与 `config.rs` 的常量由测试手工对齐（后续可改为共享类型）；27+ 测试通过但需持续与 `contracts/versioned.json` 同步。
- `chiron-web`：`#[wasm_bindgen(start)]` 只调用 `console_error_panic_hook::set_once()` + 日志，未调用 `gpui_kit::application().run(...)`（wasm 启动 API 未确认）；需检查与 `gpui_platform_web` 是否重复 `wasm_bindgen(start)`；`wasm-bindgen` CLI（0.2.130）未验证；`println!` 在 wasm 为 no-op；`web/index.html` 与 `scripts/build-wasm.ps1` 尚未实跑。
- `chiron-desktop`：仅最小 hello 窗口 + `config` 模块；`Config::save_to` 目前 `#[allow(dead_code)]` 且仅测试使用（启动不会写配置）；未接平台服务（单实例、托盘、全局快捷键、通知、DPAPI/Windows Hello、WebView2、进程 supervisor、更新器）、API client、i18n（Vue locales：ar/en-US/zh-CN）、主题 tokens、业务页面；`Config` 字段 `api_base_url`/`request_timeout_secs` 目前只加载与打印，尚未被实际 HTTP 客户端使用。
- `chiron-contract`：仍为内嵌 + 基本校验；可继续生成更严格的 DTO/OpenAPI。

### P2：契约/迁移/发布待办（来自前期计划）
- 23 个 `desktop:*` IPC 未映射 preload 方法名；SSE 详细 JSON Schema；`config.json`/DPAPI token 兼容迁移层；Rust 网关密码哈希算法兼容（对照 Go auth）；RBAC 中间件映射（`PermAdminRead`/`PermAdminWrite`/`RequirePlatformOwner`/`PermUsersManage`/`PermAuditRead`）。
- 字体验证许可/第三方声明：更新 `THIRD_PARTY_NOTICES`（gpui-kit、Lucide、Geist 等）；NSIS 构建+签名+更新链新 appId/更新通道（`desktop.yml` 仍有签名相关注释引用已删文档）。
- CI：`.github/workflows/rust.yml` 尚未在真实 GitHub Windows runner 验证；建议安装 `sccache`（本地未装）与 `cargo-nextest`（未装）；Rust job 仍与 Go/Python CI 并行。
- 人工运行时验收（尚未做）：`examples/input` 的中文 IME/RTL/选择/撤销；托盘/全局快捷键/单实例/系统通知最小集成；WebView2 独立窗口页面加载/OAuth/CDP；wasm 产物浏览器运行与资源打包。
- 旧栈退役门禁（已确定）：P0/P1 parity + canary 连续 2 个版本稳定 + 回滚演练完成；网关灰度顺序 `/v1/auth` → `/v1/sessions` → `/v1/agent` + `/v1/events` → `/v1/admin`（反向代理切流回滚）；引擎按会话 canary；PageIndex/文档解析短期保留 Python sidecar。

## 7. 常用命令与注意点

```bash
# Rust（在 rust/ 下）
cargo fmt --all -- --check
CARGO_TARGET_DIR=/tmp/gpui-spike/target cargo test -p chiron-gateway -p chiron-engine -p chiron-desktop
CARGO_TARGET_DIR=/tmp/gpui-spike/target cargo clippy -p chiron-gateway -p chiron-engine -p chiron-desktop --all-targets -- -D warnings
CARGO_TARGET_DIR=/tmp/gpui-wasm-spike/target cargo check -p chiron-web --target wasm32-unknown-unknown
cargo test -p chiron-contract
# 契约/门禁/注释审计
python scripts/extract_contracts.py --check
python scripts/check_ci_gates.py
python scripts/comment_cleanup.py            # dry-run 报告/补丁，不实际删除
# Go（改 Go 后）
go build ./...
go test ./internal/engine ./internal/api     # 如遇 live/DB 依赖，用 -run 指定新增测试
```

环境注意：Windows/Git Bash；`make`、`rg` 不可用；Rust `1.100.1` 工具链已安装（`rust/rust-toolchain.toml` 固定），`wasm32-unknown-unknown` 已安装；`sccache`、`cargo-nextest` 未安装；`.github/workflows/rust.yml` 使用 `dtolnay/rust-toolchain@stable` + `toolchain: 1.100.1` + `Swatinem/rust-cache`。Git 对 `.go-version`、`go.mod`、`go.sum`、Rust 新文件提示 LF→CRLF 属正常现象。

## 8. 给下一位接手者的建议顺序

1. 先落地 P0 的 Go 安全/性能修复（父代理直接改，或先解决子代理写权限/shell 限制），跑定向 `go test` + `go build ./...` 并提交。
2. 扩展 `chiron-gateway`：暴露 EventBus/AppState 注入、实现 `/v1/auth/*` 与 session 路由（对照 `internal/api/routes_auth.go`、`contracts/http-routes.json`），补契约集成测试；迁移 TimeoutLayer API。
3. 给 `chiron-engine` 加 SSE/HTTP 客户端（取消、退避重连、Last-Event-ID、事件大小上限），与网关事件流做端到端测试。
4. 给 `chiron-desktop` 接 `platform`（单实例/托盘/快捷键/通知/DPAPI）与 API client、设置/登录/会话/聊天 UI；同时补人工 IME/RTL 与 WebView2 验收。
5. 接通 `chiron-web` 的 gpui wasm 启动并实际打包/浏览器验证；扩展 wasm CI。
6. 推进契约迁移（23 个 IPC 方法名、SSE schema、密码哈希/RBAC/DPAPI 兼容），再按灰度顺序切流；旧栈退役按既定门禁执行。
