//! 账号、认证令牌摘要与设置的集成测试：v1→v2 升级、CRUD、令牌生命周期、设置与约束。

use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use chiron_store::{
    NewAuthToken, NewMessage, NewUser, SCHEMA_VERSION, SqliteStore, StoreError, TurnStatus,
    UserUpdate, new_id, now_ms,
};
use rusqlite::{Connection, params};
use serde_json::json;

/// 时间戳步进：大于 Windows 上 `SystemTime` 的最粗粒度（约 15.6ms），保证相邻写入时间戳不同。
const TICK: Duration = Duration::from_millis(20);

fn new_store() -> SqliteStore {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(
        store.schema_version().expect("schema version"),
        SCHEMA_VERSION
    );
    store
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("chiron-store-account-{label}-{}", new_id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn pragma_user_version(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version")
}

#[test]
fn fresh_database_migrates_to_latest_and_is_idempotent() {
    let dir = temp_dir("fresh");
    let path = dir.join("chiron.db");
    {
        let store = SqliteStore::open(&path).expect("open store");
        // v6 起包含系统通知表（后续领域还会继续追加迁移）；PRAGMA 版本须与常量一致。
        const {
            assert!(SCHEMA_VERSION >= 6);
        }
        assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
        for _ in 0..3 {
            assert_eq!(store.migrate().expect("migrate"), SCHEMA_VERSION);
        }
        store
            .create_user(NewUser::new("fresh@example.com", ""))
            .expect("create user");
    }

    let conn = Connection::open(&path).expect("reopen raw");
    assert_eq!(pragma_user_version(&conn), i64::from(SCHEMA_VERSION));

    let tables: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name IN
                     ('sessions', 'messages', 'turns', 'run_events',
                      'users', 'auth_tokens', 'settings', 'user_preferences')
                 ORDER BY name",
            )
            .expect("prepare table query");
        stmt.query_map([], |row| row.get(0))
            .expect("query tables")
            .map(|row| row.expect("table name"))
            .collect()
    };
    assert_eq!(
        tables,
        vec![
            "auth_tokens",
            "messages",
            "run_events",
            "sessions",
            "settings",
            "turns",
            "user_preferences",
            "users"
        ]
    );

    let indexes: Vec<String> = {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index' AND name IN
                     ('idx_users_email', 'idx_users_username', 'idx_users_created_at',
                      'idx_auth_tokens_user_id', 'idx_auth_tokens_expires_at')
                 ORDER BY name",
            )
            .expect("prepare index query");
        stmt.query_map([], |row| row.get(0))
            .expect("query indexes")
            .map(|row| row.expect("index name"))
            .collect()
    };
    assert_eq!(
        indexes,
        vec![
            "idx_auth_tokens_expires_at",
            "idx_auth_tokens_user_id",
            "idx_users_created_at",
            "idx_users_email",
            "idx_users_username"
        ]
    );

    let user_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM users WHERE email = 'fresh@example.com'",
            [],
            |row| row.get(0),
        )
        .expect("count users");
    assert_eq!(user_count, 1);

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[allow(deprecated)]
fn v1_database_upgrades_to_latest_and_keeps_existing_data() {
    const V1_SCHEMA: &str = include_str!("../src/schema.sql");
    let dir = temp_dir("v1-upgrade");
    let path = dir.join("chiron.db");

    {
        let conn = Connection::open(&path).expect("create v1 db");
        conn.execute_batch(V1_SCHEMA).expect("apply v1 schema");
        conn.execute_batch(
            "INSERT INTO sessions (id, title, model, created_at, updated_at, archived)
                 VALUES ('s-old', 'old title', 'm-old', 100, 200, 0);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
                 VALUES ('m-old', 's-old', 1, 'user', 'hello v1', 150, '{\"v\":1}');
             INSERT INTO turns (id, session_id, status, started_at, finished_at, error, model,
                                input_tokens, output_tokens)
                 VALUES ('t-old', 's-old', 'completed', 160, 190, NULL, 'm-old', 5, 7);
             INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
                 VALUES ('s-old', 't-old', 'run_event', '{\"ok\":true}', 170);
             PRAGMA user_version = 1;",
        )
        .expect("seed v1 rows");
    }

    let store = SqliteStore::open(&path).expect("upgrade on open");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    assert_eq!(store.migrate().expect("migrate again"), SCHEMA_VERSION);

    let session = store
        .get_session("s-old")
        .expect("get session")
        .expect("old session exists");
    assert_eq!(session.title, "old title");
    assert_eq!(session.model.as_deref(), Some("m-old"));
    assert_eq!((session.created_at, session.updated_at), (100, 200));
    assert_eq!(session.owner_id, None);
    assert_eq!(session.tenant_id, None);

    let messages = store.list_messages("s-old").expect("old messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, "m-old");
    assert_eq!(messages[0].content, "hello v1");
    assert_eq!(messages[0].metadata.as_deref(), Some("{\"v\":1}"));

    let turns = store.list_turns("s-old").expect("old turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, "t-old");
    assert_eq!(turns[0].status, TurnStatus::Completed);
    assert_eq!(turns[0].input_tokens, Some(5));
    assert_eq!(turns[0].output_tokens, Some(7));

    let events = store.list_events_after("s-old", 0, -1).expect("old events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "run_event");
    assert_eq!(events[0].payload, "{\"ok\":true}");

    // 升级后的库可以同时使用新表与旧表。
    let user = store
        .create_user(NewUser::new("upgraded@example.com", "Upgraded"))
        .expect("new user");
    let token = store
        .issue_token(NewAuthToken::new(
            &user.id,
            "upgrade-digest",
            now_ms() + 60_000,
        ))
        .expect("new token");
    let setting = store
        .set_setting("theme", json!({"mode": "dark"}))
        .expect("new setting");
    store
        .append_message("s-old", NewMessage::new("user", "after upgrade"))
        .expect("append to old session");
    assert_eq!(store.list_messages("s-old").expect("messages").len(), 2);

    drop(store);
    let conn = Connection::open(&path).expect("reopen raw");
    assert_eq!(pragma_user_version(&conn), i64::from(SCHEMA_VERSION));
    let user_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM users WHERE id = ?1 AND email = 'upgraded@example.com'",
            params![user.id],
            |row| row.get(0),
        )
        .expect("count upgraded users");
    assert_eq!(user_count, 1);
    let token_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM auth_tokens WHERE token_hash = ?1 AND user_id = ?2",
            params![token.token_hash, token.user_id],
            |row| row.get(0),
        )
        .expect("count upgraded tokens");
    assert_eq!(token_count, 1);
    let stored: (String, i64) = conn
        .query_row(
            "SELECT value, updated_at FROM settings WHERE \"key\" = 'theme'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("stored setting");
    assert_eq!(
        stored.0,
        serde_json::to_string(&setting.value).expect("setting json")
    );
    assert_eq!(stored.1, setting.updated_at);

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn accounts_tokens_and_settings_persist_across_reopen() {
    let dir = temp_dir("reopen");
    let path = dir.join("chiron.db");
    let user_id;
    let expires_at;
    {
        let store = SqliteStore::open(&path).expect("open store");
        let user = store
            .create_user(NewUser::new("persist@example.com", "persist").with_password_hash("hash"))
            .expect("create user");
        user_id = user.id.clone();
        expires_at = now_ms() + 3_600_000;
        store
            .issue_token(NewAuthToken::new(&user.id, "digest-persist", expires_at))
            .expect("issue token");
        store
            .set_setting("ui.locale", json!("zh-CN"))
            .expect("set setting");
    }

    let store = SqliteStore::open(&path).expect("reopen store");
    assert_eq!(store.migrate().expect("migrate"), SCHEMA_VERSION);
    let user = store
        .get_user(&user_id)
        .expect("get user")
        .expect("persisted user");
    assert_eq!(user.email, "persist@example.com");
    assert_eq!(user.password_hash.as_deref(), Some("hash"));
    assert_eq!(
        store
            .find_user_by_identifier("PERSIST@EXAMPLE.COM")
            .expect("find user")
            .map(|user| user.id),
        Some(user_id.clone())
    );
    let now = now_ms();
    assert!(now < expires_at);
    assert_eq!(
        store
            .find_valid_token("digest-persist", now)
            .expect("find token")
            .map(|token| token.user_id),
        Some(user_id.clone())
    );
    assert_eq!(
        store
            .get_setting("ui.locale")
            .expect("get setting")
            .map(|setting| setting.value),
        Some(json!("zh-CN"))
    );

    // 删除用户级联删除令牌，设置不受影响。
    assert!(store.delete_user(&user_id).expect("delete user"));
    assert_eq!(
        store
            .find_valid_token("digest-persist", now)
            .expect("token after cascade"),
        None
    );
    assert_eq!(
        store
            .get_setting("ui.locale")
            .expect("setting after user delete")
            .map(|setting| setting.value),
        Some(json!("zh-CN"))
    );

    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v2_database_upgrades_to_v3_with_gateway_user_defaults() {
    const V1_SCHEMA: &str = include_str!("../src/schema.sql");
    const V2_SCHEMA: &str = include_str!("../src/schema_v2.sql");
    let dir = temp_dir("v2-upgrade");
    let path = dir.join("chiron.db");
    {
        let conn = Connection::open(&path).expect("create v2 db");
        conn.execute_batch(V1_SCHEMA).expect("apply v1 schema");
        conn.execute_batch(V2_SCHEMA).expect("apply v2 schema");
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('legacy', 'legacy@example.com', 'legacy', '$argon2id$legacy', 100, 200);
             PRAGMA user_version = 2;",
        )
        .expect("seed v2 rows");
    }

    let store = SqliteStore::open(&path).expect("upgrade on open");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    let user = store
        .get_user("legacy")
        .expect("get upgraded user")
        .expect("legacy user exists");
    assert_eq!(user.email, "legacy@example.com");
    assert_eq!(user.username, "legacy");
    assert_eq!(user.name, "legacy@example.com");
    assert_eq!(user.nickname, "legacy@example.com");
    assert_eq!(user.role, "member");
    assert_eq!(user.tenant_id, 1);
    assert!(!user.must_change_password);
    assert!(user.password_set());
    assert_eq!(user.password_hash.as_deref(), Some("$argon2id$legacy"));
    assert_eq!(
        store
            .find_user_by_email("LEGACY@example.com")
            .expect("find by email")
            .map(|user| user.id),
        Some("legacy".to_owned())
    );
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn gateway_user_fields_roundtrip_update_and_persist() {
    let dir = temp_dir("gateway-fields");
    let path = dir.join("chiron.db");
    let user_id;
    {
        let store = SqliteStore::open(&path).expect("open store");
        let created = store
            .create_user(
                NewUser::new(" Alice@Example.com ", "Alice")
                    .with_name("Alice Cooper")
                    .with_nickname("Ali")
                    .with_role("admin")
                    .with_tenant_id(7)
                    .with_must_change_password(true)
                    .with_password_hash("$argon2id$opaque"),
            )
            .expect("create user");
        assert_eq!(created.email, "alice@example.com");
        assert_eq!(created.username, "alice");
        assert_eq!(created.name, "Alice Cooper");
        assert_eq!(created.nickname, "Ali");
        assert_eq!(created.role, "admin");
        assert_eq!(created.tenant_id, 7);
        assert!(created.must_change_password);
        assert!(created.password_set());
        user_id = created.id.clone();

        let defaults = store
            .create_user(NewUser::new("bob@example.com", ""))
            .expect("create default user");
        assert_eq!(defaults.name, "bob@example.com");
        assert_eq!(defaults.nickname, "bob@example.com");
        assert_eq!(defaults.role, "member");
        assert_eq!(defaults.tenant_id, 1);
        assert!(!defaults.must_change_password);
        assert!(!defaults.password_set());

        let only_username = store
            .create_user(NewUser::new("", "Carol").with_password_hash("hash"))
            .expect("create username-only user");
        assert_eq!(only_username.name, "carol");
        assert_eq!(only_username.nickname, "carol");
        assert!(only_username.password_set());

        assert!(matches!(
            store.create_user(NewUser::new("x@example.com", "").with_tenant_id(0)),
            Err(StoreError::InvalidInput(_))
        ));

        let updated = store
            .update_user(
                &created.id,
                UserUpdate::new()
                    .with_name("Alice Updated")
                    .with_role("owner")
                    .with_tenant_id(9)
                    .with_must_change_password(false),
            )
            .expect("update gateway fields");
        assert_eq!(updated.name, "Alice Updated");
        assert_eq!(updated.nickname, "Ali");
        assert_eq!(updated.role, "owner");
        assert_eq!(updated.tenant_id, 9);
        assert!(!updated.must_change_password);
        assert_eq!(updated.password_hash.as_deref(), Some("$argon2id$opaque"));
        assert!(updated.password_set());

        assert!(matches!(
            store.update_user(&created.id, UserUpdate::new().with_tenant_id(0)),
            Err(StoreError::InvalidInput(_))
        ));
        assert_eq!(
            store
                .find_user_by_email("ALICE@EXAMPLE.COM")
                .expect("find by email")
                .map(|user| user.id),
            Some(created.id.clone())
        );
        assert_eq!(
            store
                .find_user_by_email("alice")
                .expect("username is not email"),
            None
        );

        // 用户名可以长得像别人的邮箱，但 find_user_by_email 只认邮箱列。
        let impostor = store
            .create_user(NewUser::new("", "alice@example.com"))
            .expect("username-only impostor");
        assert_ne!(impostor.id, created.id);
        assert_eq!(
            store
                .find_user_by_email("alice@example.com")
                .expect("email owner still wins")
                .map(|user| user.id),
            Some(created.id.clone())
        );
    }

    let store = SqliteStore::open(&path).expect("reopen store");
    let user = store
        .get_user(&user_id)
        .expect("get persisted user")
        .expect("user exists");
    assert_eq!(user.name, "Alice Updated");
    assert_eq!(user.nickname, "Ali");
    assert_eq!(user.role, "owner");
    assert_eq!(user.tenant_id, 9);
    assert!(!user.must_change_password);
    assert!(user.password_set());
    assert_eq!(user.password_hash.as_deref(), Some("$argon2id$opaque"));
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn users_create_read_find_and_paginate_case_insensitively() {
    let store = new_store();
    let alice = store
        .create_user(
            NewUser::new(" Alice@Example.COM ", " Alice ").with_password_hash("$argon2id$opaque"),
        )
        .expect("create alice");
    assert_eq!(alice.email, "alice@example.com");
    assert_eq!(alice.username, "alice");
    assert_eq!(alice.password_hash.as_deref(), Some("$argon2id$opaque"));
    assert_eq!(alice.created_at, alice.updated_at);
    assert!(!alice.id.is_empty());

    assert_eq!(
        store.get_user(&alice.id).expect("get user"),
        Some(alice.clone())
    );
    assert_eq!(store.get_user("missing").expect("get missing"), None);
    assert_eq!(store.get_user("").expect("get blank"), None);

    // 大小写不敏感；写入后邮箱与用户名都是规范化的小写形式。
    for needle in [
        "alice@example.com",
        "ALICE@EXAMPLE.COM",
        "  Alice@Example.com  ",
    ] {
        assert_eq!(
            store
                .find_user_by_identifier(needle)
                .expect("find by email"),
            Some(alice.clone()),
            "needle {needle:?}"
        );
    }
    for needle in ["alice", "ALICE", " alice "] {
        assert_eq!(
            store
                .find_user_by_identifier(needle)
                .expect("find by username"),
            Some(alice.clone()),
            "needle {needle:?}"
        );
    }
    assert_eq!(
        store.find_user_by_identifier("bob").expect("find missing"),
        None
    );
    assert_eq!(
        store.find_user_by_identifier("   ").expect("find blank"),
        None
    );
    assert_eq!(store.find_user_by_identifier("").expect("find empty"), None);

    // 只填邮箱或只填用户名都可以。
    let only_email = store
        .create_user(NewUser::new("carol@example.com", ""))
        .expect("email-only user");
    let only_username = store
        .create_user(NewUser::new("", "Bob"))
        .expect("username-only user");
    assert_eq!(only_email.email, "carol@example.com");
    assert_eq!(only_email.username, "");
    assert!(only_email.password_hash.is_none());
    assert_eq!(only_username.email, "");
    assert_eq!(only_username.username, "bob");
    assert_eq!(
        store
            .find_user_by_identifier("CAROL@example.com")
            .expect("find email-only")
            .map(|user| user.id),
        Some(only_email.id.clone())
    );
    assert_eq!(
        store
            .find_user_by_identifier("BOB")
            .expect("find username-only")
            .map(|user| user.id),
        Some(only_username.id.clone())
    );

    // 重复的邮箱 / 用户名（大小写不同）与重复 id 都被唯一约束拒绝。
    let duplicate_email = store.create_user(NewUser::new("ALICE@example.COM", "other"));
    assert!(
        matches!(duplicate_email, Err(StoreError::Sqlite(_))),
        "{duplicate_email:?}"
    );
    let duplicate_username = store.create_user(NewUser::new("other@example.com", "ALICE"));
    assert!(
        matches!(duplicate_username, Err(StoreError::Sqlite(_))),
        "{duplicate_username:?}"
    );
    let duplicate_id =
        store.create_user(NewUser::new("dave@example.com", "").with_id(alice.id.clone()));
    assert!(
        matches!(duplicate_id, Err(StoreError::Sqlite(_))),
        "{duplicate_id:?}"
    );

    // 空标识 / 空白 id / 空白口令哈希是非法输入。
    let no_identifiers = store.create_user(NewUser::new("  ", "\t"));
    assert!(matches!(no_identifiers, Err(StoreError::InvalidInput(_))));
    let empty_identifiers = store.create_user(NewUser::new("", ""));
    assert!(matches!(
        empty_identifiers,
        Err(StoreError::InvalidInput(_))
    ));
    let blank_id = store.create_user(NewUser::new("dave@example.com", "").with_id(" "));
    assert!(matches!(blank_id, Err(StoreError::InvalidInput(_))));
    let blank_hash =
        store.create_user(NewUser::new("dave@example.com", "").with_password_hash("  "));
    assert!(matches!(blank_hash, Err(StoreError::InvalidInput(_))));

    // 上述失败的创建都没有留下用户。
    assert_eq!(store.list_users(-1, 0).expect("list users").len(), 3);

    // 列表按创建时间升序（同毫秒按 id 升序），分页稳定。
    let all = store.list_users(-1, 0).expect("list all users");
    assert_eq!(
        all.iter().map(|user| user.id.as_str()).collect::<Vec<_>>(),
        vec![
            alice.id.as_str(),
            only_email.id.as_str(),
            only_username.id.as_str()
        ]
    );
    let first = store.list_users(2, 0).expect("first page");
    let second = store.list_users(2, 2).expect("second page");
    assert_eq!(first.len(), 2);
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].id, alice.id);
    assert_eq!(first[1].id, only_email.id);
    assert_eq!(second[0].id, only_username.id);
    assert!(store.list_users(2, 10).expect("past end").is_empty());
    assert!(store.list_users(0, 0).expect("zero limit").is_empty());
    assert!(matches!(
        store.list_users(-2, 0),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.list_users(10, -1),
        Err(StoreError::InvalidInput(_))
    ));

    // 非 ASCII 标识也按 Unicode 小写规则折叠。
    let unicode = store
        .create_user(NewUser::new("ÜSER@Example.com", "Zoë"))
        .expect("create unicode user");
    assert_eq!(unicode.email, "üser@example.com");
    assert_eq!(unicode.username, "zoë");
    assert_eq!(
        store
            .find_user_by_identifier("ÜSER@example.com")
            .expect("find unicode email")
            .map(|user| user.id),
        Some(unicode.id.clone())
    );
    let duplicate_unicode = store.create_user(NewUser::new("üser@example.com", "other"));
    assert!(
        matches!(duplicate_unicode, Err(StoreError::Sqlite(_))),
        "{duplicate_unicode:?}"
    );
}

#[test]
fn users_update_delete_and_identifier_invariants() {
    let store = new_store();
    let alice = store
        .create_user(NewUser::new("alice@example.com", "alice").with_password_hash("hash-v1"))
        .expect("create alice");
    let bob = store
        .create_user(NewUser::new("bob@example.com", ""))
        .expect("create bob");
    thread::sleep(TICK);

    let updated = store
        .update_user(
            &alice.id,
            UserUpdate::new()
                .with_email("Alice.New@Example.com")
                .with_username("")
                .with_password_hash("hash-v2"),
        )
        .expect("update alice");
    assert_eq!(updated.email, "alice.new@example.com");
    assert_eq!(updated.username, "");
    assert_eq!(updated.password_hash.as_deref(), Some("hash-v2"));
    assert_eq!(updated.created_at, alice.created_at);
    assert!(updated.updated_at > alice.updated_at);
    assert_eq!(
        store.get_user(&alice.id).expect("get updated"),
        Some(updated.clone())
    );
    assert_eq!(
        store
            .find_user_by_identifier("ALICE.NEW@example.com")
            .expect("find updated email")
            .map(|user| user.id),
        Some(alice.id.clone())
    );
    assert_eq!(
        store
            .find_user_by_identifier("alice")
            .expect("old username no longer matches"),
        None
    );

    // 只改用户名：邮箱与口令保持不变。
    let renamed = store
        .update_user(&alice.id, UserUpdate::new().with_username("Alice2"))
        .expect("rename alice");
    assert_eq!(renamed.email, "alice.new@example.com");
    assert_eq!(renamed.username, "alice2");
    assert_eq!(renamed.password_hash.as_deref(), Some("hash-v2"));

    // 清除口令后账号不可口令登录。
    let cleared = store
        .update_user(&alice.id, UserUpdate::new().clear_password_hash())
        .expect("clear password hash");
    assert_eq!(cleared.password_hash, None);

    // 不能把邮箱与用户名同时清空；空口令哈希非法。
    let no_identifiers = store.update_user(
        &alice.id,
        UserUpdate::new().with_email("").with_username(" "),
    );
    assert!(matches!(no_identifiers, Err(StoreError::InvalidInput(_))));
    let blank_hash = store.update_user(&alice.id, UserUpdate::new().with_password_hash(" "));
    assert!(matches!(blank_hash, Err(StoreError::InvalidInput(_))));

    // 与既有用户重复的标识被拒绝，原记录不变。
    let duplicate = store.update_user(
        &bob.id,
        UserUpdate::new().with_email("ALICE.NEW@example.com"),
    );
    assert!(
        matches!(duplicate, Err(StoreError::Sqlite(_))),
        "{duplicate:?}"
    );
    let bob_after = store
        .get_user(&bob.id)
        .expect("get bob")
        .expect("bob exists");
    assert_eq!(bob_after.email, "bob@example.com");
    assert_eq!(bob_after.updated_at, bob.updated_at);
    let alice_after = store
        .get_user(&alice.id)
        .expect("get alice")
        .expect("alice exists");
    assert_eq!(alice_after.email, "alice.new@example.com");
    assert_eq!(alice_after.username, "alice2");
    assert_eq!(alice_after.password_hash, None);

    // 更新不存在的用户是 NotFound。
    let missing = store.update_user("missing", UserUpdate::new().with_email("x@example.com"));
    assert!(matches!(missing, Err(StoreError::NotFound { .. })));

    // 删除返回是否确实删除，二次删除为 false。
    assert!(store.delete_user(&bob.id).expect("delete bob"));
    assert!(!store.delete_user(&bob.id).expect("delete bob again"));
    assert!(store.get_user(&bob.id).expect("get deleted").is_none());
    assert_eq!(
        store
            .find_user_by_identifier("bob@example.com")
            .expect("find deleted"),
        None
    );
    assert!(!store.delete_user("missing").expect("delete missing"));
}

#[test]
fn tokens_issue_find_expire_revoke_cleanup_and_cascade() {
    let store = new_store();
    let user = store
        .create_user(NewUser::new("token@example.com", ""))
        .expect("create user");
    let now = now_ms();
    let expires_at = now + 60_000;
    let token = store
        .issue_token(NewAuthToken::new(&user.id, "digest-a", expires_at))
        .expect("issue token");
    assert_eq!(token.token_hash, "digest-a");
    assert_eq!(token.user_id, user.id);
    assert!(token.created_at >= now && token.created_at < expires_at);
    assert_eq!(token.expires_at, expires_at);

    // 有效期内可查到；到期瞬间即失效。
    assert_eq!(
        store.find_valid_token("digest-a", now).expect("valid now"),
        Some(token.clone())
    );
    assert_eq!(
        store
            .find_valid_token("digest-a", expires_at - 1)
            .expect("last valid millisecond"),
        Some(token.clone())
    );
    assert_eq!(
        store
            .find_valid_token("digest-a", expires_at)
            .expect("expired at boundary"),
        None
    );
    assert_eq!(
        store
            .find_valid_token("digest-a", expires_at + 1)
            .expect("expired after boundary"),
        None
    );
    assert_eq!(
        store.find_valid_token("missing", now).expect("missing"),
        None
    );
    assert_eq!(store.find_valid_token("  ", now).expect("blank hash"), None);

    // 重复摘要、空白参数、已过期时间与不存在的用户都被拒绝。
    let duplicate = store.issue_token(NewAuthToken::new(&user.id, "digest-a", now + 60_000));
    assert!(
        matches!(duplicate, Err(StoreError::Sqlite(_))),
        "{duplicate:?}"
    );
    let blank_hash = store.issue_token(NewAuthToken::new(&user.id, " ", now + 60_000));
    assert!(matches!(blank_hash, Err(StoreError::InvalidInput(_))));
    let blank_user = store.issue_token(NewAuthToken::new(" ", "digest-b", now + 60_000));
    assert!(matches!(blank_user, Err(StoreError::InvalidInput(_))));
    let past = store.issue_token(NewAuthToken::new(&user.id, "digest-past", now_ms()));
    assert!(matches!(past, Err(StoreError::InvalidInput(_))));
    let orphan = store.issue_token(NewAuthToken::new(
        "missing-user",
        "digest-orphan",
        now + 60_000,
    ));
    assert!(matches!(orphan, Err(StoreError::Sqlite(_))), "{orphan:?}");
    assert_eq!(
        store
            .find_valid_token("digest-orphan", now)
            .expect("orphan token not stored"),
        None
    );

    // 撤销返回此前是否存在；撤销后查不到。
    store
        .issue_token(NewAuthToken::new(&user.id, "digest-short", now + 1_000))
        .expect("issue short token");
    assert!(store.revoke_token("digest-short").expect("revoke"));
    assert!(!store.revoke_token("digest-short").expect("revoke again"));
    assert!(!store.revoke_token("never-issued").expect("revoke missing"));
    assert_eq!(
        store
            .find_valid_token("digest-short", now)
            .expect("revoked token"),
        None
    );

    // 清理只删除已过期记录。
    let long = store
        .issue_token(NewAuthToken::new(&user.id, "digest-long", now + 60_000))
        .expect("issue long token");
    store
        .issue_token(NewAuthToken::new(&user.id, "digest-expiring", now + 2_000))
        .expect("issue expiring token");
    assert_eq!(
        store
            .cleanup_expired_tokens(now + 1_500)
            .expect("cleanup before expiry"),
        0
    );
    assert_eq!(
        store
            .cleanup_expired_tokens(now + 2_000)
            .expect("cleanup at expiry"),
        1
    );
    assert_eq!(
        store
            .cleanup_expired_tokens(now + 2_000)
            .expect("cleanup idempotent"),
        0
    );
    assert_eq!(
        store
            .find_valid_token("digest-expiring", now)
            .expect("expired token deleted"),
        None
    );
    assert_eq!(
        store
            .find_valid_token("digest-long", now)
            .expect("long token still valid"),
        Some(long.clone())
    );

    // 删除用户级联删除其令牌。
    assert!(store.delete_user(&user.id).expect("delete user"));
    assert_eq!(
        store
            .find_valid_token("digest-a", now)
            .expect("cascade digest-a"),
        None
    );
    assert_eq!(
        store
            .find_valid_token("digest-long", now)
            .expect("cascade digest-long"),
        None
    );
    assert_eq!(
        store
            .cleanup_expired_tokens(now + 120_000)
            .expect("no tokens left after cascade"),
        0
    );
}

#[test]
fn settings_get_set_overwrite_delete_list_and_validation() {
    let store = new_store();
    assert!(store.get_setting("theme").expect("get missing").is_none());

    let first = store
        .set_setting("theme", json!({"mode": "dark", "scale": 1.25}))
        .expect("set theme");
    assert_eq!(first.key, "theme");
    assert_eq!(first.value, json!({"mode": "dark", "scale": 1.25}));
    assert_eq!(
        store.get_setting("theme").expect("get theme"),
        Some(first.clone())
    );
    assert!(store.get_setting("").expect("get blank key").is_none());

    thread::sleep(TICK);
    let second = store
        .set_setting("theme", json!("light"))
        .expect("overwrite theme");
    assert_eq!(second.value, json!("light"));
    assert!(second.updated_at > first.updated_at);
    assert_eq!(
        store
            .get_setting("theme")
            .expect("get overwritten")
            .map(|setting| setting.value),
        Some(json!("light"))
    );

    // 任意 JSON 值（null / 数组 / 字符串）都可往返。
    store
        .set_setting("null", serde_json::Value::Null)
        .expect("set null");
    store
        .set_setting("array", json!([1, "two", {"three": 3}]))
        .expect("set array");
    assert_eq!(
        store
            .get_setting("null")
            .expect("get null")
            .map(|setting| setting.value),
        Some(serde_json::Value::Null)
    );
    assert_eq!(
        store
            .get_setting("array")
            .expect("get array")
            .map(|setting| setting.value),
        Some(json!([1, "two", {"three": 3}]))
    );

    // 键区分大小写并按原样保存。
    store
        .set_setting("Theme", json!("upper"))
        .expect("set Theme");
    assert_eq!(
        store
            .get_setting("Theme")
            .expect("get Theme")
            .map(|setting| setting.value),
        Some(json!("upper"))
    );
    assert_eq!(
        store
            .get_setting("theme")
            .expect("get lowercase theme")
            .map(|setting| setting.value),
        Some(json!("light"))
    );

    // list 按键升序。
    let keys: Vec<String> = store
        .list_settings()
        .expect("list settings")
        .into_iter()
        .map(|setting| setting.key)
        .collect();
    assert_eq!(keys, vec!["Theme", "array", "null", "theme"]);

    // 删除返回是否存在，二次删除为 false。
    assert!(store.delete_setting("array").expect("delete array"));
    assert!(!store.delete_setting("array").expect("delete array again"));
    assert!(store.get_setting("array").expect("get deleted").is_none());
    assert!(!store.delete_setting("").expect("delete blank key"));
    let keys: Vec<String> = store
        .list_settings()
        .expect("list after delete")
        .into_iter()
        .map(|setting| setting.key)
        .collect();
    assert_eq!(keys, vec!["Theme", "null", "theme"]);

    // 空白键不是合法输入，且失败后不会写入空键。
    let blank = store.set_setting("", json!(1));
    assert!(matches!(blank, Err(StoreError::InvalidInput(_))));
    let whitespace = store.set_setting("   ", json!(1));
    assert!(matches!(whitespace, Err(StoreError::InvalidInput(_))));
    assert!(
        store
            .list_settings()
            .expect("list settings")
            .iter()
            .all(|setting| !setting.key.trim().is_empty())
    );
}

#[test]
fn schema_enforces_constraints_for_direct_sql_writers() {
    let dir = temp_dir("constraints");
    let path = dir.join("chiron.db");
    let store = SqliteStore::open(&path).expect("open store");
    drop(store);

    let conn = Connection::open(&path).expect("open raw connection");
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .expect("enable foreign keys on raw connection");

    // 至少一个登录标识非空。
    let blank_user = conn.execute(
        "INSERT INTO users (id, email, username, created_at, updated_at)
         VALUES ('u1', '', '', 1, 1)",
        [],
    );
    assert!(blank_user.is_err(), "blank identifiers must be rejected");

    conn.execute(
        "INSERT INTO users (id, email, username, created_at, updated_at)
         VALUES ('u1', 'same@example.com', '', 1, 1)",
        [],
    )
    .expect("insert user");
    // 邮箱唯一，且 ASCII 大小写不敏感（NOCASE）。
    let duplicate_email = conn.execute(
        "INSERT INTO users (id, email, username, created_at, updated_at)
         VALUES ('u2', 'SAME@example.com', '', 1, 1)",
        [],
    );
    assert!(duplicate_email.is_err(), "duplicate email must be rejected");

    // 设置值必须是合法 JSON。
    let invalid_json = conn.execute(
        "INSERT INTO settings (\"key\", value, updated_at) VALUES ('k', 'not-json', 1)",
        [],
    );
    assert!(invalid_json.is_err(), "invalid JSON must be rejected");

    // 外键：令牌必须属于存在的用户；直接删除用户会级联删除令牌。
    let orphan = conn.execute(
        "INSERT INTO auth_tokens (token_hash, user_id, created_at, expires_at)
         VALUES ('h-orphan', 'missing', 1, 2)",
        [],
    );
    assert!(orphan.is_err(), "orphan token must be rejected");
    conn.execute(
        "INSERT INTO auth_tokens (token_hash, user_id, created_at, expires_at)
         VALUES ('h1', 'u1', 1, 2)",
        [],
    )
    .expect("insert token");
    conn.execute("DELETE FROM users WHERE id = 'u1'", [])
        .expect("delete user");
    let remaining: i64 = conn
        .query_row("SELECT COUNT(*) FROM auth_tokens", [], |row| row.get(0))
        .expect("count tokens");
    assert_eq!(remaining, 0, "tokens must cascade with their user");

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
