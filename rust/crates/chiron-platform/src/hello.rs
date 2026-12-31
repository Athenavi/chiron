//! Windows Hello 用户在场确认（WinRT `UserConsentVerifier`）。
//!
//! 本模块只做一件事：请求 Windows 显示真实的 Hello 确认（PIN / 指纹 / 人脸），并如实报告
//! 系统给出的结果。它不读取、保存或传输任何生物特征数据，也不提供任何绕过 Hello 的路径。
//!
//! # 安全语义
//!
//! - 只有系统明确返回 `Verified` 才等价于通过；取消、重试耗尽、设备缺失/忙碌、策略禁用、
//!   用户未登记、WinRT 失败与超时一律按未验证处理（fail-closed）。调用方必须用
//!   [`HelloResult::is_verified`] 判断，不要用 `Ok(_)` 判断。
//! - 每次 [`WindowsHello::verify`] 都真实调用系统对话框；不缓存、不复用上一次的验证结果。
//! - 验证在明确的用户操作中发起；[`WindowsHello::verify`] 会阻塞调用线程直到用户完成或超时，
//!   在 UI 线程上调用时应交给后台阻塞线程（例如 `std::thread::spawn`）。
//! - 本模块不写日志；返回的结果与错误都不携带调用方传入的 `reason` 文本。
//!
//! # 窗口（HWND）
//!
//! `UserConsentVerifier.RequestVerificationAsync` 只面向 UWP；桌面应用必须使用
//! `IUserConsentVerifierInterop::RequestVerificationForWindowAsync(HWND, ...)`（`windows` crate 的
//! `Win32::System::WinRT` feature）。它需要**可见的 owner 窗口**：
//!
//! - 推荐用 [`WindowsHello::with_owner_hwnd`] 显式传入应用窗口句柄；
//! - 不传时使用调用瞬间的前台窗口（`GetForegroundWindow`），该窗口可能属于其他进程，UI 线程
//!   应优先显式注入；
//! - 句柄为空、不是有效窗口或不可见（例如锁屏/安全桌面）时不会弹出对话框，直接返回
//!   [`PlatformError::HelloUnavailable`]。
//!
//! # 结果与错误映射
//!
//! | 系统结果 | 本模块结果 |
//! | --- | --- |
//! | `Verified` | [`HelloResult::Verified`] |
//! | `DeviceNotPresent` / `DisabledByPolicy` / `DeviceBusy` | [`HelloResult::Unavailable`] |
//! | `NotConfiguredForUser` | [`HelloResult::NotEnrolled`] |
//! | `Canceled` | [`HelloResult::Cancelled`] |
//! | `RetriesExhausted` 或未知值 | [`HelloResult::Failed`] |
//! | 非 Windows | [`HelloResult::Unsupported`] |
//!
//! WinRT 激活/异步调用失败返回 [`PlatformError::WindowsRuntime`]（操作名 + HRESULT）；
//! 等待超过时限返回 [`PlatformError::HelloTimeout`]（并尽力取消系统操作）；没有可用窗口或
//! 完成通道异常返回 [`PlatformError::HelloUnavailable`]。
//!
//! 非 Windows 平台上 [`availability`] / [`verify`] 分别是
//! `Ok(HelloAvailability::Unsupported)` / `Ok(HelloResult::Unsupported)`，不调用任何系统 API。

use std::time::Duration;

#[cfg(any(windows, test))]
use std::sync::mpsc::{self, RecvTimeoutError};

use crate::PlatformError;

/// 默认等待时限（可用性查询与验证共用）。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// 未提供 `reason` 时显示在系统对话框中的默认文案。
#[cfg(any(windows, test))]
const DEFAULT_REASON: &str = "Confirm that you want to continue.";

/// 传给系统对话框的 `reason` 最大字符数，超出部分截断。
#[cfg(any(windows, test))]
const MAX_REASON_CHARS: usize = 200;

/// Windows Hello 设备的可用性（只读探测，不弹出任何 UI）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloAvailability {
    /// 当前用户已配置可用的 Hello 凭据（PIN / 指纹 / 人脸）。
    Available,
    /// 本机没有可用的验证设备（无 TPM、无生物识别、无摄像头/PIN 等）。
    DeviceNotPresent,
    /// 设备存在，但当前用户尚未登记 Hello 凭据（例如还没有设置 PIN）。
    NotConfiguredForUser,
    /// 被组策略/企业策略禁用。
    DisabledByPolicy,
    /// 验证设备正忙（例如其他验证正在进行）。
    DeviceBusy,
    /// 系统返回了本模块不认识的可用性值（fail-closed，视为不可用）。
    Unknown,
    /// 非 Windows 平台，不提供该能力。
    Unsupported,
}

impl HelloAvailability {
    /// 是否真正可用：只有 [`HelloAvailability::Available`] 为 `true`。
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

/// 一次 Windows Hello 验证的稳定结果。
///
/// 只有 [`HelloResult::Verified`] 表示通过；其余值都必须按拒绝处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelloResult {
    /// 系统确认了用户身份（PIN / 指纹 / 人脸）。
    Verified,
    /// 验证设备当前不可用（不存在、被策略禁用或正忙）。
    Unavailable,
    /// 当前用户还没有登记 Hello 凭据。
    NotEnrolled,
    /// 用户在系统对话框中取消。
    Cancelled,
    /// 系统报告验证失败（重试次数耗尽或未知结果）。
    Failed,
    /// 非 Windows 平台，不提供该能力。
    Unsupported,
}

impl HelloResult {
    /// 是否真正通过验证。只有 [`HelloResult::Verified`] 返回 `true`；其余（包括 `Failed`、
    /// `Unsupported`）都是未验证，调用方必须拒绝受保护的操作。
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }
}

/// 可注入的 Hello 验证器接口，便于上层在测试中替换成脚本化实现。
///
/// 实现必须遵守与 [`WindowsHello`] 相同的契约：只有系统/脚本明确确认时才返回 `Verified`，
/// 不缓存结果，不在错误中回显 `reason`。非 Windows 实现应返回 `Unsupported`。
pub trait HelloVerifier: Send + Sync {
    /// 查询可用性，不弹出 UI。
    fn availability(&self) -> Result<HelloAvailability, PlatformError>;

    /// 请求一次验证（阻塞直到完成、失败或超时）。
    ///
    /// 只有返回 `Ok(HelloResult::Verified)` 才表示通过。
    fn verify(&self, reason: &str) -> Result<HelloResult, PlatformError>;

    /// 是否可用：仅当可用性查询成功且为 [`HelloAvailability::Available`] 时为 `true`。
    fn is_available(&self) -> bool {
        matches!(self.availability(), Ok(HelloAvailability::Available))
    }
}

/// Windows Hello 验证器（带超时与可选 owner 窗口）。
///
/// 实例只保存配置（超时、显式 HWND），不保存任何验证结果。可在任意线程创建与调用；
/// 每次 [`verify`](Self::verify) 都是一次独立的系统调用。
#[derive(Debug, Clone)]
pub struct WindowsHello {
    timeout: Duration,
    owner_hwnd: Option<isize>,
}

impl WindowsHello {
    /// 使用默认超时（[`DEFAULT_TIMEOUT`]）和“当前前台窗口”作为 owner 创建验证器。
    pub const fn new() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            owner_hwnd: None,
        }
    }

    /// 设置单次验证的等待时限。零时长表示立即超时（不会调用系统 UI），用于 fail-closed。
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 显式指定 Hello 对话框的 owner 窗口（原始 `HWND` 值）。
    ///
    /// 该窗口必须是有效且可见的窗口；无效/不可见时验证直接失败，不会弹窗。
    pub fn with_owner_hwnd(mut self, hwnd: isize) -> Self {
        self.owner_hwnd = Some(hwnd);
        self
    }

    /// 当前等待时限。
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// 当前显式指定的 owner 窗口句柄（若有）。
    pub const fn owner_hwnd(&self) -> Option<isize> {
        self.owner_hwnd
    }

    /// 查询 Hello 可用性（只读，不弹出 UI，但会阻塞直到查询完成或超时；通常立即返回）。
    ///
    /// # 错误
    ///
    /// WinRT 调用失败返回 [`PlatformError::WindowsRuntime`]；等待可用性结果超时返回
    /// [`PlatformError::HelloTimeout`]。非 Windows 返回 `Ok(HelloAvailability::Unsupported)`。
    pub fn availability(&self) -> Result<HelloAvailability, PlatformError> {
        #[cfg(windows)]
        {
            platform::availability(self.timeout)
        }
        #[cfg(not(windows))]
        {
            Ok(HelloAvailability::Unsupported)
        }
    }

    /// 请求一次 Windows Hello 验证，阻塞当前线程直到用户完成或超时。
    ///
    /// 这是唯一会把 `reason` 交给系统的位置（显示在系统对话框中）；结果与错误不会回显它。
    /// 必须在明确的用户操作中调用；UI 线程应把它移到后台阻塞线程。
    ///
    /// # 错误
    ///
    /// - [`PlatformError::WindowsRuntime`]：WinRT 激活或异步调用失败（含 HRESULT）。
    /// - [`PlatformError::HelloTimeout`]：等待超过时限（已尽力取消系统操作，按未验证处理）。
    /// - [`PlatformError::HelloUnavailable`]：没有可用/可见的 owner 窗口，或完成通道异常。
    ///
    /// 非 Windows 返回 `Ok(HelloResult::Unsupported)`。
    pub fn verify(&self, reason: &str) -> Result<HelloResult, PlatformError> {
        #[cfg(windows)]
        {
            platform::verify(self.timeout, self.owner_hwnd, reason)
        }
        #[cfg(not(windows))]
        {
            let _ = reason;
            Ok(HelloResult::Unsupported)
        }
    }
}

impl Default for WindowsHello {
    fn default() -> Self {
        Self::new()
    }
}

impl HelloVerifier for WindowsHello {
    fn availability(&self) -> Result<HelloAvailability, PlatformError> {
        WindowsHello::availability(self)
    }

    fn verify(&self, reason: &str) -> Result<HelloResult, PlatformError> {
        WindowsHello::verify(self, reason)
    }
}

/// 查询本机 Windows Hello 可用性（只读，使用默认超时与前台窗口）。
///
/// 等价于 `WindowsHello::new().availability()`。
pub fn availability() -> Result<HelloAvailability, PlatformError> {
    WindowsHello::new().availability()
}

/// 本机 Windows Hello 是否可用；任何失败（包括非 Windows、WinRT 错误）都返回 `false`。
///
/// 这只是 UI 展示/降级判断，不是安全闸门；真正的授权必须看 [`verify`] 的
/// [`HelloResult::Verified`]。
pub fn is_available() -> bool {
    matches!(availability(), Ok(HelloAvailability::Available))
}

/// 请求一次 Windows Hello 验证（使用默认超时与当前前台窗口）。
///
/// 等价于 `WindowsHello::new().verify(reason)`。阻塞调用：请从明确的用户操作发起，
/// UI 线程应把它放到后台阻塞线程。桌面 UI 推荐改用
/// `WindowsHello::new().with_owner_hwnd(...)` 显式传入自己的窗口。
pub fn verify(reason: &str) -> Result<HelloResult, PlatformError> {
    WindowsHello::new().verify(reason)
}

/// 把 WinRT 可用性枚举值映射为稳定枚举；未知值一律视为不可用。
#[cfg(any(windows, test))]
fn availability_from_code(code: i32) -> HelloAvailability {
    match code {
        0 => HelloAvailability::Available,
        1 => HelloAvailability::DeviceNotPresent,
        2 => HelloAvailability::NotConfiguredForUser,
        3 => HelloAvailability::DisabledByPolicy,
        4 => HelloAvailability::DeviceBusy,
        _ => HelloAvailability::Unknown,
    }
}

/// 把 WinRT 验证结果枚举值映射为稳定结果；只有 `Verified`（0）算通过。
#[cfg(any(windows, test))]
fn verification_from_code(code: i32) -> HelloResult {
    match code {
        0 => HelloResult::Verified,
        // DeviceNotPresent / DisabledByPolicy / DeviceBusy
        1 | 3 | 4 => HelloResult::Unavailable,
        // NotConfiguredForUser
        2 => HelloResult::NotEnrolled,
        // RetriesExhausted 或未知值
        5 => HelloResult::Failed,
        // Canceled
        6 => HelloResult::Cancelled,
        _ => HelloResult::Failed,
    }
}

/// 规整要显示在系统对话框里的文案：去首尾空白、空串用默认文案、限制字符数。
#[cfg(any(windows, test))]
fn normalized_reason(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return DEFAULT_REASON.to_owned();
    }
    trimmed.chars().take(MAX_REASON_CHARS).collect()
}

/// `Duration` 转毫秒（饱和，不 panic）。
#[cfg(any(windows, test))]
fn timeout_millis(timeout: Duration) -> u64 {
    u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)
}

/// 等待异步验证的完成消息，超时则取消并 fail-closed。
///
/// 与 WinRT 解耦的纯逻辑，便于在任意平台测试超时/断连/错误传播。
#[cfg(any(windows, test))]
fn wait_for_completion<T>(
    receiver: &mpsc::Receiver<Result<T, PlatformError>>,
    timeout: Duration,
    operation: &'static str,
    on_timeout: impl FnOnce(),
) -> Result<T, PlatformError> {
    match receiver.recv_timeout(timeout) {
        Ok(outcome) => outcome,
        Err(RecvTimeoutError::Timeout) => {
            on_timeout();
            Err(PlatformError::HelloTimeout {
                timeout_ms: timeout_millis(timeout),
            })
        }
        Err(RecvTimeoutError::Disconnected) => Err(PlatformError::HelloUnavailable(format!(
            "{operation} finished without reporting a result"
        ))),
    }
}

#[cfg(windows)]
mod platform {
    //! 桌面 `UserConsentVerifier` 绑定：可用性查询 + `IUserConsentVerifierInterop` 验证。

    use core::ffi::c_void;
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::IUserConsentVerifierInterop;
    use windows::core::{Error, HSTRING, RuntimeType};
    use windows_future::IAsyncOperation;

    use super::{
        HelloAvailability, HelloResult, availability_from_code, normalized_reason,
        verification_from_code, wait_for_completion,
    };
    use crate::PlatformError;

    /// 可用性查询的操作名（错误中只出现操作名与 HRESULT）。
    const OP_AVAILABILITY: &str = "UserConsentVerifier::CheckAvailabilityAsync";
    /// 验证调用的操作名（错误中只出现操作名与 HRESULT）。
    const OP_VERIFY: &str = "UserConsentVerifierInterop::RequestVerificationForWindowAsync";

    /// 只读探测：`CheckAvailabilityAsync`，不弹出任何 UI。
    pub(super) fn availability(timeout: Duration) -> Result<HelloAvailability, PlatformError> {
        let operation = UserConsentVerifier::CheckAvailabilityAsync()
            .map_err(|error| runtime_error(OP_AVAILABILITY, &error))?;
        let value = await_result(&operation, timeout, OP_AVAILABILITY)?;
        Ok(availability_from_code(value.0))
    }

    /// 在明确的用户操作里调用：通过桌面互操作接口弹出系统 Hello 对话框并等待结果。
    pub(super) fn verify(
        timeout: Duration,
        owner_hwnd: Option<isize>,
        reason: &str,
    ) -> Result<HelloResult, PlatformError> {
        // 零时限不下发系统调用，避免弹出对话框后立刻“超时”。
        if timeout.is_zero() {
            return Err(PlatformError::HelloTimeout { timeout_ms: 0 });
        }
        let hwnd = resolve_owner_hwnd(owner_hwnd)?;
        let message = HSTRING::from(normalized_reason(reason));
        // `UserConsentVerifier` 的激活工厂同时实现桌面互操作接口
        // `IUserConsentVerifierInterop`（IID 39E050C3-4E74-441A-8DC0-B81104DF949C）。
        let interop: IUserConsentVerifierInterop =
            windows::core::factory::<UserConsentVerifier, IUserConsentVerifierInterop>()
                .map_err(|error| runtime_error(OP_VERIFY, &error))?;
        // SAFETY: `hwnd` 已在上面验证为非空、有效且可见的窗口；`interop` 是
        // `UserConsentVerifier` 的激活工厂并已成功 QI 到文档化的桌面互操作接口；返回的异步
        // 操作由本函数持有并在下面等待。`message` 在整个调用期间存活。
        let operation: IAsyncOperation<UserConsentVerificationResult> =
            unsafe { interop.RequestVerificationForWindowAsync(HWND(hwnd), &message) }
                .map_err(|error| runtime_error(OP_VERIFY, &error))?;
        let value = await_result(&operation, timeout, OP_VERIFY)?;
        Ok(verification_from_code(value.0))
    }

    /// 解析 owner 窗口：显式 HWND 优先，否则取当前前台窗口；无效/不可见一律 fail-closed。
    fn resolve_owner_hwnd(owner_hwnd: Option<isize>) -> Result<*mut c_void, PlatformError> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, IsWindow, IsWindowVisible,
        };

        let (hwnd, explicit) = match owner_hwnd {
            Some(raw) => {
                if raw == 0 {
                    return Err(PlatformError::HelloUnavailable(
                        "owner HWND is null".to_owned(),
                    ));
                }
                (raw as *mut c_void, true)
            }
            None => {
                // SAFETY: 无参数、只读地查询当前前台窗口句柄。
                (unsafe { GetForegroundWindow() }, false)
            }
        };
        if hwnd.is_null() {
            return Err(PlatformError::HelloUnavailable(
                "there is no foreground window to own the Windows Hello prompt".to_owned(),
            ));
        }
        // SAFETY: `hwnd` 要么是调用方传入的句柄，要么是系统返回的前台窗口句柄；这里只把它
        // 传给只读的窗口谓词，不解引用、不要求额外生命周期保证。
        let (is_window, is_visible) = unsafe { (IsWindow(hwnd), IsWindowVisible(hwnd)) };
        if is_window == 0 {
            return Err(PlatformError::HelloUnavailable(if explicit {
                "owner HWND is not a valid window".to_owned()
            } else {
                "foreground window is not a valid window".to_owned()
            }));
        }
        if is_visible == 0 {
            return Err(PlatformError::HelloUnavailable(if explicit {
                "owner HWND is not visible".to_owned()
            } else {
                "foreground window is not visible".to_owned()
            }));
        }
        Ok(hwnd)
    }

    /// 等待 WinRT 异步操作完成；超时则调用 `Cancel` 并返回 [`PlatformError::HelloTimeout`]。
    fn await_result<T>(
        operation: &IAsyncOperation<T>,
        timeout: Duration,
        name: &'static str,
    ) -> Result<T, PlatformError>
    where
        T: RuntimeType + Clone + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel::<Result<T, PlatformError>>();
        // 完成回调由 windows-future 实现为 agile handler，可从任意线程投递，不依赖调用线程
        // 的消息循环；`when` 对已完成的操作会立即调用回调。
        operation
            .when(move |result| {
                let _ = sender.send(result.map_err(|error| PlatformError::WindowsRuntime {
                    operation: name,
                    code: error.code().0,
                }));
            })
            .map_err(|error| runtime_error(name, &error))?;
        wait_for_completion(&receiver, timeout, name, || {
            // 尽力取消系统操作；无论是否成功，调用方得到的都是超时错误，不会变成 Verified。
            let _ = operation.Cancel();
        })
    }

    fn runtime_error(operation: &'static str, error: &Error) -> PlatformError {
        PlatformError::WindowsRuntime {
            operation,
            code: error.code().0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn availability_codes_map_truthfully_and_fail_closed() {
        assert_eq!(availability_from_code(0), HelloAvailability::Available);
        assert_eq!(
            availability_from_code(1),
            HelloAvailability::DeviceNotPresent
        );
        assert_eq!(
            availability_from_code(2),
            HelloAvailability::NotConfiguredForUser
        );
        assert_eq!(
            availability_from_code(3),
            HelloAvailability::DisabledByPolicy
        );
        assert_eq!(availability_from_code(4), HelloAvailability::DeviceBusy);
        for code in [-1, 5, 99, i32::MIN, i32::MAX] {
            assert_eq!(
                availability_from_code(code),
                HelloAvailability::Unknown,
                "unknown availability code {code} must not be treated as available"
            );
        }
    }

    #[test]
    fn only_available_counts_as_available() {
        assert!(HelloAvailability::Available.is_available());
        for state in [
            HelloAvailability::DeviceNotPresent,
            HelloAvailability::NotConfiguredForUser,
            HelloAvailability::DisabledByPolicy,
            HelloAvailability::DeviceBusy,
            HelloAvailability::Unknown,
            HelloAvailability::Unsupported,
        ] {
            assert!(!state.is_available(), "{state:?} must not be available");
        }
    }

    #[test]
    fn verification_codes_classify_every_outcome() {
        assert_eq!(verification_from_code(0), HelloResult::Verified);
        // DeviceNotPresent / DisabledByPolicy / DeviceBusy
        assert_eq!(verification_from_code(1), HelloResult::Unavailable);
        assert_eq!(verification_from_code(3), HelloResult::Unavailable);
        assert_eq!(verification_from_code(4), HelloResult::Unavailable);
        // NotConfiguredForUser
        assert_eq!(verification_from_code(2), HelloResult::NotEnrolled);
        // RetriesExhausted
        assert_eq!(verification_from_code(5), HelloResult::Failed);
        // Canceled
        assert_eq!(verification_from_code(6), HelloResult::Cancelled);
    }

    #[test]
    fn verification_codes_never_turn_non_verified_into_success() {
        for code in [1, 2, 3, 4, 5, 6, 7, 99, -1, i32::MIN, i32::MAX] {
            let result = verification_from_code(code);
            assert_ne!(result, HelloResult::Verified, "code {code}");
            assert!(!result.is_verified(), "code {code} must not verify");
        }
    }

    #[test]
    fn only_the_verified_variant_is_success() {
        assert!(HelloResult::Verified.is_verified());
        for result in [
            HelloResult::Unavailable,
            HelloResult::NotEnrolled,
            HelloResult::Cancelled,
            HelloResult::Failed,
            HelloResult::Unsupported,
        ] {
            assert!(!result.is_verified(), "{result:?} must be rejected");
        }
    }

    #[test]
    fn reason_is_trimmed_defaulted_and_bounded() {
        assert_eq!(normalized_reason(""), DEFAULT_REASON);
        assert_eq!(normalized_reason("   \t\n "), DEFAULT_REASON);
        assert_eq!(normalized_reason("  Confirm payment  "), "Confirm payment");

        let long_ascii = "a".repeat(MAX_REASON_CHARS + 50);
        assert_eq!(
            normalized_reason(&long_ascii).chars().count(),
            MAX_REASON_CHARS
        );

        // 多字节字符必须在字符边界截断，不能按字节切。
        let long_unicode = "猫".repeat(MAX_REASON_CHARS + 10);
        let normalized = normalized_reason(&long_unicode);
        assert_eq!(normalized.chars().count(), MAX_REASON_CHARS);
        assert!(normalized.chars().all(|ch| ch == '猫'));
    }

    #[test]
    fn completion_before_timeout_is_returned_without_cancelling() {
        let (sender, receiver) = mpsc::channel::<Result<HelloResult, PlatformError>>();
        sender.send(Ok(HelloResult::Cancelled)).unwrap();
        let cancelled = AtomicBool::new(false);
        let outcome =
            wait_for_completion(&receiver, Duration::from_secs(5), "test-operation", || {
                cancelled.store(true, Ordering::SeqCst);
            });
        assert!(matches!(outcome, Ok(HelloResult::Cancelled)));
        assert!(!cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn timeout_cancels_and_is_fail_closed() {
        // 发送端保持存活，确保是“超时”而不是“断连”。
        let (_sender, receiver) = mpsc::channel::<Result<HelloResult, PlatformError>>();
        let cancelled = AtomicBool::new(false);
        let outcome = wait_for_completion(
            &receiver,
            Duration::from_millis(25),
            "test-operation",
            || {
                cancelled.store(true, Ordering::SeqCst);
            },
        );
        match outcome {
            Err(PlatformError::HelloTimeout { timeout_ms }) => assert_eq!(timeout_ms, 25),
            other => panic!("expected HelloTimeout, got {other:?}"),
        }
        assert!(
            cancelled.load(Ordering::SeqCst),
            "timeout must cancel the request"
        );
    }

    #[test]
    fn dropped_completion_is_failure_not_success() {
        let (sender, receiver) = mpsc::channel::<Result<HelloResult, PlatformError>>();
        drop(sender);
        let outcome =
            wait_for_completion(&receiver, Duration::from_secs(5), "test-operation", || {
                panic!("disconnect must not be reported as a timeout")
            });
        assert!(
            matches!(&outcome, Err(PlatformError::HelloUnavailable(_))),
            "unexpected outcome: {outcome:?}"
        );
    }

    #[test]
    fn system_errors_propagate_unchanged() {
        let (sender, receiver) = mpsc::channel::<Result<HelloResult, PlatformError>>();
        sender
            .send(Err(PlatformError::WindowsRuntime {
                operation: "UserConsentVerifierInterop::RequestVerificationForWindowAsync",
                code: -2147024891,
            }))
            .unwrap();
        let outcome = wait_for_completion(&receiver, Duration::from_secs(5), "test", || {});
        assert!(matches!(
            outcome,
            Err(PlatformError::WindowsRuntime {
                operation: "UserConsentVerifierInterop::RequestVerificationForWindowAsync",
                code: -2147024891
            })
        ));

        let text = PlatformError::WindowsRuntime {
            operation: "UserConsentVerifierInterop::RequestVerificationForWindowAsync",
            code: -2147024891,
        }
        .to_string();
        assert!(text.contains("0x80070005"), "unexpected error text: {text}");
    }

    #[test]
    fn failures_do_not_echo_the_reason() {
        const SECRET: &str = "reason-that-must-not-leak-pin-4821";

        // 零时限（Windows）与 Unsupported（非 Windows）都不会真正调用 Hello UI。
        let outcome = WindowsHello::new()
            .with_timeout(Duration::ZERO)
            .verify(SECRET);
        #[cfg(not(windows))]
        assert!(matches!(outcome, Ok(HelloResult::Unsupported)));
        #[cfg(windows)]
        assert!(matches!(
            &outcome,
            Err(PlatformError::HelloTimeout { timeout_ms: 0 })
        ));
        if let Err(error) = &outcome {
            assert!(!error.to_string().contains(SECRET));
            assert!(!format!("{error:?}").contains(SECRET));
        }

        let (sender, receiver) = mpsc::channel::<Result<HelloResult, PlatformError>>();
        sender
            .send(Err(PlatformError::HelloTimeout { timeout_ms: 10 }))
            .unwrap();
        let error = wait_for_completion(&receiver, Duration::from_secs(5), "test", || {})
            .expect_err("an error must stay an error");
        assert!(!error.to_string().contains(SECRET));
        assert!(!format!("{error:?}").contains(SECRET));
    }

    #[cfg(not(windows))]
    #[test]
    fn off_windows_is_unsupported_and_never_verified() {
        assert!(matches!(
            availability(),
            Ok(HelloAvailability::Unsupported)
        ));
        assert!(!is_available());
        assert!(matches!(
            verify("confirm"),
            Ok(HelloResult::Unsupported)
        ));
        assert!(matches!(
            WindowsHello::new()
                .with_owner_hwnd(1234)
                .with_timeout(Duration::from_secs(1))
                .verify("confirm"),
            Ok(HelloResult::Unsupported)
        ));
        let verifier: &dyn HelloVerifier = &WindowsHello::new();
        assert!(matches!(
            verifier.availability(),
            Ok(HelloAvailability::Unsupported)
        ));
        assert!(!verifier.is_available());
    }

    #[cfg(windows)]
    #[test]
    fn invalid_owner_window_fails_closed_without_a_dialog() {
        for hwnd in [0isize, 1] {
            let outcome = WindowsHello::new()
                .with_owner_hwnd(hwnd)
                .verify("this must not show a Windows Hello dialog");
            assert!(
                matches!(&outcome, Err(PlatformError::HelloUnavailable(_))),
                "hwnd {hwnd} should be rejected before any Hello call: {outcome:?}"
            );
        }
    }

    /// 真实可用性探测（只读、不弹 UI）：不要求本机有 Hello，但要求结果与平台契约一致。
    ///
    /// 非 Windows 必须是 `Unsupported`；Windows 上若 WinRT 查询本身失败，测试只记录（fail-closed
    /// 返回 `false`），不伪造任何可用/已验证结论。
    #[test]
    fn real_availability_probe_is_truthful() {
        match availability() {
            Ok(reported) => {
                #[cfg(not(windows))]
                assert_eq!(reported, HelloAvailability::Unsupported);
                #[cfg(windows)]
                assert_ne!(
                    reported,
                    HelloAvailability::Unsupported,
                    "Windows availability must come from WinRT, not the non-Windows stub"
                );
                assert_eq!(
                    is_available(),
                    reported == HelloAvailability::Available,
                    "is_available must agree with the real availability value"
                );
                println!("Windows Hello availability probe: {reported:?}");
            }
            Err(error) => {
                #[cfg(not(windows))]
                panic!("off-windows availability must be Ok(Unsupported), got {error}");
                #[cfg(windows)]
                {
                    println!("Windows Hello availability probe failed (fail-closed): {error}");
                    assert!(
                        !is_available(),
                        "a failed availability probe must not report available"
                    );
                }
            }
        }
    }

    /// 脚本化验证器：只用于证明注入接口的逐次调用与结果直传，不代表真实 Hello。
    struct ScriptedVerifier {
        replies: Mutex<Vec<Result<HelloResult, PlatformError>>>,
        calls: AtomicUsize,
    }

    impl HelloVerifier for ScriptedVerifier {
        fn availability(&self) -> Result<HelloAvailability, PlatformError> {
            Ok(HelloAvailability::NotConfiguredForUser)
        }

        fn verify(&self, _reason: &str) -> Result<HelloResult, PlatformError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.replies
                .lock()
                .expect("scripted replies lock")
                .remove(0)
        }
    }

    #[test]
    fn injected_verifier_results_pass_through_without_caching() {
        let fake = ScriptedVerifier {
            replies: Mutex::new(vec![
                Ok(HelloResult::Cancelled),
                Ok(HelloResult::Unavailable),
                Ok(HelloResult::NotEnrolled),
                Ok(HelloResult::Failed),
                Ok(HelloResult::Unsupported),
                Err(PlatformError::WindowsRuntime {
                    operation: "scripted",
                    code: -1,
                }),
            ]),
            calls: AtomicUsize::new(0),
        };
        let verifier: &dyn HelloVerifier = &fake;
        assert!(!verifier.is_available());

        let expected_results = [
            HelloResult::Cancelled,
            HelloResult::Unavailable,
            HelloResult::NotEnrolled,
            HelloResult::Failed,
            HelloResult::Unsupported,
        ];
        for expected in expected_results {
            let outcome = verifier.verify("reason").expect("scripted success result");
            assert_eq!(outcome, expected);
            assert!(!outcome.is_verified());
        }
        assert!(matches!(
            verifier.verify("reason"),
            Err(PlatformError::WindowsRuntime {
                operation: "scripted",
                code: -1
            })
        ));
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            6,
            "every verify call must reach the verifier (no result caching)"
        );
    }

    /// 手动真实验证冒烟测试，默认忽略：
    /// `cargo test -p chiron-platform windows_hello_smoke_attempt -- --ignored --nocapture`
    ///
    /// 会阻塞在真实的 Windows Hello 对话框上；打印系统给出的真实结果，不断言成功（本机可能
    /// 未配置 Hello 或取消）。`Verified` 只有在用户真的完成系统验证时才会出现。
    #[cfg(windows)]
    #[test]
    #[ignore = "manual smoke test: blocks on the real Windows Hello dialog"]
    fn windows_hello_smoke_attempt() {
        let verifier = WindowsHello::new().with_timeout(Duration::from_secs(120));
        match verifier.availability() {
            Ok(state) => println!("availability: {state:?}"),
            Err(error) => println!("availability error: {error}"),
        }
        match verifier.verify("Chiron Windows Hello manual smoke test") {
            Ok(result) => println!(
                "verify result: {result:?} (is_verified={})",
                result.is_verified()
            ),
            Err(error) => println!("verify error: {error}"),
        }
    }
}
