//! 按认证用户 + 租户隔离的系统通知存储抽象。
//!
//! 通知只能由系统事件产生：`chiron-store` 在回合进入 `failed` 终态、以及启动恢复把遗留的
//! `running` 回合标记为 `failed` 时，于同一事务内为会话属主写入通知。网关暴露读取、单条
//! 已读、全部已读，以及只作用于当前用户 + 租户的删除单条 / 清空已读 / 清空全部；
//! **不提供**任何客户端创建 / 推送 / 演示接口，通知类型也由存储层的 CHECK 限制为
//! `turn_failed` 与 `turn_interrupted`。
//!
//! 作用域只来自已认证的 [`AuthUser::id`] + [`AuthUser::tenant_id`]，请求没有“指定用户/租户”
//! 的参数。存储未注入、不可用或数据损坏时方法返回 `None` / [`NotificationMarkOutcome::Unavailable`]，
//! 路由据此返回 500（fail-closed），绝不回退为空列表或假装已读。

use crate::auth::AuthUser;

pub use chiron_store::{
    NOTIFICATION_PAGE_MAX_LIMIT as MAX_NOTIFICATION_LIST_LIMIT, NotificationDeleteSummary,
    NotificationKind, NotificationPage, NotificationReadSummary, NotificationRecord,
};

/// 通知列表缺省每页条数（与网关其它分页列表保持一致）。
pub const DEFAULT_NOTIFICATION_LIST_LIMIT: u32 = 20;

/// 标记单条通知已读的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationMarkOutcome {
    /// 命中当前用户 + 租户的通知（已读时幂等返回首次的 `read_at`），附带最新未读数。
    Found {
        /// 命中并（必要时）标记为已读的通知。
        notification: NotificationRecord,
        /// 操作后该作用域的全部未读数。
        unread: u64,
    },
    /// 通知不存在或不属于当前用户 + 租户（不泄漏存在性）；路由返回 404。
    NotFound,
    /// 存储不可用或数据损坏；路由返回 500。
    Unavailable,
}

/// 删除单条通知的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationDeleteOutcome {
    /// 命中并删除当前用户 + 租户的通知，附带删除后的最新未读数与总数。
    Deleted(NotificationDeleteSummary),
    /// 通知不存在或不属于当前用户 + 租户（不泄漏存在性，也不产生删除）；路由返回 404。
    NotFound,
    /// 存储不可用；路由返回 500。
    Unavailable,
}

/// 读取与更新当前认证用户 + 租户的系统通知。
///
/// 实现必须线程安全（由 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
pub trait NotificationStore: Send + Sync {
    /// 分页列出通知；`None` 表示存储未注入 / 不可用（路由返回 500，不伪装成空列表）。
    ///
    /// `unread_only` 只过滤返回的条目与 `total`，返回值的 `unread` 始终是全部未读数。
    fn try_list(
        &self,
        user: &AuthUser,
        limit: u32,
        offset: u32,
        unread_only: bool,
    ) -> Option<NotificationPage>;

    /// 标记一条通知已读；未命中与存储故障必须区分开（404 与 500）。
    fn try_mark_read(&self, user: &AuthUser, notification_id: &str) -> NotificationMarkOutcome;

    /// 把当前用户 + 租户的全部未读通知标记为已读；`None` 表示存储未注入 / 不可用。
    fn try_mark_all_read(&self, user: &AuthUser) -> Option<NotificationReadSummary>;

    /// 删除一条通知；未命中与存储故障必须区分开（404 与 500）。
    fn try_delete_notification(
        &self,
        user: &AuthUser,
        notification_id: &str,
    ) -> NotificationDeleteOutcome;

    /// 清空当前用户 + 租户的已读通知（未读不受影响）；`None` 表示存储未注入 / 不可用。
    fn try_clear_read_notifications(&self, user: &AuthUser) -> Option<NotificationDeleteSummary>;

    /// 清空当前用户 + 租户的全部通知（已读与未读）；`None` 表示存储未注入 / 不可用。
    fn try_clear_all_notifications(&self, user: &AuthUser) -> Option<NotificationDeleteSummary>;
}
