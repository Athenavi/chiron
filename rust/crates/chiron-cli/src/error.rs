//! CLI 错误类型：区分参数用法错误（退出码 2）与运行时失败（退出码 1）。
//!
//! 错误文案面向操作者，只包含安全信息：不输出 API key、请求头或 SQLite 内部细节以外的
//! 密钥材料。

use std::fmt;

/// 用法错误的进程退出码。
pub const EXIT_USAGE: u8 = 2;
/// 运行时失败的进程退出码（包含健康检查失败）。
pub const EXIT_FAILURE: u8 = 1;

/// `chiron-cli` 的统一错误类型。
#[derive(Debug)]
pub enum CliError {
    /// 命令行用法错误：未知命令/选项、缺失或非法取值、未授权的非回环绑定等。
    Usage(String),
    /// 运行时失败：I/O、存储、绑定、服务或健康检查失败。
    Runtime(String),
}

impl CliError {
    /// 构造用法错误。
    pub fn usage(message: impl Into<String>) -> Self {
        Self::Usage(message.into())
    }

    /// 构造运行时错误。
    pub fn runtime(message: impl Into<String>) -> Self {
        Self::Runtime(message.into())
    }

    /// 进程退出码：用法错误为 [`EXIT_USAGE`]，其余为 [`EXIT_FAILURE`]。
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => EXIT_USAGE,
            Self::Runtime(_) => EXIT_FAILURE,
        }
    }

    /// 不含 `error: ` 前缀的原始错误文案，便于调用方附带参数名等上下文。
    pub fn message(&self) -> &str {
        let (Self::Usage(message) | Self::Runtime(message)) = self;
        message
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Usage(message) | Self::Runtime(message)) = self;
        write!(f, "error: {message}")
    }
}

impl std::error::Error for CliError {}
