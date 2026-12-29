//! `migrate`：打开/创建 SQLite 数据库并幂等执行迁移。
//!
//! 只做迁移与版本确认：不构造 `AppState`，因此不会恢复遗留的 `running` 回合，也不会创建
//! 本地 owner、令牌或任何配置文件。回合恢复是 `serve` 启动时构造持久化状态的副作用。

use std::fmt;
use std::path::{Path, PathBuf};

use chiron_store::SqliteStore;

use crate::error::CliError;

/// `migrate` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrateReport {
    /// SQLite 数据库文件路径（`<data_dir>/chiron.db`）。
    pub database_path: PathBuf,
    /// 迁移后的 schema 版本。
    pub schema_version: u32,
}

impl fmt::Display for MigrateReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "database: {}\nschema version: {}",
            self.database_path.display(),
            self.schema_version
        )
    }
}

/// 打开或创建 `<data_dir>/chiron.db`，执行幂等迁移并返回路径与 schema 版本。
///
/// 行为约定：
/// - `SqliteStore::open` 会创建缺失的目录并自动迁移；随后显式调用
///   [`SqliteStore::migrate`] 再次确认，重复调用是幂等的；
/// - 不构造 `AppState`，因此不会恢复遗留的 `running` 回合；恢复只在 `serve` 启动时由
///   `AppState::with_sqlite_store` 执行（把 `running` 标记为 `failed`，不会续跑）；
/// - 不创建账号、令牌或配置文件；除 SQLite 数据库及其 WAL/SHM 伴随文件外不写任何文件。
pub fn run_migrate(data_dir: &Path) -> Result<MigrateReport, CliError> {
    let database_path = crate::database_path(data_dir);
    let store = SqliteStore::open(&database_path).map_err(|error| {
        CliError::runtime(format!(
            "failed to open or migrate SQLite database '{}': {error}",
            database_path.display()
        ))
    })?;
    let schema_version = store.migrate().map_err(|error| {
        CliError::runtime(format!(
            "failed to migrate SQLite database '{}': {error}",
            database_path.display()
        ))
    })?;
    Ok(MigrateReport {
        database_path,
        schema_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_is_idempotent_and_reports_the_current_schema_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("nested").join("data");
        let expected_path = crate::database_path(&data_dir);

        let first = run_migrate(&data_dir).expect("first migrate");
        assert_eq!(first.database_path, expected_path);
        assert_eq!(first.schema_version, chiron_store::SCHEMA_VERSION);
        assert!(expected_path.is_file());
        let rendered = first.to_string();
        assert!(rendered.contains(&expected_path.display().to_string()));
        assert!(rendered.contains(&format!("schema version: {}", chiron_store::SCHEMA_VERSION)));

        let second = run_migrate(&data_dir).expect("second migrate");
        assert_eq!(second, first);
        assert_eq!(second.to_string(), rendered);

        let store = SqliteStore::open(&expected_path).expect("reopen");
        assert_eq!(
            store.schema_version().expect("schema version"),
            chiron_store::SCHEMA_VERSION
        );
    }

    #[test]
    fn migrate_creates_no_users_and_does_not_recover_running_turns() {
        use chiron_gateway::config::LOCAL_OWNER_EMAIL;
        use chiron_store::{NewMessage, NewSession, NewTurn, SessionScope, TurnStatus};

        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let scope = SessionScope::new("usr_cli_migrate_test", 1);
        let (session_id, turn_id) = {
            let store = SqliteStore::open(crate::database_path(&data_dir)).expect("seed store");
            let session = store
                .create_session(NewSession::new(scope.clone(), "pending turn"))
                .expect("seed session");
            store
                .append_message_for(&scope, &session.id, NewMessage::new("user", "hello"))
                .expect("seed message");
            let turn = store
                .create_turn_for(&scope, &session.id, NewTurn::new().with_id("turn_cli_test"))
                .expect("seed running turn");
            assert_eq!(turn.status, TurnStatus::Running);
            (session.id, turn.id)
        };

        for _ in 0..2 {
            let report = run_migrate(&data_dir).expect("migrate");
            assert_eq!(report.schema_version, chiron_store::SCHEMA_VERSION);
        }

        let store = SqliteStore::open(crate::database_path(&data_dir)).expect("reopen");
        let turns = store
            .list_turns_for(&scope, &session_id)
            .expect("list turns");
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].id, turn_id);
        assert_eq!(turns[0].status, TurnStatus::Running);
        assert_eq!(turns[0].error, None);
        assert!(
            store
                .find_user_by_email(LOCAL_OWNER_EMAIL)
                .expect("find owner")
                .is_none(),
            "migrate must not create the local owner"
        );
    }
}
