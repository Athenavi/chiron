//! Notifications 页面（自包含 GPUI 页面实体 + 可无窗口测试的状态模型）。
//!
//! 数据只来自真实 [`ChironClient`]：`list_notifications` / `mark_notification_read` /
//! `mark_all_notifications_read` / `delete_notification` / `clear_read_notifications` /
//! `clear_all_notifications`。通知只能由系统事件产生（回合失败、启动恢复把遗留的 running
//! 回合标记为 failed），这里**没有**创建、推送或演示种子入口；删除单条与清空（已读 / 全部）
//! 都需要两步确认，成功后真实重新拉取列表；空态按真实结果诚实显示。未注入 client 时显示
//! “当前环境不支持通知”，不伪装成空列表。
//!
//! Shell 接入（见文件末尾 `Shell 接入`）：
//! - 用 `cx.new(|cx| NotificationsPage::new(client.clone(), palette, lang))` 创建实体，导航到
//!   Notifications 时把实体作为子元素渲染（`Render` 已实现）；主题/语言切换后调用
//!   `set_palette` / `set_lang`；
//! - 未读徽标读取 `page.read(cx).unread()`（或 [`notification_badge_text`]），并用
//!   `cx.observe(&page, ...)` 订阅变化重新渲染侧栏；删除/清空成功后页面通过 `cx.notify()`
//!   发布新的真实 `unread`，PageHost 现有 observer 会让侧栏徽标立即刷新；
//! - 首屏由页面自己在第一次渲染时加载；外部需要强制刷新时调用 `refresh(cx)`。
//!
//! 页面内自带 zh-CN / en-US / ar 文案小表（不改共享 `i18n.rs`），配色只消费 [`DshPalette`]
//! 与 DSH token，按钮/胶囊/徽标/图标复用 crate 内组件与线性图标。

use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, NOTIFICATION_KIND_TURN_FAILED, NOTIFICATION_KIND_TURN_INTERRUPTED,
    NotificationDeleteResult, NotificationItem, NotificationListResponse, NotificationReadResult,
    NotificationsReadAllResult,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Badge, BadgeTone, Button, ButtonSize, IconButton, Pill, apply_type, color, elevation_shadows,
};
use crate::dsh_theme::DshPalette;
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_4, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_24, DSH_TYPE_BODY, DSH_TYPE_CONTROL,
    DSH_TYPE_CONTROL_STRONG, DSH_TYPE_H1, DSH_TYPE_SMALL, DSH_TYPE_TITLE_M, DshElevationKind,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};

/// 页面向网关请求的每页通知条数（网关上限 100）。
pub const NOTIFICATION_PAGE_SIZE: u32 = 20;

/// 内容列最大宽度（与其它 DSH 设置/列表页的 860–960 列一致）。
const CONTENT_MAX_WIDTH: f32 = 860.0;
/// 空/错误态面板的最小高度，保证居中时不会贴边。
const STATE_PANEL_MIN_HEIGHT: f32 = 320.0;

/// 未读计数对应的导航徽标文案：0 不显示；超过 99 显示 `99+`。
///
/// Shell 也可以在 `page.read(cx).unread()` 上自行格式化。
pub fn notification_badge_text(unread: u64) -> Option<String> {
    if unread == 0 {
        None
    } else if unread > 99 {
        Some("99+".to_owned())
    } else {
        Some(unread.to_string())
    }
}

/// 通知列表的过滤条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationFilter {
    /// 全部通知。
    All,
    /// 只显示未读通知。
    Unread,
}

impl NotificationFilter {
    /// 全部过滤条件（展示顺序）。
    pub const ALL: [Self; 2] = [Self::All, Self::Unread];

    /// 是否只请求未读。
    pub const fn unread_only(self) -> bool {
        matches!(self, Self::Unread)
    }
}

/// 页面展示用的错误类别（由 [`ClientError`] 映射；不把原始错误文本直接当作文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationsError {
    /// 未登录、令牌失效或会话已退出（401 / 本地无令牌）。
    Unauthenticated,
    /// 当前角色没有通知权限（403）。
    Forbidden,
    /// 请求被拒绝（400 / 404 / 409 / 413 等）。
    InvalidRequest,
    /// 网关/存储/网络暂时不可用（5xx、传输失败、响应损坏）。
    Unavailable,
    /// 该环境或客户端实现不支持通知。
    Unsupported,
    /// 其它未分类错误。
    Unknown,
}

impl NotificationsError {
    /// 把 client 错误归类为页面可本地化的类别。
    pub fn from_client(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::HttpStatus { status, .. } => match *status {
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                400 | 404 | 409 | 413 | 422 => Self::InvalidRequest,
                500..=599 => Self::Unavailable,
                _ => Self::Unknown,
            },
            ClientError::Transport { .. }
            | ClientError::ResponseTooLarge { .. }
            | ClientError::InvalidResponse(_) => Self::Unavailable,
            ClientError::Config(_) => Self::Unknown,
        }
    }
}

/// 页面主状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationsPhase {
    /// 正在首次加载（尚无列表）。
    Loading,
    /// 列表已真实加载（可能为空）。
    Ready,
    /// 未认证：显示登录提示，不显示陈旧列表。
    Unauthenticated,
    /// 首次加载失败（可按错误类别重试）。
    Failed(NotificationsError),
}

/// Notifications 页面的全部可观察状态（无 GPUI 依赖，可在无窗口测试中断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationsState {
    /// 首屏状态。
    pub phase: NotificationsPhase,
    /// 当前过滤条件。
    pub filter: NotificationFilter,
    /// 已加载的通知（按服务端顺序：新的在前）。
    pub items: Vec<NotificationItem>,
    /// 当前过滤条件下的通知总数（服务端）。
    pub total: u64,
    /// 当前用户 + 租户的全部未读数（服务端；不受过滤条件影响）。
    pub unread: u64,
    /// 下一页的 offset（= 已从服务端消费的当前过滤结果条数）。
    pub next_offset: u32,
    /// 服务端是否还有下一页。
    pub has_more: bool,
    /// 是否有一个列表请求在途（首屏/刷新/过滤切换）。
    pub loading: bool,
    /// 是否有一个“加载更多”请求在途。
    pub loading_more: bool,
    /// 正在标记已读的单条通知 id。
    pub marking: Option<String>,
    /// 是否正在“全部标为已读”。
    pub marking_all: bool,
    /// 等待确认删除的单条通知 id（两步确认的第一步；不发起网络请求）。
    pub pending_delete: Option<String>,
    /// 等待确认清空的类别（两步确认的第一步；不发起网络请求）。
    pub pending_clear: Option<NotificationClearTarget>,
    /// 正在删除的单条通知 id。
    pub deleting: Option<String>,
    /// 正在清空的类别。
    pub clearing: Option<NotificationClearTarget>,
    /// 非致命动作失败（列表仍在），直到下一次成功动作或刷新。
    pub action_error: Option<NotificationsError>,
}

impl NotificationsState {
    fn new() -> Self {
        Self {
            phase: NotificationsPhase::Loading,
            filter: NotificationFilter::All,
            items: Vec::new(),
            total: 0,
            unread: 0,
            next_offset: 0,
            has_more: false,
            loading: false,
            loading_more: false,
            marking: None,
            marking_all: false,
            pending_delete: None,
            pending_clear: None,
            deleting: None,
            clearing: None,
            action_error: None,
        }
    }

    /// 是否有任何列表或已读动作在途（用于禁用会冲突的按钮）。
    pub fn busy(&self) -> bool {
        self.loading
            || self.loading_more
            || self.marking.is_some()
            || self.marking_all
            || self.deleting.is_some()
            || self.clearing.is_some()
    }
}

/// 一次列表请求的计划；调用方按 `limit` / `offset` / `unread_only` 调用真实 client，
/// 再把结果交给 [`NotificationsModel::apply_list`]。
///
/// `generation` 与 `reset` 是模型内部的过期响应守卫：切换过滤/刷新后旧请求的结果会被忽略。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListNotificationsRequest {
    /// 每页条数。
    pub limit: u32,
    /// 请求的 offset。
    pub offset: u32,
    /// 是否只请求未读。
    pub unread_only: bool,
    generation: u64,
    reset: bool,
}

impl ListNotificationsRequest {
    /// 该请求对应的过滤条件（由 `unread_only` 推导）。
    pub fn filter(&self) -> NotificationFilter {
        if self.unread_only {
            NotificationFilter::Unread
        } else {
            NotificationFilter::All
        }
    }

    /// 是否是第一页/刷新请求（`false` 表示“加载更多”）。
    pub fn is_reset(&self) -> bool {
        self.reset
    }
}

/// 一次“标为已读”动作的请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkReadRequest {
    /// 要标记的通知 id。
    pub notification_id: String,
}

/// 清空通知的范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationClearTarget {
    /// 只清空已读通知（未读保持不变）。
    Read,
    /// 清空全部通知（含未读；不可恢复，调用前必须让用户明确确认）。
    All,
}

/// 一次“删除单条通知”的请求（在用户完成确认后由 [`NotificationsModel::begin_delete`] 返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteNotificationRequest {
    /// 要删除的通知 id。
    pub notification_id: String,
}

/// 一次“清空通知”的请求（在用户完成确认后由 [`NotificationsModel::begin_clear`] 返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClearNotificationsRequest {
    /// 清空范围。
    pub target: NotificationClearTarget,
}

/// Notifications 状态机：把真实 client 结果应用到页面状态，并拦截过期/冲突响应。
///
/// 该类型不依赖 GPUI，页面实体（[`NotificationsPage`]）和无窗口测试都使用它；所有 client
/// 调用都由调用方用返回的请求参数执行，再交给对应的 `apply_*` 方法。
#[derive(Debug, Clone)]
pub struct NotificationsModel {
    state: NotificationsState,
    generation: u64,
}

impl Default for NotificationsModel {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationsModel {
    /// 初始状态：`Loading`、过滤 `All`、空列表。
    pub fn new() -> Self {
        Self {
            state: NotificationsState::new(),
            generation: 0,
        }
    }

    /// 当前状态。
    pub fn state(&self) -> &NotificationsState {
        &self.state
    }

    /// 没有可用 client 时标记为“不支持”，不伪造空列表。
    pub fn mark_unavailable(&mut self) {
        self.state.phase = NotificationsPhase::Failed(NotificationsError::Unsupported);
        self.state.loading = false;
        self.state.loading_more = false;
        self.state.marking = None;
        self.state.marking_all = false;
        self.state.pending_delete = None;
        self.state.pending_clear = None;
        self.state.deleting = None;
        self.state.clearing = None;
        self.state.action_error = None;
    }

    fn busy_with_action(&self) -> bool {
        self.state.marking.is_some()
            || self.state.marking_all
            || self.state.deleting.is_some()
            || self.state.clearing.is_some()
    }

    fn clear_pending(&mut self) {
        self.state.pending_delete = None;
        self.state.pending_clear = None;
    }

    fn request(&self, offset: u32, reset: bool) -> ListNotificationsRequest {
        ListNotificationsRequest {
            limit: NOTIFICATION_PAGE_SIZE,
            offset,
            unread_only: self.state.filter.unread_only(),
            generation: self.generation,
            reset,
        }
    }

    fn begin_loading(&mut self) {
        self.state.items.clear();
        self.state.total = 0;
        self.state.next_offset = 0;
        self.state.has_more = false;
        self.state.loading = true;
        self.state.loading_more = false;
        self.state.phase = NotificationsPhase::Loading;
        self.state.action_error = None;
    }

    /// 开始加载/刷新列表（offset 0）。在途请求、加载更多或已读动作期间返回 `None`。
    ///
    /// 如果已有 `Ready` 列表，刷新期间仍保留旧列表可见，结果成功后整体替换。
    pub fn begin_refresh(&mut self) -> Option<ListNotificationsRequest> {
        if self.state.loading || self.state.loading_more || self.busy_with_action() {
            return None;
        }
        self.clear_pending();
        self.generation = self.generation.wrapping_add(1);
        self.state.loading = true;
        self.state.action_error = None;
        if self.state.phase != NotificationsPhase::Ready || self.state.items.is_empty() {
            self.state.phase = NotificationsPhase::Loading;
        }
        Some(self.request(0, true))
    }

    /// 切换过滤条件并丢弃旧列表；相同条件、已读动作进行中时返回 `None`。
    ///
    /// 切换会推进代数，任何仍在途的旧列表响应随后都会被 [`apply_list`](Self::apply_list)
    /// 忽略。返回的请求已经带有新过滤条件与 offset 0。
    pub fn begin_filter(&mut self, filter: NotificationFilter) -> Option<ListNotificationsRequest> {
        if filter == self.state.filter || self.busy_with_action() {
            return None;
        }
        self.clear_pending();
        self.state.filter = filter;
        self.generation = self.generation.wrapping_add(1);
        self.begin_loading();
        Some(self.request(0, true))
    }

    /// 开始加载下一页。仅在 `Ready`、没有在途动作且服务端还有更多时返回请求。
    pub fn begin_load_more(&mut self) -> Option<ListNotificationsRequest> {
        if self.state.phase != NotificationsPhase::Ready
            || self.state.loading
            || self.state.loading_more
            || !self.state.has_more
            || self.busy_with_action()
        {
            return None;
        }
        self.clear_pending();
        self.state.loading_more = true;
        self.state.action_error = None;
        Some(self.request(self.state.next_offset, false))
    }

    /// 应用列表请求结果；过期代数的响应返回 `false` 且不改变状态。
    ///
    /// - `reset` 请求成功后替换列表；`load_more` 追加并按 id 去重；
    /// - 失败时：未认证会清空页面并进入 `Unauthenticated`；首屏/空列表失败进入 `Failed`；
    ///   已有列表时的刷新/加载更多失败只记录 `action_error`，不丢弃已加载数据。
    pub fn apply_list(
        &mut self,
        request: &ListNotificationsRequest,
        outcome: Result<NotificationListResponse, ClientError>,
    ) -> bool {
        if request.generation != self.generation {
            return false;
        }
        if request.reset {
            self.state.loading = false;
        } else {
            self.state.loading_more = false;
        }
        match outcome {
            Ok(page) => {
                let received = page.items.len() as u64;
                let next_offset = if request.reset {
                    u32::try_from(received).unwrap_or(u32::MAX)
                } else {
                    request
                        .offset
                        .saturating_add(u32::try_from(received).unwrap_or(u32::MAX))
                };
                if request.reset {
                    let mut items: Vec<NotificationItem> = Vec::with_capacity(page.items.len());
                    for item in page.items {
                        if !items.iter().any(|existing| existing.id == item.id) {
                            items.push(item);
                        }
                    }
                    self.state.items = items;
                } else {
                    for item in page.items {
                        if !self
                            .state
                            .items
                            .iter()
                            .any(|existing| existing.id == item.id)
                        {
                            self.state.items.push(item);
                        }
                    }
                }
                self.state.total = page.total;
                self.state.unread = page.unread;
                self.state.next_offset = next_offset;
                self.state.has_more = received > 0 && u64::from(next_offset) < page.total;
                self.state.phase = NotificationsPhase::Ready;
                self.state.action_error = None;
                self.clear_pending();
            }
            Err(error) => {
                let mapped = NotificationsError::from_client(&error);
                if mapped == NotificationsError::Unauthenticated {
                    self.enter_unauthenticated();
                } else if self.state.items.is_empty() {
                    self.state.phase = NotificationsPhase::Failed(mapped);
                } else {
                    self.state.action_error = Some(mapped);
                }
            }
        }
        true
    }

    /// 开始标记一条未读通知；仅 `Ready`、空闲且该条当前确实未读时返回请求。
    pub fn begin_mark_read(&mut self, notification_id: &str) -> Option<MarkReadRequest> {
        if self.state.phase != NotificationsPhase::Ready
            || self.state.loading
            || self.state.loading_more
            || self.busy_with_action()
        {
            return None;
        }
        let is_unread = self
            .state
            .items
            .iter()
            .any(|item| item.id == notification_id && item.is_unread());
        if !is_unread {
            return None;
        }
        self.clear_pending();
        self.state.marking = Some(notification_id.to_owned());
        self.state.action_error = None;
        Some(MarkReadRequest {
            notification_id: notification_id.to_owned(),
        })
    }

    /// 开始“全部标为已读”；仅在有真实未读、`Ready` 且空闲时返回 `true`。
    pub fn begin_mark_all(&mut self) -> bool {
        if self.state.phase != NotificationsPhase::Ready
            || self.state.loading
            || self.state.loading_more
            || self.busy_with_action()
            || self.state.unread == 0
        {
            return false;
        }
        self.clear_pending();
        self.state.marking_all = true;
        self.state.action_error = None;
        true
    }

    /// 应用单条已读结果：更新真实未读数与 `read_at`；“未读”过滤下移除该条。
    ///
    /// 失败时保留列表并记录 `action_error`（未认证除外）；不会把失败显示成已读。
    pub fn apply_mark_read(&mut self, outcome: Result<NotificationReadResult, ClientError>) {
        self.state.marking = None;
        match outcome {
            Ok(result) => {
                self.state.unread = result.unread;
                self.state.action_error = None;
                let read_at = result.notification.read_at;
                let id = result.notification.id;
                let mut removed = false;
                if let Some(index) = self.state.items.iter().position(|item| item.id == id) {
                    if self.state.filter.unread_only() {
                        self.state.items.remove(index);
                        self.state.total = self.state.total.saturating_sub(1);
                        self.state.next_offset = self.state.next_offset.saturating_sub(1);
                        removed = true;
                    } else {
                        self.state.items[index].read_at = read_at;
                    }
                }
                if removed {
                    self.state.has_more =
                        self.state.has_more && u64::from(self.state.next_offset) < self.state.total;
                }
            }
            Err(error) => self.apply_action_error(&error),
        }
    }

    /// 应用“全部标为已读”结果：更新真实未读数与本地 `read_at`；“未读”过滤下清空列表。
    pub fn apply_mark_all(&mut self, outcome: Result<NotificationsReadAllResult, ClientError>) {
        self.state.marking_all = false;
        match outcome {
            Ok(result) => {
                self.state.unread = result.unread;
                self.state.action_error = None;
                if self.state.filter.unread_only() {
                    self.state.items.clear();
                    self.state.total = 0;
                    self.state.next_offset = 0;
                    self.state.has_more = false;
                } else {
                    for item in &mut self.state.items {
                        if item.read_at.is_none() {
                            item.read_at = Some(result.read_at);
                        }
                    }
                }
            }
            Err(error) => self.apply_action_error(&error),
        }
    }

    /// 用户第一次点击“删除”时的准备步骤：只记录待确认 id，不发起网络请求。
    ///
    /// 仅在 `Ready`、空闲且该条仍在当前列表中时返回 `true`。会清掉另一个待确认动作与旧错误。
    pub fn request_delete(&mut self, notification_id: &str) -> bool {
        if self.state.phase != NotificationsPhase::Ready || self.state.busy() {
            return false;
        }
        if !self
            .state
            .items
            .iter()
            .any(|item| item.id == notification_id)
        {
            return false;
        }
        self.state.pending_clear = None;
        self.state.pending_delete = Some(notification_id.to_owned());
        self.state.action_error = None;
        true
    }

    /// 用户确认删除后的开始步骤：返回真正发起 `delete_notification` 的请求。
    ///
    /// 必须先用 [`request_delete`](Self::request_delete) 进入待确认状态；未确认、确认的是另一个
    /// id、动作在途或该条已不在列表中时返回 `None`（不会发送删除）。成功后清掉待确认状态并
    /// 设置 `deleting`，直到 [`apply_delete`](Self::apply_delete) 收到结果。
    pub fn begin_delete(&mut self, notification_id: &str) -> Option<DeleteNotificationRequest> {
        if self.state.phase != NotificationsPhase::Ready || self.state.busy() {
            return None;
        }
        if self.state.pending_delete.as_deref() != Some(notification_id) {
            return None;
        }
        if !self
            .state
            .items
            .iter()
            .any(|item| item.id == notification_id)
        {
            self.clear_pending();
            return None;
        }
        self.clear_pending();
        self.state.deleting = Some(notification_id.to_owned());
        self.state.action_error = None;
        Some(DeleteNotificationRequest {
            notification_id: notification_id.to_owned(),
        })
    }

    /// 用户第一次点击“清空已读 / 清空全部”时的准备步骤：只记录待确认类别，不发起网络请求。
    pub fn request_clear(&mut self, target: NotificationClearTarget) -> bool {
        if self.state.phase != NotificationsPhase::Ready || self.state.busy() {
            return false;
        }
        self.state.pending_delete = None;
        self.state.pending_clear = Some(target);
        self.state.action_error = None;
        true
    }

    /// 用户确认清空后的开始步骤：返回真正发起 `clear_read_notifications` /
    /// `clear_all_notifications` 的请求。
    ///
    /// 必须先用 [`request_clear`](Self::request_clear) 确认同一类别；否则返回 `None`。
    pub fn begin_clear(
        &mut self,
        target: NotificationClearTarget,
    ) -> Option<ClearNotificationsRequest> {
        if self.state.phase != NotificationsPhase::Ready || self.state.busy() {
            return None;
        }
        if self.state.pending_clear != Some(target) {
            return None;
        }
        self.clear_pending();
        self.state.clearing = Some(target);
        self.state.action_error = None;
        Some(ClearNotificationsRequest { target })
    }

    /// 取消尚未确认的删除 / 清空（不发起任何网络请求，也不改列表数据）。
    pub fn cancel_pending(&mut self) {
        self.clear_pending();
    }

    /// 待确认删除的通知 id。
    pub fn pending_delete(&self) -> Option<&str> {
        self.state.pending_delete.as_deref()
    }

    /// 待确认清空的类别。
    pub fn pending_clear(&self) -> Option<NotificationClearTarget> {
        self.state.pending_clear
    }

    /// 正在删除的通知 id。
    pub fn deleting(&self) -> Option<&str> {
        self.state.deleting.as_deref()
    }

    /// 正在清空的类别。
    pub fn clearing(&self) -> Option<NotificationClearTarget> {
        self.state.clearing
    }

    /// 应用删除结果：用服务端返回的真实未读数 / 总数更新状态并移除已删除条目。
    ///
    /// 失败时保留列表、不伪造删除成功，记录 `action_error`（401 进入未认证）；页面随后应真实
    /// 重新拉取列表以与服务端重新对齐。
    pub fn apply_delete(&mut self, outcome: Result<NotificationDeleteResult, ClientError>) {
        let id = self.state.deleting.take();
        match outcome {
            Ok(result) => {
                self.state.unread = result.unread;
                self.state.total = result.total;
                self.state.action_error = None;
                if let Some(id) = id
                    && let Some(index) = self.state.items.iter().position(|item| item.id == id)
                {
                    self.state.items.remove(index);
                }
                self.state.next_offset = self.state.next_offset.saturating_sub(1);
                self.state.has_more =
                    self.state.has_more && u64::from(self.state.next_offset) < self.state.total;
            }
            Err(error) => self.apply_action_error(&error),
        }
    }

    /// 应用清空结果：用服务端返回的真实计数更新状态，并按类别更新本地列表。
    ///
    /// - `Read`：只移除已读条目；未读过滤下未读集合不变；
    /// - `All`：列表清空，未读与总数归零。
    ///
    /// 失败时保留列表并记录错误；页面随后应真实重新拉取列表。
    pub fn apply_clear(
        &mut self,
        target: NotificationClearTarget,
        outcome: Result<NotificationDeleteResult, ClientError>,
    ) {
        self.state.clearing = None;
        match outcome {
            Ok(result) => {
                self.state.unread = result.unread;
                self.state.total = result.total;
                self.state.action_error = None;
                match target {
                    NotificationClearTarget::Read => {
                        if self.state.filter == NotificationFilter::All {
                            self.state.items.retain(|item| item.is_unread());
                            self.state.next_offset =
                                self.state.next_offset.min(self.state.items.len() as u32);
                        }
                        self.state.has_more = self.state.has_more
                            && u64::from(self.state.next_offset) < self.state.total;
                    }
                    NotificationClearTarget::All => {
                        self.state.items.clear();
                        self.state.total = 0;
                        self.state.unread = 0;
                        self.state.next_offset = 0;
                        self.state.has_more = false;
                    }
                }
            }
            Err(error) => self.apply_action_error(&error),
        }
    }

    fn apply_action_error(&mut self, error: &ClientError) {
        let mapped = NotificationsError::from_client(error);
        if mapped == NotificationsError::Unauthenticated {
            self.enter_unauthenticated();
        } else {
            self.state.action_error = Some(mapped);
        }
    }

    fn enter_unauthenticated(&mut self) {
        self.state.phase = NotificationsPhase::Unauthenticated;
        self.state.loading = false;
        self.state.loading_more = false;
        self.state.marking = None;
        self.state.marking_all = false;
        self.state.pending_delete = None;
        self.state.pending_clear = None;
        self.state.deleting = None;
        self.state.clearing = None;
        self.state.items.clear();
        self.state.total = 0;
        self.state.unread = 0;
        self.state.next_offset = 0;
        self.state.has_more = false;
        self.state.action_error = None;
    }
}

/// 自包含的 Notifications 页面实体（实现 GPUI [`Render`]）。
///
/// 持有 client 与页面状态，首次渲染自动加载；所有按钮调用真实 client 方法。它不读取
/// `AppShell` 的私有字段，Shell 只需要提供 `client` / `DshPalette` / `Lang` 并嵌入渲染。
pub struct NotificationsPage {
    client: Option<Arc<dyn ChironClient>>,
    model: NotificationsModel,
    palette: DshPalette,
    lang: Lang,
    started: bool,
}

impl NotificationsPage {
    /// 创建页面状态；用 `cx.new(|cx| NotificationsPage::new(client, palette, lang))` 得到实体。
    ///
    /// `client` 为 `None` 时页面显示“不支持通知”，不会发出请求或伪造空列表。
    pub fn new(client: Option<Arc<dyn ChironClient>>, palette: DshPalette, lang: Lang) -> Self {
        let mut model = NotificationsModel::new();
        if client.is_none() {
            model.mark_unavailable();
        }
        Self {
            client,
            model,
            palette,
            lang,
            started: false,
        }
    }

    /// 当前页面状态（供测试与 Shell 读取）。
    pub fn state(&self) -> &NotificationsState {
        self.model.state()
    }

    /// 当前模型。
    pub fn model(&self) -> &NotificationsModel {
        &self.model
    }

    /// 真实未读数（来自最近一次服务端响应）。
    pub fn unread(&self) -> u64 {
        self.model.state().unread
    }

    /// 是否有未读通知。
    pub fn has_unread(&self) -> bool {
        self.unread() > 0
    }

    /// 侧栏徽标文案：0 为 `None`，否则为数字或 `99+`。
    pub fn unread_badge_label(&self) -> Option<String> {
        notification_badge_text(self.unread())
    }

    /// 当前主题色板。
    pub fn palette(&self) -> DshPalette {
        self.palette
    }

    /// 主题切换时由 Shell 调用，随后 `cx.notify()` 重绘。
    pub fn set_palette(&mut self, palette: DshPalette) {
        self.palette = palette;
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 语言切换时由 Shell 调用，随后 `cx.notify()` 重绘。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 重新加载当前过滤条件的第一页（例如 Shell 在回合结束后刷新未读徽标）。
    ///
    /// 在已有请求/动作进行中时是安全的空操作。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        match self.model.begin_refresh() {
            Some(request) => self.start_list(request, cx),
            None => cx.notify(),
        }
    }

    fn start_list(&mut self, request: ListNotificationsRequest, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = client
                .list_notifications(request.limit, request.offset, request.unread_only)
                .await;
            let _ = this.update(cx, |page, cx| {
                page.model.apply_list(&request, outcome);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_mark_read(&mut self, notification_id: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.model.begin_mark_read(notification_id) else {
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = client
                .mark_notification_read(&request.notification_id)
                .await;
            let _ = this.update(cx, |page, cx| {
                page.model.apply_mark_read(outcome);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_mark_all(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        if !self.model.begin_mark_all() {
            cx.notify();
            return;
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = client.mark_all_notifications_read().await;
            let _ = this.update(cx, |page, cx| {
                page.model.apply_mark_all(outcome);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_delete(&mut self, notification_id: &str, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.model.begin_delete(notification_id) else {
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = client.delete_notification(&request.notification_id).await;
            // 成功删除后真实重新拉取列表（以服务端为准）；404 说明已被其它客户端删除，也重新拉取
            // 对齐；其它错误保留当前列表与错误提示，不伪造成功。
            let resync = matches!(
                &outcome,
                Ok(_) | Err(ClientError::HttpStatus { status: 404, .. })
            );
            let _ = this.update(cx, |page, cx| {
                page.model.apply_delete(outcome);
                if resync && page.state().phase == NotificationsPhase::Ready {
                    page.refresh(cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn start_clear(&mut self, target: NotificationClearTarget, cx: &mut Context<Self>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(request) = self.model.begin_clear(target) else {
            cx.notify();
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = match request.target {
                NotificationClearTarget::Read => client.clear_read_notifications().await,
                NotificationClearTarget::All => client.clear_all_notifications().await,
            };
            let resync = outcome.is_ok();
            let _ = this.update(cx, |page, cx| {
                page.model.apply_clear(request.target, outcome);
                // 成功清空后用真实列表重新加载（可能立刻又有新的系统通知）；失败不重拉、不假成功。
                if resync && page.state().phase == NotificationsPhase::Ready {
                    page.refresh(cx);
                } else {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn select_filter(&mut self, filter: NotificationFilter, cx: &mut Context<Self>) {
        match self.model.begin_filter(filter) {
            Some(request) => self.start_list(request, cx),
            None => cx.notify(),
        }
    }

    fn on_retry(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    fn on_filter_all(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_filter(NotificationFilter::All, cx);
    }

    fn on_filter_unread(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_filter(NotificationFilter::Unread, cx);
    }

    fn on_load_more(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        match self.model.begin_load_more() {
            Some(request) => self.start_list(request, cx),
            None => cx.notify(),
        }
    }

    fn on_mark_all(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_mark_all(cx);
    }

    fn on_delete(&mut self, id: String, cx: &mut Context<Self>) {
        // 第一次点击只进入待确认；再次点击（或点击确认按钮）才调用真实 DELETE。
        if self.model.pending_delete() == Some(id.as_str()) {
            self.start_delete(&id, cx);
        } else {
            self.model.request_delete(&id);
            cx.notify();
        }
    }

    fn on_cancel_pending(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.model.cancel_pending();
        cx.notify();
    }

    fn on_clear_read(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.clear_click(NotificationClearTarget::Read, cx);
    }

    fn on_clear_all(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.clear_click(NotificationClearTarget::All, cx);
    }

    fn clear_click(&mut self, target: NotificationClearTarget, cx: &mut Context<Self>) {
        // 第一次点击只进入待确认；确认同一类别后才调用真实清空接口。
        if self.model.pending_clear() == Some(target) {
            self.start_clear(target, cx);
        } else {
            self.model.request_clear(target);
            cx.notify();
        }
    }

    fn header(&self, state: &NotificationsState, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_10))
                    .child(
                        apply_type(
                            div().min_w_0().text_color(color(palette.label.primary)),
                            DSH_TYPE_H1,
                        )
                        .child(copy(lang, CopyKey::Title)),
                    )
                    .when(state.unread > 0, |this| {
                        this.child(
                            Badge::new(
                                palette,
                                format!("{} {}", state.unread, copy(lang, CopyKey::UnreadSuffix)),
                            )
                            .tone(BadgeTone::Info)
                            .icon(IconKind::Bell),
                        )
                    }),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_BODY,
                )
                .child(copy(lang, CopyKey::Subtitle)),
            )
    }

    fn controls(&self, state: &NotificationsState, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let busy = state.busy();
        let ready = state.phase == NotificationsPhase::Ready;
        let pending_read = state.pending_clear == Some(NotificationClearTarget::Read);
        let pending_all = state.pending_clear == Some(NotificationClearTarget::All);
        let clearing_read = state.clearing == Some(NotificationClearTarget::Read);
        let clearing_all = state.clearing == Some(NotificationClearTarget::All);
        div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .child(
                Pill::new(
                    "notifications.filter.all",
                    palette,
                    copy(lang, CopyKey::FilterAll),
                )
                .active(state.filter == NotificationFilter::All)
                .disabled(busy)
                .on_click(cx.listener(Self::on_filter_all)),
            )
            .child(
                Pill::new(
                    "notifications.filter.unread",
                    palette,
                    format!("{} ({})", copy(lang, CopyKey::FilterUnread), state.unread),
                )
                .active(state.filter == NotificationFilter::Unread)
                .disabled(busy)
                .on_click(cx.listener(Self::on_filter_unread)),
            )
            .child(div().flex_1())
            .child(
                Button::outline("notifications.mark-all-read", palette)
                    .label(copy(lang, CopyKey::MarkAllRead))
                    .icon(IconKind::CheckCheck)
                    .size(ButtonSize::Sm)
                    .disabled(busy || !ready || state.unread == 0)
                    .on_click(cx.listener(Self::on_mark_all)),
            )
            .child(
                Button::danger("notifications-clear-read", palette)
                    .label(if clearing_read {
                        copy(lang, CopyKey::Clearing)
                    } else if pending_read {
                        copy(lang, CopyKey::ConfirmClearRead)
                    } else {
                        copy(lang, CopyKey::ClearRead)
                    })
                    .icon(if clearing_read {
                        IconKind::Spinner
                    } else {
                        IconKind::Trash
                    })
                    .size(ButtonSize::Sm)
                    .disabled(busy || !ready)
                    .accessibility_id("notifications-clear-read")
                    .on_click(cx.listener(Self::on_clear_read)),
            )
            .when(pending_read, |this| {
                this.child(
                    Button::ghost("notifications-clear-read-cancel", palette)
                        .label(copy(lang, CopyKey::Cancel))
                        .size(ButtonSize::Sm)
                        .disabled(busy)
                        .accessibility_id("notifications-clear-read-cancel")
                        .on_click(cx.listener(Self::on_cancel_pending)),
                )
            })
            .child(
                Button::danger("notifications-clear-all", palette)
                    .label(if clearing_all {
                        copy(lang, CopyKey::Clearing)
                    } else if pending_all {
                        copy(lang, CopyKey::ConfirmClearAll)
                    } else {
                        copy(lang, CopyKey::ClearAll)
                    })
                    .icon(if clearing_all {
                        IconKind::Spinner
                    } else {
                        IconKind::Trash
                    })
                    .size(ButtonSize::Sm)
                    .disabled(busy || !ready)
                    .accessibility_id("notifications-clear-all")
                    .on_click(cx.listener(Self::on_clear_all)),
            )
            .when(pending_all, |this| {
                this.child(
                    Button::ghost("notifications-clear-all-cancel", palette)
                        .label(copy(lang, CopyKey::Cancel))
                        .size(ButtonSize::Sm)
                        .disabled(busy)
                        .accessibility_id("notifications-clear-all-cancel")
                        .on_click(cx.listener(Self::on_cancel_pending)),
                )
            })
            .child(
                IconButton::new(
                    "notifications.refresh",
                    palette,
                    IconKind::Refresh,
                    copy(lang, CopyKey::Refresh),
                )
                .size(ButtonSize::Sm)
                .disabled(
                    busy || matches!(state.phase, NotificationsPhase::Loading)
                        || matches!(state.phase, NotificationsPhase::Unauthenticated),
                )
                .on_click(cx.listener(Self::on_retry)),
            )
    }

    fn state_panel(
        &self,
        icon: IconKind,
        title: &'static str,
        body: &'static str,
        show_retry: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .v_flex()
            .w_full()
            .flex_1()
            .min_h(px(STATE_PANEL_MIN_HEIGHT))
            .items_center()
            .justify_center()
            .gap(px(DSH_SPACE_12))
            .p(px(DSH_SPACE_24))
            .child(
                div()
                    .size(px(44.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(icon)
                            .size(22.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .max_w(px(460.0))
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_M,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .max_w(px(460.0))
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_BODY,
                )
                .child(body),
            )
            .when(show_retry, |this| {
                this.child(
                    Button::primary("notifications.retry", palette)
                        .label(copy(lang, CopyKey::Retry))
                        .icon(IconKind::Refresh)
                        .size(ButtonSize::Sm)
                        .on_click(cx.listener(Self::on_retry)),
                )
            })
    }

    fn action_banner(&self, error: NotificationsError, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_LG))
            .bg(color(palette.bg.layer_2))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .child(
                Icon::new(IconKind::TriangleAlert)
                    .size(16.0)
                    .color(color(palette.accessible.warning)),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.warning)),
                    DSH_TYPE_SMALL,
                )
                .child(error_message(lang, error)),
            )
    }

    fn notification_card(
        &self,
        item: &NotificationItem,
        state: &NotificationsState,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let palette = self.palette;
        let lang = self.lang;
        let unread = item.is_unread();
        let (icon, title, body) = notification_copy(lang, &item.kind);
        let action_busy = state.busy();
        let is_marking = state.marking.as_deref() == Some(item.id.as_str());
        let is_deleting = state.deleting.as_deref() == Some(item.id.as_str());
        let pending_delete = state.pending_delete.as_deref() == Some(item.id.as_str());
        let mark_id = item.id.clone();
        let delete_id = item.id.clone();
        let confirm_id = item.id.clone();
        let border = if unread {
            palette.border.l3
        } else {
            palette.border.l2
        };
        div()
            .id(format!("notification.{}", item.id))
            .accessibility_id(format!("notification.{}", item.id))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .p(px(DSH_SPACE_16))
            .rounded(px(DSH_RADIUS_XL))
            .bg(color(palette.bg.layer_2))
            .shadow(elevation_shadows(palette, DshElevationKind::Panel, border))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_start()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .flex_none()
                            .mt(px(1.0))
                            .child(Icon::new(icon).size(16.0).color(color(if unread {
                                palette.state.business_primary
                            } else {
                                palette.label.tertiary
                            }))),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(if unread {
                                    palette.label.primary
                                } else {
                                    palette.label.secondary
                                })),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(title),
                    )
                    .when(unread, |this| {
                        this.child(
                            div()
                                .id(format!("notification.unread-dot.{}", item.id))
                                .flex_none()
                                .mt(px(6.0))
                                .size(px(6.0))
                                .rounded_full()
                                .bg(color(palette.state.business_primary))
                                .accessibility_id(format!("notification.unread-dot.{}", item.id)),
                        )
                    }),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(if unread {
                            palette.label.secondary
                        } else {
                            palette.label.tertiary
                        })),
                    DSH_TYPE_CONTROL,
                )
                .child(body),
            )
            .when_some(
                item.detail
                    .as_deref()
                    .filter(|detail| !detail.trim().is_empty()),
                |this, detail| {
                    this.child(
                        apply_type(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(format!("{}{detail}", copy(lang, CopyKey::DetailPrefix))),
                    )
                },
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(format!(
                            "{} {} · {}",
                            copy(lang, CopyKey::SessionRef),
                            item.session_id,
                            format_utc_ms(item.created_at)
                        )),
                    )
                    .when(unread, |this| {
                        this.child(
                            Button::outline(format!("notification.read.{}", item.id), palette)
                                .label(if is_marking {
                                    copy(lang, CopyKey::Marking)
                                } else {
                                    copy(lang, CopyKey::MarkRead)
                                })
                                .icon(IconKind::Check)
                                .size(ButtonSize::Sm)
                                .disabled(action_busy)
                                .on_click(cx.listener(move |page, _, _, cx| {
                                    page.start_mark_read(&mark_id, cx);
                                })),
                        )
                    })
                    .when(pending_delete, |this| {
                        this.child(
                            Button::danger("notifications-delete", palette)
                                .label(copy(lang, CopyKey::ConfirmDelete))
                                .icon(IconKind::Trash)
                                .size(ButtonSize::Sm)
                                .disabled(action_busy)
                                .accessibility_id("notifications-delete")
                                .on_click(cx.listener(move |page, _, _, cx| {
                                    page.on_delete(confirm_id.clone(), cx);
                                })),
                        )
                        .child(
                            Button::ghost("notifications-delete-cancel", palette)
                                .label(copy(lang, CopyKey::Cancel))
                                .size(ButtonSize::Sm)
                                .disabled(action_busy)
                                .accessibility_id("notifications-delete-cancel")
                                .on_click(cx.listener(Self::on_cancel_pending)),
                        )
                    })
                    .when(!pending_delete, |this| {
                        this.child(
                            Button::ghost(format!("notifications-delete-{}", item.id), palette)
                                .label(if is_deleting {
                                    copy(lang, CopyKey::Deleting)
                                } else {
                                    copy(lang, CopyKey::Delete)
                                })
                                .icon(if is_deleting {
                                    IconKind::Spinner
                                } else {
                                    IconKind::Trash
                                })
                                .size(ButtonSize::Sm)
                                .disabled(action_busy)
                                .accessibility_id(format!("notifications-delete-{}", item.id))
                                .on_click(cx.listener(move |page, _, _, cx| {
                                    page.on_delete(delete_id.clone(), cx);
                                })),
                        )
                    }),
            )
    }

    fn ready_body(&self, state: &NotificationsState, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.lang;
        if state.items.is_empty() {
            let (title, body) = if state.filter.unread_only() {
                (CopyKey::EmptyUnreadTitle, CopyKey::EmptyUnreadBody)
            } else {
                (CopyKey::EmptyAllTitle, CopyKey::EmptyAllBody)
            };
            return self
                .state_panel(IconKind::Bell, title.text(lang), body.text(lang), false, cx)
                .into_any_element();
        }
        let mut list = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_12));
        if let Some(error) = state.action_error {
            list = list.child(self.action_banner(error, cx));
        }
        for item in &state.items {
            list = list.child(self.notification_card(item, state, cx));
        }
        if state.has_more {
            list = list.child(
                div()
                    .flex_row_dir(cx)
                    .w_full()
                    .justify_center()
                    .pt(px(DSH_SPACE_4))
                    .child(
                        Button::outline("notifications.load-more", palette)
                            .label(if state.loading_more {
                                copy(lang, CopyKey::LoadingMore)
                            } else {
                                copy(lang, CopyKey::LoadMore)
                            })
                            .icon(if state.loading_more {
                                IconKind::Spinner
                            } else {
                                IconKind::ChevronDown
                            })
                            .size(ButtonSize::Sm)
                            .disabled(state.busy())
                            .on_click(cx.listener(Self::on_load_more)),
                    ),
            );
        } else {
            list = list.child(
                div()
                    .flex_row_dir(cx)
                    .w_full()
                    .justify_center()
                    .pt(px(DSH_SPACE_4))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.tertiary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(copy(lang, CopyKey::AllShown)),
                    ),
            );
        }
        list.into_any_element()
    }

    fn body(&self, state: &NotificationsState, cx: &mut Context<Self>) -> AnyElement {
        let lang = self.lang;
        match &state.phase {
            NotificationsPhase::Loading => self
                .state_panel(
                    IconKind::Spinner,
                    copy(lang, CopyKey::Title),
                    copy(lang, CopyKey::Loading),
                    false,
                    cx,
                )
                .into_any_element(),
            NotificationsPhase::Unauthenticated => self
                .state_panel(
                    IconKind::User,
                    copy(lang, CopyKey::UnauthenticatedTitle),
                    copy(lang, CopyKey::UnauthenticatedBody),
                    true,
                    cx,
                )
                .into_any_element(),
            NotificationsPhase::Failed(error) => self
                .state_panel(
                    error_icon(*error),
                    copy(lang, CopyKey::ErrorTitle),
                    error_message(lang, *error),
                    *error != NotificationsError::Unsupported,
                    cx,
                )
                .into_any_element(),
            NotificationsPhase::Ready => self.ready_body(state, cx),
        }
    }
}

impl Render for NotificationsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 首屏只加载一次；重试/刷新由按钮显式触发。
        if self.client.is_some() && !self.started {
            self.started = true;
            if let Some(request) = self.model.begin_refresh() {
                self.start_list(request, cx);
            }
        }
        let palette = self.palette;
        let state = self.model.state().clone();
        div()
            .id("notifications-page")
            .accessibility_id("notifications-page")
            .v_flex()
            .items_center()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(CONTENT_MAX_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_16))
                    .px(px(DSH_SPACE_24))
                    .pt(px(28.0))
                    .pb(px(DSH_SPACE_24))
                    .child(self.header(&state, cx))
                    .child(self.controls(&state, cx))
                    .child(self.body(&state, cx)),
            )
    }
}

/// 错误类别对应的线性图标。
fn error_icon(error: NotificationsError) -> IconKind {
    match error {
        NotificationsError::Unauthenticated => IconKind::User,
        NotificationsError::Forbidden => IconKind::CircleX,
        NotificationsError::InvalidRequest => IconKind::CircleAlert,
        NotificationsError::Unavailable => IconKind::TriangleAlert,
        NotificationsError::Unsupported => IconKind::Info,
        NotificationsError::Unknown => IconKind::CircleHelp,
    }
}

/// 通知 kind 对应的（图标、标题 key、正文 key）；未知 kind 使用诚实的通用系统通知文案。
fn notification_copy(lang: Lang, kind: &str) -> (IconKind, &'static str, &'static str) {
    match kind {
        NOTIFICATION_KIND_TURN_FAILED => (
            IconKind::TriangleAlert,
            CopyKey::KindTurnFailedTitle.text(lang),
            CopyKey::KindTurnFailedBody.text(lang),
        ),
        NOTIFICATION_KIND_TURN_INTERRUPTED => (
            IconKind::Clock,
            CopyKey::KindTurnInterruptedTitle.text(lang),
            CopyKey::KindTurnInterruptedBody.text(lang),
        ),
        _ => (
            IconKind::Bell,
            CopyKey::KindUnknownTitle.text(lang),
            CopyKey::KindUnknownBody.text(lang),
        ),
    }
}

/// 错误类别的本地化文案。
fn error_message(lang: Lang, error: NotificationsError) -> &'static str {
    match error {
        NotificationsError::Unauthenticated => CopyKey::UnauthenticatedBody.text(lang),
        NotificationsError::Forbidden => CopyKey::ErrorForbidden.text(lang),
        NotificationsError::InvalidRequest => CopyKey::ErrorInvalid.text(lang),
        NotificationsError::Unavailable => CopyKey::ErrorUnavailable.text(lang),
        NotificationsError::Unsupported => CopyKey::ErrorUnsupported.text(lang),
        NotificationsError::Unknown => CopyKey::ErrorUnknown.text(lang),
    }
}

/// 把 Unix 毫秒格式化为 UTC `YYYY-MM-DD HH:MM UTC`（不引入额外时间库；支持负时间戳）。
fn format_utc_ms(ms: i64) -> String {
    let total_seconds = ms.div_euclid(1000);
    let days = total_seconds.div_euclid(86_400);
    let seconds_of_day = total_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// 自 1970-01-01 起的天数 → (年, 月, 日)，采用 Howard Hinnant 的 civil-from-days 算法。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { y + 1 } else { y }, month as u32, day as u32)
}

/// 页面内 zh-CN / en-US / ar 文案 key（不改共享 `i18n.rs`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyKey {
    Title,
    Subtitle,
    FilterAll,
    FilterUnread,
    UnreadSuffix,
    MarkAllRead,
    Refresh,
    Retry,
    Loading,
    LoadMore,
    LoadingMore,
    AllShown,
    EmptyAllTitle,
    EmptyAllBody,
    EmptyUnreadTitle,
    EmptyUnreadBody,
    ErrorTitle,
    ErrorForbidden,
    ErrorInvalid,
    ErrorUnavailable,
    ErrorUnsupported,
    ErrorUnknown,
    UnauthenticatedTitle,
    UnauthenticatedBody,
    MarkRead,
    Marking,
    Delete,
    ConfirmDelete,
    Deleting,
    ClearRead,
    ConfirmClearRead,
    ClearAll,
    ConfirmClearAll,
    Clearing,
    Cancel,
    KindTurnFailedTitle,
    KindTurnFailedBody,
    KindTurnInterruptedTitle,
    KindTurnInterruptedBody,
    KindUnknownTitle,
    KindUnknownBody,
    DetailPrefix,
    SessionRef,
}

impl CopyKey {
    #[cfg(test)]
    const ALL: &'static [Self] = &[
        Self::Title,
        Self::Subtitle,
        Self::FilterAll,
        Self::FilterUnread,
        Self::UnreadSuffix,
        Self::MarkAllRead,
        Self::Refresh,
        Self::Retry,
        Self::Loading,
        Self::LoadMore,
        Self::LoadingMore,
        Self::AllShown,
        Self::EmptyAllTitle,
        Self::EmptyAllBody,
        Self::EmptyUnreadTitle,
        Self::EmptyUnreadBody,
        Self::ErrorTitle,
        Self::ErrorForbidden,
        Self::ErrorInvalid,
        Self::ErrorUnavailable,
        Self::ErrorUnsupported,
        Self::ErrorUnknown,
        Self::UnauthenticatedTitle,
        Self::UnauthenticatedBody,
        Self::MarkRead,
        Self::Marking,
        Self::Delete,
        Self::ConfirmDelete,
        Self::Deleting,
        Self::ClearRead,
        Self::ConfirmClearRead,
        Self::ClearAll,
        Self::ConfirmClearAll,
        Self::Clearing,
        Self::Cancel,
        Self::KindTurnFailedTitle,
        Self::KindTurnFailedBody,
        Self::KindTurnInterruptedTitle,
        Self::KindTurnInterruptedBody,
        Self::KindUnknownTitle,
        Self::KindUnknownBody,
        Self::DetailPrefix,
        Self::SessionRef,
    ];

    fn text(self, lang: Lang) -> &'static str {
        match (self, lang) {
            (Self::Title, Lang::ZhCn) => "通知",
            (Self::Title, Lang::EnUs) => "Notifications",
            (Self::Title, Lang::Ar) => "الإشعارات",
            (Self::Subtitle, Lang::ZhCn) => "关于失败或被中断回合的系统通知。",
            (Self::Subtitle, Lang::EnUs) => {
                "System notifications about failed or interrupted turns."
            }
            (Self::Subtitle, Lang::Ar) => "إشعارات النظام حول الأدوار الفاشلة أو المنقطعة.",
            (Self::FilterAll, Lang::ZhCn) => "全部",
            (Self::FilterAll, Lang::EnUs) => "All",
            (Self::FilterAll, Lang::Ar) => "الكل",
            (Self::FilterUnread, Lang::ZhCn) => "未读",
            (Self::FilterUnread, Lang::EnUs) => "Unread",
            (Self::FilterUnread, Lang::Ar) => "غير المقروءة",
            (Self::UnreadSuffix, Lang::ZhCn) => "未读",
            (Self::UnreadSuffix, Lang::EnUs) => "unread",
            (Self::UnreadSuffix, Lang::Ar) => "غير مقروء",
            (Self::MarkAllRead, Lang::ZhCn) => "全部标为已读",
            (Self::MarkAllRead, Lang::EnUs) => "Mark all as read",
            (Self::MarkAllRead, Lang::Ar) => "تحديد الكل كمقروء",
            (Self::Refresh, Lang::ZhCn) => "刷新",
            (Self::Refresh, Lang::EnUs) => "Refresh",
            (Self::Refresh, Lang::Ar) => "تحديث",
            (Self::Retry, Lang::ZhCn) => "重试",
            (Self::Retry, Lang::EnUs) => "Retry",
            (Self::Retry, Lang::Ar) => "إعادة المحاولة",
            (Self::Loading, Lang::ZhCn) => "正在加载通知…",
            (Self::Loading, Lang::EnUs) => "Loading notifications…",
            (Self::Loading, Lang::Ar) => "جارٍ تحميل الإشعارات…",
            (Self::LoadMore, Lang::ZhCn) => "加载更多",
            (Self::LoadMore, Lang::EnUs) => "Load more",
            (Self::LoadMore, Lang::Ar) => "تحميل المزيد",
            (Self::LoadingMore, Lang::ZhCn) => "正在加载…",
            (Self::LoadingMore, Lang::EnUs) => "Loading…",
            (Self::LoadingMore, Lang::Ar) => "جارٍ التحميل…",
            (Self::AllShown, Lang::ZhCn) => "已显示全部通知",
            (Self::AllShown, Lang::EnUs) => "All notifications shown",
            (Self::AllShown, Lang::Ar) => "تم عرض جميع الإشعارات",
            (Self::EmptyAllTitle, Lang::ZhCn) => "还没有通知",
            (Self::EmptyAllTitle, Lang::EnUs) => "No notifications yet",
            (Self::EmptyAllTitle, Lang::Ar) => "لا توجد إشعارات بعد",
            (Self::EmptyAllBody, Lang::ZhCn) => "当回合失败或被中断时，系统会在这里通知你。",
            (Self::EmptyAllBody, Lang::EnUs) => {
                "When a turn fails or is interrupted, the system will notify you here."
            }
            (Self::EmptyAllBody, Lang::Ar) => "عند فشل دور أو انقطاعه، سيُعلمك النظام هنا.",
            (Self::EmptyUnreadTitle, Lang::ZhCn) => "没有未读通知",
            (Self::EmptyUnreadTitle, Lang::EnUs) => "You're all caught up",
            (Self::EmptyUnreadTitle, Lang::Ar) => "لا توجد إشعارات غير مقروءة",
            (Self::EmptyUnreadBody, Lang::ZhCn) => "所有系统通知都已读。",
            (Self::EmptyUnreadBody, Lang::EnUs) => "All system notifications have been read.",
            (Self::EmptyUnreadBody, Lang::Ar) => "تمت قراءة جميع إشعارات النظام.",
            (Self::ErrorTitle, Lang::ZhCn) => "无法加载通知",
            (Self::ErrorTitle, Lang::EnUs) => "Couldn't load notifications",
            (Self::ErrorTitle, Lang::Ar) => "تعذّر تحميل الإشعارات",
            (Self::ErrorForbidden, Lang::ZhCn) => "当前账号没有查看通知的权限。",
            (Self::ErrorForbidden, Lang::EnUs) => {
                "This account doesn't have permission to view notifications."
            }
            (Self::ErrorForbidden, Lang::Ar) => "لا يملك هذا الحساب إذنًا لعرض الإشعارات.",
            (Self::ErrorInvalid, Lang::ZhCn) => "通知请求被服务端拒绝。",
            (Self::ErrorInvalid, Lang::EnUs) => "The gateway rejected the notification request.",
            (Self::ErrorInvalid, Lang::Ar) => "رفضت البوابة طلب الإشعارات.",
            (Self::ErrorUnavailable, Lang::ZhCn) => "通知服务暂时不可用，请稍后重试。",
            (Self::ErrorUnavailable, Lang::EnUs) => {
                "The notification service is temporarily unavailable. Please try again."
            }
            (Self::ErrorUnavailable, Lang::Ar) => "خدمة الإشعارات غير متاحة مؤقتًا. حاول مرة أخرى.",
            (Self::ErrorUnsupported, Lang::ZhCn) => "当前环境不支持通知。",
            (Self::ErrorUnsupported, Lang::EnUs) => {
                "Notifications aren't available in this environment."
            }
            (Self::ErrorUnsupported, Lang::Ar) => "الإشعارات غير متاحة في هذه البيئة.",
            (Self::ErrorUnknown, Lang::ZhCn) => "发生未知错误，请重试。",
            (Self::ErrorUnknown, Lang::EnUs) => "Something went wrong. Please try again.",
            (Self::ErrorUnknown, Lang::Ar) => "حدث خطأ غير متوقع. حاول مرة أخرى.",
            (Self::UnauthenticatedTitle, Lang::ZhCn) => "登录后查看通知",
            (Self::UnauthenticatedTitle, Lang::EnUs) => "Sign in to view notifications",
            (Self::UnauthenticatedTitle, Lang::Ar) => "سجّل الدخول لعرض الإشعارات",
            (Self::UnauthenticatedBody, Lang::ZhCn) => {
                "你的登录状态已失效或尚未登录，请重新登录后重试。"
            }
            (Self::UnauthenticatedBody, Lang::EnUs) => {
                "Your session is missing or expired. Sign in again, then retry."
            }
            (Self::UnauthenticatedBody, Lang::Ar) => {
                "جلستك غير موجودة أو منتهية. سجّل الدخول مرة أخرى ثم أعد المحاولة."
            }
            (Self::MarkRead, Lang::ZhCn) => "标为已读",
            (Self::MarkRead, Lang::EnUs) => "Mark as read",
            (Self::MarkRead, Lang::Ar) => "تحديد كمقروء",
            (Self::Marking, Lang::ZhCn) => "正在标记…",
            (Self::Marking, Lang::EnUs) => "Marking…",
            (Self::Marking, Lang::Ar) => "جارٍ التحديد…",
            (Self::Delete, Lang::ZhCn) => "删除",
            (Self::Delete, Lang::EnUs) => "Delete",
            (Self::Delete, Lang::Ar) => "حذف",
            (Self::ConfirmDelete, Lang::ZhCn) => "确认删除",
            (Self::ConfirmDelete, Lang::EnUs) => "Confirm delete",
            (Self::ConfirmDelete, Lang::Ar) => "تأكيد الحذف",
            (Self::Deleting, Lang::ZhCn) => "正在删除…",
            (Self::Deleting, Lang::EnUs) => "Deleting…",
            (Self::Deleting, Lang::Ar) => "جارٍ الحذف…",
            (Self::ClearRead, Lang::ZhCn) => "清空已读",
            (Self::ClearRead, Lang::EnUs) => "Clear read",
            (Self::ClearRead, Lang::Ar) => "مسح المقروء",
            (Self::ConfirmClearRead, Lang::ZhCn) => "确认清空已读",
            (Self::ConfirmClearRead, Lang::EnUs) => "Confirm clear read",
            (Self::ConfirmClearRead, Lang::Ar) => "تأكيد مسح المقروء",
            (Self::ClearAll, Lang::ZhCn) => "清空全部",
            (Self::ClearAll, Lang::EnUs) => "Clear all",
            (Self::ClearAll, Lang::Ar) => "مسح الكل",
            (Self::ConfirmClearAll, Lang::ZhCn) => "确认清空全部",
            (Self::ConfirmClearAll, Lang::EnUs) => "Confirm clear all",
            (Self::ConfirmClearAll, Lang::Ar) => "تأكيد مسح الكل",
            (Self::Clearing, Lang::ZhCn) => "正在清空…",
            (Self::Clearing, Lang::EnUs) => "Clearing…",
            (Self::Clearing, Lang::Ar) => "جارٍ المسح…",
            (Self::Cancel, Lang::ZhCn) => "取消",
            (Self::Cancel, Lang::EnUs) => "Cancel",
            (Self::Cancel, Lang::Ar) => "إلغاء",
            (Self::KindTurnFailedTitle, Lang::ZhCn) => "回合失败",
            (Self::KindTurnFailedTitle, Lang::EnUs) => "Turn failed",
            (Self::KindTurnFailedTitle, Lang::Ar) => "فشل الدور",
            (Self::KindTurnFailedBody, Lang::ZhCn) => "一个回合在运行中失败。",
            (Self::KindTurnFailedBody, Lang::EnUs) => "A turn failed while it was running.",
            (Self::KindTurnFailedBody, Lang::Ar) => "فشل دور أثناء تشغيله.",
            (Self::KindTurnInterruptedTitle, Lang::ZhCn) => "回合中断",
            (Self::KindTurnInterruptedTitle, Lang::EnUs) => "Turn interrupted",
            (Self::KindTurnInterruptedTitle, Lang::Ar) => "انقطع الدور",
            (Self::KindTurnInterruptedBody, Lang::ZhCn) => {
                "一个回合在完成前被中断（进程停止或重启）。"
            }
            (Self::KindTurnInterruptedBody, Lang::EnUs) => {
                "A turn was interrupted before it finished (the process stopped or restarted)."
            }
            (Self::KindTurnInterruptedBody, Lang::Ar) => {
                "انقطع دور قبل اكتماله (توقف العملية أو إعادة تشغيلها)."
            }
            (Self::KindUnknownTitle, Lang::ZhCn) => "系统通知",
            (Self::KindUnknownTitle, Lang::EnUs) => "System notification",
            (Self::KindUnknownTitle, Lang::Ar) => "إشعار نظام",
            (Self::KindUnknownBody, Lang::ZhCn) => "发生了一个系统事件。",
            (Self::KindUnknownBody, Lang::EnUs) => "A system event occurred.",
            (Self::KindUnknownBody, Lang::Ar) => "حدث حدث نظامي.",
            (Self::DetailPrefix, Lang::ZhCn) => "原因：",
            (Self::DetailPrefix, Lang::EnUs) => "Reason: ",
            (Self::DetailPrefix, Lang::Ar) => "السبب: ",
            (Self::SessionRef, Lang::ZhCn) => "会话",
            (Self::SessionRef, Lang::EnUs) => "Session",
            (Self::SessionRef, Lang::Ar) => "الجلسة",
        }
    }
}

/// 页面内文案查询（供本文件与测试使用）。
fn copy(lang: Lang, key: CopyKey) -> &'static str {
    key.text(lang)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use chiron_client::{
        AuthUser, ChironClient, ClientError, CreateSessionRequest, EventStream,
        MessageListResponse, MessageSummary, NOTIFICATION_KIND_TURN_FAILED,
        NOTIFICATION_KIND_TURN_INTERRUPTED, NotificationDeleteResult, NotificationItem,
        NotificationListResponse, NotificationReadResult, NotificationsReadAllResult,
        SessionListResponse, SessionSummary, TurnResult, UserPreferences,
    };

    use super::{
        CopyKey, NOTIFICATION_PAGE_SIZE, NotificationClearTarget, NotificationFilter,
        NotificationsError, NotificationsModel, NotificationsPage, NotificationsPhase, copy,
        error_message, format_utc_ms, notification_badge_text, notification_copy,
    };
    use crate::i18n::Lang;
    use crate::icons::IconKind;

    fn item(id: &str, kind: &str, read_at: Option<i64>) -> NotificationItem {
        NotificationItem {
            id: id.to_owned(),
            kind: kind.to_owned(),
            session_id: "sess_1".to_owned(),
            turn_id: format!("turn_{id}"),
            detail: Some("provider failed".to_owned()),
            read_at,
            created_at: 1_700_000_000_000,
        }
    }

    fn page(
        items: Vec<NotificationItem>,
        total: u64,
        unread: u64,
        offset: u32,
    ) -> NotificationListResponse {
        NotificationListResponse {
            items,
            total,
            unread,
            limit: NOTIFICATION_PAGE_SIZE,
            offset,
        }
    }

    /// 最小 fake：只实现页面会用到的通知方法，其余方法明确不支持。
    struct FakeNotificationsClient {
        lists: Mutex<VecDeque<Result<NotificationListResponse, ClientError>>>,
        reads: Mutex<VecDeque<Result<NotificationReadResult, ClientError>>>,
        read_alls: Mutex<VecDeque<Result<NotificationsReadAllResult, ClientError>>>,
        deletes: Mutex<VecDeque<Result<NotificationDeleteResult, ClientError>>>,
        clear_reads: Mutex<VecDeque<Result<NotificationDeleteResult, ClientError>>>,
        clear_alls: Mutex<VecDeque<Result<NotificationDeleteResult, ClientError>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeNotificationsClient {
        fn new(
            lists: Vec<Result<NotificationListResponse, ClientError>>,
            reads: Vec<Result<NotificationReadResult, ClientError>>,
            read_alls: Vec<Result<NotificationsReadAllResult, ClientError>>,
        ) -> Self {
            Self {
                lists: Mutex::new(lists.into()),
                reads: Mutex::new(reads.into()),
                read_alls: Mutex::new(read_alls.into()),
                deletes: Mutex::new(VecDeque::new()),
                clear_reads: Mutex::new(VecDeque::new()),
                clear_alls: Mutex::new(VecDeque::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn with_mutations(
            lists: Vec<Result<NotificationListResponse, ClientError>>,
            reads: Vec<Result<NotificationReadResult, ClientError>>,
            read_alls: Vec<Result<NotificationsReadAllResult, ClientError>>,
            deletes: Vec<Result<NotificationDeleteResult, ClientError>>,
            clear_reads: Vec<Result<NotificationDeleteResult, ClientError>>,
            clear_alls: Vec<Result<NotificationDeleteResult, ClientError>>,
        ) -> Self {
            let fake = Self::new(lists, reads, read_alls);
            *fake.deletes.lock().expect("deletes lock") = deletes.into();
            *fake.clear_reads.lock().expect("clear reads lock") = clear_reads.into();
            *fake.clear_alls.lock().expect("clear alls lock") = clear_alls.into();
            fake
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("calls lock").clone()
        }

        fn push_call(&self, call: String) {
            self.calls.lock().expect("calls lock").push(call);
        }
    }

    fn unsupported<T>() -> Result<T, ClientError> {
        Err(ClientError::Unsupported(
            "not exercised by the notifications page test".to_owned(),
        ))
    }

    #[async_trait]
    impl ChironClient for FakeNotificationsClient {
        async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
            unsupported()
        }
        async fn login(&self, _: &str, _: &str) -> Result<AuthUser, ClientError> {
            unsupported()
        }
        async fn current_session(&self) -> Result<AuthUser, ClientError> {
            unsupported()
        }
        async fn logout(&self) -> Result<(), ClientError> {
            unsupported()
        }
        async fn list_sessions(&self, _: u32, _: u32) -> Result<SessionListResponse, ClientError> {
            unsupported()
        }
        async fn create_session(
            &self,
            _: &CreateSessionRequest,
        ) -> Result<SessionSummary, ClientError> {
            unsupported()
        }
        async fn get_session(&self, _: &str) -> Result<SessionSummary, ClientError> {
            unsupported()
        }
        async fn delete_session(&self, _: &str) -> Result<(), ClientError> {
            unsupported()
        }
        async fn rename_session(&self, _: &str, _: &str) -> Result<SessionSummary, ClientError> {
            unsupported()
        }
        async fn get_preferences(&self) -> Result<UserPreferences, ClientError> {
            unsupported()
        }
        async fn save_preferences(
            &self,
            _: &UserPreferences,
        ) -> Result<UserPreferences, ClientError> {
            unsupported()
        }
        async fn list_notifications(
            &self,
            limit: u32,
            offset: u32,
            unread_only: bool,
        ) -> Result<NotificationListResponse, ClientError> {
            self.push_call(format!("list:{limit}:{offset}:{unread_only}"));
            self.lists
                .lock()
                .expect("lists lock")
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted list".to_owned())))
        }
        async fn mark_notification_read(
            &self,
            notification_id: &str,
        ) -> Result<NotificationReadResult, ClientError> {
            self.push_call(format!("read:{notification_id}"));
            self.reads
                .lock()
                .expect("reads lock")
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted read".to_owned())))
        }
        async fn mark_all_notifications_read(
            &self,
        ) -> Result<NotificationsReadAllResult, ClientError> {
            self.push_call("read-all".to_owned());
            self.read_alls
                .lock()
                .expect("read alls lock")
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted read-all".to_owned())))
        }
        async fn delete_notification(
            &self,
            notification_id: &str,
        ) -> Result<NotificationDeleteResult, ClientError> {
            self.push_call(format!("delete:{notification_id}"));
            self.deletes
                .lock()
                .expect("deletes lock")
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted delete".to_owned())))
        }
        async fn clear_read_notifications(&self) -> Result<NotificationDeleteResult, ClientError> {
            self.push_call("clear-read".to_owned());
            self.clear_reads
                .lock()
                .expect("clear reads lock")
                .pop_front()
                .unwrap_or_else(|| {
                    Err(ClientError::Unsupported(
                        "no scripted clear-read".to_owned(),
                    ))
                })
        }
        async fn clear_all_notifications(&self) -> Result<NotificationDeleteResult, ClientError> {
            self.push_call("clear-all".to_owned());
            self.clear_alls
                .lock()
                .expect("clear alls lock")
                .pop_front()
                .unwrap_or_else(|| {
                    Err(ClientError::Unsupported("no scripted clear-all".to_owned()))
                })
        }
        async fn list_messages(&self, _: &str) -> Result<MessageListResponse, ClientError> {
            unsupported()
        }
        async fn send_message(&self, _: &str, _: &str) -> Result<MessageSummary, ClientError> {
            unsupported()
        }
        async fn run_turn(&self, _: &str) -> Result<TurnResult, ClientError> {
            unsupported()
        }
        async fn cancel_turn(&self, _: &str) -> Result<(), ClientError> {
            unsupported()
        }
        async fn respond_approval(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: Option<serde_json::Value>,
            _: Option<&str>,
        ) -> Result<(), ClientError> {
            unsupported()
        }
        async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
            unsupported()
        }
        async fn subscribe_events_for_session(&self, _: &str) -> Result<EventStream, ClientError> {
            unsupported()
        }
        fn is_authenticated(&self) -> bool {
            false
        }
    }

    fn status_error(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some("test error".to_owned()),
        }
    }

    /// 最小 fake 的通知方法不含真实等待：同步轮询一次即可拿到结果（UI crate 不依赖 tokio）。
    fn block_on_ready<F: std::future::Future>(future: F) -> F::Output {
        use std::pin::pin;
        use std::task::{Context, Poll};

        let mut future = pin!(future);
        let waker = futures_util::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("the fake notification client must resolve immediately"),
        }
    }

    fn ready_model_with_two_unread() -> NotificationsModel {
        let mut model = NotificationsModel::new();
        let request = model.begin_refresh().expect("refresh request");
        let loaded = model.apply_list(
            &request,
            Ok(page(
                vec![
                    item("n1", NOTIFICATION_KIND_TURN_FAILED, None),
                    item("n2", NOTIFICATION_KIND_TURN_INTERRUPTED, None),
                ],
                2,
                2,
                0,
            )),
        );
        assert!(loaded);
        assert_eq!(model.state().phase, NotificationsPhase::Ready);
        model
    }

    #[test]
    fn model_drives_real_client_calls_for_load_more_paging_filter_and_mark_actions() {
        let all_first = page(
            vec![
                item("n1", NOTIFICATION_KIND_TURN_FAILED, None),
                item("n2", NOTIFICATION_KIND_TURN_INTERRUPTED, None),
            ],
            3,
            3,
            0,
        );
        let all_second = page(
            vec![item("n3", NOTIFICATION_KIND_TURN_FAILED, None)],
            3,
            3,
            2,
        );
        let unread_first = page(
            vec![item("n1", NOTIFICATION_KIND_TURN_FAILED, None)],
            2,
            2,
            0,
        );
        let unread_second = page(
            vec![item("n2", NOTIFICATION_KIND_TURN_INTERRUPTED, None)],
            2,
            2,
            1,
        );
        let fake = FakeNotificationsClient::new(
            vec![
                Ok(all_first),
                Ok(all_second),
                Ok(unread_first),
                Ok(unread_second),
            ],
            vec![Ok(NotificationReadResult {
                notification: item("n1", NOTIFICATION_KIND_TURN_FAILED, Some(111)),
                unread: 2,
            })],
            vec![Ok(NotificationsReadAllResult {
                updated: 2,
                unread: 0,
                read_at: 222,
            })],
        );
        let mut model = NotificationsModel::new();
        assert_eq!(model.state().phase, NotificationsPhase::Loading);

        // 首屏：真实调用 list_notifications(limit=20, offset=0, unread_only=false)。
        let first = model.begin_refresh().expect("first request");
        assert_eq!(first.limit, NOTIFICATION_PAGE_SIZE);
        assert_eq!(first.offset, 0);
        assert!(!first.unread_only);
        assert!(first.is_reset());
        let outcome =
            block_on_ready(fake.list_notifications(first.limit, first.offset, first.unread_only));
        assert!(model.apply_list(&first, outcome));
        let state = model.state();
        assert_eq!(state.phase, NotificationsPhase::Ready);
        assert_eq!(state.filter, NotificationFilter::All);
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.total, 3);
        assert_eq!(state.unread, 3);
        assert_eq!(state.next_offset, 2);
        assert!(state.has_more);
        assert!(state.items[0].is_unread());

        // 加载更多：offset 前进到 2，追加去重。
        let more = model.begin_load_more().expect("load more request");
        assert_eq!(more.offset, 2);
        assert!(model.state().loading_more);
        assert!(
            model.begin_refresh().is_none(),
            "refresh waits for load-more"
        );
        let outcome =
            block_on_ready(fake.list_notifications(more.limit, more.offset, more.unread_only));
        assert!(model.apply_list(&more, outcome));
        let state = model.state();
        assert_eq!(state.items.len(), 3);
        assert_eq!(state.next_offset, 3);
        assert!(!state.has_more, "offset reached total");
        assert!(!state.loading_more);
        assert!(model.begin_load_more().is_none());

        // 标记单条已读：真实调用并更新未读数/read_at；All 过滤下条目保留。
        let read = model.begin_mark_read("n1").expect("mark read request");
        assert_eq!(read.notification_id, "n1");
        assert!(!model.begin_mark_all(), "no concurrent actions");
        let outcome = block_on_ready(fake.mark_notification_read(&read.notification_id));
        model.apply_mark_read(outcome);
        let state = model.state();
        assert_eq!(state.unread, 2);
        assert_eq!(state.marking, None);
        assert_eq!(
            state
                .items
                .iter()
                .find(|item| item.id == "n1")
                .and_then(|item| item.read_at),
            Some(111)
        );
        assert!(model.begin_mark_read("n1").is_none(), "already read");
        assert!(model.begin_mark_read("unknown").is_none());

        // 过滤切换到未读：发起 unread=true 的第一页请求。
        let unread = model
            .begin_filter(NotificationFilter::Unread)
            .expect("filter request");
        assert!(unread.unread_only);
        assert_eq!(unread.offset, 0);
        assert_eq!(model.state().phase, NotificationsPhase::Loading);
        let outcome = block_on_ready(fake.list_notifications(
            unread.limit,
            unread.offset,
            unread.unread_only,
        ));
        assert!(model.apply_list(&unread, outcome));
        let state = model.state();
        assert_eq!(state.filter, NotificationFilter::Unread);
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.total, 2);
        assert_eq!(state.unread, 2);
        assert!(state.has_more);

        // 未读过滤下加载剩余页，然后全部标为已读：条目清空、未读 0。
        let more_unread = model.begin_load_more().expect("second unread page");
        let outcome = block_on_ready(fake.list_notifications(
            more_unread.limit,
            more_unread.offset,
            more_unread.unread_only,
        ));
        assert!(model.apply_list(&more_unread, outcome));
        assert_eq!(model.state().items.len(), 2);
        assert!(model.begin_mark_all());
        assert!(model.begin_filter(NotificationFilter::All).is_none());
        let outcome = block_on_ready(fake.mark_all_notifications_read());
        model.apply_mark_all(outcome);
        let state = model.state();
        assert_eq!(state.unread, 0);
        assert!(state.items.is_empty());
        assert_eq!(state.total, 0);
        assert!(!state.has_more);
        assert!(!state.marking_all);
        assert!(!model.begin_mark_all(), "nothing left to mark");

        assert_eq!(
            fake.calls(),
            vec![
                "list:20:0:false",
                "list:20:2:false",
                "read:n1",
                "list:20:0:true",
                "list:20:1:true",
                "read-all",
            ]
        );
    }

    #[test]
    fn model_surfaces_loading_unauthenticated_failed_and_stale_responses() {
        // 403 → Failed(Forbidden)。
        let mut model = NotificationsModel::new();
        let request = model.begin_refresh().expect("request");
        assert!(model.state().loading);
        assert!(model.begin_refresh().is_none(), "no double refresh");
        assert!(model.apply_list(&request, Err(status_error(403, "forbidden"))));
        assert_eq!(
            model.state().phase,
            NotificationsPhase::Failed(NotificationsError::Forbidden)
        );
        assert!(!model.state().loading);

        // 401 → Unauthenticated（清空列表，不保留陈旧数据）。
        let request = model.begin_refresh().expect("retry request");
        assert_eq!(model.state().phase, NotificationsPhase::Loading);
        assert!(model.apply_list(
            &request,
            Err(ClientError::Unauthenticated("token expired".to_owned()))
        ));
        assert_eq!(model.state().phase, NotificationsPhase::Unauthenticated);
        assert!(model.state().items.is_empty());
        assert_eq!(model.state().unread, 0);

        // 重试成功 → Ready。
        let request = model.begin_refresh().expect("retry after login");
        assert!(model.apply_list(
            &request,
            Ok(page(
                vec![item("n1", NOTIFICATION_KIND_TURN_FAILED, None)],
                1,
                1,
                0
            ))
        ));
        assert_eq!(model.state().phase, NotificationsPhase::Ready);
        assert_eq!(model.state().unread, 1);

        // 刷新在途时切换过滤：旧代数的响应被丢弃，且不会清除 loading 状态。
        let stale = model.begin_refresh().expect("in-flight refresh");
        let fresh = model
            .begin_filter(NotificationFilter::Unread)
            .expect("filter change while a refresh is in flight");
        assert!(!model.apply_list(
            &stale,
            Ok(page(
                vec![item("stale", NOTIFICATION_KIND_TURN_FAILED, None)],
                1,
                1,
                0
            ))
        ));
        assert_eq!(model.state().phase, NotificationsPhase::Loading);
        assert!(model.state().loading);
        assert!(model.state().items.is_empty());
        assert!(model.apply_list(
            &fresh,
            Ok(page(
                vec![item("fresh", NOTIFICATION_KIND_TURN_FAILED, None)],
                1,
                1,
                0
            ))
        ));
        assert_eq!(model.state().phase, NotificationsPhase::Ready);
        assert_eq!(model.state().items[0].id, "fresh");

        // 加载更多失败：保留已有列表、记录非致命错误；重试成功后可继续。
        let mut model = NotificationsModel::new();
        let first = model.begin_refresh().expect("first page");
        assert!(model.apply_list(
            &first,
            Ok(page(
                vec![
                    item("n1", NOTIFICATION_KIND_TURN_FAILED, None),
                    item("n2", NOTIFICATION_KIND_TURN_INTERRUPTED, None),
                ],
                3,
                3,
                0,
            ))
        ));
        assert!(model.state().has_more);
        let mut extra = page(
            vec![item("n3", NOTIFICATION_KIND_TURN_FAILED, None)],
            3,
            3,
            2,
        );
        extra.limit = NOTIFICATION_PAGE_SIZE;
        let more = model.begin_load_more().expect("load more");
        assert_eq!(more.offset, 2);
        assert!(model.apply_list(&more, Err(status_error(500, "internal_error"))));
        assert_eq!(model.state().phase, NotificationsPhase::Ready);
        assert_eq!(model.state().items.len(), 2, "existing items stay visible");
        assert_eq!(
            model.state().action_error,
            Some(NotificationsError::Unavailable)
        );
        assert!(!model.state().loading_more);
        let more = model.begin_load_more().expect("retry load more");
        assert!(model.apply_list(&more, Ok(extra)));
        assert_eq!(model.state().items.len(), 3);
        assert!(!model.state().has_more);
        assert_eq!(model.state().action_error, None);

        // 错误映射覆盖 HTTP 401/403/400/500、传输错误、Unsupported 与未知响应。
        assert_eq!(
            NotificationsError::from_client(&status_error(401, "unauthorized")),
            NotificationsError::Unauthenticated
        );
        assert_eq!(
            NotificationsError::from_client(&status_error(403, "forbidden")),
            NotificationsError::Forbidden
        );
        assert_eq!(
            NotificationsError::from_client(&status_error(400, "bad_request")),
            NotificationsError::InvalidRequest
        );
        assert_eq!(
            NotificationsError::from_client(&status_error(404, "not_found")),
            NotificationsError::InvalidRequest
        );
        assert_eq!(
            NotificationsError::from_client(&status_error(500, "internal_error")),
            NotificationsError::Unavailable
        );
        assert_eq!(
            NotificationsError::from_client(&ClientError::Transport {
                kind: chiron_client::TransportErrorKind::Timeout,
                message: "timed out".to_owned(),
            }),
            NotificationsError::Unavailable
        );
        assert_eq!(
            NotificationsError::from_client(&ClientError::InvalidResponse("bad".to_owned())),
            NotificationsError::Unavailable
        );
        assert_eq!(
            NotificationsError::from_client(&ClientError::Unsupported("no".to_owned())),
            NotificationsError::Unsupported
        );
        assert_eq!(
            NotificationsError::from_client(&ClientError::Config("bad".to_owned())),
            NotificationsError::Unknown
        );
    }

    #[test]
    fn action_failures_never_fake_success_and_actions_are_serialized() {
        let mut model = ready_model_with_two_unread();

        // 单条已读失败（403）：标记状态复位、未读数不变、条目仍未读，并显示动作错误。
        model.begin_mark_read("n1").expect("mark read");
        assert!(model.state().marking.is_some());
        assert!(!model.begin_mark_all(), "mark-all waits for mark-read");
        assert!(
            model.begin_mark_read("n2").is_none(),
            "one action at a time"
        );
        assert!(
            model.begin_filter(NotificationFilter::Unread).is_none(),
            "filter waits for actions"
        );
        assert!(
            model.begin_load_more().is_none(),
            "load-more waits for actions"
        );
        model.apply_mark_read(Err(status_error(403, "forbidden")));
        let state = model.state();
        assert_eq!(state.marking, None);
        assert_eq!(state.action_error, Some(NotificationsError::Forbidden));
        assert_eq!(state.unread, 2);
        assert!(state.items.iter().all(NotificationItem::is_unread));
        assert_eq!(state.phase, NotificationsPhase::Ready);

        // 全部已读失败（500）：不清空列表，不把任何条目改为已读。
        assert!(model.begin_mark_all());
        assert!(model.begin_mark_read("n1").is_none());
        assert!(
            model.begin_filter(NotificationFilter::Unread).is_none(),
            "filter waits for mark-all"
        );
        model.apply_mark_all(Err(status_error(500, "internal_error")));
        let state = model.state();
        assert!(!state.marking_all);
        assert_eq!(state.action_error, Some(NotificationsError::Unavailable));
        assert_eq!(state.unread, 2);
        assert!(state.items.iter().all(NotificationItem::is_unread));

        // 重试成功：All 过滤下按服务端 readAt 更新本地条目。
        assert!(model.begin_mark_all());
        model.apply_mark_all(Ok(NotificationsReadAllResult {
            updated: 2,
            unread: 0,
            read_at: 999,
        }));
        let state = model.state();
        assert_eq!(state.unread, 0);
        assert_eq!(state.action_error, None);
        assert!(state.items.iter().all(|item| item.read_at == Some(999)));
        assert!(!model.begin_mark_all(), "no unread left");

        // 动作中遇到 401：进入未认证并清空列表。
        let mut model = ready_model_with_two_unread();
        model.begin_mark_read("n2").expect("mark read");
        model.apply_mark_read(Err(ClientError::Unauthenticated("expired".to_owned())));
        assert_eq!(model.state().phase, NotificationsPhase::Unauthenticated);
        assert!(model.state().items.is_empty());
        assert_eq!(model.state().unread, 0);

        // 缺少 client：显式 Unsupported 状态，而不是空列表。
        let mut model = NotificationsModel::new();
        model.mark_unavailable();
        assert_eq!(
            model.state().phase,
            NotificationsPhase::Failed(NotificationsError::Unsupported)
        );
        assert!(model.state().items.is_empty());
    }

    fn ready_model_with_mixed_items() -> NotificationsModel {
        let mut model = NotificationsModel::new();
        let request = model.begin_refresh().expect("refresh request");
        assert!(model.apply_list(
            &request,
            Ok(page(
                vec![
                    item("n1", NOTIFICATION_KIND_TURN_FAILED, None),
                    item("n2", NOTIFICATION_KIND_TURN_INTERRUPTED, Some(111)),
                    item("n3", NOTIFICATION_KIND_TURN_FAILED, None),
                ],
                3,
                2,
                0,
            ))
        ));
        assert_eq!(model.state().phase, NotificationsPhase::Ready);
        model
    }

    #[test]
    fn delete_requires_confirmation_and_reports_real_failure_or_success() {
        let mut model = ready_model_with_mixed_items();
        // 未确认不能删除；不存在的 id 不能进入待确认。
        assert!(model.begin_delete("n1").is_none());
        assert!(!model.request_delete("missing"));
        assert!(model.request_delete("n1"));
        assert_eq!(model.pending_delete(), Some("n1"));
        // 确认的是另一个 id 时不能开始；切换待确认不会发请求。
        assert!(model.begin_delete("n2").is_none());
        assert!(model.request_delete("n2"));
        assert_eq!(model.pending_delete(), Some("n2"));
        model.cancel_pending();
        assert_eq!(model.pending_delete(), None);
        assert!(model.begin_delete("n2").is_none());

        // 通过真实 trait 调用（fake）完成一次确认删除。
        let fake = FakeNotificationsClient::with_mutations(
            vec![],
            vec![],
            vec![],
            vec![
                Ok(NotificationDeleteResult {
                    deleted: 1,
                    unread: 2,
                    total: 2,
                }),
                Err(status_error(500, "internal_error")),
            ],
            vec![],
            vec![],
        );
        assert!(model.request_delete("n1"));
        let request = model.begin_delete("n1").expect("confirmed delete request");
        assert_eq!(request.notification_id, "n1");
        assert_eq!(model.state().pending_delete, None);
        assert_eq!(model.deleting(), Some("n1"));
        assert!(model.state().busy());
        // 删除在途时，刷新 / 过滤 / 加载更多 / 其它动作都被拦截。
        assert!(model.begin_refresh().is_none());
        assert!(model.begin_filter(NotificationFilter::Unread).is_none());
        assert!(model.begin_load_more().is_none());
        assert!(model.begin_mark_read("n3").is_none());
        assert!(!model.begin_mark_all());
        assert!(!model.request_clear(NotificationClearTarget::Read));
        assert!(!model.request_delete("n3"));
        let outcome = block_on_ready(fake.delete_notification(&request.notification_id));
        model.apply_delete(outcome);
        assert_eq!(model.deleting(), None);
        assert_eq!(model.state().unread, 2);
        assert_eq!(model.state().total, 2);
        assert_eq!(model.state().items.len(), 2);
        assert!(model.state().items.iter().all(|item| item.id != "n1"));
        assert_eq!(model.state().action_error, None);
        assert_eq!(model.state().phase, NotificationsPhase::Ready);

        // 失败不伪造成功：保留列表与未读数，记录错误并清除 busy。
        assert!(model.request_delete("n2"));
        let request = model.begin_delete("n2").expect("second confirmed delete");
        let outcome = block_on_ready(fake.delete_notification(&request.notification_id));
        model.apply_delete(outcome);
        assert_eq!(model.deleting(), None);
        assert_eq!(model.state().items.len(), 2);
        assert_eq!(model.state().unread, 2);
        assert_eq!(
            model.state().action_error,
            Some(NotificationsError::Unavailable)
        );
        assert!(model.state().items.iter().any(|item| item.id == "n2"));
        assert_eq!(fake.calls(), vec!["delete:n1", "delete:n2"]);
    }

    #[test]
    fn clear_read_and_clear_all_require_confirmation_and_update_state() {
        let mut model = ready_model_with_mixed_items();
        assert!(model.begin_clear(NotificationClearTarget::Read).is_none());
        assert!(model.request_clear(NotificationClearTarget::Read));
        assert_eq!(model.pending_clear(), Some(NotificationClearTarget::Read));
        assert_eq!(model.state().pending_delete, None);
        // 确认的类别不同 → 不能开始。
        assert!(model.begin_clear(NotificationClearTarget::All).is_none());
        // 新的待确认动作会替换旧的；request_delete 会清掉 pending_clear。
        assert!(model.request_clear(NotificationClearTarget::All));
        assert_eq!(model.pending_clear(), Some(NotificationClearTarget::All));
        assert!(model.request_delete("n1"));
        assert_eq!(model.pending_clear(), None);
        assert_eq!(model.pending_delete(), Some("n1"));
        model.cancel_pending();
        assert!(model.begin_delete("n1").is_none());
        assert!(model.begin_clear(NotificationClearTarget::All).is_none());

        let fake = FakeNotificationsClient::with_mutations(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![Ok(NotificationDeleteResult {
                deleted: 1,
                unread: 2,
                total: 2,
            })],
            vec![
                Err(status_error(500, "internal_error")),
                Ok(NotificationDeleteResult {
                    deleted: 2,
                    unread: 0,
                    total: 0,
                }),
            ],
        );
        // 清空已读：确认 -> 请求 -> 应用；All 过滤下只移除已读条目。
        assert!(model.request_clear(NotificationClearTarget::Read));
        let request = model
            .begin_clear(NotificationClearTarget::Read)
            .expect("confirmed clear-read");
        assert_eq!(request.target, NotificationClearTarget::Read);
        assert_eq!(model.pending_clear(), None);
        assert_eq!(model.clearing(), Some(NotificationClearTarget::Read));
        assert!(model.state().busy());
        assert!(model.begin_refresh().is_none());
        assert!(!model.request_delete("n3"));
        let outcome = block_on_ready(fake.clear_read_notifications());
        model.apply_clear(request.target, outcome);
        assert_eq!(model.clearing(), None);
        assert_eq!(model.state().unread, 2);
        assert_eq!(model.state().total, 2);
        assert_eq!(model.state().items.len(), 2);
        assert!(model.state().items.iter().all(NotificationItem::is_unread));
        assert!(model.state().items.iter().all(|item| item.id != "n2"));
        assert_eq!(model.state().action_error, None);

        // 清空全部失败（500）：不伪造清空，列表与未读数保留并显示错误。
        assert!(model.request_clear(NotificationClearTarget::All));
        let request = model
            .begin_clear(NotificationClearTarget::All)
            .expect("confirmed clear-all");
        let outcome = block_on_ready(fake.clear_all_notifications());
        model.apply_clear(request.target, outcome);
        assert_eq!(model.clearing(), None);
        assert_eq!(model.state().items.len(), 2);
        assert_eq!(model.state().unread, 2);
        assert_eq!(model.state().total, 2);
        assert_eq!(
            model.state().action_error,
            Some(NotificationsError::Unavailable)
        );

        // 重试清空全部成功：条目清空、未读与总数归零。
        assert!(model.request_clear(NotificationClearTarget::All));
        let request = model
            .begin_clear(NotificationClearTarget::All)
            .expect("retry clear-all");
        let outcome = block_on_ready(fake.clear_all_notifications());
        model.apply_clear(request.target, outcome);
        assert_eq!(model.clearing(), None);
        assert_eq!(model.state().unread, 0);
        assert_eq!(model.state().total, 0);
        assert!(model.state().items.is_empty());
        assert!(!model.state().has_more);
        assert_eq!(model.state().action_error, None);
        assert_eq!(fake.calls(), vec!["clear-read", "clear-all", "clear-all"]);
    }

    #[test]
    fn clear_read_under_unread_filter_keeps_unread_items_and_counts() {
        let mut model = ready_model_with_mixed_items();
        let unread_req = model
            .begin_filter(NotificationFilter::Unread)
            .expect("filter request");
        assert!(model.apply_list(
            &unread_req,
            Ok(page(
                vec![
                    item("n1", NOTIFICATION_KIND_TURN_FAILED, None),
                    item("n3", NOTIFICATION_KIND_TURN_FAILED, None),
                ],
                2,
                2,
                0,
            ))
        ));
        let fake = FakeNotificationsClient::with_mutations(
            vec![],
            vec![],
            vec![],
            vec![],
            vec![Ok(NotificationDeleteResult {
                deleted: 0,
                unread: 2,
                total: 2,
            })],
            vec![],
        );
        assert!(model.request_clear(NotificationClearTarget::Read));
        let request = model
            .begin_clear(NotificationClearTarget::Read)
            .expect("confirmed clear-read");
        let outcome = block_on_ready(fake.clear_read_notifications());
        model.apply_clear(request.target, outcome);
        assert_eq!(model.state().filter, NotificationFilter::Unread);
        assert_eq!(model.state().items.len(), 2);
        assert_eq!(model.state().total, 2);
        assert_eq!(model.state().unread, 2);
        assert!(!model.state().has_more);
        assert_eq!(model.state().action_error, None);
    }

    #[test]
    fn delete_and_clear_unauthenticated_clear_state_and_pending() {
        let mut model = ready_model_with_mixed_items();
        assert!(model.request_delete("n1"));
        let request = model.begin_delete("n1").expect("confirmed delete");
        assert_eq!(request.notification_id, "n1");
        model.apply_delete(Err(ClientError::Unauthenticated("expired".to_owned())));
        assert_eq!(model.state().phase, NotificationsPhase::Unauthenticated);
        assert!(model.state().items.is_empty());
        assert_eq!(model.state().unread, 0);
        assert_eq!(model.deleting(), None);
        assert_eq!(model.pending_delete(), None);
        assert_eq!(model.pending_clear(), None);

        let mut model = ready_model_with_mixed_items();
        assert!(model.request_clear(NotificationClearTarget::All));
        let request = model
            .begin_clear(NotificationClearTarget::All)
            .expect("confirmed clear-all");
        assert_eq!(request.target, NotificationClearTarget::All);
        model.apply_clear(
            NotificationClearTarget::All,
            Err(ClientError::Unauthenticated("expired".to_owned())),
        );
        assert_eq!(model.state().phase, NotificationsPhase::Unauthenticated);
        assert!(model.state().items.is_empty());
        assert_eq!(model.state().unread, 0);
        assert_eq!(model.clearing(), None);
        assert_eq!(model.pending_clear(), None);
    }

    #[test]
    fn page_exposes_badge_and_state_without_a_client() {
        let page = NotificationsPage::new(None, crate::dsh_theme::DSH_DARK.palette, Lang::ZhCn);
        assert_eq!(
            page.state().phase,
            NotificationsPhase::Failed(NotificationsError::Unsupported)
        );
        assert_eq!(page.unread(), 0);
        assert!(!page.has_unread());
        assert_eq!(page.unread_badge_label(), None);
        assert_eq!(notification_badge_text(0), None);
        assert_eq!(notification_badge_text(1).as_deref(), Some("1"));
        assert_eq!(notification_badge_text(99).as_deref(), Some("99"));
        assert_eq!(notification_badge_text(100).as_deref(), Some("99+"));
        assert_eq!(notification_badge_text(u64::MAX).as_deref(), Some("99+"));
    }

    #[test]
    fn local_copy_covers_zh_en_ar_without_empty_strings() {
        for key in CopyKey::ALL {
            let zh = key.text(Lang::ZhCn);
            let en = key.text(Lang::EnUs);
            let ar = key.text(Lang::Ar);
            assert!(!zh.trim().is_empty(), "{key:?} zh-CN is empty");
            assert!(!en.trim().is_empty(), "{key:?} en-US is empty");
            assert!(!ar.trim().is_empty(), "{key:?} ar is empty");
            assert_ne!(zh, en, "{key:?} must be localized, not copied from English");
            assert!(
                ar.chars().any(|ch| ('\u{0600}'..='\u{06FF}').contains(&ch)),
                "{key:?} ar must be Arabic script, got {ar:?}"
            );
            assert_eq!(copy(Lang::ZhCn, *key), zh);
        }
        assert_eq!(copy(Lang::ZhCn, CopyKey::Title), "通知");
        assert_eq!(copy(Lang::EnUs, CopyKey::Title), "Notifications");
        assert_eq!(copy(Lang::Ar, CopyKey::Title), "الإشعارات");

        let (icon, title, body) = notification_copy(Lang::ZhCn, NOTIFICATION_KIND_TURN_FAILED);
        assert_eq!(icon, IconKind::TriangleAlert);
        assert_eq!(title, "回合失败");
        assert_eq!(body, "一个回合在运行中失败。");
        let (icon, title, _) = notification_copy(Lang::EnUs, NOTIFICATION_KIND_TURN_INTERRUPTED);
        assert_eq!(icon, IconKind::Clock);
        assert_eq!(title, "Turn interrupted");
        let (icon, title, body) = notification_copy(Lang::Ar, "future_kind");
        assert_eq!(icon, IconKind::Bell);
        assert_eq!(title, "إشعار نظام");
        assert!(!body.is_empty());
        assert_eq!(
            error_message(Lang::EnUs, NotificationsError::Unavailable),
            "The notification service is temporarily unavailable. Please try again."
        );
        assert_eq!(
            error_message(Lang::ZhCn, NotificationsError::Forbidden),
            "当前账号没有查看通知的权限。"
        );
    }

    #[test]
    fn timestamps_are_formatted_in_utc() {
        assert_eq!(format_utc_ms(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_utc_ms(1_700_000_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(format_utc_ms(1_700_000_000_999), "2023-11-14 22:13 UTC");
        assert_eq!(format_utc_ms(86_400_000), "1970-01-02 00:00 UTC");
        assert_eq!(format_utc_ms(-1), "1969-12-31 23:59 UTC");
        assert_eq!(format_utc_ms(951_782_400_000), "2000-02-29 00:00 UTC");
    }
}
