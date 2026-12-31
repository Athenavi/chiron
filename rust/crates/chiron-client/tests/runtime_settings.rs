#![cfg(not(target_arch = "wasm32"))]

mod support;

use chiron_client::{
    ChironClient, ClientConfig, ClientError, HttpChironClient, RuntimeSettingView,
    RuntimeSettingsView, UpdateRuntimeSettingRequest,
};
use serde_json::{Value, json};
use support::{StubResponse, StubServer};

const TOKEN: &str = "chiron_runtime_settings_token_0123456789";

fn client_for(server: &StubServer) -> HttpChironClient {
    let config = ClientConfig::new(&server.base_url()).expect("valid stub URL");
    HttpChironClient::new(config).expect("client initializes")
}

fn envelope(data: Value) -> String {
    json!({"success": true, "data": data}).to_string()
}

fn error_body(code: &str) -> String {
    json!({"success": false, "code": code, "message": "redacted"}).to_string()
}

#[allow(clippy::too_many_arguments)]
fn setting(
    key: &str,
    effective: Value,
    stored: Value,
    default: Value,
    source: &str,
    requires_restart: bool,
    restart_pending: bool,
    revision: u64,
    updated_at: Option<i64>,
) -> Value {
    json!({
        "key": key,
        "effective": effective,
        "stored": stored,
        "default": default,
        "source": source,
        "requiresRestart": requires_restart,
        "restartPending": restart_pending,
        "revision": revision,
        "updatedAt": updated_at,
    })
}

fn ten_settings() -> Vec<Value> {
    let restarted_at = 1_700_000_000_123_i64;
    vec![
        setting(
            "local_bootstrap",
            json!(true),
            json!(true),
            json!(true),
            "default",
            false,
            false,
            0,
            None,
        ),
        setting(
            "max_body_bytes",
            json!(65536),
            json!(131072),
            json!(65536),
            "database",
            true,
            true,
            2,
            Some(restarted_at),
        ),
        setting(
            "media_upload_body_max_bytes",
            json!(33554432),
            json!(33554432),
            json!(33554432),
            "default",
            true,
            false,
            0,
            None,
        ),
        setting(
            "request_timeout_secs",
            json!(15),
            json!(15),
            json!(15),
            "default",
            true,
            false,
            0,
            None,
        ),
        setting(
            "turn_timeout_secs",
            json!(330),
            json!(330),
            json!(330),
            "default",
            false,
            false,
            0,
            None,
        ),
        setting(
            "sse_heartbeat_secs",
            json!(15),
            json!(15),
            json!(15),
            "default",
            false,
            false,
            0,
            None,
        ),
        setting(
            "cors_origins",
            json!(["https://app.example.test"]),
            json!(["https://app.example.test"]),
            json!([]),
            "config",
            true,
            false,
            0,
            None,
        ),
        setting(
            "login_rate_limit_max_attempts",
            json!(5),
            json!(5),
            json!(5),
            "default",
            false,
            false,
            0,
            None,
        ),
        setting(
            "login_rate_limit_window_secs",
            json!(300),
            json!(300),
            json!(300),
            "default",
            false,
            false,
            0,
            None,
        ),
        setting(
            "login_rate_limit_max_keys",
            json!(10000),
            json!(10000),
            json!(10000),
            "default",
            false,
            false,
            0,
            None,
        ),
    ]
}

fn expected_updated_setting() -> Value {
    setting(
        "turn_timeout_secs",
        json!(600),
        json!(600),
        json!(330),
        "database",
        false,
        false,
        1,
        Some(1_700_000_000_456),
    )
}

fn assert_http(error: ClientError, status: u16, code: &str) {
    match error {
        ClientError::HttpStatus {
            status: actual,
            code: actual_code,
            ..
        } => {
            assert_eq!(actual, status);
            assert_eq!(actual_code.as_deref(), Some(code));
        }
        other => panic!("expected HTTP {status} [{code}], got {other:?}"),
    }
}

#[tokio::test]
async fn runtime_settings_client_reads_updates_encodes_cas_and_maps_errors() {
    let initial = json!({"schemaVersion": 1, "settings": ten_settings()});
    let updated = expected_updated_setting();
    let server = StubServer::start(vec![
        StubResponse::json(
            200,
            envelope(json!({
                "token": TOKEN,
                "user": {
                    "id": "usr_owner", "email": "owner@example.com", "name": "Owner",
                    "role": "owner", "tenant_id": 1,
                    "password_set": true, "must_change_password": false
                }
            })),
        ),
        StubResponse::json(200, envelope(initial.clone())),
        StubResponse::json(200, envelope(updated.clone())),
        StubResponse::json(400, error_body("invalid_setting_value")),
        StubResponse::json(403, error_body("forbidden")),
        StubResponse::json(409, error_body("setting_conflict")),
        StubResponse::json(200, envelope(json!({"schemaVersion": 1, "settings": []}))),
        StubResponse::json(401, error_body("unauthorized")),
    ])
    .await;
    let client = client_for(&server);
    client
        .login("owner@example.com", "password")
        .await
        .expect("stub login");

    let listed = client
        .get_runtime_settings()
        .await
        .expect("list runtime settings");
    assert_eq!(
        listed,
        RuntimeSettingsView {
            schema_version: 1,
            settings: serde_json::from_value::<Vec<RuntimeSettingView>>(json!(ten_settings()))
                .expect("fixture settings"),
        }
    );
    assert_eq!(listed.settings.len(), 10);
    assert_eq!(listed.settings[1].key, "max_body_bytes");
    assert_eq!(listed.settings[1].effective, json!(65536));
    assert_eq!(listed.settings[1].stored, json!(131072));
    assert!(listed.settings[1].requires_restart);
    assert!(listed.settings[1].restart_pending);
    assert_eq!(listed.settings[1].revision, 2);
    assert_eq!(
        listed.settings[6].stored,
        json!(["https://app.example.test"])
    );

    let request = UpdateRuntimeSettingRequest::new(json!(600), 0);
    assert_eq!(
        serde_json::to_value(&request).expect("request JSON"),
        json!({"value": 600, "expectedRevision": 0})
    );
    let changed = client
        .update_runtime_setting("turn_timeout_secs", json!(600), 0)
        .await
        .expect("update runtime setting");
    assert_eq!(
        changed,
        serde_json::from_value::<RuntimeSettingView>(updated).expect("updated setting")
    );
    assert_eq!(changed.revision, 1);
    assert_eq!(changed.stored, json!(600));

    // Local validation rejects a blank key before any request is sent.
    let before = server.request_count();
    let error = client
        .update_runtime_setting("   ", json!(1), 0)
        .await
        .expect_err("blank key");
    assert!(matches!(error, ClientError::Config(_)), "{error}");
    assert_eq!(server.request_count(), before);

    assert_http(
        client
            .update_runtime_setting("bad/key", json!(1), 0)
            .await
            .expect_err("400"),
        400,
        "invalid_setting_value",
    );
    assert_http(
        client
            .update_runtime_setting("turn_timeout_secs", json!(700), 1)
            .await
            .expect_err("403"),
        403,
        "forbidden",
    );
    assert_http(
        client
            .update_runtime_setting("turn_timeout_secs", json!(700), 1)
            .await
            .expect_err("409"),
        409,
        "setting_conflict",
    );
    assert!(client.is_authenticated(), "400/403/409 keep the token");

    let error = client
        .get_runtime_settings()
        .await
        .expect_err("empty success payload");
    assert!(matches!(error, ClientError::InvalidResponse(_)), "{error}");
    assert!(
        client.is_authenticated(),
        "malformed success keeps the token"
    );

    let error = client.get_runtime_settings().await.expect_err("401");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert!(!client.is_authenticated(), "401 clears the token");
    let after_401 = server.request_count();
    let error = client.get_runtime_settings().await.expect_err("no token");
    assert!(matches!(error, ClientError::Unauthenticated(_)), "{error}");
    assert_eq!(
        server.request_count(),
        after_401,
        "a cleared token must fail locally without another request"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 8);
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].target, "/v1/admin/settings");
    assert_eq!(
        requests[1].header("authorization"),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(requests[2].method, "PUT");
    assert_eq!(requests[2].target, "/v1/admin/settings/turn_timeout_secs");
    assert_eq!(
        requests[2].body_text(),
        r#"{"value":600,"expectedRevision":0}"#
    );
    assert_eq!(requests[3].target, "/v1/admin/settings/bad%2Fkey");
    assert_eq!(
        requests[3].body_text(),
        r#"{"value":1,"expectedRevision":0}"#
    );
}
