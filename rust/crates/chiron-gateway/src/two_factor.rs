//! 两步验证（TOTP，RFC 6238）后端安全闭环：TOTP、认证加密密钥环、恢复码与 HTTP 端点。
//!
//! 与旧 main 的 Electron 本地 2FA 保持同样的产品语义（可选、默认关闭、启用先验证一次、
//! 同一时间步只能用一次、恢复码只显示一次、停用/重新生成需要密码复核），但保护对象从
//! “本机解锁”扩展为“网关登录签发会话”。
//!
//! # 流程
//!
//! 1. `GET {TWO_FACTOR_PATH}`：当前用户的 2FA 状态（不含任何密钥/恢复码/哈希）；
//! 2. `POST {TWO_FACTOR_PATH}/setup`：生成独立 CSPRNG 密钥（20 字节 base32）与 otpauth URI，
//!    只写入 pending 密文并返回给当前会话一次；已启用返回 409；
//! 3. `POST {TWO_FACTOR_PATH}/enable`：提交当前 TOTP 验证 pending 密钥，成功后才激活并生成
//!    一组一次性恢复码（明文仅在本响应出现一次）；激活时消耗该时间步；
//! 4. 登录（`POST /v1/auth/session`，并兼容别名 `POST /v1/auth/login`）：用户名口令通过后，
//!    若账号已启用 2FA，则必须再提交 `code`（6 位 TOTP 或恢复码）；缺少返回 401
//!    `two_factor_required`，错误/过期返回 401 `two_factor_invalid`，重放时间步返回 401
//!    `two_factor_replayed`。只有验证成功并原子消费后才签发会话令牌；错误路径绝不签发。
//! 5. `POST {TWO_FACTOR_PATH}/disable`：已登录会话 + 当前口令复核后清空密钥、时间步与恢复码；
//!    `POST {TWO_FACTOR_PATH}/recovery-codes/regenerate`：重新生成恢复码，旧码立即失效。
//!
//! 所有 2FA 管理端点只接受交互式登录会话令牌；有效 API Key 访问返回 403。目标用户固定
//! 来自 Bearer 会话，不存在由请求体指定 `user_id` 的入口；跨用户/跨租户不可见。
//!
//! # 密钥与加密
//!
//! TOTP 密钥绝不落明文。网关用 AES-256-GCM 加密（随机 96-bit nonce，AAD 绑定
//! `user_id + active/pending`，不绑定 tenant 以便用户跨租户迁移后仍能解密）后把密文
//! BLOB 交给 store；恢复码只保存带独立
//! 随机盐的 SHA-256 哈希。密钥来自部署提供的密钥环环境变量 [`TWO_FACTOR_KEY_ENV`]：
//! 逗号分隔的一个或多个 32 字节密钥（64 位十六进制或标准 base64）；列表第一个用于加密，
//! 所有密钥都用于尝试解密（支持轮换旧密文）。测试可通过
//! [`AppState::with_two_factor_keys`] 显式注入。**没有默认/硬编码密钥**：密钥环为空时
//! setup/enable/登录验证一律 fail-closed（503 `two_factor_key_unavailable`），但状态查询、
//! 停用与恢复码登录仍可用（它们不解密 TOTP 密钥），避免密钥丢失导致账号被永久锁死。
//! 密文损坏/密钥不匹配同样 fail-closed（503），不会静默降级为“未启用”。
//!
//! # 防重放与限速
//!
//! 已接受的时间步（包括启用时验证的那一个）写入 `last_used_step`，之后只接受严格更大的
//! 时间步；store 在 IMMEDIATE 事务内完成比较与更新，并用密文 CAS 确认这次验证针对的仍是
//! 当前 active 密钥（pending 激活同理，被并发 setup 替换的旧 pending 不会被激活），并发
//! 重放只有一个成功。TOTP 登录与
//! 恢复码登录共用现有进程内口令登录限流器（键为 `two-factor:{tenant}:{user}` + 来源 IP），
//! 错误码尝试达到阈值后窗口内返回 429（不校验验证码）。限流不跨进程共享。
//! 恢复码消费以 `used_at IS NULL` 为条件原子更新，重复/并发提交同一码只有一个成功。
//!
//! # local owner 免密旁路（明确的产品取舍）
//!
//! 本地桌面模式默认允许 loopback 来源通过 `POST /v1/auth/session`（无凭据）免口令铸造
//! 本地 owner 会话。这条旁路会绕过密码与第二因素，因此本实现有两道可测试不变量：
//! - 生效中的 `local_bootstrap` 为真时，**本地 owner 账号不能 setup/enable 2FA**（409
//!   `local_bootstrap_two_factor_forbidden`）；
//! - 即使该开关在启用 2FA 之后被重新打开（它是管理员可热更新设置），`local_bootstrap`
//!   登录路径在签发会话前检查 owner 的 2FA 状态：已启用则返回 403
//!   `local_bootstrap_two_factor_forbidden`，绝不签发免密会话。
//!
//! 因此“已启用 2FA 的账号不能通过 local_bootstrap 获得会话”在 gateway 层始终成立。代价是：
//! 本地 owner 想在本地网关启用 2FA，必须先关闭 `local_bootstrap`、为 owner 设置口令并通过
//! “口令 + 第二因素”登录；启用后若 owner 既没有口令又丢失全部已登录会话，就只剩管理员
//! 关闭 `local_bootstrap` / 通过带口令的其它账号处理。桌面端本地 UI 目前尚未接线这些端点
//! （见模块报告）：`chiron-server` 已在自身启动与 HTTP 守卫中强制关闭 `local_bootstrap`，
//! remote/server 部署不存在这条旁路。
//!
//! # 尚未接线
//!
//! 仅交付后端与测试：client / UI / desktop / Electron 旧的两步验证面板仍走本地 IPC，
//! 还没有调用本模块的 HTTP 端点；这不是可用的端到端产品功能，启用 2FA 后旧 UI 不会提示
//! 第二因素。

use std::collections::HashSet;
use std::fmt;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::Engine as _;
use chiron_store::{
    SqliteStore, StoreError, TwoFactorActivationOutcome, TwoFactorDisableOutcome,
    TwoFactorRecoveryOutcome, TwoFactorRecoveryReplaceOutcome, TwoFactorSetupOutcome,
    TwoFactorStepOutcome,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::auth::AuthUser;
use crate::config::{ERROR_CODE_UNAUTHORIZED, ERROR_MESSAGE_UNAUTHORIZED, LOCAL_OWNER_EMAIL};
use crate::error::error_response;
use crate::id::hex_encode;
use crate::login_rate_limit::LoginAttemptKey;
use crate::router::{
    current_password_incorrect, current_password_required, internal_error, login_rate_limited,
    parse_body, parse_required_body, read_json_body, require_authenticated, success_json,
};

/// 2FA 状态 / 设置根路径。
pub const TWO_FACTOR_PATH: &str = "/v1/auth/two-factor";
/// 开始启用（生成 pending 密钥）的路径。
pub const TWO_FACTOR_SETUP_PATH: &str = "/v1/auth/two-factor/setup";
/// 提交 TOTP 激活 2FA 的路径。
pub const TWO_FACTOR_ENABLE_PATH: &str = "/v1/auth/two-factor/enable";
/// 停用 2FA 的路径。
pub const TWO_FACTOR_DISABLE_PATH: &str = "/v1/auth/two-factor/disable";
/// 重新生成恢复码的路径。
pub const TWO_FACTOR_RECOVERY_CODES_PATH: &str = "/v1/auth/two-factor/recovery-codes/regenerate";
/// 旧 Go 网关的登录别名路径；与 `/v1/auth/session` 共用同一个处理器。
pub const AUTH_LOGIN_ALIAS_PATH: &str = "/v1/auth/login";

/// 部署密钥环环境变量名：逗号分隔的 32 字节密钥（hex 或 base64），第一个为当前加密密钥。
pub const TWO_FACTOR_KEY_ENV: &str = "CHIRON_GATEWAY_TWO_FACTOR_KEY";
/// 密钥环允许的最大密钥数（轮换窗口）。
pub const TWO_FACTOR_KEYRING_MAX_KEYS: usize = 8;
/// 认证加密密文格式版本。
pub const TWO_FACTOR_CIPHER_VERSION: u8 = 1;
/// AES-GCM 随机 nonce 长度（字节）。
pub const TWO_FACTOR_NONCE_BYTES: usize = 12;
/// AES-GCM 认证标签长度（字节）。
pub const TWO_FACTOR_TAG_BYTES: usize = 16;

/// otpauth URI 的发行方。
pub const TWO_FACTOR_ISSUER: &str = "Chiron";
/// TOTP 时间步长（秒）。
pub const TOTP_STEP_SECONDS: u64 = 30;
/// TOTP 输出位数。
pub const TOTP_DIGITS: u32 = 6;
/// 允许的时钟漂移（时间步）：前/当前/后共 3 个窗口。
pub const TOTP_ALLOWED_DRIFT_STEPS: i64 = 1;
/// TOTP 密钥随机字节数（160 bit，RFC 4226 建议的最小长度）。
pub const TOTP_SECRET_BYTES: usize = 20;
/// 恢复码数量。
pub const RECOVERY_CODE_COUNT: usize = 10;
/// 每个恢复码的字符组数。
pub const RECOVERY_CODE_GROUPS: usize = 3;
/// 每组字符数；总长 12 个字符（约 59 bit 熵）。
pub const RECOVERY_CODE_GROUP_CHARS: usize = 4;
/// 恢复码总字符数。
pub const RECOVERY_CODE_CHARS: usize = RECOVERY_CODE_GROUPS * RECOVERY_CODE_GROUP_CHARS;
/// 恢复码字符集：去掉易混的 0/O/1/I/L。
pub const RECOVERY_CODE_ALPHABET: &[u8; 31] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
/// 恢复码盐长度（字节）。
pub const RECOVERY_CODE_SALT_BYTES: usize = 16;

/// 错误码：已启用 2FA 的账号登录时未提供第二因素。
pub const ERROR_CODE_TWO_FACTOR_REQUIRED: &str = "two_factor_required";
/// 错误码：第二因素验证码错误或已过期（登录 401 / 启用 400）。
pub const ERROR_CODE_TWO_FACTOR_INVALID: &str = "two_factor_invalid";
/// 错误码：TOTP 时间步已被接受（重放）。
pub const ERROR_CODE_TWO_FACTOR_REPLAYED: &str = "two_factor_replayed";
/// 错误码：部署未配置可用的 2FA 密钥环，或密文无法用密钥环解密（503 fail-closed）。
pub const ERROR_CODE_TWO_FACTOR_KEY_UNAVAILABLE: &str = "two_factor_key_unavailable";
/// 错误码：当前部署没有 SQLite 2FA 存储（内存后端），2FA 不可用（503）。
pub const ERROR_CODE_TWO_FACTOR_UNAVAILABLE: &str = "two_factor_unavailable";
/// 错误码：已启用时再次 setup/enable。
pub const ERROR_CODE_TWO_FACTOR_ALREADY_ENABLED: &str = "two_factor_already_enabled";
/// 错误码：未启用时停用恢复码/重新生成。
pub const ERROR_CODE_TWO_FACTOR_NOT_ENABLED: &str = "two_factor_not_enabled";
/// 错误码：enable/重新生成之前必须先 setup 或先启用。
pub const ERROR_CODE_TWO_FACTOR_SETUP_REQUIRED: &str = "two_factor_setup_required";
/// 错误码：local bootstrap 与 2FA 冲突（setup/enable 409，免密登录 403）。
pub const ERROR_CODE_TWO_FACTOR_LOCAL_BOOTSTRAP: &str = "local_bootstrap_two_factor_forbidden";

/// 400 文案：登录时缺少第二因素（实际使用 401）。
pub const ERROR_MESSAGE_TWO_FACTOR_REQUIRED: &str = "two-factor verification code required";
/// 401/400 文案：第二因素验证码错误或过期。
pub const ERROR_MESSAGE_TWO_FACTOR_INVALID: &str = "invalid two-factor verification code";
/// 401 文案：该 TOTP 时间步已经使用过。
pub const ERROR_MESSAGE_TWO_FACTOR_REPLAYED: &str = "two-factor verification code was already used";
/// 503 文案：密钥环不可用/密文不可解密。
pub const ERROR_MESSAGE_TWO_FACTOR_KEY_UNAVAILABLE: &str =
    "two-factor encryption key is unavailable";
/// 503 文案：部署没有 2FA 存储。
pub const ERROR_MESSAGE_TWO_FACTOR_UNAVAILABLE: &str =
    "two-factor authentication is not available on this deployment";
/// 409 文案：已启用。
pub const ERROR_MESSAGE_TWO_FACTOR_ALREADY_ENABLED: &str =
    "two-factor authentication is already enabled";
/// 409 文案：未启用。
pub const ERROR_MESSAGE_TWO_FACTOR_NOT_ENABLED: &str = "two-factor authentication is not enabled";
/// 409 文案：需要先 setup。
pub const ERROR_MESSAGE_TWO_FACTOR_SETUP_REQUIRED: &str =
    "start two-factor setup before enabling it";
/// 文案：local bootstrap 冲突。
pub const ERROR_MESSAGE_TWO_FACTOR_LOCAL_BOOTSTRAP: &str = "local bootstrap cannot be used with two-factor authentication; disable local bootstrap and sign in with a password and second factor";

const TWO_FACTOR_AAD_DOMAIN: &str = "chiron-two-factor-v1";
const PENDING_PURPOSE: &str = "pending";
const ACTIVE_PURPOSE: &str = "active";
const RECOVERY_HASH_DOMAIN: &[u8] = b"chiron-two-factor-recovery-v1";

/// 2FA 服务错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorServiceError {
    /// 没有密钥或密文无法解密；必须 fail-closed（503）。
    KeyUnavailable,
    /// SQLite 存储失败（500）。
    StoreUnavailable,
    /// 会话用户已不在库中（401）。
    UserGone,
    /// 用户已经启用（setup 的并发竞态；调用方映射为 409）。
    AlreadyEnabled,
}

impl fmt::Display for TwoFactorServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KeyUnavailable => f.write_str("two-factor encryption key is unavailable"),
            Self::StoreUnavailable => f.write_str("two-factor storage is unavailable"),
            Self::UserGone => f.write_str("two-factor user no longer exists"),
            Self::AlreadyEnabled => f.write_str("two-factor authentication is already enabled"),
        }
    }
}

impl std::error::Error for TwoFactorServiceError {}

/// 对外 2FA 状态视图（**绝不**包含 TOTP 密钥、密文、恢复码或哈希）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorStatus {
    /// 是否已启用。
    pub enabled: bool,
    /// 是否已开始 setup 但尚未启用。
    pub pending: bool,
    /// 剩余可用恢复码数量。
    pub recovery_codes_left: i64,
    /// 启用时间（Unix 毫秒）。
    pub enabled_at: Option<i64>,
    /// 当前部署是否配置了至少一个 2FA 加密密钥。
    pub key_available: bool,
}

/// setup 成功响应：pending 密钥只在 setup 响应中返回（启用前）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TwoFactorSetupView {
    /// 待启用的 base32 TOTP 密钥（用于手动输入/生成二维码）。
    pub secret: String,
    /// 供认证器扫码的 `otpauth://totp/...` URI。
    pub otpauth_uri: String,
    /// 时间步长（秒）。
    pub period: u64,
    /// 输出位数。
    pub digits: u32,
    /// 摘要算法。
    pub algorithm: &'static str,
}

impl fmt::Debug for TwoFactorSetupView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorSetupView")
            .field("secret", &"<redacted>")
            .field("otpauth_uri", &"<redacted>")
            .field("period", &self.period)
            .field("digits", &self.digits)
            .field("algorithm", &self.algorithm)
            .finish()
    }
}

/// enable / 重新生成恢复码的响应：明文恢复码只在这里出现一次。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryCodesView {
    /// 当前是否已启用（enable 成功后为真）。
    pub enabled: bool,
    /// 新生成的明文恢复码；仅本次响应出现，服务端只保存哈希。
    pub recovery_codes: Vec<String>,
    /// 剩余可用恢复码数量。
    pub recovery_codes_left: i64,
}

impl fmt::Debug for RecoveryCodesView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecoveryCodesView")
            .field("enabled", &self.enabled)
            .field("recovery_codes", &"<redacted>")
            .field("recovery_codes_left", &self.recovery_codes_left)
            .finish()
    }
}

/// 启用 2FA 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableOutcome {
    /// 启用成功，附带仅显示一次的明文恢复码。
    Enabled {
        /// 明文恢复码。
        recovery_codes: Vec<String>,
    },
    /// 已经启用。
    AlreadyEnabled,
    /// 没有 pending 密钥（未 setup 或被并发启用）。
    SetupRequired,
    /// 提交的 TOTP 无效或过期。
    InvalidCode,
}

/// 重新生成恢复码的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegenerateRecoveryOutcome {
    /// 重新生成成功，旧码全部失效。
    Regenerated {
        /// 新的明文恢复码。
        recovery_codes: Vec<String>,
    },
    /// 尚未启用 2FA。
    NotEnabled,
}

/// 登录时第二因素验证结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginSecondFactorOutcome {
    /// 账号未启用 2FA（调用方可直接签发会话）。
    NotEnabled,
    /// TOTP 验证成功并已消费该时间步。
    TotpAccepted,
    /// 恢复码验证成功并已标记为已用。
    RecoveryAccepted,
    /// 验证码错误、过期或恢复码无效。
    Invalid,
    /// TOTP 时间步重放。
    Replayed,
}

/// 部署侧的 2FA 认证加密密钥环。
///
/// 第一个密钥用于加密新密文，所有密钥依次用于解密（支持轮换）。`Debug` 只输出密钥数量。
#[derive(Clone)]
pub struct TwoFactorKeyring {
    keys: Vec<[u8; 32]>,
}

impl fmt::Debug for TwoFactorKeyring {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorKeyring")
            .field("keys", &self.keys.len())
            .finish()
    }
}

impl Default for TwoFactorKeyring {
    fn default() -> Self {
        Self::empty()
    }
}

impl TwoFactorKeyring {
    /// 构造空密钥环（fail-closed：不能 setup/启用/解密）。
    pub fn empty() -> Self {
        Self { keys: Vec::new() }
    }

    /// 用显式密钥列表构造密钥环；空列表等同于 [`TwoFactorKeyring::empty`]。
    ///
    /// 最多接受 [`TWO_FACTOR_KEYRING_MAX_KEYS`] 个密钥；多余密钥忽略。相同密钥会去重。
    pub fn new(keys: Vec<[u8; 32]>) -> Self {
        let mut unique: Vec<[u8; 32]> = Vec::new();
        for key in keys {
            if unique.len() >= TWO_FACTOR_KEYRING_MAX_KEYS {
                break;
            }
            if !unique.contains(&key) {
                unique.push(key);
            }
        }
        Self { keys: unique }
    }

    /// 是否没有任何密钥。
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// 密钥数量。
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// 解析密钥环字符串：逗号分隔、每项为 32 字节的 64 位十六进制或标准 base64。
    ///
    /// 空白项被忽略；整个字符串为空返回空密钥环（不是错误）。任何一项格式非法都返回
    /// 错误且**不保留任何密钥**（调用方应 fail-closed，不能部分信任配置）。错误信息不包含
    /// 密钥值。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut keys: Vec<[u8; 32]> = Vec::new();
        for (index, item) in raw.split(',').enumerate() {
            let item = item.trim();
            if item.is_empty() {
                continue;
            }
            if keys.len() >= TWO_FACTOR_KEYRING_MAX_KEYS {
                return Err(format!(
                    "too many two-factor keys; at most {TWO_FACTOR_KEYRING_MAX_KEYS} are allowed"
                ));
            }
            let decoded = decode_key(item)
                .map_err(|reason| format!("two-factor key #{} is invalid: {reason}", index + 1))?;
            if !keys.contains(&decoded) {
                keys.push(decoded);
            }
        }
        Ok(Self { keys })
    }

    /// 从部署环境变量 [`TWO_FACTOR_KEY_ENV`] 读取密钥环；未设置/空白返回空密钥环。
    pub fn from_env() -> Result<Self, String> {
        match std::env::var(TWO_FACTOR_KEY_ENV) {
            Ok(raw) => Self::parse(&raw),
            Err(std::env::VarError::NotPresent) => Ok(Self::empty()),
            Err(std::env::VarError::NotUnicode(_)) => {
                Err(format!("{TWO_FACTOR_KEY_ENV} must be valid UTF-8"))
            }
        }
    }
}

/// 解析单个 32 字节密钥：64 位十六进制或标准 base64。
fn decode_key(item: &str) -> Result<[u8; 32], String> {
    let bytes = if item.len() == 64 && item.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        decode_hex(item).ok_or_else(|| "expected 64 hexadecimal characters".to_owned())?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(item)
            .map_err(|_| "expected a 64-character hex or standard base64 32-byte key".to_owned())?
    };
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "decoded key must be exactly 32 bytes".to_owned())?;
    Ok(key)
}

/// 2FA 服务：共享的 SQLite 存储 + 部署密钥环。
pub struct TwoFactorService {
    store: Arc<SqliteStore>,
    keyring: TwoFactorKeyring,
}

impl fmt::Debug for TwoFactorService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorService")
            .field("keys", &self.keyring.len())
            .finish_non_exhaustive()
    }
}

impl TwoFactorService {
    /// 用共享存储与密钥环构造服务。
    pub fn new(store: Arc<SqliteStore>, keyring: TwoFactorKeyring) -> Self {
        Self { store, keyring }
    }

    /// 共享的底层存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }

    /// 当前服务是否具备可用的加密密钥。
    pub fn key_available(&self) -> bool {
        !self.keyring.is_empty()
    }

    /// 当前用户的 2FA 状态视图；不读取或返回任何密钥材料。
    pub fn status(&self, user: &AuthUser) -> Result<TwoFactorStatus, TwoFactorServiceError> {
        let record = self
            .store
            .get_two_factor(user.tenant_id, &user.id)
            .map_err(store_error)?;
        Ok(match record {
            Some(record) => TwoFactorStatus {
                enabled: record.enabled,
                pending: record.has_pending(),
                recovery_codes_left: record.recovery_codes_left,
                enabled_at: record.enabled_at,
                key_available: self.key_available(),
            },
            None => TwoFactorStatus {
                enabled: false,
                pending: false,
                recovery_codes_left: 0,
                enabled_at: None,
                key_available: self.key_available(),
            },
        })
    }

    /// 当前用户是否已启用 2FA（不要求密钥可用，用于登录/免密旁路判定）。
    pub fn is_enabled(&self, user: &AuthUser) -> Result<bool, TwoFactorServiceError> {
        let record = self
            .store
            .get_two_factor(user.tenant_id, &user.id)
            .map_err(store_error)?;
        Ok(record.is_some_and(|record| record.enabled))
    }

    /// 开始设置：生成独立 TOTP 密钥、加密为 pending 密文并写入 store。
    ///
    /// 返回给当前会话的明文密钥/URI 只应显示给正在设置的用户；服务端之后只能解密 pending
    /// 用于 enable 验证。
    pub fn setup(
        &self,
        user: &AuthUser,
        now_ms: i64,
    ) -> Result<TwoFactorSetupView, TwoFactorServiceError> {
        if !self.key_available() {
            return Err(TwoFactorServiceError::KeyUnavailable);
        }
        let secret = generate_totp_secret();
        let aad = associated_data(user, PENDING_PURPOSE);
        let ciphertext = self
            .encrypt(&secret, &aad)
            .ok_or(TwoFactorServiceError::KeyUnavailable)?;
        match self
            .store
            .begin_two_factor_setup(user.tenant_id, &user.id, &ciphertext, now_ms)
            .map_err(store_error)?
        {
            TwoFactorSetupOutcome::Started(_) => {}
            TwoFactorSetupOutcome::AlreadyEnabled => {
                return Err(TwoFactorServiceError::AlreadyEnabled);
            }
            TwoFactorSetupOutcome::NotFound => return Err(TwoFactorServiceError::UserGone),
        }
        Ok(TwoFactorSetupView {
            otpauth_uri: otpauth_uri(&secret, &account_label(user)),
            secret,
            period: TOTP_STEP_SECONDS,
            digits: TOTP_DIGITS,
            algorithm: "SHA1",
        })
    }

    /// 验证 pending 密钥上的 TOTP；成功才激活、生成恢复码哈希并写入。
    ///
    /// 激活时把命中的时间步写入 `last_used_step`，该时间步之后不能再用于登录。
    pub fn enable(
        &self,
        user: &AuthUser,
        code: &str,
        now_ms: i64,
    ) -> Result<EnableOutcome, TwoFactorServiceError> {
        let record = self
            .store
            .get_two_factor(user.tenant_id, &user.id)
            .map_err(store_error)?;
        let Some(record) = record else {
            return Ok(EnableOutcome::SetupRequired);
        };
        if record.enabled {
            return Ok(EnableOutcome::AlreadyEnabled);
        }
        let Some(pending) = record.pending_secret_enc.as_deref() else {
            return Ok(EnableOutcome::SetupRequired);
        };
        let secret = self
            .decrypt(pending, &associated_data(user, PENDING_PURPOSE))
            .ok_or(TwoFactorServiceError::KeyUnavailable)?;
        let Some(step) = verify_totp(&secret, code, unix_seconds(now_ms)) else {
            return Ok(EnableOutcome::InvalidCode);
        };
        let recovery_codes = generate_recovery_codes();
        let hashes = recovery_codes
            .iter()
            .map(|code| hash_recovery_code(&normalize_recovery_code(code).expect("generated code")))
            .collect::<Vec<_>>();
        let ciphertext = self
            .encrypt(&secret, &associated_data(user, ACTIVE_PURPOSE))
            .ok_or(TwoFactorServiceError::KeyUnavailable)?;
        match self
            .store
            .activate_two_factor(
                user.tenant_id,
                &user.id,
                pending,
                &ciphertext,
                step,
                &hashes,
                now_ms,
            )
            .map_err(store_error)?
        {
            TwoFactorActivationOutcome::Activated(_) => {
                Ok(EnableOutcome::Enabled { recovery_codes })
            }
            TwoFactorActivationOutcome::AlreadyEnabled => Ok(EnableOutcome::AlreadyEnabled),
            TwoFactorActivationOutcome::NotPending => Ok(EnableOutcome::SetupRequired),
            TwoFactorActivationOutcome::NotFound => Err(TwoFactorServiceError::UserGone),
        }
    }

    /// 停用 2FA（不要求密文可解密；调用方必须已完成当前口令复核）。
    pub fn disable(
        &self,
        user: &AuthUser,
        now_ms: i64,
    ) -> Result<TwoFactorStatus, TwoFactorServiceError> {
        match self
            .store
            .disable_two_factor(user.tenant_id, &user.id, now_ms)
            .map_err(store_error)?
        {
            TwoFactorDisableOutcome::Disabled { .. } => self.status(user),
            TwoFactorDisableOutcome::NotFound => Err(TwoFactorServiceError::UserGone),
        }
    }

    /// 重新生成恢复码（要求已启用；不要求 TOTP 密钥可解密，旧码全部失效）。
    pub fn regenerate_recovery_codes(
        &self,
        user: &AuthUser,
        now_ms: i64,
    ) -> Result<RegenerateRecoveryOutcome, TwoFactorServiceError> {
        let recovery_codes = generate_recovery_codes();
        let hashes = recovery_codes
            .iter()
            .map(|code| hash_recovery_code(&normalize_recovery_code(code).expect("generated code")))
            .collect::<Vec<_>>();
        match self
            .store
            .replace_two_factor_recovery_codes(user.tenant_id, &user.id, &hashes, now_ms)
            .map_err(store_error)?
        {
            TwoFactorRecoveryReplaceOutcome::Replaced { .. } => {
                Ok(RegenerateRecoveryOutcome::Regenerated { recovery_codes })
            }
            TwoFactorRecoveryReplaceOutcome::NotEnabled => {
                Ok(RegenerateRecoveryOutcome::NotEnabled)
            }
            TwoFactorRecoveryReplaceOutcome::NotFound => Err(TwoFactorServiceError::UserGone),
        }
    }

    /// 验证登录第二因素并原子消费：6 位数字按 TOTP，其余按一次性恢复码。
    ///
    /// TOTP 需要解密 active 密钥（密钥不可用 → `KeyUnavailable`）；恢复码只比对/消费
    /// 哈希，因此即使 TOTP 密钥无法解密，恢复码登录仍然可用（避免锁死账号）。
    pub fn verify_login(
        &self,
        user: &AuthUser,
        code: &str,
        now_ms: i64,
    ) -> Result<LoginSecondFactorOutcome, TwoFactorServiceError> {
        let record = self
            .store
            .get_two_factor(user.tenant_id, &user.id)
            .map_err(store_error)?;
        let Some(record) = record else {
            return Ok(LoginSecondFactorOutcome::NotEnabled);
        };
        if !record.enabled {
            return Ok(LoginSecondFactorOutcome::NotEnabled);
        }
        let Some(active) = record.secret_enc.as_deref() else {
            // CHECK 约束下不可达；保持 fail-closed，不把损坏状态当作未启用。
            return Err(TwoFactorServiceError::StoreUnavailable);
        };
        if looks_like_totp(code) {
            let secret = self
                .decrypt(active, &associated_data(user, ACTIVE_PURPOSE))
                .ok_or(TwoFactorServiceError::KeyUnavailable)?;
            let Some(step) = verify_totp(&secret, code, unix_seconds(now_ms)) else {
                return Ok(LoginSecondFactorOutcome::Invalid);
            };
            return match self
                .store
                .consume_two_factor_step(user.tenant_id, &user.id, active, step, now_ms)
                .map_err(store_error)?
            {
                TwoFactorStepOutcome::Accepted => Ok(LoginSecondFactorOutcome::TotpAccepted),
                TwoFactorStepOutcome::Replayed => Ok(LoginSecondFactorOutcome::Replayed),
                TwoFactorStepOutcome::SecretChanged
                | TwoFactorStepOutcome::NotEnabled
                | TwoFactorStepOutcome::NotFound => Ok(LoginSecondFactorOutcome::Invalid),
            };
        }
        let Some(normalized) = normalize_recovery_code(code) else {
            return Ok(LoginSecondFactorOutcome::Invalid);
        };
        let hashes = self
            .store
            .unused_two_factor_recovery_hashes(user.tenant_id, &user.id)
            .map_err(store_error)?;
        let Some(matched) = hashes
            .iter()
            .find(|hash| verify_recovery_code(&normalized, hash))
        else {
            return Ok(LoginSecondFactorOutcome::Invalid);
        };
        match self
            .store
            .consume_two_factor_recovery_code(user.tenant_id, &user.id, matched, now_ms)
            .map_err(store_error)?
        {
            TwoFactorRecoveryOutcome::Consumed => Ok(LoginSecondFactorOutcome::RecoveryAccepted),
            TwoFactorRecoveryOutcome::Invalid
            | TwoFactorRecoveryOutcome::NotEnabled
            | TwoFactorRecoveryOutcome::NotFound => Ok(LoginSecondFactorOutcome::Invalid),
        }
    }

    /// 用当前（首个）密钥加密并绑定 AAD；无密钥或加密失败返回 `None`。
    fn encrypt(&self, plaintext: &str, aad: &[u8]) -> Option<Vec<u8>> {
        let key = self.keyring.keys.first()?;
        let cipher = Aes256Gcm::new_from_slice(key).ok()?;
        let mut nonce = [0u8; TWO_FACTOR_NONCE_BYTES];
        getrandom::fill(&mut nonce).ok()?;
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: plaintext.as_bytes(),
                    aad,
                },
            )
            .ok()?;
        let mut out = Vec::with_capacity(1 + TWO_FACTOR_NONCE_BYTES + ciphertext.len());
        out.push(TWO_FACTOR_CIPHER_VERSION);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ciphertext);
        Some(out)
    }

    /// 依次尝试密钥环中的密钥解密；格式/版本/认证标签不合法返回 `None`。
    fn decrypt(&self, blob: &[u8], aad: &[u8]) -> Option<String> {
        if blob.len() < 1 + TWO_FACTOR_NONCE_BYTES + TWO_FACTOR_TAG_BYTES {
            return None;
        }
        if blob[0] != TWO_FACTOR_CIPHER_VERSION {
            return None;
        }
        let nonce = &blob[1..1 + TWO_FACTOR_NONCE_BYTES];
        let ciphertext = &blob[1 + TWO_FACTOR_NONCE_BYTES..];
        for key in &self.keyring.keys {
            let Ok(cipher) = Aes256Gcm::new_from_slice(key) else {
                continue;
            };
            let Ok(plaintext) = cipher.decrypt(
                Nonce::from_slice(nonce),
                Payload {
                    msg: ciphertext,
                    aad,
                },
            ) else {
                continue;
            };
            if let Ok(secret) = String::from_utf8(plaintext) {
                return Some(secret);
            }
        }
        None
    }
}

fn store_error(error: StoreError) -> TwoFactorServiceError {
    tracing::error!(%error, "two-factor store operation failed");
    TwoFactorServiceError::StoreUnavailable
}

/// 绑定 user + purpose 的 AEAD 附加数据，防止密文在用户/用途间被调包。
///
/// 刻意不绑定 `tenant_id`：用户被移动到另一个租户时 store 会把 2FA 行一起迁移，但网关
/// 无法重新加密（store 不持有密钥）；若把 tenant 写进 AAD，迁移后 TOTP 会永久无法解密。
/// 跨租户隔离由 store 的 `(tenant_id, user_id)` 查询与 schema 触发器保证。
fn associated_data(user: &AuthUser, purpose: &str) -> Vec<u8> {
    format!("{TWO_FACTOR_AAD_DOMAIN}|{}|{purpose}", user.id).into_bytes()
}

/// 取当前 Unix 秒数（毫秒时间戳非负时取整）。
fn unix_seconds(now_ms: i64) -> u64 {
    u64::try_from(now_ms.max(0) / 1000).unwrap_or(0)
}

/// 当前会话用户的展示账户（用于 otpauth URI 的 label）。
pub fn account_label(user: &AuthUser) -> String {
    if !user.email.trim().is_empty() {
        user.email.trim().to_owned()
    } else if !user.username.trim().is_empty() {
        user.username.trim().to_owned()
    } else {
        user.id.clone()
    }
}

/// 生成 20 字节 CSPRNG 密钥并编码为无 padding 的大写 base32。
pub fn generate_totp_secret() -> String {
    let mut bytes = [0u8; TOTP_SECRET_BYTES];
    getrandom::fill(&mut bytes).expect("operating system CSPRNG is unavailable");
    base32_encode(&bytes)
}

/// 字节 → 大写 base32（RFC 4648，无 padding）。
pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let index = ((buffer >> bits) & 0x1f) as usize;
            out.push(RECOVERY_CODE_ALPHABET_BASE32[index] as char);
        }
    }
    if bits > 0 {
        let index = ((buffer << (5 - bits)) & 0x1f) as usize;
        out.push(RECOVERY_CODE_ALPHABET_BASE32[index] as char);
    }
    out
}

const RECOVERY_CODE_ALPHABET_BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// base32 → 字节（RFC 4648）。容忍小写、空白、`-`、`_` 与 `=` padding；非法字符返回 `None`。
pub fn base32_decode(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() * 5 / 8);
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut seen_any = false;
    for ch in input.chars() {
        if ch.is_ascii_whitespace() || matches!(ch, '-' | '_' | '=') {
            continue;
        }
        let upper = ch.to_ascii_uppercase() as u8;
        let index = RECOVERY_CODE_ALPHABET_BASE32
            .iter()
            .position(|candidate| *candidate == upper)?;
        seen_any = true;
        buffer = (buffer << 5) | u32::try_from(index).ok()?;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
            buffer &= (1u32 << bits) - 1;
        }
    }
    (seen_any && !out.is_empty()).then_some(out)
}

/// 给定时间步计算 HOTP（HMAC-SHA1 + RFC 4226 动态截断），固定 6 位。
pub fn hotp(secret_bytes: &[u8], counter: u64) -> String {
    let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(secret_bytes)
        .expect("HMAC-SHA1 accepts keys of any length");
    mac.update(&counter.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[19] & 0x0f);
    let binary = ((u32::from(digest[offset] & 0x7f)) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    format!("{:06}", binary % 10u32.pow(TOTP_DIGITS))
}

/// 给定 Unix 秒数与 base32 密钥计算 TOTP；密钥非法返回 `None`。
pub fn totp_code(secret: &str, unix_seconds: u64) -> Option<String> {
    let key = base32_decode(secret)?;
    Some(hotp(&key, unix_seconds / TOTP_STEP_SECONDS))
}

/// 校验 TOTP（6 位、±1 步漂移），返回命中的时间步。
///
/// 对 3 个候选时间步逐一做定时安全比较，不因命中位置不同而提前返回。输入不是 6 位数字
/// 时返回 `None`。
pub fn verify_totp(secret: &str, code: &str, unix_seconds: u64) -> Option<i64> {
    let key = base32_decode(secret)?;
    let compact: String = code
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    if compact.len() != TOTP_DIGITS as usize || !compact.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let current = i64::try_from(unix_seconds / TOTP_STEP_SECONDS).ok()?;
    let mut matched: Option<i64> = None;
    for drift in -TOTP_ALLOWED_DRIFT_STEPS..=TOTP_ALLOWED_DRIFT_STEPS {
        let Some(step) = current.checked_add(drift) else {
            continue;
        };
        if step < 0 {
            continue;
        }
        let expected = hotp(&key, u64::try_from(step).ok()?);
        if constant_time_eq(expected.as_bytes(), compact.as_bytes()) && matched.is_none() {
            matched = Some(step);
        }
    }
    matched
}

/// 构造 `otpauth://totp/Issuer:Account?...` URI（label 与 query 均做百分号编码）。
pub fn otpauth_uri(secret: &str, account: &str) -> String {
    let label = format!("{TWO_FACTOR_ISSUER}:{account}");
    format!(
        "otpauth://totp/{}?secret={}&issuer={}&algorithm=SHA1&digits={}&period={}",
        percent_encode(&label),
        percent_encode(secret),
        percent_encode(TWO_FACTOR_ISSUER),
        TOTP_DIGITS,
        TOTP_STEP_SECONDS,
    )
}

/// RFC 3986 非保留字符之外的字节全部百分号编码（不使用 `+` 表示空格）。
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push_str(&format!("{byte:02X}"));
        }
    }
    out
}

/// 生成一组独立的随机一次性恢复码（`XXXX-XXXX-XXXX`，默认 10 个、互不重复）。
pub fn generate_recovery_codes() -> Vec<String> {
    let mut codes = Vec::with_capacity(RECOVERY_CODE_COUNT);
    let mut seen = HashSet::with_capacity(RECOVERY_CODE_COUNT);
    while codes.len() < RECOVERY_CODE_COUNT {
        let mut chars = Vec::with_capacity(RECOVERY_CODE_CHARS);
        for _ in 0..RECOVERY_CODE_CHARS {
            chars.push(char::from(random_alphabet_byte()));
        }
        let mut code = String::with_capacity(RECOVERY_CODE_CHARS + 2);
        for (index, ch) in chars.iter().enumerate() {
            if index > 0 && index % RECOVERY_CODE_GROUP_CHARS == 0 {
                code.push('-');
            }
            code.push(*ch);
        }
        if seen.insert(code.clone()) {
            codes.push(code);
        }
    }
    codes
}

/// 用拒绝采样从 256 取值中均匀取出恢复码字符（248 = 31 × 8）。
fn random_alphabet_byte() -> u8 {
    loop {
        let mut byte = [0u8; 1];
        getrandom::fill(&mut byte).expect("operating system CSPRNG is unavailable");
        if byte[0] < 248 {
            return RECOVERY_CODE_ALPHABET[usize::from(byte[0] % 31)];
        }
    }
}

/// 归一化恢复码：只接受 ASCII 字母数字、空白、`-`、`_`，去掉分隔符后转大写并要求 12 位。
pub fn normalize_recovery_code(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(RECOVERY_CODE_CHARS);
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else if ch.is_ascii_whitespace() || matches!(ch, '-' | '_') {
            // 用户抄写时的大小写/空格/连字符差异不影响使用。
        } else {
            return None;
        }
    }
    (out.len() == RECOVERY_CODE_CHARS).then_some(out)
}

/// 对一个已归一化的恢复码生成带独立随机盐的 SHA-256 哈希（明文码不进库）。
///
/// 恢复码具有约 59 bit 熵，因此使用加盐 SHA-256（不是低熵口令，不需要慢哈希）。
pub fn hash_recovery_code(normalized: &str) -> String {
    let mut salt = [0u8; RECOVERY_CODE_SALT_BYTES];
    getrandom::fill(&mut salt).expect("operating system CSPRNG is unavailable");
    let digest = recovery_digest(&salt, normalized);
    format!(
        "sha256${}${}",
        hex_encode(&salt),
        hex_encode(digest.as_slice())
    )
}

fn recovery_digest(salt: &[u8], normalized: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(RECOVERY_HASH_DOMAIN);
    hasher.update(salt);
    hasher.update(normalized.as_bytes());
    hasher.finalize().into()
}

/// 用存储的 `sha256$salt$digest` 验证一个已归一化的恢复码（定时安全比较）。
pub fn verify_recovery_code(normalized: &str, stored: &str) -> bool {
    let mut parts = stored.split('$');
    let (Some(algorithm), Some(salt_hex), Some(expected_hex), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if algorithm != "sha256" {
        return false;
    }
    let Some(salt) = decode_hex(salt_hex) else {
        return false;
    };
    if salt.len() != RECOVERY_CODE_SALT_BYTES {
        return false;
    }
    let Some(expected) = decode_hex(expected_hex) else {
        return false;
    };
    if expected.len() != 32 {
        return false;
    }
    let actual = recovery_digest(&salt, normalized);
    constant_time_eq(&actual, &expected)
}

/// 一个登录验证码是否呈 TOTP 形状（忽略空白后恰好 6 位 ASCII 数字）。
fn looks_like_totp(code: &str) -> bool {
    let compact: String = code
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    compact.len() == TOTP_DIGITS as usize && compact.bytes().all(|byte| byte.is_ascii_digit())
}

/// 定时安全字节比较（长度不同直接返回 false）。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// 小写十六进制解码；长度为奇数或含非法字符返回 `None`。
fn decode_hex(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// HTTP 处理器
// ---------------------------------------------------------------------------

fn two_factor_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_TWO_FACTOR_UNAVAILABLE,
        ERROR_MESSAGE_TWO_FACTOR_UNAVAILABLE,
    )
}

fn key_unavailable() -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        ERROR_CODE_TWO_FACTOR_KEY_UNAVAILABLE,
        ERROR_MESSAGE_TWO_FACTOR_KEY_UNAVAILABLE,
    )
}

fn already_enabled() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_TWO_FACTOR_ALREADY_ENABLED,
        ERROR_MESSAGE_TWO_FACTOR_ALREADY_ENABLED,
    )
}

fn not_enabled() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_TWO_FACTOR_NOT_ENABLED,
        ERROR_MESSAGE_TWO_FACTOR_NOT_ENABLED,
    )
}

fn setup_required() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_TWO_FACTOR_SETUP_REQUIRED,
        ERROR_MESSAGE_TWO_FACTOR_SETUP_REQUIRED,
    )
}

fn invalid_code(status: StatusCode) -> Response {
    error_response(
        status,
        ERROR_CODE_TWO_FACTOR_INVALID,
        ERROR_MESSAGE_TWO_FACTOR_INVALID,
    )
}

fn local_bootstrap_conflict(status: StatusCode) -> Response {
    error_response(
        status,
        ERROR_CODE_TWO_FACTOR_LOCAL_BOOTSTRAP,
        ERROR_MESSAGE_TWO_FACTOR_LOCAL_BOOTSTRAP,
    )
}

fn service_error_response(error: TwoFactorServiceError) -> Response {
    match error {
        TwoFactorServiceError::KeyUnavailable => key_unavailable(),
        TwoFactorServiceError::StoreUnavailable => internal_error(),
        TwoFactorServiceError::AlreadyEnabled => already_enabled(),
        TwoFactorServiceError::UserGone => error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_UNAUTHORIZED,
            ERROR_MESSAGE_UNAUTHORIZED,
        ),
    }
}

fn require_service(state: &AppState) -> Result<&Arc<TwoFactorService>, Response> {
    state.two_factor().ok_or_else(two_factor_unavailable)
}

/// 生效中的 local bootstrap 开关（读取失败时保持 fail-closed 为 false 让后续检查不误放行）。
fn local_bootstrap_effective(state: &AppState) -> bool {
    let settings = state
        .runtime_settings()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    settings.local_bootstrap()
}

/// 本地 owner 账号的激活前置条件：local bootstrap 仍开启时拒绝 setup/enable。
fn guard_local_owner_activation(state: &AppState, user: &AuthUser) -> Result<(), Response> {
    if is_local_owner_account(user) && local_bootstrap_effective(state) {
        return Err(local_bootstrap_conflict(StatusCode::CONFLICT));
    }
    Ok(())
}

/// 账号是否是本地 owner（与 `ensure_local_owner` 相同的邮箱识别，避免用户名冒充）。
pub fn is_local_owner_account(user: &AuthUser) -> bool {
    user.email.eq_ignore_ascii_case(LOCAL_OWNER_EMAIL)
}

/// 本地 owner 免密登录的 2FA 旁路拦截：已启用 2FA 时返回 403，存储失败返回 500。
///
/// 返回 `None` 表示可以继续（未启用或没有 2FA 服务）。
pub(crate) fn local_bootstrap_two_factor_response(
    state: &AppState,
    user: &AuthUser,
) -> Option<Response> {
    let service = state.two_factor()?;
    match service.is_enabled(user) {
        Ok(true) => Some(local_bootstrap_conflict(StatusCode::FORBIDDEN)),
        Ok(false) => None,
        Err(error) => Some(service_error_response(error)),
    }
}

/// 登录流程的第二因素校验（仅在口令验证通过后调用）。
///
/// 未启用 2FA 时返回 `Ok(())`（完全向后兼容）。已启用时缺少验证码返回 401
/// `two_factor_required`；错误/过期/重放分别返回稳定错误码；只有 store 原子消费成功后
/// 才返回 `Ok(())`，调用方才可签发会话令牌。错误尝试占用现有登录限流器名额。
pub(crate) fn verify_login_second_factor(
    state: &AppState,
    user: &AuthUser,
    code: Option<&str>,
    peer: Option<IpAddr>,
) -> Result<(), Response> {
    let Some(service) = state.two_factor() else {
        return Ok(());
    };
    match service.is_enabled(user) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(error) => return Err(service_error_response(error)),
    }
    let code = code
        .map(str::trim)
        .filter(|candidate| !candidate.is_empty());
    let Some(code) = code else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_TWO_FACTOR_REQUIRED,
            ERROR_MESSAGE_TWO_FACTOR_REQUIRED,
        ));
    };
    let limiter = state.login_limiter();
    let key = LoginAttemptKey::new(&format!("two-factor:{}:{}", user.tenant_id, user.id), peer);
    if let Err(retry_after) = limiter.begin_attempt(&key, Instant::now()) {
        return Err(login_rate_limited(retry_after));
    }
    match service.verify_login(user, code, chiron_store::now_ms()) {
        Ok(LoginSecondFactorOutcome::TotpAccepted)
        | Ok(LoginSecondFactorOutcome::RecoveryAccepted) => {
            limiter.clear(&key);
            Ok(())
        }
        Ok(LoginSecondFactorOutcome::Replayed) => Err(error_response(
            StatusCode::UNAUTHORIZED,
            ERROR_CODE_TWO_FACTOR_REPLAYED,
            ERROR_MESSAGE_TWO_FACTOR_REPLAYED,
        )),
        // 并发停用使 verify 返回 NotEnabled：这是登录途中的状态变化，按 fail-closed 处理，
        // 不签发会话；用户重试时会走未启用路径。
        Ok(LoginSecondFactorOutcome::Invalid) | Ok(LoginSecondFactorOutcome::NotEnabled) => {
            Err(invalid_code(StatusCode::UNAUTHORIZED))
        }
        Err(error) => Err(service_error_response(error)),
    }
}

/// 用当前口令复核敏感操作（停用/重新生成恢复码）。
///
/// 已有口令账号必须提交正确口令（校验当前用户 id 一致，避免标识歧义）；无口令账号
/// （如刚引导的本地 owner）跳过复核，因为这些账号本来就不能口令登录。
fn require_current_password(
    state: &AppState,
    user: &AuthUser,
    password: Option<&str>,
) -> Result<(), Response> {
    if !user.password_set {
        return Ok(());
    }
    let Some(password) = password.filter(|candidate| !candidate.is_empty()) else {
        return Err(current_password_required());
    };
    let identifier = if !user.email.trim().is_empty() {
        user.email.as_str()
    } else {
        user.username.as_str()
    };
    if identifier.trim().is_empty() {
        return Err(current_password_incorrect());
    }
    match state.auth_store().verify_password(identifier, password) {
        Some(verified) if verified.id == user.id => Ok(()),
        _ => Err(current_password_incorrect()),
    }
}

/// `GET /v1/auth/two-factor`：返回当前会话用户的 2FA 状态。
///
/// 状态码：200；401（缺少/无效会话，或有效 API Key 访问返回 403）；503 内存后端不可用；
/// 500 存储失败。
pub(crate) async fn read_two_factor_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let service = match require_service(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    match service.status(&user) {
        Ok(status) => success_json(StatusCode::OK, status),
        Err(error) => service_error_response(error),
    }
}

/// `POST /v1/auth/two-factor/setup`：生成 pending 密钥与 otpauth URI。
///
/// 状态码：200（`secret` / `otpauthUri` / `period` / `digits` / `algorithm`）；401/403 会话；
/// 409 已启用或 local bootstrap 冲突；503 没有密钥环或没有 2FA 存储；500 存储失败。
pub(crate) async fn setup_two_factor(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = guard_local_owner_activation(&state, &user) {
        return response;
    }
    let service = match require_service(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    // 先检查状态，避免对已启用账号无谓生成密钥。
    match service.status(&user) {
        Ok(status) if status.enabled => return already_enabled(),
        Ok(_) => {}
        Err(error) => return service_error_response(error),
    }
    match service.setup(&user, chiron_store::now_ms()) {
        Ok(view) => success_json(StatusCode::OK, view),
        Err(error) => service_error_response(error),
    }
}

/// `POST /v1/auth/two-factor/enable` 请求体：`{"code":"123456"}`。
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnableRequest {
    #[serde(default)]
    code: Option<String>,
}

/// `POST /v1/auth/two-factor/enable`：验证 pending 密钥上的当前 TOTP 后启用。
///
/// 成功 200 返回一次性明文恢复码（`recoveryCodes`）；验证码错误/过期 400
/// `two_factor_invalid`；未 setup/无 pending 409 `two_factor_setup_required`；已启用 409
/// `two_factor_already_enabled`；local bootstrap 冲突 409；密钥/存储不可用 503/500。
/// 失败路径不激活、不生成恢复码明文。
pub(crate) async fn enable_two_factor(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    if let Err(response) = guard_local_owner_activation(&state, &user) {
        return response;
    }
    let service = match require_service(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: EnableRequest = match parse_required_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let Some(code) = payload
        .code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty())
    else {
        return invalid_code(StatusCode::BAD_REQUEST);
    };
    match service.enable(&user, code, chiron_store::now_ms()) {
        Ok(EnableOutcome::Enabled { recovery_codes }) => success_json(
            StatusCode::OK,
            RecoveryCodesView {
                enabled: true,
                recovery_codes_left: recovery_codes.len() as i64,
                recovery_codes,
            },
        ),
        Ok(EnableOutcome::AlreadyEnabled) => already_enabled(),
        Ok(EnableOutcome::SetupRequired) => setup_required(),
        Ok(EnableOutcome::InvalidCode) => invalid_code(StatusCode::BAD_REQUEST),
        Err(error) => service_error_response(error),
    }
}

/// `POST /v1/auth/two-factor/disable` 请求体：可空 / `{}` / `{"password":"..."}`。
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PasswordConfirmRequest {
    #[serde(default)]
    password: Option<String>,
}

/// `POST /v1/auth/two-factor/disable`：清空 2FA 状态与恢复码。
///
/// 已有口令账号必须提交正确 `password`（否则 400 `invalid_current_password`）；无口令
/// 账号跳过复核。停用不要求 TOTP 密钥可解密，因此密钥丢失/密文损坏时仍可恢复。
/// 成功 200 返回停用后的状态；幂等。
pub(crate) async fn disable_two_factor(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let service = match require_service(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: PasswordConfirmRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if let Err(response) = require_current_password(&state, &user, payload.password.as_deref()) {
        return response;
    }
    match service.disable(&user, chiron_store::now_ms()) {
        Ok(status) => success_json(StatusCode::OK, status),
        Err(error) => service_error_response(error),
    }
}

/// `POST /v1/auth/two-factor/recovery-codes/regenerate`：重新生成恢复码。
///
/// 需要已启用与当前口令复核；成功 200 返回新的一次性明文恢复码，旧码立即全部失效；
/// 未启用 409 `two_factor_not_enabled`。
pub(crate) async fn regenerate_two_factor_recovery_codes(
    State(state): State<AppState>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    let user = match require_authenticated(&state, &headers) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let service = match require_service(&state) {
        Ok(service) => service,
        Err(response) => return response,
    };
    let body = match read_json_body(request, state.config().max_body_bytes).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let payload: PasswordConfirmRequest = match parse_body(body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if let Err(response) = require_current_password(&state, &user, payload.password.as_deref()) {
        return response;
    }
    match service.regenerate_recovery_codes(&user, chiron_store::now_ms()) {
        Ok(RegenerateRecoveryOutcome::Regenerated { recovery_codes }) => success_json(
            StatusCode::OK,
            RecoveryCodesView {
                enabled: true,
                recovery_codes_left: recovery_codes.len() as i64,
                recovery_codes,
            },
        ),
        Ok(RegenerateRecoveryOutcome::NotEnabled) => not_enabled(),
        Err(error) => service_error_response(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 6238 / RFC 4226 的 SHA-1 测试密钥 ASCII "12345678901234567890"。
    const RFC_SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

    #[test]
    fn base32_round_trips_and_is_tolerant_like_the_legacy_implementation() {
        for bytes in [
            b"a".as_slice(),
            b"abc",
            b"12345678901234567890",
            &[0xff; 32],
        ] {
            let encoded = base32_encode(bytes);
            assert_eq!(base32_decode(&encoded), Some(bytes.to_vec()), "{encoded}");
        }
        assert_eq!(
            base32_decode("  gezd gnbv gy3t qojq gezd gnbv gy3t qojq== "),
            Some(b"12345678901234567890".to_vec())
        );
        assert_eq!(
            base32_decode("gezd-gnbv_gy3t=qojq"),
            Some(b"1234567890".to_vec())
        );
        for invalid in ["", "!!!!", "GEZD1NBV", "0", "═"] {
            assert_eq!(base32_decode(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn hotp_matches_rfc_4226_sha1_vectors() {
        let key = base32_decode(RFC_SECRET).expect("RFC key");
        let expected = [
            "755224", "287082", "359152", "969429", "338314", "254676", "287922", "162583",
            "399871", "520489",
        ];
        for (counter, code) in expected.iter().enumerate() {
            assert_eq!(
                hotp(&key, counter as u64),
                *code,
                "RFC 4226 counter {counter}"
            );
        }
    }

    #[test]
    fn totp_matches_rfc_6238_sha1_vectors_with_six_digits() {
        // RFC 6238 使用 8 位输出；6 位 TOTP 是同一动态截断结果的末 6 位。
        let vectors = [
            (59_u64, "94287082", "287082"),
            (1_111_111_109, "07081804", "081804"),
            (1_111_111_111, "14050471", "050471"),
            (1_234_567_890, "89005924", "005924"),
            (2_000_000_000, "69279037", "279037"),
            (20_000_000_000, "65353130", "353130"),
        ];
        for (unix_seconds, rfc_eight, six) in vectors {
            let code = totp_code(RFC_SECRET, unix_seconds).expect("valid secret");
            assert_eq!(code, six, "RFC 6238 T={unix_seconds} (8-digit {rfc_eight})");
            assert_eq!(
                verify_totp(RFC_SECRET, &code, unix_seconds),
                Some((unix_seconds / TOTP_STEP_SECONDS) as i64)
            );
        }
    }

    #[test]
    fn verify_totp_allows_one_step_drift_and_rejects_further_skew_or_malformed_codes() {
        let now = 1_700_000_000_u64;
        let current_step = now / TOTP_STEP_SECONDS;
        let current = totp_code(RFC_SECRET, now).expect("current code");
        let previous = totp_code(RFC_SECRET, now - TOTP_STEP_SECONDS).expect("previous code");
        let next = totp_code(RFC_SECRET, now + TOTP_STEP_SECONDS).expect("next code");
        assert_eq!(
            verify_totp(RFC_SECRET, &current, now),
            Some(current_step as i64)
        );
        assert_eq!(
            verify_totp(RFC_SECRET, &previous, now),
            Some(current_step as i64 - 1)
        );
        assert_eq!(
            verify_totp(RFC_SECRET, &next, now),
            Some(current_step as i64 + 1)
        );
        // 空白容忍（用户输入 123 456）。
        let spaced = format!("{} {}", &current[..3], &current[3..]);
        assert_eq!(
            verify_totp(RFC_SECRET, &spaced, now),
            Some(current_step as i64)
        );
        // ±2 步及更远一律拒绝。
        for drift in [-3_i64, -2, 2, 3] {
            let seconds = now.saturating_add_signed(drift * TOTP_STEP_SECONDS as i64);
            let code = totp_code(RFC_SECRET, seconds).expect("drift code");
            assert_eq!(
                verify_totp(RFC_SECRET, &code, now),
                None,
                "drift {drift} must not be accepted"
            );
        }
        for malformed in ["", "12345", "1234567", "12345a", "  ", "abcdef"] {
            assert_eq!(verify_totp(RFC_SECRET, malformed, now), None, "{malformed}");
        }
        assert_eq!(verify_totp("not-base32!", &current, now), None);
    }

    #[test]
    fn generated_secrets_and_recovery_codes_are_random_and_high_entropy() {
        let secrets: HashSet<String> = (0..64).map(|_| generate_totp_secret()).collect();
        assert_eq!(secrets.len(), 64, "secrets must not repeat");
        for secret in &secrets {
            let decoded = base32_decode(secret).expect("generated secret must decode");
            assert_eq!(decoded.len(), TOTP_SECRET_BYTES);
            assert!(!secret.contains('='));
            assert_eq!(secret.len(), 32);
        }
        let codes = generate_recovery_codes();
        assert_eq!(codes.len(), RECOVERY_CODE_COUNT);
        let unique: HashSet<&String> = codes.iter().collect();
        assert_eq!(unique.len(), codes.len(), "codes in a batch must be unique");
        for code in &codes {
            // 形如 XXXX-XXXX-XXXX。
            assert_eq!(code.len(), RECOVERY_CODE_CHARS + 2);
            assert_eq!(code.as_bytes()[4], b'-');
            assert_eq!(code.as_bytes()[9], b'-');
            let normalized = normalize_recovery_code(code).expect("generated code must normalize");
            assert_eq!(normalized.len(), RECOVERY_CODE_CHARS);
            assert!(
                normalized
                    .bytes()
                    .all(|byte| RECOVERY_CODE_ALPHABET.contains(&byte))
            );
            let stored = hash_recovery_code(&normalized);
            assert!(!stored.contains(&normalized));
            assert!(verify_recovery_code(&normalized, &stored));
        }
    }

    #[test]
    fn recovery_codes_accept_human_formatting_and_store_only_salted_hashes() {
        let normalized = normalize_recovery_code("  abcd efgh-jklm_ ").expect("normalize");
        assert_eq!(normalized, "ABCDEFGHJKLM");
        let stored = hash_recovery_code(&normalized);
        assert!(stored.starts_with("sha256$"));
        assert_eq!(stored.split('$').count(), 3);
        assert_eq!(stored.len(), 7 + 32 + 1 + 64);
        assert!(!stored.contains("ABCD"));
        assert!(!stored.contains(normalized.as_str()));
        assert!(verify_recovery_code(&normalized, &stored));
        assert!(!verify_recovery_code("ABCDEFGHJKLN", &stored));
        assert!(!verify_recovery_code(&normalized, "sha256$bad"));
        // 同一码两次哈希的盐不同、摘要不同（数据库不可做相等查找来批量撞库）。
        let second = hash_recovery_code(&normalized);
        assert_ne!(stored, second);
        assert!(verify_recovery_code(&normalized, &second));
        for malformed in ["", "ABCD", "ABCD-EFGH-JKL!", "ABCD-EFGH-JKLMN"] {
            assert_eq!(normalize_recovery_code(malformed), None, "{malformed}");
        }
        for malformed in [
            "",
            "md5$aa$bb",
            "sha256$zz$bb",
            "sha256$00000000000000000000000000000000$bb",
            "sha256$00000000000000000000000000000000$",
        ] {
            assert!(
                !verify_recovery_code("ABCDEFGHJKLM", malformed),
                "{malformed}"
            );
        }
    }

    #[test]
    fn otpauth_uri_percent_encodes_label_and_query_like_the_legacy_uri() {
        let uri = otpauth_uri("JBSWY3DPEHPK3PXP", "alice@example.com");
        assert_eq!(
            uri,
            "otpauth://totp/Chiron%3Aalice%40example.com?secret=JBSWY3DPEHPK3PXP&issuer=Chiron&algorithm=SHA1&digits=6&period=30"
        );
        let weird = otpauth_uri("ABC", "a:b c&d=e/f?g");
        assert!(weird.starts_with("otpauth://totp/Chiron%3Aa%3Ab%20c%26d%3De%2Ff%3Fg?secret=ABC&issuer=Chiron&algorithm=SHA1&digits=6&period=30"), "{weird}");
    }

    #[test]
    fn keyring_parses_hex_and_base64_and_rejects_bad_or_unbounded_keys() {
        let key: [u8; 32] = std::array::from_fn(|index| index as u8);
        let hex = key
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(TwoFactorKeyring::parse(&hex).expect("hex").len(), 1);
        let base64 = base64::engine::general_purpose::STANDARD.encode(key);
        assert_eq!(TwoFactorKeyring::parse(&base64).expect("base64").len(), 1);
        let two = format!("{hex},{base64}");
        assert_eq!(
            TwoFactorKeyring::parse(&two).expect("mixed").len(),
            1,
            "duplicate keys are collapsed"
        );
        assert!(TwoFactorKeyring::parse(" , ").expect("empty").is_empty());
        assert!(TwoFactorKeyring::parse("").expect("empty").is_empty());

        assert!(TwoFactorKeyring::parse("not-a-key").is_err());
        assert!(TwoFactorKeyring::parse(&hex[..62]).is_err());
        assert!(TwoFactorKeyring::parse(&format!("{hex}00")).is_err());
        assert!(TwoFactorKeyring::parse("!!!!").is_err());
        // 超过上限（不同密钥）必须整体拒绝。
        let mut many = Vec::new();
        for index in 0..=TWO_FACTOR_KEYRING_MAX_KEYS {
            let mut key = [0u8; 32];
            key[0] = index as u8;
            many.push(
                key.iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>(),
            );
        }
        assert!(TwoFactorKeyring::parse(&many[..TWO_FACTOR_KEYRING_MAX_KEYS].join(",")).is_ok());
        assert!(TwoFactorKeyring::parse(&many.join(",")).is_err());
        let debug = format!("{:?}", TwoFactorKeyring::parse(&hex).expect("keyring"));
        assert!(!debug.contains(&hex));
        assert!(debug.contains("keys"));
    }

    #[test]
    fn aead_binds_tenant_user_purpose_and_rotates_keys() {
        let old_key: [u8; 32] = std::array::from_fn(|index| (index as u8).wrapping_mul(3));
        let new_key: [u8; 32] =
            std::array::from_fn(|index| (index as u8).wrapping_mul(7).wrapping_add(1));
        let user = AuthUser {
            id: "usr_alice".to_owned(),
            email: "alice@example.com".to_owned(),
            username: String::new(),
            name: "Alice".to_owned(),
            nickname: "Alice".to_owned(),
            role: "member".to_owned(),
            tenant_id: 1,
            password_set: true,
            must_change_password: false,
        };
        let other_user = AuthUser {
            id: "usr_bob".to_owned(),
            ..user.clone()
        };
        let old_service = TwoFactorService::new(
            Arc::new(SqliteStore::open_in_memory().expect("open store")),
            TwoFactorKeyring::new(vec![old_key]),
        );
        let aad = associated_data(&user, ACTIVE_PURPOSE);
        let blob = old_service
            .encrypt("JBSWY3DPEHPK3PXP", &aad)
            .expect("encrypt");
        assert_eq!(
            old_service.decrypt(&blob, &aad).as_deref(),
            Some("JBSWY3DPEHPK3PXP")
        );
        // 明文不以任何形式出现在密文中。
        assert!(!blob.windows(16).any(|window| window == b"JBSWY3DPEHPK3PXP"));
        // 用户/用途/AAD 不同都不能解密（密文不可跨用户或跨 pending/active 调包）。
        assert_eq!(
            old_service.decrypt(&blob, &associated_data(&other_user, ACTIVE_PURPOSE)),
            None
        );
        assert_eq!(
            old_service.decrypt(&blob, &associated_data(&user, PENDING_PURPOSE)),
            None
        );
        let mut tampered = blob.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x01;
        assert_eq!(old_service.decrypt(&tampered, &aad), None);
        // 新密钥轮换：只保留新密钥无法解密旧密文；密钥环 [new, old] 可以解密并按新密钥加密。
        let rotated = TwoFactorService::new(
            Arc::new(SqliteStore::open_in_memory().expect("open store")),
            TwoFactorKeyring::new(vec![new_key, old_key]),
        );
        assert_eq!(
            rotated.decrypt(&blob, &aad).as_deref(),
            Some("JBSWY3DPEHPK3PXP")
        );
        let fresh = rotated
            .encrypt("GEZDGNBVGY3TQOJQ", &aad)
            .expect("encrypt with new");
        assert_ne!(fresh, blob);
        assert_eq!(
            rotated.decrypt(&fresh, &aad).as_deref(),
            Some("GEZDGNBVGY3TQOJQ")
        );
        let only_new = TwoFactorService::new(
            Arc::new(SqliteStore::open_in_memory().expect("open store")),
            TwoFactorKeyring::new(vec![new_key]),
        );
        assert_eq!(
            only_new.decrypt(&blob, &aad),
            None,
            "old ciphertext must fail closed"
        );
    }

    #[test]
    fn view_debug_output_redacts_secrets_and_recovery_codes() {
        let setup = TwoFactorSetupView {
            secret: "JBSWY3DPEHPK3PXP".to_owned(),
            otpauth_uri: otpauth_uri("JBSWY3DPEHPK3PXP", "alice@example.com"),
            period: 30,
            digits: 6,
            algorithm: "SHA1",
        };
        let debug = format!("{setup:?}");
        assert!(!debug.contains("JBSWY3DPEHPK3PXP"));
        assert!(!debug.contains("otpauth://"));
        assert!(debug.contains("<redacted>"));
        let codes = RecoveryCodesView {
            enabled: true,
            recovery_codes: vec!["ABCD-EFGH-JKLM".to_owned()],
            recovery_codes_left: 10,
        };
        let debug = format!("{codes:?}");
        assert!(!debug.contains("ABCD-EFGH-JKLM"));
        assert!(debug.contains("<redacted>"));
        let serialized = serde_json::to_string(&setup).expect("serialize setup");
        assert!(serialized.contains("\"otpauthUri\""));
        assert!(serialized.contains("\"secret\""));
    }
}
