//! 后台通知轮询线程：驱动 [`NotificationPoller`]，用 `NativeNotifier` 真实投递，并把未读数
//! 发给托盘线程。
//!
//! 线程拥有自己的 Tokio runtime（单线程）和停止信号；每一轮只在已登录时访问网关，未登录时
//! 只做本地 token 检查。停止时先关闭信号通道，再最多等待 [`STOP_JOIN_TIMEOUT`]；在途请求
//! 超时未结束时会分离线程而不是无限阻塞桌面退出。

use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chiron_client::ChironClient;
use chiron_platform::notify::{NativeNotifier, Notification, NotificationOutcome};
use tracing::{info, warn};

use crate::notifications::{
    APP_USER_MODEL_ID, ClientNotificationSource, DeliveryResult, DeliverySink,
    NOTIFICATION_POLL_INTERVAL, NotificationPoller, NotificationSource, PollEvent, PollReport,
    SIGNED_OUT_POLL_INTERVAL,
};
use crate::tray_host::TraySignal;

const THREAD_NAME: &str = "chiron-notifications";
/// `stop` 等待在途轮询结束的最长时间；超时后分离线程，避免退出被网络超时拖住。
const STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(3);

/// 用真实 `NativeNotifier` 实现的投递器。
struct NativeDeliverySink {
    notifier: Option<NativeNotifier>,
}

impl NativeDeliverySink {
    fn new() -> Self {
        match NativeNotifier::new(APP_USER_MODEL_ID) {
            Ok(notifier) => Self {
                notifier: Some(notifier),
            },
            Err(error) => {
                warn!(
                    %error,
                    app_id = APP_USER_MODEL_ID,
                    "failed to construct the native notifier; native notifications are unavailable"
                );
                Self { notifier: None }
            }
        }
    }
}

impl DeliverySink for NativeDeliverySink {
    fn deliver(&mut self, notification: &Notification) -> DeliveryResult {
        let Some(notifier) = self.notifier.as_ref() else {
            return DeliveryResult::Failed(
                "the native notifier could not be constructed for this process".to_owned(),
            );
        };
        match notifier.notify(notification) {
            // 只表示 Windows 接受了 Show 请求；是否真正显示仍可能被 Focus Assist 等抑制。
            Ok(NotificationOutcome::Submitted) => DeliveryResult::Submitted,
            Ok(NotificationOutcome::Suppressed) => DeliveryResult::Suppressed,
            Err(error) => DeliveryResult::Failed(error.to_string()),
        }
    }
}

/// 后台通知轮询线程的句柄。
pub struct NotificationService {
    stop_tx: Option<Sender<()>>,
    done_rx: Option<mpsc::Receiver<()>>,
    thread: Option<JoinHandle<()>>,
}

impl NotificationService {
    /// 启动后台轮询线程；`tray` 为 `None` 时仍会轮询并记录，只是不更新托盘。
    pub fn start(client: Arc<dyn ChironClient>, tray: Option<TraySignal>) -> Self {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let spawned = thread::Builder::new()
            .name(THREAD_NAME.to_owned())
            .spawn(move || {
                let _done = DoneGuard(done_tx);
                poll_loop(client, tray, stop_rx);
            });
        match spawned {
            Ok(thread) => Self {
                stop_tx: Some(stop_tx),
                done_rx: Some(done_rx),
                thread: Some(thread),
            },
            Err(error) => {
                warn!(%error, "failed to spawn the notification poller thread");
                Self {
                    stop_tx: Some(stop_tx),
                    done_rx: Some(done_rx),
                    thread: None,
                }
            }
        }
    }

    /// 停止轮询并等待线程退出；在途请求超过 [`STOP_JOIN_TIMEOUT`] 时分离线程。
    pub fn stop(&mut self) {
        // 丢弃发送端会让正在 recv_timeout 的线程立即收到 Disconnected 并退出。
        self.stop_tx.take();
        let Some(done_rx) = self.done_rx.take() else {
            return;
        };
        match done_rx.recv_timeout(STOP_JOIN_TIMEOUT) {
            Ok(()) => {
                if let Some(thread) = self.thread.take()
                    && thread.join().is_err()
                {
                    warn!("the notification poller thread panicked");
                }
            }
            Err(_) => {
                // 线程在途的网络请求没有在超时内返回；它会在请求结束后看到停止信号并自行
                // 退出。这里不再 join，以免阻塞窗口关闭后的进程退出流程。
                self.thread.take();
                warn!(
                    timeout_secs = STOP_JOIN_TIMEOUT.as_secs(),
                    "the notification poller did not stop within the shutdown timeout; detaching its in-flight poll"
                );
            }
        }
    }
}

impl Drop for NotificationService {
    fn drop(&mut self) {
        self.stop();
    }
}

struct DoneGuard(Sender<()>);

impl Drop for DoneGuard {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

fn poll_loop(client: Arc<dyn ChironClient>, tray: Option<TraySignal>, stop_rx: mpsc::Receiver<()>) {
    let mut source = match ClientNotificationSource::new(client) {
        Ok(source) => source,
        Err(error) => {
            warn!(%error, "failed to create the notification poller runtime");
            return;
        }
    };
    let mut sink = NativeDeliverySink::new();
    let mut poller = NotificationPoller::new();
    info!(
        app_id = APP_USER_MODEL_ID,
        signed_in_interval_secs = NOTIFICATION_POLL_INTERVAL.as_secs(),
        signed_out_check_interval_secs = SIGNED_OUT_POLL_INTERVAL.as_secs(),
        "notification poller started"
    );
    loop {
        match stop_rx.try_recv() {
            Ok(()) | Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => {}
        }
        // 本地 token 检查；未登录时 poll_once 不会调用 fetch，因此不会发出网络请求。
        let authenticated = source.is_authenticated();
        let report = poller.poll_once(&mut source, &mut sink, Instant::now());
        log_report(&report);
        if report.unread_changed
            && let Some(tray) = tray
        {
            tray.set_unread(report.unread);
        }
        let wait = if authenticated {
            NOTIFICATION_POLL_INTERVAL
        } else {
            SIGNED_OUT_POLL_INTERVAL
        };
        match stop_rx.recv_timeout(wait) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    info!("notification poller stopped");
}

fn log_report(report: &PollReport) {
    for event in &report.events {
        match event {
            PollEvent::SignedOut { cleared_unread } => info!(
                cleared_unread,
                "signed out; notification dedupe, baseline and tray unread were cleared"
            ),
            PollEvent::SwitchedUser => info!(
                "the signed-in user changed; notification dedupe was reset and the next snapshot is a baseline"
            ),
            PollEvent::Baseline { count } => info!(
                count,
                "notification baseline recorded; existing history is not replayed as toasts"
            ),
            PollEvent::UnreadChanged { from, to } => {
                info!(from, to, "notification unread count changed")
            }
            PollEvent::Delivered { count } => info!(
                count,
                "native notification(s) submitted to Windows; submission does not guarantee display (Focus Assist or notification settings may suppress it)"
            ),
            PollEvent::DeliveryFailed { detail } => warn!(
                %detail,
                "native notification delivery failed; native toasts are degraded and the failed id is not retried"
            ),
            PollEvent::DeliverySkipped { count } => warn!(
                count,
                "new notification(s) were not toasted because native notification delivery is in cooldown"
            ),
            PollEvent::SourceFailed { detail } => warn!(
                %detail,
                "notification poll failed; keeping the last known user and unread state"
            ),
        }
    }
}
