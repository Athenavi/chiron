//! 三语核心文案表（`zh-CN` / `en-US` / `ar`）与 RTL 标志。
//!
//! PRD §7.8 要求保留 `zh-CN`、`en-US`、`ar` 三语言，`ar` 启用 RTL 全局布局；
//! 旧前端的 `check-i18n-*` 守卫改写为本模块的单元测试：
//!
//! - 每个 [`Msg`] 在三种语言中都有非空译文（缺 key 守卫）；
//! - 表内 key 不重复、不遗漏；
//! - 缺 key 时回退英文 [`Lang::EnUs`]；英文也没有时回退 key 本身（永不返回空串）；
//! - [`Lang::is_rtl`] 仅 `ar` 为真（RTL 布局守卫）。
//!
//! 文案为精炼的原创短句，不复制旧 locale 文件内容；后续可由构建期资源生成替换。

use serde::{Deserialize, Serialize};

/// 应用界面语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Lang {
    /// 简体中文（`zh-CN`）。
    #[serde(rename = "zh-CN")]
    ZhCn,
    /// 英文（`en-US`）。
    #[serde(rename = "en-US")]
    EnUs,
    /// 阿拉伯语（`ar`，RTL）。
    #[serde(rename = "ar")]
    Ar,
}

impl Lang {
    /// 全部支持的语言（顺序即设置页展示顺序）。
    pub const ALL: &'static [Lang] = &[Self::ZhCn, Self::EnUs, Self::Ar];

    /// 回退语言（文案缺失时）。
    pub const FALLBACK: Lang = Self::EnUs;

    /// 默认语言（与服务端/client 的 `DEFAULT_LANGUAGE` 一致；入口 seed 应引用它）。
    pub const DEFAULT: Lang = Self::ZhCn;

    /// BCP-47 语言标签。
    pub const fn tag(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
            Self::Ar => "ar",
        }
    }

    /// 语言自称（设置页展示用，不随当前语言变化）。
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::EnUs => "English",
            Self::Ar => "العربية",
        }
    }

    /// 是否为从右到左（RTL）语言。
    pub const fn is_rtl(self) -> bool {
        matches!(self, Self::Ar)
    }

    /// 按语言标签解析（大小写不敏感，`zh-CN` / `zh_Hans` / `zh` 均归为简体中文）。
    ///
    /// 无法识别时返回 `None`，由调用方回退到 [`Lang::DEFAULT`]。
    pub fn from_tag(tag: &str) -> Option<Self> {
        let normalized = tag.trim().to_ascii_lowercase();
        let primary = normalized.split(['-', '_']).next().unwrap_or_default();
        match primary {
            "zh" => Some(Self::ZhCn),
            "en" => Some(Self::EnUs),
            "ar" => Some(Self::Ar),
            _ => None,
        }
    }
}

/// 应用文案 key。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Msg {
    /// 应用名（品牌，不翻译）。
    AppName,
    /// 导航：首页。
    NavHome,
    /// 导航：对话。
    NavChat,
    /// 导航：工作台。
    NavWorkbench,
    /// 导航：知识库。
    NavKnowledge,
    /// 导航：记忆。
    NavMemory,
    /// 导航：技能。
    NavSkills,
    /// 导航：代理。
    NavAgents,
    /// 导航：插件。
    NavPlugins,
    /// 导航：市场。
    NavMarket,
    /// 导航：媒体。
    NavMedia,
    /// 导航：通知。
    NavNotifications,
    /// 导航：计费。
    NavBilling,
    /// 导航：模型。
    NavModels,
    /// 导航：个人资料。
    NavProfile,
    /// 导航：设置。
    NavSettings,
    /// 导航：管理。
    NavAdmin,
    /// 通用：新建。
    New,
    /// 通用：保存。
    Save,
    /// 通用：取消。
    Cancel,
    /// 通用：删除。
    Delete,
    /// 通用：确认。
    Confirm,
    /// 通用：搜索。
    Search,
    /// 通用：加载中。
    Loading,
    /// 通用：重试。
    Retry,
    /// 通用：关闭。
    Close,
    /// 通用：复制。
    Copy,
    /// 通用：错误。
    Error,
    /// 通用：成功。
    Success,
    /// 对话：发送。
    Send,
    /// 对话：停止。
    Stop,
    /// 对话：新会话。
    NewSession,
    /// 对话：附件。
    Attach,
    /// 对话：审批。
    Approve,
    /// 对话：运行中。
    Running,
    /// 对话：已取消。
    Cancelled,
    /// 对话：已完成。
    Completed,
    /// 引导：欢迎。
    Welcome,
    /// 引导：登录。
    SignIn,
    /// 引导：首次运行。
    FirstRun,
    /// 命令面板：标题。
    CommandPalette,
    /// 命令面板：筛选提示。
    CommandSearchPlaceholder,
    /// 命令面板：无匹配结果。
    CommandEmpty,
    /// 首页：工作区概览。
    HomeOverview,
    /// 对话：空会话标题。
    ChatEmpty,
    /// 对话：输入区占位。
    ChatPlaceholder,
    /// 工作台：未打开文件。
    WorkbenchEmpty,
    /// 通用：页面壳预览说明。
    PagePreview,
    /// 设置：主题分组。
    ThemeLabel,
    /// 设置：语言分组。
    LanguageLabel,
    /// 对话：会话列表标题。
    ChatSessions,
    /// 对话：正在加载会话列表。
    ChatLoadingSessions,
    /// 对话：需要登录才能加载会话。
    ChatAuthRequired,
    /// 对话：当前构建无法连接后端。
    ChatUnavailable,
    /// 对话：加载会话列表失败。
    ChatLoadFailed,
    /// 对话：新建会话失败。
    ChatCreateFailed,
    /// 对话：正在创建会话。
    ChatCreating,
    /// 对话：会话列表为空。
    ChatEmptySessions,
    /// 对话：当前用户身份标签。
    ChatAccount,
    /// 对话：未选中会话时的提示。
    ChatNoSelection,
    /// 对话：消息列表标题。
    ChatMessages,
    /// 对话：正在加载消息。
    ChatLoadingMessages,
    /// 对话：会话还没有消息。
    ChatEmptyMessages,
    /// 对话：加载消息失败。
    ChatMessagesLoadFailed,
    /// 对话：发送消息失败。
    ChatSendFailed,
    /// 对话：正在发送消息。
    ChatSending,
    /// 对话：正在生成回复。
    ChatGenerating,
    /// 对话：正在生成回合的思考过程块标题。
    ChatThinking,
    /// 对话：展开思考过程（折叠开关的可访问名称）。
    ChatThinkingShow,
    /// 对话：收起思考过程（折叠开关的可访问名称）。
    ChatThinkingHide,
    /// 对话：回复失败。
    ChatReplyFailed,
    /// 对话：回复已取消。
    ChatReplyCancelled,
    /// 对话：重试回复。
    ChatRetryReply,
    /// 对话：用户消息角色。
    ChatRoleUser,
    /// 对话：助手消息角色。
    ChatRoleAssistant,
    /// 对话：工具消息角色。
    ChatRoleTool,
    /// 对话：系统消息角色。
    ChatRoleSystem,
    /// 对话：工具调用卡片标题。
    ChatToolCall,
    /// 对话：工具卡状态——调用中/运行中。
    ChatToolRunning,
    /// 对话：工具卡状态——等待审批。
    ChatToolAwaitingApproval,
    /// 对话：工具卡状态——成功。
    ChatToolSucceeded,
    /// 对话：工具卡状态——失败。
    ChatToolFailed,
    /// 对话：历史工具卡状态——未完成（没有对应结果）。
    ChatToolIncomplete,
    /// 对话：工具参数标签。
    ChatToolArguments,
    /// 对话：工具结果标签。
    ChatToolResult,
    /// 对话：批准工具调用按钮。
    ChatApprove,
    /// 对话：拒绝工具调用按钮。
    ChatReject,
    /// 对话：编辑工具参数按钮。
    ChatEdit,
    /// 对话：取消编辑工具参数按钮。
    ChatCancelEdit,
    /// 对话：应用编辑后的工具参数按钮。
    ChatApplyEdit,
    /// 对话：编辑工具参数的输入框占位。
    ChatApprovalEditPlaceholder,
    /// 对话：编辑审批参数不是合法 JSON。
    ChatApprovalInvalidJson,
    /// 对话：编辑审批参数不是 JSON 对象。
    ChatApprovalObjectRequired,
    /// 对话：正在提交审批。
    ChatApprovalSubmitting,
    /// 对话：审批已提交，等待工具继续。
    ChatApprovalSubmitted,
    /// 对话：提交审批失败（通用）。
    ChatApprovalFailed,
    /// 对话：提交审批失败——登录失效。
    ChatApprovalUnauthenticated,
    /// 对话：提交审批失败——审批已失效。
    ChatApprovalNotFound,
    /// 对话：提交审批失败——工具调用状态已变化。
    ChatApprovalConflict,
    /// 对话：正在停止回合。
    ChatStopping,
    /// 对话：停止回合失败（通用）。
    ChatStopFailed,
    /// 对话：停止回合失败——没有活动回合。
    ChatStopNoActiveTurn,
    /// 对话：停止回合失败——登录失效。
    ChatStopUnauthenticated,
    /// 对话：最近一次回合的 token 用量标签。
    ChatUsage,
    /// 对话：用量中的输入 token 标签。
    ChatUsageInput,
    /// 对话：用量中的输出 token 标签。
    ChatUsageOutput,
    /// 首页：最近会话分组。
    HomeRecentSessions,
    /// 侧栏导航分组：工作区。
    NavGroupWorkspace,
    /// 侧栏导航分组：能力。
    NavGroupCapabilities,
    /// 侧栏导航分组：账户。
    NavGroupAccount,
    /// 侧栏：收起。
    SidebarCollapse,
    /// 侧栏：展开。
    SidebarExpand,
    /// 对话：重命名会话操作。
    ChatSessionRename,
    /// 对话：会话重命名输入框占位。
    ChatSessionRenamePlaceholder,
    /// 对话：正在保存会话标题。
    ChatSessionSaving,
    /// 对话：会话标题为空。
    ChatSessionTitleEmpty,
    /// 对话：会话标题超长。
    ChatSessionTitleTooLong,
    /// 对话：服务端拒绝会话标题。
    ChatSessionTitleRejected,
    /// 对话：会话不存在或已被删除。
    ChatSessionNotFound,
    /// 对话：没有权限管理会话。
    ChatSessionForbidden,
    /// 对话：会话正忙。
    ChatSessionConflict,
    /// 对话：会话操作失败。
    ChatSessionActionFailed,
    /// 对话：删除会话前的确认提示。
    ChatSessionDeleteConfirm,
    /// 对话：删除会话不可恢复的说明。
    ChatSessionDeleteDetail,
    /// 对话：正在删除会话。
    ChatSessionDeleting,
    /// 对话：当前会话正在生成，暂不能删除。
    ChatSessionDeleteBlocked,
    /// 对话：删除会话操作。
    ChatSessionDelete,
    /// 启动中心：页面标题。
    StartupCenter,
    /// 404：页面标题。
    NotFound,
    /// 通用动作：打开设置。
    OpenSettings,
    /// 通用动作：打开管理。
    OpenAdmin,
    /// 404：返回首页。
    BackHome,
    /// 404：打开命令面板。
    OpenCommandPalette,
    /// 连接：重试连接。
    RetryConnection,
    /// 更新：检查更新。
    CheckUpdates,
    /// 连接：连接方式标签。
    ConnectionModeLabel,
    /// 连接方式：本地内嵌服务。
    ConnectionLocal,
    /// 连接方式：远程服务器。
    ConnectionRemote,
    /// 连接方式：不可用。
    ConnectionUnknown,
    /// 连接：服务状态标签。
    ServiceStatusLabel,
    /// 欢迎页：副标题。
    WelcomeSubtitle,
    /// 欢迎页：已认证后的主按钮。
    WelcomeContinue,
    /// 欢迎页：连接状态分组标题。
    WelcomeStatusTitle,
    /// 欢迎页：首次使用说明。
    WelcomeFirstRunNote,
    /// 欢迎页：当前登录用户标签。
    WelcomeSignedInAs,
    /// 服务器信息：加载中。
    ServerMetaLoading,
    /// 服务器信息：协议兼容。
    ServerMetaCompatible,
    /// 服务器信息：协议不兼容。
    ServerMetaIncompatible,
    /// 服务器信息：不可用。
    ServerMetaUnavailable,
    /// 协议不兼容页：标题。
    SchemaMismatchTitle,
    /// 协议不兼容页：说明。
    SchemaMismatchBody,
    /// 协议不兼容页：原因标签。
    SchemaMismatchReason,
    /// 版本标签：服务端版本。
    ServerVersionLabel,
    /// 版本标签：服务端协议。
    ServerProtocolLabel,
    /// 版本标签：客户端版本。
    ClientVersionLabel,
    /// 版本标签：客户端要求协议。
    ClientProtocolLabel,
    /// 404：说明。
    NotFoundBody,
    /// 404：请求的页面标签。
    NotFoundRequestedRoute,
    /// 404：未知页面。
    NotFoundUnknownRoute,
    /// 启动中心：当前版本标签。
    StartupVersionLabel,
    /// 启动中心：最近启动标签。
    StartupRecentLabel,
    /// 启动中心：最近错误标签。
    StartupErrorLabel,
    /// 启动中心：宿主未提供启动诊断。
    StartupDiagnosticsUnavailable,
    /// 启动中心：探测尚未完成。
    StartupProbePending,
    /// 启动中心：最近探测无错误。
    StartupNoProbeError,
    /// 启动中心：诊断来源说明。
    StartupDiagnosticsDetail,
    /// 启动中心：更新入口说明。
    StartupUpdateHint,
    /// 启动中心：服务器信息标签。
    StartupServerInfoLabel,
    /// 启动中心：内嵌服务。
    StartupEmbeddedService,
    /// 启动中心：远程服务。
    StartupRemoteService,
    /// 启动中心：服务状态不可用。
    StartupServiceUnknown,
    /// 启动中心：诊断分组标题。
    StartupDiagnosticsLabel,
}

impl Msg {
    /// 全部文案 key（顺序与枚举声明一致）。
    pub const ALL: &'static [Msg] = &[
        Self::AppName,
        Self::NavHome,
        Self::NavChat,
        Self::NavWorkbench,
        Self::NavKnowledge,
        Self::NavMemory,
        Self::NavSkills,
        Self::NavAgents,
        Self::NavPlugins,
        Self::NavMarket,
        Self::NavMedia,
        Self::NavNotifications,
        Self::NavBilling,
        Self::NavModels,
        Self::NavProfile,
        Self::NavSettings,
        Self::NavAdmin,
        Self::New,
        Self::Save,
        Self::Cancel,
        Self::Delete,
        Self::Confirm,
        Self::Search,
        Self::Loading,
        Self::Retry,
        Self::Close,
        Self::Copy,
        Self::Error,
        Self::Success,
        Self::Send,
        Self::Stop,
        Self::NewSession,
        Self::Attach,
        Self::Approve,
        Self::Running,
        Self::Cancelled,
        Self::Completed,
        Self::Welcome,
        Self::SignIn,
        Self::FirstRun,
        Self::CommandPalette,
        Self::CommandSearchPlaceholder,
        Self::CommandEmpty,
        Self::HomeOverview,
        Self::ChatEmpty,
        Self::ChatPlaceholder,
        Self::WorkbenchEmpty,
        Self::PagePreview,
        Self::ThemeLabel,
        Self::LanguageLabel,
        Self::ChatSessions,
        Self::ChatLoadingSessions,
        Self::ChatAuthRequired,
        Self::ChatUnavailable,
        Self::ChatLoadFailed,
        Self::ChatCreateFailed,
        Self::ChatCreating,
        Self::ChatEmptySessions,
        Self::ChatAccount,
        Self::ChatNoSelection,
        Self::ChatMessages,
        Self::ChatLoadingMessages,
        Self::ChatEmptyMessages,
        Self::ChatMessagesLoadFailed,
        Self::ChatSendFailed,
        Self::ChatSending,
        Self::ChatGenerating,
        Self::ChatThinking,
        Self::ChatThinkingShow,
        Self::ChatThinkingHide,
        Self::ChatReplyFailed,
        Self::ChatReplyCancelled,
        Self::ChatRetryReply,
        Self::ChatRoleUser,
        Self::ChatRoleAssistant,
        Self::ChatRoleTool,
        Self::ChatRoleSystem,
        Self::ChatToolCall,
        Self::ChatToolRunning,
        Self::ChatToolAwaitingApproval,
        Self::ChatToolSucceeded,
        Self::ChatToolFailed,
        Self::ChatToolIncomplete,
        Self::ChatToolArguments,
        Self::ChatToolResult,
        Self::ChatApprove,
        Self::ChatReject,
        Self::ChatEdit,
        Self::ChatCancelEdit,
        Self::ChatApplyEdit,
        Self::ChatApprovalEditPlaceholder,
        Self::ChatApprovalInvalidJson,
        Self::ChatApprovalObjectRequired,
        Self::ChatApprovalSubmitting,
        Self::ChatApprovalSubmitted,
        Self::ChatApprovalFailed,
        Self::ChatApprovalUnauthenticated,
        Self::ChatApprovalNotFound,
        Self::ChatApprovalConflict,
        Self::ChatStopping,
        Self::ChatStopFailed,
        Self::ChatStopNoActiveTurn,
        Self::ChatStopUnauthenticated,
        Self::ChatUsage,
        Self::ChatUsageInput,
        Self::ChatUsageOutput,
        Self::HomeRecentSessions,
        Self::NavGroupWorkspace,
        Self::NavGroupCapabilities,
        Self::NavGroupAccount,
        Self::SidebarCollapse,
        Self::SidebarExpand,
        Self::ChatSessionRename,
        Self::ChatSessionRenamePlaceholder,
        Self::ChatSessionSaving,
        Self::ChatSessionTitleEmpty,
        Self::ChatSessionTitleTooLong,
        Self::ChatSessionTitleRejected,
        Self::ChatSessionNotFound,
        Self::ChatSessionForbidden,
        Self::ChatSessionConflict,
        Self::ChatSessionActionFailed,
        Self::ChatSessionDeleteConfirm,
        Self::ChatSessionDeleteDetail,
        Self::ChatSessionDeleting,
        Self::ChatSessionDeleteBlocked,
        Self::ChatSessionDelete,
        Self::StartupCenter,
        Self::NotFound,
        Self::OpenSettings,
        Self::OpenAdmin,
        Self::BackHome,
        Self::OpenCommandPalette,
        Self::RetryConnection,
        Self::CheckUpdates,
        Self::ConnectionModeLabel,
        Self::ConnectionLocal,
        Self::ConnectionRemote,
        Self::ConnectionUnknown,
        Self::ServiceStatusLabel,
        Self::WelcomeSubtitle,
        Self::WelcomeContinue,
        Self::WelcomeStatusTitle,
        Self::WelcomeFirstRunNote,
        Self::WelcomeSignedInAs,
        Self::ServerMetaLoading,
        Self::ServerMetaCompatible,
        Self::ServerMetaIncompatible,
        Self::ServerMetaUnavailable,
        Self::SchemaMismatchTitle,
        Self::SchemaMismatchBody,
        Self::SchemaMismatchReason,
        Self::ServerVersionLabel,
        Self::ServerProtocolLabel,
        Self::ClientVersionLabel,
        Self::ClientProtocolLabel,
        Self::NotFoundBody,
        Self::NotFoundRequestedRoute,
        Self::NotFoundUnknownRoute,
        Self::StartupVersionLabel,
        Self::StartupRecentLabel,
        Self::StartupErrorLabel,
        Self::StartupDiagnosticsUnavailable,
        Self::StartupProbePending,
        Self::StartupNoProbeError,
        Self::StartupDiagnosticsDetail,
        Self::StartupUpdateHint,
        Self::StartupServerInfoLabel,
        Self::StartupEmbeddedService,
        Self::StartupRemoteService,
        Self::StartupServiceUnknown,
        Self::StartupDiagnosticsLabel,
    ];

    /// 稳定文案 key（点分命名，日志/翻译表/守卫测试用）。
    pub const fn key(self) -> &'static str {
        match self {
            Self::AppName => "app.name",
            Self::NavHome => "nav.home",
            Self::NavChat => "nav.chat",
            Self::NavWorkbench => "nav.workbench",
            Self::NavKnowledge => "nav.knowledge",
            Self::NavMemory => "nav.memory",
            Self::NavSkills => "nav.skills",
            Self::NavAgents => "nav.agents",
            Self::NavPlugins => "nav.plugins",
            Self::NavMarket => "nav.market",
            Self::NavMedia => "nav.media",
            Self::NavNotifications => "nav.notifications",
            Self::NavBilling => "nav.billing",
            Self::NavModels => "nav.models",
            Self::NavProfile => "nav.profile",
            Self::NavSettings => "nav.settings",
            Self::NavAdmin => "nav.admin",
            Self::New => "common.new",
            Self::Save => "common.save",
            Self::Cancel => "common.cancel",
            Self::Delete => "common.delete",
            Self::Confirm => "common.confirm",
            Self::Search => "common.search",
            Self::Loading => "common.loading",
            Self::Retry => "common.retry",
            Self::Close => "common.close",
            Self::Copy => "common.copy",
            Self::Error => "common.error",
            Self::Success => "common.success",
            Self::Send => "chat.send",
            Self::Stop => "chat.stop",
            Self::NewSession => "chat.new_session",
            Self::Attach => "chat.attach",
            Self::Approve => "chat.approve",
            Self::Running => "chat.running",
            Self::Cancelled => "chat.cancelled",
            Self::Completed => "chat.completed",
            Self::Welcome => "onboarding.welcome",
            Self::SignIn => "onboarding.sign_in",
            Self::FirstRun => "onboarding.first_run",
            Self::CommandPalette => "command.title",
            Self::CommandSearchPlaceholder => "command.search_placeholder",
            Self::CommandEmpty => "command.empty",
            Self::HomeOverview => "home.overview",
            Self::ChatEmpty => "chat.empty",
            Self::ChatPlaceholder => "chat.placeholder",
            Self::WorkbenchEmpty => "workbench.empty",
            Self::PagePreview => "shell.page_preview",
            Self::ThemeLabel => "settings.theme",
            Self::LanguageLabel => "settings.language",
            Self::ChatSessions => "chat.sessions",
            Self::ChatLoadingSessions => "chat.loading_sessions",
            Self::ChatAuthRequired => "chat.auth_required",
            Self::ChatUnavailable => "chat.unavailable",
            Self::ChatLoadFailed => "chat.load_failed",
            Self::ChatCreateFailed => "chat.create_failed",
            Self::ChatCreating => "chat.creating",
            Self::ChatEmptySessions => "chat.empty_sessions",
            Self::ChatAccount => "chat.account",
            Self::ChatNoSelection => "chat.no_selection",
            Self::ChatMessages => "chat.messages",
            Self::ChatLoadingMessages => "chat.loading_messages",
            Self::ChatEmptyMessages => "chat.empty_messages",
            Self::ChatMessagesLoadFailed => "chat.messages_load_failed",
            Self::ChatSendFailed => "chat.send_failed",
            Self::ChatSending => "chat.sending",
            Self::ChatGenerating => "chat.generating",
            Self::ChatThinking => "chat.thinking",
            Self::ChatThinkingShow => "chat.thinking_show",
            Self::ChatThinkingHide => "chat.thinking_hide",
            Self::ChatReplyFailed => "chat.reply_failed",
            Self::ChatReplyCancelled => "chat.reply_cancelled",
            Self::ChatRetryReply => "chat.retry_reply",
            Self::ChatRoleUser => "chat.role_user",
            Self::ChatRoleAssistant => "chat.role_assistant",
            Self::ChatRoleTool => "chat.role_tool",
            Self::ChatRoleSystem => "chat.role_system",
            Self::ChatToolCall => "chat.tool_call",
            Self::ChatToolRunning => "chat.tool_running",
            Self::ChatToolAwaitingApproval => "chat.tool_awaiting_approval",
            Self::ChatToolSucceeded => "chat.tool_succeeded",
            Self::ChatToolFailed => "chat.tool_failed",
            Self::ChatToolIncomplete => "chat.tool_incomplete",
            Self::ChatToolArguments => "chat.tool_arguments",
            Self::ChatToolResult => "chat.tool_result",
            Self::ChatApprove => "chat.approve_action",
            Self::ChatReject => "chat.reject_action",
            Self::ChatEdit => "chat.edit_action",
            Self::ChatCancelEdit => "chat.cancel_edit_action",
            Self::ChatApplyEdit => "chat.apply_edit_action",
            Self::ChatApprovalEditPlaceholder => "chat.approval_edit_placeholder",
            Self::ChatApprovalInvalidJson => "chat.approval_invalid_json",
            Self::ChatApprovalObjectRequired => "chat.approval_object_required",
            Self::ChatApprovalSubmitting => "chat.approval_submitting",
            Self::ChatApprovalSubmitted => "chat.approval_submitted",
            Self::ChatApprovalFailed => "chat.approval_failed",
            Self::ChatApprovalUnauthenticated => "chat.approval_unauthenticated",
            Self::ChatApprovalNotFound => "chat.approval_not_found",
            Self::ChatApprovalConflict => "chat.approval_conflict",
            Self::ChatStopping => "chat.stopping",
            Self::ChatStopFailed => "chat.stop_failed",
            Self::ChatStopNoActiveTurn => "chat.stop_no_active_turn",
            Self::ChatStopUnauthenticated => "chat.stop_unauthenticated",
            Self::ChatUsage => "chat.usage",
            Self::ChatUsageInput => "chat.usage_input",
            Self::ChatUsageOutput => "chat.usage_output",
            Self::HomeRecentSessions => "home.recent_sessions",
            Self::NavGroupWorkspace => "nav.group.workspace",
            Self::NavGroupCapabilities => "nav.group.capabilities",
            Self::NavGroupAccount => "nav.group.account",
            Self::SidebarCollapse => "sidebar.collapse",
            Self::SidebarExpand => "sidebar.expand",
            Self::ChatSessionRename => "chat.session.rename",
            Self::ChatSessionRenamePlaceholder => "chat.session.rename_placeholder",
            Self::ChatSessionSaving => "chat.session.saving",
            Self::ChatSessionTitleEmpty => "chat.session.title_empty",
            Self::ChatSessionTitleTooLong => "chat.session.title_too_long",
            Self::ChatSessionTitleRejected => "chat.session.title_rejected",
            Self::ChatSessionNotFound => "chat.session.not_found",
            Self::ChatSessionForbidden => "chat.session.forbidden",
            Self::ChatSessionConflict => "chat.session.conflict",
            Self::ChatSessionActionFailed => "chat.session.action_failed",
            Self::ChatSessionDeleteConfirm => "chat.session.delete_confirm",
            Self::ChatSessionDeleteDetail => "chat.session.delete_detail",
            Self::ChatSessionDeleting => "chat.session.deleting",
            Self::ChatSessionDeleteBlocked => "chat.session.delete_blocked",
            Self::ChatSessionDelete => "chat.session.delete",
            Self::StartupCenter => "page.startup_center",
            Self::NotFound => "page.not_found",
            Self::OpenSettings => "action.open_settings",
            Self::OpenAdmin => "action.open_admin",
            Self::BackHome => "action.back_home",
            Self::OpenCommandPalette => "action.open_command_palette",
            Self::RetryConnection => "action.retry_connection",
            Self::CheckUpdates => "action.check_updates",
            Self::ConnectionModeLabel => "connection.mode",
            Self::ConnectionLocal => "connection.local",
            Self::ConnectionRemote => "connection.remote",
            Self::ConnectionUnknown => "connection.unknown",
            Self::ServiceStatusLabel => "connection.service_status",
            Self::WelcomeSubtitle => "welcome.subtitle",
            Self::WelcomeContinue => "welcome.continue",
            Self::WelcomeStatusTitle => "welcome.status_title",
            Self::WelcomeFirstRunNote => "welcome.first_run_note",
            Self::WelcomeSignedInAs => "welcome.signed_in_as",
            Self::ServerMetaLoading => "server_meta.loading",
            Self::ServerMetaCompatible => "server_meta.compatible",
            Self::ServerMetaIncompatible => "server_meta.incompatible",
            Self::ServerMetaUnavailable => "server_meta.unavailable",
            Self::SchemaMismatchTitle => "schema_mismatch.title",
            Self::SchemaMismatchBody => "schema_mismatch.body",
            Self::SchemaMismatchReason => "schema_mismatch.reason",
            Self::ServerVersionLabel => "server_meta.server_version",
            Self::ServerProtocolLabel => "server_meta.server_protocol",
            Self::ClientVersionLabel => "server_meta.client_version",
            Self::ClientProtocolLabel => "server_meta.client_protocol",
            Self::NotFoundBody => "not_found.body",
            Self::NotFoundRequestedRoute => "not_found.requested_route",
            Self::NotFoundUnknownRoute => "not_found.unknown_route",
            Self::StartupVersionLabel => "startup.version",
            Self::StartupRecentLabel => "startup.recent",
            Self::StartupErrorLabel => "startup.error",
            Self::StartupDiagnosticsUnavailable => "startup.diagnostics_unavailable",
            Self::StartupProbePending => "startup.probe_pending",
            Self::StartupNoProbeError => "startup.no_probe_error",
            Self::StartupDiagnosticsDetail => "startup.diagnostics_detail",
            Self::StartupUpdateHint => "startup.update_hint",
            Self::StartupServerInfoLabel => "startup.server_info",
            Self::StartupEmbeddedService => "startup.embedded_service",
            Self::StartupRemoteService => "startup.remote_service",
            Self::StartupServiceUnknown => "startup.service_unknown",
            Self::StartupDiagnosticsLabel => "startup.diagnostics",
        }
    }
}

/// 回退链探针 key：**故意只存在于英文表**，用于验证「缺 key 回退英文」的守卫测试，
/// 不属于 [`Msg`] 的正式文案 key。
pub const FALLBACK_PROBE_KEY: &str = "probe.fallback_only";

type Table = &'static [(&'static str, &'static str)];

const TABLE_ZH: Table = &[
    ("app.name", "Chiron"),
    ("nav.home", "首页"),
    ("nav.chat", "对话"),
    ("nav.workbench", "工作台"),
    ("nav.knowledge", "知识库"),
    ("nav.memory", "记忆"),
    ("nav.skills", "技能"),
    ("nav.agents", "代理"),
    ("nav.plugins", "插件"),
    ("nav.market", "市场"),
    ("nav.media", "媒体"),
    ("nav.notifications", "通知"),
    ("nav.billing", "计费"),
    ("nav.models", "模型"),
    ("nav.profile", "个人资料"),
    ("nav.settings", "设置"),
    ("nav.admin", "管理"),
    ("common.new", "新建"),
    ("common.save", "保存"),
    ("common.cancel", "取消"),
    ("common.delete", "删除"),
    ("common.confirm", "确认"),
    ("common.search", "搜索"),
    ("common.loading", "加载中…"),
    ("common.retry", "重试"),
    ("common.close", "关闭"),
    ("common.copy", "复制"),
    ("common.error", "出错了"),
    ("common.success", "操作成功"),
    ("chat.send", "发送"),
    ("chat.stop", "停止"),
    ("chat.new_session", "新会话"),
    ("chat.attach", "附件"),
    ("chat.approve", "审批"),
    ("chat.running", "运行中"),
    ("chat.cancelled", "已取消"),
    ("chat.completed", "已完成"),
    ("onboarding.welcome", "欢迎使用 Chiron"),
    ("onboarding.sign_in", "登录"),
    ("onboarding.first_run", "首次运行向导"),
    ("command.title", "命令面板"),
    ("command.search_placeholder", "输入以筛选页面…"),
    ("command.empty", "没有匹配的页面"),
    ("home.overview", "工作区概览"),
    ("chat.empty", "开始新对话"),
    ("chat.placeholder", "向 Chiron 发送消息…"),
    ("workbench.empty", "尚未打开文件"),
    (
        "shell.page_preview",
        "页面已接入应用壳，业务内容将在后续里程碑完善。",
    ),
    ("settings.theme", "主题"),
    ("settings.language", "语言"),
    ("chat.sessions", "会话"),
    ("chat.loading_sessions", "正在加载会话…"),
    ("chat.auth_required", "请先登录后再加载会话"),
    ("chat.unavailable", "当前构建无法连接后端"),
    ("chat.load_failed", "加载会话失败"),
    ("chat.create_failed", "新建会话失败"),
    ("chat.creating", "正在创建…"),
    ("chat.empty_sessions", "还没有会话"),
    ("chat.account", "当前用户"),
    ("chat.no_selection", "选择一个会话查看详情"),
    ("chat.messages", "消息"),
    ("chat.loading_messages", "正在加载消息…"),
    ("chat.empty_messages", "还没有消息，发送第一条吧"),
    ("chat.messages_load_failed", "加载消息失败"),
    ("chat.send_failed", "发送失败"),
    ("chat.sending", "正在发送…"),
    ("chat.generating", "正在生成回复…"),
    ("chat.thinking", "思考过程"),
    ("chat.thinking_show", "展开思考过程"),
    ("chat.thinking_hide", "收起思考过程"),
    ("chat.reply_failed", "回复失败"),
    ("chat.reply_cancelled", "回复已取消"),
    ("chat.retry_reply", "重试回复"),
    ("chat.role_user", "你"),
    ("chat.role_assistant", "助手"),
    ("chat.role_tool", "工具"),
    ("chat.role_system", "系统"),
    ("chat.tool_call", "工具调用"),
    ("chat.tool_running", "调用中"),
    ("chat.tool_awaiting_approval", "等待审批"),
    ("chat.tool_succeeded", "调用成功"),
    ("chat.tool_failed", "调用失败"),
    ("chat.tool_incomplete", "未完成"),
    ("chat.tool_arguments", "参数"),
    ("chat.tool_result", "结果"),
    ("chat.approve_action", "批准"),
    ("chat.reject_action", "拒绝"),
    ("chat.edit_action", "编辑"),
    ("chat.cancel_edit_action", "取消编辑"),
    ("chat.apply_edit_action", "应用编辑"),
    ("chat.approval_edit_placeholder", "编辑参数 JSON…"),
    ("chat.approval_invalid_json", "参数不是合法的 JSON"),
    ("chat.approval_object_required", "参数必须是 JSON 对象"),
    ("chat.approval_submitting", "正在提交审批…"),
    ("chat.approval_submitted", "审批已提交，等待工具继续运行"),
    ("chat.approval_failed", "提交审批失败"),
    (
        "chat.approval_unauthenticated",
        "登录已失效，请重新登录后再审批",
    ),
    ("chat.approval_not_found", "该审批请求已失效"),
    (
        "chat.approval_conflict",
        "该工具调用状态已变化，请重试或等待更新",
    ),
    ("chat.stopping", "停止中…"),
    ("chat.stop_failed", "停止失败"),
    ("chat.stop_no_active_turn", "没有可停止的进行中回合"),
    (
        "chat.stop_unauthenticated",
        "登录已失效，请重新登录后再停止",
    ),
    ("chat.usage", "Token 用量"),
    ("chat.usage_input", "输入"),
    ("chat.usage_output", "输出"),
    ("home.recent_sessions", "最近会话"),
    ("nav.group.workspace", "工作区"),
    ("nav.group.capabilities", "能力"),
    ("nav.group.account", "账户"),
    ("sidebar.collapse", "收起侧栏"),
    ("sidebar.expand", "展开侧栏"),
    ("chat.session.rename", "重命名会话"),
    ("chat.session.rename_placeholder", "输入会话标题"),
    ("chat.session.saving", "正在保存…"),
    ("chat.session.title_empty", "标题不能为空"),
    ("chat.session.title_too_long", "标题不能超过 200 个字符"),
    ("chat.session.title_rejected", "服务端拒绝了这个标题"),
    ("chat.session.not_found", "会话不存在或已被删除"),
    ("chat.session.forbidden", "没有权限管理这个会话"),
    ("chat.session.conflict", "会话正忙，请稍后再试"),
    ("chat.session.action_failed", "会话操作失败"),
    ("chat.session.delete_confirm", "删除这个会话？"),
    (
        "chat.session.delete_detail",
        "会话及其消息将被永久删除，且无法恢复。",
    ),
    ("chat.session.deleting", "正在删除…"),
    (
        "chat.session.delete_blocked",
        "正在生成回复，请先停止后再删除",
    ),
    ("chat.session.delete", "删除会话"),
    ("page.startup_center", "启动中心"),
    ("page.not_found", "页面不存在"),
    ("action.open_settings", "打开设置"),
    ("action.open_admin", "打开管理"),
    ("action.back_home", "返回首页"),
    ("action.open_command_palette", "打开命令面板"),
    ("action.retry_connection", "重试连接"),
    ("action.check_updates", "检查更新"),
    ("connection.mode", "连接方式"),
    ("connection.local", "本地（内嵌服务）"),
    ("connection.remote", "远程服务器"),
    ("connection.unknown", "连接方式不可用"),
    ("connection.service_status", "服务状态"),
    ("welcome.subtitle", "连接真实服务，选择下一步开始使用。"),
    ("welcome.continue", "开始使用"),
    ("welcome.status_title", "连接状态"),
    (
        "welcome.first_run_note",
        "首次使用不会跳过真实登录与兼容性检查。",
    ),
    ("welcome.signed_in_as", "已登录为"),
    ("server_meta.loading", "正在读取服务器信息…"),
    ("server_meta.compatible", "协议兼容"),
    ("server_meta.incompatible", "协议不兼容"),
    ("server_meta.unavailable", "无法读取服务器信息"),
    ("schema_mismatch.title", "服务器版本不兼容"),
    (
        "schema_mismatch.body",
        "客户端与服务器协议不兼容，已停止进入应用。请重试连接、更新客户端，或在设置中更换服务器。",
    ),
    ("schema_mismatch.reason", "不兼容原因"),
    ("server_meta.server_version", "服务端版本"),
    ("server_meta.server_protocol", "服务端协议"),
    ("server_meta.client_version", "客户端版本"),
    ("server_meta.client_protocol", "客户端要求协议"),
    (
        "not_found.body",
        "没有找到这个页面。链接可能已失效，或页面标识无效。",
    ),
    ("not_found.requested_route", "请求的页面"),
    ("not_found.unknown_route", "未知"),
    ("startup.version", "当前版本"),
    ("startup.recent", "最近启动"),
    ("startup.error", "最近错误"),
    ("startup.diagnostics_unavailable", "宿主未提供启动诊断记录"),
    ("startup.probe_pending", "正在读取服务器信息，暂无探测结果"),
    ("startup.no_probe_error", "最近一次服务器探测未发现错误"),
    (
        "startup.diagnostics_detail",
        "启动诊断来自宿主注入的连接设置与真实 /v1/meta 探测，不包含遥测。",
    ),
    (
        "startup.update_hint",
        "在设置页的更新区域执行真实检查与安装。",
    ),
    ("startup.server_info", "服务器信息"),
    ("startup.embedded_service", "内嵌服务"),
    ("startup.remote_service", "远程服务"),
    ("startup.service_unknown", "服务状态不可用"),
    ("startup.diagnostics", "启动诊断"),
];

const TABLE_EN: Table = &[
    ("app.name", "Chiron"),
    ("nav.home", "Home"),
    ("nav.chat", "Chat"),
    ("nav.workbench", "Workbench"),
    ("nav.knowledge", "Knowledge"),
    ("nav.memory", "Memory"),
    ("nav.skills", "Skills"),
    ("nav.agents", "Agents"),
    ("nav.plugins", "Plugins"),
    ("nav.market", "Market"),
    ("nav.media", "Media"),
    ("nav.notifications", "Notifications"),
    ("nav.billing", "Billing"),
    ("nav.models", "Models"),
    ("nav.profile", "Profile"),
    ("nav.settings", "Settings"),
    ("nav.admin", "Admin"),
    ("common.new", "New"),
    ("common.save", "Save"),
    ("common.cancel", "Cancel"),
    ("common.delete", "Delete"),
    ("common.confirm", "Confirm"),
    ("common.search", "Search"),
    ("common.loading", "Loading…"),
    ("common.retry", "Retry"),
    ("common.close", "Close"),
    ("common.copy", "Copy"),
    ("common.error", "Something went wrong"),
    ("common.success", "Done"),
    ("chat.send", "Send"),
    ("chat.stop", "Stop"),
    ("chat.new_session", "New chat"),
    ("chat.attach", "Attach"),
    ("chat.approve", "Approve"),
    ("chat.running", "Running"),
    ("chat.cancelled", "Cancelled"),
    ("chat.completed", "Completed"),
    ("onboarding.welcome", "Welcome to Chiron"),
    ("onboarding.sign_in", "Sign in"),
    ("onboarding.first_run", "First-run setup"),
    ("command.title", "Command palette"),
    ("command.search_placeholder", "Type to filter pages…"),
    ("command.empty", "No matching pages"),
    ("home.overview", "Workspace overview"),
    ("chat.empty", "Start a conversation"),
    ("chat.placeholder", "Message Chiron…"),
    ("workbench.empty", "No file open yet"),
    (
        "shell.page_preview",
        "This page is part of the app shell; its feature content lands in a later milestone.",
    ),
    ("settings.theme", "Theme"),
    ("settings.language", "Language"),
    ("chat.sessions", "Conversations"),
    ("chat.loading_sessions", "Loading conversations…"),
    ("chat.auth_required", "Please sign in to load conversations"),
    (
        "chat.unavailable",
        "This build can't connect to the backend",
    ),
    ("chat.load_failed", "Couldn't load conversations"),
    ("chat.create_failed", "Couldn't create a conversation"),
    ("chat.creating", "Creating…"),
    ("chat.empty_sessions", "No conversations yet"),
    ("chat.account", "Signed in as"),
    ("chat.no_selection", "Select a conversation to see it here"),
    ("chat.messages", "Messages"),
    ("chat.loading_messages", "Loading messages…"),
    (
        "chat.empty_messages",
        "No messages yet. Send the first one.",
    ),
    ("chat.messages_load_failed", "Couldn't load messages"),
    ("chat.send_failed", "Couldn't send the message"),
    ("chat.sending", "Sending…"),
    ("chat.generating", "Generating a reply…"),
    ("chat.thinking", "Thinking process"),
    ("chat.thinking_show", "Show thinking process"),
    ("chat.thinking_hide", "Hide thinking process"),
    ("chat.reply_failed", "Reply failed"),
    ("chat.reply_cancelled", "Reply cancelled"),
    ("chat.retry_reply", "Retry reply"),
    ("chat.role_user", "You"),
    ("chat.role_assistant", "Assistant"),
    ("chat.role_tool", "Tool"),
    ("chat.role_system", "System"),
    ("chat.tool_call", "Tool call"),
    ("chat.tool_running", "Running"),
    ("chat.tool_awaiting_approval", "Awaiting approval"),
    ("chat.tool_succeeded", "Succeeded"),
    ("chat.tool_failed", "Failed"),
    ("chat.tool_incomplete", "Incomplete"),
    ("chat.tool_arguments", "Arguments"),
    ("chat.tool_result", "Result"),
    ("chat.approve_action", "Approve"),
    ("chat.reject_action", "Reject"),
    ("chat.edit_action", "Edit"),
    ("chat.cancel_edit_action", "Cancel edit"),
    ("chat.apply_edit_action", "Apply edit"),
    ("chat.approval_edit_placeholder", "Edit arguments JSON…"),
    ("chat.approval_invalid_json", "Arguments aren't valid JSON"),
    (
        "chat.approval_object_required",
        "Arguments must be a JSON object",
    ),
    ("chat.approval_submitting", "Submitting approval…"),
    (
        "chat.approval_submitted",
        "Approval submitted; waiting for the tool to continue",
    ),
    ("chat.approval_failed", "Couldn't submit the approval"),
    (
        "chat.approval_unauthenticated",
        "Your session expired; sign in again to respond to this approval",
    ),
    (
        "chat.approval_not_found",
        "This approval request is no longer available",
    ),
    (
        "chat.approval_conflict",
        "This tool call has changed state; retry or wait for an update",
    ),
    ("chat.stopping", "Stopping…"),
    ("chat.stop_failed", "Couldn't stop the turn"),
    (
        "chat.stop_no_active_turn",
        "There is no active turn to stop",
    ),
    (
        "chat.stop_unauthenticated",
        "Your session expired; sign in again to stop",
    ),
    ("chat.usage", "Token usage"),
    ("chat.usage_input", "Input"),
    ("chat.usage_output", "Output"),
    ("home.recent_sessions", "Recent conversations"),
    ("nav.group.workspace", "Workspace"),
    ("nav.group.capabilities", "Capabilities"),
    ("nav.group.account", "Account"),
    ("sidebar.collapse", "Collapse sidebar"),
    ("sidebar.expand", "Expand sidebar"),
    ("chat.session.rename", "Rename session"),
    ("chat.session.rename_placeholder", "Session title"),
    ("chat.session.saving", "Saving…"),
    ("chat.session.title_empty", "Title cannot be empty"),
    (
        "chat.session.title_too_long",
        "Title cannot exceed 200 characters",
    ),
    (
        "chat.session.title_rejected",
        "The server rejected this title",
    ),
    ("chat.session.not_found", "This session no longer exists"),
    (
        "chat.session.forbidden",
        "You do not have permission to manage this session",
    ),
    (
        "chat.session.conflict",
        "This session is busy; try again in a moment",
    ),
    ("chat.session.action_failed", "Session action failed"),
    ("chat.session.delete_confirm", "Delete this session?"),
    (
        "chat.session.delete_detail",
        "The session and its messages will be permanently deleted. This cannot be undone.",
    ),
    ("chat.session.deleting", "Deleting…"),
    (
        "chat.session.delete_blocked",
        "A reply is in progress. Stop it before deleting.",
    ),
    ("chat.session.delete", "Delete session"),
    ("page.startup_center", "Startup center"),
    ("page.not_found", "Page not found"),
    ("action.open_settings", "Open settings"),
    ("action.open_admin", "Open admin"),
    ("action.back_home", "Back to home"),
    ("action.open_command_palette", "Open command palette"),
    ("action.retry_connection", "Retry connection"),
    ("action.check_updates", "Check for updates"),
    ("connection.mode", "Connection mode"),
    ("connection.local", "Local (embedded service)"),
    ("connection.remote", "Remote server"),
    ("connection.unknown", "Connection mode unavailable"),
    ("connection.service_status", "Service status"),
    (
        "welcome.subtitle",
        "Connect to a real service and choose your next step.",
    ),
    ("welcome.continue", "Get started"),
    ("welcome.status_title", "Connection status"),
    (
        "welcome.first_run_note",
        "First-run onboarding never skips real sign-in or compatibility checks.",
    ),
    ("welcome.signed_in_as", "Signed in as"),
    ("server_meta.loading", "Loading server information…"),
    ("server_meta.compatible", "Protocol compatible"),
    ("server_meta.incompatible", "Protocol incompatible"),
    ("server_meta.unavailable", "Server information unavailable"),
    ("schema_mismatch.title", "Server version incompatible"),
    (
        "schema_mismatch.body",
        "The client and server protocols are incompatible, so the app is blocked. Retry the connection, update the client, or switch servers in Settings.",
    ),
    ("schema_mismatch.reason", "Incompatibility reason"),
    ("server_meta.server_version", "Server version"),
    ("server_meta.server_protocol", "Server protocol"),
    ("server_meta.client_version", "Client version"),
    ("server_meta.client_protocol", "Client-required protocol"),
    (
        "not_found.body",
        "This page doesn't exist. The link may be stale, or the page id is invalid.",
    ),
    ("not_found.requested_route", "Requested page"),
    ("not_found.unknown_route", "Unknown"),
    ("startup.version", "Current version"),
    ("startup.recent", "Recent startup"),
    ("startup.error", "Last error"),
    (
        "startup.diagnostics_unavailable",
        "The host provides no startup diagnostics",
    ),
    (
        "startup.probe_pending",
        "Server information is loading; no probe result yet",
    ),
    (
        "startup.no_probe_error",
        "The latest server probe found no error",
    ),
    (
        "startup.diagnostics_detail",
        "Startup diagnostics come from host-injected connection settings and a real /v1/meta probe, with no telemetry.",
    ),
    (
        "startup.update_hint",
        "Run the real check and install flow in the Updates section of Settings.",
    ),
    ("startup.server_info", "Server information"),
    ("startup.embedded_service", "Embedded service"),
    ("startup.remote_service", "Remote service"),
    ("startup.service_unknown", "Service status unavailable"),
    ("startup.diagnostics", "Startup diagnostics"),
    (FALLBACK_PROBE_KEY, "English fallback"),
];

const TABLE_AR: Table = &[
    ("app.name", "Chiron"),
    ("nav.home", "الرئيسية"),
    ("nav.chat", "المحادثة"),
    ("nav.workbench", "مساحة العمل"),
    ("nav.knowledge", "قاعدة المعرفة"),
    ("nav.memory", "الذاكرة"),
    ("nav.skills", "المهارات"),
    ("nav.agents", "الوكلاء"),
    ("nav.plugins", "الإضافات"),
    ("nav.market", "السوق"),
    ("nav.media", "الوسائط"),
    ("nav.notifications", "الإشعارات"),
    ("nav.billing", "الفوترة"),
    ("nav.models", "النماذج"),
    ("nav.profile", "الملف الشخصي"),
    ("nav.settings", "الإعدادات"),
    ("nav.admin", "الإدارة"),
    ("common.new", "جديد"),
    ("common.save", "حفظ"),
    ("common.cancel", "إلغاء"),
    ("common.delete", "حذف"),
    ("common.confirm", "تأكيد"),
    ("common.search", "بحث"),
    ("common.loading", "جارٍ التحميل…"),
    ("common.retry", "إعادة المحاولة"),
    ("common.close", "إغلاق"),
    ("common.copy", "نسخ"),
    ("common.error", "حدث خطأ ما"),
    ("common.success", "تم بنجاح"),
    ("chat.send", "إرسال"),
    ("chat.stop", "إيقاف"),
    ("chat.new_session", "محادثة جديدة"),
    ("chat.attach", "إرفاق ملف"),
    ("chat.approve", "موافقة"),
    ("chat.running", "قيد التشغيل"),
    ("chat.cancelled", "أُلغيت"),
    ("chat.completed", "اكتملت"),
    ("onboarding.welcome", "مرحبًا بك في Chiron"),
    ("onboarding.sign_in", "تسجيل الدخول"),
    ("onboarding.first_run", "معالج التشغيل الأول"),
    ("command.title", "لوحة الأوامر"),
    ("command.search_placeholder", "اكتب لتصفية الصفحات…"),
    ("command.empty", "لا توجد صفحات مطابقة"),
    ("home.overview", "نظرة عامة على مساحة العمل"),
    ("chat.empty", "ابدأ محادثة جديدة"),
    ("chat.placeholder", "أرسل رسالة إلى Chiron…"),
    ("workbench.empty", "لم يتم فتح أي ملف بعد"),
    (
        "shell.page_preview",
        "هذه الصفحة جزء من هيكل التطبيق، وسيُضاف محتواها الوظيفي في مرحلة لاحقة.",
    ),
    ("settings.theme", "السمة"),
    ("settings.language", "اللغة"),
    ("chat.sessions", "المحادثات"),
    ("chat.loading_sessions", "جارٍ تحميل المحادثات…"),
    ("chat.auth_required", "يرجى تسجيل الدخول لتحميل المحادثات"),
    ("chat.unavailable", "هذا الإصدار لا يستطيع الاتصال بالخادم"),
    ("chat.load_failed", "تعذّر تحميل المحادثات"),
    ("chat.create_failed", "تعذّر إنشاء محادثة"),
    ("chat.creating", "جارٍ الإنشاء…"),
    ("chat.empty_sessions", "لا توجد محادثات بعد"),
    ("chat.account", "المستخدم الحالي"),
    ("chat.no_selection", "اختر محادثة لعرضها هنا"),
    ("chat.messages", "الرسائل"),
    ("chat.loading_messages", "جارٍ تحميل الرسائل…"),
    (
        "chat.empty_messages",
        "لا توجد رسائل بعد. أرسل الرسالة الأولى.",
    ),
    ("chat.messages_load_failed", "تعذّر تحميل الرسائل"),
    ("chat.send_failed", "تعذّر إرسال الرسالة"),
    ("chat.sending", "جارٍ الإرسال…"),
    ("chat.generating", "جارٍ إنشاء الرد…"),
    ("chat.thinking", "عملية التفكير"),
    ("chat.thinking_show", "إظهار عملية التفكير"),
    ("chat.thinking_hide", "إخفاء عملية التفكير"),
    ("chat.reply_failed", "فشل الرد"),
    ("chat.reply_cancelled", "أُلغي الرد"),
    ("chat.retry_reply", "إعادة محاولة الرد"),
    ("chat.role_user", "أنت"),
    ("chat.role_assistant", "المساعد"),
    ("chat.role_tool", "أداة"),
    ("chat.role_system", "النظام"),
    ("chat.tool_call", "استدعاء أداة"),
    ("chat.tool_running", "قيد التشغيل"),
    ("chat.tool_awaiting_approval", "بانتظار الموافقة"),
    ("chat.tool_succeeded", "نجح الاستدعاء"),
    ("chat.tool_failed", "فشل الاستدعاء"),
    ("chat.tool_incomplete", "غير مكتمل"),
    ("chat.tool_arguments", "الوسائط"),
    ("chat.tool_result", "النتيجة"),
    ("chat.approve_action", "موافقة"),
    ("chat.reject_action", "رفض"),
    ("chat.edit_action", "تعديل"),
    ("chat.cancel_edit_action", "إلغاء التعديل"),
    ("chat.apply_edit_action", "تطبيق التعديل"),
    ("chat.approval_edit_placeholder", "عدّل وسائط JSON…"),
    ("chat.approval_invalid_json", "الوسائط ليست JSON صالحًا"),
    (
        "chat.approval_object_required",
        "يجب أن تكون الوسائط كائن JSON",
    ),
    ("chat.approval_submitting", "جارٍ إرسال الموافقة…"),
    (
        "chat.approval_submitted",
        "تم إرسال الموافقة؛ بانتظار متابعة الأداة",
    ),
    ("chat.approval_failed", "تعذّر إرسال الموافقة"),
    (
        "chat.approval_unauthenticated",
        "انتهت الجلسة؛ سجّل الدخول مجددًا للرد على هذه الموافقة",
    ),
    ("chat.approval_not_found", "طلب الموافقة هذا لم يعد متاحًا"),
    (
        "chat.approval_conflict",
        "تغيّرت حالة استدعاء الأداة؛ أعد المحاولة أو انتظر التحديث",
    ),
    ("chat.stopping", "جارٍ الإيقاف…"),
    ("chat.stop_failed", "تعذّر إيقاف الدور"),
    ("chat.stop_no_active_turn", "لا يوجد دور نشط يمكن إيقافه"),
    (
        "chat.stop_unauthenticated",
        "انتهت الجلسة؛ سجّل الدخول مجددًا للإيقاف",
    ),
    ("chat.usage", "استخدام الرموز"),
    ("chat.usage_input", "الإدخال"),
    ("chat.usage_output", "الإخراج"),
    ("home.recent_sessions", "أحدث المحادثات"),
    ("nav.group.workspace", "مساحة العمل"),
    ("nav.group.capabilities", "القدرات"),
    ("nav.group.account", "الحساب"),
    ("sidebar.collapse", "طيّ الشريط الجانبي"),
    ("sidebar.expand", "توسيع الشريط الجانبي"),
    ("chat.session.rename", "إعادة تسمية الجلسة"),
    ("chat.session.rename_placeholder", "عنوان الجلسة"),
    ("chat.session.saving", "جارٍ الحفظ…"),
    ("chat.session.title_empty", "لا يمكن أن يكون العنوان فارغًا"),
    (
        "chat.session.title_too_long",
        "يجب ألا يتجاوز العنوان 200 حرف",
    ),
    ("chat.session.title_rejected", "رفض الخادم هذا العنوان"),
    ("chat.session.not_found", "لم تعد هذه الجلسة موجودة"),
    ("chat.session.forbidden", "ليست لديك صلاحية لإدارة هذه الجلسة"),
    (
        "chat.session.conflict",
        "هذه الجلسة مشغولة، حاول مرة أخرى بعد قليل",
    ),
    ("chat.session.action_failed", "فشلت عملية الجلسة"),
    ("chat.session.delete_confirm", "حذف هذه الجلسة؟"),
    (
        "chat.session.delete_detail",
        "سيتم حذف الجلسة ورسائلها نهائيًا، ولا يمكن التراجع عن ذلك.",
    ),
    ("chat.session.deleting", "جارٍ الحذف…"),
    (
        "chat.session.delete_blocked",
        "يجري إنشاء رد. أوقفه أولًا قبل الحذف.",
    ),
    ("chat.session.delete", "حذف الجلسة"),
    ("page.startup_center", "مركز التشغيل"),
    ("page.not_found", "الصفحة غير موجودة"),
    ("action.open_settings", "فتح الإعدادات"),
    ("action.open_admin", "فتح الإدارة"),
    ("action.back_home", "العودة إلى الرئيسية"),
    ("action.open_command_palette", "فتح لوحة الأوامر"),
    ("action.retry_connection", "إعادة محاولة الاتصال"),
    ("action.check_updates", "التحقق من التحديثات"),
    ("connection.mode", "وضع الاتصال"),
    ("connection.local", "محلي (خدمة مدمجة)"),
    ("connection.remote", "خادم بعيد"),
    ("connection.unknown", "وضع الاتصال غير متاح"),
    ("connection.service_status", "حالة الخدمة"),
    (
        "welcome.subtitle",
        "اتصل بخدمة حقيقية واختر خطوتك التالية للبدء.",
    ),
    ("welcome.continue", "ابدأ الاستخدام"),
    ("welcome.status_title", "حالة الاتصال"),
    (
        "welcome.first_run_note",
        "لا يتخطى الإعداد الأولي تسجيل الدخول الحقيقي أو فحوصات التوافق.",
    ),
    ("welcome.signed_in_as", "تم تسجيل الدخول باسم"),
    ("server_meta.loading", "جارٍ تحميل معلومات الخادم…"),
    ("server_meta.compatible", "البروتوكول متوافق"),
    ("server_meta.incompatible", "البروتوكول غير متوافق"),
    ("server_meta.unavailable", "معلومات الخادم غير متاحة"),
    ("schema_mismatch.title", "إصدار الخادم غير متوافق"),
    (
        "schema_mismatch.body",
        "بروتوكول العميل والخادم غير متوافقين، لذلك تم إيقاف الدخول إلى التطبيق. أعد محاولة الاتصال أو حدّث العميل أو غيّر الخادم من الإعدادات.",
    ),
    ("schema_mismatch.reason", "سبب عدم التوافق"),
    ("server_meta.server_version", "إصدار الخادم"),
    ("server_meta.server_protocol", "بروتوكول الخادم"),
    ("server_meta.client_version", "إصدار العميل"),
    ("server_meta.client_protocol", "البروتوكول المطلوب للعميل"),
    (
        "not_found.body",
        "هذه الصفحة غير موجودة. قد يكون الرابط قديمًا أو معرّف الصفحة غير صالح.",
    ),
    ("not_found.requested_route", "الصفحة المطلوبة"),
    ("not_found.unknown_route", "غير معروف"),
    ("startup.version", "الإصدار الحالي"),
    ("startup.recent", "آخر تشغيل"),
    ("startup.error", "آخر خطأ"),
    (
        "startup.diagnostics_unavailable",
        "المضيف لا يوفّر سجلات تشخيصات التشغيل",
    ),
    (
        "startup.probe_pending",
        "جارٍ تحميل معلومات الخادم؛ لا توجد نتيجة فحص بعد",
    ),
    ("startup.no_probe_error", "لم يكتشف آخر فحص للخادم أي خطأ"),
    (
        "startup.diagnostics_detail",
        "تشخيصات التشغيل تأتي من إعدادات الاتصال التي يوفّرها المضيف وفحص حقيقي لـ /v1/meta، دون أي تتبّع.",
    ),
    (
        "startup.update_hint",
        "نفّذ الفحص والتثبيت الحقيقيين من قسم التحديثات في الإعدادات.",
    ),
    ("startup.server_info", "معلومات الخادم"),
    ("startup.embedded_service", "الخدمة المدمجة"),
    ("startup.remote_service", "الخدمة البعيدة"),
    ("startup.service_unknown", "حالة الخدمة غير متاحة"),
    ("startup.diagnostics", "تشخيصات التشغيل"),
];

const fn table_for(lang: Lang) -> Table {
    match lang {
        Lang::ZhCn => TABLE_ZH,
        Lang::EnUs => TABLE_EN,
        Lang::Ar => TABLE_AR,
    }
}

fn lookup(table: Table, key: &str) -> Option<&'static str> {
    table
        .iter()
        .find_map(|&(entry_key, value)| (entry_key == key).then_some(value))
}

/// 按字符串 key 取文案。
///
/// 查找顺序：`lang` 的表 → 英文表（[`Lang::FALLBACK`]）→ `key` 本身。
/// 因此返回值永不为空串，且 `key` 必须是 `'static`（全部文案 key 均为编译期常量）。
pub fn tr_key(lang: Lang, key: &'static str) -> &'static str {
    lookup(table_for(lang), key)
        .or_else(|| lookup(TABLE_EN, key))
        .unwrap_or(key)
}

/// 按 [`Msg`] 取文案（缺失时按 [`tr_key`] 的规则回退）。
pub fn tr(lang: Lang, msg: Msg) -> &'static str {
    tr_key(lang, msg.key())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_arabic_char(ch: char) -> bool {
        ('\u{0600}'..='\u{06FF}').contains(&ch)
    }

    fn assert_table_keys_unique(lang: Lang, table: Table) {
        let mut keys: Vec<&str> = table.iter().map(|&(key, _)| key).collect();
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(total, keys.len(), "{lang:?} 文案表存在重复 key");
    }

    #[test]
    fn every_message_has_a_non_empty_translation_in_every_language() {
        for lang in Lang::ALL {
            for msg in Msg::ALL {
                let text = tr(*lang, *msg);
                assert!(
                    !text.trim().is_empty(),
                    "{lang:?} 的 {} 文案为空",
                    msg.key()
                );
                assert_ne!(
                    text,
                    msg.key(),
                    "{lang:?} 的 {} 未翻译（回退到了 key 本身）",
                    msg.key()
                );
            }
        }
    }

    #[test]
    fn tables_cover_every_message_key_without_duplicates() {
        for lang in Lang::ALL {
            let table = table_for(*lang);
            assert_table_keys_unique(*lang, table);
            for msg in Msg::ALL {
                assert!(
                    lookup(table, msg.key()).is_some(),
                    "{lang:?} 的文案表缺少 key {}",
                    msg.key()
                );
            }
        }
    }

    #[test]
    fn message_keys_are_unique() {
        let mut keys: Vec<&str> = Msg::ALL.iter().map(|msg| msg.key()).collect();
        let total = keys.len();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(total, keys.len(), "Msg::ALL 存在重复 key");
        assert_eq!(total, 172, "Msg 文案 key 数量与契约不一致");
    }

    #[test]
    fn missing_key_falls_back_to_english() {
        // 探针 key 只存在于英文表：中文与阿拉伯语都应回退到英文文案。
        assert_eq!(tr_key(Lang::ZhCn, FALLBACK_PROBE_KEY), "English fallback");
        assert_eq!(tr_key(Lang::Ar, FALLBACK_PROBE_KEY), "English fallback");
        assert_eq!(tr_key(Lang::EnUs, FALLBACK_PROBE_KEY), "English fallback");
        assert_eq!(Lang::FALLBACK, Lang::EnUs);
    }

    #[test]
    fn completely_unknown_key_returns_the_key_itself() {
        assert_eq!(
            tr_key(Lang::ZhCn, "totally.unknown.key"),
            "totally.unknown.key"
        );
        assert_eq!(
            tr_key(Lang::Ar, "totally.unknown.key"),
            "totally.unknown.key"
        );
        assert!(!tr_key(Lang::EnUs, "totally.unknown.key").is_empty());
    }

    #[test]
    fn language_tags_round_trip_and_parse() {
        for lang in Lang::ALL {
            assert_eq!(Lang::from_tag(lang.tag()), Some(*lang));
            assert_eq!(
                Lang::from_tag(&lang.tag().to_ascii_uppercase()),
                Some(*lang)
            );
            assert!(!lang.tag().is_empty());
        }
        assert_eq!(Lang::from_tag("zh"), Some(Lang::ZhCn));
        assert_eq!(Lang::from_tag("zh-Hans-CN"), Some(Lang::ZhCn));
        assert_eq!(Lang::from_tag("zh_TW"), Some(Lang::ZhCn));
        assert_eq!(Lang::from_tag("en"), Some(Lang::EnUs));
        assert_eq!(Lang::from_tag("en-GB"), Some(Lang::EnUs));
        assert_eq!(Lang::from_tag("ar-SA"), Some(Lang::Ar));
        assert_eq!(Lang::from_tag("  ar  "), Some(Lang::Ar));
        assert_eq!(Lang::from_tag(""), None);
        assert_eq!(Lang::from_tag("   "), None);
        assert_eq!(Lang::from_tag("fr-FR"), None);
        assert_eq!(Lang::from_tag("ar-invalid-extra"), Some(Lang::Ar));
    }

    #[test]
    fn rtl_flag_is_set_only_for_arabic() {
        assert!(Lang::Ar.is_rtl());
        assert!(!Lang::ZhCn.is_rtl());
        assert!(!Lang::EnUs.is_rtl());
        assert_eq!(Lang::ALL.iter().filter(|lang| lang.is_rtl()).count(), 1);
        // 阿拉伯语标签的主语言子标签必须是 "ar"。
        assert_eq!(Lang::Ar.tag().split('-').next(), Some("ar"));
    }

    #[test]
    fn display_names_are_non_empty_and_unique() {
        let mut names: Vec<&str> = Lang::ALL.iter().map(|lang| lang.display_name()).collect();
        for name in &names {
            assert!(!name.trim().is_empty());
        }
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(total, names.len(), "语言显示名重复");
    }

    #[test]
    fn only_the_brand_name_is_untranslated() {
        // 除了 `app.name` 这种品牌名，任何 key 都不应在三语中完全同文（防止复制粘贴漏翻）。
        let identical: Vec<&str> = Msg::ALL
            .iter()
            .filter(|msg| {
                let zh = tr(Lang::ZhCn, **msg);
                let en = tr(Lang::EnUs, **msg);
                let ar = tr(Lang::Ar, **msg);
                zh == en && en == ar
            })
            .map(|msg| msg.key())
            .collect();
        assert_eq!(
            identical,
            vec!["app.name"],
            "存在未翻译的 key: {identical:?}"
        );
    }

    #[test]
    fn arabic_translations_use_arabic_script() {
        for msg in Msg::ALL {
            if msg.key() == "app.name" {
                continue;
            }
            let text = tr(Lang::Ar, *msg);
            assert!(
                text.chars().any(is_arabic_char),
                "阿拉伯语 {} 文案不含阿拉伯字母: {text}",
                msg.key()
            );
        }
    }

    #[test]
    fn serde_tags_match_language_tags() {
        for lang in Lang::ALL {
            let json = serde_json::to_string(lang).expect("语言可序列化");
            assert_eq!(json, format!("\"{}\"", lang.tag()));
            let parsed: Lang = serde_json::from_str(&json).expect("语言可反序列化");
            assert_eq!(parsed, *lang);
        }
    }
}
