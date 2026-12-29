//! 幂等 schema 迁移，版本记录在 SQLite 的 `PRAGMA user_version` 中。
//!
//! 约定：`user_version` 即“已应用到第几版”。版本 0 表示空库，`apply` 会按序补齐到
//! [`SCHEMA_VERSION`]；重复调用不会重复建表，也不会报错。

use rusqlite::Connection;

use crate::error::{StoreError, StoreResult};

/// 本 crate 支持的最高 schema 版本。
pub const SCHEMA_VERSION: u32 = 1;

/// 版本 1：初版全部表与索引。
const MIGRATION_V1: &str = include_str!("schema.sql");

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
    // PRAGMA 不支持参数绑定，这里写死字面量；升级版本时必须同步 SCHEMA_VERSION。
    debug_assert_eq!(SCHEMA_VERSION, 1, "同步更新 user_version 字面量");
    conn.execute_batch("PRAGMA user_version = 1;")?;
    Ok(SCHEMA_VERSION)
}

/// 应用版本 1：整个建表脚本在单个事务内执行，失败则整体回滚。
fn apply_v1(conn: &mut Connection) -> StoreResult<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(MIGRATION_V1)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_v1_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        assert_eq!(current_version(&conn).expect("fresh version"), 0);

        assert_eq!(apply(&mut conn).expect("apply v1"), SCHEMA_VERSION);
        assert_eq!(current_version(&conn).expect("version after apply"), 1);

        // 重复应用必须是无害的空操作。
        for _ in 0..3 {
            assert_eq!(apply(&mut conn).expect("re-apply"), SCHEMA_VERSION);
        }
        assert_eq!(current_version(&conn).expect("version after re-apply"), 1);

        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('sessions', 'messages', 'turns', 'run_events')",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(tables, 4);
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
                    supported: 1
                }
            ),
            "unexpected error: {err:?}"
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
