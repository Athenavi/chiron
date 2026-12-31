#![cfg(not(target_arch = "wasm32"))]

//! MCP server plugin client coverage: typed DTOs, strict payload parsing, wire bodies,
//! percent-encoded ids, error mapping (including 401 token clearing and message redaction),
//! and real health/tools observation responses. No external network is used.

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient,
    MCP_APPROVAL_LEGACY_ALLOW_ANNOTATED_READ_ONLY, MCP_APPROVAL_REQUIRE_FOR_ALL, McpApprovalPolicy,
    McpServer, McpServerInput, McpServerPhase, McpServerStatus,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN: &str = "chiron_mcp_token_0123456789abcdef";
const LEAK: &str = "sk-mcp-secret-0123456789abcdef";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("stub URL must be valid");
    HttpChironClient::new(config).expect("client must initialize")
}

fn user_json() -> Value {
    json!({
        "id": "usr_1",
        "email": "owner@local",
        "name": "Owner",
        "role": "owner",
        "tenant_id": 1,
        "password_set": false,
        "must_change_password": false
    })
}

fn auth_envelope() -> String {
    json!({
        "success": true,
        "data": { "token": TOKEN, "user": user_json() }
    })
    .to_string()
}

fn envelope(data: Value) -> String {
    json!({ "success": true, "data": data }).to_string()
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "success": false, "code": code, "error": message, "message": message }).to_string()
}

fn server_data() -> Value {
    json!({
        "id": "docs",
        "program": "/usr/local/bin/mcp-docs",
        "args": ["--stdio", "--root", "/srv/docs"],
        "env": ["DOCS_HOME"],
        "enabled": true,
        "enabledTools": ["search"],
        "disabledTools": ["write_page"],
        "approvalPolicy": "require_for_all",
        "requestTimeoutMs": 30000,
        "callTimeoutMs": 60000,
        "shutdownTimeoutMs": 2000,
        "maxFrameBytes": 1048576,
        "maxTotalOutputBytes": 8388608,
        "maxInFlight": 4,
        "maxToolsListPages": 4,
        "maxTools": 64,
        "maxResultChars": 20000,
        "createdAt": 1700000000000i64,
        "updatedAt": 1700000000001i64
    })
}

fn expected_server() -> McpServer {
    McpServer {
        id: "docs".to_owned(),
        program: "/usr/local/bin/mcp-docs".to_owned(),
        args: vec![
            "--stdio".to_owned(),
            "--root".to_owned(),
            "/srv/docs".to_owned(),
        ],
        env: vec!["DOCS_HOME".to_owned()],
        enabled: true,
        enabled_tools: vec!["search".to_owned()],
        disabled_tools: vec!["write_page".to_owned()],
        approval_policy: McpApprovalPolicy::RequireForAll,
        request_timeout_ms: 30000,
        call_timeout_ms: 60000,
        shutdown_timeout_ms: 2000,
        max_frame_bytes: 1048576,
        max_total_output_bytes: 8388608,
        max_in_flight: 4,
        max_tools_list_pages: 4,
        max_tools: 64,
        max_result_chars: 20000,
        created_at: 1700000000000,
        updated_at: 1700000000001,
    }
}

fn tool_data() -> Value {
    json!({
        "name": "search",
        "capability": "mcp:docs/search",
        "description": "Search the documentation",
        "inputSchema": {
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        },
        "readOnly": true,
        "destructive": false,
        "requiresApproval": true
    })
}

#[tokio::test]
async fn mcp_crud_round_trips_over_the_real_wire_contract() {
    let mut created = server_data();
    created["enabled"] = json!(false);
    let mut updated = created.clone();
    updated["disabledTools"] = json!([]);
    updated["maxTools"] = json!(32);
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(200, envelope(json!({"servers": [server_data()]}))),
        // Create returns 201 with an envelope.
        StubResponse::json(201, envelope(created.clone())),
        // Bare (unwrapped) payload is accepted too.
        StubResponse::json(200, server_data().to_string()),
        StubResponse::json(200, envelope(updated.clone())),
        StubResponse::empty(204),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let list = client.list_mcp_servers().await.expect("list servers");
    assert_eq!(list.servers, vec![expected_server()]);

    let mut input = McpServerInput::from_server(&expected_server());
    input.enabled = false;
    let created_server = client
        .create_mcp_server(&input)
        .await
        .expect("create server");
    assert_eq!(created_server.id, "docs");
    assert!(!created_server.enabled);
    assert_eq!(
        created_server.approval_policy,
        McpApprovalPolicy::RequireForAll
    );

    let fetched = client.get_mcp_server("docs").await.expect("get server");
    assert_eq!(fetched, expected_server());

    let mut update = McpServerInput::from_server(&expected_server());
    update.disabled_tools = Vec::new();
    update.max_tools = Some(32);
    let updated_server = client
        .update_mcp_server("docs", &update)
        .await
        .expect("update server");
    assert!(updated_server.disabled_tools.is_empty());
    assert_eq!(updated_server.max_tools, 32);

    client
        .delete_mcp_server("docs")
        .await
        .expect("delete server");

    let requests = server.requests();
    assert_eq!(requests.len(), 6, "bootstrap + five MCP calls");
    let expected_auth = format!("Bearer {TOKEN}");
    for request in requests.iter().skip(1) {
        assert_eq!(
            request.header("authorization"),
            Some(expected_auth.as_str())
        );
    }
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/v1/plugins/mcp");
    // POST body keeps the id and sends only known camelCase fields; env carries names.
    assert_eq!(requests[2].method, "POST");
    assert_eq!(requests[2].target, "/v1/plugins/mcp");
    let create_body = requests[2].body_json();
    assert_eq!(create_body["id"], json!("docs"));
    assert_eq!(create_body["program"], json!("/usr/local/bin/mcp-docs"));
    assert_eq!(create_body["env"], json!(["DOCS_HOME"]));
    assert_eq!(create_body["approvalPolicy"], json!("require_for_all"));
    assert_eq!(create_body["enabled"], json!(false));
    assert_eq!(create_body["maxResultChars"], json!(20000));
    assert!(
        create_body.get("createdAt").is_none(),
        "server-managed fields are not sent"
    );
    assert!(create_body.get("updatedAt").is_none());
    assert_eq!(requests[3].method, "GET");
    assert_eq!(requests[3].target, "/v1/plugins/mcp/docs");
    // PUT omits the body id (the path carries it) and keeps the effective policy.
    assert_eq!(requests[4].method, "PUT");
    assert_eq!(requests[4].target, "/v1/plugins/mcp/docs");
    let update_body = requests[4].body_json();
    assert!(update_body.get("id").is_none());
    assert_eq!(update_body["approvalPolicy"], json!("require_for_all"));
    assert_eq!(update_body["maxTools"], json!(32));
    assert_eq!(update_body["disabledTools"], json!([]));
    assert_eq!(requests[5].method, "DELETE");
    assert_eq!(requests[5].target, "/v1/plugins/mcp/docs");
}

#[tokio::test]
async fn mcp_ids_are_single_percent_encoded_path_segments_and_local_checks_send_nothing() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        // The reply describes a valid server; only the request path is under test.
        StubResponse::json(200, envelope(server_data())),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let fetched = client
        .get_mcp_server("docs/one two?x=1#frag")
        .await
        .expect("path id is encoded as one opaque segment");
    assert_eq!(fetched.id, "docs");
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].target,
        "/v1/plugins/mcp/docs%2Fone%20two%3Fx=1%23frag"
    );

    // A missing create id and a mismatched update id are rejected before any request.
    let mut no_id = McpServerInput::new("/usr/local/bin/mcp-docs");
    no_id.id = None;
    assert!(matches!(
        client.create_mcp_server(&no_id).await,
        Err(ClientError::Config(_))
    ));
    let mismatch = McpServerInput {
        id: Some("other".to_owned()),
        ..McpServerInput::new("/usr/local/bin/mcp-docs")
    };
    assert!(matches!(
        client.update_mcp_server("docs", &mismatch).await,
        Err(ClientError::Config(_))
    ));
    assert_eq!(
        server.request_count(),
        2,
        "local validation must not send a request"
    );
    assert!(client.is_authenticated());
}

#[tokio::test]
async fn mcp_errors_map_to_statuses_redact_server_text_and_401_clears_the_token() {
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(
            400,
            error_body("invalid_mcp_server", "MCP server configuration is invalid"),
        ),
        StubResponse::json(
            403,
            error_body(
                "forbidden",
                "insufficient permissions; API keys are not allowed",
            ),
        ),
        StubResponse::json(404, error_body("not_found", "MCP server not found")),
        StubResponse::json(
            409,
            error_body(
                "mcp_server_conflict",
                "an MCP server with this id already exists",
            ),
        ),
        StubResponse::json(
            503,
            error_body(
                "mcp_store_unavailable",
                &format!("MCP plugin storage is not available; leaked {LEAK} secret"),
            ),
        ),
        StubResponse::json(401, error_body("unauthorized", "authentication required")),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let mut input = McpServerInput::new("/usr/local/bin/mcp-docs");
    input.id = Some("docs".to_owned());

    assert!(matches!(
        client.create_mcp_server(&input).await,
        Err(ClientError::HttpStatus { status: 400, code: Some(code), .. }) if code == "invalid_mcp_server"
    ));
    assert!(matches!(
        client.list_mcp_servers().await,
        Err(ClientError::HttpStatus { status: 403, code: Some(code), .. }) if code == "forbidden"
    ));
    assert!(matches!(
        client.get_mcp_server("docs").await,
        Err(ClientError::HttpStatus { status: 404, code: Some(code), .. }) if code == "not_found"
    ));
    assert!(matches!(
        client.create_mcp_server(&input).await,
        Err(ClientError::HttpStatus { status: 409, code: Some(code), .. }) if code == "mcp_server_conflict"
    ));
    let unavailable = client
        .check_mcp_server_health("docs")
        .await
        .expect_err("503 maps to an HTTP status error");
    match &unavailable {
        ClientError::HttpStatus {
            status: 503,
            code: Some(code),
            message,
        } => {
            assert_eq!(code, "mcp_store_unavailable");
            let rendered = format!("{unavailable} {unavailable:?}");
            assert!(
                !rendered.contains(LEAK),
                "server text must be redacted: {rendered}"
            );
            assert!(
                message
                    .as_deref()
                    .is_some_and(|text| text.contains("MCP plugin storage"))
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert!(client.is_authenticated(), "403/404/409/503 keep the token");

    assert!(matches!(
        client.list_mcp_server_tools("docs").await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert!(!client.is_authenticated(), "401 must drop the stored token");
    let count = server.request_count();
    assert!(matches!(
        client.list_mcp_servers().await,
        Err(ClientError::Unauthenticated(_))
    ));
    assert_eq!(
        server.request_count(),
        count,
        "no request is sent without a token"
    );
}

#[tokio::test]
async fn mcp_status_health_and_tools_report_real_phases_and_legacy_policy_normalization() {
    let mut legacy = server_data();
    legacy["approvalPolicy"] = json!(MCP_APPROVAL_LEGACY_ALLOW_ANNOTATED_READ_ONLY);
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        // status: snapshot only, real phase.
        StubResponse::json(
            200,
            envelope(json!({"id": "docs", "phase": "idle", "error": null})),
        ),
        // health: real discovery failure is HTTP 200 with unavailable + error.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "unavailable",
                "error": "MCP server `docs` could not start: program not found"
            })),
        ),
        // tools: real discovery succeeded; legacy approvalPolicy is normalized on read.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "running",
                "error": null,
                "tools": [tool_data()]
            })),
        ),
        // tools when unavailable: empty list plus the real error.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "unavailable",
                "error": "discovery timed out",
                "tools": []
            })),
        ),
        // strict parsing: an unknown tool field is a contract violation.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "running",
                "error": null,
                "tools": [{
                    "name": "search",
                    "capability": "mcp:docs/search",
                    "description": "x",
                    "inputSchema": {},
                    "readOnly": true,
                    "destructive": false,
                    "requiresApproval": true,
                    "annotations": {"title": "unexpected"}
                }]
            })),
        ),
        // strict parsing: legacy approval policy on a server read is normalized, not rejected.
        StubResponse::json(200, envelope(legacy)),
        // strict parsing: an unknown approval policy is rejected.
        StubResponse::json(
            200,
            envelope({
                let mut bad = server_data();
                bad["approvalPolicy"] = json!("never_ask");
                bad
            }),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    let status = client.get_mcp_server_status("docs").await.expect("status");
    assert_eq!(
        status,
        McpServerStatus {
            id: "docs".to_owned(),
            phase: McpServerPhase::Idle,
            error: None,
        }
    );

    let health = client
        .check_mcp_server_health("docs")
        .await
        .expect("health");
    assert_eq!(health.phase, McpServerPhase::Unavailable);
    assert!(health.phase.is_unavailable());
    assert_eq!(
        health.error.as_deref(),
        Some("MCP server `docs` could not start: program not found")
    );

    let tools = client.list_mcp_server_tools("docs").await.expect("tools");
    assert_eq!(tools.phase, McpServerPhase::Running);
    assert!(tools.error.is_none());
    assert_eq!(tools.tools.len(), 1);
    let tool = &tools.tools[0];
    assert_eq!(tool.name, "search");
    assert_eq!(tool.capability, "mcp:docs/search");
    assert_eq!(tool.preference_key(), "mcp:docs/search");
    assert!(tool.requires_approval);
    assert!(tool.read_only);
    assert!(!tool.destructive);
    assert_eq!(tool.input_schema["required"], json!(["query"]));

    let unavailable = client
        .list_mcp_server_tools("docs")
        .await
        .expect("unavailable is still a real tool result");
    assert_eq!(unavailable.phase, McpServerPhase::Unavailable);
    assert_eq!(unavailable.error.as_deref(), Some("discovery timed out"));
    assert!(unavailable.tools.is_empty());

    assert!(matches!(
        client.list_mcp_server_tools("docs").await,
        Err(ClientError::InvalidResponse(_))
    ));
    let normalized = client
        .get_mcp_server("docs")
        .await
        .expect("legacy row is normalized");
    assert_eq!(normalized.approval_policy, McpApprovalPolicy::RequireForAll);
    let encoded = serde_json::to_string(&normalized).expect("serialize server");
    assert!(encoded.contains("\"approvalPolicy\":\"require_for_all\""));
    assert!(!encoded.contains("allow_annotated_read_only"));
    assert!(matches!(
        client.get_mcp_server("docs").await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(client.is_authenticated(), "invalid payloads keep the token");

    let requests = server.requests();
    assert_eq!(requests.len(), 8, "bootstrap + seven MCP requests");
    let expected_paths = [
        "/v1/plugins/mcp/docs/status",
        "/v1/plugins/mcp/docs/health",
        "/v1/plugins/mcp/docs/tools",
        "/v1/plugins/mcp/docs/tools",
        "/v1/plugins/mcp/docs/tools",
        "/v1/plugins/mcp/docs",
        "/v1/plugins/mcp/docs",
    ];
    for (request, expected) in requests.iter().skip(1).zip(expected_paths) {
        assert_eq!(request.method, "GET");
        assert_eq!(request.target, expected);
        assert_eq!(
            request.header("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
    }
    assert_eq!(MCP_APPROVAL_REQUIRE_FOR_ALL, "require_for_all");
}

#[tokio::test]
async fn mcp_strict_parsing_rejects_unknown_fields_duplicates_and_malformed_tools() {
    let mut unknown_server = server_data();
    unknown_server["envValues"] = json!({"DOCS_HOME": LEAK});
    let mut bad_capability = tool_data();
    bad_capability["capability"] = json!("mcp:other/search");
    let server = StubServer::start(vec![
        StubResponse::json(200, auth_envelope()),
        StubResponse::json(
            200,
            envelope(json!({"servers": [server_data(), server_data()]})),
        ),
        StubResponse::json(200, envelope(unknown_server)),
        StubResponse::json(
            200,
            envelope(json!({"servers": [{
                "id": "docs",
                "program": "/usr/local/bin/mcp-docs",
                "args": [],
                "env": [],
                "enabled": true,
                "enabledTools": [],
                "disabledTools": [],
                "approvalPolicy": "require_for_all"
            }]})),
        ),
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "running",
                "error": null,
                "tools": [bad_capability]
            })),
        ),
        // Duplicate tool names are rejected as a contract violation.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "running",
                "error": null,
                "tools": [tool_data(), tool_data()]
            })),
        ),
        // An unavailable phase with no error is still a valid response.
        StubResponse::json(
            200,
            envelope(json!({
                "id": "docs",
                "phase": "unavailable",
                "error": null,
                "tools": []
            })),
        ),
        StubResponse::json(
            200,
            json!({"success": false, "data": {"servers": []}}).to_string(),
        ),
    ])
    .await;
    let client = client_for(&server);
    client.bootstrap_local().await.expect("bootstrap");

    for _ in 0..3 {
        assert!(matches!(
            client.list_mcp_servers().await,
            Err(ClientError::InvalidResponse(_))
        ));
    }
    for _ in 0..2 {
        assert!(matches!(
            client.list_mcp_server_tools("docs").await,
            Err(ClientError::InvalidResponse(_))
        ));
    }
    // An unavailable phase with no error is accepted: the phase itself is the fact.
    let no_error = client
        .list_mcp_server_tools("docs")
        .await
        .expect("unavailable without error still parses");
    assert_eq!(no_error.phase, McpServerPhase::Unavailable);
    assert!(no_error.tools.is_empty());
    // `success: false` under HTTP 200 is a contract violation.
    assert!(matches!(
        client.list_mcp_servers().await,
        Err(ClientError::InvalidResponse(_))
    ));
    assert!(client.is_authenticated(), "invalid payloads keep the token");
    assert_eq!(server.request_count(), 8, "bootstrap + seven responses");
}
