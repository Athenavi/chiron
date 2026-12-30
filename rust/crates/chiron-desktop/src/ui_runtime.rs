//! 驱动 GPUI 主线程上异步客户端调用的专用 Tokio 运行时。
//!
//! GPUI 的 `cx.spawn` 将 future 交给 UI 前景执行器，在平台事件循环所在线程上轮询，
//! 而不是由 Tokio 执行。`HttpChironClient` 使用的 reqwest 与 SSE 依赖 Tokio 的 I/O
//! 和定时器驱动，因此轮询这些 future 的线程必须处于 Tokio runtime context 中。
//!
//! [`UiRuntime`] 创建独立的多线程 runtime，并在其 context 内运行整个 GPUI 事件循环：
//! 网络任务由工作线程驱动，UI 线程在等待时继续处理平台消息，不会被客户端请求阻塞。

use std::io;

use tokio::runtime::{Builder, Runtime};

const UI_WORKER_THREADS: usize = 2;
const UI_WORKER_THREAD_NAME: &str = "chiron-ui-net";

/// 为 GPUI 前景执行器提供 Tokio 上下文的专用运行时。
pub(crate) struct UiRuntime {
    inner: Runtime,
}

impl UiRuntime {
    /// 创建 runtime 与工作线程；此时不执行任何客户端任务。
    pub(crate) fn new() -> io::Result<Self> {
        let inner = Builder::new_multi_thread()
            .worker_threads(UI_WORKER_THREADS)
            .thread_name(UI_WORKER_THREAD_NAME)
            .enable_all()
            .build()?;
        Ok(Self { inner })
    }

    /// 在当前（UI）线程进入 runtime context 后执行 `run`。
    ///
    /// `run` 会在当前线程上阻塞于平台事件循环。整个调用期间 runtime context 保持有效，
    /// 因此事件循环回调以及其中通过 `cx.spawn` 轮询的前景 future 都能创建 reqwest
    /// 请求、Tokio 定时器和其他运行时资源；I/O 与定时器由 runtime 的工作线程推进。
    pub(crate) fn run<R>(&self, run: impl FnOnce() -> R) -> R {
        self.inner.block_on(async { run() })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::net::TcpListener;
    use std::pin::pin;
    use std::sync::{Arc, mpsc};
    use std::task::{Context as TaskContext, Poll, Wake, Waker};
    use std::thread::{self, Thread};
    use std::time::{Duration, Instant};

    use chiron_client::{
        ChironClient, ClientConfig, ClientError, CreateSessionRequest, HttpChironClient,
        TransportErrorKind,
    };

    use super::UiRuntime;
    use crate::agent::AgentMode;
    use crate::runtime::ServiceRuntime;

    struct ThreadWaker(Thread);

    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.unpark();
        }
    }

    /// 模拟 GPUI 前景执行器：只在调用线程上轮询 future，不借用 Tokio 的 executor 或
    /// `block_on` 来驱动它。I/O 与定时器只能依靠已经进入的 runtime context。
    fn poll_on_caller_thread<F: Future>(future: F, timeout: Duration) -> F::Output {
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut task_context = TaskContext::from_waker(&waker);
        let mut future = pin!(future);
        let deadline = Instant::now() + timeout;
        loop {
            match future.as_mut().poll(&mut task_context) {
                Poll::Ready(output) => return output,
                Poll::Pending => {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        panic!("foreground future did not finish within {timeout:?}");
                    };
                    thread::park_timeout(remaining);
                }
            }
        }
    }

    #[test]
    fn runtime_keeps_tokio_context_and_drives_timers_while_ui_thread_parks() {
        let runtime = UiRuntime::new().expect("build UI runtime");
        let (elapsed, context_present) = runtime.run(|| {
            assert!(
                tokio::runtime::Handle::try_current().is_ok(),
                "UiRuntime::run must enter Tokio context on the calling thread"
            );
            poll_on_caller_thread(
                async {
                    let started = Instant::now();
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    (
                        started.elapsed(),
                        tokio::runtime::Handle::try_current().is_ok(),
                    )
                },
                Duration::from_secs(5),
            )
        });
        assert!(
            context_present,
            "Tokio context must stay available after an await point"
        );
        assert!(
            elapsed >= Duration::from_millis(40),
            "Tokio timer must be driven while the UI thread is parked: {elapsed:?}"
        );
    }

    #[test]
    fn reqwest_timeout_fires_while_a_foreground_future_waits_on_the_ui_thread() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind loopback test server");
        let addr = listener.local_addr().expect("test server address");
        let (release_tx, release_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (_connection, _) = listener.accept().expect("accept client request");
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
        });
        let request_timeout = Duration::from_millis(200);
        let base_url = format!("http://{addr}");
        let config = ClientConfig::new(&base_url)
            .expect("valid loopback URL")
            .with_request_timeout(request_timeout)
            .expect("valid request timeout");
        let client = HttpChironClient::new(config).expect("build real HTTP client");
        let runtime = UiRuntime::new().expect("build UI runtime");

        let (error, elapsed) = runtime.run(|| {
            poll_on_caller_thread(
                async {
                    let started = Instant::now();
                    let error = client
                        .bootstrap_local()
                        .await
                        .expect_err("silent test server must time out");
                    (error, started.elapsed())
                },
                Duration::from_secs(5),
            )
        });
        release_tx.send(()).expect("release test server");
        server.join().expect("test server thread");

        assert!(
            matches!(
                error,
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    ..
                }
            ),
            "expected reqwest timeout, got {error:?}"
        );
        assert!(
            elapsed >= request_timeout.saturating_sub(Duration::from_millis(20)),
            "timeout fired after {elapsed:?}, before the configured {request_timeout:?}"
        );
    }

    #[test]
    fn embedded_gateway_client_works_from_a_foreground_polled_future() {
        let dir = tempfile::tempdir().expect("tempdir");
        let data_dir = dir.path().join("data");
        let mut service = ServiceRuntime::start_with_agent_and_workspace(
            &data_dir,
            AgentMode::Disabled("test: no provider".to_owned()),
            Some(data_dir.join("workspace")),
        )
        .expect("start embedded service");
        let info = service
            .status()
            .wait_ready(Duration::from_secs(10))
            .expect("embedded service becomes ready");
        let config = ClientConfig::new(&info.base_url())
            .expect("valid loopback URL")
            .with_request_timeout(Duration::from_secs(5))
            .expect("valid request timeout");
        let client = HttpChironClient::new(config).expect("build real HTTP client");
        let runtime = UiRuntime::new().expect("build UI runtime");

        runtime.run(|| {
            poll_on_caller_thread(
                async {
                    // hydrate：本地 owner 解析、当前会话校验与首页会话列表。
                    let owner = client
                        .bootstrap_local()
                        .await
                        .expect("bootstrap local owner");
                    assert_eq!(owner.email, chiron_gateway::config::LOCAL_OWNER_EMAIL);
                    assert!(client.is_authenticated());
                    let current = client
                        .current_session()
                        .await
                        .expect("read current session");
                    assert_eq!(current.id, owner.id);
                    assert!(
                        client
                            .list_sessions(100, 0)
                            .await
                            .expect("list empty session page")
                            .sessions
                            .is_empty()
                    );

                    // create_session：创建后列表立即包含该会话。
                    let created = client
                        .create_session(&CreateSessionRequest::new("desktop foreground session"))
                        .await
                        .expect("create session");
                    let session_id = created.id;
                    let listed = client.list_sessions(100, 0).await.expect("list sessions");
                    assert_eq!(listed.total, Some(1));
                    assert_eq!(listed.sessions[0].id, session_id);

                    // load_messages / send_message：空转录、发送与重新加载。
                    assert!(
                        client
                            .list_messages(&session_id)
                            .await
                            .expect("load empty transcript")
                            .messages
                            .is_empty()
                    );
                    let sent = client
                        .send_message(&session_id, "hello from a foreground future")
                        .await
                        .expect("send message");
                    assert_eq!(sent.content, "hello from a foreground future");
                    let transcript = client
                        .list_messages(&session_id)
                        .await
                        .expect("reload transcript");
                    assert_eq!(transcript.total, 1);
                    assert_eq!(transcript.messages[0].id, sent.id);

                    // 无 Provider 时回合请求应到达网关并得到 503，而非本地 panic。
                    let turn_error = client
                        .run_turn(&session_id)
                        .await
                        .expect_err("provider is disabled");
                    assert!(
                        matches!(turn_error, ClientError::HttpStatus { status: 503, .. }),
                        "unexpected turn error: {turn_error:?}"
                    );
                    let cancel_error = client
                        .cancel_turn(&session_id)
                        .await
                        .expect_err("there is no running turn");
                    assert!(
                        matches!(cancel_error, ClientError::HttpStatus { .. }),
                        "unexpected cancel error: {cancel_error:?}"
                    );
                    let approval_error = client
                        .respond_approval(&session_id, "missing-tool-call", "approve", None, None)
                        .await
                        .expect_err("there is no pending approval");
                    assert!(
                        matches!(approval_error, ClientError::HttpStatus { status: 404, .. }),
                        "unexpected approval error: {approval_error:?}"
                    );

                    // run_turn_streaming 使用的会话级 SSE 握手（含 Tokio 超时定时器）。
                    let events = client
                        .subscribe_events_for_session(&session_id)
                        .await
                        .expect("open session SSE stream");
                    drop(events);
                },
                Duration::from_secs(10),
            )
        });

        drop(runtime);
        service.shutdown();
        dir.close().expect("cleanup temporary data directory");
    }

    #[test]
    fn dropping_ui_runtime_cancels_in_flight_tasks() {
        let runtime = UiRuntime::new().expect("build UI runtime");
        let marker = Arc::new(());
        let weak_marker = Arc::downgrade(&marker);
        let task = runtime.run(|| {
            let marker = Arc::clone(&marker);
            tokio::spawn(async move {
                let _marker = marker;
                std::future::pending::<()>().await;
            })
        });
        assert!(
            weak_marker.strong_count() > 1,
            "an in-flight, still-pending task must own its future while the runtime is alive"
        );

        drop(runtime);

        let join_error = poll_on_caller_thread(task, Duration::from_secs(2))
            .expect_err("runtime shutdown must cancel the pending task");
        assert!(
            join_error.is_cancelled(),
            "expected a cancelled task, got {join_error:?}"
        );
        assert_eq!(
            weak_marker.strong_count(),
            1,
            "the cancelled task must release its future before the join handle resolves"
        );
    }
}
