//! Chiron 的 OS 平台能力基础设施。
//!
//! 本 crate 只提供不依赖 UI 的平台能力，供 `chiron-desktop` / `chiron-engine` 等上层 crate 使用：
//!
//! - [`paths`]：应用数据目录解析、`safe_join` 路径守卫、原子写入与损坏文件备份；
//! - [`url_policy`]：出站 base URL 校验与云元数据地址阻断（SSRF 基础防线）；
//! - [`secret`]：敏感数据保护接口，Windows 上由 DPAPI 实现；
//! - [`single_instance`]：基于独占 lock 文件的单实例守卫；
//! - [`tray`]：Windows 托盘图标、未读角标、tooltip、原生菜单与回调事件解码；
//! - [`notify`]：Windows 原生 toast 投递、通知去重与未读计数纯逻辑。
//! - [`hello`]：Windows Hello 用户在场确认（WinRT `UserConsentVerifier`）；只有系统明确返回
//!   `Verified` 才算通过，超时/窗口不可见/取消一律 fail-closed。
//! - [`hotkey`]：全局快捷键解析、Windows `RegisterHotKey` 消息线程、事件通道与注销守卫。
//!
//! 非 Windows 平台保留可编译的 stub：路径、URL 与单实例逻辑与平台无关，
//! 仅 [`secret::DpapiSecretStore`]、[`tray::TrayService`] 与 [`notify::NativeNotifier`]
//! 在非 Windows 上返回明确错误。

pub mod hello;
pub mod hotkey;
pub mod notify;
pub mod paths;
pub mod secret;
pub mod single_instance;
pub mod tray;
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
    /// 托盘配置或参数非法（tooltip、菜单、图标源、回调消息等）。
    #[error("invalid tray configuration: {0}")]
    InvalidTrayConfig(String),
    /// 在创建托盘服务的 UI 线程之外调用了托盘方法。
    #[error("tray service must be used on the UI thread that created it")]
    TrayThreadMismatch,
    /// 通知内容或参数非法。
    #[error("invalid notification: {0}")]
    InvalidNotification(String),
    /// 系统通知当前不可用（被用户/组策略禁用，或应用未注册 AUMID）。
    #[error("notifications are unavailable: {0}")]
    NotificationsUnavailable(String),
    /// Windows Hello 验证无法发起（没有可用/可见的 owner 窗口，或完成通道异常）。
    ///
    /// 调用方必须按未验证处理（fail-closed）。
    #[error("windows hello cannot start verification: {0}")]
    HelloUnavailable(String),
    /// Windows Hello 验证在时限内没有得到结果。
    ///
    /// 已尽力取消系统操作；调用方必须按未验证处理（fail-closed）。
    #[error("windows hello verification timed out after {timeout_ms} ms")]
    HelloTimeout {
        /// 等待的毫秒数。
        timeout_ms: u64,
    },
    /// Windows Runtime（WinRT）调用失败，携带操作名与 HRESULT。
    #[error("{operation} failed with Windows Runtime HRESULT 0x{code:08X}")]
    WindowsRuntime {
        /// 失败的 WinRT 操作名。
        operation: &'static str,
        /// HRESULT。
        code: i32,
    },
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
