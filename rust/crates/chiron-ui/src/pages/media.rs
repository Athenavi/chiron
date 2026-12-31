//! DSH 风格 Media 页面：按用户 / 租户隔离的真实媒体库（独立 GPUI 实体 + 无窗口控制器）。
//!
//! # 真实链路
//!
//! 页面通过 [`MediaSource`] 读取真实数据；[`ClientMediaSource`] 是生产适配器，直接调用
//! `ChironClient` 的 `list_media` / `get_media` / `get_media_content` / `upload_media` /
//! `delete_media`（对应网关 `/v1/media*`）。本页只在用户通过平台文件选择器明确选择文件时
//! 读取该文件的字节，不接受任意路径参数，也不把本机路径发送给服务器。
//!
//! 已实现并接线：
//! - 真实列表 + 类型筛选（全部 / text/plain / image/png / image/jpeg / image/webp /
//!   image/gif）+ offset 分页（"加载更多"，显示已加载 / 总数）；另可按文件夹（全部 /
//!   未归档 / 具体文件夹）、标签与文件名关键字过滤（见 `media_library.rs`）；
//! - 真实详情：按 id 读取元数据，再读取真实内容；`text/plain` 用 `CodeBlock` 渲染文本预览，
//!   PNG / JPEG / WebP / GIF 用 gpui 图片元素渲染真实预览（直接解码服务端返回的真实字节）；
//! - 真实删除确认（二次确认后先删文件、再删行，成功后重新加载列表）；
//! - 真实 `text/plain` 文本资产上传：文件名输入 + 文本输入 + "上传文本资产" 按钮，调用真实
//!   `POST /v1/media`；成功 / 失败 / 本地校验错误都来自真实结果，没有假成功；
//! - 真实本地文件选择与二进制上传：桌面用 gpui 原生文件对话框（`prompt_for_paths`），Web 用
//!   浏览器 `<input type="file">`；选择后用真实 magic bytes / UTF-8 嗅探展示文件名、类型与
//!   大小，用户确认后才通过真实 `POST /v1/media` 上传（`media-upload-file` / `media-upload-selected`
//!   无障碍 id），支持 PNG / JPEG / WebP / GIF / UTF-8 文本，单文件 ≤ 512 KiB；
//! - 加载 / 空 / 错误 / 重试 / 401 事件；`MediaEvent::Unauthenticated` 通知宿主切到登录流程；
//! - 媒体库管理（`media_library.rs`，同一页面实体）：文件夹导航 / 创建 / 重命名 / 移动 /
//!   删除（空文件夹直接确认；级联删除需两次确认并显示服务端返回的真实删除数）、标签 CRUD
//!   与资产标签增删、资产移动 / 复制（rename / fail / overwrite，overwrite 与级联删除均需
//!   确认）、属性面板（真实 filename / mime / size / sha256 / 文件夹路径 / tags / 时间）、
//!   下载真实字节（`content?download=1`；Web 用真实数据 URL 触发浏览器下载；桌面端当前没有
//!   保存对话框，只提供复制文本 / Base64 与导出说明，不伪造保存成功）、只读分享（TTL 选择，
//!   token / URL 仅创建后显示一次并可复制，列表与撤销）、缩略图按钮（服务端 501 时明确显示
//!   "不支持"，不显示假图）；上传可选当前文件夹；所有新错误 / 空 / 加载状态均为三语；
//! - 文案为页内 `zh-CN` / `en-US` / `ar` 小表，不改共享 `i18n.rs`；颜色、字体、圆角、间距
//!   来自 `DshPalette` / `dsh_tokens`，按钮 / 徽标 / 输入框 / 代码块复用共享 DSH 组件，RTL
//!   通过 `flex_row_dir(cx)` 与方向感知布局处理。
//!
//! # 未实现（界面明确标注，不提供假按钮）
//!
//! - 列表缩略图（当前网关返回 501，按钮会如实显示"不支持"；图片预览在详情中）、拖拽上传、
//!   分块上传、签名 URL、桌面端保存对话框接线（只提供复制 / 导出说明，不声称已写入磁盘）；
//! - 桌面文件对话框由 gpui 平台实现（Windows 原生 IFileOpenDialog）；Web 由浏览器文件 input
//!   实现。二者均不在单元测试中真实打开；未做真实窗口 / 浏览器像素验收；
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

// 组件文件与 `media.rs` 同级（`pages/media_library.rs`）；用 `#[path]` 避免新增 `pages/media/` 目录。
#[path = "media_library.rs"]
mod media_library;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, MEDIA_ALLOWED_TYPES, MEDIA_DEFAULT_PAGE_LIMIT, MEDIA_MAX_BYTES,
    MEDIA_MAX_FILENAME_CHARS, MEDIA_SEARCH_MAX_CHARS, MEDIA_SHARE_DEFAULT_TTL_SECONDS, MediaAsset,
    MediaContent, MediaCopyConflict, MediaFolder, MediaFolderUpdate, MediaPage as MediaPageData,
    MediaProperties, MediaQuery, MediaShare, MediaShareCreated, MediaTag, MediaTagMode,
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

use self::media_library::{
    DownloadPhase, FolderEdit, LibraryActionPhase, LibraryConfirm, LibraryFormProblem, LibraryLoad,
    PendingAction, PropertiesPhase, TagEdit, ThumbnailPhase, library_manage_label,
};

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
/// 详情中真实图片预览区域高度（宽高比保持、不裁剪）。
const MEDIA_IMAGE_PREVIEW_HEIGHT: f32 = 260.0;
/// 浏览器文件选择器 accept 提示（只允许本切片支持的格式；最终仍由内容嗅探与服务端校验）。
const MEDIA_PICKER_ACCEPT: &str = "image/png,image/jpeg,image/webp,image/gif,text/plain";

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// Media 页面需要的异步 future 类型（native 要求 `Send`，wasm 不要求）。
#[cfg(not(target_arch = "wasm32"))]
pub type MediaFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// Media 页面需要的异步 future 类型（wasm 版本）。
#[cfg(target_arch = "wasm32")]
pub type MediaFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

// ---------------------------------------------------------------------------
// 本地文件选择（桌面系统对话框 / Web 浏览器文件 input）
// ---------------------------------------------------------------------------

/// 平台文件选择的结果：展示文件名 + 真实字节。
///
/// 本机绝对路径只留在平台读取层，不会进入上传 JSON、日志或页面状态；上传只发送字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedFile {
    /// 展示文件名（来自文件对话框 / 浏览器 File.name，之后会被校验）。
    pub filename: String,
    /// 真实文件字节。
    pub bytes: Vec<u8>,
}

/// 读取所选文件时的平台错误（不携带本机路径）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickedFileError {
    /// 文件为空。
    Empty,
    /// 文件超过 512 KiB 上限。
    TooLarge,
    /// 文件读取失败或不是普通文件。
    ReadFailed,
    /// 文件选择器不可用或被平台拒绝。
    PickerFailed,
}

/// 文件选择 future：native 需要 `Send`，wasm 不需要。
#[cfg(not(target_arch = "wasm32"))]
type PickFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// 文件选择 future（wasm）。
#[cfg(target_arch = "wasm32")]
type PickFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

#[cfg(not(target_arch = "wasm32"))]
fn pick_local_file(
    cx: &mut App,
    prompt: SharedString,
    accept: &'static str,
) -> PickFuture<'static, Result<Option<PickedFile>, PickedFileError>> {
    let _ = accept;
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(prompt),
    });
    Box::pin(async move {
        match receiver.await {
            Ok(Ok(Some(mut paths))) => match paths.drain(..).next() {
                Some(path) => read_selected_path(&path).map(Some),
                None => Err(PickedFileError::PickerFailed),
            },
            Ok(Ok(None)) => Ok(None),
            Ok(Err(_)) | Err(_) => Err(PickedFileError::PickerFailed),
        }
    })
}

/// 读取桌面文件对话框选中的本机文件（只接受普通文件与 512 KiB 以内；只读字节，不保存路径）。
#[cfg(not(target_arch = "wasm32"))]
fn read_selected_path(path: &std::path::Path) -> Result<PickedFile, PickedFileError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| PickedFileError::ReadFailed)?;
    if !metadata.is_file() {
        return Err(PickedFileError::ReadFailed);
    }
    if metadata.len() > MEDIA_MAX_BYTES as u64 {
        return Err(PickedFileError::TooLarge);
    }
    let bytes = std::fs::read(path).map_err(|_| PickedFileError::ReadFailed)?;
    if bytes.is_empty() {
        return Err(PickedFileError::Empty);
    }
    if bytes.len() > MEDIA_MAX_BYTES {
        return Err(PickedFileError::TooLarge);
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(PickedFileError::ReadFailed)?
        .to_owned();
    Ok(PickedFile { filename, bytes })
}

/// Web 端使用真实的浏览器 `<input type="file">`；gpui 的 `prompt_for_paths` 在 Web 明确
/// 返回不支持。`input.click()` 必须在本函数的同步调用中触发以保留用户手势授权。
#[cfg(target_arch = "wasm32")]
fn pick_local_file(
    _cx: &mut App,
    prompt: SharedString,
    accept: &'static str,
) -> PickFuture<'static, Result<Option<PickedFile>, PickedFileError>> {
    use std::cell::RefCell;
    use std::rc::Rc;

    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{Event, File, HtmlInputElement};

    let _ = prompt;
    let immediate = |value: Result<Option<PickedFile>, PickedFileError>| -> PickFuture<'static, _> {
        Box::pin(async move { value })
    };
    let Some(window) = web_sys::window() else {
        return immediate(Err(PickedFileError::PickerFailed));
    };
    let Some(document) = window.document() else {
        return immediate(Err(PickedFileError::PickerFailed));
    };
    let Some(parent) = document.document_element() else {
        return immediate(Err(PickedFileError::PickerFailed));
    };
    let Ok(element) = document.create_element("input") else {
        return immediate(Err(PickedFileError::PickerFailed));
    };
    let Ok(input) = element.dyn_into::<HtmlInputElement>() else {
        return immediate(Err(PickedFileError::PickerFailed));
    };
    input.set_type("file");
    input.set_accept(accept);
    let _ = input.set_attribute("style", "display:none");
    let _ = input.set_attribute("data-chiron-media-picker", "1");
    if parent.append_child(&input).is_err() {
        return immediate(Err(PickedFileError::PickerFailed));
    }

    let resolve_slot: Rc<RefCell<Option<js_sys::Function>>> = Rc::new(RefCell::new(None));
    let executor_slot = Rc::clone(&resolve_slot);
    let promise = js_sys::Promise::new(&mut move |resolve, _reject| {
        *executor_slot.borrow_mut() = Some(resolve);
    });
    let Some(resolve) = resolve_slot.borrow_mut().take() else {
        let _ = parent.remove_child(&input);
        return immediate(Err(PickedFileError::PickerFailed));
    };

    let input_for_change = input.clone();
    let parent_for_change = parent.clone();
    let resolve_for_change = resolve.clone();
    let on_change: JsValue = Closure::once_into_js(move |_: Event| {
        let file = input_for_change.files().and_then(|files| files.get(0));
        let _ = parent_for_change.remove_child(&input_for_change);
        let value: JsValue = match file {
            Some(file) => file.into(),
            None => JsValue::NULL,
        };
        let _ = resolve_for_change.call1(&JsValue::UNDEFINED, &value);
    });
    if input
        .add_event_listener_with_callback("change", on_change.unchecked_ref())
        .is_err()
    {
        let _ = parent.remove_child(&input);
        return immediate(Err(PickedFileError::PickerFailed));
    }

    // 浏览器对文件选择的取消会触发 `cancel`；没有该事件的旧浏览器会保持等待而不伪造取消。
    let input_for_cancel = input.clone();
    let parent_for_cancel = parent.clone();
    let resolve_for_cancel = resolve;
    let on_cancel: JsValue = Closure::once_into_js(move |_: Event| {
        let _ = parent_for_cancel.remove_child(&input_for_cancel);
        let _ = resolve_for_cancel.call1(&JsValue::UNDEFINED, &JsValue::NULL);
    });
    let _ = input.add_event_listener_with_callback("cancel", on_cancel.unchecked_ref());

    // 同步点击：必须仍在用户点击事件中，浏览器才允许打开文件选择器。
    input.click();

    Box::pin(async move {
        let Ok(value) = JsFuture::from(promise).await else {
            return Err(PickedFileError::PickerFailed);
        };
        if value.is_null() || value.is_undefined() {
            return Ok(None);
        }
        let Ok(file) = value.dyn_into::<File>() else {
            return Err(PickedFileError::ReadFailed);
        };
        let size = file.size();
        if size > MEDIA_MAX_BYTES as f64 {
            return Err(PickedFileError::TooLarge);
        }
        if size <= 0.0 {
            return Err(PickedFileError::Empty);
        }
        let filename = file.name();
        let Ok(buffer) = JsFuture::from(file.array_buffer()).await else {
            return Err(PickedFileError::ReadFailed);
        };
        let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
        if bytes.is_empty() {
            return Err(PickedFileError::Empty);
        }
        if bytes.len() > MEDIA_MAX_BYTES {
            return Err(PickedFileError::TooLarge);
        }
        Ok(Some(PickedFile { filename, bytes }))
    })
}

/// 供未被覆写的数据源方法返回的真实"不支持"错误（不是假成功）。
fn unsupported_library<T: 'static>() -> MediaFuture<'static, Result<T, ClientError>> {
    Box::pin(async {
        Err(ClientError::Unsupported(
            "this media source does not implement the media library operation".to_owned(),
        ))
    })
}

/// Media 页面的数据源：基础五个方法与 [`ChironClient`] 一一对应，库管理方法（文件夹 /
/// 标签 / 过滤 / 移动复制 / 属性 / 下载 / 分享 / 缩略图）默认返回 `Unsupported`，由
/// [`ClientMediaSource`] 或测试数据源覆写。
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

    /// `GET /v1/media/folders`：列出文件夹。
    fn list_folders(&self) -> MediaFuture<'_, Result<Vec<MediaFolder>, ClientError>> {
        unsupported_library()
    }
    /// `POST /v1/media/folders`：创建文件夹。
    fn create_folder(
        &self,
        name: String,
        parent_id: Option<String>,
    ) -> MediaFuture<'_, Result<MediaFolder, ClientError>> {
        let _ = (name, parent_id);
        unsupported_library()
    }
    /// `PUT /v1/media/folders/{id}`：重命名 / 移动文件夹。
    fn update_folder(
        &self,
        id: String,
        update: MediaFolderUpdate,
    ) -> MediaFuture<'_, Result<MediaFolder, ClientError>> {
        let _ = (id, update);
        unsupported_library()
    }
    /// `DELETE /v1/media/folders/{id}[?cascade=1]`：删除文件夹并返回真实删除数。
    fn delete_folder(
        &self,
        id: String,
        cascade: bool,
    ) -> MediaFuture<'_, Result<chiron_client::MediaFolderDeleted, ClientError>> {
        let _ = (id, cascade);
        unsupported_library()
    }
    /// `GET /v1/media/tags`：列出标签。
    fn list_tags(&self) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
        unsupported_library()
    }
    /// `POST /v1/media/tags`：创建标签。
    fn create_tag(&self, name: String) -> MediaFuture<'_, Result<MediaTag, ClientError>> {
        let _ = name;
        unsupported_library()
    }
    /// `PUT /v1/media/tags/{id}`：重命名标签。
    fn update_tag(
        &self,
        id: String,
        name: String,
    ) -> MediaFuture<'_, Result<MediaTag, ClientError>> {
        let _ = (id, name);
        unsupported_library()
    }
    /// `DELETE /v1/media/tags/{id}`：删除标签。
    fn delete_tag(&self, id: String) -> MediaFuture<'_, Result<(), ClientError>> {
        let _ = id;
        unsupported_library()
    }
    /// `GET /v1/media/{id}/tags`：读取资产当前标签。
    fn get_media_tags(&self, id: String) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
        let _ = id;
        unsupported_library()
    }
    /// `POST /v1/media/{id}/tags`：设置 / 增加 / 移除资产标签。
    fn set_media_tags(
        &self,
        id: String,
        tags: Vec<String>,
        mode: MediaTagMode,
    ) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
        let _ = (id, tags, mode);
        unsupported_library()
    }
    /// `GET /v1/media/{id}/properties`：读取真实属性。
    fn get_media_properties(
        &self,
        id: String,
    ) -> MediaFuture<'_, Result<MediaProperties, ClientError>> {
        let _ = id;
        unsupported_library()
    }
    /// `GET /v1/media/{id}/content?download=1`：读取真实下载字节（JSON + base64）。
    fn download_media(&self, id: String) -> MediaFuture<'_, Result<MediaContent, ClientError>> {
        let _ = id;
        unsupported_library()
    }
    /// `POST /v1/media/{id}/move`：移动到目标文件夹（`None` 为根）。
    fn move_media(
        &self,
        id: String,
        folder_id: Option<String>,
    ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
        let _ = (id, folder_id);
        unsupported_library()
    }
    /// `POST /v1/media/{id}/copy`：复制到目标文件夹并按冲突策略处理同名资产。
    fn copy_media(
        &self,
        id: String,
        folder_id: Option<String>,
        conflict: MediaCopyConflict,
    ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
        let _ = (id, folder_id, conflict);
        unsupported_library()
    }
    /// `POST /v1/media/{id}/shares`：创建只读分享（明文 token 只返回一次）。
    fn create_share(
        &self,
        id: String,
        ttl_seconds: Option<u64>,
    ) -> MediaFuture<'_, Result<MediaShareCreated, ClientError>> {
        let _ = (id, ttl_seconds);
        unsupported_library()
    }
    /// `GET /v1/media/shares`：列出分享（不含 token）。
    fn list_shares(&self) -> MediaFuture<'_, Result<Vec<MediaShare>, ClientError>> {
        unsupported_library()
    }
    /// `DELETE /v1/media/shares/{id}`：撤销分享。
    fn revoke_share(&self, id: String) -> MediaFuture<'_, Result<(), ClientError>> {
        let _ = id;
        unsupported_library()
    }
    /// `GET /v1/media/{id}/thumbnail`：读取缩略图真实字节；当前网关返回 501。
    fn get_media_thumbnail(&self, id: String) -> MediaFuture<'_, Result<Vec<u8>, ClientError>> {
        let _ = id;
        unsupported_library()
    }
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

    fn list_folders(&self) -> MediaFuture<'_, Result<Vec<MediaFolder>, ClientError>> {
        Box::pin(async move { self.client.list_folders().await })
    }

    fn create_folder(
        &self,
        name: String,
        parent_id: Option<String>,
    ) -> MediaFuture<'_, Result<MediaFolder, ClientError>> {
        Box::pin(async move { self.client.create_folder(&name, parent_id.as_deref()).await })
    }

    fn update_folder(
        &self,
        id: String,
        update: MediaFolderUpdate,
    ) -> MediaFuture<'_, Result<MediaFolder, ClientError>> {
        Box::pin(async move { self.client.update_folder(&id, &update).await })
    }

    fn delete_folder(
        &self,
        id: String,
        cascade: bool,
    ) -> MediaFuture<'_, Result<chiron_client::MediaFolderDeleted, ClientError>> {
        Box::pin(async move { self.client.delete_folder(&id, cascade).await })
    }

    fn list_tags(&self) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
        Box::pin(async move { self.client.list_tags().await })
    }

    fn create_tag(&self, name: String) -> MediaFuture<'_, Result<MediaTag, ClientError>> {
        Box::pin(async move { self.client.create_tag(&name).await })
    }

    fn update_tag(
        &self,
        id: String,
        name: String,
    ) -> MediaFuture<'_, Result<MediaTag, ClientError>> {
        Box::pin(async move { self.client.update_tag(&id, &name).await })
    }

    fn delete_tag(&self, id: String) -> MediaFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.delete_tag(&id).await })
    }

    fn get_media_tags(&self, id: String) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
        Box::pin(async move { self.client.get_media_tags(&id).await })
    }

    fn set_media_tags(
        &self,
        id: String,
        tags: Vec<String>,
        mode: MediaTagMode,
    ) -> MediaFuture<'_, Result<Vec<MediaTag>, ClientError>> {
        Box::pin(async move { self.client.set_media_tags(&id, &tags, mode).await })
    }

    fn get_media_properties(
        &self,
        id: String,
    ) -> MediaFuture<'_, Result<MediaProperties, ClientError>> {
        Box::pin(async move { self.client.get_media_properties(&id).await })
    }

    fn download_media(&self, id: String) -> MediaFuture<'_, Result<MediaContent, ClientError>> {
        Box::pin(async move { self.client.download_media(&id).await })
    }

    fn move_media(
        &self,
        id: String,
        folder_id: Option<String>,
    ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
        Box::pin(async move { self.client.move_media(&id, folder_id.as_deref()).await })
    }

    fn copy_media(
        &self,
        id: String,
        folder_id: Option<String>,
        conflict: MediaCopyConflict,
    ) -> MediaFuture<'_, Result<MediaAsset, ClientError>> {
        Box::pin(async move {
            self.client
                .copy_media(&id, folder_id.as_deref(), conflict)
                .await
        })
    }

    fn create_share(
        &self,
        id: String,
        ttl_seconds: Option<u64>,
    ) -> MediaFuture<'_, Result<MediaShareCreated, ClientError>> {
        Box::pin(async move { self.client.create_share(&id, ttl_seconds).await })
    }

    fn list_shares(&self) -> MediaFuture<'_, Result<Vec<MediaShare>, ClientError>> {
        Box::pin(async move { self.client.list_shares().await })
    }

    fn revoke_share(&self, id: String) -> MediaFuture<'_, Result<(), ClientError>> {
        Box::pin(async move { self.client.revoke_share(&id).await })
    }

    fn get_media_thumbnail(&self, id: String) -> MediaFuture<'_, Result<Vec<u8>, ClientError>> {
        Box::pin(async move { self.client.get_media_thumbnail(&id).await })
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
    /// 409：同名文件夹 / 标签，非空文件夹，或复制冲突策略为 fail。
    Conflict,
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
    /// 501：服务端未实现该能力（例如当前构建的缩略图）。
    NotImplemented,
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
                    409 => MediaErrorKind::Conflict,
                    413 => MediaErrorKind::PayloadTooLarge,
                    429 => MediaErrorKind::RateLimited,
                    501 => MediaErrorKind::NotImplemented,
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
// 公开 API：调用方与测试直接构造/解构 `Ready`，保持现有形状；控制器只持有一个实例。
#[allow(clippy::large_enum_variant)]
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

/// 本地文件上传的本地校验 / 平台问题（不是服务端错误）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaFileProblem {
    /// 文件名非法（空、含路径分隔符 / 控制字符、超过 255 字符）。
    FilenameInvalid,
    /// 文件为空。
    Empty,
    /// 文件超过 512 KiB 上限。
    TooLarge,
    /// 既不是允许的图片 magic，也不是合法 UTF-8 文本。
    UnsupportedType,
    /// 文件选择器不可用或读取所选文件失败。
    PickFailed,
}

/// 已通过本地嗅探、等待真实上传的本地文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickedMediaFile {
    /// 展示文件名（trim 后）。
    pub filename: String,
    /// 本地嗅探得到的声明类型（服务端会用完整校验再次确认）。
    pub media_type: String,
    /// 字节数。
    pub size: u64,
    /// 真实字节。
    pub bytes: Vec<u8>,
}

/// 本地文件选择阶段（不依赖网络）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaFilePhase {
    /// 尚未选择。
    Idle,
    /// 文件选择器 / 文件读取进行中。
    Choosing,
    /// 已选择并通过本地嗅探，等待点击上传。
    Chosen(PickedMediaFile),
    /// 选择 / 校验失败（真实平台或本地问题）。
    Failed(MediaFileProblem),
}

/// 只根据真实 magic bytes 识别本切片允许的图片类型；不确定返回 `None`。
pub fn sniff_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.starts_with(&PNG_SIGNATURE) {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    None
}

/// Media 类型 → GPUI 图片解码格式（仅 PNG / JPEG / WebP / GIF）。
pub fn media_image_format(media_type: &str) -> Option<ImageFormat> {
    match media_type {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::Webp),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

/// 校验一个真实选择的本地文件并判定声明类型。
///
/// 图片按真实 magic bytes 判定；其余必须是合法 UTF-8 文本（`text/plain`）。HTML / SVG
/// 等文本伪装不在这里拒绝，交给服务端 400，并显示真实失败。
pub fn prepare_picked_file(file: PickedFile) -> Result<PickedMediaFile, MediaFileProblem> {
    let filename = file.filename.trim();
    if filename.is_empty()
        || filename.chars().count() > MEDIA_MAX_FILENAME_CHARS
        || filename
            .chars()
            .any(|ch| ch == '\0' || ch == '/' || ch == '\\' || ch.is_control())
    {
        return Err(MediaFileProblem::FilenameInvalid);
    }
    if file.bytes.is_empty() {
        return Err(MediaFileProblem::Empty);
    }
    if file.bytes.len() > MEDIA_MAX_BYTES {
        return Err(MediaFileProblem::TooLarge);
    }
    let media_type = match sniff_image_media_type(&file.bytes) {
        Some(media_type) => media_type,
        None if std::str::from_utf8(&file.bytes).is_ok() => "text/plain",
        None => return Err(MediaFileProblem::UnsupportedType),
    };
    Ok(PickedMediaFile {
        filename: filename.to_owned(),
        media_type: media_type.to_owned(),
        size: file.bytes.len() as u64,
        bytes: file.bytes,
    })
}

fn file_problem_from_pick(error: PickedFileError) -> MediaFileProblem {
    match error {
        PickedFileError::Empty => MediaFileProblem::Empty,
        PickedFileError::TooLarge => MediaFileProblem::TooLarge,
        PickedFileError::ReadFailed | PickedFileError::PickerFailed => MediaFileProblem::PickFailed,
    }
}

// ---------------------------------------------------------------------------
// 无窗口状态控制器
// ---------------------------------------------------------------------------

/// Media 页面状态机；不依赖 GPUI，可在无窗口测试中直接驱动。
pub struct MediaController {
    source: Arc<dyn MediaSource>,
    filter: Option<String>,
    folder_filter: Option<String>,
    tag_filter: Option<String>,
    search_query: Option<String>,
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
    file: MediaFilePhase,
    file_epoch: u64,
    // ---- 媒体库管理（实现在 media_library.rs）----
    folders: LibraryLoad<Vec<MediaFolder>>,
    folders_epoch: u64,
    tags: LibraryLoad<Vec<MediaTag>>,
    tags_epoch: u64,
    shares: LibraryLoad<Vec<MediaShare>>,
    shares_epoch: u64,
    selected: Option<MediaAsset>,
    properties: PropertiesPhase,
    properties_epoch: u64,
    thumbnail: ThumbnailPhase,
    thumbnail_epoch: u64,
    download: DownloadPhase,
    download_epoch: u64,
    confirm: LibraryConfirm,
    pending: Option<PendingAction>,
    action: LibraryActionPhase,
    action_epoch: u64,
    share_created: Option<MediaShareCreated>,
    share_ttl_seconds: u64,
    folder_edit: Option<FolderEdit>,
    tag_edit: Option<TagEdit>,
    copy_conflict: MediaCopyConflict,
    form_problem: Option<LibraryFormProblem>,
}

impl MediaController {
    /// 创建空闲控制器；在 `begin_refresh` 前不会发出请求。
    pub fn new(source: Arc<dyn MediaSource>) -> Self {
        Self {
            source,
            filter: None,
            folder_filter: None,
            tag_filter: None,
            search_query: None,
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
            file: MediaFilePhase::Idle,
            file_epoch: 0,
            folders: LibraryLoad::Idle,
            folders_epoch: 0,
            tags: LibraryLoad::Idle,
            tags_epoch: 0,
            shares: LibraryLoad::Idle,
            shares_epoch: 0,
            selected: None,
            properties: PropertiesPhase::Closed,
            properties_epoch: 0,
            thumbnail: ThumbnailPhase::Idle,
            thumbnail_epoch: 0,
            download: DownloadPhase::Idle,
            download_epoch: 0,
            confirm: LibraryConfirm::None,
            pending: None,
            action: LibraryActionPhase::Idle,
            action_epoch: 0,
            share_created: None,
            share_ttl_seconds: MEDIA_SHARE_DEFAULT_TTL_SECONDS,
            folder_edit: None,
            tag_edit: None,
            copy_conflict: MediaCopyConflict::Rename,
            form_problem: None,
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

    /// 当前文件夹过滤（`None` 全部；`Some("root")` 未归档；`Some(folder_id)` 具体文件夹）。
    pub fn folder_filter(&self) -> Option<&str> {
        self.folder_filter.as_deref()
    }

    /// 当前标签过滤（规范化后的标签名）。
    pub fn tag_filter(&self) -> Option<&str> {
        self.tag_filter.as_deref()
    }

    /// 当前文件名搜索关键字。
    pub fn search_query(&self) -> Option<&str> {
        self.search_query.as_deref()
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

    /// 当前本地文件选择阶段。
    pub fn file(&self) -> &MediaFilePhase {
        &self.file
    }

    /// 已选择、等待上传的本地文件；仅在 `Chosen` 阶段存在。
    pub fn picked_file(&self) -> Option<&PickedMediaFile> {
        match &self.file {
            MediaFilePhase::Chosen(file) => Some(file),
            _ => None,
        }
    }

    /// 以当前筛选与固定页大小构造某一 offset 的真实查询。
    pub fn query(&self, offset: u32) -> MediaQuery {
        MediaQuery {
            limit: MEDIA_PAGE_SIZE,
            offset,
            media_type: self.filter.clone(),
            folder_id: self.folder_filter.clone(),
            tag: self.tag_filter.clone(),
            query: self.search_query.clone(),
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

    /// 设置文件夹过滤；空白表示全部。`"root"` / `"unfiled"` 表示未归档。
    pub fn set_folder_filter(&mut self, folder_id: Option<&str>) -> bool {
        let next = folder_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if self.folder_filter == next {
            return false;
        }
        self.folder_filter = next;
        true
    }

    /// 设置标签过滤（按标签名）；空白表示全部。
    pub fn set_tag_filter(&mut self, tag: Option<&str>) -> bool {
        let next = tag
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if self.tag_filter == next {
            return false;
        }
        self.tag_filter = next;
        true
    }

    /// 设置文件名搜索关键字；空白表示全部；超过 200 字符被拒绝并保持原值。
    pub fn set_search_query(&mut self, query: Option<&str>) -> bool {
        let next = query.map(str::trim).filter(|value| !value.is_empty());
        if let Some(value) = next
            && value.chars().count() > MEDIA_SEARCH_MAX_CHARS
        {
            return false;
        }
        let next = next.map(str::to_owned);
        if self.search_query == next {
            return false;
        }
        self.search_query = next;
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
        if self.upload == MediaUploadPhase::Uploading || self.file == MediaFilePhase::Choosing {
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
                // 上传成功后清掉待上传的本地文件（失败时保留，用户可重试）。
                self.file_epoch = self.file_epoch.wrapping_add(1);
                self.file = MediaFilePhase::Idle;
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

    /// 开始一次本地文件选择；上传中或已有选择进行中时拒绝。
    pub fn begin_pick(&mut self) -> Option<u64> {
        if self.upload == MediaUploadPhase::Uploading || self.file == MediaFilePhase::Choosing {
            return None;
        }
        self.file_epoch = self.file_epoch.wrapping_add(1);
        self.file = MediaFilePhase::Choosing;
        Some(self.file_epoch)
    }

    /// 收回文件选择结果：过期 epoch 被丢弃；取消回到 `Idle`；平台 / 校验错误如实记录。
    pub fn apply_pick(&mut self, epoch: u64, result: Result<Option<PickedFile>, PickedFileError>) {
        if epoch != self.file_epoch || self.file != MediaFilePhase::Choosing {
            return;
        }
        self.file = match result {
            Ok(None) => MediaFilePhase::Idle,
            Ok(Some(file)) => match prepare_picked_file(file) {
                Ok(prepared) => MediaFilePhase::Chosen(prepared),
                Err(problem) => MediaFilePhase::Failed(problem),
            },
            Err(error) => MediaFilePhase::Failed(file_problem_from_pick(error)),
        };
    }

    /// 清除当前选择的文件（并让在途选择结果失效）。
    pub fn clear_picked_file(&mut self) -> bool {
        if self.file == MediaFilePhase::Idle {
            return false;
        }
        self.file_epoch = self.file_epoch.wrapping_add(1);
        self.file = MediaFilePhase::Idle;
        true
    }
}

fn validate_detail(detail: &MediaDetail, requested_id: &str) -> Result<(), MediaError> {
    if detail.asset.id != requested_id {
        return Err(MediaError::invalid_response());
    }
    // 文本预览与图片预览都使用真实内容：详情必须携带与元数据一致的 content，否则拒绝，
    // 不渲染半真半假的预览。
    let Some(content) = &detail.content else {
        return Err(MediaError::invalid_response());
    };
    if content.id != detail.asset.id
        || content.media_type != detail.asset.media_type
        || content.size != detail.asset.size
        || content.sha256 != detail.asset.sha256
    {
        return Err(MediaError::invalid_response());
    }
    if detail.asset.media_type == "text/plain" && content.text().is_none() {
        return Err(MediaError::invalid_response());
    }
    Ok(())
}

/// 读取一条真实详情：先读元数据，再读真实内容（文本预览与图片预览都用真实字节）。
async fn load_detail(source: &dyn MediaSource, id: String) -> Result<MediaDetail, MediaError> {
    let asset = source
        .get_media(id)
        .await
        .map_err(|error| MediaError::from_client(&error))?;
    let content = Some(
        source
            .get_media_content(asset.id.clone())
            .await
            .map_err(|error| MediaError::from_client(&error))?,
    );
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
    ErrorConflict,
    ErrorBadRequest,
    ErrorPayloadTooLarge,
    ErrorNotImplemented,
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
    ImagePreviewTitle,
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
    FileUploadTitle,
    FileUploadDescription,
    PickFileAction,
    FilePickerPrompt,
    PickingFile,
    FileSelected,
    UploadSelectedAction,
    ClearFileAction,
    ProblemFilenameMissing,
    ProblemFilenameInvalid,
    ProblemTextEmpty,
    ProblemTooLarge,
    ProblemFileEmpty,
    ProblemFileUnsupported,
    ProblemFilePickFailed,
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
        Self::ErrorConflict,
        Self::ErrorBadRequest,
        Self::ErrorPayloadTooLarge,
        Self::ErrorNotImplemented,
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
        Self::ImagePreviewTitle,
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
        Self::FileUploadTitle,
        Self::FileUploadDescription,
        Self::PickFileAction,
        Self::FilePickerPrompt,
        Self::PickingFile,
        Self::FileSelected,
        Self::UploadSelectedAction,
        Self::ClearFileAction,
        Self::ProblemFilenameMissing,
        Self::ProblemFilenameInvalid,
        Self::ProblemTextEmpty,
        Self::ProblemTooLarge,
        Self::ProblemFileEmpty,
        Self::ProblemFileUnsupported,
        Self::ProblemFilePickFailed,
        Self::UploadRejected,
        Self::CopyLabel,
    ];
}

const MEDIA_TEXT: &[(MediaTextKey, &str, &str, &str)] = &[
    (
        MediaTextKey::Subtitle,
        "按用户与租户隔离的真实媒体资产。可管理文件夹与标签、移动 / 复制资产、查看真实属性、下载真实内容（桌面端复制导出、Web 端浏览器下载）并创建只读分享；签名 URL 仍未实现。",
        "Real media assets isolated per user and tenant. Manage folders and tags, move / copy assets, inspect real properties, download real content (clipboard export on desktop, browser download on Web) and create read-only shares; signed URLs are still not implemented.",
        "أصول وسائط حقيقية معزولة حسب المستخدم والمستأجر. يمكنك إدارة المجلدات والوسوم ونقل / نسخ الأصول وفحص الخصائص الحقيقية وتنزيل المحتوى الحقيقي (تصدير عبر الحافظة على سطح المكتب، وتنزيل المتصفح على الويب) وإنشاء مشاركات للقراءة فقط؛ أما عناوين URL الموقّعة فغير منفّذة بعد.",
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
        MediaTextKey::ErrorConflict,
        "媒体库资源冲突（409）：同级文件夹或标签同名、文件夹非空，或复制目标已存在同名资产。",
        "Media library conflict (409): a sibling folder or tag has the same name, the folder is not empty, or the copy target already contains a same-named asset.",
        "تعارض في مكتبة الوسائط (409): يوجد مجلد أو وسم مماثل الاسم، أو المجلد غير فارغ، أو هدف النسخ يحتوي أصلًا بالاسم نفسه.",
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
        MediaTextKey::ErrorNotImplemented,
        "服务端当前构建未实现该能力（501），例如缩略图；页面不会伪造结果。",
        "The gateway build does not implement this capability (501), for example thumbnails; the page does not fabricate a result.",
        "بناء البوابة الحالي لا ينفّذ هذه الإمكانية (501)، مثل المصغّرات؛ ولا تعرض الصفحة نتيجة وهمية.",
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
        MediaTextKey::ImagePreviewTitle,
        "图片预览",
        "Image preview",
        "معاينة الصورة",
    ),
    (
        MediaTextKey::PreviewUnavailable,
        "该资产类型不在本页预览范围内（仅支持 text/plain 文本与 PNG / JPEG / WebP / GIF 图片）。",
        "That asset type is outside this page's preview support (only text/plain text and PNG / JPEG / WebP / GIF images are rendered).",
        "نوع الأصل هذا خارج نطاق المعاينة في هذه الصفحة (يُعرض فقط نص text/plain وصور PNG / JPEG / WebP / GIF).",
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
        "上方可直接创建文本资产；下方“选择文件”在桌面打开系统文件对话框、在 Web 打开浏览器文件选择。支持 PNG / JPEG / WebP / GIF 与 UTF-8 文本，单个文件最大 512 KiB；类型由真实字节嗅探，服务端再次校验。上传会进入当前选中的具体文件夹（全部 / 未归档时为根目录）。列表缩略图由服务端决定（当前返回 501 时明确提示不支持）、拖拽上传与签名 URL 尚未实现。",
        "The form above creates text assets directly; “Choose file” below opens the system file dialog on desktop and the browser file picker on Web. PNG / JPEG / WebP / GIF and UTF-8 text are supported, up to 512 KiB per file; the type is sniffed from real bytes and re-validated by the server. Uploads go into the concrete folder currently selected (the root while viewing all / unfiled). List thumbnails depend on the server (HTTP 501 is shown as unsupported), and drag-and-drop and signed URLs are not implemented yet.",
        "ينشئ النموذج أعلاه أصول النصوص مباشرة؛ زر «اختيار ملف» أدناه يفتح مربع حوار ملفات النظام على سطح المكتب ومنتقي ملفات المتصفح على الويب. تُدعم PNG / JPEG / WebP / GIF والنصوص بترميز UTF-8، بحد أقصى 512 KiB لكل ملف؛ يُستنتج النوع من البايتات الحقيقية ويعيد الخادم التحقق منه. يذهب الرفع إلى المجلد المحدد حاليًا (الجذر عند عرض الكل / غير المؤرشفة). تعتمد مصغّرات القائمة على الخادم (تظهر HTTP 501 كغير مدعومة)، والسحب والإفلات وعناوين URL الموقّعة غير منفّذة بعد.",
    ),
    (
        MediaTextKey::FileUploadTitle,
        "本地文件上传",
        "Local file upload",
        "رفع ملف محلي",
    ),
    (
        MediaTextKey::FileUploadDescription,
        "选择本机文件并先查看真实嗅探结果，再点击上传；桌面使用系统文件对话框，Web 使用浏览器文件选择器。",
        "Choose a local file, review the real sniffed result, then upload; desktop uses the system file dialog and Web uses the browser file picker.",
        "اختر ملفًا محليًا وراجع نتيجة الاستنتاج الحقيقية ثم ارفعه؛ يستخدم سطح المكتب مربع حوار ملفات النظام ويستخدم الويب منتقي ملفات المتصفح.",
    ),
    (
        MediaTextKey::PickFileAction,
        "选择文件…",
        "Choose file…",
        "اختيار ملف…",
    ),
    (
        MediaTextKey::FilePickerPrompt,
        "选择媒体文件",
        "Choose a media file",
        "اختر ملف وسائط",
    ),
    (
        MediaTextKey::PickingFile,
        "正在等待文件选择…",
        "Waiting for file selection…",
        "في انتظار اختيار الملف…",
    ),
    (
        MediaTextKey::FileSelected,
        "已选择",
        "Selected",
        "تم الاختيار",
    ),
    (
        MediaTextKey::UploadSelectedAction,
        "上传所选文件",
        "Upload selected file",
        "رفع الملف المختار",
    ),
    (MediaTextKey::ClearFileAction, "清除", "Clear", "مسح"),
    (
        MediaTextKey::ProblemFileEmpty,
        "所选文件为空",
        "The selected file is empty",
        "الملف المختار فارغ",
    ),
    (
        MediaTextKey::ProblemFileUnsupported,
        "不支持的本地文件：只接受 PNG / JPEG / WebP / GIF 图片或合法 UTF-8 文本。",
        "Unsupported local file: only PNG / JPEG / WebP / GIF images or valid UTF-8 text are accepted.",
        "ملف محلي غير مدعوم: تُقبل فقط صور PNG / JPEG / WebP / GIF أو نص UTF-8 صالح.",
    ),
    (
        MediaTextKey::ProblemFilePickFailed,
        "文件选择器不可用，或读取所选文件失败；没有发送上传请求。",
        "The file picker is unavailable or the selected file could not be read; no upload request was sent.",
        "منتقي الملفات غير متاح أو تعذّرت قراءة الملف المختار؛ لم يُرسل طلب رفع.",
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
        MediaErrorKind::Conflict => MediaTextKey::ErrorConflict,
        MediaErrorKind::PayloadTooLarge => MediaTextKey::ErrorPayloadTooLarge,
        MediaErrorKind::RateLimited => MediaTextKey::ErrorRateLimited,
        MediaErrorKind::Server => MediaTextKey::ErrorServer,
        MediaErrorKind::NotImplemented => MediaTextKey::ErrorNotImplemented,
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

fn file_problem_text(lang: Lang, problem: MediaFileProblem) -> &'static str {
    match problem {
        MediaFileProblem::FilenameInvalid => text(lang, MediaTextKey::ProblemFilenameInvalid),
        MediaFileProblem::Empty => text(lang, MediaTextKey::ProblemFileEmpty),
        MediaFileProblem::TooLarge => text(lang, MediaTextKey::ProblemTooLarge),
        MediaFileProblem::UnsupportedType => text(lang, MediaTextKey::ProblemFileUnsupported),
        MediaFileProblem::PickFailed => text(lang, MediaTextKey::ProblemFilePickFailed),
    }
}

fn picked_file_notice(lang: Lang, file: &PickedMediaFile) -> String {
    format!(
        "{}: {} · {} · {}",
        text(lang, MediaTextKey::FileSelected),
        file.filename,
        file.media_type,
        format_bytes(file.size)
    )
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
/// 文本上传与本地文件上传只在用户点击后执行；没有假上传 / 假预览按钮。
pub struct MediaPage {
    controller: MediaController,
    theme: DshTheme,
    lang: Lang,
    filename_input: Option<Entity<InputState>>,
    text_input: Option<Entity<TextareaState>>,
    input_lang: Option<Lang>,
    form_reset_pending: bool,
    folder_input: Option<Entity<InputState>>,
    tag_input: Option<Entity<InputState>>,
    search_input: Option<Entity<InputState>>,
    library_input_lang: Option<Lang>,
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
            folder_input: None,
            tag_input: None,
            search_input: None,
            library_input_lang: None,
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
        self.ensure_library_loaded(cx);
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

    fn start_upload(
        &mut self,
        request: UploadMediaRequest,
        reset_text_form: bool,
        cx: &mut Context<Self>,
    ) {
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
                    if reset_text_form {
                        page.form_reset_pending = true;
                    }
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
                let folder = self.controller.upload_folder();
                let request = request.with_folder(folder.as_deref());
                self.form_reset_pending = false;
                self.start_upload(request, true, cx);
            }
            Err(problem) => {
                self.controller.set_upload_problem(Some(problem));
                cx.notify();
            }
        }
    }

    fn on_pick_file_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(epoch) = self.controller.begin_pick() else {
            return;
        };
        let prompt: SharedString = text(self.lang, MediaTextKey::FilePickerPrompt).into();
        // 必须在点击处理中同步打开平台选择器：Web 端只有仍处于用户手势内才允许 input.click()。
        let picker = pick_local_file(cx, prompt, MEDIA_PICKER_ACCEPT);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = picker.await;
            let _ = this.update(cx, |page, cx| {
                page.controller.apply_pick(epoch, result);
                cx.notify();
            });
        })
        .detach();
    }

    fn on_upload_file_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = self.controller.picked_file().cloned() else {
            return;
        };
        let request = UploadMediaRequest::from_bytes(
            file.filename.clone(),
            file.media_type.clone(),
            &file.bytes,
        );
        let folder = self.controller.upload_folder();
        let request = request.with_folder(folder.as_deref());
        self.start_upload(request, false, cx);
    }

    fn on_clear_file_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.controller.clear_picked_file() {
            cx.notify();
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
        let choosing = matches!(self.controller.file(), MediaFilePhase::Choosing);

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

        let pick_button = Button::outline("media-upload-file", palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Paperclip)
            .label(text(lang, MediaTextKey::PickFileAction))
            .accessibility_id("media-upload-file")
            .disabled(uploading || choosing)
            .on_click(cx.listener(Self::on_pick_file_click));
        let mut file_section = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_8))
            .child(
                div()
                    .w_full()
                    .h(px(DSH_HAIRLINE_WIDTH))
                    .bg(color(palette.border.l1)),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .gap(px(DSH_SPACE_8))
                    .child(
                        Icon::new(IconKind::Paperclip)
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
                        .child(text(lang, MediaTextKey::FileUploadTitle)),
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
                .child(text(lang, MediaTextKey::FileUploadDescription)),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .flex_wrap()
                    .gap(px(DSH_SPACE_8))
                    .child(pick_button.into_any_element())
                    .when(choosing, |this| {
                        this.child(
                            Icon::new(IconKind::Spinner)
                                .size(14.0)
                                .color(color(palette.label.tertiary)),
                        )
                        .child(
                            apply_type(
                                div().text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(text(lang, MediaTextKey::PickingFile)),
                        )
                    }),
            );
        match self.controller.file() {
            MediaFilePhase::Chosen(file) => {
                let upload_selected = Button::primary("media-upload-selected", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Upload)
                    .label(text(lang, MediaTextKey::UploadSelectedAction))
                    .accessibility_id("media-upload-selected")
                    .disabled(uploading)
                    .on_click(cx.listener(Self::on_upload_file_click));
                let clear = Button::ghost("media-clear-file", palette)
                    .size(ButtonSize::Sm)
                    .icon(IconKind::Close)
                    .label(text(lang, MediaTextKey::ClearFileAction))
                    .accessibility_id("media-clear-file")
                    .disabled(uploading)
                    .on_click(cx.listener(Self::on_clear_file_click));
                file_section = file_section.child(
                    div()
                        .v_flex()
                        .w_full()
                        .min_w_0()
                        .gap(px(DSH_SPACE_8))
                        .px(px(MEDIA_CARD_PADDING))
                        .py(px(DSH_SPACE_10))
                        .bg(color(palette.bg.layer_2))
                        .child(
                            div()
                                .flex_row_dir(cx)
                                .items_start()
                                .w_full()
                                .min_w_0()
                                .gap(px(DSH_SPACE_8))
                                .child(
                                    Icon::new(media_icon(&file.media_type))
                                        .size(14.0)
                                        .color(color(palette.accessible.info)),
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
                                    .child(picked_file_notice(lang, file)),
                                ),
                        )
                        .child(
                            div()
                                .flex_row_dir(cx)
                                .items_center()
                                .flex_wrap()
                                .gap(px(DSH_SPACE_8))
                                .child(upload_selected.into_any_element())
                                .child(clear.into_any_element()),
                        ),
                );
            }
            MediaFilePhase::Failed(problem) => {
                file_section = file_section.child(Self::notice_row(
                    palette,
                    cx,
                    file_problem_text(lang, *problem),
                    IconKind::CircleAlert,
                    palette.accessible.warning,
                ));
            }
            MediaFilePhase::Idle | MediaFilePhase::Choosing => {}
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
            .child(actions)
            .child(Self::notice_row(
                palette,
                cx,
                self.controller.upload_folder_notice(lang),
                IconKind::Folder,
                palette.label.secondary,
            ))
            .child(file_section);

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
                } else if let Some(format) = media_image_format(&asset.media_type) {
                    // 真实图片预览：直接用服务端返回的真实字节交给 gpui 图片解码器；
                    // 解码失败时 gpui 不显示伪造缩略图。
                    let preview: AnyElement = match &detail.content {
                        Some(content) => {
                            let image = Arc::new(Image::from_bytes(format, content.data.clone()));
                            div()
                                .v_flex()
                                .w_full()
                                .min_w_0()
                                .gap(px(DSH_SPACE_6))
                                .child(
                                    apply_type(
                                        div().text_color(color(palette.label.secondary)),
                                        DSH_TYPE_MICRO_STRONG,
                                    )
                                    .child(text(lang, MediaTextKey::ImagePreviewTitle)),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .rounded(px(DSH_RADIUS_LG))
                                        .border(px(DSH_HAIRLINE_WIDTH))
                                        .border_color(color(palette.border.l1))
                                        .bg(color(palette.bg.layer_2))
                                        .overflow_hidden()
                                        .child(
                                            img(image)
                                                .w_full()
                                                .h(px(MEDIA_IMAGE_PREVIEW_HEIGHT))
                                                .object_fit(ObjectFit::Contain),
                                        ),
                                )
                                .into_any_element()
                        }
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
            .child(self.filter_bar(palette, lang, cx))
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
        let manage_asset = asset.clone();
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
        let manage_button = Button::outline(format!("media-manage-{index}"), palette)
            .size(ButtonSize::Sm)
            .icon(IconKind::Settings)
            .label(library_manage_label(lang))
            .accessibility_id(format!("media.manage.{index}"))
            .on_click(cx.listener(move |this, _: &ClickEvent, _window, cx| {
                this.on_manage_click(manage_asset.clone(), cx)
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
            .child(manage_button.into_any_element())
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
        let library = self.library_view(palette, lang, cx);
        let list = self.list_section(palette, lang, cx);
        div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(DSH_SPACE_16))
            .child(upload)
            .child(library)
            .child(list)
            .into_any_element()
    }
}

impl Render for MediaPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_loaded(cx);
        self.ensure_inputs(window, cx);
        self.ensure_library_inputs(window, cx);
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
        ClientError, MEDIA_MAX_BYTES, MediaAsset, MediaContent, MediaPage as MediaPageData,
        MediaQuery, TransportErrorKind, UploadMediaRequest,
    };

    // 不 `use super::*`：gpui-kit 的 glob 会在测试构建中带入同名 `test` 宏并导致递归。
    #[cfg(not(target_arch = "wasm32"))]
    use super::read_selected_path;
    use super::{
        MediaController, MediaDeletePhase, MediaDetail, MediaDetailPhase, MediaError,
        MediaErrorKind, MediaEvent, MediaFilePhase, MediaFileProblem, MediaFormProblem,
        MediaFuture, MediaLoad, MediaPage, MediaSource, MediaTextKey, MediaUploadPhase, PickedFile,
        PickedFileError, PickedMediaFile, build_text_upload, count_text, error_text,
        file_problem_text, format_bytes, format_timestamp, load_detail, media_image_format,
        picked_file_notice, prepare_picked_file, sniff_image_media_type, text, upload_problem_text,
        uploaded_notice,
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
            folder_id: None,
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

    fn png_header() -> Vec<u8> {
        vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
    }

    fn jpeg_header() -> Vec<u8> {
        vec![0xFF, 0xD8, 0xFF, 0xE0]
    }

    fn webp_header() -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"WEBP");
        bytes
    }

    fn gif_header() -> Vec<u8> {
        b"GIF89a".to_vec()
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
                media_type: Some("text/plain".to_owned()),
                folder_id: None,
                tag: None,
                query: None,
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
    fn detail_is_validated_for_text_and_image_content() {
        let source = Arc::new(FakeSource::new());
        let png_asset = asset("media_png", "pixel.png", "image/png", 8);
        let mut controller = ready_controller(
            &source,
            vec![
                asset("media_1", "notes.txt", "text/plain", 5),
                png_asset.clone(),
            ],
            2,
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

        // Image details require real content too: the preview decodes these exact bytes.
        let image_detail = MediaDetail {
            asset: png_asset.clone(),
            content: Some(content("media_png", "image/png", &png_header())),
        };
        let ticket = controller
            .begin_detail("media_png")
            .expect("image detail starts");
        assert!(
            controller
                .apply_detail(ticket, "media_png", Ok(image_detail.clone()))
                .is_none()
        );
        assert_eq!(controller.detail(), &MediaDetailPhase::Ready(image_detail));
        let ticket = controller
            .begin_detail("media_png")
            .expect("image detail reload");
        let no_image_content = MediaDetail {
            asset: png_asset,
            content: None,
        };
        assert!(
            controller
                .apply_detail(ticket, "media_png", Ok(no_image_content))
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
    fn load_detail_fetches_real_content_for_text_and_images() {
        let source = Arc::new(FakeSource::new());
        source.set_asset(Ok(asset("media_1", "notes.txt", "text/plain", 5)));
        source.set_content(Ok(content("media_1", "text/plain", b"hello")));
        let detail =
            block_on(load_detail(source.as_ref(), "media_1".to_owned())).expect("text detail");
        assert_eq!(detail.content.as_ref().expect("content").data, b"hello");
        assert_eq!(source.calls(), vec!["get", "content"]);

        let source = Arc::new(FakeSource::new());
        source.set_asset(Ok(asset("media_2", "pixel.png", "image/png", 8)));
        source.set_content(Ok(content("media_2", "image/png", &png_header())));
        let detail =
            block_on(load_detail(source.as_ref(), "media_2".to_owned())).expect("binary detail");
        assert_eq!(
            detail.content.as_ref().expect("image content").data,
            png_header(),
            "image bytes are fetched from the real content endpoint for preview"
        );
        assert_eq!(
            source.calls(),
            vec!["get", "content"],
            "image details fetch metadata and real content"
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
    fn file_selection_state_uses_real_platform_results_and_sniffs_bytes() {
        let source = Arc::new(FakeSource::new());
        let mut controller = MediaController::new(source);
        assert_eq!(controller.file(), &MediaFilePhase::Idle);
        assert!(controller.picked_file().is_none());
        assert!(!controller.clear_picked_file());

        let epoch = controller.begin_pick().expect("picker starts");
        assert_eq!(controller.file(), &MediaFilePhase::Choosing);
        assert!(
            controller.begin_pick().is_none(),
            "file pick is single-flight"
        );
        assert!(
            controller.begin_upload().is_none(),
            "no upload while the file picker is pending"
        );
        controller.apply_pick(epoch + 1, Err(PickedFileError::PickerFailed));
        assert_eq!(
            controller.file(),
            &MediaFilePhase::Choosing,
            "a stale picker result is ignored"
        );
        controller.apply_pick(epoch, Ok(None));
        assert_eq!(
            controller.file(),
            &MediaFilePhase::Idle,
            "cancelling the picker is not an error"
        );

        // Real image bytes become a Chosen pending upload with real filename / size / type.
        let epoch = controller.begin_pick().expect("picker starts");
        controller.apply_pick(
            epoch,
            Ok(Some(PickedFile {
                filename: "pixel.png".to_owned(),
                bytes: png_header(),
            })),
        );
        let MediaFilePhase::Chosen(file) = controller.file() else {
            panic!("expected a chosen file, got {:?}", controller.file());
        };
        assert_eq!(file.filename, "pixel.png");
        assert_eq!(file.media_type, "image/png");
        assert_eq!(file.size, 8);
        assert_eq!(file.bytes, png_header());
        assert_eq!(controller.picked_file(), Some(file));

        // A failed upload keeps the real selection for retry; success clears it.
        let upload_epoch = controller.begin_upload().expect("upload starts");
        assert!(
            controller
                .apply_upload(upload_epoch, Err(error(MediaErrorKind::Server, Some(500))))
                .is_none()
        );
        assert!(
            matches!(controller.file(), MediaFilePhase::Chosen(_)),
            "failed upload keeps the selected file"
        );
        let upload_epoch = controller.begin_upload().expect("retry starts");
        assert!(
            controller
                .apply_upload(
                    upload_epoch,
                    Ok(asset("media_new", "pixel.png", "image/png", 8)),
                )
                .is_none()
        );
        assert_eq!(controller.file(), &MediaFilePhase::Idle);
        assert!(controller.picked_file().is_none());

        // Platform errors and content sniff failures are recorded as real local problems.
        for (platform, expected) in [
            (PickedFileError::PickerFailed, MediaFileProblem::PickFailed),
            (PickedFileError::ReadFailed, MediaFileProblem::PickFailed),
            (PickedFileError::TooLarge, MediaFileProblem::TooLarge),
            (PickedFileError::Empty, MediaFileProblem::Empty),
        ] {
            let epoch = controller.begin_pick().expect("picker starts");
            controller.apply_pick(epoch, Err(platform));
            assert_eq!(controller.file(), &MediaFilePhase::Failed(expected));
        }
        let epoch = controller.begin_pick().expect("picker starts");
        controller.apply_pick(
            epoch,
            Ok(Some(PickedFile {
                filename: "x.bin".to_owned(),
                bytes: vec![0xFF, 0xFE],
            })),
        );
        assert_eq!(
            controller.file(),
            &MediaFilePhase::Failed(MediaFileProblem::UnsupportedType)
        );
        assert!(controller.clear_picked_file());
        assert_eq!(controller.file(), &MediaFilePhase::Idle);
        let epoch = controller.begin_pick().expect("picker starts");
        controller.apply_pick(
            epoch,
            Ok(Some(PickedFile {
                filename: "notes.txt".to_owned(),
                bytes: b"hello".to_vec(),
            })),
        );
        assert!(matches!(
            controller.file(),
            MediaFilePhase::Chosen(file)
                if file.media_type == "text/plain" && file.size == 5
        ));
        assert_eq!(
            controller.picked_file().map(|file| file.bytes.as_slice()),
            Some(b"hello".as_slice()),
            "the selected text file keeps its real bytes"
        );
    }

    #[test]
    fn prepare_picked_file_sniffs_real_formats_limits_and_preview_mapping() {
        for (bytes, expected) in [
            (png_header(), "image/png"),
            (jpeg_header(), "image/jpeg"),
            (webp_header(), "image/webp"),
            (gif_header(), "image/gif"),
        ] {
            let prepared: PickedMediaFile = prepare_picked_file(PickedFile {
                filename: "  asset.bin  ".to_owned(),
                bytes: bytes.clone(),
            })
            .expect("allowed image bytes");
            assert_eq!(prepared.media_type, expected);
            assert_eq!(
                prepared.filename, "asset.bin",
                "display filename is trimmed"
            );
            assert_eq!(prepared.size, bytes.len() as u64);
            assert_eq!(prepared.bytes, bytes);
        }
        let text = prepare_picked_file(PickedFile {
            filename: "notes.txt".to_owned(),
            bytes: "hello 媒体".as_bytes().to_vec(),
        })
        .expect("valid UTF-8 text");
        assert_eq!(text.media_type, "text/plain");
        // Markup text is still text/plain locally; the server rejects it with a real 400.
        assert_eq!(
            prepare_picked_file(PickedFile {
                filename: "page.html".to_owned(),
                bytes: b"<html></html>".to_vec(),
            })
            .expect("text sniff")
            .media_type,
            "text/plain"
        );
        assert_eq!(
            prepare_picked_file(PickedFile {
                filename: "x.bin".to_owned(),
                bytes: vec![0xFF, 0xFE],
            })
            .unwrap_err(),
            MediaFileProblem::UnsupportedType
        );
        for filename in ["", "   ", "a/b.txt", "a\\b.txt", "a\0b.txt"] {
            assert_eq!(
                prepare_picked_file(PickedFile {
                    filename: filename.to_owned(),
                    bytes: png_header(),
                })
                .unwrap_err(),
                MediaFileProblem::FilenameInvalid,
                "{filename:?}"
            );
        }
        assert_eq!(
            prepare_picked_file(PickedFile {
                filename: "a".repeat(256),
                bytes: png_header(),
            })
            .unwrap_err(),
            MediaFileProblem::FilenameInvalid
        );
        assert_eq!(
            prepare_picked_file(PickedFile {
                filename: "empty.txt".to_owned(),
                bytes: Vec::new(),
            })
            .unwrap_err(),
            MediaFileProblem::Empty
        );
        assert_eq!(
            prepare_picked_file(PickedFile {
                filename: "big.bin".to_owned(),
                bytes: vec![b'a'; MEDIA_MAX_BYTES + 1],
            })
            .unwrap_err(),
            MediaFileProblem::TooLarge
        );

        assert_eq!(sniff_image_media_type(b"plain text"), None);
        assert_eq!(sniff_image_media_type(&png_header()), Some("image/png"));
        assert!(media_image_format("image/png").is_some());
        assert!(media_image_format("image/jpeg").is_some());
        assert!(media_image_format("image/webp").is_some());
        assert!(media_image_format("image/gif").is_some());
        assert!(media_image_format("text/plain").is_none());
        assert!(media_image_format("image/svg+xml").is_none());

        // The real selected bytes become a real upload request (no path, no fabricated data).
        let prepared: PickedMediaFile = prepare_picked_file(PickedFile {
            filename: "pixel.png".to_owned(),
            bytes: png_header(),
        })
        .expect("png prepared");
        let request = UploadMediaRequest::from_bytes(
            prepared.filename.clone(),
            prepared.media_type.clone(),
            &prepared.bytes,
        );
        assert_eq!(request.filename, "pixel.png");
        assert_eq!(request.media_type, "image/png");
        assert!(!request.data_base64.is_empty());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn desktop_path_reader_reads_real_files_and_enforces_limits() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "chiron-ui-media-path-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let png_path = dir.join("pixel.png");
        std::fs::write(&png_path, png_header()).expect("write png");
        let picked = read_selected_path(&png_path).expect("reads the real selected file");
        assert_eq!(picked.filename, "pixel.png");
        assert_eq!(picked.bytes, png_header());

        assert_eq!(
            read_selected_path(&dir).unwrap_err(),
            PickedFileError::ReadFailed,
            "a directory is not a selectable file"
        );
        let empty_path = dir.join("empty.txt");
        std::fs::write(&empty_path, b"").expect("empty file");
        assert_eq!(
            read_selected_path(&empty_path).unwrap_err(),
            PickedFileError::Empty
        );
        let big_path = dir.join("big.bin");
        let file = std::fs::File::create(&big_path).expect("big file");
        file.set_len((MEDIA_MAX_BYTES + 1) as u64)
            .expect("sparse oversize file");
        drop(file);
        assert_eq!(
            read_selected_path(&big_path).unwrap_err(),
            PickedFileError::TooLarge
        );
        let _ = std::fs::remove_dir_all(&dir);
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
            let prepared = prepare_picked_file(PickedFile {
                filename: "pixel.png".to_owned(),
                bytes: png_header(),
            })
            .expect("prepared image");
            let selected = picked_file_notice(*lang, &prepared);
            assert!(selected.contains("pixel.png") && selected.contains("image/png"));
            assert!(selected.contains("8 B"), "{selected}");
            for problem in [
                MediaFileProblem::FilenameInvalid,
                MediaFileProblem::Empty,
                MediaFileProblem::TooLarge,
                MediaFileProblem::UnsupportedType,
                MediaFileProblem::PickFailed,
            ] {
                assert!(!file_problem_text(*lang, problem).trim().is_empty());
            }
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
        controller.apply_pick(1, Err(PickedFileError::PickerFailed));
        assert_eq!(controller.list(), &MediaLoad::Idle);
        assert_eq!(controller.detail(), &MediaDetailPhase::Closed);
        assert_eq!(controller.delete(), &MediaDeletePhase::Idle);
        assert_eq!(controller.upload(), &MediaUploadPhase::Idle);
        assert_eq!(controller.file(), &MediaFilePhase::Idle);
    }
}
