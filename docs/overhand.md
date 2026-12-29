# Chiron Rust/GPUI 重写交接

日期：2026-12-30 · 分支：`gpui-kit`

> 状态与验收以 [`prd-gpui-kit-rewrite.md`](prd-gpui-kit-rewrite.md) §1.1 为准。本文件只保留
> 接手所需的环境、验证入口与未完成事项，不再重复各里程碑的历史明细。

## 1. 当前基线

- 最新 `main` 已提取并合入（`c98b7af`），最新旧栈更新在分支上都可见；旧项目文档按既定清理决策保持删除。
- Rust workspace 共 8 个 crate：`chiron-contract`、`chiron-desktop`、`chiron-engine`、
  `chiron-gateway`、`chiron-platform`、`chiron-store`、`chiron-ui`、`chiron-web`。
- `gpui-kit` 固定 `=1.2.0`；UI 与 wasm 只启用 `gpui-pre`/`component`/`assets`，不启用 `web-threads`。
- 已完成两批 M1/M2 垂直切片：可交互 `AppShell`、桌面组合根（单实例 + SQLite + 回环网关）、
  SQLite v3 持久化、网关 Argon2id/摘要令牌/RBAC、引擎 AgentRuntime 与 OpenAI-compatible 流式
  Provider、wasm 应用壳启动接线。**这些是垂直切片，不代表 M1/M2 已经出口。**
- Rust 与旧栈契约已从合并后的源码重新提取：HTTP 路由 522 条（`/v1` 512 条）、desktop IPC 65 个
  （未映射 28 个）、前端 API 路径 197 条（未命中 30 条）、SSE 7 族。

## 2. 关键入口

- 生命周期与配置：`rust/crates/chiron-desktop/src/{main.rs,runtime.rs,config.rs}`。
- 网关：`rust/crates/chiron-gateway/src/{router.rs,auth.rs,sqlite.rs,session.rs,rbac.rs,events.rs}`。
- 存储：`rust/crates/chiron-store/src/{migrations.rs,schema.sql,schema_v2.sql,store.rs,model.rs}`。
- 引擎：`rust/crates/chiron-engine/src/{provider.rs,tool.rs,runtime.rs,openai.rs,client.rs,sse.rs}`。
- UI/Web：`rust/crates/chiron-ui/src/{shell.rs,theme.rs,tokens.rs,i18n.rs}`、
  `rust/crates/chiron-web/src/lib.rs`、`rust/crates/chiron-web/web/index.html`。
- 契约快照与提取：`contracts/*.json`、`scripts/extract_contracts.py`。

## 3. 验证命令

在 `rust/` 下：

```powershell
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check -p chiron-web --target wasm32-unknown-unknown
```

仓库根：

```powershell
python scripts/extract_contracts.py --check
python scripts/check_ci_gates.py
go build -mod=mod ./...   # 旧的 vendor/ 是未跟踪的本地残留，不要提交
```

## 4. 未完成事项（按优先级）

1. **网关安全闭环**：`/v1/events` SSE 仍无鉴权；会话尚无 owner/tenant 隔离；令牌轮换/登录限流、
   旧 bcrypt 兼容与登录后升级 Argon2、未知用户 dummy Argon2 尚未实现。
2. **引擎到产品链路**：OpenAI-compatible Provider 与 AgentRuntime 有测试但尚未接入网关路由、
   Provider 配置/凭据管理和 UI；工具调用审批门需由 UI/网关提供真实实现；重试、断流恢复、
   压缩/预算/持久化尚未接线。
3. **桌面/UI**：UI 业务页面仍是壳；桌面未把服务地址/令牌暴露给 UI；真实窗口、托盘、快捷键、
   DPAPI/Windows Hello、自动更新、IME/高 DPI/RTL 未做人工验收。
4. **Web**：尚未在浏览器做 wasm runtime smoke；debug wasm 包体很大，release 体积/性能未测；
   wasm 字体只验证了启动接线和静态契约。
5. **旧栈清理**：按 PRD §11 门禁和删除批次（B0/B1 已在做，B2–B7 仍待 parity）推进，不能提前删除。

## 5. 环境注意

- Windows + PowerShell；不要用 `rg`（不可用）。Rust 工具链固定 `1.100.1`。
- 首次 compiles 依赖下载较慢；target 目录会增至数 GB。多个 agent 并行时 Cargo 会互相排队。
- `main` 带来的本地 `vendor/` 不被 git 跟踪；它可能过期，Go 验证请用 `-mod=mod`。
- 如需重做契约抽取，先运行 `python scripts/extract_contracts.py`，再同步
  `chiron-contract` 的计数常量与文档。
