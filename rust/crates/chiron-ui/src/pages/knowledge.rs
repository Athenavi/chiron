//! DSH 风格 Knowledge 页面（独立 GPUI 实体 + 无窗口状态控制器）。
//!
//! 本模块只依赖 `chiron-client` 的公开 API 与 `crate::components` / `dsh_theme` /
//! `dsh_tokens`，**不引用** `AppShell` 或 `shell::*` 的私有状态，桌面与 wasm 共用。
//!
//! 真实能力（本切片）：
//! - 知识库：列表、分页加载更多、选择、创建、重命名、删除（确认后级联其文档）；
//! - 文档：列表 / 分页、按标题与正文的关键词检索（真实 `GET /v1/knowledge/search`，带来源
//!   片段）、新建（UTF-8 纯文本或 Markdown）、查看、编辑并真实保存、删除（确认）；
//! - 分块摄取：对已保存正文真实调用 `POST /v1/knowledge/documents/{id}/ingest`，展示 job
//!   状态 / 进度 / 错误并支持重试；分页查看已落库 chunks（chunkIndex、heading、偏移、预览）；
//! - chunk 检索：`POST /v1/knowledge/search` 的 `keyword` / `chunk` / `hybrid` 模式，展示
//!   标题、chunkIndex、snippet、score / rank / backend、offset，点击结果打开对应文档；
//! - 加载 / 空 / 错误 / 未认证 / 重试状态；写入中禁用重复提交；401 通过
//!   [`KnowledgeEvent::Unauthenticated`] 通知宿主清理会话并切到登录页。
//!
//! 明确**未提供**：附件上传、PDF / Office 解析、crawler、embedding、向量 / 语义检索、
//! LLM 抽取、引用生成、权限分享 / 协作；页面不显示这些按钮，也不把 keyword / chunk /
//! hybrid 检索称为语义检索。正文查看显示 Markdown 原文（没有 Markdown 渲染器），页面明确标注。
//!
//! # Shell 接入
//!
//! ```ignore
//! let page = cx.new(|cx| KnowledgePage::new(client.clone(), theme, lang));
//! let _sub = cx.subscribe(&page, |_shell: &mut AppShell, _page, event: &KnowledgeEvent, cx| {
//!     if matches!(event, KnowledgeEvent::Unauthenticated) {
//!         // 真实 401：清理 shell 的会话 UI 并切换到登录页。
//!     }
//!     cx.notify();
//! });
//! // 渲染：.child(page.clone())
//! // 主题/语言变化：page.update(cx, |page, cx| { page.set_theme(theme); page.set_lang(lang); cx.notify(); });
//! ```
//!
//! 页面首次渲染自动加载知识库；`configure` 之外不需要宿主提供数据。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    AVAILABLE_KNOWLEDGE_FORMATS, ChironClient, ClientError, CreateKnowledgeBaseRequest,
    CreateKnowledgeDocumentRequest, KNOWLEDGE_DEFAULT_PAGE_LIMIT, KNOWLEDGE_DESCRIPTION_MAX_CHARS,
    KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES, KNOWLEDGE_FORMAT_MARKDOWN, KNOWLEDGE_NAME_MAX_CHARS,
    KNOWLEDGE_SOURCE_MAX_CHARS, KNOWLEDGE_TAG_MAX_CHARS, KNOWLEDGE_TAGS_MAX_COUNT,
    KNOWLEDGE_TITLE_MAX_CHARS, KnowledgeBase, KnowledgeBasePage, KnowledgeChunk,
    KnowledgeChunkPage, KnowledgeChunkSearchHit, KnowledgeChunkSearchPage,
    KnowledgeChunkSearchQuery, KnowledgeDocument, KnowledgeDocumentPage, KnowledgeDocumentSummary,
    KnowledgeIngestJob, KnowledgeSearchMode, KnowledgeSearchPage, KnowledgeSearchQuery,
    TransportErrorKind, UpdateKnowledgeDocumentRequest,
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
use crate::dsh_theme::{DshPalette as Palette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_SPACE_4, DSH_SPACE_6,
    DSH_SPACE_8, DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_20, DSH_SPACE_24,
    DSH_SPACE_32, DSH_TYPE_BASE_16_STRONG, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_MICRO, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// 页面内容列最大宽度（与其它 DSH 页面一致的 960px 容器）。
const KNOWLEDGE_CONTENT_WIDTH: f32 = 960.0;
/// 左侧知识库栏宽度。
const KNOWLEDGE_SIDEBAR_WIDTH: f32 = 264.0;
/// 空 / 错误状态卡片里的图标容器直径。
const KNOWLEDGE_STATE_ICON_SIZE: f32 = 40.0;

// ---------------------------------------------------------------------------
// 异步数据源与错误
// ---------------------------------------------------------------------------

/// 页面异步 future：native 需要 `Send`（与 `ChironClient` 的 `async_trait` 一致），
/// wasm 不需要。
#[cfg(not(target_arch = "wasm32"))]
pub type KnowledgeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// wasm 版本（不要求 `Send`）。
#[cfg(target_arch = "wasm32")]
pub type KnowledgeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// 页面真正需要的知识库操作集合；[`ClientKnowledgeSource`] 用真实 `ChironClient` 实现，
/// 测试注入最小 fake。每个方法返回 client 原始结果，错误分类在控制器里统一完成。
pub trait KnowledgeSource: Send + Sync {
    /// 分页列出知识库。
    fn list_bases(
        &self,
        limit: u32,
        offset: u32,
        search: Option<String>,
    ) -> KnowledgeFuture<'_, Result<KnowledgeBasePage, ClientError>>;
    /// 创建知识库。
    fn create_base(
        &self,
        request: CreateKnowledgeBaseRequest,
    ) -> KnowledgeFuture<'_, Result<KnowledgeBase, ClientError>>;
    /// 重命名知识库。
    fn rename_base(
        &self,
        kb_id: String,
        name: String,
    ) -> KnowledgeFuture<'_, Result<KnowledgeBase, ClientError>>;
    /// 删除知识库（服务端级联其文档）。
    fn delete_base(&self, kb_id: String) -> KnowledgeFuture<'_, Result<(), ClientError>>;
    /// 分页列出某知识库下的文档摘要。
    fn list_documents(
        &self,
        kb_id: String,
        limit: u32,
        offset: u32,
        search: Option<String>,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocumentPage, ClientError>>;
    /// 创建文档。
    fn create_document(
        &self,
        kb_id: String,
        request: CreateKnowledgeDocumentRequest,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>>;
    /// 读取完整文档。
    fn get_document(
        &self,
        kb_id: String,
        doc_id: String,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>>;
    /// 局部更新文档。
    fn update_document(
        &self,
        kb_id: String,
        doc_id: String,
        update: UpdateKnowledgeDocumentRequest,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>>;
    /// 删除文档。
    fn delete_document(
        &self,
        kb_id: String,
        doc_id: String,
    ) -> KnowledgeFuture<'_, Result<(), ClientError>>;
    /// 真实关键词检索。
    fn search(
        &self,
        query: KnowledgeSearchQuery,
    ) -> KnowledgeFuture<'_, Result<KnowledgeSearchPage, ClientError>>;
    /// 对一篇文档触发 / 重试真实摄取；`None` 字段表示只重建当前已保存正文。
    fn ingest_document(
        &self,
        doc_id: String,
        content: Option<String>,
        format: Option<String>,
        filename: Option<String>,
    ) -> KnowledgeFuture<'_, Result<KnowledgeIngestJob, ClientError>> {
        let _ = (doc_id, content, format, filename);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "knowledge document ingestion is not supported by this client implementation"
                    .to_owned(),
            ))
        })
    }
    /// 读取一篇文档最近一次摄取任务；未摄取时服务端返回 404。
    fn latest_ingest_job(
        &self,
        doc_id: String,
    ) -> KnowledgeFuture<'_, Result<KnowledgeIngestJob, ClientError>> {
        let _ = doc_id;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "knowledge ingest job reads are not supported by this client implementation"
                    .to_owned(),
            ))
        })
    }
    /// 分页读取一篇文档已落库的 chunks。
    fn list_document_chunks(
        &self,
        doc_id: String,
        limit: u32,
        offset: u32,
    ) -> KnowledgeFuture<'_, Result<KnowledgeChunkPage, ClientError>> {
        let _ = (doc_id, limit, offset);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "knowledge chunk listing is not supported by this client implementation".to_owned(),
            ))
        })
    }
    /// chunk 级真实检索（keyword / chunk / hybrid）。
    fn search_knowledge_chunks(
        &self,
        query: KnowledgeChunkSearchQuery,
    ) -> KnowledgeFuture<'_, Result<KnowledgeChunkSearchPage, ClientError>> {
        let _ = query;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "chunk-level knowledge search is not supported by this client implementation"
                    .to_owned(),
            ))
        })
    }
}

/// 用真实 [`ChironClient`] 实现 [`KnowledgeSource`] 的生产适配器。
pub struct ClientKnowledgeSource {
    client: Arc<dyn ChironClient>,
}

impl ClientKnowledgeSource {
    /// 包装真实客户端；不缓存数据、不持有令牌副本。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl KnowledgeSource for ClientKnowledgeSource {
    fn list_bases(
        &self,
        limit: u32,
        offset: u32,
        search: Option<String>,
    ) -> KnowledgeFuture<'_, Result<KnowledgeBasePage, ClientError>> {
        Box::pin(async move {
            self.client
                .list_knowledge_bases(limit, offset, search.as_deref())
                .await
        })
    }

    fn create_base(
        &self,
        request: CreateKnowledgeBaseRequest,
    ) -> KnowledgeFuture<'_, Result<KnowledgeBase, ClientError>> {
        Box::pin(async move { self.client.create_knowledge_base(&request).await })
    }

    fn rename_base(
        &self,
        kb_id: String,
        name: String,
    ) -> KnowledgeFuture<'_, Result<KnowledgeBase, ClientError>> {
        Box::pin(async move { self.client.rename_knowledge_base(&kb_id, &name).await })
    }

    fn delete_base(&self, kb_id: String) -> KnowledgeFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.delete_knowledge_base(&kb_id).await })
    }

    fn list_documents(
        &self,
        kb_id: String,
        limit: u32,
        offset: u32,
        search: Option<String>,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocumentPage, ClientError>> {
        Box::pin(async move {
            self.client
                .list_knowledge_documents(&kb_id, limit, offset, search.as_deref())
                .await
        })
    }

    fn create_document(
        &self,
        kb_id: String,
        request: CreateKnowledgeDocumentRequest,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>> {
        Box::pin(async move {
            self.client
                .create_knowledge_document(&kb_id, &request)
                .await
        })
    }

    fn get_document(
        &self,
        kb_id: String,
        doc_id: String,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>> {
        Box::pin(async move { self.client.get_knowledge_document(&kb_id, &doc_id).await })
    }

    fn update_document(
        &self,
        kb_id: String,
        doc_id: String,
        update: UpdateKnowledgeDocumentRequest,
    ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>> {
        Box::pin(async move {
            self.client
                .update_knowledge_document(&kb_id, &doc_id, &update)
                .await
        })
    }

    fn delete_document(
        &self,
        kb_id: String,
        doc_id: String,
    ) -> KnowledgeFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.delete_knowledge_document(&kb_id, &doc_id).await })
    }

    fn search(
        &self,
        query: KnowledgeSearchQuery,
    ) -> KnowledgeFuture<'_, Result<KnowledgeSearchPage, ClientError>> {
        Box::pin(async move { self.client.search_knowledge(&query).await })
    }

    fn ingest_document(
        &self,
        doc_id: String,
        content: Option<String>,
        format: Option<String>,
        filename: Option<String>,
    ) -> KnowledgeFuture<'_, Result<KnowledgeIngestJob, ClientError>> {
        Box::pin(async move {
            self.client
                .ingest_document(
                    &doc_id,
                    content.as_deref(),
                    format.as_deref(),
                    filename.as_deref(),
                )
                .await
        })
    }

    fn latest_ingest_job(
        &self,
        doc_id: String,
    ) -> KnowledgeFuture<'_, Result<KnowledgeIngestJob, ClientError>> {
        Box::pin(async move { self.client.get_latest_ingest_job(&doc_id).await })
    }

    fn list_document_chunks(
        &self,
        doc_id: String,
        limit: u32,
        offset: u32,
    ) -> KnowledgeFuture<'_, Result<KnowledgeChunkPage, ClientError>> {
        Box::pin(async move {
            self.client
                .list_document_chunks(&doc_id, limit, offset)
                .await
        })
    }

    fn search_knowledge_chunks(
        &self,
        query: KnowledgeChunkSearchQuery,
    ) -> KnowledgeFuture<'_, Result<KnowledgeChunkSearchPage, ClientError>> {
        Box::pin(async move { self.client.search_knowledge_chunks(&query).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientKnowledgeSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

/// 页面可展示的错误类别（不保存客户端原始错误文案、错误码或令牌）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeErrorKind {
    /// 输入未通过本地校验。
    Validation,
    /// 客户端配置错误。
    Configuration,
    /// 网络 / 连接错误。
    Network,
    /// 请求超时。
    Timeout,
    /// 未登录、会话失效或服务器 401。
    Unauthenticated,
    /// 服务器 403（当前角色缺少 `chat:read` / `chat:write`）。
    Forbidden,
    /// 服务器 404（不存在或不属于当前用户）。
    NotFound,
    /// 服务器 415（只接受 UTF-8 text / markdown / json；PDF / Office 等二进制不解析）。
    UnsupportedMediaType,
    /// 服务器 429。
    RateLimited,
    /// 服务器 5xx。
    Server,
    /// 其它非成功 HTTP 状态。
    Http,
    /// 响应体超过客户端上限。
    ResponseTooLarge,
    /// 成功状态码但响应不符合契约。
    InvalidResponse,
    /// 当前客户端实现不支持该操作。
    Unsupported,
}

/// 脱敏后的错误分类（不含任何原始消息文本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnowledgeError {
    /// 错误类别。
    pub kind: KnowledgeErrorKind,
    /// 仅 HTTP 错误保留的状态码。
    pub status: Option<u16>,
}

impl KnowledgeError {
    /// 把 `ClientError` 归类，丢弃原始消息。
    pub fn from_client(error: &ClientError) -> Self {
        let (kind, status) = match error {
            ClientError::Config(_) => (KnowledgeErrorKind::Configuration, None),
            ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            } => (KnowledgeErrorKind::Timeout, None),
            ClientError::Transport { .. } => (KnowledgeErrorKind::Network, None),
            ClientError::HttpStatus { status, .. } => {
                let kind = match status {
                    401 => KnowledgeErrorKind::Unauthenticated,
                    403 => KnowledgeErrorKind::Forbidden,
                    404 => KnowledgeErrorKind::NotFound,
                    415 => KnowledgeErrorKind::UnsupportedMediaType,
                    429 => KnowledgeErrorKind::RateLimited,
                    500..=599 => KnowledgeErrorKind::Server,
                    _ => KnowledgeErrorKind::Http,
                };
                (kind, Some(*status))
            }
            ClientError::ResponseTooLarge { .. } => (KnowledgeErrorKind::ResponseTooLarge, None),
            ClientError::InvalidResponse(_) => (KnowledgeErrorKind::InvalidResponse, None),
            ClientError::Unauthenticated(_) => (KnowledgeErrorKind::Unauthenticated, None),
            ClientError::Unsupported(_) => (KnowledgeErrorKind::Unsupported, None),
        };
        Self { kind, status }
    }

    /// 是否表示当前会话不可用（需要宿主切到登录页）。
    pub fn is_unauthenticated(&self) -> bool {
        self.kind == KnowledgeErrorKind::Unauthenticated
    }
}

/// 表单本地校验的失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeValidation {
    /// 知识库名称为空、超长或含 NUL。
    BaseName,
    /// 知识库描述超长或含 NUL。
    BaseDescription,
    /// 文档标题为空、超长或含 NUL。
    EditorTitle,
    /// 文档正文为空或含 NUL。
    EditorContent,
    /// 文档正文超过 32 KiB。
    EditorContentTooLong,
    /// 来源标签超长或含 NUL。
    EditorSource,
    /// 标签超过 8 个、单个超过 32 字符或含 NUL。
    EditorTags,
    /// 已有写入 / 删除等操作在进行中。
    Busy,
}

/// 表单错误：本地校验或真实客户端错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeFormError {
    /// 本地校验失败（没有发出请求）。
    Validation(KnowledgeValidation),
    /// 真实请求失败（已脱敏）。
    Client(KnowledgeError),
}

impl KnowledgeFormError {
    /// 是否应通知宿主当前会话失效。
    pub fn is_unauthenticated(&self) -> bool {
        matches!(self, Self::Client(error) if error.is_unauthenticated())
    }
}

/// 加载、写入或删除等远程结果的阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgePhase<T> {
    /// 尚未开始。
    Idle,
    /// 请求进行中。
    Loading,
    /// 成功并持有服务端真实数据。
    Ready(T),
    /// 失败（已脱敏）。
    Failed(KnowledgeError),
}

impl<T> KnowledgePhase<T> {
    /// 是否处于加载中。
    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }

    /// 是否已就绪。
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    /// 失败时的错误。
    pub fn error(&self) -> Option<&KnowledgeError> {
        match self {
            Self::Failed(error) => Some(error),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// 页面事件与副作用
// ---------------------------------------------------------------------------

/// 页面通过 GPUI `EventEmitter` 发给宿主的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeEvent {
    /// 某个真实请求返回 401 / 本地无令牌：宿主应清理会话 UI 并进入登录流程。
    Unauthenticated,
    /// 当前选中的知识库或文档发生变化（供宿主持久化或恢复，可选处理）。
    SelectionChanged {
        /// 选中的知识库 id。
        base_id: Option<String>,
        /// 选中的文档 id。
        document_id: Option<String>,
    },
}

/// 控制器完成一次异步结果后交给页面的副作用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnowledgeEffects {
    /// 需要重新加载知识库列表（当前没有页面直接产生它，保留给宿主扩展）。
    pub reload_bases: bool,
    /// 需要重新加载当前文档列表 / 当前检索。
    pub reload_documents: bool,
    /// 需要重新读取当前打开的文档。
    pub reload_document: bool,
    /// 需要重新读取当前文档的 chunks。
    pub reload_chunks: bool,
    /// 需要重新读取当前文档最近一次摄取任务。
    pub reload_ingest_job: bool,
    /// 需要发给宿主的事件。
    pub events: Vec<KnowledgeEvent>,
}

impl KnowledgeEffects {
    fn with_error_event(mut self, error: &KnowledgeError) -> Self {
        if error.is_unauthenticated() {
            self.events.push(KnowledgeEvent::Unauthenticated);
        }
        self
    }
}

/// 一次知识库列表加载的票据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeListLoad {
    /// 请求票据；过期结果会被忽略。
    pub ticket: u64,
    /// 每页条数。
    pub limit: u32,
    /// 偏移量。
    pub offset: u32,
    /// 是否追加到现有列表。
    pub append: bool,
}

/// 一次文档列表加载的票据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeListRequest {
    /// 请求票据。
    pub ticket: u64,
    /// 知识库 id。
    pub kb_id: String,
    /// 每页条数。
    pub limit: u32,
    /// 偏移量。
    pub offset: u32,
    /// 是否追加。
    pub append: bool,
}

/// 一次关键词检索请求的票据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeSearchRequest {
    /// 请求票据。
    pub ticket: u64,
    /// 完整检索查询（含分页与知识库范围）。
    pub query: KnowledgeSearchQuery,
    /// 是否追加。
    pub append: bool,
}

/// 文档区域一次加载的目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeDocumentLoad {
    /// 普通列表（无检索词）。
    List(KnowledgeListRequest),
    /// 旧文档级关键词检索。
    Search(KnowledgeSearchRequest),
    /// chunk 级检索（keyword / chunk / hybrid）。
    ChunkSearch(KnowledgeChunkSearchRequest),
}

/// 当前检索状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeSearchState {
    /// 当前生效的查询词（trim 后）。
    pub query: String,
    /// 加载阶段。
    pub phase: KnowledgePhase<KnowledgeSearchPage>,
    ticket: Option<u64>,
}

/// 一次 chunk 级检索请求的票据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeChunkSearchRequest {
    /// 请求票据。
    pub ticket: u64,
    /// 完整 chunk 检索查询。
    pub query: KnowledgeChunkSearchQuery,
    /// 是否追加到已加载结果。
    pub append: bool,
}

/// 当前 chunk 检索状态。
#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeChunkSearchState {
    /// 服务端规范化后的查询词。
    pub query: String,
    /// 当前检索模式。
    pub mode: KnowledgeSearchMode,
    /// 加载阶段。
    pub phase: KnowledgePhase<KnowledgeChunkSearchPage>,
    ticket: Option<u64>,
}

/// 一次 chunk 分页读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeChunkLoad {
    /// 请求票据。
    pub ticket: u64,
    /// 文档 id。
    pub doc_id: String,
    /// 每页条数。
    pub limit: u32,
    /// 偏移量。
    pub offset: u32,
}

/// 一次最近摄取任务读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeIngestJobRequest {
    /// 请求票据。
    pub ticket: u64,
    /// 文档 id。
    pub doc_id: String,
}

/// 一次真实摄取（或重试）的票据与目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeIngestPlan {
    /// 请求票据。
    pub ticket: u64,
    /// 目标文档 id。
    pub doc_id: String,
}

/// 一次文档读取的票据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeDocumentRequest {
    /// 请求票据。
    pub ticket: u64,
    /// 知识库 id。
    pub kb_id: String,
    /// 文档 id。
    pub doc_id: String,
}

/// 编辑器的模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnowledgeEditorMode {
    /// 在选中知识库下新建文档。
    Create,
    /// 编辑当前打开的文档。
    Edit,
}

/// 当前编辑器的非文本状态（文本字段由 GPUI 输入实体持有）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeEditor {
    /// 新建或编辑。
    pub mode: KnowledgeEditorMode,
    /// 编辑时的文档 id。
    pub doc_id: Option<String>,
    /// 当前选择的格式。
    pub format: String,
    /// 上一次保存失败的本地 / 客户端错误。
    pub error: Option<KnowledgeFormError>,
}

/// 编辑器文本输入（由页面从真实输入框读取）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnowledgeEditorInput {
    /// 标题原文。
    pub title: String,
    /// 正文原文。
    pub content: String,
    /// 来源原文。
    pub source: String,
    /// 逗号分隔的标签原文。
    pub tags: String,
}

/// 保存编辑器的真实请求计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeSaveRequest {
    /// 新建文档。
    Create {
        /// 目标知识库。
        kb_id: String,
        /// 创建请求。
        request: CreateKnowledgeDocumentRequest,
    },
    /// 更新文档（发送全部可编辑字段）。
    Update {
        /// 目标知识库。
        kb_id: String,
        /// 目标文档。
        doc_id: String,
        /// 更新请求。
        request: UpdateKnowledgeDocumentRequest,
    },
}

/// 一次保存的票据与请求。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeSavePlan {
    /// 请求票据。
    pub ticket: u64,
    /// 实际要发送的请求。
    pub request: KnowledgeSaveRequest,
}

/// 创建知识库的计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeCreateBasePlan {
    /// 请求票据。
    pub ticket: u64,
    /// 创建请求。
    pub request: CreateKnowledgeBaseRequest,
}

/// 重命名知识库的计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeRenamePlan {
    /// 请求票据。
    pub ticket: u64,
    /// 目标知识库。
    pub kb_id: String,
    /// 新名称（trim 后）。
    pub name: String,
}

/// 删除确认的目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KnowledgeDeleteTarget {
    /// 删除整个知识库（级联其文档）。
    Base {
        /// 知识库 id。
        kb_id: String,
        /// 知识库名称（用于确认文案）。
        name: String,
    },
    /// 删除一篇文档。
    Document {
        /// 所属知识库 id。
        kb_id: String,
        /// 文档 id。
        doc_id: String,
        /// 文档标题（用于确认文案）。
        title: String,
    },
}

/// 一次删除的票据与目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeDeletePlan {
    /// 请求票据。
    pub ticket: u64,
    /// 删除目标。
    pub target: KnowledgeDeleteTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KnowledgeRename {
    kb_id: String,
    error: Option<KnowledgeFormError>,
}

// ---------------------------------------------------------------------------
// 状态控制器（无 GPUI 依赖，可在无窗口测试中直接驱动）
// ---------------------------------------------------------------------------

/// Knowledge 页面的纯状态控制器：所有异步结果都通过 `begin_*` 拿票据、`finish_*`
/// 回填的方式进入，过期票据的结果被丢弃。它从不伪造服务端结果，也不会把错误当作成功。
pub struct KnowledgeController {
    source: Arc<dyn KnowledgeSource>,
    next_ticket: u64,
    bases: KnowledgePhase<KnowledgeBasePage>,
    bases_ticket: Option<u64>,
    selected_base: Option<String>,
    documents: KnowledgePhase<KnowledgeDocumentPage>,
    documents_ticket: Option<u64>,
    documents_search: String,
    search_mode: Option<KnowledgeSearchMode>,
    search_state: Option<KnowledgeSearchState>,
    chunk_search_state: Option<KnowledgeChunkSearchState>,
    selected_document: Option<String>,
    document: KnowledgePhase<KnowledgeDocument>,
    document_ticket: Option<u64>,
    ingest_job: KnowledgePhase<Option<KnowledgeIngestJob>>,
    ingest_job_ticket: Option<u64>,
    chunks: KnowledgePhase<KnowledgeChunkPage>,
    chunks_ticket: Option<u64>,
    ingesting_doc: Option<String>,
    ingest_error: Option<KnowledgeError>,
    editor: Option<KnowledgeEditor>,
    editor_save_target: Option<(String, Option<String>)>,
    mutation_ticket: Option<u64>,
    renaming: Option<KnowledgeRename>,
    create_base_error: Option<KnowledgeFormError>,
    deleting: Option<KnowledgeDeleteTarget>,
    delete_error: Option<KnowledgeError>,
    action_error: Option<KnowledgeError>,
}

impl KnowledgeController {
    /// 用任意 [`KnowledgeSource`] 创建控制器。
    pub fn new(source: Arc<dyn KnowledgeSource>) -> Self {
        Self {
            source,
            next_ticket: 0,
            bases: KnowledgePhase::Idle,
            bases_ticket: None,
            selected_base: None,
            documents: KnowledgePhase::Idle,
            documents_ticket: None,
            documents_search: String::new(),
            search_mode: None,
            search_state: None,
            chunk_search_state: None,
            selected_document: None,
            document: KnowledgePhase::Idle,
            document_ticket: None,
            ingest_job: KnowledgePhase::Idle,
            ingest_job_ticket: None,
            chunks: KnowledgePhase::Idle,
            chunks_ticket: None,
            ingesting_doc: None,
            ingest_error: None,
            editor: None,
            editor_save_target: None,
            mutation_ticket: None,
            renaming: None,
            create_base_error: None,
            deleting: None,
            delete_error: None,
            action_error: None,
        }
    }

    /// 数据源。
    pub fn source(&self) -> &Arc<dyn KnowledgeSource> {
        &self.source
    }

    /// 知识库列表阶段。
    pub fn bases(&self) -> &KnowledgePhase<KnowledgeBasePage> {
        &self.bases
    }

    /// 当前选中的知识库 id。
    pub fn selected_base(&self) -> Option<&str> {
        self.selected_base.as_deref()
    }

    /// 当前选中的知识库记录（仅在当前已加载页中查找）。
    pub fn selected_base_record(&self) -> Option<&KnowledgeBase> {
        let id = self.selected_base.as_deref()?;
        match &self.bases {
            KnowledgePhase::Ready(page) => page.items.iter().find(|base| base.id == id),
            _ => None,
        }
    }

    /// 文档列表阶段（无检索词时显示）。
    pub fn documents(&self) -> &KnowledgePhase<KnowledgeDocumentPage> {
        &self.documents
    }

    /// 当前检索输入文本（未 trim 的原样文本）。
    pub fn documents_search(&self) -> &str {
        &self.documents_search
    }

    /// 当前生效的检索状态（仅在输入非空且已发起检索后存在）。
    pub fn search_state(&self) -> Option<&KnowledgeSearchState> {
        self.search_state.as_ref()
    }

    /// 当前 chunk 检索模式；`None` 表示旧文档级检索（兼容保留）。
    pub fn search_mode(&self) -> Option<KnowledgeSearchMode> {
        self.search_mode
    }

    /// 当前 chunk 检索状态。
    pub fn chunk_search_state(&self) -> Option<&KnowledgeChunkSearchState> {
        self.chunk_search_state.as_ref()
    }

    /// 是否处于关键词检索模式（输入非空）。
    pub fn is_search_active(&self) -> bool {
        !self.documents_search.trim().is_empty()
    }

    /// 当前文档最近一次摄取任务（`Ready(None)` 表示从未摄取）。
    pub fn ingest_job(&self) -> &KnowledgePhase<Option<KnowledgeIngestJob>> {
        &self.ingest_job
    }

    /// 当前文档 chunks 分页状态。
    pub fn chunks(&self) -> &KnowledgePhase<KnowledgeChunkPage> {
        &self.chunks
    }

    /// 最近一次摄取动作的脱敏错误。
    pub fn ingest_error(&self) -> Option<&KnowledgeError> {
        self.ingest_error.as_ref()
    }

    /// 是否有真实摄取请求在途。
    pub fn is_ingesting(&self) -> bool {
        self.ingesting_doc.is_some()
    }

    /// 当前打开的文档阶段。
    pub fn document(&self) -> &KnowledgePhase<KnowledgeDocument> {
        &self.document
    }

    /// 当前选中的文档 id。
    pub fn selected_document(&self) -> Option<&str> {
        self.selected_document.as_deref()
    }

    /// 当前编辑器状态。
    pub fn editor(&self) -> Option<&KnowledgeEditor> {
        self.editor.as_ref()
    }

    /// 正在等待重命名的知识库 id。
    pub fn renaming_base(&self) -> Option<&str> {
        self.renaming.as_ref().map(|rename| rename.kb_id.as_str())
    }

    /// 重命名表单的错误。
    pub fn rename_error(&self) -> Option<&KnowledgeFormError> {
        self.renaming
            .as_ref()
            .and_then(|rename| rename.error.as_ref())
    }

    /// 正在确认的删除目标。
    pub fn deleting(&self) -> Option<&KnowledgeDeleteTarget> {
        self.deleting.as_ref()
    }

    /// 删除失败的客户端错误（确认框保持打开以便重试 / 取消）。
    pub fn delete_error(&self) -> Option<&KnowledgeError> {
        self.delete_error.as_ref()
    }

    /// 创建知识库表单的错误。
    pub fn create_base_error(&self) -> Option<&KnowledgeFormError> {
        self.create_base_error.as_ref()
    }

    /// 与具体表单无关的加载 / 刷新错误（保留现有列表时展示）。
    pub fn action_error(&self) -> Option<&KnowledgeError> {
        self.action_error.as_ref()
    }

    /// 是否有写入 / 删除 / 重命名 / 保存 / 摄取请求在途。
    pub fn is_mutating(&self) -> bool {
        self.mutation_ticket.is_some()
    }

    fn next_ticket(&mut self) -> u64 {
        self.next_ticket = self.next_ticket.wrapping_add(1);
        self.next_ticket
    }

    // ------------------------------------------------------------ 知识库列表

    /// 开始加载知识库列表。`append == true` 时只有在已有可用的下一页时返回票据；
    /// 否则从 offset 0 重新加载。返回 `None` 表示当前不能发起（无下一页或正在做的不是
    /// 可追加状态）。启用新票据会让旧请求结果失效。
    pub fn begin_load_bases(&mut self, append: bool) -> Option<KnowledgeListLoad> {
        let (append, offset) = if append {
            match &self.bases {
                KnowledgePhase::Ready(page) if page.has_more() => {
                    (true, page.offset.saturating_add(page.items.len() as u32))
                }
                _ => return None,
            }
        } else {
            (false, 0)
        };
        let ticket = self.next_ticket();
        self.bases_ticket = Some(ticket);
        if !append {
            self.bases = KnowledgePhase::Loading;
            self.action_error = None;
        }
        Some(KnowledgeListLoad {
            ticket,
            limit: KNOWLEDGE_DEFAULT_PAGE_LIMIT,
            offset,
            append,
        })
    }

    /// 回填知识库列表结果；`ticket` 已过期时忽略并返回默认副作用。
    pub fn finish_load_bases(
        &mut self,
        ticket: u64,
        load: &KnowledgeListLoad,
        result: Result<KnowledgeBasePage, ClientError>,
    ) -> KnowledgeEffects {
        if self.bases_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.bases_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(page) => {
                let merged = match (&self.bases, load.append) {
                    (KnowledgePhase::Ready(previous), true) => merge_base_page(previous, page),
                    _ => page,
                };
                self.bases = KnowledgePhase::Ready(merged);
                if !load.append {
                    let selection_changed = self.ensure_base_selection();
                    if selection_changed {
                        self.reset_document_area();
                        effects.reload_documents = self.selected_base.is_some();
                        effects.events.push(KnowledgeEvent::SelectionChanged {
                            base_id: self.selected_base.clone(),
                            document_id: None,
                        });
                    }
                }
                effects
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                if load.append && matches!(self.bases, KnowledgePhase::Ready(_)) {
                    self.action_error = Some(error);
                } else {
                    self.bases = KnowledgePhase::Failed(error);
                }
                effects.with_error_event(&error)
            }
        }
    }

    fn ensure_base_selection(&mut self) -> bool {
        let items = match &self.bases {
            KnowledgePhase::Ready(page) => page.items.clone(),
            _ => return false,
        };
        let exists = self
            .selected_base
            .as_ref()
            .is_some_and(|id| items.iter().any(|base| &base.id == id));
        if exists {
            return false;
        }
        let next = items.first().map(|base| base.id.clone());
        if self.selected_base == next {
            return false;
        }
        self.selected_base = next;
        true
    }

    /// 选择知识库（必须是当前已加载列表中的真实记录）。切换成功时重置文档区域并返回
    /// `true`；选择同一个或未知 id 返回 `false`。
    pub fn select_base(&mut self, kb_id: &str) -> bool {
        if self.selected_base.as_deref() == Some(kb_id) {
            return false;
        }
        let exists = matches!(&self.bases, KnowledgePhase::Ready(page) if page.items.iter().any(|base| base.id == kb_id));
        if !exists {
            return false;
        }
        self.selected_base = Some(kb_id.to_owned());
        self.reset_document_area();
        true
    }

    fn reset_document_area(&mut self) {
        self.documents = KnowledgePhase::Idle;
        self.documents_ticket = None;
        self.documents_search.clear();
        self.search_state = None;
        self.chunk_search_state = None;
        self.selected_document = None;
        self.document = KnowledgePhase::Idle;
        self.document_ticket = None;
        self.ingest_job = KnowledgePhase::Idle;
        self.ingest_job_ticket = None;
        self.chunks = KnowledgePhase::Idle;
        self.chunks_ticket = None;
        self.ingesting_doc = None;
        self.ingest_error = None;
        self.editor = None;
        self.editor_save_target = None;
        self.renaming = None;
        self.deleting = None;
        self.delete_error = None;
        self.action_error = None;
    }

    // ------------------------------------------------------------ 文档列表 / 检索

    /// 设置文档搜索输入。只更新文本，不自动发请求；页面随后调用 [`Self::begin_document_load`]
    /// 来开始列表或检索。返回文本是否变化。
    pub fn set_documents_search(&mut self, text: impl Into<String>) -> bool {
        let text = text.into();
        if self.documents_search == text {
            return false;
        }
        self.documents_search = text;
        true
    }

    /// 切换 chunk 检索模式；`None` 回到旧文档级关键词检索（兼容保留）。
    ///
    /// 模式变化会丢弃旧的检索结果 / 状态，避免把上一个模式的结果标成新模式。
    pub fn set_search_mode(&mut self, mode: Option<KnowledgeSearchMode>) -> bool {
        if self.search_mode == mode {
            return false;
        }
        self.search_mode = mode;
        self.search_state = None;
        self.chunk_search_state = None;
        true
    }

    /// 开始一次文档列表或关键词检索。
    ///
    /// 输入为空时走真实列表接口；非空时按 `search_mode` 走旧文档级检索（`GET`）或 chunk 级
    /// 检索（`POST`，限定在当前知识库）。`append == true` 需要当前显示的列表 / 检索结果还有
    /// 下一页，否则返回 `None`。
    pub fn begin_document_load(&mut self, append: bool) -> Option<KnowledgeDocumentLoad> {
        let kb_id = self.selected_base.clone()?;
        let search = self.documents_search.trim().to_owned();
        if search.is_empty() {
            let offset = if append {
                match &self.documents {
                    KnowledgePhase::Ready(page) if page.has_more() => {
                        page.offset.saturating_add(page.items.len() as u32)
                    }
                    _ => return None,
                }
            } else {
                0
            };
            let ticket = self.next_ticket();
            self.documents_ticket = Some(ticket);
            self.search_state = None;
            self.chunk_search_state = None;
            if !append {
                self.documents = KnowledgePhase::Loading;
                self.action_error = None;
            }
            Some(KnowledgeDocumentLoad::List(KnowledgeListRequest {
                ticket,
                kb_id,
                limit: KNOWLEDGE_DEFAULT_PAGE_LIMIT,
                offset,
                append,
            }))
        } else if let Some(mode) = self.search_mode {
            let offset = if append {
                let state = self.chunk_search_state.as_ref()?;
                match &state.phase {
                    KnowledgePhase::Ready(page) if page.has_more() => {
                        page.offset.saturating_add(page.items.len() as u32)
                    }
                    _ => return None,
                }
            } else {
                0
            };
            let ticket = self.next_ticket();
            let query = KnowledgeChunkSearchQuery::new(search.clone(), mode)
                .with_kb_id(kb_id)
                .with_pagination(KNOWLEDGE_DEFAULT_PAGE_LIMIT, offset);
            if append {
                if let Some(state) = &mut self.chunk_search_state {
                    state.ticket = Some(ticket);
                    state.mode = mode;
                }
            } else {
                self.chunk_search_state = Some(KnowledgeChunkSearchState {
                    query: search,
                    mode,
                    phase: KnowledgePhase::Loading,
                    ticket: Some(ticket),
                });
                self.action_error = None;
            }
            self.documents_ticket = None;
            self.search_state = None;
            Some(KnowledgeDocumentLoad::ChunkSearch(
                KnowledgeChunkSearchRequest {
                    ticket,
                    query,
                    append,
                },
            ))
        } else {
            let offset = if append {
                let state = self.search_state.as_ref()?;
                match &state.phase {
                    KnowledgePhase::Ready(page) if page.has_more() => {
                        page.offset.saturating_add(page.items.len() as u32)
                    }
                    _ => return None,
                }
            } else {
                0
            };
            let ticket = self.next_ticket();
            let query = KnowledgeSearchQuery::new(search.clone())
                .with_kb_id(kb_id)
                .with_pagination(KNOWLEDGE_DEFAULT_PAGE_LIMIT, offset);
            if append {
                if let Some(state) = &mut self.search_state {
                    state.ticket = Some(ticket);
                }
            } else {
                self.search_state = Some(KnowledgeSearchState {
                    query: search,
                    phase: KnowledgePhase::Loading,
                    ticket: Some(ticket),
                });
                self.action_error = None;
            }
            self.documents_ticket = None;
            self.chunk_search_state = None;
            Some(KnowledgeDocumentLoad::Search(KnowledgeSearchRequest {
                ticket,
                query,
                append,
            }))
        }
    }

    /// 回填文档列表结果。
    pub fn finish_document_list(
        &mut self,
        ticket: u64,
        load: &KnowledgeListRequest,
        result: Result<KnowledgeDocumentPage, ClientError>,
    ) -> KnowledgeEffects {
        if self.documents_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.documents_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(page) => {
                self.documents = KnowledgePhase::Ready(match (&self.documents, load.append) {
                    (KnowledgePhase::Ready(previous), true) => merge_document_page(previous, page),
                    _ => page,
                });
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                if load.append && matches!(self.documents, KnowledgePhase::Ready(_)) {
                    self.action_error = Some(error);
                } else {
                    self.documents = KnowledgePhase::Failed(error);
                }
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    /// 回填关键词检索结果。
    pub fn finish_document_search(
        &mut self,
        ticket: u64,
        load: &KnowledgeSearchRequest,
        result: Result<KnowledgeSearchPage, ClientError>,
    ) -> KnowledgeEffects {
        let Some(state) = self.search_state.as_mut() else {
            return KnowledgeEffects::default();
        };
        if state.ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        state.ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(page) => {
                state.query = page.query.clone();
                state.phase = KnowledgePhase::Ready(match (&state.phase, load.append) {
                    (KnowledgePhase::Ready(previous), true) => merge_search_page(previous, page),
                    _ => page,
                });
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                let keep = load.append && matches!(state.phase, KnowledgePhase::Ready(_));
                if keep {
                    self.action_error = Some(error);
                } else {
                    state.phase = KnowledgePhase::Failed(error);
                }
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    /// 回填 chunk 级检索结果；模式 / 查询 / 分页回显与请求不一致时拒绝该结果。
    pub fn finish_chunk_search(
        &mut self,
        ticket: u64,
        load: &KnowledgeChunkSearchRequest,
        result: Result<KnowledgeChunkSearchPage, ClientError>,
    ) -> KnowledgeEffects {
        let Some(state) = self.chunk_search_state.as_mut() else {
            return KnowledgeEffects::default();
        };
        if state.ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        state.ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(page) => {
                let echo_matches = page.mode == load.query.mode.as_str()
                    && page.query == load.query.query.trim()
                    && page.limit == load.query.limit
                    && page.offset == load.query.offset;
                if !echo_matches {
                    state.phase = KnowledgePhase::Failed(invalid_ui_response());
                    return effects;
                }
                state.query = page.query.clone();
                state.mode = load.query.mode;
                state.phase = KnowledgePhase::Ready(match (&state.phase, load.append) {
                    (KnowledgePhase::Ready(previous), true) => {
                        merge_chunk_search_page(previous, page)
                    }
                    _ => page,
                });
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                let keep = load.append && matches!(state.phase, KnowledgePhase::Ready(_));
                if keep {
                    self.action_error = Some(error);
                } else {
                    state.phase = KnowledgePhase::Failed(error);
                }
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    // ------------------------------------------------------------ 文档详情

    fn reset_document_observation(&mut self) {
        self.ingest_job = KnowledgePhase::Idle;
        self.ingest_job_ticket = None;
        self.chunks = KnowledgePhase::Idle;
        self.chunks_ticket = None;
        self.ingest_error = None;
    }

    /// 选择并开始读取一篇文档；成功返回 `true`（之后调用 [`Self::begin_open_document`]）。
    /// 选择同一篇已就绪的文档也会重新读取。没有选中知识库时返回 `false`。
    pub fn select_document(&mut self, doc_id: &str) -> bool {
        if doc_id.trim().is_empty() || self.selected_base.is_none() {
            return false;
        }
        self.selected_document = Some(doc_id.to_owned());
        self.document = KnowledgePhase::Loading;
        self.document_ticket = None;
        self.reset_document_observation();
        self.editor = None;
        self.editor_save_target = None;
        self.deleting = None;
        self.delete_error = None;
        true
    }

    /// 从文档详情返回列表（不丢弃已加载的列表 / 检索结果）。
    pub fn clear_document_selection(&mut self) {
        self.selected_document = None;
        self.document = KnowledgePhase::Idle;
        self.document_ticket = None;
        self.reset_document_observation();
        self.editor = None;
        self.editor_save_target = None;
        self.deleting = None;
        self.delete_error = None;
    }

    /// 开始读取当前选中的文档。
    pub fn begin_open_document(&mut self) -> Option<KnowledgeDocumentRequest> {
        let kb_id = self.selected_base.clone()?;
        let doc_id = self.selected_document.clone()?;
        let ticket = self.next_ticket();
        self.document_ticket = Some(ticket);
        self.document = KnowledgePhase::Loading;
        Some(KnowledgeDocumentRequest {
            ticket,
            kb_id,
            doc_id,
        })
    }

    /// 回填文档读取结果。
    pub fn finish_open_document(
        &mut self,
        ticket: u64,
        result: Result<KnowledgeDocument, ClientError>,
    ) -> KnowledgeEffects {
        if self.document_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.document_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(document) => {
                self.selected_document = Some(document.summary.id.clone());
                self.document = KnowledgePhase::Ready(document);
                effects.reload_ingest_job = true;
                effects.reload_chunks = true;
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                self.document = KnowledgePhase::Failed(error);
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    /// 开始读取当前文档最近一次摄取任务。
    pub fn begin_load_ingest_job(&mut self) -> Option<KnowledgeIngestJobRequest> {
        let doc_id = self.selected_document.clone()?;
        let ticket = self.next_ticket();
        self.ingest_job_ticket = Some(ticket);
        self.ingest_job = KnowledgePhase::Loading;
        Some(KnowledgeIngestJobRequest { ticket, doc_id })
    }

    /// 回填最近一次摄取任务；404 表示文档从未摄取，转为 `Ready(None)`。
    pub fn finish_load_ingest_job(
        &mut self,
        ticket: u64,
        doc_id: &str,
        result: Result<KnowledgeIngestJob, ClientError>,
    ) -> KnowledgeEffects {
        if self.ingest_job_ticket != Some(ticket)
            || self.selected_document.as_deref() != Some(doc_id)
        {
            return KnowledgeEffects::default();
        }
        self.ingest_job_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(job) => {
                if job.document_id != doc_id {
                    self.ingest_job = KnowledgePhase::Failed(invalid_ui_response());
                } else {
                    self.ingest_job = KnowledgePhase::Ready(Some(job));
                }
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                if error.kind == KnowledgeErrorKind::NotFound && error.status == Some(404) {
                    self.ingest_job = KnowledgePhase::Ready(None);
                } else {
                    self.ingest_job = KnowledgePhase::Failed(error);
                    effects.events.extend(error_events(&error));
                }
            }
        }
        effects
    }

    /// 开始读取当前文档的一页 chunks。
    pub fn begin_load_chunks(&mut self, offset: u32) -> Option<KnowledgeChunkLoad> {
        let doc_id = self.selected_document.clone()?;
        let ticket = self.next_ticket();
        self.chunks_ticket = Some(ticket);
        self.chunks = KnowledgePhase::Loading;
        Some(KnowledgeChunkLoad {
            ticket,
            doc_id,
            limit: KNOWLEDGE_DEFAULT_PAGE_LIMIT,
            offset,
        })
    }

    /// 回填一页 chunks；请求与响应的 limit / offset 必须一致。
    pub fn finish_load_chunks(
        &mut self,
        ticket: u64,
        load: &KnowledgeChunkLoad,
        result: Result<KnowledgeChunkPage, ClientError>,
    ) -> KnowledgeEffects {
        if self.chunks_ticket != Some(ticket)
            || self.selected_document.as_deref() != Some(load.doc_id.as_str())
        {
            return KnowledgeEffects::default();
        }
        self.chunks_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(page) => {
                if page.limit != load.limit || page.offset != load.offset {
                    self.chunks = KnowledgePhase::Failed(invalid_ui_response());
                } else {
                    self.chunks = KnowledgePhase::Ready(page);
                }
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                self.chunks = KnowledgePhase::Failed(error);
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    /// 开始一次真实摄取（`None` 上传字段表示重建当前已保存正文的索引）。
    pub fn begin_ingest(&mut self) -> Option<KnowledgeIngestPlan> {
        if self.mutation_ticket.is_some() {
            return None;
        }
        let doc_id = self.selected_document.clone()?;
        let ticket = self.next_ticket();
        self.mutation_ticket = Some(ticket);
        self.ingesting_doc = Some(doc_id.clone());
        self.ingest_error = None;
        Some(KnowledgeIngestPlan { ticket, doc_id })
    }

    /// 回填摄取结果。成功时展示真实 job 并刷新 chunks；失败保留错误供重试，并尝试读取
    /// 服务端落库的失败 job（500 时）或当前 job。
    pub fn finish_ingest(
        &mut self,
        ticket: u64,
        plan: &KnowledgeIngestPlan,
        result: Result<KnowledgeIngestJob, ClientError>,
    ) -> KnowledgeEffects {
        if self.mutation_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.mutation_ticket = None;
        self.ingesting_doc = None;
        let selected_same = self.selected_document.as_deref() == Some(plan.doc_id.as_str());
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(job) => {
                if job.document_id != plan.doc_id {
                    if selected_same {
                        self.ingest_error = Some(invalid_ui_response());
                    }
                    return effects;
                }
                if selected_same {
                    self.ingest_error = None;
                    let succeeded = job.status == "succeeded";
                    self.ingest_job = KnowledgePhase::Ready(Some(job));
                    effects.reload_chunks = succeeded;
                }
                effects.reload_documents = true;
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                if selected_same {
                    self.ingest_error = Some(error);
                    effects.reload_ingest_job = true;
                }
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    // ------------------------------------------------------------ 编辑器

    /// 打开新建文档编辑器（需要已选知识库且没有写入在途）。
    pub fn start_editor_create(&mut self) -> bool {
        if self.is_mutating() || self.selected_base.is_none() {
            return false;
        }
        self.editor = Some(KnowledgeEditor {
            mode: KnowledgeEditorMode::Create,
            doc_id: None,
            format: KNOWLEDGE_FORMAT_MARKDOWN.to_owned(),
            error: None,
        });
        self.deleting = None;
        self.delete_error = None;
        true
    }

    /// 打开编辑当前就绪文档的编辑器。
    pub fn start_editor_edit(&mut self) -> bool {
        if self.is_mutating() {
            return false;
        }
        let KnowledgePhase::Ready(document) = &self.document else {
            return false;
        };
        self.editor = Some(KnowledgeEditor {
            mode: KnowledgeEditorMode::Edit,
            doc_id: Some(document.summary.id.clone()),
            format: document.summary.format.clone(),
            error: None,
        });
        self.deleting = None;
        self.delete_error = None;
        true
    }

    /// 关闭编辑器（写入在途时拒绝并返回 `false`）。
    pub fn cancel_editor(&mut self) -> bool {
        if self.is_mutating() {
            return false;
        }
        let had = self.editor.take().is_some();
        self.editor_save_target = None;
        had
    }

    /// 切换编辑器格式（只接受 `markdown` / `text`）。
    pub fn set_editor_format(&mut self, format: &str) -> bool {
        if !AVAILABLE_KNOWLEDGE_FORMATS.contains(&format) {
            return false;
        }
        let Some(editor) = &mut self.editor else {
            return false;
        };
        if self.mutation_ticket.is_some() || editor.format == format {
            return false;
        }
        editor.format = format.to_owned();
        true
    }

    /// 校验编辑器输入并开始一次真实保存（新建或更新）。
    pub fn begin_save_editor(
        &mut self,
        input: &KnowledgeEditorInput,
    ) -> Result<KnowledgeSavePlan, KnowledgeFormError> {
        let Some(editor) = self.editor.clone() else {
            return Err(KnowledgeFormError::Validation(
                KnowledgeValidation::EditorTitle,
            ));
        };
        if self.mutation_ticket.is_some() {
            let error = KnowledgeFormError::Validation(KnowledgeValidation::Busy);
            if let Some(editor) = &mut self.editor {
                editor.error = Some(error.clone());
            }
            return Err(error);
        }
        let kb_id = self.selected_base.clone();
        let title = input.title.trim();
        let content = input.content.clone();
        let source = input.source.trim();
        let tags = match parse_tags(&input.tags) {
            Ok(tags) => tags,
            Err(validation) => {
                let error = KnowledgeFormError::Validation(validation);
                if let Some(editor) = &mut self.editor {
                    editor.error = Some(error.clone());
                }
                return Err(error);
            }
        };
        let validation = if kb_id.is_none()
            || title.is_empty()
            || title.chars().count() > KNOWLEDGE_TITLE_MAX_CHARS
            || title.contains('\0')
        {
            Some(KnowledgeValidation::EditorTitle)
        } else if content.trim().is_empty() || content.contains('\0') {
            Some(KnowledgeValidation::EditorContent)
        } else if content.len() > KNOWLEDGE_DOCUMENT_CONTENT_MAX_BYTES {
            Some(KnowledgeValidation::EditorContentTooLong)
        } else if source.chars().count() > KNOWLEDGE_SOURCE_MAX_CHARS || source.contains('\0') {
            Some(KnowledgeValidation::EditorSource)
        } else {
            None
        };
        if let Some(validation) = validation {
            let error = KnowledgeFormError::Validation(validation);
            if let Some(editor) = &mut self.editor {
                editor.error = Some(error.clone());
            }
            return Err(error);
        }
        let kb_id = kb_id.expect("validated selected base");
        let ticket = self.next_ticket();
        self.mutation_ticket = Some(ticket);
        if let Some(editor) = &mut self.editor {
            editor.error = None;
        }
        let request = match editor.mode {
            KnowledgeEditorMode::Create => {
                let mut request = CreateKnowledgeDocumentRequest::new(title, content)
                    .with_format(&editor.format)
                    .with_tags(tags);
                if !source.is_empty() {
                    request = request.with_source(source);
                }
                self.editor_save_target = Some((kb_id.clone(), None));
                KnowledgeSaveRequest::Create { kb_id, request }
            }
            KnowledgeEditorMode::Edit => {
                let Some(doc_id) = editor.doc_id.clone() else {
                    self.mutation_ticket = None;
                    return Err(KnowledgeFormError::Validation(
                        KnowledgeValidation::EditorTitle,
                    ));
                };
                let request = UpdateKnowledgeDocumentRequest::new()
                    .with_title(title)
                    .with_content(content)
                    .with_format(&editor.format)
                    .with_source(source)
                    .with_tags(tags);
                self.editor_save_target = Some((kb_id.clone(), Some(doc_id.clone())));
                KnowledgeSaveRequest::Update {
                    kb_id,
                    doc_id,
                    request,
                }
            }
        };
        Ok(KnowledgeSavePlan { ticket, request })
    }

    /// 回填保存结果：成功后关闭编辑器并把真实返回的文档设为当前详情；失败时保留编辑器
    /// 内容并显示脱敏错误。
    pub fn finish_save_editor(
        &mut self,
        ticket: u64,
        result: Result<KnowledgeDocument, ClientError>,
    ) -> KnowledgeEffects {
        if self.mutation_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.mutation_ticket = None;
        let target = self.editor_save_target.take();
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(document) => {
                let doc_id = document.summary.id.clone();
                self.editor = None;
                self.selected_document = Some(doc_id);
                self.document = KnowledgePhase::Ready(document);
                if let Some((kb_id, _)) = target {
                    self.selected_base = Some(kb_id);
                }
                effects.reload_documents = true;
                effects.reload_ingest_job = true;
                effects.reload_chunks = true;
                effects
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                let form_error = KnowledgeFormError::Client(error);
                if let Some(editor) = &mut self.editor {
                    editor.error = Some(form_error);
                } else {
                    self.action_error = Some(error);
                }
                effects.events.extend(error_events(&error));
                effects
            }
        }
    }

    // ------------------------------------------------------------ 创建 / 重命名知识库

    /// 校验并开始创建知识库。
    pub fn begin_create_base(
        &mut self,
        name: &str,
        description: &str,
    ) -> Result<KnowledgeCreateBasePlan, KnowledgeFormError> {
        if self.mutation_ticket.is_some() {
            let error = KnowledgeFormError::Validation(KnowledgeValidation::Busy);
            self.create_base_error = Some(error.clone());
            return Err(error);
        }
        let name = name.trim();
        let description = description.trim();
        let validation = if name.is_empty()
            || name.chars().count() > KNOWLEDGE_NAME_MAX_CHARS
            || name.contains('\0')
        {
            Some(KnowledgeValidation::BaseName)
        } else if description.chars().count() > KNOWLEDGE_DESCRIPTION_MAX_CHARS
            || description.contains('\0')
        {
            Some(KnowledgeValidation::BaseDescription)
        } else {
            None
        };
        if let Some(validation) = validation {
            let error = KnowledgeFormError::Validation(validation);
            self.create_base_error = Some(error.clone());
            return Err(error);
        }
        let ticket = self.next_ticket();
        self.mutation_ticket = Some(ticket);
        self.create_base_error = None;
        let mut request = CreateKnowledgeBaseRequest::new(name);
        if !description.is_empty() {
            request = request.with_description(description);
        }
        Ok(KnowledgeCreateBasePlan { ticket, request })
    }

    /// 回填创建知识库结果：成功时把它放到列表首位并自动选中，随后需要刷新文档区域。
    pub fn finish_create_base(
        &mut self,
        ticket: u64,
        result: Result<KnowledgeBase, ClientError>,
    ) -> KnowledgeEffects {
        if self.mutation_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.mutation_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(base) => {
                self.create_base_error = None;
                let mut page = match &self.bases {
                    KnowledgePhase::Ready(page) => page.clone(),
                    _ => KnowledgeBasePage {
                        items: Vec::new(),
                        total: 0,
                        limit: KNOWLEDGE_DEFAULT_PAGE_LIMIT,
                        offset: 0,
                    },
                };
                if !page.items.iter().any(|existing| existing.id == base.id) {
                    page.items.insert(0, base.clone());
                    page.total = page.total.saturating_add(1);
                }
                self.bases = KnowledgePhase::Ready(page);
                self.selected_base = Some(base.id);
                self.reset_document_area();
                effects.reload_documents = true;
                effects.events.push(KnowledgeEvent::SelectionChanged {
                    base_id: self.selected_base.clone(),
                    document_id: None,
                });
                effects
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                self.create_base_error = Some(KnowledgeFormError::Client(error));
                effects.events.extend(error_events(&error));
                effects
            }
        }
    }

    /// 打开重命名表单，返回当前知识库名称供输入框预填；正在写入时返回 `None`。
    pub fn start_rename(&mut self) -> Option<String> {
        if self.is_mutating() {
            return None;
        }
        let base = self.selected_base_record()?.clone();
        self.renaming = Some(KnowledgeRename {
            kb_id: base.id,
            error: None,
        });
        Some(base.name)
    }

    /// 取消重命名（写入在途时拒绝）。
    pub fn cancel_rename(&mut self) -> bool {
        if self.is_mutating() {
            return false;
        }
        self.renaming.take().is_some()
    }

    /// 校验并开始重命名当前知识库。
    pub fn begin_rename_base(
        &mut self,
        name: &str,
    ) -> Result<KnowledgeRenamePlan, KnowledgeFormError> {
        let Some(rename) = self.renaming.clone() else {
            return Err(KnowledgeFormError::Validation(
                KnowledgeValidation::BaseName,
            ));
        };
        if self.mutation_ticket.is_some() {
            let error = KnowledgeFormError::Validation(KnowledgeValidation::Busy);
            if let Some(rename) = &mut self.renaming {
                rename.error = Some(error.clone());
            }
            return Err(error);
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > KNOWLEDGE_NAME_MAX_CHARS || name.contains('\0')
        {
            let error = KnowledgeFormError::Validation(KnowledgeValidation::BaseName);
            if let Some(rename) = &mut self.renaming {
                rename.error = Some(error.clone());
            }
            return Err(error);
        }
        let ticket = self.next_ticket();
        self.mutation_ticket = Some(ticket);
        if let Some(rename) = &mut self.renaming {
            rename.error = None;
        }
        Ok(KnowledgeRenamePlan {
            ticket,
            kb_id: rename.kb_id,
            name: name.to_owned(),
        })
    }

    /// 回填重命名结果：成功时更新列表里的记录并关闭表单。
    pub fn finish_rename_base(
        &mut self,
        ticket: u64,
        plan: &KnowledgeRenamePlan,
        result: Result<KnowledgeBase, ClientError>,
    ) -> KnowledgeEffects {
        if self.mutation_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.mutation_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(base) => {
                if let KnowledgePhase::Ready(page) = &mut self.bases
                    && let Some(existing) = page.items.iter_mut().find(|item| item.id == plan.kb_id)
                {
                    *existing = base;
                }
                if self
                    .renaming
                    .as_ref()
                    .is_some_and(|rename| rename.kb_id == plan.kb_id)
                {
                    self.renaming = None;
                }
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                if let Some(rename) = &mut self.renaming {
                    if rename.kb_id == plan.kb_id {
                        rename.error = Some(KnowledgeFormError::Client(error));
                    }
                } else {
                    self.action_error = Some(error);
                }
                effects.events.extend(error_events(&error));
            }
        }
        effects
    }

    // ------------------------------------------------------------ 删除

    /// 打开删除确认（不发出请求）。目标会保存到用户确认后才删除。
    pub fn request_delete(&mut self, target: KnowledgeDeleteTarget) -> bool {
        if self.mutation_ticket.is_some() {
            return false;
        }
        self.deleting = Some(target);
        self.delete_error = None;
        true
    }

    /// 关闭删除确认（写入在途时拒绝）。
    pub fn cancel_delete(&mut self) -> bool {
        if self.is_mutating() {
            return false;
        }
        self.deleting.take().is_some()
    }

    /// 在用户确认后开始真实删除。
    pub fn begin_delete(&mut self) -> Option<KnowledgeDeletePlan> {
        let target = self.deleting.clone()?;
        if self.mutation_ticket.is_some() {
            return None;
        }
        let ticket = self.next_ticket();
        self.mutation_ticket = Some(ticket);
        self.delete_error = None;
        Some(KnowledgeDeletePlan { ticket, target })
    }

    /// 回填删除结果：成功时从本地状态移除目标（真实数据已由服务端删除）；删除知识库
    /// 会自动选中剩余的第一个知识库并触发文档刷新，删除文档会刷新当前列表 / 检索。
    pub fn finish_delete(
        &mut self,
        ticket: u64,
        plan: &KnowledgeDeletePlan,
        result: Result<(), ClientError>,
    ) -> KnowledgeEffects {
        if self.mutation_ticket != Some(ticket) {
            return KnowledgeEffects::default();
        }
        self.mutation_ticket = None;
        let mut effects = KnowledgeEffects::default();
        match result {
            Ok(()) => {
                self.deleting = None;
                self.delete_error = None;
                match &plan.target {
                    KnowledgeDeleteTarget::Base { kb_id, .. } => {
                        if let KnowledgePhase::Ready(page) = &mut self.bases {
                            page.items.retain(|base| &base.id != kb_id);
                            page.total = page.total.saturating_sub(1);
                        }
                        if self.selected_base.as_deref() == Some(kb_id.as_str()) {
                            self.selected_base = None;
                            self.reset_document_area();
                            let _ = self.ensure_base_selection();
                            self.reset_document_area();
                            effects.reload_documents = self.selected_base.is_some();
                            effects.events.push(KnowledgeEvent::SelectionChanged {
                                base_id: self.selected_base.clone(),
                                document_id: None,
                            });
                        }
                    }
                    KnowledgeDeleteTarget::Document { kb_id, doc_id, .. } => {
                        if self.selected_document.as_deref() == Some(doc_id.as_str()) {
                            self.clear_document_selection();
                        }
                        // 删除的文档如果属于当前知识库，刷新列表以反映真实服务器状态。
                        if self.selected_base.as_deref() == Some(kb_id.as_str()) {
                            effects.reload_documents = true;
                        }
                    }
                }
                effects
            }
            Err(error) => {
                let error = KnowledgeError::from_client(&error);
                self.delete_error = Some(error);
                effects.events.extend(error_events(&error));
                effects
            }
        }
    }
}

fn error_events(error: &KnowledgeError) -> Vec<KnowledgeEvent> {
    if error.is_unauthenticated() {
        vec![KnowledgeEvent::Unauthenticated]
    } else {
        Vec::new()
    }
}

fn merge_base_page(previous: &KnowledgeBasePage, next: KnowledgeBasePage) -> KnowledgeBasePage {
    let mut items = previous.items.clone();
    for base in next.items {
        if !items.iter().any(|existing| existing.id == base.id) {
            items.push(base);
        }
    }
    KnowledgeBasePage {
        items,
        total: next.total,
        limit: previous.limit,
        offset: previous.offset,
    }
}

fn merge_document_page(
    previous: &KnowledgeDocumentPage,
    next: KnowledgeDocumentPage,
) -> KnowledgeDocumentPage {
    let mut items = previous.items.clone();
    for summary in next.items {
        if !items.iter().any(|existing| existing.id == summary.id) {
            items.push(summary);
        }
    }
    KnowledgeDocumentPage {
        items,
        total: next.total,
        limit: previous.limit,
        offset: previous.offset,
    }
}

fn merge_search_page(
    previous: &KnowledgeSearchPage,
    next: KnowledgeSearchPage,
) -> KnowledgeSearchPage {
    let mut items = previous.items.clone();
    for hit in next.items {
        if !items
            .iter()
            .any(|existing| existing.document.id == hit.document.id)
        {
            items.push(hit);
        }
    }
    KnowledgeSearchPage {
        items,
        total: next.total,
        limit: previous.limit,
        offset: previous.offset,
        query: next.query,
    }
}

fn merge_chunk_search_page(
    previous: &KnowledgeChunkSearchPage,
    next: KnowledgeChunkSearchPage,
) -> KnowledgeChunkSearchPage {
    let mut items = previous.items.clone();
    for hit in next.items {
        if !items
            .iter()
            .any(|existing| existing.chunk_id == hit.chunk_id)
        {
            items.push(hit);
        }
    }
    KnowledgeChunkSearchPage {
        items,
        total: next.total,
        limit: previous.limit,
        offset: previous.offset,
        query: next.query,
        mode: next.mode,
        backend: next.backend,
    }
}

fn invalid_ui_response() -> KnowledgeError {
    KnowledgeError {
        kind: KnowledgeErrorKind::InvalidResponse,
        status: None,
    }
}

fn parse_tags(raw: &str) -> Result<Vec<String>, KnowledgeValidation> {
    let mut tags: Vec<String> = Vec::new();
    for part in raw.split(',') {
        let tag = part.trim();
        if tag.is_empty() {
            continue;
        }
        if tag.chars().count() > KNOWLEDGE_TAG_MAX_CHARS || tag.contains('\0') {
            return Err(KnowledgeValidation::EditorTags);
        }
        if !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_owned());
        }
    }
    if tags.len() > KNOWLEDGE_TAGS_MAX_COUNT {
        return Err(KnowledgeValidation::EditorTags);
    }
    Ok(tags)
}

// ---------------------------------------------------------------------------
// 文案（页内三语小表，不修改 i18n.rs）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum KnowledgeText {
    Subtitle,
    BasesTitle,
    NewBaseName,
    NewBaseDescription,
    CreateBase,
    EmptyBases,
    EmptyBasesBody,
    LoadingBases,
    SelectBaseTitle,
    SelectBaseBody,
    Rename,
    Delete,
    Edit,
    Back,
    NewDocument,
    SearchPlaceholder,
    Search,
    Clear,
    KeywordHint,
    EmptyDocs,
    EmptyDocsBody,
    EmptySearch,
    EmptySearchBody,
    DeleteBaseConfirm,
    DeleteDocConfirm,
    ConfirmDelete,
    Cancel,
    EditorCreateTitle,
    EditorEditTitle,
    TitleLabel,
    ContentLabel,
    SourceLabel,
    TagsLabel,
    FormatLabel,
    FormatMarkdown,
    FormatText,
    Save,
    Saving,
    RenamePlaceholder,
    RenameSubmit,
    ValidationBaseName,
    ValidationBaseDescription,
    ValidationEditorTitle,
    ValidationEditorContent,
    ValidationContentTooLong,
    ValidationSource,
    ValidationTags,
    ValidationBusy,
    UnauthenticatedTitle,
    UnauthenticatedBody,
    ForbiddenTitle,
    ForbiddenBody,
    NotFoundTitle,
    NotFoundBody,
    ErrorTitle,
    ErrorBody,
    RawContentNote,
    LoadingDocuments,
    LoadingDocument,
    LoadMore,
    SourcePrefix,
    UpdatedPrefix,
    SearchModeLabel,
    SearchModeDocuments,
    ChunkSearchHint,
    IngestTitle,
    IngestNote,
    Ingest,
    RebuildIndex,
    RetryIngest,
    Ingesting,
    IngestNoJob,
    LoadingIngestJob,
    ChunksTitle,
    ChunksNote,
    LoadingChunks,
    ChunksEmpty,
    PrevPage,
    NextPage,
    EmptyChunkSearch,
    EmptyChunkSearchBody,
    BadRequestTitle,
    BadRequestBody,
    UnsupportedMediaTitle,
    UnsupportedMediaBody,
    ResponseTooLargeTitle,
    ResponseTooLargeBody,
    UnsupportedTitle,
    UnsupportedBody,
    StaleChunksNote,
}

fn kt(lang: Lang, key: KnowledgeText) -> &'static str {
    use KnowledgeText::*;
    match key {
        Subtitle => [
            "关键词检索：按标题和正文匹配，不涉及语义、向量或 AI 抽取。",
            "Keyword search over titles and bodies — no semantic, vector, or AI extraction.",
            "بحث بالكلمات المفتاحية في العناوين والنصوص — دون بحث دلالي أو متجهات أو استخراج بالذكاء الاصطناعي.",
        ],
        BasesTitle => ["知识库", "Knowledge bases", "قواعد المعرفة"],
        NewBaseName => ["新知识库名称", "New knowledge base name", "اسم قاعدة المعرفة الجديدة"],
        NewBaseDescription => ["描述（可选）", "Description (optional)", "الوصف (اختياري)"],
        CreateBase => ["创建知识库", "Create knowledge base", "إنشاء قاعدة معرفة"],
        EmptyBases => ["还没有知识库", "No knowledge bases yet", "لا توجد قواعد معرفة بعد"],
        EmptyBasesBody => [
            "在左侧创建一个知识库，然后添加文本文档。",
            "Create a knowledge base on the left, then add text documents.",
            "أنشئ قاعدة معرفة على اليسار ثم أضف مستندات نصية.",
        ],
        LoadingBases => ["正在加载知识库…", "Loading knowledge bases…", "جارٍ تحميل قواعد المعرفة…"],
        SelectBaseTitle => ["选择或创建一个知识库", "Select or create a knowledge base", "اختر قاعدة معرفة أو أنشئ واحدة"],
        SelectBaseBody => [
            "文档、检索和编辑都会限定在所选知识库内。",
            "Documents, search, and editing are scoped to the selected knowledge base.",
            "المستندات والبحث والتحرير محصورة داخل قاعدة المعرفة المحددة.",
        ],
        Rename => ["重命名", "Rename", "إعادة تسمية"],
        Delete => ["删除", "Delete", "حذف"],
        Edit => ["编辑", "Edit", "تحرير"],
        Back => ["返回文档列表", "Back to documents", "العودة إلى المستندات"],
        NewDocument => ["新建文档", "New document", "مستند جديد"],
        SearchPlaceholder => [
            "搜索标题和正文（关键词）",
            "Search titles and bodies (keywords)",
            "ابحث في العناوين والنصوص (كلمات مفتاحية)",
        ],
        Search => ["搜索", "Search", "بحث"],
        Clear => ["清除", "Clear", "مسح"],
        KeywordHint => [
            "关键词检索：所有词都需匹配，按更新时间排序，不涉及语义相似度。",
            "Keyword search: every term must match; ordered by last update; no semantic similarity.",
            "بحث بالكلمات المفتاحية: يجب تطابق كل الكلمات؛ الترتيب حسب آخر تحديث؛ دون تشابه دلالي.",
        ],
        EmptyDocs => ["这个知识库还没有文档", "This knowledge base has no documents", "لا توجد مستندات في قاعدة المعرفة هذه"],
        EmptyDocsBody => [
            "新建一个纯文本或 Markdown 文档，内容会真实保存到服务端。",
            "Create a plain-text or Markdown document; it is saved on the server.",
            "أنشئ مستندًا نصيًا أو Markdown؛ سيُحفظ على الخادم.",
        ],
        EmptySearch => ["没有匹配的文档", "No matching documents", "لا توجد مستندات مطابقة"],
        EmptySearchBody => [
            "换一个关键词，或清除搜索查看全部文档。",
            "Try another keyword, or clear the search to see all documents.",
            "جرّب كلمة أخرى، أو امسح البحث لعرض كل المستندات.",
        ],
        DeleteBaseConfirm => [
            "删除这个知识库及其全部文档？此操作不可撤销。",
            "Delete this knowledge base and all of its documents? This cannot be undone.",
            "حذف قاعدة المعرفة وكل مستنداتها؟ لا يمكن التراجع عن هذا الإجراء.",
        ],
        DeleteDocConfirm => [
            "删除这篇文档？此操作不可撤销。",
            "Delete this document? This cannot be undone.",
            "حذف هذا المستند؟ لا يمكن التراجع عن هذا الإجراء.",
        ],
        ConfirmDelete => ["确认删除", "Delete", "تأكيد الحذف"],
        Cancel => ["取消", "Cancel", "إلغاء"],
        EditorCreateTitle => ["新建文档", "New document", "مستند جديد"],
        EditorEditTitle => ["编辑文档", "Edit document", "تحرير المستند"],
        TitleLabel => ["标题", "Title", "العنوان"],
        ContentLabel => ["正文（纯文本 / Markdown）", "Content (plain text / Markdown)", "المحتوى (نص عادي / Markdown)"],
        SourceLabel => ["来源（可选）", "Source (optional)", "المصدر (اختياري)"],
        TagsLabel => ["标签（逗号分隔，最多 8 个）", "Tags (comma-separated, up to 8)", "الوسوم (مفصولة بفواصل، حتى 8)"],
        FormatLabel => ["格式", "Format", "الصيغة"],
        FormatMarkdown => ["Markdown", "Markdown", "Markdown"],
        FormatText => ["纯文本", "Plain text", "نص عادي"],
        Save => ["保存", "Save", "حفظ"],
        Saving => ["保存中…", "Saving…", "جارٍ الحفظ…"],
        RenamePlaceholder => ["新的知识库名称", "New knowledge base name", "اسم قاعدة المعرفة الجديد"],
        RenameSubmit => ["保存名称", "Save name", "حفظ الاسم"],
        ValidationBaseName => [
            "知识库名称不能为空，且不超过 200 字符。",
            "Knowledge base name must be non-empty and at most 200 characters.",
            "يجب ألا يكون اسم قاعدة المعرفة فارغًا وألا يتجاوز 200 حرف.",
        ],
        ValidationBaseDescription => [
            "描述不能超过 1000 字符。",
            "Description must be at most 1000 characters.",
            "يجب ألا يتجاوز الوصف 1000 حرف.",
        ],
        ValidationEditorTitle => [
            "标题不能为空，且不超过 200 字符。",
            "Title must be non-empty and at most 200 characters.",
            "يجب ألا يكون العنوان فارغًا وألا يتجاوز 200 حرف.",
        ],
        ValidationEditorContent => ["正文不能为空。", "Content must not be empty.", "يجب ألا يكون المحتوى فارغًا."],
        ValidationContentTooLong => [
            "正文超过 32 KiB 上限。",
            "Content exceeds the 32 KiB limit.",
            "يتجاوز المحتوى الحد الأقصى 32 كيلوبايت.",
        ],
        ValidationSource => ["来源不能超过 300 字符。", "Source must be at most 300 characters.", "يجب ألا يتجاوز المصدر 300 حرف."],
        ValidationTags => [
            "标签最多 8 个，每个不超过 32 字符。",
            "At most 8 tags, each up to 32 characters.",
            "حتى 8 وسوم، كل وسم حتى 32 حرفًا.",
        ],
        ValidationBusy => ["请等待当前操作完成。", "Wait for the current operation to finish.", "انتظر انتهاء العملية الحالية."],
        UnauthenticatedTitle => ["需要登录", "Sign in required", "يلزم تسجيل الدخول"],
        UnauthenticatedBody => [
            "当前会话无效或已过期，请重新登录后重试。",
            "Your session is missing or expired. Sign in again and retry.",
            "جلستك غير صالحة أو منتهية. سجّل الدخول مرة أخرى ثم أعد المحاولة.",
        ],
        ForbiddenTitle => ["没有权限", "Permission denied", "تم رفض الإذن"],
        ForbiddenBody => [
            "当前角色没有访问知识库的权限（读取需要 chat:read，写入需要 chat:write）。",
            "This role cannot access knowledge (read needs chat:read, write needs chat:write).",
            "هذا الدور لا يملك صلاحية الوصول إلى المعرفة (القراءة تتطلب chat:read والكتابة chat:write).",
        ],
        NotFoundTitle => ["内容不存在", "Not found", "غير موجود"],
        NotFoundBody => [
            "该知识库或文档不存在，或已被删除。",
            "This knowledge base or document does not exist or was deleted.",
            "قاعدة المعرفة أو المستند غير موجود أو تم حذفه.",
        ],
        ErrorTitle => ["操作失败", "Something went wrong", "حدث خطأ"],
        ErrorBody => [
            "请求失败，请重试。",
            "The request failed. Please try again.",
            "فشل الطلب. حاول مرة أخرى.",
        ],
        RawContentNote => [
            "正文原文；Markdown 以原文显示，不做渲染。",
            "Body as stored; Markdown is shown as raw text, not rendered.",
            "النص كما هو مخزّن؛ يُعرض Markdown كنص خام دون تنسيق.",
        ],
        LoadingDocuments => ["正在加载文档…", "Loading documents…", "جارٍ تحميل المستندات…"],
        LoadingDocument => ["正在加载文档内容…", "Loading document…", "جارٍ تحميل المستند…"],
        LoadMore => ["加载更多", "Load more", "تحميل المزيد"],
        SourcePrefix => ["来源", "Source", "المصدر"],
        UpdatedPrefix => ["更新于", "Updated", "آخر تحديث"],
        SearchModeLabel => ["检索模式", "Search mode", "وضع البحث"],
        SearchModeDocuments => [
            "文档（兼容）",
            "Documents (legacy)",
            "المستندات (متوافق)",
        ],
        ChunkSearchHint => [
            "chunk 检索只覆盖已摄取文档：keyword = LIKE；chunk = FTS5（不可用时回退 LIKE）；hybrid = FTS5 + LIKE 的倒数排名融合；不涉及 embedding / 向量。",
            "Chunk search covers ingested documents only: keyword = LIKE; chunk = FTS5 (falls back to LIKE); hybrid = reciprocal-rank fusion of FTS5 + LIKE; no embeddings or vectors.",
            "بحث المقاطع يغطي المستندات المفهرسة فقط: keyword = LIKE؛ chunk = FTS5 (أو LIKE عند عدم توفره)؛ hybrid = دمج FTS5 و LIKE؛ دون متجهات أو تضمينات.",
        ],
        IngestTitle => ["索引摄取", "Index ingestion", "فهرسة المستند"],
        IngestNote => [
            "只对已保存的 UTF-8 text / markdown / json 正文做确定性分块并原子替换旧分块；编辑器里未保存的内容不会包含；不会解析 PDF / Office，也不使用 embedding / 向量。",
            "Deterministically chunks the saved UTF-8 text / markdown / json body and atomically replaces old chunks; unsaved editor content is not included, and PDF / Office or embeddings / vectors are never used.",
            "يقسّم نص UTF-8 المحفوظ (text / markdown / json) إلى مقاطع ويستبدل المقاطع القديمة ذريًا؛ لا يتضمن ما لم يُحفظ في المحرر، ولا يحلل PDF / Office ولا يستخدم التضمينات أو المتجهات.",
        ],
        Ingest => ["摄取索引", "Ingest index", "فهرسة"],
        RebuildIndex => ["重建索引", "Rebuild index", "إعادة بناء الفهرس"],
        RetryIngest => ["重试摄取", "Retry ingestion", "إعادة محاولة الفهرسة"],
        Ingesting => ["摄取中…", "Ingesting…", "جارٍ الفهرسة…"],
        IngestNoJob => [
            "尚未摄取（没有真实分块）。",
            "Not ingested yet (no real chunks).",
            "لم تتم الفهرسة بعد (لا توجد مقاطع).",
        ],
        LoadingIngestJob => [
            "正在读取摄取状态…",
            "Loading ingest status…",
            "جارٍ تحميل حالة الفهرسة…",
        ],
        ChunksTitle => ["分块", "Chunks", "المقاطع"],
        ChunksNote => [
            "按 chunkIndex 分页显示；正文为最多 240 字符的预览，偏移是 chunk 在原文中的真实位置。",
            "Paged by chunkIndex; the body is a preview of at most 240 characters and offsets are real positions in the source document.",
            "تُعرض حسب chunkIndex؛ النص معاينة حتى 240 حرفًا والإزاحات مواضع حقيقية في المستند الأصلي.",
        ],
        LoadingChunks => ["正在加载分块…", "Loading chunks…", "جارٍ تحميل المقاطع…"],
        ChunksEmpty => [
            "尚未摄取，暂无分块。",
            "No chunks yet; ingest this document first.",
            "لا توجد مقاطع بعد؛ افهرس المستند أولًا.",
        ],
        PrevPage => ["上一页", "Previous page", "الصفحة السابقة"],
        NextPage => ["下一页", "Next page", "الصفحة التالية"],
        EmptyChunkSearch => [
            "没有匹配的分块",
            "No matching chunks",
            "لا توجد مقاطع مطابقة",
        ],
        EmptyChunkSearchBody => [
            "只有已摄取文档的 chunks 会参与检索；换一个关键词，或先对文档摄取索引。",
            "Only chunks of ingested documents are searched. Try another query or ingest a document first.",
            "تُبحث فقط مقاطع المستندات المفهرسة. جرّب عبارة أخرى أو افهرس مستندًا أولًا.",
        ],
        BadRequestTitle => ["请求无效", "Invalid request", "طلب غير صالح"],
        BadRequestBody => [
            "查询词、分页或文档格式不符合服务端校验，请检查后重试。",
            "The server rejected the query, pagination, or document format. Check the input and retry.",
            "رفض الخادم الاستعلام أو التقسيم أو صيغة المستند. تحقق ثم أعد المحاولة.",
        ],
        UnsupportedMediaTitle => [
            "不支持的文档格式",
            "Unsupported document format",
            "صيغة مستند غير مدعومة",
        ],
        UnsupportedMediaBody => [
            "只接受 UTF-8 text / markdown / json 摄取；PDF、Office 等二进制文档不会被解析或伪造。",
            "Only UTF-8 text / markdown / json can be ingested; PDF, Office, and other binary documents are not parsed or faked.",
            "يمكن فهرسة UTF-8 text / markdown / json فقط؛ لا تُحلل مستندات PDF وOffice والثنائيات الأخرى.",
        ],
        ResponseTooLargeTitle => [
            "响应超过客户端上限",
            "Response too large",
            "الاستجابة أكبر من الحد",
        ],
        ResponseTooLargeBody => [
            "服务端响应超过客户端上限，结果可能被截断；请缩小分页或查询范围后重试。",
            "The server response exceeded the client limit and was not shown; reduce the page size or query scope and retry.",
            "تجاوزت استجابة الخادم حد العميل؛ قلّل حجم الصفحة أو نطاق الاستعلام ثم أعد المحاولة.",
        ],
        UnsupportedTitle => [
            "当前客户端不支持",
            "Not available in this client",
            "غير متاح في هذا العميل",
        ],
        UnsupportedBody => [
            "当前客户端没有提供知识库 API，或尚未连接到网关。请登录 / 连接后重试；页面不会伪造数据。",
            "This client does not provide the knowledge API or is not connected to the gateway. Sign in / connect and retry; no data is faked.",
            "هذا العميل لا يوفر واجهة المعرفة أو غير متصل بالبوابة. سجّل الدخول أو اتصل ثم أعد المحاولة؛ لا تُعرض بيانات وهمية.",
        ],
        StaleChunksNote => [
            "正文在最近一次摄取后有更新，现有分块可能已过期；请重建索引。",
            "The document body changed after the latest ingestion; existing chunks may be stale. Rebuild the index.",
            "تغيّر نص المستند بعد آخر فهرسة؛ قد تكون المقاطع قديمة. أعد بناء الفهرس.",
        ],
    }
    .get(lang_index(lang))
    .copied()
    .unwrap_or("")
}

fn lang_index(lang: Lang) -> usize {
    match lang {
        Lang::ZhCn => 0,
        Lang::EnUs => 1,
        Lang::Ar => 2,
    }
}

#[derive(Debug, Clone, Copy)]
struct KnowledgeTexts {
    subtitle: &'static str,
    bases_title: &'static str,
    new_base_name: &'static str,
    new_base_description: &'static str,
    create_base: &'static str,
    empty_bases: &'static str,
    empty_bases_body: &'static str,
    loading_bases: &'static str,
    select_base_title: &'static str,
    select_base_body: &'static str,
    rename: &'static str,
    delete: &'static str,
    edit: &'static str,
    back: &'static str,
    new_document: &'static str,
    search_placeholder: &'static str,
    search: &'static str,
    clear: &'static str,
    keyword_hint: &'static str,
    empty_docs: &'static str,
    empty_docs_body: &'static str,
    empty_search: &'static str,
    empty_search_body: &'static str,
    delete_base_confirm: &'static str,
    delete_doc_confirm: &'static str,
    confirm_delete: &'static str,
    cancel: &'static str,
    editor_create_title: &'static str,
    editor_edit_title: &'static str,
    title_label: &'static str,
    content_label: &'static str,
    source_label: &'static str,
    tags_label: &'static str,
    format_label: &'static str,
    format_markdown: &'static str,
    format_text: &'static str,
    save: &'static str,
    saving: &'static str,
    rename_placeholder: &'static str,
    rename_submit: &'static str,
    raw_content_note: &'static str,
    loading_documents: &'static str,
    loading_document: &'static str,
    load_more: &'static str,
    source_prefix: &'static str,
    updated_prefix: &'static str,
    search_mode_label: &'static str,
    search_mode_documents: &'static str,
    chunk_search_hint: &'static str,
    ingest_title: &'static str,
    ingest_note: &'static str,
    ingest: &'static str,
    rebuild_index: &'static str,
    retry_ingest: &'static str,
    ingesting: &'static str,
    ingest_no_job: &'static str,
    loading_ingest_job: &'static str,
    chunks_title: &'static str,
    chunks_note: &'static str,
    loading_chunks: &'static str,
    chunks_empty: &'static str,
    prev_page: &'static str,
    next_page: &'static str,
    empty_chunk_search: &'static str,
    empty_chunk_search_body: &'static str,
    bad_request_title: &'static str,
    bad_request_body: &'static str,
    unsupported_media_title: &'static str,
    unsupported_media_body: &'static str,
    response_too_large_title: &'static str,
    response_too_large_body: &'static str,
    unsupported_title: &'static str,
    unsupported_body: &'static str,
    stale_chunks_note: &'static str,
}

fn knowledge_texts(lang: Lang) -> KnowledgeTexts {
    use KnowledgeText::*;
    KnowledgeTexts {
        subtitle: kt(lang, Subtitle),
        bases_title: kt(lang, BasesTitle),
        new_base_name: kt(lang, NewBaseName),
        new_base_description: kt(lang, NewBaseDescription),
        create_base: kt(lang, CreateBase),
        empty_bases: kt(lang, EmptyBases),
        empty_bases_body: kt(lang, EmptyBasesBody),
        loading_bases: kt(lang, LoadingBases),
        select_base_title: kt(lang, SelectBaseTitle),
        select_base_body: kt(lang, SelectBaseBody),
        rename: kt(lang, Rename),
        delete: kt(lang, Delete),
        edit: kt(lang, Edit),
        back: kt(lang, Back),
        new_document: kt(lang, NewDocument),
        search_placeholder: kt(lang, SearchPlaceholder),
        search: kt(lang, Search),
        clear: kt(lang, Clear),
        keyword_hint: kt(lang, KeywordHint),
        empty_docs: kt(lang, EmptyDocs),
        empty_docs_body: kt(lang, EmptyDocsBody),
        empty_search: kt(lang, EmptySearch),
        empty_search_body: kt(lang, EmptySearchBody),
        delete_base_confirm: kt(lang, DeleteBaseConfirm),
        delete_doc_confirm: kt(lang, DeleteDocConfirm),
        confirm_delete: kt(lang, ConfirmDelete),
        cancel: kt(lang, Cancel),
        editor_create_title: kt(lang, EditorCreateTitle),
        editor_edit_title: kt(lang, EditorEditTitle),
        title_label: kt(lang, TitleLabel),
        content_label: kt(lang, ContentLabel),
        source_label: kt(lang, SourceLabel),
        tags_label: kt(lang, TagsLabel),
        format_label: kt(lang, FormatLabel),
        format_markdown: kt(lang, FormatMarkdown),
        format_text: kt(lang, FormatText),
        save: kt(lang, Save),
        saving: kt(lang, Saving),
        rename_placeholder: kt(lang, RenamePlaceholder),
        rename_submit: kt(lang, RenameSubmit),
        raw_content_note: kt(lang, RawContentNote),
        loading_documents: kt(lang, LoadingDocuments),
        loading_document: kt(lang, LoadingDocument),
        load_more: kt(lang, LoadMore),
        source_prefix: kt(lang, SourcePrefix),
        updated_prefix: kt(lang, UpdatedPrefix),
        search_mode_label: kt(lang, SearchModeLabel),
        search_mode_documents: kt(lang, SearchModeDocuments),
        chunk_search_hint: kt(lang, ChunkSearchHint),
        ingest_title: kt(lang, IngestTitle),
        ingest_note: kt(lang, IngestNote),
        ingest: kt(lang, Ingest),
        rebuild_index: kt(lang, RebuildIndex),
        retry_ingest: kt(lang, RetryIngest),
        ingesting: kt(lang, Ingesting),
        ingest_no_job: kt(lang, IngestNoJob),
        loading_ingest_job: kt(lang, LoadingIngestJob),
        chunks_title: kt(lang, ChunksTitle),
        chunks_note: kt(lang, ChunksNote),
        loading_chunks: kt(lang, LoadingChunks),
        chunks_empty: kt(lang, ChunksEmpty),
        prev_page: kt(lang, PrevPage),
        next_page: kt(lang, NextPage),
        empty_chunk_search: kt(lang, EmptyChunkSearch),
        empty_chunk_search_body: kt(lang, EmptyChunkSearchBody),
        bad_request_title: kt(lang, BadRequestTitle),
        bad_request_body: kt(lang, BadRequestBody),
        unsupported_media_title: kt(lang, UnsupportedMediaTitle),
        unsupported_media_body: kt(lang, UnsupportedMediaBody),
        response_too_large_title: kt(lang, ResponseTooLargeTitle),
        response_too_large_body: kt(lang, ResponseTooLargeBody),
        unsupported_title: kt(lang, UnsupportedTitle),
        unsupported_body: kt(lang, UnsupportedBody),
        stale_chunks_note: kt(lang, StaleChunksNote),
    }
}

fn validation_text(lang: Lang, validation: KnowledgeValidation) -> &'static str {
    use KnowledgeValidation::*;
    match validation {
        BaseName => kt(lang, KnowledgeText::ValidationBaseName),
        BaseDescription => kt(lang, KnowledgeText::ValidationBaseDescription),
        EditorTitle => kt(lang, KnowledgeText::ValidationEditorTitle),
        EditorContent => kt(lang, KnowledgeText::ValidationEditorContent),
        EditorContentTooLong => kt(lang, KnowledgeText::ValidationContentTooLong),
        EditorSource => kt(lang, KnowledgeText::ValidationSource),
        EditorTags => kt(lang, KnowledgeText::ValidationTags),
        Busy => kt(lang, KnowledgeText::ValidationBusy),
    }
}

fn error_copy(lang: Lang, error: &KnowledgeError) -> (&'static str, &'static str) {
    match error.kind {
        KnowledgeErrorKind::Validation => (
            kt(lang, KnowledgeText::ErrorTitle),
            kt(lang, KnowledgeText::ErrorBody),
        ),
        KnowledgeErrorKind::Unauthenticated => (
            kt(lang, KnowledgeText::UnauthenticatedTitle),
            kt(lang, KnowledgeText::UnauthenticatedBody),
        ),
        KnowledgeErrorKind::Forbidden => (
            kt(lang, KnowledgeText::ForbiddenTitle),
            kt(lang, KnowledgeText::ForbiddenBody),
        ),
        KnowledgeErrorKind::NotFound => (
            kt(lang, KnowledgeText::NotFoundTitle),
            kt(lang, KnowledgeText::NotFoundBody),
        ),
        KnowledgeErrorKind::UnsupportedMediaType => (
            kt(lang, KnowledgeText::UnsupportedMediaTitle),
            kt(lang, KnowledgeText::UnsupportedMediaBody),
        ),
        KnowledgeErrorKind::Http if error.status == Some(400) => (
            kt(lang, KnowledgeText::BadRequestTitle),
            kt(lang, KnowledgeText::BadRequestBody),
        ),
        KnowledgeErrorKind::ResponseTooLarge => (
            kt(lang, KnowledgeText::ResponseTooLargeTitle),
            kt(lang, KnowledgeText::ResponseTooLargeBody),
        ),
        KnowledgeErrorKind::Unsupported => (
            kt(lang, KnowledgeText::UnsupportedTitle),
            kt(lang, KnowledgeText::UnsupportedBody),
        ),
        _ => (
            kt(lang, KnowledgeText::ErrorTitle),
            kt(lang, KnowledgeText::ErrorBody),
        ),
    }
}

fn form_error_text(lang: Lang, error: &KnowledgeFormError) -> String {
    match error {
        KnowledgeFormError::Validation(validation) => validation_text(lang, *validation).to_owned(),
        KnowledgeFormError::Client(error) => error_copy(lang, error).1.to_owned(),
    }
}

fn preview_text(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    let mut preview: String = text.chars().take(max_chars).collect();
    if total > max_chars {
        preview.push('…');
    }
    preview
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

fn format_updated(timestamp_ms: i64) -> Option<String> {
    crate::chat::format_session_time(timestamp_ms)
}

// ---------------------------------------------------------------------------
// GPUI 页面
// ---------------------------------------------------------------------------

type InputEntity = Entity<InputState>;

struct KnowledgeInputs {
    base_name: InputEntity,
    base_description: InputEntity,
    rename: InputEntity,
    search: InputEntity,
    editor_title: InputEntity,
    editor_source: InputEntity,
    editor_tags: InputEntity,
    editor_content: Entity<TextareaState>,
}

/// DSH 风格 Knowledge 页面实体。宿主用
/// `cx.new(|cx| KnowledgePage::new(client, theme, lang))` 创建，订阅 [`KnowledgeEvent`]，
/// 把实体作为子元素渲染，并在主题 / 语言变化时调用 [`set_theme`](Self::set_theme) /
/// [`set_lang`](Self::set_lang)。
pub struct KnowledgePage {
    controller: KnowledgeController,
    theme: DshTheme,
    lang: Lang,
    inputs: Option<KnowledgeInputs>,
    input_lang: Option<Lang>,
    pending_base_clear: bool,
    pending_rename_fill: Option<String>,
    pending_rename_clear: bool,
    pending_search_clear: bool,
    pending_editor_fill: Option<KnowledgeDocument>,
    pending_editor_clear: bool,
    _base_name_subscription: Option<Subscription>,
    _rename_subscription: Option<Subscription>,
    _search_subscription: Option<Subscription>,
}

impl KnowledgePage {
    /// 使用真实 `ChironClient` 创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::with_source(Arc::new(ClientKnowledgeSource::new(client)), theme, lang)
    }

    /// 使用任意 [`KnowledgeSource`] 创建页面（测试 / 宿主自定义传输）。
    pub fn with_source(source: Arc<dyn KnowledgeSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: KnowledgeController::new(source),
            theme,
            lang,
            inputs: None,
            input_lang: None,
            pending_base_clear: false,
            pending_rename_fill: None,
            pending_rename_clear: false,
            pending_search_clear: false,
            pending_editor_fill: None,
            pending_editor_clear: false,
            _base_name_subscription: None,
            _rename_subscription: None,
            _search_subscription: None,
        }
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.theme
    }

    /// 切换 DSH 主题（下一次渲染生效）。
    pub fn set_theme(&mut self, theme: DshTheme) -> bool {
        if self.theme.name == theme.name {
            return false;
        }
        self.theme = theme;
        true
    }

    /// 按主题名切换（与 Shell 的主题枚举配套）。
    pub fn set_theme_name(&mut self, theme: ThemeName) -> bool {
        self.set_theme(dsh_theme_for(theme))
    }

    /// 当前界面语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言（下一次渲染同步占位符）；返回是否有变化。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 只读控制器（供集成测试与诊断；不提供绕过状态机的可变入口）。
    pub fn controller(&self) -> &KnowledgeController {
        &self.controller
    }

    /// 首次渲染自动加载知识库；已加载 / 加载中 / 失败后为空操作。
    pub fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if matches!(self.controller.bases(), KnowledgePhase::Idle) {
            self.start_load_bases(false, cx);
        }
    }

    /// 强制重新加载知识库列表。
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.start_load_bases(false, cx);
    }

    fn start_load_bases(&mut self, append: bool, cx: &mut Context<Self>) {
        let Some(load) = self.controller.begin_load_bases(append) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.list_bases(load.limit, load.offset, None).await;
            let _ = this.update(cx, |page, cx| {
                let effects = page
                    .controller
                    .finish_load_bases(load.ticket, &load, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_documents(&mut self, append: bool, cx: &mut Context<Self>) {
        let Some(load) = self.controller.begin_document_load(append) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| match load {
            KnowledgeDocumentLoad::List(request) => {
                let result = source
                    .list_documents(request.kb_id.clone(), request.limit, request.offset, None)
                    .await;
                let _ = this.update(cx, |page, cx| {
                    let effects =
                        page.controller
                            .finish_document_list(request.ticket, &request, result);
                    page.apply_effects(effects, cx);
                    cx.notify();
                });
            }
            KnowledgeDocumentLoad::Search(request) => {
                let result = source.search(request.query.clone()).await;
                let _ = this.update(cx, |page, cx| {
                    let effects =
                        page.controller
                            .finish_document_search(request.ticket, &request, result);
                    page.apply_effects(effects, cx);
                    cx.notify();
                });
            }
            KnowledgeDocumentLoad::ChunkSearch(request) => {
                let result = source.search_knowledge_chunks(request.query.clone()).await;
                let _ = this.update(cx, |page, cx| {
                    let effects =
                        page.controller
                            .finish_chunk_search(request.ticket, &request, result);
                    page.apply_effects(effects, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn start_open_document(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.controller.begin_open_document() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .get_document(request.kb_id.clone(), request.doc_id.clone())
                .await;
            let _ = this.update(cx, |page, cx| {
                let effects = page.controller.finish_open_document(request.ticket, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_ingest_job(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.controller.begin_load_ingest_job() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source.latest_ingest_job(request.doc_id.clone()).await;
            let _ = this.update(cx, |page, cx| {
                let effects =
                    page.controller
                        .finish_load_ingest_job(request.ticket, &request.doc_id, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_load_chunks(&mut self, offset: u32, cx: &mut Context<Self>) {
        let Some(load) = self.controller.begin_load_chunks(offset) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_document_chunks(load.doc_id.clone(), load.limit, load.offset)
                .await;
            let _ = this.update(cx, |page, cx| {
                let effects = page
                    .controller
                    .finish_load_chunks(load.ticket, &load, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_ingest(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.controller.begin_ingest() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .ingest_document(plan.doc_id.clone(), None, None, None)
                .await;
            let _ = this.update(cx, |page, cx| {
                let effects = page.controller.finish_ingest(plan.ticket, &plan, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_create_base(&mut self, plan: KnowledgeCreateBasePlan, cx: &mut Context<Self>) {
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source.create_base(plan.request).await;
            let _ = this.update(cx, |page, cx| {
                let effects = page.controller.finish_create_base(plan.ticket, result);
                let succeeded = page.controller.create_base_error().is_none();
                page.apply_effects(effects, cx);
                if succeeded {
                    page.pending_base_clear = true;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_rename_base(&mut self, plan: KnowledgeRenamePlan, cx: &mut Context<Self>) {
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = source
                .rename_base(plan.kb_id.clone(), plan.name.clone())
                .await;
            let _ = this.update(cx, |page, cx| {
                let effects = page
                    .controller
                    .finish_rename_base(plan.ticket, &plan, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_delete(&mut self, plan: KnowledgeDeletePlan, cx: &mut Context<Self>) {
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = match &plan.target {
                KnowledgeDeleteTarget::Base { kb_id, .. } => {
                    source.delete_base(kb_id.clone()).await
                }
                KnowledgeDeleteTarget::Document { kb_id, doc_id, .. } => {
                    source.delete_document(kb_id.clone(), doc_id.clone()).await
                }
            };
            let _ = this.update(cx, |page, cx| {
                let effects = page.controller.finish_delete(plan.ticket, &plan, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn spawn_save_editor(&mut self, plan: KnowledgeSavePlan, cx: &mut Context<Self>) {
        let source = self.controller.source().clone();
        cx.spawn(async move |this, cx| {
            let result = match &plan.request {
                KnowledgeSaveRequest::Create { kb_id, request } => {
                    source.create_document(kb_id.clone(), request.clone()).await
                }
                KnowledgeSaveRequest::Update {
                    kb_id,
                    doc_id,
                    request,
                } => {
                    source
                        .update_document(kb_id.clone(), doc_id.clone(), request.clone())
                        .await
                }
            };
            let _ = this.update(cx, |page, cx| {
                let effects = page.controller.finish_save_editor(plan.ticket, result);
                page.apply_effects(effects, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_effects(&mut self, effects: KnowledgeEffects, cx: &mut Context<Self>) {
        for event in effects.events {
            cx.emit(event);
        }
        if effects.reload_documents {
            self.start_load_documents(false, cx);
        }
        if effects.reload_document {
            self.start_open_document(cx);
        }
        if effects.reload_ingest_job {
            self.start_load_ingest_job(cx);
        }
        if effects.reload_chunks {
            self.start_load_chunks(0, cx);
        }
    }

    // ------------------------------------------------------------------ 输入框

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let texts = knowledge_texts(self.lang);
        if self.inputs.is_none() {
            let base_name =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.new_base_name));
            let subscription = cx.subscribe(
                &base_name,
                |this: &mut KnowledgePage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_create_base(cx);
                    }
                },
            );
            self._base_name_subscription = Some(subscription);
            let base_description =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.new_base_description));
            let rename =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.rename_placeholder));
            let subscription = cx.subscribe(
                &rename,
                |this: &mut KnowledgePage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_rename(cx);
                    }
                },
            );
            self._rename_subscription = Some(subscription);
            let search =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.search_placeholder));
            let subscription = cx.subscribe(
                &search,
                |this: &mut KnowledgePage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.apply_search(cx);
                    }
                },
            );
            self._search_subscription = Some(subscription);
            let editor_title =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.title_label));
            let editor_source =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.source_label));
            let editor_tags =
                cx.new(|cx| InputState::new(window, cx).placeholder(texts.tags_label));
            let editor_content = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(texts.content_label)
                    .auto_grow(5, 14)
            });
            self.inputs = Some(KnowledgeInputs {
                base_name,
                base_description,
                rename,
                search,
                editor_title,
                editor_source,
                editor_tags,
                editor_content,
            });
            self.input_lang = Some(self.lang);
        }
        if self.input_lang != Some(self.lang) {
            self.input_lang = Some(self.lang);
            let texts = knowledge_texts(self.lang);
            if let Some(inputs) = &self.inputs {
                let placeholders: [(&InputEntity, &'static str); 5] = [
                    (&inputs.base_name, texts.new_base_name),
                    (&inputs.base_description, texts.new_base_description),
                    (&inputs.rename, texts.rename_placeholder),
                    (&inputs.search, texts.search_placeholder),
                    (&inputs.editor_title, texts.title_label),
                ];
                for (input, placeholder) in placeholders {
                    input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx)
                    });
                }
                inputs.editor_source.update(cx, |state, cx| {
                    state.set_placeholder(texts.source_label, window, cx)
                });
                inputs.editor_tags.update(cx, |state, cx| {
                    state.set_placeholder(texts.tags_label, window, cx)
                });
                inputs.editor_content.update(cx, |state, cx| {
                    state.set_placeholder(texts.content_label, window, cx)
                });
            }
        }
    }

    fn read_input(
        &self,
        select: impl FnOnce(&KnowledgeInputs) -> &InputEntity,
        cx: &App,
    ) -> String {
        self.inputs
            .as_ref()
            .map(|inputs| select(inputs).read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn read_editor_content(&self, cx: &App) -> String {
        self.inputs
            .as_ref()
            .map(|inputs| inputs.editor_content.read(cx).value().to_string())
            .unwrap_or_default()
    }

    /// 在渲染时把挂起的输入框操作应用到真实 `InputState` / `TextareaState`。
    /// 异步结果不可能直接拿到 `Window`，所以用“标记 + 下一次渲染 defer_in”的方式同步。
    fn flush_pending_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pending_base_clear = self.pending_base_clear;
        let pending_rename_fill = self.pending_rename_fill.take();
        let pending_rename_clear = self.pending_rename_clear;
        let pending_search_clear = self.pending_search_clear;
        let pending_editor_fill = self.pending_editor_fill.take();
        let pending_editor_clear = self.pending_editor_clear;
        if !(pending_base_clear
            || pending_rename_fill.is_some()
            || pending_rename_clear
            || pending_search_clear
            || pending_editor_fill.is_some()
            || pending_editor_clear)
        {
            return;
        }
        self.pending_base_clear = false;
        self.pending_rename_clear = false;
        self.pending_search_clear = false;
        self.pending_editor_clear = false;
        cx.defer_in(window, move |page, window, cx| {
            let Some(inputs) = page.inputs.as_ref() else {
                cx.notify();
                return;
            };
            if pending_base_clear {
                inputs
                    .base_name
                    .update(cx, |state, cx| state.set_value("", window, cx));
                inputs
                    .base_description
                    .update(cx, |state, cx| state.set_value("", window, cx));
            }
            if pending_rename_clear {
                inputs
                    .rename
                    .update(cx, |state, cx| state.set_value("", window, cx));
            }
            if let Some(name) = pending_rename_fill {
                inputs
                    .rename
                    .update(cx, |state, cx| state.set_value(name, window, cx));
            }
            if pending_search_clear {
                inputs
                    .search
                    .update(cx, |state, cx| state.set_value("", window, cx));
            }
            if pending_editor_clear {
                inputs
                    .editor_title
                    .update(cx, |state, cx| state.set_value("", window, cx));
                inputs
                    .editor_source
                    .update(cx, |state, cx| state.set_value("", window, cx));
                inputs
                    .editor_tags
                    .update(cx, |state, cx| state.set_value("", window, cx));
                inputs
                    .editor_content
                    .update(cx, |state, cx| state.set_value("", window, cx));
            }
            if let Some(document) = pending_editor_fill {
                inputs.editor_title.update(cx, |state, cx| {
                    state.set_value(document.summary.title.clone(), window, cx)
                });
                inputs.editor_source.update(cx, |state, cx| {
                    state.set_value(
                        document.summary.source.clone().unwrap_or_default(),
                        window,
                        cx,
                    )
                });
                inputs.editor_tags.update(cx, |state, cx| {
                    state.set_value(document.summary.tags.join(", "), window, cx)
                });
                inputs.editor_content.update(cx, |state, cx| {
                    state.set_value(document.content.clone(), window, cx)
                });
            }
            cx.notify();
        });
    }

    // ------------------------------------------------------------------ 动作

    fn submit_create_base(&mut self, cx: &mut Context<Self>) {
        let name = self.read_input(|inputs| &inputs.base_name, cx);
        let description = self.read_input(|inputs| &inputs.base_description, cx);
        if let Ok(plan) = self.controller.begin_create_base(&name, &description) {
            self.spawn_create_base(plan, cx);
        }
        cx.notify();
    }

    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let name = self.read_input(|inputs| &inputs.rename, cx);
        if let Ok(plan) = self.controller.begin_rename_base(&name) {
            self.spawn_rename_base(plan, cx);
        }
        cx.notify();
    }

    fn apply_search(&mut self, cx: &mut Context<Self>) {
        let text = self.read_input(|inputs| &inputs.search, cx);
        self.controller.set_documents_search(text);
        self.start_load_documents(false, cx);
    }

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_bases(false, cx);
    }

    fn on_load_more_bases_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_bases(true, cx);
    }

    fn on_retry_bases_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_bases(false, cx);
    }

    fn on_select_base(&mut self, kb_id: &str, cx: &mut Context<Self>) {
        if self.controller.select_base(kb_id) {
            self.pending_search_clear = true;
            self.pending_rename_clear = true;
            cx.emit(KnowledgeEvent::SelectionChanged {
                base_id: Some(kb_id.to_owned()),
                document_id: None,
            });
            self.start_load_documents(false, cx);
        }
        cx.notify();
    }

    fn on_create_base_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.submit_create_base(cx);
    }

    fn on_start_rename_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(name) = self.controller.start_rename() {
            self.pending_rename_fill = Some(name);
        }
        cx.notify();
    }

    fn on_rename_submit_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.submit_rename(cx);
    }

    fn on_cancel_rename_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.cancel_rename();
        cx.notify();
    }

    fn on_delete_base_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(base) = self.controller.selected_base_record().cloned() {
            self.controller.request_delete(KnowledgeDeleteTarget::Base {
                kb_id: base.id,
                name: base.name,
            });
        }
        cx.notify();
    }

    fn on_delete_document_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(kb_id) = self.controller.selected_base().map(str::to_owned) else {
            return;
        };
        let Some(doc_id) = self.controller.selected_document().map(str::to_owned) else {
            return;
        };
        let title = match self.controller.document() {
            KnowledgePhase::Ready(document) => document.summary.title.clone(),
            _ => String::new(),
        };
        self.controller
            .request_delete(KnowledgeDeleteTarget::Document {
                kb_id,
                doc_id,
                title,
            });
        cx.notify();
    }

    fn on_confirm_delete_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(plan) = self.controller.begin_delete() {
            self.spawn_delete(plan, cx);
        }
        cx.notify();
    }

    fn on_cancel_delete_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.cancel_delete();
        cx.notify();
    }

    fn on_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.apply_search(cx);
    }

    fn on_search_mode_click(&mut self, mode: Option<KnowledgeSearchMode>, cx: &mut Context<Self>) {
        if self.controller.set_search_mode(mode) && self.controller.is_search_active() {
            self.apply_search(cx);
        } else {
            cx.notify();
        }
    }

    fn on_clear_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.pending_search_clear = true;
        self.controller.set_documents_search("");
        self.start_load_documents(false, cx);
    }

    fn on_load_more_documents_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_load_documents(true, cx);
    }

    fn on_retry_documents_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_documents(false, cx);
    }

    fn on_ingest_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_ingest(cx);
    }

    fn on_retry_ingest_job_click(
        &mut self,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_load_ingest_job(cx);
    }

    fn on_retry_chunks_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_chunks(0, cx);
    }

    fn on_chunks_prev_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let target = match self.controller.chunks() {
            KnowledgePhase::Ready(page) if page.offset > 0 => {
                Some(page.offset.saturating_sub(page.limit))
            }
            _ => None,
        };
        if let Some(offset) = target {
            self.start_load_chunks(offset, cx);
        }
    }

    fn on_chunks_next_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let target = match self.controller.chunks() {
            KnowledgePhase::Ready(page) if page.has_more() => {
                Some(page.offset.saturating_add(page.items.len() as u32))
            }
            _ => None,
        };
        if let Some(offset) = target {
            self.start_load_chunks(offset, cx);
        }
    }

    fn on_open_document(&mut self, doc_id: &str, cx: &mut Context<Self>) {
        if self.controller.select_document(doc_id) {
            self.start_open_document(cx);
        }
        cx.notify();
    }

    fn on_back_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.clear_document_selection();
        cx.notify();
    }

    fn on_retry_document_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_open_document(cx);
    }

    fn on_new_document_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.start_editor_create() {
            self.pending_editor_clear = true;
        }
        cx.notify();
    }

    fn on_edit_document_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.start_editor_edit()
            && let KnowledgePhase::Ready(document) = self.controller.document().clone()
        {
            self.pending_editor_fill = Some(document);
        }
        cx.notify();
    }

    fn on_cancel_editor_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.cancel_editor();
        cx.notify();
    }

    fn on_format_click(&mut self, format: &str, cx: &mut Context<Self>) {
        if self.controller.set_editor_format(format) {
            cx.notify();
        }
    }

    fn on_save_editor_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let input = KnowledgeEditorInput {
            title: self.read_input(|inputs| &inputs.editor_title, cx),
            content: self.read_editor_content(cx),
            source: self.read_input(|inputs| &inputs.editor_source, cx),
            tags: self.read_input(|inputs| &inputs.editor_tags, cx),
        };
        if let Ok(plan) = self.controller.begin_save_editor(&input) {
            self.spawn_save_editor(plan, cx);
        }
        cx.notify();
    }
}

// ---------------------------------------------------------------------------
// 渲染辅助
// ---------------------------------------------------------------------------

impl KnowledgePage {
    fn card(palette: Palette) -> Div {
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
    }

    fn section_label(text: &'static str, palette: Palette) -> AnyElement {
        apply_type(
            div().text_color(color(palette.label.tertiary)),
            DSH_TYPE_SMALL_STRONG,
        )
        .child(text)
        .into_any_element()
    }

    fn small_text(text: impl Into<SharedString>, palette: Palette) -> AnyElement {
        apply_type(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(palette.label.secondary)),
            DSH_TYPE_SMALL,
        )
        .child(text.into())
        .into_any_element()
    }

    fn error_line(text: String, palette: Palette) -> AnyElement {
        apply_type(
            div()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(palette.accessible.error)),
            DSH_TYPE_SMALL,
        )
        .child(text)
        .into_any_element()
    }

    fn state_card(
        palette: Palette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: String,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
            .items_center()
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_20))
            .child(
                div()
                    .size(px(KNOWLEDGE_STATE_ICON_SIZE))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(color(palette.bg.layer_2))
                    .child(Icon::new(icon).size(18.0).color(color(icon_color))),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(title),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .max_w(px(440.0))
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(body),
            )
            .when_some(action, |this, action| this.child(action))
            .into_any_element()
    }

    fn retry_button(
        id: &'static str,
        palette: Palette,
        lang: Lang,
        handler: fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Button::outline(id, palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(tr(lang, Msg::Retry))
            .accessibility_id(id)
            .on_click(cx.listener(handler))
            .into_any_element()
    }

    fn error_panel(
        palette: Palette,
        lang: Lang,
        error: &KnowledgeError,
        retry: Option<AnyElement>,
    ) -> AnyElement {
        let (title, body) = error_copy(lang, error);
        let (icon, icon_color) = match error.kind {
            KnowledgeErrorKind::Unauthenticated => {
                (IconKind::CircleAlert, palette.accessible.warning)
            }
            KnowledgeErrorKind::Forbidden => (IconKind::CircleAlert, palette.accessible.warning),
            KnowledgeErrorKind::NotFound => (IconKind::Info, palette.label.secondary),
            _ => (IconKind::TriangleAlert, palette.accessible.error),
        };
        Self::state_card(palette, icon, icon_color, title, body.to_owned(), retry)
    }

    fn loading_card(palette: Palette, label: &'static str) -> AnyElement {
        Self::card(palette)
            .flex_row()
            .items_center()
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_16))
            .child(
                Icon::new(IconKind::Spinner)
                    .size(16.0)
                    .color(color(palette.label.tertiary)),
            )
            .child(
                apply_type(
                    div().min_w_0().text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(label),
            )
            .into_any_element()
    }

    fn page_header(&self, palette: Palette, lang: Lang) -> AnyElement {
        let texts = knowledge_texts(lang);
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
                    DSH_TYPE_SMALL_STRONG,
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
                .child(tr(lang, Msg::NavKnowledge)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(texts.subtitle),
            )
            .into_any_element()
    }

    fn render_bases_card(
        &mut self,
        window: &mut Window,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let inputs = self
            .inputs
            .as_ref()
            .expect("inputs are initialized before render");
        let mut column = Self::card(palette)
            .gap(px(DSH_SPACE_10))
            .p(px(DSH_SPACE_12))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(Self::section_label(texts.bases_title, palette))
                    .child(
                        IconButton::new(
                            "knowledge-refresh",
                            palette,
                            IconKind::Refresh,
                            texts.bases_title,
                        )
                        .size(ButtonSize::Sm)
                        .disabled(self.controller.is_mutating())
                        .on_click(cx.listener(Self::on_refresh_click)),
                    ),
            )
            .child(
                InputField::new(&inputs.base_name, palette)
                    .aria_label(texts.new_base_name)
                    .accessibility_id("knowledge.base.name"),
            )
            .child(
                InputField::new(&inputs.base_description, palette)
                    .aria_label(texts.new_base_description)
                    .accessibility_id("knowledge.base.description"),
            )
            .child(
                Button::primary("knowledge-create-base", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Plus)
                    .label(texts.create_base)
                    .disabled(self.controller.is_mutating())
                    .accessibility_id("knowledge.base.create")
                    .on_click(cx.listener(Self::on_create_base_click)),
            );

        if let Some(error) = self.controller.create_base_error() {
            column = column.child(Self::error_line(form_error_text(lang, error), palette));
        }

        let bases = self.controller.bases().clone();
        let selected = self.controller.selected_base().map(str::to_owned);
        match bases {
            KnowledgePhase::Idle | KnowledgePhase::Loading => {
                column = column.child(Self::loading_card(palette, texts.loading_bases));
            }
            KnowledgePhase::Failed(error) => {
                let retry = Self::retry_button(
                    "knowledge-bases-retry",
                    palette,
                    lang,
                    Self::on_retry_bases_click,
                    cx,
                );
                column = column.child(Self::error_panel(palette, lang, &error, Some(retry)));
            }
            KnowledgePhase::Ready(page) if page.items.is_empty() => {
                column = column.child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(texts.empty_bases)
                    .child(" ")
                    .child(texts.empty_bases_body),
                );
            }
            KnowledgePhase::Ready(page) => {
                let has_more = page.has_more();
                for base in &page.items {
                    let focus = keyed_focus_handle(
                        window,
                        cx,
                        ElementId::Name(format!("__chiron_knowledge_base_{}", base.id).into()),
                    );
                    let kb_id = base.id.clone();
                    let is_selected = selected.as_deref() == Some(base.id.as_str());
                    column = column.child(
                        div()
                            .id(ElementId::Name(
                                format!("knowledge-base-row-{}", base.id).into(),
                            ))
                            .role(Role::Button)
                            .tab_index(0)
                            .track_focus(&focus)
                            .aria_label(base.name.clone())
                            .accessibility_id(format!("knowledge.base.{}", base.id))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(DSH_SPACE_8))
                            .w_full()
                            .min_w_0()
                            .px(px(DSH_SPACE_10))
                            .py(px(DSH_SPACE_8))
                            .rounded(px(DSH_RADIUS_MD))
                            .border(px(DSH_HAIRLINE_WIDTH))
                            .border_color(color(if is_selected {
                                palette.border.selected
                            } else {
                                palette.border.l2
                            }))
                            .bg(color(if is_selected {
                                palette.interactive.selected_fill
                            } else {
                                palette.bg.layer_1
                            }))
                            .cursor_pointer()
                            .hover(|style| style.bg(color(palette.interactive.hover)))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.on_select_base(&kb_id, cx)),
                            )
                            .child(
                                Icon::new(IconKind::BookOpen)
                                    .size(14.0)
                                    .color(color(palette.label.secondary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL,
                                )
                                .child(base.name.clone()),
                            ),
                    );
                }
                if has_more {
                    column = column.child(
                        Button::outline("knowledge-bases-more", palette)
                            .size(ButtonSize::Sm)
                            .label(texts.load_more)
                            .accessibility_id("knowledge.bases.more")
                            .on_click(cx.listener(Self::on_load_more_bases_click)),
                    );
                }
            }
        }
        column.into_any_element()
    }

    fn render_document_row(
        &self,
        window: &mut Window,
        palette: Palette,
        summary: &KnowledgeDocumentSummary,
        snippet: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name(format!("__chiron_knowledge_doc_{}", summary.id).into()),
        );
        let doc_id = summary.id.clone();
        let mut row = div()
            .id(ElementId::Name(
                format!("knowledge-doc-row-{}", summary.id).into(),
            ))
            .role(Role::Button)
            .tab_index(0)
            .track_focus(&focus)
            .aria_label(summary.title.clone())
            .accessibility_id(format!("knowledge.document.{}", summary.id))
            .v_flex()
            .gap(px(DSH_SPACE_4))
            .w_full()
            .min_w_0()
            .px(px(DSH_SPACE_12))
            .py(px(DSH_SPACE_10))
            .rounded(px(DSH_RADIUS_LG))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .cursor_pointer()
            .hover(|style| style.bg(color(palette.interactive.hover)))
            .on_click(cx.listener(move |this, _, _, cx| this.on_open_document(&doc_id, cx)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        Icon::new(IconKind::FileText)
                            .size(14.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(summary.title.clone()),
                    )
                    .child(
                        apply_type(
                            div().flex_none().text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format_bytes(summary.content_bytes)),
                    ),
            );
        let mut meta: Vec<AnyElement> = Vec::new();
        meta.push(
            apply_type(
                div().flex_none().text_color(color(palette.label.tertiary)),
                DSH_TYPE_MICRO,
            )
            .child(summary.format.clone())
            .into_any_element(),
        );
        if let Some(source) = &summary.source {
            meta.push(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(source.clone())
                .into_any_element(),
            );
        }
        for tag in &summary.tags {
            meta.push(
                apply_type(
                    div()
                        .flex_none()
                        .px(px(DSH_SPACE_6))
                        .py(px(2.0))
                        .rounded(px(DSH_RADIUS_MD))
                        .bg(color(palette.bg.layer_2))
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO,
                )
                .child(tag.clone())
                .into_any_element(),
            );
        }
        row = row.child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .items_center()
                .gap(px(DSH_SPACE_6))
                .w_full()
                .min_w_0()
                .children(meta),
        );
        if let Some(snippet) = snippet {
            row = row.child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(snippet.to_owned()),
            );
        }
        row.into_any_element()
    }

    fn render_chunk_search_hit(
        &self,
        window: &mut Window,
        palette: Palette,
        hit: &KnowledgeChunkSearchHit,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name(format!("__chiron_knowledge_chunk_hit_{}", hit.chunk_id).into()),
        );
        let doc_id = hit.document_id.clone();
        let mut row = div()
            .id(ElementId::Name(
                format!("knowledge-chunk-hit-{}", hit.chunk_id).into(),
            ))
            .role(Role::Button)
            .tab_index(0)
            .track_focus(&focus)
            .aria_label(hit.title.clone())
            .accessibility_id(format!("knowledge.chunk_hit.{}", hit.chunk_id))
            .v_flex()
            .gap(px(DSH_SPACE_4))
            .w_full()
            .min_w_0()
            .px(px(DSH_SPACE_12))
            .py(px(DSH_SPACE_10))
            .rounded(px(DSH_RADIUS_LG))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .cursor_pointer()
            .hover(|style| style.bg(color(palette.interactive.hover)))
            .on_click(cx.listener(move |this, _, _, cx| this.on_open_document(&doc_id, cx)))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        Icon::new(IconKind::FileText)
                            .size(14.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(hit.title.clone()),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_none()
                                .px(px(DSH_SPACE_6))
                                .py(px(2.0))
                                .rounded(px(DSH_RADIUS_MD))
                                .bg(color(palette.bg.layer_2))
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format!("#{}", hit.chunk_index)),
                    ),
            );
        if let Some(heading) = &hit.heading {
            row = row.child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(format!("heading: {heading}")),
            );
        }
        row = row.child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_SMALL,
            )
            .child(hit.snippet.clone()),
        );
        row = row.child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_MICRO,
            )
            .child(format!(
                "rank {} · score {:.3} · offset {} (char {} / byte {}) · {}",
                hit.rank, hit.score, hit.offset, hit.char_offset, hit.byte_offset, hit.chunk_id
            )),
        );
        row.into_any_element()
    }

    fn chip(
        key: String,
        label: impl Into<SharedString>,
        selected: bool,
        palette: Palette,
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
        let text_color = if selected {
            palette.label.primary
        } else {
            palette.label.secondary
        };
        div()
            .id(ElementId::Name(
                format!("__chiron_knowledge_chip_{key}").into(),
            ))
            .role(Role::Button)
            .tab_index(0)
            .track_focus(&focus)
            .aria_label(label.clone())
            .accessibility_id(key)
            .flex()
            .flex_row()
            .items_center()
            .px(px(DSH_SPACE_10))
            .py(px(DSH_SPACE_4))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(border))
            .bg(color(bg))
            .cursor_pointer()
            .hover(|style| style.bg(color(palette.interactive.hover)))
            .on_click(on_click)
            .child(apply_type(div().text_color(color(text_color)), DSH_TYPE_SMALL).child(label))
            .into_any_element()
    }

    fn render_documents_pane(
        &mut self,
        window: &mut Window,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let inputs = self
            .inputs
            .as_ref()
            .expect("inputs are initialized before render");
        let search_active = self.controller.is_search_active();
        let busy = self.controller.is_mutating();
        let search_mode = self.controller.search_mode();
        let hint = if search_mode.is_some() {
            texts.chunk_search_hint
        } else {
            texts.keyword_hint
        };
        let mut pane = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_10));
        pane = pane.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(DSH_SPACE_8))
                .w_full()
                .min_w_0()
                .child(
                    div().flex_1().min_w_0().child(
                        InputField::new(&inputs.search, palette)
                            .aria_label(texts.search_placeholder)
                            .accessibility_id("knowledge.search"),
                    ),
                )
                .child(
                    Button::outline("knowledge-search", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Search)
                        .label(texts.search)
                        .accessibility_id("knowledge.search.submit")
                        .on_click(cx.listener(Self::on_search_click)),
                )
                .when(search_active, |this| {
                    this.child(
                        Button::ghost("knowledge-search-clear", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Close)
                            .label(texts.clear)
                            .accessibility_id("knowledge.search.clear")
                            .on_click(cx.listener(Self::on_clear_search_click)),
                    )
                }),
        );
        pane = pane.child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .items_center()
                .gap(px(DSH_SPACE_6))
                .w_full()
                .min_w_0()
                .child(
                    apply_type(
                        div().flex_none().text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(texts.search_mode_label),
                )
                .child(self.render_search_mode_chip(
                    window,
                    palette,
                    "documents",
                    texts.search_mode_documents,
                    None,
                    search_mode,
                    cx,
                ))
                .child(self.render_search_mode_chip(
                    window,
                    palette,
                    "keyword",
                    KnowledgeSearchMode::Keyword.as_str(),
                    Some(KnowledgeSearchMode::Keyword),
                    search_mode,
                    cx,
                ))
                .child(self.render_search_mode_chip(
                    window,
                    palette,
                    "chunk",
                    KnowledgeSearchMode::Chunk.as_str(),
                    Some(KnowledgeSearchMode::Chunk),
                    search_mode,
                    cx,
                ))
                .child(self.render_search_mode_chip(
                    window,
                    palette,
                    "hybrid",
                    KnowledgeSearchMode::Hybrid.as_str(),
                    Some(KnowledgeSearchMode::Hybrid),
                    search_mode,
                    cx,
                )),
        );
        pane = pane.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .justify_between()
                .gap(px(DSH_SPACE_8))
                .w_full()
                .min_w_0()
                .child(
                    apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(hint),
                )
                .child(
                    Button::primary("knowledge-new-document", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Plus)
                        .label(texts.new_document)
                        .disabled(busy)
                        .accessibility_id("knowledge.document.new")
                        .on_click(cx.listener(Self::on_new_document_click)),
                ),
        );
        if let Some(error) = self.controller.action_error() {
            let (title, body) = error_copy(lang, error);
            pane = pane.child(Self::error_line(format!("{title}: {body}"), palette));
        }

        let search_state = self.controller.search_state().cloned();
        let chunk_search_state = self.controller.chunk_search_state().cloned();
        if search_active {
            if search_mode.is_some() {
                match chunk_search_state {
                    Some(state) => match state.phase {
                        KnowledgePhase::Idle | KnowledgePhase::Loading => {
                            pane = pane.child(Self::loading_card(palette, texts.loading_documents));
                        }
                        KnowledgePhase::Failed(error) => {
                            let retry = Self::retry_button(
                                "knowledge-chunk-search-retry",
                                palette,
                                lang,
                                Self::on_retry_documents_click,
                                cx,
                            );
                            pane =
                                pane.child(Self::error_panel(palette, lang, &error, Some(retry)));
                        }
                        KnowledgePhase::Ready(page) => {
                            if page.items.is_empty() {
                                pane = pane.child(Self::state_card(
                                    palette,
                                    IconKind::Search,
                                    palette.label.secondary,
                                    texts.empty_chunk_search,
                                    texts.empty_chunk_search_body.to_owned(),
                                    None,
                                ));
                            } else {
                                pane = pane.child(Self::small_text(
                                    format!(
                                        "{} / {} · {} · {}",
                                        page.items.len(),
                                        page.total,
                                        page.mode,
                                        page.backend
                                    ),
                                    palette,
                                ));
                                for hit in &page.items {
                                    pane = pane.child(
                                        self.render_chunk_search_hit(window, palette, hit, cx),
                                    );
                                }
                                if page.has_more() {
                                    pane = pane.child(
                                        Button::outline("knowledge-chunk-search-more", palette)
                                            .size(ButtonSize::Sm)
                                            .label(texts.load_more)
                                            .accessibility_id("knowledge.chunk_search.more")
                                            .on_click(
                                                cx.listener(Self::on_load_more_documents_click),
                                            ),
                                    );
                                }
                            }
                        }
                    },
                    None => {
                        pane = pane.child(Self::loading_card(palette, texts.loading_documents));
                    }
                }
            } else {
                match search_state {
                    Some(state) => match state.phase {
                        KnowledgePhase::Idle | KnowledgePhase::Loading => {
                            pane = pane.child(Self::loading_card(palette, texts.loading_documents));
                        }
                        KnowledgePhase::Failed(error) => {
                            let retry = Self::retry_button(
                                "knowledge-search-retry",
                                palette,
                                lang,
                                Self::on_retry_documents_click,
                                cx,
                            );
                            pane =
                                pane.child(Self::error_panel(palette, lang, &error, Some(retry)));
                        }
                        KnowledgePhase::Ready(page) => {
                            if page.items.is_empty() {
                                pane = pane.child(Self::state_card(
                                    palette,
                                    IconKind::Search,
                                    palette.label.secondary,
                                    texts.empty_search,
                                    texts.empty_search_body.to_owned(),
                                    None,
                                ));
                            } else {
                                for hit in &page.items {
                                    let row = self.render_document_row(
                                        window,
                                        palette,
                                        &hit.document,
                                        Some(&hit.snippet),
                                        cx,
                                    );
                                    pane = pane.child(row);
                                }
                                if page.has_more() {
                                    pane = pane.child(
                                        Button::outline("knowledge-search-more", palette)
                                            .size(ButtonSize::Sm)
                                            .label(texts.load_more)
                                            .accessibility_id("knowledge.search.more")
                                            .on_click(
                                                cx.listener(Self::on_load_more_documents_click),
                                            ),
                                    );
                                }
                            }
                        }
                    },
                    None => {
                        pane = pane.child(Self::loading_card(palette, texts.loading_documents));
                    }
                }
            }
        } else {
            match self.controller.documents().clone() {
                KnowledgePhase::Idle | KnowledgePhase::Loading => {
                    pane = pane.child(Self::loading_card(palette, texts.loading_documents));
                }
                KnowledgePhase::Failed(error) => {
                    let retry = Self::retry_button(
                        "knowledge-documents-retry",
                        palette,
                        lang,
                        Self::on_retry_documents_click,
                        cx,
                    );
                    pane = pane.child(Self::error_panel(palette, lang, &error, Some(retry)));
                }
                KnowledgePhase::Ready(page) => {
                    if page.items.is_empty() {
                        pane = pane.child(Self::state_card(
                            palette,
                            IconKind::FileText,
                            palette.label.secondary,
                            texts.empty_docs,
                            texts.empty_docs_body.to_owned(),
                            None,
                        ));
                    } else {
                        for summary in &page.items {
                            let row = self.render_document_row(window, palette, summary, None, cx);
                            pane = pane.child(row);
                        }
                        if page.has_more() {
                            pane = pane.child(
                                Button::outline("knowledge-documents-more", palette)
                                    .size(ButtonSize::Sm)
                                    .label(texts.load_more)
                                    .accessibility_id("knowledge.documents.more")
                                    .on_click(cx.listener(Self::on_load_more_documents_click)),
                            );
                        }
                    }
                }
            }
        }
        pane.into_any_element()
    }

    fn render_delete_confirm(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let target = self.controller.deleting()?;
        let texts = knowledge_texts(lang);
        let message = match target {
            KnowledgeDeleteTarget::Base { name, .. } => {
                format!("{} ({name})", texts.delete_base_confirm)
            }
            KnowledgeDeleteTarget::Document { title, .. } => {
                if title.is_empty() {
                    texts.delete_doc_confirm.to_owned()
                } else {
                    format!("{} ({title})", texts.delete_doc_confirm)
                }
            }
        };
        let busy = self.controller.is_mutating();
        let mut confirm = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_6))
            .p(px(DSH_SPACE_12))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.interactive.hover_danger))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(
                        Icon::new(IconKind::TriangleAlert)
                            .size(16.0)
                            .color(color(palette.accessible.error)),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(message),
                    )
                    .child(
                        Button::danger("knowledge-delete-confirm", palette)
                            .size(ButtonSize::Sm)
                            .label(texts.confirm_delete)
                            .disabled(busy)
                            .accessibility_id("knowledge.delete.confirm")
                            .on_click(cx.listener(Self::on_confirm_delete_click)),
                    )
                    .child(
                        Button::ghost("knowledge-delete-cancel", palette)
                            .size(ButtonSize::Sm)
                            .label(texts.cancel)
                            .disabled(busy)
                            .accessibility_id("knowledge.delete.cancel")
                            .on_click(cx.listener(Self::on_cancel_delete_click)),
                    ),
            );
        if let Some(error) = self.controller.delete_error() {
            let (_, body) = error_copy(lang, error);
            confirm = confirm.child(Self::error_line(body.to_owned(), palette));
        }
        Some(confirm.into_any_element())
    }

    fn render_format_chip(
        &self,
        window: &mut Window,
        palette: Palette,
        format: &'static str,
        label: &'static str,
        current: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = current == format;
        let focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name(format!("__chiron_knowledge_format_{format}").into()),
        );
        Self::chip(
            format!("knowledge.format.{format}").to_owned(),
            label,
            selected,
            palette,
            focus,
            cx.listener(move |this, _, _, cx| {
                this.on_format_click(format, cx);
            }),
        )
    }

    fn render_search_mode_chip(
        &self,
        window: &mut Window,
        palette: Palette,
        key: &'static str,
        label: &'static str,
        mode: Option<KnowledgeSearchMode>,
        current: Option<KnowledgeSearchMode>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus = keyed_focus_handle(
            window,
            cx,
            ElementId::Name(format!("__chiron_knowledge_search_mode_{key}").into()),
        );
        Self::chip(
            format!("knowledge.search.mode.{key}"),
            label,
            current == mode,
            palette,
            focus,
            cx.listener(move |this, _, _, cx| {
                this.on_search_mode_click(mode, cx);
            }),
        )
    }

    fn render_editor(
        &mut self,
        window: &mut Window,
        palette: Palette,
        lang: Lang,
        editor: KnowledgeEditor,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let inputs = self
            .inputs
            .as_ref()
            .expect("inputs are initialized before render");
        let busy = self.controller.is_mutating();
        let title = match editor.mode {
            KnowledgeEditorMode::Create => texts.editor_create_title,
            KnowledgeEditorMode::Edit => texts.editor_edit_title,
        };
        let format_markdown = self.render_format_chip(
            window,
            palette,
            KNOWLEDGE_FORMAT_MARKDOWN,
            texts.format_markdown,
            &editor.format,
            cx,
        );
        let format_text = self.render_format_chip(
            window,
            palette,
            "text",
            texts.format_text,
            &editor.format,
            cx,
        );
        let mut card = Self::card(palette)
            .gap(px(DSH_SPACE_12))
            .p(px(DSH_SPACE_16))
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_BASE_16_STRONG,
                )
                .child(title),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(Self::section_label(texts.title_label, palette))
                    .child(
                        InputField::new(&inputs.editor_title, palette)
                            .aria_label(texts.title_label)
                            .accessibility_id("knowledge.editor.title"),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_6))
                    .child(Self::section_label(texts.format_label, palette))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_6))
                            .child(format_markdown)
                            .child(format_text),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(Self::section_label(texts.source_label, palette))
                    .child(
                        InputField::new(&inputs.editor_source, palette)
                            .aria_label(texts.source_label)
                            .accessibility_id("knowledge.editor.source"),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(Self::section_label(texts.tags_label, palette))
                    .child(
                        InputField::new(&inputs.editor_tags, palette)
                            .aria_label(texts.tags_label)
                            .accessibility_id("knowledge.editor.tags"),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_4))
                    .child(Self::section_label(texts.content_label, palette))
                    .child(
                        TextareaField::new(&inputs.editor_content, palette)
                            .min_height(220.0)
                            .aria_label(texts.content_label)
                            .accessibility_id("knowledge.editor.content"),
                    ),
            );
        if let Some(error) = &editor.error {
            card = card.child(Self::error_line(form_error_text(lang, error), palette));
        }
        if editor.mode == KnowledgeEditorMode::Edit && editor.doc_id.is_some() {
            card = card.child(self.render_ingest_panel(palette, lang, cx));
        }
        card.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(DSH_SPACE_8))
                .w_full()
                .min_w_0()
                .child(
                    Button::primary("knowledge-editor-save", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Check)
                        .label(if busy { texts.saving } else { texts.save })
                        .disabled(busy)
                        .accessibility_id("knowledge.editor.save")
                        .on_click(cx.listener(Self::on_save_editor_click)),
                )
                .child(
                    Button::ghost("knowledge-editor-cancel", palette)
                        .size(ButtonSize::Sm)
                        .label(texts.cancel)
                        .disabled(busy)
                        .accessibility_id("knowledge.editor.cancel")
                        .on_click(cx.listener(Self::on_cancel_editor_click)),
                )
                .child(
                    apply_type(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(texts.raw_content_note),
                ),
        )
        .into_any_element()
    }

    fn render_ingest_panel(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let busy = self.controller.is_mutating();
        let ingesting = self.controller.is_ingesting();
        let job_state = self.controller.ingest_job();
        let retryable = self.controller.ingest_error().is_some()
            || matches!(job_state, KnowledgePhase::Ready(Some(job)) if job.is_failed());
        let action_label = if ingesting {
            texts.ingesting
        } else if retryable {
            texts.retry_ingest
        } else if matches!(job_state, KnowledgePhase::Ready(Some(job)) if job.is_succeeded()) {
            texts.rebuild_index
        } else {
            texts.ingest
        };
        let stale = match (self.controller.document(), job_state) {
            (KnowledgePhase::Ready(document), KnowledgePhase::Ready(Some(job))) => {
                document.summary.updated_at > job.updated_at
            }
            _ => false,
        };
        let mut card = Self::card(palette)
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_12))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .justify_between()
                    .gap(px(DSH_SPACE_8))
                    .w_full()
                    .min_w_0()
                    .child(Self::section_label(texts.ingest_title, palette))
                    .child(
                        Button::primary("knowledge-ingest", palette)
                            .size(ButtonSize::Sm)
                            .icon(IconKind::Refresh)
                            .label(action_label)
                            .disabled(busy)
                            .accessibility_id("knowledge.ingest")
                            .on_click(cx.listener(Self::on_ingest_click)),
                    ),
            )
            .child(Self::small_text(texts.ingest_note, palette));
        if let Some(error) = self.controller.ingest_error() {
            let (title, body) = error_copy(lang, error);
            card = card.child(Self::error_line(format!("{title}: {body}"), palette));
        }
        match job_state {
            KnowledgePhase::Idle | KnowledgePhase::Loading => {
                card = card.child(Self::small_text(texts.loading_ingest_job, palette));
            }
            KnowledgePhase::Failed(error) => {
                let (title, body) = error_copy(lang, error);
                card = card.child(Self::error_line(format!("{title}: {body}"), palette));
                card = card.child(Self::retry_button(
                    "knowledge-ingest-job-retry",
                    palette,
                    lang,
                    Self::on_retry_ingest_job_click,
                    cx,
                ));
            }
            KnowledgePhase::Ready(None) => {
                card = card.child(Self::small_text(texts.ingest_no_job, palette));
            }
            KnowledgePhase::Ready(Some(job)) => {
                card = card.child(Self::small_text(
                    format!(
                        "status: {} · progress: {}% · chunks: {}/{}",
                        job.status, job.progress, job.processed_chunks, job.total_chunks
                    ),
                    palette,
                ));
                if let Some(error) = &job.error {
                    card = card.child(Self::error_line(format!("error: {error}"), palette));
                }
            }
        }
        if stale {
            card = card.child(Self::small_text(texts.stale_chunks_note, palette));
        }
        card.into_any_element()
    }

    fn render_chunk_row(
        palette: Palette,
        chunk: &KnowledgeChunk,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row = div()
            .v_flex()
            .gap(px(DSH_SPACE_4))
            .w_full()
            .min_w_0()
            .px(px(DSH_SPACE_10))
            .py(px(DSH_SPACE_8))
            .rounded(px(DSH_RADIUS_MD))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.base))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div()
                                .flex_none()
                                .px(px(DSH_SPACE_6))
                                .py(px(2.0))
                                .rounded(px(DSH_RADIUS_MD))
                                .bg(color(palette.bg.layer_2))
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format!("#{}", chunk.chunk_index)),
                    )
                    .when_some(chunk.heading.clone(), |this, heading| {
                        this.child(
                            apply_type(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(format!("heading: {heading}")),
                        )
                    }),
            )
            .child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_SMALL,
                )
                .child(preview_text(&chunk.content, 240)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(format!(
                    "chars {}–{} · bytes {}–{} · {} chars / {} bytes · offsets char {} / byte {}",
                    chunk.char_offset,
                    chunk.char_offset.saturating_add(chunk.char_count),
                    chunk.byte_offset,
                    chunk.byte_offset.saturating_add(chunk.byte_count),
                    chunk.char_count,
                    chunk.byte_count,
                    chunk.char_offset,
                    chunk.byte_offset
                )),
            );
        row.into_any_element()
    }

    fn render_chunks_panel(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let busy = self.controller.is_mutating();
        let mut card = Self::card(palette)
            .gap(px(DSH_SPACE_8))
            .p(px(DSH_SPACE_12))
            .child(Self::section_label(texts.chunks_title, palette))
            .child(Self::small_text(texts.chunks_note, palette));
        match self.controller.chunks().clone() {
            KnowledgePhase::Idle | KnowledgePhase::Loading => {
                card = card.child(Self::small_text(texts.loading_chunks, palette));
            }
            KnowledgePhase::Failed(error) => {
                let (title, body) = error_copy(lang, &error);
                card = card.child(Self::error_line(format!("{title}: {body}"), palette));
                card = card.child(Self::retry_button(
                    "knowledge-chunks-retry",
                    palette,
                    lang,
                    Self::on_retry_chunks_click,
                    cx,
                ));
            }
            KnowledgePhase::Ready(page) => {
                if page.items.is_empty() {
                    card = card.child(Self::small_text(texts.chunks_empty, palette));
                } else {
                    let start = page.offset.saturating_add(1);
                    let end = page.offset.saturating_add(page.items.len() as u32);
                    let first_index = page
                        .items
                        .first()
                        .map(|chunk| chunk.chunk_index)
                        .unwrap_or(0);
                    let last_index = page
                        .items
                        .last()
                        .map(|chunk| chunk.chunk_index)
                        .unwrap_or(0);
                    card = card.child(Self::small_text(
                        format!(
                            "{start}–{end} / {} · chunk #{first_index}–#{last_index}",
                            page.total
                        ),
                        palette,
                    ));
                    for chunk in &page.items {
                        card = card.child(Self::render_chunk_row(palette, chunk, cx));
                    }
                    card = card.child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_6))
                            .w_full()
                            .min_w_0()
                            .child(
                                Button::ghost("knowledge-chunks-prev", palette)
                                    .size(ButtonSize::Sm)
                                    .icon(IconKind::ArrowLeft)
                                    .label(texts.prev_page)
                                    .disabled(busy || page.offset == 0)
                                    .accessibility_id("knowledge.chunks.prev")
                                    .on_click(cx.listener(Self::on_chunks_prev_click)),
                            )
                            .child(
                                Button::ghost("knowledge-chunks-next", palette)
                                    .size(ButtonSize::Sm)
                                    .label(texts.next_page)
                                    .disabled(busy || !page.has_more())
                                    .accessibility_id("knowledge.chunks.next")
                                    .on_click(cx.listener(Self::on_chunks_next_click)),
                            ),
                    );
                }
            }
        }
        card.into_any_element()
    }

    fn render_document_detail(
        &mut self,
        window: &mut Window,
        palette: Palette,
        lang: Lang,
        document: KnowledgeDocument,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let busy = self.controller.is_mutating();
        let mut column = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_12));
        column = column.child(
            div()
                .flex_row_dir(cx)
                .items_center()
                .gap(px(DSH_SPACE_6))
                .w_full()
                .min_w_0()
                .child(
                    Button::ghost("knowledge-back", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::ArrowLeft)
                        .label(texts.back)
                        .accessibility_id("knowledge.document.back")
                        .on_click(cx.listener(Self::on_back_click)),
                )
                .child(div().flex_1())
                .child(
                    Button::outline("knowledge-edit-document", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Pen)
                        .label(texts.edit)
                        .disabled(busy)
                        .accessibility_id("knowledge.document.edit")
                        .on_click(cx.listener(Self::on_edit_document_click)),
                )
                .child(
                    Button::danger("knowledge-delete-document", palette)
                        .size(ButtonSize::Sm)
                        .icon(IconKind::Trash)
                        .label(texts.delete)
                        .disabled(busy)
                        .accessibility_id("knowledge.document.delete")
                        .on_click(cx.listener(Self::on_delete_document_click)),
                ),
        );
        column = column.child(
            apply_type(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_TITLE_L,
            )
            .child(document.summary.title.clone()),
        );
        let mut meta: Vec<AnyElement> = Vec::new();
        meta.push(
            apply_type(
                div()
                    .flex_none()
                    .px(px(DSH_SPACE_6))
                    .py(px(2.0))
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.bg.layer_2))
                    .text_color(color(palette.label.secondary)),
                DSH_TYPE_MICRO,
            )
            .child(document.summary.format.clone())
            .into_any_element(),
        );
        meta.push(
            apply_type(
                div().flex_none().text_color(color(palette.label.tertiary)),
                DSH_TYPE_MICRO,
            )
            .child(format_bytes(document.summary.content_bytes))
            .into_any_element(),
        );
        if let Some(source) = &document.summary.source {
            meta.push(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(format!("{}: {source}", texts.source_prefix))
                .into_any_element(),
            );
        }
        for tag in &document.summary.tags {
            meta.push(
                apply_type(
                    div()
                        .flex_none()
                        .px(px(DSH_SPACE_6))
                        .py(px(2.0))
                        .rounded(px(DSH_RADIUS_MD))
                        .bg(color(palette.bg.layer_2))
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO,
                )
                .child(tag.clone())
                .into_any_element(),
            );
        }
        if let Some(updated) = format_updated(document.summary.updated_at) {
            meta.push(
                apply_type(
                    div().flex_none().text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(format!("{}: {updated}", texts.updated_prefix))
                .into_any_element(),
            );
        }
        column = column.child(
            div()
                .flex_row_dir(cx)
                .flex_wrap()
                .items_center()
                .gap(px(DSH_SPACE_6))
                .w_full()
                .min_w_0()
                .children(meta),
        );
        if let Some(confirm) = self.render_delete_confirm(palette, lang, cx) {
            column = column.child(confirm);
        }
        column = column.child(self.render_ingest_panel(palette, lang, cx));
        column = column.child(self.render_chunks_panel(palette, lang, cx));
        column = column.child(
            Self::card(palette)
                .gap(px(DSH_SPACE_8))
                .p(px(DSH_SPACE_16))
                .child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(texts.raw_content_note),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_CONTROL,
                    )
                    .child(document.content.clone()),
                ),
        );
        let _ = window;
        column.into_any_element()
    }

    fn render_base_header(
        &mut self,
        palette: Palette,
        lang: Lang,
        base: &KnowledgeBase,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let busy = self.controller.is_mutating();
        let renaming = self.controller.renaming_base().is_some();
        let mut column = div().v_flex().w_full().min_w_0().gap(px(DSH_SPACE_8));
        let mut title_row = div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(DSH_SPACE_8))
            .w_full()
            .min_w_0()
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_TITLE_L,
                )
                .child(base.name.clone()),
            )
            .child(
                IconButton::new(
                    "knowledge-rename-base",
                    palette,
                    IconKind::Pen,
                    texts.rename,
                )
                .size(ButtonSize::Sm)
                .disabled(busy || renaming)
                .on_click(cx.listener(Self::on_start_rename_click)),
            )
            .child(
                IconButton::new(
                    "knowledge-delete-base",
                    palette,
                    IconKind::Trash,
                    texts.delete,
                )
                .size(ButtonSize::Sm)
                .disabled(busy)
                .on_click(cx.listener(Self::on_delete_base_click)),
            );
        if !renaming {
            title_row = title_row.child(div());
        }
        column = column.child(title_row);
        if !base.description.is_empty() {
            column = column.child(Self::small_text(base.description.clone(), palette));
        }
        if renaming {
            let inputs = self
                .inputs
                .as_ref()
                .expect("inputs are initialized before render");
            column = column.child(
                InputField::new(&inputs.rename, palette)
                    .aria_label(texts.rename_placeholder)
                    .accessibility_id("knowledge.base.rename"),
            );
            if let Some(error) = self.controller.rename_error() {
                column = column.child(Self::error_line(form_error_text(lang, error), palette));
            }
            column = column.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(DSH_SPACE_6))
                    .child(
                        Button::primary("knowledge-rename-submit", palette)
                            .size(ButtonSize::Sm)
                            .label(texts.rename_submit)
                            .disabled(busy)
                            .accessibility_id("knowledge.base.rename.submit")
                            .on_click(cx.listener(Self::on_rename_submit_click)),
                    )
                    .child(
                        Button::ghost("knowledge-rename-cancel", palette)
                            .size(ButtonSize::Sm)
                            .label(texts.cancel)
                            .disabled(busy)
                            .accessibility_id("knowledge.base.rename.cancel")
                            .on_click(cx.listener(Self::on_cancel_rename_click)),
                    ),
            );
        }
        if let Some(confirm) = self.render_delete_confirm(palette, lang, cx) {
            column = column.child(confirm);
        }
        column.into_any_element()
    }

    fn render_right_pane(
        &mut self,
        window: &mut Window,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let texts = knowledge_texts(lang);
        let Some(selected_base) = self.controller.selected_base().map(str::to_owned) else {
            return Self::state_card(
                palette,
                IconKind::BookOpen,
                palette.label.secondary,
                texts.select_base_title,
                texts.select_base_body.to_owned(),
                None,
            );
        };
        let Some(base) = self.controller.selected_base_record().cloned() else {
            return Self::state_card(
                palette,
                IconKind::BookOpen,
                palette.label.secondary,
                texts.select_base_title,
                texts.select_base_body.to_owned(),
                None,
            );
        };
        let mut pane = Self::card(palette)
            .gap(px(DSH_SPACE_12))
            .p(px(DSH_SPACE_16))
            .child(self.render_base_header(palette, lang, &base, cx));
        let _ = selected_base;

        if let Some(editor) = self.controller.editor().cloned() {
            pane = pane.child(self.render_editor(window, palette, lang, editor, cx));
            return pane.into_any_element();
        }
        if self.controller.selected_document().is_some() {
            let body = match self.controller.document().clone() {
                KnowledgePhase::Idle | KnowledgePhase::Loading => {
                    Self::loading_card(palette, texts.loading_document)
                }
                KnowledgePhase::Failed(error) => {
                    let retry = Self::retry_button(
                        "knowledge-document-retry",
                        palette,
                        lang,
                        Self::on_retry_document_click,
                        cx,
                    );
                    Self::error_panel(palette, lang, &error, Some(retry))
                }
                KnowledgePhase::Ready(document) => {
                    self.render_document_detail(window, palette, lang, document, cx)
                }
            };
            pane = pane.child(body);
            return pane.into_any_element();
        }
        pane = pane.child(self.render_documents_pane(window, palette, lang, cx));
        pane.into_any_element()
    }
}

impl EventEmitter<KnowledgeEvent> for KnowledgePage {}

impl Render for KnowledgePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_inputs(window, cx);
        self.flush_pending_inputs(window, cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let left = self.render_bases_card(window, palette, lang, cx);
        let right = self.render_right_pane(window, palette, lang, cx);
        let header = self.page_header(palette, lang);
        div()
            .id("knowledge-page")
            .accessibility_id("knowledge-page")
            .v_flex()
            .items_center()
            .size_full()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .bg(color(palette.bg.base))
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .max_w(px(KNOWLEDGE_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_20))
                    .px(px(DSH_SPACE_24))
                    .pt(px(28.0))
                    .pb(px(DSH_SPACE_32))
                    .child(header)
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_start()
                            .gap(px(DSH_SPACE_16))
                            .w_full()
                            .min_w_0()
                            .child(
                                div()
                                    .w(px(KNOWLEDGE_SIDEBAR_WIDTH))
                                    .flex_none()
                                    .min_w_0()
                                    .child(left),
                            )
                            .child(div().flex_1().min_w_0().child(right)),
                    ),
            )
    }
}

// ---------------------------------------------------------------------------
// 测试：只用本地最小 fake，不访问网络 / 真实数据
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chiron_client::{
        ClientError, KnowledgeChunk, KnowledgeChunkPage, KnowledgeChunkSearchHit,
        KnowledgeChunkSearchPage, KnowledgeChunkSearchQuery, KnowledgeIngestJob,
        KnowledgeSearchHit, KnowledgeSearchMode, TransportErrorKind,
    };

    use super::{
        KnowledgeBase, KnowledgeBasePage, KnowledgeChunkLoad, KnowledgeController,
        KnowledgeDeleteTarget, KnowledgeDocument, KnowledgeDocumentLoad, KnowledgeDocumentPage,
        KnowledgeDocumentSummary, KnowledgeEditorInput, KnowledgeEditorMode, KnowledgeEffects,
        KnowledgeError, KnowledgeErrorKind, KnowledgeEvent, KnowledgeFormError, KnowledgeFuture,
        KnowledgeIngestJobRequest, KnowledgeIngestPlan, KnowledgePhase, KnowledgeSaveRequest,
        KnowledgeSearchPage, KnowledgeSource, KnowledgeText, KnowledgeValidation, error_copy,
        form_error_text, knowledge_texts, kt, preview_text, validation_text,
    };
    use crate::i18n::Lang;

    /// 控制器测试只需要一个存在的数据源；所有结果都直接通过 `finish_*` 回填。
    struct NullSource;

    impl KnowledgeSource for NullSource {
        fn list_bases(
            &self,
            _limit: u32,
            _offset: u32,
            _search: Option<String>,
        ) -> KnowledgeFuture<'_, Result<KnowledgeBasePage, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn create_base(
            &self,
            _request: chiron_client::CreateKnowledgeBaseRequest,
        ) -> KnowledgeFuture<'_, Result<KnowledgeBase, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn rename_base(
            &self,
            _kb_id: String,
            _name: String,
        ) -> KnowledgeFuture<'_, Result<KnowledgeBase, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn delete_base(&self, _kb_id: String) -> KnowledgeFuture<'_, Result<(), ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn list_documents(
            &self,
            _kb_id: String,
            _limit: u32,
            _offset: u32,
            _search: Option<String>,
        ) -> KnowledgeFuture<'_, Result<KnowledgeDocumentPage, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn create_document(
            &self,
            _kb_id: String,
            _request: chiron_client::CreateKnowledgeDocumentRequest,
        ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn get_document(
            &self,
            _kb_id: String,
            _doc_id: String,
        ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn update_document(
            &self,
            _kb_id: String,
            _doc_id: String,
            _update: chiron_client::UpdateKnowledgeDocumentRequest,
        ) -> KnowledgeFuture<'_, Result<KnowledgeDocument, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn delete_document(
            &self,
            _kb_id: String,
            _doc_id: String,
        ) -> KnowledgeFuture<'_, Result<(), ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
        fn search(
            &self,
            _query: chiron_client::KnowledgeSearchQuery,
        ) -> KnowledgeFuture<'_, Result<KnowledgeSearchPage, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("null source".to_owned())) })
        }
    }

    fn controller() -> KnowledgeController {
        KnowledgeController::new(Arc::new(NullSource))
    }

    fn base(id: &str, name: &str) -> KnowledgeBase {
        KnowledgeBase {
            id: id.to_owned(),
            name: name.to_owned(),
            description: format!("{name} description"),
            created_at: 1_000,
            updated_at: 1_000,
        }
    }

    fn base_page(items: Vec<KnowledgeBase>, total: u64) -> KnowledgeBasePage {
        KnowledgeBasePage {
            items,
            total,
            limit: 20,
            offset: 0,
        }
    }

    fn summary(kb_id: &str, id: &str, title: &str, content: &str) -> KnowledgeDocumentSummary {
        KnowledgeDocumentSummary {
            id: id.to_owned(),
            kb_id: kb_id.to_owned(),
            title: title.to_owned(),
            source: Some("wiki".to_owned()),
            tags: vec!["ops".to_owned()],
            format: "markdown".to_owned(),
            content_bytes: content.len() as u64,
            created_at: 1_000,
            updated_at: 2_000,
        }
    }

    fn sample_document(kb_id: &str, id: &str, title: &str, content: &str) -> KnowledgeDocument {
        KnowledgeDocument {
            summary: summary(kb_id, id, title, content),
            content: content.to_owned(),
        }
    }

    fn document_page(
        items: Vec<KnowledgeDocumentSummary>,
        total: u64,
        limit: u32,
        offset: u32,
    ) -> KnowledgeDocumentPage {
        KnowledgeDocumentPage {
            items,
            total,
            limit,
            offset,
        }
    }

    fn succeeded_job(doc_id: &str, total_chunks: u32) -> KnowledgeIngestJob {
        KnowledgeIngestJob {
            id: "job_1".to_owned(),
            document_id: doc_id.to_owned(),
            kb_id: "kb_1".to_owned(),
            status: "succeeded".to_owned(),
            total_chunks,
            processed_chunks: total_chunks,
            progress: 100,
            error: None,
            created_at: 1_000,
            started_at: Some(1_001),
            finished_at: Some(1_002),
            updated_at: 1_002,
        }
    }

    fn failed_job(doc_id: &str) -> KnowledgeIngestJob {
        KnowledgeIngestJob {
            id: "job_2".to_owned(),
            document_id: doc_id.to_owned(),
            kb_id: "kb_1".to_owned(),
            status: "failed".to_owned(),
            total_chunks: 0,
            processed_chunks: 0,
            progress: 0,
            error: Some("chunking failed".to_owned()),
            created_at: 1_000,
            started_at: Some(1_001),
            finished_at: Some(1_002),
            updated_at: 1_002,
        }
    }

    fn chunk(
        doc_id: &str,
        index: u32,
        content: &str,
        offset: u32,
        heading: Option<&str>,
    ) -> KnowledgeChunk {
        KnowledgeChunk {
            id: format!("chk_{index}"),
            document_id: doc_id.to_owned(),
            kb_id: "kb_1".to_owned(),
            chunk_index: index,
            content: content.to_owned(),
            content_hash: "0123456789abcdef".to_owned(),
            char_count: content.chars().count() as u32,
            byte_count: content.len() as u32,
            char_offset: offset,
            byte_offset: offset,
            heading: heading.map(str::to_owned),
            created_at: 1_000,
        }
    }

    fn chunk_page(
        items: Vec<KnowledgeChunk>,
        total: u64,
        limit: u32,
        offset: u32,
    ) -> KnowledgeChunkPage {
        KnowledgeChunkPage {
            items,
            total,
            limit,
            offset,
        }
    }

    fn chunk_hit(
        doc_id: &str,
        rank: u64,
        chunk_index: u32,
        snippet: &str,
    ) -> KnowledgeChunkSearchHit {
        KnowledgeChunkSearchHit {
            chunk_id: format!("chk_{chunk_index}"),
            document_id: doc_id.to_owned(),
            kb_id: "kb_1".to_owned(),
            title: "Alpha".to_owned(),
            chunk_index,
            heading: Some("Runbook".to_owned()),
            snippet: snippet.to_owned(),
            char_offset: 100,
            byte_offset: 100,
            offset: 100,
            score: 1.5,
            rank,
        }
    }

    fn chunk_search_page(
        items: Vec<KnowledgeChunkSearchHit>,
        total: u64,
        limit: u32,
        offset: u32,
        query: &str,
        mode: KnowledgeSearchMode,
        backend: &str,
    ) -> KnowledgeChunkSearchPage {
        KnowledgeChunkSearchPage {
            items,
            total,
            limit,
            offset,
            query: query.to_owned(),
            mode: mode.as_str().to_owned(),
            backend: backend.to_owned(),
        }
    }

    fn http(status: u16) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some("code".to_owned()),
            message: Some("secret server detail".to_owned()),
        }
    }

    fn load_bases(
        controller: &mut KnowledgeController,
        items: Vec<KnowledgeBase>,
        total: u64,
    ) -> KnowledgeEffects {
        let load = controller
            .begin_load_bases(false)
            .expect("base load starts");
        controller.finish_load_bases(load.ticket, &load, Ok(base_page(items, total)))
    }

    fn seeded_controller() -> KnowledgeController {
        let mut controller = controller();
        let _ = load_bases(&mut controller, vec![base("kb_1", "One")], 1);
        controller
    }

    fn load_documents(
        controller: &mut KnowledgeController,
        kb_id: &str,
        items: Vec<KnowledgeDocumentSummary>,
        total: u64,
    ) -> KnowledgeEffects {
        let load = controller
            .begin_document_load(false)
            .expect("document load starts");
        match load {
            KnowledgeDocumentLoad::List(request) => {
                assert_eq!(request.kb_id, kb_id);
                controller.finish_document_list(
                    request.ticket,
                    &request,
                    Ok(document_page(items, total, request.limit, request.offset)),
                )
            }
            KnowledgeDocumentLoad::Search(_) | KnowledgeDocumentLoad::ChunkSearch(_) => {
                panic!("expected a plain list load")
            }
        }
    }

    fn open_document(
        controller: &mut KnowledgeController,
        document: KnowledgeDocument,
    ) -> KnowledgeEffects {
        assert!(controller.select_document(&document.summary.id));
        let request = controller.begin_open_document().expect("open starts");
        controller.finish_open_document(request.ticket, Ok(document))
    }

    #[test]
    fn client_errors_are_classified_without_echoing_server_text() {
        let cases = [
            (
                ClientError::Config("secret=1".to_owned()),
                KnowledgeErrorKind::Configuration,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: "secret".to_owned(),
                },
                KnowledgeErrorKind::Timeout,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: "secret".to_owned(),
                },
                KnowledgeErrorKind::Network,
                None,
            ),
            (http(400), KnowledgeErrorKind::Http, Some(400)),
            (http(401), KnowledgeErrorKind::Unauthenticated, Some(401)),
            (http(403), KnowledgeErrorKind::Forbidden, Some(403)),
            (http(404), KnowledgeErrorKind::NotFound, Some(404)),
            (
                http(415),
                KnowledgeErrorKind::UnsupportedMediaType,
                Some(415),
            ),
            (http(429), KnowledgeErrorKind::RateLimited, Some(429)),
            (http(500), KnowledgeErrorKind::Server, Some(500)),
            (http(503), KnowledgeErrorKind::Server, Some(503)),
            (
                ClientError::ResponseTooLarge { limit: 10 },
                KnowledgeErrorKind::ResponseTooLarge,
                None,
            ),
            (
                ClientError::InvalidResponse("secret".to_owned()),
                KnowledgeErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::Unauthenticated("secret".to_owned()),
                KnowledgeErrorKind::Unauthenticated,
                None,
            ),
            (
                ClientError::Unsupported("secret".to_owned()),
                KnowledgeErrorKind::Unsupported,
                None,
            ),
        ];
        for (error, kind, status) in &cases {
            let mapped = KnowledgeError::from_client(error);
            assert_eq!(mapped.kind, *kind, "{error:?}");
            assert_eq!(mapped.status, *status, "{error:?}");
            assert!(!format!("{mapped:?}").contains("secret"));
        }
        assert!(KnowledgeError::from_client(&http(401)).is_unauthenticated());
        assert!(!KnowledgeError::from_client(&http(403)).is_unauthenticated());

        for lang in [Lang::ZhCn, Lang::EnUs, Lang::Ar] {
            for validation in [
                KnowledgeValidation::BaseName,
                KnowledgeValidation::BaseDescription,
                KnowledgeValidation::EditorTitle,
                KnowledgeValidation::EditorContent,
                KnowledgeValidation::EditorContentTooLong,
                KnowledgeValidation::EditorSource,
                KnowledgeValidation::EditorTags,
                KnowledgeValidation::Busy,
            ] {
                assert!(!validation_text(lang, validation).is_empty());
            }
            let (title, body) = error_copy(lang, &KnowledgeError::from_client(&http(401)));
            assert!(!title.is_empty());
            assert!(!body.is_empty());
            let texts = knowledge_texts(lang);
            assert!(!texts.subtitle.is_empty());
            assert!(!texts.keyword_hint.is_empty());
            assert!(!kt(lang, KnowledgeText::Subtitle).is_empty());
        }
        let form = KnowledgeFormError::Validation(KnowledgeValidation::BaseName);
        assert!(!form_error_text(Lang::EnUs, &form).is_empty());
        let api = KnowledgeFormError::Client(KnowledgeError::from_client(&http(500)));
        let message = form_error_text(Lang::ZhCn, &api);
        assert!(!message.is_empty());
        assert!(!message.contains("secret"));
    }

    #[test]
    fn bases_load_select_paginate_and_ignore_stale_results() {
        let mut controller = controller();
        assert_eq!(controller.bases(), &KnowledgePhase::Idle);
        assert!(controller.selected_base().is_none());

        let first = controller.begin_load_bases(false).expect("first load");
        assert_eq!((first.offset, first.append), (0, false));
        assert!(controller.bases().is_loading());
        assert!(controller.begin_load_bases(true).is_none());

        // Starting a replace load invalidates the previous ticket.
        let second = controller.begin_load_bases(false).expect("second load");
        let stale = controller.finish_load_bases(
            first.ticket,
            &first,
            Ok(base_page(vec![base("kb_stale", "Stale")], 1)),
        );
        assert!(stale.events.is_empty());
        assert!(controller.bases().is_loading());

        let effects = controller.finish_load_bases(
            second.ticket,
            &second,
            Ok(base_page(
                vec![base("kb_2", "Second"), base("kb_1", "First")],
                3,
            )),
        );
        assert!(controller.bases().is_ready());
        assert_eq!(controller.selected_base(), Some("kb_2"));
        assert!(effects.reload_documents);
        assert!(effects.events.contains(&KnowledgeEvent::SelectionChanged {
            base_id: Some("kb_2".to_owned()),
            document_id: None,
        }));

        // Explicit selection resets the document area and rejects unknown ids.
        assert!(controller.select_base("kb_1"));
        assert_eq!(controller.selected_base(), Some("kb_1"));
        assert_eq!(controller.documents(), &KnowledgePhase::Idle);
        assert!(!controller.select_base("kb_1"));
        assert!(!controller.select_base("kb_missing"));
        assert_eq!(controller.selected_base(), Some("kb_1"));

        // Append: offset starts after the loaded items and the merged page keeps the selection.
        let append = controller.begin_load_bases(true).expect("append allowed");
        assert_eq!((append.offset, append.append), (2, true));
        let effects = controller.finish_load_bases(
            append.ticket,
            &append,
            Ok(KnowledgeBasePage {
                items: vec![base("kb_0", "Zero")],
                total: 3,
                limit: 20,
                offset: 2,
            }),
        );
        let KnowledgePhase::Ready(page) = controller.bases() else {
            panic!("bases should be ready");
        };
        assert_eq!(page.items.len(), 3);
        assert_eq!(page.items[2].id, "kb_0");
        assert!(!page.has_more());
        assert!(!effects.reload_documents);
        assert_eq!(controller.selected_base(), Some("kb_1"));
        assert!(controller.begin_load_bases(true).is_none());

        // A replace load that no longer contains the selection auto-selects the first base.
        let replace = controller.begin_load_bases(false).expect("replace");
        let effects = controller.finish_load_bases(
            replace.ticket,
            &replace,
            Ok(base_page(vec![base("kb_9", "Nine")], 1)),
        );
        assert_eq!(controller.selected_base(), Some("kb_9"));
        assert!(effects.reload_documents);
        assert!(!controller.select_base("kb_9"));

        // Failure: replace -> Failed; 401 additionally notifies the host.
        let failing = controller.begin_load_bases(false).expect("failing load");
        let effects = controller.finish_load_bases(failing.ticket, &failing, Err(http(500)));
        assert_eq!(
            controller.bases().error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Server)
        );
        assert!(effects.events.is_empty());
        let failing = controller.begin_load_bases(false).expect("failing load");
        let effects = controller.finish_load_bases(failing.ticket, &failing, Err(http(401)));
        assert_eq!(
            controller.bases().error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Unauthenticated)
        );
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
    }

    #[test]
    fn create_base_validates_then_inserts_selects_and_reports_failures() {
        let mut controller = controller();
        let error = controller.begin_create_base("   ", "").unwrap_err();
        assert_eq!(
            error,
            KnowledgeFormError::Validation(KnowledgeValidation::BaseName)
        );
        assert!(controller.create_base_error().is_some());
        assert!(!controller.is_mutating());
        assert!(matches!(
            controller.begin_create_base(&"n".repeat(201), ""),
            Err(KnowledgeFormError::Validation(
                KnowledgeValidation::BaseName
            ))
        ));
        assert!(matches!(
            controller.begin_create_base("ok", &"d".repeat(1001)),
            Err(KnowledgeFormError::Validation(
                KnowledgeValidation::BaseDescription
            ))
        ));
        assert!(!controller.is_mutating());

        let plan = controller
            .begin_create_base("  New base  ", "  Team notes  ")
            .expect("valid base");
        assert_eq!(plan.request.name, "New base");
        assert_eq!(plan.request.description.as_deref(), Some("Team notes"));
        assert!(controller.is_mutating());
        assert!(matches!(
            controller.begin_create_base("another", ""),
            Err(KnowledgeFormError::Validation(KnowledgeValidation::Busy))
        ));

        let effects = controller.finish_create_base(plan.ticket, Ok(base("kb_new", "New base")));
        assert!(!controller.is_mutating());
        assert!(controller.create_base_error().is_none());
        assert_eq!(controller.selected_base(), Some("kb_new"));
        assert_eq!(
            controller
                .selected_base_record()
                .map(|base| base.name.as_str()),
            Some("New base")
        );
        let KnowledgePhase::Ready(page) = controller.bases() else {
            panic!("bases should be ready");
        };
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, 1);
        assert!(effects.reload_documents);
        assert!(effects.events.contains(&KnowledgeEvent::SelectionChanged {
            base_id: Some("kb_new".to_owned()),
            document_id: None,
        }));

        // A failed create keeps the selected base and surfaces the classified error.
        let plan = controller.begin_create_base("Failure", "").expect("valid");
        let effects = controller.finish_create_base(plan.ticket, Err(http(400)));
        assert!(!controller.is_mutating());
        assert!(matches!(
            controller.create_base_error(),
            Some(KnowledgeFormError::Client(error)) if error.kind == KnowledgeErrorKind::Http
        ));
        assert_eq!(controller.selected_base(), Some("kb_new"));
        assert!(effects.events.is_empty());

        // Stale tickets are ignored and keep the mutation in flight for the current one.
        let plan = controller.begin_create_base("Stale", "").expect("valid");
        let _ = controller.finish_create_base(plan.ticket + 1, Ok(base("kb_stale", "Stale")));
        assert!(controller.is_mutating());
        assert_eq!(controller.selected_base(), Some("kb_new"));
        let _ = controller.finish_create_base(plan.ticket, Ok(base("kb_newer", "Newer")));
        assert!(!controller.is_mutating());
        assert_eq!(controller.selected_base(), Some("kb_newer"));

        // 401 notifies the host, and an existing description is optional.
        let plan = controller.begin_create_base("Auth", "").expect("valid");
        assert!(plan.request.description.is_none());
        let effects = controller.finish_create_base(plan.ticket, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
    }

    #[test]
    fn rename_validates_updates_the_list_and_keeps_the_form_on_failure() {
        let mut controller = controller();
        assert!(controller.start_rename().is_none());
        let _ = load_bases(
            &mut controller,
            vec![base("kb_1", "One"), base("kb_2", "Two")],
            2,
        );
        assert_eq!(controller.start_rename().as_deref(), Some("One"));
        assert!(controller.renaming_base() == Some("kb_1"));

        let error = controller.begin_rename_base("   ").unwrap_err();
        assert_eq!(
            error,
            KnowledgeFormError::Validation(KnowledgeValidation::BaseName)
        );
        assert!(controller.rename_error().is_some());
        assert!(!controller.is_mutating());

        let plan = controller
            .begin_rename_base("  Renamed  ")
            .expect("valid rename");
        assert_eq!(plan.kb_id, "kb_1");
        assert_eq!(plan.name, "Renamed");
        assert!(controller.is_mutating());
        assert!(controller.start_rename().is_none());
        // A stale finish does not close the form or end the mutation.
        let _ = controller.finish_rename_base(plan.ticket + 9, &plan, Ok(base("kb_1", "Wrong")));
        assert!(controller.is_mutating());
        assert!(controller.renaming_base().is_some());
        let effects =
            controller.finish_rename_base(plan.ticket, &plan, Ok(base("kb_1", "Renamed")));
        assert!(!controller.is_mutating());
        assert!(controller.renaming_base().is_none());
        let KnowledgePhase::Ready(page) = controller.bases() else {
            panic!("bases should be ready");
        };
        assert_eq!(page.items[0].name, "Renamed");
        assert_eq!(page.items[1].name, "Two");
        assert!(effects.events.is_empty());

        // Failure keeps the form open with a classified error; cancel closes it.
        assert!(controller.start_rename().is_some());
        let plan = controller.begin_rename_base("Again").expect("valid");
        let effects = controller.finish_rename_base(plan.ticket, &plan, Err(http(403)));
        assert!(controller.renaming_base().is_some());
        assert!(matches!(
            controller.rename_error(),
            Some(KnowledgeFormError::Client(error)) if error.kind == KnowledgeErrorKind::Forbidden
        ));
        assert!(controller.cancel_rename());
        assert!(controller.renaming_base().is_none());
        assert!(effects.events.is_empty());

        // A 401 is surfaced to the host as well.
        assert!(controller.start_rename().is_some());
        let plan = controller.begin_rename_base("Unauthorized").expect("valid");
        let effects = controller.finish_rename_base(plan.ticket, &plan, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
    }

    #[test]
    fn document_list_search_pagination_and_failures_are_real_state() {
        let mut controller = seeded_controller();
        assert!(controller.selected_base() == Some("kb_1"));
        assert!(controller.documents_search().is_empty());

        let load = controller
            .begin_document_load(false)
            .expect("document list starts");
        let request = match &load {
            KnowledgeDocumentLoad::List(request) => request.clone(),
            _ => panic!("expected list"),
        };
        assert_eq!(request.kb_id, "kb_1");
        assert_eq!(request.limit, 20);
        assert_eq!(request.offset, 0);
        assert!(!request.append);
        assert!(controller.documents().is_loading());
        let effects = controller.finish_document_list(
            request.ticket,
            &request,
            Ok(document_page(
                vec![summary("kb_1", "doc_1", "Alpha", "alpha body")],
                2,
                20,
                0,
            )),
        );
        assert!(effects.events.is_empty());
        let KnowledgePhase::Ready(page) = controller.documents() else {
            panic!("documents should be ready");
        };
        assert_eq!(page.items.len(), 1);
        assert!(page.has_more());

        // Stale list ticket while a second list is in flight is ignored.
        let stale = controller.begin_document_load(false).expect("second list");
        let current = controller.begin_document_load(false).expect("third list");
        let stale_request = match stale {
            KnowledgeDocumentLoad::List(request) => request,
            _ => unreachable!(),
        };
        let current_request = match current {
            KnowledgeDocumentLoad::List(request) => request,
            _ => unreachable!(),
        };
        let _ = controller.finish_document_list(
            stale_request.ticket,
            &stale_request,
            Ok(document_page(vec![], 0, 20, 0)),
        );
        assert!(controller.documents().is_loading());
        let _ = controller.finish_document_list(
            current_request.ticket,
            &current_request,
            Ok(document_page(
                vec![summary("kb_1", "doc_1", "Alpha", "alpha body")],
                2,
                20,
                0,
            )),
        );

        // Append walks the real page offset and merges without duplicates.
        let append = match controller.begin_document_load(true).expect("append") {
            KnowledgeDocumentLoad::List(request) => request,
            _ => panic!("expected list"),
        };
        assert_eq!(append.offset, 1);
        assert!(append.append);
        let _ = controller.finish_document_list(
            append.ticket,
            &append,
            Ok(document_page(
                vec![
                    summary("kb_1", "doc_1", "Alpha", "alpha body"),
                    summary("kb_1", "doc_2", "Beta", "beta body"),
                ],
                2,
                20,
                1,
            )),
        );
        let KnowledgePhase::Ready(page) = controller.documents() else {
            panic!("documents should be ready");
        };
        assert_eq!(page.items.len(), 2);
        assert!(!page.has_more());
        assert!(controller.begin_document_load(true).is_none());

        // A blank search input still uses the plain list endpoint.
        assert!(controller.set_documents_search("   "));
        assert!(!controller.is_search_active());
        let blank = match controller
            .begin_document_load(false)
            .expect("blank search loads list")
        {
            KnowledgeDocumentLoad::List(request) => request,
            _ => panic!("expected list for a blank search"),
        };
        let _ = controller.finish_document_list(
            blank.ticket,
            &blank,
            Ok(document_page(vec![], 0, 20, 0)),
        );

        // Non-blank input uses the keyword search endpoint, scoped to the selected base.
        assert!(controller.set_documents_search("  keyword  "));
        assert!(controller.is_search_active());
        let search = match controller
            .begin_document_load(false)
            .expect("search starts")
        {
            KnowledgeDocumentLoad::Search(request) => request,
            _ => panic!("expected search"),
        };
        assert_eq!(search.query.query, "keyword");
        assert_eq!(search.query.kb_id.as_deref(), Some("kb_1"));
        assert_eq!(search.query.limit, 20);
        assert_eq!(search.query.offset, 0);
        assert_eq!(
            controller.search_state().map(|state| state.query.as_str()),
            Some("keyword")
        );
        assert!(
            controller
                .search_state()
                .expect("search state")
                .phase
                .is_loading()
        );
        assert!(
            controller.documents().is_ready(),
            "old list is kept while searching"
        );
        let hit_one = KnowledgeSearchHit {
            document: summary("kb_1", "doc_1", "Alpha", "alpha body"),
            snippet: "…keyword alpha…".to_owned(),
        };
        let hit_two = KnowledgeSearchHit {
            document: summary("kb_1", "doc_2", "Beta", "beta keyword"),
            snippet: "…beta keyword…".to_owned(),
        };
        let effects = controller.finish_document_search(
            search.ticket,
            &search,
            Ok(KnowledgeSearchPage {
                items: vec![hit_one.clone()],
                total: 2,
                limit: 20,
                offset: 0,
                query: "keyword".to_owned(),
            }),
        );
        assert!(effects.events.is_empty());
        let state = controller.search_state().expect("search state");
        let KnowledgePhase::Ready(page) = &state.phase else {
            panic!("search should be ready");
        };
        assert_eq!(page.items.len(), 1);
        assert!(page.has_more());
        assert_eq!(page.items[0].snippet, "…keyword alpha…");

        // Search pagination is real and append on a finished search yields no next page.
        let append = match controller.begin_document_load(true).expect("search append") {
            KnowledgeDocumentLoad::Search(request) => request,
            _ => panic!("expected search append"),
        };
        assert_eq!(append.query.offset, 1);
        assert!(append.append);
        let _ = controller.finish_document_search(
            append.ticket,
            &append,
            Ok(KnowledgeSearchPage {
                items: vec![hit_two],
                total: 2,
                limit: 20,
                offset: 1,
                query: "keyword".to_owned(),
            }),
        );
        let state = controller.search_state().expect("search state");
        let KnowledgePhase::Ready(page) = &state.phase else {
            panic!("search should be ready");
        };
        assert_eq!(page.items.len(), 2);
        assert!(!page.has_more());
        assert!(controller.begin_document_load(true).is_none());

        // Append failure keeps the loaded results and surfaces a retryable action error.
        let mut controller_fail = seeded_controller();
        let _ = load_documents(
            &mut controller_fail,
            "kb_1",
            vec![summary("kb_1", "doc_1", "Alpha", "alpha")],
            2,
        );
        let append = match controller_fail.begin_document_load(true).expect("append") {
            KnowledgeDocumentLoad::List(request) => request,
            _ => panic!("expected list"),
        };
        let effects = controller_fail.finish_document_list(append.ticket, &append, Err(http(500)));
        assert!(controller_fail.documents().is_ready());
        assert_eq!(
            controller_fail.action_error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Server)
        );
        assert!(effects.events.is_empty());

        // Replace failure becomes the visible error; 401 notifies the host.
        let replace = match controller_fail.begin_document_load(false).expect("replace") {
            KnowledgeDocumentLoad::List(request) => request,
            _ => panic!("expected list"),
        };
        let effects =
            controller_fail.finish_document_list(replace.ticket, &replace, Err(http(401)));
        assert_eq!(
            controller_fail.documents().error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Unauthenticated)
        );
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));

        // Search failure replaces the search state; clearing the input returns to the list.
        assert!(controller.set_documents_search("bad"));
        let search = match controller.begin_document_load(false).expect("search") {
            KnowledgeDocumentLoad::Search(request) => request,
            _ => panic!("expected search"),
        };
        let effects = controller.finish_document_search(search.ticket, &search, Err(http(500)));
        assert!(effects.events.is_empty());
        let state = controller.search_state().expect("search state");
        assert_eq!(
            state.phase.error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Server)
        );
        assert!(controller.set_documents_search(""));
        let list = match controller.begin_document_load(false).expect("list again") {
            KnowledgeDocumentLoad::List(request) => request,
            _ => panic!("expected list"),
        };
        let _ = controller.finish_document_list(
            list.ticket,
            &list,
            Ok(document_page(vec![], 0, 20, 0)),
        );
        assert!(controller.search_state().is_none());
        assert!(controller.documents().is_ready());
    }

    #[test]
    fn documents_open_and_editors_validate_save_and_report_failures() {
        let mut controller = controller();
        assert!(!controller.start_editor_create());
        assert!(!controller.start_editor_edit());
        assert!(!controller.select_document("doc_1"));
        let mut controller = seeded_controller();
        let document = sample_document("kb_1", "doc_1", "Alpha", "alpha body");

        // Open a real document.
        assert!(!controller.select_document("   "));
        assert!(controller.select_document("doc_1"));
        assert!(controller.document().is_loading());
        let request = controller.begin_open_document().expect("open starts");
        assert_eq!(
            (request.kb_id.as_str(), request.doc_id.as_str()),
            ("kb_1", "doc_1")
        );
        let effects = controller.finish_open_document(request.ticket, Ok(document.clone()));
        assert!(effects.events.is_empty());
        assert_eq!(
            controller.document(),
            &KnowledgePhase::Ready(document.clone())
        );
        assert_eq!(controller.selected_document(), Some("doc_1"));
        // Stale open results are ignored.
        let stale = controller.begin_open_document().expect("reopen");
        assert!(controller.document().is_loading());
        let _ = controller.finish_open_document(stale.ticket + 5, Ok(document.clone()));
        assert!(controller.document().is_loading());
        let _ = controller.finish_open_document(stale.ticket, Err(http(404)));
        assert_eq!(
            controller.document().error().map(|error| error.kind),
            Some(KnowledgeErrorKind::NotFound)
        );
        // Re-open and continue with the editor.
        let reopen = controller.begin_open_document().expect("reopen");
        let _ = controller.finish_open_document(reopen.ticket, Ok(document.clone()));
        assert!(controller.start_editor_edit());
        let editor = controller.editor().cloned().expect("editor");
        assert_eq!(editor.mode, KnowledgeEditorMode::Edit);
        assert_eq!(editor.doc_id.as_deref(), Some("doc_1"));
        assert_eq!(editor.format, "markdown");
        assert!(controller.set_editor_format("text"));
        assert!(!controller.set_editor_format("text"));
        assert!(!controller.set_editor_format("pdf"));

        let invalid_inputs = [
            (
                KnowledgeEditorInput {
                    title: "  ".to_owned(),
                    content: "body".to_owned(),
                    ..KnowledgeEditorInput::default()
                },
                KnowledgeValidation::EditorTitle,
            ),
            (
                KnowledgeEditorInput {
                    title: "t".repeat(201),
                    content: "body".to_owned(),
                    ..KnowledgeEditorInput::default()
                },
                KnowledgeValidation::EditorTitle,
            ),
            (
                KnowledgeEditorInput {
                    title: "Title".to_owned(),
                    content: "   ".to_owned(),
                    ..KnowledgeEditorInput::default()
                },
                KnowledgeValidation::EditorContent,
            ),
            (
                KnowledgeEditorInput {
                    title: "Title".to_owned(),
                    content: "x".repeat(32 * 1024 + 1),
                    ..KnowledgeEditorInput::default()
                },
                KnowledgeValidation::EditorContentTooLong,
            ),
            (
                KnowledgeEditorInput {
                    title: "Title".to_owned(),
                    content: "body".to_owned(),
                    source: "s".repeat(301),
                    tags: String::new(),
                },
                KnowledgeValidation::EditorSource,
            ),
            (
                KnowledgeEditorInput {
                    title: "Title".to_owned(),
                    content: "body".to_owned(),
                    source: String::new(),
                    tags: (0..9)
                        .map(|index| format!("t{index}"))
                        .collect::<Vec<_>>()
                        .join(","),
                },
                KnowledgeValidation::EditorTags,
            ),
            (
                KnowledgeEditorInput {
                    title: "Title".to_owned(),
                    content: "body".to_owned(),
                    source: String::new(),
                    tags: "x".repeat(33),
                },
                KnowledgeValidation::EditorTags,
            ),
        ];
        for (input, validation) in &invalid_inputs {
            let error = controller.begin_save_editor(input).unwrap_err();
            assert_eq!(error, KnowledgeFormError::Validation(*validation));
            assert_eq!(
                controller.editor().and_then(|editor| editor.error.clone()),
                Some(error)
            );
            assert!(!controller.is_mutating());
        }

        let input = KnowledgeEditorInput {
            title: "  New title  ".to_owned(),
            content: "new body".to_owned(),
            source: "  src  ".to_owned(),
            tags: " a, b , a, , c ".to_owned(),
        };
        let plan = controller.begin_save_editor(&input).expect("valid save");
        assert!(controller.is_mutating());
        assert_eq!(
            controller.begin_save_editor(&input).unwrap_err(),
            KnowledgeFormError::Validation(KnowledgeValidation::Busy)
        );
        match &plan.request {
            KnowledgeSaveRequest::Update {
                kb_id,
                doc_id,
                request,
            } => {
                assert_eq!(kb_id, "kb_1");
                assert_eq!(doc_id, "doc_1");
                assert_eq!(request.title.as_deref(), Some("New title"));
                assert_eq!(request.content.as_deref(), Some("new body"));
                assert_eq!(request.format.as_deref(), Some("text"));
                assert_eq!(request.source.as_deref(), Some("src"));
                assert_eq!(
                    request.tags.as_deref(),
                    Some(["a".to_owned(), "b".to_owned(), "c".to_owned()].as_slice())
                );
                assert!(!request.is_empty());
            }
            other => panic!("expected an update, got {other:?}"),
        }

        let saved = sample_document("kb_1", "doc_1", "New title", "new body");
        let effects = controller.finish_save_editor(plan.ticket, Ok(saved.clone()));
        assert!(!controller.is_mutating());
        assert!(controller.editor().is_none());
        assert_eq!(controller.document(), &KnowledgePhase::Ready(saved.clone()));
        assert!(effects.reload_documents);
        assert!(effects.events.is_empty());

        // Failed save keeps the editor and its error; stale finish is ignored.
        assert!(controller.start_editor_edit());
        let plan = controller.begin_save_editor(&input).expect("valid save");
        let effects = controller.finish_save_editor(plan.ticket, Err(http(500)));
        assert!(!controller.is_mutating());
        assert_eq!(
            controller.editor().and_then(|editor| editor.error.clone()),
            Some(KnowledgeFormError::Client(KnowledgeError {
                kind: KnowledgeErrorKind::Server,
                status: Some(500),
            }))
        );
        assert!(effects.events.is_empty());
        let stale = controller.finish_save_editor(plan.ticket, Ok(saved.clone()));
        assert!(!stale.reload_documents);
        assert!(controller.editor().is_some());
        assert!(controller.cancel_editor());
        assert!(controller.editor().is_none());

        // Create flow builds a create request with real defaults and selects the new document.
        assert!(controller.start_editor_create());
        let input = KnowledgeEditorInput {
            title: "Fresh".to_owned(),
            content: "fresh body".to_owned(),
            source: "  ".to_owned(),
            tags: String::new(),
        };
        let plan = controller.begin_save_editor(&input).expect("valid create");
        match &plan.request {
            KnowledgeSaveRequest::Create { kb_id, request } => {
                assert_eq!(kb_id, "kb_1");
                assert_eq!(request.title, "Fresh");
                assert_eq!(request.content, "fresh body");
                assert_eq!(request.format, "markdown");
                assert!(request.source.is_none());
                assert!(request.tags.is_empty());
            }
            other => panic!("expected a create, got {other:?}"),
        }
        let created = sample_document("kb_1", "doc_2", "Fresh", "fresh body");
        let effects = controller.finish_save_editor(plan.ticket, Ok(created.clone()));
        assert!(controller.editor().is_none());
        assert_eq!(controller.selected_document(), Some("doc_2"));
        assert_eq!(controller.document(), &KnowledgePhase::Ready(created));
        assert!(effects.reload_documents);

        // Leaving the detail does not drop the list; editing needs a ready document.
        controller.clear_document_selection();
        assert!(controller.selected_document().is_none());
        assert_eq!(controller.document(), &KnowledgePhase::Idle);
        assert!(!controller.start_editor_edit());
        assert!(controller.select_document("doc_1"));
        let request = controller.begin_open_document().expect("open");
        let _ = controller.finish_open_document(request.ticket, Err(http(401)));
        assert!(!controller.start_editor_edit());
    }

    #[test]
    fn delete_confirmation_removes_items_only_after_the_server_succeeds() {
        let mut controller = controller();
        let _ = load_bases(
            &mut controller,
            vec![base("kb_1", "One"), base("kb_2", "Two")],
            2,
        );
        let _ = load_documents(
            &mut controller,
            "kb_1",
            vec![summary("kb_1", "doc_1", "Alpha", "alpha body")],
            1,
        );
        let initial_doc = sample_document("kb_1", "doc_1", "Alpha", "alpha body");
        let _ = open_document(&mut controller, initial_doc.clone());

        let target = KnowledgeDeleteTarget::Base {
            kb_id: "kb_1".to_owned(),
            name: "One".to_owned(),
        };
        assert!(controller.request_delete(target.clone()));
        assert_eq!(controller.deleting(), Some(&target));
        assert!(controller.cancel_delete());
        assert!(controller.deleting().is_none());
        assert!(!controller.cancel_delete());
        assert!(controller.request_delete(target.clone()));
        let plan = controller.begin_delete().expect("delete starts");
        assert!(controller.is_mutating());
        assert!(!controller.cancel_delete());
        assert!(!controller.request_delete(target.clone()));
        // Failure (500) keeps the confirmation open with an error and changes no local data.
        let effects = controller.finish_delete(plan.ticket, &plan, Err(http(500)));
        assert!(!controller.is_mutating());
        assert!(effects.events.is_empty());
        assert!(controller.deleting().is_some());
        assert_eq!(
            controller.delete_error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Server)
        );
        assert!(controller.bases().is_ready());
        assert!(controller.document().is_ready());
        assert_eq!(
            match controller.bases() {
                KnowledgePhase::Ready(page) => page.total,
                _ => 0,
            },
            2
        );

        // Retry and succeed: the base disappears, the next base is auto-selected and the
        // document area is reset (its content is gone on the server).
        let plan = controller.begin_delete().expect("delete starts");
        let effects = controller.finish_delete(plan.ticket, &plan, Ok(()));
        assert!(!controller.is_mutating());
        assert!(controller.deleting().is_none());
        assert!(controller.delete_error().is_none());
        let KnowledgePhase::Ready(page) = controller.bases() else {
            panic!("bases should be ready");
        };
        assert_eq!(page.total, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "kb_2");
        assert_eq!(controller.selected_base(), Some("kb_2"));
        assert!(controller.documents() == &KnowledgePhase::Idle);
        assert!(controller.selected_document().is_none());
        assert!(effects.reload_documents);
        assert!(effects.events.contains(&KnowledgeEvent::SelectionChanged {
            base_id: Some("kb_2".to_owned()),
            document_id: None,
        }));

        // Deleting a document from an open detail clears the detail and refreshes the list.
        let _ = load_documents(
            &mut controller,
            "kb_2",
            vec![summary("kb_2", "doc_2", "Beta", "beta body")],
            1,
        );
        let second_doc = sample_document("kb_2", "doc_2", "Beta", "beta body");
        let _ = open_document(&mut controller, second_doc);
        let target = KnowledgeDeleteTarget::Document {
            kb_id: "kb_2".to_owned(),
            doc_id: "doc_2".to_owned(),
            title: "Beta".to_owned(),
        };
        assert!(controller.request_delete(target));
        let plan = controller.begin_delete().expect("delete starts");
        let effects = controller.finish_delete(plan.ticket, &plan, Ok(()));
        assert!(controller.selected_document().is_none());
        assert!(controller.document() == &KnowledgePhase::Idle);
        assert_eq!(controller.selected_base(), Some("kb_2"));
        assert!(effects.reload_documents);
        assert!(effects.events.is_empty());
        assert!(controller.deleting().is_none());

        // Deleting the last base clears the selection and does not request a document load.
        assert!(controller.request_delete(KnowledgeDeleteTarget::Base {
            kb_id: "kb_2".to_owned(),
            name: "Two".to_owned(),
        }));
        let plan = controller.begin_delete().expect("delete starts");
        let effects = controller.finish_delete(plan.ticket, &plan, Ok(()));
        assert!(controller.selected_base().is_none());
        assert!(!effects.reload_documents);
        let KnowledgePhase::Ready(page) = controller.bases() else {
            panic!("bases should be ready");
        };
        assert!(page.items.is_empty());
        assert_eq!(page.total, 0);
        assert!(effects.events.contains(&KnowledgeEvent::SelectionChanged {
            base_id: None,
            document_id: None,
        }));

        // 401 on delete notifies the host and leaves the target pending.
        let _ = load_bases(&mut controller, vec![base("kb_3", "Three")], 1);
        assert!(controller.request_delete(KnowledgeDeleteTarget::Base {
            kb_id: "kb_3".to_owned(),
            name: "Three".to_owned(),
        }));
        let plan = controller.begin_delete().expect("delete starts");
        let effects = controller.finish_delete(plan.ticket, &plan, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        assert!(controller.deleting().is_some());
        assert_eq!(
            controller.delete_error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Unauthenticated)
        );
        assert!(!controller.is_mutating());
    }

    #[test]
    fn unauthenticated_results_from_every_flow_notify_the_host() {
        let mut controller = seeded_controller();
        // document list
        let load = controller.begin_document_load(false).expect("list");
        let request = match load {
            KnowledgeDocumentLoad::List(request) => request,
            _ => panic!("expected list"),
        };
        let effects = controller.finish_document_list(request.ticket, &request, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        // open document
        let _ = controller.select_document("doc_1");
        let open = controller.begin_open_document().expect("open");
        let effects = controller.finish_open_document(open.ticket, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        // save
        assert!(controller.start_editor_create());
        let plan = controller
            .begin_save_editor(&KnowledgeEditorInput {
                title: "T".to_owned(),
                content: "C".to_owned(),
                ..KnowledgeEditorInput::default()
            })
            .expect("save plan");
        let effects = controller.finish_save_editor(plan.ticket, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        assert!(controller.editor().is_some());
        // delete
        assert!(controller.cancel_editor());
        assert!(controller.request_delete(KnowledgeDeleteTarget::Base {
            kb_id: "kb_1".to_owned(),
            name: "One".to_owned(),
        }));
        let plan = controller.begin_delete().expect("delete");
        let effects = controller.finish_delete(plan.ticket, &plan, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        assert!(controller.deleting().is_some());
    }

    #[test]
    fn ingest_job_chunks_and_retry_use_real_controller_state() {
        let mut controller = seeded_controller();
        let document = sample_document("kb_1", "doc_1", "Alpha", "alpha body");
        let _ = load_documents(&mut controller, "kb_1", vec![document.summary.clone()], 1);
        let _ = open_document(&mut controller, document.clone());
        assert_eq!(controller.ingest_job(), &KnowledgePhase::Idle);
        assert_eq!(controller.chunks(), &KnowledgePhase::Idle);
        assert!(!controller.is_ingesting());

        // Never-ingested documents answer 404 for the latest job; the page maps that to
        // the real "no job yet" state instead of an error.
        let request: KnowledgeIngestJobRequest =
            controller.begin_load_ingest_job().expect("job load starts");
        assert_eq!(request.doc_id, "doc_1");
        assert!(controller.ingest_job().is_loading());
        let effects =
            controller.finish_load_ingest_job(request.ticket, &request.doc_id, Err(http(404)));
        assert!(effects.events.is_empty());
        assert_eq!(controller.ingest_job(), &KnowledgePhase::Ready(None));

        let request = controller.begin_load_ingest_job().expect("job reload");
        let job = succeeded_job("doc_1", 2);
        let effects =
            controller.finish_load_ingest_job(request.ticket, &request.doc_id, Ok(job.clone()));
        assert!(effects.events.is_empty());
        assert_eq!(
            controller.ingest_job(),
            &KnowledgePhase::Ready(Some(job.clone()))
        );

        // Chunk pages carry their real offset and reject stale tickets.
        let first_page = chunk_page(
            vec![
                chunk("doc_1", 0, "alpha body", 0, Some("Runbook")),
                chunk("doc_1", 1, "beta", 7, None),
            ],
            3,
            20,
            0,
        );
        let stale_load: KnowledgeChunkLoad = controller.begin_load_chunks(0).expect("stale load");
        let load: KnowledgeChunkLoad = controller.begin_load_chunks(0).expect("chunk load");
        assert_eq!(load.limit, 20);
        assert_eq!(load.offset, 0);
        assert!(controller.chunks().is_loading());
        let ignored =
            controller.finish_load_chunks(stale_load.ticket, &stale_load, Ok(first_page.clone()));
        assert_eq!(ignored, KnowledgeEffects::default());
        assert!(controller.chunks().is_loading());
        let effects = controller.finish_load_chunks(load.ticket, &load, Ok(first_page.clone()));
        assert!(effects.events.is_empty());
        assert_eq!(controller.chunks(), &KnowledgePhase::Ready(first_page));

        let append: KnowledgeChunkLoad = controller.begin_load_chunks(2).expect("next chunk page");
        assert_eq!(append.offset, 2);
        let second_page = chunk_page(vec![chunk("doc_1", 2, "gamma", 12, None)], 3, 20, 2);
        let _ = controller.finish_load_chunks(append.ticket, &append, Ok(second_page));
        let KnowledgePhase::Ready(page) = controller.chunks() else {
            panic!("chunks should be ready");
        };
        assert_eq!(page.offset, 2);
        assert_eq!(page.items[0].chunk_index, 2);
        assert!(!page.has_more());

        // Ingest is a real mutation: it blocks concurrent mutations, then clears on finish.
        let stale_plan = controller.begin_ingest().expect("ingest starts");
        assert!(controller.is_ingesting());
        assert!(controller.is_mutating());
        assert!(controller.begin_ingest().is_none());
        assert!(
            controller
                .begin_save_editor(&KnowledgeEditorInput {
                    title: "T".to_owned(),
                    content: "C".to_owned(),
                    ..KnowledgeEditorInput::default()
                })
                .is_err(),
            "a save must not overlap an in-flight ingest"
        );
        let newer = succeeded_job("doc_1", 3);
        let effects = controller.finish_ingest(stale_plan.ticket, &stale_plan, Ok(newer.clone()));
        assert!(!controller.is_ingesting());
        assert!(!controller.is_mutating());
        assert_eq!(controller.ingest_job(), &KnowledgePhase::Ready(Some(newer)));
        assert!(controller.ingest_error().is_none());
        assert!(effects.reload_chunks);
        assert!(effects.reload_documents);
        assert!(!effects.reload_ingest_job);
        let stale = controller.finish_ingest(stale_plan.ticket, &stale_plan, Ok(job));
        assert_eq!(stale, KnowledgeEffects::default());

        // 415 keeps the real classification and retryable error; a retry can then record
        // the server's failed job and display its fixed reason.
        let plan: KnowledgeIngestPlan = controller.begin_ingest().expect("retry starts");
        let effects = controller.finish_ingest(plan.ticket, &plan, Err(http(415)));
        assert!(effects.reload_ingest_job);
        assert!(effects.events.is_empty());
        assert_eq!(
            controller.ingest_error().map(|error| error.kind),
            Some(KnowledgeErrorKind::UnsupportedMediaType)
        );
        assert!(!controller.is_ingesting());
        assert!(!controller.is_mutating());
        let plan = controller.begin_ingest().expect("second retry");
        let failed = failed_job("doc_1");
        let effects = controller.finish_ingest(plan.ticket, &plan, Ok(failed.clone()));
        assert!(controller.ingest_error().is_none());
        assert_eq!(
            controller.ingest_job(),
            &KnowledgePhase::Ready(Some(failed))
        );
        assert!(!effects.reload_chunks, "a failed job keeps existing chunks");

        // 401 from the job or chunk read notifies the host.
        let request = controller.begin_load_ingest_job().expect("job load");
        let effects =
            controller.finish_load_ingest_job(request.ticket, &request.doc_id, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        assert_eq!(
            controller.ingest_job().error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Unauthenticated)
        );
        let load = controller.begin_load_chunks(0).expect("chunk reload");
        let effects = controller.finish_load_chunks(load.ticket, &load, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        assert_eq!(
            controller.chunks().error().map(|error| error.kind),
            Some(KnowledgeErrorKind::Unauthenticated)
        );

        // Preview truncation is explicit (ellipsis), never silent.
        assert_eq!(preview_text("abcdef", 4), "abcd…");
        assert_eq!(preview_text("abc", 4), "abc");
    }

    #[test]
    fn chunk_search_modes_paginate_and_mode_switch_keeps_legacy_search() {
        let mut controller = seeded_controller();
        let _ = load_documents(
            &mut controller,
            "kb_1",
            vec![summary("kb_1", "doc_1", "Alpha", "alpha body")],
            1,
        );
        assert_eq!(controller.search_mode(), None);
        assert!(controller.set_search_mode(Some(KnowledgeSearchMode::Hybrid)));
        assert!(!controller.set_search_mode(Some(KnowledgeSearchMode::Hybrid)));
        assert!(controller.set_documents_search("  alpha  "));

        let load = controller
            .begin_document_load(false)
            .expect("chunk search starts");
        let request = match load {
            KnowledgeDocumentLoad::ChunkSearch(request) => request,
            other => panic!("expected chunk search, got {other:?}"),
        };
        assert_eq!(request.query.query, "alpha");
        assert_eq!(request.query.mode, KnowledgeSearchMode::Hybrid);
        assert_eq!(request.query.kb_id.as_deref(), Some("kb_1"));
        assert_eq!(request.query.doc_id, None);
        assert_eq!(request.query.limit, 20);
        assert_eq!(request.query.offset, 0);
        assert!(!request.append);
        assert!(
            controller
                .chunk_search_state()
                .expect("chunk search state")
                .phase
                .is_loading()
        );
        let first_page = chunk_search_page(
            vec![chunk_hit("doc_1", 1, 0, "…alpha…")],
            3,
            20,
            0,
            "alpha",
            KnowledgeSearchMode::Hybrid,
            "fts5+like",
        );
        let effects = controller.finish_chunk_search(request.ticket, &request, Ok(first_page));
        assert!(effects.events.is_empty());
        let state = controller.chunk_search_state().expect("state");
        assert_eq!(state.query, "alpha");
        assert_eq!(state.mode, KnowledgeSearchMode::Hybrid);
        let KnowledgePhase::Ready(page) = &state.phase else {
            panic!("chunk search should be ready");
        };
        assert_eq!(page.mode, "hybrid");
        assert_eq!(page.backend, "fts5+like");
        assert!(page.has_more());

        let load = controller
            .begin_document_load(true)
            .expect("chunk search append");
        let append = match load {
            KnowledgeDocumentLoad::ChunkSearch(request) => request,
            other => panic!("expected chunk search append, got {other:?}"),
        };
        assert_eq!(append.query.offset, 1);
        assert!(append.append);
        let second_page = chunk_search_page(
            vec![chunk_hit("doc_1", 2, 1, "second alpha")],
            3,
            20,
            1,
            "alpha",
            KnowledgeSearchMode::Hybrid,
            "fts5+like",
        );
        let _ = controller.finish_chunk_search(append.ticket, &append, Ok(second_page));
        let state = controller.chunk_search_state().expect("state");
        let KnowledgePhase::Ready(page) = &state.phase else {
            panic!("chunk search should be ready");
        };
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.offset, 0);
        assert!(page.has_more());
        assert_eq!(page.items[1].chunk_index, 1);

        // A mismatched echoed mode is rejected, not relabeled.
        let load = controller
            .begin_document_load(false)
            .expect("chunk search restart");
        let request = match load {
            KnowledgeDocumentLoad::ChunkSearch(request) => request,
            other => panic!("expected chunk search, got {other:?}"),
        };
        let wrong_mode = chunk_search_page(
            vec![chunk_hit("doc_1", 1, 0, "…alpha…")],
            1,
            20,
            0,
            "alpha",
            KnowledgeSearchMode::Keyword,
            "like",
        );
        let effects = controller.finish_chunk_search(request.ticket, &request, Ok(wrong_mode));
        assert!(effects.events.is_empty());
        assert_eq!(
            controller
                .chunk_search_state()
                .expect("state")
                .phase
                .error()
                .map(|error| error.kind),
            Some(KnowledgeErrorKind::InvalidResponse)
        );

        // Switching mode clears old results; switching back to None uses the legacy search.
        assert!(controller.set_search_mode(Some(KnowledgeSearchMode::Keyword)));
        assert!(controller.chunk_search_state().is_none());
        assert!(controller.set_search_mode(None));
        assert!(controller.chunk_search_state().is_none());
        let load = controller
            .begin_document_load(false)
            .expect("legacy document search");
        let request = match load {
            KnowledgeDocumentLoad::Search(request) => request,
            other => panic!("expected legacy search, got {other:?}"),
        };
        assert_eq!(request.query.query, "alpha");
        assert_eq!(request.query.kb_id.as_deref(), Some("kb_1"));
        let legacy_hit = KnowledgeSearchHit {
            document: summary("kb_1", "doc_1", "Alpha", "alpha body"),
            snippet: "…alpha…".to_owned(),
        };
        let effects = controller.finish_document_search(
            request.ticket,
            &request,
            Ok(KnowledgeSearchPage {
                items: vec![legacy_hit],
                total: 1,
                limit: 20,
                offset: 0,
                query: "alpha".to_owned(),
            }),
        );
        assert!(effects.events.is_empty());
        assert!(
            controller
                .search_state()
                .expect("legacy state")
                .phase
                .is_ready()
        );
        assert!(controller.chunk_search_state().is_none());

        // Chunk search failures are classified and 401 still notifies the host.
        assert!(controller.set_search_mode(Some(KnowledgeSearchMode::Chunk)));
        let load = controller
            .begin_document_load(false)
            .expect("chunk search error");
        let request = match load {
            KnowledgeDocumentLoad::ChunkSearch(request) => request,
            other => panic!("expected chunk search, got {other:?}"),
        };
        let effects = controller.finish_chunk_search(request.ticket, &request, Err(http(401)));
        assert!(effects.events.contains(&KnowledgeEvent::Unauthenticated));
        assert_eq!(
            controller
                .chunk_search_state()
                .expect("state")
                .phase
                .error()
                .map(|error| error.kind),
            Some(KnowledgeErrorKind::Unauthenticated)
        );
    }
}
