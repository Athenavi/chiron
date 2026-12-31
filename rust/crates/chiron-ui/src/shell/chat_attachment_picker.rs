//! Chat Composer 的本地文件选择：桌面用 gpui 原生文件对话框，Web 用浏览器
//! `<input type="file" multiple>`；只读取用户明确选择的文件字节，不把本机路径交给网络层。
//!
//! 选择结果逐项返回：[`PickedOutcome::File`] 携带展示文件名与真实字节，
//! [`PickedOutcome::Problem`] 携带可本地化的平台 / 读取问题（过大、为空、读取失败）。
//! 用户取消（或平台没有返回文件）等价于空列表，不产生提示。

use std::future::Future;
use std::pin::Pin;

use gpui_kit::*;

use crate::chat::chat_attachments::AttachmentProblem;

/// 浏览器文件选择器的 `accept` 提示；最终类型仍由真实内容判定。
pub(super) const ATTACHMENT_PICKER_ACCEPT: &str = "image/png,image/jpeg,image/webp,image/gif,text/plain,text/markdown,application/json,.md,.markdown,.json,.txt";

/// 平台文件选择的结果 future（native 需要 `Send`，wasm 不需要）。
#[cfg(not(target_arch = "wasm32"))]
pub(super) type PickFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;
/// 平台文件选择的结果 future（wasm）。
#[cfg(target_arch = "wasm32")]
pub(super) type PickFuture<T> = Pin<Box<dyn Future<Output = T> + 'static>>;

/// 一次文件选择的结果：逐项成功 / 问题，或选择器本身失败。
pub(super) type PickResult = Result<Vec<PickedOutcome>, AttachmentProblem>;

/// 一个被用户选中的本地文件（展示文件名 + 真实字节；不携带路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PickedFile {
    /// 展示文件名（之后会被规范化 / 校验）。
    pub(super) filename: String,
    /// 真实文件字节。
    pub(super) bytes: Vec<u8>,
}

/// 一个文件的选择结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PickedOutcome {
    /// 读取成功的真实文件。
    File(PickedFile),
    /// 该文件的选择 / 读取问题（不影响同批其它文件）。
    Problem(AttachmentProblem),
}

/// 打开本地文件选择器并读取所选文件。
///
/// 必须在用户点击处理函数中同步调用：Web 实现会在本函数内同步触发 `input.click()`，
/// 以保留浏览器要求的手势授权；异步等待发生在返回的 future 中。桌面实现把
/// `cx.prompt_for_paths` 返回的 receiver 包进 future。`multiple = true` 允许一次选择多个
/// 文件（数量 / 总大小由 Chat 附件队列再次校验）。
pub(super) fn pick_attachment_files(cx: &mut App, prompt: SharedString) -> PickFuture<PickResult> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = ATTACHMENT_PICKER_ACCEPT;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(prompt),
        });
        Box::pin(async move {
            match receiver.await {
                Ok(Ok(Some(paths))) => Ok(paths
                    .iter()
                    .map(|path| read_local_file(path.as_path()))
                    .collect()),
                Ok(Ok(None)) => Ok(Vec::new()),
                Ok(Err(_)) | Err(_) => Err(AttachmentProblem::PickerFailed),
            }
        })
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = cx;
        pick_in_browser(prompt)
    }
}

/// 读取桌面文件对话框选中的本机文件。
#[cfg(not(target_arch = "wasm32"))]
fn read_local_file(path: &std::path::Path) -> PickedOutcome {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => metadata,
        _ => return PickedOutcome::Problem(AttachmentProblem::ReadFailed),
    };
    if metadata.len() > chiron_client::ATTACHMENT_MAX_BYTES as u64 {
        return PickedOutcome::Problem(AttachmentProblem::TooLarge);
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return PickedOutcome::Problem(AttachmentProblem::ReadFailed),
    };
    if bytes.is_empty() {
        return PickedOutcome::Problem(AttachmentProblem::Empty);
    }
    if bytes.len() > chiron_client::ATTACHMENT_MAX_BYTES {
        return PickedOutcome::Problem(AttachmentProblem::TooLarge);
    }
    let Some(filename) = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
    else {
        return PickedOutcome::Problem(AttachmentProblem::ReadFailed);
    };
    PickedOutcome::File(PickedFile { filename, bytes })
}

/// Web 端真实 `<input type="file" multiple>`。gpui 的 `prompt_for_paths` 在 Web 返回不支持。
#[cfg(target_arch = "wasm32")]
fn pick_in_browser(_prompt: SharedString) -> PickFuture<PickResult> {
    use std::cell::RefCell;
    use std::rc::Rc;

    use wasm_bindgen::JsCast as _;
    use wasm_bindgen::JsValue;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen_futures::JsFuture;
    use web_sys::{Event, File, HtmlInputElement};

    let immediate =
        |value: PickResult| -> PickFuture<PickResult> { Box::pin(async move { value }) };
    let Some(window) = web_sys::window() else {
        return immediate(Err(AttachmentProblem::PickerFailed));
    };
    let Some(document) = window.document() else {
        return immediate(Err(AttachmentProblem::PickerFailed));
    };
    let Some(parent) = document.document_element() else {
        return immediate(Err(AttachmentProblem::PickerFailed));
    };
    let Ok(element) = document.create_element("input") else {
        return immediate(Err(AttachmentProblem::PickerFailed));
    };
    let Ok(input) = element.dyn_into::<HtmlInputElement>() else {
        return immediate(Err(AttachmentProblem::PickerFailed));
    };
    input.set_type("file");
    input.set_accept(ATTACHMENT_PICKER_ACCEPT);
    input.set_multiple(true);
    let _ = input.set_attribute("style", "display:none");
    let _ = input.set_attribute("data-chiron-chat-attachment-picker", "1");
    if parent.append_child(&input).is_err() {
        return immediate(Err(AttachmentProblem::PickerFailed));
    }

    let resolve_slot: Rc<RefCell<Option<js_sys::Function>>> = Rc::new(RefCell::new(None));
    let executor_slot = Rc::clone(&resolve_slot);
    let promise = js_sys::Promise::new(&mut move |resolve, _reject| {
        *executor_slot.borrow_mut() = Some(resolve);
    });
    let Some(resolve) = resolve_slot.borrow_mut().take() else {
        let _ = parent.remove_child(&input);
        return immediate(Err(AttachmentProblem::PickerFailed));
    };

    let input_for_change = input.clone();
    let parent_for_change = parent.clone();
    let resolve_for_change = resolve.clone();
    let on_change: JsValue = Closure::once_into_js(move |_: Event| {
        let selected = js_sys::Array::new();
        if let Some(files) = input_for_change.files() {
            for index in 0..files.length() {
                if let Some(file) = files.get(index) {
                    selected.push(&JsValue::from(file));
                }
            }
        }
        let _ = parent_for_change.remove_child(&input_for_change);
        let _ = resolve_for_change.call1(&JsValue::UNDEFINED, &selected.into());
    });
    if input
        .add_event_listener_with_callback("change", on_change.unchecked_ref())
        .is_err()
    {
        let _ = parent.remove_child(&input);
        return immediate(Err(AttachmentProblem::PickerFailed));
    }

    // 浏览器取消文件选择会触发 `cancel`；没有该事件的旧浏览器保持等待，不伪造取消。
    let input_for_cancel = input.clone();
    let parent_for_cancel = parent.clone();
    let resolve_for_cancel = resolve;
    let on_cancel: JsValue = Closure::once_into_js(move |_: Event| {
        let _ = parent_for_cancel.remove_child(&input_for_cancel);
        let _ = resolve_for_cancel.call1(&JsValue::UNDEFINED, &JsValue::NULL);
    });
    let _ = input.add_event_listener_with_callback("cancel", on_cancel.unchecked_ref());

    // 同步点击，保留用户手势授权。
    input.click();

    Box::pin(async move {
        let Ok(value) = JsFuture::from(promise).await else {
            return Err(AttachmentProblem::PickerFailed);
        };
        if value.is_null() || value.is_undefined() {
            return Ok(Vec::new());
        }
        let Ok(selected) = value.dyn_into::<js_sys::Array>() else {
            return Err(AttachmentProblem::PickerFailed);
        };
        let mut outcomes = Vec::new();
        let total = selected.length();
        for index in 0..total {
            if outcomes
                .iter()
                .filter(|outcome| matches!(outcome, PickedOutcome::File(_)))
                .count()
                >= chiron_client::ATTACHMENTS_MAX_PER_MESSAGE
            {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::TooMany));
                break;
            }
            let Ok(file) = selected.get(index).dyn_into::<File>() else {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::ReadFailed));
                continue;
            };
            let size = file.size();
            if size > chiron_client::ATTACHMENT_MAX_BYTES as f64 {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::TooLarge));
                continue;
            }
            if size <= 0.0 {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::Empty));
                continue;
            }
            let filename = file.name();
            let Ok(buffer) = JsFuture::from(file.array_buffer()).await else {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::ReadFailed));
                continue;
            };
            let bytes = js_sys::Uint8Array::new(&buffer).to_vec();
            if bytes.is_empty() {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::Empty));
            } else if bytes.len() > chiron_client::ATTACHMENT_MAX_BYTES {
                outcomes.push(PickedOutcome::Problem(AttachmentProblem::TooLarge));
            } else {
                outcomes.push(PickedOutcome::File(PickedFile { filename, bytes }));
            }
        }
        Ok(outcomes)
    })
}
