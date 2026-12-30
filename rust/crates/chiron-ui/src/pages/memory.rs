//! Memory 页面（DSH 内容列风格的自包含 GPUI 页面实体）。
//!
//! 本文件是 Memory 页面的完整第一切片，**不依赖** `AppShell` 的私有字段，桌面与 wasm 共用：
//!
//! - [`MemoryPage`]：公开 GPUI 实体（`Entity<MemoryPage>`），构造参数为
//!   `(client, DshTheme, Lang)`，提供 `set_theme` / `set_theme_name` / `set_lang`、
//!   `refresh` 与 `ensure_loaded`。
//! - [`MemoryController`]：无 GPUI 依赖的状态机：加载 / 分页（加载更多）/ 种类与作用域筛选 /
//!   关键词检索 / 创建 / 编辑 / 删除确认 / 清空确认 / 未认证与错误态，可在无窗口环境测试。
//! - [`MemoryDataSource`]：页面需要的最小数据源抽象；[`ClientMemoryDataSource`] 包装真实
//!   `ChironClient`，测试注入小型 fake，不访问网络。
//!
//! # 真实数据与边界
//!
//! 页面展示与修改的都是网关 `/v1/memories*` 返回的真实、按用户 + 租户隔离的手动记忆：
//!
//! - 列表 / 加载更多：真实 `list_memories`（`limit=20&offset=已加载条数`）；
//! - 筛选：`kind`（fact / preference / summary / note）与 `scope`（user / session）；
//! - 搜索：真实 `list_memories` 的 `q` 参数，是**关键词子串检索**（空白分词、全部命中内容或
//!   标签），不是语义 / 向量检索，也没有 embedding；
//! - 创建：`POST /v1/memories`，`source` 由服务端固定为 `manual`；
//! - 编辑：真实 `PATCH /v1/memories/{id}`，只改内容 / 种类 / 标签，作用域创建后不可变；
//! - 删除：真实 `DELETE /v1/memories/{id}`，需要二次点击确认；
//! - 清空：真实 `POST /v1/memories/purge`（`confirm: true`），删除当前用户的全部记忆，
//!   同样需要二次点击确认，并显示服务端返回的真实删除行数；
//! - 未认证 / 403 / 400 / 404 / 500 都显示真实错误与重试，不伪装成空列表或成功。
//!
//! **未实现**：LLM 自动抽取记忆、自动摘要生成、embedding / 向量检索、冲突检测与自动合并、
//! “AI 整理”、导出、跨用户共享、项目作用域、记忆保留策略。页面上没有这些按钮，也不会
//! 用假数据或假成功冒称支持。
//!
//! # 视觉
//!
//! 960px 内容列、`bg.base` 页面背景、0.5px 中性描边卡片（`layer_1` + `border.l2`）、
//! `DSH_RADIUS_XL` / `MD` 圆角、单色反白主按钮、业务蓝仅用于焦点环与链接。种类 / 作用域
//! 选择、筛选与行内操作是带 `Role::Button`、`tab_index`、`track_focus` 的元素，GPUI 为聚焦
//! 元素合成 Enter/Space 点击；按钮/输入框复用 [`crate::components`] 的 DSH 组件，并对
//! disabled / loading / hover 状态给出明确样式。颜色、字体、间距全部来自 [`DshPalette`] /
//! `crate::dsh_tokens`。API 名称、英文“keyword search”等术语保留原文，不做机器翻译。
//!
//! # Shell 接入
//!
//! ```ignore
//! // 构造（client 需已注入；theme/lang 取 AppShell 当前值）
//! let memory = cx.new(|cx| MemoryPage::new(client.clone(), dsh_theme, lang));
//! // 渲染：把 Entity<MemoryPage> 放进主区域（Memory 导航项）：
//! // .child(memory.clone())
//! // 主题 / 语言切换时同步：
//! memory.update(cx, |page, cx| { page.set_theme_name(theme); page.set_lang(lang); page.ensure_loaded(cx); cx.notify(); });
//! // 每次进入页面可调用 ensure_loaded（幂等）或 refresh（强制重新加载）。
//! ```
//!
//! 页面不发出 Shell 事件，也不直接切换导航；未登录时提示从账号页登录后重试。本文件未在真实
//! 窗口或浏览器中验证视觉效果。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    AuthUser, ChironClient, ClientError, MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT,
    MEMORY_MAX_TAGS, MEMORY_TAG_MAX_CHARS, MemoryCreateRequest, MemoryItem, MemoryKind,
    MemoryListResponse, MemoryPurgeRequest, MemoryQuery, MemoryScope, MemoryUpdateRequest,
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
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_BODY,
    DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO, DSH_TYPE_SMALL, DSH_TYPE_TITLE_M,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// Memory 内容列最大宽度（DSH 页面容器 960px）。
const MEMORY_CONTENT_WIDTH: f32 = 960.0;
/// 搜索串上限：client 尚未导出同名常量，暂与 gateway/store 的 100 对齐。
const MEMORY_SEARCH_LIMIT: usize = 100;

// ---------------------------------------------------------------------------------------------
// 数据源
// ---------------------------------------------------------------------------------------------

/// 页面数据源 future。
///
/// native 与 `ChironClient` 的 `async_trait` 一致要求 `Send`；wasm 上不要求 `Send`。
#[cfg(not(target_arch = "wasm32"))]
pub type MemoryFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 页面数据源 future（wasm 版本，不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type MemoryFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Memory 页面需要的最小数据源抽象。
///
/// 每个方法直接返回客户端原始结果，失败由调用方显式映射为错误态；实现不得把失败变成
/// “空列表 / 成功”。测试可注入本地 fake，无需网络或 GPUI。
pub trait MemoryDataSource: Send + Sync {
    /// 解析当前用户：已有令牌时校验 `/v1/auth/session`，否则尝试本地 owner bootstrap。
    fn resolve_user(&self) -> MemoryFuture<'_, Result<AuthUser, ClientError>>;

    /// 拉取一页记忆（`GET /v1/memories`）。
    fn list_memories(
        &self,
        query: MemoryQuery,
    ) -> MemoryFuture<'_, Result<MemoryListResponse, ClientError>>;

    /// 创建一条手动记忆（`POST /v1/memories`）。
    fn create_memory(
        &self,
        request: MemoryCreateRequest,
    ) -> MemoryFuture<'_, Result<MemoryItem, ClientError>>;

    /// 修改一条记忆（`PATCH /v1/memories/{id}`）。
    fn update_memory(
        &self,
        id: String,
        request: MemoryUpdateRequest,
    ) -> MemoryFuture<'_, Result<MemoryItem, ClientError>>;

    /// 删除一条记忆（`DELETE /v1/memories/{id}`）。
    fn delete_memory(&self, id: String) -> MemoryFuture<'_, Result<(), ClientError>>;

    /// 清理记忆（`POST /v1/memories/purge`，返回真实删除行数）。
    fn purge_memories(
        &self,
        request: MemoryPurgeRequest,
    ) -> MemoryFuture<'_, Result<u64, ClientError>>;
}

/// 包装真实 [`ChironClient`] 的 Memory 数据源。
pub struct ClientMemoryDataSource {
    client: Arc<dyn ChironClient>,
}

impl ClientMemoryDataSource {
    /// 用真实客户端创建数据源。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }

    /// 底层客户端。
    pub fn client(&self) -> &Arc<dyn ChironClient> {
        &self.client
    }
}

impl MemoryDataSource for ClientMemoryDataSource {
    fn resolve_user(&self) -> MemoryFuture<'_, Result<AuthUser, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move {
            // 与 Chat / Home 相同：有令牌先校验，没有令牌才尝试本地 owner bootstrap；
            // 绝不把 401 当成“未登录的空列表”。
            if client.is_authenticated() {
                client.current_session().await
            } else {
                client.bootstrap_local().await
            }
        })
    }

    fn list_memories(
        &self,
        query: MemoryQuery,
    ) -> MemoryFuture<'_, Result<MemoryListResponse, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.list_memories(&query).await })
    }

    fn create_memory(
        &self,
        request: MemoryCreateRequest,
    ) -> MemoryFuture<'_, Result<MemoryItem, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.create_memory(&request).await })
    }

    fn update_memory(
        &self,
        id: String,
        request: MemoryUpdateRequest,
    ) -> MemoryFuture<'_, Result<MemoryItem, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.update_memory(&id, &request).await })
    }

    fn delete_memory(&self, id: String) -> MemoryFuture<'_, Result<(), ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.delete_memory(&id).await })
    }

    fn purge_memories(
        &self,
        request: MemoryPurgeRequest,
    ) -> MemoryFuture<'_, Result<u64, ClientError>> {
        let client = self.client.clone();
        Box::pin(async move { client.purge_memories(&request).await })
    }
}

// ---------------------------------------------------------------------------------------------
// 失败与草稿校验（无 GPUI 依赖）
// ---------------------------------------------------------------------------------------------

/// 页面错误分类；渲染时映射为三语文案，不直接展示底层错误文本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryFailure {
    /// 未登录或会话已过期（401 / client 本地未认证）。
    Unauthenticated,
    /// 当前角色没有 `chat:read` / `chat:write`（403）。
    Forbidden,
    /// 输入被网关拒绝（400 / 413 / 422）。
    InvalidInput,
    /// 记忆不存在或属于其他用户 / 租户（404）。
    NotFound,
    /// 当前客户端 / 网关不支持该接口。
    Unsupported,
    /// 存储不可用（5xx）。
    Storage,
    /// 传输失败、响应格式错误等其余情况。
    Other,
}

impl MemoryFailure {
    /// 把真实 client 错误映射为页面错误分类。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, .. } => match *status {
                400 | 413 | 422 => Self::InvalidInput,
                401 => Self::Unauthenticated,
                403 => Self::Forbidden,
                404 => Self::NotFound,
                500..=599 => Self::Storage,
                _ => Self::Other,
            },
            ClientError::Unsupported(_) => Self::Unsupported,
            _ => Self::Other,
        }
    }
}

/// 本地草稿校验问题；在发请求前拦截明显非法输入（网关仍会再校验一次）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftProblem {
    /// 内容为空或仅空白。
    ContentRequired,
    /// 内容超过 4000 字符。
    ContentTooLong,
    /// 去重后的标签超过 16 个。
    TooManyTags,
    /// 单个标签超过 48 字符。
    TagTooLong,
    /// 标签包含控制字符（网关/store 会拒绝）。
    TagInvalid,
    /// 会话级记忆缺少会话 id。
    SessionRequired,
}

/// 把标签输入串按逗号（`,` / `，`）或换行拆分：trim、去掉前导 `#`、丢弃空项、按 ASCII
/// 大小写去重，保留首次出现的写法。控制字符等服务端会拒绝的规则由 `validate_tags` 检查。
pub fn parse_tags(raw: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for part in raw.split([',', '，', '\n', '\r']) {
        let tag = part.trim().trim_start_matches('#').trim();
        if tag.is_empty() {
            continue;
        }
        if !tags
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(tag))
        {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// 校验并规范化内容（trim 后 1..=4000 字符）。
pub fn validate_content(raw: &str) -> Result<String, DraftProblem> {
    let content = raw.trim();
    if content.is_empty() {
        return Err(DraftProblem::ContentRequired);
    }
    if content.chars().count() > MEMORY_CONTENT_MAX_CHARS {
        return Err(DraftProblem::ContentTooLong);
    }
    Ok(content.to_owned())
}

/// 校验标签数量、长度与控制字符（与网关/store 的拒绝规则对齐）。
fn validate_tags(tags: Vec<String>) -> Result<Vec<String>, DraftProblem> {
    if tags.len() > MEMORY_MAX_TAGS {
        return Err(DraftProblem::TooManyTags);
    }
    if tags
        .iter()
        .any(|tag| tag.chars().count() > MEMORY_TAG_MAX_CHARS)
    {
        return Err(DraftProblem::TagTooLong);
    }
    if tags.iter().any(|tag| tag.chars().any(char::is_control)) {
        return Err(DraftProblem::TagInvalid);
    }
    Ok(tags)
}

/// 用编辑器内容构造创建请求；作用域 `user` 时忽略会话输入，`session` 时必须给出非空会话 id。
///
/// 只做输入校验与 DTO 组装；会话归属由网关按当前用户 + 租户校验。
pub fn build_create_request(
    content: &str,
    kind: MemoryKind,
    scope: MemoryScope,
    session_raw: &str,
    tags_raw: &str,
) -> Result<MemoryCreateRequest, DraftProblem> {
    let content = validate_content(content)?;
    let tags = validate_tags(parse_tags(tags_raw))?;
    let session_id = session_raw.trim();
    match scope {
        MemoryScope::User => Ok(MemoryCreateRequest::new(content, kind, scope).with_tags(tags)),
        MemoryScope::Session => {
            if session_id.is_empty() {
                return Err(DraftProblem::SessionRequired);
            }
            Ok(MemoryCreateRequest::new(content, kind, scope)
                .with_session_id(session_id)
                .with_tags(tags))
        }
    }
}

/// 用编辑器内容构造更新请求；始终发送内容、种类与标签三项（标签为空表示清空）。
pub fn build_update_request(
    content: &str,
    kind: MemoryKind,
    tags_raw: &str,
) -> Result<MemoryUpdateRequest, DraftProblem> {
    let content = validate_content(content)?;
    let tags = validate_tags(parse_tags(tags_raw))?;
    Ok(MemoryUpdateRequest::new()
        .with_content(content)
        .with_kind(kind)
        .with_tags(tags))
}

// ---------------------------------------------------------------------------------------------
// 页内三语小表
// ---------------------------------------------------------------------------------------------

const MEMORY_TEXT_ZH: MemoryText = MemoryText {
    title: "记忆",
    subtitle: "这里只保存你手动创建的记忆。关键词检索匹配内容与标签，不是语义检索；没有自动记忆、向量检索或 AI 整理。",
    new_memory: "新建记忆",
    refresh: "刷新",
    search_placeholder: "搜索关键词（内容或标签）",
    search_button: "搜索",
    clear_search: "清除",
    search_hint: "关键词检索：多个词同时匹配内容或标签；区分英文大小写之外的字符。",
    filter_kind: "类型",
    filter_scope: "作用域",
    all: "全部",
    kind_fact: "事实",
    kind_preference: "偏好",
    kind_summary: "摘要",
    kind_note: "笔记",
    scope_user: "用户级",
    scope_session: "会话级",
    editor_new: "新建记忆",
    editor_edit: "编辑记忆",
    content_label: "内容",
    content_placeholder: "写一条真实、可复用的内容…",
    kind_label: "类型",
    scope_label: "作用域",
    scope_locked: "作用域创建后不可修改。",
    session_label: "会话 ID",
    session_placeholder: "粘贴一个属于你的会话 ID",
    session_hint: "会话级记忆必须关联一个存在且属于当前用户的会话。",
    tags_label: "标签",
    tags_placeholder: "用逗号分隔，例如：偏好, 搜索",
    save: "保存",
    saving: "保存中…",
    cancel: "取消",
    edit: "编辑",
    delete: "删除",
    delete_confirm: "确认删除",
    deleting: "删除中…",
    load_more: "加载更多",
    loading_more: "加载中…",
    loaded_all: "已加载全部",
    count_unit: "条记忆",
    source_manual: "手动记录",
    updated_label: "更新于",
    never: "—",
    empty_title: "还没有记忆",
    empty_body: "点击“新建记忆”手动记录一条事实、偏好或笔记；它会立刻保存到服务端。",
    no_match_title: "没有匹配的记忆",
    no_match_body: "换一个关键词或清除筛选条件再试。",
    clear_filters: "清除筛选",
    purge_all: "清空全部记忆",
    purge_confirm: "确认清空全部",
    purge_hint: "清空会删除你全部的手动记忆（不受当前筛选影响），且不可恢复。",
    auth_title: "需要登录",
    auth_body: "当前会话未登录或已过期。请先在账号页登录，然后重试。",
    forbidden_title: "没有权限",
    forbidden_body: "当前角色没有读取或修改记忆的权限。",
    invalid_title: "输入无效",
    invalid_body: "请求被网关拒绝；请检查内容长度、标签数量与筛选参数。",
    not_found_title: "记忆不存在",
    not_found_body: "该记忆可能已被删除，或不属于当前用户。",
    unsupported_title: "当前客户端不支持",
    unsupported_body: "这个客户端实现没有提供 Memory 接口。",
    storage_title: "服务端存储错误",
    storage_body: "服务端无法读取或写入记忆，请稍后重试。",
    other_title: "加载失败",
    other_body: "无法连接网关或响应格式不正确，请重试。",
    problem_content_required: "内容不能为空。",
    problem_content_too_long: "内容不能超过 4000 个字符。",
    problem_too_many_tags: "标签最多 16 个。",
    problem_tag_too_long: "单个标签不能超过 48 个字符。",
    problem_tag_invalid: "标签不能包含控制字符。",
    problem_session_required: "会话级记忆需要一个有效且属于你的会话 ID。",
};

const MEMORY_TEXT_EN: MemoryText = MemoryText {
    title: "Memory",
    subtitle: "Only memories you manually created are stored here. Keyword search matches content and tags, not semantic similarity; there is no automatic memory, vector search, or AI organizing.",
    new_memory: "New memory",
    refresh: "Refresh",
    search_placeholder: "Search keywords in content or tags",
    search_button: "Search",
    clear_search: "Clear",
    search_hint: "Keyword search: every term must appear in content or tags. This is not semantic search.",
    filter_kind: "Kind",
    filter_scope: "Scope",
    all: "All",
    kind_fact: "Fact",
    kind_preference: "Preference",
    kind_summary: "Summary",
    kind_note: "Note",
    scope_user: "User",
    scope_session: "Session",
    editor_new: "New memory",
    editor_edit: "Edit memory",
    content_label: "Content",
    content_placeholder: "Write something real and reusable…",
    kind_label: "Kind",
    scope_label: "Scope",
    scope_locked: "Scope cannot be changed after creation.",
    session_label: "Session ID",
    session_placeholder: "Paste a session ID owned by you",
    session_hint: "Session-scoped memories must reference an existing session owned by the current user.",
    tags_label: "Tags",
    tags_placeholder: "Comma separated, e.g. preference, search",
    save: "Save",
    saving: "Saving…",
    cancel: "Cancel",
    edit: "Edit",
    delete: "Delete",
    delete_confirm: "Confirm delete",
    deleting: "Deleting…",
    load_more: "Load more",
    loading_more: "Loading…",
    loaded_all: "All entries loaded",
    count_unit: "memories",
    source_manual: "Manual",
    updated_label: "updated",
    never: "—",
    empty_title: "No memories yet",
    empty_body: "Choose “New memory” to manually record a fact, preference, or note; it is saved to the server immediately.",
    no_match_title: "No matching memories",
    no_match_body: "Try another keyword or clear the filters.",
    clear_filters: "Clear filters",
    purge_all: "Clear all memories",
    purge_confirm: "Confirm clear all",
    purge_hint: "Clearing deletes all of your manual memories (ignoring current filters) and cannot be undone.",
    auth_title: "Sign-in required",
    auth_body: "This session is not signed in or has expired. Sign in from the account page, then retry.",
    forbidden_title: "Not permitted",
    forbidden_body: "The current role cannot read or change memories.",
    invalid_title: "Invalid input",
    invalid_body: "The gateway rejected the request; check content length, tag limits, and filters.",
    not_found_title: "Memory not found",
    not_found_body: "It may have been deleted or belongs to another user.",
    unsupported_title: "Not supported by this client",
    unsupported_body: "This client implementation does not provide the Memory API.",
    storage_title: "Server storage error",
    storage_body: "The server could not read or write memories; try again later.",
    other_title: "Load failed",
    other_body: "Could not reach the gateway or the response was invalid; retry.",
    problem_content_required: "Content must not be empty.",
    problem_content_too_long: "Content must not exceed 4000 characters.",
    problem_too_many_tags: "At most 16 tags are allowed.",
    problem_tag_too_long: "A tag must not exceed 48 characters.",
    problem_tag_invalid: "Tags must not contain control characters.",
    problem_session_required: "A session-scoped memory needs a valid session ID owned by you.",
};

const MEMORY_TEXT_AR: MemoryText = MemoryText {
    title: "الذاكرة",
    subtitle: "تُحفظ هنا فقط الذكريات التي تنشئها يدويًا. البحث بالكلمات المفتاحية يطابق المحتوى والوسوم وليس التشابه الدلالي؛ لا توجد ذاكرة تلقائية أو بحث متجهي أو تنظيم بالذكاء الاصطناعي.",
    new_memory: "ذاكرة جديدة",
    refresh: "تحديث",
    search_placeholder: "ابحث بكلمات في المحتوى أو الوسوم",
    search_button: "بحث",
    clear_search: "مسح",
    search_hint: "بحث بالكلمات: يجب أن يظهر كل مصطلح في المحتوى أو الوسوم. ليس بحثًا دلاليًا.",
    filter_kind: "النوع",
    filter_scope: "النطاق",
    all: "الكل",
    kind_fact: "حقيقة",
    kind_preference: "تفضيل",
    kind_summary: "ملخص",
    kind_note: "ملاحظة",
    scope_user: "المستخدم",
    scope_session: "الجلسة",
    editor_new: "ذاكرة جديدة",
    editor_edit: "تحرير الذاكرة",
    content_label: "المحتوى",
    content_placeholder: "اكتب محتوى حقيقيًا وقابلًا لإعادة الاستخدام…",
    kind_label: "النوع",
    scope_label: "النطاق",
    scope_locked: "لا يمكن تغيير النطاق بعد الإنشاء.",
    session_label: "معرّف الجلسة",
    session_placeholder: "الصق معرّف جلسة تملكها",
    session_hint: "يجب أن ترتبط ذاكرة الجلسة بجلسة موجودة يملكها المستخدم الحالي.",
    tags_label: "الوسوم",
    tags_placeholder: "مفصولة بفواصل، مثل: تفضيل، بحث",
    save: "حفظ",
    saving: "جارٍ الحفظ…",
    cancel: "إلغاء",
    edit: "تحرير",
    delete: "حذف",
    delete_confirm: "تأكيد الحذف",
    deleting: "جارٍ الحذف…",
    load_more: "تحميل المزيد",
    loading_more: "جارٍ التحميل…",
    loaded_all: "تم تحميل الكل",
    count_unit: "ذكريات",
    source_manual: "يدوي",
    updated_label: "آخر تحديث",
    never: "—",
    empty_title: "لا توجد ذكريات بعد",
    empty_body: "اختر «ذاكرة جديدة» لتسجيل حقيقة أو تفضيل أو ملاحظة يدويًا؛ ستُحفظ على الخادم فورًا.",
    no_match_title: "لا توجد ذكريات مطابقة",
    no_match_body: "جرّب كلمة أخرى أو امسح عوامل التصفية.",
    clear_filters: "مسح عوامل التصفية",
    purge_all: "مسح كل الذكريات",
    purge_confirm: "تأكيد مسح الكل",
    purge_hint: "المسح يحذف كل ذكرياتك اليدوية (متجاهلًا عوامل التصفية الحالية) ولا يمكن التراجع عنه.",
    auth_title: "يلزم تسجيل الدخول",
    auth_body: "هذه الجلسة غير مسجلة الدخول أو انتهت صلاحيتها. سجّل الدخول من صفحة الحساب ثم أعد المحاولة.",
    forbidden_title: "غير مسموح",
    forbidden_body: "الدور الحالي لا يستطيع قراءة الذكريات أو تعديلها.",
    invalid_title: "إدخال غير صالح",
    invalid_body: "رفضت البوابة الطلب؛ تحقق من طول المحتوى وحدود الوسوم وعوامل التصفية.",
    not_found_title: "الذاكرة غير موجودة",
    not_found_body: "ربما حُذفت أو تخص مستخدمًا آخر.",
    unsupported_title: "غير مدعوم في هذا العميل",
    unsupported_body: "هذا العميل لا يوفر واجهة الذاكرة.",
    storage_title: "خطأ في تخزين الخادم",
    storage_body: "تعذر على الخادم قراءة الذكريات أو كتابتها؛ أعد المحاولة لاحقًا.",
    other_title: "فشل التحميل",
    other_body: "تعذر الوصول إلى البوابة أو كانت الاستجابة غير صالحة؛ أعد المحاولة.",
    problem_content_required: "لا يجوز أن يكون المحتوى فارغًا.",
    problem_content_too_long: "لا يجوز أن يتجاوز المحتوى 4000 حرف.",
    problem_too_many_tags: "الحد الأقصى 16 وسمًا.",
    problem_tag_too_long: "لا يجوز أن يتجاوز الوسم 48 حرفًا.",
    problem_tag_invalid: "لا يجوز أن تحتوي الوسوم على أحرف تحكم.",
    problem_session_required: "ذاكرة الجلسة تحتاج إلى معرّف جلسة صالح تملكه.",
};

/// 页内三语小表（不修改全局 `i18n.rs`）。
struct MemoryText {
    title: &'static str,
    subtitle: &'static str,
    new_memory: &'static str,
    refresh: &'static str,
    search_placeholder: &'static str,
    search_button: &'static str,
    clear_search: &'static str,
    search_hint: &'static str,
    filter_kind: &'static str,
    filter_scope: &'static str,
    all: &'static str,
    kind_fact: &'static str,
    kind_preference: &'static str,
    kind_summary: &'static str,
    kind_note: &'static str,
    scope_user: &'static str,
    scope_session: &'static str,
    editor_new: &'static str,
    editor_edit: &'static str,
    content_label: &'static str,
    content_placeholder: &'static str,
    kind_label: &'static str,
    scope_label: &'static str,
    scope_locked: &'static str,
    session_label: &'static str,
    session_placeholder: &'static str,
    session_hint: &'static str,
    tags_label: &'static str,
    tags_placeholder: &'static str,
    save: &'static str,
    saving: &'static str,
    cancel: &'static str,
    edit: &'static str,
    delete: &'static str,
    delete_confirm: &'static str,
    deleting: &'static str,
    load_more: &'static str,
    loading_more: &'static str,
    loaded_all: &'static str,
    count_unit: &'static str,
    source_manual: &'static str,
    updated_label: &'static str,
    never: &'static str,
    empty_title: &'static str,
    empty_body: &'static str,
    no_match_title: &'static str,
    no_match_body: &'static str,
    clear_filters: &'static str,
    purge_all: &'static str,
    purge_confirm: &'static str,
    purge_hint: &'static str,
    auth_title: &'static str,
    auth_body: &'static str,
    forbidden_title: &'static str,
    forbidden_body: &'static str,
    invalid_title: &'static str,
    invalid_body: &'static str,
    not_found_title: &'static str,
    not_found_body: &'static str,
    unsupported_title: &'static str,
    unsupported_body: &'static str,
    storage_title: &'static str,
    storage_body: &'static str,
    other_title: &'static str,
    other_body: &'static str,
    problem_content_required: &'static str,
    problem_content_too_long: &'static str,
    problem_too_many_tags: &'static str,
    problem_tag_too_long: &'static str,
    problem_tag_invalid: &'static str,
    problem_session_required: &'static str,
}

fn memory_text(lang: Lang) -> &'static MemoryText {
    match lang {
        Lang::ZhCn => &MEMORY_TEXT_ZH,
        Lang::EnUs => &MEMORY_TEXT_EN,
        Lang::Ar => &MEMORY_TEXT_AR,
    }
}

fn kind_text(lang: Lang, kind: MemoryKind) -> &'static str {
    let text = memory_text(lang);
    match kind {
        MemoryKind::Fact => text.kind_fact,
        MemoryKind::Preference => text.kind_preference,
        MemoryKind::Summary => text.kind_summary,
        MemoryKind::Note => text.kind_note,
    }
}

fn scope_text(lang: Lang, scope: MemoryScope) -> &'static str {
    let text = memory_text(lang);
    match scope {
        MemoryScope::User => text.scope_user,
        MemoryScope::Session => text.scope_session,
    }
}

fn problem_text(lang: Lang, problem: DraftProblem) -> &'static str {
    let text = memory_text(lang);
    match problem {
        DraftProblem::ContentRequired => text.problem_content_required,
        DraftProblem::ContentTooLong => text.problem_content_too_long,
        DraftProblem::TooManyTags => text.problem_too_many_tags,
        DraftProblem::TagTooLong => text.problem_tag_too_long,
        DraftProblem::TagInvalid => text.problem_tag_invalid,
        DraftProblem::SessionRequired => text.problem_session_required,
    }
}

fn failure_icon(failure: MemoryFailure) -> IconKind {
    match failure {
        MemoryFailure::Unauthenticated => IconKind::User,
        MemoryFailure::Forbidden => IconKind::CircleAlert,
        MemoryFailure::InvalidInput => IconKind::CircleAlert,
        MemoryFailure::NotFound => IconKind::Search,
        MemoryFailure::Unsupported => IconKind::Info,
        MemoryFailure::Storage => IconKind::CircleAlert,
        MemoryFailure::Other => IconKind::CircleAlert,
    }
}

fn failure_copy(text: &MemoryText, failure: MemoryFailure) -> (&'static str, &'static str) {
    match failure {
        MemoryFailure::Unauthenticated => (text.auth_title, text.auth_body),
        MemoryFailure::Forbidden => (text.forbidden_title, text.forbidden_body),
        MemoryFailure::InvalidInput => (text.invalid_title, text.invalid_body),
        MemoryFailure::NotFound => (text.not_found_title, text.not_found_body),
        MemoryFailure::Unsupported => (text.unsupported_title, text.unsupported_body),
        MemoryFailure::Storage => (text.storage_title, text.storage_body),
        MemoryFailure::Other => (text.other_title, text.other_body),
    }
}

fn failure_icon_color(failure: MemoryFailure, palette: DshPalette) -> &'static str {
    match failure {
        MemoryFailure::Unauthenticated => palette.label.secondary,
        _ => palette.accessible.error,
    }
}

// ---------------------------------------------------------------------------------------------
// 控制器
// ---------------------------------------------------------------------------------------------

/// 列表加载阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MemoryLoad {
    /// 尚未加载。
    #[default]
    Idle,
    /// 正在加载第一页（若已有条目，渲染会保留旧条目并显示刷新提示）。
    Loading,
    /// 第一页已就绪（空 / 非空都算成功）。
    Ready,
    /// 第一页加载失败；失败原因用于渲染真实错误。
    Failed(MemoryFailure),
}

/// 页面控制器：无 GPUI 依赖，可在无窗口环境测试。
///
/// 所有列表结果必须带 [`MemoryController::begin_refresh`] / `begin_load_more` 返回的
/// generation；过期响应会被忽略。写操作使用 [`MemoryController::begin_save`] 等返回的
/// epoch，过期结果同样被忽略，避免旧响应覆盖新状态。
pub struct MemoryController {
    source: Arc<dyn MemoryDataSource>,
    phase: MemoryLoad,
    items: Vec<MemoryItem>,
    total: u64,
    loading_more: bool,
    load_more_error: Option<MemoryFailure>,
    generation: u64,
    kind_filter: Option<MemoryKind>,
    scope_filter: Option<MemoryScope>,
    search: String,
    form_open: bool,
    editing_id: Option<String>,
    draft_kind: MemoryKind,
    draft_scope: MemoryScope,
    draft_problem: Option<DraftProblem>,
    saving: bool,
    deleting_id: Option<String>,
    pending_delete: Option<String>,
    purging: bool,
    purge_armed: bool,
    mutation_epoch: u64,
    mutation_error: Option<MemoryFailure>,
}

impl MemoryController {
    /// 用数据源创建控制器；初始为 [`MemoryLoad::Idle`]。
    pub fn new(source: Arc<dyn MemoryDataSource>) -> Self {
        Self {
            source,
            phase: MemoryLoad::Idle,
            items: Vec::new(),
            total: 0,
            loading_more: false,
            load_more_error: None,
            generation: 0,
            kind_filter: None,
            scope_filter: None,
            search: String::new(),
            form_open: false,
            editing_id: None,
            draft_kind: MemoryKind::Note,
            draft_scope: MemoryScope::User,
            draft_problem: None,
            saving: false,
            deleting_id: None,
            pending_delete: None,
            purging: false,
            purge_armed: false,
            mutation_epoch: 0,
            mutation_error: None,
        }
    }

    /// 底层数据源。
    pub fn source(&self) -> &Arc<dyn MemoryDataSource> {
        &self.source
    }

    /// 第一页加载状态。
    pub fn phase(&self) -> MemoryLoad {
        self.phase
    }

    /// 当前已加载的条目（按网关顺序）。
    pub fn items(&self) -> &[MemoryItem] {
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
    pub fn load_more_error(&self) -> Option<MemoryFailure> {
        self.load_more_error
    }

    /// 当前种类筛选。
    pub fn kind_filter(&self) -> Option<MemoryKind> {
        self.kind_filter
    }

    /// 当前作用域筛选。
    pub fn scope_filter(&self) -> Option<MemoryScope> {
        self.scope_filter
    }

    /// 当前生效的关键词检索串（已 trim，最多 100 字符）。
    pub fn search(&self) -> &str {
        &self.search
    }

    /// 当前是否有任何生效的筛选 / 搜索条件。
    pub fn has_active_filters(&self) -> bool {
        self.kind_filter.is_some() || self.scope_filter.is_some() || !self.search.is_empty()
    }

    /// 编辑器是否打开。
    pub fn form_open(&self) -> bool {
        self.form_open
    }

    /// 正在编辑的条目 id；新建时为 `None`。
    pub fn editing_id(&self) -> Option<&str> {
        self.editing_id.as_deref()
    }

    /// 编辑器当前选中的种类。
    pub fn draft_kind(&self) -> MemoryKind {
        self.draft_kind
    }

    /// 编辑器当前选中的作用域。
    pub fn draft_scope(&self) -> MemoryScope {
        self.draft_scope
    }

    /// 编辑器本地校验问题。
    pub fn draft_problem(&self) -> Option<DraftProblem> {
        self.draft_problem
    }

    /// 是否正在保存。
    pub fn saving(&self) -> bool {
        self.saving
    }

    /// 正在删除的条目 id。
    pub fn deleting_id(&self) -> Option<&str> {
        self.deleting_id.as_deref()
    }

    /// 等待第二次点击确认删除的条目 id。
    pub fn pending_delete(&self) -> Option<&str> {
        self.pending_delete.as_deref()
    }

    /// 是否正在清空。
    pub fn purging(&self) -> bool {
        self.purging
    }

    /// 是否已进入“再次点击确认清空”状态。
    pub fn purge_armed(&self) -> bool {
        self.purge_armed
    }

    /// 最近一次写操作失败的原因（在编辑器或列表上方显示）。
    pub fn mutation_error(&self) -> Option<MemoryFailure> {
        self.mutation_error
    }

    /// 是否有写操作正在进行。
    pub fn is_mutating(&self) -> bool {
        self.saving || self.deleting_id.is_some() || self.purging
    }

    /// 设置种类筛选（下一次 [`Self::begin_refresh`] 生效）。
    pub fn set_kind_filter(&mut self, kind: Option<MemoryKind>) {
        self.kind_filter = kind;
    }

    /// 设置作用域筛选。
    pub fn set_scope_filter(&mut self, scope: Option<MemoryScope>) {
        self.scope_filter = scope;
    }

    /// 设置关键词检索串（trim；空串表示不过滤；超长按字符截断到 100）。
    pub fn set_search(&mut self, raw: &str) {
        self.search = raw
            .trim()
            .chars()
            .take(MEMORY_SEARCH_LIMIT)
            .collect::<String>();
    }

    /// 清除全部筛选与搜索。
    pub fn clear_filters(&mut self) {
        self.kind_filter = None;
        self.scope_filter = None;
        self.search.clear();
    }

    /// 构造当前筛选 / 搜索下的一页查询。
    pub fn query(&self, offset: u32) -> MemoryQuery {
        MemoryQuery {
            kind: self.kind_filter,
            scope: self.scope_filter,
            session_id: None,
            search: (!self.search.is_empty()).then(|| self.search.clone()),
            limit: MEMORY_DEFAULT_PAGE_LIMIT,
            offset,
        }
    }

    /// 开始加载第一页：递增 generation、进入 `Loading`、取消失效的加载更多 / 删除确认。
    pub fn begin_refresh(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.phase = MemoryLoad::Loading;
        self.loading_more = false;
        self.load_more_error = None;
        self.pending_delete = None;
        self.mutation_error = None;
        self.generation
    }

    /// 开始加载下一页；仅在 `Ready` 且还有更多条目时返回 `(generation, offset)`。
    pub fn begin_load_more(&mut self) -> Option<(u64, u32)> {
        if self.phase != MemoryLoad::Ready || self.loading_more || !self.has_more() {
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
        result: Result<MemoryListResponse, MemoryFailure>,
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
                    self.phase = MemoryLoad::Ready;
                }
                Err(failure) => {
                    self.items.clear();
                    self.total = 0;
                    self.phase = MemoryLoad::Failed(failure);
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

    /// 打开“新建”编辑器并重置草稿默认值。
    pub fn open_create(&mut self) -> bool {
        if self.is_mutating() {
            return false;
        }
        self.form_open = true;
        self.editing_id = None;
        self.draft_kind = MemoryKind::Note;
        self.draft_scope = MemoryScope::User;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        true
    }

    /// 打开一条现有记忆的编辑器；种类 / 作用域取该条目（作用域编辑时锁定）。
    pub fn open_edit(&mut self, item: &MemoryItem) -> bool {
        if self.is_mutating() {
            return false;
        }
        self.form_open = true;
        self.editing_id = Some(item.id.clone());
        self.draft_kind = item.kind;
        self.draft_scope = item.scope;
        self.draft_problem = None;
        self.mutation_error = None;
        self.pending_delete = None;
        true
    }

    /// 关闭编辑器（写操作进行中时忽略）。
    pub fn close_form(&mut self) {
        if self.saving {
            return;
        }
        self.form_open = false;
        self.editing_id = None;
        self.draft_problem = None;
        self.mutation_error = None;
    }

    /// 编辑器中选择种类。
    pub fn set_draft_kind(&mut self, kind: MemoryKind) {
        self.draft_kind = kind;
    }

    /// 编辑器中选择作用域；编辑现有条目时忽略（作用域不可变）。
    pub fn set_draft_scope(&mut self, scope: MemoryScope) {
        if self.editing_id.is_none() {
            self.draft_scope = scope;
        }
    }

    /// 设置 / 清除编辑器本地校验问题。
    pub fn set_draft_problem(&mut self, problem: Option<DraftProblem>) {
        self.draft_problem = problem;
    }

    /// 开始保存（创建或更新）；写操作进行中返回 `None`。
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

    /// 应用保存结果。成功时关闭编辑器并把真实返回条目合入列表；失败时保留编辑器与输入。
    pub fn apply_save(
        &mut self,
        epoch: u64,
        result: Result<MemoryItem, MemoryFailure>,
    ) -> Option<bool> {
        if !self.saving || epoch != self.mutation_epoch {
            return None;
        }
        self.saving = false;
        match result {
            Ok(item) => {
                if let Some(editing_id) = self.editing_id.clone() {
                    if let Some(existing) = self
                        .items
                        .iter_mut()
                        .find(|existing| existing.id == editing_id)
                    {
                        *existing = item;
                    } else if !self.items.iter().any(|existing| existing.id == item.id) {
                        self.items.insert(0, item);
                    }
                } else if !self.items.iter().any(|existing| existing.id == item.id) {
                    self.items.insert(0, item);
                    self.total = self.total.saturating_add(1);
                }
                self.form_open = false;
                self.editing_id = None;
                self.draft_problem = None;
                self.mutation_error = None;
                self.pending_delete = None;
                Some(true)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                Some(false)
            }
        }
    }

    /// 处理删除按钮点击：第一次点击进入确认态并返回 `false`，第二次点击同一 id 返回 `true`
    /// （调用方随后应调用 [`Self::begin_delete`] 并执行真实删除）。
    pub fn request_delete(&mut self, id: &str) -> bool {
        if self.is_mutating() {
            return false;
        }
        if self.pending_delete.as_deref() == Some(id) {
            self.pending_delete = None;
            true
        } else {
            self.pending_delete = Some(id.to_owned());
            false
        }
    }

    /// 开始删除；已有写操作或重复调用时返回 `None`。
    pub fn begin_delete(&mut self, id: &str) -> Option<u64> {
        if self.is_mutating() {
            return None;
        }
        self.deleting_id = Some(id.to_owned());
        self.mutation_error = None;
        self.pending_delete = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用删除结果：成功时从列表移除并递减总数；失败只记录错误。
    pub fn apply_delete(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<(), MemoryFailure>,
    ) -> Option<bool> {
        if epoch != self.mutation_epoch || self.deleting_id.as_deref() != Some(id) {
            return None;
        }
        self.deleting_id = None;
        match result {
            Ok(()) => {
                let before = self.items.len();
                self.items.retain(|item| item.id != id);
                if self.items.len() < before {
                    self.total = self.total.saturating_sub(1);
                }
                if self.editing_id.as_deref() == Some(id) {
                    self.form_open = false;
                    self.editing_id = None;
                    self.draft_problem = None;
                }
                self.mutation_error = None;
                self.pending_delete = None;
                Some(true)
            }
            Err(failure) => {
                self.mutation_error = Some(failure);
                Some(false)
            }
        }
    }

    /// 进入“再次点击确认清空”状态。
    pub fn arm_purge(&mut self) {
        if !self.purging {
            self.purge_armed = true;
            self.pending_delete = None;
        }
    }

    /// 取消清空确认。
    pub fn disarm_purge(&mut self) {
        self.purge_armed = false;
    }

    /// 开始清空（需已 [`Self::arm_purge`]）。
    pub fn begin_purge(&mut self) -> Option<u64> {
        if !self.purge_armed || self.is_mutating() {
            return None;
        }
        self.purging = true;
        self.purge_armed = false;
        self.mutation_error = None;
        self.pending_delete = None;
        self.mutation_epoch = self.mutation_epoch.wrapping_add(1);
        Some(self.mutation_epoch)
    }

    /// 应用清空结果：成功时清空本地列表并关闭编辑器；返回真实删除行数供页面提示。
    pub fn apply_purge(&mut self, epoch: u64, result: Result<u64, MemoryFailure>) -> Option<bool> {
        if !self.purging || epoch != self.mutation_epoch {
            return None;
        }
        self.purging = false;
        match result {
            Ok(_) => {
                self.items.clear();
                self.total = 0;
                self.form_open = false;
                self.editing_id = None;
                self.draft_problem = None;
                self.mutation_error = None;
                self.pending_delete = None;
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
// 页面取数辅助（页面与测试共用）
// ---------------------------------------------------------------------------------------------

/// 解析当前用户后加载一页记忆；用户解析失败也映射为 [`MemoryFailure`]。
async fn load_page(
    source: &dyn MemoryDataSource,
    query: MemoryQuery,
) -> Result<MemoryListResponse, MemoryFailure> {
    match source.resolve_user().await {
        Ok(_) => source
            .list_memories(query)
            .await
            .map_err(|error| MemoryFailure::from_client_error(&error)),
        Err(error) => Err(MemoryFailure::from_client_error(&error)),
    }
}

// ---------------------------------------------------------------------------------------------
// GPUI 页面
// ---------------------------------------------------------------------------------------------

/// Memory 页面实体。宿主（Shell）用 `cx.new(|cx| MemoryPage::new(client, theme, lang))` 创建。
pub struct MemoryPage {
    controller: MemoryController,
    theme: DshTheme,
    lang: Lang,
    search_input: Option<Entity<InputState>>,
    session_input: Option<Entity<InputState>>,
    tags_input: Option<Entity<InputState>>,
    content_input: Option<Entity<TextareaState>>,
    input_lang: Option<Lang>,
    _search_subscription: Option<Subscription>,
    _session_subscription: Option<Subscription>,
    _tags_subscription: Option<Subscription>,
}

impl MemoryPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::from_source(Arc::new(ClientMemoryDataSource::new(client)), theme, lang)
    }

    /// 用任意 [`MemoryDataSource`] 创建页面（测试 / 宿主注入用）。
    pub fn from_source(source: Arc<dyn MemoryDataSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: MemoryController::new(source),
            theme,
            lang,
            search_input: None,
            session_input: None,
            tags_input: None,
            content_input: None,
            input_lang: None,
            _search_subscription: None,
            _session_subscription: None,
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
    pub fn controller(&self) -> &MemoryController {
        &self.controller
    }

    /// 尚未开始加载时启动首次加载；已加载 / 加载中 / 失败后调用为空操作。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if self.controller.phase() == MemoryLoad::Idle {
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
            let result = load_page(source.as_ref(), query).await;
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
                .list_memories(query)
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                page.controller.apply_list(generation, offset, result);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_save(&mut self, request: SaveRequest, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_save() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = match request {
                SaveRequest::Create(request) => source
                    .create_memory(request)
                    .await
                    .map_err(|error| MemoryFailure::from_client_error(&error)),
                SaveRequest::Update(id, request) => source
                    .update_memory(id, request)
                    .await
                    .map_err(|error| MemoryFailure::from_client_error(&error)),
            };
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_save(epoch, result) == Some(true) {
                    // 保存成功：按服务端真实顺序重新加载当前筛选下的第一页。
                    page.start_refresh(cx);
                }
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
                .delete_memory(id.clone())
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                let succeeded = page.controller.apply_delete(epoch, &id, result) == Some(true);
                if succeeded {
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_purge(&mut self, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_purge() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            // 清空不受当前筛选影响：始终清理当前用户的全部手动记忆（服务端仍需 confirm）。
            let result = source
                .purge_memories(MemoryPurgeRequest::all())
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            let _ = this.update(cx, |page, cx| {
                if page.controller.apply_purge(epoch, result) == Some(true) {
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------ 输入框

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = memory_text(self.lang);
        if self.search_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.search_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut MemoryPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.apply_search(cx);
                    }
                },
            );
            self.search_input = Some(input);
            self._search_subscription = Some(subscription);
        }
        if self.session_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(text.session_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut MemoryPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_from_editor(cx);
                    }
                },
            );
            self.session_input = Some(input);
            self._session_subscription = Some(subscription);
        }
        if self.tags_input.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(text.tags_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut MemoryPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_from_editor(cx);
                    }
                },
            );
            self.tags_input = Some(input);
            self._tags_subscription = Some(subscription);
        }
        if self.content_input.is_none() {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(text.content_placeholder)
                    .auto_grow(3, 8)
            });
            self.content_input = Some(input);
        }
        if self.input_lang != Some(self.lang) {
            let text = memory_text(self.lang);
            if let Some(input) = &self.search_input {
                let placeholder = text.search_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.session_input {
                let placeholder = text.session_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.tags_input {
                let placeholder = text.tags_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
                });
            }
            if let Some(input) = &self.content_input {
                let placeholder = text.content_placeholder;
                input.update(cx, |state, cx| {
                    state.set_placeholder(placeholder, window, cx)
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

    fn content_text(&self, cx: &App) -> String {
        self.content_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn session_text(&self, cx: &App) -> String {
        self.session_input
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

    fn set_session_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.session_input {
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

    fn set_content_value(&self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(input) = &self.content_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }

    fn clear_editor_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_content_value("", window, cx);
        self.set_session_value("", window, cx);
        self.set_tags_value("", window, cx);
    }

    fn fill_editor(&self, item: &MemoryItem, window: &mut Window, cx: &mut Context<Self>) {
        self.set_content_value(&item.content, window, cx);
        self.set_session_value(item.session_id.as_deref().unwrap_or(""), window, cx);
        self.set_tags_value(&item.tags.join(", "), window, cx);
    }

    // ------------------------------------------------------------------ 动作

    fn apply_search(&mut self, cx: &mut Context<Self>) {
        let text = self.search_text(cx);
        self.controller.set_search(&text);
        self.start_refresh(cx);
    }

    fn save_from_editor(&mut self, cx: &mut Context<Self>) {
        let content = self.content_text(cx);
        let tags_raw = self.tags_text(cx);
        let kind = self.controller.draft_kind();
        let built = match self.controller.editing_id().map(str::to_owned) {
            Some(id) => build_update_request(&content, kind, &tags_raw)
                .map(|request| SaveRequest::Update(id, request)),
            None => {
                let session_raw = self.session_text(cx);
                build_create_request(
                    &content,
                    kind,
                    self.controller.draft_scope(),
                    &session_raw,
                    &tags_raw,
                )
                .map(SaveRequest::Create)
            }
        };
        match built {
            Ok(request) => {
                self.controller.set_draft_problem(None);
                self.start_save(request, cx);
                cx.notify();
            }
            Err(problem) => {
                self.controller.set_draft_problem(Some(problem));
                cx.notify();
            }
        }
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
        self.controller.set_kind_filter(None);
        self.controller.set_scope_filter(None);
        self.start_refresh(cx);
    }

    fn on_new_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.controller.open_create() {
            self.clear_editor_inputs(window, cx);
            cx.notify();
        }
    }

    fn on_edit_click(&mut self, item: MemoryItem, window: &mut Window, cx: &mut Context<Self>) {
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

    fn on_delete_click(&mut self, id: String, cx: &mut Context<Self>) {
        if self.controller.request_delete(&id) {
            self.start_delete(id, cx);
        }
        cx.notify();
    }

    fn on_kind_filter_click(&mut self, kind: Option<MemoryKind>, cx: &mut Context<Self>) {
        self.controller.set_kind_filter(kind);
        self.start_refresh(cx);
    }

    fn on_scope_filter_click(&mut self, scope: Option<MemoryScope>, cx: &mut Context<Self>) {
        self.controller.set_scope_filter(scope);
        self.start_refresh(cx);
    }

    fn on_draft_kind_click(&mut self, kind: MemoryKind, cx: &mut Context<Self>) {
        self.controller.set_draft_kind(kind);
        cx.notify();
    }

    fn on_draft_scope_click(&mut self, scope: MemoryScope, cx: &mut Context<Self>) {
        self.controller.set_draft_scope(scope);
        cx.notify();
    }

    fn on_purge_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.purge_armed() {
            self.start_purge(cx);
        } else {
            self.controller.arm_purge();
            cx.notify();
        }
    }

    fn on_purge_cancel_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.disarm_purge();
        cx.notify();
    }

    fn on_load_more_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_more(cx);
    }

    // ------------------------------------------------------------------ 渲染

    fn render_header(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = memory_text(lang);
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
                        Icon::new(IconKind::MemoryStick)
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
                    .child(apply_type(
                        div()
                            .text_color(color(palette.label.primary))
                            .child(text.title),
                        DSH_TYPE_TITLE_M,
                    ))
                    .child(apply_type(
                        div()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary))
                            .child(text.subtitle),
                        DSH_TYPE_SMALL,
                    )),
            )
            .child(
                Button::primary("memory-new", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Plus)
                    .label(text.new_memory)
                    .disabled(!can_new)
                    .accessibility_id("memory.new")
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
        let label: SharedString = label.into();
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
            .child(apply_type(div().text_color(color(text_color)), DSH_TYPE_SMALL).child(label))
            .into_any_element()
    }

    fn render_toolbar(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = memory_text(lang);
        let search_slot: AnyElement = match &self.search_input {
            Some(input) => div()
                .flex_1()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .aria_label(text.search_placeholder)
                        .accessibility_id("memory.search"),
                )
                .into_any_element(),
            None => div().flex_1().min_w_0().into_any_element(),
        };
        let mut kind_chips: Vec<AnyElement> = Vec::new();
        let all_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_memory_filter_kind_all".into()),
        );
        kind_chips.push(Self::chip(
            "memory-filter-kind-all",
            "memory.filter.kind.all".to_owned(),
            text.all,
            self.controller.kind_filter().is_none(),
            false,
            palette,
            all_focus,
            cx.listener(|this, _, _, cx| this.on_kind_filter_click(None, cx)),
        ));
        for kind in MemoryKind::ALL {
            let focus = keyed_focus_handle(
                window,
                cx,
                ElementId::Name(format!("__chiron_memory_filter_kind_{}", kind.as_str()).into()),
            );
            kind_chips.push(Self::chip(
                "memory-filter-kind",
                format!("memory.filter.kind.{}", kind.as_str()),
                kind_text(lang, kind),
                self.controller.kind_filter() == Some(kind),
                false,
                palette,
                focus,
                cx.listener(move |this, _, _, cx| this.on_kind_filter_click(Some(kind), cx)),
            ));
        }
        let mut scope_chips: Vec<AnyElement> = Vec::new();
        let all_focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name("__chiron_memory_filter_scope_all".into()),
        );
        scope_chips.push(Self::chip(
            "memory-filter-scope-all",
            "memory.filter.scope.all".to_owned(),
            text.all,
            self.controller.scope_filter().is_none(),
            false,
            palette,
            all_focus,
            cx.listener(|this, _, _, cx| this.on_scope_filter_click(None, cx)),
        ));
        for scope in MemoryScope::ALL {
            let focus = keyed_focus_handle(
                window,
                cx,
                ElementId::Name(format!("__chiron_memory_filter_scope_{}", scope.as_str()).into()),
            );
            scope_chips.push(Self::chip(
                "memory-filter-scope",
                format!("memory.filter.scope.{}", scope.as_str()),
                scope_text(lang, scope),
                self.controller.scope_filter() == Some(scope),
                false,
                palette,
                focus,
                cx.listener(move |this, _, _, cx| this.on_scope_filter_click(Some(scope), cx)),
            ));
        }
        let search_button = Button::outline("memory-search", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Search)
            .label(text.search_button)
            .accessibility_id("memory.search.submit")
            .on_click(cx.listener(Self::on_search_click));
        let clear_search = (!self.controller.search().is_empty()).then(|| {
            Button::ghost("memory-search-clear", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Close)
                .label(text.clear_search)
                .accessibility_id("memory.search.clear")
                .on_click(cx.listener(Self::on_clear_search_click))
        });

        div()
            .id("memory-toolbar")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(10.0))
            .p(px(12.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(search_slot)
                    .child(search_button)
                    .when_some(clear_search, |this, button| this.child(button)),
            )
            .child(apply_type(
                div()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary))
                    .child(text.search_hint),
                DSH_TYPE_MICRO,
            ))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(apply_type(
                        div()
                            .flex_none()
                            .text_color(color(palette.label.secondary))
                            .child(text.filter_kind),
                        DSH_TYPE_SMALL,
                    ))
                    .children(kind_chips),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(apply_type(
                        div()
                            .flex_none()
                            .text_color(color(palette.label.secondary))
                            .child(text.filter_scope),
                        DSH_TYPE_SMALL,
                    ))
                    .children(scope_chips),
            )
            .into_any_element()
    }

    fn render_editor(
        &self,
        window: &mut Window,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let text = memory_text(lang);
        let saving = self.controller.saving();
        let is_edit = self.controller.editing_id().is_some();
        let content_slot: AnyElement = match &self.content_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    TextareaField::new(input, palette)
                        .min_height(96.0)
                        .disabled(saving)
                        .aria_label(text.content_label)
                        .accessibility_id("memory.editor.content"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let session_slot: AnyElement = match &self.session_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .disabled(saving || is_edit)
                        .aria_label(text.session_label)
                        .accessibility_id("memory.editor.session"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let tags_slot: AnyElement = match &self.tags_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .disabled(saving)
                        .aria_label(text.tags_label)
                        .accessibility_id("memory.editor.tags"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let mut kind_chips: Vec<AnyElement> = Vec::new();
        for kind in MemoryKind::ALL {
            let focus = keyed_focus_handle(
                window,
                cx,
                ElementId::Name(format!("__chiron_memory_draft_kind_{}", kind.as_str()).into()),
            );
            kind_chips.push(Self::chip(
                "memory-draft-kind",
                format!("memory.editor.kind.{}", kind.as_str()),
                kind_text(lang, kind),
                self.controller.draft_kind() == kind,
                saving,
                palette,
                focus,
                cx.listener(move |this, _, _, cx| this.on_draft_kind_click(kind, cx)),
            ));
        }
        let mut scope_chips: Vec<AnyElement> = Vec::new();
        for scope in MemoryScope::ALL {
            let focus = keyed_focus_handle(
                window,
                cx,
                ElementId::Name(format!("__chiron_memory_draft_scope_{}", scope.as_str()).into()),
            );
            scope_chips.push(Self::chip(
                "memory-draft-scope",
                format!("memory.editor.scope.{}", scope.as_str()),
                scope_text(lang, scope),
                self.controller.draft_scope() == scope,
                saving || is_edit,
                palette,
                focus,
                cx.listener(move |this, _, _, cx| this.on_draft_scope_click(scope, cx)),
            ));
        }
        let scope_note = if is_edit { text.scope_locked } else { "" };
        let problem = self
            .controller
            .draft_problem()
            .map(|problem| problem_text(lang, problem));
        let mutation_error = self
            .controller
            .mutation_error()
            .filter(|_| self.controller.form_open());
        let show_session = self.controller.draft_scope() == MemoryScope::Session;

        div()
            .id("memory-editor")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(10.0))
            .p(px(14.0))
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .child(apply_type(
                div()
                    .text_color(color(palette.label.primary))
                    .child(if is_edit {
                        text.editor_edit
                    } else {
                        text.editor_new
                    }),
                DSH_TYPE_CONTROL_STRONG,
            ))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(apply_type(
                        div()
                            .flex_none()
                            .text_color(color(palette.label.secondary))
                            .child(text.kind_label),
                        DSH_TYPE_SMALL,
                    ))
                    .children(kind_chips),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(apply_type(
                        div()
                            .flex_none()
                            .text_color(color(palette.label.secondary))
                            .child(text.scope_label),
                        DSH_TYPE_SMALL,
                    ))
                    .children(scope_chips)
                    .when(!scope_note.is_empty(), |this| {
                        this.child(apply_type(
                            div()
                                .text_color(color(palette.label.tertiary))
                                .child(scope_note),
                            DSH_TYPE_MICRO,
                        ))
                    }),
            )
            .child(apply_type(
                div()
                    .text_color(color(palette.label.secondary))
                    .child(text.content_label),
                DSH_TYPE_SMALL,
            ))
            .child(content_slot)
            .when(show_session, |this| {
                this.child(apply_type(
                    div()
                        .text_color(color(palette.label.secondary))
                        .child(text.session_label),
                    DSH_TYPE_SMALL,
                ))
                .child(session_slot)
                .child(apply_type(
                    div()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary))
                        .child(text.session_hint),
                    DSH_TYPE_MICRO,
                ))
            })
            .child(apply_type(
                div()
                    .text_color(color(palette.label.secondary))
                    .child(text.tags_label),
                DSH_TYPE_SMALL,
            ))
            .child(tags_slot)
            .when_some(problem, |this, problem| {
                this.child(Self::inline_problem(palette, problem, cx))
            })
            .when_some(mutation_error, |this, failure| {
                let (_, body) = failure_copy(text, failure);
                this.child(Self::inline_problem(palette, body, cx))
            })
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        Button::primary("memory-save", palette)
                            .size(ButtonSize::Sm)
                            .icon(if saving {
                                IconKind::Spinner
                            } else {
                                IconKind::Check
                            })
                            .label(if saving { text.saving } else { text.save })
                            .disabled(saving)
                            .accessibility_id("memory.editor.save")
                            .on_click(cx.listener(Self::on_save_click)),
                    )
                    .child(
                        Button::ghost("memory-cancel", palette)
                            .size(ButtonSize::Sm)
                            .label(text.cancel)
                            .disabled(saving)
                            .accessibility_id("memory.editor.cancel")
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
            .child(apply_type(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.accessible.error))
                    .child(message),
                DSH_TYPE_SMALL,
            ))
            .into_any_element()
    }

    fn render_body(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let text = memory_text(lang);
        let phase = self.controller.phase();
        let items = self.controller.items();
        if matches!(phase, MemoryLoad::Failed(_)) {
            let failure = match phase {
                MemoryLoad::Failed(failure) => failure,
                _ => MemoryFailure::Other,
            };
            let (title, body) = failure_copy(text, failure);
            return self.message_block(
                palette,
                failure_icon(failure),
                failure_icon_color(failure, palette),
                title,
                body,
                Some(self.retry_button(palette, lang, cx)),
            );
        }
        if items.is_empty() {
            return match phase {
                MemoryLoad::Loading => skeleton(palette, cx),
                MemoryLoad::Idle => skeleton(palette, cx),
                _ => {
                    let action = if self.controller.has_active_filters() {
                        Button::outline("memory-empty-clear", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(text.clear_filters)
                            .on_click(cx.listener(Self::on_clear_filters_click))
                            .into_any_element()
                    } else {
                        Button::primary("memory-empty-new", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Plus)
                            .label(text.new_memory)
                            .disabled(self.controller.is_mutating())
                            .on_click(cx.listener(Self::on_new_click))
                            .into_any_element()
                    };
                    let (title, body) = if self.controller.has_active_filters() {
                        (text.no_match_title, text.no_match_body)
                    } else {
                        (text.empty_title, text.empty_body)
                    };
                    self.message_block(
                        palette,
                        IconKind::MemoryStick,
                        palette.label.secondary,
                        title,
                        body,
                        Some(action),
                    )
                }
            };
        }

        let count_label = format!("{} {}", self.controller.total(), text.count_unit);
        let refreshing = phase == MemoryLoad::Loading;
        let purge_button = if self.controller.purge_armed() {
            Button::danger("memory-purge-confirm", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Trash)
                .label(text.purge_confirm)
                .disabled(self.controller.is_mutating())
                .on_click(cx.listener(Self::on_purge_click))
                .into_any_element()
        } else {
            Button::ghost("memory-purge", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Trash)
                .label(text.purge_all)
                .disabled(self.controller.is_mutating())
                .on_click(cx.listener(Self::on_purge_click))
                .into_any_element()
        };
        let cancel_purge = self.controller.purge_armed().then(|| {
            Button::ghost("memory-purge-cancel", palette)
                .size(ButtonSize::Sm)
                .label(text.cancel)
                .on_click(cx.listener(Self::on_purge_cancel_click))
        });

        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, item) in items.iter().enumerate() {
            rows.push(self.memory_row(palette, lang, cx, index, item));
            if index + 1 < items.len() {
                rows.push(
                    div()
                        .h(px(DSH_HAIRLINE_WIDTH))
                        .w_full()
                        .bg(color(palette.border.l2))
                        .into_any_element(),
                );
            }
        }

        let footer = if self.controller.has_more() {
            let mut children: Vec<AnyElement> = Vec::new();
            if let Some(failure) = self.controller.load_more_error() {
                let (_, body) = failure_copy(text, failure);
                children.push(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .gap(px(6.0))
                        .w_full()
                        .min_w_0()
                        .child(
                            Icon::new(failure_icon(failure))
                                .size(14.0)
                                .color(color(failure_icon_color(failure, palette))),
                        )
                        .child(apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.error))
                                .child(body),
                            DSH_TYPE_SMALL,
                        ))
                        .into_any_element(),
                );
            }
            let loading_more = self.controller.loading_more();
            children.push(
                Button::outline("memory-load-more", palette)
                    .size(ButtonSize::Sm)
                    .icon(if loading_more {
                        IconKind::Spinner
                    } else {
                        IconKind::ChevronDown
                    })
                    .label(if loading_more {
                        text.loading_more
                    } else {
                        text.load_more
                    })
                    .disabled(loading_more)
                    .accessibility_id("memory.load-more")
                    .on_click(cx.listener(Self::on_load_more_click))
                    .into_any_element(),
            );
            div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .gap(px(8.0))
                .w_full()
                .min_w_0()
                .px(px(12.0))
                .py(px(10.0))
                .children(children)
                .into_any_element()
        } else {
            div()
                .w_full()
                .px(px(12.0))
                .py(px(8.0))
                .child(apply_type(
                    div()
                        .text_color(color(palette.label.tertiary))
                        .child(text.loaded_all),
                    DSH_TYPE_MICRO,
                ))
                .into_any_element()
        };

        div()
            .id("memory-list")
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
                    .child(apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(color(palette.label.primary))
                            .child(count_label),
                        DSH_TYPE_CONTROL_STRONG,
                    ))
                    .when(refreshing || self.controller.purging(), |this| {
                        this.child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                    })
                    .child(
                        IconButton::new("memory-refresh", palette, IconKind::Refresh, text.refresh)
                            .size(ButtonSize::Sm)
                            .disabled(refreshing || self.controller.is_mutating())
                            .on_click(cx.listener(Self::on_refresh_click)),
                    )
                    .child(purge_button)
                    .when_some(cancel_purge, |this, button| this.child(button)),
            )
            .when(
                self.controller.purge_armed() || self.controller.purging(),
                |this| {
                    this.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(12.0))
                            .pb(px(8.0))
                            .child(apply_type(
                                div()
                                    .whitespace_normal()
                                    .text_color(color(palette.label.tertiary))
                                    .child(text.purge_hint),
                                DSH_TYPE_MICRO,
                            )),
                    )
                },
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

    #[allow(clippy::too_many_arguments)]
    fn memory_row(
        &self,
        palette: DshPalette,
        lang: Lang,
        cx: &mut Context<Self>,
        index: usize,
        item: &MemoryItem,
    ) -> AnyElement {
        let text = memory_text(lang);
        let editing = self.controller.editing_id() == Some(item.id.as_str());
        let deleting = self.controller.deleting_id() == Some(item.id.as_str());
        let pending_delete = self.controller.pending_delete() == Some(item.id.as_str());
        let busy = self.controller.is_mutating();
        let edit_item = item.clone();
        let delete_id = item.id.clone();
        let edit_button = IconButton::new(
            format!("memory-edit-{}", item.id),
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
            Button::danger(format!("memory-delete-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Trash)
                .label(text.delete_confirm)
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.on_delete_click(delete_id.clone(), cx);
                }))
        } else {
            Button::ghost(format!("memory-delete-{}", item.id), palette)
                .size(ButtonSize::Sm)
                .icon(if deleting {
                    IconKind::Spinner
                } else {
                    IconKind::Trash
                })
                .label(if deleting { text.deleting } else { text.delete })
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.on_delete_click(delete_id.clone(), cx);
                }))
        };
        let time = crate::chat::format_session_time(item.updated_at)
            .unwrap_or_else(|| text.never.to_owned());
        let meta = format!("{} · {} {}", text.source_manual, text.updated_label, time);
        let mut top_meta: Vec<AnyElement> = Vec::new();
        top_meta.push(Self::static_pill(
            kind_text(lang, item.kind),
            palette,
            palette.bg.layer_2,
            palette.label.secondary,
        ));
        top_meta.push(Self::static_pill(
            scope_text(lang, item.scope),
            palette,
            palette.bg.base,
            palette.label.secondary,
        ));
        if let Some(session_id) = &item.session_id {
            top_meta.push(
                apply_type(
                    div()
                        .max_w(px(280.0))
                        .truncate()
                        .text_color(color(palette.label.tertiary))
                        .child(format!("session: {session_id}")),
                    DSH_TYPE_MICRO,
                )
                .into_any_element(),
            );
        }
        let mut tags: Vec<AnyElement> = Vec::new();
        for tag in &item.tags {
            tags.push(Self::static_pill(
                format!("#{tag}"),
                palette,
                palette.bg.layer_2,
                palette.label.tertiary,
            ));
        }
        div()
            .id(("memory-row", index))
            .accessibility_id(format!("memory.item.{index}"))
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(12.0))
            .py(px(12.0))
            .when(editing, |this| this.bg(color(palette.interactive.hover)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .children(top_meta)
                    .child(div().flex_1().min_w(px(8.0)))
                    .child(apply_type(
                        div()
                            .flex_none()
                            .text_color(color(palette.label.tertiary))
                            .child(meta),
                        DSH_TYPE_MICRO,
                    ))
                    .child(edit_button)
                    .child(delete_button),
            )
            .child(apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary))
                    .child(item.content.clone()),
                DSH_TYPE_BODY,
            ))
            .when(!tags.is_empty(), |this| {
                this.child(
                    div()
                        .flex_row_dir(cx)
                        .items_center()
                        .flex_wrap()
                        .gap(px(6.0))
                        .w_full()
                        .min_w_0()
                        .children(tags),
                )
            })
            .into_any_element()
    }

    fn static_pill(
        label: impl Into<SharedString>,
        palette: DshPalette,
        background: &'static str,
        text_color: &'static str,
    ) -> AnyElement {
        let label: SharedString = label.into();
        div()
            .flex_none()
            .px(px(8.0))
            .py(px(2.0))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l1))
            .bg(color(background))
            .child(apply_type(div().text_color(color(text_color)), DSH_TYPE_MICRO).child(label))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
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
            .child(apply_type(
                div()
                    .text_center()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary))
                    .child(title),
                DSH_TYPE_CONTROL_STRONG,
            ))
            .when(!body.is_empty(), |this| {
                this.child(apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary))
                        .child(body),
                    DSH_TYPE_SMALL,
                ))
            })
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn retry_button(&self, palette: DshPalette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        Button::outline("memory-retry", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(tr(lang, Msg::Retry))
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }
}

/// 保存动作请求：创建或更新现有条目。
enum SaveRequest {
    Create(MemoryCreateRequest),
    Update(String, MemoryUpdateRequest),
}

fn skeleton(palette: DshPalette, cx: &App) -> AnyElement {
    let mut rows: Vec<AnyElement> = Vec::new();
    for _ in 0..3 {
        rows.push(
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(10.0))
                .px(px(12.0))
                .py(px(12.0))
                .child(
                    div()
                        .h(px(10.0))
                        .w_full()
                        .max_w(px(220.0))
                        .rounded(px(999.0))
                        .bg(color(palette.bg.skeleton)),
                )
                .child(
                    div()
                        .h(px(10.0))
                        .w_full()
                        .max_w(px(520.0))
                        .rounded(px(999.0))
                        .bg(color(palette.bg.skeleton)),
                )
                .into_any_element(),
        );
    }
    div()
        .id("memory-skeleton")
        .v_flex()
        .w_full()
        .min_w_0()
        .py(px(4.0))
        .rounded(px(DSH_RADIUS_XL))
        .border(px(DSH_HAIRLINE_WIDTH))
        .border_color(color(palette.border.l2))
        .bg(color(palette.bg.layer_1))
        .child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(6.0))
                .px(px(12.0))
                .py(px(10.0))
                .child(
                    Icon::new(IconKind::Spinner)
                        .size(14.0)
                        .color(color(palette.label.tertiary)),
                ),
        )
        .children(rows)
        .into_any_element()
}

impl Render for MemoryPage {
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
            .then(|| self.render_editor(window, palette, lang, cx));
        let feedback = mutation_error.map(|failure| {
            let (_, body) = failure_copy(memory_text(lang), failure);
            Self::inline_problem(palette, body, cx)
        });
        let body = self.render_body(palette, lang, cx);

        div()
            .id("memory-page")
            .accessibility_id("memory-page")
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
                    .max_w(px(MEMORY_CONTENT_WIDTH))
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
    use std::future::Future;
    use std::sync::{Arc, Mutex};
    use std::task::{Context as TaskContext, Poll, Waker};

    use crate::i18n::Lang;
    use chiron_client::{
        AuthUser, ClientError, MEMORY_CONTENT_MAX_CHARS, MEMORY_DEFAULT_PAGE_LIMIT,
        MEMORY_MAX_TAGS, MEMORY_TAG_MAX_CHARS,
    };

    use super::{
        DraftProblem, MEMORY_SEARCH_LIMIT, MemoryController, MemoryCreateRequest, MemoryDataSource,
        MemoryFailure, MemoryFuture, MemoryItem, MemoryKind, MemoryListResponse, MemoryLoad,
        MemoryPurgeRequest, MemoryQuery, MemoryScope, MemoryUpdateRequest, build_create_request,
        build_update_request, failure_copy, load_page, memory_text, parse_tags, problem_text,
        validate_content,
    };

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = TaskContext::from_waker(waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    struct FakeSource {
        user: Result<AuthUser, ClientError>,
        lists: Mutex<VecDeque<Result<MemoryListResponse, ClientError>>>,
        creates: Mutex<VecDeque<Result<MemoryItem, ClientError>>>,
        updates: Mutex<VecDeque<Result<MemoryItem, ClientError>>>,
        deletes: Mutex<VecDeque<Result<(), ClientError>>>,
        purges: Mutex<VecDeque<Result<u64, ClientError>>>,
        queries: Mutex<Vec<MemoryQuery>>,
        creates_seen: Mutex<Vec<MemoryCreateRequest>>,
        updates_seen: Mutex<Vec<(String, MemoryUpdateRequest)>>,
        deletes_seen: Mutex<Vec<String>>,
        purges_seen: Mutex<Vec<MemoryPurgeRequest>>,
    }

    impl FakeSource {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                user: Ok(AuthUser {
                    id: "u1".to_owned(),
                    email: "u1@example.com".to_owned(),
                    name: "U1".to_owned(),
                    role: "member".to_owned(),
                    nickname: None,
                    username: None,
                    tenant_id: Some(1),
                    password_set: Some(true),
                    must_change_password: Some(false),
                }),
                lists: Mutex::new(VecDeque::new()),
                creates: Mutex::new(VecDeque::new()),
                updates: Mutex::new(VecDeque::new()),
                deletes: Mutex::new(VecDeque::new()),
                purges: Mutex::new(VecDeque::new()),
                queries: Mutex::new(Vec::new()),
                creates_seen: Mutex::new(Vec::new()),
                updates_seen: Mutex::new(Vec::new()),
                deletes_seen: Mutex::new(Vec::new()),
                purges_seen: Mutex::new(Vec::new()),
            })
        }

        fn push_list(&self, result: Result<MemoryListResponse, ClientError>) {
            self.lists.lock().unwrap().push_back(result);
        }
    }

    impl MemoryDataSource for FakeSource {
        fn resolve_user(&self) -> MemoryFuture<'_, Result<AuthUser, ClientError>> {
            let result = self.user.clone();
            Box::pin(async move { result })
        }

        fn list_memories(
            &self,
            query: MemoryQuery,
        ) -> MemoryFuture<'_, Result<MemoryListResponse, ClientError>> {
            self.queries.lock().unwrap().push(query);
            let result = self
                .lists
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(MemoryListResponse::default()));
            Box::pin(async move { result })
        }

        fn create_memory(
            &self,
            request: MemoryCreateRequest,
        ) -> MemoryFuture<'_, Result<MemoryItem, ClientError>> {
            self.creates_seen.lock().unwrap().push(request);
            let result =
                self.creates.lock().unwrap().pop_front().unwrap_or_else(|| {
                    Err(ClientError::Unsupported("no scripted create".to_owned()))
                });
            Box::pin(async move { result })
        }

        fn update_memory(
            &self,
            id: String,
            request: MemoryUpdateRequest,
        ) -> MemoryFuture<'_, Result<MemoryItem, ClientError>> {
            self.updates_seen.lock().unwrap().push((id, request));
            let result =
                self.updates.lock().unwrap().pop_front().unwrap_or_else(|| {
                    Err(ClientError::Unsupported("no scripted update".to_owned()))
                });
            Box::pin(async move { result })
        }

        fn delete_memory(&self, id: String) -> MemoryFuture<'_, Result<(), ClientError>> {
            self.deletes_seen.lock().unwrap().push(id);
            let result =
                self.deletes.lock().unwrap().pop_front().unwrap_or_else(|| {
                    Err(ClientError::Unsupported("no scripted delete".to_owned()))
                });
            Box::pin(async move { result })
        }

        fn purge_memories(
            &self,
            request: MemoryPurgeRequest,
        ) -> MemoryFuture<'_, Result<u64, ClientError>> {
            self.purges_seen.lock().unwrap().push(request);
            let result =
                self.purges.lock().unwrap().pop_front().unwrap_or_else(|| {
                    Err(ClientError::Unsupported("no scripted purge".to_owned()))
                });
            Box::pin(async move { result })
        }
    }

    fn item(id: &str, content: &str) -> MemoryItem {
        MemoryItem {
            id: id.to_owned(),
            content: content.to_owned(),
            kind: MemoryKind::Fact,
            scope: MemoryScope::User,
            session_id: None,
            tags: vec!["tag".to_owned()],
            source: "manual".to_owned(),
            created_at: 10,
            updated_at: 20,
        }
    }

    fn page(ids: &[(&str, &str)], total: u64) -> MemoryListResponse {
        MemoryListResponse {
            items: ids.iter().map(|(id, content)| item(id, content)).collect(),
            total,
            limit: MEMORY_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }

    #[test]
    fn load_more_paginates_dedupes_and_ignores_stale_generations() {
        let source = FakeSource::new();
        let mut controller = MemoryController::new(source.clone());
        assert_eq!(controller.phase(), MemoryLoad::Idle);

        let first = controller.begin_refresh();
        assert_eq!(controller.phase(), MemoryLoad::Loading);
        assert_eq!(controller.query(0), MemoryQuery::new());
        controller.apply_list(first, 0, Ok(page(&[("m1", "one"), ("m2", "two")], 3)));
        assert_eq!(controller.phase(), MemoryLoad::Ready);
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.total(), 3);
        assert!(controller.has_more());

        let (generation, offset) = controller.begin_load_more().expect("more pages");
        assert_eq!((generation, offset), (first, 2));
        assert!(controller.loading_more());
        // 加载更多进行中时再次调用被忽略。
        assert!(controller.begin_load_more().is_none());
        // 返回中带有重复的 m2：只合入新条目。
        controller.apply_list(
            generation,
            2,
            Ok(page(&[("m2", "two"), ("m3", "three")], 3)),
        );
        assert!(!controller.loading_more());
        assert_eq!(controller.items().len(), 3);
        assert_eq!(
            controller
                .items()
                .iter()
                .map(|i| i.id.as_str())
                .collect::<Vec<_>>(),
            vec!["m1", "m2", "m3"]
        );
        assert!(!controller.has_more());
        assert!(controller.begin_load_more().is_none());

        // 新刷新后，旧 generation 的加载更多结果被忽略。
        let second = controller.begin_refresh();
        let stale = first;
        controller.apply_list(second, 0, Ok(page(&[("m4", "four")], 1)));
        controller.apply_list(stale, 1, Ok(page(&[("stale", "stale")], 1)));
        assert_eq!(controller.items().len(), 1);
        assert_eq!(controller.items()[0].id, "m4");

        // 第一页失败：清空并进入 Failed；加载更多失败只记录错误、保留条目。
        let third = controller.begin_refresh();
        controller.apply_list(third, 0, Err(MemoryFailure::Storage));
        assert_eq!(
            controller.phase(),
            MemoryLoad::Failed(MemoryFailure::Storage)
        );
        assert!(controller.items().is_empty());
        assert_eq!(controller.total(), 0);
        let fourth = controller.begin_refresh();
        controller.apply_list(fourth, 0, Ok(page(&[("m5", "five")], 2)));
        let (generation, offset) = controller.begin_load_more().unwrap();
        controller.apply_list(generation, offset, Err(MemoryFailure::Other));
        assert_eq!(controller.load_more_error(), Some(MemoryFailure::Other));
        assert_eq!(controller.items().len(), 1);
        assert!(controller.has_more());
    }

    #[test]
    fn filters_and_search_build_real_queries() {
        let mut controller = MemoryController::new(FakeSource::new());
        controller.set_kind_filter(Some(MemoryKind::Preference));
        controller.set_scope_filter(Some(MemoryScope::Session));
        controller.set_search("  keyword   two  ");
        let query = controller.query(40);
        assert_eq!(query.kind, Some(MemoryKind::Preference));
        assert_eq!(query.scope, Some(MemoryScope::Session));
        assert_eq!(query.session_id, None);
        assert_eq!(query.search.as_deref(), Some("keyword   two"));
        assert_eq!(query.limit, MEMORY_DEFAULT_PAGE_LIMIT);
        assert_eq!(query.offset, 40);
        assert!(controller.has_active_filters());

        // 空白搜索等价于无搜索；超长搜索按字符截断到 100。
        controller.set_search("   ");
        assert!(controller.query(0).search.is_none());
        controller.set_search(&"字".repeat(150));
        assert_eq!(controller.search().chars().count(), MEMORY_SEARCH_LIMIT);

        controller.set_search("term");
        controller.clear_filters();
        assert!(!controller.has_active_filters());
        assert_eq!(controller.query(0), MemoryQuery::new());
    }

    #[test]
    fn create_edit_delete_and_purge_state_machine() {
        let source = FakeSource::new();
        let mut controller = MemoryController::new(source.clone());
        let generation = controller.begin_refresh();
        controller.apply_list(generation, 0, Ok(page(&[("m1", "one")], 1)));

        // 新建：打开编辑器 → 本地校验问题 → begin_save → apply_save 成功关闭编辑器并合入条目。
        assert!(controller.open_create());
        assert!(controller.form_open());
        assert_eq!(controller.draft_kind(), MemoryKind::Note);
        assert_eq!(controller.draft_scope(), MemoryScope::User);
        controller.set_draft_kind(MemoryKind::Preference);
        controller.set_draft_scope(MemoryScope::Session);
        assert_eq!(controller.draft_scope(), MemoryScope::Session);
        controller.set_draft_problem(Some(DraftProblem::ContentRequired));
        let epoch = controller.begin_save().expect("save starts");
        assert!(controller.saving());
        assert!(controller.begin_save().is_none(), "double submit ignored");
        assert!(controller.draft_problem().is_none());
        let saved = controller.apply_save(epoch, Ok(item("m2", "new")));
        assert_eq!(saved, Some(true));
        assert!(!controller.saving());
        assert!(!controller.form_open());
        assert_eq!(controller.items().len(), 2);
        assert_eq!(controller.total(), 2);
        assert_eq!(controller.items()[0].id, "m2");

        // 保存失败：编辑器保持打开、记录错误、不发假成功。
        assert!(controller.open_create());
        let epoch = controller.begin_save().unwrap();
        let saved = controller.apply_save(epoch, Err(MemoryFailure::InvalidInput));
        assert_eq!(saved, Some(false));
        assert!(controller.form_open());
        assert_eq!(
            controller.mutation_error(),
            Some(MemoryFailure::InvalidInput)
        );
        assert!(!controller.saving());
        // 过期的 epoch 被忽略。
        assert_eq!(controller.apply_save(epoch, Ok(item("stale", "x"))), None);
        assert!(controller.items().iter().all(|item| item.id != "stale"));

        // 编辑：打开编辑器载入种类 / 作用域；作用域被锁定；空更新不会发请求（由页面本地校验）。
        let mut target = item("m1", "one");
        target.kind = MemoryKind::Summary;
        target.scope = MemoryScope::Session;
        assert!(controller.open_edit(&target));
        assert_eq!(controller.editing_id(), Some("m1"));
        assert_eq!(controller.draft_kind(), MemoryKind::Summary);
        assert_eq!(controller.draft_scope(), MemoryScope::Session);
        controller.set_draft_scope(MemoryScope::User);
        assert_eq!(
            controller.draft_scope(),
            MemoryScope::Session,
            "scope is immutable"
        );
        let epoch = controller.begin_save().unwrap();
        let updated = controller.apply_save(epoch, Ok(item("m1", "one updated")));
        assert_eq!(updated, Some(true));
        assert!(!controller.form_open());
        assert_eq!(
            controller
                .items()
                .iter()
                .find(|i| i.id == "m1")
                .unwrap()
                .content,
            "one updated"
        );
        assert_eq!(controller.items().len(), 2);

        // 删除：第一次点击进入确认态，第二次才真正开始；写操作进行中其它动作被禁用。
        assert!(!controller.request_delete("m2"));
        assert_eq!(controller.pending_delete(), Some("m2"));
        assert!(controller.request_delete("m2"));
        assert_eq!(controller.pending_delete(), None);
        let epoch = controller.begin_delete("m2").unwrap();
        assert!(controller.is_mutating());
        assert!(!controller.request_delete("m1"));
        assert!(controller.begin_save().is_none());
        assert!(
            controller.begin_purge().is_none(),
            "purge requires arming and idle state"
        );
        let deleted = controller.apply_delete(epoch, "m2", Ok(()));
        assert_eq!(deleted, Some(true));
        assert!(!controller.is_mutating());
        assert_eq!(controller.items().len(), 1);
        assert_eq!(controller.total(), 1);

        // 删除失败：保留条目并设置错误。
        let epoch = controller.begin_delete("m1").unwrap();
        assert_eq!(
            controller.apply_delete(epoch, "m1", Err(MemoryFailure::Storage)),
            Some(false)
        );
        assert_eq!(controller.items().len(), 1);
        assert_eq!(controller.mutation_error(), Some(MemoryFailure::Storage));
        // 过期 / 不匹配的删除结果被忽略。
        assert_eq!(controller.apply_delete(epoch, "m1", Ok(())), None);

        // 清空：需要先 arm；成功清空列表与编辑器。
        assert!(controller.begin_purge().is_none());
        controller.arm_purge();
        assert!(controller.purge_armed());
        let epoch = controller.begin_purge().unwrap();
        assert!(controller.purging());
        controller.arm_purge();
        assert!(!controller.purge_armed(), "arming is a no-op while purging");
        let purged = controller.apply_purge(epoch, Ok(1));
        assert_eq!(purged, Some(true));
        assert!(!controller.purging());
        assert!(controller.items().is_empty());
        assert_eq!(controller.total(), 0);
        assert!(!controller.form_open());
    }

    #[test]
    fn draft_validation_and_tag_parsing_match_gateway_rules() {
        assert_eq!(
            parse_tags(" food, #Drink, drink ,, 饮料\nfood "),
            vec!["food", "Drink", "饮料"]
        );
        assert!(parse_tags(" , , ").is_empty());

        assert!(matches!(
            validate_content("   "),
            Err(DraftProblem::ContentRequired)
        ));
        let long = "x".repeat(MEMORY_CONTENT_MAX_CHARS + 1);
        assert!(matches!(
            validate_content(&long),
            Err(DraftProblem::ContentTooLong)
        ));
        let boundary = "y".repeat(MEMORY_CONTENT_MAX_CHARS);
        assert_eq!(
            validate_content(&format!("  {boundary}  ")).unwrap(),
            boundary
        );

        // 用户级：给出会话 id 也会被忽略（不会把会话绑到用户级条目上）。
        let request = build_create_request(
            "  content  ",
            MemoryKind::Fact,
            MemoryScope::User,
            "  sess_ignored ",
            "a, b",
        )
        .expect("valid");
        assert_eq!(request.content, "content");
        assert_eq!(request.kind, MemoryKind::Fact);
        assert_eq!(request.scope, MemoryScope::User);
        assert!(request.session_id.is_none());
        assert_eq!(request.tags, vec!["a", "b"]);

        // 会话级：必须有 session id；空白被 trim。
        let missing = build_create_request("c", MemoryKind::Note, MemoryScope::Session, "   ", "");
        assert_eq!(missing, Err(DraftProblem::SessionRequired));
        let request = build_create_request(
            "c",
            MemoryKind::Summary,
            MemoryScope::Session,
            "  sess_1 ",
            "",
        )
        .unwrap();
        assert_eq!(request.session_id.as_deref(), Some("sess_1"));
        assert!(request.tags.is_empty());

        // 标签数量 / 长度上限（去重后仍超限才报错）。
        let too_many = (0..(MEMORY_MAX_TAGS + 1))
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(
            build_create_request("c", MemoryKind::Note, MemoryScope::User, "", &too_many),
            Err(DraftProblem::TooManyTags)
        );
        let duplicate_many = (0..20).map(|_| "same").collect::<Vec<_>>().join(",");
        assert!(
            build_create_request(
                "c",
                MemoryKind::Note,
                MemoryScope::User,
                "",
                &duplicate_many
            )
            .is_ok()
        );
        let long_tag = "t".repeat(MEMORY_TAG_MAX_CHARS + 1);
        assert_eq!(
            build_create_request("c", MemoryKind::Note, MemoryScope::User, "", &long_tag),
            Err(DraftProblem::TagTooLong)
        );
        assert!(
            build_create_request(
                "c",
                MemoryKind::Note,
                MemoryScope::User,
                "",
                &"t".repeat(MEMORY_TAG_MAX_CHARS)
            )
            .is_ok()
        );
        // 控制字符会被网关/store 拒绝；本地必须提前拦截，不能把不可持久化的标签发出去。
        assert_eq!(
            build_create_request(
                "c",
                MemoryKind::Note,
                MemoryScope::User,
                "",
                "ok,\u{0007}bad"
            ),
            Err(DraftProblem::TagInvalid)
        );

        // 用户级忽略遗留的长会话输入；会话级只要求非空，长度/归属交给网关最终校验。
        let long_session = "s".repeat(2000);
        assert!(
            build_create_request("c", MemoryKind::Note, MemoryScope::User, &long_session, "")
                .is_ok()
        );
        let request = build_create_request(
            "c",
            MemoryKind::Note,
            MemoryScope::Session,
            &long_session,
            "",
        )
        .expect("不臆造 client 未导出的会话上限，交给网关校验");
        assert_eq!(request.session_id.as_deref(), Some(long_session.as_str()));

        // 更新请求总是携带内容 / 种类 / 标签；空标签串表示清空。
        let update = build_update_request("  new content ", MemoryKind::Preference, "  ")
            .expect("valid update");
        assert_eq!(update.content.as_deref(), Some("new content"));
        assert_eq!(update.kind, Some(MemoryKind::Preference));
        assert_eq!(update.tags, Some(Vec::new()));
        assert_eq!(
            build_update_request("   ", MemoryKind::Fact, ""),
            Err(DraftProblem::ContentRequired)
        );
    }

    #[test]
    fn failure_mapping_and_copy_cover_every_state() {
        assert_eq!(
            MemoryFailure::from_client_error(&ClientError::Unauthenticated("x".to_owned())),
            MemoryFailure::Unauthenticated
        );
        for (status, expected) in [
            (400, MemoryFailure::InvalidInput),
            (401, MemoryFailure::Unauthenticated),
            (403, MemoryFailure::Forbidden),
            (404, MemoryFailure::NotFound),
            (413, MemoryFailure::InvalidInput),
            (500, MemoryFailure::Storage),
            (503, MemoryFailure::Storage),
            (409, MemoryFailure::Other),
        ] {
            let error = ClientError::HttpStatus {
                status,
                code: None,
                message: None,
            };
            assert_eq!(
                MemoryFailure::from_client_error(&error),
                expected,
                "status {status}"
            );
        }
        assert_eq!(
            MemoryFailure::from_client_error(&ClientError::Unsupported("x".to_owned())),
            MemoryFailure::Unsupported
        );
        assert_eq!(
            MemoryFailure::from_client_error(&ClientError::InvalidResponse("x".to_owned())),
            MemoryFailure::Other
        );
        // 三语表中每种失败都有标题与正文，且内容不是占位符。
        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            let text = memory_text(lang);
            assert!(!text.subtitle.is_empty());
            for failure in [
                MemoryFailure::Unauthenticated,
                MemoryFailure::Forbidden,
                MemoryFailure::InvalidInput,
                MemoryFailure::NotFound,
                MemoryFailure::Unsupported,
                MemoryFailure::Storage,
                MemoryFailure::Other,
            ] {
                let (title, body) = failure_copy(text, failure);
                assert!(!title.is_empty() && !body.is_empty());
            }
            for problem in [
                DraftProblem::ContentRequired,
                DraftProblem::ContentTooLong,
                DraftProblem::TooManyTags,
                DraftProblem::TagTooLong,
                DraftProblem::TagInvalid,
                DraftProblem::SessionRequired,
            ] {
                assert!(!problem_text(lang, problem).is_empty());
            }
        }
        // 搜索相关文案明确声明是关键词检索而不是语义检索（英文表）。
        let text = memory_text(Lang::EnUs);
        assert!(text.search_hint.contains("Keyword search"));
        assert!(text.search_hint.contains("not semantic search"));
        let text = memory_text(Lang::ZhCn);
        assert!(text.search_hint.contains("关键词检索"));
        assert!(text.subtitle.contains("不是语义检索"));
    }

    #[test]
    fn fake_source_drives_real_page_actions() {
        block_on(async {
            let source = FakeSource::new();
            source.push_list(Ok(page(&[("m1", "one"), ("m2", "two")], 2)));
            source
                .creates
                .lock()
                .unwrap()
                .push_back(Ok(item("m3", "created")));
            source
                .updates
                .lock()
                .unwrap()
                .push_back(Ok(item("m1", "updated")));
            source.deletes.lock().unwrap().push_back(Ok(()));
            source.purges.lock().unwrap().push_back(Ok(2));
            let mut controller = MemoryController::new(source.clone());

            // 与页面 start_refresh 相同的取数路径：先解析用户，再真实列表请求。
            let generation = controller.begin_refresh();
            let query = controller.query(0);
            let result = load_page(source.as_ref(), query.clone()).await;
            controller.apply_list(generation, 0, result);
            assert_eq!(controller.items().len(), 2);
            assert_eq!(source.queries.lock().unwrap().as_slice(), &[query]);

            // 创建：页面构造请求 → 数据源 → apply_save。
            assert!(controller.open_create());
            let request =
                build_create_request("created", MemoryKind::Note, MemoryScope::User, "", "tag")
                    .unwrap();
            let expected = request.clone();
            let epoch = controller.begin_save().unwrap();
            let result = source
                .create_memory(request)
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            assert_eq!(controller.apply_save(epoch, result), Some(true));
            assert_eq!(source.creates_seen.lock().unwrap().as_slice(), &[expected]);
            assert_eq!(controller.items()[0].id, "m3");

            // 编辑：打开编辑器 → 更新请求 → apply_save 替换条目。
            assert!(controller.open_edit(&item("m1", "one")));
            let request = build_update_request("updated", MemoryKind::Fact, "").unwrap();
            let epoch = controller.begin_save().unwrap();
            let result = source
                .update_memory("m1".to_owned(), request)
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            assert_eq!(controller.apply_save(epoch, result), Some(true));
            assert_eq!(
                controller
                    .items()
                    .iter()
                    .find(|i| i.id == "m1")
                    .unwrap()
                    .content,
                "updated"
            );
            assert_eq!(source.updates_seen.lock().unwrap()[0].0, "m1");

            // 删除：真实数据源删除后列表移除。
            let epoch = controller.begin_delete("m2").unwrap();
            let result = source
                .delete_memory("m2".to_owned())
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            assert_eq!(controller.apply_delete(epoch, "m2", result), Some(true));
            assert!(controller.items().iter().all(|item| item.id != "m2"));

            // 清空：数据源返回真实删除行数；列表清空。
            controller.arm_purge();
            let epoch = controller.begin_purge().unwrap();
            let result = source
                .purge_memories(MemoryPurgeRequest::all())
                .await
                .map_err(|error| MemoryFailure::from_client_error(&error));
            assert_eq!(controller.apply_purge(epoch, result), Some(true));
            assert!(controller.items().is_empty());
            assert_eq!(source.purges_seen.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn failed_user_resolution_surfaces_unauthenticated() {
        block_on(async {
            let mut fake = FakeSource::new();
            Arc::get_mut(&mut fake).expect("sole owner").user =
                Err(ClientError::Unauthenticated("expired".to_owned()));
            let source = fake;
            let mut controller = MemoryController::new(source.clone());
            let generation = controller.begin_refresh();
            let query = controller.query(0);
            let result = load_page(source.as_ref(), query).await;
            assert_eq!(result, Err(MemoryFailure::Unauthenticated));
            controller.apply_list(generation, 0, result);
            assert_eq!(
                controller.phase(),
                MemoryLoad::Failed(MemoryFailure::Unauthenticated)
            );
            assert!(
                source.queries.lock().unwrap().is_empty(),
                "no list request before auth"
            );
        });
    }
}
