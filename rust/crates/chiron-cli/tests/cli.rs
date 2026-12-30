//! 二进制端到端测试：`--help`/`--version`、非法参数的退出码与 stderr、`migrate` 幂等性、
//! running 回合只在 `serve` 启动（`bind`）时恢复，以及 `health` 对真实网关/不可达目标的退出码。

use std::time::Duration;

use chiron_cli::{AgentMode, ServerOptions, bind};
use chiron_gateway::config::{LOCAL_OWNER_EMAIL, TURN_RECOVERY_REASON};
use chiron_store::{NewMessage, NewSession, NewTurn, SessionScope, SqliteStore, TurnStatus};
use tokio::sync::oneshot;

const BIN: &str = env!("CARGO_BIN_EXE_chiron-cli");
const WAIT: Duration = Duration::from_secs(10);

async fn run_cli(args: &[&str]) -> std::process::Output {
    tokio::process::Command::new(BIN)
        .args(args)
        .output()
        .await
        .expect("run chiron-cli binary")
}

fn disabled_agent() -> AgentMode {
    AgentMode::Disabled("test fixture: agent intentionally disabled".to_owned())
}

fn options(data_dir: std::path::PathBuf) -> ServerOptions {
    ServerOptions {
        data_dir,
        config: None,
        workspace: None,
        web_dir: None,
        bind: "127.0.0.1:0".parse().expect("valid loopback address"),
        allow_non_loopback: false,
        agent: disabled_agent(),
    }
}

#[tokio::test]
async fn help_and_version_exit_zero() {
    let help = run_cli(&["--help"]).await;
    assert!(
        help.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    assert!(help.stderr.is_empty(), "help must not write to stderr");
    let stdout = String::from_utf8(help.stdout).expect("UTF-8 help output");
    for needle in [
        "Usage:",
        "chiron-cli serve --data-dir <DIR>",
        "--workspace",
        "--web-dir",
        "write_file",
        "chiron-cli migrate --data-dir <DIR>",
        "chiron-cli health [--url <URL>]",
        "--allow-non-loopback",
        "CHIRON_OPENAI_API_KEY",
        "CHIRON_OPENAI_MODEL",
        "CHIRON_OPENAI_BASE_URL",
        "127.0.0.1:8080",
        "Exit codes:",
    ] {
        assert!(
            stdout.contains(needle),
            "help must mention {needle:?}:\n{stdout}"
        );
    }

    let invocations: [&[&str]; 3] = [&["-h"], &["help"], &["help", "serve"]];
    for args in invocations {
        let output = run_cli(args).await;
        assert!(output.status.success(), "args: {args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            stdout,
            "args: {args:?}"
        );
    }

    let version = run_cli(&["--version"]).await;
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        format!("chiron-cli {}\n", env!("CARGO_PKG_VERSION"))
    );
    let short = run_cli(&["-V"]).await;
    assert!(short.status.success());
    assert_eq!(short.stdout, version.stdout);
}

#[tokio::test]
async fn invalid_invocations_exit_with_code_two_and_never_touch_the_data_dir() {
    let dir = tempfile::tempdir().expect("tempdir");
    let never_created = dir.path().join("never-created");
    let data_arg = never_created.to_str().expect("UTF-8 temp path");
    let missing_web = dir.path().join("missing-web");
    let missing_web_arg = missing_web.to_str().expect("UTF-8 temp path");
    let empty_web = dir.path().join("empty-web");
    std::fs::create_dir(&empty_web).expect("empty web directory");
    let empty_web_arg = empty_web.to_str().expect("UTF-8 temp path");

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec![], "missing command"),
        (vec!["frobnicate"], "unknown command 'frobnicate'"),
        (vec!["serve"], "missing required option '--data-dir <DIR>'"),
        (
            vec!["serve", "--data-dir"],
            "option '--data-dir' requires a value",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--bind"],
            "option '--bind' requires a value",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--bind", "127.0.0.1:99999"],
            "invalid value '127.0.0.1:99999' for '--bind'",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--bind", "127.0.0.1:http"],
            "invalid value '127.0.0.1:http' for '--bind'",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--bind", "0.0.0.0:8080"],
            "refusing to bind non-loopback address 0.0.0.0:8080",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--bind", "[::]:8080"],
            "refusing to bind non-loopback address [::]:8080",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--bogus"],
            "unknown option '--bogus'",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--data-dir", data_arg],
            "option '--data-dir' specified more than once",
        ),
        (
            vec![
                "serve",
                "--data-dir",
                data_arg,
                "--web-dir",
                missing_web_arg,
            ],
            "invalid web directory",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--web-dir", empty_web_arg],
            "index.html",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--web-dir"],
            "option '--web-dir' requires a value",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--workspace"],
            "option '--workspace' requires a value",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--workspace="],
            "non-empty value",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "--web-dir="],
            "non-empty value",
        ),
        (
            vec!["serve", "--data-dir", data_arg, "extra"],
            "unexpected argument 'extra'",
        ),
        (
            vec!["migrate"],
            "missing required option '--data-dir <DIR>'",
        ),
        (
            vec![
                "migrate",
                "--data-dir",
                data_arg,
                "--bind",
                "127.0.0.1:8080",
            ],
            "unknown option '--bind'",
        ),
        (
            vec!["health", "--url", "ftp://127.0.0.1:8080"],
            "invalid value for '--url'",
        ),
        (vec!["health", "--bogus"], "unknown option '--bogus'"),
        (vec!["health", "--url"], "option '--url' requires a value"),
    ];

    for (args, needle) in cases {
        let output = run_cli(&args).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "args {args:?} must exit with usage code 2; stderr: {stderr}"
        );
        assert!(!output.status.success());
        assert!(
            output.stdout.is_empty(),
            "usage errors must not write to stdout; args {args:?}"
        );
        assert!(
            stderr.contains("chiron-cli: error:"),
            "args {args:?} stderr: {stderr}"
        );
        assert!(
            stderr.contains(needle),
            "args {args:?} stderr must contain {needle:?}: {stderr}"
        );
        assert!(
            stderr.contains("Try 'chiron-cli --help' for usage."),
            "args {args:?} stderr: {stderr}"
        );
        assert!(
            !stderr.contains("panicked"),
            "args {args:?} must not panic: {stderr}"
        );
    }

    assert!(
        !never_created.exists(),
        "failed invocations must not create the data directory: {}",
        never_created.display()
    );
}

#[tokio::test]
async fn invalid_workspace_exits_two_before_binding_or_creating_the_database() {
    let dir = tempfile::tempdir().expect("tempdir");
    let never_created = dir.path().join("never-created");
    let data_arg = never_created.to_str().expect("UTF-8 temp path");
    let missing = dir.path().join("missing-workspace");
    let file = dir.path().join("workspace-file");
    std::fs::write(&file, b"not a workspace").expect("write blocking file");
    let root = std::env::temp_dir()
        .ancestors()
        .last()
        .expect("temp dir has a filesystem root")
        .to_path_buf();

    // 占住一个回环端口：如果 CLI 先绑定端口再校验工作区，就会得到退出码 1 的绑定错误；
    // 这里必须始终是退出码 2 的工作区用法错误，且数据目录/数据库没有被创建。
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("occupy loopback port");
    let bind_arg = occupied
        .local_addr()
        .expect("occupied listener address")
        .to_string();

    let cases = [
        (missing.clone(), "workspace directory does not exist"),
        (file.clone(), "not a directory"),
        (root, "filesystem root"),
    ];
    for (workspace, needle) in cases {
        let workspace_arg = workspace.to_str().expect("UTF-8 workspace path");
        let output = run_cli(&[
            "serve",
            "--data-dir",
            data_arg,
            "--workspace",
            workspace_arg,
            "--bind",
            &bind_arg,
        ])
        .await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "invalid workspace must be a usage error; stderr: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{stderr}");
        assert!(stderr.contains("chiron-cli: error:"), "{stderr}");
        assert!(stderr.contains("--workspace"), "{stderr}");
        assert!(stderr.contains(needle), "expected {needle:?}: {stderr}");
        assert!(!stderr.contains("failed to bind"), "{stderr}");
        assert!(
            stderr.contains("Try 'chiron-cli --help' for usage."),
            "{stderr}"
        );
        assert!(
            !never_created.exists(),
            "invalid workspace must not create the data dir or database"
        );
    }

    // `--workspace=...` 走同一校验路径；内联值与空格形式都不能绕过。
    let inline = format!("--workspace={}", missing.display());
    let output = run_cli(&[
        "serve",
        "--data-dir",
        data_arg,
        &inline,
        "--bind",
        &bind_arg,
    ])
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("workspace directory does not exist"),
        "{stderr}"
    );
    assert!(!never_created.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn migrate_is_idempotent_and_running_turn_recovery_happens_only_on_bind() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    let data_arg = data_dir.to_str().expect("UTF-8 temp path");
    let db_path = data_dir.join("chiron.db");
    let scope = SessionScope::new("usr_cli_bin_test", 1);

    // 先通过 store API 造一个遗留的 running 回合（模拟上一个进程被中断）。
    let (session_id, turn_id) = {
        let store = SqliteStore::open(&db_path).expect("seed store");
        let session = store
            .create_session(NewSession::new(scope.clone(), "interrupted"))
            .expect("seed session");
        store
            .append_message_for(&scope, &session.id, NewMessage::new("user", "hi"))
            .expect("seed message");
        let turn = store
            .create_turn_for(&scope, &session.id, NewTurn::new().with_id("turn_cli_bin"))
            .expect("seed running turn");
        assert_eq!(turn.status, TurnStatus::Running);
        (session.id, turn.id)
    };

    // migrate 两次：输出一致、成功退出、不写 stderr。
    let first = run_cli(&["migrate", "--data-dir", data_arg]).await;
    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(
        first.stderr.is_empty(),
        "migrate must be quiet on success: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_stdout = String::from_utf8(first.stdout).expect("UTF-8 migrate output");
    assert!(first_stdout.contains("database: "), "{first_stdout}");
    assert!(
        first_stdout.contains(&db_path.display().to_string()),
        "{first_stdout}"
    );
    assert!(
        first_stdout.contains(&format!("schema version: {}", chiron_store::SCHEMA_VERSION)),
        "{first_stdout}"
    );

    let second = run_cli(&["migrate", "--data-dir", data_arg]).await;
    assert!(second.status.success());
    assert_eq!(
        second.stdout.as_slice(),
        first_stdout.as_bytes(),
        "migrate must be idempotent"
    );

    // migrate 之后：running 回合保持原样，没有创建 owner，也没有写恢复原因。
    {
        let store = SqliteStore::open(&db_path).expect("reopen after migrate");
        let turns = store.list_turns_for(&scope, &session_id).expect("turns");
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

    // serve 的装配入口（bind → AppState::with_sqlite_store）才恢复：running → failed + 固定原因。
    let gateway = bind(&options(data_dir.clone()))
        .await
        .expect("bind gateway");
    drop(gateway);

    let store = SqliteStore::open(&db_path).expect("reopen after bind");
    let turns = store.list_turns_for(&scope, &session_id).expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Failed);
    assert_eq!(turns[0].error.as_deref(), Some(TURN_RECOVERY_REASON));
    let messages = store
        .list_messages_for(&scope, &session_id)
        .expect("messages");
    assert_eq!(messages.len(), 1, "recovery must not delete messages");
    assert_eq!(
        store
            .find_user_by_email(LOCAL_OWNER_EMAIL)
            .expect("find owner"),
        None,
        "bind alone must not create the local owner"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_command_probes_a_real_gateway_and_reports_http_failures() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gateway = bind(&options(dir.path().to_path_buf()))
        .await
        .expect("bind gateway");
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

    let ok = run_cli(&["health", "--url", &base]).await;
    let stdout = String::from_utf8_lossy(&ok.stdout);
    let stderr = String::from_utf8_lossy(&ok.stderr);
    assert!(ok.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert!(stdout.contains("health check passed"), "{stdout}");
    assert!(stdout.contains(&format!("{base}/healthz")), "{stdout}");

    // 带不存在前缀 → 网关返回 404 → CLI 以 1 退出并在 stderr 说明。
    let not_found = run_cli(&["health", "--url", &format!("{base}/missing")]).await;
    let stdout = String::from_utf8_lossy(&not_found.stdout);
    let stderr = String::from_utf8_lossy(&not_found.stderr);
    assert_eq!(not_found.status.code(), Some(1), "stderr: {stderr}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("chiron-cli: error:"), "{stderr}");
    assert!(stderr.contains("health check failed"), "{stderr}");
    assert!(stderr.contains("HTTP 404"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");

    shutdown.send(()).expect("shutdown receiver must be alive");
    tokio::time::timeout(WAIT, server)
        .await
        .expect("server must stop promptly")
        .expect("server task must not panic")
        .expect("server must stop cleanly");
}

#[tokio::test]
async fn health_command_reports_an_unreachable_gateway() {
    // 端口 0 不可连接：用默认 5s 请求超时/连接拒绝快速得到非 0 退出码。
    let output = run_cli(&["health", "--url", "http://127.0.0.1:0"]).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(stdout.is_empty(), "{stdout}");
    assert!(stderr.contains("chiron-cli: error:"), "{stderr}");
    assert!(stderr.contains("health check failed"), "{stderr}");
    assert!(
        stderr.contains("GET http://127.0.0.1:0/healthz"),
        "{stderr}"
    );
    assert!(!stderr.contains("panicked"), "{stderr}");
}
