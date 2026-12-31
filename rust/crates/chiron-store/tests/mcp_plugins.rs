//! MCP server 配置仓储（schema v19）的行为测试：CRUD、租户隔离、校验、审计元数据。

use chiron_store::{
    AUDIT_ACTION_MCP_SERVER_CREATED, AUDIT_ACTION_MCP_SERVER_DELETED,
    AUDIT_ACTION_MCP_SERVER_UPDATED, MCP_APPROVAL_REQUIRE_FOR_ALL, McpServerInput, SCHEMA_VERSION,
    SqliteStore, StoreError,
};

fn program() -> String {
    std::env::temp_dir()
        .join("chiron-mcp-store-test-server.exe")
        .to_string_lossy()
        .into_owned()
}

fn input(id: &str) -> McpServerInput {
    McpServerInput {
        id: id.to_owned(),
        program: program(),
        args: vec!["--flag".to_owned(), "super-secret-arg-value".to_owned()],
        env: vec!["CHIRON_STORE_TEST_SECRET".to_owned()],
        enabled: true,
        enabled_tools: vec!["echo".to_owned()],
        disabled_tools: vec!["write_note".to_owned()],
        approval_policy: MCP_APPROVAL_REQUIRE_FOR_ALL.to_owned(),
        request_timeout_ms: 30_000,
        call_timeout_ms: 55_000,
        shutdown_timeout_ms: 2_000,
        max_frame_bytes: 8 * 1024 * 1024,
        max_total_output_bytes: 64 * 1024 * 1024,
        max_in_flight: 1,
        max_tools_list_pages: 50,
        max_tools: 512,
        max_result_chars: 16 * 1024,
    }
}

#[test]
fn schema_v19_is_idempotent_and_starts_with_no_servers() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    const {
        assert!(
            SCHEMA_VERSION >= 19,
            "this test requires the v19 MCP plugins migration to be present"
        )
    };
    store.migrate().expect("migrate again");
    assert_eq!(store.schema_version().expect("version"), SCHEMA_VERSION);
    assert!(
        store.list_mcp_servers(1).expect("list").is_empty(),
        "migration must not seed any MCP server"
    );
}

#[test]
fn crud_is_tenant_scoped_and_audited_without_secrets() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    let first = store
        .create_mcp_server(1, "admin-1", &input("zeta"))
        .expect("create zeta");
    assert_eq!(first.id, "zeta");
    assert_eq!(first.args[1], "super-secret-arg-value");
    assert_eq!(first.env, vec!["CHIRON_STORE_TEST_SECRET".to_owned()]);
    store
        .create_mcp_server(1, "admin-1", &input("alpha"))
        .expect("create alpha");

    // 重复 id 冲突，且不会覆盖已有配置。
    let duplicate = store.create_mcp_server(1, "admin-1", &input("zeta"));
    assert!(matches!(duplicate, Err(StoreError::Conflict(_))));

    // 列表按 id 升序；其他租户看不到。
    let listed = store.list_mcp_servers(1).expect("list tenant 1");
    let ids: Vec<&str> = listed.iter().map(|record| record.id.as_str()).collect();
    assert_eq!(ids, vec!["alpha", "zeta"]);
    assert!(store.list_mcp_servers(2).expect("list tenant 2").is_empty());
    assert!(
        store
            .get_mcp_server(2, "zeta")
            .expect("cross tenant get")
            .is_none()
    );

    // 全量更新：保留 created_at，更新字段与 updated_at。
    let mut updated = input("zeta");
    updated.enabled = false;
    updated.args = vec!["--changed".to_owned()];
    updated.enabled_tools = vec!["read_info".to_owned()];
    let record = store
        .update_mcp_server(1, "admin-1", &updated)
        .expect("update zeta");
    assert!(!record.enabled);
    assert_eq!(record.args, vec!["--changed".to_owned()]);
    assert_eq!(record.enabled_tools, vec!["read_info".to_owned()]);
    assert_eq!(record.created_at, first.created_at);
    // 跨租户更新是 NotFound，不触碰 tenant 1 的记录。
    assert!(matches!(
        store.update_mcp_server(2, "admin-2", &updated),
        Err(StoreError::NotFound { .. })
    ));
    assert!(
        !store
            .get_mcp_server(1, "zeta")
            .expect("get")
            .expect("record")
            .enabled
    );

    // 审计事件只含元数据：不含 argv / 环境变量名或值。
    let page = store
        .list_audit_events(1, 50, 0, None)
        .expect("list audit events");
    let actions: Vec<&str> = page
        .items
        .iter()
        .map(|event| event.action.as_str())
        .collect();
    assert!(actions.contains(&AUDIT_ACTION_MCP_SERVER_CREATED));
    assert!(actions.contains(&AUDIT_ACTION_MCP_SERVER_UPDATED));
    assert!(!actions.contains(&AUDIT_ACTION_MCP_SERVER_DELETED));
    let encoded = serde_json::to_string(&page.items).expect("serialize audit");
    for forbidden in [
        "super-secret-arg-value",
        "CHIRON_STORE_TEST_SECRET",
        "--changed",
        "--flag",
    ] {
        assert!(
            !encoded.contains(forbidden),
            "audit must not leak {forbidden:?}: {encoded}"
        );
    }
    // 其他租户看不到这些审计事件。
    assert!(
        store
            .list_audit_events(2, 50, 0, None)
            .expect("tenant 2 audit")
            .items
            .is_empty()
    );

    // 删除：跨租户 NotFound，成功后配置与审计都落在正确租户。
    assert!(matches!(
        store.delete_mcp_server(2, "admin-2", "zeta"),
        Err(StoreError::NotFound { .. })
    ));
    store
        .delete_mcp_server(1, "admin-1", "zeta")
        .expect("delete zeta");
    assert!(store.get_mcp_server(1, "zeta").expect("get").is_none());
    assert_eq!(store.list_mcp_servers(1).expect("list").len(), 1);
    let page = store
        .list_audit_events(1, 50, 0, Some(AUDIT_ACTION_MCP_SERVER_DELETED))
        .expect("deleted audit");
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].target_id, "zeta");
    assert_eq!(page.items[0].details["enabled"], false);
}

#[test]
fn invalid_configuration_is_rejected_without_writes() {
    let store = SqliteStore::open_in_memory().expect("open in-memory store");
    type Mutation = Box<dyn Fn(&mut McpServerInput)>;
    let cases: Vec<(&str, Mutation)> = vec![
        (
            "relative program",
            Box::new(|input| input.program = "server.exe".to_owned()),
        ),
        ("bad id", Box::new(|input| input.id = "Bad ID".to_owned())),
        (
            "env value instead of name",
            Box::new(|input| input.env = vec!["CHIRON_TEST_SECRET=value".to_owned()]),
        ),
        (
            "too many args",
            Box::new(|input| input.args = (0..65).map(|index| format!("arg{index}")).collect()),
        ),
        (
            "bad approval policy",
            Box::new(|input| input.approval_policy = "allow_all".to_owned()),
        ),
        (
            "zero timeout",
            Box::new(|input| input.request_timeout_ms = 0),
        ),
    ];
    for (label, mutate) in cases {
        let mut bad = input("bad");
        mutate(&mut bad);
        let result = store.create_mcp_server(1, "admin-1", &bad);
        assert!(
            matches!(result, Err(StoreError::InvalidInput(_))),
            "{label}: {result:?}"
        );
    }
    assert!(store.list_mcp_servers(1).expect("list").is_empty());
    assert!(
        store
            .list_audit_events(1, 50, 0, None)
            .expect("audit")
            .items
            .is_empty()
    );
}
