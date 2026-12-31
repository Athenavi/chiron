//! Workbench 页面：部署配置工作区的真实文件树、文本预览与文本保存。
//!
//! # 范围与真实链路
//!
//! 页面通过 [`WorkbenchSource`] 读写数据；[`ClientWorkbenchSource`] 是生产适配器，直接把
//! `ChironClient::list_workspace` / `read_workspace_file` / `write_workspace_file` 映射到
//! 网关的 `GET /v1/workspace/tree` 与 `GET`/`PUT /v1/workspace/file`。页面本身不访问文件
//! 系统，也不接受任何本机绝对路径：用户只能点击服务端返回的工作区相对路径，越界、符号
//! 链接逃逸、过大、二进制/非 UTF-8、未配置工作区、未认证与无权限都以真实失败状态呈现。
//!
//! 已实现：真实懒加载目录树（展开/折叠/选中）、文本文件预览（`CodeBlock`，超长内容在块内
//! 纵向滚动）、加载/空/错误/重试状态、列表截断提示、文件大小与路径显示、刷新、复制
//! （`CodeBlock` 默认写剪贴板）、对不超过 256 KiB 的文本文件进入编辑、保存真实内容（忙碌
//! /失败/重试/防重复，成功后使用服务端重新读取的文件）、取消编辑。
//!
//! 未实现（界面明确标注）：审批、冲突检测、协作与版本历史；搜索、Git、终端没有后端能力。
//! 新建/删除/重命名文件也不在本切片范围内。
//!
//! # Shell 接入
//!
//! 页面是独立实体，不读取 `AppShell` 的任何私有字段：
//!
//! ```ignore
//! // 在 AppShell 中保存 Entity<WorkbenchPage>，用真实 client、当前 DSH 主题与语言构造。
//! let workbench = cx.new(|cx| WorkbenchPage::new(client.clone(), self.dsh, self.lang));
//! // 主题/语言变化时传播：
//! self.workbench.update(cx, |page, _| {
//!     page.set_theme(self.dsh);
//!     page.set_lang(self.lang);
//! });
//! // 导航到 Workbench 时直接渲染实体（Entity<T: Render> 是 IntoElement）：
//! div().child(self.workbench.clone())
//! ```
//!
//! 首次渲染会自动加载根目录；切换语言只重绘文案（状态中保存的是可本地化的错误类别），
//! 切换主题只替换 palette。`WorkbenchPage::set_client` 用于登录/登出导致 client 改变时
//! 重建状态（相同数据源指针不会重置）。`reload` 可由页面外部的“刷新”命令调用。

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chiron_client::{
    ChironClient, ClientError, WORKSPACE_TREE_DEFAULT_DEPTH, WORKSPACE_TREE_DEFAULT_LIMIT,
    WORKSPACE_WRITE_MAX_BYTES, WorkspaceEntry, WorkspaceEntryKind, WorkspaceFile, WorkspaceTree,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Button, ButtonSize, CodeBlock, TextareaField, apply_type, color, focus_key, focus_ring,
    keyed_focus_handle,
};
use crate::dsh_theme::{DshPalette, DshTheme};
use crate::dsh_tokens::{
    DSH_RADIUS_LG, DSH_RADIUS_MD, DSH_RADIUS_XL, DSH_TYPE_CONTROL, DSH_TYPE_CONTROL_STRONG,
    DSH_TYPE_MICRO, DSH_TYPE_MICRO_STRONG, DSH_TYPE_SMALL, DSH_TYPE_SMALL_STRONG, DSH_TYPE_TITLE_M,
};
use crate::i18n::Lang;
use crate::icons::{Icon, IconKind};

/// 宽布局下文件树面板宽度（px）。
const TREE_PANE_WIDTH: f32 = 300.0;
/// 窄布局（视口宽度小于该值）下改为上下堆叠，文件树占固定高度。
const NARROW_LAYOUT_WIDTH: f32 = 760.0;
const NARROW_TREE_HEIGHT: f32 = 240.0;
/// 树行缩进步长（px）。
const ROW_INDENT: f32 = 14.0;
/// 树行高度（px）。
const ROW_HEIGHT: f32 = 28.0;

// ---------------------------------------------------------------------------
// 三语文案（页面私有小表；不改共享 i18n.rs）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct WorkbenchStrings {
    title: &'static str,
    subtitle: &'static str,
    files: &'static str,
    preview: &'static str,
    loading: &'static str,
    empty_workspace: &'static str,
    empty_folder: &'static str,
    select_file: &'static str,
    select_hint: &'static str,
    refresh: &'static str,
    retry: &'static str,
    truncated: &'static str,
    read_only: &'static str,
    editable: &'static str,
    edit: &'static str,
    save: &'static str,
    saving: &'static str,
    cancel: &'static str,
    editing: &'static str,
    saved: &'static str,
    edit_limit_hint: &'static str,
    copy: &'static str,
    text: &'static str,
    not_connected: &'static str,
    not_connected_hint: &'static str,
    later_hint: &'static str,
    folder: &'static str,
    file: &'static str,
    link: &'static str,
    other: &'static str,
    error_unauthenticated: &'static str,
    error_forbidden: &'static str,
    error_not_found: &'static str,
    error_invalid_path: &'static str,
    error_too_large: &'static str,
    error_not_text: &'static str,
    error_unavailable: &'static str,
    error_bad_request: &'static str,
    error_transport: &'static str,
    error_server: &'static str,
    error_unsupported: &'static str,
    error_invalid_response: &'static str,
    error_other: &'static str,
}

const STRINGS_ZH: WorkbenchStrings = WorkbenchStrings {
    title: "工作台",
    subtitle: "浏览、预览并编辑当前部署配置的工作区。",
    files: "文件",
    preview: "预览",
    loading: "加载中…",
    empty_workspace: "这个工作区是空的",
    empty_folder: "空文件夹",
    select_file: "选择一个文件进行预览",
    select_hint: "路径只能位于已配置的工作区内。仅支持文本文件；预览上限 512 KiB，可编辑上限 256 KiB。",
    refresh: "刷新",
    retry: "重试",
    truncated: "还有更多条目未显示（列表已截断）。",
    read_only: "只读预览",
    editable: "可编辑文本",
    edit: "编辑",
    save: "保存",
    saving: "保存中…",
    cancel: "取消",
    editing: "编辑中",
    saved: "已保存",
    edit_limit_hint: "仅可编辑不超过 256 KiB 的 UTF-8 文本文件。",
    copy: "复制",
    text: "文本",
    not_connected: "未连接",
    not_connected_hint: "登录后可浏览当前部署配置的工作区。",
    later_hint: "审批、冲突检测、协作与版本历史暂未开放；搜索、Git 与终端仍不可用。",
    folder: "文件夹",
    file: "文件",
    link: "链接",
    other: "其他",
    error_unauthenticated: "登录已过期，请重新登录。",
    error_forbidden: "当前账号没有工作区读写权限。",
    error_not_found: "目标不存在，可能已被移动或删除。",
    error_invalid_path: "路径不合法，或尝试访问工作区之外的位置。",
    error_too_large: "文件超过大小上限，或保存请求过大。",
    error_not_text: "文件不是可保存的 UTF-8 文本（或包含 NUL 字节）。",
    error_unavailable: "当前部署没有配置工作区。",
    error_bad_request: "工作区请求参数不合法。",
    error_transport: "无法连接到网关。",
    error_server: "服务器处理工作区请求失败。",
    error_unsupported: "当前客户端不支持此工作区操作。",
    error_invalid_response: "网关返回了无法识别的响应。",
    error_other: "操作未能完成。",
};

const STRINGS_EN: WorkbenchStrings = WorkbenchStrings {
    title: "Workbench",
    subtitle: "Browse, preview and edit the deployment-configured workspace.",
    files: "Files",
    preview: "Preview",
    loading: "Loading…",
    empty_workspace: "This workspace is empty",
    empty_folder: "Empty folder",
    select_file: "Select a file to preview",
    select_hint: "Paths stay inside the configured workspace. Text files only; previews are capped at 512 KiB and edits at 256 KiB.",
    refresh: "Refresh",
    retry: "Retry",
    truncated: "More entries are available than shown (list truncated).",
    read_only: "Read-only preview",
    editable: "Editable text",
    edit: "Edit",
    save: "Save",
    saving: "Saving…",
    cancel: "Cancel",
    editing: "Editing",
    saved: "Saved",
    edit_limit_hint: "Only UTF-8 text files up to 256 KiB can be edited.",
    copy: "Copy",
    text: "Text",
    not_connected: "Not connected",
    not_connected_hint: "Sign in to browse the workspace configured for this deployment.",
    later_hint: "Approvals, conflict detection, collaboration and version history are not available yet; search, Git and terminal are still unavailable.",
    folder: "Folder",
    file: "File",
    link: "Link",
    other: "Item",
    error_unauthenticated: "Your session has expired. Sign in again.",
    error_forbidden: "This account is not allowed to read or edit the workspace.",
    error_not_found: "The item does not exist; it may have been moved or removed.",
    error_invalid_path: "The path is invalid or points outside the workspace.",
    error_too_large: "The file exceeds the size limit, or the save request is too large.",
    error_not_text: "The file is not savable UTF-8 text (or contains NUL bytes).",
    error_unavailable: "This deployment has no configured workspace.",
    error_bad_request: "The workspace request is invalid.",
    error_transport: "Could not reach the gateway.",
    error_server: "The server failed to process the workspace request.",
    error_unsupported: "This client does not support this workspace operation.",
    error_invalid_response: "The gateway returned an unrecognized response.",
    error_other: "The operation could not be completed.",
};

const STRINGS_AR: WorkbenchStrings = WorkbenchStrings {
    title: "مساحة العمل",
    subtitle: "تصفّح وعاين وحرّر ملفات مساحة العمل التي يحددها هذا النشر.",
    files: "الملفات",
    preview: "معاينة",
    loading: "جارٍ التحميل…",
    empty_workspace: "مساحة العمل فارغة",
    empty_folder: "مجلد فارغ",
    select_file: "اختر ملفًا لمعاينته",
    select_hint: "تبقى المسارات داخل مساحة العمل المكوّنة. الملفات النصية فقط؛ حد المعاينة ٥١٢ كيلوبايت والتحرير ٢٥٦ كيلوبايت.",
    refresh: "تحديث",
    retry: "إعادة المحاولة",
    truncated: "هناك عناصر إضافية غير معروضة (تم قص القائمة).",
    read_only: "معاينة للقراءة فقط",
    editable: "نص قابل للتحرير",
    edit: "تحرير",
    save: "حفظ",
    saving: "جارٍ الحفظ…",
    cancel: "إلغاء",
    editing: "قيد التحرير",
    saved: "تم الحفظ",
    edit_limit_hint: "يمكن تحرير الملفات النصية UTF-8 التي لا يتجاوز حجمها ٢٥٦ كيلوبايت فقط.",
    copy: "نسخ",
    text: "نص",
    not_connected: "غير متصل",
    not_connected_hint: "سجّل الدخول لتصفح مساحة العمل المكوّنة لهذا النشر.",
    later_hint: "الموافقات وكشف التعارض والتعاون وسجل الإصدارات غير متاحة بعد؛ والبحث وGit والطرفية ما زالت غير متاحة.",
    folder: "مجلد",
    file: "ملف",
    link: "رابط",
    other: "عنصر",
    error_unauthenticated: "انتهت الجلسة. سجّل الدخول مرة أخرى.",
    error_forbidden: "ليست لديك صلاحية قراءة مساحة العمل أو تحريرها.",
    error_not_found: "العنصر غير موجود، ربما نُقل أو حُذف.",
    error_invalid_path: "المسار غير صالح أو يتجاوز حدود مساحة العمل.",
    error_too_large: "يتجاوز الملف حد الحجم، أو طلب الحفظ أكبر من المسموح.",
    error_not_text: "الملف ليس نص UTF-8 قابلًا للحفظ (أو يحتوي على بايتات NUL).",
    error_unavailable: "لم تُكوَّن مساحة عمل لهذا النشر.",
    error_bad_request: "معاملات طلب مساحة العمل غير صالحة.",
    error_transport: "تعذر الاتصال بالبوابة.",
    error_server: "فشل الخادم في معالجة طلب مساحة العمل.",
    error_unsupported: "هذا العميل لا يدعم عملية مساحة العمل هذه.",
    error_invalid_response: "أعادت البوابة استجابة غير صالحة.",
    error_other: "تعذر إتمام العملية.",
};

const ALL_STRINGS: [WorkbenchStrings; 3] = [STRINGS_ZH, STRINGS_EN, STRINGS_AR];

/// 按当前语言取页面文案。
fn strings(lang: Lang) -> &'static WorkbenchStrings {
    match lang {
        Lang::ZhCn => &ALL_STRINGS[0],
        Lang::EnUs => &ALL_STRINGS[1],
        Lang::Ar => &ALL_STRINGS[2],
    }
}

// ---------------------------------------------------------------------------
// 错误类别
// ---------------------------------------------------------------------------

/// 页面可本地化的错误类别（由客户端错误映射，不保存英文服务端文案）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkbenchError {
    /// 401 / 本地未认证。
    Unauthenticated,
    /// 403：缺少 `chat:read`。
    Forbidden,
    /// 404：文件或目录不存在。
    NotFound,
    /// 400 `invalid_workspace_path`：路径非法或符号链接逃逸。
    InvalidPath,
    /// 413：文件超过读取上限。
    TooLarge,
    /// 415：二进制、非 UTF-8 或非普通文件。
    NotText,
    /// 503 `workspace_unavailable`：部署未配置工作区。
    WorkspaceUnavailable,
    /// 其他 400：查询参数非法。
    BadRequest,
    /// 传输失败（连接/超时等）。
    Transport,
    /// 5xx 或其他服务端失败。
    Server,
    /// 客户端不支持工作区。
    Unsupported,
    /// 2xx 但响应形态不符合契约。
    InvalidResponse,
    /// 其他未归类失败。
    Other,
}

impl WorkbenchError {
    /// 把真实客户端错误归类成页面可本地化的类别。
    pub fn classify(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::HttpStatus { status, code, .. } => match (*status, code.as_deref()) {
                (400, Some("invalid_workspace_path")) => Self::InvalidPath,
                (400, _) => Self::BadRequest,
                (401, _) => Self::Unauthenticated,
                (403, _) => Self::Forbidden,
                (404, _) => Self::NotFound,
                (413, _) => Self::TooLarge,
                (415, _) => Self::NotText,
                (503, Some("workspace_unavailable")) => Self::WorkspaceUnavailable,
                (500..=599, _) => Self::Server,
                _ => Self::Other,
            },
            ClientError::Transport { .. } => Self::Transport,
            ClientError::ResponseTooLarge { .. } => Self::TooLarge,
            ClientError::InvalidResponse(_) => Self::InvalidResponse,
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::Config(_) => Self::Other,
        }
    }

    /// 当前语言下的用户可读说明。
    pub fn message(self, lang: Lang) -> &'static str {
        let s = strings(lang);
        match self {
            Self::Unauthenticated => s.error_unauthenticated,
            Self::Forbidden => s.error_forbidden,
            Self::NotFound => s.error_not_found,
            Self::InvalidPath => s.error_invalid_path,
            Self::TooLarge => s.error_too_large,
            Self::NotText => s.error_not_text,
            Self::WorkspaceUnavailable => s.error_unavailable,
            Self::BadRequest => s.error_bad_request,
            Self::Transport => s.error_transport,
            Self::Server => s.error_server,
            Self::Unsupported => s.error_unsupported,
            Self::InvalidResponse => s.error_invalid_response,
            Self::Other => s.error_other,
        }
    }
}

// ---------------------------------------------------------------------------
// 数据源抽象
// ---------------------------------------------------------------------------

/// 工作区页面依赖的数据源。
///
/// 生产实现是 [`ClientWorkbenchSource`]；测试可用最小 fake 替换，而无需实现完整
/// `ChironClient`。该 trait 不暴露任何本机文件系统能力。
pub trait WorkbenchSource: 'static {
    /// 列出工作区相对目录（根为 `"."`）。
    fn list_workspace<'a>(
        &'a self,
        path: &'a str,
        depth: u32,
        limit: u32,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceTree, ClientError>> + 'a>>;

    /// 读取工作区相对 UTF-8 文本文件。
    fn read_workspace_file<'a>(
        &'a self,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceFile, ClientError>> + 'a>>;

    /// 原子替换一个已存在的 UTF-8 文本文件，并返回服务端重新读取的文件。
    ///
    /// 默认实现如实返回 [`ClientError::Unsupported`]，供只读实现继承；真实生产适配器与
    /// 支持保存的测试实现会覆盖它。
    fn write_workspace_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceFile, ClientError>> + 'a>> {
        let _ = (path, content);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace editing is not supported by this workbench source".to_owned(),
            ))
        })
    }
}

/// 用真实 `ChironClient` 实现 [`WorkbenchSource`] 的适配器。
pub struct ClientWorkbenchSource {
    client: Arc<dyn ChironClient>,
}

impl ClientWorkbenchSource {
    /// 用认证过的客户端构造数据源。
    pub fn new(client: Arc<dyn ChironClient>) -> Self {
        Self { client }
    }
}

impl WorkbenchSource for ClientWorkbenchSource {
    fn list_workspace<'a>(
        &'a self,
        path: &'a str,
        depth: u32,
        limit: u32,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceTree, ClientError>> + 'a>> {
        Box::pin(async move { self.client.list_workspace(path, depth, limit).await })
    }

    fn read_workspace_file<'a>(
        &'a self,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceFile, ClientError>> + 'a>> {
        Box::pin(async move { self.client.read_workspace_file(path).await })
    }

    fn write_workspace_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceFile, ClientError>> + 'a>> {
        Box::pin(async move { self.client.write_workspace_file(path, content).await })
    }
}

// ---------------------------------------------------------------------------
// 纯状态机（可在无窗口环境测试）
// ---------------------------------------------------------------------------

/// 一个目录的加载结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirState {
    /// 请求已发出，等待响应。
    Loading,
    /// 服务端返回的目录列举。
    Ready(WorkspaceTree),
    /// 可本地化的失败原因。
    Failed(WorkbenchError),
}

/// 预览区状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewState {
    /// 尚未选中文件。
    None,
    /// 正在读取选中文件。
    Loading {
        /// 被请求的文件相对路径。
        path: String,
    },
    /// 成功读取的文本文件。
    Ready(WorkspaceFile),
    /// 读取失败。
    Failed {
        /// 被请求的文件相对路径。
        path: String,
        /// 可本地化的失败原因。
        error: WorkbenchError,
    },
}

/// 一次目录请求；`generation` 用于丢弃刷新前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRequest {
    generation: u64,
    directory: String,
    api_path: String,
    depth: u32,
    limit: u32,
}

impl TreeRequest {
    /// 工作区相对目录键；根目录为 `""`。
    pub fn directory(&self) -> &str {
        &self.directory
    }

    /// 发给 API 的路径；根目录为 `"."`。
    pub fn api_path(&self) -> &str {
        &self.api_path
    }

    /// 请求的深度。
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// 请求的条目上限。
    pub fn limit(&self) -> u32 {
        self.limit
    }
}

/// 一次文本预览请求；`generation` 用于丢弃切换文件前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRequest {
    generation: u64,
    path: String,
}

impl PreviewRequest {
    /// 被请求的工作区相对文件路径。
    pub fn path(&self) -> &str {
        &self.path
    }
}

/// 文本编辑/保存状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditState {
    /// 未进入编辑，预览保持只读。
    Closed,
    /// 正在编辑，`content` 是尚未保存的草稿。
    Editing {
        /// 被编辑的工作区相对路径。
        path: String,
        /// 当前草稿内容。
        content: String,
    },
    /// 保存请求已发出，等待真实响应；此时重复保存、取消和切换文件都会被拒绝。
    Saving {
        /// 正在保存的工作区相对路径。
        path: String,
        /// 已提交保存的内容。
        content: String,
    },
    /// 保存失败；草稿保留，可继续修改或再次保存。
    Failed {
        /// 被保存的工作区相对路径。
        path: String,
        /// 失败时保留的草稿内容。
        content: String,
        /// 可本地化的失败原因。
        error: WorkbenchError,
    },
}

/// 一次保存请求；`generation` 用于丢弃取消/刷新前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveRequest {
    generation: u64,
    path: String,
    content: String,
}

impl SaveRequest {
    /// 被保存的工作区相对文件路径。
    pub fn path(&self) -> &str {
        &self.path
    }

    /// 提交保存的完整内容。
    pub fn content(&self) -> &str {
        &self.content
    }
}

/// 只对不超过写入上限的 UTF-8 文本文件开放编辑。
fn can_edit_file(file: &WorkspaceFile) -> bool {
    file.content.len() <= WORKSPACE_WRITE_MAX_BYTES && !file.content.contains('\0')
}

/// Workbench 控制器状态：目录懒加载树 + 选中文件预览 + 编辑/保存状态 + 请求代数守卫。
pub struct WorkbenchState {
    lang: Lang,
    source: Option<Arc<dyn WorkbenchSource>>,
    started: bool,
    tree_generation: u64,
    preview_generation: u64,
    save_generation: u64,
    /// key：`""` 为根，其余为工作区相对目录路径。
    dirs: BTreeMap<String, DirState>,
    expanded: BTreeSet<String>,
    selected: Option<String>,
    preview: PreviewState,
    edit: EditState,
    /// 最近一次成功保存的路径；下一次编辑、取消、切换或刷新时清除。
    save_notice: Option<String>,
}

impl WorkbenchState {
    /// 用语言与可选数据源构造空状态。
    pub fn new(lang: Lang, source: Option<Arc<dyn WorkbenchSource>>) -> Self {
        Self {
            lang,
            source,
            started: false,
            tree_generation: 0,
            preview_generation: 0,
            save_generation: 0,
            dirs: BTreeMap::new(),
            expanded: BTreeSet::new(),
            selected: None,
            preview: PreviewState::None,
            edit: EditState::Closed,
            save_notice: None,
        }
    }

    /// 当前语言。
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// 切换语言；数据与加载状态保持不变，错误文案按新语言显示。
    pub fn set_lang(&mut self, lang: Lang) {
        self.lang = lang;
    }

    /// 是否已注入数据源。
    pub fn has_source(&self) -> bool {
        self.source.is_some()
    }

    /// 数据源（供页面派生异步任务）。
    pub fn source(&self) -> Option<Arc<dyn WorkbenchSource>> {
        self.source.clone()
    }

    /// 页面是否已经触发过首次加载。
    pub fn started(&self) -> bool {
        self.started
    }

    /// 标记首次加载已触发（避免每次渲染重复请求）。
    pub fn mark_started(&mut self) {
        self.started = true;
    }

    /// 某目录当前的加载状态。
    pub fn dir(&self, directory: &str) -> Option<&DirState> {
        self.dirs.get(directory)
    }

    /// 目录是否展开。
    pub fn is_expanded(&self, directory: &str) -> bool {
        self.expanded.contains(directory)
    }

    /// 当前选中的文件相对路径。
    pub fn selected(&self) -> Option<&str> {
        self.selected.as_deref()
    }

    /// 当前预览状态。
    pub fn preview(&self) -> &PreviewState {
        &self.preview
    }

    /// 当前编辑/保存状态。
    pub fn edit_state(&self) -> &EditState {
        &self.edit
    }

    /// 正在编辑或保存中的草稿内容；未处于编辑流程时返回 `None`。
    pub fn edit_content(&self) -> Option<&str> {
        match &self.edit {
            EditState::Editing { content, .. }
            | EditState::Saving { content, .. }
            | EditState::Failed { content, .. } => Some(content),
            EditState::Closed => None,
        }
    }

    /// 是否正在等待保存响应（用于禁用重复保存/取消/切换/刷新）。
    pub fn is_saving(&self) -> bool {
        matches!(self.edit, EditState::Saving { .. })
    }

    /// 当前预览的文本文件是否满足编辑条件（不超过 256 KiB、无 NUL）。
    pub fn can_edit_current(&self) -> bool {
        match &self.preview {
            PreviewState::Ready(file) => can_edit_file(file),
            _ => false,
        }
    }

    /// 最近一次成功保存的工作区相对路径；下一次编辑/取消/切换/刷新时清除。
    pub fn last_saved(&self) -> Option<&str> {
        self.save_notice.as_deref()
    }

    /// 刷新：清空树、展开、选中与预览，并为根目录发出新的加载请求。
    ///
    /// 没有数据源、或当前正在保存时返回 `None` 且不改状态。旧请求的 generation 会因此
    /// 失效；未保存的编辑草稿随刷新丢弃。
    pub fn refresh(&mut self) -> Option<TreeRequest> {
        self.source.as_ref()?;
        if self.is_saving() {
            return None;
        }
        self.tree_generation = self.tree_generation.wrapping_add(1);
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.save_generation = self.save_generation.wrapping_add(1);
        self.dirs.clear();
        self.expanded.clear();
        self.selected = None;
        self.preview = PreviewState::None;
        self.edit = EditState::Closed;
        self.save_notice = None;
        self.dirs.insert(String::new(), DirState::Loading);
        Some(TreeRequest {
            generation: self.tree_generation,
            directory: String::new(),
            api_path: ".".to_owned(),
            depth: WORKSPACE_TREE_DEFAULT_DEPTH,
            limit: WORKSPACE_TREE_DEFAULT_LIMIT,
        })
    }

    /// 展开/折叠目录；需要新请求时返回请求（已加载、正在加载或刚折叠则不请求）。
    pub fn toggle_directory(&mut self, directory: &str) -> Option<TreeRequest> {
        if directory.is_empty() {
            return None;
        }
        if self.expanded.remove(directory) {
            return None;
        }
        self.expanded.insert(directory.to_owned());
        match self.dirs.get(directory) {
            Some(DirState::Ready(_)) | Some(DirState::Loading) => None,
            Some(DirState::Failed(_)) | None => self.request_directory(directory),
        }
    }

    /// 仅当目录处于失败态时重新发起请求（供重试按钮使用）。
    pub fn retry_directory(&mut self, directory: &str) -> Option<TreeRequest> {
        match self.dirs.get(directory) {
            Some(DirState::Failed(_)) => self.request_directory(directory),
            _ => None,
        }
    }

    fn request_directory(&mut self, directory: &str) -> Option<TreeRequest> {
        self.source.as_ref()?;
        self.dirs.insert(directory.to_owned(), DirState::Loading);
        Some(TreeRequest {
            generation: self.tree_generation,
            directory: directory.to_owned(),
            api_path: directory.to_owned(),
            depth: 1,
            limit: WORKSPACE_TREE_DEFAULT_LIMIT,
        })
    }

    /// 选中一个文件并准备预览；已选中且已加载/加载中的同一文件不重复请求。
    ///
    /// 目录与无法识别的条目不会成为预览目标（调用方只对文件/符号链接调用）。保存请求
    /// 进行中拒绝切换；其他情况下切换会丢弃未保存的草稿与保存提示。
    pub fn select_file(&mut self, path: &str) -> Option<PreviewRequest> {
        self.source.as_ref()?;
        if path.is_empty() || self.is_saving() {
            return None;
        }
        let already_loaded = self.selected.as_deref() == Some(path)
            && matches!(
                self.preview,
                PreviewState::Loading { .. } | PreviewState::Ready(_)
            );
        if already_loaded {
            return None;
        }
        self.selected = Some(path.to_owned());
        self.edit = EditState::Closed;
        self.save_notice = None;
        Some(self.load_preview(path))
    }

    /// 仅当预览处于失败态时重新读取同一文件。
    pub fn retry_preview(&mut self) -> Option<PreviewRequest> {
        self.source.as_ref()?;
        if self.is_saving() {
            return None;
        }
        let PreviewState::Failed { path, .. } = &self.preview else {
            return None;
        };
        let path = path.clone();
        Some(self.load_preview(&path))
    }

    fn load_preview(&mut self, path: &str) -> PreviewRequest {
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.preview = PreviewState::Loading {
            path: path.to_owned(),
        };
        PreviewRequest {
            generation: self.preview_generation,
            path: path.to_owned(),
        }
    }

    /// 进入编辑态：只有已加载、不超过 256 KiB 的文本预览才能开始。
    ///
    /// 已在编辑、保存中或失败重试状态时返回 `false`，不会重置当前草稿。
    pub fn begin_edit(&mut self) -> bool {
        if !matches!(self.edit, EditState::Closed) {
            return false;
        }
        let PreviewState::Ready(file) = &self.preview else {
            return false;
        };
        if !can_edit_file(file) {
            return false;
        }
        self.edit = EditState::Editing {
            path: file.path.clone(),
            content: file.content.clone(),
        };
        self.save_notice = None;
        true
    }

    /// 更新草稿；保存中或未进入编辑时忽略并返回 `false`。
    ///
    /// 失败后的第一次编辑会回到 `Editing` 并清除旧错误，草稿不丢失。
    pub fn set_draft(&mut self, content: &str) -> bool {
        let previous = std::mem::replace(&mut self.edit, EditState::Closed);
        match previous {
            EditState::Editing {
                path,
                content: current,
            } => {
                if current == content {
                    self.edit = EditState::Editing {
                        path,
                        content: current,
                    };
                    false
                } else {
                    self.edit = EditState::Editing {
                        path,
                        content: content.to_owned(),
                    };
                    true
                }
            }
            EditState::Failed { path, .. } => {
                self.edit = EditState::Editing {
                    path,
                    content: content.to_owned(),
                };
                true
            }
            other => {
                self.edit = other;
                false
            }
        }
    }

    /// 取消编辑并丢弃草稿；保存中或未进入编辑时返回 `false`。
    pub fn cancel_edit(&mut self) -> bool {
        match self.edit {
            EditState::Editing { .. } | EditState::Failed { .. } => {
                self.edit = EditState::Closed;
                self.save_notice = None;
                true
            }
            EditState::Closed | EditState::Saving { .. } => false,
        }
    }

    /// 开始一次保存并返回请求；保存中重复调用返回 `None`（防重复）。
    ///
    /// 草稿超过写入上限或含 NUL 时不会发出请求，而是转入带本地化错误的 `Failed`。
    pub fn begin_save(&mut self) -> Option<SaveRequest> {
        let (path, content) = match &self.edit {
            EditState::Editing { path, content } | EditState::Failed { path, content, .. } => {
                (path.clone(), content.clone())
            }
            EditState::Closed | EditState::Saving { .. } => return None,
        };
        if self.selected.as_deref() != Some(path.as_str()) {
            return None;
        }
        if content.len() > WORKSPACE_WRITE_MAX_BYTES {
            self.edit = EditState::Failed {
                path,
                content,
                error: WorkbenchError::TooLarge,
            };
            return None;
        }
        if content.contains('\0') {
            self.edit = EditState::Failed {
                path,
                content,
                error: WorkbenchError::NotText,
            };
            return None;
        }
        self.save_generation = self.save_generation.wrapping_add(1);
        self.edit = EditState::Saving {
            path: path.clone(),
            content: content.clone(),
        };
        Some(SaveRequest {
            generation: self.save_generation,
            path,
            content,
        })
    }

    /// 应用保存结果；请求代数过期、状态/路径/内容不符时丢弃并返回 `false`。
    ///
    /// 成功时使用服务端返回的（保存后重新读取的）真实文件替换预览，并关闭编辑态；
    /// 失败时保留草稿与错误，供用户修改或重试。
    pub fn apply_save(
        &mut self,
        request: &SaveRequest,
        result: Result<WorkspaceFile, ClientError>,
    ) -> bool {
        if request.generation != self.save_generation {
            return false;
        }
        let EditState::Saving { path, content } = &self.edit else {
            return false;
        };
        if path != &request.path || content != &request.content {
            return false;
        }
        match result {
            Ok(file) => {
                if file.path != request.path {
                    self.edit = EditState::Failed {
                        path: request.path.clone(),
                        content: request.content.clone(),
                        error: WorkbenchError::InvalidResponse,
                    };
                    return true;
                }
                self.edit = EditState::Closed;
                self.save_notice = Some(request.path.clone());
                self.selected = Some(request.path.clone());
                self.preview = PreviewState::Ready(file);
                // 任何更早发出的预览响应都不能覆盖刚保存的真实内容。
                self.preview_generation = self.preview_generation.wrapping_add(1);
            }
            Err(error) => {
                self.edit = EditState::Failed {
                    path: request.path.clone(),
                    content: request.content.clone(),
                    error: WorkbenchError::classify(&error),
                };
            }
        }
        true
    }

    /// 应用目录请求结果；generation 与当前刷新代数不符时丢弃并返回 `false`。
    pub fn apply_tree(
        &mut self,
        request: &TreeRequest,
        result: Result<WorkspaceTree, ClientError>,
    ) -> bool {
        if request.generation != self.tree_generation {
            return false;
        }
        let state = match result {
            Ok(tree) => DirState::Ready(tree),
            Err(error) => DirState::Failed(WorkbenchError::classify(&error)),
        };
        self.dirs.insert(request.directory.clone(), state);
        true
    }

    /// 应用预览结果；请求代数过期或选中项已变化时丢弃并返回 `false`。
    pub fn apply_preview(
        &mut self,
        request: &PreviewRequest,
        result: Result<WorkspaceFile, ClientError>,
    ) -> bool {
        if request.generation != self.preview_generation {
            return false;
        }
        if self.selected.as_deref() != Some(request.path.as_str()) {
            return false;
        }
        self.preview = match result {
            Ok(file) => PreviewState::Ready(file),
            Err(error) => PreviewState::Failed {
                path: request.path.clone(),
                error: WorkbenchError::classify(&error),
            },
        };
        true
    }
}

// ---------------------------------------------------------------------------
// GPUI 页面实体
// ---------------------------------------------------------------------------

/// 自包含的 Workbench 页面实体（`Entity<WorkbenchPage>`）。
///
/// 不读取 `AppShell` 私有字段；由 Shell 用真实 `Arc<dyn ChironClient>`、当前 `DshTheme`
/// 与 `Lang` 构造，并在主题/语言变化时调用 [`WorkbenchPage::set_theme`] /
/// [`WorkbenchPage::set_lang`] 传播。
pub struct WorkbenchPage {
    state: WorkbenchState,
    palette: DshPalette,
    editor: Option<Entity<TextareaState>>,
    _editor_subscription: Option<Subscription>,
}

impl WorkbenchPage {
    /// 用可选的真实客户端、当前 DSH 主题与语言构造页面数据。
    ///
    /// `client` 为 `None` 时页面显示“未连接”说明且不发出请求。
    pub fn new(client: Option<Arc<dyn ChironClient>>, theme: DshTheme, lang: Lang) -> Self {
        let source: Option<Arc<dyn WorkbenchSource>> = client
            .map(|client| Arc::new(ClientWorkbenchSource::new(client)) as Arc<dyn WorkbenchSource>);
        Self {
            state: WorkbenchState::new(lang, source),
            palette: theme.palette,
            editor: None,
            _editor_subscription: None,
        }
    }

    /// 用自定义数据源与调色板构造（测试或嵌入方使用）。
    pub fn with_source(
        source: Option<Arc<dyn WorkbenchSource>>,
        palette: DshPalette,
        lang: Lang,
    ) -> Self {
        Self {
            state: WorkbenchState::new(lang, source),
            palette,
            editor: None,
            _editor_subscription: None,
        }
    }

    /// 只读访问控制器状态（供 Shell/测试观察）。
    pub fn state(&self) -> &WorkbenchState {
        &self.state
    }

    /// 当前调色板。
    pub fn palette(&self) -> DshPalette {
        self.palette
    }

    /// 传播 DSH 主题变化（只换色，不重置数据）。
    pub fn set_theme(&mut self, theme: DshTheme) {
        self.palette = theme.palette;
    }

    /// 传播语言变化（只换文案，不重置数据）。
    pub fn set_lang(&mut self, lang: Lang) {
        self.state.set_lang(lang);
    }

    /// 替换客户端数据源（登录/登出或切换网关时调用）；相同数据源指针不会重置状态。
    pub fn set_client(&mut self, client: Option<Arc<dyn ChironClient>>) {
        let source: Option<Arc<dyn WorkbenchSource>> = client
            .map(|client| Arc::new(ClientWorkbenchSource::new(client)) as Arc<dyn WorkbenchSource>);
        let same = match (&self.state.source, &source) {
            (Some(current), Some(next)) => Arc::ptr_eq(current, next),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.state = WorkbenchState::new(self.state.lang(), source);
        }
    }

    /// 外部触发的刷新（仍保持真实网关读取；未登录时无可刷新内容）。
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if self.state.source().is_none() {
            return;
        }
        self.state.mark_started();
        if let Some(request) = self.state.refresh() {
            self.spawn_tree(request, cx);
            cx.notify();
        }
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = self.state.refresh() {
            self.spawn_tree(request, cx);
        }
    }

    fn spawn_tree(&mut self, request: TreeRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source
                .list_workspace(&request.api_path, request.depth, request.limit)
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.state.apply_tree(&request, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn spawn_preview(&mut self, request: PreviewRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.read_workspace_file(&request.path).await;
            let _ = this.update(cx, |page, cx| {
                if page.state.apply_preview(&request, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn spawn_save(&mut self, request: SaveRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source
                .write_workspace_file(&request.path, &request.content)
                .await;
            let _ = this.update(cx, |page, cx| {
                if page.state.apply_save(&request, result) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 懒创建真实多行输入状态，并把文本变化同步进控制器草稿。
    fn ensure_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.is_some() {
            return;
        }
        let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(12, 24));
        let subscription = cx.subscribe(
            &input,
            |this: &mut WorkbenchPage, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = state.read(cx).value().to_string();
                    if this.state.set_draft(&value) {
                        cx.notify();
                    }
                }
            },
        );
        self.editor = Some(input);
        self._editor_subscription = Some(subscription);
    }

    fn on_edit_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.state.begin_edit() {
            return;
        }
        self.ensure_editor(window, cx);
        let content = self.state.edit_content().unwrap_or_default().to_owned();
        if let Some(editor) = &self.editor {
            editor.update(cx, |state, cx| {
                state.set_value(content, window, cx);
                state.focus(window, cx);
            });
        }
        cx.notify();
    }

    fn on_cancel_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.state.cancel_edit() {
            cx.notify();
        }
    }

    fn on_save_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        // 以真实 Textarea 当前值为准，避免输入事件尚未同步时保存旧草稿。
        let value = self
            .editor
            .as_ref()
            .map(|editor| editor.read(cx).value().to_string());
        if let Some(value) = value {
            self.state.set_draft(&value);
        }
        if let Some(request) = self.state.begin_save() {
            self.spawn_save(request, cx);
        }
        cx.notify();
    }

    fn on_row_click(&mut self, path: &str, directory: bool, cx: &mut Context<Self>) {
        if directory {
            let request = self.state.toggle_directory(path);
            if let Some(request) = request {
                self.spawn_tree(request, cx);
            }
            cx.notify();
        } else if let Some(request) = self.state.select_file(path) {
            self.spawn_preview(request, cx);
            cx.notify();
        }
    }

    fn on_retry_directory(&mut self, directory: &str, cx: &mut Context<Self>) {
        if let Some(request) = self.state.retry_directory(directory) {
            self.spawn_tree(request, cx);
            cx.notify();
        }
    }

    fn on_retry_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = self.state.retry_preview() {
            self.spawn_preview(request, cx);
            cx.notify();
        }
    }

    // ----- 渲染 ---------------------------------------------------------

    fn header(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let status = match self.state.edit_state() {
            EditState::Saving { .. } => s.saving,
            EditState::Editing { .. } | EditState::Failed { .. } => s.editing,
            EditState::Closed if self.state.can_edit_current() => s.editable,
            EditState::Closed => s.read_only,
        };
        div()
            .id("workbench-header")
            .flex_row_dir(cx)
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .gap(px(16.0))
            .px(px(20.0))
            .py(px(12.0))
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(2.0))
                    .child(
                        div()
                            .flex_row_dir(cx)
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(
                                div().flex_none().child(
                                    Icon::new(IconKind::FolderOpen)
                                        .size(18.0)
                                        .color(color(palette.label.secondary)),
                                ),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_TITLE_M,
                                )
                                .child(s.title),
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
                        .child(s.subtitle),
                    ),
            )
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .flex_none()
                    .child(
                        div()
                            .h(px(24.0))
                            .px(px(10.0))
                            .flex()
                            .items_center()
                            .rounded(px(DSH_RADIUS_MD))
                            .bg(color(palette.bg.layer_2))
                            .child(
                                apply_type(
                                    div().text_color(color(palette.label.secondary)),
                                    DSH_TYPE_MICRO_STRONG,
                                )
                                .child(status),
                            ),
                    )
                    .child(
                        Button::ghost("workbench-refresh", palette)
                            .label(s.refresh)
                            .icon(IconKind::Refresh)
                            .size(ButtonSize::Sm)
                            .disabled(!self.state.has_source() || self.state.is_saving())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.reload(cx))),
                    ),
            )
            .into_any_element()
    }

    fn body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let narrow = window.viewport_size().width.as_f32() < NARROW_LAYOUT_WIDTH;
        let tree = self.tree_pane(window, cx);
        let preview = self.preview_pane(window, cx);
        if narrow {
            div()
                .id("workbench-body")
                .v_flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .gap(px(12.0))
                .p(px(16.0))
                .child(
                    div()
                        .v_flex()
                        .w_full()
                        .h(px(NARROW_TREE_HEIGHT))
                        .min_h_0()
                        .child(tree),
                )
                .child(div().v_flex().flex_1().min_h_0().w_full().child(preview))
                .into_any_element()
        } else {
            div()
                .id("workbench-body")
                .flex_row_dir(cx)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .gap(px(12.0))
                .p(px(16.0))
                .child(
                    div()
                        .v_flex()
                        .w(px(TREE_PANE_WIDTH))
                        .flex_none()
                        .h_full()
                        .min_h_0()
                        .child(tree),
                )
                .child(
                    div()
                        .v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .min_h_0()
                        .child(preview),
                )
                .into_any_element()
        }
    }

    fn tree_pane(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.state.has_source() {
            self.collect_dir_rows("", 0, &mut rows, window, cx);
        } else {
            rows.push(note_row(palette, s.not_connected, 0, false));
            rows.push(note_row(palette, s.not_connected_hint, 0, false));
        }
        div()
            .id("workbench-tree-pane")
            .accessibility_id("workbench.tree")
            .v_flex()
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .w_full()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(0.5))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .overflow_hidden()
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px(px(14.0))
                    .py(px(9.0))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(s.files),
                    ),
            )
            .child(
                div()
                    .id("workbench-tree-scroll")
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .p(px(6.0))
                    .children(rows),
            )
            .child(
                div().w_full().min_w_0().px(px(14.0)).py(px(8.0)).child(
                    apply_type(
                        div()
                            .whitespace_normal()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(s.later_hint),
                ),
            )
            .into_any_element()
    }

    fn collect_dir_rows(
        &self,
        directory: &str,
        depth: usize,
        rows: &mut Vec<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let Some(state) = self.state.dir(directory) else {
            rows.push(note_row(palette, s.loading, depth, false));
            return;
        };
        match state {
            DirState::Loading => {
                rows.push(note_row(palette, s.loading, depth, false));
            }
            DirState::Failed(error) => {
                rows.push(note_row(
                    palette,
                    error.message(self.state.lang()),
                    depth,
                    true,
                ));
                if directory.is_empty() {
                    rows.push(self.refresh_retry_row(cx));
                } else {
                    rows.push(self.directory_retry_row(directory, depth, cx));
                }
            }
            DirState::Ready(tree) => {
                if tree.entries.is_empty() {
                    rows.push(note_row(
                        palette,
                        if directory.is_empty() {
                            s.empty_workspace
                        } else {
                            s.empty_folder
                        },
                        depth,
                        false,
                    ));
                }
                for entry in &tree.entries {
                    let expanded = entry.kind == WorkspaceEntryKind::Directory
                        && self.state.is_expanded(&entry.path);
                    rows.push(self.entry_row(entry, depth, expanded, window, cx));
                    if expanded {
                        self.collect_dir_rows(&entry.path, depth + 1, rows, window, cx);
                    }
                }
                if tree.truncated {
                    rows.push(note_row(palette, s.truncated, depth, false));
                }
            }
        }
    }

    fn refresh_retry_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        div()
            .w_full()
            .min_w_0()
            .pl(px(28.0))
            .pr(px(8.0))
            .pb(px(4.0))
            .child(
                Button::ghost("workbench-refresh-retry", palette)
                    .label(s.retry)
                    .icon(IconKind::Refresh)
                    .size(ButtonSize::Sm)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.reload(cx))),
            )
            .into_any_element()
    }

    fn directory_retry_row(
        &self,
        directory: &str,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let owned = directory.to_owned();
        div()
            .w_full()
            .min_w_0()
            .pl(px(6.0 + depth as f32 * ROW_INDENT + 22.0))
            .pr(px(8.0))
            .pb(px(4.0))
            .child(
                Button::ghost(format!("workbench-retry:{directory}"), palette)
                    .label(s.retry)
                    .icon(IconKind::Refresh)
                    .size(ButtonSize::Sm)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.on_retry_directory(&owned, cx);
                    })),
            )
            .into_any_element()
    }

    fn entry_row(
        &self,
        entry: &WorkspaceEntry,
        depth: usize,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let is_dir = entry.kind == WorkspaceEntryKind::Directory;
        let interactive = matches!(
            entry.kind,
            WorkspaceEntryKind::Directory | WorkspaceEntryKind::File | WorkspaceEntryKind::Symlink
        );
        let selected = self.state.selected() == Some(entry.path.as_str());
        let focus = keyed_focus_handle(window, cx, focus_key("workbench-row", &entry.path));
        let hover = palette.interactive.hover;
        let active = palette.interactive.active;
        let focus_color = color(palette.state.business_primary);
        let kind_label = match entry.kind {
            WorkspaceEntryKind::Directory => s.folder,
            WorkspaceEntryKind::File => s.file,
            WorkspaceEntryKind::Symlink => s.link,
            WorkspaceEntryKind::Other => s.other,
        };
        let icon_kind = match entry.kind {
            WorkspaceEntryKind::Directory if expanded => IconKind::FolderOpen,
            WorkspaceEntryKind::Directory => IconKind::Folder,
            WorkspaceEntryKind::File => IconKind::FileText,
            WorkspaceEntryKind::Symlink => IconKind::Link,
            WorkspaceEntryKind::Other => IconKind::File,
        };
        let chevron = if is_dir {
            let kind = if expanded {
                IconKind::ChevronDown
            } else if lang.is_rtl() {
                IconKind::ChevronLeft
            } else {
                IconKind::ChevronRight
            };
            Some(
                Icon::new(kind)
                    .size(14.0)
                    .color(color(palette.label.tertiary)),
            )
        } else {
            None
        };

        let mut row = div()
            .id(format!("workbench-row:{}", entry.path))
            .accessibility_id(format!("workbench.row.{}", entry.path))
            .aria_label(format!("{} {}", entry.name, kind_label))
            .role(if interactive {
                Role::Button
            } else {
                Role::ListItem
            })
            .flex_row_dir(cx)
            .items_center()
            .w_full()
            .min_w_0()
            .h(px(ROW_HEIGHT))
            .pl(px(6.0 + depth as f32 * ROW_INDENT))
            .pr(px(8.0))
            .gap(px(4.0))
            .rounded(px(DSH_RADIUS_MD))
            .when(selected, |this| {
                this.bg(color(palette.interactive.selected_fill))
            })
            .child(
                div()
                    .w(px(16.0))
                    .h(px(16.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when_some(chevron, |this, icon| this.child(icon)),
            )
            .child(
                div()
                    .flex_none()
                    .child(Icon::new(icon_kind).size(16.0).color(color(if is_dir {
                        palette.label.secondary
                    } else {
                        palette.label.primary
                    }))),
            )
            .child(
                apply_type(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .text_color(color(palette.label.primary)),
                    if is_dir {
                        DSH_TYPE_CONTROL_STRONG
                    } else {
                        DSH_TYPE_CONTROL
                    },
                )
                .child(entry.name.clone()),
            )
            .when_some(entry.size, |this, size| {
                this.child(
                    apply_type(
                        div().flex_none().text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(format_bytes(size)),
                )
            });
        if interactive {
            let path = entry.path.clone();
            row = row
                .tab_index(0)
                .cursor_pointer()
                .track_focus(&focus)
                .hover(move |style| style.bg(color(hover)))
                .active(move |style| style.bg(color(active)))
                .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.on_row_click(&path, is_dir, cx);
                }));
        }
        row.into_any_element()
    }

    fn preview_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let editing = matches!(
            self.state.edit_state(),
            EditState::Editing { .. } | EditState::Saving { .. } | EditState::Failed { .. }
        );
        let content: AnyElement =
            if editing && matches!(self.state.preview(), PreviewState::Ready(_)) {
                self.editor_pane(window, cx)
            } else {
                match self.state.preview() {
                    PreviewState::None => self.preview_empty(palette, s),
                    PreviewState::Loading { path } => div()
                        .v_flex()
                        .flex_1()
                        .min_h_0()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .p(px(24.0))
                        .child(
                            apply_type(
                                div().text_color(color(palette.label.secondary)),
                                DSH_TYPE_SMALL,
                            )
                            .child(s.loading),
                        )
                        .child(
                            apply_type(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(color(palette.label.tertiary)),
                                DSH_TYPE_MICRO,
                            )
                            .child(path.clone()),
                        )
                        .into_any_element(),
                    PreviewState::Failed { path, error } => {
                        let path = path.clone();
                        div()
                            .v_flex()
                            .flex_1()
                            .min_h_0()
                            .items_center()
                            .justify_center()
                            .gap(px(8.0))
                            .p(px(24.0))
                            .child(
                                Icon::new(IconKind::CircleAlert)
                                    .size(22.0)
                                    .color(color(palette.accessible.error)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .text_center()
                                        .whitespace_normal()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(error.message(lang)),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_MICRO,
                                )
                                .child(path),
                            )
                            .child(
                                Button::outline("workbench-preview-retry", palette)
                                    .label(s.retry)
                                    .icon(IconKind::Refresh)
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.on_retry_preview(cx)
                                    })),
                            )
                            .into_any_element()
                    }
                    PreviewState::Ready(file) => {
                        let file = file.clone();
                        self.preview_file(palette, s, &file, window, cx)
                    }
                }
            };
        div()
            .id("workbench-preview-pane")
            .accessibility_id("workbench.preview")
            .v_flex()
            .flex_1()
            .h_full()
            .min_h_0()
            .min_w_0()
            .w_full()
            .rounded(px(DSH_RADIUS_XL))
            .border(px(0.5))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_1))
            .overflow_hidden()
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px(px(14.0))
                    .py(px(9.0))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(s.preview),
                    ),
            )
            .child(
                div()
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .w_full()
                    .p(px(14.0))
                    .child(content),
            )
            .into_any_element()
    }

    fn preview_empty(&self, palette: DshPalette, s: &'static WorkbenchStrings) -> AnyElement {
        let connected = self.state.has_source();
        div()
            .v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .p(px(24.0))
            .child(
                div()
                    .size(px(40.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(DSH_RADIUS_LG))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        Icon::new(if connected {
                            IconKind::FileText
                        } else {
                            IconKind::Info
                        })
                        .size(20.0)
                        .color(color(palette.label.secondary)),
                    ),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.primary)),
                    DSH_TYPE_CONTROL_STRONG,
                )
                .child(if connected {
                    s.select_file
                } else {
                    s.not_connected
                }),
            )
            .child(
                apply_type(
                    div()
                        .text_center()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(if connected {
                    s.select_hint
                } else {
                    s.not_connected_hint
                }),
            )
            .into_any_element()
    }

    fn editor_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let (path, content, saving, error) = match self.state.edit_state() {
            EditState::Editing { path, content } => (path.clone(), content.clone(), false, None),
            EditState::Saving { path, content } => (path.clone(), content.clone(), true, None),
            EditState::Failed {
                path,
                content,
                error,
            } => (path.clone(), content.clone(), false, Some(*error)),
            EditState::Closed => return self.preview_empty(palette, s),
        };
        let created = self.editor.is_none();
        self.ensure_editor(window, cx);
        if created && let Some(editor) = &self.editor {
            let value = content.clone();
            editor.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        let name = path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(path.as_str())
            .to_owned();
        let max_height = (window.viewport_size().height.as_f32() - 260.0).clamp(160.0, 1600.0);
        div()
            .id("workbench-editor")
            .v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .gap(px(10.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        div().flex_none().child(
                            Icon::new(IconKind::FileText)
                                .size(16.0)
                                .color(color(palette.label.secondary)),
                        ),
                    )
                    .child(
                        div()
                            .v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(name),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_MICRO,
                                )
                                .child(path.clone()),
                            ),
                    )
                    .child(
                        apply_type(
                            div().flex_none().text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format_bytes(content.len() as u64)),
                    )
                    .child(
                        Button::primary("workbench-save", palette)
                            .label(if saving { s.saving } else { s.save })
                            .icon(IconKind::Check)
                            .size(ButtonSize::Sm)
                            .disabled(saving)
                            .accessibility_id("workbench.save")
                            .on_click(cx.listener(Self::on_save_click)),
                    )
                    .child(
                        Button::ghost("workbench-cancel", palette)
                            .label(s.cancel)
                            .size(ButtonSize::Sm)
                            .disabled(saving)
                            .accessibility_id("workbench.cancel")
                            .on_click(cx.listener(Self::on_cancel_click)),
                    ),
            )
            .when_some(error, |this, error| {
                this.child(
                    div().id("workbench-save-error").w_full().min_w_0().child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.error)),
                            DSH_TYPE_SMALL,
                        )
                        .child(error.message(lang)),
                    ),
                )
            })
            .when_some(self.editor.as_ref(), |this, editor| {
                this.child(
                    TextareaField::new(editor, palette)
                        .min_height(max_height)
                        .disabled(saving)
                        .aria_label(s.edit)
                        .accessibility_id("workbench.editor"),
                )
            })
            .into_any_element()
    }

    fn preview_file(
        &mut self,
        palette: DshPalette,
        s: &'static WorkbenchStrings,
        file: &WorkspaceFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = file
            .path
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty())
            .unwrap_or(file.path.as_str())
            .to_owned();
        // 代码块自身在 max_height 内滚动；让高度跟随窗口，窄窗口也不会把页面撑破。
        let max_height = (window.viewport_size().height.as_f32() - 260.0).clamp(160.0, 1600.0);
        let code = CodeBlock::new("workbench-code", palette, file.content.clone())
            .language(s.text)
            .copy_label(s.copy)
            .max_height(max_height)
            .wrap(true);
        let editable = can_edit_file(file);
        let saved = self.state.last_saved() == Some(file.path.as_str());
        let edit_button = editable.then(|| {
            Button::outline("workbench-edit", palette)
                .label(s.edit)
                .size(ButtonSize::Sm)
                .accessibility_id("workbench.edit")
                .on_click(cx.listener(Self::on_edit_click))
                .into_any_element()
        });
        div()
            .v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .gap(px(10.0))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(8.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        div().flex_none().child(
                            Icon::new(IconKind::FileText)
                                .size(16.0)
                                .color(color(palette.label.secondary)),
                        ),
                    )
                    .child(
                        div()
                            .v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.primary)),
                                    DSH_TYPE_CONTROL_STRONG,
                                )
                                .child(name),
                            )
                            .child(
                                apply_type(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_MICRO,
                                )
                                .child(file.path.clone()),
                            ),
                    )
                    .child(
                        apply_type(
                            div().flex_none().text_color(color(palette.label.secondary)),
                            DSH_TYPE_MICRO,
                        )
                        .child(format_bytes(file.bytes as u64)),
                    )
                    .when(saved, |this| {
                        this.child(
                            apply_type(
                                div()
                                    .flex_none()
                                    .text_color(color(palette.accessible.success)),
                                DSH_TYPE_MICRO_STRONG,
                            )
                            .child(s.saved),
                        )
                    })
                    .when_some(edit_button, |this, button| this.child(button)),
            )
            .when(!editable, |this| {
                this.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(s.edit_limit_hint),
                )
            })
            .child(div().flex_1().min_h_0().min_w_0().w_full().child(code))
            .into_any_element()
    }
}

impl Render for WorkbenchPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.state.has_source() && !self.state.started() {
            self.state.mark_started();
            self.start_refresh(cx);
        }
        let palette = self.palette;
        div()
            .id("workbench-page")
            .accessibility_id("workbench-page")
            .v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(color(palette.bg.base))
            .text_color(color(palette.label.primary))
            .child(self.header(cx))
            .child(self.body(&mut *window, cx))
    }
}

// ---------------------------------------------------------------------------
// 纯函数辅助
// ---------------------------------------------------------------------------

/// 把字节数格式化为一行短文本（B / KB / MB / GB）。
///
/// 单位是国际通用写法，不随语言改变；文件大小来自服务端真实列举/读取结果。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn note_row(palette: DshPalette, text: &'static str, depth: usize, error: bool) -> AnyElement {
    let tone = if error {
        palette.accessible.error
    } else {
        palette.label.tertiary
    };
    div()
        .w_full()
        .min_w_0()
        .pl(px(6.0 + depth as f32 * ROW_INDENT + 22.0))
        .pr(px(8.0))
        .py(px(4.0))
        .child(
            apply_type(
                div().min_w_0().whitespace_normal().text_color(color(tone)),
                DSH_TYPE_SMALL,
            )
            .child(text),
        )
        .into_any_element()
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::{Arc, Mutex};
    use std::task::{Context as TaskContext, Poll, Waker};

    use chiron_client::{
        ChironClient, ClientError, WORKSPACE_WRITE_MAX_BYTES, WorkspaceEntry, WorkspaceEntryKind,
        WorkspaceFile, WorkspaceTree,
    };

    use super::{
        DirState, EditState, PreviewRequest, PreviewState, WorkbenchError, WorkbenchPage,
        WorkbenchSource, WorkbenchState, format_bytes, strings,
    };
    use crate::dsh_theme::{DSH_DARK, DSH_LIGHT};
    use crate::i18n::Lang;

    type SourceFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + 'a>>;

    #[derive(Clone)]
    struct FakeSource {
        shared: Arc<Mutex<FakeShared>>,
    }

    struct FakeShared {
        tree: Result<WorkspaceTree, ClientError>,
        file: Result<WorkspaceFile, ClientError>,
        write: Result<WorkspaceFile, ClientError>,
        tree_calls: Vec<(String, u32, u32)>,
        file_calls: Vec<String>,
        write_calls: Vec<(String, String)>,
    }

    impl FakeSource {
        fn new(
            tree: Result<WorkspaceTree, ClientError>,
            file: Result<WorkspaceFile, ClientError>,
        ) -> Self {
            Self {
                shared: Arc::new(Mutex::new(FakeShared {
                    tree,
                    file,
                    write: Err(ClientError::Unsupported(
                        "workspace editing is not configured for this fake".to_owned(),
                    )),
                    tree_calls: Vec::new(),
                    file_calls: Vec::new(),
                    write_calls: Vec::new(),
                })),
            }
        }

        fn shared(&self) -> std::sync::MutexGuard<'_, FakeShared> {
            self.shared.lock().expect("fake source lock")
        }

        fn tree_calls(&self) -> Vec<(String, u32, u32)> {
            self.shared().tree_calls.clone()
        }

        fn file_calls(&self) -> Vec<String> {
            self.shared().file_calls.clone()
        }

        fn set_write(&self, result: Result<WorkspaceFile, ClientError>) {
            self.shared().write = result;
        }

        fn write_calls(&self) -> Vec<(String, String)> {
            self.shared().write_calls.clone()
        }
    }

    impl WorkbenchSource for FakeSource {
        fn list_workspace<'a>(
            &'a self,
            path: &'a str,
            depth: u32,
            limit: u32,
        ) -> SourceFuture<'a, Result<WorkspaceTree, ClientError>> {
            let mut shared = self.shared();
            shared.tree_calls.push((path.to_owned(), depth, limit));
            let result = match (&shared.tree, path) {
                (Ok(_), "src") => Ok(src_tree()),
                (tree, _) => tree.clone(),
            };
            Box::pin(async move { result })
        }

        fn read_workspace_file<'a>(
            &'a self,
            path: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceFile, ClientError>> {
            let mut shared = self.shared();
            shared.file_calls.push(path.to_owned());
            let result = shared.file.clone();
            Box::pin(async move { result })
        }

        fn write_workspace_file<'a>(
            &'a self,
            path: &'a str,
            content: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceFile, ClientError>> {
            let mut shared = self.shared();
            shared
                .write_calls
                .push((path.to_owned(), content.to_owned()));
            let result = shared.write.clone();
            Box::pin(async move { result })
        }
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::noop();
        let mut context = TaskContext::from_waker(waker);
        let mut future = pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    fn entry(
        name: &str,
        path: &str,
        kind: WorkspaceEntryKind,
        size: Option<u64>,
    ) -> WorkspaceEntry {
        WorkspaceEntry {
            name: name.to_owned(),
            path: path.to_owned(),
            kind,
            size,
        }
    }

    fn root_tree() -> WorkspaceTree {
        WorkspaceTree {
            path: ".".to_owned(),
            depth: 1,
            limit: 100,
            entries: vec![
                entry("README.md", "README.md", WorkspaceEntryKind::File, Some(9)),
                entry("src", "src", WorkspaceEntryKind::Directory, None),
            ],
            truncated: true,
        }
    }

    fn src_tree() -> WorkspaceTree {
        WorkspaceTree {
            path: "src".to_owned(),
            depth: 1,
            limit: 100,
            entries: vec![entry(
                "main.rs",
                "src/main.rs",
                WorkspaceEntryKind::File,
                Some(13),
            )],
            truncated: false,
        }
    }

    fn workspace_file(path: &str, content: &str) -> WorkspaceFile {
        WorkspaceFile {
            path: path.to_owned(),
            content: content.to_owned(),
            bytes: content.len(),
            limit: 512 * 1024,
        }
    }

    fn http_error(status: u16, code: &str) -> ClientError {
        ClientError::HttpStatus {
            status,
            code: Some(code.to_owned()),
            message: None,
        }
    }

    #[test]
    fn page_without_a_client_is_explicitly_disconnected_and_tracks_theme_and_language() {
        let mut page = WorkbenchPage::new(None, DSH_LIGHT, Lang::ZhCn);
        assert!(!page.state().has_source());
        assert!(!page.state().started());
        assert!(page.state.refresh().is_none(), "no source, no request");
        let mut state = WorkbenchState::new(Lang::EnUs, None);
        assert!(state.refresh().is_none());
        assert!(state.dir("").is_none());
        assert!(state.preview() == &PreviewState::None);
        state.mark_started();

        page.set_theme(DSH_DARK);
        assert_eq!(page.palette(), DSH_DARK.palette);
        page.set_lang(Lang::Ar);
        assert_eq!(page.state().lang(), Lang::Ar);

        assert_eq!(strings(Lang::ZhCn).title, "工作台");
        assert_eq!(strings(Lang::EnUs).title, "Workbench");
        assert_eq!(strings(Lang::Ar).title, "مساحة العمل");
    }

    #[test]
    fn tree_expand_select_preview_and_stale_responses_follow_real_requests() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        state.mark_started();

        // 首次加载：根目录请求默认深度/上限，状态为 Loading。
        let root_request = state.refresh().expect("root request");
        assert_eq!(root_request.directory(), "");
        assert_eq!(root_request.api_path(), ".");
        assert_eq!(root_request.depth(), 1);
        assert_eq!(root_request.limit(), 100);
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert_eq!(state.preview(), &PreviewState::None);

        let result = block_on(source.list_workspace(".", 1, 100));
        assert!(state.apply_tree(&root_request, result));
        let DirState::Ready(tree) = state.dir("").expect("root state") else {
            panic!("root must be ready");
        };
        assert!(
            tree.truncated,
            "truncation hint comes from the server response"
        );
        assert_eq!(tree.entries[1].kind, WorkspaceEntryKind::Directory);

        // 新一次刷新会淘汰旧 generation；旧响应不得覆盖新状态。
        let stale_root = root_request.clone();
        let root_request = state.refresh().expect("second root request");
        assert!(
            !state.apply_tree(&stale_root, Ok(root_tree())),
            "stale root response"
        );
        assert_eq!(state.dir(""), Some(&DirState::Loading));

        // 真实的子目录懒加载：展开→请求→应用；折叠后再次展开不再请求。
        let src_request = state.toggle_directory("src").expect("expand request");
        assert!(state.is_expanded("src"));
        assert_eq!(src_request.api_path(), "src");
        assert_eq!(src_request.depth(), 1);
        assert_eq!(state.dir("src"), Some(&DirState::Loading));
        assert!(
            state.toggle_directory("src").is_none(),
            "collapse changes no request"
        );
        assert!(!state.is_expanded("src"));
        assert!(
            state.toggle_directory("src").is_none(),
            "expanding while the request is in flight must not duplicate it"
        );
        assert!(state.is_expanded("src"));
        let result = block_on(source.list_workspace("src", 1, 100));
        assert!(state.apply_tree(&src_request, result));
        assert!(matches!(state.dir("src"), Some(DirState::Ready(_))));
        assert!(state.toggle_directory("src").is_none(), "collapse");
        assert!(
            state.toggle_directory("src").is_none(),
            "re-expanding a loaded directory reuses its entries"
        );
        assert!(state.is_expanded("src"));
        assert!(matches!(state.dir("src"), Some(DirState::Ready(_))));

        // 选中文件→预览请求→应用；同一文件已加载时不重复请求。
        let readme_request = state.select_file("README.md").expect("preview request");
        assert_eq!(state.selected(), Some("README.md"));
        assert_eq!(
            state.preview(),
            &PreviewState::Loading {
                path: "README.md".to_owned()
            }
        );
        assert!(state.select_file("README.md").is_none());
        let result = block_on(source.read_workspace_file("README.md"));
        assert!(state.apply_preview(&readme_request, result));
        let PreviewState::Ready(file) = state.preview() else {
            panic!("preview must be ready");
        };
        assert_eq!(file.content, "# Chiron\n");

        // 切换选中文件会提升 generation；旧预览响应必须被丢弃。
        let stale_preview = readme_request.clone();
        let main_request = state.select_file("src/main.rs").expect("second preview");
        assert_eq!(state.selected(), Some("src/main.rs"));
        assert_eq!(
            state.preview(),
            &PreviewState::Loading {
                path: "src/main.rs".to_owned()
            }
        );
        assert!(
            !state.apply_preview(&stale_preview, Ok(workspace_file("README.md", "stale"))),
            "stale preview response"
        );
        assert_eq!(state.selected(), Some("src/main.rs"));

        // 刷新清空展开/选中/预览，并让所有旧请求失效。
        let root_request_again = state.refresh().expect("refresh");
        assert!(!state.is_expanded("src"));
        assert_eq!(state.selected(), None);
        assert_eq!(state.preview(), &PreviewState::None);
        assert!(!state.apply_preview(
            &main_request,
            Ok(workspace_file("src/main.rs", "fn main() {}"))
        ));
        assert!(!state.apply_tree(&root_request, Ok(root_tree())));
        assert!(state.apply_tree(&root_request_again, Ok(root_tree())));

        // 请求确实通过数据源发出（页面 spawn 调用的就是这两条路径）。
        let tree_calls = source.tree_calls();
        assert_eq!(tree_calls[0], (".".to_owned(), 1, 100));
        assert_eq!(tree_calls[1], ("src".to_owned(), 1, 100));
        let file_calls = source.file_calls();
        assert_eq!(file_calls, ["README.md".to_owned()]);
    }

    #[test]
    fn directory_and_preview_failures_are_localized_and_retryable() {
        let source = FakeSource::new(
            Err(http_error(503, "workspace_unavailable")),
            Err(http_error(404, "not_found")),
        );
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::ZhCn, Some(source_arc));

        let root = state.refresh().expect("root");
        assert!(state.apply_tree(&root, Err(http_error(503, "workspace_unavailable"))));
        assert_eq!(
            state.dir(""),
            Some(&DirState::Failed(WorkbenchError::WorkspaceUnavailable))
        );
        let DirState::Failed(error) = state.dir("").expect("failed root") else {
            panic!("expected failure");
        };
        assert_eq!(*error, WorkbenchError::WorkspaceUnavailable);
        assert_eq!(
            error.message(Lang::ZhCn),
            "当前部署没有配置工作区。",
            "Chinese message"
        );
        assert_eq!(
            error.message(Lang::EnUs),
            "This deployment has no configured workspace.",
            "English message"
        );
        assert!(!error.message(Lang::Ar).is_empty());

        // 失败后重试会重新进入 Loading；应用结果后恢复 Ready。
        let retry = state.retry_directory("").expect("retry request");
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert!(state.apply_tree(&retry, Ok(root_tree())));
        assert!(matches!(state.dir(""), Some(DirState::Ready(_))));
        assert!(
            state.retry_directory("").is_none(),
            "ready dir has no retry"
        );

        // 预览失败的 404 归类与重试。
        let request = state.select_file("missing.md").expect("preview request");
        assert!(state.apply_preview(&request, Err(http_error(404, "not_found")),));
        assert_eq!(
            state.preview(),
            &PreviewState::Failed {
                path: "missing.md".to_owned(),
                error: WorkbenchError::NotFound,
            }
        );
        let PreviewState::Failed { error, .. } = state.preview() else {
            panic!("expected preview failure");
        };
        assert_eq!(
            error.message(Lang::EnUs),
            "The item does not exist; it may have been moved or removed."
        );
        let retry = state.retry_preview().expect("preview retry");
        assert_eq!(
            state.preview(),
            &PreviewState::Loading {
                path: "missing.md".to_owned()
            }
        );
        assert!(
            !state.apply_preview(&request, Ok(workspace_file("missing.md", "late"))),
            "old preview request must be stale after retry"
        );
        assert!(state.apply_preview(&retry, Ok(workspace_file("missing.md", "now"))));
        assert!(
            state.retry_preview().is_none(),
            "ready preview has no retry"
        );
    }

    #[test]
    fn errors_map_to_the_documented_categories() {
        let cases = [
            (
                ClientError::Unauthenticated("x".to_owned()),
                WorkbenchError::Unauthenticated,
            ),
            (
                http_error(400, "invalid_workspace_path"),
                WorkbenchError::InvalidPath,
            ),
            (http_error(400, "bad_request"), WorkbenchError::BadRequest),
            (
                http_error(401, "unauthorized"),
                WorkbenchError::Unauthenticated,
            ),
            (http_error(403, "forbidden"), WorkbenchError::Forbidden),
            (http_error(404, "not_found"), WorkbenchError::NotFound),
            (http_error(413, "file_too_large"), WorkbenchError::TooLarge),
            (http_error(415, "file_not_text"), WorkbenchError::NotText),
            (
                http_error(503, "workspace_unavailable"),
                WorkbenchError::WorkspaceUnavailable,
            ),
            (http_error(500, "internal_error"), WorkbenchError::Server),
            (http_error(503, "other"), WorkbenchError::Server),
            (
                ClientError::Transport {
                    kind: chiron_client::TransportErrorKind::Connect,
                    message: "x".to_owned(),
                },
                WorkbenchError::Transport,
            ),
            (
                ClientError::ResponseTooLarge { limit: 1 },
                WorkbenchError::TooLarge,
            ),
            (
                ClientError::InvalidResponse("x".to_owned()),
                WorkbenchError::InvalidResponse,
            ),
            (
                ClientError::Unsupported("x".to_owned()),
                WorkbenchError::Unsupported,
            ),
            (ClientError::Config("x".to_owned()), WorkbenchError::Other),
        ];
        for (error, expected) in cases {
            assert_eq!(
                WorkbenchError::classify(&error),
                expected,
                "classifying {error:?}"
            );
        }
        for lang in Lang::ALL {
            for error in [
                WorkbenchError::Unauthenticated,
                WorkbenchError::Forbidden,
                WorkbenchError::NotFound,
                WorkbenchError::InvalidPath,
                WorkbenchError::TooLarge,
                WorkbenchError::NotText,
                WorkbenchError::WorkspaceUnavailable,
                WorkbenchError::BadRequest,
                WorkbenchError::Transport,
                WorkbenchError::Server,
                WorkbenchError::Unsupported,
                WorkbenchError::InvalidResponse,
                WorkbenchError::Other,
            ] {
                assert!(
                    !error.message(*lang).is_empty(),
                    "{lang:?} must have a message for {error:?}"
                );
            }
        }
    }

    #[test]
    fn bytes_formatting_is_compact_and_deterministic() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(100 * 1024), "100 KB");
        assert_eq!(format_bytes(512 * 1024), "512 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MB");
    }

    fn ready_for_edit(source: &FakeSource, path: &str, content: &str) -> WorkbenchState {
        let source: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source));
        let request = state.select_file(path).expect("preview request");
        assert!(state.apply_preview(&request, Ok(workspace_file(path, content))));
        state
    }

    #[test]
    fn edit_save_success_uses_the_real_response_and_blocks_duplicate_save() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        source.set_write(Ok(workspace_file("README.md", "# Saved by server\n")));
        let mut state = ready_for_edit(&source, "README.md", "# Chiron\n");

        assert!(state.can_edit_current());
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert!(state.begin_edit());
        assert_eq!(
            state.edit_state(),
            &EditState::Editing {
                path: "README.md".to_owned(),
                content: "# Chiron\n".to_owned(),
            }
        );
        assert!(!state.begin_edit(), "already editing");
        assert!(state.set_draft("# Saved by server\n"));
        assert!(!state.set_draft("# Saved by server\n"), "unchanged draft");

        let request = state.begin_save().expect("save request");
        assert_eq!(request.path(), "README.md");
        assert_eq!(request.content(), "# Saved by server\n");
        assert!(state.is_saving());
        assert!(
            state.begin_save().is_none(),
            "saving twice must not emit a duplicate request"
        );
        assert!(state.refresh().is_none(), "refresh is blocked while saving");
        assert!(
            state.select_file("src/main.rs").is_none(),
            "switching files is blocked while saving"
        );
        assert!(!state.cancel_edit(), "cancel is blocked while saving");
        assert_eq!(
            state.edit_state(),
            &EditState::Saving {
                path: "README.md".to_owned(),
                content: "# Saved by server\n".to_owned(),
            }
        );

        // 页面真正调用的就是数据源的写方法；成功响应里的服务端文件成为新预览。
        let result = block_on(source.write_workspace_file("README.md", "# Saved by server\n"));
        assert!(state.apply_save(&request, result));
        assert_eq!(
            source.write_calls(),
            [("README.md".to_owned(), "# Saved by server\n".to_owned())]
        );
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "# Saved by server\n"))
        );
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert_eq!(state.last_saved(), Some("README.md"));
        assert_eq!(state.selected(), Some("README.md"));

        // 重复/过期的保存响应不能覆盖已经完成的真实结果。
        assert!(!state.apply_save(
            &request,
            Ok(workspace_file("README.md", "stale server content"))
        ));
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "# Saved by server\n"))
        );

        // 再次编辑会清除“已保存”提示；取消只丢弃草稿，预览保持服务端内容。
        assert!(state.begin_edit());
        assert_eq!(state.last_saved(), None);
        assert!(state.set_draft("discard me"));
        assert!(state.cancel_edit());
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "# Saved by server\n"))
        );
    }

    #[test]
    fn edit_save_failures_keep_the_draft_and_allow_retry_or_unsupported() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Original\n")),
        );
        let mut state = ready_for_edit(&source, "README.md", "# Original\n");
        assert!(state.begin_edit());
        assert!(state.set_draft("first draft\n"));

        let first = state.begin_save().expect("first save");
        assert!(state.apply_save(&first, Err(http_error(403, "forbidden"))));
        assert_eq!(
            state.edit_state(),
            &EditState::Failed {
                path: "README.md".to_owned(),
                content: "first draft\n".to_owned(),
                error: WorkbenchError::Forbidden,
            }
        );
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "# Original\n")),
            "a failed save leaves the last real preview intact"
        );
        assert_eq!(state.edit_content(), Some("first draft\n"));

        // 失败后继续输入会回到 Editing 并清除旧错误，草稿不丢失。
        assert!(state.set_draft("second draft\n"));
        assert_eq!(
            state.edit_state(),
            &EditState::Editing {
                path: "README.md".to_owned(),
                content: "second draft\n".to_owned(),
            }
        );
        let second = state.begin_save().expect("retry save");
        assert!(state.apply_save(
            &second,
            Err(ClientError::HttpStatus {
                status: 413,
                code: Some("payload_too_large".to_owned()),
                message: None,
            })
        ));
        assert_eq!(
            state.edit_state(),
            &EditState::Failed {
                path: "README.md".to_owned(),
                content: "second draft\n".to_owned(),
                error: WorkbenchError::TooLarge,
            }
        );

        // 未实现的数据源如实呈现 Unsupported，而不是显示成功。
        let unsupported = state.begin_save().expect("third save");
        assert!(state.apply_save(
            &unsupported,
            Err(ClientError::Unsupported("not implemented".to_owned()))
        ));
        assert_eq!(
            state.edit_state(),
            &EditState::Failed {
                path: "README.md".to_owned(),
                content: "second draft\n".to_owned(),
                error: WorkbenchError::Unsupported,
            }
        );

        // 真正成功后关闭编辑态并使用服务端重新读取的文件。
        let final_request = state.begin_save().expect("final save");
        assert!(state.apply_save(
            &final_request,
            Ok(workspace_file("README.md", "second draft\n"))
        ));
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert_eq!(state.last_saved(), Some("README.md"));
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "second draft\n"))
        );
        assert!(
            !state.apply_save(
                &unsupported,
                Ok(workspace_file("README.md", "stale success"))
            ),
            "an older save generation is stale"
        );
    }

    #[test]
    fn edit_is_unavailable_for_oversized_or_binary_text_and_enforces_the_limit_before_sending() {
        let oversized = "x".repeat(WORKSPACE_WRITE_MAX_BYTES + 1);
        let source = FakeSource::new(Ok(root_tree()), Ok(workspace_file("big.txt", &oversized)));
        let mut state = ready_for_edit(&source, "big.txt", &oversized);
        assert!(!state.can_edit_current());
        assert!(!state.begin_edit(), "files over 256 KiB are read-only");
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert!(state.begin_save().is_none());
        assert!(source.write_calls().is_empty());

        let binary = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("binary.txt", "abc\0def")),
        );
        let mut binary_state = ready_for_edit(&binary, "binary.txt", "abc\0def");
        assert!(!binary_state.can_edit_current());
        assert!(!binary_state.begin_edit(), "NUL content is not editable");

        let editable_source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Small\n")),
        );
        let mut editable_state = ready_for_edit(&editable_source, "README.md", "# Small\n");
        assert!(editable_state.begin_edit());
        assert!(editable_state.set_draft(&"y".repeat(WORKSPACE_WRITE_MAX_BYTES + 1)));
        assert!(
            editable_state.begin_save().is_none(),
            "oversized drafts must not be sent"
        );
        assert_eq!(
            editable_state.edit_state(),
            &EditState::Failed {
                path: "README.md".to_owned(),
                content: "y".repeat(WORKSPACE_WRITE_MAX_BYTES + 1),
                error: WorkbenchError::TooLarge,
            }
        );
        assert!(editable_source.write_calls().is_empty());

        // 只读数据源的默认写实现返回 Unsupported，不伪造成功。
        let unsupported = block_on(WorkbenchSource::write_workspace_file(
            &UnsupportedClient,
            "README.md",
            "new content",
        ));
        assert!(
            matches!(unsupported, Err(ClientError::Unsupported(_))),
            "{unsupported:?}"
        );
    }

    #[test]
    fn client_backed_source_is_used_for_page_construction() {
        // 真实 ChironClient trait object 能接入页面并立即被包装为数据源。
        let config = chiron_client::ClientConfig::new("http://127.0.0.1:1").expect("valid URL");
        let client: Arc<dyn ChironClient> =
            Arc::new(chiron_client::HttpChironClient::new(config).expect("client init"));
        let page = WorkbenchPage::new(Some(client), DSH_DARK, Lang::EnUs);
        assert!(page.state().has_source());

        // 数据源返回的显式 Unsupported 错误会成为可本地化的失败态，而不是假成功。
        let mut state_mut = WorkbenchState::new(
            Lang::EnUs,
            Some(Arc::new(UnsupportedClient) as Arc<dyn WorkbenchSource>),
        );
        let request = state_mut.refresh().expect("root request");
        assert!(state_mut.apply_tree(&request, Err(ClientError::Unsupported("test".to_owned()))));
        assert_eq!(
            state_mut.dir(""),
            Some(&DirState::Failed(WorkbenchError::Unsupported))
        );
    }

    /// 仅用于构造验证的最小数据源；不实现完整 `ChironClient`。
    struct UnsupportedClient;

    impl WorkbenchSource for UnsupportedClient {
        fn list_workspace<'a>(
            &'a self,
            _path: &'a str,
            _depth: u32,
            _limit: u32,
        ) -> SourceFuture<'a, Result<WorkspaceTree, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("test".to_owned())) })
        }

        fn read_workspace_file<'a>(
            &'a self,
            _path: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceFile, ClientError>> {
            Box::pin(async { Err(ClientError::Unsupported("test".to_owned())) })
        }
    }

    // 让未使用的导入仅出现在类型断言中，避免误删序列化相关检查。
    #[test]
    fn preview_request_path_is_observable() {
        let source: Arc<dyn WorkbenchSource> = Arc::new(FakeSource::new(
            Ok(WorkspaceTree::default()),
            Ok(workspace_file("a.txt", "a")),
        ));
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source));
        let request: PreviewRequest = state.select_file("a.txt").expect("preview request");
        assert_eq!(request.path(), "a.txt");
        assert_eq!(
            state.preview(),
            &PreviewState::Loading {
                path: "a.txt".to_owned()
            }
        );
    }
}
