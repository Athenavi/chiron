//! DSH 风格 Admin 页面（独立 GPUI 实体 + 无窗口状态控制器）。
//!
//! 本轮真实切片：
//! - **Users**：真实 `ChironClient::list_admin_users`（`GET /v1/admin/users?limit&offset&q=`）
//!   的搜索、分页与安全用户列表；每行展示真实角色徽标与注册时间。角色操作按钮调用真实
//!   `ChironClient::change_admin_user_role`（`PATCH /v1/admin/users/{id}`），成功显示真实
//!   “已更新且已审计”反馈并更新该行，失败按 400 / 403 / 404 / 409 / 500 展示真实原因；
//!   不做本地角色假切换。
//! - **Audit**：真实 `ChironClient::list_admin_audit`（`GET /v1/admin/audit?limit&offset=`）
//!   的分页列表（时间、操作者、动作、目标、脱敏详情）。每次成功修改角色后把审计标记为过期，
//!   再次进入 Audit 分区会自动重新读取。
//! - **门禁**：权限由 gateway 服务端真实校验。member / readonly 得到 403 时本页只显示
//!   “没有管理权限”状态，不显示搜索、角色按钮或任何可操作假控件；401 时页面发出
//!   [`AdminEvent::Unauthenticated`] 事件，由 Shell 切换到登录流程（本页不内嵌登录表单）。
//! - **未实现项**：Monitor / Queue / Cache / Diagnostics / 全局 Settings / Shares / Personas /
//!   DataStores / 备份导出 / 用户删除禁用邀请重置口令等只在页面底部以静态说明明确标注
//!   “尚未实现”，不渲染假图表、假指标或假按钮。Provider/模型由 Models 页管理、用量与
//!   账单位于 Billing 页，本页不重复宣称它们未实现。
//! - 文案使用页面内 `zh-CN` / `en-US` / `ar` 小表；颜色、字体、圆角、间距来自
//!   `DshPalette` / `dsh_tokens`；按钮、徽标、输入框复用共享 DSH 组件。所有横向行使用
//!   `.flex_row_dir(cx)` 以支持 `ar` 的 RTL 布局。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 真实 client；进入 Admin 页面时创建一次（或使用 Option<Entity<AdminPage>> 懒加载）：
//! let admin = cx.new(|_| AdminPage::new(client.clone(), theme_name, lang));
//! // 未认证事件：本页不内嵌登录表单，通知 Shell 切到登录流程。
//! let _sub = cx.subscribe(&admin, |_shell: &mut AppShell, _page, event: &AdminEvent, cx| {
//!     match event {
//!         AdminEvent::Unauthenticated => { /* 收起认证 UI / 切到登录页 */ }
//!     }
//!     cx.notify();
//! });
//! // 渲染：.child(admin.clone())
//! // 主题/语言切换后：
//! admin.update(cx, |page, cx| {
//!     let mut changed = page.set_theme(theme_name);
//!     changed |= page.set_lang(lang);
//!     if changed { cx.notify(); }
//! });
//! ```
//!
//! 页面不引用 `AppShell` 或 `shell::*` 的私有字段；桌面与 wasm 共用。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ADMIN_ASSIGNABLE_ROLES, ADMIN_ROLE_ADMIN, ADMIN_ROLE_LEGACY_USER, ADMIN_ROLE_MEMBER,
    ADMIN_ROLE_OWNER, ADMIN_ROLE_READONLY, AdminUser, AdminUserPage, AdminUserQuery, AuditPage,
    AuditQuery, ChironClient, ClientError, TransportErrorKind,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{Badge, BadgeTone, Button, ButtonSize, InputField, apply_type, color};
use crate::dsh_theme::{DshPalette as Palette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_24, DSH_SPACE_32, DSH_TYPE_BASE_16_STRONG,
    DSH_TYPE_CODE_SMALL, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_SMALL,
    DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// Admin 内容列最大宽度（与 DSH SettingsRoot 的内容列一致）。
const ADMIN_CONTENT_WIDTH: f32 = 960.0;
/// 状态卡片中的图标容器边长。
const ADMIN_STATE_ICON_SIZE: f32 = 40.0;
/// 用户 / 审计行最小高度。
const ADMIN_ROW_MIN_HEIGHT: f32 = 56.0;

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Admin 页面需要的异步 future 类型（native 要求 `Send`，wasm 不要求）。
#[cfg(not(target_arch = "wasm32"))]
pub type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Admin 页面需要的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type AdminFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Admin 页面的最小数据源：只暴露 gateway 已真实提供的三个能力。
///
/// 故意没有删除用户、聊天指标、诊断或设置等方法——这些后端能力尚不存在，页面不能伪装。
pub trait AdminSource: Send + Sync {
    /// `GET /v1/admin/users`：当前租户的安全用户分页。
    fn list_users(
        &self,
        query: AdminUserQuery,
    ) -> AdminFuture<'_, Result<AdminUserPage, ClientError>>;
    /// `PATCH /v1/admin/users/{id}`：修改角色（网关在同一事务写审计）。
    fn change_user_role(
        &self,
        user_id: String,
        role: String,
    ) -> AdminFuture<'_, Result<AdminUser, ClientError>>;
    /// `GET /v1/admin/audit`：当前租户的审计分页。
    fn list_audit(&self, query: AuditQuery) -> AdminFuture<'_, Result<AuditPage, ClientError>>;
}

/// 用真实 [`ChironClient`] 实现 [`AdminSource`]。
pub struct ClientAdminSource {
    client: Arc<dyn ChironClient>,
}

impl ClientAdminSource {
    /// 包装真实客户端。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl AdminSource for ClientAdminSource {
    fn list_users(
        &self,
        query: AdminUserQuery,
    ) -> AdminFuture<'_, Result<AdminUserPage, ClientError>> {
        Box::pin(async move { self.client.list_admin_users(&query).await })
    }

    fn change_user_role(
        &self,
        user_id: String,
        role: String,
    ) -> AdminFuture<'_, Result<AdminUser, ClientError>> {
        Box::pin(async move { self.client.change_admin_user_role(&user_id, &role).await })
    }

    fn list_audit(&self, query: AuditQuery) -> AdminFuture<'_, Result<AuditPage, ClientError>> {
        Box::pin(async move { self.client.list_admin_audit(&query).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientAdminSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误分类（只保留稳定类别与 HTTP 状态，不保存服务端自由文本）
// ---------------------------------------------------------------------------

/// 页面可展示的 Admin 请求错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminErrorKind {
    /// 客户端配置错误。
    Configuration,
    /// 无法连接网关。
    Network,
    /// 请求超时。
    Timeout,
    /// 未认证 / 401。
    Unauthenticated,
    /// 当前角色没有管理权限（403）。
    Forbidden,
    /// 请求参数或角色值非法（400 / 413 / 422）。
    BadRequest,
    /// 目标不存在或属于其他租户（404）。
    NotFound,
    /// 角色冲突：最后一个 owner 不能降级（409）。
    Conflict,
    /// 服务器 / 存储错误（5xx）。
    Server,
    /// 其他非成功 HTTP 状态。
    Http,
    /// 响应超过客户端上限。
    ResponseTooLarge,
    /// 成功响应但结构不符合契约。
    InvalidResponse,
    /// 当前客户端不支持该操作。
    Unsupported,
}

/// 脱敏后的错误；不保存 `ClientError` 的原始消息或错误码文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminError {
    /// 错误类别。
    pub kind: AdminErrorKind,
    /// 仅 HTTP 错误保留状态码。
    pub status: Option<u16>,
}

impl AdminError {
    /// 把客户端错误归类；丢弃原始消息。
    pub fn from_client(error: &ClientError) -> Self {
        let (kind, status) = match error {
            ClientError::Config(_) => (AdminErrorKind::Configuration, None),
            ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            } => (AdminErrorKind::Timeout, None),
            ClientError::Transport { .. } => (AdminErrorKind::Network, None),
            ClientError::HttpStatus { status, .. } => {
                let kind = match status {
                    401 => AdminErrorKind::Unauthenticated,
                    403 => AdminErrorKind::Forbidden,
                    400 | 413 | 422 => AdminErrorKind::BadRequest,
                    404 => AdminErrorKind::NotFound,
                    409 => AdminErrorKind::Conflict,
                    500..=599 => AdminErrorKind::Server,
                    _ => AdminErrorKind::Http,
                };
                (kind, Some(*status))
            }
            ClientError::ResponseTooLarge { .. } => (AdminErrorKind::ResponseTooLarge, None),
            ClientError::InvalidResponse(_) => (AdminErrorKind::InvalidResponse, None),
            ClientError::Unauthenticated(_) => (AdminErrorKind::Unauthenticated, None),
            ClientError::Unsupported(_) => (AdminErrorKind::Unsupported, None),
        };
        Self { kind, status }
    }

    /// 是否表示会话缺失 / 失效（401）。
    pub fn is_unauthenticated(&self) -> bool {
        self.kind == AdminErrorKind::Unauthenticated
    }

    /// 是否表示角色不足（403）。
    pub fn is_forbidden(&self) -> bool {
        self.kind == AdminErrorKind::Forbidden
    }
}

impl From<&ClientError> for AdminError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 页面状态与事件
// ---------------------------------------------------------------------------

/// Admin 页面分区。`ALL` 之外的 Monitor / Queue / Cache / Diagnostics 等尚未实现，只做静态说明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminSection {
    /// 租户用户列表、搜索、分页与角色修改。
    Users,
    /// 当前租户审计列表与分页。
    Audit,
}

impl AdminSection {
    /// 已实现的分区（顺序即 Tab 顺序）。
    pub const ALL: [AdminSection; 2] = [AdminSection::Users, AdminSection::Audit];

    /// 分区 Tab 的文案 key。
    pub fn label_key(self) -> AdminTextKey {
        match self {
            AdminSection::Users => AdminTextKey::TabUsers,
            AdminSection::Audit => AdminTextKey::TabAudit,
        }
    }
}

/// 一次异步加载 / 写入的阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminPhase<T> {
    /// 尚未开始。
    Idle,
    /// 进行中；旧数据不展示，避免把过期内容当成当前结果。
    Loading,
    /// 已取得真实结果。
    Ready(T),
    /// 失败（含 401 / 403）。
    Failed(AdminError),
}

impl<T> AdminPhase<T> {
    /// 真实结果（仅 Ready 时）。
    pub fn ready(&self) -> Option<&T> {
        match self {
            AdminPhase::Ready(value) => Some(value),
            _ => None,
        }
    }

    /// 失败原因（仅 Failed 时）。
    pub fn failure(&self) -> Option<&AdminError> {
        match self {
            AdminPhase::Failed(error) => Some(error),
            _ => None,
        }
    }

    /// 是否正在加载。
    pub fn is_loading(&self) -> bool {
        matches!(self, AdminPhase::Loading)
    }
}

/// 页面发往宿主的唯一事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminEvent {
    /// 任一请求收到 401；Shell 应切到登录流程。
    Unauthenticated,
}

/// 一次成功角色修改的回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChangeReceipt {
    /// 网关返回的更新后安全用户投影。
    pub user: AdminUser,
    /// 修改前角色（来自改前列表中该项的真实值）。
    pub previous_role: String,
}

// ---------------------------------------------------------------------------
// 无窗口状态控制器
// ---------------------------------------------------------------------------

/// Admin 页面状态机；不依赖 GPUI，可在无窗口测试中直接驱动。
pub struct AdminController {
    source: Arc<dyn AdminSource>,
    section: AdminSection,
    users_query: AdminUserQuery,
    users: AdminPhase<AdminUserPage>,
    users_epoch: u64,
    audit_query: AuditQuery,
    audit: AdminPhase<AuditPage>,
    audit_epoch: u64,
    audit_stale: bool,
    role_change: AdminPhase<RoleChangeReceipt>,
    pending_role: Option<String>,
    role_epoch: u64,
}

impl AdminController {
    /// 创建空闲控制器；在调用 `begin_*` 前不会发出请求。
    pub fn new(source: Arc<dyn AdminSource>) -> Self {
        Self {
            source,
            section: AdminSection::Users,
            users_query: AdminUserQuery::new(),
            users: AdminPhase::Idle,
            users_epoch: 0,
            audit_query: AuditQuery::new(),
            audit: AdminPhase::Idle,
            audit_epoch: 0,
            audit_stale: false,
            role_change: AdminPhase::Idle,
            pending_role: None,
            role_epoch: 0,
        }
    }

    /// 数据源。
    pub fn source(&self) -> &Arc<dyn AdminSource> {
        &self.source
    }

    /// 当前分区。
    pub fn section(&self) -> AdminSection {
        self.section
    }

    /// 切换分区；返回是否有变化（不会自动发请求，由页面决定）。
    pub fn select_section(&mut self, section: AdminSection) -> bool {
        if self.section == section {
            return false;
        }
        self.section = section;
        true
    }

    /// 当前用户列表查询（搜索词 + 分页）。
    pub fn users_query(&self) -> &AdminUserQuery {
        &self.users_query
    }

    /// 用户列表加载阶段。
    pub fn users_phase(&self) -> &AdminPhase<AdminUserPage> {
        &self.users
    }

    /// 已加载的用户分页（仅 Ready 时）。
    pub fn users_page(&self) -> Option<&AdminUserPage> {
        self.users.ready()
    }

    /// 当前审计查询（分页）。
    pub fn audit_query(&self) -> &AuditQuery {
        &self.audit_query
    }

    /// 审计加载阶段。
    pub fn audit_phase(&self) -> &AdminPhase<AuditPage> {
        &self.audit
    }

    /// 已加载的审计分页（仅 Ready 时）。
    pub fn audit_page(&self) -> Option<&AuditPage> {
        self.audit.ready()
    }

    /// 角色修改阶段（空闲 / 提交中 / 成功回执 / 失败）。
    pub fn role_change(&self) -> &AdminPhase<RoleChangeReceipt> {
        &self.role_change
    }

    /// 是否有角色修改正在提交。
    pub fn role_change_pending(&self) -> bool {
        self.role_change.is_loading()
    }

    /// 审计数据是否因成功写操作而过期（下次进入 Audit 或刷新时必须重新读取）。
    pub fn audit_is_stale(&self) -> bool {
        self.audit_stale
    }

    /// 清除角色修改反馈（成功 / 失败横幅）。
    pub fn clear_role_feedback(&mut self) {
        if !self.role_change_pending() {
            self.role_change = AdminPhase::Idle;
            self.pending_role = None;
        }
    }

    /// 开始读取用户列表；正在加载时返回 `None`。
    pub fn begin_users_load(&mut self) -> Option<u64> {
        if self.users.is_loading() {
            return None;
        }
        self.users_epoch = self.users_epoch.wrapping_add(1);
        self.users = AdminPhase::Loading;
        Some(self.users_epoch)
    }

    /// 收回用户列表结果；过期 epoch 或非加载态被丢弃，401 时返回未认证事件。
    pub fn apply_users_load(
        &mut self,
        epoch: u64,
        result: Result<AdminUserPage, AdminError>,
    ) -> Option<AdminEvent> {
        if epoch != self.users_epoch || !self.users.is_loading() {
            return None;
        }
        match result {
            Ok(page) => {
                self.users = AdminPhase::Ready(page);
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.users = AdminPhase::Failed(error);
                unauthenticated.then_some(AdminEvent::Unauthenticated)
            }
        }
    }

    /// 更新用户搜索词（trim；空白视为无过滤）并回到第一页；返回查询是否变化。
    pub fn set_users_search(&mut self, search: &str) -> bool {
        let trimmed = search.trim();
        let next = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        let changed = self.users_query.search != next || self.users_query.offset != 0;
        self.users_query.search = next;
        self.users_query.offset = 0;
        changed
    }

    fn page_limit_and_total(&self) -> Option<(u32, u32, u64)> {
        let page = self.users_page()?;
        Some((page.offset, page.limit, page.total))
    }

    /// 是否可以回到上一页用户。
    pub fn can_prev_users(&self) -> bool {
        self.page_limit_and_total()
            .is_some_and(|(offset, _, _)| offset > 0)
    }

    /// 是否还有下一页用户（按真实 `total` 判断）。
    pub fn can_next_users(&self) -> bool {
        self.users_page().is_some_and(AdminUserPage::has_more)
    }

    /// 上一页 / 下一页：只修改查询的 offset；返回是否变化。
    pub fn step_users_page(&mut self, forward: bool) -> bool {
        // A step already moved the query offset; ignore repeat clicks until that page loads.
        if let Some(page) = self.users_page()
            && self.users_query.offset != page.offset
        {
            return false;
        }
        let Some(page) = self.users_page() else {
            return false;
        };
        let (offset, limit, count, total) =
            (page.offset, page.limit, page.items.len() as u64, page.total);
        let next = if forward {
            if !page.has_more() {
                return false;
            }
            let next = u64::from(offset) + count.max(1);
            let Ok(next) = u32::try_from(next) else {
                return false;
            };
            next
        } else {
            match offset.checked_sub(limit) {
                Some(previous) if offset > 0 => previous,
                _ => return false,
            }
        };
        let _ = total;
        self.users_query.offset = next;
        true
    }

    /// 开始读取审计列表；正在加载时返回 `None`。
    pub fn begin_audit_load(&mut self) -> Option<u64> {
        if self.audit.is_loading() {
            return None;
        }
        self.audit_epoch = self.audit_epoch.wrapping_add(1);
        self.audit = AdminPhase::Loading;
        Some(self.audit_epoch)
    }

    /// 收回审计列表结果；过期 epoch 或非加载态被丢弃，401 时返回未认证事件。
    pub fn apply_audit_load(
        &mut self,
        epoch: u64,
        result: Result<AuditPage, AdminError>,
    ) -> Option<AdminEvent> {
        if epoch != self.audit_epoch || !self.audit.is_loading() {
            return None;
        }
        match result {
            Ok(page) => {
                self.audit = AdminPhase::Ready(page);
                self.audit_stale = false;
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.audit = AdminPhase::Failed(error);
                unauthenticated.then_some(AdminEvent::Unauthenticated)
            }
        }
    }

    /// 是否可以回到上一页审计。
    pub fn can_prev_audit(&self) -> bool {
        self.audit_page().is_some_and(|page| page.offset > 0)
    }

    /// 是否还有下一页审计（按真实 `total` 判断）。
    pub fn can_next_audit(&self) -> bool {
        self.audit_page().is_some_and(AuditPage::has_more)
    }

    /// 上一页 / 下一页审计：只修改查询的 offset；返回是否变化。
    pub fn step_audit_page(&mut self, forward: bool) -> bool {
        // A step already moved the query offset; ignore repeat clicks until that page loads.
        if let Some(page) = self.audit_page()
            && self.audit_query.offset != page.offset
        {
            return false;
        }
        let Some(page) = self.audit_page() else {
            return false;
        };
        let next = if forward {
            if !page.has_more() {
                return false;
            }
            let next = u64::from(page.offset) + (page.items.len() as u64).max(1);
            let Ok(next) = u32::try_from(next) else {
                return false;
            };
            next
        } else {
            match page.offset.checked_sub(page.limit) {
                Some(previous) if page.offset > 0 => previous,
                _ => return false,
            }
        };
        self.audit_query.offset = next;
        true
    }

    /// 开始一次角色修改；已有提交、非法角色、用户不在当前页或角色未变化时返回 `None`。
    ///
    /// 角色是否合法以 `chiron-client` 的 `ADMIN_ASSIGNABLE_ROLES` 为准；服务端仍会再次校验。
    pub fn begin_role_change(&mut self, user_id: &str, role: &str) -> Option<u64> {
        if self.role_change_pending() {
            return None;
        }
        let role = role.trim();
        if !ADMIN_ASSIGNABLE_ROLES.contains(&role) {
            return None;
        }
        let previous_role = {
            let page = self.users_page()?;
            let target = page.items.iter().find(|user| user.id == user_id)?;
            target.role.clone()
        };
        if previous_role == role {
            return None;
        }
        self.role_epoch = self.role_epoch.wrapping_add(1);
        self.pending_role = Some(previous_role);
        self.role_change = AdminPhase::Loading;
        Some(self.role_epoch)
    }

    /// 收回角色修改结果；成功时更新当前页对应行、产生回执并把审计标记为过期。
    ///
    /// 401 时返回 [`AdminEvent::Unauthenticated`] 并把失败原因记入 `role_change`；403 / 409 /
    /// 400 / 404 / 500 只记录真实失败，不修改用户行，也不伪造成功。
    pub fn apply_role_change(
        &mut self,
        epoch: u64,
        result: Result<AdminUser, AdminError>,
    ) -> Option<AdminEvent> {
        if epoch != self.role_epoch || !self.role_change_pending() {
            return None;
        }
        let pending = self.pending_role.take();
        match result {
            Ok(user) => {
                let previous_role = pending.unwrap_or_default();
                if let AdminPhase::Ready(page) = &mut self.users
                    && let Some(existing) = page.items.iter_mut().find(|item| item.id == user.id)
                {
                    *existing = user.clone();
                }
                self.role_change = AdminPhase::Ready(RoleChangeReceipt {
                    user,
                    previous_role,
                });
                self.audit_stale = true;
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.role_change = AdminPhase::Failed(error);
                unauthenticated.then_some(AdminEvent::Unauthenticated)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 文案（页面内 zh-CN / en-US / ar 小表，不改共享 i18n.rs）
// ---------------------------------------------------------------------------

/// 页面文案 key。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminTextKey {
    /// 页面副标题。
    Subtitle,
    /// Users 分区 Tab。
    TabUsers,
    /// Audit 分区 Tab。
    TabAudit,
    /// 搜索框占位符。
    SearchPlaceholder,
    /// 搜索按钮 / 无障碍标签。
    SearchLabel,
    /// 清除搜索。
    ClearSearch,
    /// 刷新。
    Refresh,
    /// 加载中。
    Loading,
    /// 重试。
    Retry,
    /// 用户列表为空。
    UsersEmpty,
    /// 搜索无结果。
    UsersEmptySearch,
    /// “修改角色为”说明。
    ChangeRoleTo,
    /// owner 角色名。
    RoleOwner,
    /// admin 角色名。
    RoleAdmin,
    /// member 角色名。
    RoleMember,
    /// readonly 角色名。
    RoleReadonly,
    /// 旧 user 角色名。
    RoleLegacy,
    /// 未知角色名。
    RoleUnknown,
    /// 角色修改成功反馈。
    RoleChangeSuccess,
    /// 角色修改失败标题。
    RoleChangeFailed,
    /// 角色修改提交中。
    RoleChangeLoading,
    /// 审计为空。
    AuditEmpty,
    /// 审计操作者标签。
    AuditActor,
    /// 审计目标标签。
    AuditTarget,
    /// 时间标签。
    AuditTime,
    /// 审计详情标签。
    AuditDetails,
    /// 审计覆盖范围说明。
    AuditCoverage,
    /// 上一页。
    Previous,
    /// 下一页。
    Next,
    /// 页码前缀。
    PageNumber,
    /// 401 标题。
    ErrorAuthTitle,
    /// 401 正文。
    ErrorAuthBody,
    /// 403 标题。
    ErrorForbiddenTitle,
    /// 403 正文。
    ErrorForbiddenBody,
    /// 400 标题。
    ErrorBadRequestTitle,
    /// 400 正文。
    ErrorBadRequestBody,
    /// 404 标题。
    ErrorNotFoundTitle,
    /// 404 正文。
    ErrorNotFoundBody,
    /// 409 标题。
    ErrorConflictTitle,
    /// 409 正文。
    ErrorConflictBody,
    /// 5xx 标题。
    ErrorServerTitle,
    /// 5xx 正文。
    ErrorServerBody,
    /// 网络错误标题。
    ErrorNetworkTitle,
    /// 网络错误正文。
    ErrorNetworkBody,
    /// 超时标题。
    ErrorTimeoutTitle,
    /// 超时正文。
    ErrorTimeoutBody,
    /// 无效响应标题。
    ErrorInvalidResponseTitle,
    /// 无效响应正文。
    ErrorInvalidResponseBody,
    /// 客户端配置错误标题。
    ErrorConfigurationTitle,
    /// 客户端配置错误正文。
    ErrorConfigurationBody,
    /// 不支持标题。
    ErrorUnsupportedTitle,
    /// 不支持正文。
    ErrorUnsupportedBody,
    /// 响应过大标题。
    ErrorResponseTooLargeTitle,
    /// 响应过大正文。
    ErrorResponseTooLargeBody,
    /// 其他错误标题。
    ErrorOtherTitle,
    /// 其他错误正文。
    ErrorOtherBody,
    /// 未实现项标题。
    UnimplementedTitle,
    /// 未实现项正文。
    UnimplementedBody,
}

#[cfg(test)]
impl AdminTextKey {
    const ALL: &'static [AdminTextKey] = &[
        Self::Subtitle,
        Self::TabUsers,
        Self::TabAudit,
        Self::SearchPlaceholder,
        Self::SearchLabel,
        Self::ClearSearch,
        Self::Refresh,
        Self::Loading,
        Self::Retry,
        Self::UsersEmpty,
        Self::UsersEmptySearch,
        Self::ChangeRoleTo,
        Self::RoleOwner,
        Self::RoleAdmin,
        Self::RoleMember,
        Self::RoleReadonly,
        Self::RoleLegacy,
        Self::RoleUnknown,
        Self::RoleChangeSuccess,
        Self::RoleChangeFailed,
        Self::RoleChangeLoading,
        Self::AuditEmpty,
        Self::AuditActor,
        Self::AuditTarget,
        Self::AuditTime,
        Self::AuditDetails,
        Self::AuditCoverage,
        Self::Previous,
        Self::Next,
        Self::PageNumber,
        Self::ErrorAuthTitle,
        Self::ErrorAuthBody,
        Self::ErrorForbiddenTitle,
        Self::ErrorForbiddenBody,
        Self::ErrorBadRequestTitle,
        Self::ErrorBadRequestBody,
        Self::ErrorNotFoundTitle,
        Self::ErrorNotFoundBody,
        Self::ErrorConflictTitle,
        Self::ErrorConflictBody,
        Self::ErrorServerTitle,
        Self::ErrorServerBody,
        Self::ErrorNetworkTitle,
        Self::ErrorNetworkBody,
        Self::ErrorTimeoutTitle,
        Self::ErrorTimeoutBody,
        Self::ErrorInvalidResponseTitle,
        Self::ErrorInvalidResponseBody,
        Self::ErrorConfigurationTitle,
        Self::ErrorConfigurationBody,
        Self::ErrorUnsupportedTitle,
        Self::ErrorUnsupportedBody,
        Self::ErrorResponseTooLargeTitle,
        Self::ErrorResponseTooLargeBody,
        Self::ErrorOtherTitle,
        Self::ErrorOtherBody,
        Self::UnimplementedTitle,
        Self::UnimplementedBody,
    ];
}

/// (key, zh-CN, en-US, ar)。新增 key 时三语都必须补全（测试守卫）。
const ADMIN_TEXT: &[(AdminTextKey, &str, &str, &str)] = &[
    (
        AdminTextKey::Subtitle,
        "管理当前租户的用户与角色，并查看真实审计记录。",
        "Manage users and roles in the current tenant and inspect the real audit log.",
        "أدر المستخدمين والأدوار في المستأجر الحالي واطّلع على سجل التدقيق الحقيقي.",
    ),
    (AdminTextKey::TabUsers, "用户", "Users", "المستخدمون"),
    (AdminTextKey::TabAudit, "审计", "Audit", "التدقيق"),
    (
        AdminTextKey::SearchPlaceholder,
        "按用户名、姓名、邮箱或角色搜索",
        "Search username, name, email, or role",
        "ابحث باسم المستخدم أو الاسم أو البريد أو الدور",
    ),
    (AdminTextKey::SearchLabel, "搜索", "Search", "بحث"),
    (AdminTextKey::ClearSearch, "清除", "Clear", "مسح"),
    (AdminTextKey::Refresh, "刷新", "Refresh", "تحديث"),
    (AdminTextKey::Loading, "加载中…", "Loading…", "جارٍ التحميل…"),
    (AdminTextKey::Retry, "重试", "Retry", "إعادة المحاولة"),
    (
        AdminTextKey::UsersEmpty,
        "当前租户没有用户。",
        "No users in this tenant.",
        "لا يوجد مستخدمون في هذا المستأجر.",
    ),
    (
        AdminTextKey::UsersEmptySearch,
        "没有匹配该搜索的用户。",
        "No users match this search.",
        "لا يوجد مستخدمون يطابقون هذا البحث.",
    ),
    (
        AdminTextKey::ChangeRoleTo,
        "修改角色为",
        "Change role to",
        "تغيير الدور إلى",
    ),
    (AdminTextKey::RoleOwner, "所有者", "Owner", "المالك"),
    (AdminTextKey::RoleAdmin, "管理员", "Admin", "المدير"),
    (AdminTextKey::RoleMember, "成员", "Member", "عضو"),
    (
        AdminTextKey::RoleReadonly,
        "只读",
        "Read-only",
        "للقراءة فقط",
    ),
    (
        AdminTextKey::RoleLegacy,
        "用户（旧角色）",
        "User (legacy)",
        "مستخدم (دور قديم)",
    ),
    (
        AdminTextKey::RoleUnknown,
        "未知角色",
        "Unknown role",
        "دور غير معروف",
    ),
    (
        AdminTextKey::RoleChangeSuccess,
        "角色已更新，审计已记录。",
        "Role updated and audited.",
        "تم تحديث الدور وتسجيله في التدقيق.",
    ),
    (
        AdminTextKey::RoleChangeFailed,
        "角色修改失败",
        "Role change failed",
        "فشل تغيير الدور",
    ),
    (
        AdminTextKey::RoleChangeLoading,
        "正在更新角色…",
        "Updating role…",
        "جارٍ تحديث الدور…",
    ),
    (
        AdminTextKey::AuditEmpty,
        "当前租户还没有审计记录。",
        "No audit events in this tenant yet.",
        "لا توجد أحداث تدقيق في هذا المستأجر بعد.",
    ),
    (AdminTextKey::AuditActor, "操作者", "Actor", "المنفّذ"),
    (AdminTextKey::AuditTarget, "目标", "Target", "الهدف"),
    (AdminTextKey::AuditTime, "时间", "Time", "الوقت"),
    (AdminTextKey::AuditDetails, "详情", "Details", "التفاصيل"),
    (
        AdminTextKey::AuditCoverage,
        "当前审计仅记录管理写操作（修改用户角色）。登录、审批与文件操作尚未接入审计。",
        "Audit currently records admin writes only (user role changes). Login, approvals, and file operations are not audited yet.",
        "يسجّل التدقيق حاليًا عمليات الكتابة الإدارية فقط (تغيير أدوار المستخدمين). لم يتم بعد تدقيق تسجيل الدخول والموافقات وعمليات الملفات.",
    ),
    (AdminTextKey::Previous, "上一页", "Previous", "السابق"),
    (AdminTextKey::Next, "下一页", "Next", "التالي"),
    (AdminTextKey::PageNumber, "页码", "Page", "صفحة"),
    (
        AdminTextKey::ErrorAuthTitle,
        "需要登录",
        "Sign in required",
        "يلزم تسجيل الدخول",
    ),
    (
        AdminTextKey::ErrorAuthBody,
        "会话已失效或未认证，请重新登录后再试。",
        "Your session is missing or expired. Sign in again and retry.",
        "جلستك مفقودة أو منتهية. سجّل الدخول مجددًا ثم أعد المحاولة.",
    ),
    (
        AdminTextKey::ErrorForbiddenTitle,
        "没有管理权限",
        "Admin access required",
        "يلزم إذن الإدارة",
    ),
    (
        AdminTextKey::ErrorForbiddenBody,
        "只有 owner 或 admin 可以访问此页面。",
        "Only owners or admins can use this page.",
        "يمكن للمالك أو المدير فقط استخدام هذه الصفحة.",
    ),
    (
        AdminTextKey::ErrorBadRequestTitle,
        "请求无效",
        "Invalid request",
        "طلب غير صالح",
    ),
    (
        AdminTextKey::ErrorBadRequestBody,
        "网关拒绝了该参数或角色值。",
        "The gateway rejected the parameters or role value.",
        "رفضت البوابة المعلمات أو قيمة الدور.",
    ),
    (
        AdminTextKey::ErrorNotFoundTitle,
        "未找到",
        "Not found",
        "غير موجود",
    ),
    (
        AdminTextKey::ErrorNotFoundBody,
        "目标用户不存在或不属于当前租户。",
        "The target user does not exist or is outside this tenant.",
        "المستخدم الهدف غير موجود أو خارج هذا المستأجر.",
    ),
    (
        AdminTextKey::ErrorConflictTitle,
        "操作被拒绝",
        "Change rejected",
        "تم رفض التغيير",
    ),
    (
        AdminTextKey::ErrorConflictBody,
        "不能降级租户内最后一个 owner，或操作违反角色规则。",
        "The last owner of a tenant cannot be demoted, or the change violates role rules.",
        "لا يمكن تخفيض آخر مالك في المستأجر، أو يخالف التغيير قواعد الأدوار.",
    ),
    (
        AdminTextKey::ErrorServerTitle,
        "服务器错误",
        "Server error",
        "خطأ في الخادم",
    ),
    (
        AdminTextKey::ErrorServerBody,
        "网关或存储失败，数据未更改。",
        "The gateway or storage failed; nothing was changed.",
        "فشلت البوابة أو التخزين؛ لم يتغير شيء.",
    ),
    (
        AdminTextKey::ErrorNetworkTitle,
        "网络错误",
        "Network error",
        "خطأ في الشبكة",
    ),
    (
        AdminTextKey::ErrorNetworkBody,
        "无法连接网关，请检查服务后重试。",
        "Could not reach the gateway. Check the service and retry.",
        "تعذّر الوصول إلى البوابة. تحقّق من الخدمة ثم أعد المحاولة.",
    ),
    (
        AdminTextKey::ErrorTimeoutTitle,
        "请求超时",
        "Request timed out",
        "انتهت مهلة الطلب",
    ),
    (
        AdminTextKey::ErrorTimeoutBody,
        "网关在超时时间内没有响应，请重试。",
        "The gateway did not respond in time. Retry.",
        "لم تستجب البوابة في الوقت المحدد. أعد المحاولة.",
    ),
    (
        AdminTextKey::ErrorInvalidResponseTitle,
        "响应无效",
        "Invalid response",
        "استجابة غير صالحة",
    ),
    (
        AdminTextKey::ErrorInvalidResponseBody,
        "网关返回了不符合契约的数据，页面不会将其显示为成功。",
        "The gateway returned data that does not match the contract; it is not shown as success.",
        "أعادت البوابة بيانات لا تطابق العقد؛ لا تُعرض كنجاح.",
    ),
    (
        AdminTextKey::ErrorConfigurationTitle,
        "客户端配置错误",
        "Client configuration error",
        "خطأ في إعداد العميل",
    ),
    (
        AdminTextKey::ErrorConfigurationBody,
        "客户端请求无法发出，请检查配置。",
        "The client could not send the request. Check its configuration.",
        "تعذّر على العميل إرسال الطلب. تحقّق من إعداده.",
    ),
    (
        AdminTextKey::ErrorUnsupportedTitle,
        "当前客户端不支持",
        "Not supported by this client",
        "غير مدعوم من هذا العميل",
    ),
    (
        AdminTextKey::ErrorUnsupportedBody,
        "此客户端实现没有 Admin API，页面不会伪造结果。",
        "This client implementation has no Admin API; the page will not fake a result.",
        "لا يدعم هذا العميل واجهة الإدارة؛ لن تعرض الصفحة نتيجة وهمية.",
    ),
    (
        AdminTextKey::ErrorResponseTooLargeTitle,
        "响应过大",
        "Response too large",
        "الاستجابة كبيرة جدًا",
    ),
    (
        AdminTextKey::ErrorResponseTooLargeBody,
        "网关响应超过客户端上限，未读取内容。",
        "The gateway response exceeded the client limit and was not read.",
        "تجاوزت استجابة البوابة حد العميل ولم تُقرأ.",
    ),
    (
        AdminTextKey::ErrorOtherTitle,
        "请求失败",
        "Request failed",
        "فشل الطلب",
    ),
    (
        AdminTextKey::ErrorOtherBody,
        "网关返回了未预期的状态。",
        "The gateway returned an unexpected status.",
        "أعادت البوابة حالة غير متوقعة.",
    ),
    (
        AdminTextKey::UnimplementedTitle,
        "尚未实现的功能",
        "Not implemented yet",
        "ميزات غير منفّذة بعد",
    ),
    (
        AdminTextKey::UnimplementedBody,
        "本页不提供以下功能的图表或按钮：Monitor 指标（overview / performance）、Queue、Cache、Diagnostics、全局 Settings、Shares / Personas、DataStores、备份 / 导出 / 保留策略，以及用户删除 / 禁用 / 邀请 / 重置口令 / 强制下线。模型服务商与模型在「模型」页面管理，用量与账单位于「计费」页面。",
        "This page provides no charts or buttons for: Monitor (overview / performance), Queue, Cache, Diagnostics, global Settings, Shares / Personas, DataStores, backup / export / retention, or user delete / disable / invite / password reset / force logout. Model providers and models are managed on the Models page, and usage and billing appear on the Billing page.",
        "لا توفّر هذه الصفحة رسومًا بيانية أو أزرارًا لما يلي: مقاييس Monitor (النظرة العامة / الأداء)، والطابور، والتخزين المؤقت، والتشخيصات، والإعدادات العامة، والمشاركات / الشخصيات، ومخازن البيانات، والنسخ الاحتياطي / التصدير / الاحتفاظ، وحذف المستخدم / تعطيله / دعوته / إعادة تعيين كلمة مروره / إخراجه القسري. تُدار مزوّدات النماذج والنماذج في صفحة النماذج، ويظهر الاستخدام والفوترة في صفحة الفوترة.",
    ),
];

/// 取页面文案；未收录的 key 返回占位符（测试确保不会发生）。
pub fn text(lang: Lang, key: AdminTextKey) -> &'static str {
    ADMIN_TEXT
        .iter()
        .find(|(candidate, _, _, _)| *candidate == key)
        .map(|(_, zh, en, ar)| match lang {
            Lang::ZhCn => *zh,
            Lang::EnUs => *en,
            Lang::Ar => *ar,
        })
        .unwrap_or("—")
}

fn error_body_key(kind: AdminErrorKind) -> AdminTextKey {
    match kind {
        AdminErrorKind::Unauthenticated => AdminTextKey::ErrorAuthBody,
        AdminErrorKind::Forbidden => AdminTextKey::ErrorForbiddenBody,
        AdminErrorKind::BadRequest => AdminTextKey::ErrorBadRequestBody,
        AdminErrorKind::NotFound => AdminTextKey::ErrorNotFoundBody,
        AdminErrorKind::Conflict => AdminTextKey::ErrorConflictBody,
        AdminErrorKind::Server => AdminTextKey::ErrorServerBody,
        AdminErrorKind::Network => AdminTextKey::ErrorNetworkBody,
        AdminErrorKind::Timeout => AdminTextKey::ErrorTimeoutBody,
        AdminErrorKind::InvalidResponse => AdminTextKey::ErrorInvalidResponseBody,
        AdminErrorKind::Configuration => AdminTextKey::ErrorConfigurationBody,
        AdminErrorKind::Unsupported => AdminTextKey::ErrorUnsupportedBody,
        AdminErrorKind::ResponseTooLarge => AdminTextKey::ErrorResponseTooLargeBody,
        AdminErrorKind::Http => AdminTextKey::ErrorOtherBody,
    }
}

fn error_title_key(kind: AdminErrorKind) -> AdminTextKey {
    match kind {
        AdminErrorKind::Unauthenticated => AdminTextKey::ErrorAuthTitle,
        AdminErrorKind::Forbidden => AdminTextKey::ErrorForbiddenTitle,
        AdminErrorKind::BadRequest => AdminTextKey::ErrorBadRequestTitle,
        AdminErrorKind::NotFound => AdminTextKey::ErrorNotFoundTitle,
        AdminErrorKind::Conflict => AdminTextKey::ErrorConflictTitle,
        AdminErrorKind::Server => AdminTextKey::ErrorServerTitle,
        AdminErrorKind::Network => AdminTextKey::ErrorNetworkTitle,
        AdminErrorKind::Timeout => AdminTextKey::ErrorTimeoutTitle,
        AdminErrorKind::InvalidResponse => AdminTextKey::ErrorInvalidResponseTitle,
        AdminErrorKind::Configuration => AdminTextKey::ErrorConfigurationTitle,
        AdminErrorKind::Unsupported => AdminTextKey::ErrorUnsupportedTitle,
        AdminErrorKind::ResponseTooLarge => AdminTextKey::ErrorResponseTooLargeTitle,
        AdminErrorKind::Http => AdminTextKey::ErrorOtherTitle,
    }
}

/// 错误标题（本地化）。
pub fn error_title(lang: Lang, error: &AdminError) -> &'static str {
    text(lang, error_title_key(error.kind))
}

/// 错误正文（本地化）；HTTP 错误追加真实状态码。
pub fn error_body(lang: Lang, error: &AdminError) -> String {
    let body = text(lang, error_body_key(error.kind));
    match error.status {
        Some(status) => format!("{body} (HTTP {status})"),
        None => body.to_owned(),
    }
}

/// 角色显示名；未知角色原样显示（避免把未知值伪装成已知角色）。
pub fn role_label(lang: Lang, role: &str) -> String {
    let key = match role {
        ADMIN_ROLE_OWNER => AdminTextKey::RoleOwner,
        ADMIN_ROLE_ADMIN => AdminTextKey::RoleAdmin,
        ADMIN_ROLE_MEMBER => AdminTextKey::RoleMember,
        ADMIN_ROLE_READONLY => AdminTextKey::RoleReadonly,
        ADMIN_ROLE_LEGACY_USER => AdminTextKey::RoleLegacy,
        _ => {
            let trimmed = role.trim();
            return if trimmed.is_empty() {
                text(lang, AdminTextKey::RoleUnknown).to_owned()
            } else {
                trimmed.to_owned()
            };
        }
    };
    text(lang, key).to_owned()
}

fn role_tone(role: &str) -> BadgeTone {
    match role {
        ADMIN_ROLE_OWNER => BadgeTone::Solid,
        ADMIN_ROLE_ADMIN => BadgeTone::Info,
        ADMIN_ROLE_MEMBER => BadgeTone::Neutral,
        ADMIN_ROLE_READONLY => BadgeTone::Outline,
        ADMIN_ROLE_LEGACY_USER => BadgeTone::Warning,
        _ => BadgeTone::Danger,
    }
}

/// 把 Unix 毫秒格式化为 UTC `YYYY-MM-DD HH:MM:SS UTC`；负值按 0 处理。
pub fn format_timestamp(ms: i64) -> String {
    let seconds = ms.div_euclid(1000).max(0);
    let days = seconds / 86_400;
    let rem = seconds % 86_400;
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    // Howard Hinnant's `civil_from_days` (days since 1970-01-01) adapted to i64.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn page_info(lang: Lang, offset: u32, count: usize, total: u64, limit: u32) -> String {
    let limit = limit.max(1);
    let current_page = offset / limit + 1;
    let total_pages = (total.div_ceil(u64::from(limit))).max(1);
    let first = if count == 0 { 0 } else { u64::from(offset) + 1 };
    let last = u64::from(offset) + count as u64;
    format!(
        "{} {} / {} · {first}–{last} / {total}",
        text(lang, AdminTextKey::PageNumber),
        current_page,
        total_pages
    )
}

fn compact_details(value: &serde_json::Value) -> String {
    let raw = serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned());
    if raw.chars().count() > 400 {
        let truncated: String = raw.chars().take(400).collect();
        format!("{truncated}…")
    } else {
        raw
    }
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

/// 可独立挂载的 Admin 页面实体。
///
/// 用 `cx.new(|_| AdminPage::new(client, theme, lang))` 创建；首次渲染自动加载用户列表，
/// 进入 Audit 分区时加载审计。所有写操作只来自真实角色按钮点击或宿主调用 [`AdminPage::change_role`]。
pub struct AdminPage {
    controller: AdminController,
    theme: DshTheme,
    lang: Lang,
    search_input: Option<Entity<InputState>>,
    input_lang: Option<Lang>,
    _search_subscription: Option<Subscription>,
}

impl EventEmitter<AdminEvent> for AdminPage {}

impl AdminPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: ThemeName, lang: Lang) -> Self {
        Self::with_source(Arc::new(ClientAdminSource::new(client)), theme, lang)
    }

    /// 用任意 [`AdminSource`] 创建页面（测试或宿主自定义 transport）。
    pub fn with_source(source: Arc<dyn AdminSource>, theme: ThemeName, lang: Lang) -> Self {
        Self {
            controller: AdminController::new(source),
            theme: dsh_theme_for(theme),
            lang,
            search_input: None,
            input_lang: None,
            _search_subscription: None,
        }
    }

    /// 只读控制器（用于测试、诊断或宿主读取状态）。
    pub fn controller(&self) -> &AdminController {
        &self.controller
    }

    /// 当前 DSH 主题。
    pub fn dsh_theme(&self) -> DshTheme {
        self.theme
    }

    /// 当前主题名。
    pub fn theme_name(&self) -> ThemeName {
        self.theme.name
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换主题；返回是否有变化。
    pub fn set_theme(&mut self, theme: ThemeName) -> bool {
        if self.theme.name == theme {
            return false;
        }
        self.theme = dsh_theme_for(theme);
        true
    }

    /// 切换语言；返回是否有变化。搜索框占位符在下一次渲染时更新。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 首次渲染 / 切换分区时按需加载当前分区的真实数据。
    fn ensure_section_loaded(&mut self, cx: &mut Context<Self>) {
        match self.controller.section() {
            AdminSection::Users => {
                if matches!(self.controller.users_phase(), AdminPhase::Idle) {
                    self.refresh_users(cx);
                }
            }
            AdminSection::Audit => {
                let idle = matches!(self.controller.audit_phase(), AdminPhase::Idle);
                if (idle || self.controller.audit_is_stale())
                    && !self.controller.audit_phase().is_loading()
                {
                    self.refresh_audit(cx);
                }
            }
        }
    }

    /// 重新读取当前分区的数据；正在加载时返回 `false`。
    pub fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        match self.controller.section() {
            AdminSection::Users => self.refresh_users(cx),
            AdminSection::Audit => self.refresh_audit(cx),
        }
    }

    /// 重新读取用户列表；正在加载时返回 `false`。
    pub fn refresh_users(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_users_load() else {
            return false;
        };
        let source = self.controller.source().clone();
        let query = self.controller.users_query().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_users(query)
                .await
                .map_err(|error| AdminError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_users_load(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 重新读取审计列表；正在加载时返回 `false`。
    pub fn refresh_audit(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_audit_load() else {
            return false;
        };
        let source = self.controller.source().clone();
        let query = self.controller.audit_query().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_audit(query)
                .await
                .map_err(|error| AdminError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_audit_load(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    /// 切换分区；进入 Audit 时若尚无数据或已被写操作标记过期则自动读取。
    pub fn select_section(&mut self, section: AdminSection, cx: &mut Context<Self>) {
        if self.controller.select_section(section) {
            cx.notify();
        }
        self.ensure_section_loaded(cx);
    }

    /// 提交真实角色修改；正在提交、非法角色或目标不在当前页时返回 `false`。
    pub fn change_role(&mut self, user_id: &str, role: &str, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_role_change(user_id, role) else {
            return false;
        };
        let source = self.controller.source().clone();
        let target = user_id.to_owned();
        let next_role = role.trim().to_owned();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .change_user_role(target, next_role)
                .await
                .map_err(|error| AdminError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_role_change(epoch, result) {
                    cx.emit(event);
                }
                // 当前就在 Audit 分区时，成功写入后立即刷新真实审计列表。
                if page.controller.section() == AdminSection::Audit
                    && page.controller.audit_is_stale()
                {
                    page.refresh_audit(cx);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn ensure_search_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_input.is_none() {
            let placeholder = text(self.lang, AdminTextKey::SearchPlaceholder);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut AdminPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.apply_search(cx);
                    }
                },
            );
            self.search_input = Some(input);
            self._search_subscription = Some(subscription);
            self.input_lang = Some(self.lang);
        } else if self.input_lang != Some(self.lang) {
            let placeholder = text(self.lang, AdminTextKey::SearchPlaceholder);
            if let Some(input) = &self.search_input {
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx);
                });
            }
            self.input_lang = Some(self.lang);
        }
    }

    fn search_text(&self, cx: &App) -> String {
        self.search_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn apply_search(&mut self, cx: &mut Context<Self>) {
        let value = self.search_text(cx);
        if self.controller.set_users_search(&value) {
            self.refresh_users(cx);
        }
    }

    fn on_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_search(cx);
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.search_input {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
        if self.controller.set_users_search("") {
            self.refresh_users(cx);
        } else {
            cx.notify();
        }
    }

    fn on_section_users_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_section(AdminSection::Users, cx);
    }

    fn on_section_audit_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.select_section(AdminSection::Audit, cx);
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    fn on_dismiss_feedback(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.clear_role_feedback();
        cx.notify();
    }

    fn on_users_prev_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.step_users_page(false) {
            self.refresh_users(cx);
        }
    }

    fn on_users_next_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.step_users_page(true) {
            self.refresh_users(cx);
        }
    }

    fn on_audit_prev_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.step_audit_page(false) {
            self.refresh_audit(cx);
        }
    }

    fn on_audit_next_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.step_audit_page(true) {
            self.refresh_audit(cx);
        }
    }

    // ------------------------------------------------------------------ 渲染辅助

    fn card(palette: Palette) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .overflow_hidden()
    }

    fn divider(palette: Palette) -> Div {
        div()
            .w_full()
            .h(px(DSH_HAIRLINE_WIDTH))
            .bg(color(palette.border.l1))
    }

    fn state_card(
        palette: Palette,
        id: &'static str,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: String,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
            .id(id)
            .accessibility_id(id)
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_10))
            .child(
                div()
                    .size(px(ADMIN_STATE_ICON_SIZE))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(Icon::new(icon).size(18.0).color(color(icon_color))),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(title),
            )
            .when(!body.is_empty(), |this| {
                this.child(
                    apply_type(
                        div()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(body),
                )
            })
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn error_icon(error: &AdminError) -> IconKind {
        match error.kind {
            AdminErrorKind::Unauthenticated => IconKind::User,
            AdminErrorKind::Forbidden => IconKind::EyeOff,
            AdminErrorKind::NotFound => IconKind::Search,
            AdminErrorKind::Conflict => IconKind::TriangleAlert,
            AdminErrorKind::Server => IconKind::Database,
            AdminErrorKind::Network | AdminErrorKind::Timeout => IconKind::Globe,
            AdminErrorKind::InvalidResponse => IconKind::CircleX,
            AdminErrorKind::Configuration | AdminErrorKind::Unsupported => IconKind::CircleHelp,
            _ => IconKind::CircleAlert,
        }
    }

    fn error_card(
        palette: Palette,
        lang: Lang,
        id: &'static str,
        error: &AdminError,
        retry: Option<AnyElement>,
    ) -> AnyElement {
        Self::state_card(
            palette,
            id,
            Self::error_icon(error),
            palette.accessible.error,
            error_title(lang, error),
            error_body(lang, error),
            retry,
        )
    }

    fn retry_action(
        palette: Palette,
        lang: Lang,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Button::outline(id, palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(text(lang, AdminTextKey::Retry))
            .accessibility_id(id)
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn loading_card(palette: Palette, lang: Lang) -> AnyElement {
        Self::card(palette)
            .id("admin-loading-card")
            .accessibility_id("admin-loading-card")
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_10))
            .child(
                Icon::new(IconKind::Spinner)
                    .size(18.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(text(lang, AdminTextKey::Loading)),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------------ 页头 / 分区

    fn header(&self, palette: Palette, lang: Lang) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_SMALL,
                )
                .child(tr(lang, Msg::AppName)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_L,
                )
                .child(tr(lang, Msg::NavAdmin)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(text(lang, AdminTextKey::Subtitle)),
            )
    }

    fn tabs(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> Div {
        let active = self.controller.section();
        div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_6))
            .w_full()
            .min_w_0()
            .child(
                Button::outline("admin-tab-users", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::User)
                    .label(text(lang, AdminSection::Users.label_key()))
                    .disabled(active == AdminSection::Users)
                    .accessibility_id("admin-tab-users")
                    .on_click(cx.listener(Self::on_section_users_click)),
            )
            .child(
                Button::outline("admin-tab-audit", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Clock)
                    .label(text(lang, AdminSection::Audit.label_key()))
                    .disabled(active == AdminSection::Audit)
                    .accessibility_id("admin-tab-audit")
                    .on_click(cx.listener(Self::on_section_audit_click)),
            )
            .child(
                Button::ghost("admin-refresh", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(text(lang, AdminTextKey::Refresh))
                    .disabled(active_loading(active, &self.controller))
                    .accessibility_id("admin-refresh")
                    .on_click(cx.listener(Self::on_refresh_click)),
            )
    }

    // ------------------------------------------------------------------ Users

    fn users_view(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        // 403：只显示真实无权限状态，不渲染搜索、角色按钮等任何可操作控件。
        if let Some(error) = self.controller.users_phase().failure()
            && error.is_forbidden()
        {
            return Self::error_card(
                palette,
                lang,
                "admin-users-forbidden",
                error,
                Some(Self::retry_action(
                    palette,
                    lang,
                    "admin-users-forbidden-retry",
                    cx,
                )),
            );
        }

        let search_slot: AnyElement = match &self.search_input {
            Some(input) => div()
                .flex_1()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .aria_label(text(lang, AdminTextKey::SearchLabel))
                        .accessibility_id("admin-search"),
                )
                .into_any_element(),
            None => div().flex_1().min_w_0().into_any_element(),
        };
        let refreshing = self.controller.users_phase().is_loading();
        let has_search = self
            .controller
            .users_query()
            .search
            .as_deref()
            .is_some_and(|search| !search.is_empty());
        let toolbar = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .child(search_slot)
            .child(
                Button::outline("admin-search", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Search)
                    .label(text(lang, AdminTextKey::SearchLabel))
                    .disabled(refreshing)
                    .accessibility_id("admin-search")
                    .on_click(cx.listener(Self::on_search_click)),
            )
            .when(has_search, |this| {
                this.child(
                    Button::ghost("admin-clear-search", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Close)
                        .label(text(lang, AdminTextKey::ClearSearch))
                        .disabled(refreshing)
                        .accessibility_id("admin-clear-search")
                        .on_click(cx.listener(Self::clear_search_click)),
                )
            });

        let feedback: Option<AnyElement> = match self.controller.role_change() {
            AdminPhase::Idle => None,
            AdminPhase::Loading => Some(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Icon::new(IconKind::Spinner)
                            .size(14.0)
                            .color(color(palette.label.tertiary)),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, AdminTextKey::RoleChangeLoading)),
                    )
                    .into_any_element(),
            ),
            AdminPhase::Ready(receipt) => Some(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Icon::new(IconKind::CircleCheck)
                            .size(16.0)
                            .color(color(palette.accessible.success)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(format!(
                            "{} — {} → {}",
                            text(lang, AdminTextKey::RoleChangeSuccess),
                            role_label(lang, &receipt.previous_role),
                            role_label(lang, &receipt.user.role)
                        )),
                    )
                    .child(
                        Button::ghost("admin-dismiss-feedback", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .aria_label(text(lang, AdminTextKey::ClearSearch))
                            .accessibility_id("admin-dismiss-feedback")
                            .on_click(cx.listener(Self::on_dismiss_feedback)),
                    )
                    .into_any_element(),
            ),
            AdminPhase::Failed(error) => {
                let dismiss = Button::ghost("admin-dismiss-feedback", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Close)
                    .aria_label(text(lang, AdminTextKey::ClearSearch))
                    .accessibility_id("admin-dismiss-feedback")
                    .on_click(cx.listener(Self::on_dismiss_feedback))
                    .into_any_element();
                Some(Self::error_card(
                    palette,
                    lang,
                    "admin-role-error",
                    error,
                    Some(dismiss),
                ))
            }
        };

        let body: AnyElement = match self.controller.users_phase() {
            AdminPhase::Idle | AdminPhase::Loading => Self::loading_card(palette, lang),
            AdminPhase::Failed(error) => Self::error_card(
                palette,
                lang,
                "admin-users-error",
                error,
                Some(Self::retry_action(palette, lang, "admin-users-retry", cx)),
            ),
            AdminPhase::Ready(page) => {
                if page.items.is_empty() {
                    let (title_key, icon) = if has_search {
                        (AdminTextKey::UsersEmptySearch, IconKind::Search)
                    } else {
                        (AdminTextKey::UsersEmpty, IconKind::User)
                    };
                    Self::state_card(
                        palette,
                        "admin-users-empty",
                        icon,
                        palette.label.tertiary,
                        text(lang, title_key),
                        String::new(),
                        None,
                    )
                } else {
                    let busy = self.controller.role_change_pending();
                    let mut list = Self::card(palette)
                        .id("admin-users-list")
                        .accessibility_id("admin-users-list");
                    for (index, user) in page.items.iter().enumerate() {
                        if index > 0 {
                            list = list.child(Self::divider(palette));
                        }
                        list = list.child(Self::user_row(palette, lang, user, busy, cx));
                    }
                    let pagination = div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
                        .px(px(DSH_SPACE_12))
                        .py(px(DSH_SPACE_10))
                        .child(
                            Button::outline("admin-users-prev", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::ChevronLeft)
                                .label(text(lang, AdminTextKey::Previous))
                                .disabled(!self.controller.can_prev_users() || busy)
                                .accessibility_id("admin-users-prev")
                                .on_click(cx.listener(Self::on_users_prev_click)),
                        )
                        .child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(page_info(
                                lang,
                                page.offset,
                                page.items.len(),
                                page.total,
                                page.limit,
                            )),
                        )
                        .child(
                            Button::outline("admin-users-next", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::ChevronRight)
                                .label(text(lang, AdminTextKey::Next))
                                .disabled(!self.controller.can_next_users() || busy)
                                .accessibility_id("admin-users-next")
                                .on_click(cx.listener(Self::on_users_next_click)),
                        );
                    list.child(Self::divider(palette))
                        .child(pagination)
                        .into_any_element()
                }
            }
        };

        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(toolbar)
            .when_some(feedback, |this, feedback| this.child(feedback))
            .child(body)
            .into_any_element()
    }

    fn clear_search_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_search(window, cx);
    }

    fn user_row(
        palette: Palette,
        lang: Lang,
        user: &AdminUser,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let display_name = if !user.name.trim().is_empty() {
            user.name.trim().to_owned()
        } else if !user.username.trim().is_empty() {
            user.username.trim().to_owned()
        } else {
            user.email.trim().to_owned()
        };
        let mut secondary = Vec::new();
        if !user.email.trim().is_empty() {
            secondary.push(user.email.trim().to_owned());
        }
        if !user.username.trim().is_empty() {
            secondary.push(format!("@{}", user.username.trim()));
        }
        secondary.push(format!(
            "{} · {}",
            text(lang, AdminTextKey::AuditTime),
            format_timestamp(user.created_at)
        ));

        let mut actions = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .gap(px(DSH_SPACE_6))
            .min_w_0();
        actions = actions.child(
            apply_type(
                div().min_w_0().text_color(color(palette.label.tertiary)),
                DSH_TYPE_MICRO,
            )
            .child(text(lang, AdminTextKey::ChangeRoleTo)),
        );
        for role in ADMIN_ASSIGNABLE_ROLES {
            if role == user.role {
                continue;
            }
            let target = user.id.clone();
            let role_label_text = role_label(lang, role);
            let aria = format!(
                "{}: {}",
                text(lang, AdminTextKey::ChangeRoleTo),
                role_label_text
            );
            actions = actions.child(
                Button::outline(format!("admin-role-{}-{role}", user.id), palette)
                    .size(ButtonSize::Sm)
                    .label(role_label_text)
                    .aria_label(aria)
                    .disabled(busy)
                    .accessibility_id(format!("admin-role-{}-{role}", user.id))
                    .on_click(cx.listener(
                        move |this: &mut AdminPage,
                              _: &ClickEvent,
                              _window: &mut Window,
                              cx: &mut Context<AdminPage>| {
                            this.change_role(&target, role, cx);
                        },
                    )),
            );
        }

        div()
            .id(format!("admin-user-{}", user.id))
            .accessibility_id(format!("admin-user-{}", user.id))
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap(px(DSH_SPACE_10))
            .w_full()
            .min_w_0()
            .min_h(px(ADMIN_ROW_MIN_HEIGHT))
            .p(px(DSH_SPACE_12))
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(display_name),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(secondary.join(" · ")),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format!(
                            "{}: {}",
                            text(lang, AdminTextKey::AuditActor),
                            user.id
                        )),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .items_end()
                    .gap(px(DSH_SPACE_6))
                    .min_w_0()
                    .child(
                        Badge::new(palette, role_label(lang, &user.role))
                            .tone(role_tone(&user.role)),
                    )
                    .child(actions),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------------ Audit

    fn audit_view(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        if let Some(error) = self.controller.audit_phase().failure()
            && error.is_forbidden()
        {
            return Self::error_card(
                palette,
                lang,
                "admin-audit-forbidden",
                error,
                Some(Self::retry_action(
                    palette,
                    lang,
                    "admin-audit-forbidden-retry",
                    cx,
                )),
            );
        }

        let coverage = apply_type(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(palette.label.tertiary)),
            DSH_TYPE_SMALL,
        )
        .child(text(lang, AdminTextKey::AuditCoverage));

        let body: AnyElement = match self.controller.audit_phase() {
            AdminPhase::Idle | AdminPhase::Loading => Self::loading_card(palette, lang),
            AdminPhase::Failed(error) => Self::error_card(
                palette,
                lang,
                "admin-audit-error",
                error,
                Some(Self::retry_action(palette, lang, "admin-audit-retry", cx)),
            ),
            AdminPhase::Ready(page) => {
                if page.items.is_empty() {
                    Self::state_card(
                        palette,
                        "admin-audit-empty",
                        IconKind::Clock,
                        palette.label.tertiary,
                        text(lang, AdminTextKey::AuditEmpty),
                        String::new(),
                        None,
                    )
                } else {
                    let mut list = Self::card(palette)
                        .id("admin-audit-list")
                        .accessibility_id("admin-audit-list");
                    for (index, event) in page.items.iter().enumerate() {
                        if index > 0 {
                            list = list.child(Self::divider(palette));
                        }
                        list = list.child(Self::audit_row(palette, lang, event, cx));
                    }
                    let pagination = div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(px(DSH_SPACE_8))
                        .w_full()
                        .min_w_0()
                        .px(px(DSH_SPACE_12))
                        .py(px(DSH_SPACE_10))
                        .child(
                            Button::outline("admin-audit-prev", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::ChevronLeft)
                                .label(text(lang, AdminTextKey::Previous))
                                .disabled(!self.controller.can_prev_audit())
                                .accessibility_id("admin-audit-prev")
                                .on_click(cx.listener(Self::on_audit_prev_click)),
                        )
                        .child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(page_info(
                                lang,
                                page.offset,
                                page.items.len(),
                                page.total,
                                page.limit,
                            )),
                        )
                        .child(
                            Button::outline("admin-audit-next", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::ChevronRight)
                                .label(text(lang, AdminTextKey::Next))
                                .disabled(!self.controller.can_next_audit())
                                .accessibility_id("admin-audit-next")
                                .on_click(cx.listener(Self::on_audit_next_click)),
                        );
                    list.child(Self::divider(palette))
                        .child(pagination)
                        .into_any_element()
                }
            }
        };

        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .child(coverage)
            .child(body)
            .into_any_element()
    }

    fn audit_row(
        palette: Palette,
        lang: Lang,
        event: &chiron_client::AuditEvent,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut target = event.target_type.trim().to_owned();
        if !event.target_id.trim().is_empty() {
            if !target.is_empty() {
                target.push(' ');
            }
            target.push_str(event.target_id.trim());
        }
        div()
            .id(format!("admin-audit-{}", event.id))
            .accessibility_id(format!("admin-audit-{}", event.id))
            .flex_row_dir(cx)
            .items_start()
            .justify_between()
            .flex_wrap()
            .gap(px(DSH_SPACE_10))
            .w_full()
            .min_w_0()
            .min_h(px(ADMIN_ROW_MIN_HEIGHT))
            .p(px(DSH_SPACE_12))
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CODE_SMALL,
                        )
                        .child(event.action.clone()),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(format!(
                            "{}: {} · {}: {}",
                            text(lang, AdminTextKey::AuditActor),
                            event.actor_user_id,
                            text(lang, AdminTextKey::AuditTarget),
                            target
                        )),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_CODE_SMALL,
                        )
                        .child(format!(
                            "{}: {}",
                            text(lang, AdminTextKey::AuditDetails),
                            compact_details(&event.details)
                        )),
                    ),
            )
            .child(
                apply_type(
                    div().flex_none().text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(format_timestamp(event.created_at)),
            )
            .into_any_element()
    }

    // ------------------------------------------------------------------ 未实现说明

    fn unimplemented_card(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Self::card(palette)
            .id("admin-unimplemented")
            .accessibility_id("admin-unimplemented")
            .p(px(DSH_SPACE_12))
            .gap(px(DSH_SPACE_6))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Icon::new(IconKind::Info)
                            .size(14.0)
                            .color(color(palette.label.tertiary)),
                    )
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.primary)),
                            DSH_TYPE_BASE_16_STRONG,
                        )
                        .child(text(lang, AdminTextKey::UnimplementedTitle)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, AdminTextKey::UnimplementedBody)),
            )
            .into_any_element()
    }

    fn content(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let section: AnyElement = match self.controller.section() {
            AdminSection::Users => self.users_view(palette, lang, cx),
            AdminSection::Audit => self.audit_view(palette, lang, cx),
        };
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_24))
            .child(section)
            .child(self.unimplemented_card(palette, lang, cx))
            .into_any_element()
    }
}

fn active_loading(section: AdminSection, controller: &AdminController) -> bool {
    match section {
        AdminSection::Users => controller.users_phase().is_loading(),
        AdminSection::Audit => controller.audit_phase().is_loading(),
    }
}

impl Render for AdminPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_search_input(window, cx);
        self.ensure_section_loaded(cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let content = self.content(palette, lang, cx);
        div()
            .id("admin-page")
            .accessibility_id("admin-page")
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
                    .max_w(px(ADMIN_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_24))
                    .px(px(DSH_SPACE_24))
                    .pt(px(DSH_SPACE_24))
                    .pb(px(DSH_SPACE_32))
                    .child(self.header(palette, lang))
                    .child(self.tabs(palette, lang, cx))
                    .child(content),
            )
    }
}

// ---------------------------------------------------------------------------
// 测试：本地 fake source，无网络、无窗口
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{
        AdminUser, AdminUserPage, AdminUserQuery, AuditEvent, AuditPage, AuditQuery, ClientError,
        TransportErrorKind,
    };

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    use super::{
        ADMIN_ASSIGNABLE_ROLES, ADMIN_ROLE_ADMIN, ADMIN_ROLE_LEGACY_USER, ADMIN_ROLE_MEMBER,
        ADMIN_ROLE_OWNER, ADMIN_ROLE_READONLY, ADMIN_TEXT, AdminController, AdminError,
        AdminErrorKind, AdminEvent, AdminFuture, AdminPage, AdminPhase, AdminSection, AdminSource,
        AdminTextKey, RoleChangeReceipt, error_body, error_title, format_timestamp, page_info,
        role_label, role_tone, text,
    };
    use crate::components::BadgeTone;
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    #[derive(Default)]
    struct FakeState {
        users: Option<Result<AdminUserPage, ClientError>>,
        role: Option<Result<AdminUser, ClientError>>,
        audit: Option<Result<AuditPage, ClientError>>,
        users_calls: u32,
        role_calls: u32,
        audit_calls: u32,
        last_users_query: Option<AdminUserQuery>,
        last_role_request: Option<(String, String)>,
        last_audit_query: Option<AuditQuery>,
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new(
            users: Result<AdminUserPage, ClientError>,
            role: Result<AdminUser, ClientError>,
            audit: Result<AuditPage, ClientError>,
        ) -> Self {
            Self {
                state: Mutex::new(FakeState {
                    users: Some(users),
                    role: Some(role),
                    audit: Some(audit),
                    ..FakeState::default()
                }),
            }
        }

        fn set_users(&self, result: Result<AdminUserPage, ClientError>) {
            self.state.lock().expect("fake state").users = Some(result);
        }

        fn set_role(&self, result: Result<AdminUser, ClientError>) {
            self.state.lock().expect("fake state").role = Some(result);
        }

        fn set_audit(&self, result: Result<AuditPage, ClientError>) {
            self.state.lock().expect("fake state").audit = Some(result);
        }

        fn stats(&self) -> (u32, u32, u32) {
            let state = self.state.lock().expect("fake state");
            (state.users_calls, state.role_calls, state.audit_calls)
        }

        fn last_users_query(&self) -> Option<AdminUserQuery> {
            self.state
                .lock()
                .expect("fake state")
                .last_users_query
                .clone()
        }

        fn last_role_request(&self) -> Option<(String, String)> {
            self.state
                .lock()
                .expect("fake state")
                .last_role_request
                .clone()
        }

        fn last_audit_query(&self) -> Option<AuditQuery> {
            self.state
                .lock()
                .expect("fake state")
                .last_audit_query
                .clone()
        }
    }

    impl AdminSource for FakeSource {
        fn list_users(
            &self,
            query: AdminUserQuery,
        ) -> AdminFuture<'_, Result<AdminUserPage, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.users_calls += 1;
                state.last_users_query = Some(query);
                state.users.clone().expect("fake users result must be set")
            })
        }

        fn change_user_role(
            &self,
            user_id: String,
            role: String,
        ) -> AdminFuture<'_, Result<AdminUser, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.role_calls += 1;
                state.last_role_request = Some((user_id, role));
                state.role.clone().expect("fake role result must be set")
            })
        }

        fn list_audit(&self, query: AuditQuery) -> AdminFuture<'_, Result<AuditPage, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.audit_calls += 1;
                state.last_audit_query = Some(query);
                state.audit.clone().expect("fake audit result must be set")
            })
        }
    }

    /// 测试用：fake source 的 future 永远立即就绪，无需运行时。
    fn block_on_ready<F: Future>(future: F) -> F::Output {
        let mut future = pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("fake source future must be immediately ready"),
        }
    }

    fn user(id: &str, role: &str) -> AdminUser {
        AdminUser {
            id: id.to_owned(),
            username: format!("{id}_name"),
            name: format!("User {id}"),
            email: format!("{id}@example.com"),
            role: role.to_owned(),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_001,
        }
    }

    fn users_page(items: Vec<AdminUser>, total: u64, limit: u32, offset: u32) -> AdminUserPage {
        AdminUserPage {
            items,
            total,
            limit,
            offset,
        }
    }

    fn audit_event(id: &str, target: &str) -> AuditEvent {
        AuditEvent {
            id: id.to_owned(),
            tenant_id: 1,
            actor_user_id: "usr_owner".to_owned(),
            action: "admin.user.role_updated".to_owned(),
            target_type: "user".to_owned(),
            target_id: target.to_owned(),
            details: serde_json::json!({"previous_role": "member", "new_role": "admin"}),
            created_at: 1_700_000_000_002,
        }
    }

    fn audit_page(items: Vec<AuditEvent>, total: u64, limit: u32, offset: u32) -> AuditPage {
        AuditPage {
            items,
            total,
            limit,
            offset,
        }
    }

    fn empty_page() -> AdminUserPage {
        users_page(Vec::new(), 0, 2, 0)
    }

    fn empty_audit() -> AuditPage {
        audit_page(Vec::new(), 0, 2, 0)
    }

    fn http_error(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some("redacted".to_owned()),
        }
    }

    fn load_users(
        controller: &mut AdminController,
        source: &Arc<FakeSource>,
    ) -> Option<AdminEvent> {
        let epoch = controller.begin_users_load().expect("begin users load");
        let query = controller.users_query().clone();
        let result = block_on_ready(source.list_users(query))
            .map_err(|error| AdminError::from_client(&error));
        controller.apply_users_load(epoch, result)
    }

    fn load_audit(
        controller: &mut AdminController,
        source: &Arc<FakeSource>,
    ) -> Option<AdminEvent> {
        let epoch = controller.begin_audit_load().expect("begin audit load");
        let query = controller.audit_query().clone();
        let result = block_on_ready(source.list_audit(query))
            .map_err(|error| AdminError::from_client(&error));
        controller.apply_audit_load(epoch, result)
    }

    fn change_role(
        controller: &mut AdminController,
        source: &Arc<FakeSource>,
        user_id: &str,
        role: &str,
    ) -> Option<AdminEvent> {
        let epoch = controller
            .begin_role_change(user_id, role)
            .expect("begin role change");
        let result = block_on_ready(source.change_user_role(user_id.to_owned(), role.to_owned()))
            .map_err(|error| AdminError::from_client(&error));
        controller.apply_role_change(epoch, result)
    }

    #[test]
    fn fake_source_load_search_pagination_and_errors() {
        let source = Arc::new(FakeSource::new(
            Ok(users_page(
                vec![user("usr_member", "member"), user("usr_reader", "readonly")],
                3,
                2,
                0,
            )),
            Ok(user("usr_member", "admin")),
            Ok(empty_audit()),
        ));
        let mut controller = AdminController::new(source.clone());
        assert_eq!(controller.users_phase(), &AdminPhase::Idle);
        assert!(controller.users_page().is_none());
        assert_eq!(controller.section(), AdminSection::Users);
        assert!(controller.select_section(AdminSection::Audit));
        assert!(!controller.select_section(AdminSection::Audit));
        assert!(controller.select_section(AdminSection::Users));

        // First page: real list, total/limit/offset decide pagination.
        assert!(load_users(&mut controller, &source).is_none());
        let page = controller.users_page().expect("ready page");
        assert_eq!((page.total, page.limit, page.offset), (3, 2, 0));
        assert_eq!(page.items.len(), 2);
        assert!(controller.can_next_users());
        assert!(!controller.can_prev_users());
        assert!(!controller.audit_is_stale());
        let query = source.last_users_query().expect("query recorded");
        assert_eq!((query.limit, query.offset), (50, 0));
        assert!(query.search.is_none());
        assert_eq!(source.stats(), (1, 0, 0));

        // Loading is not re-entrant; a stale epoch cannot apply over the current load.
        let stale = controller.begin_users_load().expect("loading starts");
        assert!(controller.users_phase().is_loading());
        assert!(controller.begin_users_load().is_none());
        assert!(
            controller
                .apply_users_load(stale + 1, Ok(empty_page()))
                .is_none()
        );
        assert!(controller.users_phase().is_loading(), "stale epoch ignored");
        source.set_users(Ok(users_page(
            vec![user("usr_member", "member"), user("usr_reader", "readonly")],
            3,
            2,
            0,
        )));
        let result = block_on_ready(source.list_users(controller.users_query().clone()))
            .map_err(|error| AdminError::from_client(&error));
        assert!(controller.apply_users_load(stale, result).is_none());
        let page = controller.users_page().expect("first page ready");
        assert_eq!((page.offset, page.items.len()), (0, 2));
        assert!(controller.can_next_users());
        assert!(!controller.can_prev_users());
        assert_eq!(source.stats(), (2, 0, 0));

        // Next page only changes the query offset; a repeat click is ignored until reload.
        assert!(controller.step_users_page(true));
        assert_eq!(controller.users_query().offset, 2);
        assert!(
            !controller.step_users_page(true),
            "already stepped, reload first"
        );
        source.set_users(Ok(users_page(vec![user("usr_owner", "owner")], 3, 2, 2)));
        assert!(load_users(&mut controller, &source).is_none());
        let page = controller.users_page().expect("second page ready");
        assert_eq!((page.offset, page.items.len()), (2, 1));
        assert!(!controller.can_next_users());
        assert!(controller.can_prev_users());
        assert_eq!(source.last_users_query().expect("query").offset, 2);
        assert!(controller.step_users_page(false));
        assert_eq!(controller.users_query().offset, 0);
        assert!(
            !controller.step_users_page(false),
            "repeat click ignored until reload"
        );

        // Search trims input, resets to the first page, and de-duplicates identical queries.
        assert!(controller.set_users_search("  alice  "));
        assert_eq!(controller.users_query().search.as_deref(), Some("alice"));
        assert_eq!(controller.users_query().offset, 0);
        assert!(!controller.set_users_search("alice"));
        assert!(controller.set_users_search("   "));
        assert!(controller.users_query().search.is_none());
        assert!(!controller.set_users_search(""));

        // 403 is a real forbidden state, never an empty list and never an auth event.
        source.set_users(Err(http_error(403, "forbidden")));
        assert!(load_users(&mut controller, &source).is_none());
        let error = controller
            .users_phase()
            .failure()
            .expect("forbidden failure")
            .to_owned();
        assert_eq!(error.kind, AdminErrorKind::Forbidden);
        assert_eq!(error.status, Some(403));
        assert!(error.is_forbidden());
        assert!(!error.is_unauthenticated());
        assert!(controller.users_page().is_none());
        assert!(!controller.can_next_users());
        assert!(!controller.can_prev_users());
        assert!(!controller.step_users_page(true));

        // A 401 returns the Unauthenticated event for the Shell.
        source.set_users(Err(ClientError::Unauthenticated("expired".to_owned())));
        assert_eq!(
            load_users(&mut controller, &source),
            Some(AdminEvent::Unauthenticated)
        );
        assert!(
            controller
                .users_phase()
                .failure()
                .expect("failure")
                .is_unauthenticated()
        );
    }

    #[test]
    fn role_changes_update_rows_mark_audit_stale_and_keep_real_failures() {
        let source = Arc::new(FakeSource::new(
            Ok(users_page(
                vec![user("usr_member", "member"), user("usr_reader", "readonly")],
                2,
                50,
                0,
            )),
            Ok(user("usr_member", "admin")),
            Ok(audit_page(
                vec![audit_event("audit_old", "usr_other")],
                1,
                2,
                0,
            )),
        ));
        let mut controller = AdminController::new(source.clone());
        assert!(load_users(&mut controller, &source).is_none());

        // Load audit first (2 per page, one existing event).
        assert!(controller.select_section(AdminSection::Audit));
        assert!(load_audit(&mut controller, &source).is_none());
        let audit = controller.audit_page().expect("audit ready");
        assert_eq!(audit.total, 1);
        assert!(!controller.audit_is_stale());
        assert_eq!(source.last_audit_query().expect("audit query").limit, 50);
        assert!(controller.select_section(AdminSection::Users));

        // Begin a real role change; no second concurrent change is allowed.
        let epoch = controller
            .begin_role_change("usr_member", "admin")
            .expect("begin role change");
        assert!(controller.role_change_pending());
        assert!(
            controller
                .begin_role_change("usr_reader", "member")
                .is_none()
        );
        let request = source.last_role_request();
        assert!(
            request.is_none(),
            "no request is made until the source is called"
        );
        let result =
            block_on_ready(source.change_user_role("usr_member".to_owned(), "admin".to_owned()))
                .map_err(|error| AdminError::from_client(&error));
        assert_eq!(
            source.last_role_request(),
            Some(("usr_member".to_owned(), "admin".to_owned()))
        );
        assert!(controller.apply_role_change(epoch, result).is_none());
        assert!(!controller.role_change_pending());
        assert_eq!(
            controller.role_change(),
            &AdminPhase::Ready(RoleChangeReceipt {
                user: user("usr_member", "admin"),
                previous_role: "member".to_owned(),
            })
        );
        // The current page row reflects the gateway's result, not a local guess.
        let row = controller
            .users_page()
            .expect("users ready")
            .items
            .iter()
            .find(|item| item.id == "usr_member")
            .expect("member row");
        assert_eq!(row.role, "admin");
        assert!(controller.audit_is_stale());

        // The old audit list is now stale; selecting Audit + reload replaces it with real data.
        source.set_audit(Ok(audit_page(
            vec![
                audit_event("audit_new", "usr_member"),
                audit_event("audit_old", "usr_other"),
            ],
            2,
            2,
            0,
        )));
        assert!(controller.select_section(AdminSection::Audit));
        assert!(load_audit(&mut controller, &source).is_none());
        assert!(!controller.audit_is_stale());
        assert_eq!(
            controller
                .audit_page()
                .expect("fresh audit")
                .items
                .first()
                .expect("newest event")
                .target_id,
            "usr_member"
        );

        // Already-applied epochs and duplicate role targets are rejected locally.
        assert!(
            controller
                .apply_role_change(epoch, Ok(user("usr_member", "owner")))
                .is_none()
        );
        assert!(controller.select_section(AdminSection::Users));
        assert!(
            controller
                .begin_role_change("usr_member", "admin")
                .is_none()
        );
        assert!(
            controller
                .begin_role_change("usr_member", "superadmin")
                .is_none()
        );
        assert!(
            controller
                .begin_role_change("usr_missing", "admin")
                .is_none()
        );
        assert!(controller.begin_role_change("usr_reader", "user").is_none());

        // 403 from the server: real failure, row unchanged, no success receipt.
        source.set_role(Err(http_error(403, "forbidden")));
        assert!(change_role(&mut controller, &source, "usr_reader", "admin").is_none());
        let error = *controller
            .role_change()
            .failure()
            .expect("forbidden failure");
        assert_eq!(error.kind, AdminErrorKind::Forbidden);
        assert_eq!(
            controller
                .users_page()
                .expect("users ready")
                .items
                .iter()
                .find(|item| item.id == "usr_reader")
                .expect("reader row")
                .role,
            "readonly"
        );
        controller.clear_role_feedback();
        assert_eq!(controller.role_change(), &AdminPhase::Idle);

        // 409 (last owner) is preserved as its own category, not collapsed into 403.
        source.set_role(Err(http_error(409, "conflict")));
        assert!(change_role(&mut controller, &source, "usr_reader", "member").is_none());
        let error = *controller
            .role_change()
            .failure()
            .expect("conflict failure");
        assert_eq!(error.kind, AdminErrorKind::Conflict);
        assert_eq!(error.status, Some(409));

        // 401 emits the auth event and records the failure.
        source.set_role(Err(ClientError::Unauthenticated("expired".to_owned())));
        assert_eq!(
            change_role(&mut controller, &source, "usr_reader", "member"),
            Some(AdminEvent::Unauthenticated)
        );
        assert!(
            controller
                .role_change()
                .failure()
                .expect("failure")
                .is_unauthenticated()
        );

        // Audit pagination uses real total/has_more and only mutates the query offset.
        assert!(controller.select_section(AdminSection::Audit));
        source.set_audit(Ok(audit_page(
            vec![audit_event("a1", "u1"), audit_event("a2", "u2")],
            3,
            2,
            0,
        )));
        assert!(load_audit(&mut controller, &source).is_none());
        assert!(controller.can_next_audit());
        assert!(!controller.can_prev_audit());
        assert!(controller.step_audit_page(true));
        assert_eq!(controller.audit_query().offset, 2);
        assert!(
            !controller.step_audit_page(true),
            "already stepped, reload first"
        );
        // Next page with only one leftover event: has_more becomes false.
        source.set_audit(Ok(audit_page(vec![audit_event("a3", "u3")], 3, 2, 2)));
        assert!(load_audit(&mut controller, &source).is_none());
        assert!(!controller.can_next_audit());
        assert!(controller.can_prev_audit());
        assert!(!controller.step_audit_page(true));
        assert!(controller.step_audit_page(false));
        assert_eq!(controller.audit_query().offset, 0);
        assert!(
            !controller.step_audit_page(false),
            "repeat click ignored until reload"
        );
    }

    #[test]
    fn error_classification_distinguishes_auth_forbidden_bad_request_not_found_conflict_and_server()
    {
        let cases: &[(ClientError, AdminErrorKind, Option<u16>)] = &[
            (
                http_error(400, "bad_request"),
                AdminErrorKind::BadRequest,
                Some(400),
            ),
            (
                http_error(403, "forbidden"),
                AdminErrorKind::Forbidden,
                Some(403),
            ),
            (
                http_error(404, "not_found"),
                AdminErrorKind::NotFound,
                Some(404),
            ),
            (
                http_error(409, "conflict"),
                AdminErrorKind::Conflict,
                Some(409),
            ),
            (
                http_error(500, "internal_error"),
                AdminErrorKind::Server,
                Some(500),
            ),
            (
                http_error(401, "unauthorized"),
                AdminErrorKind::Unauthenticated,
                Some(401),
            ),
            (
                ClientError::Unauthenticated("x".to_owned()),
                AdminErrorKind::Unauthenticated,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "t".to_owned(),
                },
                AdminErrorKind::Timeout,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "t".to_owned(),
                },
                AdminErrorKind::Network,
                None,
            ),
            (
                ClientError::Config("c".to_owned()),
                AdminErrorKind::Configuration,
                None,
            ),
            (
                ClientError::Unsupported("u".to_owned()),
                AdminErrorKind::Unsupported,
                None,
            ),
            (
                ClientError::InvalidResponse("i".to_owned()),
                AdminErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::ResponseTooLarge { limit: 1 },
                AdminErrorKind::ResponseTooLarge,
                None,
            ),
            (http_error(418, "teapot"), AdminErrorKind::Http, Some(418)),
        ];
        for (client, kind, status) in cases {
            let error = AdminError::from_client(client);
            assert_eq!(error.kind, *kind, "{client:?}");
            assert_eq!(error.status, *status, "{client:?}");
            assert_eq!(
                error.is_unauthenticated(),
                *kind == AdminErrorKind::Unauthenticated
            );
            assert_eq!(error.is_forbidden(), *kind == AdminErrorKind::Forbidden);
        }
        // Server messages are never copied into the page error.
        let error = AdminError::from_client(&ClientError::HttpStatus {
            status: 500,
            code: Some("internal_error".to_owned()),
            message: Some("secret-internal-detail".to_owned()),
        });
        assert_eq!(error.kind, AdminErrorKind::Server);
        let body = error_body(Lang::EnUs, &error);
        assert!(body.contains("HTTP 500"), "{body}");
        assert!(!body.contains("secret-internal-detail"), "{body}");
    }

    #[test]
    fn page_text_is_complete_in_three_languages_and_role_and_error_labels_are_localized() {
        assert_eq!(ADMIN_TEXT.len(), AdminTextKey::ALL.len());
        for key in AdminTextKey::ALL {
            let mut seen = 0;
            for (candidate, zh, en, ar) in ADMIN_TEXT {
                if candidate == key {
                    seen += 1;
                }
                for value in [zh, en, ar] {
                    assert!(!value.trim().is_empty(), "{key:?} has an empty translation");
                }
            }
            assert_eq!(seen, 1, "{key:?} must appear exactly once");
        }
        for lang in Lang::ALL {
            assert!(!text(*lang, AdminTextKey::Subtitle).trim().is_empty());
        }
        assert_ne!(
            text(Lang::ZhCn, AdminTextKey::Subtitle),
            text(Lang::EnUs, AdminTextKey::Subtitle)
        );
        assert!(
            text(Lang::Ar, AdminTextKey::Subtitle)
                .chars()
                .any(|ch| ('\u{0600}'..='\u{06FF}').contains(&ch))
        );
        assert!(Lang::Ar.is_rtl());

        // Role labels in all three languages.
        for lang in Lang::ALL {
            for role in ADMIN_ASSIGNABLE_ROLES {
                assert!(
                    !role_label(*lang, role).trim().is_empty(),
                    "{role} in {lang:?}"
                );
            }
            assert!(!role_label(*lang, ADMIN_ROLE_LEGACY_USER).is_empty());
            assert!(!role_label(*lang, "   ").is_empty());
        }
        assert_eq!(role_label(Lang::ZhCn, ADMIN_ROLE_OWNER), "所有者");
        assert_eq!(role_label(Lang::EnUs, ADMIN_ROLE_ADMIN), "Admin");
        assert_ne!(
            role_label(Lang::EnUs, ADMIN_ROLE_LEGACY_USER),
            role_label(Lang::EnUs, ADMIN_ROLE_MEMBER)
        );
        assert_eq!(role_label(Lang::EnUs, "custom-role"), "custom-role");
        assert_eq!(role_label(Lang::EnUs, "  "), "Unknown role");

        assert_eq!(role_tone(ADMIN_ROLE_OWNER), BadgeTone::Solid);
        assert_eq!(role_tone(ADMIN_ROLE_ADMIN), BadgeTone::Info);
        assert_eq!(role_tone(ADMIN_ROLE_MEMBER), BadgeTone::Neutral);
        assert_eq!(role_tone(ADMIN_ROLE_READONLY), BadgeTone::Outline);
        assert_eq!(role_tone(ADMIN_ROLE_LEGACY_USER), BadgeTone::Warning);
        assert_eq!(role_tone("custom"), BadgeTone::Danger);

        // Error titles/bodies are localized and keep the real HTTP status.
        for lang in Lang::ALL {
            for (status, kind) in [
                (400, AdminErrorKind::BadRequest),
                (403, AdminErrorKind::Forbidden),
                (404, AdminErrorKind::NotFound),
                (409, AdminErrorKind::Conflict),
                (500, AdminErrorKind::Server),
            ] {
                let error = AdminError {
                    kind,
                    status: Some(status),
                };
                assert!(!error_title(*lang, &error).trim().is_empty());
                let body = error_body(*lang, &error);
                assert!(body.contains(&format!("HTTP {status}")), "{body}");
            }
        }
        assert_ne!(
            error_body(
                Lang::ZhCn,
                &AdminError {
                    kind: AdminErrorKind::Forbidden,
                    status: Some(403)
                }
            ),
            error_body(
                Lang::EnUs,
                &AdminError {
                    kind: AdminErrorKind::Forbidden,
                    status: Some(403)
                }
            )
        );
    }

    #[test]
    fn timestamps_pagination_and_section_labels_are_computed_from_real_values() {
        assert_eq!(format_timestamp(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_timestamp(-1), "1970-01-01 00:00:00 UTC");
        assert_eq!(
            format_timestamp(1_700_000_000_000),
            "2023-11-14 22:13:20 UTC"
        );
        assert_eq!(
            format_timestamp(1_700_000_000_999),
            "2023-11-14 22:13:20 UTC"
        );
        assert_eq!(
            format_timestamp(1_709_164_800_000),
            "2024-02-29 00:00:00 UTC"
        );

        // Page info reflects the real server-echoed limit / offset / total.
        assert_eq!(page_info(Lang::EnUs, 0, 2, 5, 2), "Page 1 / 3 · 1–2 / 5");
        assert_eq!(page_info(Lang::EnUs, 2, 2, 5, 2), "Page 2 / 3 · 3–4 / 5");
        assert_eq!(page_info(Lang::EnUs, 4, 1, 5, 2), "Page 3 / 3 · 5–5 / 5");
        assert_eq!(page_info(Lang::EnUs, 0, 0, 0, 2), "Page 1 / 1 · 0–0 / 0");
        assert_eq!(page_info(Lang::Ar, 0, 2, 5, 2), "صفحة 1 / 3 · 1–2 / 5");

        assert_eq!(AdminSection::ALL.len(), 2);
        assert_eq!(AdminSection::Users.label_key(), AdminTextKey::TabUsers);
        assert_eq!(AdminSection::Audit.label_key(), AdminTextKey::TabAudit);
        assert_ne!(
            AdminSection::Users.label_key(),
            AdminSection::Audit.label_key()
        );
    }

    #[test]
    fn page_constructors_setters_and_getters_work_without_rendering() {
        let source = Arc::new(FakeSource::new(
            Ok(empty_page()),
            Ok(user("u", "member")),
            Ok(empty_audit()),
        ));
        let dynamic: Arc<dyn AdminSource> = source;
        let mut page = AdminPage::with_source(dynamic, ThemeName::ChironLight, Lang::EnUs);
        assert_eq!(page.controller().users_phase(), &AdminPhase::Idle);
        assert_eq!(page.controller().audit_phase(), &AdminPhase::Idle);
        assert_eq!(page.controller().section(), AdminSection::Users);
        assert_eq!(page.theme_name(), ThemeName::ChironLight);
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironLight));
        assert_eq!(page.lang(), Lang::EnUs);
        assert!(!page.controller().audit_is_stale());

        assert!(!page.set_lang(Lang::EnUs));
        assert!(page.set_lang(Lang::Ar));
        assert!(page.lang().is_rtl());
        assert!(!page.set_theme(ThemeName::ChironLight));
        assert!(page.set_theme(ThemeName::ChironDark));
        assert_eq!(page.dsh_theme(), dsh_theme_for(ThemeName::ChironDark));
        assert_eq!(page.theme_name(), ThemeName::ChironDark);
    }
}
