//! 只读存储诊断：schema 版本、数据库文件 / 页面统计、完整性检查与按租户隔离的表计数。
//!
//! 本模块只执行 `SELECT` / `PRAGMA` 读取；不写数据、不执行迁移、不创建表。
//! 计数 SQL 只使用固定的表名与 `tenant_id = ?1` 绑定参数，不接受调用方 SQL，
//! 也不读取任何业务内容（消息正文、知识库内容、凭据等）。所有计数在同一把连接锁、
//! 同一次查询内完成，避免各表数字来自不同时刻。
//!
//! 错误只返回 [`StoreError`]；底层 SQLite 错误文本由上层映射为固定 HTTP 错误，
//! 不会把 SQL、文件路径或数据库内容暴露给 API 调用方。

use rusqlite::types::Type;
use rusqlite::{Connection, Row, params};

use crate::error::{StoreError, StoreResult};
use crate::migrations;
use crate::store::SqliteStore;

/// `chiron-store` 的编译期版本，供诊断接口报告真实依赖版本。
pub const STORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 只读诊断快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDiagnostics {
    /// 数据库当前 schema 版本（`PRAGMA user_version`）。
    pub schema_version: u32,
    /// 数据库文件 / 页面 / 完整性信息。
    pub database: DatabaseDiagnostics,
    /// 当前租户的各表计数。
    pub tenant: TenantDiagnostics,
}

/// 数据库级只读信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseDiagnostics {
    /// 数据库主文件字节数；内存库为 `None`。
    pub file_bytes: Option<u64>,
    /// SQLite 页面数。
    pub page_count: u64,
    /// 每页字节数。
    pub page_size: u64,
    /// 空闲页数量。
    pub freelist_count: u64,
    /// 当前 journal mode（如 `wal` / `delete` / `memory`）。
    pub journal_mode: String,
    /// `PRAGMA quick_check(1)` 是否返回 `ok`。
    pub quick_check_ok: bool,
    /// 健康查询 `SELECT 1` 是否返回 1。
    pub health_query_ok: bool,
}

/// 一个租户的表计数。字段全部是 `COUNT(*)`，不包含任何行内容。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantDiagnostics {
    /// 租户 id（调用方传入，仅用于计数过滤）。
    pub tenant_id: i64,
    /// 各表计数。
    pub counts: TenantTableCounts,
}

/// 按租户隔离的表计数快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TenantTableCounts {
    /// `users`。
    pub users: u64,
    /// `sessions`。
    pub sessions: u64,
    /// `messages`（经 `sessions` 归属过滤）。
    pub messages: u64,
    /// `turns`（经 `sessions` 归属过滤）。
    pub turns: u64,
    /// `run_events`（经 `sessions` 归属过滤）。
    pub run_events: u64,
    /// `notifications`。
    pub notifications: u64,
    /// `memories`。
    pub memories: u64,
    /// `knowledge_bases`。
    pub knowledge_bases: u64,
    /// `knowledge_documents`。
    pub knowledge_documents: u64,
    /// `knowledge_chunks`。
    pub knowledge_chunks: u64,
    /// `ingest_jobs`。
    pub ingest_jobs: u64,
    /// `media_assets`。
    pub media_assets: u64,
    /// `attachments`。
    pub attachments: u64,
    /// `agents`。
    pub agents: u64,
    /// `skills`。
    pub skills: u64,
    /// `tool_preferences`。
    pub tool_preferences: u64,
    /// `mcp_servers`。
    pub mcp_servers: u64,
    /// `api_keys`。
    pub api_keys: u64,
    /// `audit_events`。
    pub audit_events: u64,
    /// `devices`。
    pub devices: u64,
    /// `user_preferences`。
    pub user_preferences: u64,
    /// `turn_approvals`。
    pub turn_approvals: u64,
}

const TENANT_COUNTS_SQL: &str = "
SELECT
    (SELECT COUNT(*) FROM users WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM sessions WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM messages m
        JOIN sessions s ON s.id = m.session_id WHERE s.tenant_id = ?1),
    (SELECT COUNT(*) FROM turns t
        JOIN sessions s ON s.id = t.session_id WHERE s.tenant_id = ?1),
    (SELECT COUNT(*) FROM run_events e
        JOIN sessions s ON s.id = e.session_id WHERE s.tenant_id = ?1),
    (SELECT COUNT(*) FROM notifications WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM memories WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM knowledge_bases WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM knowledge_documents WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM knowledge_chunks WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM ingest_jobs WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM media_assets WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM attachments WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM agents WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM skills WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM tool_preferences WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM mcp_servers WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM api_keys WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM audit_events WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM devices WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM user_preferences WHERE tenant_id = ?1),
    (SELECT COUNT(*) FROM turn_approvals WHERE tenant_id = ?1)
";

impl SqliteStore {
    /// 读取只读诊断快照。
    ///
    /// `tenant_id` 必须为正数（与各表 `CHECK (tenant_id > 0)` 一致）；否则返回
    /// [`StoreError::InvalidInput`]。整个快照在同一把连接锁内完成：
    /// schema 版本、页面 / 文件统计、`PRAGMA quick_check(1)`、`SELECT 1` 健康查询和
    /// 一次包含全部租户计数的查询。任何一步失败都会返回错误，不会返回部分/伪造数据。
    pub fn diagnostics(&self, tenant_id: i64) -> StoreResult<StoreDiagnostics> {
        if tenant_id <= 0 {
            return Err(StoreError::InvalidInput(
                "tenant_id must be positive".to_owned(),
            ));
        }
        let conn = self.lock()?;
        let schema_version = migrations::current_version(&conn)?;

        let page_count = pragma_i64(&conn, "PRAGMA page_count")?;
        let page_size = pragma_i64(&conn, "PRAGMA page_size")?;
        let freelist_count = pragma_i64(&conn, "PRAGMA freelist_count")?;
        let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let quick_check: String = conn.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))?;
        let health_query_ok = conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0))? == 1;

        let file_bytes = database_file_path(&conn)?
            .as_deref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.len());

        let counts = tenant_table_counts(&conn, tenant_id)?;
        Ok(StoreDiagnostics {
            schema_version,
            database: DatabaseDiagnostics {
                file_bytes,
                page_count: non_negative(page_count)?,
                page_size: non_negative(page_size)?,
                freelist_count: non_negative(freelist_count)?,
                journal_mode,
                quick_check_ok: quick_check.eq_ignore_ascii_case("ok"),
                health_query_ok,
            },
            tenant: TenantDiagnostics { tenant_id, counts },
        })
    }

    /// 轻量健康检查：执行 `SELECT 1`，成功时返回当前 schema 版本。
    pub fn health_check(&self) -> StoreResult<u32> {
        let conn = self.lock()?;
        let value: i64 = conn.query_row("SELECT 1", [], |row| row.get(0))?;
        if value != 1 {
            return Err(StoreError::InvalidInput(
                "health check returned an unexpected value".to_owned(),
            ));
        }
        migrations::current_version(&conn)
    }
}

fn pragma_i64(conn: &Connection, sql: &str) -> StoreResult<i64> {
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

fn non_negative(value: i64) -> StoreResult<u64> {
    u64::try_from(value)
        .map_err(|_| StoreError::InvalidInput("diagnostics value must be non-negative".to_owned()))
}

/// 读取 `PRAGMA database_list` 中 `main` 的文件路径；内存库返回 `None`。
fn database_file_path(conn: &Connection) -> StoreResult<Option<String>> {
    let mut statement = conn.prepare("PRAGMA database_list")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    })?;
    for row in rows {
        let (name, file) = row?;
        if name == "main" {
            return Ok((!file.is_empty()).then_some(file));
        }
    }
    Ok(None)
}

fn tenant_table_counts(conn: &Connection, tenant_id: i64) -> StoreResult<TenantTableCounts> {
    let counts = conn.query_row(TENANT_COUNTS_SQL, params![tenant_id], |row| {
        Ok(TenantTableCounts {
            users: count_column(row, 0)?,
            sessions: count_column(row, 1)?,
            messages: count_column(row, 2)?,
            turns: count_column(row, 3)?,
            run_events: count_column(row, 4)?,
            notifications: count_column(row, 5)?,
            memories: count_column(row, 6)?,
            knowledge_bases: count_column(row, 7)?,
            knowledge_documents: count_column(row, 8)?,
            knowledge_chunks: count_column(row, 9)?,
            ingest_jobs: count_column(row, 10)?,
            media_assets: count_column(row, 11)?,
            attachments: count_column(row, 12)?,
            agents: count_column(row, 13)?,
            skills: count_column(row, 14)?,
            tool_preferences: count_column(row, 15)?,
            mcp_servers: count_column(row, 16)?,
            api_keys: count_column(row, 17)?,
            audit_events: count_column(row, 18)?,
            devices: count_column(row, 19)?,
            user_preferences: count_column(row, 20)?,
            turn_approvals: count_column(row, 21)?,
        })
    })?;
    Ok(counts)
}

fn count_column(row: &Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            Type::Integer,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "negative count in diagnostics",
            )),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_work_for_an_empty_in_memory_store_and_reject_invalid_tenant() {
        let store = SqliteStore::open_in_memory().expect("open in-memory store");
        let snapshot = store.diagnostics(1).expect("read diagnostics");
        assert_eq!(snapshot.schema_version, crate::SCHEMA_VERSION);
        assert_eq!(snapshot.database.file_bytes, None);
        assert!(snapshot.database.page_count > 0);
        assert!(snapshot.database.page_size > 0);
        assert!(snapshot.database.quick_check_ok);
        assert!(snapshot.database.health_query_ok);
        assert_eq!(snapshot.tenant.tenant_id, 1);
        assert_eq!(snapshot.tenant.counts, TenantTableCounts::default());

        assert!(store.diagnostics(0).is_err());
        assert!(store.diagnostics(-1).is_err());
        assert_eq!(
            store.health_check().expect("health check"),
            crate::SCHEMA_VERSION
        );
    }
}
