//! Skills 页面（DSH 内容列风格的自包含 GPUI 页面实体）。
//!
//! 本文件是 Skills 页面的第一切片，**不依赖** `AppShell` 的私有字段，桌面与 wasm 共用：
//!
//! - [`SkillsPage`]：公开 GPUI 实体（`Entity<SkillsPage>`），构造参数为
//!   `(client, DshTheme, Lang)`，提供 `set_theme` / `set_theme_name` / `set_lang`、
//!   `refresh` 与 `ensure_loaded`。
//! - [`SkillController`]：无 GPUI 依赖的状态机：加载 / 分页（加载更多）/ 启用状态筛选 /
//!   关键词搜索 / 创建 / 编辑 / 启停 / 删除确认 / 未认证与错误态，可在无窗口环境测试。
//! - [`SkillDataSource`]：页面需要的最小数据源抽象；[`ClientSkillDataSource`] 包装真实
//!   `ChironClient`，测试注入小型 fake，不访问网络。
//!
//! # 真实数据与边界
//!
//! 页面展示与修改的都是网关 `/v1/skills*` 返回的真实、按用户 + 租户隔离的个人技能：
//!
//! - 列表 / 加载更多：真实 `list_skills`（`limit=20&offset=已加载条数`）；
//! - 搜索：真实 `list_skills` 的 `q` 参数，是**关键词子串检索**（空白分词、全部命中名称 /
//!   描述 / 指令），不是语义检索，也没有 embedding；
//! - 筛选：真实 `enabled=true|false` 参数；
//! - 创建：`POST /v1/skills`，初始停用；服务端固定 `source = manual`；
//! - 编辑：真实 `PATCH /v1/skills/{id}`，只改名称 / 描述 / 指令 / 标签；
//! - 启停：真实 `PATCH /v1/skills/{id}` + `{"enabled":bool}`，失败保留原状态并显示错误；
//! - 删除：真实 `DELETE /v1/skills/{id}`，需要二次点击确认；
//! - 未认证 / 403 / 400 / 404 / 409 / 500 都显示真实错误与重试，不伪装成空列表或成功。
//!
//! **未实现**：安装、发现、升级、市场、MCP / 外部工具、脚本执行、沙箱、运行 / 调试、
//! 来源导入。页面上没有这些按钮，也不会用假数据或假成功冒称支持。启用的技能只会作为
//! 不可信文本指令进入**当前用户后续 Agent 回合**的系统上下文（由 gateway 读取并限量注入；
//! 本页面不执行任何技能内容）。单技能最多 16 KiB 指令、最多启用 8 个、单回合合计注入
//! 8 KiB；不授予工具权限、不绕过审批、不改变数据作用域。
//!
//! # 视觉
//!
//! 960px 内容列、`bg.base` 页面背景、0.5px 中性描边卡片（`layer_1` + `border.l2`）、
//! `DSH_RADIUS_XL` / `MD` / `LG` 圆角、单色反白主按钮，业务色只用于焦点环与错误。筛选 / 行内
//! 操作是带 `Role::Button`、`tab_index`、`track_focus` 的元素，GPUI 为聚焦元素合成 Enter/Space
//! 点击；按钮 / 输入框复用 [`crate::components`] 的 DSH 组件，并对 disabled / loading / hover
//! 状态给出明确样式。颜色、字体、间距全部来自 [`DshPalette`] / `crate::dsh_tokens`。
//! 页内小表覆盖中 / 英 / 阿三语（数据本身不做机器翻译）。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 构造（client 需已注入；theme / lang 取 AppShell 当前值）
//! let skills = cx.new(|cx| SkillsPage::new(client.clone(), dsh_theme, lang));
//! // 渲染：把 Entity<SkillsPage> 放进主区域（Skills 导航项）：.child(skills.clone())
//! // 主题 / 语言切换时同步：
//! skills.update(cx, |page, cx| {
//!     page.set_theme_name(theme);
//!     page.set_lang(lang);
//!     page.ensure_loaded(cx);
//!     cx.notify();
//! });
//! // 每次进入页面可调用 ensure_loaded（幂等）或 refresh（强制重新加载）。
//! ```
//!
//! 页面不发出 Shell 事件，也不直接切换导航；未登录时提示登录后重试。本文件未在真实
//! 窗口或浏览器中验证视觉效果。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    AuthUser, ChironClient, ClientError, CreateSkillRequest, Skill, SkillPage, SkillQuery,
    UpdateSkillRequest, SKILL_DESCRIPTION_MAX_CHARS, SKILL_INSTRUCTIONS_MAX_BYTES,
    SKILL_MAX_ENABLED, SKILL_NAME_MAX_CHARS, SKILL_SEARCH_MAX_CHARS, SKILL_TAG_MAX_CHARS,
    SKILL_TAGS_MAX_COUNT,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Button, ButtonSize, IconButton, InputField, TextareaField, apply_type, color,
    keyed_focus_handle,
};
use crate::dsh_theme::{DshPalette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_MICRO, DSH_TYPE_SMALL, DSH_TYPE_TITLE_M,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// 列表每页条数（与网关默认值一致）。
pub const SKILLS_PAGE_LIMIT: u32 = 20;
/// Skills 内容列最大宽度（DSH 页面容器 960px）。
const SKILLS_CONTENT_WIDTH: f32 = 960.0;
/// 行内指令预览的最大字符数（仅展示，不改变存储内容）。
const SKILL_PREVIEW_CHARS: usize = 160;

// ---------------------------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------------------------

/// 页面数据源 future。
///
/// native 与 `ChironClient` 的 `async_trait` 一致要求 `Send`；wasm 上不要求 `Send`。
#[cfg(not(target_arch = "wasm32"))]
pub type SkillFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 页面数据源 future（wasm 版本，不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type SkillFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Skills 页面需要的最小数据源抽象。
///
/// 每个方法直接返回客户端原始结果，失败由调用方显式映射为错误态；实现不得把失败变成
/// “空列表 / 成功”。测试可注入本地 fake，无需网络或 GPUI。
pub trait SkillDataSource: Send + Sync {
    /// 解析当前用户：已有令牌时校验 `/v1/auth/session`，否则尝试本地 owner bootstrap。
    fn resolve_user(&self) -> SkillFuture<'_, Result<AuthUser, ClientError>>;

    /// 拉取一页技能（`GET /v1/skills`）。
    fn list_skills(&self, query: SkillQuery) -> SkillFuture<'_, Result<SkillPage, ClientError>>;

    /// 创建技能（`POST /v1/skills`）。
    fn create_skill(
        &self,
        request: CreateSkillRequest,
    ) -> SkillFuture<'_, Result<Skill, ClientError>>;

    /// 编辑技能内容（`PATCH /v1/skills/{id}`）。
    fn update_skill(
        &self,
        id: String,
        request: UpdateSkillRequest,
    ) -> SkillFuture<'_, Result<Skill, ClientError>>;

    /// 启用 / 停用技能（`PATCH /v1/skills/{id}` + `{"enabled":bool}`）。
    fn set_skill_enabled(
        &self,
        id: String,
        enabled: bool,
    ) -> SkillFuture<'_, Result<Skill, ClientError>>;

    /// 删除技能（`DELETE /v1/skills/{id}`）。
    fn delete_skill(&self, id: String) -> SkillFuture<'_, Result<(), ClientError>>;
}

/// 包装真实 [`ChironClient`] 的 Skills 数据源。
pub struct ClientSkillDataSource {
    client: Arc<dyn ChironClient>,
}

impl ClientSkillDataSource {
    /// 用真实客户端创建数据源。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }

    /// 底层客户端。
    pub fn client(&self) -> &Arc<dyn ChironClient> {
        &self.client
    }
}

impl SkillDataSource for ClientSkillDataSource {
    fn resolve_user(&self) -> SkillFuture<'_, Result<AuthUser, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move {
            // 与 Chat / Home / Memory 相同：有令牌先校验，没有令牌才尝试本地 owner bootstrap；
            // 绝不把 401 当成“未登录的空列表”。
            if client.is_authenticated() {
                client.current_session().await
            } else {
                client.bootstrap_local().await
            }
        })
    }

    fn list_skills(&self, query: SkillQuery) -> SkillFuture<'_, Result<SkillPage, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.list_skills(&query).await })
    }

    fn create_skill(
        &self,
        request: CreateSkillRequest,
    ) -> SkillFuture<'_, Result<Skill, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.create_skill(&request).await })
    }

    fn update_skill(
        &self,
        id: String,
        request: UpdateSkillRequest,
    ) -> SkillFuture<'_, Result<Skill, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.update_skill(&id, &request).await })
    }

    fn set_skill_enabled(
        &self,
        id: String,
        enabled: bool,
    ) -> SkillFuture<'_, Result<Skill, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.set_skill_enabled(&id, enabled).await })
    }

    fn delete_skill(&self, id: String) -> SkillFuture<'_, Result<(), ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.delete_skill(&id).await })
    }
}

// ---------------------------------------------------------------------------------------------
// 失败与草稿校验（无 GPUI 依赖）
// ---------------------------------------------------------------------------------------------

/// 页面错误分类；渲染时映射为三语文案，不直接展示底层错误文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillFailure {
    /// 未登录或会话已过期（401 / client 本地未认证）。
    Unauthenticated,
    /// 当前角色没有 `chat:read` / `chat:write`（403）。
    Forbidden,
    /// 输入被网关拒绝（400 / 413 / 422）。
    InvalidInput,
    /// 技能不存在或属于其他用户 / 租户（404）。
    NotFound,
    /// 同作用域重名或超过启用数量上限（409）。
    Conflict,
    /// 当前客户端 / 网关不支持该接口。
    Unsupported,
    /// 存储不可用（5xx）。
    Storage,
    /// 传输失败、响应格式错误等其余情况。
    Other,
}

impl SkillFailure {
    /// 把真实 client 错误映射为页面错误分类。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, .. } => match *status {
                400 | 413 | 422 => Self::InvalidInput,
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                409 => Self::Conflict,
                500..=599 => Self::Storage,
                _ => Self::Other,
            },
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Other,
        }
    }

    /// 是否属于“可安全重试”的存储 / 传输错误（用于失败态文案的辅助判断）。
    pub fn is_transient(self) -> bool {
        matches!(self, Self::Storage | Self::Other)
    }
}

/// 本地草稿校验问题；在发请求前拦截明显非法输入（网关仍会再校验一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftProblem {
    /// 名称去空白后为空。
    NameRequired,
    /// 名称超过 64 字符。
    NameTooLong,
    /// 描述超过 280 字符。
    DescriptionTooLong,
    /// 指令为空或仅空白。
    InstructionsRequired,
    /// 指令超过 16 KiB。
    InstructionsTooLong,
    /// 标签去重后超过 8 个。
    TooManyTags,
    /// 单个标签超过 32 字符。
    TagTooLong,
    /// 任一字段包含 NUL。
    Nul,
}

/// 通过本地校验、可提交的技能草稿。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDraft {
    /// 去空白后的名称。
    pub name: String,
    /// 去空白后的描述（可为空）。
    pub description: String,
    /// 原样保留的指令正文。
    pub instructions: String,
    /// 解析、去空白、去重后的标签。
    pub tags: Vec<String>,
}

/// 把逗号（`,` / `，`）或换行分隔的标签输入解析为去空白、去重后的列表。
pub fn parse_tags(raw: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in raw.split([',', '，', '\n', '\r']) {
        let tag = part.trim();
        if tag.is_empty() {
            continue;
        }
        if !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// 校验名称 / 描述 / 指令 / 标签并返回规范化草稿；不合法时返回第一个问题。
///
/// 只做本地拦截，不替代网关校验：名称 1..=64 字符、描述 <=280 字符、指令非空且 UTF-8
/// 字节数 <=16 KiB、标签 <=8 个且每个 <=32 字符，任何字段不得含 NUL。指令正文原样保留。
pub fn validate_skill_draft(
    name: &str,
    description: &str,
    instructions: &str,
    tags_raw: &str,
) -> Result<SkillDraft, DraftProblem> {
    if [name, description, instructions, tags_raw]
        .iter()
        .any(|field| field.contains('\0'))
    {
        return Err(DraftProblem::Nul);
    }
    let name = name.trim();
    if name.is_empty() {
        return Err(DraftProblem::NameRequired);
    }
    if name.chars().count() > SKILL_NAME_MAX_CHARS {
        return Err(DraftProblem::NameTooLong);
    }
    let description = description.trim();
    if description.chars().count() > SKILL_DESCRIPTION_MAX_CHARS {
        return Err(DraftProblem::DescriptionTooLong);
    }
    if instructions.trim().is_empty() {
        return Err(DraftProblem::InstructionsRequired);
    }
    if instructions.len() > SKILL_INSTRUCTIONS_MAX_BYTES {
        return Err(DraftProblem::InstructionsTooLong);
    }
    let tags = parse_tags(tags_raw);
    if tags.len() > SKILL_TAGS_MAX_COUNT {
        return Err(DraftProblem::TooManyTags);
    }
    if tags
        .iter()
        .any(|tag| tag.chars().count() > SKILL_TAG_MAX_CHARS)
    {
        return Err(DraftProblem::TagTooLong);
    }
    Ok(SkillDraft {
        name: name.to_owned(),
        description: description.to_owned(),
        instructions: instructions.to_owned(),
        tags,
    })
}

/// 由已校验草稿构造创建请求。
pub fn create_request_from_draft(draft: &SkillDraft) -> CreateSkillRequest {
    CreateSkillRequest::new(&draft.name, &draft.instructions)
        .with_description(&draft.description)
        .with_tags(draft.tags.clone())
}

/// 由已校验草稿构造更新请求（更新全部内容字段，不改变启用状态）。
pub fn update_request_from_draft(draft: &SkillDraft) -> UpdateSkillRequest {
    UpdateSkillRequest::new()
        .with_name(&draft.name)
        .with_description(&draft.description)
        .with_instructions(&draft.instructions)
        .with_tags(draft.tags.clone())
}

// ---------------------------------------------------------------------------------------------
// 三语页内小表
// ---------------------------------------------------------------------------------------------

struct SkillText {
    title: &'static str,
    subtitle: &'static str,
    new_skill: &'static str,
    refresh: &'static str,
    search_placeholder: &'static str,
    search_label: &'static str,
    clear_search: &'static str,
    all: &'static str,
    enabled_filter: &'static str,
    disabled_filter: &'static str,
    enable: &'static str,
    disable: &'static str,
    enabled_pill: &'static str,
    disabled_pill: &'static str,
    edit: &'static str,
    delete: &'static str,
    delete_confirm: &'static str,
    deleting: &'static str,
    working: &'static str,
    count_label: &'static str,
    empty_title: &'static str,
    empty_body: &'static str,
    no_results_title: &'static str,
    no_results_body: &'static str,
    clear_filters: &'static str,
    loading: &'static str,
    loading_more: &'static str,
    load_more: &'static str,
    loaded_all: &'static str,
    retry: &'static str,
    editor_new: &'static str,
    editor_edit: &'static str,
    name_label: &'static str,
    description_label: &'static str,
    instructions_label: &'static str,
    tags_label: &'static str,
    name_placeholder: &'static str,
    description_placeholder: &'static str,
    instructions_placeholder: &'static str,
    tags_placeholder: &'static str,
    save: &'static str,
    saving: &'static str,
    cancel: &'static str,
    limits_hint: &'static str,
    boundary_note: &'static str,
    source_label: &'static str,
    updated_label: &'static str,
    bytes_label: &'static str,
    no_description: &'static str,
    auth_title: &'static str,
    auth_body: &'static str,
    forbidden_title: &'static str,
    forbidden_body: &'static str,
    invalid_title: &'static str,
    invalid_body: &'static str,
    not_found_title: &'static str,
    not_found_body: &'static str,
    conflict_title: &'static str,
    conflict_body: &'static str,
    unsupported_title: &'static str,
    unsupported_body: &'static str,
    storage_title: &'static str,
    storage_body: &'static str,
    other_title: &'static str,
    other_body: &'static str,
    problem_name_required: &'static str,
    problem_name_too_long: &'static str,
    problem_description_too_long: &'static str,
    problem_instructions_required: &'static str,
    problem_instructions_too_long: &'static str,
    problem_too_many_tags: &'static str,
    problem_tag_too_long: &'static str,
    problem_nul: &'static str,
}

static SKILL_TEXT_ZH: SkillText = SkillText {
    title: "技能",
    subtitle: "当前账号的个人指令技能。启用的技能会在后续对话回合中作为上下文提供给模型。",
    new_skill: "新建技能",
    refresh: "刷新",
    search_placeholder: "搜索名称、描述或指令（关键词）",
    search_label: "搜索技能",
    clear_search: "清除搜索",
    all: "全部",
    enabled_filter: "已启用",
    disabled_filter: "已停用",
    enable: "启用",
    disable: "停用",
    enabled_pill: "已启用",
    disabled_pill: "未启用",
    edit: "编辑",
    delete: "删除",
    delete_confirm: "确认删除",
    deleting: "删除中…",
    working: "处理中…",
    count_label: "共",
    empty_title: "还没有技能",
    empty_body: "创建一个只属于你的指令技能，例如代码审查清单；它只在你启用后进入后续对话的上下文。",
    no_results_title: "没有匹配的技能",
    no_results_body: "调整关键词或筛选条件后重试。",
    clear_filters: "清除筛选",
    loading: "正在加载…",
    loading_more: "正在加载更多…",
    load_more: "加载更多",
    loaded_all: "已加载全部",
    retry: "重试",
    editor_new: "新建技能",
    editor_edit: "编辑技能",
    name_label: "名称",
    description_label: "描述",
    instructions_label: "指令",
    tags_label: "标签",
    name_placeholder: "例如：代码审查",
    description_placeholder: "一句话说明这个技能的用途",
    instructions_placeholder: "写成给模型的指令；这是文本，不会被执行",
    tags_placeholder: "用逗号分隔，最多 8 个",
    save: "保存",
    saving: "保存中…",
    cancel: "取消",
    limits_hint: "名称最多 64 字符，描述最多 280 字符，指令最多 16 KiB；最多启用 8 个技能，单回合注入的指令合计最多 8 KiB。",
    boundary_note: "仅支持手动创建文本技能：不支持安装、发现、升级、运行/调试或外部工具；技能不会被执行，也不会授予权限。",
    source_label: "来源",
    updated_label: "更新于",
    bytes_label: "UTF-8 字节",
    no_description: "没有描述",
    auth_title: "需要登录",
    auth_body: "请先登录，然后重试。",
    forbidden_title: "没有权限",
    forbidden_body: "当前账号没有修改技能的权限（需要 chat:write）。",
    invalid_title: "输入无效",
    invalid_body: "请检查字段长度和内容后重试。",
    not_found_title: "技能不存在",
    not_found_body: "它可能已被删除，或不属于当前账号。",
    conflict_title: "操作冲突",
    conflict_body: "名称已被使用，或已达到最多 8 个启用技能的上限。",
    unsupported_title: "当前客户端不支持",
    unsupported_body: "当前客户端实现不支持技能接口。",
    storage_title: "存储不可用",
    storage_body: "网关存储暂时不可用，请稍后重试。",
    other_title: "操作失败",
    other_body: "请求未完成，请稍后重试。",
    problem_name_required: "请填写技能名称。",
    problem_name_too_long: "名称最多 64 个字符。",
    problem_description_too_long: "描述最多 280 个字符。",
    problem_instructions_required: "请填写技能指令。",
    problem_instructions_too_long: "指令最多 16 KiB（UTF-8）。",
    problem_too_many_tags: "标签最多 8 个。",
    problem_tag_too_long: "单个标签最多 32 个字符。",
    problem_nul: "内容不能包含 NUL 字符。",
};

static SKILL_TEXT_EN: SkillText = SkillText {
    title: "Skills",
    subtitle: "Personal instruction skills for your account. Enabled skills are provided as context to the model in later conversation turns.",
    new_skill: "New skill",
    refresh: "Refresh",
    search_placeholder: "Search name, description or instructions (keywords)",
    search_label: "Search skills",
    clear_search: "Clear search",
    all: "All",
    enabled_filter: "Enabled",
    disabled_filter: "Disabled",
    enable: "Enable",
    disable: "Disable",
    enabled_pill: "Enabled",
    disabled_pill: "Disabled",
    edit: "Edit",
    delete: "Delete",
    delete_confirm: "Confirm delete",
    deleting: "Deleting…",
    working: "Working…",
    count_label: "Total",
    empty_title: "No skills yet",
    empty_body: "Create a personal instruction skill, such as a code review checklist. It only enters later conversation context after you enable it.",
    no_results_title: "No matching skills",
    no_results_body: "Try a different keyword or filter.",
    clear_filters: "Clear filters",
    loading: "Loading…",
    loading_more: "Loading more…",
    load_more: "Load more",
    loaded_all: "All skills loaded",
    retry: "Retry",
    editor_new: "New skill",
    editor_edit: "Edit skill",
    name_label: "Name",
    description_label: "Description",
    instructions_label: "Instructions",
    tags_label: "Tags",
    name_placeholder: "e.g. Code review",
    description_placeholder: "One line about what this skill is for",
    instructions_placeholder: "Instructions for the model; this is text and is never executed",
    tags_placeholder: "Comma separated, up to 8",
    save: "Save",
    saving: "Saving…",
    cancel: "Cancel",
    limits_hint: "Name up to 64 characters, description up to 280, instructions up to 16 KiB; enable at most 8 skills, and at most 8 KiB of instructions are injected per turn.",
    boundary_note: "Manual text skills only: no install, discovery, upgrade, run/debug or external tools. Skills are not executed and grant no permissions.",
    source_label: "Source",
    updated_label: "Updated",
    bytes_label: "UTF-8 bytes",
    no_description: "No description",
    auth_title: "Sign in required",
    auth_body: "Sign in first, then retry.",
    forbidden_title: "Not permitted",
    forbidden_body: "This account cannot modify skills (chat:write is required).",
    invalid_title: "Invalid input",
    invalid_body: "Check the field lengths and content, then retry.",
    not_found_title: "Skill not found",
    not_found_body: "It may have been deleted or belong to another account.",
    conflict_title: "Conflict",
    conflict_body: "The name is already in use, or the limit of 8 enabled skills has been reached.",
    unsupported_title: "Not supported by this client",
    unsupported_body: "This client implementation does not support the skills API.",
    storage_title: "Storage unavailable",
    storage_body: "Gateway storage is temporarily unavailable; retry later.",
    other_title: "Operation failed",
    other_body: "The request did not complete; retry later.",
    problem_name_required: "Enter a skill name.",
    problem_name_too_long: "The name can be at most 64 characters.",
    problem_description_too_long: "The description can be at most 280 characters.",
    problem_instructions_required: "Enter skill instructions.",
    problem_instructions_too_long: "Instructions can be at most 16 KiB (UTF-8).",
    problem_too_many_tags: "At most 8 tags are allowed.",
    problem_tag_too_long: "A tag can be at most 32 characters.",
    problem_nul: "Content must not contain NUL characters.",
};

static SKILL_TEXT_AR: SkillText = SkillText {
    title: "المهارات",
    subtitle: "مهارات تعليمات شخصية لحسابك. تُقدَّم المهارات المفعّلة كسياق للنموذج في أدوار المحادثة اللاحقة.",
    new_skill: "مهارة جديدة",
    refresh: "تحديث",
    search_placeholder: "ابحث في الاسم أو الوصف أو التعليمات (كلمات مفتاحية)",
    search_label: "بحث المهارات",
    clear_search: "مسح البحث",
    all: "الكل",
    enabled_filter: "مفعّلة",
    disabled_filter: "غير مفعّلة",
    enable: "تفعيل",
    disable: "تعطيل",
    enabled_pill: "مفعّلة",
    disabled_pill: "غير مفعّلة",
    edit: "تعديل",
    delete: "حذف",
    delete_confirm: "تأكيد الحذف",
    deleting: "جارٍ الحذف…",
    working: "جارٍ العمل…",
    count_label: "الإجمالي",
    empty_title: "لا توجد مهارات بعد",
    empty_body: "أنشئ مهارة تعليمات خاصة بك، مثل قائمة مراجعة الكود. لا تدخل سياق المحادثة إلا بعد تفعيلها.",
    no_results_title: "لا توجد مهارات مطابقة",
    no_results_body: "جرّب كلمات أو عوامل تصفية أخرى.",
    clear_filters: "مسح عوامل التصفية",
    loading: "جارٍ التحميل…",
    loading_more: "جارٍ تحميل المزيد…",
    load_more: "تحميل المزيد",
    loaded_all: "تم تحميل الكل",
    retry: "إعادة المحاولة",
    editor_new: "مهارة جديدة",
    editor_edit: "تعديل المهارة",
    name_label: "الاسم",
    description_label: "الوصف",
    instructions_label: "التعليمات",
    tags_label: "الوسوم",
    name_placeholder: "مثال: مراجعة الكود",
    description_placeholder: "سطر واحد عن الغرض من هذه المهارة",
    instructions_placeholder: "تعليمات للنموذج؛ نص فقط ولا يُنفَّذ",
    tags_placeholder: "مفصولة بفواصل، حتى 8",
    save: "حفظ",
    saving: "جارٍ الحفظ…",
    cancel: "إلغاء",
    limits_hint: "الاسم حتى 64 حرفًا، الوصف حتى 280 حرفًا، التعليمات حتى 16 كيلوبايت؛ يمكن تفعيل 8 مهارات كحد أقصى، ويُحقن حتى 8 كيلوبايت من التعليمات في الدور الواحد.",
    boundary_note: "مهارات نصية يدوية فقط: لا تثبيت أو اكتشاف أو ترقية أو تشغيل/تصحيح أو أدوات خارجية. لا تُنفَّذ المهارات ولا تمنح صلاحيات.",
    source_label: "المصدر",
    updated_label: "آخر تحديث",
    bytes_label: "بايت UTF-8",
    no_description: "بلا وصف",
    auth_title: "يلزم تسجيل الدخول",
    auth_body: "سجّل الدخول أولًا ثم أعد المحاولة.",
    forbidden_title: "غير مسموح",
    forbidden_body: "لا يملك حسابك صلاحية تعديل المهارات (chat:write مطلوبة).",
    invalid_title: "إدخال غير صالح",
    invalid_body: "تحقق من طول الحقول والمحتوى ثم أعد المحاولة.",
    not_found_title: "المهارة غير موجودة",
    not_found_body: "ربما حُذفت أو لا تتبع حسابك.",
    conflict_title: "تعارض",
    conflict_body: "الاسم مستخدم أو تم بلوغ حد 8 مهارات مفعّلة.",
    unsupported_title: "غير مدعوم في هذا العميل",
    unsupported_body: "هذا العميل لا يدعم واجهة المهارات.",
    storage_title: "التخزين غير متاح",
    storage_body: "تخزين البوابة غير متاح مؤقتًا؛ أعد المحاولة لاحقًا.",
    other_title: "فشل الإجراء",
    other_body: "لم يكتمل الطلب؛ أعد المحاولة لاحقًا.",
    problem_name_required: "أدخل اسم المهارة.",
    problem_name_too_long: "الاسم حتى 64 حرفًا.",
    problem_description_too_long: "الوصف حتى 280 حرفًا.",
    problem_instructions_required: "أدخل تعليمات المهارة.",
    problem_instructions_too_long: "التعليمات حتى 16 كيلوبايت (UTF-8).",
    problem_too_many_tags: "الحد الأقصى 8 وسوم.",
    problem_tag_too_long: "الوسم حتى 32 حرفًا.",
    problem_nul: "لا يجوز أن يحتوي المحتوى على حرف NUL.",
};

fn skill_text(lang: Lang) -> &'static SkillText {
    match lang {
        Lang::ZhCn => &SKILL_TEXT_ZH,
        Lang::EnUs => &SKILL_TEXT_EN,
        Lang::Ar => &SKILL_TEXT_AR,
    }
}

fn failure_copy(text: &SkillText, failure: SkillFailure) -> (&'static str, &'static str) {
    match failure {
        SkillFailure::Unauthenticated => (text.auth_title, text.auth_body),
        SkillFailure::Forbidden => (text.forbidden_title, text.forbidden_body),
        SkillFailure::InvalidInput => (text.invalid_title, text.invalid_body),
        SkillFailure::NotFound => (text.not_found_title, text.not_found_body),
        SkillFailure::Conflict => (text.conflict_title, text.conflict_body),
        SkillFailure::Unsupported => (text.unsupported_title, text.unsupported_body),
        SkillFailure::Storage => (text.storage_title, text.storage_body),
        SkillFailure::Other => (text.other_title, text.other_body),
    }
}

fn failure_icon(failure: SkillFailure) -> IconKind {
    match failure {
        SkillFailure::Unauthenticated => IconKind::User,
        SkillFailure::Forbidden => IconKind::EyeOff,
        SkillFailure::InvalidInput => IconKind::CircleAlert,
        SkillFailure::NotFound => IconKind::Search,
        SkillFailure::Conflict => IconKind::TriangleAlert,
        SkillFailure::Unsupported => IconKind::CircleHelp,
        SkillFailure::Storage => IconKind::Database,
        SkillFailure::Other => IconKind::CircleX,
    }
}

fn problem_text(text: &SkillText, problem: DraftProblem) -> &'static str {
    match problem {
        DraftProblem::NameRequired => text.problem_name_required,
        DraftProblem::NameTooLong => text.problem_name_too_long,
        DraftProblem::DescriptionTooLong => text.problem_description_too_long,
        DraftProblem::InstructionsRequired => text.problem_instructions_required,
        DraftProblem::InstructionsTooLong => text.problem_instructions_too_long,
        DraftProblem::TooManyTags => text.problem_too_many_tags,
        DraftProblem::TagTooLong => text.problem_tag_too_long,
        DraftProblem::Nul => text.problem_nul,
    }
}

/// 行内指令预览：按字符截断并加省略号；不改变存储内容。
fn preview_instructions(instructions: &str) -> String {
    let mut preview: String = instructions
        .chars()
        .take(SKILL_PREVIEW_CHARS)
        .collect::<String>();
    if instructions.chars().count() > SKILL_PREVIEW_CHARS {
        preview.push('…');
    }
    preview
}

// ---------------------------------------------------------------------------------------------
// 控制器
// ---------------------------------------------------------------------------------------------

/// 列表加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SkillLoad {
    /// 尚未加载。
    #[default]
    Idle,
    /// 正在加载第一页（若已有条目，渲染会保留旧条目并显示刷新提示）。
    Loading,
    /// 第一页已就绪（空 / 非空都算成功）。
    Ready,
    /// 第一页加载失败；失败原因用于渲染真实错误。
    Failed(SkillFailure),
}

/// 页面控制器：无 GPUI 依赖，可在无窗口环境测试。
///
/// 所有列表结果必须带 [`SkillController::begin_refresh`] / `begin_load_more` 返回的
/// generation；过期响应会被忽略。写操作使用 [`SkillController::begin_save`] 等返回的
/// epoch，过期结果同样被忽略，避免旧响应覆盖新状态。
pub struct SkillController {
    source: Arc<dyn SkillDataSource>,
    phase: SkillLoad,
    items: Vec<Skill>,
    total: u64,
    loading_more: bool,
    load_more_error: Option<SkillFailure>,
    generation: u64,
    filter: Option<bool>,
    search: String,
    form_open: bool,
    editing_id: Option<String>,
    draft_problem: Option<DraftProblem>,
    saving: bool,
    toggling_id: Option<String>,
    deleting_id: Option<String>,
    pending_delete: Option<String>,
    mutation_epoch: u64,
    mutation_error: Option<SkillFailure>,
}

impl SkillController {
    /// 用数据源创建控制器；初始为 [`SkillLoad::Idle`]。
    pub fn new(source: Arc<dyn SkillDataSource>) -> Self {
        Self {
            source,
            phase: SkillLoad::Idle,
            items: Vec::new(),
            total: 0,
            loading_more: false,
            load_more_error: None,
            generation: 0,
            filter: None,
            search: String::new(),
            form_open: false,
            editing_id: None,
            draft_problem: None,
            saving: false,
            toggling_id: None,
            deleting_id: None,
            pending_delete: None,
            mutation_epoch: 0,
            mutation_error: None,
        }
    }

    /// 底层数据源。
    pub fn source(&self) -> &Arc<dyn SkillDataSource> {
        &self.source
    }

    /// 第一页加载状态。
    pub fn phase(&self) -> SkillLoad {
        self.phase
    }

    /// 当前已加载的条目（按网关顺序）。
    pub fn items(&self) -> &[Skill] {
        &self.items
    }

    /// 满足当前筛选条件的服务端总数。
    pub fn total(&self) -> u64 {
        self.total
    }

    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        (self.items.len() as u64) < self.total
    }

    /// 是否正在加载下一页。
    pub fn loading_more(&self) -> bool {
        self.loading_more
    }

    /// 加载下一页失败的原因。
    pub fn load_more_error(&self) -> Option<SkillFailure> {
        self.load_more_error
    }

    /// 当前启用状态筛选：`None` 全部、`Some(true)` 已启用、`Some(false)` 已停用。
    pub fn filter(&self) -> Option<bool> {
        self.filter
    }

    /// 当前生效的关键词检索串（已 trim，最多 200 字符）。
    pub fn search(&self) -> &str {
        &self.search
    }

    /// 当前是否有任何生效的筛选 / 搜索条件。
    pub fn has_active_filters(&self) -> bool {
        self.filter.is_some() || !self.search.is_empty()
    }

    /// 编辑器是否打开。
    pub fn form_open(&self) -> bool {
        self.form_open
    }

    /// 正在编辑的条目 id；新建时为 `None`。
    pub fn editing_id(&self) -> Option<&str> {
        self.editing_id.as_deref()
    }

    /// 编辑器本地校验问题。
    pub fn draft_problem(&self) -> Option<DraftProblem> {
        self.draft_problem
    }

    /// 是否正在保存。
    pub fn saving(&self) -> bool {
        self.saving
    }

    /// 正在启停的条目 id。
    pub fn toggling_id(&self) -> Option<&str> {
        self.toggling_id.as_deref()
    }

    /// 正在删除的条目 id。
    pub fn deleting_id(&self) -> Option<&str> {
        self.deleting_id.as_deref()
    }

    /// 等待第二次点击确认删除的条目 id。
    pub fn pending_delete(&self) -> Option<&str> {
        self.pending_delete.as_deref()
    }

    /// 最近一次写操作失败的原因（在编辑器或列表上方显示）。
    pub fn mutation_error(&self) -> Option<SkillFailure> {
        self.mutation_error
    }

    /// 是否有写操作正在进行。
    pub fn is_mutating(&self) -> bool {
        self.saving || self.toggling_id.is_some() || self.deleting_id.is_some()
    }

    /// 设置启用状态筛选（下一次 [`Self::begin_refresh`] 生效）。
    pub fn set_filter(&mut self, filter: Option<bool>) {
        self.filter = filter;
    }

    /// 设置关键词检索串（trim；空串表示不过滤；超长按字符截断到 200）。
    pub fn set_search(&mut self, raw: &str) {
        self.search = raw
            .trim()
            .chars()
            .take(SKILL_SEARCH_MAX_CHARS)
            .collect::<String>();
    }

    /// 清除全部筛选与搜索。
    pub fn clear_filters(&mut self) {
        self.filter = None;
        self.search.clear();
    }

    /// 构造当前筛选 / 搜索下的一页查询。
    pub fn query(&self, offset: u32) -> SkillQuery {
        SkillQuery {
            search: (!self.search.is_empty()).then(|| self.search.clone()),
            enabled: self.filter,
            limit: SKILLS_PAGE_LIMIT,
            offset,
        }
    }

    /// 开始加载第一页：递增 generation、进入 `Loading`、取消失效的加载更多 / 删除确认。
    pub fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.phase = SkillLoad::Loading;
        self.loading_more = false;
        self.load_more_error = None;
        self.pending_delete = None;
        self.mutation_error = None;
        self.generation
    }

    /// 开始加载下一页；仅在 `Ready` 且还有更多条目时返回 `(generation, offset)`。
    pub fn begin_load_more(&mut self) -> Option<(u64, u32)> {
        if self.phase != SkillLoad::Ready || self.loading_more || !self.has_more() {
            return None;
        }
        self.loading_more = true;
        self.load_more_error = None;
        Some((self.generation, self.items.len() as u32))
    }

    /// 应用列表结果：`offset == 0` 是刷新，其余是加载更多。过期 generation 被忽略。
    pub fn apply_list(
        &mut self,
        generation: u64,
        offset: u32,
        result: Result<SkillPage, SkillFailure>,
    ) {
        if generation != self.generation {
            return;
        }
        if offset == 0 {
            self.loading_more = false;
            self.load_more_error = None;
            match result {
                Ok(page) => {
                    self.items = page.items;
                    self.total = page.total;
                    self.phase = SkillLoad::Ready;
                }
                Err(failure) => {
                    self.items.clear();
                    self.total = 0;
                    self.phase = SkillLoad::Failed(failure);
                }
            }
            return;
        }
        self.loading_more = false;
        match result {
            Ok(page) => {
                for item in page.items {
                    if !self.items.iter().any(|existing| existing.id == item.id) {
                        self.items.push(item);
                    }
                }
                self.total = page.total;
                self.load_more_error = None;
            }
            Err(failure) => self.load_more_error = Some(failure),
        }
    }

    /// 打开“新建”编辑器并重置草稿状态。
    pub fn open_create(&mut self) -> bool {
        if self.is_mutating() {
            return false;
        }
        self.form_open = true;
        self.editing_id = None;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        true
    }

    /// 打开一条现有技能的编辑器。
    pub fn open_edit(&mut self, item: &Skill) -> bool {
        if self.is_mutating() {
            return false;
        }
        self.form_open = true;
        self.editing_id = Some(item.id.clone());
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        true
    }

    /// 关闭编辑器（保存中时忽略）。
    pub fn close_form(&mut self) {
        if self.saving {
            return;
        }
        self.form_open = false;
        self.editing_id = None;
        self.draft_problem = None;
        self.mutation_error = None;
    }

    /// 设置本地草稿校验问题。
    pub fn set_draft_problem(&mut self, problem: Option<DraftProblem>) {
        self.draft_problem = problem;
    }

    /// 开始保存；有其它写操作进行中时返回 `None`。
    pub fn begin_save(&mut self) -> Option<u64> {
        if self.is_mutating() {
            return None;
        }
        self.saving = true;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用保存结果。过期 epoch 被忽略。
    ///
    /// 成功：更新或插入条目、关闭编辑器并返回 `Some(true)`（调用方随后刷新第一页以恢复
    /// 服务端排序 / 筛选）；失败：保留表单与草稿、记录错误并返回 `Some(false)`。
    pub fn apply_save(&mut self, epoch: u64, result: Result<Skill, SkillFailure>) -> Option<bool> {
        if epoch != self.mutation_epoch {
            return None;
        }
        self.saving = false;
        match result {
            Ok(skill) => {
                let was_edit = self.editing_id.take().is_some();
                if let Some(position) = self.items.iter().position(|item| item.id == skill.id) {
                    self.items[position] = skill;
                } else {
                    self.items.insert(0, skill);
                    if !was_edit {
                        self.total = self.total.saturating_add(1);
                    }
                }
                self.form_open = false;
                self.draft_problem = None;
                self.mutation_error = None;
                Some(true)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                Some(false)
            }
        }
    }

    /// 开始启停；有其它写操作进行中时返回 `None`。
    pub fn begin_toggle(&mut self, id: &str) -> Option<u64> {
        if self.is_mutating() {
            return None;
        }
        self.toggling_id = Some(id.to_owned());
        self.pending_delete = None;
        self.mutation_error = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用启停结果。失败时保留条目原有的真实状态并记录错误。
    pub fn apply_toggle(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<Skill, SkillFailure>,
    ) -> Option<bool> {
        if epoch != self.mutation_epoch {
            return None;
        }
        self.toggling_id = None;
        match result {
            Ok(skill) if skill.id == id => {
                if let Some(position) = self.items.iter().position(|item| item.id == id) {
                    self.items[position] = skill;
                }
                self.mutation_error = None;
                Some(true)
            }
            Ok(_) => {
                // 服务端返回了别的记录：视为不一致，不应用它。
                self.mutation_error = Some(SkillFailure::Other);
                Some(false)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                Some(false)
            }
        }
    }

    /// 处理删除点击：第一次只进入“确认删除”状态并返回 `false`；同一 id 第二次点击返回 `true`。
    pub fn request_delete(&mut self, id: &str) -> bool {
        if self.is_mutating() {
            return false;
        }
        if self.pending_delete.as_deref() == Some(id) {
            return true;
        }
        self.pending_delete = Some(id.to_owned());
        self.mutation_error = None;
        false
    }

    /// 开始删除（通常在第二次确认点击后调用）。
    pub fn begin_delete(&mut self, id: &str) -> Option<u64> {
        if self.is_mutating() {
            return None;
        }
        self.deleting_id = Some(id.to_owned());
        self.pending_delete = None;
        self.mutation_error = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用删除结果。失败时保留条目并记录错误。
    pub fn apply_delete(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<(), SkillFailure>,
    ) -> Option<bool> {
        if epoch != self.mutation_epoch {
            return None;
        }
        self.deleting_id = None;
        match result {
            Ok(()) => {
                self.items.retain(|item| item.id != id);
                self.total = self.total.saturating_sub(1);
                self.mutation_error = None;
                Some(true)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                Some(false)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// GPUI 页面
// ---------------------------------------------------------------------------------------------

/// Skills 页面实体。宿主（Shell）用 `cx.new(|cx| SkillsPage::new(client, theme, lang))` 创建。
pub struct SkillsPage {
    controller: SkillController,
    theme: DshTheme,
    lang: Lang,
    search_input: Option<Entity<InputState>>,
    name_input: Option<Entity<InputState>>,
    description_input: Option<Entity<InputState>>,
    tags_input: Option<Entity<InputState>>,
    instructions_input: Option<Entity<TextareaState>>,
    input_lang: Option<Lang>,
    _search_subscription: Option<Subscription>,
    _tags_subscription: Option<Subscription>,
}

impl SkillsPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::from_source(Arc::new(ClientSkillDataSource::new(client)), theme, lang)
    }

    /// 用任意 [`SkillDataSource`] 创建页面（测试 / 宿主注入用）。
    pub fn from_source(source: Arc<dyn SkillDataSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: SkillController::new(source),
            theme,
            lang,
            search_input: None,
            name_input: None,
            description_input: None,
            tags_input: None,
            instructions_input: None,
            input_lang: None,
            _search_subscription: None,
            _tags_subscription: None,
        }
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.theme
    }

    /// 设置 DSH 主题（宿主主题切换时调用）。
    pub fn set_theme(&mut self, theme: DshTheme) {
        self.theme = theme;
    }

    /// 按主题名设置（与 `AppShell` 的主题枚举配套）。
    pub fn set_theme_name(&mut self, theme: ThemeName) {
        self.theme = dsh_theme_for(theme);
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 设置语言；下一次渲染会同步输入框占位符。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 只读控制器（读取真实状态 / 无窗口测试）。
    pub fn controller(&self) -> &SkillController {
        &self.controller
    }

    /// 尚未开始加载时启动首次加载；已加载 / 加载中 / 失败后调用为空操作。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.controller.phase() == SkillLoad::Idle {
            self.start_refresh(cx);
        }
    }

    /// 强制重新加载当前筛选 / 搜索下的第一页。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        let generation = self.controller.begin_refresh();
        let query = self.controller.query(0);
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_skills(query)
                .await
                .map_err(|error| SkillFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                page.controller.apply_list(generation, 0, result);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_more(&mut self, cx: &mut Context<Self>) {
        let Some((generation, offset)) = self.controller.begin_load_more() else {
            return;
        };
        let query = self.controller.query(offset);
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_skills(query)
                .await
                .map_err(|error| SkillFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                page.controller.apply_list(generation, offset, result);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_save(
        &mut self,
        id: Option<String>,
        request: SaveRequest,
        cx: &mut Context<Self>,
    ) {
        let Some(epoch) = self.controller.begin_save() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = match (id, request) {
                (None, SaveRequest::Create(request)) => source
                    .create_skill(request)
                    .await
                    .map_err(|error| SkillFailure::from_client_error(&error)),
                (Some(id), SaveRequest::Update(request)) => source
                    .update_skill(id, request)
                    .await
                    .map_err(|error| SkillFailure::from_client_error(&error)),
                // 表单状态与请求类型不匹配：不发送任何请求，按失败处理。
                _ => Err(SkillFailure::Other),
            };
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_save(epoch, result) == Some(true) {
                    // 保存成功：按服务端真实顺序与当前筛选重新加载第一页。
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_toggle(&mut self, id: String, enable: bool, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_toggle(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .set_skill_enabled(id.clone(), enable)
                .await
                .map_err(|error| SkillFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                page.controller.apply_toggle(epoch, &id, result);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_delete(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_delete(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .delete_skill(id.clone())
                .await
                .map_err(|error| SkillFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                page.controller.apply_delete(epoch, &id, result);
                cx.notify();
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------ 输入框

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = skill_text(self.lang);
        if self.search_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.search_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut SkillsPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.apply_search(cx);
                    }
                },
            );
            self.search_input = Some(input);
            self._search_subscription = Some(subscription);
        }
        if self.name_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(text.name_placeholder));
            self.name_input = Some(input);
        }
        if self.description_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(text.description_placeholder)
            });
            self.description_input = Some(input);
        }
        if self.tags_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(text.tags_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut SkillsPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_from_editor(cx);
                    }
                },
            );
            self.tags_input = Some(input);
            self._tags_subscription = Some(subscription);
        }
        if self.instructions_input.is_none() {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(text.instructions_placeholder)
                    .auto_grow(4, 12)
            });
            self.instructions_input = Some(input);
        }
        if self.input_lang != Some(self.lang) {
            let text = skill_text(self.lang);
            if let Some(input) = &self.search_input {
                let placeholder = text.search_placeholder;
                input.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
            }
            if let Some(input) = &self.name_input {
                let placeholder = text.name_placeholder;
                input.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
            }
            if let Some(input) = &self.description_input {
                let placeholder = text.description_placeholder;
                input.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
            }
            if let Some(input) = &self.tags_input {
                let placeholder = text.tags_placeholder;
                input.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
            }
            if let Some(input) = &self.instructions_input {
                let placeholder = text.instructions_placeholder;
                input.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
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

    fn name_text(&self, cx: &App) -> String {
        self.name_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn description_text(&self, cx: &App) -> String {
        self.description_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn instructions_text(&self, cx: &App) -> String {
        self.instructions_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn tags_text(&self, cx: &App) -> String {
        self.tags_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn set_search_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.search_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_name_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.name_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_description_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.description_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_instructions_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.instructions_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn set_tags_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.tags_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn clear_editor_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_name_value("", window, cx);
        self.set_description_value("", window, cx);
        self.set_instructions_value("", window, cx);
        self.set_tags_value("", window, cx);
    }

    fn fill_editor(&self, item: &Skill, window: &mut Window, cx: &mut Context<Self>) {
        self.set_name_value(&item.name, window, cx);
        self.set_description_value(&item.description, window, cx);
        self.set_instructions_value(&item.instructions, window, cx);
        self.set_tags_value(&item.tags.join(", "), window, cx);
    }

    // ------------------------------------------------------------------ 动作

    fn apply_search(&mut self, cx: &mut Context<Self>) {
        let text = self.search_text(cx);
        self.controller.set_search(&text);
        self.start_refresh(cx);
    }

    fn save_from_editor(&mut self, cx: &mut Context<Self>) {
        let built = validate_skill_draft(
            &self.name_text(cx),
            &self.description_text(cx),
            &self.instructions_text(cx),
            &self.tags_text(cx),
        );
        match built {
            Ok(draft) => {
                self.controller.set_draft_problem(None);
                match self.controller.editing_id().map(str::to_owned) {
                    Some(id) => {
                        let request = SaveRequest::Update(update_request_from_draft(&draft));
                        self.start_save(Some(id), request, cx);
                    }
                    None => {
                        let request = SaveRequest::Create(create_request_from_draft(&draft));
                        self.start_save(None, request, cx);
                    }
                }
                cx.notify();
            }
            Err(problem) => {
                self.controller.set_draft_problem(Some(problem));
                cx.notify();
            }
        }
    }

    fn on_new_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.open_create() {
            self.clear_editor_inputs(window, cx);
            cx.notify();
        }
    }

    fn on_edit_click(
        &mut self,
        item: Skill,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.open_edit(&item) {
            self.fill_editor(&item, window, cx);
            cx.notify();
        }
    }

    fn on_cancel_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.controller.close_form();
        self.clear_editor_inputs(window, cx);
        cx.notify();
    }

    fn on_save_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let _ = window;
        self.save_from_editor(cx);
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn on_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_search(cx);
    }

    fn on_clear_search_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_search_value("", window, cx);
        self.controller.set_search("");
        self.start_refresh(cx);
    }

    fn on_clear_filters_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_search_value("", window, cx);
        self.controller.clear_filters();
        self.start_refresh(cx);
    }

    fn on_filter_click(&mut self, filter: Option<bool>, cx: &mut Context<Self>) {
        self.controller.set_filter(filter);
        self.start_refresh(cx);
    }

    fn on_toggle_click(
        &mut self,
        id: String,
        enable: bool,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_toggle(id, enable, cx);
        cx.notify();
    }

    fn on_delete_click(
        &mut self,
        id: String,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.controller.request_delete(&id) {
            self.start_delete(id, cx);
        }
        cx.notify();
    }

    fn on_load_more_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_more(cx);
    }

    // ------------------------------------------------------------------ 渲染

    fn render_header(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = skill_text(lang);
        let can_new = !self.controller.is_mutating() && !self.controller.form_open();
        div()
            .flex_row_dir(cx)
            .items_start()
            .gap(px(12.0))
            .w_full()
            .min_w_0()
            .child(
                div()
                    .size(px(36.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(IconKind::Wrench)
                            .size(18.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.0))
                    .child(
                        apply_type(
                            div()
                                .text_color(color(palette.label.primary))
                                .child(text.title),
                            DSH_TYPE_TITLE_M,
                        ),
                    )
                    .child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary))
                                .child(text.subtitle),
                            DSH_TYPE_SMALL,
                        ),
                    ),
            )
            .child(
                Button::primary("skills-new", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Plus)
                    .label(text.new_skill)
                    .disabled(!can_new)
                    .accessibility_id("skills.new")
                    .on_click(cx.listener(Self::on_new_click)),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn chip(
        id: &'static str,
        key: String,
        label: impl Into<SharedString>,
        selected: bool,
        disabled: bool,
        palette: DshPalette,
        focus: FocusHandle,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        let label = label.into();
        let bg = if selected {
            palette.interactive.selected_fill
        } else {
            palette.bg.base
        };
        let border = if selected {
            palette.border.selected
        } else {
            palette.border.l2
        };
        let text_color = if disabled {
            palette.label.tertiary
        } else if selected {
            palette.label.primary
        } else {
            palette.label.secondary
        };
        div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .track_focus(&focus)
            .aria_label(label.clone())
            .accessibility_id(key)
            .flex()
            .items_center()
            .gap(px(4.0))
            .px(px(10.0))
            .py(px(4.0))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(border))
            .bg(color(bg))
            .when(!disabled, |this| {
                this.cursor_pointer()
                    .hover(|style| style.bg(color(palette.interactive.hover)))
                    .on_click(on_click)
            })
            .when(disabled, |this| this.opacity(0.5))
            .child(
                apply_type(div().text_color(color(text_color)), DSH_TYPE_SMALL).child(label),
            )
            .into_any_element()
    }

    fn render_toolbar(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = skill_text(lang);
        let search_slot: AnyElement = match &self.search_input {
            Some(input) => div()
                .flex_1()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .aria_label(text.search_label)
                        .accessibility_id("skills.search"),
                )
                .into_any_element(),
            None => div().flex_1().min_w_0().into_any_element(),
        };
        let all_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_skills_filter_all".into()),
        );
        let enabled_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_skills_filter_enabled".into()),
        );
        let disabled_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_skills_filter_disabled".into()),
        );
        let has_search = !self.controller.search().is_empty();
        let has_active = self.controller.has_active_filters();
        let refreshing = self.controller.phase() == SkillLoad::Loading;

        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(search_slot)
                    .child(
                        Button::outline("skills-search", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Search)
                            .label(text.search_label)
                            .disabled(refreshing)
                            .on_click(cx.listener(Self::on_search_click)),
                    )
                    .when(has_search, |this| {
                        this.child(
                            Button::ghost("skills-clear-search", palette)
                                .size(ButtonSize::Sm)
                                .icon(IconKind::Close)
                                .label(text.clear_search)
                                .disabled(refreshing)
                                .on_click(cx.listener(Self::on_clear_search_click)),
                        )
                    }),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .child(Self::chip(
                        "skills-filter-all",
                        "skills.filter.all".to_owned(),
                        text.all,
                        self.controller.filter().is_none(),
                        refreshing,
                        palette,
                        all_focus,
                        cx.listener(|this, _, _, cx| this.on_filter_click(None, cx)),
                    ))
                    .child(Self::chip(
                        "skills-filter-enabled",
                        "skills.filter.enabled".to_owned(),
                        text.enabled_filter,
                        self.controller.filter() == Some(true),
                        refreshing,
                        palette,
                        enabled_focus,
                        cx.listener(|this, _, _, cx| this.on_filter_click(Some(true), cx)),
                    ))
                    .child(Self::chip(
                        "skills-filter-disabled",
                        "skills.filter.disabled".to_owned(),
                        text.disabled_filter,
                        self.controller.filter() == Some(false),
                        refreshing,
                        palette,
                        disabled_focus,
                        cx.listener(|this, _, _, cx| this.on_filter_click(Some(false), cx)),
                    ))
                    .when(has_active, |this| {
                        this.child(
                            Button::ghost("skills-clear-filters", palette)
                                .size(ButtonSize::Sm)
                                .label(text.clear_filters)
                                .disabled(refreshing)
                                .on_click(cx.listener(Self::on_clear_filters_click)),
                        )
                    }),
            )
            .child(
                apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.limits_hint),
                    DSH_TYPE_MICRO,
                ),
            )
            .child(
                apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.boundary_note),
                    DSH_TYPE_MICRO,
                ),
            )
            .into_any_element()
    }

    fn render_editor(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = skill_text(lang);
        let saving = self.controller.saving();
        let is_edit = self.controller.editing_id().is_some();
        let field = |label: &'static str, input: AnyElement| -> AnyElement {
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(4.0))
                .child(
                    apply_type(
                        div()
                            .text_color(color(palette.label.secondary))
                            .child(label),
                        DSH_TYPE_MICRO,
                    ),
                )
                .child(input)
                .into_any_element()
        };
        let name_slot: AnyElement = match &self.name_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.name_label)
                .accessibility_id("skills.editor.name")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let description_slot: AnyElement = match &self.description_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.description_label)
                .accessibility_id("skills.editor.description")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let instructions_slot: AnyElement = match &self.instructions_input {
            Some(input) => TextareaField::new(input, palette)
                .min_height(120.0)
                .disabled(saving)
                .aria_label(text.instructions_label)
                .accessibility_id("skills.editor.instructions")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let tags_slot: AnyElement = match &self.tags_input {
            Some(input) => InputField::new(input, palette)
                .disabled(saving)
                .aria_label(text.tags_label)
                .accessibility_id("skills.editor.tags")
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let problem = self
            .controller
            .draft_problem()
            .map(|problem| problem_text(text, problem));
        let mutation_error = self
            .controller
            .mutation_error()
            .filter(|_| self.controller.form_open());
        let inline_error = mutation_error
            .map(|failure| failure_copy(text, failure).1)
            .or(problem);

        div()
            .id("skills-editor")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                apply_type(
                    div()
                        .text_color(color(palette.label.primary))
                        .child(if is_edit {
                            text.editor_edit
                        } else {
                            text.editor_new
                        }),
                    DSH_TYPE_CONTROL_STRONG,
                ),
            )
            .child(field(text.name_label, name_slot))
            .child(field(text.description_label, description_slot))
            .child(field(text.instructions_label, instructions_slot))
            .child(field(text.tags_label, tags_slot))
            .when_some(inline_error, |this, error| {
                this.child(Self::inline_problem(palette, error, cx))
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        Button::primary("skills-save", palette)
                            .size(ButtonSize::Sm)
                            .icon(if saving {
                                IconKind::Spinner
                            } else {
                                IconKind::Check
                            })
                            .label(if saving { text.saving } else { text.save })
                            .disabled(saving)
                            .accessibility_id("skills.editor.save")
                            .on_click(cx.listener(Self::on_save_click)),
                    )
                    .child(
                        Button::outline("skills-cancel", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.cancel)
                            .disabled(saving)
                            .accessibility_id("skills.editor.cancel")
                            .on_click(cx.listener(Self::on_cancel_click)),
                    ),
            )
            .into_any_element()
    }

    fn inline_problem(palette: DshPalette, message: &'static str, cx: &App) -> AnyElement {
        div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(6.0))
            .w_full()
            .min_w_0()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(DSH_RADIUS_MD))
            .bg(color(palette.interactive.hover))
            .child(
                Icon::new(IconKind::CircleAlert)
                    .size(14.0)
                    .color(color(palette.accessible.error)),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.accessible.error))
                        .child(message),
                    DSH_TYPE_SMALL,
                ),
            )
            .into_any_element()
    }

    fn message_block(
        &self,
        palette: DshPalette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: &'static str,
        action: Option<AnyElement>,
    ) -> AnyElement {
        div()
            .v_flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(32.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .size(px(36.0))
                    .flex()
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
                        .text_color(color(palette.label.primary))
                        .child(title),
                    DSH_TYPE_CONTROL_STRONG,
                ),
            )
            .when(!body.is_empty(), |this| {
                this.child(
                    apply_type(
                        div()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary))
                            .child(body),
                        DSH_TYPE_SMALL,
                    ),
                )
            })
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn retry_button(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = skill_text(lang);
        Button::outline("skills-retry", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(text.retry)
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn render_body(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = skill_text(lang);
        let phase = self.controller.phase();
        let items = self.controller.items();
        if matches!(phase, SkillLoad::Failed(_)) {
            let failure = match phase {
                SkillLoad::Failed(failure) => failure,
                _ => SkillFailure::Other,
            };
            let (title, body) = failure_copy(text, failure);
            return self.message_block(
                palette,
                failure_icon(failure),
                if failure == SkillFailure::Unauthenticated {
                    palette.label.secondary
                } else {
                    palette.accessible.error
                },
                title,
                body,
                Some(self.retry_button(palette, lang, cx)),
            );
        }
        if items.is_empty() {
            if matches!(phase, SkillLoad::Idle | SkillLoad::Loading) {
                return self.loading_block(palette, lang, cx);
            }
            if self.controller.has_active_filters() {
                return self.message_block(
                    palette,
                    IconKind::Search,
                    palette.label.secondary,
                    text.no_results_title,
                    text.no_results_body,
                    Some(
                        Button::outline("skills-empty-clear", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.clear_filters)
                            .on_click(cx.listener(Self::on_clear_filters_click)),
                    ),
                );
            }
            return self.message_block(
                palette,
                IconKind::Wrench,
                palette.label.secondary,
                text.empty_title,
                text.empty_body,
                Some(
                    Button::primary("skills-empty-new", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Plus)
                        .label(text.new_skill)
                        .disabled(self.controller.is_mutating() || self.controller.form_open())
                        .on_click(cx.listener(Self::on_new_click)),
                ),
            );
        }

        let refreshing = phase == SkillLoad::Loading;
        let mut rows: Vec<AnyElement> = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                rows.push(
                    div()
                        .h(px(DSH_HAIRLINE_WIDTH))
                        .w_full()
                        .bg(color(palette.border.l2))
                        .into_any_element(),
                );
            }
            rows.push(self.skill_row(palette, lang, cx, index, item));
        }
        let load_more_error = self.controller.load_more_error().map(|failure| {
            failure_copy(text, failure).1
        });
        let footer: AnyElement = if let Some(error) = load_more_error {
            div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(8.0))
                .child(
                    apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error))
                            .child(error),
                        DSH_TYPE_SMALL,
                    ),
                )
                .child(
                    Button::outline("skills-load-more-retry", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Refresh)
                        .label(text.load_more)
                        .on_click(cx.listener(Self::on_load_more_click)),
                )
                .into_any_element()
        } else if self.controller.loading_more() {
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(6.0))
                .px(px(12.0))
                .py(px(8.0))
                .child(
                    Icon::new(IconKind::Spinner)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                )
                .child(
                    apply_type(
                        div()
                            .text_color(color(palette.label.tertiary))
                            .child(text.loading_more),
                        DSH_TYPE_MICRO,
                    ),
                )
                .into_any_element()
        } else if self.controller.has_more() {
            div()
                .flex_row_dir(cx)
                .items_center()
                .px(px(8.0))
                .py(px(6.0))
                .child(
                    Button::ghost("skills-load-more", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::ChevronDown)
                        .label(text.load_more)
                        .on_click(cx.listener(Self::on_load_more_click)),
                )
                .into_any_element()
        } else {
            div()
                .px(px(12.0))
                .py(px(8.0))
                .child(
                    apply_type(
                        div()
                            .text_color(color(palette.label.tertiary))
                            .child(text.loaded_all),
                        DSH_TYPE_MICRO,
                    ),
                )
                .into_any_element()
        };
        let count_label = format!("{}: {}", text.count_label, self.controller.total());

        div()
            .id("skills-list")
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .px(px(12.0))
                    .py(px(10.0))
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(color(palette.label.primary))
                                .child(count_label),
                            DSH_TYPE_CONTROL_STRONG,
                        ),
                    )
                    .when(refreshing || self.controller.is_mutating(), |this| {
                        this.child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                    })
                    .child(
                        IconButton::new(
                            "skills-refresh",
                            palette,
                            IconKind::Refresh,
                            text.refresh,
                        )
                        .size(ButtonSize::Sm)
                        .disabled(refreshing || self.controller.is_mutating())
                        .on_click(cx.listener(Self::on_refresh_click)),
                    ),
            )
            .child(
                div()
                    .h(px(DSH_HAIRLINE_WIDTH))
                    .w_full()
                    .bg(color(palette.border.l2)),
            )
            .children(rows)
            .child(
                div()
                    .h(px(DSH_HAIRLINE_WIDTH))
                    .w_full()
                    .bg(color(palette.border.l2)),
            )
            .child(footer)
            .into_any_element()
    }

    fn loading_block(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = skill_text(lang);
        let _ = cx;
        self.message_block(
            palette,
            IconKind::Spinner,
            palette.label.tertiary,
            text.loading,
            "",
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn skill_row(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
        index: usize,
        item: &Skill,
    ) -> AnyElement {
        let text = skill_text(lang);
        let id = item.id.clone();
        let toggle_id = item.id.clone();
        let edit_item = item.clone();
        let delete_id = item.id.clone();
        let toggling = self.controller.toggling_id() == Some(item.id.as_str());
        let deleting = self.controller.deleting_id() == Some(item.id.as_str());
        let pending_delete = self.controller.pending_delete() == Some(item.id.as_str());
        let busy = self.controller.is_mutating();
        let enable = !item.enabled;

        let toggle_button = if toggling {
            Button::ghost(format!("skills-toggle-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Spinner)
                .label(text.working)
                .disabled(true)
        } else if item.enabled {
            Button::outline(format!("skills-toggle-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Check)
                .label(text.disable)
                .disabled(busy)
                .accessibility_id("skills.toggle")
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_toggle_click(toggle_id.clone(), false, event, window, cx);
                }))
        } else {
            Button::outline(format!("skills-toggle-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Zap)
                .label(text.enable)
                .disabled(busy)
                .accessibility_id("skills.toggle")
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_toggle_click(toggle_id.clone(), true, event, window, cx);
                }))
        };

        let edit_button = IconButton::new(
            format!("skills-edit-{}", item.id),
            palette,
            IconKind::Pen,
            text.edit,
        )
        .size(ButtonSize::Sm)
        .disabled(busy)
        .on_click(cx.listener(move |this, _, window, cx| {
            this.on_edit_click(edit_item.clone(), window, cx);
        }));

        let delete_button = if pending_delete {
            Button::danger(format!("skills-delete-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Trash)
                .label(text.delete_confirm)
                .disabled(busy)
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_delete_click(delete_id.clone(), event, window, cx);
                }))
        } else {
            Button::ghost(format!("skills-delete-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(if deleting {
                    IconKind::Spinner
                } else {
                    IconKind::Trash
                })
                .label(if deleting {
                    text.deleting
                } else {
                    text.delete
                })
                .disabled(busy)
                .on_click(cx.listener(move |this, event, window, cx| {
                    this.on_delete_click(delete_id.clone(), event, window, cx);
                }))
        };

        let time = crate::chat::format_session_time(item.updated_at)
            .unwrap_or_else(|| "—".to_owned());
        let meta = format!(
            "{} {} · {} {} · {} {}",
            text.source_label,
            item.source,
            text.updated_label,
            time,
            text.bytes_label,
            item.instructions.len()
        );

        let mut tags: Vec<AnyElement> = Vec::new();
        for tag in &item.tags {
            tags.push(
                div()
                    .flex_none()
                    .px(px(6.0))
                    .py(px(1.0))
                    .rounded(px(DSH_RADIUS_MD))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l2))
                    .bg(color(palette.bg.base))
                    .child(
                        apply_type(
                            div()
                                .text_color(color(palette.label.secondary))
                                .child(tag.clone()),
                            DSH_TYPE_MICRO,
                        ),
                    )
                    .into_any_element(),
            );
        }
        let preview = preview_instructions(&item.instructions);
        let description = if item.description.is_empty() {
            text.no_description
        } else {
            item.description.as_str()
        };

        div()
            .id(("skills-row", index))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(12.0))
            .when(deleting, |this| this.bg(color(palette.interactive.hover)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w(px(120.0))
                                .truncate()
                                .text_color(color(palette.label.primary))
                                .child(item.name.clone()),
                            DSH_TYPE_CONTROL_STRONG,
                        ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded(px(DSH_RADIUS_MD))
                            .bg(color(if item.enabled {
                                palette.bg.layer_2
                            } else {
                                palette.bg.base
                            }))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(palette.border.l2))
                            .child(
                                apply_type(
                                    div()
                                        .text_color(color(if item.enabled {
                                            palette.label.primary
                                        } else {
                                            palette.label.tertiary
                                        }))
                                        .child(if item.enabled {
                                            text.enabled_pill
                                        } else {
                                            text.disabled_pill
                                        }),
                                    DSH_TYPE_MICRO,
                                ),
                            ),
                    )
                    .child(toggle_button)
                    .child(edit_button)
                    .child(delete_button),
            )
            .child(
                apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary))
                        .child(description.to_owned()),
                    DSH_TYPE_SMALL,
                ),
            )
            .when(!tags.is_empty(), |this| {
                this.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(px(4.0))
                        .w_full()
                        .min_w_0()
                        .children(tags),
                )
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(DSH_RADIUS_LG))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l2))
                    .bg(color(palette.bg.base))
                    .child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary))
                                .child(preview),
                            DSH_TYPE_MICRO,
                        ),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(meta),
                    DSH_TYPE_MICRO,
                ),
            )
            .into_any_element()
    }
}

enum SaveRequest {
    Create(CreateSkillRequest),
    Update(UpdateSkillRequest),
}

impl Render for SkillsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_inputs(window, cx);

        let palette = self.theme.palette;
        let lang = self.lang;
        let mutation_error = self
            .controller
            .mutation_error()
            .filter(|_| !self.controller.form_open());
        let header = self.render_header(palette, lang, cx);
        let toolbar = self.render_toolbar(window, palette, lang, cx);
        let editor = self
            .controller
            .form_open()
            .then(|| self.render_editor(palette, lang, cx));
        let feedback = mutation_error.map(|failure| {
            let (_, body) = failure_copy(skill_text(lang), failure);
            Self::inline_problem(palette, body, cx)
        });
        let body = self.render_body(palette, lang, cx);

        div()
            .id("skills-page")
            .accessibility_id("skills-page")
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
                    .max_w(px(SKILLS_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(16.0))
                    .px(px(24.0))
                    .pt(px(28.0))
                    .pb(px(40.0))
                    .child(header)
                    .child(toolbar)
                    .when_some(editor, |this, editor| this.child(editor))
                    .when_some(feedback, |this, feedback| this.child(feedback))
                    .child(body),
            )
    }
}

// ---------------------------------------------------------------------------------------------
// 测试（最小 fake，不触网、不创建 GPUI 窗口）
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;

    struct FakeSource {
        user: Result<AuthUser, ClientError>,
        lists: Mutex<VecDeque<Result<SkillPage, ClientError>>>,
        creates: Mutex<VecDeque<Result<Skill, ClientError>>>,
        updates: Mutex<VecDeque<Result<Skill, ClientError>>>,
        toggles: Mutex<VecDeque<Result<Skill, ClientError>>>,
        deletes: Mutex<VecDeque<Result<(), ClientError>>>,
        queries: Mutex<Vec<SkillQuery>>,
        creates_seen: Mutex<Vec<CreateSkillRequest>>,
        updates_seen: Mutex<Vec<(String, UpdateSkillRequest)>>,
        toggles_seen: Mutex<Vec<(String, bool)>>,
        deletes_seen: Mutex<Vec<String>>,
    }

    impl FakeSource {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                user: Ok(AuthUser {
                    id: "u1".to_owned(),
                    email: "u1@example.com".to_owned(),
                    username: String::new(),
                    name: "U1".to_owned(),
                    nickname: String::new(),
                    role: "member".to_owned(),
                    tenant_id: 1,
                    password_set: true,
                    must_change_password: false,
                }),
                lists: Mutex::new(VecDeque::new()),
                creates: Mutex::new(VecDeque::new()),
                updates: Mutex::new(VecDeque::new()),
                toggles: Mutex::new(VecDeque::new()),
                deletes: Mutex::new(VecDeque::new()),
                queries: Mutex::new(Vec::new()),
                creates_seen: Mutex::new(Vec::new()),
                updates_seen: Mutex::new(Vec::new()),
                toggles_seen: Mutex::new(Vec::new()),
                deletes_seen: Mutex::new(Vec::new()),
            })
        }

        fn controller() -> (SkillController, Arc<Self>) {
            let source = Self::new();
            let controller = SkillController::new(source.clone());
            (controller, source)
        }

        fn push_list(&self, result: Result<SkillPage, ClientError>) {
            self.lists.lock().unwrap().push_back(result);
        }
    }

    impl SkillDataSource for FakeSource {
        fn resolve_user(&self) -> SkillFuture<'_, Result<AuthUser, ClientError>> {
            let result = self.user.clone();
            Box::pin(async move { result })
        }

        fn list_skills(
            &self,
            query: SkillQuery,
        ) -> SkillFuture<'_, Result<SkillPage, ClientError>> {
            self.queries.lock().unwrap().push(query);
            let result = self
                .lists
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(SkillPage::default()));
            Box::pin(async move { result })
        }

        fn create_skill(
            &self,
            request: CreateSkillRequest,
        ) -> SkillFuture<'_, Result<Skill, ClientError>> {
            self.creates_seen.lock().unwrap().push(request);
            let result = self
                .creates
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted create".to_owned())));
            Box::pin(async move { result })
        }

        fn update_skill(
            &self,
            id: String,
            request: UpdateSkillRequest,
        ) -> SkillFuture<'_, Result<Skill, ClientError>> {
            self.updates_seen.lock().unwrap().push((id, request));
            let result = self
                .updates
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted update".to_owned())));
            Box::pin(async move { result })
        }

        fn set_skill_enabled(
            &self,
            id: String,
            enabled: bool,
        ) -> SkillFuture<'_, Result<Skill, ClientError>> {
            self.toggles_seen.lock().unwrap().push((id, enabled));
            let result = self
                .toggles
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted toggle".to_owned())));
            Box::pin(async move { result })
        }

        fn delete_skill(&self, id: String) -> SkillFuture<'_, Result<(), ClientError>> {
            self.deletes_seen.lock().unwrap().push(id);
            let result = self
                .deletes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(ClientError::Unsupported("no scripted delete".to_owned())));
            Box::pin(async move { result })
        }
    }

    fn skill(id: &str, name: &str, enabled: bool) -> Skill {
        Skill {
            id: id.to_owned(),
            name: name.to_owned(),
            description: "desc".to_owned(),
            instructions: "instructions".to_owned(),
            source: "manual".to_owned(),
            tags: vec!["tag".to_owned()],
            enabled,
            created_at: 10,
            updated_at: 20,
        }
    }

    fn page(items: Vec<Skill>, total: u64, offset: u32) -> SkillPage {
        SkillPage {
            items,
            total,
            limit: SKILLS_PAGE_LIMIT,
            offset,
        }
    }

    #[test]
    fn draft_validation_normalizes_and_rejects_invalid_input() {
        let draft = validate_skill_draft(
            "  Review  ",
            "  PR review  ",
            "  Check tests  ",
            "rust, review， rust\n,  ",
        )
        .expect("valid draft");
        assert_eq!(draft.name, "Review");
        assert_eq!(draft.description, "PR review");
        assert_eq!(draft.instructions, "  Check tests  ", "instructions kept verbatim");
        assert_eq!(draft.tags, vec!["rust".to_owned(), "review".to_owned()]);
        assert_eq!(parse_tags(" a, b，a "), vec!["a".to_owned(), "b".to_owned()]);

        assert_eq!(
            validate_skill_draft(" ", "d", "i", ""),
            Err(DraftProblem::NameRequired)
        );
        assert_eq!(
            validate_skill_draft(&"n".repeat(SKILL_NAME_MAX_CHARS + 1), "d", "i", ""),
            Err(DraftProblem::NameTooLong)
        );
        assert_eq!(
            validate_skill_draft("n", &"d".repeat(SKILL_DESCRIPTION_MAX_CHARS + 1), "i", ""),
            Err(DraftProblem::DescriptionTooLong)
        );
        assert_eq!(
            validate_skill_draft("n", "d", "   ", ""),
            Err(DraftProblem::InstructionsRequired)
        );
        assert_eq!(
            validate_skill_draft(
                "n",
                "d",
                &"i".repeat(SKILL_INSTRUCTIONS_MAX_BYTES + 1),
                ""
            ),
            Err(DraftProblem::InstructionsTooLong)
        );
        let too_many_tags = (0..SKILL_TAGS_MAX_COUNT + 1)
            .map(|index| format!("t{index}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            validate_skill_draft("n", "d", "i", &too_many_tags),
            Err(DraftProblem::TooManyTags)
        );
        assert_eq!(
            validate_skill_draft("n", "d", "i", &"t".repeat(SKILL_TAG_MAX_CHARS + 1)),
            Err(DraftProblem::TagTooLong)
        );
        assert_eq!(
            validate_skill_draft("n\0", "d", "i", ""),
            Err(DraftProblem::Nul)
        );

        // Exactly-at-limit values are accepted.
        let max = validate_skill_draft(
            &"n".repeat(SKILL_NAME_MAX_CHARS),
            &"d".repeat(SKILL_DESCRIPTION_MAX_CHARS),
            &"i".repeat(SKILL_INSTRUCTIONS_MAX_BYTES),
            &(0..SKILL_TAGS_MAX_COUNT)
                .map(|index| format!("t{index}"))
                .collect::<Vec<_>>()
                .join(","),
        )
        .expect("limits are inclusive");
        assert_eq!(max.name.chars().count(), SKILL_NAME_MAX_CHARS);
        assert_eq!(max.tags.len(), SKILL_TAGS_MAX_COUNT);

        let create = create_request_from_draft(&draft);
        assert_eq!(create.name, "Review");
        assert_eq!(create.description.as_deref(), Some("PR review"));
        assert_eq!(create.instructions, "  Check tests  ");
        assert_eq!(create.tags, draft.tags);
        let update = update_request_from_draft(&draft);
        assert_eq!(update.name.as_deref(), Some("Review"));
        assert_eq!(update.description.as_deref(), Some("PR review"));
        assert_eq!(update.instructions.as_deref(), Some("  Check tests  "));
        assert_eq!(update.tags, Some(draft.tags.clone()));
        assert!(update.has_content_fields());
        assert!(update.enabled.is_none(), "content updates never change enabled");
    }

    #[test]
    fn failure_classification_maps_real_client_errors() {
        let status = |status: u16| {
            SkillFailure::from_client_error(&ClientError::HttpStatus {
                status,
                code: None,
                message: None,
            })
        };
        assert_eq!(status(400), SkillFailure::InvalidInput);
        assert_eq!(status(409), SkillFailure::Conflict);
        assert_eq!(status(401), SkillFailure::Unauthenticated);
        assert_eq!(status(403), SkillFailure::Forbidden);
        assert_eq!(status(404), SkillFailure::NotFound);
        assert_eq!(status(500), SkillFailure::Storage);
        assert_eq!(status(503), SkillFailure::Storage);
        assert_eq!(status(418), SkillFailure::Other);
        assert_eq!(
            SkillFailure::from_client_error(&ClientError::Unauthenticated("x".to_owned())),
            SkillFailure::Unauthenticated
        );
        assert_eq!(
            SkillFailure::from_client_error(&ClientError::Unsupported("x".to_owned())),
            SkillFailure::Unsupported
        );
        assert_eq!(
            SkillFailure::from_client_error(&ClientError::Transport {
                kind: chiron_client::TransportErrorKind::Connect,
                message: "x".to_owned(),
            }),
            SkillFailure::Other
        );
        assert!(SkillFailure::Storage.is_transient());
        assert!(!SkillFailure::Conflict.is_transient());
        assert_eq!(
            failure_copy(skill_text(Lang::EnUs), SkillFailure::Conflict).0,
            "Conflict"
        );
        assert_eq!(
            failure_copy(skill_text(Lang::ZhCn), SkillFailure::NotFound).0,
            "技能不存在"
        );
        assert_eq!(
            failure_copy(skill_text(Lang::Ar), SkillFailure::Unauthenticated).0,
            "يلزم تسجيل الدخول"
        );
    }

    #[test]
    fn list_loads_searches_filters_paginates_and_keeps_real_errors() {
        let (mut controller, source) = FakeSource::controller();
        assert_eq!(controller.phase(), SkillLoad::Idle);
        assert_eq!(controller.total(), 0);
        assert!(!controller.has_more());

        // A failed first page is a real failure, never a fake empty list.
        source.push_list(Err(ClientError::HttpStatus {
            status: 500,
            code: Some("internal_error".to_owned()),
            message: None,
        }));
        let generation = controller.begin_refresh();
        let result = source
            .lists
            .lock()
            .unwrap()
            .pop_front()
            .unwrap()
            .map_err(|error| SkillFailure::from_client_error(&error));
        controller.apply_list(generation, 0, result);
        assert_eq!(controller.phase(), SkillLoad::Failed(SkillFailure::Storage));
        assert!(controller.items().is_empty());
        assert_eq!(source.queries.lock().unwrap()[0].offset, 0);

        // A stale response from an older generation is ignored.
        let old_generation = controller.begin_refresh();
        let new_generation = controller.begin_refresh();
        controller.apply_list(
            old_generation,
            0,
            Ok(page(vec![skill("s_old", "Old", false)], 1, 0)),
        );
        assert_eq!(controller.phase(), SkillLoad::Loading);
        assert!(controller.items().is_empty());

        // First page of two items, total three.
        controller.apply_list(
            new_generation,
            0,
            Ok(page(
                vec![skill("s_1", "One", true), skill("s_2", "Two", false)],
                3,
                0,
            )),
        );
        assert_eq!(controller.phase(), SkillLoad::Ready);
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.total(), 3);
        assert!(controller.has_more());

        // Load more asks for offset = loaded count, dedupes by id and updates the total.
        let (generation, offset) = controller.begin_load_more().expect("more available");
        assert_eq!(offset, 2);
        assert!(controller.loading_more());
        assert!(controller.begin_load_more().is_none(), "one load-more at a time");
        controller.apply_list(
            generation,
            offset,
            Ok(page(
                vec![skill("s_2", "Two", false), skill("s_3", "Three", false)],
                3,
                offset,
            )),
        );
        assert!(!controller.loading_more());
        assert_eq!(controller.items().len(), 3);
        assert_eq!(
            controller.items().iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["s_1", "s_2", "s_3"]
        );
        assert!(!controller.has_more());
        assert!(controller.begin_load_more().is_none());

        // A load-more failure keeps the loaded items and exposes the real error.
        controller.total = 5;
        let (generation, offset) = controller.begin_load_more().expect("more again");
        controller.apply_list(
            generation,
            offset,
            Err(SkillFailure::Storage),
        );
        assert_eq!(controller.items().len(), 3);
        assert_eq!(controller.load_more_error(), Some(SkillFailure::Storage));

        // Search and enabled filter are passed to the real query, trimmed and bounded.
        controller.set_search("  error paths  ");
        assert_eq!(controller.search(), "error paths");
        controller.set_filter(Some(true));
        let query = controller.query(3);
        assert_eq!(query.search.as_deref(), Some("error paths"));
        assert_eq!(query.enabled, Some(true));
        assert_eq!(query.limit, SKILLS_PAGE_LIMIT);
        assert_eq!(query.offset, 3);
        assert!(controller.has_active_filters());
        controller.clear_filters();
        assert!(!controller.has_active_filters());
        assert_eq!(controller.query(0).search, None);
        assert_eq!(controller.query(0).enabled, None);
        let long = "x".repeat(SKILL_SEARCH_MAX_CHARS + 50);
        controller.set_search(&long);
        assert_eq!(controller.search().chars().count(), SKILL_SEARCH_MAX_CHARS);

        // A refresh with a different filter records the exact query parameters.
        controller.set_filter(Some(false));
        controller.set_search(" keyword ");
        let query = controller.query(0);
        assert_eq!(query.search.as_deref(), Some("keyword"));
        assert_eq!(query.enabled, Some(false));
    }

    #[test]
    fn save_create_edit_and_errors_keep_draft_state() {
        let (mut controller, source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(vec![skill("s_1", "One", false)], 1, 0)),
        );

        // Create: form opens, save begins, success closes the form and prepends the real record.
        assert!(controller.open_create());
        assert!(controller.form_open());
        assert_eq!(controller.editing_id(), None);
        let epoch = controller.begin_save().expect("save starts");
        assert!(controller.saving());
        assert!(controller.begin_save().is_none(), "only one save at a time");
        assert!(!controller.open_create(), "cannot reopen while saving");
        assert_eq!(
            controller.apply_save(epoch, Ok(skill("s_new", "New", false))),
            Some(true)
        );
        assert!(!controller.saving());
        assert!(!controller.form_open());
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.items()[0].id, "s_new");
        assert_eq!(controller.total(), 2);

        // Edit: success replaces in place and keeps the total.
        let existing = controller.items()[1].clone();
        assert!(controller.open_edit(&existing));
        assert_eq!(controller.editing_id(), Some("s_1"));
        let epoch = controller.begin_save().expect("edit save starts");
        let mut renamed = existing.clone();
        renamed.name = "Renamed".to_owned();
        assert_eq!(controller.apply_save(epoch, Ok(renamed.clone())), Some(true));
        assert_eq!(controller.items()[1], renamed);
        assert_eq!(controller.total(), 2);
        assert!(!controller.form_open());

        // Failure: form stays open, draft problem is preserved, items are untouched.
        assert!(controller.open_edit(&renamed));
        controller.set_draft_problem(Some(DraftProblem::NameRequired));
        let before = controller.items().to_vec();
        let epoch = controller.begin_save().expect("save starts");
        assert_eq!(
            controller.apply_save(epoch, Err(SkillFailure::Conflict)),
            Some(false)
        );
        assert!(controller.form_open(), "failed save keeps the editor open");
        assert_eq!(controller.editing_id(), Some("s_1"));
        assert_eq!(controller.draft_problem(), Some(DraftProblem::NameRequired));
        assert_eq!(controller.mutation_error(), Some(SkillFailure::Conflict));
        assert_eq!(controller.items(), before.as_slice());
        assert!(!controller.saving());

        // Stale epochs are ignored and do not clear the current state.
        let epoch = controller.begin_save().expect("save starts again");
        assert_eq!(controller.apply_save(epoch + 1, Ok(skill("s_x", "X", false))), None);
        assert!(controller.saving(), "stale result must not end the current save");
        assert_eq!(
            controller.apply_save(epoch, Err(SkillFailure::Storage)),
            Some(false)
        );
        assert!(!controller.saving());

        // Closing the form clears draft / mutation errors but is ignored while saving.
        assert_eq!(
            source.creates_seen.lock().unwrap().len() + source.updates_seen.lock().unwrap().len(),
            0,
            "controller tests never call the data source implicitly"
        );
        controller.close_form();
        assert!(!controller.form_open());
        assert_eq!(controller.editing_id(), None);
        assert_eq!(controller.draft_problem(), None);
        assert_eq!(controller.mutation_error(), None);
    }

    #[test]
    fn toggle_delete_confirm_and_failures_preserve_real_state() {
        let (mut controller, _source) = FakeSource::controller();
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(
                vec![skill("s_1", "One", false), skill("s_2", "Two", true)],
                2,
                0,
            )),
        );

        // Toggle success applies the server record.
        let epoch = controller.begin_toggle("s_1").expect("toggle starts");
        assert_eq!(controller.toggling_id(), Some("s_1"));
        assert!(controller.begin_toggle("s_2").is_none());
        let mut enabled = skill("s_1", "One", true);
        enabled.updated_at = 30;
        assert_eq!(controller.apply_toggle(epoch, "s_1", Ok(enabled)), Some(true));
        assert!(controller.items()[0].enabled);
        assert_eq!(controller.toggling_id(), None);
        let before = controller.items().to_vec();

        // Toggle failure keeps the previous real state and reports the error.
        let epoch = controller.begin_toggle("s_1").expect("toggle starts");
        assert_eq!(
            controller.apply_toggle(epoch, "s_1", Err(SkillFailure::Storage)),
            Some(false)
        );
        assert_eq!(controller.items(), before.as_slice());
        assert_eq!(controller.mutation_error(), Some(SkillFailure::Storage));
        assert!(!controller.is_mutating());

        // A mismatched server record is not applied.
        let epoch = controller.begin_toggle("s_1").expect("toggle starts");
        assert_eq!(
            controller.apply_toggle(epoch, "s_1", Ok(skill("s_other", "Other", false))),
            Some(false)
        );
        assert_eq!(controller.items(), before.as_slice());
        assert_eq!(controller.mutation_error(), Some(SkillFailure::Other));

        // Delete requires two clicks on the same id; the first only arms confirmation.
        assert!(!controller.request_delete("s_2"));
        assert_eq!(controller.pending_delete(), Some("s_2"));
        assert!(!controller.request_delete("s_1"), "another id re-arms");
        assert_eq!(controller.pending_delete(), Some("s_1"));
        assert!(controller.request_delete("s_1"));
        let epoch = controller.begin_delete("s_1").expect("delete starts");
        assert_eq!(controller.deleting_id(), Some("s_1"));
        assert_eq!(controller.pending_delete(), None);
        assert_eq!(controller.apply_delete(epoch, "s_1", Ok(())), Some(true));
        assert_eq!(controller.items().len(), 1);
        assert_eq!(controller.total(), 1);
        assert!(controller.items().iter().all(|item| item.id != "s_1"));

        // A failed delete keeps the item and reports the real error.
        let epoch = controller.begin_delete("s_2").expect("delete starts");
        assert_eq!(
            controller.apply_delete(epoch, "s_2", Ok(())),
            Some(true)
        );
        assert!(controller.items().is_empty());
        assert_eq!(controller.total(), 0);

        // Rebuild state for the failure path.
        let generation = controller.begin_refresh();
        controller.apply_list(
            generation,
            0,
            Ok(page(vec![skill("s_3", "Three", false)], 1, 0)),
        );
        assert!(controller.request_delete("s_3"));
        let epoch = controller.begin_delete("s_3").expect("delete starts");
        let before = controller.items().to_vec();
        assert_eq!(
            controller.apply_delete(epoch, "s_3", Err(SkillFailure::Conflict)),
            Some(false)
        );
        assert_eq!(controller.items(), before.as_slice());
        assert_eq!(controller.mutation_error(), Some(SkillFailure::Conflict));
        assert!(!controller.is_mutating());

        // No second mutation while one is in flight; stale epochs are ignored.
        let epoch = controller.begin_toggle("s_3").expect("toggle starts");
        assert_eq!(controller.begin_delete("s_3"), None);
        assert!(!controller.request_delete("s_3"));
        assert_eq!(controller.apply_toggle(epoch + 1, "s_3", Ok(skill("s_3", "Three", true))), None);
        assert_eq!(controller.toggling_id(), Some("s_3"));
        assert_eq!(
            controller.apply_toggle(epoch, "s_3", Ok(skill("s_3", "Three", true))),
            Some(true)
        );
        assert!(!controller.is_mutating());
    }

    #[test]
    fn preview_is_bounded_and_meta_helpers_are_pure() {
        assert_eq!(preview_instructions("short"), "short");
        let long = "x".repeat(SKILL_PREVIEW_CHARS + 10);
        let preview = preview_instructions(&long);
        assert_eq!(preview.chars().count(), SKILL_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
        // Multi-byte characters are cut on character boundaries.
        let chinese = "技".repeat(SKILL_PREVIEW_CHARS + 5);
        let preview = preview_instructions(&chinese);
        assert_eq!(preview.chars().count(), SKILL_PREVIEW_CHARS + 1);
    }
}
