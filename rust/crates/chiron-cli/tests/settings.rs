//! `settings` 的二进制端到端测试：真实本地网关（`127.0.0.1:0`）+ 真实 HTTP。
//! 不访问外网；认证只通过 `--token-file`（或 `-` 从 stdin 读取）提供。

use std::time::Duration;

use chiron_cli::{AgentMode, CliError, ServerOptions, bind};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::oneshot;

const BIN: &str = env!("CARGO_BIN_EXE_chiron-cli");
const WAIT: Duration = Duration::from_secs(10);

struct TestGateway {
    base: String,
    token: String,
    token_file: std::path::PathBuf,
    dir: tempfile::TempDir,
    shutdown: oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), CliError>>,
}

impl TestGateway {
    async fn start() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let options = ServerOptions {
            data_dir: dir.path().to_path_buf(),
            config: None,
            workspace: None,
            web_dir: None,
            bind: "127.0.0.1:0".parse().expect("loopback bind"),
            allow_non_loopback: false,
            agent: AgentMode::Disabled("test fixture: agent intentionally disabled".to_owned()),
        };
        let gateway = bind(&options).await.expect("bind gateway");
        let addr = gateway.local_addr();
        let (shutdown, rx) = oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            gateway
                .serve(async move {
                    let _ = rx.await;
                })
                .await
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("HTTP client");
        let token = bootstrap_token(&client, &base).await;
        let token_file = dir.path().join("token.txt");
        std::fs::write(&token_file, format!("{token}\n")).expect("write token file");
        Self {
            base,
            token,
            token_file,
            dir,
            shutdown,
            server,
        }
    }

    fn token_arg(&self) -> &str {
        self.token_file.to_str().expect("UTF-8 token path")
    }

    async fn stop(self) {
        self.shutdown
            .send(())
            .expect("shutdown receiver must be alive");
        tokio::time::timeout(WAIT, self.server)
            .await
            .expect("server must stop promptly")
            .expect("server task must not panic")
            .expect("server must stop cleanly");
    }
}

async fn bootstrap_token(client: &reqwest::Client, base: &str) -> String {
    let response = client
        .post(format!("{base}/v1/auth/session"))
        .send()
        .await
        .expect("bootstrap request");
    assert_eq!(
        response.status(),
        200,
        "loopback local-owner bootstrap must succeed"
    );
    let body: Value = response.json().await.expect("bootstrap JSON");
    body["data"]["token"]
        .as_str()
        .expect("bootstrap token string")
        .to_owned()
}

async fn admin_settings(client: &reqwest::Client, base: &str, token: &str) -> Value {
    let response = client
        .get(format!("{base}/v1/admin/settings"))
        .bearer_auth(token)
        .send()
        .await
        .expect("admin GET settings");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("settings JSON");
    assert_eq!(body["success"], json!(true));
    body["data"].clone()
}

fn setting<'a>(data: &'a Value, key: &str) -> &'a Value {
    data["settings"]
        .as_array()
        .expect("settings array")
        .iter()
        .find(|item| item["key"] == key)
        .unwrap_or_else(|| panic!("setting {key} must be present"))
}

async fn run_cli(args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(BIN)
        .args(args)
        .output()
        .await
        .expect("run chiron-cli")
}

async fn run_cli_with_stdin(args: &[&str], input: &str) -> std::process::Output {
    use std::process::Stdio;

    let mut child = tokio::process::Command::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn chiron-cli");
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin
        .write_all(input.as_bytes())
        .await
        .expect("write token to stdin");
    drop(stdin);
    child.wait_with_output().await.expect("wait for chiron-cli")
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_list_get_and_set_round_trip_against_a_real_gateway() {
    let gateway = TestGateway::start().await;
    let base = gateway.base.as_str();
    let token_file = gateway.token_arg();
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("HTTP client");

    // list: 10 个键都来自真实网关，token 不出现在任何输出里。
    let list = run_cli(&[
        "settings",
        "list",
        "--url",
        base,
        "--token-file",
        token_file,
    ])
    .await;
    let out = stdout(&list);
    let err = stderr(&list);
    assert!(list.status.success(), "stdout: {out}\nstderr: {err}");
    assert!(err.is_empty(), "stderr: {err}");
    assert!(out.contains("schemaVersion: 1"), "{out}");
    assert!(out.contains("settings: 11"), "{out}");
    for key in [
        "local_bootstrap",
        "max_body_bytes",
        "media_upload_body_max_bytes",
        "request_timeout_secs",
        "turn_timeout_secs",
        "sse_heartbeat_secs",
        "cors_origins",
        "login_rate_limit_max_attempts",
        "login_rate_limit_window_secs",
        "login_rate_limit_max_keys",
        "context_policy",
    ] {
        assert!(
            out.contains(&format!("key: {key}\n")),
            "missing {key}: {out}"
        );
    }
    assert!(!out.contains(&gateway.token), "token must never be printed");

    // get: 默认值/来源/重启语义来自网关视图。
    let get = run_cli(&[
        "settings",
        "get",
        "max_body_bytes",
        "--url",
        base,
        "--token-file",
        token_file,
    ])
    .await;
    let out = stdout(&get);
    let err = stderr(&get);
    assert!(get.status.success(), "stdout: {out}\nstderr: {err}");
    assert!(err.is_empty(), "stderr: {err}");
    for needle in [
        "key: max_body_bytes",
        "effective: 65536",
        "stored: 65536",
        "default: 65536",
        "source: default",
        "requiresRestart: true",
        "restartPending: false",
        "revision: 0",
        "updatedAt: null",
    ] {
        assert!(out.contains(needle), "missing {needle:?}: {out}");
    }
    assert!(!out.contains(&gateway.token));

    // set 热更新键：effective 立即变化，revision 递增。
    let set = run_cli(&[
        "settings",
        "set",
        "turn_timeout_secs",
        "--value",
        "600",
        "--expected-revision",
        "0",
        "--url",
        base,
        "--token-file",
        token_file,
    ])
    .await;
    let out = stdout(&set);
    let err = stderr(&set);
    assert!(set.status.success(), "stdout: {out}\nstderr: {err}");
    assert!(err.is_empty(), "stderr: {err}");
    for needle in [
        "key: turn_timeout_secs",
        "effective: 600",
        "stored: 600",
        "default: 300",
        "source: database",
        "requiresRestart: false",
        "restartPending: false",
        "revision: 1",
    ] {
        assert!(out.contains(needle), "missing {needle:?}: {out}");
    }
    assert!(!out.contains(&gateway.token));

    // 独立读取网关，确认写操作真实发生而不是 CLI 伪造成功。
    let data = admin_settings(&client, base, &gateway.token).await;
    let turn = setting(&data, "turn_timeout_secs");
    assert_eq!(turn["effective"], json!(600));
    assert_eq!(turn["stored"], json!(600));
    assert_eq!(turn["source"], json!("database"));
    assert_eq!(turn["revision"], json!(1));
    assert_eq!(turn["restartPending"], json!(false));

    // set 重启键：effective 仍是旧值，stored 是新值，restartPending 为 true。
    let set = run_cli(&[
        "settings",
        "set",
        "max_body_bytes",
        "--value",
        "131072",
        "--expected-revision",
        "0",
        "--url",
        base,
        "--token-file",
        token_file,
    ])
    .await;
    let out = stdout(&set);
    let err = stderr(&set);
    assert!(set.status.success(), "stdout: {out}\nstderr: {err}");
    assert!(err.is_empty(), "stderr: {err}");
    for needle in [
        "key: max_body_bytes",
        "effective: 65536",
        "stored: 131072",
        "default: 65536",
        "source: database",
        "requiresRestart: true",
        "restartPending: true",
        "revision: 1",
    ] {
        assert!(out.contains(needle), "missing {needle:?}: {out}");
    }
    let data = admin_settings(&client, base, &gateway.token).await;
    let body = setting(&data, "max_body_bytes");
    assert_eq!(body["effective"], json!(65536));
    assert_eq!(body["stored"], json!(131072));
    assert_eq!(body["restartPending"], json!(true));

    // 过期 revision：网关 409，CLI 以 1 退出且不修改 stored。
    let conflict = run_cli(&[
        "settings",
        "set",
        "max_body_bytes",
        "--value",
        "262144",
        "--expected-revision",
        "0",
        "--url",
        base,
        "--token-file",
        token_file,
    ])
    .await;
    let out = stdout(&conflict);
    let err = stderr(&conflict);
    assert_eq!(conflict.status.code(), Some(1), "stderr: {err}");
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("chiron-cli: error:"), "{err}");
    assert!(err.contains("HTTP 409"), "{err}");
    assert!(err.contains("revision conflict"), "{err}");
    assert!(!err.contains(&gateway.token), "{err}");
    let data = admin_settings(&client, base, &gateway.token).await;
    assert_eq!(
        setting(&data, "max_body_bytes")["stored"],
        json!(131072),
        "a rejected CAS update must not change the stored value"
    );
    assert_eq!(
        setting(&data, "max_body_bytes")["revision"],
        json!(1),
        "a rejected CAS update must not bump the revision"
    );

    gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_auth_errors_are_clear_and_never_echo_token_material() {
    let gateway = TestGateway::start().await;
    let base = gateway.base.as_str();

    let missing = gateway.dir.path().join("missing-token");
    let output = run_cli(&[
        "settings",
        "list",
        "--url",
        base,
        "--token-file",
        missing.to_str().expect("UTF-8 missing path"),
    ])
    .await;
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "stderr: {err}");
    assert!(stdout(&output).is_empty());
    assert!(err.contains("failed to read token file"), "{err}");
    assert!(!err.contains(&gateway.token), "{err}");

    let wrong = "chiron_wrong_token_that_must_not_be_echoed";
    let wrong_file = gateway.dir.path().join("wrong-token");
    std::fs::write(&wrong_file, format!("{wrong}\n")).expect("write wrong token");
    let output = run_cli(&[
        "settings",
        "list",
        "--url",
        base,
        "--token-file",
        wrong_file.to_str().expect("UTF-8 wrong path"),
    ])
    .await;
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "stderr: {err}");
    assert!(stdout(&output).is_empty());
    assert!(err.contains("HTTP 401"), "{err}");
    assert!(err.contains("rejected the bearer token"), "{err}");
    assert!(
        !err.contains(wrong),
        "the supplied token must not be echoed: {err}"
    );
    assert!(!err.contains("panicked"), "{err}");

    let empty_file = gateway.dir.path().join("empty-token");
    std::fs::write(&empty_file, "\n").expect("write empty token");
    let output = run_cli(&[
        "settings",
        "list",
        "--url",
        base,
        "--token-file",
        empty_file.to_str().expect("UTF-8 empty path"),
    ])
    .await;
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "stderr: {err}");
    assert!(stdout(&output).is_empty());
    assert!(err.contains("does not contain a bearer token"), "{err}");

    let multiline_file = gateway.dir.path().join("multiline-token");
    std::fs::write(&multiline_file, format!("{wrong}\n{}\n", gateway.token))
        .expect("write multi-line token");
    let output = run_cli(&[
        "settings",
        "list",
        "--url",
        base,
        "--token-file",
        multiline_file.to_str().expect("UTF-8 multiline path"),
    ])
    .await;
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "stderr: {err}");
    assert!(stdout(&output).is_empty());
    assert!(err.contains("without whitespace"), "{err}");
    assert!(
        !err.contains(wrong),
        "token material must not be echoed: {err}"
    );
    assert!(
        !err.contains(&gateway.token),
        "token material must not be echoed: {err}"
    );

    // `-` 从 stdin 读取；可带一个 Bearer 前缀和换行。
    let input = format!("Bearer {}\n", gateway.token);
    let output = run_cli_with_stdin(
        &["settings", "list", "--url", base, "--token-file", "-"],
        &input,
    )
    .await;
    let out = stdout(&output);
    let err = stderr(&output);
    assert!(output.status.success(), "stdout: {out}\nstderr: {err}");
    assert!(err.is_empty(), "stderr: {err}");
    assert!(out.contains("schemaVersion: 1"), "{out}");
    assert!(
        !out.contains(&gateway.token),
        "stdin token must not be echoed"
    );
    assert!(
        !err.contains(&gateway.token),
        "stdin token must not be echoed"
    );

    gateway.stop().await;
}

#[tokio::test]
async fn settings_usage_errors_exit_two_without_contacting_the_gateway() {
    let dir = tempfile::tempdir().expect("tempdir");
    let token_file = dir.path().join("token");
    std::fs::write(&token_file, "chiron_unused\n").expect("write token file");
    let token_arg = token_file.to_str().expect("UTF-8 token path");
    let unreachable = "http://127.0.0.1:0";

    let cases = [
        (
            vec![
                "settings",
                "get",
                "nope",
                "--url",
                unreachable,
                "--token-file",
                token_arg,
            ],
            "unknown setting key 'nope'",
        ),
        (
            vec![
                "settings",
                "set",
                "max_body_bytes",
                "--value",
                "1023",
                "--expected-revision",
                "0",
                "--url",
                unreachable,
                "--token-file",
                token_arg,
            ],
            "invalid value for '--value'",
        ),
        (
            vec![
                "settings",
                "set",
                "max_body_bytes",
                "--value",
                "131072",
                "--url",
                unreachable,
                "--token-file",
                token_arg,
            ],
            "missing required option '--expected-revision <N>'",
        ),
    ];
    for (args, needle) in cases {
        let output = run_cli(&args).await;
        let out = stdout(&output);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(2), "stderr: {err}");
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("chiron-cli: error:"), "{err}");
        assert!(err.contains(needle), "args {args:?}: {err}");
        assert!(!err.contains("settings request failed"), "{err}");
    }
}
