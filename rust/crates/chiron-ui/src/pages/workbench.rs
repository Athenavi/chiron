//! Workbench 页面：部署配置工作区的真实文件树、文本预览与文本保存。
//!
//! # 范围与真实链路
//!
//! 页面通过 [`WorkbenchSource`] 读写数据；[`ClientWorkbenchSource`] 是生产适配器，直接把
//! `ChironClient::list_workspace` / `read_workspace_file` / `write_workspace_file` 与文件管理
//! 方法 `create_workspace_file` / `create_workspace_directory` / `rename_workspace_entry` /
//! `delete_workspace_entry` 映射到网关的 `GET /v1/workspace/tree`、`GET`/`PUT`/`POST
//! /v1/workspace/file`、`POST /v1/workspace/directory`、`POST /v1/workspace/rename` 与
//! `POST /v1/workspace/delete`。页面本身不访问文件系统，也不接受任何本机绝对路径：用户只能
//! 点击服务端返回的工作区相对路径，越界、符号链接逃逸、过大、二进制/非 UTF-8、未配置工作区、
//! 未认证与无权限都以真实失败状态呈现。
//!
//! 已实现：真实懒加载目录树（展开/折叠/选中）、文本文件预览（`CodeBlock`，超长内容在块内
//! 纵向滚动）、加载/空/错误/重试状态、列表截断提示、文件大小与路径显示、刷新、复制
//! （`CodeBlock` 默认写剪贴板）、对不超过 256 KiB 的文本文件进入编辑、保存真实内容（忙碌
//! /失败/重试/防重复，成功后使用服务端重新读取的文件）、取消编辑。
//!
//! 文件管理（Files 标签）：真实“新建文件 / 新建目录 / 重命名 / 删除”入口，全部经
//! [`WorkbenchSource`] 调用真实 client，提交期间禁用入口并丢弃过期响应；新建与重命名输入
//! 工作区相对路径（仅做基本校验，服务端仍是权威）；删除先打开二次确认面板，明确提示
//! “永久删除、不可撤销”，只有确认后才调用真实删除（后端当前为永久删除，非空目录会失败并
//! 提示）。任何操作成功后统一刷新（清空树、预览、编辑草稿、搜索与 Git 结果）；401 归类为
//! [`WorkbenchError::Unauthenticated`] 并在页面层发出 [`WorkbenchEvent::Unauthenticated`]。
//! 不提供回收站、撤销、移动/复制以外的任何假能力（重命名本身是同一工作区内的移动）。
//!
//! 未实现（界面明确标注）：审批、冲突检测、协作与版本历史、终端与检查点；Git 面板保持
//! 只读。搜索与只读 Git 已接入真实网关。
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
    ChironClient, ClientError, WORKSPACE_SEARCH_DEFAULT_DEPTH, WORKSPACE_SEARCH_DEFAULT_LIMIT,
    WORKSPACE_SEARCH_MAX_DEPTH, WORKSPACE_SEARCH_MAX_LIMIT, WORKSPACE_SEARCH_MAX_QUERY_BYTES,
    WORKSPACE_TREE_DEFAULT_DEPTH, WORKSPACE_TREE_DEFAULT_LIMIT, WORKSPACE_WRITE_MAX_BYTES,
    WorkspaceDeletion, WorkspaceEntry, WorkspaceEntryKind, WorkspaceFile, WorkspaceGitDiff,
    WorkspaceGitStatus, WorkspaceRename, WorkspaceSearchMatchKind, WorkspaceSearchQuery,
    WorkspaceSearchResults, WorkspaceTree,
};
use gpui_kit::base::{LogicalStyledExt as _, StyledExt as _};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::prelude::{
    FluentBuilder as _, InteractiveElement as _, StatefulInteractiveElement as _,
};
use gpui_kit::*;

use crate::components::{
    Button, ButtonSize, CodeBlock, InputField, TextareaField, apply_type, color, focus_key,
    focus_ring, keyed_focus_handle,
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
/// 宽布局下搜索面板宽度（px）。
const SEARCH_PANE_WIDTH: f32 = 380.0;
/// 宽布局下只读 Git 面板宽度（px）。
const GIT_PANE_WIDTH: f32 = 360.0;
/// 窄布局下搜索/Git 面板的固定高度（px）；结果与差异仍可在自身区域滚动。
const NARROW_PANEL_HEIGHT: f32 = 420.0;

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
    error_empty_path: &'static str,
    error_same_path: &'static str,
    error_already_exists: &'static str,
    error_not_empty: &'static str,
    new_file: &'static str,
    new_folder: &'static str,
    rename: &'static str,
    delete: &'static str,
    create: &'static str,
    working: &'static str,
    file_op_path_placeholder: &'static str,
    new_file_hint: &'static str,
    new_folder_hint: &'static str,
    rename_hint: &'static str,
    delete_warning: &'static str,
    delete_dir_note: &'static str,
    delete_confirm: &'static str,
    tab_files: &'static str,
    tab_search: &'static str,
    tab_git: &'static str,
    search_title: &'static str,
    search_query_placeholder: &'static str,
    search_path_placeholder: &'static str,
    search_depth_placeholder: &'static str,
    search_limit_placeholder: &'static str,
    case_sensitive_on: &'static str,
    case_sensitive_off: &'static str,
    search: &'static str,
    search_hint: &'static str,
    search_idle: &'static str,
    search_loading: &'static str,
    search_empty: &'static str,
    search_truncated: &'static str,
    name_match: &'static str,
    content_match: &'static str,
    git_title: &'static str,
    git_idle: &'static str,
    git_loading: &'static str,
    git_clean: &'static str,
    git_branch: &'static str,
    git_head: &'static str,
    git_detached: &'static str,
    git_no_branch: &'static str,
    git_initial: &'static str,
    git_untracked: &'static str,
    git_conflict: &'static str,
    git_entries_truncated: &'static str,
    git_diff_title: &'static str,
    git_staged: &'static str,
    git_unstaged: &'static str,
    git_diff_idle: &'static str,
    git_diff_loading: &'static str,
    git_diff_empty_staged: &'static str,
    git_diff_empty_unstaged: &'static str,
    git_read_only_hint: &'static str,
    error_git_unavailable: &'static str,
    error_not_git_repository: &'static str,
    error_git_timeout: &'static str,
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
    later_hint: "审批、冲突检测、协作与版本历史暂未开放；终端、检查点与提交/暂存等写操作仍不可用。",
    folder: "文件夹",
    file: "文件",
    link: "链接",
    other: "其他",
    error_unauthenticated: "登录已过期，请重新登录。",
    error_forbidden: "当前账号没有工作区读写权限。",
    error_not_found: "目标不存在，可能已被移动或删除。",
    error_invalid_path: "路径不合法，或尝试访问工作区之外的位置。",
    error_too_large: "文件或结果超过大小上限，或保存请求过大。",
    error_not_text: "文件不是可保存的 UTF-8 文本（或包含 NUL 字节）。",
    error_unavailable: "当前部署没有配置工作区。",
    error_bad_request: "工作区请求参数不合法。",
    error_transport: "无法连接到网关。",
    error_server: "服务器处理工作区请求失败。",
    error_unsupported: "当前客户端不支持此工作区操作。",
    error_invalid_response: "网关返回了无法识别的响应。",
    error_other: "操作未能完成。",
    error_empty_path: "请输入工作区相对路径。",
    error_same_path: "新路径与当前路径相同。",
    error_already_exists: "目标已存在，未覆盖；请换一个名称或路径。",
    error_not_empty: "目录非空，无法删除；请先清空其中的文件与子目录。",
    new_file: "新建文件",
    new_folder: "新建目录",
    rename: "重命名",
    delete: "删除",
    create: "创建",
    working: "处理中…",
    file_op_path_placeholder: "工作区相对路径，如 src/notes.md",
    new_file_hint: "将创建一个空的 UTF-8 文本文件；不会覆盖已有条目。",
    new_folder_hint: "将创建一个目录；父目录必须已存在。",
    rename_hint: "输入新的工作区相对路径；目标已存在时不会覆盖。",
    delete_warning: "永久删除，不可撤销。不会进入回收站，也没有撤销。",
    delete_dir_note: "只能删除空目录；非空目录会失败并保留原内容。",
    delete_confirm: "永久删除",
    tab_files: "文件",
    tab_search: "搜索",
    tab_git: "Git",
    search_title: "搜索工作区",
    search_query_placeholder: "搜索查询（字面量，非正则）",
    search_path_placeholder: "可选路径，如 src（留空为根目录）",
    search_depth_placeholder: "深度 0–16（默认 8）",
    search_limit_placeholder: "上限 1–200（默认 50）",
    case_sensitive_on: "区分大小写：开",
    case_sensitive_off: "区分大小写：关",
    search: "搜索",
    search_hint: "按字面量搜索文件名与 UTF-8 文本内容；结果路径始终位于工作区内。",
    search_idle: "输入查询开始搜索。",
    search_loading: "搜索中…",
    search_empty: "没有匹配项。",
    search_truncated: "结果已截断（匹配数、结果大小或扫描上限）；可缩小路径或提高上限后重试。",
    name_match: "文件名",
    content_match: "内容",
    git_title: "Git",
    git_idle: "加载只读 Git 状态以查看分支、变更与差异。",
    git_loading: "加载 Git 状态…",
    git_clean: "工作树干净，没有变更。",
    git_branch: "分支",
    git_head: "HEAD",
    git_detached: "分离 HEAD",
    git_no_branch: "（无分支）",
    git_initial: "尚无提交",
    git_untracked: "未跟踪",
    git_conflict: "冲突",
    git_entries_truncated: "变更列表已截断，仅显示前 500 条。",
    git_diff_title: "差异",
    git_staged: "已暂存",
    git_unstaged: "未暂存",
    git_diff_idle: "选择“未暂存”或“已暂存”查看真实差异。",
    git_diff_loading: "加载差异…",
    git_diff_empty_staged: "没有已暂存的差异。",
    git_diff_empty_unstaged: "没有未暂存的差异。",
    git_read_only_hint: "只读面板：不提供暂存、提交、还原或分支切换。",
    error_git_unavailable: "当前环境没有可用的 Git，或无法检查该仓库。",
    error_not_git_repository: "当前工作区不是 Git 仓库（或仓库根不在工作区）。",
    error_git_timeout: "Git 命令超时，请稍后重试。",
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
    later_hint: "Approvals, conflict detection, collaboration and version history are not available yet; terminal, checkpoints and write operations such as commit or stage are still unavailable.",
    folder: "Folder",
    file: "File",
    link: "Link",
    other: "Item",
    error_unauthenticated: "Your session has expired. Sign in again.",
    error_forbidden: "This account is not allowed to read or edit the workspace.",
    error_not_found: "The item does not exist; it may have been moved or removed.",
    error_invalid_path: "The path is invalid or points outside the workspace.",
    error_too_large: "The file or result exceeds the size limit, or the request is too large.",
    error_not_text: "The file is not savable UTF-8 text (or contains NUL bytes).",
    error_unavailable: "This deployment has no configured workspace.",
    error_bad_request: "The workspace request is invalid.",
    error_transport: "Could not reach the gateway.",
    error_server: "The server failed to process the workspace request.",
    error_unsupported: "This client does not support this workspace operation.",
    error_invalid_response: "The gateway returned an unrecognized response.",
    error_other: "The operation could not be completed.",
    error_empty_path: "Enter a workspace-relative path.",
    error_same_path: "The new path is the same as the current path.",
    error_already_exists: "The target already exists and was not overwritten; choose another name or path.",
    error_not_empty: "The folder is not empty and cannot be deleted; remove its contents first.",
    new_file: "New file",
    new_folder: "New folder",
    rename: "Rename",
    delete: "Delete",
    create: "Create",
    working: "Working…",
    file_op_path_placeholder: "Workspace-relative path, e.g. src/notes.md",
    new_file_hint: "Creates an empty UTF-8 text file; existing entries are never overwritten.",
    new_folder_hint: "Creates one folder; its parent must already exist.",
    rename_hint: "Enter a new workspace-relative path; an existing target is never overwritten.",
    delete_warning: "Permanent deletion. This cannot be undone: there is no recycle bin and no undo.",
    delete_dir_note: "Only empty folders can be deleted; a non-empty folder fails and keeps its contents.",
    delete_confirm: "Delete permanently",
    tab_files: "Files",
    tab_search: "Search",
    tab_git: "Git",
    search_title: "Search workspace",
    search_query_placeholder: "Search query (literal, not regex)",
    search_path_placeholder: "Optional path, e.g. src (blank = root)",
    search_depth_placeholder: "Depth 0–16 (default 8)",
    search_limit_placeholder: "Limit 1–200 (default 50)",
    case_sensitive_on: "Case sensitive: on",
    case_sensitive_off: "Case sensitive: off",
    search: "Search",
    search_hint: "Literal search over file names and UTF-8 text; result paths always stay inside the workspace.",
    search_idle: "Enter a query to search the workspace.",
    search_loading: "Searching…",
    search_empty: "No matches.",
    search_truncated: "Results were truncated (match, size or scan limit); narrow the path or raise the limit and try again.",
    name_match: "Name",
    content_match: "Content",
    git_title: "Git",
    git_idle: "Load read-only Git status to see the branch, changes and diffs.",
    git_loading: "Loading Git status…",
    git_clean: "Working tree clean; no changes.",
    git_branch: "Branch",
    git_head: "HEAD",
    git_detached: "Detached HEAD",
    git_no_branch: "(no branch)",
    git_initial: "No commits yet",
    git_untracked: "Untracked",
    git_conflict: "Conflict",
    git_entries_truncated: "The change list was truncated to the first 500 entries.",
    git_diff_title: "Diff",
    git_staged: "Staged",
    git_unstaged: "Unstaged",
    git_diff_idle: "Choose Unstaged or Staged to view the real diff.",
    git_diff_loading: "Loading diff…",
    git_diff_empty_staged: "No staged changes.",
    git_diff_empty_unstaged: "No unstaged changes.",
    git_read_only_hint: "Read-only: staging, committing, restoring and branch switching are not offered.",
    error_git_unavailable: "Git is unavailable in this environment or cannot inspect the repository.",
    error_not_git_repository: "This workspace is not a Git repository (or its top level differs from the workspace).",
    error_git_timeout: "The Git command timed out. Try again.",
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
    later_hint: "الموافقات وكشف التعارض والتعاون وسجل الإصدارات غير متاحة بعد؛ والطرفية ونقاط التحقق وعمليات الكتابة مثل الالتزام أو التجهيز ما زالت غير متاحة.",
    folder: "مجلد",
    file: "ملف",
    link: "رابط",
    other: "عنصر",
    error_unauthenticated: "انتهت الجلسة. سجّل الدخول مرة أخرى.",
    error_forbidden: "ليست لديك صلاحية قراءة مساحة العمل أو تحريرها.",
    error_not_found: "العنصر غير موجود، ربما نُقل أو حُذف.",
    error_invalid_path: "المسار غير صالح أو يتجاوز حدود مساحة العمل.",
    error_too_large: "يتجاوز الملف أو النتيجة حد الحجم، أو الطلب أكبر من المسموح.",
    error_not_text: "الملف ليس نص UTF-8 قابلًا للحفظ (أو يحتوي على بايتات NUL).",
    error_unavailable: "لم تُكوَّن مساحة عمل لهذا النشر.",
    error_bad_request: "معاملات طلب مساحة العمل غير صالحة.",
    error_transport: "تعذر الاتصال بالبوابة.",
    error_server: "فشل الخادم في معالجة طلب مساحة العمل.",
    error_unsupported: "هذا العميل لا يدعم عملية مساحة العمل هذه.",
    error_invalid_response: "أعادت البوابة استجابة غير صالحة.",
    error_other: "تعذر إتمام العملية.",
    error_empty_path: "أدخل مسارًا داخل مساحة العمل.",
    error_same_path: "المسار الجديد مطابق للمسار الحالي.",
    error_already_exists: "الهدف موجود بالفعل ولم يُستبدل؛ اختر اسمًا أو مسارًا آخر.",
    error_not_empty: "المجلد ليس فارغًا ولا يمكن حذفه؛ أفرغ محتوياته أولًا.",
    new_file: "ملف جديد",
    new_folder: "مجلد جديد",
    rename: "إعادة تسمية",
    delete: "حذف",
    create: "إنشاء",
    working: "جارٍ التنفيذ…",
    file_op_path_placeholder: "مسار داخل مساحة العمل، مثل src/notes.md",
    new_file_hint: "سيُنشأ ملف نص UTF-8 فارغ؛ لن يُستبدل أي عنصر موجود.",
    new_folder_hint: "سيُنشأ مجلد واحد؛ يجب أن يكون المجلد الأب موجودًا.",
    rename_hint: "أدخل مسارًا جديدًا داخل مساحة العمل؛ لن يُستبدل هدف موجود.",
    delete_warning: "حذف نهائي لا يمكن التراجع عنه: لا توجد سلة محذوفات ولا تراجع.",
    delete_dir_note: "يمكن حذف المجلدات الفارغة فقط؛ سيفشل حذف المجلد غير الفارغ وتبقى محتوياته.",
    delete_confirm: "حذف نهائي",
    tab_files: "الملفات",
    tab_search: "البحث",
    tab_git: "Git",
    search_title: "ابحث في مساحة العمل",
    search_query_placeholder: "نص البحث (حرفي، وليس تعبيرًا نمطيًا)",
    search_path_placeholder: "مسار اختياري، مثل src (فارغ = الجذر)",
    search_depth_placeholder: "العمق 0–16 (الافتراضي 8)",
    search_limit_placeholder: "الحد 1–200 (الافتراضي 50)",
    case_sensitive_on: "حساس لحالة الأحرف: تشغيل",
    case_sensitive_off: "حساس لحالة الأحرف: إيقاف",
    search: "ابحث",
    search_hint: "بحث حرفي في أسماء الملفات ونصوص UTF-8؛ تبقى مسارات النتائج داخل مساحة العمل دائمًا.",
    search_idle: "أدخل نصًا للبحث في مساحة العمل.",
    search_loading: "جارٍ البحث…",
    search_empty: "لا توجد نتائج مطابقة.",
    search_truncated: "تم قص النتائج (حد المطابقات أو الحجم أو الفحص)؛ ضيّق المسار أو ارفع الحد ثم أعد المحاولة.",
    name_match: "الاسم",
    content_match: "المحتوى",
    git_title: "Git",
    git_idle: "حمّل حالة Git للقراءة فقط لرؤية الفرع والتغييرات والفروقات.",
    git_loading: "جارٍ تحميل حالة Git…",
    git_clean: "شجرة العمل نظيفة؛ لا توجد تغييرات.",
    git_branch: "الفرع",
    git_head: "HEAD",
    git_detached: "HEAD منفصل",
    git_no_branch: "(بلا فرع)",
    git_initial: "لا توجد التزامات بعد",
    git_untracked: "غير متتبع",
    git_conflict: "تعارض",
    git_entries_truncated: "تم قص قائمة التغييرات إلى أول 500 عنصر.",
    git_diff_title: "الفروقات",
    git_staged: "مُجهّز",
    git_unstaged: "غير مُجهّز",
    git_diff_idle: "اختر غير المُجهّز أو المُجهّز لعرض الفروقات الحقيقية.",
    git_diff_loading: "جارٍ تحميل الفروقات…",
    git_diff_empty_staged: "لا توجد تغييرات مُجهّزة.",
    git_diff_empty_unstaged: "لا توجد تغييرات غير مُجهّزة.",
    git_read_only_hint: "للقراءة فقط: لا يتوفر تجهيز أو التزام أو استرجاع أو تبديل الفروع.",
    error_git_unavailable: "Git غير متاح في هذه البيئة أو يتعذر فحص المستودع.",
    error_not_git_repository: "مساحة العمل ليست مستودع Git (أو جذر المستودع ليس مساحة العمل).",
    error_git_timeout: "انتهت مهلة أمر Git. أعد المحاولة.",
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
    /// 503 `git_unavailable`：本机没有可用 Git，或 Git 无法检查该仓库。
    GitUnavailable,
    /// 409 `already_exists`：创建或重命名的目标已存在，未覆盖。
    AlreadyExists,
    /// 409 `not_empty`：只能删除空目录，目标目录非空。
    NotEmpty,
    /// 409 `not_a_git_repository`：工作区不是 Git 仓库顶层。
    NotGitRepository,
    /// 504 `git_timeout`：只读 Git 命令超时。
    GitTimeout,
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
    /// 本地校验：文件管理输入为空。
    EmptyPath,
    /// 本地校验：重命名目标与源路径相同。
    SamePath,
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
                (409, Some("already_exists")) => Self::AlreadyExists,
                (409, Some("not_empty")) => Self::NotEmpty,
                (409, _) => Self::NotGitRepository,
                (503, Some("workspace_unavailable")) => Self::WorkspaceUnavailable,
                (503, Some("git_unavailable")) => Self::GitUnavailable,
                (504, _) => Self::GitTimeout,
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
            Self::GitUnavailable => s.error_git_unavailable,
            Self::AlreadyExists => s.error_already_exists,
            Self::NotEmpty => s.error_not_empty,
            Self::NotGitRepository => s.error_not_git_repository,
            Self::GitTimeout => s.error_git_timeout,
            Self::BadRequest => s.error_bad_request,
            Self::Transport => s.error_transport,
            Self::Server => s.error_server,
            Self::Unsupported => s.error_unsupported,
            Self::InvalidResponse => s.error_invalid_response,
            Self::EmptyPath => s.error_empty_path,
            Self::SamePath => s.error_same_path,
            Self::Other => s.error_other,
        }
    }
}

/// 页面发往宿主的认证事件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkbenchEvent {
    /// 任一已被接受的工作区请求收到 401；Shell 应切到登录流程。
    Unauthenticated,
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

    /// 新建一个不覆盖既有条目的 UTF-8 文本文件；默认实现如实返回 [`ClientError::Unsupported`]。
    fn create_workspace_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceFile, ClientError>> + 'a>> {
        let _ = (path, content);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace file creation is not supported by this workbench source".to_owned(),
            ))
        })
    }

    /// 新建一个不覆盖既有条目的目录；默认实现如实返回 [`ClientError::Unsupported`]。
    fn create_workspace_directory<'a>(
        &'a self,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceEntry, ClientError>> + 'a>> {
        let _ = path;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace directory creation is not supported by this workbench source".to_owned(),
            ))
        })
    }

    /// 在同一工作区内重命名/移动一个既有普通文件或目录；默认实现如实返回
    /// [`ClientError::Unsupported`]。
    fn rename_workspace_entry<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceRename, ClientError>> + 'a>> {
        let _ = (from, to);
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace rename is not supported by this workbench source".to_owned(),
            ))
        })
    }

    /// 永久删除一个既有普通文件或空目录；默认实现如实返回 [`ClientError::Unsupported`]。
    fn delete_workspace_entry<'a>(
        &'a self,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceDeletion, ClientError>> + 'a>> {
        let _ = path;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace deletion is not supported by this workbench source".to_owned(),
            ))
        })
    }

    /// 按真实网关参数搜索工作区；默认实现如实返回 [`ClientError::Unsupported`]。
    fn search_workspace<'a>(
        &'a self,
        query: &'a WorkspaceSearchQuery,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceSearchResults, ClientError>> + 'a>> {
        let _ = query;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace search is not supported by this workbench source".to_owned(),
            ))
        })
    }

    /// 读取只读 Git 状态；默认实现如实返回 [`ClientError::Unsupported`]。
    fn git_workspace_status<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceGitStatus, ClientError>> + 'a>> {
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace git status is not supported by this workbench source".to_owned(),
            ))
        })
    }

    /// 读取只读统一差异；默认实现如实返回 [`ClientError::Unsupported`]。
    fn git_workspace_diff<'a>(
        &'a self,
        staged: bool,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceGitDiff, ClientError>> + 'a>> {
        let _ = staged;
        Box::pin(async {
            Err(ClientError::Unsupported(
                "workspace git diff is not supported by this workbench source".to_owned(),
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

    fn create_workspace_file<'a>(
        &'a self,
        path: &'a str,
        content: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceFile, ClientError>> + 'a>> {
        Box::pin(async move { self.client.create_workspace_file(path, content).await })
    }

    fn create_workspace_directory<'a>(
        &'a self,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceEntry, ClientError>> + 'a>> {
        Box::pin(async move { self.client.create_workspace_directory(path).await })
    }

    fn rename_workspace_entry<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceRename, ClientError>> + 'a>> {
        Box::pin(async move { self.client.rename_workspace_entry(from, to).await })
    }

    fn delete_workspace_entry<'a>(
        &'a self,
        path: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceDeletion, ClientError>> + 'a>> {
        Box::pin(async move { self.client.delete_workspace_entry(path).await })
    }

    fn search_workspace<'a>(
        &'a self,
        query: &'a WorkspaceSearchQuery,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceSearchResults, ClientError>> + 'a>> {
        Box::pin(async move { self.client.search_workspace(query).await })
    }

    fn git_workspace_status<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceGitStatus, ClientError>> + 'a>> {
        Box::pin(async move { self.client.workspace_git_status().await })
    }

    fn git_workspace_diff<'a>(
        &'a self,
        staged: bool,
    ) -> Pin<Box<dyn Future<Output = Result<WorkspaceGitDiff, ClientError>> + 'a>> {
        Box::pin(async move { self.client.workspace_git_diff(staged).await })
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

/// Workbench 顶层视图：文件（树 + 预览）、搜索（搜索面板 + 预览）或只读 Git。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkbenchTab {
    /// 现有文件树、预览与编辑保存。
    Files,
    /// 工作区搜索与命中预览。
    Search,
    /// 只读 Git 状态、变更列表与差异。
    Git,
}

/// 工作区搜索的加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchState {
    /// 尚未搜索（或刷新后结果已清除）。
    Idle,
    /// 请求已发出，等待真实搜索结果。
    Loading {
        /// 本次搜索的参数（用于显示与重试）。
        query: WorkspaceSearchQuery,
    },
    /// 服务端返回的真实搜索结果。
    Ready(WorkspaceSearchResults),
    /// 搜索失败；保留参数以便重试。
    Failed {
        /// 失败请求的参数。
        query: WorkspaceSearchQuery,
        /// 可本地化的失败原因。
        error: WorkbenchError,
    },
}

impl SearchState {
    /// 是否处于尚未搜索的空闲状态。
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// 一次搜索请求；`generation` 用于丢弃刷新/新搜索之前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRequest {
    generation: u64,
    query: WorkspaceSearchQuery,
}

impl SearchRequest {
    /// 本次搜索的完整参数。
    pub fn query(&self) -> &WorkspaceSearchQuery {
        &self.query
    }
}

/// 只读 Git 状态的加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitStatusState {
    /// 尚未加载（或刷新后已清除）。
    Idle,
    /// 状态请求已发出。
    Loading,
    /// 服务端返回的真实状态。
    Ready(WorkspaceGitStatus),
    /// 状态加载失败（非仓库/无 Git/超时/权限等）。
    Failed(WorkbenchError),
}

impl GitStatusState {
    /// 是否处于尚未加载的空闲状态。
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// 一次 Git 状态请求；`generation` 用于丢弃刷新前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusRequest {
    generation: u64,
}

/// 只读 Git 差异的加载状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitDiffState {
    /// 尚未请求差异（或刷新后已清除）。
    Idle,
    /// 差异请求已发出。
    Loading {
        /// 请求的是否为已暂存差异。
        staged: bool,
    },
    /// 服务端返回的真实统一差异。
    Ready(WorkspaceGitDiff),
    /// 差异加载失败；保留 staged 选择以便重试。
    Failed {
        /// 失败请求的 staged 值。
        staged: bool,
        /// 可本地化的失败原因。
        error: WorkbenchError,
    },
}

impl GitDiffState {
    /// 是否处于尚未请求的空闲状态。
    pub fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// 一次 Git 差异请求；`generation` 用于丢弃切换 staged 前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDiffRequest {
    generation: u64,
    staged: bool,
}

impl GitDiffRequest {
    /// 本次请求的 staged 选择。
    pub fn staged(&self) -> bool {
        self.staged
    }
}

/// 只对不超过写入上限的 UTF-8 文本文件开放编辑。
fn can_edit_file(file: &WorkspaceFile) -> bool {
    file.content.len() <= WORKSPACE_WRITE_MAX_BYTES && !file.content.contains('\0')
}

/// 文件管理操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOpKind {
    /// 新建空 UTF-8 文本文件。
    CreateFile,
    /// 新建目录。
    CreateDirectory,
    /// 重命名/移动既有普通文件或目录。
    Rename,
    /// 永久删除既有普通文件或空目录。
    Delete,
}

/// 文件管理表单的快照（供页面渲染与测试观察）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOpForm {
    kind: FileOpKind,
    source: String,
    source_kind: Option<WorkspaceEntryKind>,
    target: String,
}

impl FileOpForm {
    /// 操作类型。
    pub fn kind(&self) -> FileOpKind {
        self.kind
    }

    /// 既有条目的工作区相对路径（重命名/删除）；新建时为空串。
    pub fn source(&self) -> &str {
        &self.source
    }

    /// 既有条目的真实类型（重命名/删除时由文件树提供）。
    pub fn source_kind(&self) -> Option<WorkspaceEntryKind> {
        self.source_kind
    }

    /// 最近一次提交/尝试的目标路径（删除时为删除目标）。
    pub fn target(&self) -> &str {
        &self.target
    }
}

/// 文件管理表单状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpState {
    /// 表单关闭。
    Closed,
    /// 表单打开，等待输入或确认；`error` 是本地校验错误。
    Editing {
        /// 当前表单。
        form: FileOpForm,
        /// 本地校验失败原因；服务端失败使用 [`FileOpState::Failed`]。
        error: Option<WorkbenchError>,
    },
    /// 请求已发出，等待真实响应；此时所有入口和提交都禁用。
    Working {
        /// 冻结的表单。
        form: FileOpForm,
    },
    /// 服务端失败；表单保留，可重试或取消。
    Failed {
        /// 失败时保留的表单。
        form: FileOpForm,
        /// 可本地化的失败原因。
        error: WorkbenchError,
    },
}

impl FileOpState {
    /// 是否正在等待服务端响应。
    pub fn is_working(&self) -> bool {
        matches!(self, Self::Working { .. })
    }

    /// 表单是否打开（编辑中、处理中或失败）。
    pub fn is_open(&self) -> bool {
        !matches!(self, Self::Closed)
    }
}

/// 一次文件管理调用的类型化参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpAction {
    /// 新建 UTF-8 文本文件。
    CreateFile {
        /// 目标工作区相对路径。
        path: String,
        /// 完整初始内容（页面固定发送空串，之后由编辑/保存修改）。
        content: String,
    },
    /// 新建目录。
    CreateDirectory {
        /// 目标工作区相对路径。
        path: String,
    },
    /// 重命名/移动。
    Rename {
        /// 源路径。
        from: String,
        /// 目标路径。
        to: String,
    },
    /// 永久删除。
    Delete {
        /// 删除目标路径。
        path: String,
    },
}

impl FileOpAction {
    /// 对应的操作类型。
    pub fn kind(&self) -> FileOpKind {
        match self {
            Self::CreateFile { .. } => FileOpKind::CreateFile,
            Self::CreateDirectory { .. } => FileOpKind::CreateDirectory,
            Self::Rename { .. } => FileOpKind::Rename,
            Self::Delete { .. } => FileOpKind::Delete,
        }
    }

    fn from_form(form: &FileOpForm) -> Option<Self> {
        match form.kind {
            FileOpKind::CreateFile => Some(Self::CreateFile {
                path: form.target.clone(),
                content: String::new(),
            }),
            FileOpKind::CreateDirectory => Some(Self::CreateDirectory {
                path: form.target.clone(),
            }),
            FileOpKind::Rename => Some(Self::Rename {
                from: form.source.clone(),
                to: form.target.clone(),
            }),
            FileOpKind::Delete => (!form.source.is_empty()).then(|| Self::Delete {
                path: form.source.clone(),
            }),
        }
    }
}

/// 一次文件管理请求；`generation` 用于丢弃取消/刷新前的过期响应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOpRequest {
    generation: u64,
    action: FileOpAction,
}

impl FileOpRequest {
    /// 操作类型。
    pub fn kind(&self) -> FileOpKind {
        self.action.kind()
    }

    /// 完整参数，供页面分派到真实 client 方法。
    pub fn action(&self) -> &FileOpAction {
        &self.action
    }
}

/// 文件管理调用的类型化成功回执。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpOutcome {
    /// 新建文件返回的、服务端重新读取的文件。
    File(WorkspaceFile),
    /// 新建目录返回的真实条目。
    Directory(WorkspaceEntry),
    /// 重命名返回的源/目标路径。
    Rename(WorkspaceRename),
    /// 删除返回的永久删除回执。
    Delete(WorkspaceDeletion),
}

impl FileOpOutcome {
    /// 回执必须与请求类型一致并回显请求路径，才算真实成功。
    pub fn confirms(&self, action: &FileOpAction) -> bool {
        match (self, action) {
            (Self::File(file), FileOpAction::CreateFile { path, content }) => {
                file.path == *path
                    && file.content == *content
                    && file.bytes == file.content.len()
                    && file.limit >= file.bytes
            }
            (Self::Directory(entry), FileOpAction::CreateDirectory { path }) => {
                entry.path == *path && entry.kind == WorkspaceEntryKind::Directory
            }
            (Self::Rename(rename), FileOpAction::Rename { from, to }) => {
                rename.from == *from
                    && rename.to == *to
                    && matches!(
                        rename.kind,
                        WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
                    )
            }
            (Self::Delete(deletion), FileOpAction::Delete { path }) => {
                deletion.path == *path
                    && deletion.deleted
                    && matches!(
                        deletion.kind,
                        WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
                    )
            }
            _ => false,
        }
    }
}

/// [`WorkbenchState::apply_file_op`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileOpApply {
    /// 响应属于已取消/已刷新/被替换的请求，已丢弃。
    Stale,
    /// 失败已记录（含回执与请求不符），表单保留供重试或取消。
    Failed,
    /// 操作真实成功；表单已关闭并刷新控制器，`refresh` 是应立即派发的根目录请求。
    Succeeded {
        /// 新的根目录加载请求（数据源消失或正在保存时为 `None`，正常操作下总是 `Some`）。
        refresh: Option<TreeRequest>,
    },
}

/// 规范化用户输入的工作区相对路径（仅做基本的前端校验，服务端仍是权威）。
///
/// 去掉首尾空白，接受 `/` 与 `\` 两种分隔符并统一为 `/`，折叠空段与 `.` 段；空输入返回
/// [`WorkbenchError::EmptyPath`]，绝对路径、盘符、UNC、`..`、NUL/换行与控制字符返回
/// [`WorkbenchError::InvalidPath`]。
fn normalize_workspace_input(raw: &str) -> Result<String, WorkbenchError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WorkbenchError::EmptyPath);
    }
    if trimmed.contains(['\0', '\n', '\r']) {
        return Err(WorkbenchError::InvalidPath);
    }
    let unified = trimmed.replace('\\', "/");
    if unified.starts_with('/') {
        return Err(WorkbenchError::InvalidPath);
    }
    let mut chars = unified.chars();
    if matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    ) {
        return Err(WorkbenchError::InvalidPath);
    }
    let mut segments: Vec<&str> = Vec::new();
    for segment in unified.split('/') {
        match segment {
            "" | "." => continue,
            ".." => return Err(WorkbenchError::InvalidPath),
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Err(WorkbenchError::InvalidPath);
    }
    Ok(segments.join("/"))
}

/// 对已规范化的目标做最后的本地校验（空、越界、根与无变化重命名）。
fn validate_file_op_target(
    kind: FileOpKind,
    source: &str,
    target: &str,
) -> Result<(), WorkbenchError> {
    if target.is_empty() {
        return Err(WorkbenchError::EmptyPath);
    }
    if target.starts_with('/') || target.starts_with('\\') || target.contains(['\0', '\n', '\r']) {
        return Err(WorkbenchError::InvalidPath);
    }
    let mut chars = target.chars();
    if matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    ) {
        return Err(WorkbenchError::InvalidPath);
    }
    if target == "." || target.split(['/', '\\']).any(|segment| segment == "..") {
        return Err(WorkbenchError::InvalidPath);
    }
    if kind == FileOpKind::Rename && target == source {
        return Err(WorkbenchError::SamePath);
    }
    Ok(())
}

/// Workbench 控制器状态：目录懒加载树 + 选中文件预览 + 编辑/保存 + 文件管理 + 搜索 +
/// 只读 Git，全部用请求代数守卫丢弃过期响应。
pub struct WorkbenchState {
    lang: Lang,
    source: Option<Arc<dyn WorkbenchSource>>,
    started: bool,
    tab: WorkbenchTab,
    tree_generation: u64,
    preview_generation: u64,
    save_generation: u64,
    search_generation: u64,
    git_status_generation: u64,
    git_diff_generation: u64,
    file_op_generation: u64,
    /// key：`""` 为根，其余为工作区相对目录路径。
    dirs: BTreeMap<String, DirState>,
    expanded: BTreeSet<String>,
    selected: Option<String>,
    preview: PreviewState,
    edit: EditState,
    /// 最近一次成功保存的路径；下一次编辑、取消、切换或刷新时清除。
    save_notice: Option<String>,
    search: SearchState,
    search_case_sensitive: bool,
    git_status: GitStatusState,
    git_diff: GitDiffState,
    git_staged: bool,
    file_op: FileOpState,
    /// 任一已接受请求收到 401 后置位，由页面通过 [`WorkbenchState::take_auth_event`] 取走。
    auth_event_pending: bool,
}

impl WorkbenchState {
    /// 用语言与可选数据源构造空状态。
    pub fn new(lang: Lang, source: Option<Arc<dyn WorkbenchSource>>) -> Self {
        Self {
            lang,
            source,
            started: false,
            tab: WorkbenchTab::Files,
            tree_generation: 0,
            preview_generation: 0,
            save_generation: 0,
            search_generation: 0,
            git_status_generation: 0,
            git_diff_generation: 0,
            file_op_generation: 0,
            dirs: BTreeMap::new(),
            expanded: BTreeSet::new(),
            selected: None,
            preview: PreviewState::None,
            edit: EditState::Closed,
            save_notice: None,
            search: SearchState::Idle,
            search_case_sensitive: false,
            git_status: GitStatusState::Idle,
            git_diff: GitDiffState::Idle,
            git_staged: false,
            file_op: FileOpState::Closed,
            auth_event_pending: false,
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

    /// 当前顶层视图。
    pub fn tab(&self) -> WorkbenchTab {
        self.tab
    }

    /// 切换顶层视图；返回是否真的发生了变化（不触发请求，由页面派生加载）。
    pub fn set_tab(&mut self, tab: WorkbenchTab) -> bool {
        if self.tab == tab {
            return false;
        }
        self.tab = tab;
        true
    }

    /// 当前搜索状态。
    pub fn search_state(&self) -> &SearchState {
        &self.search
    }

    /// 下一次搜索是否区分大小写。
    pub fn search_case_sensitive(&self) -> bool {
        self.search_case_sensitive
    }

    /// 切换下一次搜索的大小写选项；返回切换后的值。
    pub fn toggle_search_case_sensitive(&mut self) -> bool {
        self.search_case_sensitive = !self.search_case_sensitive;
        self.search_case_sensitive
    }

    /// 当前 Git 状态加载状态。
    pub fn git_status_state(&self) -> &GitStatusState {
        &self.git_status
    }

    /// 当前 Git 差异加载状态。
    pub fn git_diff_state(&self) -> &GitDiffState {
        &self.git_diff
    }

    /// 当前选择的差异是否为已暂存（index 与 HEAD 之间）。
    pub fn git_staged(&self) -> bool {
        self.git_staged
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

    /// 刷新：清空树、展开、选中、预览、搜索与 Git 结果，并为根目录发出新的加载请求。
    ///
    /// 没有数据源、当前正在保存或文件管理请求在途时返回 `None` 且不改状态。旧请求的
    /// generation 会因此失效；未保存的编辑草稿与打开的文件管理表单随刷新丢弃。当前视图、
    /// 搜索大小写选项与 staged 选择保留；页面会在 Git 视图下随后重新加载只读状态与差异，
    /// 搜索则等待用户再次提交（输入框内容由页面保留）。
    pub fn refresh(&mut self) -> Option<TreeRequest> {
        self.source.as_ref()?;
        if self.is_saving() || self.is_file_op_busy() {
            return None;
        }
        self.tree_generation = self.tree_generation.wrapping_add(1);
        self.preview_generation = self.preview_generation.wrapping_add(1);
        self.save_generation = self.save_generation.wrapping_add(1);
        self.search_generation = self.search_generation.wrapping_add(1);
        self.git_status_generation = self.git_status_generation.wrapping_add(1);
        self.git_diff_generation = self.git_diff_generation.wrapping_add(1);
        self.file_op_generation = self.file_op_generation.wrapping_add(1);
        self.dirs.clear();
        self.expanded.clear();
        self.selected = None;
        self.preview = PreviewState::None;
        self.edit = EditState::Closed;
        self.save_notice = None;
        self.search = SearchState::Idle;
        self.git_status = GitStatusState::Idle;
        self.git_diff = GitDiffState::Idle;
        self.file_op = FileOpState::Closed;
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
        if directory.is_empty() || self.is_file_op_busy() {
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
        if path.is_empty() || self.is_saving() || self.is_file_op_busy() {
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
        if self.is_file_op_busy() {
            return false;
        }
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
        if self.is_file_op_busy() {
            return None;
        }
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
                let error = self.note_error(&error);
                self.edit = EditState::Failed {
                    path: request.path.clone(),
                    content: request.content.clone(),
                    error,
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
            Err(error) => DirState::Failed(self.note_error(&error)),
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
                error: self.note_error(&error),
            },
        };
        true
    }

    /// 校验并开始一次工作区搜索，返回请求供页面派生异步任务。
    ///
    /// 没有数据源时返回 `None` 且不改状态。空查询、超过 1024 字节或含换行/NUL 的查询、
    /// `depth > 16`、`limit` 不在 `1..=200`、或空路径不会发出请求，而是把原因放进
    /// [`SearchState::Failed`]（`BadRequest` / `InvalidPath`）；这些边界与网关一致，真实
    /// 网关仍会校验自己的请求。成功开始后旧搜索的 generation 失效。
    pub fn begin_search(&mut self, query: WorkspaceSearchQuery) -> Option<SearchRequest> {
        self.source.as_ref()?;
        let invalid_query = query.query.is_empty()
            || query.query.len() > WORKSPACE_SEARCH_MAX_QUERY_BYTES
            || query.query.contains(['\0', '\n', '\r']);
        let invalid_path = query.path.is_empty();
        let invalid_bounds = query.depth > WORKSPACE_SEARCH_MAX_DEPTH
            || !(1..=WORKSPACE_SEARCH_MAX_LIMIT).contains(&query.limit);
        if invalid_query || invalid_path || invalid_bounds {
            let error = if invalid_path {
                WorkbenchError::InvalidPath
            } else {
                WorkbenchError::BadRequest
            };
            self.search_generation = self.search_generation.wrapping_add(1);
            self.search = SearchState::Failed { query, error };
            return None;
        }
        self.start_search(query)
    }

    /// 为已经校验过的参数发起新搜索并提升 generation。
    fn start_search(&mut self, query: WorkspaceSearchQuery) -> Option<SearchRequest> {
        self.source.as_ref()?;
        self.search_generation = self.search_generation.wrapping_add(1);
        self.search = SearchState::Loading {
            query: query.clone(),
        };
        Some(SearchRequest {
            generation: self.search_generation,
            query,
        })
    }

    /// 仅当搜索处于失败态时按原参数重试；重试前重新做本地边界校验，因此输入错误不会
    /// 被发往网关，真实网关失败则会重新发出同一请求。
    pub fn retry_search(&mut self) -> Option<SearchRequest> {
        let SearchState::Failed { query, .. } = &self.search else {
            return None;
        };
        let query = query.clone();
        self.begin_search(query)
    }

    /// 应用搜索结果；generation 过期时丢弃并返回 `false`。
    ///
    /// 响应回显的 `query`/`depth`/`limit`/`case_sensitive` 必须与请求一致；`path` 允许被
    /// 网关规范化（例如 `src/` → `src`），所以不做逐字比较。不一致的回显按
    /// `InvalidResponse` 失败呈现，不把别的查询结果当成这次搜索的成功结果。
    pub fn apply_search(
        &mut self,
        request: &SearchRequest,
        result: Result<WorkspaceSearchResults, ClientError>,
    ) -> bool {
        if request.generation != self.search_generation {
            return false;
        }
        self.search = match result {
            Ok(results) => {
                let echoed = results.query == request.query.query
                    && results.depth == request.query.depth
                    && results.limit == request.query.limit
                    && results.case_sensitive == request.query.case_sensitive;
                if echoed {
                    SearchState::Ready(results)
                } else {
                    SearchState::Failed {
                        query: request.query.clone(),
                        error: WorkbenchError::InvalidResponse,
                    }
                }
            }
            Err(error) => {
                let error = self.note_error(&error);
                SearchState::Failed {
                    query: request.query.clone(),
                    error,
                }
            }
        };
        true
    }

    /// 开始一次只读 Git 状态加载；每次调用都会提升 generation，旧状态响应随之失效。
    pub fn load_git_status(&mut self) -> Option<GitStatusRequest> {
        self.source.as_ref()?;
        self.git_status_generation = self.git_status_generation.wrapping_add(1);
        self.git_status = GitStatusState::Loading;
        Some(GitStatusRequest {
            generation: self.git_status_generation,
        })
    }

    /// 同时（重新）加载只读 Git 状态与当前 staged 选择的差异。
    ///
    /// 没有数据源时两者都是 `None` 且不改状态。页面在打开 Git 标签或刷新 Git 时调用。
    pub fn reload_git(&mut self) -> (Option<GitStatusRequest>, Option<GitDiffRequest>) {
        let status = self.load_git_status();
        let diff = self.load_git_diff();
        (status, diff)
    }

    /// 应用 Git 状态结果；generation 过期时丢弃并返回 `false`。
    pub fn apply_git_status(
        &mut self,
        request: &GitStatusRequest,
        result: Result<WorkspaceGitStatus, ClientError>,
    ) -> bool {
        if request.generation != self.git_status_generation {
            return false;
        }
        self.git_status = match result {
            Ok(status) => GitStatusState::Ready(status),
            Err(error) => GitStatusState::Failed(self.note_error(&error)),
        };
        true
    }

    /// 切换 staged 选择并请求对应差异；选择未变时返回 `None`，不重复请求。
    ///
    /// 没有数据源时只更新选择、不发请求。切换会提升差异 generation，因此切换前仍在
    /// 途的差异响应会被 [`WorkbenchState::apply_git_diff`] 丢弃。
    pub fn set_git_staged(&mut self, staged: bool) -> Option<GitDiffRequest> {
        if self.git_staged == staged {
            return None;
        }
        self.git_staged = staged;
        self.load_git_diff()
    }

    /// 为当前 staged 选择发起差异请求并提升 generation。
    fn load_git_diff(&mut self) -> Option<GitDiffRequest> {
        self.source.as_ref()?;
        self.git_diff_generation = self.git_diff_generation.wrapping_add(1);
        self.git_diff = GitDiffState::Loading {
            staged: self.git_staged,
        };
        Some(GitDiffRequest {
            generation: self.git_diff_generation,
            staged: self.git_staged,
        })
    }

    /// 仅当 Git 状态处于失败态时重试。
    pub fn retry_git_status(&mut self) -> Option<GitStatusRequest> {
        if matches!(&self.git_status, GitStatusState::Failed(_)) {
            self.load_git_status()
        } else {
            None
        }
    }

    /// 仅当 Git 差异处于失败态时按当前 staged 选择重试。
    pub fn retry_git_diff(&mut self) -> Option<GitDiffRequest> {
        if matches!(&self.git_diff, GitDiffState::Failed { .. }) {
            self.load_git_diff()
        } else {
            None
        }
    }

    /// 应用差异结果；generation 过期或 staged 选择已变化时丢弃并返回 `false`。
    ///
    /// 成功响应的 `staged` 必须回显本次请求的选择，否则按 `InvalidResponse` 失败处理，
    /// 不把另一侧的差异显示成当前选择的结果。
    pub fn apply_git_diff(
        &mut self,
        request: &GitDiffRequest,
        result: Result<WorkspaceGitDiff, ClientError>,
    ) -> bool {
        if request.generation != self.git_diff_generation || request.staged != self.git_staged {
            return false;
        }
        self.git_diff = match result {
            Ok(diff) if diff.staged == request.staged => GitDiffState::Ready(diff),
            Ok(_) => GitDiffState::Failed {
                staged: request.staged,
                error: WorkbenchError::InvalidResponse,
            },
            Err(error) => {
                let error = self.note_error(&error);
                GitDiffState::Failed {
                    staged: request.staged,
                    error,
                }
            }
        };
        true
    }

    // ----- 文件管理（新建文件/新建目录/重命名/删除） -------------------------

    /// 把真实客户端错误归类为页面类别；401 同时记录待发送的认证事件。
    fn note_error(&mut self, error: &ClientError) -> WorkbenchError {
        let classified = WorkbenchError::classify(error);
        if classified == WorkbenchError::Unauthenticated {
            self.auth_event_pending = true;
        }
        classified
    }

    /// 取出待发送的认证事件；取出后清空，同一批 401 只派发一次。
    pub fn take_auth_event(&mut self) -> Option<WorkbenchEvent> {
        std::mem::take(&mut self.auth_event_pending).then_some(WorkbenchEvent::Unauthenticated)
    }

    /// 当前文件管理表单状态。
    pub fn file_op_state(&self) -> &FileOpState {
        &self.file_op
    }

    /// 是否正在等待文件管理写操作的真实响应。
    pub fn is_file_op_busy(&self) -> bool {
        self.file_op.is_working()
    }

    /// 是否可以打开新的文件管理入口：有数据源、不在保存、没有在途操作且没有已打开的表单。
    pub fn can_begin_file_op(&self) -> bool {
        self.source.is_some()
            && !self.is_saving()
            && !self.is_file_op_busy()
            && matches!(self.file_op, FileOpState::Closed)
    }

    fn open_file_op(
        &mut self,
        kind: FileOpKind,
        source: String,
        source_kind: Option<WorkspaceEntryKind>,
        target: String,
    ) -> bool {
        if !self.can_begin_file_op() {
            return false;
        }
        self.file_op_generation = self.file_op_generation.wrapping_add(1);
        self.file_op = FileOpState::Editing {
            form: FileOpForm {
                kind,
                source,
                source_kind,
                target,
            },
            error: None,
        };
        true
    }

    /// 打开“新建文件”表单（不发出任何请求）。
    pub fn open_create_file(&mut self) -> bool {
        self.open_file_op(FileOpKind::CreateFile, String::new(), None, String::new())
    }

    /// 打开“新建目录”表单（不发出任何请求）。
    pub fn open_create_directory(&mut self) -> bool {
        self.open_file_op(
            FileOpKind::CreateDirectory,
            String::new(),
            None,
            String::new(),
        )
    }

    /// 为既有普通文件或目录打开“重命名”表单；空路径、符号链接或未知条目返回 `false`。
    pub fn open_rename(&mut self, path: &str, kind: WorkspaceEntryKind) -> bool {
        if path.trim().is_empty()
            || !matches!(
                kind,
                WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
            )
        {
            return false;
        }
        self.open_file_op(
            FileOpKind::Rename,
            path.to_owned(),
            Some(kind),
            path.to_owned(),
        )
    }

    /// 为既有普通文件或目录打开删除确认表单；这里只进入二次确认，不会发出请求。
    pub fn open_delete(&mut self, path: &str, kind: WorkspaceEntryKind) -> bool {
        if path.trim().is_empty()
            || !matches!(
                kind,
                WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
            )
        {
            return false;
        }
        self.open_file_op(
            FileOpKind::Delete,
            path.to_owned(),
            Some(kind),
            path.to_owned(),
        )
    }

    /// 取消尚未提交的文件管理表单（编辑中或失败态）；处理中返回 `false`。
    pub fn cancel_file_op(&mut self) -> bool {
        match self.file_op {
            FileOpState::Editing { .. } | FileOpState::Failed { .. } => {
                self.file_op_generation = self.file_op_generation.wrapping_add(1);
                self.file_op = FileOpState::Closed;
                true
            }
            FileOpState::Closed | FileOpState::Working { .. } => false,
        }
    }

    fn submit_kind(&mut self, kind: FileOpKind, raw_target: &str) -> Option<FileOpRequest> {
        if self.source.is_none() || self.is_saving() || self.is_file_op_busy() {
            return None;
        }
        let FileOpState::Editing { form, .. } = &self.file_op else {
            return None;
        };
        if form.kind != kind {
            return None;
        }
        let mut form = form.clone();
        let normalized = if kind == FileOpKind::Delete {
            Ok(form.source.clone())
        } else {
            normalize_workspace_input(raw_target)
        };
        match normalized {
            Ok(target) => {
                if let Err(error) = validate_file_op_target(kind, &form.source, &target) {
                    form.target = target;
                    self.file_op = FileOpState::Editing {
                        form,
                        error: Some(error),
                    };
                    None
                } else {
                    form.target = target;
                    self.start_file_op(form)
                }
            }
            Err(error) => {
                form.target = raw_target.trim().to_owned();
                self.file_op = FileOpState::Editing {
                    form,
                    error: Some(error),
                };
                None
            }
        }
    }

    fn start_file_op(&mut self, form: FileOpForm) -> Option<FileOpRequest> {
        let action = FileOpAction::from_form(&form)?;
        self.file_op_generation = self.file_op_generation.wrapping_add(1);
        self.file_op = FileOpState::Working { form };
        Some(FileOpRequest {
            generation: self.file_op_generation,
            action,
        })
    }

    /// 提交“新建文件”表单；本地校验失败时停留在表单并返回 `None`，不发请求。
    pub fn submit_create_file(&mut self, path: &str) -> Option<FileOpRequest> {
        self.submit_kind(FileOpKind::CreateFile, path)
    }

    /// 提交“新建目录”表单；本地校验失败时停留在表单并返回 `None`，不发请求。
    pub fn submit_create_directory(&mut self, path: &str) -> Option<FileOpRequest> {
        self.submit_kind(FileOpKind::CreateDirectory, path)
    }

    /// 提交通知“重命名”表单的新路径；本地校验失败时不发请求。
    pub fn submit_rename(&mut self, to: &str) -> Option<FileOpRequest> {
        self.submit_kind(FileOpKind::Rename, to)
    }

    /// 确认删除并发出请求；只有先调用 [`Self::open_delete`] 打开确认表单后才返回请求。
    pub fn confirm_delete(&mut self) -> Option<FileOpRequest> {
        self.submit_kind(FileOpKind::Delete, "")
    }

    /// 按失败表单的原参数重试；仅失败态可用，且保存中返回 `None`。
    pub fn retry_file_op(&mut self) -> Option<FileOpRequest> {
        if self.source.is_none() || self.is_saving() || self.is_file_op_busy() {
            return None;
        }
        let FileOpState::Failed { form, .. } = &self.file_op else {
            return None;
        };
        let form = form.clone();
        self.start_file_op(form)
    }

    /// 应用文件管理结果；generation 过期、表单已变化或参数不符时丢弃并返回
    /// [`FileOpApply::Stale`]。
    ///
    /// 服务端失败（含 401）保留表单并返回 [`FileOpApply::Failed`]，可重试或取消；成功回执
    /// 必须回显请求（[`FileOpOutcome::confirms`]），否则按 `InvalidResponse` 失败且不刷新。
    /// 只有确认成功后才会关闭表单、清空预览/草稿/搜索/Git 缓存并重新加载根目录；返回的
    /// 根目录请求必须由页面立即派发，否则树会停留在 `Loading`。
    pub fn apply_file_op(
        &mut self,
        request: &FileOpRequest,
        outcome: Result<FileOpOutcome, ClientError>,
    ) -> FileOpApply {
        if request.generation != self.file_op_generation {
            return FileOpApply::Stale;
        }
        let FileOpState::Working { form } = &self.file_op else {
            return FileOpApply::Stale;
        };
        if FileOpAction::from_form(form).as_ref() != Some(&request.action) {
            return FileOpApply::Stale;
        }
        let form = form.clone();
        match outcome {
            Ok(outcome) => {
                if !outcome.confirms(&request.action) {
                    self.file_op = FileOpState::Failed {
                        form,
                        error: WorkbenchError::InvalidResponse,
                    };
                    return FileOpApply::Failed;
                }
                self.file_op = FileOpState::Closed;
                let refresh = self.refresh();
                FileOpApply::Succeeded { refresh }
            }
            Err(error) => {
                let error = self.note_error(&error);
                self.file_op = FileOpState::Failed { form, error };
                FileOpApply::Failed
            }
        }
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
    search_query: Option<Entity<InputState>>,
    search_path: Option<Entity<InputState>>,
    search_depth: Option<Entity<InputState>>,
    search_limit: Option<Entity<InputState>>,
    _search_subscriptions: Vec<Subscription>,
    input_lang: Option<Lang>,
    file_op_input: Option<Entity<InputState>>,
    _file_op_subscription: Option<Subscription>,
    file_op_input_lang: Option<Lang>,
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
            search_query: None,
            search_path: None,
            search_depth: None,
            search_limit: None,
            _search_subscriptions: Vec::new(),
            input_lang: None,
            file_op_input: None,
            _file_op_subscription: None,
            file_op_input_lang: None,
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
            search_query: None,
            search_path: None,
            search_depth: None,
            search_limit: None,
            _search_subscriptions: Vec::new(),
            input_lang: None,
            file_op_input: None,
            _file_op_subscription: None,
            file_op_input_lang: None,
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
        let tab = self.state.tab();
        if let Some(request) = self.state.refresh() {
            self.spawn_tree(request, cx);
            if tab == WorkbenchTab::Git {
                self.reload_git(cx);
            }
            cx.notify();
        }
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(request) = self.state.refresh() {
            self.spawn_tree(request, cx);
        }
    }

    /// 同时刷新只读 Git 状态与当前 staged 选择的差异。
    fn reload_git(&mut self, cx: &mut Context<Self>) {
        let (status, diff) = self.state.reload_git();
        if let Some(request) = status {
            self.spawn_git_status(request, cx);
        }
        if let Some(request) = diff {
            self.spawn_git_diff(request, cx);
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
                let applied = page.state.apply_tree(&request, result);
                page.emit_auth_event(cx);
                if applied {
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
                let applied = page.state.apply_preview(&request, result);
                page.emit_auth_event(cx);
                if applied {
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
                let applied = page.state.apply_save(&request, result);
                page.emit_auth_event(cx);
                if applied {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn spawn_search(&mut self, request: SearchRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.search_workspace(request.query()).await;
            let _ = this.update(cx, |page, cx| {
                let applied = page.state.apply_search(&request, result);
                page.emit_auth_event(cx);
                if applied {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn spawn_git_status(&mut self, request: GitStatusRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.git_workspace_status().await;
            let _ = this.update(cx, |page, cx| {
                let applied = page.state.apply_git_status(&request, result);
                page.emit_auth_event(cx);
                if applied {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn spawn_git_diff(&mut self, request: GitDiffRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = source.git_workspace_diff(request.staged()).await;
            let _ = this.update(cx, |page, cx| {
                let applied = page.state.apply_git_diff(&request, result);
                page.emit_auth_event(cx);
                if applied {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 把控制器记录的 401 事件发给宿主（Shell），每次 401 只发一次。
    fn emit_auth_event(&mut self, cx: &mut Context<Self>) {
        if let Some(event) = self.state.take_auth_event() {
            cx.emit(event);
        }
    }

    /// 把一次文件管理请求分派到真实数据源，并把类型化结果交回控制器。
    fn spawn_file_op(&mut self, request: FileOpRequest, cx: &mut Context<Self>) {
        let Some(source) = self.state.source() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let outcome = match request.action() {
                FileOpAction::CreateFile { path, content } => source
                    .create_workspace_file(path, content)
                    .await
                    .map(FileOpOutcome::File),
                FileOpAction::CreateDirectory { path } => source
                    .create_workspace_directory(path)
                    .await
                    .map(FileOpOutcome::Directory),
                FileOpAction::Rename { from, to } => source
                    .rename_workspace_entry(from, to)
                    .await
                    .map(FileOpOutcome::Rename),
                FileOpAction::Delete { path } => source
                    .delete_workspace_entry(path)
                    .await
                    .map(FileOpOutcome::Delete),
            };
            let _ = this.update(cx, |page, cx| {
                let applied = page.state.apply_file_op(&request, outcome);
                page.emit_auth_event(cx);
                match applied {
                    FileOpApply::Succeeded {
                        refresh: Some(refresh),
                    } => {
                        page.spawn_tree(refresh, cx);
                        cx.notify();
                    }
                    FileOpApply::Succeeded { refresh: None } | FileOpApply::Failed => cx.notify(),
                    FileOpApply::Stale => {}
                }
            });
        })
        .detach();
    }

    /// 懒创建文件管理表单的单行路径输入，并在语言变化时更新占位文案。
    fn ensure_file_op_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.state.lang();
        let s = strings(lang);
        if self.file_op_input.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(s.file_op_path_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut WorkbenchPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_file_op(cx);
                    }
                },
            );
            self.file_op_input = Some(input);
            self._file_op_subscription = Some(subscription);
        }
        if self.file_op_input_lang != Some(lang)
            && let Some(input) = &self.file_op_input
        {
            input.update(cx, |state, cx| {
                state.set_placeholder(s.file_op_path_placeholder, window, cx)
            });
            self.file_op_input_lang = Some(lang);
        }
    }

    /// 重置并聚焦文件管理输入（打开表单时调用）。
    fn set_file_op_input(&mut self, value: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_file_op_input(window, cx);
        if let Some(input) = &self.file_op_input {
            let value = value.to_owned();
            input.update(cx, |state, cx| {
                state.set_value(value, window, cx);
                state.focus(window, cx);
            });
        }
    }

    fn on_new_file_click(&mut self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.open_create_file() {
            self.set_file_op_input("", window, cx);
            cx.notify();
        }
    }

    fn on_new_directory_click(
        &mut self,
        _: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.open_create_directory() {
            self.set_file_op_input("", window, cx);
            cx.notify();
        }
    }

    fn on_rename_click(
        &mut self,
        path: &str,
        kind: WorkspaceEntryKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.open_rename(path, kind) {
            self.set_file_op_input(path, window, cx);
            cx.notify();
        }
    }

    fn on_delete_click(
        &mut self,
        path: &str,
        kind: WorkspaceEntryKind,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.open_delete(path, kind) {
            cx.notify();
        }
    }

    fn on_file_op_cancel(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.state.cancel_file_op() {
            cx.notify();
        }
    }

    /// 以真实输入框当前值为准提交；本地校验失败时控制器保留表单并显示错误。
    fn submit_file_op(&mut self, cx: &mut Context<Self>) {
        let value = self
            .file_op_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        let kind = match self.state.file_op_state() {
            FileOpState::Editing { form, .. } => Some(form.kind()),
            _ => None,
        };
        let request = match kind {
            Some(FileOpKind::CreateFile) => self.state.submit_create_file(&value),
            Some(FileOpKind::CreateDirectory) => self.state.submit_create_directory(&value),
            Some(FileOpKind::Rename) => self.state.submit_rename(&value),
            Some(FileOpKind::Delete) => self.state.confirm_delete(),
            None => None,
        };
        if let Some(request) = request {
            self.spawn_file_op(request, cx);
        }
        cx.notify();
    }

    fn on_file_op_submit(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.submit_file_op(cx);
    }

    fn on_file_op_retry(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(request) = self.state.retry_file_op() {
            self.spawn_file_op(request, cx);
        }
        cx.notify();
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

    fn on_tab_click(&mut self, tab: WorkbenchTab, cx: &mut Context<Self>) {
        if self.state.set_tab(tab) && tab == WorkbenchTab::Git {
            // 首次进入（或从其他标签切回）Git 时加载真实只读状态与差异。
            self.reload_git(cx);
        }
        cx.notify();
    }

    /// 懒创建搜索表单的单行输入，并在输入变化或切换语言时更新占位文案。
    fn ensure_search_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lang = self.state.lang();
        let s = strings(lang);
        if self.search_query.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(s.search_query_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut WorkbenchPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_search_submit(cx);
                    }
                },
            );
            self.search_query = Some(input);
            self._search_subscriptions.push(subscription);
        }
        if self.search_path.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(s.search_path_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut WorkbenchPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_search_submit(cx);
                    }
                },
            );
            self.search_path = Some(input);
            self._search_subscriptions.push(subscription);
        }
        if self.search_depth.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(s.search_depth_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut WorkbenchPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_search_submit(cx);
                    }
                },
            );
            self.search_depth = Some(input);
            self._search_subscriptions.push(subscription);
        }
        if self.search_limit.is_none() {
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(s.search_limit_placeholder));
            let subscription = cx.subscribe(
                &input,
                |this: &mut WorkbenchPage, _input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.on_search_submit(cx);
                    }
                },
            );
            self.search_limit = Some(input);
            self._search_subscriptions.push(subscription);
        }
        if self.input_lang != Some(lang) {
            let s = strings(lang);
            let placeholders = [
                (self.search_query.as_ref(), s.search_query_placeholder),
                (self.search_path.as_ref(), s.search_path_placeholder),
                (self.search_depth.as_ref(), s.search_depth_placeholder),
                (self.search_limit.as_ref(), s.search_limit_placeholder),
            ];
            for (input, placeholder) in placeholders {
                if let Some(input) = input {
                    input.update(cx, |state, cx| {
                        state.set_placeholder(placeholder, window, cx)
                    });
                }
            }
            self.input_lang = Some(lang);
        }
    }

    fn search_query_text(&self, cx: &App) -> String {
        self.search_query
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn search_path_text(&self, cx: &App) -> String {
        self.search_path
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn search_depth_text(&self, cx: &App) -> String {
        self.search_depth
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    fn search_limit_text(&self, cx: &App) -> String {
        self.search_limit
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default()
    }

    /// 从真实输入框读取查询参数并走控制器校验；数字无法解析时用越界哨兵值让控制器
    /// 以本地 `BadRequest` 拒绝，而不发出格式错误的请求。
    fn on_search_submit(&mut self, cx: &mut Context<Self>) {
        if !self.state.has_source() {
            return;
        }
        let query_text = self.search_query_text(cx);
        let path_text = self.search_path_text(cx);
        let path = if path_text.trim().is_empty() {
            ".".to_owned()
        } else {
            path_text.trim().to_owned()
        };
        let depth_text = self.search_depth_text(cx);
        let limit_text = self.search_limit_text(cx);
        let depth = if depth_text.trim().is_empty() {
            WORKSPACE_SEARCH_DEFAULT_DEPTH
        } else {
            depth_text.trim().parse::<u32>().unwrap_or(u32::MAX)
        };
        let limit = if limit_text.trim().is_empty() {
            WORKSPACE_SEARCH_DEFAULT_LIMIT
        } else {
            limit_text.trim().parse::<u32>().unwrap_or(0)
        };
        let query = WorkspaceSearchQuery {
            query: query_text,
            path,
            depth,
            limit,
            case_sensitive: self.state.search_case_sensitive(),
        };
        if let Some(request) = self.state.begin_search(query) {
            self.spawn_search(request, cx);
        }
        cx.notify();
    }

    fn on_search_click(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.on_search_submit(cx);
    }

    fn on_search_case_toggle(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.state.toggle_search_case_sensitive();
        cx.notify();
    }

    fn on_search_retry(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(request) = self.state.retry_search() {
            self.spawn_search(request, cx);
            cx.notify();
        }
    }

    fn on_search_result_click(&mut self, path: &str, cx: &mut Context<Self>) {
        // 命中项走与文件树完全相同的选中/预览链路；越界、二进制或过大由真实读取报错。
        if let Some(request) = self.state.select_file(path) {
            self.spawn_preview(request, cx);
        }
        cx.notify();
    }

    fn on_git_toggle(&mut self, staged: bool, cx: &mut Context<Self>) {
        if let Some(request) = self.state.set_git_staged(staged) {
            self.spawn_git_diff(request, cx);
        }
        cx.notify();
    }

    fn on_git_retry(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.reload_git(cx);
        cx.notify();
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

    /// 文件 / 搜索 / Git 顶层标签。未连接时仍可切换以查看各面板的诚实未连接说明。
    fn tab_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let active = self.state.tab();
        let tabs = [
            (
                WorkbenchTab::Files,
                s.tab_files,
                "workbench-tab-files",
                "workbench.tab.files",
            ),
            (
                WorkbenchTab::Search,
                s.tab_search,
                "workbench-tab-search",
                "workbench.tab.search",
            ),
            (
                WorkbenchTab::Git,
                s.tab_git,
                "workbench-tab-git",
                "workbench.tab.git",
            ),
        ];
        let mut row = div()
            .id("workbench-tabs")
            .accessibility_id("workbench.tabs")
            .flex_row_dir(cx)
            .items_center()
            .gap(px(6.0))
            .w_full()
            .min_w_0()
            .px(px(20.0))
            .pb(px(6.0));
        for (tab, label, id, accessibility_id) in tabs {
            let button = if tab == active {
                Button::outline(id, palette)
            } else {
                Button::ghost(id, palette)
            };
            let button = button
                .label(label)
                .size(ButtonSize::Sm)
                .accessibility_id(accessibility_id)
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| this.on_tab_click(tab, cx)),
                );
            row = row.child(button);
        }
        row.into_any_element()
    }

    fn body(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let narrow = window.viewport_size().width.as_f32() < NARROW_LAYOUT_WIDTH;
        match self.state.tab() {
            WorkbenchTab::Files => {
                let tree = self.tree_pane(window, cx);
                let preview = self.preview_pane(window, cx);
                self.split_body(
                    tree,
                    preview,
                    TREE_PANE_WIDTH,
                    NARROW_TREE_HEIGHT,
                    narrow,
                    cx,
                )
            }
            WorkbenchTab::Search => {
                let search = self.search_pane(window, cx);
                let preview = self.preview_pane(window, cx);
                self.split_body(
                    search,
                    preview,
                    SEARCH_PANE_WIDTH,
                    NARROW_PANEL_HEIGHT,
                    narrow,
                    cx,
                )
            }
            WorkbenchTab::Git => {
                let git = self.git_pane(cx);
                let diff = self.git_diff_pane(window, cx);
                self.split_body(git, diff, GIT_PANE_WIDTH, NARROW_PANEL_HEIGHT, narrow, cx)
            }
        }
    }

    /// 左右分栏的通用外壳：宽布局为固定宽度左栏 + 弹性右栏；窄布局上下堆叠。
    fn split_body(
        &self,
        left: AnyElement,
        right: AnyElement,
        left_width: f32,
        narrow_height: f32,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
                        .h(px(narrow_height))
                        .min_h_0()
                        .child(left),
                )
                .child(div().v_flex().flex_1().min_h_0().w_full().child(right))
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
                        .w(px(left_width))
                        .flex_none()
                        .h_full()
                        .min_h_0()
                        .child(left),
                )
                .child(
                    div()
                        .v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .min_h_0()
                        .child(right),
                )
                .into_any_element()
        }
    }

    /// 文件管理表单/确认面板：新建文件、新建目录、重命名与永久删除二次确认。
    ///
    /// 处理中（[`FileOpState::Working`]）所有输入与按钮禁用；删除必须由用户在面板中再次
    /// 点击“永久删除”才会调用真实删除；失败时保留表单并提供真实重试。
    fn file_op_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let (form, error, working, failed) = match self.state.file_op_state() {
            FileOpState::Closed => return None,
            FileOpState::Editing { form, error } => (form.clone(), *error, false, false),
            FileOpState::Working { form } => (form.clone(), None, true, false),
            FileOpState::Failed { form, error } => (form.clone(), Some(*error), false, true),
        };
        let kind = form.kind();
        let source_kind = form.source_kind();
        if kind != FileOpKind::Delete {
            self.ensure_file_op_input(window, cx);
        }
        let title = match kind {
            FileOpKind::CreateFile => s.new_file,
            FileOpKind::CreateDirectory => s.new_folder,
            FileOpKind::Rename => s.rename,
            FileOpKind::Delete => s.delete,
        };
        let hint = match kind {
            FileOpKind::CreateFile => Some(s.new_file_hint),
            FileOpKind::CreateDirectory => Some(s.new_folder_hint),
            FileOpKind::Rename => Some(s.rename_hint),
            FileOpKind::Delete => None,
        };
        let input_disabled = working || failed;
        let mut panel = div()
            .id("workbench-file-op")
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .mx(px(8.0))
            .mb(px(8.0))
            .p(px(10.0))
            .rounded(px(DSH_RADIUS_LG))
            .border(px(0.5))
            .border_color(color(palette.border.l2))
            .bg(color(palette.bg.layer_2))
            .child(
                apply_type(
                    div().text_color(color(palette.label.primary)),
                    DSH_TYPE_SMALL_STRONG,
                )
                .child(title),
            );
        if let Some(hint) = hint {
            panel = panel.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO,
                )
                .child(hint),
            );
        }
        if kind == FileOpKind::Delete {
            panel = panel
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.primary)),
                        DSH_TYPE_SMALL_STRONG,
                    )
                    .child(form.source().to_owned()),
                )
                .child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.accessible.error)),
                        DSH_TYPE_SMALL_STRONG,
                    )
                    .child(s.delete_warning),
                );
            if source_kind == Some(WorkspaceEntryKind::Directory) {
                panel = panel.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(s.delete_dir_note),
                );
            }
        } else {
            if kind == FileOpKind::Rename {
                panel = panel.child(
                    apply_type(
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_color(color(palette.label.tertiary)),
                        DSH_TYPE_MICRO,
                    )
                    .child(form.source().to_owned()),
                );
            }
            if let Some(input) = &self.file_op_input {
                panel = panel.child(
                    InputField::new(input, palette)
                        .disabled(input_disabled)
                        .aria_label(s.file_op_path_placeholder)
                        .accessibility_id("workbench.file_op.path"),
                );
            }
        }
        if working {
            panel = panel.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO,
                )
                .child(s.working),
            );
        }
        if let Some(error) = error {
            panel = panel.child(
                div()
                    .id("workbench-file-op-error")
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div()
                                .whitespace_normal()
                                .text_color(color(palette.accessible.error)),
                            DSH_TYPE_SMALL,
                        )
                        .child(error.message(lang)),
                    ),
            );
        }
        let primary_label = match kind {
            FileOpKind::CreateFile | FileOpKind::CreateDirectory => s.create,
            FileOpKind::Rename => s.rename,
            FileOpKind::Delete => s.delete_confirm,
        };
        let primary_disabled = working || self.state.is_saving() || !self.state.has_source();
        let primary = if kind == FileOpKind::Delete {
            Button::danger("workbench-file-op-submit", palette)
        } else {
            Button::primary("workbench-file-op-submit", palette)
        };
        let primary = primary
            .label(if working { s.working } else { primary_label })
            .size(ButtonSize::Sm)
            .disabled(primary_disabled)
            .accessibility_id("workbench.file_op.submit")
            .on_click(cx.listener(Self::on_file_op_submit));
        let mut buttons = div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(6.0))
            .w_full()
            .min_w_0()
            .child(primary);
        if failed {
            buttons = buttons.child(
                Button::outline("workbench-file-op-retry", palette)
                    .label(s.retry)
                    .icon(IconKind::Refresh)
                    .size(ButtonSize::Sm)
                    .disabled(self.state.is_saving())
                    .accessibility_id("workbench.file_op.retry")
                    .on_click(cx.listener(Self::on_file_op_retry)),
            );
        }
        buttons = buttons.child(
            Button::ghost("workbench-file-op-cancel", palette)
                .label(s.cancel)
                .size(ButtonSize::Sm)
                .disabled(working)
                .accessibility_id("workbench.file_op.cancel")
                .on_click(cx.listener(Self::on_file_op_cancel)),
        );
        panel = panel.child(buttons);
        Some(panel.into_any_element())
    }

    fn tree_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let mut rows: Vec<AnyElement> = Vec::new();
        if self.state.has_source() {
            self.collect_dir_rows("", 0, &mut rows, window, cx);
        } else {
            rows.push(note_row(palette, s.not_connected, 0, false));
            rows.push(note_row(palette, s.not_connected_hint, 0, false));
        }
        let file_op_panel = self.file_op_panel(window, cx);
        let can_begin_file_op = self.state.can_begin_file_op();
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
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .px(px(10.0))
                    .pb(px(6.0))
                    .child(
                        Button::ghost("workbench-new-file", palette)
                            .label(s.new_file)
                            .icon(IconKind::Plus)
                            .size(ButtonSize::Sm)
                            .disabled(!can_begin_file_op)
                            .accessibility_id("workbench.new_file")
                            .on_click(cx.listener(Self::on_new_file_click)),
                    )
                    .child(
                        Button::ghost("workbench-new-directory", palette)
                            .label(s.new_folder)
                            .icon(IconKind::Folder)
                            .size(ButtonSize::Sm)
                            .disabled(!can_begin_file_op)
                            .accessibility_id("workbench.new_directory")
                            .on_click(cx.listener(Self::on_new_directory_click)),
                    ),
            )
            .when_some(file_op_panel, |this, panel| this.child(panel))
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
        if matches!(
            entry.kind,
            WorkspaceEntryKind::File | WorkspaceEntryKind::Directory
        ) {
            let can_begin = self.state.can_begin_file_op();
            let rename_path = entry.path.clone();
            let delete_path = entry.path.clone();
            let row_kind = entry.kind;
            row = row
                .child(
                    Button::ghost(format!("workbench-rename:{}", entry.path), palette)
                        .label(s.rename)
                        .size(ButtonSize::Sm)
                        .disabled(!can_begin)
                        .aria_label(format!("{} {}", s.rename, entry.name))
                        .accessibility_id(format!("workbench.row.rename.{}", entry.path))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.on_rename_click(&rename_path, row_kind, window, cx);
                        })),
                )
                .child(
                    Button::ghost(format!("workbench-delete:{}", entry.path), palette)
                        .label(s.delete)
                        .size(ButtonSize::Sm)
                        .disabled(!can_begin)
                        .aria_label(format!("{} {}", s.delete, entry.name))
                        .accessibility_id(format!("workbench.row.delete.{}", entry.path))
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.on_delete_click(&delete_path, row_kind, window, cx);
                        })),
                );
        }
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

    /// 搜索面板：真实查询表单 + 加载/空/截断/失败状态 + 可点击命中列表。
    fn search_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let connected = self.state.has_source();
        if connected {
            self.ensure_search_inputs(window, cx);
        }
        let case_on = self.state.search_case_sensitive();

        let mut form = div()
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .px(px(12.0))
            .pb(px(8.0));
        if connected {
            if let Some(input) = self.search_query.as_ref() {
                form = form.child(
                    InputField::new(input, palette)
                        .aria_label(s.search_query_placeholder)
                        .accessibility_id("workbench.search.query"),
                );
            }
            if let Some(input) = self.search_path.as_ref() {
                form = form.child(
                    InputField::new(input, palette)
                        .aria_label(s.search_path_placeholder)
                        .accessibility_id("workbench.search.path"),
                );
            }
            let depth_field = self.search_depth.as_ref().map(|input| {
                InputField::new(input, palette)
                    .aria_label(s.search_depth_placeholder)
                    .accessibility_id("workbench.search.depth")
                    .into_any_element()
            });
            let limit_field = self.search_limit.as_ref().map(|input| {
                InputField::new(input, palette)
                    .aria_label(s.search_limit_placeholder)
                    .accessibility_id("workbench.search.limit")
                    .into_any_element()
            });
            if depth_field.is_some() || limit_field.is_some() {
                let mut bounds = div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0();
                if let Some(field) = depth_field {
                    bounds = bounds.child(div().flex_1().min_w_0().child(field));
                }
                if let Some(field) = limit_field {
                    bounds = bounds.child(div().flex_1().min_w_0().child(field));
                }
                form = form.child(bounds);
            }
            form = form.child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        Button::ghost("workbench-search-case", palette)
                            .label(if case_on {
                                s.case_sensitive_on
                            } else {
                                s.case_sensitive_off
                            })
                            .size(ButtonSize::Sm)
                            .accessibility_id("workbench.search.case")
                            .on_click(cx.listener(Self::on_search_case_toggle)),
                    )
                    .child(
                        Button::primary("workbench-search-submit", palette)
                            .label(s.search)
                            .size(ButtonSize::Sm)
                            .accessibility_id("workbench.search.submit")
                            .on_click(cx.listener(Self::on_search_click)),
                    ),
            );
            form = form.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(s.search_hint),
            );
        }

        let mut rows: Vec<AnyElement> = Vec::new();
        if !connected {
            rows.push(note_row(palette, s.not_connected, 0, false));
            rows.push(note_row(palette, s.not_connected_hint, 0, false));
        } else {
            match self.state.search_state().clone() {
                SearchState::Idle => rows.push(note_row(palette, s.search_idle, 0, false)),
                SearchState::Loading { query } => {
                    rows.push(note_row(palette, s.search_loading, 0, false));
                    rows.push(note_row(palette, query.query, 0, false));
                }
                SearchState::Failed { query, error } => {
                    rows.push(note_row(palette, error.message(lang), 0, true));
                    rows.push(note_row(palette, query.query, 0, false));
                    rows.push(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(12.0))
                            .pb(px(4.0))
                            .child(
                                Button::outline("workbench-search-retry", palette)
                                    .label(s.retry)
                                    .icon(IconKind::Refresh)
                                    .size(ButtonSize::Sm)
                                    .accessibility_id("workbench.search.retry")
                                    .on_click(cx.listener(Self::on_search_retry)),
                            )
                            .into_any_element(),
                    );
                }
                SearchState::Ready(results) => {
                    rows.push(note_row(palette, search_summary(lang, &results), 0, false));
                    if results.matches.is_empty() {
                        rows.push(note_row(palette, s.search_empty, 0, false));
                    }
                    for (index, item) in results.matches.iter().enumerate() {
                        rows.push(self.search_result_row(index, item, window, cx));
                    }
                    if results.truncated {
                        rows.push(note_row(palette, s.search_truncated, 0, false));
                    }
                }
            }
        }

        div()
            .id("workbench-search-pane")
            .accessibility_id("workbench.search")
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
                        .child(s.search_title),
                    ),
            )
            .child(form)
            .child(
                div()
                    .id("workbench-search-results")
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
                    .overflow_y_scroll()
                    .p(px(6.0))
                    .children(rows),
            )
            .into_any_element()
    }

    /// 一条搜索命中：名称/内容类别、`path:line`、截断后的行文本；点击走真实文件读取。
    fn search_result_row(
        &self,
        index: usize,
        item: &chiron_client::WorkspaceSearchMatch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let focus = keyed_focus_handle(
            window,
            cx,
            focus_key("workbench-search-result", &format!("{index}:{}", item.path)),
        );
        let hover = palette.interactive.hover;
        let active = palette.interactive.active;
        let focus_color = color(palette.state.business_primary);
        let path = item.path.clone();
        let (kind_label, position) = match item.kind {
            WorkspaceSearchMatchKind::Name => (s.name_match, item.path.clone()),
            WorkspaceSearchMatchKind::Content => (
                s.content_match,
                format!(
                    "{}:{}",
                    item.path,
                    item.line.map(|line| line.to_string()).unwrap_or_default()
                ),
            ),
        };
        let aria_label = format!("{kind_label} {position}");
        let mut row = div()
            .id(format!("workbench-search-result:{index}"))
            .accessibility_id(format!("workbench.search.result.{index}"))
            .aria_label(aria_label)
            .role(Role::Button)
            .v_flex()
            .w_full()
            .min_w_0()
            .gap(px(2.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(px(DSH_RADIUS_MD))
            .tab_index(0)
            .cursor_pointer()
            .track_focus(&focus)
            .hover(move |style| style.bg(color(hover)))
            .active(move |style| style.bg(color(active)))
            .focus_visible(move |style| style.shadow(vec![focus_ring(focus_color)]))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.on_search_result_click(&path, cx);
            }))
            .child(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(6.0))
                    .w_full()
                    .min_w_0()
                    .child(
                        apply_type(
                            div().flex_none().text_color(color(palette.label.tertiary)),
                            DSH_TYPE_MICRO_STRONG,
                        )
                        .child(kind_label),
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
                        .child(position),
                    ),
            );
        if let Some(text) = &item.text {
            row = row.child(
                apply_type(
                    div()
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(color(palette.label.secondary)),
                    DSH_TYPE_SMALL,
                )
                .child(text.clone()),
            );
        }
        row.into_any_element()
    }

    /// 只读 Git 面板：分支/HEAD/分离/clean、变更条目（未跟踪/冲突标记）与真实失败状态。
    fn git_pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let connected = self.state.has_source();
        let mut rows: Vec<AnyElement> = Vec::new();
        if !connected {
            rows.push(note_row(palette, s.not_connected, 0, false));
            rows.push(note_row(palette, s.not_connected_hint, 0, false));
        } else {
            match self.state.git_status_state() {
                GitStatusState::Idle => rows.push(note_row(palette, s.git_idle, 0, false)),
                GitStatusState::Loading => rows.push(note_row(palette, s.git_loading, 0, false)),
                GitStatusState::Failed(error) => {
                    rows.push(note_row(palette, error.message(lang), 0, true));
                    rows.push(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(12.0))
                            .pb(px(4.0))
                            .child(
                                Button::outline("workbench-git-retry", palette)
                                    .label(s.retry)
                                    .icon(IconKind::Refresh)
                                    .size(ButtonSize::Sm)
                                    .accessibility_id("workbench.git.retry")
                                    .on_click(cx.listener(Self::on_git_retry)),
                            )
                            .into_any_element(),
                    );
                }
                GitStatusState::Ready(status) => {
                    let branch = status
                        .branch
                        .clone()
                        .unwrap_or_else(|| s.git_no_branch.to_owned());
                    rows.push(git_info_row(palette, cx, s.git_branch, branch));
                    if status.detached {
                        rows.push(note_row(palette, s.git_detached, 0, false));
                    }
                    let head = status
                        .head
                        .clone()
                        .unwrap_or_else(|| s.git_initial.to_owned());
                    rows.push(git_info_row(palette, cx, s.git_head, head));
                    if status.clean {
                        rows.push(note_row(palette, s.git_clean, 0, false));
                    } else {
                        rows.push(note_row(
                            palette,
                            git_entries_summary(lang, status.entries.len()),
                            0,
                            false,
                        ));
                    }
                    for entry in &status.entries {
                        rows.push(self.git_entry_row(entry, cx));
                    }
                    if status.truncated {
                        rows.push(note_row(palette, s.git_entries_truncated, 0, false));
                    }
                }
            }
        }

        div()
            .id("workbench-git-pane")
            .accessibility_id("workbench.git")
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
                    .justify_between()
                    .w_full()
                    .min_w_0()
                    .px(px(14.0))
                    .py(px(9.0))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(s.git_title),
                    )
                    .child(
                        Button::ghost("workbench-git-refresh", palette)
                            .label(s.refresh)
                            .icon(IconKind::Refresh)
                            .size(ButtonSize::Sm)
                            .disabled(!connected)
                            .accessibility_id("workbench.git.refresh")
                            .on_click(cx.listener(Self::on_git_retry)),
                    ),
            )
            .child(
                div()
                    .id("workbench-git-body")
                    .v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .min_w_0()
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
                    .child(s.git_read_only_hint),
                ),
            )
            .into_any_element()
    }

    /// 一条 Git 变更：porcelain v2 状态字符、路径、未跟踪/冲突标记与可选原始路径。
    fn git_entry_row(
        &self,
        entry: &chiron_client::WorkspaceGitStatusEntry,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = self.palette;
        let s = strings(self.state.lang());
        let status_tone = if entry.conflicted {
            palette.accessible.error
        } else if entry.untracked {
            palette.label.secondary
        } else {
            palette.label.primary
        };
        let mut path_column = div().v_flex().flex_1().min_w_0().child(
            apply_type(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(color(palette.label.primary)),
                DSH_TYPE_CONTROL,
            )
            .child(entry.path.clone()),
        );
        if let Some(orig_path) = &entry.orig_path {
            path_column = path_column.child(
                apply_type(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(color(palette.label.tertiary)),
                    DSH_TYPE_MICRO,
                )
                .child(format!("← {orig_path}")),
            );
        }
        let mut row = div()
            .flex_row_dir(cx)
            .items_center()
            .gap(px(8.0))
            .w_full()
            .min_w_0()
            .px(px(8.0))
            .py(px(4.0))
            .child(
                div()
                    .flex_none()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(DSH_RADIUS_MD))
                    .bg(color(palette.bg.layer_2))
                    .child(
                        apply_type(div().text_color(color(status_tone)), DSH_TYPE_MICRO_STRONG)
                            .child(entry.status.clone()),
                    ),
            )
            .child(path_column);
        if entry.untracked {
            row = row.child(
                apply_type(
                    div().flex_none().text_color(color(palette.label.secondary)),
                    DSH_TYPE_MICRO_STRONG,
                )
                .child(s.git_untracked),
            );
        }
        if entry.conflicted {
            row = row.child(
                apply_type(
                    div()
                        .flex_none()
                        .text_color(color(palette.accessible.error)),
                    DSH_TYPE_MICRO_STRONG,
                )
                .child(s.git_conflict),
            );
        }
        row.into_any_element()
    }

    /// 只读差异面板：未暂存/已暂存切换、加载/空/失败状态与真实统一 diff。
    fn git_diff_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let lang = self.state.lang();
        let s = strings(lang);
        let connected = self.state.has_source();
        let staged = self.state.git_staged();
        let content: AnyElement = if !connected {
            self.center_note(
                palette,
                IconKind::Info,
                s.not_connected,
                s.not_connected_hint,
            )
        } else {
            match self.state.git_diff_state() {
                GitDiffState::Idle => self.center_note(
                    palette,
                    IconKind::Info,
                    s.git_diff_idle,
                    s.git_read_only_hint,
                ),
                GitDiffState::Loading { .. } => {
                    self.center_note(palette, IconKind::Info, s.git_diff_loading, "")
                }
                GitDiffState::Failed { error, .. } => {
                    let retry = Button::outline("workbench-git-diff-retry", palette)
                        .label(s.retry)
                        .icon(IconKind::Refresh)
                        .size(ButtonSize::Sm)
                        .accessibility_id("workbench.git.diff.retry")
                        .on_click(cx.listener(Self::on_git_retry));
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
                        .child(retry)
                        .into_any_element()
                }
                GitDiffState::Ready(diff) => {
                    if diff.diff.is_empty() {
                        let title = if diff.staged {
                            s.git_diff_empty_staged
                        } else {
                            s.git_diff_empty_unstaged
                        };
                        self.center_note(palette, IconKind::Info, title, s.git_read_only_hint)
                    } else {
                        let max_height =
                            (window.viewport_size().height.as_f32() - 300.0).clamp(160.0, 1600.0);
                        let code = CodeBlock::new("workbench-git-diff", palette, diff.diff.clone())
                            .language("diff")
                            .copy_label(s.copy)
                            .max_height(max_height)
                            .wrap(false);
                        div()
                            .v_flex()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .w_full()
                            .gap(px(8.0))
                            .child(
                                apply_type(
                                    div().text_color(color(palette.label.tertiary)),
                                    DSH_TYPE_MICRO,
                                )
                                .child(format!(
                                    "{} · {}",
                                    format_bytes(diff.bytes as u64),
                                    if diff.staged {
                                        s.git_staged
                                    } else {
                                        s.git_unstaged
                                    }
                                )),
                            )
                            .child(div().flex_1().min_h_0().min_w_0().w_full().child(code))
                            .into_any_element()
                    }
                }
            }
        };

        let diff_toggle = if connected {
            let unstaged_button = if staged {
                Button::ghost("workbench-git-unstaged", palette)
            } else {
                Button::outline("workbench-git-unstaged", palette)
            };
            let unstaged_button = unstaged_button
                .label(s.git_unstaged)
                .size(ButtonSize::Sm)
                .accessibility_id("workbench.git.unstaged")
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.on_git_toggle(false, cx)));
            let staged_button = if staged {
                Button::outline("workbench-git-staged", palette)
            } else {
                Button::ghost("workbench-git-staged", palette)
            };
            let staged_button = staged_button
                .label(s.git_staged)
                .size(ButtonSize::Sm)
                .accessibility_id("workbench.git.staged")
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.on_git_toggle(true, cx)));
            Some(
                div()
                    .flex_row_dir(cx)
                    .items_center()
                    .gap(px(6.0))
                    .flex_none()
                    .child(unstaged_button)
                    .child(staged_button)
                    .into_any_element(),
            )
        } else {
            None
        };

        div()
            .id("workbench-git-diff-pane")
            .accessibility_id("workbench.git.diff")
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
                    .justify_between()
                    .w_full()
                    .min_w_0()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .child(
                        apply_type(
                            div().text_color(color(palette.label.secondary)),
                            DSH_TYPE_SMALL_STRONG,
                        )
                        .child(s.git_diff_title),
                    )
                    .when_some(diff_toggle, |this, toggle| this.child(toggle)),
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

    /// 居中的空/等待/未连接提示。
    fn center_note(
        &self,
        palette: DshPalette,
        icon: IconKind,
        title: &'static str,
        hint: &'static str,
    ) -> AnyElement {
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
                        Icon::new(icon)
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
                .child(title),
            )
            .when(!hint.is_empty(), |this| {
                this.child(
                    apply_type(
                        div()
                            .text_center()
                            .whitespace_normal()
                            .text_color(color(palette.label.secondary)),
                        DSH_TYPE_SMALL,
                    )
                    .child(hint),
                )
            })
            .into_any_element()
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

impl EventEmitter<WorkbenchEvent> for WorkbenchPage {}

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
            .child(self.tab_bar(cx))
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

/// 搜索结果的匹配数/扫描文件数摘要（按当前语言格式化）。
fn search_summary(lang: Lang, results: &WorkspaceSearchResults) -> String {
    match lang {
        Lang::ZhCn => format!(
            "{} 个匹配 · 扫描 {} 个文件",
            results.matches.len(),
            results.files_scanned
        ),
        Lang::EnUs => format!(
            "{} matches · {} files scanned",
            results.matches.len(),
            results.files_scanned
        ),
        Lang::Ar => format!(
            "{} نتيجة · فحص {} ملف",
            results.matches.len(),
            results.files_scanned
        ),
    }
}

/// Git 变更条数摘要（按当前语言格式化）。
fn git_entries_summary(lang: Lang, entries: usize) -> String {
    match lang {
        Lang::ZhCn => format!("{entries} 项变更"),
        Lang::EnUs => format!("{entries} changed entries"),
        Lang::Ar => format!("{entries} تغيير"),
    }
}

/// Git 面板中的一条标签（如分支/HEAD）与真实值。
fn git_info_row(
    palette: DshPalette,
    cx: &mut Context<WorkbenchPage>,
    label: &'static str,
    value: String,
) -> AnyElement {
    div()
        .flex_row_dir(cx)
        .items_center()
        .gap(px(8.0))
        .w_full()
        .min_w_0()
        .px(px(8.0))
        .py(px(3.0))
        .child(
            apply_type(
                div().flex_none().text_color(color(palette.label.tertiary)),
                DSH_TYPE_MICRO_STRONG,
            )
            .child(label),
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
            .child(value),
        )
        .into_any_element()
}

fn note_row(
    palette: DshPalette,
    text: impl Into<SharedString>,
    depth: usize,
    error: bool,
) -> AnyElement {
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
            .child(text.into()),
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
        ChironClient, ClientError, WORKSPACE_WRITE_MAX_BYTES, WorkspaceDeletion, WorkspaceEntry,
        WorkspaceEntryKind, WorkspaceFile, WorkspaceGitDiff, WorkspaceGitStatus,
        WorkspaceGitStatusEntry, WorkspaceRename, WorkspaceSearchMatch, WorkspaceSearchMatchKind,
        WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
    };

    use super::{
        DirState, EditState, FileOpAction, FileOpApply, FileOpKind, FileOpOutcome, FileOpState,
        GitDiffState, GitStatusState, PreviewRequest, PreviewState, SearchState, WorkbenchError,
        WorkbenchEvent, WorkbenchPage, WorkbenchSource, WorkbenchState, WorkbenchTab, format_bytes,
        strings,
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
        create_file: Result<WorkspaceFile, ClientError>,
        create_dir: Result<WorkspaceEntry, ClientError>,
        rename: Result<WorkspaceRename, ClientError>,
        delete: Result<WorkspaceDeletion, ClientError>,
        search: Result<WorkspaceSearchResults, ClientError>,
        git_status: Result<WorkspaceGitStatus, ClientError>,
        git_diff_staged: Result<WorkspaceGitDiff, ClientError>,
        git_diff_unstaged: Result<WorkspaceGitDiff, ClientError>,
        tree_calls: Vec<(String, u32, u32)>,
        file_calls: Vec<String>,
        write_calls: Vec<(String, String)>,
        create_file_calls: Vec<(String, String)>,
        create_dir_calls: Vec<String>,
        rename_calls: Vec<(String, String)>,
        delete_calls: Vec<String>,
        search_calls: Vec<WorkspaceSearchQuery>,
        git_status_calls: usize,
        git_diff_calls: Vec<bool>,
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
                    create_file: Err(ClientError::Unsupported(
                        "workspace file creation is not configured for this fake".to_owned(),
                    )),
                    create_dir: Err(ClientError::Unsupported(
                        "workspace directory creation is not configured for this fake".to_owned(),
                    )),
                    rename: Err(ClientError::Unsupported(
                        "workspace rename is not configured for this fake".to_owned(),
                    )),
                    delete: Err(ClientError::Unsupported(
                        "workspace deletion is not configured for this fake".to_owned(),
                    )),
                    search: Err(ClientError::Unsupported(
                        "workspace search is not configured for this fake".to_owned(),
                    )),
                    git_status: Err(ClientError::Unsupported(
                        "workspace git status is not configured for this fake".to_owned(),
                    )),
                    git_diff_staged: Err(ClientError::Unsupported(
                        "workspace git diff is not configured for this fake".to_owned(),
                    )),
                    git_diff_unstaged: Err(ClientError::Unsupported(
                        "workspace git diff is not configured for this fake".to_owned(),
                    )),
                    tree_calls: Vec::new(),
                    file_calls: Vec::new(),
                    write_calls: Vec::new(),
                    create_file_calls: Vec::new(),
                    create_dir_calls: Vec::new(),
                    rename_calls: Vec::new(),
                    delete_calls: Vec::new(),
                    search_calls: Vec::new(),
                    git_status_calls: 0,
                    git_diff_calls: Vec::new(),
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

        fn set_create_file(&self, result: Result<WorkspaceFile, ClientError>) {
            self.shared().create_file = result;
        }

        fn create_file_calls(&self) -> Vec<(String, String)> {
            self.shared().create_file_calls.clone()
        }

        fn set_create_dir(&self, result: Result<WorkspaceEntry, ClientError>) {
            self.shared().create_dir = result;
        }

        fn create_dir_calls(&self) -> Vec<String> {
            self.shared().create_dir_calls.clone()
        }

        fn set_rename(&self, result: Result<WorkspaceRename, ClientError>) {
            self.shared().rename = result;
        }

        fn rename_calls(&self) -> Vec<(String, String)> {
            self.shared().rename_calls.clone()
        }

        fn set_delete(&self, result: Result<WorkspaceDeletion, ClientError>) {
            self.shared().delete = result;
        }

        fn delete_calls(&self) -> Vec<String> {
            self.shared().delete_calls.clone()
        }

        fn set_search(&self, result: Result<WorkspaceSearchResults, ClientError>) {
            self.shared().search = result;
        }

        fn search_calls(&self) -> Vec<WorkspaceSearchQuery> {
            self.shared().search_calls.clone()
        }

        fn set_git_status(&self, result: Result<WorkspaceGitStatus, ClientError>) {
            self.shared().git_status = result;
        }

        fn git_status_calls(&self) -> usize {
            self.shared().git_status_calls
        }

        fn set_git_diff(&self, staged: bool, result: Result<WorkspaceGitDiff, ClientError>) {
            let mut shared = self.shared();
            if staged {
                shared.git_diff_staged = result;
            } else {
                shared.git_diff_unstaged = result;
            }
        }

        fn git_diff_calls(&self) -> Vec<bool> {
            self.shared().git_diff_calls.clone()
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

        fn create_workspace_file<'a>(
            &'a self,
            path: &'a str,
            content: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceFile, ClientError>> {
            let mut shared = self.shared();
            shared
                .create_file_calls
                .push((path.to_owned(), content.to_owned()));
            let result = shared.create_file.clone();
            Box::pin(async move { result })
        }

        fn create_workspace_directory<'a>(
            &'a self,
            path: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceEntry, ClientError>> {
            let mut shared = self.shared();
            shared.create_dir_calls.push(path.to_owned());
            let result = shared.create_dir.clone();
            Box::pin(async move { result })
        }

        fn rename_workspace_entry<'a>(
            &'a self,
            from: &'a str,
            to: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceRename, ClientError>> {
            let mut shared = self.shared();
            shared.rename_calls.push((from.to_owned(), to.to_owned()));
            let result = shared.rename.clone();
            Box::pin(async move { result })
        }

        fn delete_workspace_entry<'a>(
            &'a self,
            path: &'a str,
        ) -> SourceFuture<'a, Result<WorkspaceDeletion, ClientError>> {
            let mut shared = self.shared();
            shared.delete_calls.push(path.to_owned());
            let result = shared.delete.clone();
            Box::pin(async move { result })
        }

        fn search_workspace<'a>(
            &'a self,
            query: &'a WorkspaceSearchQuery,
        ) -> SourceFuture<'a, Result<WorkspaceSearchResults, ClientError>> {
            let mut shared = self.shared();
            shared.search_calls.push(query.clone());
            let result = shared.search.clone();
            Box::pin(async move { result })
        }

        fn git_workspace_status<'a>(
            &'a self,
        ) -> SourceFuture<'a, Result<WorkspaceGitStatus, ClientError>> {
            let mut shared = self.shared();
            shared.git_status_calls += 1;
            let result = shared.git_status.clone();
            Box::pin(async move { result })
        }

        fn git_workspace_diff<'a>(
            &'a self,
            staged: bool,
        ) -> SourceFuture<'a, Result<WorkspaceGitDiff, ClientError>> {
            let mut shared = self.shared();
            shared.git_diff_calls.push(staged);
            let result = if staged {
                shared.git_diff_staged.clone()
            } else {
                shared.git_diff_unstaged.clone()
            };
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

    fn search_results_for(
        query: &WorkspaceSearchQuery,
        matches: Vec<WorkspaceSearchMatch>,
        truncated: bool,
        files_scanned: usize,
    ) -> WorkspaceSearchResults {
        WorkspaceSearchResults {
            query: query.query.clone(),
            path: query.path.clone(),
            depth: query.depth,
            limit: query.limit,
            case_sensitive: query.case_sensitive,
            matches,
            truncated,
            files_scanned,
        }
    }

    fn git_status_fixture() -> WorkspaceGitStatus {
        WorkspaceGitStatus {
            branch: Some("main".to_owned()),
            head: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
            detached: false,
            clean: false,
            entries: vec![
                WorkspaceGitStatusEntry {
                    status: ".M".to_owned(),
                    path: "src/main.rs".to_owned(),
                    orig_path: None,
                    untracked: false,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "A.".to_owned(),
                    path: "src/new.rs".to_owned(),
                    orig_path: None,
                    untracked: false,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "??".to_owned(),
                    path: "notes.txt".to_owned(),
                    orig_path: None,
                    untracked: true,
                    conflicted: false,
                },
                WorkspaceGitStatusEntry {
                    status: "UU".to_owned(),
                    path: "conflict.txt".to_owned(),
                    orig_path: None,
                    untracked: false,
                    conflicted: true,
                },
            ],
            truncated: false,
        }
    }

    fn git_diff_fixture(staged: bool) -> WorkspaceGitDiff {
        let diff = if staged {
            "diff --git a/README.md b/README.md\n+staged\n"
        } else {
            "diff --git a/src/main.rs b/src/main.rs\n+unstaged\n"
        };
        WorkspaceGitDiff {
            staged,
            diff: diff.to_owned(),
            bytes: diff.len(),
            limit: chiron_client::WORKSPACE_GIT_MAX_DIFF_BYTES,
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
            (
                http_error(503, "git_unavailable"),
                WorkbenchError::GitUnavailable,
            ),
            (
                http_error(409, "not_a_git_repository"),
                WorkbenchError::NotGitRepository,
            ),
            (http_error(504, "git_timeout"), WorkbenchError::GitTimeout),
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
                WorkbenchError::GitUnavailable,
                WorkbenchError::NotGitRepository,
                WorkbenchError::GitTimeout,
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
        assert_eq!(
            WorkbenchError::GitUnavailable.message(Lang::ZhCn),
            "当前环境没有可用的 Git，或无法检查该仓库。"
        );
        assert_eq!(
            WorkbenchError::NotGitRepository.message(Lang::EnUs),
            "This workspace is not a Git repository (or its top level differs from the workspace)."
        );
        assert_eq!(
            WorkbenchError::GitTimeout.message(Lang::ZhCn),
            "Git 命令超时，请稍后重试。"
        );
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

    #[test]
    fn search_flow_reaches_loading_ready_failure_retry_and_opens_existing_preview() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("src/main.rs", "fn main() {}\n")),
        );
        let query = WorkspaceSearchQuery::new("needle")
            .path("src")
            .depth(2)
            .limit(10);
        let results = search_results_for(
            &query,
            vec![
                WorkspaceSearchMatch {
                    kind: WorkspaceSearchMatchKind::Name,
                    path: "src/needle-notes.txt".to_owned(),
                    line: None,
                    text: None,
                },
                WorkspaceSearchMatch {
                    kind: WorkspaceSearchMatchKind::Content,
                    path: "src/main.rs".to_owned(),
                    line: Some(1),
                    text: Some("fn main() {} // needle".to_owned()),
                },
            ],
            true,
            7,
        );
        source.set_search(Ok(results.clone()));
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        state.mark_started();

        // 标签切换是控制器状态，重复切换不产生变化。
        assert_eq!(state.tab(), WorkbenchTab::Files);
        assert!(state.set_tab(WorkbenchTab::Search));
        assert!(!state.set_tab(WorkbenchTab::Search));
        assert_eq!(state.tab(), WorkbenchTab::Search);
        assert_eq!(state.search_state(), &SearchState::Idle);

        let request = state.begin_search(query.clone()).expect("search request");
        assert_eq!(request.query(), &query);
        assert_eq!(
            state.search_state(),
            &SearchState::Loading {
                query: query.clone()
            }
        );
        assert!(
            source.search_calls().is_empty(),
            "the controller plans; the page spawns the real source call"
        );

        // 搜索中再次提交会提升 generation，旧响应必须被丢弃。
        let stale = request.clone();
        let request = state.begin_search(query.clone()).expect("second search");
        assert!(
            !state.apply_search(&stale, Ok(results.clone())),
            "stale search generation"
        );
        assert_eq!(
            state.search_state(),
            &SearchState::Loading {
                query: query.clone()
            }
        );

        let result = block_on(source.search_workspace(request.query()));
        assert_eq!(source.search_calls(), vec![query.clone()]);
        assert!(state.apply_search(&request, result));
        let SearchState::Ready(ready) = state.search_state() else {
            panic!("search must be ready");
        };
        assert_eq!(ready, &results);
        assert!(ready.truncated);
        assert_eq!(ready.files_scanned, 7);
        assert_eq!(ready.matches[1].line, Some(1));
        assert_eq!(ready.matches[1].kind, WorkspaceSearchMatchKind::Content);
        assert_eq!(ready.matches[0].kind, WorkspaceSearchMatchKind::Name);

        // 点击命中的文件走与文件树相同的 select_file → preview 链路。
        let preview = state.select_file("src/main.rs").expect("preview request");
        assert_eq!(state.selected(), Some("src/main.rs"));
        assert_eq!(
            state.preview(),
            &PreviewState::Loading {
                path: "src/main.rs".to_owned()
            }
        );
        let file = block_on(source.read_workspace_file(preview.path()));
        assert!(state.apply_preview(&preview, file));
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("src/main.rs", "fn main() {}\n"))
        );
        // 打开预览后搜索结果仍保留，用户可在右侧预览/编辑并继续查看命中。
        assert!(matches!(state.search_state(), SearchState::Ready(_)));

        // 搜索失败保留参数；重试按同一参数重新请求，失败请求的旧响应被丢弃。
        source.set_search(Err(http_error(503, "workspace_unavailable")));
        let failed = state.begin_search(query.clone()).expect("third search");
        let result = block_on(source.search_workspace(failed.query()));
        assert!(state.apply_search(&failed, result));
        assert_eq!(
            state.search_state(),
            &SearchState::Failed {
                query: query.clone(),
                error: WorkbenchError::WorkspaceUnavailable
            }
        );
        let retry = state.retry_search().expect("retry");
        assert_eq!(retry.query(), &query);
        assert_eq!(
            state.search_state(),
            &SearchState::Loading {
                query: query.clone()
            }
        );
        assert!(
            !state.apply_search(&failed, Ok(results.clone())),
            "failed request is stale after retry"
        );
        source.set_search(Ok(search_results_for(&query, Vec::new(), false, 3)));
        let result = block_on(source.search_workspace(retry.query()));
        assert!(state.apply_search(&retry, result));
        assert_eq!(
            state.search_state(),
            &SearchState::Ready(search_results_for(&query, Vec::new(), false, 3))
        );
    }

    #[test]
    fn search_rejects_local_invalid_input_and_mismatched_echoes_without_faking_success() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));

        assert!(state.begin_search(WorkspaceSearchQuery::new("")).is_none());
        assert!(
            matches!(
                state.search_state(),
                SearchState::Failed {
                    error: WorkbenchError::BadRequest,
                    ..
                }
            ),
            "an empty query is rejected locally"
        );
        assert!(
            state.retry_search().is_none(),
            "a locally invalid search must not be retried as a request"
        );
        assert!(matches!(
            state.search_state(),
            SearchState::Failed {
                error: WorkbenchError::BadRequest,
                ..
            }
        ));
        assert!(source.search_calls().is_empty());

        for bad in [
            WorkspaceSearchQuery::new("needle").depth(17),
            WorkspaceSearchQuery::new("needle").limit(0),
            WorkspaceSearchQuery::new("needle").limit(201),
            WorkspaceSearchQuery::new("line\nbreak"),
            WorkspaceSearchQuery::new(
                "x".repeat(chiron_client::WORKSPACE_SEARCH_MAX_QUERY_BYTES + 1),
            ),
            WorkspaceSearchQuery::new("needle").path(""),
        ] {
            assert!(
                state.begin_search(bad).is_none(),
                "invalid parameters must not be sent"
            );
            assert!(
                state.retry_search().is_none(),
                "invalid parameters stay unsent on retry"
            );
        }
        assert!(source.search_calls().is_empty());
        assert!(
            matches!(
                state.search_state(),
                SearchState::Failed {
                    error: WorkbenchError::InvalidPath,
                    ..
                }
            ),
            "the last invalid case was an empty starting path"
        );

        // 合法请求收到回显不一致的成功响应时按 InvalidResponse 失败，而不是显示别的查询结果。
        let query = WorkspaceSearchQuery::new("needle").case_sensitive(true);
        let request = state.begin_search(query.clone()).expect("valid request");
        let mut mismatched = search_results_for(&query, Vec::new(), false, 0);
        mismatched.query = "other".to_owned();
        assert!(state.apply_search(&request, Ok(mismatched)));
        assert_eq!(
            state.search_state(),
            &SearchState::Failed {
                query: query.clone(),
                error: WorkbenchError::InvalidResponse
            }
        );
        let request = state.retry_search().expect("retry the valid request");
        let mut mismatched = search_results_for(&query, Vec::new(), false, 0);
        mismatched.case_sensitive = false;
        assert!(state.apply_search(&request, Ok(mismatched)));
        assert!(matches!(
            state.search_state(),
            SearchState::Failed {
                error: WorkbenchError::InvalidResponse,
                ..
            }
        ));

        // 无数据源时标签可切换，但搜索/Git 不会产生请求或假成功。
        let mut disconnected = WorkbenchState::new(Lang::ZhCn, None);
        assert!(disconnected.set_tab(WorkbenchTab::Search));
        assert!(disconnected.set_tab(WorkbenchTab::Git));
        assert!(
            disconnected
                .begin_search(WorkspaceSearchQuery::new("needle"))
                .is_none()
        );
        assert_eq!(disconnected.search_state(), &SearchState::Idle);
        assert_eq!(disconnected.reload_git(), (None, None));
        assert_eq!(disconnected.git_status_state(), &GitStatusState::Idle);
        assert_eq!(disconnected.git_diff_state(), &GitDiffState::Idle);
        assert!(disconnected.refresh().is_none());
    }

    #[test]
    fn git_flow_loads_status_and_diff_switches_staged_and_guards_stale_responses() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("src/main.rs", "fn main() {}\n")),
        );
        let status = git_status_fixture();
        let unstaged = git_diff_fixture(false);
        let staged = git_diff_fixture(true);
        source.set_git_status(Ok(status.clone()));
        source.set_git_diff(false, Ok(unstaged.clone()));
        source.set_git_diff(true, Ok(staged.clone()));
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        assert!(state.set_tab(WorkbenchTab::Git));
        assert!(!state.git_staged());

        let (status_request, diff_request) = state.reload_git();
        let status_request = status_request.expect("status request");
        let diff_request = diff_request.expect("unstaged diff request");
        assert_eq!(state.git_status_state(), &GitStatusState::Loading);
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Loading { staged: false }
        );
        assert!(!diff_request.staged());

        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&status_request, result));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Ready(status.clone())
        );
        let GitStatusState::Ready(ready) = state.git_status_state() else {
            panic!("status must be ready");
        };
        assert_eq!(ready.branch.as_deref(), Some("main"));
        assert_eq!(
            ready.head.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert!(!ready.detached);
        assert!(!ready.clean);
        assert!(
            ready
                .entries
                .iter()
                .any(|entry| entry.untracked && entry.status == "??")
        );
        assert!(
            ready
                .entries
                .iter()
                .any(|entry| entry.conflicted && entry.status == "UU")
        );
        assert!(ready.entries.iter().any(|entry| entry.status == "A."));
        assert_eq!(source.git_status_calls(), 1);

        let result = block_on(source.git_workspace_diff(diff_request.staged()));
        assert!(state.apply_git_diff(&diff_request, result));
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Ready(unstaged.clone())
        );

        // 切换 staged：相同选择不重复请求；旧选择在途响应被丢弃。
        let stale_unstaged = diff_request.clone();
        let staged_request = state.set_git_staged(true).expect("staged diff request");
        assert!(state.git_staged());
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Loading { staged: true }
        );
        assert!(
            state.set_git_staged(true).is_none(),
            "the same selection does not re-request"
        );
        assert!(
            !state.apply_git_diff(&stale_unstaged, Ok(unstaged.clone())),
            "an unstaged response cannot fill the staged selection"
        );
        let result = block_on(source.git_workspace_diff(staged_request.staged()));
        assert!(state.apply_git_diff(&staged_request, result));
        assert_eq!(state.git_diff_state(), &GitDiffState::Ready(staged.clone()));
        assert_eq!(source.git_diff_calls(), vec![false, true]);

        // 切回未暂存；成功响应却回显 staged=true 时按 InvalidResponse 失败，不冒充当前差异。
        let unstaged_request = state.set_git_staged(false).expect("unstaged again");
        assert!(state.apply_git_diff(&unstaged_request, Ok(staged.clone())));
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Failed {
                staged: false,
                error: WorkbenchError::InvalidResponse
            }
        );
        let retry = state.retry_git_diff().expect("retry unstaged diff");
        let result = block_on(source.git_workspace_diff(retry.staged()));
        assert!(state.apply_git_diff(&retry, result));
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Ready(unstaged.clone())
        );
        assert!(
            state.retry_git_diff().is_none(),
            "a ready diff has nothing to retry"
        );

        // 迟到响应被 generation 守卫丢弃：先切 staged 再切回，旧请求不能覆盖当前选择。
        let late = state.set_git_staged(true).expect("staged request");
        let _newer = state.set_git_staged(false).expect("unstaged request");
        assert!(!state.apply_git_diff(&late, Ok(staged.clone())));
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Loading { staged: false }
        );

        // Git 状态错误可本地化并可重试：409 非仓库、503 无 Git、504 超时。
        source.set_git_status(Err(http_error(409, "not_a_git_repository")));
        let request = state.load_git_status().expect("status request");
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&request, result));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Failed(WorkbenchError::NotGitRepository)
        );
        let retry = state.retry_git_status().expect("status retry");
        source.set_git_status(Err(http_error(503, "git_unavailable")));
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&retry, result));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Failed(WorkbenchError::GitUnavailable)
        );
        source.set_git_status(Err(http_error(504, "git_timeout")));
        let retry = state.retry_git_status().expect("status retry again");
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&retry, result));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Failed(WorkbenchError::GitTimeout)
        );
        source.set_git_status(Ok(status.clone()));
        let retry = state.retry_git_status().expect("status retry succeeds");
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&retry, result));
        assert_eq!(state.git_status_state(), &GitStatusState::Ready(status));
        assert!(
            state.retry_git_status().is_none(),
            "a ready status has nothing to retry"
        );

        // 分离 HEAD + 干净工作树的真实形状也按同一控制器呈现。
        let detached = WorkspaceGitStatus {
            branch: None,
            head: Some("fedcba9876543210fedcba9876543210fedcba98".to_owned()),
            detached: true,
            clean: true,
            entries: Vec::new(),
            truncated: false,
        };
        source.set_git_status(Ok(detached.clone()));
        let request = state.load_git_status().expect("detached status");
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&request, result));
        assert_eq!(state.git_status_state(), &GitStatusState::Ready(detached));
    }

    #[test]
    fn refresh_clears_search_and_git_but_preserves_tab_selection_and_save_guards() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        let query = WorkspaceSearchQuery::new("needle");
        let results = search_results_for(&query, Vec::new(), false, 2);
        source.set_search(Ok(results.clone()));
        source.set_git_status(Ok(git_status_fixture()));
        source.set_git_diff(false, Ok(git_diff_fixture(false)));
        source.set_git_diff(true, Ok(git_diff_fixture(true)));
        source.set_write(Ok(workspace_file("README.md", "# Saved\n")));
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        state.mark_started();

        // 先让搜索、Git 状态与差异各就绪一份真实响应，并把 staged 选为 true。
        let search = state.begin_search(query.clone()).expect("search");
        let result = block_on(source.search_workspace(search.query()));
        assert!(state.apply_search(&search, result));
        let (status, diff) = state.reload_git();
        let status = status.expect("status");
        let diff = diff.expect("diff");
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&status, result));
        let result = block_on(source.git_workspace_diff(diff.staged()));
        assert!(state.apply_git_diff(&diff, result));
        let staged = state.set_git_staged(true).expect("staged request");
        let result = block_on(source.git_workspace_diff(staged.staged()));
        assert!(state.apply_git_diff(&staged, result));
        assert!(state.set_tab(WorkbenchTab::Git));
        assert!(state.toggle_search_case_sensitive());

        // 进入编辑并开始保存；Saving 期间刷新必须被拒绝且不破坏搜索/Git 视图。
        let preview = state.select_file("README.md").expect("preview request");
        let result = block_on(source.read_workspace_file(preview.path()));
        assert!(state.apply_preview(&preview, result));
        assert!(state.begin_edit());
        assert!(state.set_draft("# Saved\n"));
        let save = state.begin_save().expect("save request");
        assert!(state.is_saving());
        assert!(
            state.refresh().is_none(),
            "refresh stays blocked while a real save is in flight"
        );
        assert!(matches!(state.search_state(), SearchState::Ready(_)));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Ready(git_status_fixture())
        );
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Ready(git_diff_fixture(true))
        );
        assert_eq!(state.selected(), Some("README.md"));
        assert_eq!(
            state.edit_state(),
            &EditState::Saving {
                path: "README.md".to_owned(),
                content: "# Saved\n".to_owned(),
            }
        );

        // 保存成功后预览使用服务端重新读取的文件；随后刷新清空搜索/Git 与文件视图。
        let result = block_on(source.write_workspace_file(save.path(), save.content()));
        assert!(state.apply_save(&save, result));
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "# Saved\n"))
        );
        let root = state.refresh().expect("refresh request");
        assert_eq!(root.api_path(), ".");
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert_eq!(state.selected(), None);
        assert_eq!(state.preview(), &PreviewState::None);
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert_eq!(
            state.tab(),
            WorkbenchTab::Git,
            "the active tab is preserved"
        );
        assert_eq!(state.search_state(), &SearchState::Idle);
        assert_eq!(state.git_status_state(), &GitStatusState::Idle);
        assert_eq!(state.git_diff_state(), &GitDiffState::Idle);
        assert!(state.git_staged(), "the staged choice is preserved");
        assert!(
            state.search_case_sensitive(),
            "the case option is preserved"
        );

        // 刷新前发出的搜索/Git 响应全部作废，重新加载后使用新 generation 的真实响应。
        assert!(!state.apply_search(&search, Ok(results)));
        assert!(!state.apply_git_status(&status, Ok(git_status_fixture())));
        assert!(!state.apply_git_diff(&staged, Ok(git_diff_fixture(true))));
        assert_eq!(state.search_state(), &SearchState::Idle);
        assert_eq!(state.git_status_state(), &GitStatusState::Idle);
        assert_eq!(state.git_diff_state(), &GitDiffState::Idle);

        let (status, diff) = state.reload_git();
        let status = status.expect("fresh status request");
        let diff = diff.expect("fresh staged diff request");
        assert!(diff.staged(), "reload keeps the preserved staged choice");
        assert_eq!(state.git_status_state(), &GitStatusState::Loading);
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Loading { staged: true }
        );
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&status, result));
        let result = block_on(source.git_workspace_diff(diff.staged()));
        assert!(state.apply_git_diff(&diff, result));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Ready(git_status_fixture())
        );
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Ready(git_diff_fixture(true))
        );
    }

    #[test]
    fn file_ops_create_file_and_directory_then_refresh_the_tree_and_clear_caches() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        source.set_create_file(Ok(workspace_file("docs/new.md", "")));
        source.set_create_dir(Ok(entry(
            "new folder",
            "docs/new folder",
            WorkspaceEntryKind::Directory,
            None,
        )));
        let query = WorkspaceSearchQuery::new("needle");
        source.set_search(Ok(search_results_for(&query, Vec::new(), false, 2)));
        source.set_git_status(Ok(git_status_fixture()));
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        state.mark_started();
        let root = state.refresh().expect("root request");
        assert!(state.apply_tree(&root, Ok(root_tree())));
        let preview = state.select_file("README.md").expect("preview request");
        assert!(state.apply_preview(&preview, Ok(workspace_file("README.md", "# Chiron\n"))));
        let search = state.begin_search(query.clone()).expect("search request");
        let result = block_on(source.search_workspace(search.query()));
        assert!(state.apply_search(&search, result));
        let (status, _) = state.reload_git();
        let status = status.expect("git status request");
        let result = block_on(source.git_workspace_status());
        assert!(state.apply_git_status(&status, result));

        // 新建文件：打开表单只进入编辑态，不调用数据源。
        assert!(state.open_create_file());
        assert!(source.create_file_calls().is_empty());
        assert!(!state.can_begin_file_op());
        assert!(!state.open_create_directory());
        assert!(!state.open_rename("README.md", WorkspaceEntryKind::File));
        let request = state
            .submit_create_file("  docs/new.md  ")
            .expect("create file request");
        assert_eq!(request.kind(), FileOpKind::CreateFile);
        assert_eq!(
            request.action(),
            &FileOpAction::CreateFile {
                path: "docs/new.md".to_owned(),
                content: String::new(),
            }
        );
        assert!(state.is_file_op_busy());
        assert!(
            state.submit_create_file("docs/second.md").is_none(),
            "a second submit must not emit a duplicate request"
        );
        assert!(!state.cancel_file_op(), "cancel is blocked while working");
        assert!(
            state.refresh().is_none(),
            "refresh is blocked while a file op is in flight"
        );
        assert!(
            state.select_file("README.md").is_none(),
            "file switching is blocked while a file op is in flight"
        );

        let outcome =
            block_on(source.create_workspace_file("docs/new.md", "")).map(FileOpOutcome::File);
        let FileOpApply::Succeeded { refresh } = state.apply_file_op(&request, outcome) else {
            panic!("create file must succeed");
        };
        let refresh = refresh.expect("root refresh after create");
        assert_eq!(refresh.api_path(), ".");
        assert_eq!(
            source.create_file_calls(),
            vec![("docs/new.md".to_owned(), String::new())]
        );
        assert_eq!(state.file_op_state(), &FileOpState::Closed);
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert_eq!(state.selected(), None);
        assert_eq!(state.preview(), &PreviewState::None);
        assert_eq!(state.edit_state(), &EditState::Closed);
        assert_eq!(state.search_state(), &SearchState::Idle);
        assert_eq!(state.git_status_state(), &GitStatusState::Idle);
        assert_eq!(
            state.apply_file_op(
                &request,
                Ok(FileOpOutcome::File(workspace_file("docs/new.md", "")))
            ),
            FileOpApply::Stale,
            "a late duplicate response after refresh must be discarded"
        );
        let tree =
            block_on(source.list_workspace(refresh.api_path(), refresh.depth(), refresh.limit()))
                .expect("refreshed tree");
        assert!(state.apply_tree(&refresh, Ok(tree)));
        assert!(matches!(state.dir(""), Some(DirState::Ready(_))));

        // 新建目录。
        assert!(state.open_create_directory());
        let request = state
            .submit_create_directory("docs/new folder")
            .expect("create directory request");
        assert_eq!(
            request.action(),
            &FileOpAction::CreateDirectory {
                path: "docs/new folder".to_owned(),
            }
        );
        let outcome = block_on(source.create_workspace_directory("docs/new folder"))
            .map(FileOpOutcome::Directory);
        let FileOpApply::Succeeded { refresh } = state.apply_file_op(&request, outcome) else {
            panic!("create directory must succeed");
        };
        assert!(refresh.is_some());
        assert_eq!(
            source.create_dir_calls(),
            vec!["docs/new folder".to_owned()]
        );
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert_eq!(state.file_op_state(), &FileOpState::Closed);
        assert!(source.rename_calls().is_empty());
        assert!(source.delete_calls().is_empty());
    }

    #[test]
    fn file_op_input_validation_is_local_and_never_calls_the_source() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));

        assert!(state.open_create_file());
        assert!(state.submit_create_file("   ").is_none());
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Editing {
                error: Some(WorkbenchError::EmptyPath),
                ..
            }
        ));
        for invalid in [
            "/etc/passwd",
            "\\\\server\\share",
            "C:\\temp\\x.txt",
            "docs/../x.md",
            ".",
            "a\nb",
            "a\0b",
        ] {
            assert!(
                state.submit_create_file(invalid).is_none(),
                "{invalid:?} must be rejected locally"
            );
            assert!(
                matches!(
                    state.file_op_state(),
                    FileOpState::Editing {
                        error: Some(WorkbenchError::InvalidPath),
                        ..
                    }
                ),
                "{invalid:?} must report InvalidPath"
            );
            assert!(!state.is_file_op_busy());
        }
        assert!(
            source.create_file_calls().is_empty(),
            "invalid input never reaches the source"
        );

        // 反斜杠、重复分隔符与 `.` 段被规范化为 `/` 后才提交。
        let request = state
            .submit_create_file("docs\\sub//./note.md")
            .expect("normalized create request");
        assert_eq!(
            request.action(),
            &FileOpAction::CreateFile {
                path: "docs/sub/note.md".to_owned(),
                content: String::new(),
            }
        );
        assert!(!state.cancel_file_op());
        assert_eq!(
            state.apply_file_op(&request, Err(http_error(409, "already_exists"))),
            FileOpApply::Failed
        );
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Failed {
                error: WorkbenchError::AlreadyExists,
                ..
            }
        ));
        assert!(state.cancel_file_op());
        assert_eq!(state.file_op_state(), &FileOpState::Closed);

        assert!(state.open_rename("README.md", WorkspaceEntryKind::File));
        assert!(state.submit_rename(" README.md ").is_none());
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Editing {
                error: Some(WorkbenchError::SamePath),
                ..
            }
        ));
        assert!(state.submit_rename("../escape.md").is_none());
        assert!(state.submit_rename("   ").is_none());
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Editing {
                error: Some(WorkbenchError::EmptyPath),
                ..
            }
        ));
        assert!(source.rename_calls().is_empty());
        let request = state
            .submit_rename("docs/readme.md")
            .expect("rename request");
        assert_eq!(
            request.action(),
            &FileOpAction::Rename {
                from: "README.md".to_owned(),
                to: "docs/readme.md".to_owned(),
            }
        );
        assert!(
            source.rename_calls().is_empty(),
            "submitting only plans the request; the page's spawn step calls the source"
        );

        // 符号链接与其他条目不能重命名或删除。
        let mut state = WorkbenchState::new(
            Lang::EnUs,
            Some(Arc::new(source.clone()) as Arc<dyn WorkbenchSource>),
        );
        assert!(!state.open_rename("link", WorkspaceEntryKind::Symlink));
        assert!(!state.open_rename("socket", WorkspaceEntryKind::Other));
        assert!(!state.open_delete("link", WorkspaceEntryKind::Symlink));
        assert!(!state.open_delete("", WorkspaceEntryKind::File));
        assert!(!state.open_delete("README.md", WorkspaceEntryKind::Other));
        assert_eq!(state.file_op_state(), &FileOpState::Closed);
    }

    #[test]
    fn rename_keeps_failures_retryable_requires_echoed_paths_and_refreshes_only_on_success() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        let renamed = WorkspaceRename {
            from: "README.md".to_owned(),
            to: "docs/README.md".to_owned(),
            kind: WorkspaceEntryKind::File,
        };
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        let root = state.refresh().expect("root");
        assert!(state.apply_tree(&root, Ok(root_tree())));

        source.set_rename(Err(http_error(409, "already_exists")));
        assert!(state.open_rename("README.md", WorkspaceEntryKind::File));
        let request = state
            .submit_rename("docs/README.md")
            .expect("rename request");
        let outcome = block_on(source.rename_workspace_entry("README.md", "docs/README.md"))
            .map(FileOpOutcome::Rename);
        assert_eq!(state.apply_file_op(&request, outcome), FileOpApply::Failed);
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Failed {
                error: WorkbenchError::AlreadyExists,
                ..
            }
        ));
        assert!(
            matches!(state.dir(""), Some(DirState::Ready(_))),
            "a failed rename must not refresh the tree"
        );

        source.set_rename(Ok(renamed.clone()));
        let retry = state.retry_file_op().expect("retry request");
        assert_eq!(retry.action(), request.action());
        assert_eq!(
            state.apply_file_op(&request, Ok(FileOpOutcome::Rename(renamed.clone()))),
            FileOpApply::Stale,
            "the old request is stale after a retry"
        );
        let outcome = block_on(source.rename_workspace_entry("README.md", "docs/README.md"))
            .map(FileOpOutcome::Rename);
        let FileOpApply::Succeeded { refresh } = state.apply_file_op(&retry, outcome) else {
            panic!("rename retry must succeed");
        };
        let refresh = refresh.expect("root refresh after rename");
        assert_eq!(refresh.api_path(), ".");
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert_eq!(state.preview(), &PreviewState::None);
        assert_eq!(state.file_op_state(), &FileOpState::Closed);
        assert_eq!(
            source.rename_calls(),
            vec![
                ("README.md".to_owned(), "docs/README.md".to_owned()),
                ("README.md".to_owned(), "docs/README.md".to_owned()),
            ]
        );

        // 成功回执必须回显请求路径；错误的成功回执不能触发刷新。
        let mut state = WorkbenchState::new(
            Lang::EnUs,
            Some(Arc::new(source.clone()) as Arc<dyn WorkbenchSource>),
        );
        let root = state.refresh().expect("root");
        assert!(state.apply_tree(&root, Ok(root_tree())));
        assert!(state.open_rename("README.md", WorkspaceEntryKind::File));
        let request = state
            .submit_rename("docs/README.md")
            .expect("rename request");
        let wrong = WorkspaceRename {
            from: "README.md".to_owned(),
            to: "elsewhere.md".to_owned(),
            kind: WorkspaceEntryKind::File,
        };
        assert_eq!(
            state.apply_file_op(&request, Ok(FileOpOutcome::Rename(wrong))),
            FileOpApply::Failed
        );
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Failed {
                error: WorkbenchError::InvalidResponse,
                ..
            }
        ));
        assert!(
            matches!(state.dir(""), Some(DirState::Ready(_))),
            "a mismatched success receipt must not refresh"
        );
        assert!(state.retry_file_op().is_some());
    }

    #[test]
    fn delete_requires_confirmation_cancels_without_calls_and_closes_the_deleted_preview() {
        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        source.set_delete(Ok(WorkspaceDeletion {
            path: "README.md".to_owned(),
            kind: WorkspaceEntryKind::File,
            deleted: true,
        }));
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        let root = state.refresh().expect("root");
        assert!(state.apply_tree(&root, Ok(root_tree())));
        let preview = state.select_file("README.md").expect("preview");
        assert!(state.apply_preview(&preview, Ok(workspace_file("README.md", "# Chiron\n"))));
        assert!(state.begin_edit());
        assert!(state.set_draft("# Edited before delete\n"));

        assert!(
            state.confirm_delete().is_none(),
            "deleting needs an open confirmation first"
        );
        assert!(source.delete_calls().is_empty());

        // 第一次点击“删除”：只打开二次确认，取消后没有任何调用，预览与草稿保持不变。
        assert!(state.open_delete("README.md", WorkspaceEntryKind::File));
        assert!(matches!(state.file_op_state(), FileOpState::Editing { .. }));
        assert!(
            source.delete_calls().is_empty(),
            "opening the confirmation must not delete anything"
        );
        assert!(state.cancel_file_op());
        assert_eq!(state.file_op_state(), &FileOpState::Closed);
        assert!(
            source.delete_calls().is_empty(),
            "cancelling must not delete anything"
        );
        assert_eq!(
            state.preview(),
            &PreviewState::Ready(workspace_file("README.md", "# Chiron\n"))
        );
        assert_eq!(
            state.edit_state(),
            &EditState::Editing {
                path: "README.md".to_owned(),
                content: "# Edited before delete\n".to_owned(),
            },
            "cancelling the delete confirmation keeps the editor as it was"
        );

        // 再次点击“删除”并在确认面板点击“永久删除”。
        assert!(state.open_delete("README.md", WorkspaceEntryKind::File));
        let request = state.confirm_delete().expect("confirmed delete request");
        assert_eq!(
            request.action(),
            &FileOpAction::Delete {
                path: "README.md".to_owned(),
            }
        );
        let outcome =
            block_on(source.delete_workspace_entry("README.md")).map(FileOpOutcome::Delete);
        let FileOpApply::Succeeded { refresh } = state.apply_file_op(&request, outcome) else {
            panic!("confirmed delete must succeed");
        };
        assert!(refresh.is_some());
        assert_eq!(source.delete_calls(), vec!["README.md".to_owned()]);
        assert_eq!(state.file_op_state(), &FileOpState::Closed);
        assert_eq!(
            state.preview(),
            &PreviewState::None,
            "the deleted file preview must close"
        );
        assert_eq!(state.selected(), None);
        assert_eq!(
            state.edit_state(),
            &EditState::Closed,
            "the deleted file's draft is dropped"
        );
        assert_eq!(state.dir(""), Some(&DirState::Loading));
        assert!(
            !state.apply_preview(&preview, Ok(workspace_file("README.md", "# late\n"))),
            "an in-flight preview for the deleted file is stale after the refresh"
        );

        // 非空目录：真实 409 not_empty 保留确认面板并可重试，不伪造成功。
        source.set_delete(Err(http_error(409, "not_empty")));
        assert!(state.open_delete("src", WorkspaceEntryKind::Directory));
        let request = state.confirm_delete().expect("delete directory request");
        let outcome = block_on(source.delete_workspace_entry("src")).map(FileOpOutcome::Delete);
        assert_eq!(state.apply_file_op(&request, outcome), FileOpApply::Failed);
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Failed {
                error: WorkbenchError::NotEmpty,
                ..
            }
        ));
        assert!(source.delete_calls().ends_with(&["src".to_owned()]));
        assert!(state.retry_file_op().is_some());
    }

    #[test]
    fn file_ops_are_disabled_without_a_source_while_saving_and_while_working() {
        let mut offline = WorkbenchState::new(Lang::EnUs, None);
        assert!(!offline.can_begin_file_op());
        assert!(!offline.open_create_file());
        assert!(!offline.open_create_directory());
        assert!(!offline.open_rename("README.md", WorkspaceEntryKind::File));
        assert!(!offline.open_delete("README.md", WorkspaceEntryKind::File));
        assert!(offline.confirm_delete().is_none());
        assert_eq!(offline.file_op_state(), &FileOpState::Closed);

        let source = FakeSource::new(
            Ok(root_tree()),
            Ok(workspace_file("README.md", "# Chiron\n")),
        );
        source.set_write(Ok(workspace_file("README.md", "# Saved\n")));
        let mut state = ready_for_edit(&source, "README.md", "# Chiron\n");
        assert!(state.begin_edit());
        assert!(
            state.open_create_file(),
            "opening a form while merely editing is allowed"
        );
        assert!(!state.can_begin_file_op());
        assert!(!state.open_create_directory());
        assert!(state.set_draft("# Saved\n"));
        let save = state.begin_save().expect("save request");
        assert!(state.is_saving());
        assert!(
            state.submit_create_file("new.txt").is_none(),
            "a file op cannot be submitted while a save is in flight"
        );
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Editing { error: None, .. }
        ));
        let result = block_on(source.write_workspace_file(save.path(), save.content()));
        assert!(state.apply_save(&save, result));
        assert!(!state.is_saving());
        let request = state
            .submit_create_file("new.txt")
            .expect("submit works again after the save finishes");
        assert_eq!(request.kind(), FileOpKind::CreateFile);
        assert!(state.is_file_op_busy());
        assert!(
            !state.begin_edit(),
            "editing cannot start while a file op is in flight"
        );
        assert!(state.refresh().is_none());
        assert!(state.select_file("docs/new.txt").is_none());
        assert!(!state.open_delete("README.md", WorkspaceEntryKind::File));
        assert!(!state.cancel_file_op());
        assert!(
            state.retry_file_op().is_none(),
            "retry is only available after a failure"
        );
        assert!(
            source.create_file_calls().is_empty(),
            "only the page's spawn step calls the source"
        );
    }

    #[test]
    fn a_401_emits_the_unauthenticated_event_once_and_keeps_retry_available() {
        let source = FakeSource::new(Ok(root_tree()), Ok(workspace_file("docs/new.md", "")));
        source.set_create_file(Err(ClientError::Unauthenticated("expired".to_owned())));
        let source_arc: Arc<dyn WorkbenchSource> = Arc::new(source.clone());
        let mut state = WorkbenchState::new(Lang::EnUs, Some(source_arc));
        let root = state.refresh().expect("root");
        assert!(state.apply_tree(&root, Ok(root_tree())));
        assert!(state.open_create_file());
        let request = state
            .submit_create_file("docs/new.md")
            .expect("create request");
        let outcome =
            block_on(source.create_workspace_file("docs/new.md", "")).map(FileOpOutcome::File);
        assert_eq!(state.apply_file_op(&request, outcome), FileOpApply::Failed);
        assert!(matches!(
            state.file_op_state(),
            FileOpState::Failed {
                error: WorkbenchError::Unauthenticated,
                ..
            }
        ));
        assert_eq!(
            state.take_auth_event(),
            Some(WorkbenchEvent::Unauthenticated)
        );
        assert_eq!(state.take_auth_event(), None, "one 401 emits one event");
        assert!(
            state.retry_file_op().is_some(),
            "a 401 keeps the form retryable"
        );
        assert_eq!(
            state.apply_file_op(
                &request,
                Err(ClientError::Unauthenticated("old".to_owned()))
            ),
            FileOpApply::Stale
        );
        assert_eq!(
            state.take_auth_event(),
            None,
            "stale 401 responses emit nothing"
        );

        // 既有工作区读取也同样发出认证事件。
        let source = FakeSource::new(
            Err(ClientError::Unauthenticated("expired".to_owned())),
            Err(ClientError::Unauthenticated("expired".to_owned())),
        );
        let mut state = WorkbenchState::new(
            Lang::EnUs,
            Some(Arc::new(source.clone()) as Arc<dyn WorkbenchSource>),
        );
        let root = state.refresh().expect("root");
        assert!(state.apply_tree(
            &root,
            Err(ClientError::Unauthenticated("expired".to_owned()))
        ));
        assert_eq!(
            state.take_auth_event(),
            Some(WorkbenchEvent::Unauthenticated)
        );
        let preview = state.select_file("README.md").expect("preview");
        assert!(state.apply_preview(
            &preview,
            Err(ClientError::Unauthenticated("expired".to_owned()))
        ));
        assert_eq!(
            state.take_auth_event(),
            Some(WorkbenchEvent::Unauthenticated)
        );
        assert_eq!(state.take_auth_event(), None);
    }

    #[test]
    fn file_op_errors_are_classified_and_localized_in_three_languages() {
        assert_eq!(
            WorkbenchError::classify(&http_error(409, "already_exists")),
            WorkbenchError::AlreadyExists
        );
        assert_eq!(
            WorkbenchError::classify(&http_error(409, "not_empty")),
            WorkbenchError::NotEmpty
        );
        assert_eq!(
            WorkbenchError::classify(&http_error(409, "not_a_git_repository")),
            WorkbenchError::NotGitRepository
        );
        for lang in Lang::ALL {
            for error in [
                WorkbenchError::AlreadyExists,
                WorkbenchError::NotEmpty,
                WorkbenchError::InvalidPath,
                WorkbenchError::TooLarge,
                WorkbenchError::NotText,
                WorkbenchError::Forbidden,
                WorkbenchError::WorkspaceUnavailable,
                WorkbenchError::Unauthenticated,
                WorkbenchError::EmptyPath,
                WorkbenchError::SamePath,
            ] {
                assert!(!error.message(*lang).is_empty(), "{lang:?} {error:?}");
            }
        }
        assert!(
            WorkbenchError::NotEmpty
                .message(Lang::ZhCn)
                .contains("非空")
        );
        assert!(WorkbenchError::NotEmpty.message(Lang::Ar).contains("فارغ"));
        assert!(
            WorkbenchError::AlreadyExists
                .message(Lang::EnUs)
                .contains("already exists")
        );
        assert!(
            WorkbenchError::AlreadyExists
                .message(Lang::Ar)
                .contains("موجود")
        );
    }

    #[test]
    fn workbench_source_defaults_report_unsupported_for_search_and_git() {
        let unsupported = UnsupportedClient;
        for error in [
            block_on(WorkbenchSource::create_workspace_file(
                &unsupported,
                "a.txt",
                "",
            ))
            .map(|_| ()),
            block_on(WorkbenchSource::create_workspace_directory(
                &unsupported,
                "docs",
            ))
            .map(|_| ()),
            block_on(WorkbenchSource::rename_workspace_entry(
                &unsupported,
                "a.txt",
                "b.txt",
            ))
            .map(|_| ()),
            block_on(WorkbenchSource::delete_workspace_entry(
                &unsupported,
                "a.txt",
            ))
            .map(|_| ()),
        ] {
            assert!(
                matches!(error, Err(ClientError::Unsupported(_))),
                "{error:?}"
            );
        }
        let query = WorkspaceSearchQuery::new("needle");
        assert!(matches!(
            block_on(WorkbenchSource::search_workspace(&unsupported, &query)),
            Err(ClientError::Unsupported(_))
        ));
        assert!(matches!(
            block_on(WorkbenchSource::git_workspace_status(&unsupported)),
            Err(ClientError::Unsupported(_))
        ));
        for staged in [false, true] {
            assert!(matches!(
                block_on(WorkbenchSource::git_workspace_diff(&unsupported, staged)),
                Err(ClientError::Unsupported(_))
            ));
        }

        // 只实现文件树/预览的数据源继承默认搜索与 Git：如实 Unsupported，不伪造空成功。
        let mut state = WorkbenchState::new(
            Lang::EnUs,
            Some(Arc::new(UnsupportedClient) as Arc<dyn WorkbenchSource>),
        );
        let request = state.begin_search(query.clone()).expect("planned search");
        let result = block_on(WorkbenchSource::search_workspace(
            &UnsupportedClient,
            request.query(),
        ));
        assert!(state.apply_search(&request, result));
        assert!(matches!(
            state.search_state(),
            SearchState::Failed {
                error: WorkbenchError::Unsupported,
                ..
            }
        ));
        assert!(
            state.retry_search().is_some(),
            "an Unsupported failure is retryable but never becomes Ready by itself"
        );

        let (status, diff) = state.reload_git();
        let status = status.expect("status request");
        let diff = diff.expect("diff request");
        let result = block_on(WorkbenchSource::git_workspace_status(&UnsupportedClient));
        assert!(state.apply_git_status(&status, result));
        assert_eq!(
            state.git_status_state(),
            &GitStatusState::Failed(WorkbenchError::Unsupported)
        );
        let result = block_on(WorkbenchSource::git_workspace_diff(
            &UnsupportedClient,
            diff.staged(),
        ));
        assert!(state.apply_git_diff(&diff, result));
        assert_eq!(
            state.git_diff_state(),
            &GitDiffState::Failed {
                staged: false,
                error: WorkbenchError::Unsupported
            }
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
