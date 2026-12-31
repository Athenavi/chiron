//! `SqliteStore`：会话 / 消息 / 回合 / 运行事件以及账号 / 认证令牌摘要 / 设置的 SQLite 仓储实现。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Params, Row, TransactionBehavior, params};

use crate::error::{StoreError, StoreResult};
use crate::migrations;
use crate::model::{
    AuthToken, DEFAULT_USER_ROLE, Message, NOTIFICATION_DETAIL_MAX_CHARS,
    NOTIFICATION_PAGE_MAX_LIMIT, NewAuthToken, NewEvent, NewMessage, NewSession, NewTurn, NewUser,
    NotificationDeleteSummary, NotificationKind, NotificationPage, NotificationReadState,
    NotificationReadSummary, NotificationRecord, NotificationScope, PREFERENCES_MAX_BYTES,
    PreferenceScope, PreferencesRecord, RunEvent, Session, SessionScope, Setting, Turn,
    TurnOutcome, TurnStatus, UsageDay, UsageModelBucket, UsageQuery, UsageStatusBucket,
    UsageSummary, UsageTotals, User, UserPreferences, UserUpdate,
};

const SELECT_SESSION_SQL: &str = "SELECT id, title, model, created_at, updated_at, archived,
            owner_id, tenant_id
     FROM sessions WHERE id = ?1";
const LIST_SESSIONS_SQL: &str = "SELECT id, title, model, created_at, updated_at, archived,
            owner_id, tenant_id
     FROM sessions
     WHERE (?1 OR archived = 0)
     ORDER BY updated_at DESC, id DESC
     LIMIT ?2 OFFSET ?3";
const LIST_SESSIONS_BY_CREATED_SQL: &str =
    "SELECT id, title, model, created_at, updated_at, archived, owner_id, tenant_id
     FROM sessions
     WHERE (?1 OR archived = 0)
     ORDER BY created_at DESC, rowid DESC
     LIMIT ?2 OFFSET ?3";
const COUNT_SESSIONS_SQL: &str = "SELECT COUNT(*) FROM sessions WHERE (?1 OR archived = 0)";
const SELECT_SESSION_SCOPED_SQL: &str = "SELECT id, title, model, created_at, updated_at, archived,
            owner_id, tenant_id
     FROM sessions
     WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3";
const LIST_SESSIONS_SCOPED_SQL: &str =
    "SELECT id, title, model, created_at, updated_at, archived, owner_id, tenant_id
     FROM sessions
     WHERE (?1 OR archived = 0) AND owner_id = ?2 AND tenant_id = ?3
     ORDER BY updated_at DESC, id DESC
     LIMIT ?4 OFFSET ?5";
const LIST_SESSIONS_BY_CREATED_SCOPED_SQL: &str =
    "SELECT id, title, model, created_at, updated_at, archived, owner_id, tenant_id
     FROM sessions
     WHERE (?1 OR archived = 0) AND owner_id = ?2 AND tenant_id = ?3
     ORDER BY created_at DESC, rowid DESC
     LIMIT ?4 OFFSET ?5";
const COUNT_SESSIONS_SCOPED_SQL: &str = "SELECT COUNT(*) FROM sessions
     WHERE (?1 OR archived = 0) AND owner_id = ?2 AND tenant_id = ?3";
const LIST_MESSAGES_SQL: &str = "SELECT id, session_id, seq, role, content, created_at, metadata
     FROM messages
     WHERE session_id = ?1
     ORDER BY seq ASC";
const SESSION_IN_SCOPE_SQL: &str = "SELECT 1 FROM sessions
     WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3";
const SELECT_TURN_SQL: &str = "SELECT id, session_id, status, started_at, finished_at, error,
            model, input_tokens, output_tokens
     FROM turns WHERE id = ?1";
const SELECT_TURN_SCOPED_SQL: &str =
    "SELECT t.id, t.session_id, t.status, t.started_at, t.finished_at, t.error,
            t.model, t.input_tokens, t.output_tokens
     FROM turns t
     JOIN sessions s ON s.id = t.session_id
     WHERE t.id = ?1 AND t.session_id = ?2 AND s.owner_id = ?3 AND s.tenant_id = ?4";
const TURN_IN_SESSION_SQL: &str = "SELECT 1 FROM turns WHERE id = ?1 AND session_id = ?2";
const LIST_TURNS_SQL: &str = "SELECT id, session_id, status, started_at, finished_at, error,
            model, input_tokens, output_tokens
     FROM turns
     WHERE session_id = ?1
     ORDER BY started_at ASC, rowid ASC";
/// 用量聚合的公共过滤：join 会话以同时限制 owner 与 tenant，再按 `[from, to)` 过滤
/// `started_at`。`?3` / `?4` 为 NULL 时对应边界不设限。
const USAGE_SCOPE_FILTER: &str = "
     FROM sessions s
     JOIN turns t ON t.session_id = s.id
     WHERE s.owner_id = ?1 AND s.tenant_id = ?2
       AND (?3 IS NULL OR t.started_at >= ?3)
       AND (?4 IS NULL OR t.started_at < ?4)";
/// 用量聚合的坏数据检查：任何会静默丢失/扭曲统计的值都让整次读取失败（fail-closed）。
const USAGE_INVALID_ROW_SQL: &str = "SELECT 1
     FROM sessions s
     JOIN turns t ON t.session_id = s.id
     WHERE s.owner_id = ?1 AND s.tenant_id = ?2
       AND (?3 IS NULL OR t.started_at >= ?3)
       AND (?4 IS NULL OR t.started_at < ?4)
       AND (
            typeof(t.status) <> 'text'
            OR t.status NOT IN ('running', 'completed', 'failed', 'cancelled')
            OR typeof(t.started_at) <> 'integer'
            OR typeof(t.input_tokens) NOT IN ('integer', 'null')
            OR typeof(t.output_tokens) NOT IN ('integer', 'null')
            OR (t.input_tokens IS NOT NULL AND t.input_tokens < 0)
            OR (t.output_tokens IS NOT NULL AND t.output_tokens < 0)
            OR typeof(t.model) NOT IN ('text', 'null')
            OR strftime('%Y-%m-%d', t.started_at / 1000.0, 'unixepoch') IS NULL
       )
     LIMIT 1";
const LIST_EVENTS_AFTER_SQL: &str = "SELECT id, session_id, turn_id, kind, payload, created_at
     FROM run_events
     WHERE session_id = ?1 AND id > ?2
     ORDER BY id ASC
     LIMIT ?3";
const SELECT_USER_SQL: &str = "SELECT id, email, username, name, nickname, role, tenant_id,
            must_change_password, password_hash, created_at, updated_at
     FROM users WHERE id = ?1";
const FIND_USER_BY_IDENTIFIER_SQL: &str =
    "SELECT id, email, username, name, nickname, role, tenant_id,
            must_change_password, password_hash, created_at, updated_at
     FROM users
     WHERE email = ?1 OR username = ?1
     ORDER BY CASE WHEN email = ?1 THEN 0 ELSE 1 END, created_at ASC, id ASC
     LIMIT 1";
const FIND_USER_BY_EMAIL_SQL: &str = "SELECT id, email, username, name, nickname, role, tenant_id,
            must_change_password, password_hash, created_at, updated_at
     FROM users
     WHERE email = ?1 AND email <> ''
     LIMIT 1";
const LIST_USERS_SQL: &str = "SELECT id, email, username, name, nickname, role, tenant_id,
            must_change_password, password_hash, created_at, updated_at
     FROM users
     ORDER BY created_at ASC, id ASC
     LIMIT ?1 OFFSET ?2";
const SELECT_VALID_TOKEN_SQL: &str = "SELECT token_hash, user_id, created_at, expires_at
     FROM auth_tokens
     WHERE token_hash = ?1 AND expires_at > ?2";
const SELECT_SETTING_SQL: &str =
    "SELECT \"key\", value, updated_at FROM settings WHERE \"key\" = ?1";
const LIST_SETTINGS_SQL: &str =
    "SELECT \"key\", value, updated_at FROM settings ORDER BY \"key\" ASC";
const SELECT_PREFERENCES_SQL: &str =
    "SELECT value, updated_at FROM user_preferences WHERE tenant_id = ?1 AND user_id = ?2";
const UPSERT_PREFERENCES_SQL: &str =
    "INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
     VALUES (?1, ?2, ?3, ?4)
     ON CONFLICT(tenant_id, user_id) DO UPDATE
     SET value = excluded.value, updated_at = excluded.updated_at";
/// 通知列表：只返回当前 (tenant_id, user_id) 的通知；`?3 = 1` 时只返回未读。
const LIST_NOTIFICATIONS_SQL: &str =
    "SELECT id, kind, session_id, turn_id, detail, read_at, created_at
     FROM notifications
     WHERE tenant_id = ?1 AND user_id = ?2 AND (?3 = 0 OR read_at IS NULL)
     ORDER BY created_at DESC, id DESC
     LIMIT ?4 OFFSET ?5";
const COUNT_NOTIFICATIONS_SQL: &str = "SELECT COUNT(*) FROM notifications
     WHERE tenant_id = ?1 AND user_id = ?2 AND (?3 = 0 OR read_at IS NULL)";
const COUNT_UNREAD_NOTIFICATIONS_SQL: &str = "SELECT COUNT(*) FROM notifications
     WHERE tenant_id = ?1 AND user_id = ?2 AND read_at IS NULL";
const SELECT_NOTIFICATION_SQL: &str =
    "SELECT id, kind, session_id, turn_id, detail, read_at, created_at
     FROM notifications
     WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3";
const MARK_NOTIFICATION_READ_SQL: &str = "UPDATE notifications SET read_at = ?1
     WHERE id = ?2 AND tenant_id = ?3 AND user_id = ?4 AND read_at IS NULL";
const MARK_ALL_NOTIFICATIONS_READ_SQL: &str = "UPDATE notifications SET read_at = ?1
     WHERE tenant_id = ?2 AND user_id = ?3 AND read_at IS NULL";
/// 删除单条通知：必须同时匹配 id、tenant 与 user，跨用户/租户的 id 不产生任何删除。
const DELETE_NOTIFICATION_SQL: &str = "DELETE FROM notifications
     WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3";
/// 清空当前作用域的已读通知；未读不受影响。
const DELETE_READ_NOTIFICATIONS_SQL: &str = "DELETE FROM notifications
     WHERE tenant_id = ?1 AND user_id = ?2 AND read_at IS NOT NULL";
/// 清空当前作用域的全部通知。
const DELETE_ALL_NOTIFICATIONS_SQL: &str = "DELETE FROM notifications
     WHERE tenant_id = ?1 AND user_id = ?2";
/// 当前作用域的全部通知总数（不区分已读/未读）。
const COUNT_ALL_NOTIFICATIONS_SQL: &str = "SELECT COUNT(*) FROM notifications
     WHERE tenant_id = ?1 AND user_id = ?2";
/// 回合进入终态时由 store 在**同一事务内**写入系统通知：属主与租户从 `sessions` 读取，
/// 不接受调用方指定接收者；同一 `(tenant_id, user_id, dedupe_key)` 只写一次。
/// 迁移前没有归属（owner/tenant 为 NULL）的旧会话无法确定接收者，不产生通知。
const INSERT_TURN_NOTIFICATION_SQL: &str = "INSERT INTO notifications
        (id, tenant_id, user_id, kind, session_id, turn_id, detail, dedupe_key, read_at,
         created_at)
     SELECT ?1, s.tenant_id, s.owner_id, ?2, t.session_id, t.id, ?3, ?4, NULL, ?5
     FROM turns t JOIN sessions s ON s.id = t.session_id
     WHERE t.id = ?6
       AND s.owner_id IS NOT NULL AND trim(s.owner_id) <> ''
       AND s.tenant_id IS NOT NULL AND s.tenant_id > 0
     ON CONFLICT(tenant_id, user_id, dedupe_key) DO NOTHING";
/// 启动恢复时需要通知的遗留 running 回合（仅限归属明确的会话）。
const RUNNING_TURN_IDS_WITH_OWNER_SQL: &str =
    "SELECT t.id FROM turns t JOIN sessions s ON s.id = t.session_id
     WHERE t.status = ?1
       AND s.owner_id IS NOT NULL AND trim(s.owner_id) <> ''
       AND s.tenant_id IS NOT NULL AND s.tenant_id > 0
     ORDER BY t.started_at ASC, t.rowid ASC";

/// SQLite 本地存储（桌面端默认后端）。
///
/// 内部用 `Mutex<Connection>` 串行化访问，因此 `SqliteStore` 可跨线程共享（`Send + Sync`）。
/// 所有方法都在需要时自行加锁，锁不会跨越方法边界返回给调用方。
///
/// 打开时已经自动执行迁移，因此 [`SqliteStore::migrate`] 只是显式幂等入口。
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteStore").finish_non_exhaustive()
    }
}

impl SqliteStore {
    /// 打开（必要时创建）文件数据库，启用 WAL 并执行迁移。
    ///
    /// 数据库所在目录不存在时会先创建。
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        Self::from_connection(conn, true)
    }

    /// 打开内存数据库并执行迁移（测试与小体量临时缓存用）。
    ///
    /// 内存库不支持 WAL，会自动跳过相关设置。
    pub fn open_in_memory() -> StoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::from_connection(conn, false)
    }

    /// 幂等执行迁移，返回数据库当前 schema 版本。
    pub fn migrate(&self) -> StoreResult<u32> {
        let mut conn = self.lock()?;
        migrations::apply(&mut conn)
    }

    /// 读取数据库当前 schema 版本。
    pub fn schema_version(&self) -> StoreResult<u32> {
        let conn = self.lock()?;
        migrations::current_version(&conn)
    }

    fn from_connection(mut conn: Connection, file_backed: bool) -> StoreResult<Self> {
        configure_connection(&conn, file_backed)?;
        migrations::apply(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn lock(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::LockPoisoned)
    }

    // ---------------------------------------------------------------- sessions

    /// 创建包含明确归属的会话；`new.id` 为 `None` 时自动生成 id。
    ///
    /// `new.scope` 的属主为空白或租户非正时返回 [`StoreError::InvalidInput`]；
    /// 数据库触发器也会拒绝无归属的新会话。
    pub fn create_session(&self, new: NewSession) -> StoreResult<Session> {
        validate_scope(&new.scope)?;
        let id = match new.id {
            Some(id) => id,
            None => new_id(),
        };
        if id.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "session id must not be blank".to_owned(),
            ));
        }
        let now = now_ms();
        let session = Session {
            id,
            title: new.title,
            model: new.model,
            created_at: now,
            updated_at: now,
            archived: false,
            owner_id: Some(new.scope.owner_id().to_owned()),
            tenant_id: Some(new.scope.tenant_id()),
        };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sessions
                (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session.id,
                session.title,
                session.model,
                session.created_at,
                session.updated_at,
                session.archived,
                session.owner_id,
                session.tenant_id,
            ],
        )?;
        Ok(session)
    }

    /// 按 id 读取会话（未作用域，兼容旧调用方）；不存在时返回 `None`。
    ///
    /// 未作用域读取会跨用户/租户并包含迁移前的无归属旧会话，**不能**用作鉴权边界；
    /// 新代码使用 [`SqliteStore::get_session_scoped`]。
    #[deprecated(note = "unscoped read crosses owner/tenant boundaries; use get_session_scoped")]
    pub fn get_session(&self, id: &str) -> StoreResult<Option<Session>> {
        let conn = self.lock()?;
        query_one(&conn, SELECT_SESSION_SQL, params![id], session_from_row)
    }

    /// 按归属范围读取会话；不存在或不属于该范围时返回 `None`。
    pub fn get_session_scoped(
        &self,
        scope: &SessionScope,
        id: &str,
    ) -> StoreResult<Option<Session>> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        query_one(
            &conn,
            SELECT_SESSION_SCOPED_SQL,
            params![id, scope.owner_id(), scope.tenant_id()],
            session_from_row,
        )
    }

    /// 列出全部会话（未作用域，兼容旧调用方），按 `updated_at` 降序（同毫秒再按 id 降序）。
    ///
    /// `include_archived` 为 `false` 时只返回未归档会话；`limit` 传 `-1` 表示不限条数，
    /// `offset` 必须非负。
    #[deprecated(note = "unscoped list crosses owner/tenant boundaries; use list_sessions_scoped")]
    pub fn list_sessions(
        &self,
        include_archived: bool,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Session>> {
        if limit < -1 {
            return Err(StoreError::InvalidInput(format!(
                "limit must be >= -1, got {limit}"
            )));
        }
        if offset < 0 {
            return Err(StoreError::InvalidInput(format!(
                "offset must be >= 0, got {offset}"
            )));
        }
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_SESSIONS_SQL,
            params![include_archived, limit, offset],
            session_from_row,
        )
    }

    /// 按归属范围列出会话，按 `updated_at` 降序（同毫秒再按 id 降序）。
    ///
    /// 分页参数与 [`SqliteStore::list_sessions`] 相同。
    pub fn list_sessions_scoped(
        &self,
        scope: &SessionScope,
        include_archived: bool,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Session>> {
        validate_scope(scope)?;
        validate_pagination(limit, offset)?;
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_SESSIONS_SCOPED_SQL,
            params![
                include_archived,
                scope.owner_id(),
                scope.tenant_id(),
                limit,
                offset
            ],
            session_from_row,
        )
    }

    /// 按创建时间倒序分页列出全部会话（未作用域，兼容旧调用方）。
    ///
    /// 参数与 [`SqliteStore::list_sessions`] 相同：`limit` 传 `-1` 表示不限条数，`offset` 非负。
    #[deprecated(
        note = "unscoped list crosses owner/tenant boundaries; use list_sessions_by_created_scoped"
    )]
    pub fn list_sessions_by_created(
        &self,
        include_archived: bool,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Session>> {
        if limit < -1 {
            return Err(StoreError::InvalidInput(format!(
                "limit must be >= -1, got {limit}"
            )));
        }
        if offset < 0 {
            return Err(StoreError::InvalidInput(format!(
                "offset must be >= 0, got {offset}"
            )));
        }
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_SESSIONS_BY_CREATED_SQL,
            params![include_archived, limit, offset],
            session_from_row,
        )
    }

    /// 按归属范围、按创建时间倒序分页列出会话（同毫秒按插入顺序倒序），供网关会话列表使用。
    pub fn list_sessions_by_created_scoped(
        &self,
        scope: &SessionScope,
        include_archived: bool,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Session>> {
        validate_scope(scope)?;
        validate_pagination(limit, offset)?;
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_SESSIONS_BY_CREATED_SCOPED_SQL,
            params![
                include_archived,
                scope.owner_id(),
                scope.tenant_id(),
                limit,
                offset
            ],
            session_from_row,
        )
    }

    /// 统计全部会话总数（未作用域，兼容旧调用方）；`include_archived` 为 `false` 时只统计未归档会话。
    #[deprecated(
        note = "unscoped count crosses owner/tenant boundaries; use count_sessions_scoped"
    )]
    pub fn count_sessions(&self, include_archived: bool) -> StoreResult<usize> {
        let conn = self.lock()?;
        let count: i64 = conn.query_row(COUNT_SESSIONS_SQL, params![include_archived], |row| {
            row.get(0)
        })?;
        usize::try_from(count)
            .map_err(|_| StoreError::InvalidInput(format!("invalid session count: {count}")))
    }

    /// 按归属范围统计会话总数；`include_archived` 为 `false` 时只统计未归档会话。
    pub fn count_sessions_scoped(
        &self,
        scope: &SessionScope,
        include_archived: bool,
    ) -> StoreResult<usize> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        let count: i64 = conn.query_row(
            COUNT_SESSIONS_SCOPED_SQL,
            params![include_archived, scope.owner_id(), scope.tenant_id()],
            |row| row.get(0),
        )?;
        usize::try_from(count)
            .map_err(|_| StoreError::InvalidInput(format!("invalid session count: {count}")))
    }

    /// 修改会话标题并刷新 `updated_at`（未作用域，兼容旧调用方）；返回更新后的会话。
    #[deprecated(
        note = "unscoped update crosses owner/tenant boundaries; use rename_session_scoped"
    )]
    pub fn rename_session(&self, id: &str, title: &str) -> StoreResult<Session> {
        let now = now_ms();
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, title, now],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("session", id));
        }
        query_one(&conn, SELECT_SESSION_SQL, params![id], session_from_row)?
            .ok_or_else(|| StoreError::not_found("session", id))
    }

    /// 按归属范围修改会话标题并刷新 `updated_at`；不在该范围内按不存在处理。
    pub fn rename_session_scoped(
        &self,
        scope: &SessionScope,
        id: &str,
        title: &str,
    ) -> StoreResult<Session> {
        validate_scope(scope)?;
        let now = now_ms();
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE sessions SET title = ?2, updated_at = ?3
             WHERE id = ?1 AND owner_id = ?4 AND tenant_id = ?5",
            params![id, title, now, scope.owner_id(), scope.tenant_id()],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("session", id));
        }
        query_one(
            &conn,
            SELECT_SESSION_SCOPED_SQL,
            params![id, scope.owner_id(), scope.tenant_id()],
            session_from_row,
        )?
        .ok_or_else(|| StoreError::not_found("session", id))
    }

    /// 刷新会话的 `updated_at`（未作用域，兼容旧调用方），返回新的时间戳（Unix 毫秒）。
    #[deprecated(
        note = "unscoped update crosses owner/tenant boundaries; use touch_session_scoped"
    )]
    pub fn touch_session(&self, id: &str) -> StoreResult<i64> {
        let now = now_ms();
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("session", id));
        }
        Ok(now)
    }

    /// 按归属范围刷新会话的 `updated_at`，返回新的时间戳（Unix 毫秒）；不在该范围内按不存在处理。
    pub fn touch_session_scoped(&self, scope: &SessionScope, id: &str) -> StoreResult<i64> {
        validate_scope(scope)?;
        let now = now_ms();
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE sessions SET updated_at = ?2
             WHERE id = ?1 AND owner_id = ?3 AND tenant_id = ?4",
            params![id, now, scope.owner_id(), scope.tenant_id()],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("session", id));
        }
        Ok(now)
    }

    /// 归档（`archived = true`）或取消归档会话并刷新 `updated_at`（未作用域，兼容旧调用方）。
    #[deprecated(
        note = "unscoped update crosses owner/tenant boundaries; use archive_session_scoped"
    )]
    pub fn archive_session(&self, id: &str, archived: bool) -> StoreResult<Session> {
        let now = now_ms();
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE sessions SET archived = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, archived, now],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("session", id));
        }
        query_one(&conn, SELECT_SESSION_SQL, params![id], session_from_row)?
            .ok_or_else(|| StoreError::not_found("session", id))
    }

    /// 按归属范围归档（`archived = true`）或取消归档会话并刷新 `updated_at`。
    pub fn archive_session_scoped(
        &self,
        scope: &SessionScope,
        id: &str,
        archived: bool,
    ) -> StoreResult<Session> {
        validate_scope(scope)?;
        let now = now_ms();
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE sessions SET archived = ?2, updated_at = ?3
             WHERE id = ?1 AND owner_id = ?4 AND tenant_id = ?5",
            params![id, archived, now, scope.owner_id(), scope.tenant_id()],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("session", id));
        }
        query_one(
            &conn,
            SELECT_SESSION_SCOPED_SQL,
            params![id, scope.owner_id(), scope.tenant_id()],
            session_from_row,
        )?
        .ok_or_else(|| StoreError::not_found("session", id))
    }

    /// 删除会话（未作用域，兼容旧调用方）；消息、回合与运行事件由外键 `ON DELETE CASCADE` 一并删除。
    ///
    /// 返回 `true` 表示确实删除了一个会话。
    #[deprecated(
        note = "unscoped delete crosses owner/tenant boundaries; use delete_session_scoped"
    )]
    pub fn delete_session(&self, id: &str) -> StoreResult<bool> {
        let conn = self.lock()?;
        let changed = conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    /// 按归属范围删除会话；消息、回合与运行事件由外键 `ON DELETE CASCADE` 一并删除。
    ///
    /// 返回 `true` 表示该范围内确实删除了一个会话；不存在或不属于该范围返回 `false`。
    pub fn delete_session_scoped(&self, scope: &SessionScope, id: &str) -> StoreResult<bool> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM sessions WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
            params![id, scope.owner_id(), scope.tenant_id()],
        )?;
        Ok(changed > 0)
    }

    // ---------------------------------------------------------------- messages

    /// 追加一条消息：事务内分配会话内递增 `seq`，并刷新 `session.updated_at`。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::append_message_for`]。
    #[deprecated(
        note = "unscoped message write does not check owner/tenant; use append_message_for"
    )]
    pub fn append_message(&self, session_id: &str, new: NewMessage) -> StoreResult<Message> {
        if new.role.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "message role must not be blank".to_owned(),
            ));
        }
        let id = match new.id {
            Some(id) => id,
            None => new_id(),
        };
        let now = now_ms();
        let mut conn = self.lock()?;
        // IMMEDIATE：进入事务即取写锁，保证 seq 分配与插入在同一临界区内完成。
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let touched = tx.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session_id, now],
        )?;
        if touched == 0 {
            return Err(StoreError::not_found("session", session_id));
        }
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                session_id,
                seq,
                new.role,
                new.content,
                now,
                new.metadata
            ],
        )?;
        tx.commit()?;
        Ok(Message {
            id,
            session_id: session_id.to_owned(),
            seq,
            role: new.role,
            content: new.content,
            created_at: now,
            metadata: new.metadata,
        })
    }

    /// 按归属范围向会话追加消息：事务内分配会话内递增 `seq`，并刷新 `session.updated_at`。
    ///
    /// `scope` 非法时返回 [`StoreError::InvalidInput`]；会话不存在、无归属（迁移前旧会话）或
    /// 不属于该范围时返回 [`StoreError::NotFound`]。校验与写入在同一事务内完成，失败会回滚，
    /// 不留下消息或 `updated_at` 变更。
    pub fn append_message_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        new: NewMessage,
    ) -> StoreResult<Message> {
        validate_scope(scope)?;
        if new.role.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "message role must not be blank".to_owned(),
            ));
        }
        let id = match new.id {
            Some(id) => id,
            None => new_id(),
        };
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let touched = tx.execute(
            "UPDATE sessions SET updated_at = ?2
             WHERE id = ?1 AND owner_id = ?3 AND tenant_id = ?4",
            params![session_id, now, scope.owner_id(), scope.tenant_id()],
        )?;
        if touched == 0 {
            return Err(StoreError::not_found("session", session_id));
        }
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE session_id = ?1",
            params![session_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                session_id,
                seq,
                new.role,
                new.content,
                now,
                new.metadata
            ],
        )?;
        tx.commit()?;
        Ok(Message {
            id,
            session_id: session_id.to_owned(),
            seq,
            role: new.role,
            content: new.content,
            created_at: now,
            metadata: new.metadata,
        })
    }

    /// 列出会话的消息，按 `seq` 升序。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::list_messages_for`]。
    #[deprecated(note = "unscoped message read does not check owner/tenant; use list_messages_for")]
    pub fn list_messages(&self, session_id: &str) -> StoreResult<Vec<Message>> {
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_MESSAGES_SQL,
            params![session_id],
            message_from_row,
        )
    }

    /// 按归属范围列出会话消息，按 `seq` 升序。
    ///
    /// 会话不存在、无归属或不属于该范围时返回 [`StoreError::NotFound`]，而不是空列表；
    /// 范围内的空会话返回空列表。
    pub fn list_messages_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
    ) -> StoreResult<Vec<Message>> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        query_all(
            &conn,
            LIST_MESSAGES_SQL,
            params![session_id],
            message_from_row,
        )
    }

    /// 删除会话的全部消息，返回删除条数（会话本身保留）。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::delete_messages_for`]。
    #[deprecated(
        note = "unscoped message delete does not check owner/tenant; use delete_messages_for"
    )]
    pub fn delete_messages(&self, session_id: &str) -> StoreResult<usize> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(changed)
    }

    /// 按归属范围删除会话的全部消息，返回删除条数（会话本身保留）。
    ///
    /// 会话不存在、无归属或不属于该范围时返回 [`StoreError::NotFound`]。
    pub fn delete_messages_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
    ) -> StoreResult<usize> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        let changed = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(changed)
    }

    // ------------------------------------------------------------------- turns

    /// 新建回合：状态为 `running`，`finished_at` 为空，并刷新 `session.updated_at`。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::create_turn_for`]。
    #[deprecated(note = "unscoped turn write does not check owner/tenant; use create_turn_for")]
    pub fn create_turn(&self, session_id: &str, new: NewTurn) -> StoreResult<Turn> {
        let id = match new.id {
            Some(id) => id,
            None => new_id(),
        };
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let touched = tx.execute(
            "UPDATE sessions SET updated_at = ?2 WHERE id = ?1",
            params![session_id, now],
        )?;
        if touched == 0 {
            return Err(StoreError::not_found("session", session_id));
        }
        tx.execute(
            "INSERT INTO turns
                (id, session_id, status, started_at, finished_at, error, model, input_tokens,
                 output_tokens)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, NULL, NULL)",
            params![id, session_id, TurnStatus::Running.as_str(), now, new.model],
        )?;
        tx.commit()?;
        Ok(Turn {
            id,
            session_id: session_id.to_owned(),
            status: TurnStatus::Running,
            started_at: now,
            finished_at: None,
            error: None,
            model: new.model,
            input_tokens: None,
            output_tokens: None,
        })
    }

    /// 按归属范围新建回合：状态为 `running`，`finished_at` 为空，并刷新 `session.updated_at`。
    ///
    /// 会话不存在、无归属或不属于该范围时返回 [`StoreError::NotFound`]；校验与写入在同一
    /// 事务内完成，失败不留下回合或 `updated_at` 变更。
    pub fn create_turn_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        new: NewTurn,
    ) -> StoreResult<Turn> {
        validate_scope(scope)?;
        let id = match new.id {
            Some(id) => id,
            None => new_id(),
        };
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let touched = tx.execute(
            "UPDATE sessions SET updated_at = ?2
             WHERE id = ?1 AND owner_id = ?3 AND tenant_id = ?4",
            params![session_id, now, scope.owner_id(), scope.tenant_id()],
        )?;
        if touched == 0 {
            return Err(StoreError::not_found("session", session_id));
        }
        tx.execute(
            "INSERT INTO turns
                (id, session_id, status, started_at, finished_at, error, model, input_tokens,
                 output_tokens)
             VALUES (?1, ?2, ?3, ?4, NULL, NULL, ?5, NULL, NULL)",
            params![id, session_id, TurnStatus::Running.as_str(), now, new.model],
        )?;
        tx.commit()?;
        Ok(Turn {
            id,
            session_id: session_id.to_owned(),
            status: TurnStatus::Running,
            started_at: now,
            finished_at: None,
            error: None,
            model: new.model,
            input_tokens: None,
            output_tokens: None,
        })
    }

    /// 结束回合：写入终态、结束时间、错误信息与 token 用量，返回更新后的回合。
    ///
    /// `outcome.status` 必须是终态，否则返回 [`StoreError::InvalidInput`]。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::finish_turn_for`]。
    #[deprecated(note = "unscoped turn write does not check owner/tenant; use finish_turn_for")]
    pub fn finish_turn(&self, turn_id: &str, outcome: TurnOutcome) -> StoreResult<Turn> {
        if !outcome.status.is_terminal() {
            return Err(StoreError::InvalidInput(
                "finish_turn requires a terminal status".to_owned(),
            ));
        }
        let now = now_ms();
        let failed_detail = (outcome.status == TurnStatus::Failed).then(|| outcome.error.clone());
        let conn = self.lock()?;
        let changed = conn.execute(
            "UPDATE turns
             SET status = ?2, finished_at = ?3, error = ?4, input_tokens = ?5, output_tokens = ?6
             WHERE id = ?1",
            params![
                turn_id,
                outcome.status.as_str(),
                now,
                outcome.error,
                outcome.input_tokens,
                outcome.output_tokens,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("turn", turn_id));
        }
        // 失败终态与通知在同一连接上写入；通知写入失败时本次调用失败，调用方可安全重试
        // （幂等键保证重试不会产生第二条）。非失败终态不产生通知。
        if let Some(detail) = failed_detail {
            notify_turn_terminal(
                &conn,
                turn_id,
                NotificationKind::TurnFailed,
                detail.as_deref(),
                now,
            )?;
        }
        query_one(&conn, SELECT_TURN_SQL, params![turn_id], turn_from_row)?
            .ok_or_else(|| StoreError::not_found("turn", turn_id))
    }

    /// 按归属范围结束指定会话中的回合：写入终态、结束时间、错误信息与 token 用量，返回更新后
    /// 的回合。
    ///
    /// 会话必须存在且属于 `scope`，回合必须属于该会话；否则返回 [`StoreError::NotFound`]
    /// （不泄漏存在性）。`outcome.status` 非终态返回 [`StoreError::InvalidInput`]。校验与写入
    /// 在同一事务内完成，失败不修改回合。
    pub fn finish_turn_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        turn_id: &str,
        outcome: TurnOutcome,
    ) -> StoreResult<Turn> {
        validate_scope(scope)?;
        if !outcome.status.is_terminal() {
            return Err(StoreError::InvalidInput(
                "finish_turn_for requires a terminal status".to_owned(),
            ));
        }
        let now = now_ms();
        let failed_detail = (outcome.status == TurnStatus::Failed).then(|| outcome.error.clone());
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_session_in_scope(&tx, scope, session_id)?;
        let changed = tx.execute(
            "UPDATE turns
             SET status = ?2, finished_at = ?3, error = ?4, input_tokens = ?5, output_tokens = ?6
             WHERE id = ?1 AND session_id = ?7",
            params![
                turn_id,
                outcome.status.as_str(),
                now,
                outcome.error,
                outcome.input_tokens,
                outcome.output_tokens,
                session_id,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::not_found("turn", turn_id));
        }
        let turn = query_one(
            &tx,
            SELECT_TURN_SCOPED_SQL,
            params![turn_id, session_id, scope.owner_id(), scope.tenant_id()],
            turn_from_row,
        )?
        .ok_or_else(|| StoreError::not_found("turn", turn_id))?;
        // 失败终态与系统通知同一事务提交：通知写入失败会回滚终态，不会出现“回合 failed 但
        // owner 没有收到通知”的半完成状态；幂等键保证重试与历史重复调用只留一条。
        if let Some(detail) = failed_detail {
            notify_turn_terminal(
                &tx,
                turn_id,
                NotificationKind::TurnFailed,
                detail.as_deref(),
                now,
            )?;
        }
        tx.commit()?;
        Ok(turn)
    }

    /// 按 id 读取回合；不存在时返回 `None`。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::get_turn_for`]。
    #[deprecated(note = "unscoped turn read does not check owner/tenant; use get_turn_for")]
    pub fn get_turn(&self, id: &str) -> StoreResult<Option<Turn>> {
        let conn = self.lock()?;
        query_one(&conn, SELECT_TURN_SQL, params![id], turn_from_row)
    }

    /// 按归属范围读取指定会话中的回合。
    ///
    /// 会话不存在、无归属或不属于该范围，或回合不存在、不属于该会话时，一律返回
    /// [`StoreError::NotFound`]（不泄漏存在性）。
    pub fn get_turn_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        turn_id: &str,
    ) -> StoreResult<Turn> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        query_one(
            &conn,
            SELECT_TURN_SCOPED_SQL,
            params![turn_id, session_id, scope.owner_id(), scope.tenant_id()],
            turn_from_row,
        )?
        .ok_or_else(|| StoreError::not_found("turn", turn_id))
    }

    /// 列出会话的回合，按开始时间升序（同毫秒按插入顺序）。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::list_turns_for`]。
    #[deprecated(note = "unscoped turn list does not check owner/tenant; use list_turns_for")]
    pub fn list_turns(&self, session_id: &str) -> StoreResult<Vec<Turn>> {
        let conn = self.lock()?;
        query_all(&conn, LIST_TURNS_SQL, params![session_id], turn_from_row)
    }

    /// 按归属范围列出会话的回合，按开始时间升序（同毫秒按插入顺序）。
    ///
    /// 会话不存在、无归属或不属于该范围时返回 [`StoreError::NotFound`]，而不是空列表。
    pub fn list_turns_for(&self, scope: &SessionScope, session_id: &str) -> StoreResult<Vec<Turn>> {
        validate_scope(scope)?;
        let conn = self.lock()?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        query_all(&conn, LIST_TURNS_SQL, params![session_id], turn_from_row)
    }

    /// 按归属范围聚合 token 用量，供 Home / Billing / Admin 共用。
    ///
    /// 只读：从 `sessions` join `turns`，同时按 `owner_id` 与 `tenant_id` 过滤（无归属的旧会话
    /// 与其它用户/租户的数据永远不参与），再以 `turns.started_at` 应用半开区间
    /// `[query.from, query.to)`。未设置的边界不设限；`from == to` 返回空区间。
    ///
    /// 所有状态（`running` / `completed` / `failed` / `cancelled`）的回合都计入，已归档会话
    /// 中的回合同样计入（它们仍是保留的数据）；已删除会话的回合随级联删除一起消失。
    /// token 只累加数据库中非空的真实值：任一 token 为 `NULL` 的回合计入 `turns` 与
    /// `turns_missing_tokens`，不会被估算补齐。没有数据时返回全 0 与空数组。
    ///
    /// 日期桶使用 UTC 的 `YYYY-MM-DD`（由 `started_at` 的 Unix 毫秒换算）。
    ///
    /// fail-closed：归属范围非法、范围边界非法（负值或 `from > to`），或区间内存在不支持/损坏
    /// 的值（未知状态、非整数或负数 token、不可表示的日期等）时返回
    /// [`StoreError::InvalidInput`]，不会静默丢弃该行或返回部分合计。数据库不可用/聚合溢出则
    /// 返回对应的 [`StoreError`]；调用方不得把错误当作 0。
    pub fn usage_summary_for(
        &self,
        scope: &SessionScope,
        query: &UsageQuery,
    ) -> StoreResult<UsageSummary> {
        validate_scope(scope)?;
        validate_usage_query(query)?;
        let mut conn = self.lock()?;
        // 所有聚合共用一个读事务，保证 total / 日桶 / 状态桶 / 模型桶来自同一个快照。
        let tx = conn.transaction()?;
        let invalid: Option<i64> = query_one(
            &tx,
            USAGE_INVALID_ROW_SQL,
            params![scope.owner_id(), scope.tenant_id(), query.from, query.to],
            |row| row.get(0),
        )?;
        if invalid.is_some() {
            return Err(StoreError::InvalidInput(
                "turns contain invalid usage data".to_owned(),
            ));
        }

        let totals_sql = format!(
            "SELECT COUNT(*),
                    COALESCE(SUM(t.input_tokens), 0),
                    COALESCE(SUM(t.output_tokens), 0),
                    COALESCE(SUM(CASE WHEN t.input_tokens IS NULL OR t.output_tokens IS NULL
                                      THEN 1 ELSE 0 END), 0)
             {USAGE_SCOPE_FILTER}"
        );
        let totals: (i64, i64, i64, i64) = tx.query_row(
            &totals_sql,
            params![scope.owner_id(), scope.tenant_id(), query.from, query.to],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        let total = usage_totals(totals.0, totals.1, totals.2, totals.3)?;

        let days_sql = format!(
            "SELECT strftime('%Y-%m-%d', t.started_at / 1000.0, 'unixepoch'),
                    COUNT(*),
                    COALESCE(SUM(t.input_tokens), 0),
                    COALESCE(SUM(t.output_tokens), 0),
                    COALESCE(SUM(CASE WHEN t.input_tokens IS NULL OR t.output_tokens IS NULL
                                      THEN 1 ELSE 0 END), 0)
             {USAGE_SCOPE_FILTER}
             GROUP BY 1
             ORDER BY 1 ASC"
        );
        let day_rows: Vec<(String, i64, i64, i64, i64)> = query_all(
            &tx,
            &days_sql,
            params![scope.owner_id(), scope.tenant_id(), query.from, query.to],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let days = day_rows
            .into_iter()
            .map(|(date, turns, input, output, missing)| {
                Ok(UsageDay {
                    date,
                    turns: usage_count(turns)?,
                    input_tokens: usage_count(input)?,
                    output_tokens: usage_count(output)?,
                    turns_missing_tokens: usage_count(missing)?,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;

        let status_sql = format!(
            "SELECT t.status,
                    COUNT(*),
                    COALESCE(SUM(t.input_tokens), 0),
                    COALESCE(SUM(t.output_tokens), 0),
                    COALESCE(SUM(CASE WHEN t.input_tokens IS NULL OR t.output_tokens IS NULL
                                      THEN 1 ELSE 0 END), 0)
             {USAGE_SCOPE_FILTER}
             GROUP BY t.status
             ORDER BY t.status ASC"
        );
        let status_rows: Vec<(String, i64, i64, i64, i64)> = query_all(
            &tx,
            &status_sql,
            params![scope.owner_id(), scope.tenant_id(), query.from, query.to],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let by_status = status_rows
            .into_iter()
            .map(|(status, turns, input, output, missing)| {
                Ok(UsageStatusBucket {
                    status,
                    turns: usage_count(turns)?,
                    input_tokens: usage_count(input)?,
                    output_tokens: usage_count(output)?,
                    turns_missing_tokens: usage_count(missing)?,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;

        let model_sql = format!(
            "SELECT t.model,
                    COUNT(*),
                    COALESCE(SUM(t.input_tokens), 0),
                    COALESCE(SUM(t.output_tokens), 0),
                    COALESCE(SUM(CASE WHEN t.input_tokens IS NULL OR t.output_tokens IS NULL
                                      THEN 1 ELSE 0 END), 0)
             {USAGE_SCOPE_FILTER}
             GROUP BY t.model
             ORDER BY (t.model IS NULL) ASC, t.model ASC"
        );
        let model_rows: Vec<(Option<String>, i64, i64, i64, i64)> = query_all(
            &tx,
            &model_sql,
            params![scope.owner_id(), scope.tenant_id(), query.from, query.to],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
        let by_model = model_rows
            .into_iter()
            .map(|(model, turns, input, output, missing)| {
                Ok(UsageModelBucket {
                    model,
                    turns: usage_count(turns)?,
                    input_tokens: usage_count(input)?,
                    output_tokens: usage_count(output)?,
                    turns_missing_tokens: usage_count(missing)?,
                })
            })
            .collect::<StoreResult<Vec<_>>>()?;

        tx.commit()?;
        Ok(UsageSummary {
            from: query.from,
            to: query.to,
            total,
            days,
            by_status,
            by_model,
        })
    }

    /// 启动恢复用的维护 API：在单个事务内把所有遗留的 `running` 回合标记为 `failed`。
    ///
    /// 受影响的回合写入 `status = 'failed'`、`finished_at = 当前时间` 与 `error = reason`，
    /// 其余列（`session_id`、`model`、token 用量等）保持不变，因此会话与属主关联不受影响。
    /// 本方法按设计全局生效（不是作用域 API）：在同一事务内把遗留的 `waiting_approval` /
    /// `running` 审批记录一并置为 `expired`（含恢复原因），不重放、不恢复任何工具调用；不触碰
    /// 会话、消息或运行事件，普通查询的作用域约束也保持不变。已处于 `completed` / `failed` /
    /// `cancelled` 的回合与已处于终态的审批记录不受影响；重复调用幂等，第二次及以后返回 `0`。
    ///
    /// [`SqliteStore::open`] 与迁移不会自动调用本方法；调用方应在进程启动、尚无本进程回合
    /// 运行时显式调用（网关在 `chiron-gateway` 的 `AppState::with_sqlite_store` 中调用）。
    pub fn recover_running_turns(&self, reason: &str) -> StoreResult<usize> {
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let running_turn_ids: Vec<String> = query_all(
            &tx,
            RUNNING_TURN_IDS_WITH_OWNER_SQL,
            params![TurnStatus::Running.as_str()],
            |row| row.get(0),
        )?;
        let changed = tx.execute(
            "UPDATE turns
             SET status = ?1, finished_at = ?2, error = ?3
             WHERE status = ?4",
            params![
                TurnStatus::Failed.as_str(),
                now,
                reason,
                TurnStatus::Running.as_str()
            ],
        )?;
        // 每个被恢复的回合给其会话属主写一条幂等“回合被中断”通知（与状态更新同一事务）。
        for turn_id in &running_turn_ids {
            notify_turn_terminal(
                &tx,
                turn_id,
                NotificationKind::TurnInterrupted,
                Some(reason),
                now,
            )?;
        }
        // 遗留审批（等待中或已批准执行中）同样不可恢复：一律 expired，绝不自动重放工具。
        crate::approval_recovery::recover_interrupted_approvals_in(&tx, now, reason)?;
        tx.commit()?;
        Ok(changed)
    }

    // -------------------------------------------------------------- run events

    /// 追加一条运行事件，返回带自增 id 的事件。负载序列化为 JSON 文本落库。
    ///
    /// 未作用域 API，兼容旧调用方，不校验会话归属或回合与会话的从属关系；新代码使用
    /// [`SqliteStore::append_event_for`]。
    #[deprecated(note = "unscoped event write does not check owner/tenant; use append_event_for")]
    pub fn append_event(&self, new: NewEvent) -> StoreResult<RunEvent> {
        if new.kind.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "event kind must not be blank".to_owned(),
            ));
        }
        let payload = serde_json::to_string(&new.payload)?;
        let now = now_ms();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![new.session_id, new.turn_id, new.kind, payload, now],
        )?;
        let id = conn.last_insert_rowid();
        Ok(RunEvent {
            id,
            session_id: new.session_id,
            turn_id: new.turn_id,
            kind: new.kind,
            payload,
            created_at: now,
        })
    }

    /// 按归属范围追加一条运行事件，返回带自增 id 的事件。负载序列化为 JSON 文本落库。
    ///
    /// `new.session_id` 必须属于 `scope`；若带 `turn_id`，该回合必须存在且属于同一会话。
    /// 任一校验失败返回 [`StoreError::NotFound`] 且不写入（校验与插入在同一事务内完成）；
    /// `new.kind` 为空白返回 [`StoreError::InvalidInput`]。
    pub fn append_event_for(&self, scope: &SessionScope, new: NewEvent) -> StoreResult<RunEvent> {
        validate_scope(scope)?;
        if new.kind.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "event kind must not be blank".to_owned(),
            ));
        }
        let payload = serde_json::to_string(&new.payload)?;
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_session_in_scope(&tx, scope, &new.session_id)?;
        if let Some(turn_id) = new.turn_id.as_deref() {
            ensure_turn_in_session(&tx, &new.session_id, turn_id)?;
        }
        tx.execute(
            "INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![new.session_id, new.turn_id, new.kind, payload, now],
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(RunEvent {
            id,
            session_id: new.session_id,
            turn_id: new.turn_id,
            kind: new.kind,
            payload,
            created_at: now,
        })
    }

    /// 按游标读取会话的运行事件：返回 `id > after_id` 的事件，按 `id` 升序。
    ///
    /// `limit` 传 `-1` 表示不限条数。调用方通常以上一页最后一条的 `id` 作为下一个 `after_id`。
    ///
    /// 未作用域 API，兼容旧调用方，不校验归属；新代码使用 [`SqliteStore::list_events_after_for`]。
    #[deprecated(
        note = "unscoped event read does not check owner/tenant; use list_events_after_for"
    )]
    pub fn list_events_after(
        &self,
        session_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEvent>> {
        if limit < -1 {
            return Err(StoreError::InvalidInput(format!(
                "limit must be >= -1, got {limit}"
            )));
        }
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_EVENTS_AFTER_SQL,
            params![session_id, after_id, limit],
            event_from_row,
        )
    }

    /// 按归属范围与会话游标读取运行事件：返回 `id > after_id` 的事件，按 `id` 升序。
    ///
    /// `limit` 传 `-1` 表示不限条数，小于 `-1` 返回 [`StoreError::InvalidInput`]；会话不存在、
    /// 无归属或不属于该范围时返回 [`StoreError::NotFound`]。
    pub fn list_events_after_for(
        &self,
        scope: &SessionScope,
        session_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEvent>> {
        validate_scope(scope)?;
        if limit < -1 {
            return Err(StoreError::InvalidInput(format!(
                "limit must be >= -1, got {limit}"
            )));
        }
        let conn = self.lock()?;
        ensure_session_in_scope(&conn, scope, session_id)?;
        query_all(
            &conn,
            LIST_EVENTS_AFTER_SQL,
            params![session_id, after_id, limit],
            event_from_row,
        )
    }

    // -------------------------------------------------------------------- users

    /// 创建用户并返回规范化后的记录。
    ///
    /// 邮箱与用户名在写入前会 trim 并转为小写，两者至少一个非空，否则返回
    /// [`StoreError::InvalidInput`]。显式传入的 id 为空白、或 `password_hash` 为 `Some` 但全为空白时
    /// 同样返回 [`StoreError::InvalidInput`]。id、邮箱或用户名与既有用户重复时由 SQLite 唯一约束
    /// 拒绝（[`StoreError::Sqlite`]）。
    pub fn create_user(&self, new: NewUser) -> StoreResult<User> {
        let id = match new.id {
            Some(id) => id,
            None => new_id(),
        };
        if id.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "user id must not be blank".to_owned(),
            ));
        }
        let email = normalize_identifier(&new.email);
        let username = normalize_identifier(&new.username);
        if email.is_empty() && username.is_empty() {
            return Err(StoreError::InvalidInput(
                "user must have an email or a username".to_owned(),
            ));
        }
        if new
            .password_hash
            .as_deref()
            .is_some_and(|hash| hash.trim().is_empty())
        {
            return Err(StoreError::InvalidInput(
                "password_hash must not be blank".to_owned(),
            ));
        }
        if new.tenant_id <= 0 {
            return Err(StoreError::InvalidInput(format!(
                "tenant_id must be positive, got {}",
                new.tenant_id
            )));
        }
        let name = normalize_display_name(&new.name, &email, &username);
        let nickname = normalize_nickname(&new.nickname, &name);
        let role = normalize_role(&new.role);
        let now = now_ms();
        let user = User {
            id,
            email,
            username,
            name,
            nickname,
            role,
            tenant_id: new.tenant_id,
            must_change_password: new.must_change_password,
            password_hash: new.password_hash,
            created_at: now,
            updated_at: now,
        };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO users
                (id, email, username, name, nickname, role, tenant_id, must_change_password,
                 password_hash, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                user.id,
                user.email,
                user.username,
                user.name,
                user.nickname,
                user.role,
                user.tenant_id,
                user.must_change_password,
                user.password_hash,
                user.created_at,
                user.updated_at,
            ],
        )?;
        Ok(user)
    }

    /// 按 id 读取用户；不存在（或 id 为空）时返回 `None`。
    pub fn get_user(&self, id: &str) -> StoreResult<Option<User>> {
        let conn = self.lock()?;
        query_one(&conn, SELECT_USER_SQL, params![id], user_from_row)
    }

    /// 按邮箱或用户名查询用户（大小写不敏感）。
    ///
    /// 查询串与写入时一样先 trim 再转小写；空查询返回 `None`。邮箱与用户名分属两个命名空间，
    /// 若同一查询串同时命中两者，优先返回邮箱匹配，其次取创建时间、id 最早的用户。
    pub fn find_user_by_identifier(&self, identifier: &str) -> StoreResult<Option<User>> {
        let needle = normalize_identifier(identifier);
        if needle.is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        query_one(
            &conn,
            FIND_USER_BY_IDENTIFIER_SQL,
            params![needle],
            user_from_row,
        )
    }

    /// 按规范化后的邮箱精确查询用户（大小写不敏感）；空邮箱或不存在返回 `None`。
    ///
    /// 与 [`SqliteStore::find_user_by_identifier`] 不同，本方法不会回退匹配用户名，
    /// 因此可用于“只认邮箱”的本地 owner 查找。
    pub fn find_user_by_email(&self, email: &str) -> StoreResult<Option<User>> {
        let needle = normalize_identifier(email);
        if needle.is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        query_one(
            &conn,
            FIND_USER_BY_EMAIL_SQL,
            params![needle],
            user_from_row,
        )
    }

    /// 列出用户，按创建时间升序（同毫秒按 id 升序）。
    ///
    /// `limit` 传 `-1` 表示不限条数，`offset` 必须非负；`limit < -1` 或 `offset < 0` 返回
    /// [`StoreError::InvalidInput`]。
    pub fn list_users(&self, limit: i64, offset: i64) -> StoreResult<Vec<User>> {
        if limit < -1 {
            return Err(StoreError::InvalidInput(format!(
                "limit must be >= -1, got {limit}"
            )));
        }
        if offset < 0 {
            return Err(StoreError::InvalidInput(format!(
                "offset must be >= 0, got {offset}"
            )));
        }
        let conn = self.lock()?;
        query_all(&conn, LIST_USERS_SQL, params![limit, offset], user_from_row)
    }

    /// 更新用户的邮箱、用户名和/或口令哈希；未提供的字段保持原值，返回更新后的记录。
    ///
    /// 更新后的邮箱/用户名会重新规范化，且两者不能同时为空（[`StoreError::InvalidInput`]）；
    /// 用户不存在返回 [`StoreError::NotFound`]；新标识与既有用户重复由唯一约束拒绝
    /// （[`StoreError::Sqlite`]）且原记录不变。成功调用会刷新 `updated_at`。
    pub fn update_user(&self, id: &str, update: UserUpdate) -> StoreResult<User> {
        if let Some(Some(hash)) = &update.password_hash
            && hash.trim().is_empty()
        {
            return Err(StoreError::InvalidInput(
                "password_hash must not be blank".to_owned(),
            ));
        }
        if let Some(tenant_id) = update.tenant_id
            && tenant_id <= 0
        {
            return Err(StoreError::InvalidInput(format!(
                "tenant_id must be positive, got {tenant_id}"
            )));
        }
        let conn = self.lock()?;
        let existing = query_one(&conn, SELECT_USER_SQL, params![id], user_from_row)?
            .ok_or_else(|| StoreError::not_found("user", id))?;
        let email = update
            .email
            .map_or(existing.email.clone(), |email| normalize_identifier(&email));
        let username = update
            .username
            .map_or(existing.username.clone(), |username| {
                normalize_identifier(&username)
            });
        if email.is_empty() && username.is_empty() {
            return Err(StoreError::InvalidInput(
                "user must have an email or a username".to_owned(),
            ));
        }
        let name = match update.name {
            Some(name) => normalize_display_name(&name, &email, &username),
            None if existing.name.trim().is_empty() => {
                normalize_display_name("", &email, &username)
            }
            None => existing.name,
        };
        let nickname = match update.nickname {
            Some(nickname) => normalize_nickname(&nickname, &name),
            None if existing.nickname.trim().is_empty() => name.clone(),
            None => existing.nickname,
        };
        let role = update
            .role
            .map_or(existing.role, |role| normalize_role(&role));
        let tenant_id = update.tenant_id.unwrap_or(existing.tenant_id);
        let must_change_password = update
            .must_change_password
            .unwrap_or(existing.must_change_password);
        let password_hash = update.password_hash.unwrap_or(existing.password_hash);
        let updated_at = now_ms();
        conn.execute(
            "UPDATE users
             SET email = ?2, username = ?3, name = ?4, nickname = ?5, role = ?6,
                 tenant_id = ?7, must_change_password = ?8, password_hash = ?9, updated_at = ?10
             WHERE id = ?1",
            params![
                id,
                email,
                username,
                name,
                nickname,
                role,
                tenant_id,
                must_change_password,
                password_hash,
                updated_at,
            ],
        )?;
        Ok(User {
            id: existing.id,
            email,
            username,
            name,
            nickname,
            role,
            tenant_id,
            must_change_password,
            password_hash,
            created_at: existing.created_at,
            updated_at,
        })
    }

    /// 删除用户；其认证令牌由外键 `ON DELETE CASCADE` 一并删除。
    ///
    /// 返回 `true` 表示确实删除了一个用户。
    pub fn delete_user(&self, id: &str) -> StoreResult<bool> {
        let conn = self.lock()?;
        let changed = conn.execute("DELETE FROM users WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    // ------------------------------------------------------------- auth tokens

    /// 为用户签发认证令牌摘要记录，`created_at` 取当前时间。
    ///
    /// `user_id` / `token_hash` 为空白，或 `expires_at` 不晚于当前时间时返回
    /// [`StoreError::InvalidInput`]。用户不存在由外键拒绝、同一摘要重复签发由主键拒绝
    /// （均为 [`StoreError::Sqlite`]）。
    pub fn issue_token(&self, new: NewAuthToken) -> StoreResult<AuthToken> {
        if new.user_id.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "token user_id must not be blank".to_owned(),
            ));
        }
        if new.token_hash.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "token_hash must not be blank".to_owned(),
            ));
        }
        let now = now_ms();
        if new.expires_at <= now {
            return Err(StoreError::InvalidInput(format!(
                "token expires_at must be after issued time, got {} <= {now}",
                new.expires_at
            )));
        }
        let token = AuthToken {
            token_hash: new.token_hash,
            user_id: new.user_id,
            created_at: now,
            expires_at: new.expires_at,
        };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO auth_tokens (token_hash, user_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                token.token_hash,
                token.user_id,
                token.created_at,
                token.expires_at,
            ],
        )?;
        Ok(token)
    }

    /// 按摘要查找在 `now_ms` 时刻仍有效的令牌（`expires_at > now_ms`）。
    ///
    /// 摘要为空、不存在或已过期（含 `now_ms == expires_at`）时返回 `None`。过期记录不会自动删除，
    /// 需调用 [`SqliteStore::cleanup_expired_tokens`] 清理。
    pub fn find_valid_token(
        &self,
        token_hash: &str,
        now_ms: i64,
    ) -> StoreResult<Option<AuthToken>> {
        if token_hash.trim().is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        query_one(
            &conn,
            SELECT_VALID_TOKEN_SQL,
            params![token_hash, now_ms],
            token_from_row,
        )
    }

    /// 撤销（删除）一枚令牌摘要，返回它此前是否存在。
    pub fn revoke_token(&self, token_hash: &str) -> StoreResult<bool> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM auth_tokens WHERE token_hash = ?1",
            params![token_hash],
        )?;
        Ok(changed > 0)
    }

    /// 删除在 `now_ms` 时刻已过期（`expires_at <= now_ms`）的令牌，返回删除条数。
    pub fn cleanup_expired_tokens(&self, now_ms: i64) -> StoreResult<usize> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM auth_tokens WHERE expires_at <= ?1",
            params![now_ms],
        )?;
        Ok(changed)
    }

    /// 原子地更换用户口令哈希并吊销该用户除当前令牌外的全部认证令牌。
    ///
    /// 供已登录用户自助改密使用：调用方已在存储锁外校验旧口令并与
    /// `expected_password_hash` 对应。为避免并发改密/旧摘要升级相互覆盖，只有库中当前
    /// 哈希仍等于 `expected_password_hash`（无口令账号为 `None`）时才执行更新，否则返回
    /// [`StoreError::Conflict`]。成功时同时：
    ///
    /// 1. 写入 `new_password_hash`、清除 `must_change_password` 并刷新 `updated_at`；
    /// 2. 删除 `auth_tokens` 中该用户除 `keep_token_hash` 外的所有令牌，使其他已签发会话
    ///    立即失效，而调用方当前会话令牌继续有效。
    ///
    /// 以上操作与哈希比较在同一个 `BEGIN IMMEDIATE` 事务内完成，失败整体回滚；无需新表。
    /// 返回更新后的用户记录。`new_password_hash` / `keep_token_hash` 为空白时返回
    /// [`StoreError::InvalidInput`]；用户不存在返回 [`StoreError::NotFound`]。
    pub fn change_user_password_and_revoke_other_tokens(
        &self,
        user_id: &str,
        expected_password_hash: Option<&str>,
        new_password_hash: &str,
        keep_token_hash: &str,
    ) -> StoreResult<User> {
        if new_password_hash.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "password_hash must not be blank".to_owned(),
            ));
        }
        if keep_token_hash.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "token_hash must not be blank".to_owned(),
            ));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = query_one(&tx, SELECT_USER_SQL, params![user_id], user_from_row)?
            .ok_or_else(|| StoreError::not_found("user", user_id))?;
        if existing.password_hash.as_deref() != expected_password_hash {
            return Err(StoreError::Conflict(
                "password hash changed concurrently".to_owned(),
            ));
        }
        let now = now_ms();
        tx.execute(
            "UPDATE users
             SET password_hash = ?2, must_change_password = 0, updated_at = ?3
             WHERE id = ?1",
            params![user_id, new_password_hash, now],
        )?;
        tx.execute(
            "DELETE FROM auth_tokens WHERE user_id = ?1 AND token_hash <> ?2",
            params![user_id, keep_token_hash],
        )?;
        tx.commit()?;
        Ok(User {
            id: existing.id,
            email: existing.email,
            username: existing.username,
            name: existing.name,
            nickname: existing.nickname,
            role: existing.role,
            tenant_id: existing.tenant_id,
            must_change_password: false,
            password_hash: Some(new_password_hash.to_owned()),
            created_at: existing.created_at,
            updated_at: now,
        })
    }

    // -------------------------------------------------------------- preferences

    /// 读取当前用户 / 租户的偏好；没有保存过记录时返回默认偏好，`updated_at` 为 `None`。
    ///
    /// 库中记录损坏（非法 JSON、未知字段、未知主题/语言）或作用域非法时返回错误，
    /// 不会静默回退为默认值。偏好表与全局无作用域的 `settings` 表彼此独立。
    pub fn get_preferences(&self, scope: &PreferenceScope) -> StoreResult<PreferencesRecord> {
        validate_preference_scope(scope)?;
        let conn = self.lock()?;
        let raw = query_one(
            &conn,
            SELECT_PREFERENCES_SQL,
            params![scope.tenant_id(), scope.user_id()],
            preference_row,
        )?;
        match raw {
            None => Ok(PreferencesRecord {
                preferences: UserPreferences::default(),
                updated_at: None,
            }),
            Some((json, updated_at)) => Ok(PreferencesRecord {
                preferences: preference_from_json(&json)?,
                updated_at: Some(updated_at),
            }),
        }
    }

    /// 保存当前用户 / 租户的偏好（已存在则覆盖值并刷新 `updated_at`），返回写入后的记录。
    ///
    /// 主题 / 语言必须是受支持的取值；未知取值、非法作用域或序列化后超过
    /// [`PREFERENCES_MAX_BYTES`] 字节返回 [`StoreError::InvalidInput`]，不会写入任何数据。
    pub fn save_preferences(
        &self,
        scope: &PreferenceScope,
        preferences: &UserPreferences,
    ) -> StoreResult<PreferencesRecord> {
        validate_preference_scope(scope)?;
        preferences.validate()?;
        let json = serde_json::to_string(preferences)?;
        if json.len() > PREFERENCES_MAX_BYTES {
            return Err(StoreError::InvalidInput(format!(
                "preference document exceeds {PREFERENCES_MAX_BYTES} bytes"
            )));
        }
        let updated_at = now_ms();
        let conn = self.lock()?;
        conn.execute(
            UPSERT_PREFERENCES_SQL,
            params![scope.tenant_id(), scope.user_id(), json, updated_at],
        )?;
        Ok(PreferencesRecord {
            preferences: preferences.clone(),
            updated_at: Some(updated_at),
        })
    }

    // ------------------------------------------------------------- notifications

    /// 按归属范围分页列出系统通知，按 `created_at` 降序（同毫秒按 id 降序）。
    ///
    /// `limit` 必须在 `1..=`[`NOTIFICATION_PAGE_MAX_LIMIT`] 内，`offset` 为从 0 开始的偏移；
    /// `unread_only` 为 `true` 时只返回未读通知。返回值里的 `unread` 始终是该作用域的全部未读
    /// 数（不受过滤影响），`total` 是匹配过滤条件的总数。列表、总数与未读数在同一个读事务里
    /// 取得，保证三者来自同一快照。
    ///
    /// 作用域非法返回 [`StoreError::InvalidInput`]；库中 `kind` 未知或列类型损坏等存储故障
    /// 一律返回错误（fail-closed），不会跳过坏行或当作空列表。
    pub fn list_notifications(
        &self,
        scope: &NotificationScope,
        limit: u32,
        offset: u32,
        unread_only: bool,
    ) -> StoreResult<NotificationPage> {
        validate_notification_scope(scope)?;
        if !(1..=NOTIFICATION_PAGE_MAX_LIMIT).contains(&limit) {
            return Err(StoreError::InvalidInput(format!(
                "notification limit must be within 1..={NOTIFICATION_PAGE_MAX_LIMIT}, got {limit}"
            )));
        }
        let unread_filter = i64::from(unread_only);
        let mut conn = self.lock()?;
        let tx = conn.transaction()?;
        let items = query_all(
            &tx,
            LIST_NOTIFICATIONS_SQL,
            params![
                scope.tenant_id(),
                scope.user_id(),
                unread_filter,
                limit,
                offset
            ],
            notification_from_row,
        )?;
        let total: i64 = tx.query_row(
            COUNT_NOTIFICATIONS_SQL,
            params![scope.tenant_id(), scope.user_id(), unread_filter],
            |row| row.get(0),
        )?;
        let unread: i64 = tx.query_row(
            COUNT_UNREAD_NOTIFICATIONS_SQL,
            params![scope.tenant_id(), scope.user_id()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(NotificationPage {
            items,
            total: notification_count(total)?,
            unread: notification_count(unread)?,
            limit,
            offset,
        })
    }

    /// 统计当前作用域的全部未读通知数；作用域非法或存储故障返回错误（不返回 0 掩盖故障）。
    pub fn unread_notification_count(&self, scope: &NotificationScope) -> StoreResult<u64> {
        validate_notification_scope(scope)?;
        let conn = self.lock()?;
        let unread: i64 = conn.query_row(
            COUNT_UNREAD_NOTIFICATIONS_SQL,
            params![scope.tenant_id(), scope.user_id()],
            |row| row.get(0),
        )?;
        notification_count(unread)
    }

    /// 把当前作用域内的一条通知标记为已读，并返回该通知与最新的未读数。
    ///
    /// 只有 `tenant_id` 与 `user_id` 同时匹配的记录会被读写；不存在或属于其他用户 / 租户的
    /// id 返回 `notification = None`（由调用方按 404 处理，不泄漏存在性）。重复标记是幂等的：
    /// 已读记录保留首次的 `read_at`，`unread` 返回当前真实值。id 为空白返回
    /// [`StoreError::InvalidInput`]；存储故障返回错误。
    pub fn mark_notification_read(
        &self,
        scope: &NotificationScope,
        notification_id: &str,
    ) -> StoreResult<NotificationReadState> {
        validate_notification_scope(scope)?;
        if notification_id.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "notification id must not be blank".to_owned(),
            ));
        }
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            MARK_NOTIFICATION_READ_SQL,
            params![now, notification_id, scope.tenant_id(), scope.user_id()],
        )?;
        let notification = query_one(
            &tx,
            SELECT_NOTIFICATION_SQL,
            params![notification_id, scope.tenant_id(), scope.user_id()],
            notification_from_row,
        )?;
        let unread = count_unread_notifications(&tx, scope)?;
        tx.commit()?;
        Ok(NotificationReadState {
            notification,
            unread: notification_count(unread)?,
        })
    }

    /// 把当前作用域内的全部未读通知标记为已读，返回本次新标记的条数、最新未读数与写入的
    /// `read_at`。
    ///
    /// 只影响同时匹配 `tenant_id` 与 `user_id` 的未读记录；已读记录的 `read_at` 保持不变。
    /// 没有未读记录时是幂等的空操作（`updated = 0`、`unread = 0`）。
    pub fn mark_all_notifications_read(
        &self,
        scope: &NotificationScope,
    ) -> StoreResult<NotificationReadSummary> {
        validate_notification_scope(scope)?;
        let now = now_ms();
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            MARK_ALL_NOTIFICATIONS_READ_SQL,
            params![now, scope.tenant_id(), scope.user_id()],
        )?;
        let updated = u64::try_from(updated).map_err(|_| {
            StoreError::InvalidInput("notification update count is out of range".to_owned())
        })?;
        let unread = count_unread_notifications(&tx, scope)?;
        tx.commit()?;
        Ok(NotificationReadSummary {
            updated,
            unread: notification_count(unread)?,
            read_at: now,
        })
    }

    /// 删除当前作用域内的一条通知，返回本次删除条数与最新未读数 / 总数。
    ///
    /// 只有同时匹配 `tenant_id` 与 `user_id` 的通知会被删除；不存在或属于其他用户 / 租户的 id
    /// 返回 `None`（由调用方按 404 处理，不泄漏存在性，也不产生任何写入）。id 为空白返回
    /// [`StoreError::InvalidInput`]；存储故障返回错误。删除后再次删除同一 id 同样返回 `None`。
    pub fn delete_notification(
        &self,
        scope: &NotificationScope,
        notification_id: &str,
    ) -> StoreResult<Option<NotificationDeleteSummary>> {
        validate_notification_scope(scope)?;
        if notification_id.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "notification id must not be blank".to_owned(),
            ));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            DELETE_NOTIFICATION_SQL,
            params![notification_id, scope.tenant_id(), scope.user_id()],
        )?;
        if deleted == 0 {
            tx.commit()?;
            return Ok(None);
        }
        let summary = notification_delete_summary(&tx, scope, deleted)?;
        tx.commit()?;
        Ok(Some(summary))
    }

    /// 删除当前作用域内**已读**的通知，返回本次删除条数与最新未读数 / 总数。
    ///
    /// 未读通知、其他用户 / 租户的通知都不受影响。没有已读通知时是幂等的空操作
    /// （`deleted = 0`，计数保持不变）。
    pub fn clear_read_notifications(
        &self,
        scope: &NotificationScope,
    ) -> StoreResult<NotificationDeleteSummary> {
        validate_notification_scope(scope)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            DELETE_READ_NOTIFICATIONS_SQL,
            params![scope.tenant_id(), scope.user_id()],
        )?;
        let summary = notification_delete_summary(&tx, scope, deleted)?;
        tx.commit()?;
        Ok(summary)
    }

    /// 删除当前作用域内的全部通知（已读与未读），返回本次删除条数；删除后 `unread = total = 0`。
    ///
    /// 其他用户 / 租户的通知不受影响。没有通知时是幂等的空操作（`deleted = 0`）。
    pub fn clear_all_notifications(
        &self,
        scope: &NotificationScope,
    ) -> StoreResult<NotificationDeleteSummary> {
        validate_notification_scope(scope)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            DELETE_ALL_NOTIFICATIONS_SQL,
            params![scope.tenant_id(), scope.user_id()],
        )?;
        let summary = notification_delete_summary(&tx, scope, deleted)?;
        tx.commit()?;
        Ok(summary)
    }

    // ----------------------------------------------------------------- settings

    /// 读取设置项；键不存在或为空时返回 `None`。
    pub fn get_setting(&self, key: &str) -> StoreResult<Option<Setting>> {
        let conn = self.lock()?;
        let raw = query_one(&conn, SELECT_SETTING_SQL, params![key], setting_row)?;
        raw.map(setting_from_parts).transpose()
    }

    /// 写入设置项（已存在则覆盖值并刷新 `updated_at`），返回写入后的记录。
    ///
    /// 键为空白时返回 [`StoreError::InvalidInput`]；值可为任意 JSON。键区分大小写并按原样保存。
    pub fn set_setting(
        &self,
        key: &str,
        value: impl Into<serde_json::Value>,
    ) -> StoreResult<Setting> {
        if key.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "setting key must not be blank".to_owned(),
            ));
        }
        let value = value.into();
        let json = serde_json::to_string(&value)?;
        let updated_at = now_ms();
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO settings (\"key\", value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(\"key\") DO UPDATE
             SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, json, updated_at],
        )?;
        Ok(Setting {
            key: key.to_owned(),
            value,
            updated_at,
        })
    }

    /// 删除设置项，返回它此前是否存在；键为空或不存在时返回 `false`。
    pub fn delete_setting(&self, key: &str) -> StoreResult<bool> {
        let conn = self.lock()?;
        let changed = conn.execute("DELETE FROM settings WHERE \"key\" = ?1", params![key])?;
        Ok(changed > 0)
    }

    /// 列出全部设置项，按键升序。
    pub fn list_settings(&self) -> StoreResult<Vec<Setting>> {
        let conn = self.lock()?;
        let rows = query_all(&conn, LIST_SETTINGS_SQL, params![], setting_row)?;
        rows.into_iter().map(setting_from_parts).collect()
    }
}

/// 打开连接后设置连接级 PRAGMA。
fn configure_connection(conn: &Connection, file_backed: bool) -> StoreResult<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    // 外键约束每个连接默认关闭，删除级联依赖它，必须显式开启。
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    if file_backed {
        // 内存库不支持 WAL；文件库上失败（例如只读介质）也不致命，忽略结果。
        let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        });
        // WAL 下的推荐同步级别：崩溃不丢已提交事务，正常关库不丢数据。
        conn.execute_batch("PRAGMA synchronous = NORMAL;")?;
    }
    Ok(())
}

/// 执行查询并映射出 `Option<T>`（0 行即 `None`）。
fn query_one<T, P, F>(conn: &Connection, sql: &str, params: P, mapper: F) -> StoreResult<Option<T>>
where
    P: Params,
    F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
{
    Ok(conn.query_row(sql, params, mapper).optional()?)
}

/// 执行查询并把全部行映射成 `Vec<T>`。
fn query_all<T, P, F>(conn: &Connection, sql: &str, params: P, mapper: F) -> StoreResult<Vec<T>>
where
    P: Params,
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, mapper)?;
    let items = rows.collect::<rusqlite::Result<Vec<T>>>()?;
    Ok(items)
}

/// 校验会话归属范围：属主不能为空白，租户必须为正。
fn validate_scope(scope: &SessionScope) -> StoreResult<()> {
    if scope.owner_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "session owner_id must not be blank".to_owned(),
        ));
    }
    if scope.tenant_id() <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {}",
            scope.tenant_id()
        )));
    }
    Ok(())
}

/// 校验用量查询边界：负值或反向范围都是调用方输入错误；`from == to` 是合法空区间。
fn validate_usage_query(query: &UsageQuery) -> StoreResult<()> {
    if query.is_valid() {
        Ok(())
    } else {
        Err(StoreError::InvalidInput(
            "usage range must be non-negative unix milliseconds with from <= to".to_owned(),
        ))
    }
}

/// 把 SQLite 的聚合计数转换为无符号计数；负值视为损坏数据。
fn usage_count(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| {
        StoreError::InvalidInput("usage aggregate is negative or out of range".to_owned())
    })
}

/// 把一行聚合结果转换为 [`UsageTotals`]。
fn usage_totals(
    turns: i64,
    input_tokens: i64,
    output_tokens: i64,
    turns_missing_tokens: i64,
) -> StoreResult<UsageTotals> {
    Ok(UsageTotals {
        turns: usage_count(turns)?,
        input_tokens: usage_count(input_tokens)?,
        output_tokens: usage_count(output_tokens)?,
        turns_missing_tokens: usage_count(turns_missing_tokens)?,
    })
}

/// 确认会话存在且归属匹配给定范围；否则按不存在处理（不泄漏会话是否存在）。
fn ensure_session_in_scope(
    conn: &Connection,
    scope: &SessionScope,
    session_id: &str,
) -> StoreResult<()> {
    let found: Option<i64> = query_one(
        conn,
        SESSION_IN_SCOPE_SQL,
        params![session_id, scope.owner_id(), scope.tenant_id()],
        |row| row.get(0),
    )?;
    found
        .map(|_| ())
        .ok_or_else(|| StoreError::not_found("session", session_id))
}

/// 确认回合存在且属于指定会话；否则按不存在处理。
fn ensure_turn_in_session(conn: &Connection, session_id: &str, turn_id: &str) -> StoreResult<()> {
    let found: Option<i64> = query_one(
        conn,
        TURN_IN_SESSION_SQL,
        params![turn_id, session_id],
        |row| row.get(0),
    )?;
    found
        .map(|_| ())
        .ok_or_else(|| StoreError::not_found("turn", turn_id))
}

/// 校验分页参数：`limit >= -1`（`-1` 表示不限），`offset >= 0`。
fn validate_pagination(limit: i64, offset: i64) -> StoreResult<()> {
    if limit < -1 {
        return Err(StoreError::InvalidInput(format!(
            "limit must be >= -1, got {limit}"
        )));
    }
    if offset < 0 {
        return Err(StoreError::InvalidInput(format!(
            "offset must be >= 0, got {offset}"
        )));
    }
    Ok(())
}

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        title: row.get(1)?,
        model: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        archived: row.get::<_, i64>(5)? != 0,
        owner_id: row.get(6)?,
        tenant_id: row.get(7)?,
    })
}

fn message_from_row(row: &Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        session_id: row.get(1)?,
        seq: row.get(2)?,
        role: row.get(3)?,
        content: row.get(4)?,
        created_at: row.get(5)?,
        metadata: row.get(6)?,
    })
}

fn turn_from_row(row: &Row<'_>) -> rusqlite::Result<Turn> {
    let raw: String = row.get(2)?;
    let status = TurnStatus::parse(&raw).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            2,
            Type::Text,
            format!("unknown turn status: {raw}").into(),
        )
    })?;
    Ok(Turn {
        id: row.get(0)?,
        session_id: row.get(1)?,
        status,
        started_at: row.get(3)?,
        finished_at: row.get(4)?,
        error: row.get(5)?,
        model: row.get(6)?,
        input_tokens: row.get(7)?,
        output_tokens: row.get(8)?,
    })
}

fn event_from_row(row: &Row<'_>) -> rusqlite::Result<RunEvent> {
    Ok(RunEvent {
        id: row.get(0)?,
        session_id: row.get(1)?,
        turn_id: row.get(2)?,
        kind: row.get(3)?,
        payload: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn user_from_row(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        email: row.get(1)?,
        username: row.get(2)?,
        name: row.get(3)?,
        nickname: row.get(4)?,
        role: row.get(5)?,
        tenant_id: row.get(6)?,
        must_change_password: row.get::<_, i64>(7)? != 0,
        password_hash: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

fn token_from_row(row: &Row<'_>) -> rusqlite::Result<AuthToken> {
    Ok(AuthToken {
        token_hash: row.get(0)?,
        user_id: row.get(1)?,
        created_at: row.get(2)?,
        expires_at: row.get(3)?,
    })
}

/// 设置行的原始列：键、JSON 文本、更新时间。
type RawSetting = (String, String, i64);

fn setting_row(row: &Row<'_>) -> rusqlite::Result<RawSetting> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn setting_from_parts((key, json, updated_at): RawSetting) -> StoreResult<Setting> {
    Ok(Setting {
        key,
        value: serde_json::from_str(&json)?,
        updated_at,
    })
}

/// 偏好行的原始列：JSON 文本、更新时间。
type RawPreferences = (String, i64);

fn preference_row(row: &Row<'_>) -> rusqlite::Result<RawPreferences> {
    Ok((row.get(0)?, row.get(1)?))
}

/// 反序列化并校验库中的偏好文档；未知字段、未知主题/语言都按错误处理（fail-closed）。
fn preference_from_json(json: &str) -> StoreResult<UserPreferences> {
    let preferences: UserPreferences = serde_json::from_str(json)?;
    preferences.validate()?;
    Ok(preferences)
}

/// 校验偏好作用域：用户 id 不能为空白，租户必须为正。
fn validate_preference_scope(scope: &PreferenceScope) -> StoreResult<()> {
    if scope.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "preference user_id must not be blank".to_owned(),
        ));
    }
    if scope.tenant_id() <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {}",
            scope.tenant_id()
        )));
    }
    Ok(())
}

/// 校验通知作用域：用户 id 不能为空白，租户必须为正。
fn validate_notification_scope(scope: &NotificationScope) -> StoreResult<()> {
    if scope.user_id().trim().is_empty() {
        return Err(StoreError::InvalidInput(
            "notification user_id must not be blank".to_owned(),
        ));
    }
    if scope.tenant_id() <= 0 {
        return Err(StoreError::InvalidInput(format!(
            "tenant_id must be positive, got {}",
            scope.tenant_id()
        )));
    }
    Ok(())
}

/// 把 SQLite 的通知计数转换为无符号计数；负值视为损坏数据。
fn notification_count(value: i64) -> StoreResult<u64> {
    u64::try_from(value).map_err(|_| {
        StoreError::InvalidInput("notification count is negative or out of range".to_owned())
    })
}

/// 在当前连接 / 事务内统计作用域的未读数。
fn count_unread_notifications(conn: &Connection, scope: &NotificationScope) -> StoreResult<i64> {
    Ok(conn.query_row(
        COUNT_UNREAD_NOTIFICATIONS_SQL,
        params![scope.tenant_id(), scope.user_id()],
        |row| row.get(0),
    )?)
}

/// 在删除事务内读取作用域的最新未读数与总数，组装 [`NotificationDeleteSummary`]。
fn notification_delete_summary(
    conn: &Connection,
    scope: &NotificationScope,
    deleted: usize,
) -> StoreResult<NotificationDeleteSummary> {
    let deleted = u64::try_from(deleted).map_err(|_| {
        StoreError::InvalidInput("notification delete count is out of range".to_owned())
    })?;
    let unread = count_unread_notifications(conn, scope)?;
    let total: i64 = conn.query_row(
        COUNT_ALL_NOTIFICATIONS_SQL,
        params![scope.tenant_id(), scope.user_id()],
        |row| row.get(0),
    )?;
    Ok(NotificationDeleteSummary {
        deleted,
        unread: notification_count(unread)?,
        total: notification_count(total)?,
    })
}

/// 截断到最多 `max_chars` 个字符（按 Unicode 标量值计数，不会切断 UTF-8 字符）。
fn truncate_chars(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

/// 在回合终态 / 恢复写入的同一连接或事务内，为会话属主写一条幂等系统通知。
///
/// 接收者（`tenant_id` + `owner_id`）只从会话行读取，调用方不能指定；旧会话没有归属时
/// `INSERT ... SELECT` 不产生行。`detail` 截断到 [`NOTIFICATION_DETAIL_MAX_CHARS`] 个字符后
/// 落库；幂等键为 `<kind>:<turn_id>`，同一回合的同一类型只存在一条。
fn notify_turn_terminal(
    conn: &Connection,
    turn_id: &str,
    kind: NotificationKind,
    detail: Option<&str>,
    now: i64,
) -> StoreResult<()> {
    let detail = detail
        .map(|raw| truncate_chars(raw, NOTIFICATION_DETAIL_MAX_CHARS))
        .filter(|raw| !raw.is_empty());
    let dedupe_key = kind.dedupe_key(turn_id);
    conn.execute(
        INSERT_TURN_NOTIFICATION_SQL,
        params![new_id(), kind.as_str(), detail, dedupe_key, now, turn_id],
    )?;
    Ok(())
}

/// 通知行映射；未知 `kind` 或错误的列类型按损坏数据处理（fail-closed）。
fn notification_from_row(row: &Row<'_>) -> rusqlite::Result<NotificationRecord> {
    let raw_kind: String = row.get(1)?;
    let kind = NotificationKind::parse(&raw_kind).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            Type::Text,
            format!("unknown notification kind: {raw_kind}").into(),
        )
    })?;
    Ok(NotificationRecord {
        id: row.get(0)?,
        kind,
        session_id: row.get(2)?,
        turn_id: row.get(3)?,
        detail: row.get(4)?,
        read_at: row.get(5)?,
        created_at: row.get(6)?,
    })
}

/// 规范化登录标识：去掉首尾空白并转为小写（Unicode 感知）。
fn normalize_identifier(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// 规范化显示名：trim 后为空时回落到邮箱，邮箱也为空时回落到用户名。
fn normalize_display_name(raw: &str, email: &str, username: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    if !email.is_empty() {
        email.to_owned()
    } else {
        username.to_owned()
    }
}

/// 规范化昵称：trim 后为空时回落到显示名。
fn normalize_nickname(raw: &str, name: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        name.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 规范化角色：trim 后为空时回落到默认角色。
fn normalize_role(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        DEFAULT_USER_ROLE.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 当前 Unix 时间戳（毫秒）；系统时钟早于 epoch 时返回 0。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// 生成会话 / 消息 / 回合 / 用户 id：毫秒时间前缀加进程内自增序号。
///
/// 同一进程内保证唯一，且大致按时间单调递增；不依赖额外随机数依赖。
pub fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = now_ms().max(0).unsigned_abs();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis:012x}{seq:04x}")
}
