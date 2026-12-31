//! Device-bridge integration tests: real loopback HTTP/WebSocket against a controllable fake
//! server that validates the wire contract with the real `chiron-server` types.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chiron_server::device_contract::{
    self as server, DeviceOp, arguments_sha256, validate_cua_call_result, validate_cua_list_result,
    validate_fs_list_result, validate_fs_read_result,
};
use serde_json::{Value, json};

use super::cua::FakeCuaExecutor;
use super::test_support::{
    FakeBridgeServer, FakeBridgeState, TEST_TOKEN, TEST_TOKEN_TWO, TicketMode, wait_until,
};
use super::{
    BridgePhase, CuaExecutor, DeviceBridgeConfig, DeviceBridgeHandle, DeviceBridgeTuning,
    RealCuaExecutor, TokenSource, WORKSPACE_ROOT_ID,
};

fn request_id(number: u32) -> String {
    format!("{number:032x}")
}

fn fast_tuning() -> DeviceBridgeTuning {
    DeviceBridgeTuning {
        token_poll: Duration::from_millis(25),
        base_backoff: Duration::from_millis(100),
        max_backoff: Duration::from_millis(400),
        jitter_percent: 0,
        ticket_timeout: Duration::from_secs(2),
        ws_connect_timeout: Duration::from_secs(2),
        ready_timeout: Duration::from_secs(2),
    }
}

struct TestBridge {
    server: FakeBridgeServer,
    /// Owns the temp directory; keeping it alive is what preserves `data_dir` and the
    /// workspace for the running bridge.
    #[allow(dead_code)]
    dir: tempfile::TempDir,
    token: Arc<Mutex<Option<String>>>,
    handle: DeviceBridgeHandle,
    data_dir: std::path::PathBuf,
}

impl TestBridge {
    fn start(cua: Arc<dyn CuaExecutor>, token: Option<&str>) -> Self {
        Self::start_with(cua, token, |_| {})
    }

    fn start_with<F: FnOnce(&FakeBridgeServer)>(
        cua: Arc<dyn CuaExecutor>,
        token: Option<&str>,
        configure: F,
    ) -> Self {
        Self::start_with_flags(cua, token, configure, true, true)
    }

    fn start_with_flags<F: FnOnce(&FakeBridgeServer)>(
        cua: Arc<dyn CuaExecutor>,
        token: Option<&str>,
        configure: F,
        allow_fs: bool,
        advertise_cua: bool,
    ) -> Self {
        let server = FakeBridgeServer::start();
        configure(&server);
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let shared = Arc::new(Mutex::new(token.map(str::to_owned)));
        let config = DeviceBridgeConfig {
            api_url: server.base_url.clone(),
            allow_insecure: true,
            data_dir: data_dir.clone(),
            workspace_root: None,
            config_path: None,
            cua_install_root: dir.path().to_path_buf(),
            cua,
            token_source: TokenSource::Memory(Arc::clone(&shared)),
            tuning: fast_tuning(),
            allow_fs,
            advertise_cua,
        };
        let handle = DeviceBridgeHandle::spawn(config).expect("spawn device bridge");
        Self {
            server,
            dir,
            token: shared,
            handle,
            data_dir,
        }
    }

    fn workspace(&self) -> std::path::PathBuf {
        self.data_dir.join("workspace")
    }

    fn set_token(&self, token: Option<&str>) {
        *self.token.lock().unwrap() = token.map(str::to_owned);
    }

    fn relogin(&self, token: &str) {
        *self.token.lock().unwrap() = Some(token.to_owned());
        self.server.state.set_token(Some(token));
    }

    fn phase(&self) -> BridgePhase {
        self.handle.status().phase
    }

    fn wait_for<F: FnMut() -> bool>(&self, timeout: Duration, condition: F, what: &str) {
        assert!(
            wait_until(timeout, condition, what),
            "timed out waiting for {what}; status = {:?}",
            self.handle.status()
        );
    }

    fn wait_online(&self) {
        self.wait_for(
            Duration::from_secs(5),
            || matches!(self.phase(), BridgePhase::Online { .. }),
            "bridge online",
        );
    }

    fn wait_phase(&self, expected: &BridgePhase) {
        let expected = expected.clone();
        self.wait_for(
            Duration::from_secs(5),
            || self.phase() == expected,
            "bridge phase",
        );
    }

    fn shutdown(mut self) {
        assert!(
            self.handle.shutdown(Duration::from_secs(3)),
            "bridge thread must join"
        );
        assert!(
            wait_until(
                Duration::from_secs(2),
                || self.server.state.active_connections() == 0,
                "fake server saw the websocket close",
            ),
            "websocket was not closed on shutdown"
        );
        assert_eq!(self.handle.status().phase, BridgePhase::Stopped);
    }
}

fn send_request(
    state: &FakeBridgeState,
    id: &str,
    op: DeviceOp,
    project_id: Option<&str>,
    root_id: Option<&str>,
    params: Value,
) {
    let frame = server::DeviceRequestFrame::new(
        id.to_owned(),
        op,
        5_000,
        project_id.map(str::to_owned),
        root_id.map(str::to_owned),
        params,
    );
    assert!(
        state.send_frame(serde_json::to_value(frame).expect("frame json")),
        "no active fake connection for {id}"
    );
}

fn send_raw(state: &FakeBridgeState, value: Value) -> bool {
    state.send_frame(value)
}

fn cua_call_params(tool: &str, arguments: &Value) -> Value {
    json!({
        "tool": tool,
        "arguments": arguments,
        "consent": {
            "required": true,
            "scope": "once",
            "tool": tool,
            "arguments_sha256": arguments_sha256(arguments),
        },
    })
}

fn response(state: &FakeBridgeState, id: &str) -> Result<Value, String> {
    let mut found: Option<Value> = None;
    assert!(
        wait_until(
            Duration::from_secs(5),
            || {
                let responses = state.responses_for(id);
                if responses.is_empty() {
                    false
                } else {
                    found = Some(responses[0].clone());
                    true
                }
            },
            "device response",
        ),
        "no response for {id}"
    );
    assert_eq!(
        state.responses_for(id).len(),
        1,
        "a request id must be answered exactly once"
    );
    let frame: server::DeviceResponseFrame =
        serde_json::from_value(found.expect("response value")).expect("response wire shape");
    match frame.validate().expect("server accepts the response frame") {
        server::DeviceReply::Result(result) => Ok(result),
        server::DeviceReply::Error(error) => Err(error.code),
    }
}

fn ok_response(state: &FakeBridgeState, id: &str) -> Value {
    response(state, id).unwrap_or_else(|code| panic!("request {id} failed with {code}"))
}

fn error_response_code(state: &FakeBridgeState, id: &str) -> String {
    response(state, id)
        .err()
        .unwrap_or_else(|| panic!("request {id} unexpectedly succeeded"))
}

#[test]
fn registers_answers_fs_and_cua_requests_and_never_bypasses_local_consent() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start(cua.clone(), Some(TEST_TOKEN));
    bridge.wait_online();
    let status = bridge.handle.status();
    assert_eq!(
        status.audience.as_deref(),
        Some(bridge.server.base_url.as_str())
    );
    let device_id = status.device_id.clone().expect("device id");
    assert_eq!(status.key_id.as_ref().map(String::len), Some(32));
    assert_eq!(status.root_id, Some(WORKSPACE_ROOT_ID));
    assert_eq!(
        status.root.as_deref(),
        Some(std::fs::canonicalize(bridge.workspace()).unwrap().as_path())
    );
    assert_eq!(
        status.capabilities,
        ["fs.list", "fs.read", "cua.list", "cua.call"]
    );
    assert_eq!(status.last_error, None);

    // Ticket request: exact v2 fields and a proof the fake server verified with the real
    // contract helpers before recording it.
    let requests = bridge.server.state.valid_ticket_requests();
    assert_eq!(requests.len(), 1);
    let ticket_request = &requests[0];
    assert_eq!(ticket_request.bridge_version, 2);
    assert_eq!(ticket_request.device_id, device_id);
    assert!(ticket_request.project_id.is_none());
    assert_eq!(ticket_request.proof.version, 2);
    assert_eq!(ticket_request.proof.device_id, device_id);
    assert_eq!(ticket_request.proof.audience, bridge.server.base_url);
    assert_eq!(ticket_request.proof.key_id.len(), 32);
    assert_eq!(ticket_request.proof.nonce.len(), 64);
    assert_eq!(bridge.server.state.invalid_ticket_requests(), 0);
    assert_eq!(bridge.server.state.tickets_issued(), 1);

    // WebSocket upgrade: query-free path, Bearer header only, exact subprotocol.
    let handshakes = bridge.server.state.handshakes();
    assert_eq!(handshakes.len(), 1);
    let handshake = &handshakes[0];
    assert_eq!(handshake.path, "/ws/device-fs");
    assert!(handshake.query.is_none(), "no ticket in the URL");
    assert!(handshake.authorization_present);
    assert!(
        handshake
            .subprotocols
            .iter()
            .any(|value| value == "chiron-device.v2")
    );
    let host = handshake.host.clone().expect("host header");
    assert!(bridge.server.base_url.ends_with(&host));

    // ready: real server type accepted it (deny_unknown_fields) and the local capabilities are
    // truthful (the injected fake reports CUA available).
    assert!(wait_until(
        Duration::from_secs(2),
        || bridge.server.state.readys().len() == 1,
        "ready frame"
    ));
    let ready = &bridge.server.state.readys()[0];
    assert_eq!(ready.v, 2);
    assert_eq!(ready.protocol, 2);
    assert_eq!(ready.device_id, device_id);
    assert!(ready.project_id.is_none());
    assert!(ready.client_version.starts_with('V'));
    assert_eq!(
        ready.capabilities,
        ["fs.list", "fs.read", "cua.list", "cua.call"]
    );
    assert_eq!(
        ready
            .cua
            .as_ref()
            .and_then(|cua| cua.get("version"))
            .and_then(Value::as_str),
        Some("0.73.7")
    );

    let workspace = bridge.workspace();
    std::fs::write(workspace.join("hello.txt"), b"hello world").expect("write file");
    std::fs::create_dir_all(workspace.join("sub")).expect("create subdir");
    std::fs::write(workspace.join("sub").join("nested.txt"), b"nested").expect("write nested");
    std::fs::write(workspace.join("empty.txt"), b"").expect("write empty");

    let id = request_id(1);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsList,
        Some("project-1"),
        Some("workspace"),
        json!({"path": ".", "limit": 50}),
    );
    let list = ok_response(&bridge.server.state, &id);
    assert_eq!(
        validate_fs_list_result(&list, ".", 50).expect("real server list validator"),
        list
    );
    let names: Vec<&str> = list["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert_eq!(names, ["empty.txt", "hello.txt", "sub"]);
    assert!(
        !list
            .to_string()
            .contains(&workspace.to_string_lossy().to_string())
    );

    let id = request_id(2);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsRead,
        Some("project-1"),
        Some("workspace"),
        json!({"path": "hello.txt", "max_bytes": 64}),
    );
    let read = ok_response(&bridge.server.state, &id);
    assert_eq!(
        validate_fs_read_result(&read, 64).expect("real server read validator"),
        read
    );
    let decoded = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        read["data"].as_str().expect("base64 data"),
    )
    .expect("decode");
    assert_eq!(decoded, b"hello world");

    // Containment errors never reveal local paths.
    let id = request_id(3);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsList,
        Some("project-1"),
        Some("some-other-root"),
        json!({"path": "."}),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "fs.outside_root"
    );

    let id = request_id(4);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsRead,
        Some("project-1"),
        Some("workspace"),
        json!({"path": "../outside.txt", "max_bytes": 64}),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "fs.invalid_path"
    );

    let id = request_id(5);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsRead,
        Some("project-1"),
        Some("workspace"),
        json!({"path": "hello.txt", "max_bytes": 3}),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "fs.too_large"
    );

    // cua.list passes the server's list validator.
    let id = request_id(6);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaList,
        None,
        None,
        json!({}),
    );
    let tools = ok_response(&bridge.server.state, &id);
    assert_eq!(
        validate_cua_list_result(&tools).expect("server cua list validator"),
        tools
    );
    assert_eq!(tools["tools"][0]["name"], "cua-driver_fake_tool");

    // cua.call: valid server approval + local fake consent -> executes once.
    let arguments = json!({"text": "hello", "count": 2});
    let expected_hash = arguments_sha256(&arguments);
    cua.allow_next_call();
    let id = request_id(7);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaCall,
        Some("project-1"),
        None,
        cua_call_params("cua-driver_fake_tool", &arguments),
    );
    let result = ok_response(&bridge.server.state, &id);
    assert_eq!(
        validate_cua_call_result(&result).expect("server cua call validator"),
        result
    );
    assert_eq!(result["capability"], "cua-driver_fake_tool");
    let calls = cua.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].arguments_sha256, expected_hash);
    assert_eq!(calls[0].tool, "cua-driver_fake_tool");
    assert_eq!(calls[0].audience, bridge.server.base_url);
    assert_eq!(calls[0].project_id.as_deref(), Some("project-1"));
    assert_eq!(calls[0].arguments, arguments);

    // Same valid server approval again, but the local consent was one-shot: still denied.
    let id = request_id(8);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaCall,
        Some("project-1"),
        None,
        cua_call_params("cua-driver_fake_tool", &arguments),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "cua.consent_denied"
    );
    assert_eq!(cua.calls().len(), 1, "a denied call must not execute");

    // A server approval bound to different arguments must be rejected before local consent.
    cua.allow_next_call();
    let wrong_hash = arguments_sha256(&json!({"text": "other"}));
    let id = request_id(9);
    send_raw(
        &bridge.server.state,
        serde_json::to_value(server::DeviceRequestFrame::new(
            id.clone(),
            DeviceOp::CuaCall,
            5_000,
            Some("project-1".to_owned()),
            None,
            json!({
                "tool": "cua-driver_fake_tool",
                "arguments": arguments,
                "consent": {
                    "required": true,
                    "scope": "once",
                    "tool": "cua-driver_fake_tool",
                    "arguments_sha256": wrong_hash,
                },
            }),
        ))
        .unwrap(),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "cua.consent_denied"
    );
    assert_eq!(
        cua.calls().len(),
        1,
        "hash mismatch must not reach local consent"
    );

    // Missing consent context is rejected too (even though local consent would allow it).
    cua.allow_next_call();
    let id = request_id(10);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaCall,
        Some("project-1"),
        None,
        json!({"tool": "cua-driver_fake_tool", "arguments": arguments}),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "cua.consent_denied"
    );
    assert_eq!(cua.calls().len(), 1);

    // Unsupported operations get a stable error instead of silent execution.
    let id = request_id(11);
    assert!(send_raw(
        &bridge.server.state,
        json!({
            "v": 2, "type": "request", "id": id, "op": "fs.stat",
            "deadline_ms": 5000, "root_id": "workspace", "params": {"path": "."}
        })
    ));
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "op.unsupported"
    );

    bridge.shutdown();
}

#[test]
fn cancel_drops_the_late_result_and_disconnect_never_replays_in_flight_work() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start(cua.clone(), Some(TEST_TOKEN));
    bridge.wait_online();

    // 1. In-flight call + server cancel: the local call is cancelled and no response is sent.
    cua.block_next_call();
    let arguments = json!({"text": "block me"});
    let first = request_id(21);
    send_request(
        &bridge.server.state,
        &first,
        DeviceOp::CuaCall,
        Some("project-1"),
        None,
        cua_call_params("cua-driver_fake_tool", &arguments),
    );
    assert!(wait_until(
        Duration::from_secs(2),
        || cua.calls().len() == 1,
        "in-flight fake call"
    ));
    assert!(
        bridge.server.state.send_frame(
            serde_json::to_value(server::DeviceCancelFrame::new(first.clone())).unwrap()
        )
    );
    assert!(wait_until(
        Duration::from_secs(2),
        || cua.cancelled_calls() == 1,
        "cancel reached the local call"
    ));
    assert!(wait_until(
        Duration::from_secs(2),
        || cua.calls().len() == 1,
        "nothing else was executed"
    ));
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        bridge.server.state.responses_for(&first).is_empty(),
        "a cancelled request must not receive a late response"
    );

    // 2. Another in-flight call, then the connection dies. It must not be answered or replayed
    //    on the automatically reconnected session.
    cua.block_next_call();
    let second = request_id(22);
    let second_arguments = json!({"text": "lose me"});
    send_request(
        &bridge.server.state,
        &second,
        DeviceOp::CuaCall,
        Some("project-1"),
        None,
        cua_call_params("cua-driver_fake_tool", &second_arguments),
    );
    assert!(wait_until(
        Duration::from_secs(2),
        || cua.calls().len() == 2,
        "second in-flight fake call"
    ));
    assert!(bridge.server.state.send_close(1011));
    bridge.wait_for(
        Duration::from_secs(5),
        || {
            matches!(bridge.phase(), BridgePhase::Online { .. })
                && bridge.server.state.connections() >= 2
        },
        "reconnect after the lost connection",
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        bridge.server.state.responses_for(&second).is_empty(),
        "a lost connection must not produce a response"
    );
    assert_eq!(cua.calls().len(), 2, "in-flight work must not be replayed");
    assert_eq!(
        bridge.server.state.ticket_attempts(),
        2,
        "each connection uses a fresh ticket"
    );
    assert_eq!(bridge.server.state.tickets_issued(), 2);
    assert_eq!(
        bridge.server.state.max_active_connections(),
        1,
        "only one device websocket may exist at a time"
    );
    bridge.shutdown();
}

#[test]
fn missing_token_never_touches_the_network_and_logout_closes_the_connection() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start(cua, None);
    bridge.wait_phase(&BridgePhase::NotSignedIn);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(bridge.server.state.ticket_attempts(), 0);
    assert_eq!(bridge.server.state.connections(), 0);
    assert_eq!(bridge.server.state.handshakes().len(), 0);
    assert_eq!(bridge.phase(), BridgePhase::NotSignedIn);

    // Signing in (same persistence slot the HTTP client writes) starts the bridge.
    bridge.set_token(Some(TEST_TOKEN));
    bridge.wait_online();
    assert!(bridge.server.state.ticket_attempts() >= 1);
    assert_eq!(bridge.server.state.connections(), 1);

    // Logout clears the token: the connection closes and no further tickets are requested.
    bridge.set_token(None);
    bridge.wait_phase(&BridgePhase::NotSignedIn);
    assert!(wait_until(
        Duration::from_secs(2),
        || bridge.server.state.active_connections() == 0,
        "server saw the client close"
    ));
    let attempts = bridge.server.state.ticket_attempts();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        bridge.server.state.ticket_attempts(),
        attempts,
        "no network activity while signed out"
    );
    bridge.shutdown();
}

#[test]
fn ticket_401_stops_retrying_until_a_new_session_token_arrives() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start_with(cua, Some(TEST_TOKEN), |server| {
        server.state.set_ticket_mode(TicketMode::Http {
            status: 401,
            code: "device_proof_invalid",
        });
    });
    bridge.wait_phase(&BridgePhase::Unauthorized);
    assert_eq!(bridge.server.state.ticket_attempts(), 1);
    assert_eq!(bridge.server.state.connections(), 0);
    let status = bridge.handle.status();
    assert_eq!(status.last_error, Some("device_ticket_unauthorized"));
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        bridge.server.state.ticket_attempts(),
        1,
        "401 must not be retried with the same session"
    );

    // Re-login gives a different token; the bridge gets one new attempt.
    bridge.server.state.set_ticket_mode(TicketMode::Accept);
    bridge.relogin(TEST_TOKEN_TWO);
    bridge.wait_online();
    assert!(bridge.server.state.ticket_attempts() >= 2);
    assert_eq!(bridge.server.state.connections(), 1);
    assert_eq!(bridge.server.state.max_active_connections(), 1);
    bridge.shutdown();
}

#[test]
fn device_revocation_and_token_revocation_close_codes_stop_reconnect_until_relogin() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start(cua, Some(TEST_TOKEN));
    bridge.wait_online();
    assert_eq!(bridge.server.state.ticket_attempts(), 1);

    // 4403: device revoked. Stop retrying with this token.
    assert!(bridge.server.state.send_close(4403));
    bridge.wait_phase(&BridgePhase::Revoked);
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(bridge.server.state.ticket_attempts(), 1);
    assert_eq!(bridge.server.state.connections(), 1);
    assert_eq!(bridge.handle.status().last_error, Some("device_revoked"));

    // Re-login is allowed to try again (the server will reject a truly revoked device again).
    bridge.relogin(TEST_TOKEN_TWO);
    bridge.wait_for(
        Duration::from_secs(5),
        || {
            matches!(bridge.phase(), BridgePhase::Online { .. })
                && bridge.server.state.connections() >= 2
        },
        "online after re-login",
    );
    assert_eq!(bridge.server.state.ticket_attempts(), 2);

    // 4401: bound session token revoked. Stop retrying with this token.
    assert!(bridge.server.state.send_close(4401));
    bridge.wait_phase(&BridgePhase::Unauthorized);
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(bridge.server.state.ticket_attempts(), 2);
    assert_eq!(bridge.server.state.connections(), 2);
    assert_eq!(
        bridge.handle.status().last_error,
        Some("device_session_token_revoked")
    );

    bridge.relogin(TEST_TOKEN);
    bridge.wait_for(
        Duration::from_secs(5),
        || {
            matches!(bridge.phase(), BridgePhase::Online { .. })
                && bridge.server.state.connections() >= 3
        },
        "online after the second re-login",
    );
    assert_eq!(bridge.server.state.ticket_attempts(), 3);
    assert_eq!(bridge.server.state.max_active_connections(), 1);
    bridge.shutdown();
}

#[test]
fn transient_ticket_failures_back_off_and_shutdown_cancels_the_wait() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start_with(cua, Some(TEST_TOKEN), |server| {
        server.state.set_ticket_mode(TicketMode::Http {
            status: 500,
            code: "internal_error",
        });
    });
    assert!(wait_until(
        Duration::from_secs(5),
        || bridge.server.state.ticket_attempts() >= 3,
        "three ticket attempts"
    ));
    let times = bridge.server.state.ticket_attempt_times();
    assert!(times.len() >= 3);
    let first_gap = times[1].saturating_duration_since(times[0]);
    let second_gap = times[2].saturating_duration_since(times[1]);
    assert!(
        first_gap >= Duration::from_millis(60),
        "first backoff was only {first_gap:?}"
    );
    assert!(
        second_gap >= Duration::from_millis(120),
        "second backoff was only {second_gap:?}"
    );
    assert_eq!(bridge.server.state.max_active_connections(), 0);
    bridge.wait_for(
        Duration::from_secs(3),
        || {
            matches!(
                bridge.phase(),
                BridgePhase::Retrying { attempt, .. } if attempt >= 3
            )
        },
        "retrying after at least three failed ticket attempts",
    );

    bridge.server.state.set_ticket_mode(TicketMode::Accept);
    bridge.wait_online();
    assert_eq!(bridge.server.state.connections(), 1);

    // Stop while waiting to reconnect: shutdown must interrupt the backoff sleep and no new
    // ticket may be requested afterwards.
    bridge.server.state.set_ticket_mode(TicketMode::Http {
        status: 500,
        code: "internal_error",
    });
    assert!(bridge.server.state.send_close(1011));
    let mut bridge = bridge;
    bridge.wait_for(
        Duration::from_secs(3),
        || matches!(bridge.phase(), BridgePhase::Retrying { .. }),
        "retrying after the server closed the connection",
    );
    let started = Instant::now();
    assert!(bridge.handle.shutdown(Duration::from_secs(2)));
    assert!(started.elapsed() < Duration::from_secs(2));
    let attempts = bridge.server.state.ticket_attempts();
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        bridge.server.state.ticket_attempts(),
        attempts,
        "no retries after shutdown"
    );
    assert_eq!(bridge.server.state.active_connections(), 0);
}

#[test]
fn real_cua_executor_without_a_driver_manifest_fails_closed_over_the_wire() {
    let cua = Arc::new(RealCuaExecutor::new(std::env::temp_dir()));
    assert!(!cua.available());
    let bridge = TestBridge::start(cua, Some(TEST_TOKEN));
    bridge.wait_online();
    let status = bridge.handle.status();
    assert_eq!(status.capabilities, ["fs.list", "fs.read"]);
    let ready = &bridge.server.state.readys()[0];
    assert_eq!(ready.capabilities, ["fs.list", "fs.read"]);
    assert!(
        ready.cua.is_none(),
        "unavailable CUA must not be advertised"
    );

    let id = request_id(31);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaList,
        None,
        None,
        json!({}),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "cua.unavailable"
    );

    let arguments = json!({"text": "hello"});
    let id = request_id(32);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaCall,
        None,
        None,
        cua_call_params("cua-driver_fake_tool", &arguments),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "cua.unavailable"
    );
    bridge.shutdown();
}

#[test]
fn a_long_running_local_cua_call_is_answered_with_cua_timeout_at_its_deadline() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start(cua.clone(), Some(TEST_TOKEN));
    bridge.wait_online();
    cua.block_next_call();
    let id = request_id(41);
    let frame = server::DeviceRequestFrame::new(
        id.clone(),
        DeviceOp::CuaCall,
        150,
        Some("project-1".to_owned()),
        None,
        cua_call_params("cua-driver_fake_tool", &json!({"text": "slow"})),
    );
    assert!(
        bridge
            .server
            .state
            .send_frame(serde_json::to_value(frame).unwrap())
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "cua.timeout"
    );
    assert!(wait_until(
        Duration::from_secs(2),
        || cua.cancelled_calls() == 1,
        "deadline cancelled the local call"
    ));
    bridge.shutdown();
}

#[cfg(windows)]
#[test]
fn the_bridge_reads_the_same_dpapi_token_slot_as_the_http_client() {
    use crate::token_store::DpapiTokenPersistence;
    use chiron_client::TokenPersistence as _;

    let server = FakeBridgeServer::start();
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let persistence = DpapiTokenPersistence::new(&data_dir, &server.base_url);
    persistence.save(TEST_TOKEN).expect("persist session token");

    let cua = Arc::new(FakeCuaExecutor::new());
    let config = DeviceBridgeConfig {
        api_url: server.base_url.clone(),
        allow_insecure: true,
        data_dir: data_dir.clone(),
        workspace_root: None,
        config_path: None,
        cua_install_root: dir.path().to_path_buf(),
        cua,
        token_source: TokenSource::Dpapi {
            data_dir: data_dir.clone(),
            api_url: server.base_url.clone(),
        },
        tuning: fast_tuning(),
        allow_fs: true,
        advertise_cua: true,
    };
    let mut handle = DeviceBridgeHandle::spawn(config).expect("spawn bridge");
    assert!(wait_until(
        Duration::from_secs(5),
        || matches!(handle.status().phase, BridgePhase::Online { .. }),
        "online using the DPAPI token slot"
    ));
    assert_eq!(
        handle.status().device_id.as_ref().map(String::len),
        Some(36)
    );

    // The bridge's device identity is persisted as a DPAPI user-scope secret, never raw PEM.
    let secrets = std::fs::read_dir(data_dir.join("secrets"))
        .expect("secrets dir")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("chiron-device-identity-")
        })
        .count();
    assert_eq!(secrets, 1, "one identity secret for this audience");
    let identity_dir = std::fs::read_dir(data_dir.join("secrets"))
        .expect("secrets dir")
        .filter_map(Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("chiron-device-identity-")
        })
        .expect("identity envelope");
    let envelope = std::fs::read_to_string(identity_dir.path()).expect("read envelope");
    assert!(envelope.contains("\"dpapi-user\""));
    assert!(!envelope.contains("PRIVATE KEY"));

    // Logout through the same DPAPI slot closes the bridge connection.
    persistence.clear().expect("clear session token");
    assert!(wait_until(
        Duration::from_secs(3),
        || handle.status().phase == BridgePhase::NotSignedIn,
        "bridge notices logout"
    ));
    assert!(wait_until(
        Duration::from_secs(2),
        || server.state.active_connections() == 0,
        "logout closed the websocket"
    ));
    assert!(handle.shutdown(Duration::from_secs(3)));
}

#[derive(Clone)]
struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = CaptureWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn logs_never_contain_the_session_token_a_ticket_or_private_key_material() {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let _ = tracing_subscriber::fmt()
        .with_writer(CaptureWriter(Arc::clone(&buffer)))
        .with_ansi(false)
        .with_max_level(tracing_subscriber::filter::LevelFilter::INFO)
        .try_init();

    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start(cua, Some(TEST_TOKEN));
    bridge.wait_online();
    let workspace = bridge.workspace();
    std::fs::write(workspace.join("log-check.txt"), b"safe").expect("write");
    let id = request_id(51);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsRead,
        None,
        Some("workspace"),
        json!({"path": "log-check.txt", "max_bytes": 64}),
    );
    let _ = ok_response(&bridge.server.state, &id);
    bridge.shutdown();
    std::thread::sleep(Duration::from_millis(50));

    let logs = String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned();
    assert!(
        logs.contains("device bridge online"),
        "log capture did not observe bridge logs: {logs}"
    );
    assert!(!logs.contains(TEST_TOKEN), "session token leaked into logs");
    if logs.contains("ticket-") {
        for line in logs.lines().filter(|line| line.contains("ticket-")) {
            eprintln!("captured log line with a ticket-like marker: {line}");
        }
    }
    assert!(!logs.contains("ticket-"), "a ticket value leaked into logs");
    assert!(
        !logs.contains("Bearer "),
        "authorization header leaked into logs"
    );
    assert!(!logs.contains("private_key_pkcs8"));
    assert!(!logs.contains("PRIVATE KEY"));
}

#[test]
fn fs_opt_in_requires_the_explicit_value_one() {
    use std::ffi::OsStr;

    assert!(super::fs_opt_in_from(Some(OsStr::new("1"))));
    assert!(super::fs_opt_in_from(Some(OsStr::new(" 1 "))));
    for value in ["0", "true", "yes", "", "01"] {
        assert!(
            !super::fs_opt_in_from(Some(OsStr::new(value))),
            "only the explicit value 1 opts in; rejected {value:?}"
        );
    }
    assert!(!super::fs_opt_in_from(None));
}

#[test]
fn default_configuration_does_not_connect_or_create_the_workspace() {
    let bridge = TestBridge::start_with_flags(
        Arc::new(FakeCuaExecutor::new()),
        Some(TEST_TOKEN),
        |_| {},
        false,
        false,
    );
    bridge.wait_for(
        Duration::from_secs(5),
        || {
            bridge.phase() == BridgePhase::Stopped
                && bridge.handle.status().last_error == Some("device_fs_not_opted_in")
        },
        "bridge disabled without the explicit opt-in",
    );
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(bridge.server.state.ticket_attempts(), 0);
    assert_eq!(bridge.server.state.connections(), 0);
    assert_eq!(bridge.server.state.handshakes().len(), 0);
    assert!(
        !bridge.workspace().exists(),
        "no workspace directory may be created without the opt-in"
    );
    assert!(bridge.handle.status().root_id.is_none());
    assert!(bridge.handle.status().root.is_none());
    bridge.shutdown();
}

#[test]
fn a_cua_only_connection_without_the_fs_opt_in_exposes_no_files() {
    let cua = Arc::new(FakeCuaExecutor::new());
    let bridge = TestBridge::start_with_flags(cua.clone(), Some(TEST_TOKEN), |_| {}, false, true);
    bridge.wait_online();
    let status = bridge.handle.status();
    assert_eq!(status.capabilities, ["cua.list", "cua.call"]);
    assert_eq!(
        status.root_id, None,
        "no root may be exposed without opt-in"
    );
    assert!(status.root.is_none());
    assert!(!bridge.workspace().exists());
    let ready = &bridge.server.state.readys()[0];
    assert_eq!(ready.capabilities, ["cua.list", "cua.call"]);
    assert!(
        ready.cua.is_some(),
        "only the explicitly injected fake executor may advertise CUA"
    );

    // Even if a server ignores the advertised capabilities, fs requests fail closed because no
    // root was authorized or even created.
    let id = request_id(61);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::FsList,
        None,
        Some("workspace"),
        json!({"path": "."}),
    );
    assert_eq!(
        error_response_code(&bridge.server.state, &id),
        "fs.outside_root"
    );

    let id = request_id(62);
    send_request(
        &bridge.server.state,
        &id,
        DeviceOp::CuaList,
        None,
        None,
        json!({}),
    );
    let tools = ok_response(&bridge.server.state, &id);
    assert_eq!(tools["tools"][0]["name"], "cua-driver_fake_tool");
    bridge.shutdown();
}

#[test]
#[allow(clippy::field_reassign_with_default)]
fn local_mode_configuration_never_constructs_a_remote_bridge() {
    use crate::config::{ConfigPaths, ConnectionMode, DesktopSettings};

    let dir = tempfile::tempdir().expect("tempdir");
    let paths = ConfigPaths::from_config_path(dir.path().join("config.json")).expect("paths");
    let settings = DesktopSettings::default();
    assert_eq!(settings.connection.mode, ConnectionMode::Local);
    let cua: Arc<dyn CuaExecutor> = Arc::new(FakeCuaExecutor::new());
    assert!(
        DeviceBridgeConfig::for_remote(&settings, &paths.config_path, &paths.data_dir, cua)
            .is_none(),
        "local mode must not produce a device bridge configuration"
    );

    let mut remote = DesktopSettings::default();
    remote.connection.mode = ConnectionMode::Remote;
    remote.connection.api_url = Some("https://team.example.test".to_owned());
    let cua: Arc<dyn CuaExecutor> = Arc::new(FakeCuaExecutor::new());
    let config = DeviceBridgeConfig::for_remote(&remote, &paths.config_path, &paths.data_dir, cua)
        .expect("remote mode bridge config");
    assert!(config.config_path.is_some());
    assert!(matches!(config.token_source, TokenSource::Dpapi { .. }));
    assert!(
        !config.advertise_cua,
        "production configuration must never advertise CUA in this build"
    );
}

#[cfg(windows)]
#[path = "real_server_tests.rs"]
mod real_server;
