//! Chiron 的 OS 平台能力基础设施。
//!
//! 本 crate 只提供不依赖 UI 的平台能力，供 `chiron-desktop` / `chiron-engine` 等上层 crate 使用：
//!
//! - [`paths`]：应用数据目录解析、`safe_join` 路径守卫、原子写入与损坏文件备份；
//! - [`url_policy`]：出站 base URL 校验与云元数据地址阻断（SSRF 基础防线）；
//! - [`secret`]：敏感数据保护接口，Windows 上由 DPAPI 实现；
//! - [`single_instance`]：基于独占 lock 文件的单实例守卫。
//!
//! 非 Windows 平台保留可编译的 stub：路径、URL 与单实例逻辑与平台无关，
//! 仅 [`secret::DpapiSecretStore`] 在非 Windows 上返回明确错误。

pub mod paths;
pub mod secret;
pub mod single_instance;
pub mod url_policy;

/// 平台层统一错误类型。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PlatformError {
    /// 传入的路径为空。
    #[error("path must not be empty")]
    EmptyPath,
    /// 目标路径没有文件名部分（例如根目录）。
    #[error("path has no file name: {0}")]
    NoFileName(String),
    /// 路径中含有 NUL 字节。
    #[error("path contains a NUL byte")]
    NulInPath,
    /// 期望相对路径，但收到了绝对路径（含 UNC/扩展长度前缀）。
    #[error("path must be relative: {0}")]
    AbsolutePath(String),
    /// 路径带盘符（例如 `C:\...` 或 `C:relative`）。
    #[error("path contains a drive prefix: {0}")]
    DrivePrefix(String),
    /// 路径段中含有 `:`（NTFS 备用数据流）。
    #[error("path contains a stream separator ':': {0}")]
    StreamSeparator(String),
    /// 路径段使用了 Windows 保留设备名（`CON`、`NUL`、`COM1` 等）。
    #[error("path uses a reserved device name: {0}")]
    ReservedDeviceName(String),
    /// 路径规范化后逃逸出允许的根目录，或含 `..` 段。
    #[error("path escapes the root directory: {0}")]
    PathEscapesRoot(String),
    /// 无法解析应用数据目录（环境变量缺失）。
    #[error("cannot resolve the data directory: {0}")]
    DataDirUnavailable(String),
    /// 文件不存在或不是普通文件。
    #[error("file not found: {0}")]
    NotFound(String),
    /// base URL 格式非法。
    #[error("invalid base URL: {0}")]
    InvalidUrl(String),
    /// host 被 URL 策略阻断（云元数据、回环等）。
    #[error("host is blocked by the URL policy: {0}")]
    BlockedHost(String),
    /// 密钥键非法（为空、过长或含不允许的字符）。
    #[error("invalid secret key: {0}")]
    InvalidSecretKey(String),
    /// 密钥信封（envelope）版本或编码不受支持。
    #[error("secret envelope is invalid: {0}")]
    InvalidEnvelope(String),
    /// 单实例名非法（为空、过长或含不允许的字符）。
    #[error("invalid instance name: {0}")]
    InvalidInstanceName(String),
    /// 当前平台不支持该能力。
    #[error("{0} is not supported on this platform")]
    Unsupported(&'static str),
    /// Windows API 调用失败，携带操作名与错误码。
    #[error("{operation} failed with Windows error code {code}")]
    Os {
        /// 失败的 Win32 API 名称。
        operation: &'static str,
        /// `GetLastError()` 返回的错误码。
        code: u32,
    },
    /// JSON 序列化/反序列化失败。
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    /// 文件系统 I/O 失败。
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
