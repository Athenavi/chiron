//! 认证与会话令牌存储抽象。
//!
//! 最小闭环：用户记录 + 口令校验 + 不透明会话令牌。默认实现是进程内内存存储
//! （[`InMemoryAuthStore`]），供本地模式与测试使用；后续由 `chiron-store` 的持久化实现
//! 替换同一个 [`AuthStore`] trait，路由与处理器无需改动。
//!
//! 安全边界：内存实现的口令摘要基于标准库 SipHash，**不是**密码学 KDF，也不做恒定时间
//! 比较；它只服务于“本地/开发最小闭环”，生产实现必须换成 bcrypt/argon2 并走真实令牌
//! （JWT/会话表）。对外只暴露 [`AuthUser`]，不泄漏任何口令材料。

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::Hasher;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use serde::Serialize;

use crate::config::{
    AUTH_TOKEN_PREFIX, AUTH_TOKEN_RANDOM_BYTES, DEFAULT_TENANT_ID, LOCAL_OWNER_EMAIL,
    LOCAL_OWNER_NAME, PASSWORD_DIGEST_ROUNDS, ROLE_MEMBER, ROLE_OWNER, USER_ID_PREFIX,
};
use crate::id::{prefixed_id, random_hex};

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
#[derive(Debug, Clone)]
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

/// 认证存储：用户记录 + 口令校验 + 会话令牌。
///
/// 实现必须线程安全（会被 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
pub trait AuthStore: Send + Sync {
    /// 幂等地返回本地 owner 账号（不存在则创建），对齐旧 Go `ensureLocalOwner`。
    fn ensure_local_owner(&self) -> AuthUser;
    /// 按 id 查询用户。
    fn find_by_id(&self, id: &str) -> Option<AuthUser>;
    /// 按邮箱或用户名查询用户（大小写不敏感）。
    fn find_by_identifier(&self, identifier: &str) -> Option<AuthUser>;
    /// 校验口令；成功返回对应用户，失败返回 `None`。
    fn verify_password(&self, identifier: &str, password: &str) -> Option<AuthUser>;
    /// 新建用户；标识为空或重复时返回 `None`。
    fn create_user(&self, user: NewUser) -> Option<AuthUser>;
    /// 为用户签发不透明会话令牌。
    fn issue_token(&self, user: &AuthUser) -> String;
    /// 解析令牌对应的用户；令牌无效或已吊销返回 `None`。
    fn resolve_token(&self, token: &str) -> Option<AuthUser>;
    /// 吊销令牌；返回它此前是否存在。
    fn revoke_token(&self, token: &str) -> bool;
}

/// 进程内认证存储：用户表 + 令牌表，均受 `RwLock` 保护。
#[derive(Debug)]
pub struct InMemoryAuthStore {
    inner: RwLock<Inner>,
}

/// 内存认证存储的内部状态。
#[derive(Debug, Default)]
struct Inner {
    /// 用户表：id → 记录。
    users: HashMap<String, StoredUser>,
    /// 令牌表：令牌 → 用户 id。
    tokens: HashMap<String, String>,
}

/// 用户记录：对外视图 + 口令摘要材料。
#[derive(Debug)]
struct StoredUser {
    user: AuthUser,
    salt: u64,
    digest: Option<u64>,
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
}

impl AuthStore for InMemoryAuthStore {
    fn ensure_local_owner(&self) -> AuthUser {
        {
            let inner = self.read_lock();
            if let Some(stored) = inner.find_by_identifier(LOCAL_OWNER_EMAIL) {
                return stored.user.clone();
            }
        }
        let mut inner = self.write_lock();
        // 双重检查：放读锁到拿写锁之间可能有别的请求已经建好了 owner。
        if let Some(stored) = inner.find_by_identifier(LOCAL_OWNER_EMAIL) {
            return stored.user.clone();
        }
        inner.insert_user(NewUser {
            email: LOCAL_OWNER_EMAIL.to_owned(),
            username: String::new(),
            name: LOCAL_OWNER_NAME.to_owned(),
            role: ROLE_OWNER.to_owned(),
            // 本地 owner 不设口令：既能免口令引导，也无法被口令登录冒用。
            password: None,
        })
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
        let inner = self.read_lock();
        let stored = inner.find_by_identifier(identifier)?;
        let digest = stored.digest?;
        (password_digest(stored.salt, password) == digest).then(|| stored.user.clone())
    }

    fn create_user(&self, user: NewUser) -> Option<AuthUser> {
        self.write_lock().insert_user(user)
    }

    fn issue_token(&self, user: &AuthUser) -> String {
        let token = format!("{AUTH_TOKEN_PREFIX}{}", random_hex(AUTH_TOKEN_RANDOM_BYTES));
        self.write_lock().tokens.insert(token.clone(), user.id.clone());
        token
    }

    fn resolve_token(&self, token: &str) -> Option<AuthUser> {
        let inner = self.read_lock();
        let user_id = inner.tokens.get(token)?;
        inner.users.get(user_id).map(|stored| stored.user.clone())
    }

    fn revoke_token(&self, token: &str) -> bool {
        self.write_lock().tokens.remove(token).is_some()
    }
}

impl Inner {
    /// 按邮箱或用户名查找（大小写不敏感，对齐旧 Go `loginIdentifier` 的候选顺序）。
    fn find_by_identifier(&self, identifier: &str) -> Option<&StoredUser> {
        let needle = identifier.trim();
        if needle.is_empty() {
            return None;
        }
        self.users.values().find(|stored| {
            stored.user.email.eq_ignore_ascii_case(needle)
                || (!stored.user.username.is_empty()
                    && stored.user.username.eq_ignore_ascii_case(needle))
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
        // 每个用户一份随机盐；`random_hex(8)` 是 16 个十六进制字符，正好 8 字节。
        let salt = u64::from_str_radix(&random_hex(8), 16).unwrap_or(0);
        let digest = new
            .password
            .as_deref()
            .map(|password| password_digest(salt, password));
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
            password_set: digest.is_some(),
            must_change_password: false,
        };
        self.users.insert(
            user.id.clone(),
            StoredUser {
                user: user.clone(),
                salt,
                digest,
            },
        );
        Some(user)
    }
}

/// 迭代哈希口令（标准库 SipHash；非密码学 KDF，详见模块文档）。
fn password_digest(salt: u64, password: &str) -> u64 {
    let mut state = salt;
    for _ in 0..PASSWORD_DIGEST_ROUNDS {
        let mut hasher = DefaultHasher::new();
        hasher.write_u64(state);
        hasher.write(password.as_bytes());
        state = hasher.finish();
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_member() -> InMemoryAuthStore {
        InMemoryAuthStore::new().with_user(NewUser::with_password("alice@example.com", "s3cret"))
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
        assert!(store.verify_password("alice@example.com", "wrong").is_none());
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
    }

    #[test]
    fn tokens_resolve_and_revoke() {
        let store = store_with_member();
        let user = store
            .verify_password("alice@example.com", "s3cret")
            .expect("user must exist");

        let token = store.issue_token(&user);
        assert!(token.starts_with(AUTH_TOKEN_PREFIX));
        assert_eq!(token.len(), AUTH_TOKEN_PREFIX.len() + AUTH_TOKEN_RANDOM_BYTES * 2);
        assert_eq!(store.resolve_token(&token), Some(user.clone()));
        assert!(store.resolve_token("chiron_unknown").is_none());

        assert!(store.revoke_token(&token));
        assert!(!store.revoke_token(&token));
        assert!(store.resolve_token(&token).is_none());
    }

    #[test]
    fn find_by_id_returns_none_for_unknown_id() {
        let store = store_with_member();
        assert!(store.find_by_id("usr_missing").is_none());
    }
}
