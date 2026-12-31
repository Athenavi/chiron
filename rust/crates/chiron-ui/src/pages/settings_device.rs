//! 设备桥 / CUA 的 Settings 状态 DTO、只读数据源注入与三语展示模型（P0-3）。
//!
//! 约束：
//! - 只展示宿主注入的真实快照；没有 source 时显示“此构建未提供设备状态”，不猜测在线；
//! - [`DeviceBridgeSnapshot`] 只包含状态、能力与标识字段，**没有** token、票据、私钥或本地路径；
//! - 读取是同步的内存读取（桌面宿主读 watch 通道当前值），不发网络请求、不阻塞 UI；
//! - 文案在本模块内三语维护，不改共享 `i18n.rs`。

use std::sync::{Arc, Mutex};

use crate::i18n::Lang;

// ---------------------------------------------------------------------------
// 状态 DTO
// ---------------------------------------------------------------------------

/// 当前进程的连接模式。local 模式不启用设备桥。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DeviceBridgeMode {
    /// 本地模式（内嵌网关）；`CHIRON_DEVICE_FS` / `CHIRON_CUA` 不会启动设备桥。
    #[default]
    Local,
    /// 远程模式；仅当显式 opt-in 时才会启动设备桥。
    Remote,
}

/// 设备桥后台线程的阶段（映射自桌面宿主的 `BridgePhase`，不含秘密）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DeviceBridgePhase {
    /// 桥线程未启动（未 opt-in、未配置或仅内存占位）。
    #[default]
    NotStarted,
    /// 已启动，正在解析身份/工作区并准备连接。
    Starting,
    /// 已启动但没有可用的登录会话，不会发起网络请求。
    NotSignedIn,
    /// 正在换取票据并建立 WebSocket。
    Connecting,
    /// 服务器已接受 `ready`，当前在线。
    Online,
    /// 连接失败，按退避策略重试。
    Retrying {
        /// 第几次连续重试。
        attempt: u32,
        /// 下一次重试前的等待毫秒数。
        delay_ms: u64,
    },
    /// 本设备已被服务器撤销；等待新的登录会话。
    Revoked,
    /// 票据或握手鉴权被拒绝；等待新的登录会话。
    Unauthorized,
    /// 服务器/协议不兼容。
    Incompatible,
    /// 已有更新的连接替换了本连接。
    Replaced,
    /// 桌面配置在运行中发生变化，需要重启。
    ConfigChanged,
    /// 启动或运行失败；`reason` 是稳定原因码。
    Failed {
        /// 稳定原因码（如 `device_bridge_spawn_failed`）。
        reason: String,
    },
    /// 已在启动阶段停止。
    Stopped,
}

/// 宿主注入的真实设备桥状态快照（只读、无秘密）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeviceBridgeSnapshot {
    /// 连接模式；[`DeviceBridgeMode::Local`] 时其余字段均为“未启用”。
    pub mode: DeviceBridgeMode,
    /// 启动时 `CHIRON_DEVICE_FS=1` 是否生效（工作区只读共享 opt-in）。
    pub fs_opt_in: bool,
    /// 启动时 `CHIRON_CUA=1` 是否生效（本地 CUA opt-in）。
    pub cua_opt_in: bool,
    /// 设备桥后台线程是否已在本进程启动。
    pub bridge_started: bool,
    /// 设备桥当前阶段。
    pub phase: DeviceBridgePhase,
    /// 当前服务器受众（规范化 origin）；不是账号名、token 或私钥。
    pub audience: Option<String>,
    /// 设备桥的本机设备 id；不是私钥或密钥材料。
    pub device_id: Option<String>,
    /// 设备桥已对外声明的操作能力（如 `fs.list`、`fs.read`、`cua.list`、`cua.call`）。
    pub capabilities: Vec<String>,
    /// 本机 CUA 执行器当前是否可用（满足 opt-in、驱动校验与本机同意界面）。
    pub cua_available: bool,
    /// CUA 可用/不可用的稳定原因码。
    pub cua_reason: Option<String>,
    /// 工作区根是否已映射并开放（只读）。
    pub workspace_open: bool,
    /// 已开放工作区的 root id（如 `workspace`）；不是本地路径。
    pub root_id: Option<String>,
    /// 最近一次错误的稳定原因码（不含 token、票据、私钥或路径）。
    pub last_error: Option<String>,
}

/// 面向用户的整体状态，由快照按固定规则计算，不凭空推断在线。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceBridgeSummary {
    /// 本地模式不启用设备桥。
    LocalMode,
    /// 远程模式但未满足 opt-in；设备桥未启动。
    Disabled,
    /// 已 opt-in，桥线程启动中。
    Starting,
    /// 已启动但等待登录。
    WaitingForSignIn,
    /// 正在连接服务器。
    Connecting,
    /// 服务器已接受并在线。
    Connected,
    /// 连接失败，正在重试。
    Retrying,
    /// 设备已被撤销。
    Revoked,
    /// 鉴权被拒绝（未授权）。
    Unauthorized,
    /// 服务器或协议不兼容。
    Incompatible,
    /// 已被新连接替换。
    Replaced,
    /// 配置变化，需要重启。
    RestartRequired,
    /// 已停止。
    Stopped,
    /// 启动或运行失败。
    Failed,
    /// 已 opt-in 但桥尚未启动，也没有失败记录。
    NotStarted,
}

impl DeviceBridgeSnapshot {
    /// 按快照计算整体状态；只有 `bridge_started == true` 且阶段为在线时才会给出
    /// [`DeviceBridgeSummary::Connected`]。
    pub fn summary(&self) -> DeviceBridgeSummary {
        if self.mode == DeviceBridgeMode::Local {
            return DeviceBridgeSummary::LocalMode;
        }
        if !self.bridge_started {
            return match &self.phase {
                DeviceBridgePhase::Failed { .. } => DeviceBridgeSummary::Failed,
                _ if !(self.fs_opt_in || (self.cua_opt_in && self.cua_available)) => {
                    DeviceBridgeSummary::Disabled
                }
                _ => DeviceBridgeSummary::NotStarted,
            };
        }
        match &self.phase {
            DeviceBridgePhase::NotStarted => DeviceBridgeSummary::NotStarted,
            DeviceBridgePhase::Starting => DeviceBridgeSummary::Starting,
            DeviceBridgePhase::NotSignedIn => DeviceBridgeSummary::WaitingForSignIn,
            DeviceBridgePhase::Connecting => DeviceBridgeSummary::Connecting,
            DeviceBridgePhase::Online => DeviceBridgeSummary::Connected,
            DeviceBridgePhase::Retrying { .. } => DeviceBridgeSummary::Retrying,
            DeviceBridgePhase::Revoked => DeviceBridgeSummary::Revoked,
            DeviceBridgePhase::Unauthorized => DeviceBridgeSummary::Unauthorized,
            DeviceBridgePhase::Incompatible => DeviceBridgeSummary::Incompatible,
            DeviceBridgePhase::Replaced => DeviceBridgeSummary::Replaced,
            DeviceBridgePhase::ConfigChanged => DeviceBridgeSummary::RestartRequired,
            DeviceBridgePhase::Failed { .. } => DeviceBridgeSummary::Failed,
            DeviceBridgePhase::Stopped => DeviceBridgeSummary::Stopped,
        }
    }
}

// ---------------------------------------------------------------------------
// 数据源注入（进程级一次安装；页面实例注入优先）
// ---------------------------------------------------------------------------

/// 宿主提供的设备桥状态来源。
///
/// 实现必须**同步且立即返回**（只读当前内存快照/watch 通道，不发起网络请求、不阻塞等待、
/// 不启动设备桥），并且只返回无秘密的 [`DeviceBridgeSnapshot`]。返回 `Err` 时页面显示
/// 本地化错误，不推断在线或能力。
pub trait DeviceBridgeStatusSource: Send + Sync {
    /// 读取最近一次真实状态快照。
    fn snapshot(&self) -> Result<DeviceBridgeSnapshot, String>;
}

/// 进程级安装槽已被占用。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatusSourceInstallError {
    /// 已经安装过一个状态源；首次安装保持不变。
    AlreadyInstalled,
}

impl std::fmt::Display for DeviceStatusSourceInstallError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyInstalled => {
                formatter.write_str("a device status source is already installed for this process")
            }
        }
    }
}

impl std::error::Error for DeviceStatusSourceInstallError {}

/// 桌面宿主在打开 Settings 前注入的进程级状态源。
///
/// 语义：**首次安装生效**。重复调用返回 [`DeviceStatusSourceInstallError::AlreadyInstalled`]，
/// 已安装的源保持不变。页面实例注入（`SettingsPage::set_device_status_source`）
/// 优先于这里的值。[`clear_installed_device_status_source`] 仅用于测试/宿主受控重置。
static INSTALLED_DEVICE_STATUS_SOURCE: Mutex<Option<Arc<dyn DeviceBridgeStatusSource>>> =
    Mutex::new(None);

fn installed_device_status_source_slot()
-> std::sync::MutexGuard<'static, Option<Arc<dyn DeviceBridgeStatusSource>>> {
    INSTALLED_DEVICE_STATUS_SOURCE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 安装进程级设备状态源；只在尚未安装时成功。
pub fn install_device_status_source(
    source: Arc<dyn DeviceBridgeStatusSource>,
) -> Result<(), DeviceStatusSourceInstallError> {
    let mut slot = installed_device_status_source_slot();
    if slot.is_some() {
        return Err(DeviceStatusSourceInstallError::AlreadyInstalled);
    }
    *slot = Some(source);
    Ok(())
}

/// 清除进程级设备状态源；返回此前是否安装过。测试用它隔离全局状态，生产宿主不需要调用。
pub fn clear_installed_device_status_source() -> bool {
    installed_device_status_source_slot().take().is_some()
}

/// 页面实例注入优先；否则使用进程级安装槽。
pub(super) fn resolve_device_status_source(
    instance: Option<Arc<dyn DeviceBridgeStatusSource>>,
) -> Option<Arc<dyn DeviceBridgeStatusSource>> {
    instance.or_else(|| installed_device_status_source_slot().clone())
}

// ---------------------------------------------------------------------------
// 页面状态模型
// ---------------------------------------------------------------------------

/// 设备桥区块的当前状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceBridgeState {
    /// 没有注入状态源（Web 构建 / 未安装桌面宿主）；不显示任何假状态。
    NotProvided,
    /// 已读取到宿主快照。
    Loaded(DeviceBridgeSnapshot),
    /// 读取快照失败；字符串是宿主给出的诊断（不含秘密）。
    Error(String),
}

/// 设备桥区块模型：持有最近一次读取结果，`refresh` 重新读取 source。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceBridgeModel {
    state: DeviceBridgeState,
}

impl DeviceBridgeModel {
    /// 没有状态源：只显示“此构建未提供设备状态”。
    pub fn unsupported() -> Self {
        Self {
            state: DeviceBridgeState::NotProvided,
        }
    }

    /// 从真实 source 读取一次初始快照。
    pub fn for_source(source: &dyn DeviceBridgeStatusSource) -> Self {
        Self::from_result(source.snapshot())
    }

    /// 由一次读取结果构造；`Err` 进入本地化错误状态。
    pub fn from_result(result: Result<DeviceBridgeSnapshot, String>) -> Self {
        let state = match result {
            Ok(snapshot) => DeviceBridgeState::Loaded(snapshot),
            Err(error) => DeviceBridgeState::Error(error),
        };
        Self { state }
    }

    /// 重新读取 source；成功/失败都替换当前状态（旧快照不会在失败后继续显示为当前）。
    pub fn refresh(&mut self, source: &dyn DeviceBridgeStatusSource) {
        self.state = Self::from_result(source.snapshot()).state;
    }

    /// 当前状态（测试/诊断）。
    pub fn state(&self) -> &DeviceBridgeState {
        &self.state
    }
}

// ---------------------------------------------------------------------------
// 三语展示模型
// ---------------------------------------------------------------------------

macro_rules! text_table {
    (
        $table:ident, $key:ident,
        $( $variant:ident => [$zh:expr, $en:expr, $ar:expr] ),+ $(,)?
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(super) enum $key {
            $( $variant ),+
        }

        impl $key {
            #[cfg(test)]
            pub(super) const ALL: &'static [$key] = &[ $( $key::$variant ),+ ];
        }

        const $table: &[($key, [&str; 3])] = &[
            $( ($key::$variant, [$zh, $en, $ar]) ),+
        ];
    };
}

text_table!(
    DEVICE_TEXT, DeviceText,
    SectionTitle => [
        "设备桥与远程能力",
        "Device bridge & remote capabilities",
        "جسر الجهاز وإمكانات التحكم عن بُعد"
    ],
    SectionDescription => [
        "本机是否真的向已连接的远程服务器共享工作区文件或提供本地 CUA。状态只来自当前运行中的桌面进程。",
        "Whether this machine really shares workspace files with the connected remote server or offers local CUA. Status comes only from the running desktop process.",
        "هل يشارك هذا الجهاز فعليًا ملفات مساحة العمل مع الخادم البعيد المتصل أو يوفّر CUA المحلي. تأتي الحالة من عملية سطح المكتب قيد التشغيل فقط."
    ],
    Refresh => ["刷新", "Refresh", "تحديث"],
    NoSource => [
        "此构建未提供设备状态。",
        "This build does not provide device status.",
        "هذا الإصدار لا يوفّر حالة الجهاز."
    ],
    NoSourceHint => [
        "只有桌面宿主会把真实设备桥快照注入此页；这里不会猜测在线状态。",
        "Only the desktop host injects real device-bridge snapshots into this page; online status is never guessed here.",
        "مضيف سطح المكتب فقط يحقن لقطات حقيقية لجسر الجهاز في هذه الصفحة؛ ولا تُخمَّن حالة الاتصال هنا."
    ],
    ReadErrorTitle => [
        "无法读取设备状态。",
        "Device status could not be read.",
        "تعذّرت قراءة حالة الجهاز."
    ],
    ReadErrorHint => [
        "可点击“刷新”重试；在读到快照前不判断在线状态或能力。",
        "Select Refresh to retry; no online or capability conclusion is drawn until a snapshot is read.",
        "اضغط «تحديث» لإعادة المحاولة؛ لا يُستنتج اتصال أو إمكانات قبل قراءة لقطة."
    ],
    LocalNote => [
        "本地模式不启用设备桥。如需远程共享，请连接远程服务器，设置 CHIRON_DEVICE_FS=1 或 CHIRON_CUA=1 后重启应用。",
        "Local mode does not enable the device bridge. For remote sharing, connect to a remote server, set CHIRON_DEVICE_FS=1 or CHIRON_CUA=1, then restart the app.",
        "الوضع المحلي لا يفعّل جسر الجهاز. للمشاركة عن بُعد، اتصل بخادم بعيد واضبط CHIRON_DEVICE_FS=1 أو CHIRON_CUA=1 ثم أعد تشغيل التطبيق."
    ],
    FsOptInLabel => [
        "工作区共享（CHIRON_DEVICE_FS=1）",
        "Workspace sharing (CHIRON_DEVICE_FS=1)",
        "مشاركة مساحة العمل (CHIRON_DEVICE_FS=1)"
    ],
    CuaOptInLabel => [
        "本地 CUA（CHIRON_CUA=1）",
        "Local CUA (CHIRON_CUA=1)",
        "CUA المحلي (CHIRON_CUA=1)"
    ],
    RestartHint => [
        "CHIRON_DEVICE_FS=1 与 CHIRON_CUA=1 只在进程启动时读取，修改后需重启应用生效。",
        "CHIRON_DEVICE_FS=1 and CHIRON_CUA=1 are read only at process startup; restart the app after changing them.",
        "تُقرأ CHIRON_DEVICE_FS=1 و CHIRON_CUA=1 عند بدء العملية فقط؛ أعد تشغيل التطبيق بعد تغييرها."
    ],
    OptInEnabled => ["已开启", "Enabled", "مفعّل"],
    OptInDisabled => ["未开启", "Not enabled", "غير مفعّل"],
    CuaLabel => ["本地 CUA", "Local CUA", "CUA المحلي"],
    CuaAvailable => ["可用", "Available", "متاح"],
    CuaUnavailable => ["不可用", "Unavailable", "غير متاح"],
    CuaReasonLabel => ["CUA 原因", "CUA reason", "سبب CUA"],
    AudienceLabel => ["服务器受众", "Server audience", "نطاق الخادم"],
    DeviceIdLabel => ["设备 ID", "Device ID", "معرّف الجهاز"],
    CapabilitiesLabel => ["已声明能力", "Advertised capabilities", "الإمكانات المعلنة"],
    CapabilitiesNone => ["无", "None", "لا شيء"],
    WorkspaceLabel => ["工作区共享", "Workspace sharing", "مشاركة مساحة العمل"],
    WorkspaceOpenReadOnly => ["已开放（只读）", "Open (read-only)", "مفتوحة (للقراءة فقط)"],
    WorkspaceClosed => ["未开放", "Not open", "غير مفتوحة"],
    RootIdLabel => ["根 ID", "Root ID", "معرّف الجذر"],
    LastErrorLabel => ["最近错误", "Latest error", "آخر خطأ"],
    ValueNone => ["—", "—", "—"],
    PrivacyNote => [
        "仅显示本机进程状态与标识；不包含令牌、票据或私钥。",
        "Shows local process status and identifiers only; tokens, tickets and private keys are never included.",
        "يعرض حالة العملية المحلية والمعرّفات فقط؛ لا يتضمن رموزًا أو تذاكر أو مفاتيح خاصة."
    ],
    StatusLocalMode => [
        "本地模式不启用设备桥",
        "Local mode does not enable the device bridge",
        "الوضع المحلي لا يفعّل جسر الجهاز"
    ],
    StatusDisabled => ["未启用", "Not enabled", "غير مفعّل"],
    StatusStarting => ["正在启动", "Starting", "جارٍ البدء"],
    StatusWaitingSignIn => ["等待登录", "Waiting for sign-in", "بانتظار تسجيل الدخول"],
    StatusConnecting => ["正在连接", "Connecting", "جارٍ الاتصال"],
    StatusConnected => ["已连接", "Connected", "متصل"],
    StatusRetrying => [
        "连接失败，正在重试",
        "Connection failed; retrying",
        "فشل الاتصال؛ جارٍ إعادة المحاولة"
    ],
    StatusRevoked => ["已撤销", "Revoked", "تم الإلغاء"],
    StatusUnauthorized => ["未授权", "Not authorized", "غير مصرّح به"],
    StatusIncompatible => [
        "不可用（服务器或协议不兼容）",
        "Unavailable (server or protocol incompatible)",
        "غير متاح (الخادم أو البروتوكول غير متوافق)"
    ],
    StatusReplaced => [
        "已被新连接替换",
        "Replaced by a newer connection",
        "استُبدل باتصال أحدث"
    ],
    StatusRestartRequired => [
        "配置已变更，需重启",
        "Configuration changed; restart required",
        "تغيّر الإعداد؛ يلزم إعادة التشغيل"
    ],
    StatusStopped => ["已停止", "Stopped", "متوقّف"],
    StatusFailed => ["错误", "Error", "خطأ"],
    StatusNotStarted => ["未启动", "Not started", "لم يبدأ"],
);

text_table!(
    REASON_TEXT, DeviceReason,
    FsOff => [
        "未开启工作区共享（需设置 CHIRON_DEVICE_FS=1 并重启）",
        "Workspace sharing is off (set CHIRON_DEVICE_FS=1 and restart)",
        "مشاركة مساحة العمل غير مفعّلة (عيّن CHIRON_DEVICE_FS=1 وأعد التشغيل)"
    ],
    CuaNotAdvertised => [
        "CUA 未对外声明（需 CHIRON_CUA=1、已验证的驱动与本机同意界面）",
        "CUA is not advertised (requires CHIRON_CUA=1, a verified driver and a local consent UI)",
        "CUA غير معلن (يتطلب CHIRON_CUA=1 ومشغّلًا موثّقًا وواجهة موافقة محلية)"
    ],
    CuaOptIn => [
        "未开启 CUA（需设置 CHIRON_CUA=1 并重启）",
        "CUA is off (set CHIRON_CUA=1 and restart)",
        "CUA غير مفعّل (عيّن CHIRON_CUA=1 وأعد التشغيل)"
    ],
    CuaDriver => [
        "CUA 驱动不可用（缺失、版本不符或校验失败）",
        "The CUA driver is unavailable (missing, version mismatch or failed verification)",
        "مشغّل CUA غير متاح (مفقود أو إصدار غير مطابق أو فشل التحقق)"
    ],
    CuaConsentUi => [
        "CUA 本机同意界面不可用",
        "The local CUA consent UI is unavailable",
        "واجهة الموافقة المحلية لـ CUA غير متاحة"
    ],
    CuaIsolation => [
        "CUA 隔离策略未实现，已拒绝启用",
        "The CUA isolation policy is not implemented, so enabling was refused",
        "سياسة عزل CUA غير منفّذة، لذلك رُفض التفعيل"
    ],
    CuaReadyConsent => [
        "CUA 驱动可用；每次调用仍需本机前台确认（不隔离凭据或网络）",
        "The CUA driver is available; every call still needs foreground local consent (no credential or network isolation)",
        "مشغّل CUA متاح؛ كل استدعاء يحتاج موافقة محلية في الواجهة الأمامية (دون عزل بيانات الاعتماد أو الشبكة)"
    ],
    CuaUnavailable => ["CUA 不可用", "CUA is unavailable", "CUA غير متاح"],
    Workspace => [
        "工作区根不可用或未获授权（按失败关闭处理）",
        "The workspace root is unavailable or not authorized (fails closed)",
        "جذر مساحة العمل غير متاح أو غير مصرّح به (رفض آمن)"
    ],
    Identity => [
        "设备身份不可用（本机安全存储失败）",
        "Device identity is unavailable (local secure storage failed)",
        "هوية الجهاز غير متاحة (فشل التخزين الآمن المحلي)"
    ],
    Revoked => [
        "服务器已撤销此设备",
        "The server revoked this device",
        "ألغى الخادم هذا الجهاز"
    ],
    Unauthorized => [
        "设备鉴权失败；请重新登录后重试",
        "Device authentication failed; sign in again and retry",
        "فشلت مصادقة الجهاز؛ سجّل الدخول من جديد ثم أعد المحاولة"
    ],
    Replaced => [
        "已有更新的连接替换了当前连接",
        "A newer connection replaced this one",
        "حلّ اتصال أحدث محل هذا الاتصال"
    ],
    ConfigChanged => [
        "桌面配置已变化，重启后生效",
        "Desktop configuration changed; restart to apply",
        "تغيّر إعداد سطح المكتب؛ يسري بعد إعادة التشغيل"
    ],
    ConnectionConfig => [
        "连接设置不允许设备桥（需 HTTPS 或显式 allow_insecure）",
        "Connection settings do not allow the device bridge (HTTPS or explicit allow_insecure is required)",
        "إعداد الاتصال لا يسمح بجسر الجهاز (يتطلب HTTPS أو allow_insecure صريحًا)"
    ],
    BridgeStart => [
        "设备桥未能启动或后台运行已停止",
        "The device bridge could not start or its background run stopped",
        "تعذّر بدء جسر الجهاز أو توقّف تشغيله في الخلفية"
    ],
    Protocol => [
        "服务器或协议不兼容",
        "The server or protocol is incompatible",
        "الخادم أو البروتوكول غير متوافق"
    ],
    Network => [
        "连接服务器失败，请检查网络后重试",
        "Could not reach the server; check the network and retry",
        "تعذّر الاتصال بالخادم؛ تحقّق من الشبكة وأعد المحاولة"
    ],
);

fn text_column(lang: Lang) -> usize {
    match lang {
        Lang::ZhCn => 0,
        Lang::EnUs => 1,
        Lang::Ar => 2,
    }
}

fn device_text(lang: Lang, key: DeviceText) -> &'static str {
    DEVICE_TEXT
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, translations)| translations[text_column(lang)])
        .unwrap_or("")
}

fn reason_text(lang: Lang, key: DeviceReason) -> &'static str {
    REASON_TEXT
        .iter()
        .find(|(candidate, _)| *candidate == key)
        .map(|(_, translations)| translations[text_column(lang)])
        .unwrap_or("")
}

fn summary_key(summary: DeviceBridgeSummary) -> DeviceText {
    match summary {
        DeviceBridgeSummary::LocalMode => DeviceText::StatusLocalMode,
        DeviceBridgeSummary::Disabled => DeviceText::StatusDisabled,
        DeviceBridgeSummary::Starting => DeviceText::StatusStarting,
        DeviceBridgeSummary::WaitingForSignIn => DeviceText::StatusWaitingSignIn,
        DeviceBridgeSummary::Connecting => DeviceText::StatusConnecting,
        DeviceBridgeSummary::Connected => DeviceText::StatusConnected,
        DeviceBridgeSummary::Retrying => DeviceText::StatusRetrying,
        DeviceBridgeSummary::Revoked => DeviceText::StatusRevoked,
        DeviceBridgeSummary::Unauthorized => DeviceText::StatusUnauthorized,
        DeviceBridgeSummary::Incompatible => DeviceText::StatusIncompatible,
        DeviceBridgeSummary::Replaced => DeviceText::StatusReplaced,
        DeviceBridgeSummary::RestartRequired => DeviceText::StatusRestartRequired,
        DeviceBridgeSummary::Stopped => DeviceText::StatusStopped,
        DeviceBridgeSummary::Failed => DeviceText::StatusFailed,
        DeviceBridgeSummary::NotStarted => DeviceText::StatusNotStarted,
    }
}

/// 整体状态的本地化文案。
pub(super) fn device_summary_text(lang: Lang, summary: DeviceBridgeSummary) -> &'static str {
    device_text(lang, summary_key(summary))
}

fn reason_key(code: &str) -> Option<DeviceReason> {
    match code {
        "device_fs_not_opted_in" => Some(DeviceReason::FsOff),
        "cua_not_advertised" => Some(DeviceReason::CuaNotAdvertised),
        "cua_disabled_set_CHIRON_CUA_1_to_opt_in" => Some(DeviceReason::CuaOptIn),
        "cua_driver_not_installed"
        | "cua_driver_path_invalid"
        | "cua_driver_version_mismatch"
        | "cua_driver_manifest_invalid"
        | "cua_driver_integrity_mismatch" => Some(DeviceReason::CuaDriver),
        "cua_consent_ui_unavailable" | "cua_consent_gate_unavailable" => {
            Some(DeviceReason::CuaConsentUi)
        }
        "cua_credential_isolation_not_implemented"
        | "cua_network_isolation_not_implemented"
        | "cua_isolation_policy_unresolved" => Some(DeviceReason::CuaIsolation),
        "cua_standard_unisolated_requires_local_once_consent" => {
            Some(DeviceReason::CuaReadyConsent)
        }
        "cua_unavailable" | "cua_configuration_invalid" | "cua_fake_executor" => {
            Some(DeviceReason::CuaUnavailable)
        }
        _ if code.starts_with("workspace_root_") || code.starts_with("sensitive_") => {
            Some(DeviceReason::Workspace)
        }
        _ if code.starts_with("identity_") => Some(DeviceReason::Identity),
        "device_revoked" | "device_session_token_revoked" => Some(DeviceReason::Revoked),
        "device_key_mismatch"
        | "device_ticket_unauthorized"
        | "device_ticket_forbidden"
        | "device_ticket_rejected"
        | "device_ws_unauthorized"
        | "session_token_unreadable"
        | "session_token_invalid" => Some(DeviceReason::Unauthorized),
        "device_connection_replaced" => Some(DeviceReason::Replaced),
        "configuration_changed" => Some(DeviceReason::ConfigChanged),
        "device_audience_invalid" | "insecure_transport_required" => {
            Some(DeviceReason::ConnectionConfig)
        }
        "device_bridge_spawn_failed"
        | "device_bridge_not_configured"
        | "device_runtime_unavailable"
        | "device_bridge_panic"
        | "device_http_client_unavailable" => Some(DeviceReason::BridgeStart),
        "device_ticket_bad_request"
        | "device_ticket_encode_failed"
        | "device_ticket_response_invalid"
        | "device_ticket_response_too_large"
        | "device_hello_invalid"
        | "device_hello_message_limit_invalid"
        | "device_hello_mismatch"
        | "device_ready_encode_failed"
        | "device_ready_too_large"
        | "device_ws_authorization_invalid"
        | "device_ws_binary_frame"
        | "device_ws_extension_required"
        | "device_ws_handshake_rejected"
        | "device_ws_message_too_large"
        | "device_ws_policy_violation"
        | "device_ws_protocol_error"
        | "device_ws_send_failed"
        | "device_ws_subprotocol_not_selected"
        | "device_ws_unknown_close_code"
        | "device_ws_unsupported_frame"
        | "device_ws_url_invalid" => Some(DeviceReason::Protocol),
        "device_ticket_connect_failed"
        | "device_ticket_rate_limited"
        | "device_ticket_request_failed"
        | "device_ticket_server_error"
        | "device_ticket_timeout"
        | "device_ws_closed"
        | "device_ws_connect_io"
        | "device_ws_connect_timeout"
        | "device_ws_connection_lost"
        | "device_ws_handshake_failed"
        | "device_ws_rate_limited"
        | "device_ws_server_error"
        | "device_ws_tls_error"
        | "device_hello_timeout"
        | "device_ready_timeout"
        | "device_heartbeat_timeout"
        | "device_bridge_endpoint_unavailable" => Some(DeviceReason::Network),
        _ => None,
    }
}

/// 把宿主给出的稳定原因码本地化；未知原因码原样返回（绝不猜测含义）。
pub(super) fn device_reason_text(lang: Lang, code: &str) -> String {
    let code = code.trim();
    if code.is_empty() {
        return String::new();
    }
    match reason_key(code) {
        Some(key) => reason_text(lang, key).to_owned(),
        None => code.to_owned(),
    }
}

/// 一条只读展示行：标签与值均已按当前语言本地化。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeviceInfoRow {
    pub(super) label: String,
    pub(super) value: String,
}

impl DeviceInfoRow {
    fn new(label: &str, value: String) -> Self {
        Self {
            label: label.to_owned(),
            value,
        }
    }
}

/// 设备桥区块的纯展示模型；GPUI 渲染只负责把它画出来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DeviceBridgeView {
    pub(super) summary: DeviceBridgeSummary,
    pub(super) status_text: String,
    pub(super) rows: Vec<DeviceInfoRow>,
    pub(super) notes: Vec<String>,
    pub(super) privacy_note: String,
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// 把真实快照与当前语言转换为可渲染、可测试的展示模型。
pub(super) fn device_bridge_view(snapshot: &DeviceBridgeSnapshot, lang: Lang) -> DeviceBridgeView {
    let summary = snapshot.summary();
    let status_text = device_summary_text(lang, summary).to_owned();
    let mut rows = Vec::new();
    let mut notes = Vec::new();
    if summary == DeviceBridgeSummary::LocalMode {
        notes.push(device_text(lang, DeviceText::LocalNote).to_owned());
    } else {
        let enabled = |on: bool| {
            device_text(
                lang,
                if on {
                    DeviceText::OptInEnabled
                } else {
                    DeviceText::OptInDisabled
                },
            )
            .to_owned()
        };
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::FsOptInLabel),
            enabled(snapshot.fs_opt_in),
        ));
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::CuaOptInLabel),
            enabled(snapshot.cua_opt_in),
        ));
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::CuaLabel),
            device_text(
                lang,
                if snapshot.cua_available {
                    DeviceText::CuaAvailable
                } else {
                    DeviceText::CuaUnavailable
                },
            )
            .to_owned(),
        ));
        if let Some(reason) = non_empty(snapshot.cua_reason.as_deref()) {
            rows.push(DeviceInfoRow::new(
                device_text(lang, DeviceText::CuaReasonLabel),
                device_reason_text(lang, reason),
            ));
        }
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::AudienceLabel),
            non_empty(snapshot.audience.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| device_text(lang, DeviceText::ValueNone).to_owned()),
        ));
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::DeviceIdLabel),
            non_empty(snapshot.device_id.as_deref())
                .map(str::to_owned)
                .unwrap_or_else(|| device_text(lang, DeviceText::ValueNone).to_owned()),
        ));
        let capabilities: Vec<&str> = snapshot
            .capabilities
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|capability| !capability.is_empty())
            .collect();
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::CapabilitiesLabel),
            if capabilities.is_empty() {
                device_text(lang, DeviceText::CapabilitiesNone).to_owned()
            } else {
                capabilities.join(", ")
            },
        ));
        let root_id = non_empty(snapshot.root_id.as_deref());
        let workspace_open = snapshot.workspace_open && root_id.is_some();
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::WorkspaceLabel),
            device_text(
                lang,
                if workspace_open {
                    DeviceText::WorkspaceOpenReadOnly
                } else {
                    DeviceText::WorkspaceClosed
                },
            )
            .to_owned(),
        ));
        rows.push(DeviceInfoRow::new(
            device_text(lang, DeviceText::RootIdLabel),
            root_id
                .map(str::to_owned)
                .unwrap_or_else(|| device_text(lang, DeviceText::ValueNone).to_owned()),
        ));
        if let Some(error) = non_empty(snapshot.last_error.as_deref()) {
            rows.push(DeviceInfoRow::new(
                device_text(lang, DeviceText::LastErrorLabel),
                device_reason_text(lang, error),
            ));
        }
        notes.push(device_text(lang, DeviceText::RestartHint).to_owned());
    }
    DeviceBridgeView {
        summary,
        status_text,
        rows,
        notes,
        privacy_note: device_text(lang, DeviceText::PrivacyNote).to_owned(),
    }
}

/// 设备桥区块在 GPUI 之下的纯展示内容：只由模型状态与当前语言决定。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeviceSectionContent {
    /// 无 source 或读取失败：只显示本地化提示（可带宿主诊断），不显示任何状态/能力行。
    Notice {
        pub(super) title: String,
        pub(super) hint: String,
        /// 宿主给的诊断文本；无 source 时为 `None`。
        pub(super) detail: Option<String>,
        /// 读取失败用错误色，无 source 用常规正文色。
        pub(super) is_error: bool,
    },
    /// 已读取真实快照：状态行 + 信息行 + 说明。
    Snapshot(DeviceBridgeView),
}

/// 把模型状态与语言转换为区块的纯展示内容（无 source / 错误 / 快照三种分支）。
pub(super) fn device_section_content(
    state: &DeviceBridgeState,
    lang: Lang,
) -> DeviceSectionContent {
    match state {
        DeviceBridgeState::NotProvided => DeviceSectionContent::Notice {
            title: device_text(lang, DeviceText::NoSource).to_owned(),
            hint: device_text(lang, DeviceText::NoSourceHint).to_owned(),
            detail: None,
            is_error: false,
        },
        DeviceBridgeState::Error(error) => DeviceSectionContent::Notice {
            title: device_text(lang, DeviceText::ReadErrorTitle).to_owned(),
            hint: device_text(lang, DeviceText::ReadErrorHint).to_owned(),
            detail: non_empty(Some(error.as_str())).map(str::to_owned),
            is_error: true,
        },
        DeviceBridgeState::Loaded(snapshot) => {
            DeviceSectionContent::Snapshot(device_bridge_view(snapshot, lang))
        }
    }
}

// ---------------------------------------------------------------------------
// 测试（纯逻辑：不触网、不依赖 GPUI 窗口）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{
        DEVICE_TEXT, DeviceBridgeMode, DeviceBridgeModel, DeviceBridgePhase, DeviceBridgeSnapshot,
        DeviceBridgeState, DeviceBridgeStatusSource, DeviceBridgeSummary, DeviceReason,
        DeviceSectionContent, DeviceStatusSourceInstallError, DeviceText, REASON_TEXT,
        clear_installed_device_status_source, device_bridge_view, device_reason_text,
        device_section_content, device_summary_text, device_text, install_device_status_source,
        resolve_device_status_source,
    };
    use crate::i18n::Lang;
    use std::sync::{Arc, Mutex};

    const LANGS: [Lang; 3] = [Lang::ZhCn, Lang::EnUs, Lang::Ar];

    fn remote(phase: DeviceBridgePhase, bridge_started: bool) -> DeviceBridgeSnapshot {
        DeviceBridgeSnapshot {
            mode: DeviceBridgeMode::Remote,
            bridge_started,
            phase,
            ..DeviceBridgeSnapshot::default()
        }
    }

    fn row<'a>(view: &'a super::DeviceBridgeView, label: &str) -> Option<&'a str> {
        view.rows
            .iter()
            .find(|row| row.label == label)
            .map(|row| row.value.as_str())
    }

    #[test]
    fn every_device_text_has_distinct_non_empty_translations() {
        for key in DeviceText::ALL {
            let zh = device_text(Lang::ZhCn, *key);
            let en = device_text(Lang::EnUs, *key);
            let ar = device_text(Lang::Ar, *key);
            assert!(!zh.trim().is_empty(), "{key:?} zh is empty");
            assert!(!en.trim().is_empty(), "{key:?} en is empty");
            assert!(!ar.trim().is_empty(), "{key:?} ar is empty");
            assert_eq!(
                DEVICE_TEXT
                    .iter()
                    .filter(|(candidate, _)| candidate == key)
                    .count(),
                1,
                "{key:?} must have exactly one row"
            );
            if *key != DeviceText::ValueNone {
                assert_ne!(zh, en, "{key:?} zh/en must be localized");
                assert_ne!(en, ar, "{key:?} en/ar must be localized");
            }
        }
    }

    #[test]
    fn every_reason_class_has_distinct_non_empty_translations() {
        for key in DeviceReason::ALL {
            let zh = super::reason_text(Lang::ZhCn, *key);
            let en = super::reason_text(Lang::EnUs, *key);
            let ar = super::reason_text(Lang::Ar, *key);
            assert!(!zh.trim().is_empty(), "{key:?} zh is empty");
            assert!(!en.trim().is_empty(), "{key:?} en is empty");
            assert!(!ar.trim().is_empty(), "{key:?} ar is empty");
            assert_eq!(
                REASON_TEXT
                    .iter()
                    .filter(|(candidate, _)| candidate == key)
                    .count(),
                1,
                "{key:?} must have exactly one row"
            );
            assert_ne!(zh, en, "{key:?} zh/en must be localized");
            assert_ne!(en, ar, "{key:?} en/ar must be localized");
        }
    }

    #[test]
    fn no_source_and_read_error_texts_are_localized_in_all_three_languages() {
        assert!(
            device_text(Lang::ZhCn, DeviceText::NoSource).starts_with("此构建未提供设备状态"),
            "the no-source state must say the build provides no device status"
        );
        for lang in LANGS {
            assert!(!device_text(lang, DeviceText::ReadErrorTitle).is_empty());
            assert!(!device_text(lang, DeviceText::ReadErrorHint).is_empty());
        }
        assert_ne!(
            device_text(Lang::ZhCn, DeviceText::ReadErrorTitle),
            device_text(Lang::EnUs, DeviceText::ReadErrorTitle)
        );
        assert_ne!(
            device_text(Lang::EnUs, DeviceText::ReadErrorTitle),
            device_text(Lang::Ar, DeviceText::ReadErrorTitle)
        );
    }

    #[test]
    fn default_snapshot_does_not_claim_online_or_any_capability() {
        let snapshot = DeviceBridgeSnapshot::default();
        assert_eq!(snapshot.mode, DeviceBridgeMode::Local);
        assert!(!snapshot.bridge_started);
        assert!(!snapshot.fs_opt_in && !snapshot.cua_opt_in);
        assert!(!snapshot.cua_available);
        assert!(!snapshot.workspace_open);
        assert!(snapshot.capabilities.is_empty());
        assert!(snapshot.audience.is_none() && snapshot.device_id.is_none());
        assert!(snapshot.root_id.is_none() && snapshot.last_error.is_none());
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::LocalMode);
    }

    #[test]
    fn local_mode_stays_local_even_if_fields_would_look_online() {
        let snapshot = DeviceBridgeSnapshot {
            mode: DeviceBridgeMode::Local,
            fs_opt_in: true,
            cua_opt_in: true,
            bridge_started: true,
            phase: DeviceBridgePhase::Online,
            cua_available: true,
            workspace_open: true,
            root_id: Some("workspace".to_owned()),
            ..DeviceBridgeSnapshot::default()
        };
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::LocalMode);
        let view = device_bridge_view(&snapshot, Lang::EnUs);
        assert_eq!(view.summary, DeviceBridgeSummary::LocalMode);
        assert_eq!(
            view.status_text,
            "Local mode does not enable the device bridge"
        );
        assert!(view.rows.is_empty(), "local mode must not show opt-in rows");
        assert_eq!(view.notes.len(), 1);
        assert!(view.notes[0].contains("Local mode does not enable"));
        assert_eq!(
            view.notes[0],
            device_text(Lang::EnUs, DeviceText::LocalNote)
        );
    }

    #[test]
    fn remote_without_opt_in_is_disabled_and_never_connected() {
        let snapshot = remote(DeviceBridgePhase::NotStarted, false);
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Disabled);

        // 即使阶段字段被错填成 Online，没有启动的桥也绝不显示为已连接。
        let forged = remote(DeviceBridgePhase::Online, false);
        assert_eq!(forged.summary(), DeviceBridgeSummary::Disabled);

        let opted_in_but_not_started = DeviceBridgeSnapshot {
            fs_opt_in: true,
            ..remote(DeviceBridgePhase::NotStarted, false)
        };
        assert_eq!(
            opted_in_but_not_started.summary(),
            DeviceBridgeSummary::NotStarted
        );

        let cua_opted_in_without_ready_host = DeviceBridgeSnapshot {
            cua_opt_in: true,
            cua_available: false,
            ..remote(DeviceBridgePhase::NotStarted, false)
        };
        assert_eq!(
            cua_opted_in_without_ready_host.summary(),
            DeviceBridgeSummary::Disabled
        );

        let cua_ready_without_fs = DeviceBridgeSnapshot {
            cua_opt_in: true,
            cua_available: true,
            ..remote(DeviceBridgePhase::NotStarted, false)
        };
        assert_eq!(
            cua_ready_without_fs.summary(),
            DeviceBridgeSummary::NotStarted
        );
    }

    #[test]
    fn each_started_phase_maps_to_its_own_summary() {
        let cases = [
            (
                DeviceBridgePhase::NotStarted,
                DeviceBridgeSummary::NotStarted,
            ),
            (DeviceBridgePhase::Starting, DeviceBridgeSummary::Starting),
            (
                DeviceBridgePhase::NotSignedIn,
                DeviceBridgeSummary::WaitingForSignIn,
            ),
            (
                DeviceBridgePhase::Connecting,
                DeviceBridgeSummary::Connecting,
            ),
            (DeviceBridgePhase::Online, DeviceBridgeSummary::Connected),
            (
                DeviceBridgePhase::Retrying {
                    attempt: 3,
                    delay_ms: 2500,
                },
                DeviceBridgeSummary::Retrying,
            ),
            (DeviceBridgePhase::Revoked, DeviceBridgeSummary::Revoked),
            (
                DeviceBridgePhase::Unauthorized,
                DeviceBridgeSummary::Unauthorized,
            ),
            (
                DeviceBridgePhase::Incompatible,
                DeviceBridgeSummary::Incompatible,
            ),
            (DeviceBridgePhase::Replaced, DeviceBridgeSummary::Replaced),
            (
                DeviceBridgePhase::ConfigChanged,
                DeviceBridgeSummary::RestartRequired,
            ),
            (
                DeviceBridgePhase::Failed {
                    reason: "device_bridge_panic".to_owned(),
                },
                DeviceBridgeSummary::Failed,
            ),
            (DeviceBridgePhase::Stopped, DeviceBridgeSummary::Stopped),
        ];
        for (phase, expected) in cases {
            assert_eq!(remote(phase.clone(), true).summary(), expected, "{phase:?}");
        }
    }

    #[test]
    fn a_started_bridge_only_reports_connected_when_actually_online() {
        for phase in [
            DeviceBridgePhase::Starting,
            DeviceBridgePhase::NotSignedIn,
            DeviceBridgePhase::Connecting,
            DeviceBridgePhase::Retrying {
                attempt: 1,
                delay_ms: 3000,
            },
            DeviceBridgePhase::Stopped,
        ] {
            assert_ne!(
                remote(phase.clone(), true).summary(),
                DeviceBridgeSummary::Connected,
                "{phase:?} must not be shown as connected"
            );
        }
        assert_eq!(
            remote(DeviceBridgePhase::Online, true).summary(),
            DeviceBridgeSummary::Connected
        );
    }

    #[test]
    fn a_failed_start_is_an_error_not_disabled() {
        let snapshot = DeviceBridgeSnapshot {
            fs_opt_in: true,
            last_error: Some("device_bridge_spawn_failed".to_owned()),
            ..remote(
                DeviceBridgePhase::Failed {
                    reason: "device_bridge_spawn_failed".to_owned(),
                },
                false,
            )
        };
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Failed);

        let view = device_bridge_view(&snapshot, Lang::ZhCn);
        assert_eq!(view.status_text, "错误");
        assert_eq!(
            row(&view, "最近错误"),
            Some("设备桥未能启动或后台运行已停止"),
            "the known error code must be localized, not shown raw"
        );
        assert!(!view.status_text.contains("Online"));
    }

    #[test]
    fn remote_view_lists_real_opt_ins_capabilities_and_workspace() {
        let snapshot = DeviceBridgeSnapshot {
            mode: DeviceBridgeMode::Remote,
            fs_opt_in: true,
            cua_opt_in: true,
            bridge_started: true,
            phase: DeviceBridgePhase::Online,
            audience: Some("https://chat.example.test".to_owned()),
            device_id: Some("device-7f3a".to_owned()),
            capabilities: vec!["fs.read".to_owned(), "fs.list".to_owned()],
            cua_available: false,
            cua_reason: Some("cua_driver_not_installed".to_owned()),
            workspace_open: true,
            root_id: Some("workspace".to_owned()),
            last_error: None,
        };
        for lang in LANGS {
            let view = device_bridge_view(&snapshot, lang);
            assert_eq!(view.summary, DeviceBridgeSummary::Connected);
            assert_eq!(
                view.status_text,
                device_summary_text(lang, DeviceBridgeSummary::Connected)
            );
            let fs_label = device_text(lang, DeviceText::FsOptInLabel);
            let cua_opt_label = device_text(lang, DeviceText::CuaOptInLabel);
            let cua_label = device_text(lang, DeviceText::CuaLabel);
            let cua_reason_label = device_text(lang, DeviceText::CuaReasonLabel);
            let audience_label = device_text(lang, DeviceText::AudienceLabel);
            let device_label = device_text(lang, DeviceText::DeviceIdLabel);
            let caps_label = device_text(lang, DeviceText::CapabilitiesLabel);
            let workspace_label = device_text(lang, DeviceText::WorkspaceLabel);
            let root_label = device_text(lang, DeviceText::RootIdLabel);
            let error_label = device_text(lang, DeviceText::LastErrorLabel);

            assert_eq!(
                row(&view, fs_label),
                Some(device_text(lang, DeviceText::OptInEnabled))
            );
            assert_eq!(
                row(&view, cua_opt_label),
                Some(device_text(lang, DeviceText::OptInEnabled))
            );
            assert_eq!(
                row(&view, cua_label),
                Some(device_text(lang, DeviceText::CuaUnavailable))
            );
            assert_eq!(
                row(&view, cua_reason_label),
                Some(device_reason_text(lang, "cua_driver_not_installed").as_str())
            );
            assert_eq!(
                row(&view, audience_label),
                Some("https://chat.example.test")
            );
            assert_eq!(row(&view, device_label), Some("device-7f3a"));
            assert_eq!(row(&view, caps_label), Some("fs.read, fs.list"));
            assert_eq!(
                row(&view, workspace_label),
                Some(device_text(lang, DeviceText::WorkspaceOpenReadOnly))
            );
            assert_eq!(row(&view, root_label), Some("workspace"));
            assert_eq!(row(&view, error_label), None);
            assert_eq!(
                view.notes,
                vec![device_text(lang, DeviceText::RestartHint).to_owned()]
            );
            assert_eq!(
                view.privacy_note,
                device_text(lang, DeviceText::PrivacyNote)
            );
        }
    }

    #[test]
    fn remote_disabled_view_shows_missing_opt_in_and_cua_reason_without_fake_values() {
        let snapshot = DeviceBridgeSnapshot {
            mode: DeviceBridgeMode::Remote,
            cua_reason: Some("cua_disabled_set_CHIRON_CUA_1_to_opt_in".to_owned()),
            ..DeviceBridgeSnapshot::default()
        };
        let view = device_bridge_view(&snapshot, Lang::ZhCn);
        assert_eq!(view.summary, DeviceBridgeSummary::Disabled);
        assert_eq!(view.status_text, "未启用");
        assert_eq!(
            row(&view, "工作区共享（CHIRON_DEVICE_FS=1）"),
            Some("未开启")
        );
        assert_eq!(row(&view, "本地 CUA（CHIRON_CUA=1）"), Some("未开启"));
        assert_eq!(row(&view, "本地 CUA"), Some("不可用"));
        assert_eq!(
            row(&view, "CUA 原因"),
            Some("未开启 CUA（需设置 CHIRON_CUA=1 并重启）")
        );
        assert_eq!(row(&view, "服务器受众"), Some("—"));
        assert_eq!(row(&view, "设备 ID"), Some("—"));
        assert_eq!(row(&view, "已声明能力"), Some("无"));
        assert_eq!(row(&view, "工作区共享"), Some("未开放"));
        assert_eq!(row(&view, "根 ID"), Some("—"));
        assert_eq!(row(&view, "最近错误"), None);
        assert!(!view.rows.iter().any(|row| row.value == "Online"));
    }

    #[test]
    fn workspace_is_never_shown_open_without_a_root_id() {
        let without_root = DeviceBridgeSnapshot {
            workspace_open: true,
            root_id: None,
            ..remote(DeviceBridgePhase::Online, true)
        };
        let view = device_bridge_view(&without_root, Lang::EnUs);
        assert_eq!(row(&view, "Workspace sharing"), Some("Not open"));
        assert_eq!(row(&view, "Root ID"), Some("—"));

        let root_not_open = DeviceBridgeSnapshot {
            workspace_open: false,
            root_id: Some("workspace".to_owned()),
            ..remote(DeviceBridgePhase::Online, true)
        };
        let view = device_bridge_view(&root_not_open, Lang::EnUs);
        assert_eq!(row(&view, "Workspace sharing"), Some("Not open"));
        assert_eq!(row(&view, "Root ID"), Some("workspace"));
    }

    #[test]
    fn known_reason_codes_are_localized_and_unknown_codes_fall_back_verbatim() {
        let known = [
            "device_fs_not_opted_in",
            "cua_not_advertised",
            "cua_disabled_set_CHIRON_CUA_1_to_opt_in",
            "cua_driver_not_installed",
            "cua_consent_ui_unavailable",
            "cua_credential_isolation_not_implemented",
            "cua_standard_unisolated_requires_local_once_consent",
            "workspace_root_not_directory",
            "sensitive_program_files",
            "identity_storage_failed",
            "device_revoked",
            "device_ticket_unauthorized",
            "device_connection_replaced",
            "configuration_changed",
            "insecure_transport_required",
            "device_bridge_spawn_failed",
            "device_ws_protocol_error",
            "device_ticket_timeout",
        ];
        for code in known {
            let zh = device_reason_text(Lang::ZhCn, code);
            let en = device_reason_text(Lang::EnUs, code);
            let ar = device_reason_text(Lang::Ar, code);
            assert_ne!(zh, code, "{code} must be localized in zh");
            assert_ne!(en, code, "{code} must be localized in en");
            assert_ne!(zh, en, "{code} zh/en differ");
            assert_ne!(en, ar, "{code} en/ar differ");
            assert!(!ar.trim().is_empty());
        }
        assert!(
            device_reason_text(Lang::ZhCn, "device_fs_not_opted_in").contains("CHIRON_DEVICE_FS=1")
        );
        assert!(
            device_reason_text(Lang::EnUs, "cua_disabled_set_CHIRON_CUA_1_to_opt_in")
                .contains("CHIRON_CUA=1")
        );
        assert!(
            device_reason_text(Lang::ZhCn, "cua_disabled_set_CHIRON_CUA_1_to_opt_in")
                .contains("重启")
        );

        // 未知原因码不能假装理解：原样显示（去掉首尾空白）。
        for lang in LANGS {
            assert_eq!(
                device_reason_text(lang, "  vendor_custom_failure  "),
                "vendor_custom_failure"
            );
            assert_eq!(device_reason_text(lang, "   "), "");
        }
    }

    #[test]
    fn restart_guidance_names_both_env_vars_and_restart_in_every_language() {
        for lang in LANGS {
            let hint = device_text(lang, DeviceText::RestartHint);
            assert!(hint.contains("CHIRON_DEVICE_FS=1"));
            assert!(hint.contains("CHIRON_CUA=1"));
            let local = device_text(lang, DeviceText::LocalNote);
            assert!(local.contains("CHIRON_DEVICE_FS=1"));
            assert!(local.contains("CHIRON_CUA=1"));
        }
        let zh = device_text(Lang::ZhCn, DeviceText::RestartHint);
        let en = device_text(Lang::EnUs, DeviceText::RestartHint);
        let ar = device_text(Lang::Ar, DeviceText::RestartHint);
        assert!(zh.contains("重启"));
        assert!(en.to_lowercase().contains("restart"));
        assert!(
            ar.contains("تشغيل"),
            "ar hint must tell the user to restart"
        );
        let fs_label = device_text(Lang::Ar, DeviceText::FsOptInLabel);
        assert!(fs_label.contains("CHIRON_DEVICE_FS=1"));
        let cua_label = device_text(Lang::Ar, DeviceText::CuaOptInLabel);
        assert!(cua_label.contains("CHIRON_CUA=1"));
    }

    #[test]
    fn every_summary_has_a_localized_label() {
        let summaries = [
            DeviceBridgeSummary::LocalMode,
            DeviceBridgeSummary::Disabled,
            DeviceBridgeSummary::Starting,
            DeviceBridgeSummary::WaitingForSignIn,
            DeviceBridgeSummary::Connecting,
            DeviceBridgeSummary::Connected,
            DeviceBridgeSummary::Retrying,
            DeviceBridgeSummary::Revoked,
            DeviceBridgeSummary::Unauthorized,
            DeviceBridgeSummary::Incompatible,
            DeviceBridgeSummary::Replaced,
            DeviceBridgeSummary::RestartRequired,
            DeviceBridgeSummary::Stopped,
            DeviceBridgeSummary::Failed,
            DeviceBridgeSummary::NotStarted,
        ];
        for summary in summaries {
            let zh = device_summary_text(Lang::ZhCn, summary);
            let en = device_summary_text(Lang::EnUs, summary);
            let ar = device_summary_text(Lang::Ar, summary);
            assert!(
                !zh.is_empty() && !en.is_empty() && !ar.is_empty(),
                "{summary:?}"
            );
            assert_ne!(zh, en, "{summary:?}");
            assert_ne!(en, ar, "{summary:?}");
        }
        assert_eq!(
            device_summary_text(Lang::ZhCn, DeviceBridgeSummary::WaitingForSignIn),
            "等待登录"
        );
        assert_eq!(
            device_summary_text(Lang::EnUs, DeviceBridgeSummary::Connected),
            "Connected"
        );
        assert_eq!(
            device_summary_text(Lang::Ar, DeviceBridgeSummary::Revoked),
            "تم الإلغاء"
        );
    }

    #[test]
    fn no_source_renders_a_non_error_notice_in_three_languages_and_no_snapshot_rows() {
        let state = DeviceBridgeState::NotProvided;
        for lang in LANGS {
            let DeviceSectionContent::Notice {
                title,
                hint,
                detail,
                is_error,
            } = device_section_content(&state, lang)
            else {
                panic!("no source must not render a snapshot");
            };
            assert!(!is_error, "missing source is not a read error");
            assert_eq!(title, device_text(lang, DeviceText::NoSource));
            assert_eq!(hint, device_text(lang, DeviceText::NoSourceHint));
            assert!(detail.is_none());
            assert!(!title.trim().is_empty() && !hint.trim().is_empty());
        }
        let DeviceSectionContent::Notice { title, .. } = device_section_content(&state, Lang::ZhCn)
        else {
            unreachable!();
        };
        assert!(title.starts_with("此构建未提供设备状态"));
        let titles: Vec<String> = LANGS
            .iter()
            .map(|lang| match device_section_content(&state, *lang) {
                DeviceSectionContent::Notice { title, .. } => title,
                DeviceSectionContent::Snapshot(_) => panic!("no snapshot for missing source"),
            })
            .collect();
        assert_eq!(titles.len(), 3);
        assert_ne!(titles[0], titles[1]);
        assert_ne!(titles[1], titles[2]);
    }

    #[test]
    fn read_error_uses_localized_error_text_and_keeps_the_host_diagnostic() {
        let state = DeviceBridgeState::Error("status channel unavailable".to_owned());
        for lang in LANGS {
            let DeviceSectionContent::Notice {
                title,
                hint,
                detail,
                is_error,
            } = device_section_content(&state, lang)
            else {
                panic!("a read error must not render a stale snapshot");
            };
            assert!(is_error);
            assert_eq!(title, device_text(lang, DeviceText::ReadErrorTitle));
            assert_eq!(hint, device_text(lang, DeviceText::ReadErrorHint));
            assert_eq!(detail.as_deref(), Some("status channel unavailable"));
            assert!(!title.trim().is_empty() && !hint.trim().is_empty());
        }
        // 空诊断不显示空行，但仍是本地化的错误状态。
        let DeviceSectionContent::Notice {
            detail, is_error, ..
        } = device_section_content(&DeviceBridgeState::Error("   ".to_owned()), Lang::EnUs)
        else {
            unreachable!();
        };
        assert!(is_error);
        assert!(detail.is_none());
    }

    #[test]
    fn loaded_snapshot_renders_the_localized_view_in_every_language() {
        let snapshot = DeviceBridgeSnapshot {
            fs_opt_in: true,
            cua_reason: Some("cua_disabled_set_CHIRON_CUA_1_to_opt_in".to_owned()),
            ..remote(DeviceBridgePhase::NotSignedIn, true)
        };
        let state = DeviceBridgeState::Loaded(snapshot.clone());
        for lang in LANGS {
            let DeviceSectionContent::Snapshot(view) = device_section_content(&state, lang) else {
                panic!("loaded snapshot must render as a snapshot view");
            };
            assert_eq!(view.summary, DeviceBridgeSummary::WaitingForSignIn);
            assert_eq!(
                view.status_text,
                device_summary_text(lang, DeviceBridgeSummary::WaitingForSignIn)
            );
            assert_eq!(
                row(&view, device_text(lang, DeviceText::FsOptInLabel)),
                Some(device_text(lang, DeviceText::OptInEnabled))
            );
            assert_eq!(
                row(&view, device_text(lang, DeviceText::CuaReasonLabel)),
                Some(device_reason_text(lang, "cua_disabled_set_CHIRON_CUA_1_to_opt_in").as_str())
            );
            assert_eq!(
                view.notes,
                vec![device_text(lang, DeviceText::RestartHint).to_owned()]
            );
            assert_eq!(view, device_bridge_view(&snapshot, lang));
        }
    }

    struct MutableSource {
        snapshot: Mutex<Result<DeviceBridgeSnapshot, String>>,
    }

    impl MutableSource {
        fn new(initial: Result<DeviceBridgeSnapshot, String>) -> Self {
            Self {
                snapshot: Mutex::new(initial),
            }
        }

        fn set(&self, next: Result<DeviceBridgeSnapshot, String>) {
            *self
                .snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
        }
    }

    impl DeviceBridgeStatusSource for MutableSource {
        fn snapshot(&self) -> Result<DeviceBridgeSnapshot, String> {
            self.snapshot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[test]
    fn model_without_a_source_stays_not_provided() {
        let model = DeviceBridgeModel::unsupported();
        assert_eq!(model.state(), &DeviceBridgeState::NotProvided);
    }

    #[test]
    fn model_reads_and_refreshes_the_host_snapshot() {
        let source = MutableSource::new(Ok(remote(DeviceBridgePhase::Starting, true)));
        let mut model = DeviceBridgeModel::for_source(&source);
        assert_eq!(
            model.state(),
            &DeviceBridgeState::Loaded(remote(DeviceBridgePhase::Starting, true))
        );

        // 刷新读到更新后的在线快照。
        source.set(Ok(DeviceBridgeSnapshot {
            fs_opt_in: true,
            cua_available: false,
            workspace_open: true,
            root_id: Some("workspace".to_owned()),
            capabilities: vec!["fs.list".to_owned(), "fs.read".to_owned()],
            last_error: None,
            ..remote(DeviceBridgePhase::Online, true)
        }));
        model.refresh(&source);
        let DeviceBridgeState::Loaded(snapshot) = model.state() else {
            panic!("refresh should load the updated snapshot");
        };
        assert_eq!(snapshot.summary(), DeviceBridgeSummary::Connected);
        assert!(snapshot.fs_opt_in);
        assert_eq!(snapshot.root_id.as_deref(), Some("workspace"));

        // 读取失败时进入错误态，不保留旧快照冒充当前状态。
        source.set(Err("status channel unavailable".to_owned()));
        let mut model2 = DeviceBridgeModel::for_source(&source);
        assert_eq!(
            model2.state(),
            &DeviceBridgeState::Error("status channel unavailable".to_owned())
        );

        // 错误态刷新成功后恢复。
        source.set(Ok(remote(DeviceBridgePhase::NotSignedIn, true)));
        model2.refresh(&source);
        assert_eq!(
            model2.state(),
            &DeviceBridgeState::Loaded(remote(DeviceBridgePhase::NotSignedIn, true))
        );

        // 成功态刷新失败后进入错误态。
        source.set(Err("pipe closed".to_owned()));
        model2.refresh(&source);
        assert_eq!(
            model2.state(),
            &DeviceBridgeState::Error("pipe closed".to_owned())
        );
        assert_eq!(model.state(), &DeviceBridgeState::Loaded(snapshot.clone()));
    }

    #[test]
    fn from_result_keeps_the_host_diagnostic_without_guessing() {
        assert_eq!(
            DeviceBridgeModel::from_result(Err("no device channel".to_owned())).state(),
            &DeviceBridgeState::Error("no device channel".to_owned())
        );
        let empty = remote(DeviceBridgePhase::NotStarted, false);
        assert_eq!(
            DeviceBridgeModel::from_result(Ok(empty.clone())).state(),
            &DeviceBridgeState::Loaded(empty)
        );
    }

    static DEVICE_SOURCE_SLOT_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct DeviceSourceSlotGuard;

    impl Drop for DeviceSourceSlotGuard {
        fn drop(&mut self) {
            clear_installed_device_status_source();
        }
    }

    #[test]
    fn installed_device_source_is_installed_once_overridden_by_instance_and_cleared() {
        let _serial = DEVICE_SOURCE_SLOT_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _guard = DeviceSourceSlotGuard;
        clear_installed_device_status_source();
        assert!(resolve_device_status_source(None).is_none());

        let global: Arc<dyn DeviceBridgeStatusSource> = Arc::new(MutableSource::new(Ok(remote(
            DeviceBridgePhase::Online,
            true,
        ))));
        let instance: Arc<dyn DeviceBridgeStatusSource> = Arc::new(MutableSource::new(Ok(remote(
            DeviceBridgePhase::NotSignedIn,
            true,
        ))));
        assert!(install_device_status_source(global.clone()).is_ok());
        assert_eq!(
            install_device_status_source(instance.clone()),
            Err(DeviceStatusSourceInstallError::AlreadyInstalled),
            "only the first process-level install succeeds"
        );
        let resolved = resolve_device_status_source(None).expect("global fallback");
        assert!(
            Arc::ptr_eq(&resolved, &global),
            "the first source stays installed"
        );
        assert!(Arc::ptr_eq(
            &resolve_device_status_source(Some(instance.clone())).expect("instance source"),
            &instance
        ));
        // 页面实例注入优先于进程级安装槽。
        let model = DeviceBridgeModel::for_source(
            resolve_device_status_source(Some(instance.clone()))
                .as_deref()
                .expect("source"),
        );
        assert_eq!(
            match model.state() {
                DeviceBridgeState::Loaded(snapshot) => snapshot.summary(),
                other => panic!("expected loaded snapshot, got {other:?}"),
            },
            DeviceBridgeSummary::WaitingForSignIn
        );
        assert!(clear_installed_device_status_source());
        assert!(!clear_installed_device_status_source());
        assert!(resolve_device_status_source(None).is_none());
        assert!(
            install_device_status_source(instance).is_ok(),
            "slot can be reused after an explicit clear"
        );
    }
}
