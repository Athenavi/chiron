//! 幂等 schema 迁移，版本记录在 SQLite 的 `PRAGMA user_version` 中。
//!
//! 约定：`user_version` 即“已应用到第几版”。版本 0 表示空库，`apply` 会按序补齐到
//! [`SCHEMA_VERSION`]；每个版本各自在一个事务中执行并推进版本号，重复调用不会重复建表，
//! 也不会报错。

use rusqlite::Connection;

use crate::error::{StoreError, StoreResult};

/// 本 crate 支持的最高 schema 版本。
pub const SCHEMA_VERSION: u32 = 3;

/// 版本 1：会话 / 消息 / 回合 / 运行事件。
const MIGRATION_V1: &str = include_str!("schema.sql");

/// 版本 2：账号 / 认证令牌摘要 / 设置。
const MIGRATION_V2: &str = include_str!("schema_v2.sql");

/// 版本 3 为 `users` 增加的列（列名、列定义）。
///
/// SQLite 的 `ALTER TABLE ADD COLUMN` 没有 `IF NOT EXISTS`，因此由 [`apply_v3`] 先读取
/// `PRAGMA table_info(users)` 再逐列补齐，使升级在版本号丢失或部分列已存在时仍可重放。
const V3_USER_COLUMNS: &[(&str, &str)] = &[
    ("name", "TEXT NOT NULL DEFAULT ''"),
    ("nickname", "TEXT NOT NULL DEFAULT ''"),
    ("role", "TEXT NOT NULL DEFAULT 'member'"),
    ("tenant_id", "INTEGER NOT NULL DEFAULT 1"),
    (
        "must_change_password",
        "INTEGER NOT NULL DEFAULT 0 CHECK (must_change_password IN (0, 1))",
    ),
];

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
    if current < 3 {
        apply_v3(conn)?;
    }
    // PRAGMA 不支持参数绑定，各版本迁移用写死的字面量推进版本号；升级版本时必须同步 SCHEMA_VERSION。
    debug_assert_eq!(SCHEMA_VERSION, 3, "同步更新 user_version 字面量");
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

/// 应用版本 3：为 `users` 补齐网关需要的显示名 / 角色 / 租户等列，并回填 v2 旧账号。
///
/// 整个升级（补列、回填、推进版本号）在单个事务内完成，失败则整体回滚。
fn apply_v3(conn: &mut Connection) -> StoreResult<()> {
    let tx = conn.transaction()?;
    let existing = {
        let mut stmt = tx.prepare("PRAGMA table_info(users)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // 列名与定义都是上面的内部常量，不包含调用方输入。
    for (column, definition) in V3_USER_COLUMNS {
        if !existing.iter().any(|name| name == column) {
            tx.execute_batch(&format!(
                "ALTER TABLE users ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    // v2 没有显示名/昵称：回填为邮箱（无邮箱时用户名），旧账号的角色与租户取列默认值。
    tx.execute_batch(
        "UPDATE users
         SET name = CASE WHEN email <> '' THEN email ELSE username END
         WHERE name = '';
         UPDATE users SET nickname = name WHERE nickname = '';",
    )?;
    tx.execute_batch("PRAGMA user_version = 3;")?;
    tx.commit()?;
    Ok(())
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
    use rusqlite::OptionalExtension;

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

    fn open_v2() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("apply v1 script");
        conn.execute_batch(MIGRATION_V2).expect("apply v2 script");
        conn.execute_batch("PRAGMA user_version = 2;")
            .expect("mark v2");
        conn
    }

    fn user_columns(conn: &Connection) -> Vec<String> {
        let mut stmt = conn.prepare("PRAGMA table_info(users)").expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("query columns")
            .map(|row| row.expect("column name"))
            .collect()
    }

    #[test]
    fn upgrades_v2_users_with_gateway_defaults_and_keeps_credentials() {
        let mut conn = open_v2();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('email-user', 'alice@example.com', 'alice', '$argon2id$hash', 10, 20);
             INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('username-user', '', 'Bob', NULL, 30, 40);
             INSERT INTO auth_tokens (token_hash, user_id, created_at, expires_at)
                 VALUES ('digest', 'email-user', 50, 60);",
        )
        .expect("seed v2 rows");

        assert_eq!(apply(&mut conn).expect("upgrade"), 3);
        assert_eq!(current_version(&conn).expect("version"), 3);
        let columns = user_columns(&conn);
        for column in [
            "name",
            "nickname",
            "role",
            "tenant_id",
            "must_change_password",
        ] {
            assert!(columns.iter().any(|name| name == column), "{column}");
        }

        let alice: (String, String, String, i64, i64, Option<String>) = conn
            .query_row(
                "SELECT name, nickname, role, tenant_id, must_change_password, password_hash
                 FROM users WHERE id = 'email-user'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("read upgraded alice");
        assert_eq!(alice.0, "alice@example.com");
        assert_eq!(alice.1, "alice@example.com");
        assert_eq!(alice.2, "member");
        assert_eq!(alice.3, 1);
        assert_eq!(alice.4, 0);
        assert_eq!(alice.5.as_deref(), Some("$argon2id$hash"));

        let bob: (String, String, String) = conn
            .query_row(
                "SELECT name, nickname, role FROM users WHERE id = 'username-user'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read upgraded bob");
        assert_eq!(
            bob,
            ("Bob".to_owned(), "Bob".to_owned(), "member".to_owned())
        );
        let digest: Option<String> = conn
            .query_row(
                "SELECT token_hash FROM auth_tokens WHERE user_id = 'email-user'",
                [],
                |row| row.get(0),
            )
            .optional()
            .expect("read token");
        assert_eq!(digest.as_deref(), Some("digest"));
    }

    #[test]
    fn v3_upgrade_can_be_replayed_without_duplicating_columns() {
        let mut conn = open_v2();
        conn.execute(
            "INSERT INTO users (id, email, username, created_at, updated_at)
             VALUES ('u1', 'u1@example.com', '', 1, 2)",
            [],
        )
        .expect("seed v2 user");
        assert_eq!(apply(&mut conn).expect("first upgrade"), 3);
        let columns_before = user_columns(&conn);

        // 模拟版本号丢失后重放迁移：补列步骤必须逐列判断，不能因列已存在而失败。
        conn.execute_batch("PRAGMA user_version = 2;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay"), 3);
        assert_eq!(user_columns(&conn), columns_before);
        let name: String = conn
            .query_row("SELECT name FROM users WHERE id = 'u1'", [], |row| {
                row.get(0)
            })
            .expect("read user");
        assert_eq!(name, "u1@example.com");
    }

    #[test]
    fn failed_v3_migration_rolls_back_columns_and_version() {
        let mut conn = open_v2();
        conn.execute(
            "INSERT INTO users (id, email, username, created_at, updated_at)
             VALUES ('u1', 'u1@example.com', '', 1, 2)",
            [],
        )
        .expect("seed v2 user");
        conn.execute_batch(
            "CREATE TRIGGER block_user_updates BEFORE UPDATE ON users
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .expect("create blocking trigger");

        let err = apply(&mut conn).expect_err("backfill must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 2);
        let columns = user_columns(&conn);
        assert!(
            !columns.iter().any(|name| name == "name"),
            "failed v3 must not leave columns behind: {columns:?}"
        );

        conn.execute_batch("DROP TRIGGER block_user_updates;")
            .expect("drop trigger");
        assert_eq!(apply(&mut conn).expect("retry"), 3);
        let name: String = conn
            .query_row("SELECT name FROM users WHERE id = 'u1'", [], |row| {
                row.get(0)
            })
            .expect("read backfilled user");
        assert_eq!(name, "u1@example.com");
    }
}
