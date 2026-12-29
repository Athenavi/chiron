//! 带归属作用域的事件总线与 SSE 流构造。
//!
//! 每个事件都必须携带显式的 [`EventScope`]；总线不提供无作用域的字符串发布，也不存在
//! “默认推给所有已认证用户”的重载。所有作用域都要求 `tenant_id`，因此事件不可能跨租户
//! 可见；本模块**不提供**跨租户的系统公共广播，若将来出现真实需求，应新增独立命名并测试的
//! API，而不是放宽现有作用域。
//!
//! 三种作用域与可见性（订阅都绑定已认证的 [`AuthUser`]）：
//!
//! | 发布作用域 | 同租户其他用户 | 所有者（用户视图） | 所有者（`session_id` 匹配的会话视图） |
//! | --- | --- | --- | --- |
//! | [`EventScope::tenant`] | 可见 | 可见 | 可见 |
//! | [`EventScope::user`] | 不可见 | 可见 | 可见 |
//! | [`EventScope::session`] | 不可见 | 可见（仅自己的会话） | 仅会话 id 匹配时可见 |
//!
//! - [`EventBus::subscribe_for`] 是用户视图：只接收该用户所在租户的租户级事件，以及
//!   `owner_id` 等于该用户 id 的用户级/会话级事件；
//! - [`EventBus::subscribe_for_session`] 是会话视图：在用户视图基础上再按 `session_id`
//!   收窄；租户级与用户级事件没有会话归属，仍然可见，会话级事件只保留该会话；
//! - 任何情况下租户不匹配或 `owner_id` 指向他人的事件都会被丢弃。
//!
//! 所有带作用域的事件仍广播在同一个 `tokio::sync::broadcast` 通道上，过滤在每个订阅本地
//! 完成。订阅落后（`Lagged`）时只返回跳过计数并继续按同一规则过滤后续帧，不会退化成
//! 未过滤转发；SSE 流记录警告后继续。

use std::convert::Infallible;
use std::time::Duration;

use axum::response::sse::Event;
use futures_util::stream::{self, Stream};
use tokio::sync::broadcast;
use tokio::time::{Instant, Interval, interval_at};
use tracing::warn;

use crate::auth::AuthUser;
use crate::config::{
    SSE_HEARTBEAT_DATA, SSE_HEARTBEAT_EVENT, SSE_HEARTBEAT_MIN_INTERVAL, SSE_MESSAGE_EVENT,
    SSE_READY_DATA, SSE_READY_EVENT,
};

/// 事件归属作用域。`tenant_id` 总是存在；`owner_id` 与 `session_id` 只能收窄可见范围。
///
/// 字段私有，只能通过 [`EventScope::tenant`]、[`EventScope::user`]、[`EventScope::session`]
/// 及其 `for_*` 便捷构造创建，避免出现“无租户”或“无所有者却带会话”的模糊作用域。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventScope {
    tenant_id: i64,
    owner_id: Option<String>,
    session_id: Option<String>,
}

impl EventScope {
    /// 租户级作用域：同租户的已认证用户都可见，其他租户不可见。
    pub fn tenant(tenant_id: i64) -> Self {
        Self {
            tenant_id,
            owner_id: None,
            session_id: None,
        }
    }

    /// 用户级（owner-only）作用域：仅 `owner_id` 在 `tenant_id` 内可见。
    pub fn user(tenant_id: i64, owner_id: impl Into<String>) -> Self {
        Self {
            tenant_id,
            owner_id: Some(owner_id.into()),
            session_id: None,
        }
    }

    /// 会话级作用域：仅所有者的用户视图与 `session_id` 匹配的会话视图可见。
    pub fn session(
        tenant_id: i64,
        owner_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            tenant_id,
            owner_id: Some(owner_id.into()),
            session_id: Some(session_id.into()),
        }
    }

    /// 为已认证用户构造用户级作用域（`user.tenant_id` + `user.id`）。
    pub fn for_user(user: &AuthUser) -> Self {
        Self::user(user.tenant_id, user.id.clone())
    }

    /// 为已认证用户构造会话级作用域。
    pub fn for_session(user: &AuthUser, session_id: impl Into<String>) -> Self {
        Self::session(user.tenant_id, user.id.clone(), session_id)
    }

    /// 所属租户 id。
    pub fn tenant_id(&self) -> i64 {
        self.tenant_id
    }

    /// 所有者用户 id；租户级作用域为 `None`。
    pub fn owner_id(&self) -> Option<&str> {
        self.owner_id.as_deref()
    }

    /// 会话 id；租户级与用户级作用域为 `None`。
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
}

/// 总线上的一帧事件：作用域 + 不透明负载（SSE 的 `data` 原样转发）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedEvent {
    scope: EventScope,
    payload: String,
}

impl ScopedEvent {
    /// 事件归属作用域。
    pub fn scope(&self) -> &EventScope {
        &self.scope
    }

    /// 事件负载。
    pub fn payload(&self) -> &str {
        &self.payload
    }
}

/// 从 [`EventSubscription`] 异步接收时的错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventRecvError {
    /// 订阅者落后，跳过了 `skipped` 帧；订阅仍可用，后续帧继续过滤。
    Lagged(u64),
    /// 总线已释放，不会再有事件。
    Closed,
}

/// 从 [`EventSubscription`] 非阻塞接收时的错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTryRecvError {
    /// 当前没有已缓冲的事件。
    Empty,
    /// 订阅者落后，跳过了 `skipped` 帧；订阅仍可用，后续帧继续过滤。
    Lagged(u64),
    /// 总线已释放，不会再有事件。
    Closed,
}

/// 订阅者的可见性边界：租户 + 用户 + 可选会话收窄。
#[derive(Debug, Clone)]
struct EventView {
    tenant_id: i64,
    user_id: String,
    session_id: Option<String>,
}

impl EventView {
    fn for_user(user: &AuthUser) -> Self {
        Self {
            tenant_id: user.tenant_id,
            user_id: user.id.clone(),
            session_id: None,
        }
    }

    fn for_session(user: &AuthUser, session_id: String) -> Self {
        Self {
            tenant_id: user.tenant_id,
            user_id: user.id.clone(),
            session_id: Some(session_id),
        }
    }

    /// 租户必须一致；有 owner 的事件必须属于当前用户；订阅带会话过滤时，有会话归属的事件
    /// 必须与该会话一致。租户级（无 owner/无 session）与用户级（有 owner/无 session）事件
    /// 不受会话过滤影响。
    fn accepts(&self, scope: &EventScope) -> bool {
        scope.tenant_id == self.tenant_id
            && scope
                .owner_id
                .as_deref()
                .is_none_or(|owner_id| owner_id == self.user_id.as_str())
            && self.session_id.as_deref().is_none_or(|session_id| {
                scope
                    .session_id
                    .as_deref()
                    .is_none_or(|event_session| event_session == session_id)
            })
    }
}

/// 按已认证用户（及可选会话）过滤的事件订阅。
///
/// 由 [`EventBus::subscribe_for`] / [`EventBus::subscribe_for_session`] 创建；隐藏事件在
/// 这里被丢弃，不会出现在返回值中。丢弃订阅会释放底层广播接收者。
#[derive(Debug)]
pub struct EventSubscription {
    receiver: broadcast::Receiver<ScopedEvent>,
    view: EventView,
}

impl EventSubscription {
    fn new(receiver: broadcast::Receiver<ScopedEvent>, view: EventView) -> Self {
        Self { receiver, view }
    }

    /// 异步等待下一条对订阅者可见的事件。
    ///
    /// 不可见的事件会被跳过；若需要跳过的帧数超过通道容量，返回
    /// [`EventRecvError::Lagged`]（调用方记录后应继续接收），恢复后的下一次接收仍按同一
    /// 可见性规则过滤。总线释放后返回 [`EventRecvError::Closed`]。该 future 可安全用于
    /// `tokio::select!`（tokio broadcast 的接收是取消安全的）。
    pub async fn recv(&mut self) -> Result<ScopedEvent, EventRecvError> {
        loop {
            match self.receiver.recv().await {
                Ok(event) if self.view.accepts(&event.scope) => return Ok(event),
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    return Err(EventRecvError::Lagged(skipped));
                }
                Err(broadcast::error::RecvError::Closed) => return Err(EventRecvError::Closed),
            }
        }
    }

    /// 非阻塞地取下一批事件中第一条对订阅者可见的事件；不可见事件会被跳过。
    pub fn try_recv(&mut self) -> Result<ScopedEvent, EventTryRecvError> {
        loop {
            match self.receiver.try_recv() {
                Ok(event) if self.view.accepts(&event.scope) => return Ok(event),
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Empty) => {
                    return Err(EventTryRecvError::Empty);
                }
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    return Err(EventTryRecvError::Lagged(skipped));
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    return Err(EventTryRecvError::Closed);
                }
            }
        }
    }
}

/// 多订阅者、带归属作用域的事件总线，基于 `tokio::sync::broadcast`。
///
/// 事件帧统一进入一个广播通道；每个订阅按创建时的 [`AuthUser`]（及可选会话）本地过滤。
/// 总线不保存历史事件；尚未被订阅读取的帧可能因容量不足被丢弃。
#[derive(Debug, Clone)]
pub struct EventBus {
    sender: broadcast::Sender<ScopedEvent>,
}

impl EventBus {
    /// 创建总线；`capacity` 为每个订阅者可积压的未读事件条数（最小 1）。
    pub fn new(capacity: usize) -> Self {
        let (sender, _initial_receiver) = broadcast::channel(capacity.max(1));
        Self { sender }
    }

    /// 为已认证用户创建订阅，只交付该用户可见的事件。
    ///
    /// 用户视图包含：同租户的租户级事件、`owner_id` 等于该用户的事件，以及该用户自己的
    /// 全部会话级事件；其他租户或他人的事件在本订阅内被丢弃。
    pub fn subscribe_for(&self, user: &AuthUser) -> EventSubscription {
        EventSubscription::new(self.sender.subscribe(), EventView::for_user(user))
    }

    /// 为用户创建按会话收窄的订阅：在用户视图基础上，会话级事件只保留 `session_id` 匹配的。
    ///
    /// 租户级事件与用户级事件没有会话归属，仍然可见；其他用户的会话事件即使 `session_id`
    /// 相同也不会交付（所有者不匹配）。空 `session_id` 只匹配同样为空的会话作用域。
    pub fn subscribe_for_session(
        &self,
        user: &AuthUser,
        session_id: impl Into<String>,
    ) -> EventSubscription {
        EventSubscription::new(
            self.sender.subscribe(),
            EventView::for_session(user, session_id.into()),
        )
    }

    /// 发布一条带显式作用域的事件，返回广播通道中的接收者数量。
    ///
    /// 返回值是成功入队的订阅数（包括随后会在本地过滤掉该事件的订阅），不是实际看到该事件的
    /// 用户数；可见性在 [`EventSubscription`] 内判定。
    pub fn publish(&self, scope: EventScope, payload: impl Into<String>) -> usize {
        self.sender
            .send(ScopedEvent {
                scope,
                payload: payload.into(),
            })
            .unwrap_or(0)
    }

    /// 以用户级作用域向 `user` 发布事件：只有该用户（且仅在 `user.tenant_id` 内）可见。
    pub fn publish_for_user(&self, user: &AuthUser, payload: impl Into<String>) -> usize {
        self.publish(EventScope::for_user(user), payload)
    }

    /// 以会话级作用域向 `user` 的 `session_id` 发布事件。
    pub fn publish_for_session(
        &self,
        user: &AuthUser,
        session_id: impl Into<String>,
        payload: impl Into<String>,
    ) -> usize {
        self.publish(EventScope::for_session(user, session_id), payload)
    }

    /// 当前广播通道上的订阅者数量（含带过滤的订阅）。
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
    events: EventSubscription,
    ticker: Interval,
    ready_sent: bool,
}

/// 把一次已过滤订阅转成 SSE 事件流：先发 `ready`，随后按 `heartbeat` 间隔发心跳，并转发
/// 该订阅可见的事件。
///
/// 订阅在创建时已绑定已认证用户，[`EventSubscription`] 在交付前完成作用域过滤；`Lagged`
/// 只记录警告并继续，不会绕过过滤；[`EventBus`] 的全部克隆被丢弃时流结束。
pub fn sse_stream(
    subscription: EventSubscription,
    heartbeat: Duration,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let period = heartbeat.max(SSE_HEARTBEAT_MIN_INTERVAL);
    let state = Subscription {
        events: subscription,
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
                    received = state.events.recv() => match received {
                        Ok(event) => Poll::Message(event.payload),
                        Err(EventRecvError::Lagged(skipped)) => Poll::Lagged(skipped),
                        Err(EventRecvError::Closed) => Poll::Closed,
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

    fn user(id: &str, tenant_id: i64) -> AuthUser {
        AuthUser {
            id: id.to_owned(),
            email: format!("{id}@example.com"),
            username: String::new(),
            name: id.to_owned(),
            nickname: String::new(),
            role: "member".to_owned(),
            tenant_id,
            password_set: false,
            must_change_password: false,
        }
    }

    fn alice() -> AuthUser {
        user("usr_alice", 1)
    }

    fn bob() -> AuthUser {
        user("usr_bob", 1)
    }

    fn carol() -> AuthUser {
        user("usr_carol", 2)
    }

    /// 断言订阅非阻塞读取到一条可见事件并返回其负载。
    fn next_payload(subscription: &mut EventSubscription) -> String {
        subscription
            .try_recv()
            .expect("visible event expected")
            .payload()
            .to_owned()
    }

    /// 断言订阅当前没有可见事件（隐藏事件已被过滤掉）。
    fn assert_empty(subscription: &mut EventSubscription) {
        assert!(
            matches!(subscription.try_recv(), Err(EventTryRecvError::Empty)),
            "subscription must not surface a hidden or extra event"
        );
    }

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
    fn scopes_expose_only_their_constructed_fields() {
        let alice = alice();

        let tenant = EventScope::tenant(1);
        assert_eq!(tenant.tenant_id(), 1);
        assert_eq!(tenant.owner_id(), None);
        assert_eq!(tenant.session_id(), None);

        let user = EventScope::for_user(&alice);
        assert_eq!(user.tenant_id(), 1);
        assert_eq!(user.owner_id(), Some("usr_alice"));
        assert_eq!(user.session_id(), None);

        let session = EventScope::for_session(&alice, "sess_1");
        assert_eq!(session.tenant_id(), 1);
        assert_eq!(session.owner_id(), Some("usr_alice"));
        assert_eq!(session.session_id(), Some("sess_1"));

        assert_eq!(EventScope::user(7, "usr_x").tenant_id(), 7);
        assert_eq!(
            EventScope::session(7, "usr_x", "sess_y").session_id(),
            Some("sess_y")
        );
    }

    #[test]
    fn bus_tracks_subscribers() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        assert_eq!(bus.subscriber_count(), 0);
        assert_eq!(bus.publish(EventScope::tenant(1), "nobody-listening"), 0);

        let mut first = bus.subscribe_for(&alice());
        let mut second = bus.subscribe_for(&bob());
        assert_eq!(bus.subscriber_count(), 2);
        assert_eq!(bus.publish(EventScope::tenant(1), "hello"), 2);

        let event = first.try_recv().expect("first subscriber");
        assert_eq!(event.payload(), "hello");
        assert_eq!(event.scope(), &EventScope::tenant(1));
        assert_eq!(
            second.try_recv().expect("second subscriber").payload(),
            "hello"
        );
    }

    #[tokio::test]
    async fn publish_reaches_every_subscriber_in_the_tenant() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let mut a = bus.subscribe_for(&alice());
        let mut b = bus.subscribe_for(&bob());
        assert_eq!(bus.publish(EventScope::tenant(1), "tick"), 2);
        assert_eq!(a.recv().await.expect("a").payload(), "tick");
        assert_eq!(b.recv().await.expect("b").payload(), "tick");
    }

    #[test]
    fn clones_share_one_bus() {
        // 路由状态按值克隆总线，因此克隆体之间必须共享同一通道：
        // 在路由外持有的克隆发布事件，路由内的订阅者（以及反之）都能收到。
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let external = bus.clone();
        let alice = alice();

        let mut alice_sub = external.subscribe_for(&alice);
        assert_eq!(bus.subscriber_count(), 1);
        assert_eq!(bus.publish_for_user(&alice, "from-the-original"), 1);
        assert_eq!(
            alice_sub.try_recv().expect("alice subscriber").payload(),
            "from-the-original"
        );

        let mut bob_sub = bus.subscribe_for(&bob());
        assert_eq!(external.publish_for_user(&alice, "from-the-clone"), 2);
        // bob 的原始接收者收到了帧但过滤掉了它；alice 仍然收到。
        assert_empty(&mut bob_sub);
        assert_eq!(
            alice_sub.try_recv().expect("alice subscriber").payload(),
            "from-the-clone"
        );

        // 租户级事件对两个订阅都可见，证明克隆体仍共享同一个通道。
        assert_eq!(external.publish(EventScope::tenant(1), "shared-tenant"), 2);
        assert_eq!(
            alice_sub.try_recv().expect("alice subscriber").payload(),
            "shared-tenant"
        );
        assert_eq!(
            bob_sub.try_recv().expect("bob subscriber").payload(),
            "shared-tenant"
        );
    }

    #[tokio::test]
    async fn stream_emits_ready_then_relays_published_events() {
        use futures_util::StreamExt;

        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let alice = alice();
        let subscription = bus.subscribe_for(&alice);
        let mut stream = Box::pin(sse_stream(subscription, DEFAULT_SSE_HEARTBEAT_INTERVAL));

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

        bus.publish_for_user(&alice, "turn-completed");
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
        let subscription = bus.subscribe_for(&alice());
        let mut stream = Box::pin(sse_stream(subscription, DEFAULT_SSE_HEARTBEAT_INTERVAL));
        assert!(stream.next().await.is_some(), "ready event expected");

        drop(bus);
        let closed = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next()).await;
        let closed = closed.expect("stream should end promptly");
        assert!(closed.is_none(), "stream must end when the bus is gone");
    }

    #[test]
    fn tenant_events_are_visible_only_inside_their_tenant() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let mut alice_t1 = bus.subscribe_for(&alice());
        let mut bob_t1 = bus.subscribe_for(&bob());
        let mut carol_t2 = bus.subscribe_for(&carol());

        assert_eq!(bus.publish(EventScope::tenant(1), "tenant-1"), 3);
        assert_eq!(next_payload(&mut alice_t1), "tenant-1");
        assert_eq!(next_payload(&mut bob_t1), "tenant-1");
        assert_empty(&mut carol_t2);

        assert_eq!(bus.publish(EventScope::tenant(2), "tenant-2"), 3);
        assert_empty(&mut alice_t1);
        assert_empty(&mut bob_t1);
        assert_eq!(next_payload(&mut carol_t2), "tenant-2");
    }

    #[test]
    fn user_events_are_visible_only_to_their_owner_in_the_same_tenant() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let alice = alice();
        let bob = bob();
        // 相同 user id、不同租户也不是同一个人。
        let alice_in_tenant_2 = user("usr_alice", 2);
        let mut alice_view = bus.subscribe_for(&alice);
        let mut bob_view = bus.subscribe_for(&bob);
        let mut other_tenant_view = bus.subscribe_for(&alice_in_tenant_2);

        assert_eq!(bus.publish_for_user(&alice, "alice-only"), 3);
        assert_eq!(next_payload(&mut alice_view), "alice-only");
        assert_empty(&mut bob_view);
        assert_empty(&mut other_tenant_view);

        assert_eq!(bus.publish_for_user(&bob, "bob-only"), 3);
        assert_eq!(next_payload(&mut bob_view), "bob-only");
        assert_empty(&mut alice_view);
        assert_empty(&mut other_tenant_view);
    }

    #[test]
    fn session_events_are_visible_only_to_the_owner_and_matching_session() {
        let bus = EventBus::new(SSE_BROADCAST_CAPACITY);
        let alice = alice();
        let bob = bob();
        let carol = carol();
        let mut alice_view = bus.subscribe_for(&alice);
        let mut bob_view = bus.subscribe_for(&bob);
        let mut alice_s1 = bus.subscribe_for_session(&alice, "s1");
        let mut alice_s2 = bus.subscribe_for_session(&alice, "s2");
        let mut bob_s1 = bus.subscribe_for_session(&bob, "s1");
        let mut carol_s1 = bus.subscribe_for_session(&carol, "s1");

        // Alice 的 s1：仅 Alice 的用户视图与 s1 会话视图可见。
        assert_eq!(bus.publish_for_session(&alice, "s1", "alice-s1"), 6);
        assert_eq!(next_payload(&mut alice_view), "alice-s1");
        assert_eq!(next_payload(&mut alice_s1), "alice-s1");
        assert_empty(&mut alice_s2);
        assert_empty(&mut bob_view);
        assert_empty(&mut bob_s1);
        assert_empty(&mut carol_s1);

        // 同一个 session id 属于 Bob 时，Alice 的任何订阅都收不到。
        assert_eq!(bus.publish_for_session(&bob, "s1", "bob-s1"), 6);
        assert_eq!(next_payload(&mut bob_view), "bob-s1");
        assert_eq!(next_payload(&mut bob_s1), "bob-s1");
        assert_empty(&mut alice_view);
        assert_empty(&mut alice_s1);
        assert_empty(&mut alice_s2);
        assert_empty(&mut carol_s1);

        // 会话不匹配的会话级事件不进入 alice_s1，但仍进入 Alice 的用户视图。
        assert_eq!(bus.publish_for_session(&alice, "s2", "alice-s2"), 6);
        assert_eq!(next_payload(&mut alice_s2), "alice-s2");
        assert_eq!(next_payload(&mut alice_view), "alice-s2");
        assert_empty(&mut alice_s1);
        assert_empty(&mut bob_view);
        assert_empty(&mut bob_s1);
        assert_empty(&mut carol_s1);

        // 用户级事件没有会话归属，因此也进入所有者匹配的会话视图。
        assert_eq!(bus.publish_for_user(&alice, "alice-user-event"), 6);
        assert_eq!(next_payload(&mut alice_s1), "alice-user-event");
        assert_eq!(next_payload(&mut alice_s2), "alice-user-event");
        assert_eq!(next_payload(&mut alice_view), "alice-user-event");
        assert_empty(&mut bob_view);
        assert_empty(&mut bob_s1);
        assert_empty(&mut carol_s1);
    }

    #[test]
    fn lagged_subscription_never_falls_back_to_unfiltered_delivery() {
        let bus = EventBus::new(2);
        let alice = alice();
        let bob = bob();
        let mut alice_view = bus.subscribe_for(&alice);

        for index in 0..4 {
            bus.publish_for_user(&bob, format!("bob-secret-{index}"));
        }
        // 保持未读取，让 Alice 的接收者落后于容量；随后发布一条 Alice 自己的事件。
        bus.publish_for_user(&alice, "alice-fresh");

        assert!(matches!(
            alice_view.try_recv(),
            Err(EventTryRecvError::Lagged(skipped)) if skipped > 0
        ));
        let next = alice_view
            .try_recv()
            .expect("alice's own event must be delivered after recovering from lag");
        assert_eq!(next.payload(), "alice-fresh");
        assert_eq!(next.scope(), &EventScope::for_user(&alice));
        assert_empty(&mut alice_view);
    }

    #[tokio::test]
    async fn stream_after_lag_emits_only_visible_events() {
        use futures_util::StreamExt;

        let bus = EventBus::new(2);
        let alice = alice();
        let bob = bob();
        let mut stream = Box::pin(sse_stream(
            bus.subscribe_for(&alice),
            DEFAULT_SSE_HEARTBEAT_INTERVAL,
        ));

        let ready = stream
            .next()
            .await
            .expect("ready frame")
            .expect("infallible");
        assert!(
            event_text(ready).await.contains("event: ready"),
            "first frame must be ready"
        );

        for index in 0..4 {
            bus.publish_for_user(&bob, format!("bob-secret-{index}"));
        }
        bus.publish_for_user(&alice, "alice-fresh");

        let message = stream
            .next()
            .await
            .expect("message frame after lag")
            .expect("infallible");
        let message = event_text(message).await;
        assert!(
            message.contains("data: alice-fresh\n"),
            "unexpected frame after lag: {message}"
        );
        assert!(
            !message.contains("bob-secret"),
            "lag leaked another user's event: {message}"
        );
    }
}
