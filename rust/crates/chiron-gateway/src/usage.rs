//! 按认证用户 + 租户隔离的只读 token 用量存储抽象。
//!
//! 路由只依赖 [`UsageStore`]：SQLite 持久化实现见 [`crate::SqliteUsageStore`]。用量数据来自
//! `turns` 表中真实的 `input_tokens` / `output_tokens`（经 `sessions` 按 owner + tenant 限定
//! 作用域），不包含价格、币种、预算或任何估算值。
//!
//! 存储不可用（或作用域非法、数据损坏）时 [`UsageStore::try_usage`] 返回 `None`，路由必须
//! 返回 500，不能把故障伪装成全 0 的合法用量。

use crate::auth::AuthUser;

pub use chiron_store::{
    UsageDay, UsageModelBucket, UsageQuery, UsageStatusBucket, UsageSummary, UsageTotals,
};

/// 读取当前认证用户 + 租户的 token 用量。
///
/// 实现必须线程安全（会被 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
pub trait UsageStore: Send + Sync {
    /// 返回时间范围 `[query.from, query.to)` 内的真实用量；存储不可用或数据不可信时返回
    /// `None`（路由按 500 拒绝，绝不回退成 0/空数组）。没有数据时返回全 0 与空数组的摘要。
    fn try_usage(&self, user: &AuthUser, query: &UsageQuery) -> Option<UsageSummary>;
}
