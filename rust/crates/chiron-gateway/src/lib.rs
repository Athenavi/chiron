//! chiron-gateway：chiron 的 axum 0.8 最小网关骨架。
//!
//! 提供的能力：
//! - `GET /healthz`：健康检查，返回 `{"status":"ok"}`（路径可配置）；
//! - `GET /v1/events`：SSE 事件流，先发 `ready`，随后按配置间隔发心跳，并转发 broadcast 总线事件；
//! - `POST /v1/auth/session`：占位接口，固定返回 501 与 `not_implemented`，不伪造鉴权；
//! - 未匹配路由：JSON 404。
//!
//! 所有魔法值（地址、限额、超时、心跳、路径、文案）集中在 [`config`] 模块。

pub mod config;
pub mod error;
pub mod events;
pub mod router;
pub mod server;

pub use config::Config;
pub use error::{ConfigError, GatewayError};
pub use router::router;
pub use server::{init_tracing, serve};
