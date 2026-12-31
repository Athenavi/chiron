//! Memory 自动化存储测试：规则抽取 / 候选审核 / 幂等去重 / 整理 / 导入导出 / 保留 / 来源快照。
//!
//! 全部使用真实 SQLite（内存库或临时文件库）与公开仓储 API；不依赖网络或模型 Provider。

use std::path::PathBuf;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use chiron_store::{
    MEMORY_EXTRACTION_ALGORITHM, MemoryCandidateQuery, MemoryConsolidationRequest,
    MemoryExtractionRequest, MemoryImportItem, MemoryImportRequest, MemoryKind, MemoryLevel,
    MemoryOwner, MemoryPurge, MemoryQuery, MemoryRetentionRequest, NewMemory, NewMessage,
    NewSession, SessionScope, SqliteStore, StoreError,
};

fn owner() -> MemoryOwner {
    MemoryOwner::new("alice", 1)
}

fn alice_scope() -> SessionScope {
    SessionScope::new("alice", 1)
}

fn store_with_session() -> (SqliteStore, String) {
    let store = SqliteStore::open_in_memory().expect("open store");
    let session = store
        .create_session(NewSession::new(alice_scope(), "memory automation"))
        .expect("create session");
    (store, session.id)
}

fn say(store: &SqliteStore, scope: &SessionScope, session_id: &str, text: &str) -> String {
    store
        .append_message_for(scope, session_id, NewMessage::new("user", text))
        .expect("append user message")
        .id
}

fn extract(
    store: &SqliteStore,
    who: &MemoryOwner,
    session_id: Option<&str>,
    dry_run: bool,
) -> chiron_store::MemoryExtractionResult {
    store
        .extract_memory_candidates(
            who,
            &MemoryExtractionRequest {
                session_id: session_id.map(str::to_owned),
                limit: None,
                dry_run,
                scope: None,
            },
        )
        .expect("extract candidates")
}

fn candidate_with<'a>(
    result: &'a chiron_store::MemoryExtractionResult,
    content: &str,
) -> &'a chiron_store::MemoryCandidateRecord {
    result
        .candidates
        .iter()
        .find(|candidate| candidate.content == content)
        .unwrap_or_else(|| panic!("missing candidate {content:?} in {:?}", result.candidates))
}

fn temp_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "chiron-store-memory-auto-{label}-{}-{nanos}.db",
        std::process::id()
    ))
}

#[test]
fn rule_extraction_is_deterministic_idempotent_and_reviewable() {
    let (store, session_id) = store_with_session();
    let message_id = say(&store, &alice_scope(), &session_id, "记住：我喜欢深色模式");
    say(
        &store,
        &alice_scope(),
        &session_id,
        "I prefer SQLite storage.",
    );
    say(
        &store,
        &alice_scope(),
        &session_id,
        "TODO: ship the extraction tests",
    );
    say(&store, &alice_scope(), &session_id, "今天天气不错");
    say(&store, &alice_scope(), &session_id, "My name is Alice.");

    // dry-run：真实执行规则，但不写候选 / 来源 / 记忆。
    let dry = extract(&store, &owner(), Some(&session_id), true);
    assert_eq!(dry.algorithm, MEMORY_EXTRACTION_ALGORITHM);
    assert!(dry.dry_run);
    assert_eq!(dry.session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(dry.scanned_messages, 5);
    assert_eq!(dry.scanned_sessions, 1);
    assert_eq!(dry.created, 0);
    assert_eq!(dry.would_create, 4);
    assert_eq!(dry.candidates.len(), 4);
    assert_eq!(dry.filtered, 0);
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list memories")
            .total,
        0
    );
    assert_eq!(
        store
            .list_memory_candidates(&owner(), &MemoryCandidateQuery::default())
            .expect("list candidates")
            .total,
        0
    );
    let dark = candidate_with(&dry, "我喜欢深色模式");
    assert_eq!(dark.kind, MemoryKind::Fact);
    assert_eq!(dark.status, "pending");
    assert_eq!(dark.scope, MemoryLevel::Session);
    assert_eq!(dark.target_session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(dark.message_id.as_deref(), Some(message_id.as_str()));
    assert!((0.0..=1.0).contains(&dark.confidence));
    assert!(dark.reason.starts_with("rule:"));
    let pref = candidate_with(&dry, "I prefer SQLite storage.");
    assert_eq!(pref.kind, MemoryKind::Preference);
    let todo = candidate_with(&dry, "ship the extraction tests");
    assert_eq!(todo.kind, MemoryKind::Note);
    assert_eq!(todo.tags, vec!["todo".to_owned()]);
    let fact = candidate_with(&dry, "My name is Alice.");
    assert_eq!(fact.kind, MemoryKind::Fact);

    // 真实抽取：候选入库并带来源快照；记忆本身尚未创建。
    let real = extract(&store, &owner(), Some(&session_id), false);
    assert!(!real.dry_run);
    assert_eq!(real.created, 4);
    assert_eq!(real.would_create, 4);
    assert_eq!(real.candidates.len(), 4);
    assert_eq!(real.deduplicated, 0);
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list memories"),
        chiron_store::MemoryPage {
            items: vec![],
            total: 0,
            limit: 20,
            offset: 0,
        },
        "extraction must not create memories before acceptance"
    );
    let pending = store
        .list_memory_candidates(
            &owner(),
            &MemoryCandidateQuery {
                status: Some("pending".to_owned()),
                limit: 2,
                offset: 0,
                ..MemoryCandidateQuery::default()
            },
        )
        .expect("list pending candidates");
    assert_eq!(pending.total, 4);
    assert_eq!(pending.items.len(), 2);
    assert_eq!(pending.limit, 2);

    // 重复抽取幂等：不再创建候选，全部计为 deduplicated。
    let again = extract(&store, &owner(), Some(&session_id), false);
    assert_eq!(again.created, 0);
    assert_eq!(again.would_create, 0);
    assert!(again.candidates.is_empty());
    assert_eq!(again.deduplicated, 4);
    assert_eq!(again.rejected, 0);

    // accept：真实写入 memories（source = extraction）并挂接来源。
    let dark = candidate_with(&real, "我喜欢深色模式");
    let accepted = store
        .accept_memory_candidate(&owner(), &dark.id)
        .expect("accept")
        .expect("candidate exists");
    assert!(!accepted.already_accepted);
    assert!(!accepted.deduplicated);
    assert_eq!(accepted.candidate.status, "accepted");
    assert_eq!(
        accepted.candidate.memory_id.as_deref(),
        Some(accepted.memory.id.as_str())
    );
    assert_eq!(accepted.memory.content, "我喜欢深色模式");
    assert_eq!(accepted.memory.source, "extraction");
    assert_eq!(accepted.memory.kind, MemoryKind::Fact);
    assert_eq!(accepted.memory.scope, MemoryLevel::Session);
    assert_eq!(
        accepted.memory.session_id.as_deref(),
        Some(session_id.as_str())
    );
    assert!(
        accepted
            .sources
            .iter()
            .any(
                |source| source.message_id.as_deref() == Some(message_id.as_str())
                    && source.role.as_deref() == Some("user")
                    && source.excerpt.contains("记住")
                    && source.memory_id.as_deref() == Some(accepted.memory.id.as_str())
            ),
        "accepted candidate must carry message provenance: {:?}",
        accepted.sources
    );

    // 重复 accept 幂等。
    let repeated = store
        .accept_memory_candidate(&owner(), &dark.id)
        .expect("re-accept")
        .expect("candidate exists");
    assert!(repeated.already_accepted);
    assert_eq!(repeated.memory.id, accepted.memory.id);
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list memories")
            .total,
        1
    );

    // reject：不写记忆，来源快照被删除。
    let pref = candidate_with(&real, "I prefer SQLite storage.");
    let rejected = store
        .reject_memory_candidate(&owner(), &pref.id, Some("not now"))
        .expect("reject")
        .expect("candidate exists");
    assert_eq!(rejected.status, "rejected");
    assert_eq!(rejected.rejected_reason.as_deref(), Some("not now"));
    assert!(rejected.memory_id.is_none());
    assert!(matches!(
        store.accept_memory_candidate(&owner(), &pref.id),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        store.reject_memory_candidate(&owner(), &dark.id, None),
        Err(StoreError::InvalidInput(_))
    ));
    // 已拒绝候选幂等返回（即使换一个原因也不再改状态）。
    let rejected_again = store
        .reject_memory_candidate(&owner(), &pref.id, Some("another reason"))
        .expect("re-reject")
        .expect("candidate exists");
    assert_eq!(rejected_again.status, "rejected");
    assert_eq!(rejected_again.rejected_reason.as_deref(), Some("not now"));

    // 再次抽取：已接受 / 已拒绝 / 仍待审核的命中都不重复产生候选。
    let third = extract(&store, &owner(), Some(&session_id), false);
    assert_eq!(third.created, 0);
    assert!(third.candidates.is_empty());
    assert_eq!(
        third.rejected, 1,
        "hash of a rejected candidate is reported as rejected"
    );
    assert_eq!(third.deduplicated, 3);

    // 会话删除不会删除记忆或来源快照（来源是快照，不依赖会话外键）。
    assert!(
        store
            .delete_session_scoped(&alice_scope(), &session_id)
            .expect("delete session")
    );
    let kept = store
        .get_memory(&owner(), &accepted.memory.id)
        .expect("get memory")
        .expect("memory survives session deletion");
    assert_eq!(kept.content, "我喜欢深色模式");
    let sources = store
        .list_memory_sources(&owner(), &accepted.memory.id)
        .expect("list sources")
        .expect("memory active");
    assert!(!sources.is_empty());
    assert!(sources.iter().all(|source| source.session_id == session_id));

    // 删除记忆会同时删除来源快照与派生的已接受候选。
    assert!(
        store
            .delete_memory(&owner(), &accepted.memory.id)
            .expect("delete memory")
    );
    assert!(
        store
            .get_memory(&owner(), &accepted.memory.id)
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .list_memory_sources(&owner(), &accepted.memory.id)
            .expect("list sources")
            .is_none()
    );
    let accepted_after = store
        .list_memory_candidates(
            &owner(),
            &MemoryCandidateQuery {
                status: Some("accepted".to_owned()),
                ..MemoryCandidateQuery::default()
            },
        )
        .expect("list accepted");
    assert_eq!(
        accepted_after.total, 0,
        "accepted candidate follows its memory"
    );
}

#[test]
fn extraction_scopes_limits_and_isolation() {
    let store = SqliteStore::open_in_memory().expect("open store");
    let alice = owner();
    let alice_session = store
        .create_session(NewSession::new(alice_scope(), "alice"))
        .expect("alice session");
    let other_scope = SessionScope::new("bob", 1);
    let bob_session = store
        .create_session(NewSession::new(other_scope.clone(), "bob"))
        .expect("bob session");
    let other_tenant_scope = SessionScope::new("alice", 2);
    let other_tenant_session = store
        .create_session(NewSession::new(
            other_tenant_scope.clone(),
            "alice tenant 2",
        ))
        .expect("tenant 2 session");
    say(
        &store,
        &alice_scope(),
        &alice_session.id,
        "记住：alpha fact for alice",
    );
    // 助手 / 系统消息不是用户消息，不参与抽取。
    store
        .append_message_for(
            &alice_scope(),
            &alice_session.id,
            NewMessage::new("assistant", "记住：assistant secret"),
        )
        .expect("assistant message");
    store
        .append_message_for(
            &alice_scope(),
            &alice_session.id,
            NewMessage::new("system", "记住：system secret"),
        )
        .expect("system message");
    say(&store, &other_scope, &bob_session.id, "记住：bob secret");
    say(
        &store,
        &other_tenant_scope,
        &other_tenant_session.id,
        "记住：tenant two secret",
    );

    // 只扫描 user 消息；助手 / 系统消息不计入，也不产生候选。
    let result = extract(&store, &alice, Some(&alice_session.id), false);
    assert_eq!(result.scanned_messages, 1);
    assert_eq!(
        result
            .candidates
            .iter()
            .map(|candidate| candidate.content.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha fact for alice"]
    );

    // 指定会话必须属于当前 owner + 租户：否则 NotFound。
    for foreign in [&bob_session.id, &other_tenant_session.id] {
        assert!(matches!(
            store.extract_memory_candidates(
                &alice,
                &MemoryExtractionRequest {
                    session_id: Some(foreign.clone()),
                    limit: None,
                    dry_run: false,
                    scope: None,
                },
            ),
            Err(StoreError::NotFound { .. })
        ));
    }
    // bob 看不到 alice 的候选，也不能接受她的候选。
    assert_eq!(
        store
            .list_memory_candidates(
                &MemoryOwner::new("bob", 1),
                &MemoryCandidateQuery::default()
            )
            .expect("bob candidates")
            .total,
        0
    );
    assert!(
        store
            .accept_memory_candidate(&MemoryOwner::new("bob", 1), &result.candidates[0].id)
            .expect("foreign accept")
            .is_none()
    );
    assert!(
        store
            .reject_memory_candidate(&MemoryOwner::new("bob", 1), &result.candidates[0].id, None)
            .expect("foreign reject")
            .is_none()
    );

    // 不指定会话：只扫描当前 owner + 租户的会话，不会读到 bob 或租户 2 的消息。
    let scanned = extract(&store, &alice, None, true);
    assert_eq!(scanned.scanned_sessions, 1);
    assert_eq!(scanned.scanned_messages, 1);
    assert_eq!(scanned.created, 0);
    assert_eq!(scanned.deduplicated, 1);
    assert!(scanned.candidates.is_empty());

    // 用户级作用域：候选 target_session_id 为空，接受后写入用户级记忆。
    let user_result = store
        .extract_memory_candidates(
            &alice,
            &MemoryExtractionRequest {
                session_id: None,
                limit: None,
                dry_run: false,
                scope: Some(MemoryLevel::User),
            },
        )
        .expect("user-scope extract");
    assert!(
        user_result.candidates.is_empty(),
        "existing candidate hash is still deduplicated across scopes"
    );
    let session2 = store
        .create_session(NewSession::new(alice_scope(), "alice second"))
        .expect("second session");
    say(&store, &alice_scope(), &session2.id, "偏好：用户级偏好");
    let user_result = store
        .extract_memory_candidates(
            &alice,
            &MemoryExtractionRequest {
                session_id: Some(session2.id.clone()),
                limit: None,
                dry_run: false,
                scope: Some(MemoryLevel::User),
            },
        )
        .expect("user-scope extract");
    assert_eq!(user_result.created, 1);
    let user_candidate = &user_result.candidates[0];
    assert_eq!(user_candidate.scope, MemoryLevel::User);
    assert!(user_candidate.target_session_id.is_none());
    let accepted = store
        .accept_memory_candidate(&alice, &user_candidate.id)
        .expect("accept user candidate")
        .expect("exists");
    assert_eq!(accepted.memory.scope, MemoryLevel::User);
    assert!(accepted.memory.session_id.is_none());

    // 参数校验：limit 0 / 101、空白 session_id。
    for (limit, session_id) in [
        (Some(0), None),
        (Some(101), None),
        (None, Some("   ".to_owned())),
    ] {
        assert!(matches!(
            store.extract_memory_candidates(
                &alice,
                &MemoryExtractionRequest {
                    session_id,
                    limit,
                    dry_run: true,
                    scope: None,
                },
            ),
            Err(StoreError::InvalidInput(_))
        ));
    }

    // 最近 N 条限制。
    let limit_session = store
        .create_session(NewSession::new(alice_scope(), "limits"))
        .expect("limit session");
    for index in 0..4 {
        say(
            &store,
            &alice_scope(),
            &limit_session.id,
            &format!("记住：limit item {index}"),
        );
    }
    let limited = store
        .extract_memory_candidates(
            &alice,
            &MemoryExtractionRequest {
                session_id: Some(limit_session.id.clone()),
                limit: Some(2),
                dry_run: true,
                scope: None,
            },
        )
        .expect("limited extract");
    assert_eq!(limited.scanned_messages, 2);
    assert_eq!(limited.candidates.len(), 2);
    assert_eq!(limited.candidates[0].content, "limit item 3");
    assert_eq!(limited.candidates[1].content, "limit item 2");

    // 单条消息最多 3 个候选；过短 / 超长 / 无字母数字的规则命中计入 filtered。
    let capped = store
        .create_session(NewSession::new(alice_scope(), "per-message cap"))
        .expect("cap session");
    say(
        &store,
        &alice_scope(),
        &capped.id,
        "记住：one\n记住：two\n记住：three\n记住：four",
    );
    say(&store, &alice_scope(), &capped.id, "记住：x");
    say(
        &store,
        &alice_scope(),
        &capped.id,
        &format!("记住：{}", "x".repeat(400)),
    );
    let capped_result = extract(&store, &alice, Some(&capped.id), true);
    assert_eq!(capped_result.candidates.len(), 3);
    assert_eq!(capped_result.filtered, 2);

    // 空会话：成功但没有任何候选或扫描。
    let empty = store
        .create_session(NewSession::new(alice_scope(), "empty"))
        .expect("empty session");
    let empty_result = extract(&store, &alice, Some(&empty.id), false);
    assert_eq!(empty_result.scanned_messages, 0);
    assert_eq!(empty_result.scanned_sessions, 0);
    assert!(empty_result.candidates.is_empty());
    assert_eq!(empty_result.created, 0);
}

#[test]
fn accept_dedupes_and_enforces_the_per_owner_limit() {
    let (store, session_id) = store_with_session();
    say(
        &store,
        &alice_scope(),
        &session_id,
        "I prefer SQLite storage.",
    );
    // 手动记忆先占用了同一规范化内容，抽取直接跳过。
    store
        .create_memory(
            &owner(),
            NewMemory::new(
                "I prefer SQLite storage!",
                MemoryKind::Preference,
                MemoryLevel::User,
            ),
        )
        .expect("manual memory");
    let deduped = extract(&store, &owner(), Some(&session_id), false);
    assert_eq!(deduped.created, 0);
    assert!(deduped.candidates.is_empty());
    assert_eq!(deduped.deduplicated, 1);

    let dedupe_session = store
        .create_session(NewSession::new(alice_scope(), "dedupe accept"))
        .expect("dedupe session");
    say(
        &store,
        &alice_scope(),
        &dedupe_session.id,
        "记住：dedupe me",
    );
    let pending = extract(&store, &owner(), Some(&dedupe_session.id), false);
    assert_eq!(pending.created, 1);
    let candidate_id = pending.candidates[0].id.clone();
    // 在 accept 之前，同样的内容已作为手动记忆存在（同一 owner，不同作用域）。
    let existing = store
        .create_memory(
            &owner(),
            NewMemory::new("Dedupe me.", MemoryKind::Note, MemoryLevel::User)
                .with_tags(["manual-tag"]),
        )
        .expect("existing memory");
    let accepted = store
        .accept_memory_candidate(&owner(), &candidate_id)
        .expect("accept dedupe")
        .expect("exists");
    assert!(
        accepted.deduplicated,
        "same hash must reuse the existing memory"
    );
    assert_eq!(accepted.memory.id, existing.id);
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        2,
        "accept must not create a second memory for the same hash"
    );

    // 填充到 500 条：手动创建的第 501 条被拒绝；pending 候选的 accept 也被拒绝且不写入。
    while store
        .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
        .expect("count")
        .total
        < 500
    {
        let index = store
            .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
            .expect("count")
            .total;
        store
            .create_memory(
                &owner(),
                NewMemory::new(
                    format!("filler memory number {index}"),
                    MemoryKind::Note,
                    MemoryLevel::User,
                ),
            )
            .expect("fill memory");
    }
    assert!(matches!(
        store.create_memory(
            &owner(),
            NewMemory::new("one too many", MemoryKind::Note, MemoryLevel::User)
        ),
        Err(StoreError::InvalidInput(_))
    ));
    let overflow_session = store
        .create_session(NewSession::new(alice_scope(), "overflow"))
        .expect("overflow session");
    say(
        &store,
        &alice_scope(),
        &overflow_session.id,
        "记住：overflow candidate",
    );
    let overflow = extract(&store, &owner(), Some(&overflow_session.id), false);
    assert_eq!(overflow.created, 1);
    let overflow_id = overflow.candidates[0].id.clone();
    assert!(matches!(
        store.accept_memory_candidate(&owner(), &overflow_id),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
            .expect("count")
            .total,
        500
    );
    // 删除一条后上限释放，同一个 pending 候选可以接受；被拒绝的 accept 不改变候选状态。
    let first = store
        .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
        .expect("list")
        .items[0]
        .id
        .clone();
    assert!(store.delete_memory(&owner(), &first).expect("delete"));
    let accepted_after = store
        .accept_memory_candidate(&owner(), &overflow_id)
        .expect("accept after freeing a slot")
        .expect("exists");
    assert!(!accepted_after.already_accepted);
    assert_eq!(accepted_after.memory.content, "overflow candidate");
    assert_eq!(accepted_after.memory.source, "extraction");
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
            .expect("count")
            .total,
        500
    );
}

#[test]
fn consolidation_merges_duplicates_keeps_sources_and_is_idempotent() {
    let (store, session_id) = store_with_session();
    say(
        &store,
        &alice_scope(),
        &session_id,
        "记住：deploy on fridays",
    );
    let extracted = extract(&store, &owner(), Some(&session_id), false);
    let accepted = store
        .accept_memory_candidate(&owner(), &extracted.candidates[0].id)
        .expect("accept")
        .expect("exists");
    let kept_id = accepted.memory.id.clone();
    assert_eq!(accepted.sources.len(), 1);
    // 让保留行与后建重复行的 created_at 有毫秒级差异，保证规范行是抽取得到的那条。
    thread::sleep(std::time::Duration::from_millis(2));

    // 同内容仅大小写 / 标点 / 空白不同：同一规范化 hash。scope 与会话相同才会同组。
    for (content, tags) in [
        ("Deploy on fridays!", vec!["ops"]),
        ("deploy  on   fridays", vec!["ops", "release"]),
    ] {
        store
            .create_memory(
                &owner(),
                NewMemory::new(content, MemoryKind::Note, MemoryLevel::Session)
                    .with_session_id(&session_id)
                    .with_tags(tags),
            )
            .expect("duplicate manual memory");
    }
    store
        .create_memory(
            &owner(),
            NewMemory::new("unrelated fact", MemoryKind::Fact, MemoryLevel::User),
        )
        .expect("unrelated user memory");
    // 另一个会话里的同内容会话级记忆不能被合并进来。
    let other_session = store
        .create_session(NewSession::new(alice_scope(), "other session"))
        .expect("other session");
    store
        .create_memory(
            &owner(),
            NewMemory::new("deploy on fridays", MemoryKind::Fact, MemoryLevel::Session)
                .with_session_id(&other_session.id),
        )
        .expect("other-session memory");
    // bob 有一条同内容记忆，绝不能被 alice 的整理影响。
    let bob = MemoryOwner::new("bob", 1);
    let bob_scope = SessionScope::new("bob", 1);
    let bob_session = store
        .create_session(NewSession::new(bob_scope.clone(), "bob session"))
        .expect("bob session");
    let bob_id = store
        .create_memory(
            &bob,
            NewMemory::new("deploy on fridays", MemoryKind::Fact, MemoryLevel::Session)
                .with_session_id(&bob_session.id),
        )
        .expect("bob memory")
        .id;

    // 过滤条件：scope / tags 只缩小参与整理的范围。
    let by_user_scope = store
        .consolidate_memories(
            &owner(),
            &MemoryConsolidationRequest {
                scope: Some(MemoryLevel::User),
                tags: vec![],
                dry_run: true,
            },
        )
        .expect("scoped consolidation");
    assert_eq!(by_user_scope.scanned, 1);
    assert_eq!(by_user_scope.merged, 0);
    assert!(by_user_scope.groups.is_empty());
    let by_tags = store
        .consolidate_memories(
            &owner(),
            &MemoryConsolidationRequest {
                scope: None,
                tags: vec!["release".to_owned()],
                dry_run: true,
            },
        )
        .expect("tag-filtered consolidation");
    assert_eq!(by_tags.scanned, 1);
    assert_eq!(by_tags.merged, 0);

    // dry-run：给出计划但不写入。
    let preview = store
        .consolidate_memories(
            &owner(),
            &MemoryConsolidationRequest {
                scope: None,
                tags: vec![],
                dry_run: true,
            },
        )
        .expect("preview consolidation");
    assert!(preview.dry_run);
    assert_eq!(preview.scanned, 5);
    assert_eq!(preview.merged, 1);
    assert_eq!(preview.updated, 0);
    assert_eq!(preview.superseded, 2);
    assert_eq!(preview.groups.len(), 1);
    let group = &preview.groups[0];
    assert_eq!(group.kept_id, kept_id);
    assert_eq!(group.superseded_ids.len(), 2);
    assert_eq!(group.scope, MemoryLevel::Session);
    assert_eq!(group.session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(
        group.merged_tags,
        vec!["ops".to_owned(), "release".to_owned()]
    );
    assert!(
        store
            .get_memory(&owner(), &group.superseded_ids[0])
            .expect("get superseded")
            .is_some(),
        "dry-run must not supersede anything"
    );
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        5
    );

    // 真正整理：保留最早的一条，合并标签，其余标记 superseded；来源不丢。
    let applied = store
        .consolidate_memories(
            &owner(),
            &MemoryConsolidationRequest {
                scope: None,
                tags: vec![],
                dry_run: false,
            },
        )
        .expect("apply consolidation");
    assert!(!applied.dry_run);
    assert_eq!(applied.merged, 1);
    assert_eq!(applied.updated, 1);
    assert_eq!(applied.superseded, 2);
    let kept = store
        .get_memory(&owner(), &kept_id)
        .expect("get kept")
        .expect("kept memory active");
    assert_eq!(kept.content, "deploy on fridays");
    assert_eq!(kept.source, "extraction");
    assert_eq!(
        kept.tags,
        vec!["ops".to_owned(), "release".to_owned()],
        "canonical tags are the union of all group tags"
    );
    let sources = store
        .list_memory_sources(&owner(), &kept_id)
        .expect("list sources")
        .expect("memory active");
    assert_eq!(sources.len(), 1, "sources must survive consolidation");
    assert_eq!(
        store
            .get_memory(&owner(), &group.superseded_ids[0])
            .expect("get superseded"),
        None
    );
    assert!(
        store
            .update_memory(
                &owner(),
                &group.superseded_ids[0],
                chiron_store::MemoryUpdate::new().with_content("rewritten"),
            )
            .expect("update superseded")
            .is_none(),
        "superseded rows are hidden from update"
    );
    assert!(
        store
            .list_memories(
                &owner(),
                &MemoryQuery::new().with_search("Deploy on fridays!"),
            )
            .expect("search")
            .items
            .iter()
            .all(|memory| memory.id != group.superseded_ids[0])
    );
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        3,
        "kept session memory + unrelated user memory + other-session memory"
    );
    let export = store
        .export_memories(&owner(), &MemoryQuery::new().with_pagination(500, 0))
        .expect("export");
    assert_eq!(export.total, 3);
    assert!(
        export
            .items
            .iter()
            .all(|memory| memory.id != group.superseded_ids[0])
    );
    // 其他会话与其他 owner 不受影响。
    assert!(
        store.get_memory(&bob, &bob_id).expect("get bob").is_some(),
        "consolidation must never touch another owner"
    );
    // 另一个会话里的同内容记忆仍是活跃的。
    assert!(
        store
            .list_memories(
                &owner(),
                &MemoryQuery::new()
                    .with_scope(MemoryLevel::Session)
                    .with_session_id(&other_session.id),
            )
            .expect("list other session")
            .total
            == 1
    );

    // 再次整理是幂等的。
    let second = store
        .consolidate_memories(
            &owner(),
            &MemoryConsolidationRequest {
                scope: None,
                tags: vec![],
                dry_run: false,
            },
        )
        .expect("second consolidation");
    assert_eq!(second.merged, 0);
    assert_eq!(second.updated, 0);
    assert_eq!(second.superseded, 0);
    assert!(second.groups.is_empty());

    // 200 条上限：合并标签最多 16 个（超出的标签被截断，不报错）。
    let tag_session = store
        .create_session(NewSession::new(alice_scope(), "tag cap"))
        .expect("tag session");
    let first_tags: Vec<String> = (0..16).map(|index| format!("a{index}")).collect();
    store
        .create_memory(
            &owner(),
            NewMemory::new("tag cap memory", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id(&tag_session.id)
                .with_tags(first_tags),
        )
        .expect("first tagged");
    thread::sleep(std::time::Duration::from_millis(2));
    store
        .create_memory(
            &owner(),
            NewMemory::new("tag cap memory", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id(&tag_session.id)
                .with_tags(["extra"]),
        )
        .expect("second tagged");
    let tag_result = store
        .consolidate_memories(
            &owner(),
            &MemoryConsolidationRequest {
                scope: None,
                tags: vec![],
                dry_run: false,
            },
        )
        .expect("tag-cap consolidation");
    assert_eq!(tag_result.merged, 1);
    let group = &tag_result.groups[0];
    assert_eq!(group.merged_tags.len(), 16);
    assert!(!group.merged_tags.iter().any(|tag| tag == "extra"));
}

#[test]
fn export_import_roundtrip_dedup_validation_and_limits() {
    let (store, session_id) = store_with_session();
    let alpha = store
        .create_memory(
            &owner(),
            NewMemory::new("alpha", MemoryKind::Fact, MemoryLevel::User),
        )
        .expect("alpha");
    store
        .create_memory(
            &owner(),
            NewMemory::new("beta", MemoryKind::Preference, MemoryLevel::User),
        )
        .expect("beta");
    store
        .create_memory(
            &owner(),
            NewMemory::new("gamma", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id(&session_id),
        )
        .expect("gamma");

    // 导出：真实 JSON 文档、分页与实际总数。
    let export = store
        .export_memories(&owner(), &MemoryQuery::new().with_pagination(500, 0))
        .expect("export");
    assert_eq!(export.format, "chiron-memory-export");
    assert_eq!(export.version, 1);
    assert_eq!(export.total, 3);
    assert_eq!(export.items.len(), 3);
    assert!(!export.has_more);
    assert_eq!(export.limit, 500);
    assert_eq!(export.offset, 0);
    assert!(export.exported_at > 0);
    assert!(export.items.iter().any(|memory| memory.id == alpha.id));
    let page = store
        .export_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
        .expect("export page");
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 1);
    assert!(page.has_more);
    let last = store
        .export_memories(&owner(), &MemoryQuery::new().with_pagination(1, 2))
        .expect("export last page");
    assert_eq!(last.items.len(), 1);
    assert!(!last.has_more);
    let filtered = store
        .export_memories(
            &owner(),
            &MemoryQuery::new()
                .with_kind(MemoryKind::Preference)
                .with_pagination(500, 0),
        )
        .expect("filtered export");
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.items[0].content, "beta");
    for invalid in [
        MemoryQuery::new().with_pagination(0, 0),
        MemoryQuery::new().with_pagination(501, 0),
        MemoryQuery::new()
            .with_scope(MemoryLevel::User)
            .with_session_id(&session_id)
            .with_pagination(10, 0),
        MemoryQuery::new()
            .with_session_id("  ")
            .with_pagination(10, 0),
    ] {
        assert!(matches!(
            store.export_memories(&owner(), &invalid),
            Err(StoreError::InvalidInput(_))
        ));
    }

    // 导入：校验 / 去重（与已有记忆、与批内先前条目）/ 会话归属；原子写入。
    let items = vec![
        MemoryImportItem {
            content: "alpha".to_owned(),
            kind: Some(MemoryKind::Fact),
            scope: Some(MemoryLevel::User),
            session_id: None,
            tags: vec![],
        },
        MemoryImportItem {
            content: "new one".to_owned(),
            kind: Some(MemoryKind::Preference),
            scope: Some(MemoryLevel::User),
            session_id: None,
            tags: vec!["imported".to_owned()],
        },
        MemoryImportItem {
            content: "new two".to_owned(),
            kind: None,
            scope: Some(MemoryLevel::Session),
            session_id: Some(session_id.clone()),
            tags: vec![],
        },
        MemoryImportItem {
            content: "NEW  ONE!".to_owned(),
            kind: None,
            scope: None,
            session_id: None,
            tags: vec![],
        },
        MemoryImportItem {
            content: "new three".to_owned(),
            kind: Some(MemoryKind::Summary),
            scope: Some(MemoryLevel::User),
            session_id: None,
            tags: vec![],
        },
    ];
    let imported = store
        .import_memories(
            &owner(),
            &MemoryImportRequest {
                items: items.clone(),
                dry_run: false,
            },
        )
        .expect("import");
    assert!(!imported.dry_run);
    assert_eq!(imported.total, 5);
    assert_eq!(imported.imported, 3);
    assert_eq!(imported.would_import, 3);
    assert_eq!(imported.skipped_duplicates, 2);
    assert_eq!(imported.ids.len(), 3);
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        6
    );
    let new_one = store
        .get_memory(&owner(), &imported.ids[0])
        .expect("get imported")
        .expect("imported memory");
    assert_eq!(new_one.content, "new one");
    assert_eq!(new_one.kind, MemoryKind::Preference);
    assert_eq!(new_one.scope, MemoryLevel::User);
    assert_eq!(new_one.source, "import");
    assert_eq!(new_one.tags, vec!["imported".to_owned()]);
    let new_two = store
        .get_memory(&owner(), &imported.ids[1])
        .expect("get imported")
        .expect("imported memory");
    assert_eq!(new_two.kind, MemoryKind::Note, "kind defaults to note");
    assert_eq!(new_two.scope, MemoryLevel::Session);
    assert_eq!(new_two.session_id.as_deref(), Some(session_id.as_str()));
    assert_eq!(new_two.source, "import");

    // 重复导入同一批：全部被去重。
    let repeated = store
        .import_memories(
            &owner(),
            &MemoryImportRequest {
                items: items.clone(),
                dry_run: false,
            },
        )
        .expect("re-import");
    assert_eq!(repeated.imported, 0);
    assert_eq!(repeated.skipped_duplicates, 5);
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        6
    );
    // dry-run：只计数，不写入。
    let preview = store
        .import_memories(
            &owner(),
            &MemoryImportRequest {
                items: vec![
                    MemoryImportItem {
                        content: "preview memory".to_owned(),
                        kind: None,
                        scope: None,
                        session_id: None,
                        tags: vec![],
                    },
                    MemoryImportItem {
                        content: "ALPHA!".to_owned(),
                        kind: None,
                        scope: None,
                        session_id: None,
                        tags: vec![],
                    },
                ],
                dry_run: true,
            },
        )
        .expect("dry-run import");
    assert!(preview.dry_run);
    assert_eq!(preview.total, 2);
    assert_eq!(preview.imported, 0);
    assert_eq!(preview.would_import, 1);
    assert_eq!(preview.skipped_duplicates, 1);
    assert!(preview.ids.is_empty());
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        6
    );

    // 非法批次整批拒绝、不留下部分写入。
    let valid = MemoryImportItem {
        content: "must not persist".to_owned(),
        kind: None,
        scope: None,
        session_id: None,
        tags: vec![],
    };
    let invalid_batches: Vec<(&str, MemoryImportRequest)> = vec![
        (
            "blank content",
            MemoryImportRequest {
                items: vec![
                    valid.clone(),
                    MemoryImportItem {
                        content: "   ".to_owned(),
                        ..valid.clone()
                    },
                ],
                dry_run: false,
            },
        ),
        (
            "too many tags",
            MemoryImportRequest {
                items: vec![MemoryImportItem {
                    tags: (0..17).map(|index| format!("t{index}")).collect(),
                    ..valid.clone()
                }],
                dry_run: false,
            },
        ),
        (
            "blank tag",
            MemoryImportRequest {
                items: vec![MemoryImportItem {
                    tags: vec!["  ".to_owned()],
                    ..valid.clone()
                }],
                dry_run: false,
            },
        ),
        (
            "session scope without session",
            MemoryImportRequest {
                items: vec![MemoryImportItem {
                    scope: Some(MemoryLevel::Session),
                    ..valid.clone()
                }],
                dry_run: false,
            },
        ),
        (
            "user scope with session",
            MemoryImportRequest {
                items: vec![MemoryImportItem {
                    session_id: Some(session_id.clone()),
                    ..valid.clone()
                }],
                dry_run: false,
            },
        ),
        (
            "too many items",
            MemoryImportRequest {
                items: (0..101)
                    .map(|index| MemoryImportItem {
                        content: format!("bulk {index}"),
                        ..valid.clone()
                    })
                    .collect(),
                dry_run: false,
            },
        ),
        (
            "oversized content",
            MemoryImportRequest {
                items: vec![MemoryImportItem {
                    content: "x".repeat(4001),
                    ..valid.clone()
                }],
                dry_run: false,
            },
        ),
    ];
    for (label, request) in invalid_batches {
        assert!(
            matches!(
                store.import_memories(&owner(), &request),
                Err(StoreError::InvalidInput(_))
            ),
            "{label} must be rejected"
        );
        let page = store
            .list_memories(
                &owner(),
                &MemoryQuery::new().with_search("must not persist"),
            )
            .expect("search");
        assert_eq!(page.total, 0, "{label} must not partially write");
    }
    // 未知 / 他人的会话 → NotFound，且整批不写入。
    assert!(matches!(
        store.import_memories(
            &owner(),
            &MemoryImportRequest {
                items: vec![
                    valid.clone(),
                    MemoryImportItem {
                        scope: Some(MemoryLevel::Session),
                        session_id: Some("sess_missing".to_owned()),
                        ..valid.clone()
                    },
                ],
                dry_run: false,
            },
        ),
        Err(StoreError::NotFound { .. })
    ));
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new())
            .expect("list")
            .total,
        6
    );

    // 首次得到一个合法导入：确认导入不会受前面失败批次的污染。
    let one = store
        .import_memories(
            &owner(),
            &MemoryImportRequest {
                items: vec![valid.clone()],
                dry_run: false,
            },
        )
        .expect("single import");
    assert_eq!(one.imported, 1);
    assert_eq!(one.skipped_duplicates, 0);

    // 500 条上限：整批拒绝、无部分写入。
    while store
        .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
        .expect("count")
        .total
        < 500
    {
        let index = store
            .list_memories(&owner(), &MemoryQuery::new().with_pagination(1, 0))
            .expect("count")
            .total;
        store
            .create_memory(
                &owner(),
                NewMemory::new(
                    format!("limit filler {index}"),
                    MemoryKind::Note,
                    MemoryLevel::User,
                ),
            )
            .expect("fill");
    }
    assert!(matches!(
        store.import_memories(
            &owner(),
            &MemoryImportRequest {
                items: vec![
                    MemoryImportItem {
                        content: "over limit one".to_owned(),
                        ..valid.clone()
                    },
                    MemoryImportItem {
                        content: "over limit two".to_owned(),
                        ..valid.clone()
                    },
                ],
                dry_run: false,
            },
        ),
        Err(StoreError::InvalidInput(_))
    ));
    assert_eq!(
        store
            .list_memories(&owner(), &MemoryQuery::new().with_search("over limit"))
            .expect("search")
            .total,
        0,
        "over-limit imports must not partially write"
    );
    // 其他 owner 完全看不到 alice 的数据。
    let bob = MemoryOwner::new("bob", 1);
    assert_eq!(
        store
            .list_memories(&bob, &MemoryQuery::new())
            .expect("bob list")
            .total,
        0
    );
    assert_eq!(
        store
            .export_memories(&bob, &MemoryQuery::new().with_pagination(500, 0))
            .expect("bob export")
            .total,
        0
    );
    let bob_import = store
        .import_memories(
            &bob,
            &MemoryImportRequest {
                items: vec![valid],
                dry_run: false,
            },
        )
        .expect("bob import");
    assert_eq!(bob_import.imported, 1);
    assert_eq!(
        store
            .list_memories(&bob, &MemoryQuery::new())
            .expect("bob list")
            .total,
        1
    );
}

#[test]
fn retention_sweeps_expired_candidates_and_respects_scope_and_owner() {
    let path = temp_path("retention");
    let store = SqliteStore::open(&path).expect("open file store");
    let alice = owner();
    let alice_scope = alice_scope();
    let session = store
        .create_session(NewSession::new(alice_scope.clone(), "retention"))
        .expect("session");
    say(
        &store,
        &alice_scope,
        &session.id,
        "记住：old memory to retain",
    );
    let extracted = extract(&store, &alice, Some(&session.id), false);
    let accepted = store
        .accept_memory_candidate(&alice, &extracted.candidates[0].id)
        .expect("accept")
        .expect("exists");
    let old_memory_id = accepted.memory.id.clone();

    // 另一条 pending 候选（过期待审核）和一条 rejected 候选（超期已拒绝）。
    let pending_session = store
        .create_session(NewSession::new(alice_scope.clone(), "pending sweep"))
        .expect("pending session");
    say(
        &store,
        &alice_scope,
        &pending_session.id,
        "记住：pending will expire",
    );
    let pending = extract(&store, &alice, Some(&pending_session.id), false);
    let pending_id = pending.candidates[0].id.clone();
    let rejected_session = store
        .create_session(NewSession::new(alice_scope.clone(), "rejected sweep"))
        .expect("rejected session");
    say(
        &store,
        &alice_scope,
        &rejected_session.id,
        "记住：rejected will expire",
    );
    let rejected_candidate = extract(&store, &alice, Some(&rejected_session.id), false);
    let rejected_id = rejected_candidate.candidates[0].id.clone();
    store
        .reject_memory_candidate(&alice, &rejected_id, Some("noisy"))
        .expect("reject")
        .expect("exists");

    // 新建的两条记忆：一条用户级（将被保留），一条会话级（将被保留）。
    let keep_user = store
        .create_memory(
            &alice,
            NewMemory::new("fresh user memory", MemoryKind::Note, MemoryLevel::User),
        )
        .expect("keep user");
    let keep_session = store
        .create_memory(
            &alice,
            NewMemory::new(
                "fresh session memory",
                MemoryKind::Note,
                MemoryLevel::Session,
            )
            .with_session_id(&session.id),
        )
        .expect("keep session");
    // bob 的一条会话级记忆不应被 alice 的保留清理影响。
    let bob = MemoryOwner::new("bob", 1);
    let bob_scope = SessionScope::new("bob", 1);
    let bob_session = store
        .create_session(NewSession::new(bob_scope.clone(), "bob retention"))
        .expect("bob session");
    let bob_memory = store
        .create_memory(
            &bob,
            NewMemory::new("bob memory", MemoryKind::Note, MemoryLevel::Session)
                .with_session_id(&bob_session.id),
        )
        .expect("bob memory");

    // 用第二个连接改写时间戳：模拟 30 天前的数据。
    {
        let conn = rusqlite::Connection::open(&path).expect("direct connection");
        conn.execute(
            "UPDATE memories SET created_at = 1, updated_at = 1 WHERE id = ?1",
            [&old_memory_id],
        )
        .expect("age old memory");
        // bob 的同名时间戳也改老，但 owner 不同（不应受影响；保留全部 bob 数据）。
        conn.execute(
            "UPDATE memories SET created_at = 1, updated_at = 1 WHERE id = ?1",
            [&bob_memory.id],
        )
        .expect("age bob memory");
        conn.execute(
            "UPDATE memory_candidates SET created_at = 1, expires_at = 2 WHERE id = ?1",
            [&pending_id],
        )
        .expect("expire pending candidate");
        // rejected 候选的 CHECK 要求 decided_at >= created_at。
        conn.execute(
            "UPDATE memory_candidates SET created_at = 1, decided_at = 1 WHERE id = ?1",
            [&rejected_id],
        )
        .expect("age rejected candidate");
    }

    let cutoff = chiron_store::now_ms() - 1_000;
    // dry-run：只返回计数，不改动数据。
    let preview = store
        .retention_memories(
            &alice,
            &MemoryRetentionRequest {
                older_than: Some(cutoff),
                scope: None,
                kind: None,
                session_id: None,
                dry_run: true,
            },
        )
        .expect("preview retention");
    assert!(preview.dry_run);
    assert_eq!(preview.memories, 1);
    assert_eq!(
        preview.candidates, 3,
        "accepted + expired pending + stale rejected"
    );
    assert_eq!(
        preview.sources, 2,
        "accepted memory source + pending candidate source"
    );
    assert_eq!(
        store
            .list_memories(&alice, &MemoryQuery::new())
            .expect("list")
            .total,
        3
    );
    assert_eq!(
        store
            .list_memory_candidates(&alice, &MemoryCandidateQuery::default())
            .expect("candidates")
            .total,
        3,
        "accepted + pending + rejected are all visible without a status filter"
    );

    // 非法 older_than：未来时间、0、session + user scope。
    for invalid in [
        MemoryRetentionRequest {
            older_than: Some(chiron_store::now_ms() + 60_000),
            ..MemoryRetentionRequest::default()
        },
        MemoryRetentionRequest {
            older_than: Some(0),
            ..MemoryRetentionRequest::default()
        },
        MemoryRetentionRequest {
            older_than: Some(cutoff),
            scope: Some(MemoryLevel::User),
            session_id: Some(session.id.clone()),
            ..MemoryRetentionRequest::default()
        },
    ] {
        assert!(matches!(
            store.retention_memories(&alice, &invalid),
            Err(StoreError::InvalidInput(_))
        ));
    }

    // 真正清理：只删 alice 的 old memory 与过期候选；新鲜记忆 / bob 的记忆保留。
    let applied = store
        .retention_memories(
            &alice,
            &MemoryRetentionRequest {
                older_than: Some(cutoff),
                scope: None,
                kind: None,
                session_id: None,
                dry_run: false,
            },
        )
        .expect("apply retention");
    assert!(!applied.dry_run);
    assert_eq!(applied.memories, 1);
    assert_eq!(applied.candidates, 3);
    assert!(
        store
            .get_memory(&alice, &old_memory_id)
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .list_memory_sources(&alice, &old_memory_id)
            .expect("sources")
            .is_none()
    );
    let remaining = store
        .list_memory_candidates(&alice, &MemoryCandidateQuery::default())
        .expect("candidates after retention");
    assert_eq!(
        remaining.total, 0,
        "expired / stale candidates must be swept"
    );
    let kept = store
        .list_memories(&alice, &MemoryQuery::new())
        .expect("remaining memories");
    assert_eq!(kept.total, 2);
    assert!(kept.items.iter().any(|memory| memory.id == keep_user.id));
    assert!(kept.items.iter().any(|memory| memory.id == keep_session.id));
    assert!(
        store
            .get_memory(&bob, &bob_memory.id)
            .expect("get bob")
            .is_some(),
        "another owner's memories must never be swept"
    );

    // 按 scope 清理：只删 user 级记忆，session 级保留。
    thread::sleep(std::time::Duration::from_millis(2));
    let user_only = store
        .retention_memories(
            &alice,
            &MemoryRetentionRequest {
                older_than: Some(chiron_store::now_ms()),
                scope: Some(MemoryLevel::User),
                kind: None,
                session_id: None,
                dry_run: false,
            },
        )
        .expect("scope retention");
    assert_eq!(user_only.memories, 1);
    assert!(
        store
            .get_memory(&alice, &keep_user.id)
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .get_memory(&alice, &keep_session.id)
            .expect("get")
            .is_some()
    );

    // 旧的 purge API 也支持 older_than，并清理来源与派生候选。
    let purge_session = store
        .create_session(NewSession::new(alice_scope.clone(), "purge older"))
        .expect("purge session");
    say(
        &store,
        &alice_scope,
        &purge_session.id,
        "记住：purge me with older than",
    );
    let purge_candidate = extract(&store, &alice, Some(&purge_session.id), false);
    let purge_memory = store
        .accept_memory_candidate(&alice, &purge_candidate.candidates[0].id)
        .expect("accept")
        .expect("exists");
    {
        let conn = rusqlite::Connection::open(&path).expect("direct connection");
        conn.execute(
            "UPDATE memories SET created_at = 1, updated_at = 1 WHERE id = ?1",
            [&purge_memory.memory.id],
        )
        .expect("age purge memory");
    }
    let purged = store
        .purge_memories(
            &alice,
            &MemoryPurge::all().with_older_than(chiron_store::now_ms() - 1_000),
        )
        .expect("purge older than");
    assert_eq!(purged, 1);
    assert!(
        store
            .get_memory(&alice, &purge_memory.memory.id)
            .expect("get")
            .is_none()
    );
    assert!(
        store
            .list_memory_sources(&alice, &purge_memory.memory.id)
            .expect("sources")
            .is_none()
    );
}

#[test]
fn source_snapshots_record_attachment_metadata_and_survive_session_deletion() {
    let path = temp_path("sources");
    let store = SqliteStore::open(&path).expect("open file store");
    let scope = alice_scope();
    let session = store
        .create_session(NewSession::new(scope.clone(), "attachments"))
        .expect("session");
    let message_id = say(&store, &scope, &session.id, "记住：the spec is attached");
    {
        let conn = rusqlite::Connection::open(&path).expect("direct connection");
        conn.execute(
            "INSERT INTO attachments
                 (id, tenant_id, user_id, session_id, message_id, filename, media_type, size,
                  sha256, storage_key, created_at)
             VALUES ('att_fixture', 1, 'alice', ?1, ?2, 'spec.txt', 'text/plain', 5, ?3,
                     'att_fixture0001', 1)",
            rusqlite::params![session.id, message_id, "a".repeat(64)],
        )
        .expect("seed attachment metadata");
    }
    let extracted = extract(&store, &owner(), Some(&session.id), false);
    assert_eq!(extracted.created, 1);
    let accepted = store
        .accept_memory_candidate(&owner(), &extracted.candidates[0].id)
        .expect("accept")
        .expect("exists");
    let sources = store
        .list_memory_sources(&owner(), &accepted.memory.id)
        .expect("sources")
        .expect("memory active");
    assert_eq!(sources.len(), 2, "message source + bound attachment source");
    let message_source = sources
        .iter()
        .find(|source| source.attachment_id.is_none())
        .expect("message source");
    assert_eq!(
        message_source.message_id.as_deref(),
        Some(message_id.as_str())
    );
    assert_eq!(message_source.message_seq, Some(1));
    assert_eq!(message_source.role.as_deref(), Some("user"));
    assert_eq!(
        message_source.candidate_id.as_deref(),
        Some(extracted.candidates[0].id.as_str())
    );
    assert!(message_source.attachment_name.is_none());
    let attachment_source = sources
        .iter()
        .find(|source| source.attachment_id.as_deref() == Some("att_fixture"))
        .expect("attachment source");
    assert_eq!(
        attachment_source.attachment_name.as_deref(),
        Some("spec.txt")
    );
    assert_eq!(
        attachment_source.attachment_media_type.as_deref(),
        Some("text/plain")
    );
    assert_eq!(attachment_source.attachment_size, Some(5));
    assert_eq!(
        attachment_source.memory_id.as_deref(),
        Some(accepted.memory.id.as_str())
    );

    // 删除会话会级联删除消息与附件，但来源快照（含附件元数据）与记忆保留。
    assert!(
        store
            .delete_session_scoped(&scope, &session.id)
            .expect("delete session")
    );
    let kept = store
        .get_memory(&owner(), &accepted.memory.id)
        .expect("get memory")
        .expect("memory survives");
    assert_eq!(kept.content, "the spec is attached");
    let after = store
        .list_memory_sources(&owner(), &accepted.memory.id)
        .expect("sources after session delete")
        .expect("memory active");
    assert_eq!(after.len(), 2);
    assert!(
        after
            .iter()
            .any(|source| source.attachment_name.as_deref() == Some("spec.txt"))
    );
    // 其他 owner 无法读取来源。
    assert!(
        store
            .list_memory_sources(&MemoryOwner::new("bob", 1), &accepted.memory.id)
            .expect("foreign sources")
            .is_none()
    );
    assert!(
        store
            .list_memory_sources(&MemoryOwner::new("alice", 2), &accepted.memory.id)
            .expect("other tenant sources")
            .is_none()
    );
}
