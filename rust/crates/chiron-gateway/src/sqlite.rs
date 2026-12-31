//! `chiron-store::SqliteStore` 适配器：把网关的认证与会话存储 trait 落到同一份 SQLite 数据库。
//!
//! - [`SqliteAuthStore`]：用户记录、Argon2id 口令校验、SHA-256 令牌摘要与 TTL；
//!   `find_user_by_identifier` 在 `SqliteStore` 内部取连接锁后返回拥有所有权的用户记录，
//!   锁随方法返回释放；Argon2 校验与 dummy 校验都在锁外执行，不阻塞其他数据库访问；
//! - [`SqliteSessionStore`]：网关会话与消息按已认证用户的 `id` + `tenant_id` 作用域读写
//!   `sessions` / `messages` 表，毫秒时间戳映射为 RFC 3339；跨用户/跨租户查询在 SQL 层即被
//!   过滤（消息只通过已存在的 `append_message_for` / `list_messages_for` 作用域 API 读写）；
//!   Agent 历史回放经 [`SqliteSessionStore::try_list_agent_messages`] 读取
//!   `list_messages_for` 返回的 `messages.metadata`，写入经
//!   [`SqliteSessionStore::try_append_agent_message_with_metadata`] 交给 `append_message_for`；
//!   原始 metadata 不进入对外响应，[`crate::MessageRecord`] 只按角色投影严格校验的白名单
//!   工具字段（assistant 的 `tool_calls`、tool 的 `tool_call_id` / `is_error`）；
//! - 两者都只共享调用方注入的 `Arc<SqliteStore>`，不自行打开数据库，也不缓存认证状态。
//!
//! 持久化错误一律 fail-closed：可失败的会话 `try_*` 方法返回 `None`，消息方法返回
//! [`crate::session::MessageOutcome::Unavailable`]，路由据此返回统一 500；旧的非 fallible
//! trait 方法返回空/不可用哨兵值，绝不绕过存储放行。

use std::fmt;
use std::sync::Arc;

use chiron_store::{
    KnowledgeDocumentUpdate as StoreKnowledgeDocumentUpdate, KnowledgeOwner as StoreKnowledgeOwner,
    Message as StoreMessage, NewAuthToken, NewEvent as StoreNewEvent,
    NewKnowledgeDocument as StoreNewKnowledgeDocument, NewMessage as StoreNewMessage,
    NewSession as StoreNewSession, NewTurn as StoreNewTurn, NewUser as StoreNewUser,
    NotificationScope as StoreNotificationScope, PreferenceScope as StorePreferenceScope,
    Session as StoreSession, SessionScope as StoreSessionScope, SqliteStore, StoreError,
    TurnOutcome as StoreTurnOutcome, User as StoreUser, UserPreferences as StoreUserPreferences,
    UserUpdate,
};

use crate::auth::{
    AuthStore, AuthUser, NewUser, PasswordChangeOutcome, ProfileUpdateOutcome, StoredPasswordMatch,
    hash_password, normalize_profile_name, token_digest, validate_new_password,
    verify_stored_password,
};
use crate::config::{
    AUTH_TOKEN_PREFIX, AUTH_TOKEN_RANDOM_BYTES, AUTH_TOKEN_TTL, DEFAULT_TENANT_ID,
    LOCAL_OWNER_EMAIL, LOCAL_OWNER_NAME, MESSAGE_ID_PREFIX, MESSAGE_ROLE_USER, ROLE_MEMBER,
    ROLE_OWNER, SESSION_ID_PREFIX, SESSION_TITLE_MAX_CHARS, USER_ID_PREFIX,
};
use crate::id::{prefixed_id, random_hex};
use crate::knowledge::{
    KnowledgeBase, KnowledgeBasePage, KnowledgeChunkPage, KnowledgeChunkSearchPage,
    KnowledgeDocument, KnowledgeDocumentPage, KnowledgeDocumentUpdate, KnowledgeIngestContent,
    KnowledgeIngestJob, KnowledgeOutcome, KnowledgeSearchMode, KnowledgeSearchPage, KnowledgeStore,
    NewKnowledgeBase, NewKnowledgeDocument,
};
use crate::notifications::{
    NotificationDeleteOutcome, NotificationDeleteSummary, NotificationMarkOutcome,
    NotificationPage, NotificationReadSummary, NotificationStore,
};
use crate::preferences::{PreferencesStore, UserPreferences};
use crate::session::{
    AgentMessageRecord, AgentMessageRole, MessageList, MessageOutcome, MessageRecord, NewSession,
    SessionPage, SessionRecord, SessionStore, TurnFinish, TurnTerminalStatus, normalize_title,
    now_rfc3339, rfc3339_utc,
};
use crate::skills::{SkillOutcome, SkillStore, build_skill_context};
use crate::usage::{UsageQuery, UsageStore, UsageSummary};

/// 使用 [`SqliteStore`] 的认证存储。
#[derive(Clone)]
pub struct SqliteAuthStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqliteAuthStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteAuthStore").finish_non_exhaustive()
    }
}

impl SqliteAuthStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }

    fn try_ensure_local_owner_inner(&self) -> Result<AuthUser, StoreError> {
        // 本地 owner 只按邮箱识别，用户名与 owner 邮箱相同不能冒充。
        if let Some(user) = self.store.find_user_by_email(LOCAL_OWNER_EMAIL)? {
            return Ok(auth_user_from_store(user));
        }
        let new_user = StoreNewUser::new(LOCAL_OWNER_EMAIL, "")
            .with_id(prefixed_id(USER_ID_PREFIX))
            .with_name(LOCAL_OWNER_NAME)
            .with_role(ROLE_OWNER)
            .with_tenant_id(DEFAULT_TENANT_ID);
        match self.store.create_user(new_user) {
            Ok(user) => Ok(auth_user_from_store(user)),
            // 并发首次引导：另一个线程/进程可能在我们查询与插入之间建好了 owner。
            // 唯一索引会拒绝重复邮箱，这里重读即可；仍找不到则保留原始错误。
            Err(create_error) => match self.store.find_user_by_email(LOCAL_OWNER_EMAIL) {
                Ok(Some(existing)) => Ok(auth_user_from_store(existing)),
                _ => Err(create_error),
            },
        }
    }

    /// 把已通过校验的旧 bcrypt 摘要升级为当前配置的 Argon2id。
    ///
    /// `legacy_hash` 必须是本次校验通过的摘要。Argon2 重哈希在此处完成，期间不持有
    /// [`SqliteStore`] 的连接锁；写回前重新读取该用户，仅当库中摘要仍是同一旧摘要时才
    /// 调用 [`SqliteStore::update_user`] 只更新 `password_hash`。这样并发升级不会互相
    /// 覆盖，也不会把旧摘要写到已经改密的账号上。
    ///
    /// `SqliteStore::update_user` 是按 id 的无条件更新，重读与写回之间仍存在极小的 TOCTOU
    /// 窗口；当前网关没有其它并发的口令哈希写入路径。升级（重哈希、重读或写入）失败时
    /// 仅记录不含口令/摘要的告警并保留旧摘要：本次登录已经成功，下次登录会再次尝试。
    fn upgrade_legacy_password_hash(&self, user: &StoreUser, legacy_hash: &str, password: &str) {
        let Some(upgraded_hash) = hash_password(password) else {
            tracing::warn!(
                user_id = %user.id,
                "legacy bcrypt login: Argon2id rehash failed; next login will retry upgrade"
            );
            return;
        };
        match self.store.get_user(&user.id) {
            Ok(Some(current)) if current.password_hash.as_deref() == Some(legacy_hash) => {
                if self
                    .store
                    .update_user(
                        &user.id,
                        UserUpdate::new().with_password_hash(upgraded_hash),
                    )
                    .is_err()
                {
                    tracing::warn!(
                        user_id = %user.id,
                        "legacy bcrypt login: password hash upgrade failed; next login will retry"
                    );
                }
            }
            Ok(_) => {
                tracing::info!(
                    user_id = %user.id,
                    "legacy bcrypt login: password hash changed concurrently; skipping upgrade"
                );
            }
            Err(_) => {
                tracing::warn!(
                    user_id = %user.id,
                    "legacy bcrypt login: could not re-read user for password hash upgrade; next login will retry"
                );
            }
        }
    }
}

impl AuthStore for SqliteAuthStore {
    fn ensure_local_owner(&self) -> AuthUser {
        self.try_ensure_local_owner().unwrap_or_else(|| AuthUser {
            id: String::new(),
            email: LOCAL_OWNER_EMAIL.to_owned(),
            username: String::new(),
            name: LOCAL_OWNER_NAME.to_owned(),
            nickname: LOCAL_OWNER_NAME.to_owned(),
            role: ROLE_OWNER.to_owned(),
            tenant_id: DEFAULT_TENANT_ID,
            password_set: false,
            must_change_password: false,
        })
    }

    fn try_ensure_local_owner(&self) -> Option<AuthUser> {
        match self.try_ensure_local_owner_inner() {
            Ok(user) => Some(user),
            Err(error) => {
                tracing::error!(%error, "sqlite auth store: failed to ensure local owner");
                None
            }
        }
    }

    fn find_by_id(&self, id: &str) -> Option<AuthUser> {
        self.store
            .get_user(id)
            .ok()
            .flatten()
            .map(auth_user_from_store)
    }

    fn find_by_identifier(&self, identifier: &str) -> Option<AuthUser> {
        self.store
            .find_user_by_identifier(identifier)
            .ok()
            .flatten()
            .map(auth_user_from_store)
    }

    fn verify_password(&self, identifier: &str, password: &str) -> Option<AuthUser> {
        // 查询返回拥有所有权的用户记录，SqliteStore 内部的连接锁已在此前释放；
        // 存在、无口令、不存在与查询失败都在锁外走同一条 Argon2/dummy/bcrypt 校验路径。
        let user = self
            .store
            .find_user_by_identifier(identifier)
            .ok()
            .flatten();
        match verify_stored_password(
            user.as_ref().and_then(|user| user.password_hash.as_deref()),
            password,
        ) {
            StoredPasswordMatch::Verified => user.map(auth_user_from_store),
            StoredPasswordMatch::VerifiedLegacyBcrypt => {
                let user = user?;
                let legacy_hash = user.password_hash.as_deref()?;
                self.upgrade_legacy_password_hash(&user, legacy_hash, password);
                Some(auth_user_from_store(user))
            }
            StoredPasswordMatch::Rejected => None,
        }
    }

    fn create_user(&self, user: NewUser) -> Option<AuthUser> {
        let email = user.email.trim().to_ascii_lowercase();
        let username = user.username.trim().to_ascii_lowercase();
        if email.is_empty() && username.is_empty() {
            return None;
        }
        // 口令哈希失败（熵源或参数异常）时拒绝建号，而不是创建“未设口令”的账号。
        let password_hash = match user.password.as_deref() {
            Some(password) => Some(hash_password(password)?),
            None => None,
        };
        let name = if user.name.trim().is_empty() {
            email.clone()
        } else {
            user.name.trim().to_owned()
        };
        let role = if user.role.trim().is_empty() {
            ROLE_MEMBER.to_owned()
        } else {
            user.role.trim().to_owned()
        };
        let mut new_user = StoreNewUser::new(email, username)
            .with_id(prefixed_id(USER_ID_PREFIX))
            .with_name(name)
            .with_role(role)
            .with_tenant_id(DEFAULT_TENANT_ID);
        if let Some(password_hash) = password_hash {
            new_user = new_user.with_password_hash(password_hash);
        }
        self.store
            .create_user(new_user)
            .ok()
            .map(auth_user_from_store)
    }

    fn issue_token(&self, user: &AuthUser) -> String {
        self.try_issue_token(user).unwrap_or_default()
    }

    fn try_issue_token(&self, user: &AuthUser) -> Option<String> {
        let token = format!("{AUTH_TOKEN_PREFIX}{}", random_hex(AUTH_TOKEN_RANDOM_BYTES));
        let ttl_ms = i64::try_from(AUTH_TOKEN_TTL.as_millis()).unwrap_or(i64::MAX);
        let expires_at = chiron_store::now_ms().saturating_add(ttl_ms);
        match self.store.issue_token(NewAuthToken::new(
            &user.id,
            token_digest(&token),
            expires_at,
        )) {
            Ok(_) => Some(token),
            Err(error) => {
                tracing::error!(%error, "sqlite auth store: failed to issue token");
                None
            }
        }
    }

    fn resolve_token(&self, token: &str) -> Option<AuthUser> {
        if token.trim().is_empty() {
            return None;
        }
        let record = self
            .store
            .find_valid_token(&token_digest(token), chiron_store::now_ms())
            .ok()
            .flatten()?;
        self.store
            .get_user(&record.user_id)
            .ok()
            .flatten()
            .map(auth_user_from_store)
    }

    fn is_token_digest_active(&self, token_digest: &str) -> bool {
        if token_digest.trim().is_empty() {
            return false;
        }
        let now = chiron_store::now_ms();
        let Ok(Some(record)) = self.store.find_valid_token(token_digest, now) else {
            return false;
        };
        // 与 resolve_token 一样，令牌必须仍能解析到存在的用户；删除用户后旧令牌立即失效。
        self.store
            .get_user(&record.user_id)
            .ok()
            .flatten()
            .is_some()
    }

    fn revoke_token(&self, token: &str) -> bool {
        if token.trim().is_empty() {
            return false;
        }
        self.store
            .revoke_token(&token_digest(token))
            .unwrap_or(false)
    }

    fn update_display_name(&self, user_id: &str, name: &str) -> ProfileUpdateOutcome {
        let Some(name) = normalize_profile_name(name) else {
            return ProfileUpdateOutcome::Invalid;
        };
        let update = UserUpdate::new()
            .with_name(name.clone())
            .with_nickname(name);
        match self.store.update_user(user_id, update) {
            Ok(user) => ProfileUpdateOutcome::Updated(auth_user_from_store(user)),
            Err(StoreError::NotFound { .. }) => ProfileUpdateOutcome::NotFound,
            Err(StoreError::InvalidInput(_)) => ProfileUpdateOutcome::Invalid,
            Err(StoreError::Conflict(_)) => ProfileUpdateOutcome::Conflict,
            Err(error) => {
                tracing::error!(%error, "sqlite auth store: failed to update display name");
                ProfileUpdateOutcome::Unavailable
            }
        }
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
        let user = match self.store.get_user(user_id) {
            Ok(Some(user)) => user,
            Ok(None) => return PasswordChangeOutcome::NotFound,
            Err(error) => {
                tracing::error!(%error, "sqlite auth store: failed to read user for password change");
                return PasswordChangeOutcome::Unavailable;
            }
        };
        let expected_hash = user.password_hash.clone();
        if let Some(hash) = expected_hash.as_deref() {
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
        let keep_token_hash = token_digest(current_token);
        match self.store.change_user_password_and_revoke_other_tokens(
            user_id,
            expected_hash.as_deref(),
            &new_hash,
            &keep_token_hash,
        ) {
            Ok(user) => PasswordChangeOutcome::Changed {
                user: auth_user_from_store(user),
            },
            Err(StoreError::Conflict(_)) => PasswordChangeOutcome::Conflict,
            Err(StoreError::NotFound { .. }) => PasswordChangeOutcome::NotFound,
            Err(error) => {
                tracing::error!(%error, "sqlite auth store: failed to change password");
                PasswordChangeOutcome::Unavailable
            }
        }
    }
}

/// 使用 [`SqliteStore`] 的偏好存储。
///
/// 只通过 `user.id` + `user.tenant_id` 构造的 [`StorePreferenceScope`] 读写
/// `user_preferences` 表；读取失败（包括库中损坏文档）返回 `None`，由路由按 500 拒绝，
/// 绝不回退成默认值或假装保存成功。
#[derive(Clone)]
pub struct SqlitePreferencesStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqlitePreferencesStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlitePreferencesStore")
            .finish_non_exhaustive()
    }
}

impl SqlitePreferencesStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

impl PreferencesStore for SqlitePreferencesStore {
    fn try_load(&self, user: &AuthUser) -> Option<UserPreferences> {
        match self.store.get_preferences(&preference_scope(user)) {
            Ok(record) => Some(store_preferences_into_gateway(record.preferences)),
            Err(error) => {
                tracing::error!(%error, "sqlite preferences store: failed to load preferences");
                None
            }
        }
    }

    fn try_save(&self, user: &AuthUser, preferences: &UserPreferences) -> Option<UserPreferences> {
        let preferences = gateway_preferences_into_store(preferences);
        match self
            .store
            .save_preferences(&preference_scope(user), &preferences)
        {
            Ok(record) => Some(store_preferences_into_gateway(record.preferences)),
            Err(error) => {
                tracing::error!(%error, "sqlite preferences store: failed to save preferences");
                None
            }
        }
    }
}

/// 使用 [`SqliteStore`] 的用量存储。
///
/// 只通过 `user.id` + `user.tenant_id` 构造的 [`StoreSessionScope`] 聚合 `turns`；存储错误、
/// 迁移后的不支持 schema、或区间内的损坏值都返回 `None`，由路由按 500 拒绝，绝不伪装成
/// 全 0 的合法用量。
#[derive(Clone)]
pub struct SqliteUsageStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqliteUsageStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteUsageStore").finish_non_exhaustive()
    }
}

impl SqliteUsageStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

impl UsageStore for SqliteUsageStore {
    fn try_usage(&self, user: &AuthUser, query: &UsageQuery) -> Option<UsageSummary> {
        match self.store.usage_summary_for(&store_scope(user), query) {
            Ok(summary) => Some(summary),
            Err(error) => {
                tracing::error!(%error, "sqlite usage store: failed to aggregate turn usage");
                None
            }
        }
    }
}

/// 使用 [`SqliteStore`] 的系统通知存储。
///
/// 只通过 `user.id` + `user.tenant_id` 构造的 [`StoreNotificationScope`] 读取 / 标记
/// `notifications`；不存在“指定其他用户或租户”的入口。存储错误或损坏数据返回 `None` /
/// [`NotificationMarkOutcome::Unavailable`]，由路由按 500 拒绝，绝不伪装成空列表或已读成功。
#[derive(Clone)]
pub struct SqliteNotificationStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqliteNotificationStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteNotificationStore")
            .finish_non_exhaustive()
    }
}

impl SqliteNotificationStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

impl NotificationStore for SqliteNotificationStore {
    fn try_list(
        &self,
        user: &AuthUser,
        limit: u32,
        offset: u32,
        unread_only: bool,
    ) -> Option<NotificationPage> {
        match self
            .store
            .list_notifications(&notification_scope(user), limit, offset, unread_only)
        {
            Ok(page) => Some(page),
            Err(error) => {
                tracing::error!(%error, "sqlite notification store: failed to list notifications");
                None
            }
        }
    }

    fn try_mark_read(&self, user: &AuthUser, notification_id: &str) -> NotificationMarkOutcome {
        match self
            .store
            .mark_notification_read(&notification_scope(user), notification_id)
        {
            Ok(state) => match state.notification {
                Some(notification) => NotificationMarkOutcome::Found {
                    notification,
                    unread: state.unread,
                },
                None => NotificationMarkOutcome::NotFound,
            },
            Err(error) => {
                tracing::error!(%error, "sqlite notification store: failed to mark notification read");
                NotificationMarkOutcome::Unavailable
            }
        }
    }

    fn try_mark_all_read(&self, user: &AuthUser) -> Option<NotificationReadSummary> {
        match self
            .store
            .mark_all_notifications_read(&notification_scope(user))
        {
            Ok(summary) => Some(summary),
            Err(error) => {
                tracing::error!(%error, "sqlite notification store: failed to mark notifications read");
                None
            }
        }
    }

    fn try_delete_notification(
        &self,
        user: &AuthUser,
        notification_id: &str,
    ) -> NotificationDeleteOutcome {
        match self
            .store
            .delete_notification(&notification_scope(user), notification_id)
        {
            Ok(Some(summary)) => NotificationDeleteOutcome::Deleted(summary),
            Ok(None) => NotificationDeleteOutcome::NotFound,
            Err(error) => {
                tracing::error!(%error, "sqlite notification store: failed to delete notification");
                NotificationDeleteOutcome::Unavailable
            }
        }
    }

    fn try_clear_read_notifications(&self, user: &AuthUser) -> Option<NotificationDeleteSummary> {
        match self
            .store
            .clear_read_notifications(&notification_scope(user))
        {
            Ok(summary) => Some(summary),
            Err(error) => {
                tracing::error!(%error, "sqlite notification store: failed to clear read notifications");
                None
            }
        }
    }

    fn try_clear_all_notifications(&self, user: &AuthUser) -> Option<NotificationDeleteSummary> {
        match self
            .store
            .clear_all_notifications(&notification_scope(user))
        {
            Ok(summary) => Some(summary),
            Err(error) => {
                tracing::error!(%error, "sqlite notification store: failed to clear notifications");
                None
            }
        }
    }
}

/// 使用 [`SqliteStore`] 的会话存储。
#[derive(Clone)]
pub struct SqliteSessionStore {
    store: Arc<SqliteStore>,
    attachments: Option<Arc<chiron_store::AttachmentVault>>,
}

impl fmt::Debug for SqliteSessionStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteSessionStore").finish_non_exhaustive()
    }
}

impl SqliteSessionStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self {
            store,
            attachments: None,
        }
    }

    /// 绑定会话附件仓储：删除会话时一并删除该会话附件的磁盘文件（行随外键级联删除）。
    pub fn with_attachment_vault(mut self, vault: Arc<chiron_store::AttachmentVault>) -> Self {
        self.attachments = Some(vault);
        self
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

impl SessionStore for SqliteSessionStore {
    fn list(&self, user: &AuthUser, limit: usize, offset: usize) -> SessionPage {
        self.try_list(user, limit, offset).unwrap_or(SessionPage {
            items: Vec::new(),
            total: 0,
            limit,
            offset,
        })
    }

    fn try_list(&self, user: &AuthUser, limit: usize, offset: usize) -> Option<SessionPage> {
        let scope = store_scope(user);
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let offset_i64 = i64::try_from(offset).unwrap_or(i64::MAX);
        let total = self.store.count_sessions_scoped(&scope, true).ok()?;
        let sessions = self
            .store
            .list_sessions_by_created_scoped(&scope, true, limit_i64, offset_i64)
            .ok()?;
        Some(SessionPage {
            items: sessions
                .into_iter()
                .map(session_record_from_store)
                .collect(),
            total,
            limit,
            offset,
        })
    }

    fn create(&self, user: &AuthUser, input: NewSession) -> SessionRecord {
        match self.try_create(user, input.clone()) {
            Some(record) => record,
            None => {
                let timestamp = now_rfc3339();
                SessionRecord {
                    id: String::new(),
                    title: session_title(&input.title),
                    created_at: timestamp.clone(),
                    updated_at: timestamp,
                }
            }
        }
    }

    fn try_create(&self, user: &AuthUser, input: NewSession) -> Option<SessionRecord> {
        let title = session_title(&input.title);
        let new_session =
            StoreNewSession::new(store_scope(user), title).with_id(prefixed_id(SESSION_ID_PREFIX));
        self.store
            .create_session(new_session)
            .ok()
            .map(session_record_from_store)
    }

    fn get(&self, user: &AuthUser, id: &str) -> Option<SessionRecord> {
        self.store
            .get_session_scoped(&store_scope(user), id)
            .ok()
            .flatten()
            .map(session_record_from_store)
    }

    fn rename(&self, user: &AuthUser, id: &str, title: &str) -> Option<SessionRecord> {
        self.store
            .rename_session_scoped(&store_scope(user), id, title)
            .ok()
            .map(session_record_from_store)
    }

    fn try_rename(&self, user: &AuthUser, id: &str, title: &str) -> MessageOutcome<SessionRecord> {
        match self
            .store
            .rename_session_scoped(&store_scope(user), id, title)
        {
            Ok(record) => MessageOutcome::Ok(session_record_from_store(record)),
            // 非法归属与不存在/越权同样按不可见处理；不向调用方区分原因。
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to rename session");
                MessageOutcome::Unavailable
            }
        }
    }

    fn delete(&self, user: &AuthUser, id: &str) -> bool {
        if let Some(vault) = &self.attachments {
            return match vault.delete_session(&store_scope(user), id) {
                Ok(deleted) => deleted,
                Err(_) => {
                    tracing::error!("sqlite session store: failed to delete session attachments");
                    false
                }
            };
        }
        self.store
            .delete_session_scoped(&store_scope(user), id)
            .unwrap_or(false)
    }

    fn try_list_messages(&self, user: &AuthUser, session_id: &str) -> MessageOutcome<MessageList> {
        match self.store.list_messages_for(&store_scope(user), session_id) {
            Ok(messages) => {
                let items = messages
                    .into_iter()
                    .map(message_record_from_store)
                    .collect::<Vec<_>>();
                MessageOutcome::Ok(MessageList {
                    total: items.len(),
                    items,
                })
            }
            // 非法归属与不存在/越权同样按不可见处理；不向调用方区分原因。
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to list messages");
                MessageOutcome::Unavailable
            }
        }
    }

    fn try_list_agent_messages(
        &self,
        user: &AuthUser,
        session_id: &str,
    ) -> MessageOutcome<Vec<AgentMessageRecord>> {
        match self.store.list_messages_for(&store_scope(user), session_id) {
            Ok(messages) => MessageOutcome::Ok(
                messages
                    .into_iter()
                    .map(agent_message_record_from_store)
                    .collect(),
            ),
            // 非法归属与不存在/越权同样按不可见处理；不向调用方区分原因。
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to list agent messages");
                MessageOutcome::Unavailable
            }
        }
    }

    fn try_append_user_message(
        &self,
        user: &AuthUser,
        session_id: &str,
        content: &str,
    ) -> MessageOutcome<MessageRecord> {
        match self.store.append_message_for(
            &store_scope(user),
            session_id,
            StoreNewMessage::new(MESSAGE_ROLE_USER, content)
                .with_id(prefixed_id(MESSAGE_ID_PREFIX)),
        ) {
            Ok(message) => MessageOutcome::Ok(message_record_from_store(message)),
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to append message");
                MessageOutcome::Unavailable
            }
        }
    }

    fn try_append_agent_message(
        &self,
        user: &AuthUser,
        session_id: &str,
        role: AgentMessageRole,
        content: &str,
    ) -> MessageOutcome<MessageRecord> {
        self.try_append_agent_message_with_metadata(user, session_id, role, content, None)
    }

    fn try_append_agent_message_with_metadata(
        &self,
        user: &AuthUser,
        session_id: &str,
        role: AgentMessageRole,
        content: &str,
        metadata: Option<&str>,
    ) -> MessageOutcome<MessageRecord> {
        let mut new_message =
            StoreNewMessage::new(role.as_str(), content).with_id(prefixed_id(MESSAGE_ID_PREFIX));
        if let Some(metadata) = metadata {
            new_message = new_message.with_metadata(metadata);
        }
        match self
            .store
            .append_message_for(&store_scope(user), session_id, new_message)
        {
            Ok(message) => MessageOutcome::Ok(message_record_from_store(message)),
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to append agent message");
                MessageOutcome::Unavailable
            }
        }
    }

    fn try_create_turn(
        &self,
        user: &AuthUser,
        session_id: &str,
        turn_id: &str,
        model: Option<&str>,
    ) -> MessageOutcome<()> {
        let mut new_turn = StoreNewTurn::new().with_id(turn_id);
        if let Some(model) = model.map(str::trim).filter(|model| !model.is_empty()) {
            new_turn = new_turn.with_model(model);
        }
        match self
            .store
            .create_turn_for(&store_scope(user), session_id, new_turn)
        {
            Ok(_) => MessageOutcome::Ok(()),
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to create turn");
                MessageOutcome::Unavailable
            }
        }
    }

    fn try_finish_turn(
        &self,
        user: &AuthUser,
        session_id: &str,
        turn_id: &str,
        finish: &TurnFinish<'_>,
    ) -> MessageOutcome<()> {
        let mut outcome = match finish.status {
            TurnTerminalStatus::Completed => StoreTurnOutcome::completed(),
            TurnTerminalStatus::Failed => StoreTurnOutcome::failed(
                finish
                    .error
                    .unwrap_or(crate::config::AGENT_FAILED_FALLBACK_MESSAGE),
            ),
            TurnTerminalStatus::Cancelled => StoreTurnOutcome::cancelled(),
        };
        if finish.status == TurnTerminalStatus::Cancelled {
            outcome.error = finish.error.map(str::to_owned);
        }
        let outcome = outcome.with_tokens(
            token_count_to_i64(finish.input_tokens),
            token_count_to_i64(finish.output_tokens),
        );
        match self
            .store
            .finish_turn_for(&store_scope(user), session_id, turn_id, outcome)
        {
            Ok(_) => MessageOutcome::Ok(()),
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to finish turn");
                MessageOutcome::Unavailable
            }
        }
    }

    fn try_append_run_event(
        &self,
        user: &AuthUser,
        session_id: &str,
        turn_id: &str,
        kind: &str,
        payload: &str,
    ) -> MessageOutcome<()> {
        // 事件负载在网关内由 RunEvent 序列化而来；无法解析说明内部调用有误，按不可用拒绝。
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(payload) else {
            tracing::error!("sqlite session store: refusing to persist a non-JSON run event");
            return MessageOutcome::Unavailable;
        };
        let new_event = StoreNewEvent::new(session_id, kind, payload).with_turn_id(turn_id);
        match self.store.append_event_for(&store_scope(user), new_event) {
            Ok(_) => MessageOutcome::Ok(()),
            Err(StoreError::NotFound { .. } | StoreError::InvalidInput(_)) => {
                MessageOutcome::NotFound
            }
            Err(error) => {
                tracing::error!(%error, "sqlite session store: failed to append run event");
                MessageOutcome::Unavailable
            }
        }
    }
}

/// 把已认证用户映射为存储层归属范围；空用户 id / 非正租户由存储层校验并拒绝。
fn store_scope(user: &AuthUser) -> StoreSessionScope {
    StoreSessionScope::new(&user.id, user.tenant_id)
}

/// 把已认证用户映射为偏好作用域；空用户 id / 非正租户由存储层校验并拒绝。
fn preference_scope(user: &AuthUser) -> StorePreferenceScope {
    StorePreferenceScope::new(&user.id, user.tenant_id)
}

/// 把已认证用户映射为通知作用域；空用户 id / 非正租户由存储层校验并拒绝。
fn notification_scope(user: &AuthUser) -> StoreNotificationScope {
    StoreNotificationScope::new(&user.id, user.tenant_id)
}

/// SQLite 偏好 → 网关 DTO。
fn store_preferences_into_gateway(preferences: StoreUserPreferences) -> UserPreferences {
    UserPreferences {
        theme: preferences.theme,
        language: preferences.language,
    }
}

/// 网关偏好 DTO → SQLite 存储模型。
fn gateway_preferences_into_store(preferences: &UserPreferences) -> StoreUserPreferences {
    StoreUserPreferences {
        theme: preferences.theme.clone(),
        language: preferences.language.clone(),
    }
}

/// SQLite 用户记录 → 网关对外用户视图；口令哈希只用于推导 `password_set`，不进入响应。
fn auth_user_from_store(user: StoreUser) -> AuthUser {
    let StoreUser {
        id,
        email,
        username,
        name,
        nickname,
        role,
        tenant_id,
        must_change_password,
        password_hash,
        ..
    } = user;
    let name = if name.trim().is_empty() {
        if !email.is_empty() {
            email.clone()
        } else {
            username.clone()
        }
    } else {
        name
    };
    let nickname = if nickname.trim().is_empty() {
        name.clone()
    } else {
        nickname
    };
    let role = if role.trim().is_empty() {
        ROLE_MEMBER.to_owned()
    } else {
        role
    };
    AuthUser {
        id,
        email,
        username,
        name,
        nickname,
        role,
        tenant_id,
        password_set: password_hash.is_some(),
        must_change_password,
    }
}

/// SQLite 会话记录 → 网关会话视图：毫秒时间戳映射为 RFC 3339 UTC（秒精度）。
fn session_record_from_store(session: StoreSession) -> SessionRecord {
    SessionRecord {
        id: session.id,
        title: session.title,
        created_at: ms_to_rfc3339(session.created_at),
        updated_at: ms_to_rfc3339(session.updated_at),
    }
}

/// SQLite 消息记录 → 网关消息视图：毫秒时间戳映射为 RFC 3339 UTC（秒精度），并按角色从
/// `messages.metadata` 投影白名单工具字段；原始 metadata 不进入返回值。
pub(crate) fn message_record_from_store(message: StoreMessage) -> MessageRecord {
    let metadata = message.metadata;
    let mut record = MessageRecord {
        id: message.id,
        session_id: message.session_id,
        seq: message.seq,
        role: message.role,
        content: message.content,
        created_at: ms_to_rfc3339(message.created_at),
        tool_calls: Vec::new(),
        tool_call_id: None,
        is_error: None,
        attachments: Vec::new(),
    };
    record.project_tool_metadata(metadata.as_deref());
    record
}

/// SQLite 内部消息记录 → Agent 历史回放视图（保留 `metadata`，不丢给对外响应）。
fn agent_message_record_from_store(message: StoreMessage) -> AgentMessageRecord {
    AgentMessageRecord {
        id: message.id,
        seq: message.seq,
        role: message.role,
        content: message.content,
        metadata: message.metadata,
    }
}

/// 与内存实现一致的标题兜底：合法标题直接使用，超长标题截断到上限。
fn session_title(raw: &str) -> String {
    match normalize_title(raw) {
        Some(title) => title,
        None => raw.trim().chars().take(SESSION_TITLE_MAX_CHARS).collect(),
    }
}

/// Unix 毫秒 → RFC 3339 UTC 字符串；负值或溢出按 epoch / 最大值安全处理。
fn ms_to_rfc3339(ms: i64) -> String {
    let seconds = u64::try_from(ms.max(0) / 1000).unwrap_or(0);
    rfc3339_utc(seconds)
}

/// token 计数转为存储列的 `i64`；超出范围按最大值饱和，不产生负数。
fn token_count_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

/// 使用 [`SqliteStore`] 的知识库 / 文档存储。
///
/// 作用域只由 `user.id` + `user.tenant_id` 构造的 [`StoreKnowledgeOwner`] 决定；
/// 存储未迁移、不可用或数据损坏都映射为 [`KnowledgeOutcome::Unavailable`]（路由 500），
/// 输入不合法映射为 [`KnowledgeOutcome::Invalid`]（路由 400），不存在的资源映射为
/// [`KnowledgeOutcome::NotFound`]（路由 404）。不存在任何“指定其他用户 / 租户”的入口。
#[derive(Clone)]
pub struct SqliteKnowledgeStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqliteKnowledgeStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteKnowledgeStore")
            .finish_non_exhaustive()
    }
}

impl SqliteKnowledgeStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

fn store_knowledge_owner(user: &AuthUser) -> StoreKnowledgeOwner {
    StoreKnowledgeOwner::new(user.id.clone(), user.tenant_id)
}

fn knowledge_result<T>(
    operation: &'static str,
    result: chiron_store::StoreResult<T>,
) -> KnowledgeOutcome<T> {
    match result {
        Ok(value) => KnowledgeOutcome::Success(value),
        Err(StoreError::InvalidInput(_)) => KnowledgeOutcome::Invalid,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite knowledge store: operation failed");
            KnowledgeOutcome::Unavailable
        }
    }
}

fn knowledge_optional<T>(
    operation: &'static str,
    result: chiron_store::StoreResult<Option<T>>,
) -> KnowledgeOutcome<T> {
    match result {
        Ok(Some(value)) => KnowledgeOutcome::Success(value),
        Ok(None) => KnowledgeOutcome::NotFound,
        Err(StoreError::InvalidInput(_)) => KnowledgeOutcome::Invalid,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite knowledge store: operation failed");
            KnowledgeOutcome::Unavailable
        }
    }
}

fn knowledge_deleted(
    operation: &'static str,
    result: chiron_store::StoreResult<bool>,
) -> KnowledgeOutcome<()> {
    match result {
        Ok(true) => KnowledgeOutcome::Success(()),
        Ok(false) => KnowledgeOutcome::NotFound,
        Err(StoreError::InvalidInput(_)) => KnowledgeOutcome::Invalid,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite knowledge store: operation failed");
            KnowledgeOutcome::Unavailable
        }
    }
}

impl KnowledgeStore for SqliteKnowledgeStore {
    fn try_list_bases(
        &self,
        user: &AuthUser,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> KnowledgeOutcome<KnowledgeBasePage> {
        knowledge_result(
            "list knowledge bases",
            self.store
                .list_knowledge_bases(&store_knowledge_owner(user), limit, offset, search),
        )
    }

    fn try_create_base(
        &self,
        user: &AuthUser,
        new: NewKnowledgeBase,
    ) -> KnowledgeOutcome<KnowledgeBase> {
        let new = chiron_store::NewKnowledgeBase {
            name: new.name,
            description: new.description,
        };
        knowledge_result(
            "create knowledge base",
            self.store
                .create_knowledge_base(&store_knowledge_owner(user), new),
        )
    }

    fn try_get_base(&self, user: &AuthUser, id: &str) -> KnowledgeOutcome<KnowledgeBase> {
        knowledge_optional(
            "get knowledge base",
            self.store
                .get_knowledge_base(&store_knowledge_owner(user), id),
        )
    }

    fn try_rename_base(
        &self,
        user: &AuthUser,
        id: &str,
        name: &str,
    ) -> KnowledgeOutcome<KnowledgeBase> {
        knowledge_optional(
            "rename knowledge base",
            self.store
                .rename_knowledge_base(&store_knowledge_owner(user), id, name),
        )
    }

    fn try_delete_base(&self, user: &AuthUser, id: &str) -> KnowledgeOutcome<()> {
        knowledge_deleted(
            "delete knowledge base",
            self.store
                .delete_knowledge_base(&store_knowledge_owner(user), id),
        )
    }

    fn try_list_documents(
        &self,
        user: &AuthUser,
        kb_id: &str,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> KnowledgeOutcome<KnowledgeDocumentPage> {
        knowledge_optional(
            "list knowledge documents",
            self.store.list_knowledge_documents(
                &store_knowledge_owner(user),
                kb_id,
                limit,
                offset,
                search,
            ),
        )
    }

    fn try_create_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        new: NewKnowledgeDocument,
    ) -> KnowledgeOutcome<KnowledgeDocument> {
        let new = StoreNewKnowledgeDocument {
            title: new.title,
            content: new.content,
            format: new.format,
            source: new.source,
            tags: new.tags,
        };
        knowledge_optional(
            "create knowledge document",
            self.store
                .create_knowledge_document(&store_knowledge_owner(user), kb_id, new),
        )
    }

    fn try_get_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        doc_id: &str,
    ) -> KnowledgeOutcome<KnowledgeDocument> {
        knowledge_optional(
            "get knowledge document",
            self.store
                .get_knowledge_document(&store_knowledge_owner(user), kb_id, doc_id),
        )
    }

    fn try_update_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        doc_id: &str,
        update: KnowledgeDocumentUpdate,
    ) -> KnowledgeOutcome<KnowledgeDocument> {
        let update = StoreKnowledgeDocumentUpdate {
            title: update.title,
            content: update.content,
            format: update.format,
            source: update.source,
            tags: update.tags,
        };
        knowledge_optional(
            "update knowledge document",
            self.store.update_knowledge_document(
                &store_knowledge_owner(user),
                kb_id,
                doc_id,
                update,
            ),
        )
    }

    fn try_delete_document(
        &self,
        user: &AuthUser,
        kb_id: &str,
        doc_id: &str,
    ) -> KnowledgeOutcome<()> {
        knowledge_deleted(
            "delete knowledge document",
            self.store
                .delete_knowledge_document(&store_knowledge_owner(user), kb_id, doc_id),
        )
    }

    fn try_search(
        &self,
        user: &AuthUser,
        query: &str,
        kb_id: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> KnowledgeOutcome<KnowledgeSearchPage> {
        knowledge_optional(
            "search knowledge documents",
            self.store.search_knowledge_documents(
                &store_knowledge_owner(user),
                query,
                kb_id,
                limit,
                offset,
            ),
        )
    }

    fn try_ingest_document(
        &self,
        user: &AuthUser,
        doc_id: &str,
        upload: Option<KnowledgeIngestContent>,
    ) -> KnowledgeOutcome<KnowledgeIngestJob> {
        knowledge_optional(
            "ingest knowledge document",
            self.store
                .ingest_knowledge_document(&store_knowledge_owner(user), doc_id, upload),
        )
    }

    fn try_latest_ingest_job(
        &self,
        user: &AuthUser,
        doc_id: &str,
    ) -> KnowledgeOutcome<KnowledgeIngestJob> {
        knowledge_optional(
            "latest knowledge ingest job",
            self.store
                .latest_knowledge_ingest_job(&store_knowledge_owner(user), doc_id),
        )
    }

    fn try_get_ingest_job(
        &self,
        user: &AuthUser,
        job_id: &str,
    ) -> KnowledgeOutcome<KnowledgeIngestJob> {
        knowledge_optional(
            "get knowledge ingest job",
            self.store
                .get_knowledge_ingest_job(&store_knowledge_owner(user), job_id),
        )
    }

    fn try_list_chunks(
        &self,
        user: &AuthUser,
        doc_id: &str,
        limit: u32,
        offset: u32,
    ) -> KnowledgeOutcome<KnowledgeChunkPage> {
        knowledge_optional(
            "list knowledge chunks",
            self.store
                .list_knowledge_chunks(&store_knowledge_owner(user), doc_id, limit, offset),
        )
    }

    fn try_search_chunks(
        &self,
        user: &AuthUser,
        query: &str,
        kb_id: Option<&str>,
        doc_id: Option<&str>,
        mode: KnowledgeSearchMode,
        limit: u32,
        offset: u32,
    ) -> KnowledgeOutcome<KnowledgeChunkSearchPage> {
        knowledge_optional(
            "search knowledge chunks",
            self.store.search_knowledge_chunks(
                &store_knowledge_owner(user),
                query,
                kb_id,
                doc_id,
                mode,
                limit,
                offset,
            ),
        )
    }
}

/// 使用 [`SqliteStore`] 的 Skills 存储适配器：只按认证用户的 `id` + `tenant_id` 读写 `skills`。
///
/// 输入非法映射为 [`SkillOutcome::Invalid`]（400），重名 / 启用超限映射为
/// [`SkillOutcome::Conflict`]（409），不存在或属于他人映射为 [`SkillOutcome::NotFound`]（404），
/// 存储不可用或数据损坏映射为 [`SkillOutcome::Unavailable`]（500）。不存在任何“指定其他用户 /
/// 租户”的入口。
#[derive(Clone)]
pub struct SqliteSkillStore {
    store: Arc<SqliteStore>,
}

impl fmt::Debug for SqliteSkillStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteSkillStore").finish_non_exhaustive()
    }
}

impl SqliteSkillStore {
    /// 用调用方打开的 SQLite 存储构造；不会迁移或另开连接。
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self { store }
    }

    /// 共享的底层 SQLite 存储。
    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }
}

fn store_skill_owner(user: &AuthUser) -> chiron_store::SkillOwner {
    chiron_store::SkillOwner::new(user.id.clone(), user.tenant_id)
}

fn skill_result<T>(
    operation: &'static str,
    result: chiron_store::StoreResult<T>,
) -> SkillOutcome<T> {
    match result {
        Ok(value) => SkillOutcome::Success(value),
        Err(StoreError::InvalidInput(_)) => SkillOutcome::Invalid,
        Err(StoreError::Conflict(_)) => SkillOutcome::Conflict,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite skill store: operation failed");
            SkillOutcome::Unavailable
        }
    }
}

fn skill_optional<T>(
    operation: &'static str,
    result: chiron_store::StoreResult<Option<T>>,
) -> SkillOutcome<T> {
    match result {
        Ok(Some(value)) => SkillOutcome::Success(value),
        Ok(None) => SkillOutcome::NotFound,
        Err(StoreError::InvalidInput(_)) => SkillOutcome::Invalid,
        Err(StoreError::Conflict(_)) => SkillOutcome::Conflict,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite skill store: operation failed");
            SkillOutcome::Unavailable
        }
    }
}

fn skill_deleted(
    operation: &'static str,
    result: chiron_store::StoreResult<bool>,
) -> SkillOutcome<()> {
    match result {
        Ok(true) => SkillOutcome::Success(()),
        Ok(false) => SkillOutcome::NotFound,
        Err(StoreError::InvalidInput(_)) => SkillOutcome::Invalid,
        Err(StoreError::Conflict(_)) => SkillOutcome::Conflict,
        Err(error) => {
            tracing::error!(%error, operation, "sqlite skill store: operation failed");
            SkillOutcome::Unavailable
        }
    }
}

impl SkillStore for SqliteSkillStore {
    fn try_list_skills(
        &self,
        user: &AuthUser,
        query: &chiron_store::SkillQuery,
    ) -> SkillOutcome<chiron_store::SkillPage> {
        skill_result(
            "list skills",
            self.store.list_skills(&store_skill_owner(user), query),
        )
    }

    fn try_create_skill(
        &self,
        user: &AuthUser,
        new: chiron_store::NewSkill,
    ) -> SkillOutcome<chiron_store::Skill> {
        skill_result(
            "create skill",
            self.store.create_skill(&store_skill_owner(user), new),
        )
    }

    fn try_get_skill(&self, user: &AuthUser, id: &str) -> SkillOutcome<chiron_store::Skill> {
        skill_optional(
            "get skill",
            self.store.get_skill(&store_skill_owner(user), id),
        )
    }

    fn try_update_skill(
        &self,
        user: &AuthUser,
        id: &str,
        update: chiron_store::SkillUpdate,
    ) -> SkillOutcome<chiron_store::Skill> {
        skill_optional(
            "update skill",
            self.store
                .update_skill(&store_skill_owner(user), id, update),
        )
    }

    fn try_set_skill_enabled(
        &self,
        user: &AuthUser,
        id: &str,
        enabled: bool,
    ) -> SkillOutcome<chiron_store::Skill> {
        skill_optional(
            "set skill enabled",
            self.store
                .set_skill_enabled(&store_skill_owner(user), id, enabled),
        )
    }

    fn try_delete_skill(&self, user: &AuthUser, id: &str) -> SkillOutcome<()> {
        skill_deleted(
            "delete skill",
            self.store.delete_skill(&store_skill_owner(user), id),
        )
    }

    fn try_skill_context_for_turn(&self, user: &AuthUser) -> SkillOutcome<Option<String>> {
        match self.store.list_enabled_skills(&store_skill_owner(user)) {
            Ok(skills) => SkillOutcome::Success(build_skill_context(&skills)),
            Err(StoreError::InvalidInput(_)) => SkillOutcome::Invalid,
            Err(error) => {
                tracing::error!(%error, operation = "load enabled skills", "sqlite skill store: operation failed");
                SkillOutcome::Unavailable
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_token_digest_tracks_revocation_and_unknown_digests() {
        let store = Arc::new(SqliteStore::open_in_memory().expect("in-memory store"));
        let auth = SqliteAuthStore::new(store);
        let user = auth
            .create_user(NewUser::with_password(
                "digest@example.test",
                "Chiron-Digest-Test-1!",
            ))
            .expect("create user");
        let token = auth.try_issue_token(&user).expect("issue token");
        let digest = token_digest(&token);
        assert!(auth.is_token_digest_active(&digest));
        assert!(!auth.is_token_digest_active(""));
        assert!(!auth.is_token_digest_active(&token));
        assert!(!auth.is_token_digest_active(&"0".repeat(64)));
        assert!(auth.revoke_token(&token));
        assert!(!auth.is_token_digest_active(&digest));
    }

    #[test]
    fn milliseconds_map_to_rfc3339_seconds() {
        assert_eq!(ms_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(ms_to_rfc3339(1_700_000_000_999), "2023-11-14T22:13:20Z");
        assert_eq!(ms_to_rfc3339(-1), "1970-01-01T00:00:00Z");
    }
}
