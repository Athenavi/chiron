//! 认证与会话令牌存储抽象。
//!
//! 最小闭环：用户记录 + 口令校验 + 不透明会话令牌。默认实现是进程内内存存储
//! （[`InMemoryAuthStore`]），供本地模式与测试使用；桌面持久化实现
//! [`crate::SqliteAuthStore`] 通过同一个 [`AuthStore`] trait 接入，路由与处理器无需改动。
//!
//! 安全边界：
//! - 新口令使用 Argon2id（v0x13，参数集中在 [`crate::config`]）哈希，每个口令独立随机盐，
//!   以 PHC 字符串保存；校验由 `argon2` 库完成恒定时间比较。
//! - 兼容旧 Go 网关的 bcrypt 摘要（Go 默认 `$2a$`，另支持常见的 `$2b$`/`$2y$`）。
//!   bcrypt 校验成功后，在存储锁外按当前 Argon2id 配置重哈希同一口令，并尽力替换该用户
//!   的摘要；升级失败或并发冲突时本次登录仍成功，下次登录再试。
//! - 不存在账号、无口令账号（如本地 owner）与损坏/不支持的哈希也执行同参数的 dummy
//!   Argon2id 校验，避免通过响应时间区分账号状态；校验结果恒为失败，dummy 串不进入日志或
//!   响应。格式正确但口令不符的 bcrypt 摘要已由 bcrypt 自身付出校验成本，其耗时由摘要中的
//!   cost（Go 默认 12）决定，与 Argon2id 不同，这是兼容已有口令的已知限制。
//! - 查询用户与口令哈希后在释放存储锁的前提下执行 bcrypt/Argon2；SQLite 查询返回拥有
//!   所有权的用户记录后即释放连接锁，校验与升级重哈希期间不持有任何存储锁。
//! - 会话令牌由操作系统 CSPRNG 生成；内存存储只保存令牌的 SHA-256 摘要，不保存明文，
//!   解析与吊销通过摘要查找完成。
//! - 对外只暴露 [`AuthUser`]；口令与摘要不会出现在 `Debug` 输出或 HTTP 响应中。

use std::collections::HashMap;
use std::fmt;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{
    ARGON2_ITERATIONS, ARGON2_MEMORY_KIB, ARGON2_OUTPUT_LEN, ARGON2_PARALLELISM, AUTH_TOKEN_PREFIX,
    AUTH_TOKEN_RANDOM_BYTES, DEFAULT_TENANT_ID, LOCAL_OWNER_EMAIL, LOCAL_OWNER_NAME,
    PASSWORD_SALT_BYTES, ROLE_MEMBER, ROLE_OWNER, USER_ID_PREFIX,
};
use crate::id::{hex_encode, prefixed_id, random_hex};

/// 固定 dummy PHC 串：Argon2id v0x13，参数与 [`crate::config`] 的 Argon2 默认值一致。
///
/// 仅用于账号不存在、无口令或哈希损坏时执行等量校验；对应明文不属于任何账号，校验结果
/// 恒被忽略为失败。该串不得写入日志或错误响应、也不得落库作为用户哈希。
const DUMMY_PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$n69Aty5SQPtC5m/q5zRjVw$EHYUDIqIbTXxqxLw6hbhodBJh2YN5QHPKj2V4d4UZQE";

/// 已认证用户的对外视图（字段命名对齐旧 Go `UserResponse` 与前端 `User`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthUser {
    /// 用户 id。
    pub id: String,
    /// 邮箱（登录标识之一，可为空串）。
    pub email: String,
    /// 用户名（登录标识之二；为空时不序列化，对齐旧 Go 的 `omitempty`）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub username: String,
    /// 显示名。
    pub name: String,
    /// 昵称（为空时不序列化）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub nickname: String,
    /// 角色（`owner` / `member` 等）。
    pub role: String,
    /// 租户 id。
    pub tenant_id: i64,
    /// 是否已设置口令；本地 owner 为 `false`。
    pub password_set: bool,
    /// 下次登录是否必须先改口令。
    pub must_change_password: bool,
}

/// 新建用户的入参。
#[derive(Clone)]
pub struct NewUser {
    /// 邮箱（登录标识之一）。
    pub email: String,
    /// 用户名（登录标识之二，可为空）。
    pub username: String,
    /// 显示名；为空时回落到邮箱。
    pub name: String,
    /// 角色；为空时回落到 [`ROLE_MEMBER`]。
    pub role: String,
    /// 明文口令；`None` 表示该账号不可用口令登录（对齐旧 Go 本地 owner 的语义）。
    pub password: Option<String>,
}

impl fmt::Debug for NewUser {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewUser")
            .field("email", &self.email)
            .field("username", &self.username)
            .field("name", &self.name)
            .field("role", &self.role)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl NewUser {
    /// 构造一个用邮箱 + 口令登录的普通成员。
    pub fn with_password(email: &str, password: &str) -> Self {
        Self {
            email: email.to_owned(),
            username: String::new(),
            name: String::new(),
            role: String::new(),
            password: Some(password.to_owned()),
        }
    }
}

/// 显示名（`name` / `nickname`）允许的最大 Unicode 字符数（trim 后）。
pub const PROFILE_NAME_MAX_CHARS: usize = 128;
/// 新口令允许的最小 UTF-8 字节数，对齐旧网关口令策略。
pub const PASSWORD_MIN_BYTES: usize = 8;
/// 新口令允许的最大 UTF-8 字节数，对齐旧网关口令策略。
pub const PASSWORD_MAX_BYTES: usize = 128;

/// 新口令未通过既有强度/长度策略的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordPolicyIssue {
    /// 口令短于 8 字节。
    TooShort,
    /// 口令长于 128 字节。
    TooLong,
    /// 缺少大写字母。
    MissingUppercase,
    /// 缺少小写字母。
    MissingLowercase,
    /// 缺少数字。
    MissingDigit,
    /// 缺少特殊字符（标点、符号或空格）。
    MissingSpecial,
}

/// 归一化并校验自助资料更新中的显示名。
///
/// 返回 trim 后的显示名；空串、仅空白或超过 [`PROFILE_NAME_MAX_CHARS`] 个 Unicode 字符时
/// 返回 `None`。该名称同时写入 `name` 与 `nickname`，保持旧展示字段语义一致。
pub fn normalize_profile_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && trimmed.chars().count() <= PROFILE_NAME_MAX_CHARS)
        .then(|| trimmed.to_owned())
}

/// 校验新口令的长度与字符组成；不读取或记录口令内容。
///
/// 规则对齐旧网关 `ValidatePasswordComplexity`：UTF-8 长度 8–128 字节，且至少各含一个
/// 大写字母、小写字母、数字与特殊字符（标点、符号或 ASCII 空格）。
pub fn validate_new_password(password: &str) -> Result<(), PasswordPolicyIssue> {
    if password.len() < PASSWORD_MIN_BYTES {
        return Err(PasswordPolicyIssue::TooShort);
    }
    if password.len() > PASSWORD_MAX_BYTES {
        return Err(PasswordPolicyIssue::TooLong);
    }
    let mut has_upper = false;
    let mut has_lower = false;
    let mut has_digit = false;
    let mut has_special = false;
    for ch in password.chars() {
        if ch.is_uppercase() {
            has_upper = true;
        } else if ch.is_lowercase() {
            has_lower = true;
        } else if ch.is_numeric() {
            has_digit = true;
        } else if ch.is_ascii_punctuation()
            || ch == ' '
            || (!ch.is_alphanumeric() && !ch.is_whitespace() && !ch.is_control())
        {
            has_special = true;
        }
    }
    if !has_upper {
        return Err(PasswordPolicyIssue::MissingUppercase);
    }
    if !has_lower {
        return Err(PasswordPolicyIssue::MissingLowercase);
    }
    if !has_digit {
        return Err(PasswordPolicyIssue::MissingDigit);
    }
    if !has_special {
        return Err(PasswordPolicyIssue::MissingSpecial);
    }
    Ok(())
}

/// 当前用户自助更新显示名的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileUpdateOutcome {
    /// 更新成功，返回新的对外用户视图。
    Updated(AuthUser),
    /// 显示名非法（空、过长或实现不支持）。
    Invalid,
    /// 与其他账号的约束冲突（当前显示名不唯一，保留以便后续字段扩展）。
    Conflict,
    /// 用户已不存在（例如会话有效但账号被并发删除）。
    NotFound,
    /// 存储暂不可用或该实现不支持该操作。
    Unavailable,
}

/// 已登录用户自助改密的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PasswordChangeOutcome {
    /// 改密成功；旧口令哈希被替换，其他令牌已吊销，当前令牌保留。
    Changed {
        /// 更新后的真实用户（不回传口令或哈希）。
        user: AuthUser,
    },
    /// 已有口令账号缺少当前口令。
    CurrentPasswordRequired,
    /// 当前口令校验失败，或并发改密/摘要升级使旧摘要不再匹配。
    CurrentPasswordIncorrect,
    /// 新口令与当前口令相同。
    PasswordUnchanged,
    /// 新口令不符合强度/长度策略。
    InvalidNewPassword,
    /// 用户已不存在。
    NotFound,
    /// 并发写入冲突（实测摘要 CAS 失败）。
    Conflict,
    /// 存储暂不可用、哈希失败或该实现不支持该操作。
    Unavailable,
}

/// 认证存储：用户记录 + 口令校验 + 会话令牌。
///
/// 实现必须线程安全（会被 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
pub trait AuthStore: Send + Sync {
    /// 幂等地返回本地 owner 账号（不存在则创建），对齐旧 Go `ensureLocalOwner`。
    fn ensure_local_owner(&self) -> AuthUser;
    /// 可失败的本地 owner 引导；默认委托给 [`AuthStore::ensure_local_owner`]。
    ///
    /// 持久化实现返回 `None` 表示存储不可用，调用方应拒绝请求而不是绕过持久化。
    fn try_ensure_local_owner(&self) -> Option<AuthUser> {
        Some(self.ensure_local_owner())
    }
    /// 按 id 查询用户。
    fn find_by_id(&self, id: &str) -> Option<AuthUser>;
    /// 按邮箱或用户名查询用户（大小写不敏感）。
    fn find_by_identifier(&self, identifier: &str) -> Option<AuthUser>;
    /// 校验口令；成功返回对应用户，失败返回 `None`。
    ///
    /// 旧 bcrypt 摘要校验成功后，实现应尽力把该用户的摘要升级为当前 Argon2id 参数；
    /// 升级失败或并发冲突不得让本次校验失败，下次登录会再次尝试。
    fn verify_password(&self, identifier: &str, password: &str) -> Option<AuthUser>;
    /// 新建用户；标识为空或重复时返回 `None`。
    fn create_user(&self, user: NewUser) -> Option<AuthUser>;
    /// 为用户签发不透明会话令牌；实现必须用 CSPRNG 生成并只保存摘要。
    fn issue_token(&self, user: &AuthUser) -> String;
    /// 可失败的令牌签发；默认委托给 [`AuthStore::issue_token`]。
    ///
    /// 持久化实现返回 `None` 表示令牌未落库，调用方应拒绝请求。
    fn try_issue_token(&self, user: &AuthUser) -> Option<String> {
        Some(self.issue_token(user))
    }
    /// 解析令牌对应的用户；令牌无效或已吊销返回 `None`。
    fn resolve_token(&self, token: &str) -> Option<AuthUser>;
    /// 判断一个已签发会话令牌的摘要（SHA-256 十六进制）当前是否仍然有效。
    ///
    /// 设备桥票据只保存会话令牌摘要；长连接在握手与心跳时需要确认对应会话尚未被登出、
    /// 改密、过期或删除。默认返回 `false`（fail-closed）：未实现该查询的自定义存储不能
    /// 让设备连接假定令牌长期有效。摘要不是令牌本身，不能用于登录或恢复令牌。
    fn is_token_digest_active(&self, token_digest: &str) -> bool {
        let _ = token_digest;
        false
    }
    /// 吊销令牌；返回它此前是否存在。
    fn revoke_token(&self, token: &str) -> bool;
    /// 更新当前用户自己的显示名，并同步 `name` 与 `nickname`。
    ///
    /// `user_id` 必须来自已鉴权的当前用户；实现不得从请求体读取目标 id。默认实现拒绝该
    /// 操作（fail-closed），避免未实现的自定义存储假装更新成功。
    fn update_display_name(&self, user_id: &str, name: &str) -> ProfileUpdateOutcome {
        let _ = (user_id, name);
        ProfileUpdateOutcome::Unavailable
    }
    /// 校验当前口令并把口令哈希更新为新口令的 Argon2id 摘要，同时吊销该用户的认证令牌。
    ///
    /// - 账号当前没有口令哈希时允许首设，不要求旧口令（调用方必须已通过有效当前会话鉴权）；
    /// - 已有哈希时必须校验 `current_password`，并拒绝与当前口令相同的新口令；
    /// - 成功时保留 `current_token` 对应的会话令牌，删除该用户所有其他令牌；
    /// - 失败不得写入新哈希或吊销令牌；并发改密必须由摘要比较阻止后写覆盖。
    ///
    /// 默认实现拒绝该操作（fail-closed）。
    fn change_password(
        &self,
        user_id: &str,
        current_token: &str,
        current_password: &str,
        new_password: &str,
    ) -> PasswordChangeOutcome {
        let _ = (user_id, current_token, current_password, new_password);
        PasswordChangeOutcome::Unavailable
    }
}

/// 进程内认证存储：用户表 + 令牌表，均受 `RwLock` 保护。
pub struct InMemoryAuthStore {
    inner: RwLock<Inner>,
}

impl fmt::Debug for InMemoryAuthStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.read_lock();
        f.debug_struct("InMemoryAuthStore")
            .field("users", &inner.users.len())
            .field("tokens", &inner.tokens.len())
            .finish_non_exhaustive()
    }
}

/// 内存认证存储的内部状态。
#[derive(Default)]
struct Inner {
    /// 用户表：id → 记录。
    users: HashMap<String, StoredUser>,
    /// 令牌表：令牌 SHA-256 摘要（十六进制）→ 用户 id；不保存明文令牌。
    tokens: HashMap<String, String>,
}

/// 用户记录：对外视图 + 口令哈希材料。
///
/// 刻意不实现 `Debug`，避免 Argon2 PHC 哈希被日志意外输出。
struct StoredUser {
    user: AuthUser,
    password_hash: Option<String>,
}

impl Default for InMemoryAuthStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryAuthStore {
    /// 创建空存储（不预置任何账号；本地 owner 在首次引导时创建）。
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
        }
    }

    /// 预置一个可用口令登录的账号，便于测试与团队模式的最小闭环。
    pub fn with_user(self, user: NewUser) -> Self {
        let _ = self.create_user(user);
        self
    }

    fn read_lock(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_lock(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 在写锁外把已验证的旧 bcrypt 摘要重哈希为 Argon2id，再以比较并交换方式写回。
    ///
    /// 只有当前摘要仍等于刚刚校验通过的 bcrypt 摘要时才替换，避免覆盖并发升级或并发的
    /// 口令哈希更新。重哈希失败时保留旧摘要并记录不含口令/摘要的告警，本次登录仍成功，
    /// 下次登录会重试升级。
    fn upgrade_legacy_password_hash(&self, user_id: &str, verified_hash: &str, password: &str) {
        let Some(upgraded_hash) = hash_password(password) else {
            tracing::warn!(
                user_id,
                "legacy bcrypt login: Argon2id rehash failed; next login will retry upgrade"
            );
            return;
        };
        let mut inner = self.write_lock();
        if let Some(stored) = inner.users.get_mut(user_id)
            && stored.password_hash.as_deref() == Some(verified_hash)
        {
            stored.password_hash = Some(upgraded_hash);
        }
    }
}

impl AuthStore for InMemoryAuthStore {
    fn ensure_local_owner(&self) -> AuthUser {
        {
            let inner = self.read_lock();
            if let Some(stored) = inner.find_by_email(LOCAL_OWNER_EMAIL) {
                return stored.user.clone();
            }
        }
        let mut inner = self.write_lock();
        // 双重检查：放读锁到拿写锁之间可能有别的请求已经建好了 owner。
        if let Some(stored) = inner.find_by_email(LOCAL_OWNER_EMAIL) {
            return stored.user.clone();
        }
        inner
            .insert_user(NewUser {
                email: LOCAL_OWNER_EMAIL.to_owned(),
                username: String::new(),
                name: LOCAL_OWNER_NAME.to_owned(),
                role: ROLE_OWNER.to_owned(),
                // 本地 owner 不设口令：既能免口令引导，也无法被口令登录冒用。
                password: None,
            })
            .expect("local owner account must be insertable")
    }

    fn find_by_id(&self, id: &str) -> Option<AuthUser> {
        self.read_lock()
            .users
            .get(id)
            .map(|stored| stored.user.clone())
    }

    fn find_by_identifier(&self, identifier: &str) -> Option<AuthUser> {
        self.read_lock()
            .find_by_identifier(identifier)
            .map(|stored| stored.user.clone())
    }

    fn verify_password(&self, identifier: &str, password: &str) -> Option<AuthUser> {
        // 取出口令哈希与用户后立刻释放读锁；存在、无口令与不存在账号都在锁外走同一
        // Argon2/dummy 校验路径，不按账号状态提前返回。旧 bcrypt 校验也在锁外执行。
        let (password_hash, user) = {
            let inner = self.read_lock();
            match inner.find_by_identifier(identifier) {
                Some(stored) => (stored.password_hash.clone(), Some(stored.user.clone())),
                None => (None, None),
            }
        };
        match verify_stored_password(password_hash.as_deref(), password) {
            StoredPasswordMatch::Verified => user,
            StoredPasswordMatch::VerifiedLegacyBcrypt => {
                let user = user?;
                let verified_hash = password_hash.as_deref()?;
                self.upgrade_legacy_password_hash(&user.id, verified_hash, password);
                Some(user)
            }
            StoredPasswordMatch::Rejected => None,
        }
    }

    fn create_user(&self, user: NewUser) -> Option<AuthUser> {
        self.write_lock().insert_user(user)
    }

    fn issue_token(&self, user: &AuthUser) -> String {
        let token = format!("{AUTH_TOKEN_PREFIX}{}", random_hex(AUTH_TOKEN_RANDOM_BYTES));
        self.write_lock()
            .tokens
            .insert(token_digest(&token), user.id.clone());
        token
    }

    fn resolve_token(&self, token: &str) -> Option<AuthUser> {
        let inner = self.read_lock();
        let user_id = inner.tokens.get(&token_digest(token))?;
        inner.users.get(user_id).map(|stored| stored.user.clone())
    }

    fn is_token_digest_active(&self, token_digest: &str) -> bool {
        self.read_lock().tokens.contains_key(token_digest)
    }

    fn revoke_token(&self, token: &str) -> bool {
        self.write_lock()
            .tokens
            .remove(&token_digest(token))
            .is_some()
    }

    fn update_display_name(&self, user_id: &str, name: &str) -> ProfileUpdateOutcome {
        let Some(name) = normalize_profile_name(name) else {
            return ProfileUpdateOutcome::Invalid;
        };
        let mut inner = self.write_lock();
        let Some(stored) = inner.users.get_mut(user_id) else {
            return ProfileUpdateOutcome::NotFound;
        };
        stored.user.name = name.clone();
        stored.user.nickname = name;
        ProfileUpdateOutcome::Updated(stored.user.clone())
    }

    fn change_password(
        &self,
        user_id: &str,
        current_token: &str,
        current_password: &str,
        new_password: &str,
    ) -> PasswordChangeOutcome {
        if validate_new_password(new_password).is_err() {
            return PasswordChangeOutcome::InvalidNewPassword;
        }
        let stored_hash = {
            let inner = self.read_lock();
            let Some(stored) = inner.users.get(user_id) else {
                return PasswordChangeOutcome::NotFound;
            };
            stored.password_hash.clone()
        };
        if let Some(hash) = stored_hash.as_deref() {
            if current_password.is_empty() {
                return PasswordChangeOutcome::CurrentPasswordRequired;
            }
            match verify_stored_password(Some(hash), current_password) {
                StoredPasswordMatch::Verified | StoredPasswordMatch::VerifiedLegacyBcrypt => {}
                StoredPasswordMatch::Rejected => {
                    return PasswordChangeOutcome::CurrentPasswordIncorrect;
                }
            }
            if current_password == new_password {
                return PasswordChangeOutcome::PasswordUnchanged;
            }
        }
        let Some(new_hash) = hash_password(new_password) else {
            return PasswordChangeOutcome::Unavailable;
        };
        let keep_digest = token_digest(current_token);
        let mut inner = self.write_lock();
        let updated_user = {
            let Some(stored) = inner.users.get_mut(user_id) else {
                return PasswordChangeOutcome::NotFound;
            };
            if stored.password_hash != stored_hash {
                return PasswordChangeOutcome::Conflict;
            }
            stored.password_hash = Some(new_hash);
            stored.user.must_change_password = false;
            stored.user.password_set = true;
            stored.user.clone()
        };
        // 保留调用方当前令牌，删除该用户其他所有令牌（包括过期/并发会话）。
        inner
            .tokens
            .retain(|digest, owner| owner != user_id || digest == &keep_digest);
        PasswordChangeOutcome::Changed { user: updated_user }
    }
}

impl Inner {
    /// 按邮箱查找（大小写不敏感）。本地 owner 只认邮箱，避免用户名撞名冒充 owner。
    fn find_by_email(&self, email: &str) -> Option<&StoredUser> {
        let needle = email.trim();
        if needle.is_empty() {
            return None;
        }
        self.users
            .values()
            .find(|stored| stored.user.email.eq_ignore_ascii_case(needle))
    }

    /// 按邮箱或用户名查找（大小写不敏感，对齐旧 Go `loginIdentifier` 的候选顺序）。
    ///
    /// 邮箱优先于用户名：同一字符串同时命中两者时结果确定，且用户名不能遮蔽 owner 邮箱。
    fn find_by_identifier(&self, identifier: &str) -> Option<&StoredUser> {
        let needle = identifier.trim();
        if needle.is_empty() {
            return None;
        }
        self.users
            .values()
            .find(|stored| stored.user.email.eq_ignore_ascii_case(needle))
            .or_else(|| {
                self.users.values().find(|stored| {
                    !stored.user.username.is_empty()
                        && stored.user.username.eq_ignore_ascii_case(needle)
                })
            })
    }

    /// 写入一个用户；标识为空或与既有用户重复时返回 `None`。
    fn insert_user(&mut self, new: NewUser) -> Option<AuthUser> {
        let email = new.email.trim().to_ascii_lowercase();
        let username = new.username.trim().to_ascii_lowercase();
        if email.is_empty() && username.is_empty() {
            return None;
        }
        // 标识重复即拒绝，对齐旧 Go `(tenant_id, email)` 唯一索引的语义。
        if self.users.values().any(|stored| {
            (!email.is_empty() && stored.user.email.eq_ignore_ascii_case(&email))
                || (!username.is_empty() && stored.user.username.eq_ignore_ascii_case(&username))
        }) {
            return None;
        }
        // 口令哈希失败（熵源或参数异常）时拒绝建号，而不是创建一个“未设口令”的可用账号。
        let password_hash = match new.password.as_deref() {
            Some(password) => Some(hash_password(password)?),
            None => None,
        };
        let name = if new.name.trim().is_empty() {
            email.clone()
        } else {
            new.name.trim().to_owned()
        };
        let role = if new.role.trim().is_empty() {
            ROLE_MEMBER.to_owned()
        } else {
            new.role.trim().to_owned()
        };
        let user = AuthUser {
            id: prefixed_id(USER_ID_PREFIX),
            email,
            username,
            nickname: name.clone(),
            name,
            role,
            tenant_id: DEFAULT_TENANT_ID,
            password_set: password_hash.is_some(),
            must_change_password: false,
        };
        self.users.insert(
            user.id.clone(),
            StoredUser {
                user: user.clone(),
                password_hash,
            },
        );
        Some(user)
    }
}

/// 用 Argon2id 哈希口令并返回 PHC 字符串；盐由操作系统 CSPRNG 为每个口令独立生成。
pub(crate) fn hash_password(password: &str) -> Option<String> {
    let mut salt = [0u8; PASSWORD_SALT_BYTES];
    getrandom::fill(&mut salt).ok()?;
    let salt = SaltString::encode_b64(&salt).ok()?;
    let params = Params::new(
        ARGON2_MEMORY_KIB,
        ARGON2_ITERATIONS,
        ARGON2_PARALLELISM,
        Some(ARGON2_OUTPUT_LEN),
    )
    .ok()?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    argon2
        .hash_password(password.as_bytes(), &salt)
        .ok()
        .map(|hash| hash.to_string())
}

/// 校验口令与 PHC 字符串；参数从哈希串读取，比较由库以恒定时间完成。
pub(crate) fn verify_password_hash(password_hash: &str, password: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(password_hash) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// 存储口令摘要的校验结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoredPasswordMatch {
    /// 当前 Argon2id 摘要校验通过，无需升级。
    Verified,
    /// 旧 bcrypt 摘要校验通过；调用方应在存储锁外重哈希并尽力持久化升级。
    VerifiedLegacyBcrypt,
    /// 口令不符、无口令、未知或损坏的摘要；调用方统一按失败处理。
    Rejected,
}

/// 旧 bcrypt 摘要前缀白名单。
///
/// `$2a$` 是旧 Go 网关默认输出，`$2b$`/`$2y$` 是其他常见实现（含旧 PHP）的输出。
/// `$2x$` 是历史实现缺陷兼容变体、`$2$` 更旧，均不纳入兼容面，按未知摘要处理。
fn is_supported_bcrypt_hash(hash: &str) -> bool {
    hash.starts_with("$2a$") || hash.starts_with("$2b$") || hash.starts_with("$2y$")
}

/// 与不存在账号相同的失败路径：执行一次等参数 dummy Argon2id，结果恒被忽略。
fn spend_dummy_argon2id(password: &str) {
    let _ = verify_password_hash(DUMMY_PASSWORD_HASH, password);
}

/// 校验存储的摘要，并区分 Argon2id 成功与需要升级的旧 bcrypt 成功。
///
/// - 受支持的 bcrypt 摘要由 `bcrypt` crate 校验（恒定时间比较；与 Go 一样只取口令前 72 字节）。
///   格式正确但口令不符时已由 bcrypt 付出校验成本；格式损坏时补做 dummy Argon2id。
/// - Argon2id 摘要按 PHC 内参数校验；未知算法、缺失/损坏的 PHC 与无口令都执行 dummy
///   Argon2id 后失败，避免通过快速返回区分账号状态。
///
/// 调用方必须在任何存储锁之外调用本函数。返回值不包含口令或摘要，不会进入日志。
pub(crate) fn verify_stored_password(
    password_hash: Option<&str>,
    password: &str,
) -> StoredPasswordMatch {
    let Some(hash) = password_hash else {
        spend_dummy_argon2id(password);
        return StoredPasswordMatch::Rejected;
    };

    if is_supported_bcrypt_hash(hash) {
        return match bcrypt::verify(password, hash) {
            Ok(true) => StoredPasswordMatch::VerifiedLegacyBcrypt,
            Ok(false) => StoredPasswordMatch::Rejected,
            Err(_) => {
                spend_dummy_argon2id(password);
                StoredPasswordMatch::Rejected
            }
        };
    }

    let parsed = match PasswordHash::new(hash) {
        Ok(parsed)
            if parsed.algorithm.as_str() == "argon2id"
                && parsed.salt.is_some()
                && parsed.hash.is_some() =>
        {
            parsed
        }
        _ => {
            spend_dummy_argon2id(password);
            return StoredPasswordMatch::Rejected;
        }
    };
    if Params::try_from(&parsed).is_err() {
        spend_dummy_argon2id(password);
        return StoredPasswordMatch::Rejected;
    }
    match Argon2::default().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => StoredPasswordMatch::Verified,
        Err(argon2::password_hash::Error::Password) => StoredPasswordMatch::Rejected,
        Err(_) => {
            // 结构/参数错误会在昂贵计算前返回；与其它损坏摘要一样补做 dummy。
            spend_dummy_argon2id(password);
            StoredPasswordMatch::Rejected
        }
    }
}

/// 令牌摘要（SHA-256，十六进制）；存储层只保存它，不保存明文令牌。
pub(crate) fn token_digest(token: &str) -> String {
    hex_encode(Sha256::digest(token.as_bytes()).as_slice())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    const LEGACY_PASSWORD: &str = "legacy-bcrypt-pass";
    /// Go 1.26 `bcrypt.GenerateFromPassword([]byte("legacy-bcrypt-pass"), 4)` 的输出。
    ///
    /// 旧网关默认 cost 12 生成的也是 `$2a$` 前缀、同一校验路径；这里用 cost 4 避免
    /// 未优化测试构建中 cost 12 的 Blowfish 计算拖慢整个测试套件。
    const GO_BCRYPT_2A_COST_4_HASH: &str =
        "$2a$04$DFFg92B.As/usiIxMrN9.evLhrJdsU9q2JuNLmjBVn/gZ/wI.KYiS";
    /// 同一口令的 Python bcrypt cost 4 `$2b$` 摘要。
    const BCRYPT_2B_COST_4_HASH: &str =
        "$2b$04$d/sC8FmmEb4LOet8UaR0sOgcrfUz3UEJoL9kuENRYmviDKo2Ms4AS";
    /// 同一 ASCII 摘要的 `$2y$` 前缀形式（`$2b$`/`$2y$` 仅在非 ASCII 口令上有历史差异）。
    const BCRYPT_2Y_COST_4_HASH: &str =
        "$2y$04$d/sC8FmmEb4LOet8UaR0sOgcrfUz3UEJoL9kuENRYmviDKo2Ms4AS";

    fn store_with_member() -> InMemoryAuthStore {
        InMemoryAuthStore::new().with_user(NewUser::with_password("alice@example.com", "s3cret"))
    }

    /// 预置一个口令摘要为指定字符串的账号，用于模拟旧 bcrypt 摘要与损坏摘要。
    fn store_with_password_hash(email: &str, hash: &str) -> (InMemoryAuthStore, AuthUser) {
        let store = InMemoryAuthStore::new()
            .with_user(NewUser::with_password(email, "placeholder-password"));
        let user = store
            .find_by_identifier(email)
            .expect("seeded user must exist");
        store
            .write_lock()
            .users
            .get_mut(&user.id)
            .expect("seeded stored user must exist")
            .password_hash = Some(hash.to_owned());
        (store, user)
    }

    fn stored_password_hash(store: &InMemoryAuthStore, user_id: &str) -> Option<String> {
        store
            .read_lock()
            .users
            .get(user_id)
            .and_then(|stored| stored.password_hash.clone())
    }

    #[test]
    fn local_owner_is_created_once_and_is_idempotent() {
        let store = InMemoryAuthStore::new();
        let first = store.ensure_local_owner();
        let second = store.ensure_local_owner();

        assert_eq!(first, second);
        assert_eq!(first.email, LOCAL_OWNER_EMAIL);
        assert_eq!(first.name, LOCAL_OWNER_NAME);
        assert_eq!(first.role, ROLE_OWNER);
        assert_eq!(first.tenant_id, DEFAULT_TENANT_ID);
        assert!(!first.password_set);
        assert!(first.id.starts_with(USER_ID_PREFIX));
    }

    #[test]
    fn local_owner_cannot_be_logged_in_with_a_password() {
        let store = InMemoryAuthStore::new();
        let owner = store.ensure_local_owner();
        assert!(store.verify_password(&owner.email, "anything").is_none());
        assert!(store.verify_password(&owner.email, "").is_none());
    }

    #[test]
    fn password_login_is_case_insensitive_on_the_identifier() {
        let store = store_with_member();
        let user = store
            .verify_password("ALICE@example.com", "s3cret")
            .expect("correct password must verify");
        assert_eq!(user.email, "alice@example.com");
        assert!(user.password_set);
        assert_eq!(user.role, ROLE_MEMBER);
        assert!(
            store
                .verify_password("alice@example.com", "wrong")
                .is_none()
        );
        assert!(store.verify_password("bob@example.com", "s3cret").is_none());
    }

    #[test]
    fn username_can_be_used_as_identifier() {
        let store = InMemoryAuthStore::new();
        let created = store
            .create_user(NewUser {
                email: String::new(),
                username: "Bob".to_owned(),
                name: "Bob".to_owned(),
                role: String::new(),
                password: Some("hunter2".to_owned()),
            })
            .expect("username-only user must be accepted");

        assert_eq!(created.username, "bob");
        assert!(created.email.is_empty());
        assert!(store.verify_password("BOB", "hunter2").is_some());
        assert_eq!(
            store.find_by_identifier("bob").map(|user| user.id),
            Some(created.id.clone())
        );
    }

    #[test]
    fn duplicate_identifiers_are_rejected() {
        let store = store_with_member();
        assert!(
            store
                .create_user(NewUser::with_password("ALICE@example.com", "other"))
                .is_none()
        );
        assert!(
            store
                .create_user(NewUser {
                    email: String::new(),
                    username: String::new(),
                    name: String::new(),
                    role: String::new(),
                    password: None,
                })
                .is_none()
        );

        let owner = store.ensure_local_owner();
        assert!(
            store
                .create_user(NewUser::with_password(
                    &owner.email.to_ascii_uppercase(),
                    "owner-copy",
                ))
                .is_none()
        );
    }

    #[test]
    fn tokens_resolve_and_revoke() {
        let store = store_with_member();
        let user = store
            .verify_password("alice@example.com", "s3cret")
            .expect("user must exist");

        let token = store.issue_token(&user);
        assert!(token.starts_with(AUTH_TOKEN_PREFIX));
        assert_eq!(
            token.len(),
            AUTH_TOKEN_PREFIX.len() + AUTH_TOKEN_RANDOM_BYTES * 2
        );
        {
            let inner = store.read_lock();
            let (stored_digest, stored_user_id) = inner
                .tokens
                .iter()
                .next()
                .expect("token digest must be stored");
            assert_eq!(stored_user_id, &user.id);
            assert_ne!(stored_digest, &token);
            assert_eq!(stored_digest, &token_digest(&token));
            assert_eq!(stored_digest.len(), 64);
            assert!(
                stored_digest
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            );
            assert!(
                !stored_digest.contains(token.as_str()),
                "plaintext token must never be persisted"
            );
        }
        assert_eq!(store.resolve_token(&token), Some(user.clone()));
        assert!(store.resolve_token("chiron_unknown").is_none());
        assert!(store.is_token_digest_active(&token_digest(&token)));
        assert!(!store.is_token_digest_active("not-a-token-digest"));

        assert!(store.revoke_token(&token));
        assert!(!store.revoke_token(&token));
        assert!(store.resolve_token(&token).is_none());
        assert!(!store.is_token_digest_active(&token_digest(&token)));
        assert!(store.read_lock().tokens.is_empty());
    }

    #[test]
    fn issued_tokens_are_unique() {
        let store = store_with_member();
        let user = store
            .verify_password("alice@example.com", "s3cret")
            .expect("user must exist");
        let first = store.issue_token(&user);
        let second = store.issue_token(&user);

        assert_ne!(first, second);
        assert_eq!(store.resolve_token(&first), Some(user.clone()));
        assert_eq!(store.resolve_token(&second), Some(user));
        assert_eq!(store.read_lock().tokens.len(), 2);
    }

    #[test]
    fn passwords_use_argon2id_with_unique_random_salts() {
        let store = InMemoryAuthStore::new()
            .with_user(NewUser::with_password("alice@example.com", "same-password"))
            .with_user(NewUser::with_password("bob@example.com", "same-password"));
        let alice = store
            .find_by_identifier("alice@example.com")
            .expect("alice must exist");
        let bob = store
            .find_by_identifier("bob@example.com")
            .expect("bob must exist");
        let alice_hash = stored_password_hash(&store, &alice.id).expect("alice hash");
        let bob_hash = stored_password_hash(&store, &bob.id).expect("bob hash");

        assert!(alice_hash.starts_with("$argon2id$v=19$"), "{alice_hash}");
        assert!(bob_hash.starts_with("$argon2id$v=19$"), "{bob_hash}");
        assert_ne!(alice_hash, bob_hash, "each password needs its own salt");
        assert!(verify_password_hash(&alice_hash, "same-password"));
        assert!(!verify_password_hash(&alice_hash, "wrong-password"));
        assert!(!verify_password_hash("not-a-phc-string", "same-password"));
        assert!(
            store
                .verify_password("alice@example.com", "same-password")
                .is_some()
        );
        assert!(
            store
                .verify_password("alice@example.com", "wrong-password")
                .is_none()
        );
    }

    #[test]
    fn dummy_hash_uses_the_configured_argon2id_parameters() {
        let parsed = PasswordHash::new(DUMMY_PASSWORD_HASH).expect("dummy hash must be valid PHC");
        assert_eq!(parsed.algorithm.as_str(), "argon2id");
        assert_eq!(
            parsed.version.map(|version| version.to_string()),
            Some("19".to_owned())
        );
        let params = Params::try_from(&parsed).expect("dummy hash params must parse");
        assert_eq!(params.m_cost(), ARGON2_MEMORY_KIB);
        assert_eq!(params.t_cost(), ARGON2_ITERATIONS);
        assert_eq!(params.p_cost(), ARGON2_PARALLELISM);
        assert_eq!(
            parsed.hash.as_ref().map(|hash| hash.len()),
            Some(ARGON2_OUTPUT_LEN)
        );
        assert!(!verify_password_hash(DUMMY_PASSWORD_HASH, "anything"));
    }

    #[test]
    fn missing_passwordless_and_corrupt_hashes_share_the_failing_verification_path() {
        for hash in [
            None,
            Some("not-a-phc-string"),
            Some(""),
            Some("$argon2id$v=19$m=19456,t=2,p=1$"),
            Some("$2a$12$too-short"),
            Some("$2b$04$!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!"),
            Some("$2y$04$"),
        ] {
            assert_eq!(
                verify_stored_password(hash, "anything"),
                StoredPasswordMatch::Rejected,
                "unexpected result for {hash:?}"
            );
        }

        let store = InMemoryAuthStore::new();
        let owner = store.ensure_local_owner();
        assert!(store.find_by_identifier(&owner.email).is_some());
        assert!(store.verify_password(&owner.email, "anything").is_none());
    }

    #[test]
    fn missing_passwordless_and_wrong_password_attempts_spend_argon2_work() {
        let (store, _) = store_with_password_hash("corrupt@example.com", "$2a$12$too-short");
        let store = store.with_user(NewUser::with_password("alice@example.com", "s3cret"));
        let owner = store.ensure_local_owner();
        for (identifier, label) in [
            ("alice@example.com", "wrong password"),
            ("missing@example.com", "unknown account"),
            (owner.email.as_str(), "passwordless owner"),
            ("corrupt@example.com", "corrupt bcrypt hash"),
        ] {
            let started = Instant::now();
            assert!(store.verify_password(identifier, "wrong").is_none());
            assert!(
                started.elapsed() >= Duration::from_millis(1),
                "{label} skipped its Argon2 verification"
            );
        }
    }

    #[test]
    fn legacy_bcrypt_logins_upgrade_to_configured_argon2id_in_memory() {
        for (label, email, bcrypt_hash) in [
            (
                "go $2a$ cost 4",
                "go-legacy@example.com",
                GO_BCRYPT_2A_COST_4_HASH,
            ),
            (
                "python $2b$ cost 4",
                "php-b@example.com",
                BCRYPT_2B_COST_4_HASH,
            ),
            (
                "php $2y$ cost 4",
                "php-y@example.com",
                BCRYPT_2Y_COST_4_HASH,
            ),
        ] {
            let (store, seeded) = store_with_password_hash(email, bcrypt_hash);
            assert_eq!(
                stored_password_hash(&store, &seeded.id).as_deref(),
                Some(bcrypt_hash)
            );

            assert!(
                store.verify_password(email, "wrong-password").is_none(),
                "{label}: wrong password must fail"
            );
            assert_eq!(
                stored_password_hash(&store, &seeded.id).as_deref(),
                Some(bcrypt_hash),
                "{label}: wrong password must not upgrade"
            );

            let logged_in = store
                .verify_password(&email.to_ascii_uppercase(), LEGACY_PASSWORD)
                .unwrap_or_else(|| panic!("{label}: correct password must verify"));
            assert_eq!(logged_in, seeded);

            let upgraded = stored_password_hash(&store, &seeded.id).expect("upgraded hash");
            assert!(
                upgraded.starts_with("$argon2id$v=19$"),
                "{label}: {upgraded}"
            );
            assert_ne!(upgraded, bcrypt_hash);
            assert!(verify_password_hash(&upgraded, LEGACY_PASSWORD));
            let parsed = PasswordHash::new(&upgraded).expect("upgraded hash must be valid PHC");
            assert_eq!(parsed.algorithm.as_str(), "argon2id");
            assert_eq!(
                parsed.version.map(|version| version.to_string()),
                Some("19".to_owned())
            );
            let params = Params::try_from(&parsed).expect("upgraded params must parse");
            assert_eq!(params.m_cost(), ARGON2_MEMORY_KIB);
            assert_eq!(params.t_cost(), ARGON2_ITERATIONS);
            assert_eq!(params.p_cost(), ARGON2_PARALLELISM);

            let token = store.issue_token(&logged_in);
            assert!(token.starts_with(AUTH_TOKEN_PREFIX));
            assert_eq!(store.resolve_token(&token), Some(logged_in.clone()));

            assert!(
                store.verify_password(email, "wrong-password").is_none(),
                "{label}: wrong password must still fail after upgrade"
            );
            let second_login = store
                .verify_password(email, LEGACY_PASSWORD)
                .unwrap_or_else(|| panic!("{label}: second login with upgraded hash must verify"));
            assert_eq!(second_login, seeded);
            assert_eq!(
                stored_password_hash(&store, &seeded.id).as_deref(),
                Some(upgraded.as_str()),
                "{label}: Argon2id login must not rehash again"
            );
        }
    }

    #[test]
    fn bcrypt_upgrade_does_not_overwrite_a_concurrently_changed_hash() {
        let (store, user) = store_with_password_hash("race@example.com", BCRYPT_2B_COST_4_HASH);
        let replacement = hash_password("a-new-password").expect("replacement hash");
        store
            .write_lock()
            .users
            .get_mut(&user.id)
            .expect("stored user")
            .password_hash = Some(replacement.clone());

        store.upgrade_legacy_password_hash(&user.id, BCRYPT_2B_COST_4_HASH, LEGACY_PASSWORD);

        assert_eq!(
            stored_password_hash(&store, &user.id),
            Some(replacement),
            "a stale bcrypt upgrade must not overwrite a newer password hash"
        );
    }

    #[test]
    fn debug_output_redacts_passwords_and_hashes() {
        let new_user = NewUser::with_password("alice@example.com", "top-secret-password");
        let debug_new = format!("{new_user:?}");
        assert!(!debug_new.contains("top-secret-password"));
        assert!(debug_new.contains("<redacted>"));

        let store = InMemoryAuthStore::new().with_user(new_user);
        let user = store
            .find_by_identifier("alice@example.com")
            .expect("user must exist");
        let password_hash = stored_password_hash(&store, &user.id).expect("hash");
        let debug_store = format!("{store:?}");
        assert!(!debug_store.contains("top-secret-password"));
        assert!(!debug_store.contains(&password_hash));
        assert!(!debug_store.contains("$argon2id$"));
        assert!(!format!("{user:?}").contains("argon2"));

        let (legacy_store, _) =
            store_with_password_hash("legacy@example.com", BCRYPT_2B_COST_4_HASH);
        let debug_legacy = format!("{legacy_store:?}");
        assert!(!debug_legacy.contains(BCRYPT_2B_COST_4_HASH));
        assert!(!debug_legacy.contains("$2b$"));
        assert!(!debug_legacy.contains(LEGACY_PASSWORD));
    }

    #[test]
    fn local_owner_is_found_by_email_not_username() {
        let store = InMemoryAuthStore::new();
        let impostor = store
            .create_user(NewUser {
                email: String::new(),
                username: LOCAL_OWNER_EMAIL.to_owned(),
                name: "Impostor".to_owned(),
                role: ROLE_MEMBER.to_owned(),
                password: Some("impostor-password".to_owned()),
            })
            .expect("username-only account must be accepted");

        let owner = store.ensure_local_owner();
        assert_ne!(owner.id, impostor.id);
        assert_eq!(owner.email, LOCAL_OWNER_EMAIL);
        assert_eq!(owner.role, ROLE_OWNER);
        assert!(!owner.password_set);
        assert_eq!(
            store
                .read_lock()
                .find_by_email(LOCAL_OWNER_EMAIL)
                .map(|stored| stored.user.id.clone()),
            Some(owner.id.clone())
        );
        assert!(
            store
                .verify_password(&owner.email, "impostor-password")
                .is_none()
        );
    }

    #[test]
    fn find_by_id_returns_none_for_unknown_id() {
        let store = store_with_member();
        assert!(store.find_by_id("usr_missing").is_none());
    }
}
