//! Memory 仓储测试：schema 幂等 / 旧数据保留、作用域隔离、CRUD、关键词检索、上限、删除与清理。

use chiron_store::{
    MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT, MEMORY_MAX_PER_OWNER, MEMORY_MAX_TAGS,
    MEMORY_SEARCH_MAX_CHARS, MEMORY_SOURCE_MANUAL, MEMORY_TAG_MAX_CHARS, MemoryKind, MemoryLevel,
    MemoryOwner, MemoryPurge, MemoryQuery, MemoryUpdate, NewMemory, NewMessage, NewSession,
    SCHEMA_VERSION, SessionScope, SqliteStore, StoreError,
};

fn store() -> SqliteStore {
    SqliteStore::open_in_memory().expect("open in-memory store")
}

fn mem_owner(user: &str, tenant: i64) -> MemoryOwner {
    MemoryOwner::new(user, tenant)
}

/// 为 owner 建一个真实会话并返回 id（会话级记忆需要）。
fn session_for(store: &SqliteStore, user: &str, tenant: i64) -> String {
    store
        .create_session(NewSession::new(
            SessionScope::new(user, tenant),
            "memory test",
        ))
        .expect("create session")
        .id
}

fn add(store: &SqliteStore, owner: &MemoryOwner, content: &str) -> String {
    store
        .create_memory(
            owner,
            NewMemory::new(content, MemoryKind::Note, MemoryLevel::User),
        )
        .expect("create memory")
        .id
}

#[test]
fn schema_is_v7_migrate_is_idempotent_and_keeps_older_data() {
    let store = store();
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    const {
        assert!(
            SCHEMA_VERSION >= 7,
            "Memory requires the v7 schema; later migrations (Knowledge v8) may follow"
        );
    }

    let scope = SessionScope::new("u1", 1);
    let session = store
        .create_session(NewSession::new(scope.clone(), "kept session"))
        .expect("create session");
    store
        .append_message_for(&scope, &session.id, NewMessage::new("user", "kept message"))
        .expect("append message");
    let owner = mem_owner("u1", 1);
    let id = add(&store, &owner, "kept memory");

    for _ in 0..3 {
        assert_eq!(store.migrate().expect("migrate"), SCHEMA_VERSION);
    }
    assert_eq!(
        store.get_memory(&owner, &id).unwrap().unwrap().content,
        "kept memory"
    );
    assert_eq!(
        store
            .get_session_scoped(&scope, &session.id)
            .unwrap()
            .unwrap()
            .title,
        "kept session"
    );
    let messages = store
        .list_messages_for(&scope, &session.id)
        .expect("list messages");
    assert_eq!(messages[0].content, "kept message");
}

#[test]
fn crud_round_trip_user_and_session_scope() {
    let store = store();
    let owner = mem_owner("alice", 1);
    let session_id = session_for(&store, "alice", 1);

    let created = store.create_memory(
        &owner,
        NewMemory::new(
            "  likes oat milk  ",
            MemoryKind::Preference,
            MemoryLevel::User,
        )
        .with_tags(["food", "#Drink", "drink", "  "]),
    );
    // 空白标签非法；先去重前先校验原始列表，这里去掉空白标签再重试。
    assert!(matches!(created, Err(StoreError::InvalidInput(_))));
    let created = store
        .create_memory(
            &owner,
            NewMemory::new(
                "  likes oat milk  ",
                MemoryKind::Preference,
                MemoryLevel::User,
            )
            .with_tags(["food", "#Drink", "drink"]),
        )
        .expect("create user memory");
    assert_eq!(created.content, "likes oat milk");
    assert!(!created.id.trim().is_empty());
    assert_eq!(created.kind, MemoryKind::Preference);
    assert_eq!(created.scope, MemoryLevel::User);
    assert_eq!(created.session_id, None);
    assert_eq!(created.tags, vec!["food", "Drink"]);
    assert_eq!(created.source, MEMORY_SOURCE_MANUAL);
    assert_eq!(created.created_at, created.updated_at);

    let fetched = store
        .get_memory(&owner, &created.id)
        .expect("get")
        .expect("memory exists");
    assert_eq!(fetched, created);

    let updated = store
        .update_memory(
            &owner,
            &created.id,
            MemoryUpdate::new()
                .with_content("switched to soy milk")
                .with_kind(MemoryKind::Fact)
                .with_tags(["drink"]),
        )
        .expect("update")
        .expect("memory exists");
    assert_eq!(updated.content, "switched to soy milk");
    assert_eq!(updated.kind, MemoryKind::Fact);
    assert_eq!(updated.tags, vec!["drink"]);
    assert_eq!(updated.created_at, created.created_at);
    assert!(updated.updated_at >= created.updated_at);
    assert_eq!(updated.scope, MemoryLevel::User);
    assert_eq!(updated.source, MEMORY_SOURCE_MANUAL);

    // 空更新不改写任何字段，原样返回。
    let unchanged = store
        .update_memory(&owner, &created.id, MemoryUpdate::new())
        .expect("empty update")
        .expect("memory exists");
    assert_eq!(unchanged, updated);

    let session_memory = store
        .create_memory(
            &owner,
            NewMemory::new(
                "decided to use FTS",
                MemoryKind::Summary,
                MemoryLevel::Session,
            )
            .with_session_id(&session_id),
        )
        .expect("create session memory");
    assert_eq!(session_memory.scope, MemoryLevel::Session);
    assert_eq!(
        session_memory.session_id.as_deref(),
        Some(session_id.as_str())
    );
    assert_eq!(session_memory.source, "manual");

    assert!(store.delete_memory(&owner, &session_memory.id).unwrap());
    assert!(!store.delete_memory(&owner, &session_memory.id).unwrap());
    assert!(
        store
            .get_memory(&owner, &session_memory.id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .update_memory(
                &owner,
                &session_memory.id,
                MemoryUpdate::new().with_kind(MemoryKind::Note)
            )
            .unwrap()
            .is_none()
    );
}

#[test]
fn scope_and_cross_tenant_isolation() {
    let store = store();
    let alice = mem_owner("alice", 1);
    let bob = mem_owner("bob", 1);
    let other_tenant = mem_owner("alice", 2);
    let alice_session = session_for(&store, "alice", 1);
    let bob_session = session_for(&store, "bob", 1);
    let alice_id = add(&store, &alice, "alice private");
    let bob_id = add(&store, &bob, "bob private");
    let tenant_id = add(&store, &other_tenant, "tenant two");

    // 列表只能看到自己的条目，total 也按作用域计数。
    let alice_page = store.list_memories(&alice, &MemoryQuery::new()).unwrap();
    assert_eq!(alice_page.total, 1);
    assert_eq!(alice_page.items[0].id, alice_id);
    let bob_page = store.list_memories(&bob, &MemoryQuery::new()).unwrap();
    assert_eq!(bob_page.total, 1);
    assert_eq!(bob_page.items[0].id, bob_id);
    let tenant_page = store
        .list_memories(&other_tenant, &MemoryQuery::new())
        .unwrap();
    assert_eq!(tenant_page.items[0].id, tenant_id);

    // 跨用户 / 跨租户的 id 读取、更新、删除都不可见。
    for intruder in [&bob, &other_tenant] {
        assert!(store.get_memory(intruder, &alice_id).unwrap().is_none());
        assert!(
            store
                .update_memory(
                    intruder,
                    &alice_id,
                    MemoryUpdate::new().with_content("hacked")
                )
                .unwrap()
                .is_none()
        );
        assert!(!store.delete_memory(intruder, &alice_id).unwrap());
    }
    assert_eq!(
        store
            .get_memory(&alice, &alice_id)
            .unwrap()
            .unwrap()
            .content,
        "alice private"
    );
    // 他人列表 / 清理也影响不到 alice。
    assert_eq!(store.purge_memories(&bob, &MemoryPurge::all()).unwrap(), 1);
    assert!(store.get_memory(&bob, &bob_id).unwrap().is_none());
    assert_eq!(
        store
            .list_memories(&alice, &MemoryQuery::new())
            .unwrap()
            .total,
        1
    );
    assert_eq!(
        store
            .purge_memories(&other_tenant, &MemoryPurge::all())
            .unwrap(),
        1
    );

    // 非法作用域：空白用户或非正租户。
    for invalid in [
        mem_owner("   ", 1),
        mem_owner("alice", 0),
        mem_owner("alice", -1),
    ] {
        assert!(matches!(
            store.create_memory(
                &invalid,
                NewMemory::new("x", MemoryKind::Fact, MemoryLevel::User)
            ),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(store.list_memories(&invalid, &MemoryQuery::new()).is_err());
        assert!(store.get_memory(&invalid, &alice_id).is_err());
        assert!(store.purge_memories(&invalid, &MemoryPurge::all()).is_err());
    }

    // 会话级条目只能引用自己的会话：不存在 / 他人的会话都按非法输入拒绝。
    assert!(matches!(
        store.create_memory(
            &alice,
            NewMemory::new("cross user", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id(&bob_session),
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.create_memory(
            &alice,
            NewMemory::new("missing", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id("sess_missing"),
        ),
        Err(StoreError::InvalidInput(_))
    ));
    // 会话级必须带 session_id；用户级不能带。
    assert!(matches!(
        store.create_memory(
            &alice,
            NewMemory::new("no session", MemoryKind::Note, MemoryLevel::Session),
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.create_memory(
            &alice,
            NewMemory::new("user with session", MemoryKind::Note, MemoryLevel::User)
                .with_session_id(&alice_session),
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let alice_session_page = store
        .list_memories(&alice, &MemoryQuery::new().with_session_id(&alice_session))
        .unwrap();
    assert_eq!(alice_session_page.total, 0);
}

#[test]
fn filters_pagination_and_keyword_search() {
    let store = store();
    let owner = mem_owner("alice", 1);
    let session_id = session_for(&store, "alice", 1);
    let fact = store
        .create_memory(
            &owner,
            NewMemory::new(
                "The project uses SQLite for storage",
                MemoryKind::Fact,
                MemoryLevel::User,
            )
            .with_tags(["architecture", "database"]),
        )
        .unwrap();
    let preference = store
        .create_memory(
            &owner,
            NewMemory::new(
                "Prefers dark mode and 100% keyboard control",
                MemoryKind::Preference,
                MemoryLevel::User,
            )
            .with_tags(["ui"]),
        )
        .unwrap();
    let summary = store
        .create_memory(
            &owner,
            NewMemory::new(
                "Session summary: fixed the migration bug_42",
                MemoryKind::Summary,
                MemoryLevel::Session,
            )
            .with_session_id(&session_id)
            .with_tags(["release"]),
        )
        .unwrap();
    let note = store
        .create_memory(
            &owner,
            NewMemory::new(
                "读论文笔记：检索增强生成",
                MemoryKind::Note,
                MemoryLevel::User,
            ),
        )
        .unwrap();

    // 种类 / 级别 / 会话过滤。
    let facts = store
        .list_memories(&owner, &MemoryQuery::new().with_kind(MemoryKind::Fact))
        .unwrap();
    assert_eq!(facts.total, 1);
    assert_eq!(facts.items[0].id, fact.id);
    let prefs = store
        .list_memories(
            &owner,
            &MemoryQuery::new().with_kind(MemoryKind::Preference),
        )
        .unwrap();
    assert_eq!(prefs.items[0].id, preference.id);
    let sessions = store
        .list_memories(&owner, &MemoryQuery::new().with_scope(MemoryLevel::Session))
        .unwrap();
    assert_eq!(sessions.total, 1);
    assert_eq!(sessions.items[0].id, summary.id);
    let users = store
        .list_memories(&owner, &MemoryQuery::new().with_scope(MemoryLevel::User))
        .unwrap();
    assert_eq!(users.total, 3);
    let by_session = store
        .list_memories(&owner, &MemoryQuery::new().with_session_id(&session_id))
        .unwrap();
    assert_eq!(by_session.total, 1);
    // 组合过滤：kind + level。
    let combined = store
        .list_memories(
            &owner,
            &MemoryQuery::new()
                .with_kind(MemoryKind::Preference)
                .with_scope(MemoryLevel::Session),
        )
        .unwrap();
    assert_eq!(combined.total, 0);
    // 用户级 + session_id 过滤非法。
    assert!(
        store
            .list_memories(
                &owner,
                &MemoryQuery::new()
                    .with_scope(MemoryLevel::User)
                    .with_session_id(&session_id),
            )
            .is_err()
    );
    assert!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_session_id("   "))
            .is_err()
    );

    // 分页：limit 1 逐页与总数一致，无重复、无遗漏。
    let mut seen = Vec::new();
    for offset in 0..4 {
        let page = store
            .list_memories(&owner, &MemoryQuery::new().with_pagination(1, offset))
            .unwrap();
        assert_eq!(page.total, 4);
        assert_eq!(page.limit, 1);
        assert_eq!(page.offset, offset);
        assert_eq!(page.items.len(), 1);
        seen.push(page.items[0].id.clone());
    }
    seen.sort();
    let mut expected = vec![
        fact.id.clone(),
        preference.id.clone(),
        summary.id.clone(),
        note.id.clone(),
    ];
    expected.sort();
    assert_eq!(seen, expected);
    let empty_page = store
        .list_memories(&owner, &MemoryQuery::new().with_pagination(10, 100))
        .unwrap();
    assert_eq!(empty_page.total, 4);
    assert!(empty_page.items.is_empty());

    // 关键词：内容子串、ASCII 大小写不敏感、CJK 子串、多词 AND、标签命中。
    let by_content = store
        .list_memories(&owner, &MemoryQuery::new().with_search("sqlite"))
        .unwrap();
    assert_eq!(
        by_content.items.iter().map(|m| &m.id).collect::<Vec<_>>(),
        vec![&fact.id]
    );
    let by_upper = store
        .list_memories(&owner, &MemoryQuery::new().with_search("SQLITE STORAGE"))
        .unwrap();
    assert_eq!(by_upper.total, 1);
    let by_missing_term = store
        .list_memories(&owner, &MemoryQuery::new().with_search("sqlite postgres"))
        .unwrap();
    assert_eq!(by_missing_term.total, 0);
    let by_cjk = store
        .list_memories(&owner, &MemoryQuery::new().with_search("检索增强"))
        .unwrap();
    assert_eq!(by_cjk.total, 1);
    assert_eq!(by_cjk.items[0].id, note.id);
    let by_tag = store
        .list_memories(&owner, &MemoryQuery::new().with_search("database"))
        .unwrap();
    assert_eq!(by_tag.total, 1);
    assert_eq!(by_tag.items[0].id, fact.id);
    // 通配符按字面匹配：%"100%%" 不应命中所有条目。
    let percent = store
        .list_memories(&owner, &MemoryQuery::new().with_search("100%"))
        .unwrap();
    assert_eq!(percent.total, 1);
    assert_eq!(percent.items[0].id, preference.id);
    let underscore = store
        .list_memories(&owner, &MemoryQuery::new().with_search("bug_42"))
        .unwrap();
    assert_eq!(underscore.total, 1);
    assert_eq!(underscore.items[0].id, summary.id);
    let only_wildcard = store
        .list_memories(&owner, &MemoryQuery::new().with_search("%"))
        .unwrap();
    assert_eq!(
        only_wildcard.total, 1,
        "a literal % must match only content containing %, not act as a wildcard"
    );
    assert_eq!(only_wildcard.items[0].id, preference.id);
    // 空白检索串等价于未提供。
    let blank_search = store
        .list_memories(&owner, &MemoryQuery::new().with_search("   "))
        .unwrap();
    assert_eq!(blank_search.total, 4);

    // 更新内容后，旧关键词不再命中、新关键词命中。
    store
        .update_memory(
            &owner,
            &note.id,
            MemoryUpdate::new().with_content("读论文笔记：纯关键词检索"),
        )
        .unwrap();
    assert_eq!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_search("检索增强"))
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_search("纯关键词"))
            .unwrap()
            .total,
        1
    );
    // 删除后检索不再命中。
    store.delete_memory(&owner, &fact.id).unwrap();
    assert_eq!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_search("database"))
            .unwrap()
            .total,
        0
    );
}

#[test]
fn size_count_and_validation_limits() {
    let store = store();
    let owner = mem_owner("alice", 1);

    // 内容：空白 / 超 4000 字符拒绝；边界 4000 接受。
    assert!(matches!(
        store.create_memory(
            &owner,
            NewMemory::new("   ", MemoryKind::Fact, MemoryLevel::User)
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let too_long = "x".repeat(MEMORY_CONTENT_MAX_CHARS + 1);
    assert!(matches!(
        store.create_memory(
            &owner,
            NewMemory::new(too_long.as_str(), MemoryKind::Fact, MemoryLevel::User)
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let boundary = "y".repeat(MEMORY_CONTENT_MAX_CHARS);
    let id = store
        .create_memory(
            &owner,
            NewMemory::new(boundary.as_str(), MemoryKind::Fact, MemoryLevel::User),
        )
        .unwrap()
        .id;
    // 更新同样受内容上限约束，失败不修改原值。
    assert!(matches!(
        store.update_memory(
            &owner,
            &id,
            MemoryUpdate::new().with_content(format!("{boundary}z"))
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(
        store.get_memory(&owner, &id).unwrap().unwrap().content,
        boundary
    );

    // 标签：空标签、超 16 个、单个超 48 字符均拒绝。
    assert!(matches!(
        store.create_memory(
            &owner,
            NewMemory::new("bad tag", MemoryKind::Note, MemoryLevel::User).with_tags(["  "])
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let too_many: Vec<String> = (0..=MEMORY_MAX_TAGS).map(|i| format!("t{i}")).collect();
    assert!(matches!(
        store.create_memory(
            &owner,
            NewMemory::new("too many", MemoryKind::Note, MemoryLevel::User).with_tags(too_many)
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let too_long_tag = "t".repeat(MEMORY_TAG_MAX_CHARS + 1);
    assert!(matches!(
        store.create_memory(
            &owner,
            NewMemory::new("long tag", MemoryKind::Note, MemoryLevel::User)
                .with_tags([too_long_tag.as_str()])
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let boundary_tag = "t".repeat(MEMORY_TAG_MAX_CHARS);
    store
        .create_memory(
            &owner,
            NewMemory::new("boundary tag", MemoryKind::Note, MemoryLevel::User)
                .with_tags([boundary_tag.as_str()]),
        )
        .expect("a 48-char tag is within the limit");

    // 分页 / 检索上限。
    assert!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_pagination(0, 0))
            .is_err()
    );
    assert!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_pagination(101, 0))
            .is_err()
    );
    let long_search = "q".repeat(MEMORY_SEARCH_MAX_CHARS + 1);
    assert!(
        store
            .list_memories(&owner, &MemoryQuery::new().with_search(long_search))
            .is_err()
    );
    assert_eq!(MemoryQuery::default().limit, MEMORY_DEFAULT_PAGE_LIMIT);

    // 每 owner 最多 500 条：填满后创建被拒绝，其他 owner 不受影响，删除后可再创建。
    let fill = mem_owner("filler", 1);
    for i in 0..MEMORY_MAX_PER_OWNER {
        store
            .create_memory(
                &fill,
                NewMemory::new(format!("entry {i}"), MemoryKind::Note, MemoryLevel::User),
            )
            .expect("fill within quota");
    }
    let rejected = store.create_memory(
        &fill,
        NewMemory::new("one too many", MemoryKind::Note, MemoryLevel::User),
    );
    assert!(matches!(rejected, Err(StoreError::InvalidInput(_))));
    assert_eq!(
        store
            .list_memories(&fill, &MemoryQuery::new().with_pagination(1, 0))
            .unwrap()
            .total,
        500
    );
    let other = mem_owner("other", 1);
    assert!(
        store
            .create_memory(
                &other,
                NewMemory::new("still allowed", MemoryKind::Note, MemoryLevel::User)
            )
            .is_ok()
    );
    let first = store
        .list_memories(&fill, &MemoryQuery::new().with_pagination(1, 0))
        .unwrap()
        .items[0]
        .id
        .clone();
    assert!(store.delete_memory(&fill, &first).unwrap());
    assert!(
        store
            .create_memory(
                &fill,
                NewMemory::new("room again", MemoryKind::Note, MemoryLevel::User)
            )
            .is_ok()
    );
}

#[test]
fn delete_and_purge_are_scoped_and_report_real_counts() {
    let store = store();
    let owner = mem_owner("alice", 1);
    let session_id = session_for(&store, "alice", 1);
    let other_session = session_for(&store, "alice", 1);

    let f1 = store
        .create_memory(
            &owner,
            NewMemory::new("fact one", MemoryKind::Fact, MemoryLevel::User),
        )
        .unwrap()
        .id;
    let p1 = store
        .create_memory(
            &owner,
            NewMemory::new("pref one", MemoryKind::Preference, MemoryLevel::User),
        )
        .unwrap()
        .id;
    let s1 = store
        .create_memory(
            &owner,
            NewMemory::new("session one", MemoryKind::Summary, MemoryLevel::Session)
                .with_session_id(&session_id),
        )
        .unwrap()
        .id;
    let s2 = store
        .create_memory(
            &owner,
            NewMemory::new("session two", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id(&other_session),
        )
        .unwrap()
        .id;

    // 按 kind 清理。
    assert_eq!(
        store
            .purge_memories(&owner, &MemoryPurge::all().with_kind(MemoryKind::Fact))
            .unwrap(),
        1
    );
    assert!(store.get_memory(&owner, &f1).unwrap().is_none());
    assert!(store.get_memory(&owner, &p1).unwrap().is_some());

    // 按 session 清理只影响该会话。
    assert_eq!(
        store
            .purge_memories(&owner, &MemoryPurge::all().with_session_id(&session_id))
            .unwrap(),
        1
    );
    assert!(store.get_memory(&owner, &s1).unwrap().is_none());
    assert!(store.get_memory(&owner, &s2).unwrap().is_some());
    assert!(store.get_memory(&owner, &p1).unwrap().is_some());

    // scope=Session 清理全部会话级条目。
    assert_eq!(
        store
            .purge_memories(&owner, &MemoryPurge::all().with_scope(MemoryLevel::Session))
            .unwrap(),
        1
    );
    assert!(store.get_memory(&owner, &s2).unwrap().is_none());

    // scope=User 搭配 session_id 非法。
    assert!(
        store
            .purge_memories(
                &owner,
                &MemoryPurge::all()
                    .with_scope(MemoryLevel::User)
                    .with_session_id(&session_id)
            )
            .is_err()
    );
    assert!(
        store
            .purge_memories(&owner, &MemoryPurge::all().with_session_id("  "))
            .is_err()
    );

    // 全部清空返回真实行数；再次清空为 0。
    assert_eq!(
        store.purge_memories(&owner, &MemoryPurge::all()).unwrap(),
        1
    );
    assert_eq!(
        store.purge_memories(&owner, &MemoryPurge::all()).unwrap(),
        0
    );
    assert_eq!(
        store
            .list_memories(&owner, &MemoryQuery::new())
            .unwrap()
            .total,
        0
    );
}
