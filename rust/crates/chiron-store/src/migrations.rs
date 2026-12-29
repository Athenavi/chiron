//! 幂等 schema 迁移，版本记录在 SQLite 的 `PRAGMA user_version` 中。
//!
//! 约定：`user_version` 即“已应用到第几版”。版本 0 表示空库，`apply` 会按序补齐到
//! [`SCHEMA_VERSION`]；每个版本各自在一个事务中执行并推进版本号，重复调用不会重复建表，
//! 也不会报错。

use rusqlite::Connection;

use crate::error::{StoreError, StoreResult};

/// 本 crate 支持的最高 schema 版本。
pub const SCHEMA_VERSION: u32 = 2;

/// 版本 1：会话 / 消息 / 回合 / 运行事件。
const MIGRATION_V1: &str = include_str!("schema.sql");

/// 版本 2：账号 / 认证令牌摘要 / 设置。
const MIGRATION_V2: &str = include_str!("schema_v2.sql");

/// 读取数据库当前的 schema 版本（`PRAGMA user_version`）。
pub(crate) fn current_version(conn: &Connection) -> StoreResult<u32> {
    let raw: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| StoreError::InvalidInput(format!("invalid PRAGMA user_version: {raw}")))
}

/// 幂等执行所有待应用的迁移，返回迁移后的版本。
///
/// 数据库版本高于 [`SCHEMA_VERSION`] 时返回 [`StoreError::UnsupportedSchema`] 而不是破坏数据。
pub(crate) fn apply(conn: &mut Connection) -> StoreResult<u32> {
    let current = current_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    if current == SCHEMA_VERSION {
        return Ok(current);
    }
    if current < 1 {
        apply_v1(conn)?;
    }
    if current < 2 {
        apply_v2(conn)?;
    }
    // PRAGMA 不支持参数绑定，各版本迁移用写死的字面量推进版本号；升级版本时必须同步 SCHEMA_VERSION。
    debug_assert_eq!(SCHEMA_VERSION, 2, "同步更新 user_version 字面量");
    Ok(SCHEMA_VERSION)
}

/// 应用版本 1：整个建表脚本在单个事务内执行，失败则整体回滚。
fn apply_v1(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V1, "PRAGMA user_version = 1;")
}

/// 应用版本 2：整个建表脚本在单个事务内执行，失败则整体回滚。
fn apply_v2(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V2, "PRAGMA user_version = 2;")
}

/// 在单个事务内执行一个版本的建表脚本并推进 `user_version`。
fn apply_script(conn: &mut Connection, script: &str, set_version_sql: &str) -> StoreResult<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(script)?;
    tx.execute_batch(set_version_sql)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_latest_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        assert_eq!(current_version(&conn).expect("fresh version"), 0);

        assert_eq!(apply(&mut conn).expect("apply latest"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("version after apply"),
            SCHEMA_VERSION
        );

        // 重复应用必须是无害的空操作。
        for _ in 0..3 {
            assert_eq!(apply(&mut conn).expect("re-apply"), SCHEMA_VERSION);
        }
        assert_eq!(
            current_version(&conn).expect("version after re-apply"),
            SCHEMA_VERSION
        );

        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN
                     ('sessions', 'messages', 'turns', 'run_events',
                      'users', 'auth_tokens', 'settings')",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(tables, 7);
    }

    #[test]
    fn rejects_newer_schema_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch("PRAGMA user_version = 99;")
            .expect("set user_version");
        let err = apply(&mut conn).expect_err("newer schema must be rejected");
        assert!(
            matches!(
                err,
                StoreError::UnsupportedSchema {
                    found: 99,
                    supported: SCHEMA_VERSION
                }
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn upgrades_v1_database_without_losing_data() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("apply v1 script");
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at) VALUES ('old', 'v1', 1, 2)",
            [],
        )
        .expect("seed v1 session");
        conn.execute_batch("PRAGMA user_version = 1;")
            .expect("mark v1");

        assert_eq!(apply(&mut conn).expect("upgrade"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("version after upgrade"),
            SCHEMA_VERSION
        );

        let title: String = conn
            .query_row("SELECT title FROM sessions WHERE id = 'old'", [], |row| {
                row.get(0)
            })
            .expect("v1 session survives upgrade");
        assert_eq!(title, "v1");
        for table in ["users", "auth_tokens", "settings"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("count v2 table");
            assert_eq!(count, 1, "missing table {table}");
        }
    }

    #[test]
    fn failed_migration_rolls_back_objects_and_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("apply v1 script");
        conn.execute_batch("PRAGMA user_version = 1;")
            .expect("mark v1");
        // 同名但结构不兼容的 users 表会让 v2 的索引创建失败。
        conn.execute_batch("CREATE TABLE users (id TEXT PRIMARY KEY);")
            .expect("create conflicting users table");

        let err = apply(&mut conn).expect_err("v2 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            current_version(&conn).expect("version after failed migration"),
            1
        );
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('auth_tokens', 'settings')",
                [],
                |row| row.get(0),
            )
            .expect("count leftovers");
        assert_eq!(leftover, 0, "failed v2 must not leave tables behind");

        // 移除冲突对象后可以从版本 1 重试成功。
        conn.execute_batch("DROP TABLE users;")
            .expect("drop conflicting users table");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("version after retry"),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn v1_script_is_rerunnable_on_existing_tables() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("first pass");
        // 即使 user_version 丢失（例如外部工具重置），建表脚本仍可重放。
        conn.execute_batch(MIGRATION_V1).expect("second pass");
        assert_eq!(apply(&mut conn).expect("apply"), SCHEMA_VERSION);
    }
}
