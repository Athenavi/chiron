//! Chat 附件纯状态（不依赖 gpui）：待发送上传队列、失败重试、迟到结果丢弃，以及历史消息
//! 附件真实内容的加载缓存。
//!
//! 发送队列与 `ChatState` 的会话代数绑定：切换会话 / 新建 / 重新加载 / hydration / 登出时
//! 清空队列，并把已上传但尚未绑定的附件 id 交给 Shell 做尽力而为的服务端删除（孤儿清理）。
//! 每个上传 / 下载 token 单调递增，迟到结果按 token + 会话双重校验后被丢弃。
//!
//! 复用的客户端约束：[`ATTACHMENTS_MAX_PER_MESSAGE`] / [`ATTACHMENTS_MAX_TOTAL_BYTES`] /
//! [`ATTACHMENT_MAX_BYTES`]，媒体类型白名单与真实内容哨兵校验来自 `chiron-client`。

use std::collections::BTreeMap;

use chiron_client::{
    ATTACHMENT_ALLOWED_TYPES, ATTACHMENT_MAX_BYTES, ATTACHMENT_MAX_FILENAME_CHARS,
    ATTACHMENTS_MAX_PER_MESSAGE, ATTACHMENTS_MAX_TOTAL_BYTES, Attachment, ClientError,
    MessageAttachment, UploadAttachmentRequest, attachment_bytes_match_media_type,
};

use crate::i18n::Lang;

// ---------------------------------------------------------------------------
// 本地文案（不改共享 i18n 表；zh-CN / en-US / ar）
// ---------------------------------------------------------------------------

/// 附件相关的界面文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentLabel {
    /// “添加附件”按钮。
    AttachFiles,
    /// 附件选择 / 空状态的辅助说明。
    AttachHint,
    /// 上传中状态。
    Uploading,
    /// 上传失败状态。
    UploadFailed,
    /// 已上传、可发送。
    Uploaded,
    /// 重试。
    Retry,
    /// 移除。
    Remove,
    /// 关闭提示。
    Dismiss,
    /// 展开真实内容。
    ShowContent,
    /// 收起真实内容。
    HideContent,
    /// 内容加载中。
    LoadingContent,
    /// 内容加载失败。
    ContentFailed,
    /// 图片附件标题。
    ImageLabel,
    /// 文本附件标题。
    TextLabel,
    /// JSON 附件标题。
    JsonLabel,
}

/// 附件界面文案（按语言返回非空静态文本）。
pub fn attachment_label(lang: Lang, label: AttachmentLabel) -> &'static str {
    match (lang, label) {
        (Lang::ZhCn, AttachmentLabel::AttachFiles) => "添加附件",
        (Lang::ZhCn, AttachmentLabel::AttachHint) => {
            "支持文本 / Markdown / JSON 与 PNG、JPEG、WebP、GIF 图片，单个 ≤ 512 KiB，每条消息最多 8 个、总计 ≤ 1 MiB"
        }
        (Lang::ZhCn, AttachmentLabel::Uploading) => "上传中…",
        (Lang::ZhCn, AttachmentLabel::UploadFailed) => "上传失败",
        (Lang::ZhCn, AttachmentLabel::Uploaded) => "已上传",
        (Lang::ZhCn, AttachmentLabel::Retry) => "重试",
        (Lang::ZhCn, AttachmentLabel::Remove) => "移除",
        (Lang::ZhCn, AttachmentLabel::Dismiss) => "关闭",
        (Lang::ZhCn, AttachmentLabel::ShowContent) => "查看内容",
        (Lang::ZhCn, AttachmentLabel::HideContent) => "收起内容",
        (Lang::ZhCn, AttachmentLabel::LoadingContent) => "内容加载中…",
        (Lang::ZhCn, AttachmentLabel::ContentFailed) => "内容加载失败",
        (Lang::ZhCn, AttachmentLabel::ImageLabel) => "图片附件",
        (Lang::ZhCn, AttachmentLabel::TextLabel) => "文本附件",
        (Lang::ZhCn, AttachmentLabel::JsonLabel) => "JSON 附件",
        (Lang::EnUs, AttachmentLabel::AttachFiles) => "Attach files",
        (Lang::EnUs, AttachmentLabel::AttachHint) => {
            "Text / Markdown / JSON and PNG, JPEG, WebP, GIF images; up to 512 KiB each, 8 files and 1 MiB total per message"
        }
        (Lang::EnUs, AttachmentLabel::Uploading) => "Uploading…",
        (Lang::EnUs, AttachmentLabel::UploadFailed) => "Upload failed",
        (Lang::EnUs, AttachmentLabel::Uploaded) => "Uploaded",
        (Lang::EnUs, AttachmentLabel::Retry) => "Retry",
        (Lang::EnUs, AttachmentLabel::Remove) => "Remove",
        (Lang::EnUs, AttachmentLabel::Dismiss) => "Dismiss",
        (Lang::EnUs, AttachmentLabel::ShowContent) => "Show content",
        (Lang::EnUs, AttachmentLabel::HideContent) => "Hide content",
        (Lang::EnUs, AttachmentLabel::LoadingContent) => "Loading content…",
        (Lang::EnUs, AttachmentLabel::ContentFailed) => "Couldn't load content",
        (Lang::EnUs, AttachmentLabel::ImageLabel) => "Image attachment",
        (Lang::EnUs, AttachmentLabel::TextLabel) => "Text attachment",
        (Lang::EnUs, AttachmentLabel::JsonLabel) => "JSON attachment",
        (_, AttachmentLabel::AttachFiles) => "إرفاق ملفات",
        (_, AttachmentLabel::AttachHint) => {
            "نصوص / Markdown / JSON وصور PNG وJPEG وWebP وGIF؛ حتى 512 كيلوبايت للملف، و8 ملفات و1 ميجابايت لكل رسالة"
        }
        (_, AttachmentLabel::Uploading) => "جارٍ الرفع…",
        (_, AttachmentLabel::UploadFailed) => "فشل الرفع",
        (_, AttachmentLabel::Uploaded) => "تم الرفع",
        (_, AttachmentLabel::Retry) => "إعادة المحاولة",
        (_, AttachmentLabel::Remove) => "إزالة",
        (_, AttachmentLabel::Dismiss) => "إغلاق",
        (_, AttachmentLabel::ShowContent) => "عرض المحتوى",
        (_, AttachmentLabel::HideContent) => "إخفاء المحتوى",
        (_, AttachmentLabel::LoadingContent) => "جارٍ تحميل المحتوى…",
        (_, AttachmentLabel::ContentFailed) => "تعذّر تحميل المحتوى",
        (_, AttachmentLabel::ImageLabel) => "مرفق صورة",
        (_, AttachmentLabel::TextLabel) => "مرفق نصي",
        (_, AttachmentLabel::JsonLabel) => "مرفق JSON",
    }
}

/// 本地选择 / 校验问题（未发出上传请求或本地拒绝）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentProblem {
    /// 文件选择器不可用或被平台拒绝。
    PickerFailed,
    /// 文件读取失败或不是普通文件。
    ReadFailed,
    /// 文件为空。
    Empty,
    /// 单个文件超过 512 KiB。
    TooLarge,
    /// 类型不在白名单或真实内容与声明类型不符。
    UnsupportedType,
    /// 文件名为空 / 不可用 / 过长。
    InvalidFilename,
    /// 每条消息最多 8 个附件。
    TooMany,
    /// 待发送附件总大小超过 1 MiB。
    TotalTooLarge,
    /// 当前 Chat 状态不允许添加附件。
    Unavailable,
}

impl AttachmentProblem {
    /// 当前语言下的本地化文案。
    pub fn label(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::ZhCn, AttachmentProblem::PickerFailed) => "无法打开文件选择器",
            (Lang::ZhCn, AttachmentProblem::ReadFailed) => "读取本地文件失败",
            (Lang::ZhCn, AttachmentProblem::Empty) => "文件为空",
            (Lang::ZhCn, AttachmentProblem::TooLarge) => "文件超过 512 KiB 上限",
            (Lang::ZhCn, AttachmentProblem::UnsupportedType) => {
                "不支持的文件类型或内容（支持文本、Markdown、JSON、PNG/JPEG/WebP/GIF）"
            }
            (Lang::ZhCn, AttachmentProblem::InvalidFilename) => "文件名无效",
            (Lang::ZhCn, AttachmentProblem::TooMany) => "每条消息最多 8 个附件",
            (Lang::ZhCn, AttachmentProblem::TotalTooLarge) => "待发送附件总大小超过 1 MiB",
            (Lang::ZhCn, AttachmentProblem::Unavailable) => "当前会话还不能添加附件",
            (Lang::EnUs, AttachmentProblem::PickerFailed) => "Couldn't open the file picker",
            (Lang::EnUs, AttachmentProblem::ReadFailed) => "Couldn't read the local file",
            (Lang::EnUs, AttachmentProblem::Empty) => "The file is empty",
            (Lang::EnUs, AttachmentProblem::TooLarge) => "The file exceeds the 512 KiB limit",
            (Lang::EnUs, AttachmentProblem::UnsupportedType) => {
                "Unsupported file type or content (text, Markdown, JSON, PNG/JPEG/WebP/GIF are supported)"
            }
            (Lang::EnUs, AttachmentProblem::InvalidFilename) => "Invalid filename",
            (Lang::EnUs, AttachmentProblem::TooMany) => "A message may attach at most 8 files",
            (Lang::EnUs, AttachmentProblem::TotalTooLarge) => {
                "Pending attachments exceed 1 MiB in total"
            }
            (Lang::EnUs, AttachmentProblem::Unavailable) => {
                "Attachments can't be added to this conversation right now"
            }
            (_, AttachmentProblem::PickerFailed) => "تعذّر فتح منتقي الملفات",
            (_, AttachmentProblem::ReadFailed) => "تعذّرت قراءة الملف المحلي",
            (_, AttachmentProblem::Empty) => "الملف فارغ",
            (_, AttachmentProblem::TooLarge) => "الملف يتجاوز حد 512 كيلوبايت",
            (_, AttachmentProblem::UnsupportedType) => {
                "نوع الملف أو محتواه غير مدعوم (النصوص وMarkdown وJSON وصور PNG/JPEG/WebP/GIF مدعومة)"
            }
            (_, AttachmentProblem::InvalidFilename) => "اسم الملف غير صالح",
            (_, AttachmentProblem::TooMany) => "يمكن إرفاق 8 ملفات كحد أقصى للرسالة",
            (_, AttachmentProblem::TotalTooLarge) => "مجموع المرفقات المعلّقة يتجاوز 1 ميجابايت",
            (_, AttachmentProblem::Unavailable) => "لا يمكن إضافة مرفقات إلى هذه المحادثة الآن",
        }
    }
}

/// 上传请求失败分类（只保留稳定类别，不保存服务端自由文本）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentFailure {
    /// 401 / 登录失效。
    Unauthenticated,
    /// 当前客户端不支持附件。
    Unsupported,
    /// 400 / 本地校验：附件内容或文件名被拒绝。
    Invalid,
    /// 413：附件超过大小限制。
    TooLarge,
    /// 409：附件已绑定或绑定冲突。
    Conflict,
    /// 404：附件不存在或已被删除。
    NotFound,
    /// 其它传输 / 服务端错误。
    Other,
}

impl AttachmentFailure {
    /// 把客户端错误归类为可本地化的附件失败类别。
    pub fn from_client_error(error: &ClientError) -> Self {
        match error {
            ClientError::Unauthenticated(_) => Self::Unauthenticated,
            ClientError::Unsupported(_) => Self::Unsupported,
            ClientError::Config(_) => Self::Invalid,
            ClientError::HttpStatus { status, .. } => match *status {
                401 => Self::Unauthenticated,
                400 | 422 => Self::Invalid,
                404 => Self::NotFound,
                409 => Self::Conflict,
                413 => Self::TooLarge,
                _ => Self::Other,
            },
            _ => Self::Other,
        }
    }

    /// 当前语言下的本地化文案。
    pub fn label(self, lang: Lang) -> &'static str {
        match (lang, self) {
            (Lang::ZhCn, AttachmentFailure::Unauthenticated) => "登录已失效，请重新登录",
            (Lang::ZhCn, AttachmentFailure::Unsupported) => "当前环境不支持附件",
            (Lang::ZhCn, AttachmentFailure::Invalid) => "附件校验失败",
            (Lang::ZhCn, AttachmentFailure::TooLarge) => "附件超过大小限制",
            (Lang::ZhCn, AttachmentFailure::Conflict) => "附件已被发送或绑定",
            (Lang::ZhCn, AttachmentFailure::NotFound) => "附件不存在或已被删除",
            (Lang::ZhCn, AttachmentFailure::Other) => "上传失败，请重试",
            (Lang::EnUs, AttachmentFailure::Unauthenticated) => "Signed out; please sign in again",
            (Lang::EnUs, AttachmentFailure::Unsupported) => {
                "Attachments aren't supported in this environment"
            }
            (Lang::EnUs, AttachmentFailure::Invalid) => "The attachment was rejected",
            (Lang::EnUs, AttachmentFailure::TooLarge) => "The attachment exceeds the size limit",
            (Lang::EnUs, AttachmentFailure::Conflict) => "The attachment was already sent or bound",
            (Lang::EnUs, AttachmentFailure::NotFound) => {
                "The attachment doesn't exist or was deleted"
            }
            (Lang::EnUs, AttachmentFailure::Other) => "Upload failed; please retry",
            (_, AttachmentFailure::Unauthenticated) => "انتهت الجلسة؛ يرجى تسجيل الدخول مجددًا",
            (_, AttachmentFailure::Unsupported) => "المرفقات غير مدعومة في هذه البيئة",
            (_, AttachmentFailure::Invalid) => "تم رفض المرفق",
            (_, AttachmentFailure::TooLarge) => "المرفق يتجاوز حد الحجم",
            (_, AttachmentFailure::Conflict) => "تم إرسال المرفق أو ربطه بالفعل",
            (_, AttachmentFailure::NotFound) => "المرفق غير موجود أو تم حذفه",
            (_, AttachmentFailure::Other) => "فشل الرفع؛ يرجى إعادة المحاولة",
        }
    }
}

/// 有附件上传失败时 Composer 上方的明确提示（失败不阻止纯文本发送）。
pub fn failed_attachments_notice(lang: Lang, failed: usize) -> String {
    match lang {
        Lang::ZhCn => format!("有 {failed} 个附件上传失败，本次发送不会附带它们。"),
        Lang::EnUs => {
            format!("{failed} attachment(s) failed to upload and won't be attached to this send.")
        }
        Lang::Ar => format!("فشل رفع {failed} مرفق/مرفقات ولن تُرفق بهذه الرسالة."),
    }
}

/// 人类可读的附件大小（二进制单位，一位小数）。
pub fn attachment_size_label(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// 网关在用户消息正文里追加的附件上下文起始标记（模型输入与持久化正文逐字节一致）。
pub const ATTACHMENT_CONTEXT_BEGIN_MARKER: &str = "\n\n[chiron:attachment-context begin]\n";

/// 用户消息的可见正文：带附件时剥掉网关注入的附件上下文块，只保留用户自己输入的文字。
///
/// 附件本身由消息的 `attachments` 元数据和真实内容端点单独渲染；没有附件的旧消息保持
/// 原文逐字节不变。找不到起始标记时也保持原文（不按猜测截断）。
pub fn user_message_text<'a>(content: &'a str, attachments: &[MessageAttachment]) -> &'a str {
    if attachments.is_empty() {
        return content;
    }
    match content.find(ATTACHMENT_CONTEXT_BEGIN_MARKER) {
        Some(index) => &content[..index],
        None => content,
    }
}

// ---------------------------------------------------------------------------
// 待发送附件
// ---------------------------------------------------------------------------

/// 待发送附件的上传阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingAttachmentPhase {
    /// 上传请求已发出，等待服务端元数据。
    Uploading,
    /// 服务端已接受，附件处于 pending（尚未绑定消息）。
    Ready {
        /// 服务端附件 id。
        attachment_id: String,
    },
    /// 上传失败，可重试。
    Failed(AttachmentFailure),
}

/// 一个待发送附件：本地真实字节 + 上传状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAttachment {
    /// 稳定的本地 key（用于渲染 id 与移除 / 重试定位）。
    pub key: u64,
    /// 当前上传尝试的 token（重试会推进）。
    pub token: u64,
    /// 所属会话 id（清理孤儿时使用）。
    pub session_id: String,
    /// 规范化后的展示文件名。
    pub filename: String,
    /// 声明媒体类型（白名单之一）。
    pub media_type: String,
    /// 真实字节数。
    pub size: usize,
    /// 真实本地字节（用于缩略图、重试与上传）。
    pub bytes: Vec<u8>,
    /// 当前上传阶段。
    pub phase: PendingAttachmentPhase,
}

impl PendingAttachment {
    /// 是否正在上传。
    pub fn is_uploading(&self) -> bool {
        matches!(self.phase, PendingAttachmentPhase::Uploading)
    }

    /// 是否已上传成功并可直接发送。
    pub fn is_ready(&self) -> bool {
        matches!(self.phase, PendingAttachmentPhase::Ready { .. })
    }

    /// 是否上传失败。
    pub fn is_failed(&self) -> bool {
        matches!(self.phase, PendingAttachmentPhase::Failed(_))
    }

    /// 已上传成功时的服务端附件 id。
    pub fn attachment_id(&self) -> Option<&str> {
        match &self.phase {
            PendingAttachmentPhase::Ready { attachment_id } => Some(attachment_id),
            _ => None,
        }
    }

    /// 是否是可以直接渲染的图片类型。
    pub fn is_image(&self) -> bool {
        media_type_is_image(&self.media_type)
    }
}

fn media_type_is_image(media_type: &str) -> bool {
    media_type.starts_with("image/") && ATTACHMENT_ALLOWED_TYPES.contains(&media_type)
}

/// 一次上传请求的防陈旧令牌（会话 + 附件 key + 上传 token + 已编码请求）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentUploadTicket {
    session_id: String,
    key: u64,
    token: u64,
    request: UploadAttachmentRequest,
}

impl AttachmentUploadTicket {
    /// 所属会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 待发送附件的稳定本地 key。
    pub fn key(&self) -> u64 {
        self.key
    }

    /// 当前上传尝试的 token。
    pub fn token(&self) -> u64 {
        self.token
    }

    /// 上传所需的请求 DTO（真实字节的 canonical base64）。
    pub fn request(&self) -> &UploadAttachmentRequest {
        &self.request
    }
}

/// 已上传但用户不再需要（移除 / 切换会话 / 登出 / 迟到成功）的附件，等待 Shell 尽力删除。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentOrphan {
    /// 所属会话 id。
    pub session_id: String,
    /// 服务端附件 id。
    pub attachment_id: String,
}

/// 应用一次上传结果的效果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentUploadOutcome {
    /// 结果已写入对应待发送附件（成功或失败）。
    Applied,
    /// token 已过期 / 条目已清理；结果被丢弃。
    Stale,
    /// 迟到但服务端确实创建了附件：结果被丢弃，Shell 应尽力删除这个孤儿。
    Orphan(Attachment),
}

/// 待发送附件队列（纯状态）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ChatAttachments {
    items: Vec<PendingAttachment>,
    /// 单调递增：同时用于 key 与新上传 token，重试只推进 token。
    serial: u64,
    notice: Option<AttachmentProblem>,
    orphans: Vec<AttachmentOrphan>,
}

impl ChatAttachments {
    /// 当前待发送附件（按添加顺序）。
    pub fn items(&self) -> &[PendingAttachment] {
        &self.items
    }

    /// 是否没有任何待发送附件。
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// 当前数量。
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// 是否还有上传中的附件。
    pub fn has_uploading(&self) -> bool {
        self.items.iter().any(PendingAttachment::is_uploading)
    }

    /// 上传失败的数量。
    pub fn failed_count(&self) -> usize {
        self.items.iter().filter(|item| item.is_failed()).count()
    }

    /// 是否至少有一个已上传成功、可随消息发送的附件。
    pub fn has_ready(&self) -> bool {
        self.items.iter().any(PendingAttachment::is_ready)
    }

    /// 已上传成功、可随下一条消息发送的附件 id（按添加顺序）。
    pub fn ready_attachment_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .filter_map(|item| item.attachment_id().map(str::to_owned))
            .collect()
    }

    /// 最近一次本地选择 / 校验提示。
    pub fn notice(&self) -> Option<AttachmentProblem> {
        self.notice
    }

    /// 设置本地问题提示。
    pub fn report_problem(&mut self, problem: AttachmentProblem) {
        self.notice = Some(problem);
    }

    /// 清除本地问题提示。
    pub fn dismiss_problem(&mut self) {
        self.notice = None;
    }

    /// 校验并把一个本地文件加入上传队列；失败时记录提示并返回问题类别。
    pub fn begin_upload(
        &mut self,
        session_id: &str,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> Result<AttachmentUploadTicket, AttachmentProblem> {
        match self.prepare_upload(session_id, filename, media_type, bytes) {
            Ok(ticket) => {
                self.notice = None;
                Ok(ticket)
            }
            Err(problem) => {
                self.notice = Some(problem);
                Err(problem)
            }
        }
    }

    fn prepare_upload(
        &mut self,
        session_id: &str,
        filename: &str,
        media_type: &str,
        bytes: Vec<u8>,
    ) -> Result<AttachmentUploadTicket, AttachmentProblem> {
        if session_id.trim().is_empty() {
            return Err(AttachmentProblem::Unavailable);
        }
        let filename = sanitize_local_filename(filename)?;
        let media_type = media_type.trim();
        if !ATTACHMENT_ALLOWED_TYPES.contains(&media_type) {
            return Err(AttachmentProblem::UnsupportedType);
        }
        if bytes.is_empty() {
            return Err(AttachmentProblem::Empty);
        }
        if bytes.len() > ATTACHMENT_MAX_BYTES {
            return Err(AttachmentProblem::TooLarge);
        }
        if self.items.len() >= ATTACHMENTS_MAX_PER_MESSAGE {
            return Err(AttachmentProblem::TooMany);
        }
        let total = self
            .items
            .iter()
            .map(|item| item.size)
            .fold(bytes.len(), usize::saturating_add);
        if total > ATTACHMENTS_MAX_TOTAL_BYTES {
            return Err(AttachmentProblem::TotalTooLarge);
        }
        if !attachment_bytes_match_media_type(media_type, &bytes) {
            return Err(AttachmentProblem::UnsupportedType);
        }
        self.serial = self.serial.wrapping_add(1);
        let key = self.serial;
        let token = self.serial;
        let request = UploadAttachmentRequest::from_bytes(filename.clone(), media_type, &bytes);
        self.items.push(PendingAttachment {
            key,
            token,
            session_id: session_id.to_owned(),
            filename,
            media_type: media_type.to_owned(),
            size: bytes.len(),
            bytes,
            phase: PendingAttachmentPhase::Uploading,
        });
        Ok(AttachmentUploadTicket {
            session_id: session_id.to_owned(),
            key,
            token,
            request,
        })
    }

    /// 应用一次上传结果；token / 条目已过期时丢弃（迟到的成功上传返回孤儿附件）。
    pub fn apply_upload(
        &mut self,
        ticket: &AttachmentUploadTicket,
        result: Result<Attachment, AttachmentFailure>,
    ) -> AttachmentUploadOutcome {
        let Some(item) = self.items.iter_mut().find(|item| item.key == ticket.key) else {
            return stale_upload(result);
        };
        if item.token != ticket.token
            || item.session_id != ticket.session_id
            || !matches!(item.phase, PendingAttachmentPhase::Uploading)
        {
            return stale_upload(result);
        }
        match result {
            Ok(attachment) => {
                if attachment.session_id != ticket.session_id
                    || !attachment.is_pending()
                    || attachment.id.trim().is_empty()
                {
                    item.phase = PendingAttachmentPhase::Failed(AttachmentFailure::Invalid);
                    return AttachmentUploadOutcome::Applied;
                }
                item.phase = PendingAttachmentPhase::Ready {
                    attachment_id: attachment.id,
                };
                AttachmentUploadOutcome::Applied
            }
            Err(failure) => {
                item.phase = PendingAttachmentPhase::Failed(failure);
                AttachmentUploadOutcome::Applied
            }
        }
    }

    /// 为失败条目重新生成上传 token 与请求；条目不存在或不是失败态时返回 `None`。
    pub fn retry_upload(&mut self, session_id: &str, key: u64) -> Option<AttachmentUploadTicket> {
        let item = self
            .items
            .iter_mut()
            .find(|item| item.key == key && item.is_failed())?;
        if item.session_id != session_id {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        item.token = self.serial;
        item.phase = PendingAttachmentPhase::Uploading;
        let request = UploadAttachmentRequest::from_bytes(
            item.filename.clone(),
            item.media_type.clone(),
            &item.bytes,
        );
        Some(AttachmentUploadTicket {
            session_id: session_id.to_owned(),
            key,
            token: item.token,
            request,
        })
    }

    /// 移除一个待发送附件；已上传成功的附件 id 进入孤儿列表等待服务端删除。
    pub fn remove(&mut self, key: u64) -> bool {
        let Some(index) = self.items.iter().position(|item| item.key == key) else {
            return false;
        };
        let item = self.items.remove(index);
        if let PendingAttachmentPhase::Ready { attachment_id } = item.phase {
            self.orphans.push(AttachmentOrphan {
                session_id: item.session_id,
                attachment_id,
            });
        }
        true
    }

    /// 发送成功后清理队列：这些附件已绑定消息，不能再作为孤儿删除。
    pub fn clear_after_send(&mut self) {
        self.items.clear();
        self.notice = None;
    }

    /// 会话切换 / 重新加载 / 登出：清空队列，已上传成功的附件转入孤儿列表。
    pub fn reset(&mut self) {
        self.notice = None;
        for item in self.items.drain(..) {
            if let PendingAttachmentPhase::Ready { attachment_id } = item.phase {
                self.orphans.push(AttachmentOrphan {
                    session_id: item.session_id,
                    attachment_id,
                });
            }
        }
    }

    /// 取出待删除的孤儿附件（供 Shell 尽力调用 `delete_attachment`）。
    pub fn take_orphans(&mut self) -> Vec<AttachmentOrphan> {
        std::mem::take(&mut self.orphans)
    }
}

fn stale_upload(result: Result<Attachment, AttachmentFailure>) -> AttachmentUploadOutcome {
    match result {
        Ok(attachment) => AttachmentUploadOutcome::Orphan(attachment),
        Err(_) => AttachmentUploadOutcome::Stale,
    }
}

fn sanitize_local_filename(raw: &str) -> Result<String, AttachmentProblem> {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let cleaned: String = base
        .chars()
        .filter(|ch| *ch != '\0' && !ch.is_control())
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return Err(AttachmentProblem::InvalidFilename);
    }
    if cleaned.chars().count() > ATTACHMENT_MAX_FILENAME_CHARS {
        return Err(AttachmentProblem::InvalidFilename);
    }
    Ok(cleaned.to_owned())
}

/// 已读取并通过本地校验的待上传文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedAttachment {
    /// 规范化展示文件名。
    pub filename: String,
    /// 由真实内容 / 扩展名判定的白名单媒体类型。
    pub media_type: &'static str,
    /// 真实字节。
    pub bytes: Vec<u8>,
}

/// 根据真实字节与文件名判定附件媒体类型并做本地校验。
///
/// 图片按真实 magic / 结构哨兵识别；文本按扩展名区分 `application/json` /
/// `text/markdown` / `text/plain`，内容必须与声明一致（例如 `.json` 必须是合法 JSON，
/// 纯文本不能是 HTML/SVG 伪装）。不确定或不允许的内容返回
/// [`AttachmentProblem::UnsupportedType`]。
pub fn prepare_picked_attachment(
    filename: &str,
    bytes: Vec<u8>,
) -> Result<PreparedAttachment, AttachmentProblem> {
    let filename = sanitize_local_filename(filename)?;
    if bytes.is_empty() {
        return Err(AttachmentProblem::Empty);
    }
    if bytes.len() > ATTACHMENT_MAX_BYTES {
        return Err(AttachmentProblem::TooLarge);
    }
    let image_types = ["image/png", "image/jpeg", "image/webp", "image/gif"];
    if let Some(media_type) = image_types
        .into_iter()
        .find(|media_type| attachment_bytes_match_media_type(media_type, &bytes))
    {
        return Ok(PreparedAttachment {
            filename,
            media_type,
            bytes,
        });
    }
    let extension = filename
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    let media_type = match extension.as_str() {
        "json" => {
            if !attachment_bytes_match_media_type("application/json", &bytes) {
                return Err(AttachmentProblem::UnsupportedType);
            }
            "application/json"
        }
        "md" | "markdown" => {
            if !attachment_bytes_match_media_type("text/markdown", &bytes) {
                return Err(AttachmentProblem::UnsupportedType);
            }
            "text/markdown"
        }
        _ => {
            if !attachment_bytes_match_media_type("text/plain", &bytes) {
                return Err(AttachmentProblem::UnsupportedType);
            }
            "text/plain"
        }
    };
    Ok(PreparedAttachment {
        filename,
        media_type,
        bytes,
    })
}

/// 请求一次附件上传；只返回可本地化的失败类别（绝不包含服务端自由文本）。
pub async fn upload_attachment(
    client: &dyn chiron_client::ChironClient,
    ticket: &AttachmentUploadTicket,
) -> Result<Attachment, AttachmentFailure> {
    client
        .upload_attachment(ticket.session_id(), ticket.request())
        .await
        .map_err(|error| AttachmentFailure::from_client_error(&error))
}

/// 请求一次附件真实内容下载；按元数据校验长度与内容结构，不匹配视为失败。
pub async fn download_attachment_content(
    client: &dyn chiron_client::ChironClient,
    ticket: &AttachmentContentTicket,
) -> Result<Vec<u8>, AttachmentFailure> {
    client
        .get_attachment_content(ticket.session_id(), ticket.attachment_id())
        .await
        .map_err(|error| AttachmentFailure::from_client_error(&error))
}

// ---------------------------------------------------------------------------
// 历史消息附件内容缓存
// ---------------------------------------------------------------------------

/// 历史附件真实内容的加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentContentPhase {
    /// 尚未请求。
    Idle,
    /// 下载中。
    Loading { token: u64 },
    /// 真实内容已就绪（长度与元数据一致）。
    Ready { data: Vec<u8> },
    /// 下载 / 校验失败。
    Failed(AttachmentFailure),
}

/// 一条历史附件在界面中的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentPreviewEntry {
    /// 消息给出的安全元数据。
    pub attachment: MessageAttachment,
    /// 内容加载阶段。
    pub phase: AttachmentContentPhase,
    /// 文本 / JSON 是否展开真实内容；图片始终展示缩略图。
    pub expanded: bool,
}

impl AttachmentPreviewEntry {
    /// 是否应该自动加载内容（图片缩略图或用户已展开的文本 / JSON）。
    fn wants_content(&self) -> bool {
        self.attachment.is_image() || self.expanded
    }
}

/// 一次附件内容下载的防陈旧令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentContentTicket {
    session_id: String,
    attachment_id: String,
    token: u64,
    attachment: MessageAttachment,
}

impl AttachmentContentTicket {
    /// 所属会话 id。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// 附件 id。
    pub fn attachment_id(&self) -> &str {
        &self.attachment_id
    }

    /// 下载 token。
    pub fn token(&self) -> u64 {
        self.token
    }

    /// 下载后用于校验长度 / 类型的元数据。
    pub fn attachment(&self) -> &MessageAttachment {
        &self.attachment
    }
}

/// 内容下载结果的应用效果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentContentOutcome {
    /// 已写入缓存（成功或失败）。
    Applied,
    /// token 已过期或会话已切换：结果被丢弃。
    Stale,
}

/// 历史附件内容缓存（纯状态，按会话隔离，迟到的下载结果被丢弃）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttachmentPreviewCache {
    session_id: Option<String>,
    entries: BTreeMap<String, AttachmentPreviewEntry>,
    serial: u64,
}

impl AttachmentPreviewCache {
    /// 当前缓存所属会话。
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    /// 切换到 `session_id` 并登记这些附件元数据（保留同会话中已有内容）。
    pub fn sync(&mut self, session_id: &str, attachments: &[MessageAttachment]) {
        if self.session_id.as_deref() != Some(session_id) {
            self.session_id = Some(session_id.to_owned());
            self.entries.clear();
            self.serial = self.serial.wrapping_add(1);
        }
        for attachment in attachments {
            self.entries
                .entry(attachment.id.clone())
                .or_insert_with(|| AttachmentPreviewEntry {
                    attachment: attachment.clone(),
                    phase: AttachmentContentPhase::Idle,
                    expanded: false,
                });
        }
    }

    /// 清空缓存并推进代数（切换会话 / 登出时调用）。
    pub fn clear(&mut self) {
        self.session_id = None;
        self.entries.clear();
        self.serial = self.serial.wrapping_add(1);
    }

    /// 读取一条缓存条目。
    pub fn entry(&self, attachment_id: &str) -> Option<&AttachmentPreviewEntry> {
        self.entries.get(attachment_id)
    }

    /// 当前所有条目（按附件 id 排序）。
    pub fn entries(&self) -> impl Iterator<Item = &AttachmentPreviewEntry> {
        self.entries.values()
    }

    /// 切换文本 / JSON 附件的展开状态，返回切换后的状态。
    pub fn toggle_expanded(&mut self, session_id: &str, attachment_id: &str) -> bool {
        if self.session_id.as_deref() != Some(session_id) {
            return false;
        }
        match self.entries.get_mut(attachment_id) {
            Some(entry) => {
                entry.expanded = !entry.expanded;
                entry.expanded
            }
            None => false,
        }
    }

    /// 在当前会话中为一条附件开始下载（图片缩略图、展开的文本 / JSON 或显式重试）。
    pub fn begin_load(
        &mut self,
        session_id: &str,
        attachment_id: &str,
    ) -> Option<AttachmentContentTicket> {
        if self.session_id.as_deref() != Some(session_id) {
            return None;
        }
        let entry = self.entries.get_mut(attachment_id)?;
        if matches!(
            entry.phase,
            AttachmentContentPhase::Loading { .. } | AttachmentContentPhase::Ready { .. }
        ) {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        let token = self.serial;
        entry.phase = AttachmentContentPhase::Loading { token };
        Some(AttachmentContentTicket {
            session_id: session_id.to_owned(),
            attachment_id: attachment_id.to_owned(),
            token,
            attachment: entry.attachment.clone(),
        })
    }

    /// 为所有可见且尚未加载的条目开始下载（图片缩略图；已展开的文本 / JSON）。
    pub fn take_auto_requests(&mut self, session_id: &str) -> Vec<AttachmentContentTicket> {
        if self.session_id.as_deref() != Some(session_id) {
            return Vec::new();
        }
        let ids: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                entry.wants_content() && matches!(entry.phase, AttachmentContentPhase::Idle)
            })
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| self.begin_load(session_id, &id))
            .collect()
    }

    /// 应用一次下载结果；会话 / token / 条目不匹配时丢弃并返回
    /// [`AttachmentContentOutcome::Stale`]。成功内容必须与元数据的长度和媒体类型一致。
    pub fn apply_load(
        &mut self,
        ticket: &AttachmentContentTicket,
        result: Result<Vec<u8>, AttachmentFailure>,
    ) -> AttachmentContentOutcome {
        if self.session_id.as_deref() != Some(ticket.session_id.as_str()) {
            return AttachmentContentOutcome::Stale;
        }
        let Some(entry) = self.entries.get_mut(&ticket.attachment_id) else {
            return AttachmentContentOutcome::Stale;
        };
        if !matches!(entry.phase, AttachmentContentPhase::Loading { token } if token == ticket.token)
        {
            return AttachmentContentOutcome::Stale;
        }
        match result {
            Ok(data) => {
                let expected = &ticket.attachment;
                if data.len() as u64 != expected.size
                    || !attachment_bytes_match_media_type(&expected.media_type, &data)
                {
                    entry.phase = AttachmentContentPhase::Failed(AttachmentFailure::Invalid);
                } else {
                    entry.phase = AttachmentContentPhase::Ready { data };
                }
            }
            Err(failure) => {
                entry.phase = AttachmentContentPhase::Failed(failure);
            }
        }
        AttachmentContentOutcome::Applied
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_attachment(id: &str, session_id: &str) -> Attachment {
        Attachment {
            id: id.to_owned(),
            session_id: session_id.to_owned(),
            message_id: None,
            filename: "notes.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            size: 5,
            sha256: "a".repeat(64),
            created_at: 1_700_000_000_000,
            state: chiron_client::ATTACHMENT_STATE_PENDING.to_owned(),
        }
    }

    fn message_attachment(id: &str, media_type: &str, size: u64) -> MessageAttachment {
        MessageAttachment {
            id: id.to_owned(),
            filename: "asset".to_owned(),
            media_type: media_type.to_owned(),
            size,
            sha256: "b".repeat(64),
        }
    }

    #[test]
    fn local_validation_rejects_bad_files_and_bounds() {
        let mut queue = ChatAttachments::default();
        assert_eq!(
            queue.begin_upload("sess_1", "notes.txt", "text/html", b"hi".to_vec()),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert_eq!(
            queue.begin_upload("sess_1", "notes.txt", "text/plain", Vec::new()),
            Err(AttachmentProblem::Empty)
        );
        assert_eq!(
            queue.begin_upload("sess_1", "../   ", "text/plain", b"hi".to_vec()),
            Err(AttachmentProblem::InvalidFilename)
        );
        assert_eq!(
            queue.begin_upload(
                "sess_1",
                "big.txt",
                "text/plain",
                vec![b'a'; ATTACHMENT_MAX_BYTES + 1]
            ),
            Err(AttachmentProblem::TooLarge)
        );
        assert_eq!(
            queue.begin_upload("sess_1", "fake.json", "application/json", b"{oops".to_vec()),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert!(queue.is_empty());
        assert_eq!(queue.notice(), Some(AttachmentProblem::UnsupportedType));

        let max = vec![b'a'; ATTACHMENT_MAX_BYTES];
        for index in 0..ATTACHMENTS_MAX_PER_MESSAGE {
            let bytes = if index == 0 {
                max.clone()
            } else {
                b"hi".to_vec()
            };
            assert!(
                queue
                    .begin_upload("sess_1", &format!("file{index}.txt"), "text/plain", bytes)
                    .is_ok()
            );
        }
        assert_eq!(
            queue.begin_upload("sess_1", "one-more.txt", "text/plain", b"hi".to_vec()),
            Err(AttachmentProblem::TooMany)
        );
        assert_eq!(queue.len(), ATTACHMENTS_MAX_PER_MESSAGE);
        assert!(queue.ready_attachment_ids().is_empty());
        assert!(queue.has_uploading());
    }

    #[test]
    fn total_size_limit_is_enforced_across_pending_files() {
        let mut queue = ChatAttachments::default();
        let first = vec![b'a'; ATTACHMENT_MAX_BYTES];
        let second = vec![b'b'; ATTACHMENT_MAX_BYTES];
        assert!(
            queue
                .begin_upload("sess_1", "first.txt", "text/plain", first)
                .is_ok()
        );
        assert!(
            queue
                .begin_upload("sess_1", "second.txt", "text/plain", second)
                .is_ok()
        );
        // 1 MiB is reached exactly; a third tiny file exceeds the total.
        assert_eq!(
            queue.begin_upload("sess_1", "third.txt", "text/plain", b"x".to_vec()),
            Err(AttachmentProblem::TotalTooLarge)
        );
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn upload_result_applies_and_late_results_are_dropped_or_orphaned() {
        let mut queue = ChatAttachments::default();
        let ticket = queue
            .begin_upload("sess_1", "notes.txt", "text/plain", b"hello".to_vec())
            .expect("valid upload");
        assert_eq!(ticket.session_id(), "sess_1");
        assert_eq!(ticket.request().data_base64, "aGVsbG8=");
        assert!(queue.has_uploading());

        let attachment = sample_attachment("att_1", "sess_1");
        assert_eq!(
            queue.apply_upload(&ticket, Ok(attachment.clone())),
            AttachmentUploadOutcome::Applied
        );
        assert!(!queue.has_uploading());
        assert_eq!(queue.ready_attachment_ids(), vec!["att_1".to_owned()]);
        // A duplicated late success for the same token is not applied again.
        assert_eq!(
            queue.apply_upload(&ticket, Ok(attachment.clone())),
            AttachmentUploadOutcome::Orphan(attachment.clone())
        );
        // A stale upload cannot resurrect a removed item; the server-side attachment is orphaned.
        assert!(queue.remove(ticket.key()));
        assert_eq!(
            queue.apply_upload(&ticket, Ok(attachment.clone())),
            AttachmentUploadOutcome::Orphan(attachment)
        );
        assert_eq!(
            queue.take_orphans(),
            vec![AttachmentOrphan {
                session_id: "sess_1".to_owned(),
                attachment_id: "att_1".to_owned(),
            }]
        );
        assert!(queue.is_empty());
    }

    #[test]
    fn failed_upload_can_be_retried_and_old_token_is_ignored() {
        let mut queue = ChatAttachments::default();
        let first = queue
            .begin_upload("sess_1", "notes.txt", "text/plain", b"hello".to_vec())
            .expect("valid upload");
        assert_eq!(
            queue.apply_upload(&first, Err(AttachmentFailure::Other)),
            AttachmentUploadOutcome::Applied
        );
        assert_eq!(queue.failed_count(), 1);
        let retry = queue
            .retry_upload("sess_1", first.key())
            .expect("failed upload can retry");
        assert_eq!(retry.key(), first.key());
        assert_ne!(retry.token(), first.token());
        assert!(queue.has_uploading());
        assert!(queue.retry_upload("sess_1", first.key()).is_none());
        assert!(queue.retry_upload("sess_2", first.key()).is_none());

        let late = sample_attachment("att_old", "sess_1");
        assert_eq!(
            queue.apply_upload(&first, Ok(late.clone())),
            AttachmentUploadOutcome::Orphan(late)
        );
        assert!(queue.has_uploading(), "the retry is still in flight");

        let ready = sample_attachment("att_new", "sess_1");
        assert_eq!(
            queue.apply_upload(&retry, Ok(ready)),
            AttachmentUploadOutcome::Applied
        );
        assert_eq!(queue.ready_attachment_ids(), vec!["att_new".to_owned()]);
        assert_eq!(queue.failed_count(), 0);
    }

    #[test]
    fn clearing_and_resetting_orphan_only_uploaded_attachments() {
        let mut queue = ChatAttachments::default();
        let first = queue
            .begin_upload("sess_1", "a.txt", "text/plain", b"aaa".to_vec())
            .unwrap();
        let second = queue
            .begin_upload("sess_1", "b.txt", "text/plain", b"bbb".to_vec())
            .unwrap();
        queue.apply_upload(&first, Ok(sample_attachment("att_a", "sess_1")));
        queue.reset();
        assert!(queue.is_empty());
        assert!(!queue.has_uploading());
        assert_eq!(
            queue.take_orphans(),
            vec![AttachmentOrphan {
                session_id: "sess_1".to_owned(),
                attachment_id: "att_a".to_owned(),
            }]
        );
        assert!(queue.take_orphans().is_empty());
        // The in-flight second upload finishes late: it is orphaned, not enqueued.
        let late = sample_attachment("att_b", "sess_1");
        assert_eq!(
            queue.apply_upload(&second, Ok(late.clone())),
            AttachmentUploadOutcome::Orphan(late)
        );

        let sent = queue
            .begin_upload("sess_1", "c.txt", "text/plain", b"ccc".to_vec())
            .unwrap();
        queue.apply_upload(&sent, Ok(sample_attachment("att_c", "sess_1")));
        queue.clear_after_send();
        assert!(queue.is_empty());
        assert!(
            queue.take_orphans().is_empty(),
            "sent attachments are bound and must not be deleted"
        );
    }

    #[test]
    fn picked_files_are_typed_from_real_content_or_extension() {
        let prepared = prepare_picked_attachment("notes.md", b"# Title".to_vec()).unwrap();
        assert_eq!(prepared.media_type, "text/markdown");
        assert_eq!(prepared.filename, "notes.md");

        let prepared =
            prepare_picked_attachment("C:\\tmp\\data.json", b"{\"a\":1}".to_vec()).unwrap();
        assert_eq!(prepared.media_type, "application/json");
        assert_eq!(prepared.filename, "data.json");

        let prepared = prepare_picked_attachment("readme.txt", b"hello".to_vec()).unwrap();
        assert_eq!(prepared.media_type, "text/plain");

        assert_eq!(
            prepare_picked_attachment("data.json", b"not json".to_vec()),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert_eq!(
            prepare_picked_attachment("page.txt", b"<html>hi</html>".to_vec()),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert_eq!(
            prepare_picked_attachment("page.txt", vec![0xff, 0xfe]),
            Err(AttachmentProblem::UnsupportedType)
        );
        assert_eq!(
            prepare_picked_attachment("empty.txt", Vec::new()),
            Err(AttachmentProblem::Empty)
        );
    }

    #[test]
    fn preview_cache_loads_real_content_and_drops_stale_results() {
        let text = message_attachment("att_text", "text/plain", 5);
        let image = message_attachment("att_image", "image/png", 4);
        let mut cache = AttachmentPreviewCache::default();
        cache.sync("sess_1", &[text.clone(), image.clone()]);
        assert_eq!(cache.session_id(), Some("sess_1"));
        assert_eq!(
            cache.entry("att_text").unwrap().phase,
            AttachmentContentPhase::Idle
        );

        // Only the image is auto-loaded; text/JSON wait for the user to expand them.
        let requests = cache.take_auto_requests("sess_1");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].attachment_id(), "att_image");
        let image_ticket = requests[0].clone();
        assert!(
            cache.begin_load("sess_1", "att_image").is_none(),
            "already loading"
        );

        // Expanding text starts a load; expanding again hides it without dropping the cache.
        assert!(cache.toggle_expanded("sess_1", "att_text"));
        let text_ticket = cache.begin_load("sess_1", "att_text").unwrap();
        assert_eq!(
            cache.apply_load(&text_ticket, Ok(b"hello".to_vec())),
            AttachmentContentOutcome::Applied
        );
        assert!(!cache.toggle_expanded("sess_1", "att_text"));
        assert!(!cache.toggle_expanded("sess_2", "att_text"));

        // PNG signature bytes without the full structure are rejected locally.
        assert_eq!(
            cache.apply_load(&image_ticket, Ok(vec![0x89, b'P', b'N', b'G'])),
            AttachmentContentOutcome::Applied
        );
        assert!(matches!(
            cache.entry("att_image").unwrap().phase,
            AttachmentContentPhase::Failed(AttachmentFailure::Invalid)
        ));

        // Switching the session drops late results and clears the old entries.
        cache.sync(
            "sess_2",
            &[message_attachment("att_other", "text/plain", 5)],
        );
        assert!(cache.entry("att_text").is_none());
        let late = cache.begin_load("sess_2", "att_other").unwrap();
        let old_ticket = AttachmentContentTicket {
            session_id: "sess_1".to_owned(),
            attachment_id: "att_text".to_owned(),
            token: 999,
            attachment: text,
        };
        assert_eq!(
            cache.apply_load(&old_ticket, Ok(b"hello".to_vec())),
            AttachmentContentOutcome::Stale
        );
        // A new token for a newer load makes an older response stale.
        let refreshed = cache.begin_load("sess_2", "att_other");
        assert!(refreshed.is_none(), "load is already in flight");
        cache.sync(
            "sess_2",
            &[message_attachment("att_other", "text/plain", 5)],
        );
        assert_eq!(
            cache.apply_load(&late, Ok(b"hello".to_vec())),
            AttachmentContentOutcome::Applied
        );
        assert_eq!(
            cache.entry("att_other").unwrap().phase,
            AttachmentContentPhase::Ready {
                data: b"hello".to_vec()
            }
        );

        cache.clear();
        assert!(cache.entry("att_other").is_none());
        assert_eq!(cache.session_id(), None);
    }

    #[test]
    fn failures_reduce_client_errors_to_stable_categories() {
        let status = |status: u16| ClientError::HttpStatus {
            status,
            code: Some("server_code".to_owned()),
            message: Some("server message must never be displayed verbatim".to_owned()),
        };
        assert_eq!(
            AttachmentFailure::from_client_error(&status(400)),
            AttachmentFailure::Invalid
        );
        assert_eq!(
            AttachmentFailure::from_client_error(&status(409)),
            AttachmentFailure::Conflict
        );
        assert_eq!(
            AttachmentFailure::from_client_error(&status(413)),
            AttachmentFailure::TooLarge
        );
        assert_eq!(
            AttachmentFailure::from_client_error(&status(500)),
            AttachmentFailure::Other
        );
        assert_eq!(
            AttachmentFailure::from_client_error(&ClientError::Unauthenticated(
                "token value must not be displayed".to_owned()
            )),
            AttachmentFailure::Unauthenticated
        );
        assert_eq!(
            AttachmentFailure::from_client_error(&ClientError::Unsupported(
                "unsupported".to_owned()
            )),
            AttachmentFailure::Unsupported
        );
        assert_eq!(
            AttachmentFailure::from_client_error(&ClientError::Config("bad input".to_owned())),
            AttachmentFailure::Invalid
        );
        for failure in [
            AttachmentFailure::Unauthenticated,
            AttachmentFailure::Unsupported,
            AttachmentFailure::Invalid,
            AttachmentFailure::TooLarge,
            AttachmentFailure::Conflict,
            AttachmentFailure::NotFound,
            AttachmentFailure::Other,
        ] {
            for lang in Lang::ALL {
                assert!(!failure.label(*lang).contains("server message"));
                assert!(!failure.label(*lang).contains("token value"));
            }
        }
    }

    #[test]
    fn user_message_text_strips_only_the_rendered_attachment_context() {
        let attachment = message_attachment("att_1", "text/plain", 5);
        let rendered = "hello\n\n[chiron:attachment-context begin]\n<<<CHIRON_ATTACHMENT_BEGIN id=att_1>>>\nsecret\n<<<CHIRON_ATTACHMENT_END id=att_1>>>\n[chiron:attachment-context end]";
        assert_eq!(
            user_message_text(rendered, std::slice::from_ref(&attachment)),
            "hello"
        );
        assert_eq!(
            user_message_text(rendered, &[]),
            rendered,
            "messages without attachments keep their content verbatim"
        );
        assert_eq!(
            user_message_text("plain text", std::slice::from_ref(&attachment)),
            "plain text"
        );
        assert_eq!(
            user_message_text(
                "\n\n[chiron:attachment-context begin]\nonly attachment\n[chiron:attachment-context end]",
                &[attachment]
            ),
            "",
            "attachment-only messages have no visible user text"
        );
    }

    #[test]
    fn labels_are_non_empty_in_every_language() {
        for lang in Lang::ALL {
            for label in [
                AttachmentLabel::AttachFiles,
                AttachmentLabel::AttachHint,
                AttachmentLabel::Uploading,
                AttachmentLabel::UploadFailed,
                AttachmentLabel::Uploaded,
                AttachmentLabel::Retry,
                AttachmentLabel::Remove,
                AttachmentLabel::ShowContent,
                AttachmentLabel::HideContent,
                AttachmentLabel::LoadingContent,
                AttachmentLabel::ContentFailed,
                AttachmentLabel::ImageLabel,
                AttachmentLabel::TextLabel,
                AttachmentLabel::JsonLabel,
            ] {
                assert!(!attachment_label(*lang, label).is_empty());
            }
            for problem in [
                AttachmentProblem::PickerFailed,
                AttachmentProblem::ReadFailed,
                AttachmentProblem::Empty,
                AttachmentProblem::TooLarge,
                AttachmentProblem::UnsupportedType,
                AttachmentProblem::InvalidFilename,
                AttachmentProblem::TooMany,
                AttachmentProblem::TotalTooLarge,
                AttachmentProblem::Unavailable,
            ] {
                assert!(!problem.label(*lang).is_empty());
            }
            for failure in [
                AttachmentFailure::Unauthenticated,
                AttachmentFailure::Unsupported,
                AttachmentFailure::Invalid,
                AttachmentFailure::TooLarge,
                AttachmentFailure::Conflict,
                AttachmentFailure::NotFound,
                AttachmentFailure::Other,
            ] {
                assert!(!failure.label(*lang).is_empty());
            }
            assert!(!failed_attachments_notice(*lang, 2).is_empty());
        }
        assert_eq!(attachment_size_label(5), "5 B");
        assert_eq!(attachment_size_label(1024), "1.0 KiB");
        assert_eq!(attachment_size_label(1024 * 1024), "1.0 MiB");
    }
}
