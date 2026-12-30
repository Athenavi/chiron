//! chiron-cli：Chiron 的最小运维与服务命令行工具（库 + 二进制）。
//!
//! 提供四个子命令：
//! - `serve`：打开/创建 `<data-dir>/chiron.db`，用 `chiron-gateway` 的完整路由启动独立网关；
//!   默认只监听回环地址；OpenAI 配置缺失或非法时服务仍然启动，只是 Agent 不启用，
//!   `POST /v1/sessions/{id}/turns` 返回 503。可选 `--web-dir <DIR>` 会在同一回环网关上
//!   额外托管 `chiron-web` 的 dist（`index.html`、JS/WASM/字体与 SPA 回退）；`/healthz`
//!   与 `/v1/*` 始终走网关路由（未知 API 仍是 JSON 404）。可选 `--workspace <DIR>` 在
//!   绑定端口/打开数据库前校验并 canonicalize 现有目录；Agent 启用时把 engine 的
//!   `list_files`/`read_file`/`write_file` 注册表注入 `AgentService::with_tools`，未提供时
//!   保持无工具行为。
//! - `migrate`：打开数据库并幂等执行/确认迁移，输出数据库路径与 schema 版本；不创建账号，
//!   也不恢复遗留的 `running` 回合（恢复只在 `serve` 启动时发生）。
//! - `health`：请求网关 `/healthz` 并校验 `{"status":"ok"}`。
//! - `settings`：通过运行中网关的 `/v1/admin/settings` HTTP API 读取/更新类型化运行时设置
//!   （`list`/`get`/`set`）。认证只使用显式 `--token-file`（`-` 为标准输入），不会打印
//!   token；`set` 需要 JSON 类型化值与当前 revision（CAS），输出 effective/default/source/
//!   restartPending 等字段。
//!
//! 模块拆分便于测试：[`args`] 是手写的严格参数解析（不引入 clap 等框架），[`server`] 负责
//! 回环校验、绑定、状态/Agent 装配与优雅关闭，[`provider`] 只解析 OpenAI 环境变量，
//! [`migrate`] 与 [`health`] 分别是迁移与健康检查。CLI 只组合现有 `chiron-store` /
//! `chiron-gateway` / `chiron-engine`，工作区工具直接复用 engine 模块，不复制实现。

pub mod args;
mod config_file;
mod endpoint;
pub mod error;
pub mod health;
pub mod migrate;
pub mod provider;
pub mod server;
pub mod settings;
mod web;

use std::path::{Path, PathBuf};

pub use args::{
    Command, HealthOptions, MigrateOptions, ServeOptions, SettingsAction, SettingsOptions,
    help_text, parse_args, version_text,
};
pub use error::{CliError, EXIT_FAILURE, EXIT_USAGE};
pub use health::{HealthReport, check_health, health_endpoint};
pub use migrate::{MigrateReport, run_migrate};
pub use provider::{AgentMode, ProviderSettings, agent_mode_from_lookup, load_agent_mode};
pub use server::{
    Gateway, ServeReport, ServerOptions, bind, serve, serve_with_shutdown, validate_bind,
};
pub use settings::run_settings;

/// 数据目录下的 SQLite 数据库文件名。
pub const DATABASE_FILE_NAME: &str = "chiron.db";

/// 返回 `<data_dir>/chiron.db` 路径（不创建目录或文件）。
pub fn database_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DATABASE_FILE_NAME)
}
