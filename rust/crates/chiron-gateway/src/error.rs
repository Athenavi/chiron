//! 网关错误类型与统一的对外错误响应。
//!
//! 约定：对外响应只包含 [`crate::config`] 中集中维护的错误码与文案，
//! 不携带内部实现细节（路径、类型名、栈信息等）。

use std::net::SocketAddr;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use thiserror::Error;

/// 配置解析错误。值本身会回显，但不会携带内部细节。
#[derive(Debug, Error)]
pub enum ConfigError {
    /// 环境变量取值非法。
    #[error("invalid value for environment variable {key}: {value:?} ({reason})")]
    InvalidValue {
        /// 出问题的环境变量名。
        key: &'static str,
        /// 原始取值（已 trim）。
        value: String,
        /// 期望格式说明。
        reason: &'static str,
    },
    /// 已移除的配置环境变量仍被设置；应改用配置文件/管理 API 或固定契约。
    #[error("environment variable {key} is no longer supported: {reason}")]
    Unsupported {
        /// 已移除的环境变量名。
        key: &'static str,
        /// 迁移指引。
        reason: &'static str,
    },
}

/// 服务启动/运行期错误。
#[derive(Debug, Error)]
pub enum GatewayError {
    /// 绑定监听地址失败。
    #[error("failed to bind {addr}: {source}")]
    Bind {
        /// 期望绑定的地址。
        addr: SocketAddr,
        /// 底层 I/O 错误。
        #[source]
        source: std::io::Error,
    },
    /// `axum::serve` 运行失败。
    #[error("gateway server failed: {source}")]
    Serve {
        /// 底层 I/O 错误。
        #[source]
        source: std::io::Error,
    },
}

/// 对外错误响应体：只含错误码与便于阅读的文案。
///
/// 字段对齐旧 Go `APIResponse` 的失败形状（`success` / `error` / `code`），
/// 同时保留 Rust 侧既有的 `message`，让两类调用方都能读到可读文案。
#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    success: bool,
    code: &'a str,
    error: &'a str,
    message: &'a str,
}

/// 构造统一的 JSON 错误响应：`{"success":false,"code":...,"error":...,"message":...}`。
///
/// `code` 与 `message` 必须来自 [`crate::config`] 中集中定义的常量，
/// 以保证错误响应不泄露内部细节。
pub fn error_response(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(ErrorBody {
            success: false,
            code,
            error: message,
            message,
        }),
    )
        .into_response()
}
