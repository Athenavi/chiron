//! `SqliteStore`：会话 / 消息 / 回合 / 运行事件的 SQLite 仓储实现。

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Params, Row, TransactionBehavior, params};

use crate::error::{StoreError, StoreResult};
use crate::migrations;
use crate::model::{
    Message, NewEvent, NewMessage, NewSession, NewTurn, RunEvent, Session, Turn, TurnOutcome,
    TurnStatus,
};

const SELECT_SESSION_SQL: &str =
    "SELECT id, title, model, created_at, updated_at, archived FROM sessions WHERE id = ?1";
const LIST_SESSIONS_SQL: &str = "SELECT id, title, model, created_at, updated_at, archived
     FROM sessions
     WHERE (?1 OR archived = 0)
     ORDER BY updated_at DESC, id DESC
     LIMIT ?2 OFFSET ?3";
const LIST_MESSAGES_SQL: &str = "SELECT id, session_id, seq, role, content, created_at, metadata
     FROM messages
     WHERE session_id = ?1
     ORDER BY seq ASC";
const SELECT_TURN_SQL: &str = "SELECT id, session_id, status, started_at, finished_at, error,
            model, input_tokens, output_tokens
     FROM turns WHERE id = ?1";
const LIST_TURNS_SQL: &str = "SELECT id, session_id, status, started_at, finished_at, error,
            model, input_tokens, output_tokens
     FROM turns
     WHERE session_id = ?1
     ORDER BY started_at ASC, rowid ASC";
const LIST_EVENTS_AFTER_SQL: &str =
    "SELECT id, session_id, turn_id, kind, payload, created_at
     FROM run_events
     WHERE session_id = ?1 AND id > ?2
     ORDER BY id ASC
     LIMIT ?3";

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

    fn lock(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::LockPoisoned)
    }

    // ---------------------------------------------------------------- sessions

    /// 创建会话；`new.id` 为 `None` 时自动生成 id。
    pub fn create_session(&self, new: NewSession) -> StoreResult<Session> {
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
        };
        let conn = self.lock()?;
        conn.execute(
            "INSERT INTO sessions (id, title, model, created_at, updated_at, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                session.id,
                session.title,
                session.model,
                session.created_at,
                session.updated_at,
                session.archived,
            ],
        )?;
        Ok(session)
    }

    /// 按 id 读取会话；不存在时返回 `None`。
    pub fn get_session(&self, id: &str) -> StoreResult<Option<Session>> {
        let conn = self.lock()?;
        query_one(&conn, SELECT_SESSION_SQL, params![id], session_from_row)
    }

    /// 列出会话，按 `updated_at` 降序（同毫秒再按 id 降序）。
    ///
    /// `include_archived` 为 `false` 时只返回未归档会话；`limit` 传 `-1` 表示不限条数，
    /// `offset` 必须非负。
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

    /// 修改会话标题并刷新 `updated_at`；返回更新后的会话。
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

    /// 刷新会话的 `updated_at`，返回新的时间戳（Unix 毫秒）。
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

    /// 归档（`archived = true`）或取消归档会话，并刷新 `updated_at`。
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

    /// 删除会话；消息、回合与运行事件由外键 `ON DELETE CASCADE` 一并删除。
    ///
    /// 返回 `true` 表示确实删除了一个会话。
    pub fn delete_session(&self, id: &str) -> StoreResult<bool> {
        let conn = self.lock()?;
        let changed = conn.execute("DELETE FROM sessions WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    // ---------------------------------------------------------------- messages

    /// 追加一条消息：事务内分配会话内递增 `seq`，并刷新 `session.updated_at`。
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

    /// 列出会话的消息，按 `seq` 升序。
    pub fn list_messages(&self, session_id: &str) -> StoreResult<Vec<Message>> {
        let conn = self.lock()?;
        query_all(
            &conn,
            LIST_MESSAGES_SQL,
            params![session_id],
            message_from_row,
        )
    }

    /// 删除会话的全部消息，返回删除条数（会话本身保留）。
    pub fn delete_messages(&self, session_id: &str) -> StoreResult<usize> {
        let conn = self.lock()?;
        let changed = conn.execute(
            "DELETE FROM messages WHERE session_id = ?1",
            params![session_id],
        )?;
        Ok(changed)
    }

    // ------------------------------------------------------------------- turns

    /// 新建回合：状态为 `running`，`finished_at` 为空，并刷新 `session.updated_at`。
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

    /// 结束回合：写入终态、结束时间、错误信息与 token 用量，返回更新后的回合。
    ///
    /// `outcome.status` 必须是终态，否则返回 [`StoreError::InvalidInput`]。
    pub fn finish_turn(&self, turn_id: &str, outcome: TurnOutcome) -> StoreResult<Turn> {
        if !outcome.status.is_terminal() {
            return Err(StoreError::InvalidInput(
                "finish_turn requires a terminal status".to_owned(),
            ));
        }
        let now = now_ms();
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
        query_one(&conn, SELECT_TURN_SQL, params![turn_id], turn_from_row)?
            .ok_or_else(|| StoreError::not_found("turn", turn_id))
    }

    /// 按 id 读取回合；不存在时返回 `None`。
    pub fn get_turn(&self, id: &str) -> StoreResult<Option<Turn>> {
        let conn = self.lock()?;
        query_one(&conn, SELECT_TURN_SQL, params![id], turn_from_row)
    }

    /// 列出会话的回合，按开始时间升序（同毫秒按插入顺序）。
    pub fn list_turns(&self, session_id: &str) -> StoreResult<Vec<Turn>> {
        let conn = self.lock()?;
        query_all(&conn, LIST_TURNS_SQL, params![session_id], turn_from_row)
    }

    // -------------------------------------------------------------- run events

    /// 追加一条运行事件，返回带自增 id 的事件。负载序列化为 JSON 文本落库。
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

    /// 按游标读取会话的运行事件：返回 `id > after_id` 的事件，按 `id` 升序。
    ///
    /// `limit` 传 `-1` 表示不限条数。调用方通常以上一页最后一条的 `id` 作为下一个 `after_id`。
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
}

/// 打开连接后设置连接级 PRAGMA。
fn configure_connection(conn: &Connection, file_backed: bool) -> StoreResult<()> {
    conn.busy_timeout(Duration::from_secs(5))?;
    // 外键约束每个连接默认关闭，删除级联依赖它，必须显式开启。
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    if file_backed {
        // 内存库不支持 WAL；文件库上失败（例如只读介质）也不致命，忽略结果。
        let _ = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get::<_, String>(0));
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

fn session_from_row(row: &Row<'_>) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get(0)?,
        title: row.get(1)?,
        model: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
        archived: row.get::<_, i64>(5)? != 0,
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

/// 当前 Unix 时间戳（毫秒）；系统时钟早于 epoch 时返回 0。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// 生成会话 / 消息 / 回合 id：毫秒时间前缀加进程内自增序号。
///
/// 同一进程内保证唯一，且大致按时间单调递增；不依赖额外随机数依赖。
pub fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = now_ms().max(0).unsigned_abs();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis:012x}{seq:04x}")
}
