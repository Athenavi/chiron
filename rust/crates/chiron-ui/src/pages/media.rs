//! DSH 风格 Media 页面：按用户 / 租户隔离的真实媒体库（独立 GPUI 实体 + 无窗口控制器）。
//!
//! # 真实链路
//!
//! 页面通过 [`MediaSource`] 读取真实数据；[`ClientMediaSource`] 是生产适配器，直接调用
//! `ChironClient` 的 `list_media` / `get_media` / `get_media_content` / `upload_media` /
//! `delete_media`（对应网关 `/v1/media*`）。本页不访问文件系统、不接受任何本机路径。
//!
//! 已实现并接线：
//! - 真实列表 + 类型筛选（全部 / text/plain / image/png / image/jpeg / image/webp /
//!   image/gif）+ offset 分页（"加载更多"，显示已加载 / 总数）；
//! - 真实详情：按 id 读取元数据；`text/plain` 再读取真实内容并用 `CodeBlock` 渲染文本预览；
//!   二进制类型只显示元数据，并明确标注图片缩略图 / 二进制预览 UI 尚未实现；
//! - 真实删除确认（二次确认后先删文件、再删行，成功后重新加载列表）；
//! - 真实 `text/plain` 文本资产上传：文件名输入 + 文本输入 + "上传文本资产" 按钮，调用真实
//!   `POST /v1/media`；成功 / 失败 / 本地校验错误都来自真实结果，没有假成功；
//! - 加载 / 空 / 错误 / 重试 / 401 事件；`MediaEvent::Unauthenticated` 通知宿主切到登录流程；
//! - 文案为页内 `zh-CN` / `en-US` / `ar` 小表，不改共享 `i18n.rs`；颜色、字体、圆角、间距
//!   来自 `DshPalette` / `dsh_tokens`，按钮 / 徽标 / 输入框 / 代码块复用共享 DSH 组件，RTL
//!   通过 `flex_row_dir(cx)` 与方向感知布局处理。
//!
//! # 未实现（界面明确标注，不提供假按钮）
//!
//! - 二进制文件（PNG / JPEG / WebP / GIF）上传 UI、拖拽上传、系统文件选择器、图片缩略图 /
//!   大图预览、原图下载、签名 URL、文件夹 / 标签 / 重命名 / 移动 / 复制 / 分享、分块上传；
//! - 不把 base64 文本框冒充友好上传：文本资产用普通文件名 + 文本输入框，客户端内部编码；
//! - 没有 Media 存储（未配置媒体目录）时网关返回 500，页面显示真实服务器错误；没有 client 或
//!   client 实现未提供 Media 方法时显示 "未连接 / 不支持" 的真实错误态，不显示空列表假成功。
//!
//! # Shell 接入
//!
//! 页面是独立实体，不读取 `AppShell` 或 `shell::*` 的私有字段，桌面与 wasm 共用：
//!
//! ```ignore
//! let media = cx.new(|_| MediaPage::new(client.clone(), self.dsh, self.lang));
//! let _sub = cx.subscribe(&media, |_shell: &mut AppShell, _page, event: &MediaEvent, cx| {
//!     match event {
//!         MediaEvent::Unauthenticated => { /* 收起认证 UI / 切到登录页 */ }
//!     }
//!     cx.notify();
//! });
//! // 导航到 Media 时渲染：.child(media.clone())
//! // 主题 / 语言变化：page.set_theme(self.dsh); page.set_lang(self.lang);
//! // 需要强制刷新：media.update(cx, |page, cx| { page.refresh(cx); });
//! ```
//!
//! 首次渲染会自动加载第一页（幂等）；主题 / 语言切换保留当前列表、详情与上传表单内容，
//! 只替换 palette / 文案。`set_client` 未提供：登录 / 登出导致 client 变化时由 Shell 重建
//! 页面实体。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_MAX_BYTES,
    MEDIA_MAX_FILENAME_CHARS, MediaAsset, MediaContent, MediaPage as MediaPageData, MediaQuery,
    TransportErrorKind, UploadMediaRequest,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Badge, Button, ButtonSize, CodeBlock, InputField, Pill, TextareaField, apply_type, color,
};
use crate::dsh_theme::{DshPalette as Palette, DshTheme, dsh_theme_for};
use crate::dsh_tokens::{
    DSH_HAIRLINE_WIDTH, DSH_RADIUS_LG, DSH_RADIUS_XL, DSH_SPACE_2, DSH_SPACE_6, DSH_SPACE_8,
    DSH_SPACE_10, DSH_SPACE_12, DSH_SPACE_16, DSH_SPACE_24, DSH_SPACE_32, DSH_TYPE_BASE_16_STRONG,
    DSH_TYPE_CODE_SMALL, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG, DSH_TYPE_MICRO,
    DSH_TYPE_MICRO_STRONG, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_L,
};
use crate::i18n::{Lang, Msg, tr};
use crate::icons::{Icon, IconKind};
use crate::theme::ThemeName;

/// Media 内容列最大宽度（与 Home 同级的 settings-like 容器）。
const MEDIA_CONTENT_WIDTH: f32 = 960.0;
/// 列表每页固定条数（与网关默认值一致）。
const MEDIA_PAGE_SIZE: u32 = MEDIA_DEFAULT_PAGE_LIMIT;
/// 状态卡片图标容器边长。
const MEDIA_STATE_ICON_SIZE: f32 = 40.0;
/// 行内媒体图标容器边长。
const MEDIA_ROW_ICON_SIZE: f32 = 36.0;
/// 卡片内边距。
const MEDIA_CARD_PADDING: f32 = 14.0;
/// 文本预览块最大高度。
const MEDIA_PREVIEW_MAX_HEIGHT: f32 = 360.0;

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Media 页面需要的异步 future 类型（native 要求 `Send`，wasm 不要求）。
#[cfg(not(target_arch = "wasm32"))]
pub type MediaFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Media 页面需要的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type MediaFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// Media 页面的最小数据源：与网关 / client 的五个真实方法一一对应。
///
/// 没有"上传图片 / 生成缩略图 / 签名 URL"之类不存在的方法——页面不能伪装这些能力。
pub trait MediaSource: Send + Sync {
    /// `GET /v1/media`：分页列出安全元数据。
    fn list_media(&self, query: MediaQuery) -> MediaFuture<'_, Result<MediaPageData, ClientError>>;
    /// `GET /v1/media/{id}`：一条元数据。
    fn get_media(&self, id: String) -> MediaFuture<'_, Result<MediaAsset, ClientError>>;
    /// `GET /v1/media/{id}/content`：真实内容（文本预览用）。
    fn get_media_content(&self, id: String) -> MediaFuture<'_, Result<MediaContent, ClientError>>;
    /// `POST /v1/media`：上传一个真实资产。
    fn upload_media(
        &self,
        request: UploadMediaRequest,
    ) -> MediaFuture<'_, Result<MediaAsset, ClientError>>;
    /// `DELETE /v1/media/{id}`：删除元数据 + 真实文件。
    fn delete_media(&self, id: String) -> MediaFuture<'_, Result<(), ClientError>>;
}

/// 用真实 `ChironClient` 实现 [`MediaSource`]。
pub struct ClientMediaSource {
    client: Arc<dyn ChironClient>,
}

impl ClientMediaSource {
    /// 包装真实客户端；不缓存任何密钥或路径。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl MediaSource for ClientMediaSource {
    fn list_media(&self, query: MediaQuery) -> MediaFuture<'_, Result<MediaPageData, ClientError>> {
        Box::pin(async move { self.client.list_media(&query).await })
    }

    fn get_media(&self, id: String) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
        Box::pin(async move { self.client.get_media(&id).await })
    }

    fn get_media_content(&self, id: String) -> MediaFuture<'_, Result<MediaContent, ClientError>> {
        Box::pin(async move { self.client.get_media_content(&id).await })
    }

    fn upload_media(
        &self,
        request: UploadMediaRequest,
    ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
        Box::pin(async move { self.client.upload_media(&request).await })
    }

    fn delete_media(&self, id: String) -> MediaFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.delete_media(&id).await })
    }
}

impl From<Arc<dyn ChironClient>> for ClientMediaSource {
    fn from(client: Arc<dyn ChironClient>) -> Self {
        Self::new(client)
    }
}

// ---------------------------------------------------------------------------
// 错误分类（只保留稳定类别与 HTTP 状态，不保存服务端自由文本）
// ---------------------------------------------------------------------------

/// 页面可展示的请求错误类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaErrorKind {
    /// 客户端自身的配置错误（含 "未连接 client"）。
    Configuration,
    /// 无法连接网关或传输失败。
    Network,
    /// 请求超时。
    Timeout,
    /// 会话缺失、失效或 401。
    Unauthenticated,
    /// 400：请求体 / 文件名 / 类型 / 内容非法。
    BadRequest,
    /// 403：当前角色缺少所需权限。
    Forbidden,
    /// 404：资产不存在或属于他人 / 其它租户。
    NotFound,
    /// 413：媒体或请求体超过上限。
    PayloadTooLarge,
    /// 429：请求过于频繁。
    RateLimited,
    /// 500–599（含 500 存储未注入 / 损坏、503 服务不可用）。
    Server,
    /// 其他非成功 HTTP 状态。
    Http,
    /// 响应体超过客户端上限。
    ResponseTooLarge,
    /// 成功状态码但响应格式不符合契约。
    InvalidResponse,
    /// 当前客户端不支持该操作。
    Unsupported,
}

/// 脱敏后的错误分类；不保存 `ClientError` 中的服务器消息或错误码文本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaError {
    /// 错误类别。
    pub kind: MediaErrorKind,
    /// 仅 HTTP 错误保留状态码。
    pub status: Option<u16>,
}

impl MediaError {
    /// 把客户端错误归类；丢弃原始消息与任意文本。
    pub fn from_client(error: &ClientError) -> Self {
        let (kind, status) = match error {
            ClientError::Config(_) => (MediaErrorKind::Configuration, None),
            ClientError::Transport {
                kind: TransportErrorKind::Timeout,
                ..
            } => (MediaErrorKind::Timeout, None),
            ClientError::Transport { .. } => (MediaErrorKind::Network, None),
            ClientError::HttpStatus { status, .. } => {
                let kind = match status {
                    400 => MediaErrorKind::BadRequest,
                    401 => MediaErrorKind::Unauthenticated,
                    403 => MediaErrorKind::Forbidden,
                    404 => MediaErrorKind::NotFound,
                    413 => MediaErrorKind::PayloadTooLarge,
                    429 => MediaErrorKind::RateLimited,
                    500..=599 => MediaErrorKind::Server,
                    _ => MediaErrorKind::Http,
                };
                (kind, Some(*status))
            }
            ClientError::ResponseTooLarge { .. } => (MediaErrorKind::ResponseTooLarge, None),
            ClientError::InvalidResponse(_) => (MediaErrorKind::InvalidResponse, None),
            ClientError::Unauthenticated(_) => (MediaErrorKind::Unauthenticated, None),
            ClientError::Unsupported(_) => (MediaErrorKind::Unsupported, None),
        };
        Self { kind, status }
    }

    /// 是否表示会话已不可用。
    pub fn is_unauthenticated(&self) -> bool {
        self.kind == MediaErrorKind::Unauthenticated
    }

    /// 构造一个本地分类错误（响应契约不一致时使用）。
    fn invalid_response() -> Self {
        Self {
            kind: MediaErrorKind::InvalidResponse,
            status: None,
        }
    }
}

impl From<&ClientError> for MediaError {
    fn from(error: &ClientError) -> Self {
        Self::from_client(error)
    }
}

// ---------------------------------------------------------------------------
// 状态与事件
// ---------------------------------------------------------------------------

/// 列表加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaLoad {
    /// 尚未开始（首次渲染会自动开始）。
    Idle,
    /// 正在加载第一页；旧条目会被清空，避免展示过期筛选结果。
    Loading,
    /// 已取得真实结果（可能为空列表）。
    Ready,
    /// 第一页加载失败（含 401）；可点"重试"。
    Failed(MediaError),
}

/// 详情加载结果：元数据 + 对 text/plain 读取到的真实内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDetail {
    /// 资产元数据。
    pub asset: MediaAsset,
    /// `text/plain` 为 `Some(真实内容)`；二进制类型不取内容。
    pub content: Option<MediaContent>,
}

/// 详情阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaDetailPhase {
    /// 未打开详情。
    Closed,
    /// 正在读取详情（元数据 + 可选文本内容）。
    Loading(String),
    /// 已取得真实详情。
    Ready(MediaDetail),
    /// 详情读取失败。
    Failed {
        /// 目标资产 id。
        id: String,
        /// 错误分类。
        error: MediaError,
    },
}

/// 删除阶段（页面只允许二次确认后删除）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaDeletePhase {
    /// 没有待确认 / 进行中的删除。
    Idle,
    /// 等待用户确认删除该 id。
    Confirming(String),
    /// 正在删除该 id。
    Deleting(String),
    /// 删除失败（可重试或取消）。
    Failed {
        /// 目标资产 id。
        id: String,
        /// 错误分类。
        error: MediaError,
    },
}

/// 文本资产上传阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaUploadPhase {
    /// 空闲。
    Idle,
    /// 正在上传。
    Uploading,
    /// 上传失败（真实错误）。
    Failed(MediaError),
}

/// 页面发往宿主的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEvent {
    /// 任一请求收到 401；Shell 应切到登录流程。
    Unauthenticated,
}

/// 文本上传表单的本地校验问题（不是服务端错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaFormProblem {
    /// 文件名为空。
    FilenameMissing,
    /// 文件名含路径分隔符 / 控制字符 / NUL 或超过 255 字符。
    FilenameInvalid,
    /// 文本内容为空。
    TextEmpty,
    /// 文本内容超过 512 KiB。
    TooLarge,
}

/// 把文本表单转换成真实上传请求；所有校验与客户端 / 网关保持一致。
///
/// 内容伪装（例如以 `<html` 开头）不在此处嗅探，交由服务端返回 400，页面显示真实失败。
pub fn build_text_upload(
    filename: &str,
    text: &str,
) -> Result<UploadMediaRequest, MediaFormProblem> {
    let name = filename.trim();
    if name.is_empty() {
        return Err(MediaFormProblem::FilenameMissing);
    }
    if name.chars().count() > MEDIA_MAX_FILENAME_CHARS
        || name
            .chars()
            .any(|ch| ch == '\0' || ch == '/' || ch == '\\' || ch.is_control())
    {
        return Err(MediaFormProblem::FilenameInvalid);
    }
    if text.is_empty() {
        return Err(MediaFormProblem::TextEmpty);
    }
    if text.len() > MEDIA_MAX_BYTES {
        return Err(MediaFormProblem::TooLarge);
    }
    Ok(UploadMediaRequest::from_bytes(
        name,
        "text/plain",
        text.as_bytes(),
    ))
}

// ---------------------------------------------------------------------------
// 无窗口状态控制器
// ---------------------------------------------------------------------------

/// Media 页面状态机；不依赖 GPUI，可在无窗口测试中直接驱动。
pub struct MediaController {
    source: Arc<dyn MediaSource>,
    filter: Option<String>,
    list: MediaLoad,
    items: Vec<MediaAsset>,
    total: u64,
    loading_more: bool,
    more_error: Option<MediaError>,
    list_epoch: u64,
    detail: MediaDetailPhase,
    detail_epoch: u64,
    delete: MediaDeletePhase,
    delete_epoch: u64,
    upload: MediaUploadPhase,
    upload_problem: Option<MediaFormProblem>,
    last_uploaded: Option<MediaAsset>,
    upload_epoch: u64,
}

impl MediaController {
    /// 创建空闲控制器；在 `begin_refresh` 前不会发出请求。
    pub fn new(source: Arc<dyn MediaSource>) -> Self {
        Self {
            source,
            filter: None,
            list: MediaLoad::Idle,
            items: Vec::new(),
            total: 0,
            loading_more: false,
            more_error: None,
            list_epoch: 0,
            detail: MediaDetailPhase::Closed,
            detail_epoch: 0,
            delete: MediaDeletePhase::Idle,
            delete_epoch: 0,
            upload: MediaUploadPhase::Idle,
            upload_problem: None,
            last_uploaded: None,
            upload_epoch: 0,
        }
    }

    /// 数据源。
    pub fn source(&self) -> &Arc<dyn MediaSource> {
        &self.source
    }

    /// 当前列表阶段。
    pub fn list(&self) -> &MediaLoad {
        &self.list
    }

    /// 当前已加载的条目（按服务端顺序）。
    pub fn items(&self) -> &[MediaAsset] {
        &self.items
    }

    /// 当前筛选下的总条数。
    pub fn total(&self) -> u64 {
        self.total
    }

    /// 是否还有下一页（以已加载条数对总数判断）。
    pub fn has_more(&self) -> bool {
        matches!(self.list, MediaLoad::Ready) && (self.items.len() as u64) < self.total
    }

    /// 是否正在加载更多。
    pub fn loading_more(&self) -> bool {
        self.loading_more
    }

    /// 加载更多的错误（列表本身仍保持 Ready）。
    pub fn more_error(&self) -> Option<&MediaError> {
        self.more_error.as_ref()
    }

    /// 当前类型筛选（`None` 表示全部）。
    pub fn filter(&self) -> Option<&str> {
        self.filter.as_deref()
    }

    /// 当前详情阶段。
    pub fn detail(&self) -> &MediaDetailPhase {
        &self.detail
    }

    /// 当前删除阶段。
    pub fn delete(&self) -> &MediaDeletePhase {
        &self.delete
    }

    /// 当前上传阶段。
    pub fn upload(&self) -> &MediaUploadPhase {
        &self.upload
    }

    /// 当前文本表单的本地校验问题。
    pub fn upload_problem(&self) -> Option<MediaFormProblem> {
        self.upload_problem
    }

    /// 最近一次成功上传的真实资产（用于成功提示）。
    pub fn last_uploaded(&self) -> Option<&MediaAsset> {
        self.last_uploaded.as_ref()
    }

    /// 以当前筛选与固定页大小构造某一 offset 的真实查询。
    pub fn query(&self, offset: u32) -> MediaQuery {
        MediaQuery {
            limit: MEDIA_PAGE_SIZE,
            offset,
            media_type: self.filter.clone(),
        }
    }

    /// 设置类型筛选；`None` 或空白表示全部。未知类型被拒绝并保持原筛选。
    pub fn set_filter(&mut self, media_type: Option<&str>) -> bool {
        let next = match media_type.map(str::trim) {
            None | Some("") => None,
            Some(raw) if MEDIA_ALLOWED_TYPES.contains(&raw) => Some(raw.to_owned()),
            Some(_) => return false,
        };
        if self.filter == next {
            return false;
        }
        self.filter = next;
        true
    }

    /// 开始（或重试）第一页加载；正在加载时拒绝并返回 `None`。
    pub fn begin_refresh(&mut self) -> Option<u64> {
        if self.list == MediaLoad::Loading {
            return None;
        }
        self.list_epoch = self.list_epoch.wrapping_add(1);
        self.list = MediaLoad::Loading;
        self.items.clear();
        self.total = 0;
        self.loading_more = false;
        self.more_error = None;
        if !matches!(self.delete, MediaDeletePhase::Deleting(_)) {
            self.delete = MediaDeletePhase::Idle;
        }
        Some(self.list_epoch)
    }

    /// 收回第一页结果；过期 epoch 或非加载态的结果被丢弃。
    ///
    /// 返回需要发给宿主的事件（仅 401 时存在）。
    pub fn apply_refresh(
        &mut self,
        epoch: u64,
        result: Result<MediaPageData, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.list_epoch || self.list != MediaLoad::Loading {
            return None;
        }
        let failure = match result {
            Ok(page)
                if page.offset == 0
                    && page.limit == MEDIA_PAGE_SIZE
                    && page.items.len() <= page.limit as usize
                    && page.total >= page.items.len() as u64 =>
            {
                self.items = page.items;
                self.total = page.total;
                self.loading_more = false;
                self.more_error = None;
                self.list = MediaLoad::Ready;
                return None;
            }
            Ok(_) => MediaError::invalid_response(),
            Err(error) => error,
        };
        let unauthenticated = failure.is_unauthenticated();
        self.items.clear();
        self.total = 0;
        self.loading_more = false;
        self.more_error = None;
        self.list = MediaLoad::Failed(failure);
        if unauthenticated {
            self.detail_epoch = self.detail_epoch.wrapping_add(1);
            self.detail = MediaDetailPhase::Closed;
            if !matches!(self.delete, MediaDeletePhase::Deleting(_)) {
                self.delete = MediaDeletePhase::Idle;
            }
        }
        unauthenticated.then_some(MediaEvent::Unauthenticated)
    }

    /// 开始加载更多；仅 Ready、有下一页、未在加载时可用。
    pub fn begin_load_more(&mut self) -> Option<(u64, u32)> {
        if !self.has_more() || self.loading_more {
            return None;
        }
        let offset = u32::try_from(self.items.len()).ok()?;
        self.list_epoch = self.list_epoch.wrapping_add(1);
        self.loading_more = true;
        self.more_error = None;
        Some((self.list_epoch, offset))
    }

    /// 收回加载更多结果；过期 epoch 或非加载态的结果被丢弃。
    ///
    /// 成功的条目按 id 去重后追加到现有列表；失败只记录 `more_error`，不清空已加载条目。
    pub fn apply_load_more(
        &mut self,
        epoch: u64,
        offset: u32,
        result: Result<MediaPageData, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.list_epoch || !self.loading_more {
            return None;
        }
        self.loading_more = false;
        match result {
            Ok(page)
                if page.offset == offset
                    && page.limit == MEDIA_PAGE_SIZE
                    && page.items.len() <= page.limit as usize =>
            {
                self.total = page.total;
                for asset in page.items {
                    if !self.items.iter().any(|existing| existing.id == asset.id) {
                        self.items.push(asset);
                    }
                }
                self.more_error = None;
                None
            }
            Ok(_) => {
                let error = MediaError::invalid_response();
                let unauthenticated = error.is_unauthenticated();
                self.more_error = Some(error);
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.more_error = Some(error);
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 开始读取详情；已有详情请求进行中时拒绝。
    pub fn begin_detail(&mut self, id: &str) -> Option<u64> {
        if matches!(self.detail, MediaDetailPhase::Loading(_)) {
            return None;
        }
        self.detail_epoch = self.detail_epoch.wrapping_add(1);
        self.detail = MediaDetailPhase::Loading(id.to_owned());
        Some(self.detail_epoch)
    }

    /// 收回详情结果；校验资产 / 内容一致性，过期 epoch 的结果被丢弃。
    pub fn apply_detail(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<MediaDetail, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.detail_epoch || self.detail != MediaDetailPhase::Loading(id.to_owned()) {
            return None;
        }
        let failure = match result {
            Ok(detail) => match validate_detail(&detail, id) {
                Ok(()) => {
                    if let Some(existing) = self.items.iter_mut().find(|item| item.id == id) {
                        *existing = detail.asset.clone();
                    }
                    self.detail = MediaDetailPhase::Ready(detail);
                    return None;
                }
                Err(error) => error,
            },
            Err(error) => error,
        };
        let unauthenticated = failure.is_unauthenticated();
        self.detail = MediaDetailPhase::Failed {
            id: id.to_owned(),
            error: failure,
        };
        unauthenticated.then_some(MediaEvent::Unauthenticated)
    }

    /// 关闭详情并让在途详情结果失效。
    pub fn close_detail(&mut self) {
        self.detail_epoch = self.detail_epoch.wrapping_add(1);
        self.detail = MediaDetailPhase::Closed;
    }

    /// 请求删除确认；正在删除时拒绝，其他 id 的待确认状态会被替换。
    pub fn request_delete(&mut self, id: &str) -> bool {
        if matches!(self.delete, MediaDeletePhase::Deleting(_)) {
            return false;
        }
        let in_list = self.items.iter().any(|item| item.id == id);
        let in_detail = matches!(
            &self.detail,
            MediaDetailPhase::Ready(detail) if detail.asset.id == id
        ) || matches!(&self.detail, MediaDetailPhase::Failed { id: failed, .. } if failed == id);
        if !in_list && !in_detail {
            return false;
        }
        self.delete = MediaDeletePhase::Confirming(id.to_owned());
        true
    }

    /// 取消待确认或失败的删除；正在删除时忽略。
    pub fn cancel_delete(&mut self) -> bool {
        match self.delete {
            MediaDeletePhase::Confirming(_) | MediaDeletePhase::Failed { .. } => {
                self.delete = MediaDeletePhase::Idle;
                true
            }
            _ => false,
        }
    }

    /// 开始一次真实删除；接受 Confirming 或 Failed（重试）且返回 (epoch, id)。
    pub fn begin_delete(&mut self) -> Option<(u64, String)> {
        let id = match &self.delete {
            MediaDeletePhase::Confirming(id) | MediaDeletePhase::Failed { id, .. } => id.clone(),
            _ => return None,
        };
        self.delete_epoch = self.delete_epoch.wrapping_add(1);
        self.delete = MediaDeletePhase::Deleting(id.clone());
        Some((self.delete_epoch, id))
    }

    /// 收回删除结果；成功时从列表移除、清理详情 / 成功提示，并允许页面重新加载。
    pub fn apply_delete(
        &mut self,
        epoch: u64,
        id: &str,
        result: Result<(), MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.delete_epoch || self.delete != MediaDeletePhase::Deleting(id.to_owned()) {
            return None;
        }
        match result {
            Ok(()) => {
                self.delete = MediaDeletePhase::Idle;
                if let Some(index) = self.items.iter().position(|item| item.id == id) {
                    self.items.remove(index);
                    self.total = self.total.saturating_sub(1);
                }
                if matches!(
                    &self.detail,
                    MediaDetailPhase::Ready(detail) if detail.asset.id == id
                ) || matches!(&self.detail, MediaDetailPhase::Failed { id: failed, .. } if failed == id)
                {
                    self.detail_epoch = self.detail_epoch.wrapping_add(1);
                    self.detail = MediaDetailPhase::Closed;
                }
                if matches!(&self.last_uploaded, Some(asset) if asset.id == id) {
                    self.last_uploaded = None;
                }
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.delete = MediaDeletePhase::Failed {
                    id: id.to_owned(),
                    error,
                };
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 开始文本资产上传；正在上传时拒绝并返回 `None`。
    pub fn begin_upload(&mut self) -> Option<u64> {
        if self.upload == MediaUploadPhase::Uploading {
            return None;
        }
        self.upload_epoch = self.upload_epoch.wrapping_add(1);
        self.upload = MediaUploadPhase::Uploading;
        self.upload_problem = None;
        self.last_uploaded = None;
        Some(self.upload_epoch)
    }

    /// 收回上传结果；成功时保留真实资产用于成功提示，由页面触发列表刷新。
    pub fn apply_upload(
        &mut self,
        epoch: u64,
        result: Result<MediaAsset, MediaError>,
    ) -> Option<MediaEvent> {
        if epoch != self.upload_epoch || self.upload != MediaUploadPhase::Uploading {
            return None;
        }
        match result {
            Ok(asset) => {
                self.upload = MediaUploadPhase::Idle;
                self.upload_problem = None;
                self.last_uploaded = Some(asset);
                None
            }
            Err(error) => {
                let unauthenticated = error.is_unauthenticated();
                self.upload = MediaUploadPhase::Failed(error);
                unauthenticated.then_some(MediaEvent::Unauthenticated)
            }
        }
    }

    /// 设置本地表单校验问题。
    pub fn set_upload_problem(&mut self, problem: Option<MediaFormProblem>) {
        self.upload_problem = problem;
    }
}

fn validate_detail(detail: &MediaDetail, requested_id: &str) -> Result<(), MediaError> {
    if detail.asset.id != requested_id {
        return Err(MediaError::invalid_response());
    }
    if let Some(content) = &detail.content
        && (content.id != detail.asset.id
            || content.media_type != detail.asset.media_type
            || content.size != detail.asset.size
            || content.sha256 != detail.asset.sha256)
    {
        return Err(MediaError::invalid_response());
    }
    if detail.asset.media_type == "text/plain" {
        match &detail.content {
            Some(content) if content.text().is_some() => {}
            _ => return Err(MediaError::invalid_response()),
        }
    }
    Ok(())
}

/// 读取一条真实详情：先读元数据，仅对 `text/plain` 再读真实内容（避免为图片下载大块 base64）。
async fn load_detail(source: &dyn MediaSource, id: String) -> Result<MediaDetail, MediaError> {
    let asset = source
        .get_media(id)
        .await
        .map_err(|error| MediaError::from_client(&error))?;
    let content = if asset.media_type == "text/plain" {
        Some(
            source
                .get_media_content(asset.id.clone())
                .await
                .map_err(|error| MediaError::from_client(&error))?,
        )
    } else {
        None
    };
    Ok(MediaDetail { asset, content })
}

// ---------------------------------------------------------------------------
// 文案（页面内 zh-CN / en-US / ar 小表，不改共享 i18n.rs）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaTextKey {
    Subtitle,
    ListTitle,
    CountFormat,
    LoadingTitle,
    LoadingBody,
    EmptyTitle,
    EmptyBody,
    ErrorTitle,
    AuthTitle,
    AuthBody,
    ErrorForbidden,
    ErrorNotFound,
    ErrorBadRequest,
    ErrorPayloadTooLarge,
    ErrorServer,
    ErrorRateLimited,
    ErrorNetwork,
    ErrorTimeout,
    ErrorConfiguration,
    ErrorUnsupported,
    ErrorInvalidResponse,
    ErrorResponseTooLarge,
    ErrorHttp,
    Retry,
    Refresh,
    FilterAll,
    LoadMore,
    LoadingMore,
    AllLoaded,
    LoadMoreError,
    DetailTitle,
    DetailLoading,
    DetailFailed,
    DetailClose,
    FieldFilename,
    FieldType,
    FieldSize,
    FieldSha,
    FieldId,
    FieldCreated,
    PreviewTitle,
    PreviewUnavailable,
    PreviewFailed,
    DeleteAction,
    DeleteConfirm,
    DeleteConfirmBody,
    ConfirmDelete,
    Cancel,
    Deleting,
    DeleteFailed,
    UploadTitle,
    UploadDescription,
    UploadFilenameLabel,
    UploadFilenamePlaceholder,
    UploadTextLabel,
    UploadTextPlaceholder,
    UploadAction,
    Uploading,
    UploadSuccess,
    UploadBinaryNote,
    ProblemFilenameMissing,
    ProblemFilenameInvalid,
    ProblemTextEmpty,
    ProblemTooLarge,
    UploadRejected,
    CopyLabel,
}

#[cfg(test)]
impl MediaTextKey {
    const ALL: &'static [MediaTextKey] = &[
        Self::Subtitle,
        Self::ListTitle,
        Self::CountFormat,
        Self::LoadingTitle,
        Self::LoadingBody,
        Self::EmptyTitle,
        Self::EmptyBody,
        Self::ErrorTitle,
        Self::AuthTitle,
        Self::AuthBody,
        Self::ErrorForbidden,
        Self::ErrorNotFound,
        Self::ErrorBadRequest,
        Self::ErrorPayloadTooLarge,
        Self::ErrorServer,
        Self::ErrorRateLimited,
        Self::ErrorNetwork,
        Self::ErrorTimeout,
        Self::ErrorConfiguration,
        Self::ErrorUnsupported,
        Self::ErrorInvalidResponse,
        Self::ErrorResponseTooLarge,
        Self::ErrorHttp,
        Self::Retry,
        Self::Refresh,
        Self::FilterAll,
        Self::LoadMore,
        Self::LoadingMore,
        Self::AllLoaded,
        Self::LoadMoreError,
        Self::DetailTitle,
        Self::DetailLoading,
        Self::DetailFailed,
        Self::DetailClose,
        Self::FieldFilename,
        Self::FieldType,
        Self::FieldSize,
        Self::FieldSha,
        Self::FieldId,
        Self::FieldCreated,
        Self::PreviewTitle,
        Self::PreviewUnavailable,
        Self::PreviewFailed,
        Self::DeleteAction,
        Self::DeleteConfirm,
        Self::DeleteConfirmBody,
        Self::ConfirmDelete,
        Self::Cancel,
        Self::Deleting,
        Self::DeleteFailed,
        Self::UploadTitle,
        Self::UploadDescription,
        Self::UploadFilenameLabel,
        Self::UploadFilenamePlaceholder,
        Self::UploadTextLabel,
        Self::UploadTextPlaceholder,
        Self::UploadAction,
        Self::Uploading,
        Self::UploadSuccess,
        Self::UploadBinaryNote,
        Self::ProblemFilenameMissing,
        Self::ProblemFilenameInvalid,
        Self::ProblemTextEmpty,
        Self::ProblemTooLarge,
        Self::UploadRejected,
        Self::CopyLabel,
    ];
}

const MEDIA_TEXT: &[(MediaTextKey, &str, &str, &str)] = &[
    (
        MediaTextKey::Subtitle,
        "按用户与租户隔离的真实媒体资产。当前切片展示安全元数据、真实文本内容预览与文本资产上传；二进制上传与图片预览尚未实现。",
        "Real media assets isolated per user and tenant. This slice shows safe metadata, real text previews and text-asset upload; binary upload and image previews are not implemented yet.",
        "أصول وسائط حقيقية معزولة حسب المستخدم والمستأجر. يعرض هذا الإصدار البيانات الوصفية الآمنة ومعاينات النصوص الحقيقية ورفع أصول النصوص؛ رفع الملفات الثنائية ومعاينة الصور غير منفّذين بعد.",
    ),
    (
        MediaTextKey::ListTitle,
        "媒体资产",
        "Media assets",
        "أصول الوسائط",
    ),
    (
        MediaTextKey::CountFormat,
        "已加载 {loaded} / 共 {total} 条",
        "{loaded} loaded / {total} total",
        "تم تحميل {loaded} / الإجمالي {total}",
    ),
    (
        MediaTextKey::LoadingTitle,
        "正在加载媒体资产…",
        "Loading media…",
        "جارٍ تحميل الوسائط…",
    ),
    (
        MediaTextKey::LoadingBody,
        "正在读取当前筛选下的第一页真实元数据。",
        "Reading the first page of real metadata for the current filter.",
        "تُقرأ الصفحة الأولى من البيانات الوصفية الحقيقية للتصفية الحالية.",
    ),
    (
        MediaTextKey::EmptyTitle,
        "还没有媒体资产",
        "No media assets yet",
        "لا توجد أصول وسائط بعد",
    ),
    (
        MediaTextKey::EmptyBody,
        "上传一个真实文本资产后，它会出现在这里；当前筛选下也可能没有匹配项。",
        "Upload a real text asset and it will appear here; the current filter may also match nothing.",
        "ارفع أصل نص حقيقيًا ليظهر هنا؛ قد لا تطابق التصفية الحالية أي عنصر أيضًا.",
    ),
    (
        MediaTextKey::ErrorTitle,
        "加载失败",
        "Failed to load",
        "تعذّر التحميل",
    ),
    (
        MediaTextKey::AuthTitle,
        "需要登录",
        "Sign in required",
        "يلزم تسجيل الدخول",
    ),
    (
        MediaTextKey::AuthBody,
        "请先登录；登录后返回本页并重试。",
        "Sign in first, then return to this page and retry.",
        "سجّل الدخول أولًا ثم عُد إلى هذه الصفحة وأعد المحاولة.",
    ),
    (
        MediaTextKey::ErrorForbidden,
        "当前账号没有权限执行该媒体操作（需要 chat:read / chat:write）。",
        "This account cannot perform that media operation (chat:read / chat:write required).",
        "لا يملك هذا الحساب صلاحية تنفيذ عملية الوسائط هذه (يلزم chat:read / chat:write).",
    ),
    (
        MediaTextKey::ErrorNotFound,
        "该媒体资产不存在，或不属于当前用户 / 租户。",
        "That media asset does not exist or is not owned by this user / tenant.",
        "أصل الوسائط غير موجود أو لا يخص هذا المستخدم / المستأجر.",
    ),
    (
        MediaTextKey::ErrorBadRequest,
        "媒体请求非法：文件名、类型、内容校验（含伪装类型）或 base64 未通过服务端校验。",
        "Invalid media request: filename, type, content sniffing (including disguised types) or base64 was rejected by the server.",
        "طلب وسائط غير صالح: رفض الخادم اسم الملف أو النوع أو فحص المحتوى (بما في ذلك الأنواع المموّهة) أو base64.",
    ),
    (
        MediaTextKey::ErrorPayloadTooLarge,
        "内容超过 512 KiB 媒体上限，或请求体超过网关配置上限。",
        "The content exceeds the 512 KiB media limit, or the request body exceeds the gateway limit.",
        "يتجاوز المحتوى حد الوسائط البالغ 512 KiB، أو يتجاوز جسم الطلب حد البوابة.",
    ),
    (
        MediaTextKey::ErrorServer,
        "网关返回内部错误（例如未配置媒体存储、资产文件缺失或内容摘要不符）。",
        "The gateway returned an internal error (for example no media storage configured, a missing asset file, or a digest mismatch).",
        "أعادت البوابة خطأً داخليًا (مثل عدم تهيئة تخزين الوسائط أو فقدان ملف الأصل أو عدم تطابق الملخص).",
    ),
    (
        MediaTextKey::ErrorRateLimited,
        "请求过于频繁，请稍后再试。",
        "Too many requests. Try again later.",
        "طلبات كثيرة جدًا. أعد المحاولة لاحقًا.",
    ),
    (
        MediaTextKey::ErrorNetwork,
        "无法连接网关，请检查服务是否正在运行。",
        "Could not reach the gateway. Check that it is running.",
        "تعذّر الوصول إلى البوابة. تحقق من أنها تعمل.",
    ),
    (
        MediaTextKey::ErrorTimeout,
        "请求超时，请稍后重试。",
        "The request timed out. Try again later.",
        "انتهت مهلة الطلب. أعد المحاولة لاحقًا.",
    ),
    (
        MediaTextKey::ErrorConfiguration,
        "尚未连接支持媒体的客户端，或客户端配置无效，无法发起请求。",
        "No media-capable client is connected, or the client configuration is invalid; no request was sent.",
        "لا يوجد عميل يدعم الوسائط متصل، أو إعداد العميل غير صالح؛ لم يُرسل أي طلب.",
    ),
    (
        MediaTextKey::ErrorUnsupported,
        "当前客户端不支持媒体操作（该实现未提供 Media 方法）。",
        "This client does not support media operations (it does not implement the Media methods).",
        "هذا العميل لا يدعم عمليات الوسائط (لا ينفّذ طرق Media).",
    ),
    (
        MediaTextKey::ErrorInvalidResponse,
        "网关返回了无法识别的媒体响应。",
        "The gateway returned an unrecognized media response.",
        "أعادت البوابة استجابة وسائط غير معروفة.",
    ),
    (
        MediaTextKey::ErrorResponseTooLarge,
        "网关响应超过客户端上限。",
        "The gateway response exceeded the client limit.",
        "تجاوزت استجابة البوابة الحد المسموح في العميل.",
    ),
    (
        MediaTextKey::ErrorHttp,
        "请求失败，请稍后重试。",
        "The request failed. Try again later.",
        "فشل الطلب. أعد المحاولة لاحقًا.",
    ),
    (MediaTextKey::Retry, "重试", "Retry", "إعادة المحاولة"),
    (MediaTextKey::Refresh, "刷新", "Refresh", "تحديث"),
    (MediaTextKey::FilterAll, "全部", "All", "الكل"),
    (
        MediaTextKey::LoadMore,
        "加载更多",
        "Load more",
        "تحميل المزيد",
    ),
    (
        MediaTextKey::LoadingMore,
        "正在加载更多…",
        "Loading more…",
        "جارٍ تحميل المزيد…",
    ),
    (
        MediaTextKey::AllLoaded,
        "已显示全部",
        "All loaded",
        "تم تحميل الكل",
    ),
    (
        MediaTextKey::LoadMoreError,
        "加载更多失败",
        "Failed to load more",
        "تعذّر تحميل المزيد",
    ),
    (
        MediaTextKey::DetailTitle,
        "资产详情",
        "Asset details",
        "تفاصيل الأصل",
    ),
    (
        MediaTextKey::DetailLoading,
        "正在读取资产详情与真实内容…",
        "Reading asset details and real content…",
        "تُقرأ تفاصيل الأصل والمحتوى الحقيقي…",
    ),
    (
        MediaTextKey::DetailFailed,
        "读取详情失败",
        "Failed to read details",
        "تعذّر قراءة التفاصيل",
    ),
    (MediaTextKey::DetailClose, "关闭", "Close", "إغلاق"),
    (
        MediaTextKey::FieldFilename,
        "文件名",
        "Filename",
        "اسم الملف",
    ),
    (MediaTextKey::FieldType, "类型", "Type", "النوع"),
    (MediaTextKey::FieldSize, "大小", "Size", "الحجم"),
    (MediaTextKey::FieldSha, "SHA-256", "SHA-256", "SHA-256"),
    (MediaTextKey::FieldId, "资产 ID", "Asset ID", "معرّف الأصل"),
    (
        MediaTextKey::FieldCreated,
        "创建时间",
        "Created",
        "وقت الإنشاء",
    ),
    (
        MediaTextKey::PreviewTitle,
        "文本预览",
        "Text preview",
        "معاينة النص",
    ),
    (
        MediaTextKey::PreviewUnavailable,
        "该二进制类型的内容已由服务端保存，但本页不渲染图片缩略图或大图：二进制预览 UI 尚未实现。",
        "The server stored this binary content, but this page does not render image thumbnails or full images: binary preview UI is not implemented yet.",
        "خزّن الخادم هذا المحتوى الثنائي، لكن هذه الصفحة لا تعرض المصغّرات أو الصور الكاملة: واجهة معاينة الملفات الثنائية غير منفّذة بعد.",
    ),
    (
        MediaTextKey::PreviewFailed,
        "无法显示文本内容：响应内容与元数据不一致或不是合法 UTF-8。",
        "Cannot display the text content: the response is inconsistent with its metadata or is not valid UTF-8.",
        "تعذّر عرض محتوى النص: الاستجابة لا تطابق بياناتها الوصفية أو ليست UTF-8 صالحة.",
    ),
    (MediaTextKey::DeleteAction, "删除", "Delete", "حذف"),
    (
        MediaTextKey::DeleteConfirm,
        "确认删除？",
        "Delete this asset?",
        "حذف هذا الأصل؟",
    ),
    (
        MediaTextKey::DeleteConfirmBody,
        "将同时删除元数据与服务器上的真实文件，操作不可撤销。",
        "This removes both the metadata and the real file on the server; it cannot be undone.",
        "سيؤدي هذا إلى حذف البيانات الوصفية والملف الحقيقي على الخادم معًا، ولا يمكن التراجع.",
    ),
    (
        MediaTextKey::ConfirmDelete,
        "确认删除",
        "Confirm delete",
        "تأكيد الحذف",
    ),
    (MediaTextKey::Cancel, "取消", "Cancel", "إلغاء"),
    (
        MediaTextKey::Deleting,
        "正在删除…",
        "Deleting…",
        "جارٍ الحذف…",
    ),
    (
        MediaTextKey::DeleteFailed,
        "删除失败",
        "Delete failed",
        "فشل الحذف",
    ),
    (
        MediaTextKey::UploadTitle,
        "上传文本资产",
        "Upload a text asset",
        "رفع أصل نص",
    ),
    (
        MediaTextKey::UploadDescription,
        "填写文件名与文本内容：页面会调用真实 POST /v1/media 写入服务器文件与元数据，不做假上传。",
        "Enter a filename and text: the page calls the real POST /v1/media and stores real bytes plus metadata on the server; nothing is faked.",
        "أدخل اسم الملف والنص: تستدعي الصفحة POST /v1/media الحقيقي وتخزّن بايتات وبيانات وصفية حقيقية على الخادم؛ لا شيء وهمي.",
    ),
    (
        MediaTextKey::UploadFilenameLabel,
        "文件名",
        "Filename",
        "اسم الملف",
    ),
    (
        MediaTextKey::UploadFilenamePlaceholder,
        "例如 notes.txt",
        "e.g. notes.txt",
        "مثل notes.txt",
    ),
    (
        MediaTextKey::UploadTextLabel,
        "文本内容",
        "Text content",
        "محتوى النص",
    ),
    (
        MediaTextKey::UploadTextPlaceholder,
        "输入 UTF-8 文本（text/plain，最多 512 KiB）",
        "Enter UTF-8 text (text/plain, up to 512 KiB)",
        "أدخل نصًا بترميز UTF-8 (text/plain، حتى 512 KiB)",
    ),
    (
        MediaTextKey::UploadAction,
        "上传文本资产",
        "Upload text asset",
        "رفع أصل النص",
    ),
    (
        MediaTextKey::Uploading,
        "正在上传…",
        "Uploading…",
        "جارٍ الرفع…",
    ),
    (
        MediaTextKey::UploadSuccess,
        "已上传",
        "Uploaded",
        "تم الرفع",
    ),
    (
        MediaTextKey::UploadBinaryNote,
        "二进制文件（PNG / JPEG / WebP / GIF）上传 UI 与图片缩略图尚未实现；本页不提供假上传按钮。上方可以创建真实的 text/plain 文本资产。",
        "Binary file (PNG / JPEG / WebP / GIF) upload UI and image thumbnails are not implemented yet; this page offers no fake upload button. Use the form above to create real text/plain text assets.",
        "واجهة رفع الملفات الثنائية (PNG / JPEG / WebP / GIF) ومصغّرات الصور غير منفّذة بعد؛ لا تقدّم هذه الصفحة زر رفع وهميًا. استخدم النموذج أعلاه لإنشاء أصول text/plain حقيقية.",
    ),
    (
        MediaTextKey::ProblemFilenameMissing,
        "请填写文件名",
        "Enter a filename",
        "أدخل اسم الملف",
    ),
    (
        MediaTextKey::ProblemFilenameInvalid,
        "文件名不能含路径分隔符或控制字符，且不超过 255 个字符。",
        "The filename must not contain path separators or control characters and must be at most 255 characters.",
        "يجب ألا يحتوي اسم الملف على فواصل مسار أو أحرف تحكم، وألا يتجاوز 255 حرفًا.",
    ),
    (
        MediaTextKey::ProblemTextEmpty,
        "文本内容不能为空",
        "Text content must not be empty",
        "محتوى النص لا يجوز أن يكون فارغًا",
    ),
    (
        MediaTextKey::ProblemTooLarge,
        "文本内容超过 512 KiB 上限",
        "Text content exceeds the 512 KiB limit",
        "يتجاوز محتوى النص حد 512 KiB",
    ),
    (
        MediaTextKey::UploadRejected,
        "服务端拒绝了该文本：请检查内容（例如不能伪装为 HTML / SVG）与格式。",
        "The server rejected this text: check the content (for example it must not be disguised HTML / SVG) and format.",
        "رفض الخادم هذا النص: تحقق من المحتوى (مثلًا يجب ألا يكون HTML / SVG مموّهًا) ومن التنسيق.",
    ),
    (MediaTextKey::CopyLabel, "复制", "Copy", "نسخ"),
];

fn text(lang: Lang, key: MediaTextKey) -> &'static str {
    match MEDIA_TEXT.iter().find(|(entry, ..)| *entry == key) {
        Some((_, zh, en, ar)) => match lang {
            Lang::ZhCn => zh,
            Lang::EnUs => en,
            Lang::Ar => ar,
        },
        None => "—",
    }
}

fn error_text(lang: Lang, error: &MediaError) -> String {
    let key = match error.kind {
        MediaErrorKind::Configuration => MediaTextKey::ErrorConfiguration,
        MediaErrorKind::Network => MediaTextKey::ErrorNetwork,
        MediaErrorKind::Timeout => MediaTextKey::ErrorTimeout,
        MediaErrorKind::Unauthenticated => MediaTextKey::AuthBody,
        MediaErrorKind::BadRequest => MediaTextKey::ErrorBadRequest,
        MediaErrorKind::Forbidden => MediaTextKey::ErrorForbidden,
        MediaErrorKind::NotFound => MediaTextKey::ErrorNotFound,
        MediaErrorKind::PayloadTooLarge => MediaTextKey::ErrorPayloadTooLarge,
        MediaErrorKind::RateLimited => MediaTextKey::ErrorRateLimited,
        MediaErrorKind::Server => MediaTextKey::ErrorServer,
        MediaErrorKind::Http => MediaTextKey::ErrorHttp,
        MediaErrorKind::ResponseTooLarge => MediaTextKey::ErrorResponseTooLarge,
        MediaErrorKind::InvalidResponse => MediaTextKey::ErrorInvalidResponse,
        MediaErrorKind::Unsupported => MediaTextKey::ErrorUnsupported,
    };
    let mut message = text(lang, key).to_owned();
    if let Some(status) = error.status {
        message.push_str(&format!(" (HTTP {status})"));
    }
    message
}

fn upload_problem_text(lang: Lang, problem: MediaFormProblem) -> &'static str {
    match problem {
        MediaFormProblem::FilenameMissing => text(lang, MediaTextKey::ProblemFilenameMissing),
        MediaFormProblem::FilenameInvalid => text(lang, MediaTextKey::ProblemFilenameInvalid),
        MediaFormProblem::TextEmpty => text(lang, MediaTextKey::ProblemTextEmpty),
        MediaFormProblem::TooLarge => text(lang, MediaTextKey::ProblemTooLarge),
    }
}

fn count_text(lang: Lang, loaded: usize, total: u64) -> String {
    text(lang, MediaTextKey::CountFormat)
        .replace("{loaded}", &loaded.to_string())
        .replace("{total}", &total.to_string())
}

fn uploaded_notice(lang: Lang, asset: &MediaAsset) -> String {
    format!(
        "{}: {} ({})",
        text(lang, MediaTextKey::UploadSuccess),
        asset.filename,
        asset.id
    )
}

fn media_icon(media_type: &str) -> IconKind {
    if media_type.starts_with("image/") {
        IconKind::Image
    } else {
        IconKind::FileText
    }
}

/// 人类可读的字节数（B / KiB / MiB）。
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

/// Unix 毫秒时间戳 → `YYYY-MM-DD HH:MM UTC`（无时区数据库依赖）。
pub fn format_timestamp(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        remainder / 3600,
        (remainder % 3600) / 60
    )
}

// Howard Hinnant's `civil_from_days`（Unix 天数 → 公历日期），适配 i64。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

/// 可独立挂载的 Media 页面实体。
///
/// 用 `cx.new(|_| MediaPage::new(client, theme, lang))` 创建；首次渲染自动加载第一页。
/// 文本上传只在点击"上传文本资产"或宿主传入请求时执行；没有假上传 / 假预览按钮。
pub struct MediaPage {
    controller: MediaController,
    theme: DshTheme,
    lang: Lang,
    filename_input: Option<Entity<InputState>>,
    text_input: Option<Entity<TextareaState>>,
    input_lang: Option<Lang>,
    form_reset_pending: bool,
}

impl EventEmitter<MediaEvent> for MediaPage {}

impl MediaPage {
    /// 用真实客户端创建页面。
    pub fn new(client: Arc<dyn ChironClient>, theme: DshTheme, lang: Lang) -> Self {
        Self::with_source(Arc::new(ClientMediaSource::new(client)), theme, lang)
    }

    /// 用任意 [`MediaSource`] 创建页面（测试或宿主自定义 transport）。
    pub fn with_source(source: Arc<dyn MediaSource>, theme: DshTheme, lang: Lang) -> Self {
        Self {
            controller: MediaController::new(source),
            theme,
            lang,
            filename_input: None,
            text_input: None,
            input_lang: None,
            form_reset_pending: false,
        }
    }

    /// 只读控制器（测试 / 诊断 / 宿主读取状态）。
    pub fn controller(&self) -> &MediaController {
        &self.controller
    }

    /// 当前 DSH 主题。
    pub fn theme(&self) -> DshTheme {
        self.theme
    }

    /// 当前主题名。
    pub fn theme_name(&self) -> ThemeName {
        self.theme.name
    }

    /// 设置 DSH 主题；返回是否有变化。
    pub fn set_theme(&mut self, theme: DshTheme) -> bool {
        if self.theme == theme {
            return false;
        }
        self.theme = theme;
        true
    }

    /// 按主题名设置（与 `AppShell` 的主题枚举配套）；返回是否有变化。
    pub fn set_theme_name(&mut self, theme: ThemeName) -> bool {
        let next = dsh_theme_for(theme);
        if self.theme == next {
            return false;
        }
        self.theme = next;
        true
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言；返回是否有变化（下一次渲染会同步输入框占位符）。
    pub fn set_lang(&mut self, lang: Lang) -> bool {
        if self.lang == lang {
            return false;
        }
        self.lang = lang;
        true
    }

    /// 首次加载（首次渲染自动调用，幂等）。
    fn ensure_loaded(&mut self, cx: &mut Context<Self>) {
        if *self.controller.list() == MediaLoad::Idle {
            self.start_refresh(cx);
        }
    }

    /// 强制重新加载当前筛选下的第一页；正在加载时返回 `false`。
    pub fn refresh(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(epoch) = self.controller.begin_refresh() else {
            return false;
        };
        let query = self.controller.query(0);
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_media(query)
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_refresh(epoch, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        let _ = self.refresh(cx);
    }

    fn start_load_more(&mut self, cx: &mut Context<Self>) {
        let Some((epoch, offset)) = self.controller.begin_load_more() else {
            return;
        };
        let query = self.controller.query(offset);
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .list_media(query)
                .await
                .map_err(|error| MediaError::from_client(&error));
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_load_more(epoch, offset, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_detail(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_detail(&id) else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = load_detail(source.as_ref(), id.clone()).await;
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_detail(epoch, &id, result) {
                    cx.emit(event);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_delete(&mut self, cx: &mut Context<Self>) {
        let Some((epoch, id)) = self.controller.begin_delete() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .delete_media(id.clone())
                .await
                .map_err(|error| MediaError::from_client(&error));
            let succeeded = result.is_ok();
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_delete(epoch, &id, result) {
                    cx.emit(event);
                }
                if succeeded {
                    // 按服务端真实顺序重新加载列表（删除后分页偏移会变化）。
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_upload(&mut self, request: UploadMediaRequest, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_upload() else {
            return;
        };
        let source = self.controller.source().clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = source
                .upload_media(request)
                .await
                .map_err(|error| MediaError::from_client(&error));
            let succeeded = result.is_ok();
            let _ = this.update(cx, |page, cx| {
                if let Some(event) = page.controller.apply_upload(epoch, result) {
                    cx.emit(event);
                }
                if succeeded {
                    page.form_reset_pending = true;
                    page.start_refresh(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ------------------------------------------------------------------ 输入框

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filename_input.is_none() {
            let placeholder = text(self.lang, MediaTextKey::UploadFilenamePlaceholder);
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
            self.filename_input = Some(input);
        }
        if self.text_input.is_none() {
            let placeholder = text(self.lang, MediaTextKey::UploadTextPlaceholder);
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .placeholder(placeholder)
                    .auto_grow(3, 8)
            });
            self.text_input = Some(input);
        }
        if self.input_lang != Some(self.lang) {
            let filename_placeholder = text(self.lang, MediaTextKey::UploadFilenamePlaceholder);
            let text_placeholder = text(self.lang, MediaTextKey::UploadTextPlaceholder);
            if let Some(input) = &self.filename_input {
                input.update(cx, |state, cx| {
                    state.set_placeholder(filename_placeholder, window, cx)
                });
            }
            if let Some(input) = &self.text_input {
                input.update(cx, |state, cx| {
                    state.set_placeholder(text_placeholder, window, cx)
                });
            }
            self.input_lang = Some(self.lang);
        }
        if self.form_reset_pending {
            if let Some(input) = &self.filename_input {
                input.update(cx, |state, cx| state.set_value("", window, cx));
            }
            if let Some(input) = &self.text_input {
                input.update(cx, |state, cx| state.set_value("", window, cx));
            }
            self.form_reset_pending = false;
        }
    }

    fn filename_text(&self, cx: &App) -> String {
        self.filename_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn body_text(&self, cx: &App) -> String {
        self.text_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    // ------------------------------------------------------------------ 动作

    fn on_refresh_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_refresh(cx);
    }

    fn on_load_more_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_load_more(cx);
    }

    fn on_filter_click(
        &mut self,
        media_type: Option<&'static str>,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *self.controller.list() == MediaLoad::Loading {
            return;
        }
        if self.controller.set_filter(media_type) {
            self.start_refresh(cx);
        } else {
            cx.notify();
        }
    }

    fn on_view_click(
        &mut self,
        id: String,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_detail(id, cx);
    }

    fn on_retry_detail_click(
        &mut self,
        id: String,
        _: &ClickEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.start_detail(id, cx);
    }

    fn on_close_detail_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.controller.close_detail();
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
            cx.notify();
        }
    }

    fn on_confirm_delete_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.start_delete(cx);
    }

    fn on_cancel_delete_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.cancel_delete() {
            cx.notify();
        }
    }

    fn on_upload_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let filename = self.filename_text(cx);
        let body = self.body_text(cx);
        match build_text_upload(&filename, &body) {
            Ok(request) => {
                self.form_reset_pending = false;
                self.start_upload(request, cx);
            }
            Err(problem) => {
                self.controller.set_upload_problem(Some(problem));
                cx.notify();
            }
        }
    }

    // ------------------------------------------------------------------ 渲染辅助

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
                .child(tr(lang, Msg::NavMedia)),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_CONTROL,
                )
                .child(text(lang, MediaTextKey::Subtitle)),
            )
    }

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

    fn state_panel(
        palette: Palette,
        icon: IconKind,
        icon_color: &'static str,
        title: &'static str,
        body: String,
        action: Option<AnyElement>,
    ) -> AnyElement {
        Self::card(palette)
            .items_center()
            .p(px(DSH_SPACE_24))
            .gap(px(DSH_SPACE_12))
            .child(
                div()
                    .size(px(MEDIA_STATE_ICON_SIZE))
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

    fn retry_button(
        palette: Palette,
        id: &'static str,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Button::outline(id, palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(text(lang, MediaTextKey::Retry))
            .accessibility_id(id)
            .on_click(cx.listener(Self::on_refresh_click))
            .into_any_element()
    }

    fn loading_view(palette: Palette, lang: Lang) -> AnyElement {
        Self::card(palette)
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
                .child(text(lang, MediaTextKey::LoadingTitle)),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text(lang, MediaTextKey::LoadingBody)),
            )
            .into_any_element()
    }

    fn error_view(
        palette: Palette,
        lang: Lang,
        error: &MediaError,
        id: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if error.is_unauthenticated() {
            return Self::state_panel(
                palette,
                IconKind::User,
                palette.label.secondary,
                text(lang, MediaTextKey::AuthTitle),
                text(lang, MediaTextKey::AuthBody).to_owned(),
                Some(Self::retry_button(palette, id, lang, cx)),
            );
        }
        Self::state_panel(
            palette,
            IconKind::CircleAlert,
            palette.accessible.error,
            text(lang, MediaTextKey::ErrorTitle),
            error_text(lang, error),
            Some(Self::retry_button(palette, id, lang, cx)),
        )
    }

    fn info_row(
        palette: Palette,
        cx: &mut Context<Self>,
        label: &'static str,
        value: impl Into<SharedString>,
        value_type: crate::dsh_tokens::DshTypeStyle,
    ) -> Div {
        let value = value.into();
        div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_10))
            .px(px(MEDIA_CARD_PADDING))
            .py(px(DSH_SPACE_6))
            .child(
                apply_type(
                    div()
                        .flex_none()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(label),
            )
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    value_type,
                )
                .child(value),
            )
    }

    fn notice_row(
        palette: Palette,
        cx: &mut Context<Self>,
        message: impl Into<String>,
        icon: IconKind,
        icon_color: &'static str,
    ) -> Div {
        let message: String = message.into();
        div()
            .flex_row_dir(cx)
            .items_start()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .px(px(MEDIA_CARD_PADDING))
            .py(px(DSH_SPACE_10))
            .bg(color(palette.bg.layer_2))
            .child(Icon::new(icon).size(14.0).color(color(icon_color)))
            .child(
                apply_type(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(message),
            )
    }

    // ------------------------------------------------------------------ 上传卡片

    fn upload_card(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let uploading = *self.controller.upload() == MediaUploadPhase::Uploading;

        let filename_slot: AnyElement = match &self.filename_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    InputField::new(input, palette)
                        .disabled(uploading)
                        .aria_label(text(lang, MediaTextKey::UploadFilenameLabel))
                        .accessibility_id("media.upload.filename"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };
        let text_slot: AnyElement = match &self.text_input {
            Some(input) => div()
                .w_full()
                .min_w_0()
                .child(
                    TextareaField::new(input, palette)
                        .min_height(96.0)
                        .disabled(uploading)
                        .aria_label(text(lang, MediaTextKey::UploadTextLabel))
                        .accessibility_id("media.upload.text"),
                )
                .into_any_element(),
            None => div().w_full().into_any_element(),
        };

        let button = Button::primary("media-upload-action", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Upload)
            .label(text(lang, MediaTextKey::UploadAction))
            .accessibility_id("media.upload")
            .disabled(uploading)
            .on_click(cx.listener(Self::on_upload_click));

        let mut actions = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(button.into_any_element());
        if uploading {
            actions = actions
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
                    .child(text(lang, MediaTextKey::Uploading)),
                );
        }

        let mut card = Self::card(palette)
            .p(px(DSH_SPACE_16))
            .gap(px(DSH_SPACE_10))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Icon::new(IconKind::Upload)
                            .size(16.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_BASE_16_STRONG,
                        )
                        .child(text(lang, MediaTextKey::UploadTitle)),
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
                .child(text(lang, MediaTextKey::UploadDescription)),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(text(lang, MediaTextKey::UploadFilenameLabel)),
                    )
                    .child(filename_slot),
            )
            .child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_2))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(text(lang, MediaTextKey::UploadTextLabel)),
                    )
                    .child(text_slot),
            )
            .child(actions);

        if let Some(problem) = self.controller.upload_problem() {
            card = card.child(Self::notice_row(
                palette,
                cx,
                upload_problem_text(lang, problem),
                IconKind::CircleAlert,
                palette.accessible.warning,
            ));
        }
        if let MediaUploadPhase::Failed(error) = self.controller.upload() {
            card = card.child(Self::notice_row(
                palette,
                cx,
                error_text(lang, error),
                IconKind::CircleAlert,
                palette.accessible.error,
            ));
        }
        if let Some(asset) = self.controller.last_uploaded() {
            card = card.child(
                div()
                    .flex_row_dir(cx)
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .px(px(MEDIA_CARD_PADDING))
                    .py(px(DSH_SPACE_10))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(IconKind::CircleCheck)
                            .size(14.0)
                            .color(color(palette.accessible.success)),
                    )
                    .child(
                        apply_type(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(uploaded_notice(lang, asset)),
                    ),
            );
        }
        card.child(Self::notice_row(
            palette,
            cx,
            text(lang, MediaTextKey::UploadBinaryNote),
            IconKind::Info,
            palette.accessible.info,
        ))
        .into_any_element()
    }

    // ------------------------------------------------------------------ 详情卡片

    fn detail_section(
        &self,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let phase = self.controller.detail().clone();
        match phase {
            MediaDetailPhase::Closed => None,
            MediaDetailPhase::Loading(id) => Some(
                Self::card(palette)
                    .p(px(DSH_SPACE_16))
                    .gap(px(DSH_SPACE_8))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_8))
                            .child(
                                Icon::new(IconKind::Spinner)
                                    .size(16.0)
                                    .color(color(palette.label.tertiary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(text(lang, MediaTextKey::DetailTitle)),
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
                        .child(format!(
                            "{} ({id})",
                            text(lang, MediaTextKey::DetailLoading)
                        )),
                    )
                    .into_any_element(),
            ),
            MediaDetailPhase::Failed { id, error } => {
                let retry_id = id.clone();
                let retry = Button::outline("media-detail-retry", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Refresh)
                    .label(text(lang, MediaTextKey::Retry))
                    .accessibility_id("media.detail.retry")
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.on_retry_detail_click(retry_id.clone(), event, window, cx)
                    }));
                let close = Button::ghost("media-detail-close", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Close)
                    .label(text(lang, MediaTextKey::DetailClose))
                    .accessibility_id("media.detail.close")
                    .on_click(cx.listener(Self::on_close_detail_click));
                Some(
                    Self::card(palette)
                        .p(px(DSH_SPACE_16))
                        .gap(px(DSH_SPACE_10))
                        .child(Self::notice_row(
                            palette,
                            cx,
                            format!(
                                "{}: {}",
                                text(lang, MediaTextKey::DetailFailed),
                                error_text(lang, &error)
                            ),
                            IconKind::CircleAlert,
                            palette.accessible.error,
                        ))
                        .child(
                            div()
                                .flex_row_dir(cx)
                                .items_center()
                                .gap(px(DSH_SPACE_8))
                                .child(retry.into_any_element())
                                .child(close.into_any_element()),
                        )
                        .into_any_element(),
                )
            }
            MediaDetailPhase::Ready(detail) => {
                let asset = &detail.asset;
                let close = Button::ghost("media-detail-close", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Close)
                    .label(text(lang, MediaTextKey::DetailClose))
                    .accessibility_id("media.detail.close")
                    .on_click(cx.listener(Self::on_close_detail_click));

                let mut card = Self::card(palette)
                    .p(px(DSH_SPACE_16))
                    .gap(px(DSH_SPACE_8))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(px(DSH_SPACE_8))
                            .child(
                                Icon::new(media_icon(&asset.media_type))
                                    .size(16.0)
                                    .color(color(palette.label.secondary)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_BASE_16_STRONG,
                                )
                                .child(text(lang, MediaTextKey::DetailTitle)),
                            )
                            .child(close.into_any_element()),
                    );

                let rows = div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .rounded(px(DSH_RADIUS_LG))
                    .border(px(DSH_HAIRLINE_WIDTH))
                    .border_color(color(palette.border.l1))
                    .bg(color(palette.bg.layer_1))
                    .overflow_hidden()
                    .child(Self::info_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::FieldFilename),
                        asset.filename.clone(),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::FieldType),
                        asset.media_type.clone(),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::FieldSize),
                        format_bytes(asset.size),
                        DSH_TYPE_CONTROL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::FieldId),
                        asset.id.clone(),
                        DSH_TYPE_SMALL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::FieldSha),
                        asset.sha256.clone(),
                        DSH_TYPE_CODE_SMALL,
                    ))
                    .child(Self::info_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::FieldCreated),
                        format_timestamp(asset.created_at),
                        DSH_TYPE_SMALL,
                    ));
                card = card.child(rows);

                if asset.media_type == "text/plain" {
                    let preview: AnyElement = match &detail.content {
                        Some(content) => match content.text() {
                            Some(body) => div()
                                .v_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(DSH_SPACE_6))
                                .child(
                                    apply_type(
                                        div().text_color(color(palette.label.secondary)),
                                        DSH_TYPE_MICRO_STRONG,
                                    )
                                    .child(text(lang, MediaTextKey::PreviewTitle)),
                                )
                                .child(
                                    CodeBlock::new(
                                        format!("media-preview-{}", asset.id),
                                        palette,
                                        body.to_owned(),
                                    )
                                    .language("text/plain")
                                    .copy_label(text(lang, MediaTextKey::CopyLabel))
                                    .max_height(MEDIA_PREVIEW_MAX_HEIGHT)
                                    .wrap(true),
                                )
                                .into_any_element(),
                            None => Self::notice_row(
                                palette,
                                cx,
                                text(lang, MediaTextKey::PreviewFailed),
                                IconKind::CircleAlert,
                                palette.accessible.error,
                            )
                            .into_any_element(),
                        },
                        None => Self::notice_row(
                            palette,
                            cx,
                            text(lang, MediaTextKey::PreviewFailed),
                            IconKind::CircleAlert,
                            palette.accessible.error,
                        )
                        .into_any_element(),
                    };
                    card = card.child(preview);
                } else {
                    card = card.child(Self::notice_row(
                        palette,
                        cx,
                        text(lang, MediaTextKey::PreviewUnavailable),
                        IconKind::Image,
                        palette.accessible.info,
                    ));
                }
                Some(card.into_any_element())
            }
        }
    }

    // ------------------------------------------------------------------ 列表

    fn list_section(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let phase = self.controller.list().clone();
        match phase {
            MediaLoad::Idle | MediaLoad::Loading => Self::loading_view(palette, lang),
            MediaLoad::Failed(error) => {
                Self::error_view(palette, lang, &error, "media-list-retry", cx)
            }
            MediaLoad::Ready => self.ready_list(palette, lang, cx),
        }
    }

    fn ready_list(&self, palette: Palette, lang: Lang, cx: &mut Context<Self>) -> AnyElement {
        let filter = self.controller.filter().map(str::to_owned);
        let refresh_button = Button::outline("media-refresh", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Refresh)
            .label(text(lang, MediaTextKey::Refresh))
            .accessibility_id("media.refresh")
            .on_click(cx.listener(Self::on_refresh_click));

        let mut filters: Vec<AnyElement> = Vec::new();
        filters.push(
            Pill::new(
                "media.filter.all",
                palette,
                text(lang, MediaTextKey::FilterAll),
            )
            .icon(IconKind::Filter)
            .active(filter.is_none())
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.on_filter_click(None, event, window, cx)
            }))
            .into_any_element(),
        );
        for media_type in MEDIA_ALLOWED_TYPES {
            filters.push(
                Pill::new(format!("media.filter.{media_type}"), palette, media_type)
                    .icon(if media_type.starts_with("image/") {
                        IconKind::Image
                    } else {
                        IconKind::FileText
                    })
                    .active(filter.as_deref() == Some(media_type))
                    .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.on_filter_click(Some(media_type), event, window, cx)
                    }))
                    .into_any_element(),
            );
        }

        let toolbar = div()
            .flex_row_dir(cx)
            .items_center()
            .flex_wrap()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .children(filters)
            .child(div().flex_1())
            .child(refresh_button.into_any_element());

        let count = apply_type(
            div()
                .w_full()
                .min_w_0()
                .whitespace_normal()
                .text_color(color(palette.label.secondary)),
            DSH_TYPE_SMALL,
        )
        .child(count_text(
            lang,
            self.controller.items().len(),
            self.controller.total(),
        ));

        let body: AnyElement = if self.controller.items().is_empty() {
            Self::state_panel(
                palette,
                IconKind::Image,
                palette.label.secondary,
                text(lang, MediaTextKey::EmptyTitle),
                text(lang, MediaTextKey::EmptyBody).to_owned(),
                None,
            )
        } else {
            let delete_phase = self.controller.delete().clone();
            let rows: Vec<AnyElement> = self
                .controller
                .items()
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, asset)| {
                    Self::media_row(&asset, index, palette, lang, &delete_phase, cx)
                })
                .collect();
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_8))
                .children(rows)
                .into_any_element()
        };

        let more: AnyElement = if self.controller.has_more() || self.controller.loading_more() {
            let button = Button::outline("media-load-more", palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::ChevronDown)
                .label(text(lang, MediaTextKey::LoadMore))
                .accessibility_id("media.load-more")
                .disabled(self.controller.loading_more())
                .on_click(cx.listener(Self::on_load_more_click));
            let mut row = div()
                .flex_row_dir(cx)
                .items_center()
                .flex_wrap()
                .gap(px(DSH_SPACE_8))
                .child(button.into_any_element());
            if self.controller.loading_more() {
                row = row.child(
                    apply_type(
                        div().text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(text(lang, MediaTextKey::LoadingMore)),
                );
            }
            if let Some(error) = self.controller.more_error() {
                row = row.child(
                    apply_type(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_SMALL,
                    )
                    .child(format!(
                        "{}: {}",
                        text(lang, MediaTextKey::LoadMoreError),
                        error_text(lang, error)
                    )),
                );
            }
            div()
                .v_flex()
                .w_full()
                .min_w_0()
                .gap(px(DSH_SPACE_6))
                .child(row)
                .into_any_element()
        } else if !self.controller.items().is_empty() {
            apply_type(
                div()
                    .w_full()
                    .min_w_0()
                    .text_color(color(palette.label.tertiary)),
                DSH_TYPE_SMALL,
            )
            .child(text(lang, MediaTextKey::AllLoaded))
            .into_any_element()
        } else {
            div().into_any_element()
        };

        let mut section = Self::card(palette)
            .p(px(DSH_SPACE_16))
            .gap(px(DSH_SPACE_10))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Icon::new(IconKind::Image)
                            .size(16.0)
                            .color(color(palette.label.secondary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_BASE_16_STRONG,
                        )
                        .child(text(lang, MediaTextKey::ListTitle)),
                    ),
            )
            .child(toolbar)
            .child(count);
        if let Some(detail) = self.detail_section(palette, lang, cx) {
            section = section.child(detail);
        }
        section.child(body).child(more).into_any_element()
    }

    fn media_row(
        asset: &MediaAsset,
        index: usize,
        palette: Palette,
        lang: Lang,
        delete_phase: &MediaDeletePhase,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view_id = asset.id.clone();
        let delete_id = asset.id.clone();
        let deleting = matches!(delete_phase, MediaDeletePhase::Deleting(id) if *id == asset.id);
        let confirming =
            matches!(delete_phase, MediaDeletePhase::Confirming(id) if *id == asset.id);
        let failed = match delete_phase {
            MediaDeletePhase::Failed { id, error } if *id == asset.id => Some(error.clone()),
            _ => None,
        };

        let view_button = Button::outline(format!("media-view-{index}"), palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Eye)
            .label(text(lang, MediaTextKey::DetailTitle))
            .accessibility_id(format!("media.view.{index}"))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.on_view_click(view_id.clone(), event, window, cx)
            }));
        let delete_button = Button::ghost(format!("media-delete-{index}"), palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Trash)
            .label(text(lang, MediaTextKey::DeleteAction))
            .accessibility_id(format!("media.delete.{index}"))
            .disabled(deleting)
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.on_delete_click(delete_id.clone(), event, window, cx)
            }));

        let main = div()
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_12))
            .px(px(MEDIA_CARD_PADDING))
            .py(px(DSH_SPACE_10))
            .child(
                div()
                    .size(px(MEDIA_ROW_ICON_SIZE))
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(media_icon(&asset.media_type))
                            .size(18.0)
                            .color(color(palette.label.secondary)),
                    ),
            )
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
                                .truncate()
                                .text_color(color(palette.label.primary)),
                            DSH_TYPE_CONTROL_STRONG,
                        )
                        .child(asset.filename.clone()),
                    )
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .min_w_0()
                            .gap(px(DSH_SPACE_6))
                            .child(Badge::new(palette, asset.media_type.clone()))
                            .child(
                                apply_type(
                                    div().text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_MICRO,
                                )
                                .child(format_bytes(asset.size)),
                            ),
                    ),
            )
            .child(view_button.into_any_element())
            .child(delete_button.into_any_element());

        let mut row = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .rounded(px(DSH_RADIUS_LG))
            .border(px(DSH_HAIRLINE_WIDTH))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .overflow_hidden()
            .child(main);

        if deleting {
            row = row.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .px(px(MEDIA_CARD_PADDING))
                    .py(px(DSH_SPACE_8))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(IconKind::Spinner)
                            .size(14.0)
                            .color(color(palette.label.tertiary)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, MediaTextKey::Deleting)),
                    ),
            );
        } else if let Some(error) = failed {
            let confirm = Button::danger(format!("media-delete-retry-{index}"), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Refresh)
                .label(text(lang, MediaTextKey::Retry))
                .accessibility_id(format!("media.delete-retry.{index}"))
                .on_click(cx.listener(Self::on_confirm_delete_click));
            let cancel = Button::ghost(format!("media-delete-cancel-{index}"), palette)
                .size(ButtonSize::Sm)
                .label(text(lang, MediaTextKey::Cancel))
                .accessibility_id(format!("media.delete-cancel.{index}"))
                .on_click(cx.listener(Self::on_cancel_delete_click));
            row = row.child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .px(px(MEDIA_CARD_PADDING))
                    .py(px(DSH_SPACE_10))
                    .bg(color(palette.bg.layer_2))
                    .child(Self::notice_row(
                        palette,
                        cx,
                        format!(
                            "{}: {}",
                            text(lang, MediaTextKey::DeleteFailed),
                            error_text(lang, &error)
                        ),
                        IconKind::CircleAlert,
                        palette.accessible.error,
                    ))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_8))
                            .child(confirm.into_any_element())
                            .child(cancel.into_any_element()),
                    ),
            );
        } else if confirming {
            let confirm = Button::danger(format!("media-delete-confirm-{index}"), palette)
                .size(ButtonSize::Sm)
                .icon(IconKind::Trash)
                .label(text(lang, MediaTextKey::ConfirmDelete))
                .accessibility_id(format!("media.delete-confirm.{index}"))
                .on_click(cx.listener(Self::on_confirm_delete_click));
            let cancel = Button::ghost(format!("media-delete-cancel-{index}"), palette)
                .size(ButtonSize::Sm)
                .label(text(lang, MediaTextKey::Cancel))
                .accessibility_id(format!("media.delete-cancel.{index}"))
                .on_click(cx.listener(Self::on_cancel_delete_click));
            row = row.child(
                div()
                    .v_flex()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .px(px(MEDIA_CARD_PADDING))
                    .py(px(DSH_SPACE_10))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.error)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(text(lang, MediaTextKey::DeleteConfirm)),
                    )
                    .child(
                        apply_type(
                            div()
                                .min_w_0()
                                .whitespace_normal()
                                .text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL,
                        )
                        .child(text(lang, MediaTextKey::DeleteConfirmBody)),
                    )
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(DSH_SPACE_8))
                            .child(confirm.into_any_element())
                            .child(cancel.into_any_element()),
                    ),
            );
        }
        row.into_any_element()
    }

    fn content(
        &mut self,
        window: &mut Window,
        palette: Palette,
        lang: Lang,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let _ = window;
        let upload = self.upload_card(palette, lang, cx);
        let list = self.list_section(palette, lang, cx);
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(upload)
            .child(list)
            .into_any_element()
    }
}

impl Render for MediaPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_inputs(window, cx);
        let palette = self.theme.palette;
        let lang = self.lang;
        let content = self.content(window, palette, lang, cx);
        div()
            .id("media-page")
            .accessibility_id("media-page")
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
                    .max_w(px(MEDIA_CONTENT_WIDTH))
                    .min_w_0()
                    .gap(px(DSH_SPACE_24))
                    .px(px(DSH_SPACE_24))
                    .pt(px(DSH_SPACE_24))
                    .pb(px(DSH_SPACE_32))
                    .child(self.header(palette, lang))
                    .child(content),
            )
    }
}

// ---------------------------------------------------------------------------
// 测试：本地 fake 数据源，无网络、无窗口
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll, Waker};

    use chiron_client::{
        ClientError, MediaAsset, MediaContent, MediaPage as MediaPageData, MediaQuery,
        TransportErrorKind, UploadMediaRequest,
    };

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    use super::{
        MediaController, MediaDeletePhase, MediaDetail, MediaDetailPhase, MediaError,
        MediaErrorKind, MediaEvent, MediaFormProblem, MediaFuture, MediaLoad, MediaPage,
        MediaSource, MediaTextKey, MediaUploadPhase, build_text_upload, count_text, error_text,
        format_bytes, format_timestamp, load_detail, text, upload_problem_text, uploaded_notice,
    };
    use crate::dsh_theme::dsh_theme_for;
    use crate::i18n::Lang;
    use crate::theme::ThemeName;

    const SHA: &str = "20957d098a89bd5aa571e3eb6fd33c71cada967603afe8e5870dbdf3a459c8aa";
    const SECRET_TEXT: &str = "server secret /tmp/private-media-root sk-do-not-show-012345";

    struct FakeState {
        list: Result<MediaPageData, ClientError>,
        asset: Result<MediaAsset, ClientError>,
        content: Result<MediaContent, ClientError>,
        upload: Result<MediaAsset, ClientError>,
        delete: Result<(), ClientError>,
        calls: Vec<&'static str>,
    }

    struct FakeSource {
        state: Mutex<FakeState>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self {
                state: Mutex::new(FakeState {
                    list: Ok(MediaPageData::default()),
                    asset: Ok(asset("media_1", "notes.txt", "text/plain", 5)),
                    content: Ok(content("media_1", "text/plain", b"hello")),
                    upload: Ok(asset("media_new", "notes.txt", "text/plain", 5)),
                    delete: Ok(()),
                    calls: Vec::new(),
                }),
            }
        }

        fn set_list(&self, result: Result<MediaPageData, ClientError>) {
            self.state.lock().expect("fake state").list = result;
        }

        fn set_asset(&self, result: Result<MediaAsset, ClientError>) {
            self.state.lock().expect("fake state").asset = result;
        }

        fn set_content(&self, result: Result<MediaContent, ClientError>) {
            self.state.lock().expect("fake state").content = result;
        }

        fn set_upload(&self, result: Result<MediaAsset, ClientError>) {
            self.state.lock().expect("fake state").upload = result;
        }

        fn set_delete(&self, result: Result<(), ClientError>) {
            self.state.lock().expect("fake state").delete = result;
        }

        fn calls(&self) -> Vec<&'static str> {
            self.state.lock().expect("fake state").calls.clone()
        }
    }

    impl MediaSource for FakeSource {
        fn list_media(
            &self,
            _query: MediaQuery,
        ) -> MediaFuture<'_, Result<MediaPageData, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("list");
                state.list.clone()
            })
        }

        fn get_media(&self, _id: String) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("get");
                state.asset.clone()
            })
        }

        fn get_media_content(
            &self,
            _id: String,
        ) -> MediaFuture<'_, Result<MediaContent, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("content");
                state.content.clone()
            })
        }

        fn upload_media(
            &self,
            _request: UploadMediaRequest,
        ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("upload");
                state.upload.clone()
            })
        }

        fn delete_media(&self, _id: String) -> MediaFuture<'_, Result<(), ClientError>> {
            Box::pin(async move {
                let mut state = self.state.lock().expect("fake state");
                state.calls.push("delete");
                state.delete.clone()
            })
        }
    }

    fn asset(id: &str, filename: &str, media_type: &str, size: u64) -> MediaAsset {
        MediaAsset {
            id: id.to_owned(),
            filename: filename.to_owned(),
            media_type: media_type.to_owned(),
            size,
            sha256: SHA.to_owned(),
            created_at: 1_700_000_000_000,
        }
    }

    fn content(id: &str, media_type: &str, bytes: &[u8]) -> MediaContent {
        MediaContent {
            id: id.to_owned(),
            media_type: media_type.to_owned(),
            size: bytes.len() as u64,
            sha256: SHA.to_owned(),
            data: bytes.to_vec(),
        }
    }

    fn page(items: Vec<MediaAsset>, total: u64, offset: u32) -> MediaPageData {
        MediaPageData {
            items,
            total,
            limit: 20,
            offset,
        }
    }

    fn http(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: Some(SECRET_TEXT.to_owned()),
        }
    }

    fn error(kind: MediaErrorKind, status: Option<u16>) -> MediaError {
        MediaError { kind, status }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn ready_controller(
        source: &Arc<FakeSource>,
        items: Vec<MediaAsset>,
        total: u64,
    ) -> MediaController {
        let mut controller = MediaController::new(source.clone());
        let ticket = controller
            .begin_refresh()
            .expect("idle controller can load");
        let page = page(items, total, 0);
        assert!(controller.apply_refresh(ticket, Ok(page)).is_none());
        controller
    }

    #[test]
    fn list_is_single_flight_and_paginates_through_real_query_offsets() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        assert_eq!(controller.list(), &MediaLoad::Idle);
        assert!(controller.items().is_empty());
        let ticket = controller.begin_refresh().expect("first load starts");
        assert_eq!(controller.list(), &MediaLoad::Loading);
        assert!(
            controller.begin_refresh().is_none(),
            "loading is single-flight"
        );
        assert!(controller.begin_load_more().is_none(), "not ready yet");
        assert_eq!(
            controller.query(20),
            MediaQuery::new().with_pagination(20, 20)
        );

        let first = page(vec![asset("media_1", "notes.txt", "text/plain", 5)], 3, 0);
        assert!(controller.apply_refresh(ticket, Ok(first)).is_none());
        assert_eq!(controller.list(), &MediaLoad::Ready);
        assert_eq!(controller.total(), 3);
        assert!(controller.has_more());
        assert!(!controller.loading_more());

        let (more_ticket, offset) = controller.begin_load_more().expect("more available");
        assert_eq!(offset, 1, "offset equals already loaded rows");
        assert!(controller.loading_more());
        assert!(
            controller.begin_load_more().is_none(),
            "single-flight load more"
        );
        // A new refresh invalidates the in-flight load-more result.
        let refresh_ticket = controller.begin_refresh().expect("refresh allowed");
        let stale = controller.apply_load_more(
            more_ticket,
            1,
            Ok(page(vec![asset("media_2", "b.txt", "text/plain", 5)], 3, 1)),
        );
        assert!(stale.is_none());
        assert!(
            controller.items().is_empty(),
            "refresh cleared the old page"
        );

        let second = page(
            vec![
                asset("media_1", "notes.txt", "text/plain", 5),
                asset("media_2", "b.txt", "text/plain", 5),
            ],
            3,
            0,
        );
        assert!(
            controller
                .apply_refresh(refresh_ticket, Ok(second))
                .is_none()
        );
        let (more_ticket, offset) = controller.begin_load_more().expect("more");
        assert_eq!(offset, 2);
        let tail = page(
            vec![
                asset("media_2", "b.txt", "text/plain", 5),
                asset("media_3", "c.txt", "text/plain", 5),
            ],
            3,
            2,
        );
        assert!(
            controller
                .apply_load_more(more_ticket, offset, Ok(tail))
                .is_none()
        );
        assert_eq!(
            controller.items().len(),
            3,
            "duplicate ids are not appended"
        );
        assert!(!controller.has_more());
        assert!(!controller.loading_more());
        assert!(controller.more_error().is_none());
        assert!(controller.begin_load_more().is_none(), "no more pages");
    }

    #[test]
    fn list_failure_supports_retry_and_401_events() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());

        let ticket = controller.begin_refresh().expect("load starts");
        assert_eq!(
            controller.apply_refresh(ticket, Err(error(MediaErrorKind::Server, Some(500)))),
            None
        );
        assert_eq!(
            controller.list(),
            &MediaLoad::Failed(error(MediaErrorKind::Server, Some(500)))
        );
        // Failed can be retried; a stale result from the first epoch is ignored.
        let retry = controller.begin_refresh().expect("failed load can retry");
        let stale = controller.apply_refresh(ticket, Ok(page(Vec::new(), 0, 0)));
        assert!(stale.is_none());
        assert_eq!(controller.list(), &MediaLoad::Loading);
        let ok = page(vec![asset("media_1", "a.txt", "text/plain", 5)], 1, 0);
        assert!(controller.apply_refresh(retry, Ok(ok)).is_none());
        assert_eq!(controller.list(), &MediaLoad::Ready);

        let ticket = controller.begin_refresh().expect("reload");
        let event = controller.apply_refresh(
            ticket,
            Err(error(MediaErrorKind::Unauthenticated, Some(401))),
        );
        assert_eq!(event, Some(MediaEvent::Unauthenticated));
        assert_eq!(
            controller.list(),
            &MediaLoad::Failed(error(MediaErrorKind::Unauthenticated, Some(401)))
        );
        assert!(controller.items().is_empty());
        assert_eq!(controller.total(), 0);
        // A 401 refresh also closes stale detail state.
        assert_eq!(controller.detail(), &MediaDetailPhase::Closed);
    }

    #[test]
    fn load_more_failure_keeps_rows_and_records_retryable_error() {
        let source = Arc::new(FakeSource::new());
        let mut controller =
            ready_controller(&source, vec![asset("media_1", "a.txt", "text/plain", 5)], 2);
        let (ticket, offset) = controller.begin_load_more().expect("more");
        let event =
            controller.apply_load_more(ticket, offset, Err(error(MediaErrorKind::Network, None)));
        assert!(event.is_none());
        assert_eq!(controller.list(), &MediaLoad::Ready);
        assert_eq!(controller.items().len(), 1, "existing rows are kept");
        assert!(controller.more_error().is_some());
        assert!(!controller.loading_more());
        let (retry, offset) = controller.begin_load_more().expect("can retry");
        assert!(
            controller.more_error().is_none(),
            "retry clears the old error"
        );
        assert_eq!(offset, 1);
        let ok = page(vec![asset("media_2", "b.txt", "text/plain", 5)], 2, 1);
        assert!(controller.apply_load_more(retry, offset, Ok(ok)).is_none());
        assert_eq!(controller.items().len(), 2);
        assert!(!controller.has_more());

        // A 401 on load-more still raises the host event while keeping the list Ready.
        let more_controller = {
            let mut c =
                ready_controller(&source, vec![asset("media_1", "a.txt", "text/plain", 5)], 2);
            let (t, o) = c.begin_load_more().expect("more");
            let event =
                c.apply_load_more(t, o, Err(error(MediaErrorKind::Unauthenticated, Some(401))));
            assert_eq!(event, Some(MediaEvent::Unauthenticated));
            assert_eq!(c.list(), &MediaLoad::Ready);
            c
        };
        assert!(more_controller.more_error().is_some());
    }

    #[test]
    fn filters_are_validated_and_reflected_in_queries() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source);
        assert!(!controller.set_filter(None));
        assert!(controller.set_filter(Some("text/plain")));
        assert_eq!(controller.filter(), Some("text/plain"));
        assert_eq!(
            controller.query(5),
            MediaQuery {
                limit: 20,
                offset: 5,
                media_type: Some("text/plain".to_owned())
            }
        );
        assert!(
            !controller.set_filter(Some("image/svg+xml")),
            "svg is not a real type"
        );
        assert_eq!(
            controller.filter(),
            Some("text/plain"),
            "invalid filter keeps state"
        );
        assert!(controller.set_filter(Some("  ")), "blank filter means all");
        assert_eq!(controller.filter(), None);
        assert!(controller.set_filter(Some("image/png")));
        assert_eq!(controller.filter(), Some("image/png"));
        assert!(controller.set_filter(None));
    }

    #[test]
    fn detail_is_validated_and_binary_skips_content() {
        let source = Arc::new(FakeSource::new());
        let mut controller = ready_controller(
            &source,
            vec![asset("media_1", "notes.txt", "text/plain", 5)],
            1,
        );
        let ticket = controller.begin_detail("media_1").expect("detail starts");
        assert_eq!(
            controller.detail(),
            &MediaDetailPhase::Loading("media_1".to_owned())
        );
        assert!(
            controller.begin_detail("media_1").is_none(),
            "single-flight detail"
        );
        let detail = MediaDetail {
            asset: asset("media_1", "notes.txt", "text/plain", 5),
            content: Some(content("media_1", "text/plain", b"hello")),
        };
        assert!(
            controller
                .apply_detail(ticket, "media_1", Ok(detail.clone()))
                .is_none()
        );
        assert_eq!(
            controller.detail(),
            &MediaDetailPhase::Ready(detail.clone())
        );
        assert_eq!(
            controller.items()[0],
            detail.asset,
            "fresh metadata replaces the list row"
        );

        // Mismatched asset id / content metadata is a contract failure, not a preview.
        let ticket = controller.begin_detail("media_2").expect("second detail");
        let mismatched = MediaDetail {
            asset: asset("media_other", "x.txt", "text/plain", 5),
            content: Some(content("media_other", "text/plain", b"hello")),
        };
        assert!(
            controller
                .apply_detail(ticket, "media_2", Ok(mismatched))
                .is_none()
        );
        assert!(matches!(
            controller.detail(),
            MediaDetailPhase::Failed { id, error }
                if id == "media_2" && error.kind == MediaErrorKind::InvalidResponse
        ));
        // A text/plain detail without content cannot be previewed and is rejected.
        let ticket = controller.begin_detail("media_1").expect("third detail");
        let missing_content = MediaDetail {
            asset: asset("media_1", "notes.txt", "text/plain", 5),
            content: None,
        };
        assert!(
            controller
                .apply_detail(ticket, "media_1", Ok(missing_content))
                .is_none()
        );
        assert!(matches!(
            controller.detail(),
            MediaDetailPhase::Failed { error, .. } if error.kind == MediaErrorKind::InvalidResponse
        ));

        controller.close_detail();
        assert_eq!(controller.detail(), &MediaDetailPhase::Closed);
        // A stale detail result after close is ignored.
        assert!(
            controller
                .apply_detail(ticket, "media_1", Ok(detail.clone()))
                .is_none()
        );
        assert_eq!(controller.detail(), &MediaDetailPhase::Closed);

        // A detail 401 raises the host event and records the real error.
        let ticket = controller.begin_detail("media_1").expect("detail starts");
        let event = controller.apply_detail(
            ticket,
            "media_1",
            Err(error(MediaErrorKind::Unauthenticated, Some(401))),
        );
        assert_eq!(event, Some(MediaEvent::Unauthenticated));
        assert!(matches!(
            controller.detail(),
            MediaDetailPhase::Failed { error, .. } if error.kind == MediaErrorKind::Unauthenticated
        ));
    }

    #[test]
    fn load_detail_fetches_content_only_for_text_assets() {
        let source = Arc::new(FakeSource::new());
        source.set_asset(Ok(asset("media_1", "notes.txt", "text/plain", 5)));
        source.set_content(Ok(content("media_1", "text/plain", b"hello")));
        let detail =
            block_on(load_detail(source.as_ref(), "media_1".to_owned())).expect("text detail");
        assert_eq!(detail.content.as_ref().expect("content").data, b"hello");
        assert_eq!(source.calls(), vec!["get", "content"]);

        let source = Arc::new(FakeSource::new());
        source.set_asset(Ok(asset("media_2", "pixel.png", "image/png", 67)));
        let detail =
            block_on(load_detail(source.as_ref(), "media_2".to_owned())).expect("binary detail");
        assert!(
            detail.content.is_none(),
            "binary content is not downloaded for previews"
        );
        assert_eq!(
            source.calls(),
            vec!["get"],
            "no content call for image types"
        );

        let source = Arc::new(FakeSource::new());
        source.set_asset(Err(http(404, "not_found")));
        let error = block_on(load_detail(source.as_ref(), "missing".to_owned()))
            .expect_err("metadata 404 is an error");
        assert_eq!(error.kind, MediaErrorKind::NotFound);
        assert_eq!(source.calls(), vec!["get"]);

        let source = Arc::new(FakeSource::new());
        source.set_asset(Ok(asset("media_1", "notes.txt", "text/plain", 5)));
        source.set_content(Err(http(401, "unauthorized")));
        let error = block_on(load_detail(source.as_ref(), "media_1".to_owned()))
            .expect_err("content 401 is an error");
        assert_eq!(error.kind, MediaErrorKind::Unauthenticated);
        assert_eq!(source.calls(), vec!["get", "content"]);
    }

    #[test]
    fn delete_needs_confirmation_removes_rows_and_allows_retry() {
        let source = Arc::new(FakeSource::new());
        let mut controller = ready_controller(
            &source,
            vec![
                asset("media_1", "a.txt", "text/plain", 5),
                asset("media_2", "b.txt", "text/plain", 5),
            ],
            2,
        );
        // Open detail for media_1 so we can assert it closes after deletion.
        let detail_ticket = controller.begin_detail("media_1").expect("detail");
        let detail = MediaDetail {
            asset: asset("media_1", "a.txt", "text/plain", 5),
            content: Some(content("media_1", "text/plain", b"hello")),
        };
        assert!(
            controller
                .apply_detail(detail_ticket, "media_1", Ok(detail))
                .is_none()
        );

        assert!(
            !controller.request_delete("unknown"),
            "unknown id cannot be confirmed"
        );
        assert!(controller.request_delete("media_1"));
        assert_eq!(
            controller.delete(),
            &MediaDeletePhase::Confirming("media_1".to_owned())
        );
        assert!(controller.cancel_delete());
        assert_eq!(controller.delete(), &MediaDeletePhase::Idle);
        assert!(!controller.cancel_delete());

        assert!(controller.request_delete("media_1"));
        let (ticket, id) = controller.begin_delete().expect("delete starts");
        assert_eq!(id, "media_1");
        assert_eq!(
            controller.delete(),
            &MediaDeletePhase::Deleting("media_1".to_owned())
        );
        assert!(
            !controller.request_delete("media_2"),
            "cannot change while deleting"
        );
        let event = controller.apply_delete(
            ticket,
            "media_1",
            Err(error(MediaErrorKind::Server, Some(500))),
        );
        assert!(event.is_none());
        assert!(matches!(
            controller.delete(),
            MediaDeletePhase::Failed { id, error }
                if id == "media_1" && error.kind == MediaErrorKind::Server
        ));
        assert_eq!(controller.items().len(), 2, "failed delete keeps the row");
        assert!(matches!(controller.detail(), MediaDetailPhase::Ready(_)));

        // Failed deletes can be retried; success removes the row and closes the detail.
        let (ticket, id) = controller.begin_delete().expect("retry starts");
        assert_eq!(id, "media_1");
        assert!(controller.apply_delete(ticket, "media_1", Ok(())).is_none());
        assert_eq!(controller.delete(), &MediaDeletePhase::Idle);
        assert_eq!(controller.items().len(), 1);
        assert_eq!(controller.total(), 1);
        assert_eq!(controller.detail(), &MediaDetailPhase::Closed);
        assert!(controller.begin_delete().is_none());

        // A 401 delete raises the host event and keeps the row for later retry.
        assert!(controller.request_delete("media_2"));
        let (ticket, _id) = controller.begin_delete().expect("delete 2");
        let event = controller.apply_delete(
            ticket,
            "media_2",
            Err(error(MediaErrorKind::Unauthenticated, Some(401))),
        );
        assert_eq!(event, Some(MediaEvent::Unauthenticated));
        assert!(matches!(
            controller.delete(),
            MediaDeletePhase::Failed { .. }
        ));
        assert_eq!(controller.items().len(), 1);
    }

    #[test]
    fn upload_state_tracks_real_success_and_form_problems() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source.clone());
        let request = build_text_upload("notes.txt", "hello 媒体").expect("valid text upload");
        assert_eq!(request.media_type, "text/plain");
        assert_eq!(request.filename, "notes.txt");
        let uploaded = asset("media_new", "notes.txt", "text/plain", 12);
        controller.set_upload_problem(Some(MediaFormProblem::TextEmpty));
        let epoch = controller.begin_upload().expect("upload starts");
        assert!(
            controller.upload_problem().is_none(),
            "begin clears local form problems"
        );
        assert_eq!(controller.upload(), &MediaUploadPhase::Uploading);
        assert!(controller.begin_upload().is_none(), "single-flight upload");
        assert!(
            controller
                .apply_upload(epoch, Ok(uploaded.clone()))
                .is_none()
        );
        assert_eq!(controller.upload(), &MediaUploadPhase::Idle);
        assert_eq!(controller.last_uploaded(), Some(&uploaded));

        // A second upload clears the previous success notice; a failure is real, not success.
        let epoch = controller.begin_upload().expect("second upload starts");
        assert!(controller.last_uploaded().is_none());
        assert!(matches!(controller.upload(), MediaUploadPhase::Uploading));
        assert!(
            controller
                .apply_upload(epoch, Err(error(MediaErrorKind::BadRequest, Some(400))))
                .is_none()
        );
        assert_eq!(
            controller.upload(),
            &MediaUploadPhase::Failed(error(MediaErrorKind::BadRequest, Some(400)))
        );
        assert!(controller.last_uploaded().is_none());
        assert!(
            controller.apply_upload(epoch, Ok(uploaded)).is_none(),
            "a stale success cannot overwrite the recorded failure"
        );
        assert!(matches!(controller.upload(), MediaUploadPhase::Failed(_)));

        // Stale epochs are ignored and a 401 raises the event.
        let epoch = controller.begin_upload().expect("third upload starts");
        let event = controller.apply_upload(
            epoch,
            Err(error(MediaErrorKind::Unauthenticated, Some(401))),
        );
        assert_eq!(event, Some(MediaEvent::Unauthenticated));
        let stale = controller.apply_upload(epoch + 1, Ok(asset("x", "x.txt", "text/plain", 1)));
        assert!(stale.is_none());
    }

    #[test]
    fn text_form_validation_and_upload_request_encoding() {
        assert!(build_text_upload("", "hello").unwrap_err() == MediaFormProblem::FilenameMissing);
        assert!(
            build_text_upload("   ", "hello").unwrap_err() == MediaFormProblem::FilenameMissing
        );
        assert!(
            build_text_upload("a/b.txt", "hello").unwrap_err() == MediaFormProblem::FilenameInvalid
        );
        assert!(
            build_text_upload("a\\b.txt", "hello").unwrap_err()
                == MediaFormProblem::FilenameInvalid
        );
        assert!(
            build_text_upload("a\0b.txt", "hello").unwrap_err()
                == MediaFormProblem::FilenameInvalid
        );
        assert!(
            build_text_upload(&"a".repeat(256), "hello").unwrap_err()
                == MediaFormProblem::FilenameInvalid
        );
        assert!(build_text_upload("notes.txt", "").unwrap_err() == MediaFormProblem::TextEmpty);
        assert!(
            build_text_upload("notes.txt", &"a".repeat(super::MEDIA_MAX_BYTES + 1)).unwrap_err()
                == MediaFormProblem::TooLarge
        );
        let request = build_text_upload("  notes.txt  ", "hello").expect("trimmed filename");
        assert_eq!(request.filename, "notes.txt");
        assert_eq!(request.media_type, "text/plain");
        assert_eq!(request.data_base64, "aGVsbG8=");
        let request =
            build_text_upload("empty-looking.txt", "   ").expect("whitespace text is text");
        assert_eq!(request.data_base64, "ICAg");
        for lang in Lang::ALL {
            for problem in [
                MediaFormProblem::FilenameMissing,
                MediaFormProblem::FilenameInvalid,
                MediaFormProblem::TextEmpty,
                MediaFormProblem::TooLarge,
            ] {
                assert!(!upload_problem_text(*lang, problem).trim().is_empty());
            }
        }
    }

    #[test]
    fn error_kinds_map_http_statuses_and_redact_server_text() {
        let cases = [
            (
                http(400, "bad_request"),
                MediaErrorKind::BadRequest,
                Some(400),
            ),
            (
                http(401, "unauthorized"),
                MediaErrorKind::Unauthenticated,
                Some(401),
            ),
            (http(403, "forbidden"), MediaErrorKind::Forbidden, Some(403)),
            (http(404, "not_found"), MediaErrorKind::NotFound, Some(404)),
            (
                http(413, "payload_too_large"),
                MediaErrorKind::PayloadTooLarge,
                Some(413),
            ),
            (
                http(429, "too_many_requests"),
                MediaErrorKind::RateLimited,
                Some(429),
            ),
            (
                http(500, "internal_error"),
                MediaErrorKind::Server,
                Some(500),
            ),
            (
                http(503, "service_unavailable"),
                MediaErrorKind::Server,
                Some(503),
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Timeout,
                    message: SECRET_TEXT.to_owned(),
                },
                MediaErrorKind::Timeout,
                None,
            ),
            (
                ClientError::Transport {
                    kind: TransportErrorKind::Connect,
                    message: SECRET_TEXT.to_owned(),
                },
                MediaErrorKind::Network,
                None,
            ),
            (
                ClientError::Config(SECRET_TEXT.to_owned()),
                MediaErrorKind::Configuration,
                None,
            ),
            (
                ClientError::Unsupported(SECRET_TEXT.to_owned()),
                MediaErrorKind::Unsupported,
                None,
            ),
            (
                ClientError::InvalidResponse(SECRET_TEXT.to_owned()),
                MediaErrorKind::InvalidResponse,
                None,
            ),
            (
                ClientError::ResponseTooLarge { limit: 1 },
                MediaErrorKind::ResponseTooLarge,
                None,
            ),
            (
                ClientError::Unauthenticated(SECRET_TEXT.to_owned()),
                MediaErrorKind::Unauthenticated,
                None,
            ),
        ];
        for (client_error, expected_kind, expected_status) in cases {
            let mapped = MediaError::from_client(&client_error);
            assert_eq!(mapped.kind, expected_kind, "{client_error:?}");
            assert_eq!(mapped.status, expected_status, "{client_error:?}");
        }
        for lang in Lang::ALL {
            for error in [
                error(MediaErrorKind::Server, Some(500)),
                error(MediaErrorKind::Forbidden, Some(403)),
                error(MediaErrorKind::BadRequest, Some(400)),
            ] {
                let rendered = error_text(*lang, &error);
                assert!(!rendered.contains("sk-do-not-show"), "{rendered}");
                assert!(!rendered.contains("/tmp/private-media-root"), "{rendered}");
                assert!(rendered.contains("(HTTP"), "{rendered}");
            }
            assert_eq!(
                error_text(*lang, &error(MediaErrorKind::Unauthenticated, Some(401))),
                format!("{} (HTTP 401)", text(*lang, MediaTextKey::AuthBody))
            );
        }
    }

    #[test]
    fn page_constructors_setters_and_getters_work_without_rendering() {
        let source = Arc::new(FakeSource::new());
        let dynamic: Arc<dyn MediaSource> = source.clone();
        let mut page =
            MediaPage::with_source(dynamic, dsh_theme_for(ThemeName::ChironLight), Lang::EnUs);
        assert_eq!(page.controller().list(), &MediaLoad::Idle);
        assert_eq!(page.lang(), Lang::EnUs);
        assert_eq!(page.theme(), dsh_theme_for(ThemeName::ChironLight));
        assert_eq!(page.theme_name(), ThemeName::ChironLight);

        assert!(!page.set_lang(Lang::EnUs));
        assert!(page.set_lang(Lang::Ar));
        assert!(page.lang().is_rtl());
        assert!(!page.set_theme(dsh_theme_for(ThemeName::ChironLight)));
        assert!(page.set_theme(dsh_theme_for(ThemeName::ChironDark)));
        assert_eq!(page.theme(), dsh_theme_for(ThemeName::ChironDark));
        assert!(page.set_theme_name(ThemeName::ChironLight));
        assert_eq!(page.theme_name(), ThemeName::ChironLight);
        assert!(!page.set_theme_name(ThemeName::ChironLight));
        assert!(source.calls().is_empty(), "constructing does not fetch");
    }

    #[test]
    fn all_media_text_has_three_non_empty_languages() {
        for key in MediaTextKey::ALL {
            for lang in Lang::ALL {
                let value = text(*lang, *key);
                assert!(
                    !value.trim().is_empty() && value != "—",
                    "{key:?} is missing text for {lang:?}"
                );
            }
        }
    }

    #[test]
    fn pagination_detail_and_upload_copy_formats_correctly() {
        for lang in Lang::ALL {
            let count = count_text(*lang, 2, 5);
            assert!(
                count.contains('2') && count.contains('5'),
                "{lang:?}: {count}"
            );
            assert!(!count.contains("{loaded}") && !count.contains("{total}"));
            let notice = uploaded_notice(*lang, &asset("media_new", "notes.txt", "text/plain", 5));
            assert!(notice.contains("notes.txt") && notice.contains("media_new"));
        }
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(512 * 1024), "512.0 KiB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MiB");
        assert_eq!(format_timestamp(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_timestamp(1_700_000_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(format_timestamp(1_000), "1970-01-01 00:00 UTC");
    }

    #[test]
    fn fake_source_async_methods_return_configured_results() {
        let source = Arc::new(FakeSource::new());
        let expected_page = page(vec![asset("media_1", "a.txt", "text/plain", 5)], 1, 0);
        source.set_list(Ok(expected_page.clone()));
        assert_eq!(
            block_on(source.list_media(MediaQuery::new())).expect("fake list"),
            expected_page
        );
        let uploaded = asset("media_new", "a.txt", "text/plain", 1);
        source.set_upload(Ok(uploaded.clone()));
        assert_eq!(
            block_on(source.upload_media(UploadMediaRequest::from_bytes(
                "a.txt",
                "text/plain",
                b"x",
            )))
            .expect("fake upload"),
            uploaded
        );
        source.set_delete(Ok(()));
        assert!(block_on(source.delete_media("media_1".to_owned())).is_ok());
        source.set_list(Err(http(500, "internal_error")));
        assert!(matches!(
            block_on(source.list_media(MediaQuery::new())),
            Err(ClientError::HttpStatus { status: 500, .. })
        ));
        assert_eq!(
            source.calls(),
            vec!["list", "upload", "delete", "list"],
            "the fake source records real method calls"
        );
    }

    #[test]
    fn unexpected_apply_results_are_ignored() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source);
        // Nothing in flight: every apply is a no-op and never raises an event.
        assert!(
            controller
                .apply_refresh(1, Err(error(MediaErrorKind::Server, None)))
                .is_none()
        );
        assert!(
            controller
                .apply_load_more(1, 0, Err(error(MediaErrorKind::Server, None)))
                .is_none()
        );
        assert!(
            controller
                .apply_detail(1, "x", Err(error(MediaErrorKind::Server, None)))
                .is_none()
        );
        assert!(
            controller
                .apply_delete(1, "x", Err(error(MediaErrorKind::Server, None)))
                .is_none()
        );
        assert!(
            controller
                .apply_upload(1, Err(error(MediaErrorKind::Server, None)))
                .is_none()
        );
        assert_eq!(controller.list(), &MediaLoad::Idle);
        assert_eq!(controller.detail(), &MediaDetailPhase::Closed);
        assert_eq!(controller.delete(), &MediaDeletePhase::Idle);
        assert_eq!(controller.upload(), &MediaUploadPhase::Idle);
    }
}
