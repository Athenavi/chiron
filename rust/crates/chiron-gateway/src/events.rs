//! 事件广播与 SSE 流构造。
//!
//! 骨架阶段没有真实业务事件源，但广播总线与订阅逻辑已经就位：
//! 任意数量的订阅者通过 [`EventBus::subscribe`] 接入同一个 `broadcast` 通道，
//! [`EventBus::publish`] 即可把事件推给全部在线订阅者。

use std::convert::Infallible;
use std::time::Duration;

use axum::response::sse::Event;
use futures_util::stream::{self, Stream};
use tokio::sync::broadcast;
use tokio::time::{Instant, Interval, interval_at};
use tracing::warn;

use crate::config::{
    SSE_HEARTBEAT_DATA, SSE_HEARTBEAT_EVENT, SSE_HEARTBEAT_MIN_INTERVAL, SSE_MESSAGE_EVENT,
    SSE_READY_DATA, SSE_READY_EVENT,
};

/// 多订阅者事件总线，基于 `tokio::sync::broadcast`。
#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<String>,
}

impl EventBus {
    /// 创建总线；`capacity` 为每个订阅者可积压的未读事件条数。
    pub fn new(capacity: usize) -> Self {
        let (sender, _initial_receiver) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// 创建一个订阅者。
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.sender.subscribe()
    }

    /// 向全部在线订阅者发布一条事件，返回实际送达的订阅者数量。
    pub fn publish(&self, payload: impl Into<String>) -> usize {
        self.sender.send(payload.into()).unwrap_or(0)
    }

    /// 当前在线订阅者数量。
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// 单次 `select!` 的结果，独立成枚举以便在 `select!` 之外移动订阅状态。
enum Poll {
    Heartbeat,
    Message(String),
    Lagged(u64),
    Closed,
}

struct Subscription {
    receiver: broadcast::Receiver<String>,
    ticker: Interval,
    ready_sent: bool,
}

/// 把一次订阅转成 SSE 事件流：
/// 先发一个 `ready` 事件，随后按 `heartbeat` 间隔发心跳，并转发广播事件。
pub fn sse_stream(
    receiver: broadcast::Receiver<String>,
    heartbeat: Duration,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let period = heartbeat.max(SSE_HEARTBEAT_MIN_INTERVAL);
    let state = Subscription {
        receiver,
        ticker: interval_at(Instant::now() + period, period),
        ready_sent: false,
    };

    stream::unfold(state, |mut state| async move {
        loop {
            if !state.ready_sent {
                state.ready_sent = true;
                let event = Event::default().event(SSE_READY_EVENT).data(SSE_READY_DATA);
                return Some((Ok(event), state));
            }

            // 把 `select!` 放在独立作用域里，确保借用到 `state` 的 future
            // 在移动 `state` 之前全部结束。
            let poll = {
                tokio::select! {
                    _ = state.ticker.tick() => Poll::Heartbeat,
                    received = state.receiver.recv() => match received {
                        Ok(payload) => Poll::Message(payload),
                        Err(broadcast::error::RecvError::Lagged(skipped)) => Poll::Lagged(skipped),
                        Err(broadcast::error::RecvError::Closed) => Poll::Closed,
                    },
                }
            };

            match poll {
                Poll::Heartbeat => {
                    let event = Event::default()
                        .event(SSE_HEARTBEAT_EVENT)
                        .data(SSE_HEARTBEAT_DATA);
                    return Some((Ok(event), state));
                }
                Poll::Message(payload) => {
                    let event = Event::default().event(SSE_MESSAGE_EVENT).data(payload);
                    return Some((Ok(event), state));
                }
                Poll::Lagged(skipped) => {
                    warn!(skipped, "sse subscriber lagged behind the broadcast bus");
                }
                Poll::Closed => return None,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DEFAULT_SSE_HEARTBEAT_INTERVAL, SSE_BROADCAST_CAPACITY};

    /// 把单个 SSE 事件序列化成线上字节串，便于断言字段内容。
    async fn event_text(event: Event) -> String {
        use axum::response::{IntoResponse, Sse};
        use http_body_util::BodyExt;

        let response = Sse::new(stream::iter([Ok::<_, Infallible>(event)])).into_response();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("sse body must be collectable")
            .to_bytes();
        String::from_utf8(bytes.to_vec()).expect("sse body must be utf-8")
    }

    #[test]
    fn bus_tracks_subscribers() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(bus.publish("nobody-listening"), 0);

        let mut first = bus.subscribe();
        let _second = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);
        assert_eq!(bus.publish("hello"), 2);
        assert_eq!(first.try_recv().expect("first subscriber"), "hello");
    }

    #[tokio::test]
    async fn publish_reaches_every_subscriber() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let mut a = bus.subscribe();
        let mut b = bus.subscribe();
        bus.publish("tick");
        assert_eq!(a.recv().await.expect("a"), "tick");
        assert_eq!(b.recv().await.expect("b"), "tick");
    }

    #[test]
    fn clones_share_one_bus() {
        // 路由状态按值克隆总线，因此克隆体之间必须共享同一通道：
        // 在路由外持有的克隆发布事件，路由内的订阅者（以及反之）都能收到。
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let external = bus.clone();

        let mut subscriber = external.subscribe();
        assert_eq!(bus.subscriber_count(), 1);
        assert_eq!(bus.publish("from-the-original"), 1);
        assert_eq!(
            subscriber.try_recv().expect("subscriber"),
            "from-the-original"
        );

        let mut second = bus.subscribe();
        assert_eq!(external.publish("from-the-clone"), 2);
        assert_eq!(second.try_recv().expect("second"), "from-the-clone");
    }

    #[tokio::test]
    async fn stream_emits_ready_then_relays_published_events() {
        use futures_util::StreamExt;

        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let receiver = bus.subscribe();
        let mut stream = Box::pin(sse_stream(receiver, DEFAULT_SSE_HEARTBEAT_INTERVAL));

        let ready = stream
            .next()
            .await
            .expect("ready frame")
            .expect("infallible");
        let ready = event_text(ready).await;
        assert!(
            ready.contains(&format!("event: {SSE_READY_EVENT}\n")),
            "unexpected frame: {ready}"
        );
        assert!(
            ready.contains(&format!("data: {SSE_READY_DATA}\n")),
            "unexpected frame: {ready}"
        );

        bus.publish("turn-completed");
        let message = stream
            .next()
            .await
            .expect("message frame")
            .expect("infallible");
        let message = event_text(message).await;
        assert!(
            message.contains(&format!("event: {SSE_MESSAGE_EVENT}\n")),
            "unexpected frame: {message}"
        );
        assert!(
            message.contains("data: turn-completed\n"),
            "unexpected frame: {message}"
        );
    }

    #[tokio::test]
    async fn stream_ends_when_bus_is_dropped() {
        use futures_util::StreamExt;

        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let receiver = bus.subscribe();
        let mut stream = Box::pin(sse_stream(receiver, DEFAULT_SSE_HEARTBEAT_INTERVAL));
        assert!(stream.next().await.is_some(), "ready event expected");

        drop(bus);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next()).await;
        let closed = closed.expect("stream should end promptly");
        assert!(closed.is_none(), "stream must end when the bus is gone");
    }
}
