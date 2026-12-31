//! Real local CUA consent prompt for the desktop device bridge.
//!
//! The production prompt is a native Windows foreground confirmation (`MessageBoxTimeoutW` or
//! `MessageBoxW` fallback) with exactly two outcomes:
//!
//! - **Yes** → `Allow(Once)`: this one call with this one arguments hash, consumed immediately.
//! - **No / close / timeout / any other result** → `Deny`.
//!
//! `session` and `permanent` are never offered or created here, even when the engine policy
//! allows them: this UI has no way to choose them explicitly, so "not chosen" must not become a
//! broader grant. The dialog runs on a Tokio blocking thread (the device bridge's background
//! runtime), never on the GPUI/UI thread, and only when the call already needs consent. When the
//! process has no interactive window station (headless/service/session 0) the prompt denies
//! without showing anything; the same is true on non-Windows builds, where the win32-x64 driver
//! cannot run anyway.
//!
//! The dialog text shows the tool, server, device, session, project, argument key names, the
//! argument hash prefix, and the approval deadline, plus the engine's **redacted action preview**
//! (tool, safe key-parameter summary, target). The preview is local dialog content only: it is
//! never logged, persisted, sent to the server, or included in consent/audit records. Password /
//! secret / token / key-like fields and credential-like text are already hidden by the engine;
//! high-risk tools additionally get a prominent warning and title, and the dialog always states
//! that the action runs with the current user's privileges, can read the screen, and has no
//! credential or network isolation. The preview is length-limited and stripped of control
//! characters. The timeout passed to the dialog is the engine policy's `approval_timeout`, so a
//! dialog left open by a caller-side timeout/cancellation closes itself instead of lingering
//! forever. Without the optional `MessageBoxTimeoutW` export the code falls back to
//! `MessageBoxW` (no auto-close; the caller still treats the call as denied when its own timeout
//! fires).
//!
//! This module is declared from `device/mod.rs` via `#[path = "../cua_consent.rs"]`, so the
//! path is `crate::device::cua_consent`; main.rs does not need (and should not add) a second
//! `mod cua_consent;` declaration.

use std::time::Duration;

use chiron_engine::cua::{
    ConsentDecision, ConsentFuture, ConsentPrompt, ConsentPromptRequest, ConsentScope,
    HIGH_RISK_WARNING, SENSITIVE_INPUT_WARNING,
};

/// Maximum characters of the (already redacted) action preview shown in the native dialog.
const DIALOG_PREVIEW_MAX_CHARS: usize = 420;

/// Whether this process can show a native foreground confirmation.
pub(crate) fn interactive_ui_available() -> bool {
    platform::interactive()
}

/// The production prompt: native, foreground, one-call-only.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct NativeConsentPrompt;

impl NativeConsentPrompt {
    pub(crate) fn new() -> Self {
        Self
    }

    /// True when the current process has a visible interactive window station. Used by
    /// `RealCuaExecutor` as part of its "real host available" decision so a headless process
    /// never advertises `cua.*`.
    pub(crate) fn available() -> bool {
        interactive_ui_available()
    }
}

impl ConsentPrompt for NativeConsentPrompt {
    fn request_consent(&self, request: ConsentPromptRequest) -> ConsentFuture<'_> {
        Box::pin(async move {
            // This UI only knows "allow once" and "deny". If the policy does not even allow
            // `once`, there is nothing this prompt could truthfully grant.
            if !request.allowed_scopes.contains(&ConsentScope::Once) {
                return ConsentDecision::Deny;
            }
            if !platform::interactive() {
                return ConsentDecision::Deny;
            }
            let timeout = request.approval_timeout;
            match tokio::task::spawn_blocking(move || platform::confirm_once(&request, timeout))
                .await
            {
                Ok(true) => ConsentDecision::Allow(ConsentScope::Once),
                // Join error, panic, explicit No, timeout, close, or MessageBox failure: deny.
                _ => ConsentDecision::Deny,
            }
        })
    }
}

/// Prompt body and caption shown by the native dialog. Kept separate from the Win32 call so it
/// can be unit-tested without opening a window.
fn prompt_text(request: &ConsentPromptRequest, timeout: Duration) -> (String, String) {
    let subject = &request.subject;
    let keys = if request.argument_keys.is_empty() {
        "(none)".to_owned()
    } else {
        let joined = request
            .argument_keys
            .iter()
            .map(|key| clamp(key, 48))
            .collect::<Vec<_>>()
            .join(", ");
        clamp(&joined, 300)
    };
    let hash: String = request.arguments_hash.chars().take(12).collect();
    let seconds = timeout.as_secs().max(1);
    let preview = &request.action_preview;

    let mut text = String::new();
    if request.high_risk {
        text.push_str("!!! HIGH RISK ACTION !!!\n\n");
    }
    text.push_str("Chiron wants to perform ONE local desktop action on this computer.\n\n");
    text.push_str(&format!("Tool: {}\n", clamp(&subject.capability, 160)));
    text.push_str(&format!("Server: {}\n", clamp(&subject.server, 160)));
    text.push_str(&format!("Device: {}\n", clamp(&subject.device_id, 120)));
    text.push_str(&format!(
        "Session: {} / Project: {}\n",
        clamp(&subject.session_id, 96),
        clamp(&subject.project_id, 96)
    ));
    text.push_str(&format!(
        "Arguments: {} field(s) [{}]; sha256 {}\n",
        request.argument_keys.len(),
        keys,
        hash
    ));
    text.push_str("\nAction preview (local only, redacted, never logged):\n");
    text.push_str(&clamp(&preview.summary, DIALOG_PREVIEW_MAX_CHARS));
    text.push_str("\n\n");
    if request.high_risk {
        text.push_str(HIGH_RISK_WARNING);
        text.push_str("\n\n");
    }
    if preview.sensitive_input {
        text.push_str(SENSITIVE_INPUT_WARNING);
        text.push_str("\n\n");
    }
    text.push_str(&format!(
        "\nOnly clicking Yes authorizes this single call. No, closing this window, or waiting\nabout {seconds} seconds denies it. The grant is not remembered and is never\nsession-long or permanent.\n\n"
    ));
    text.push_str(
        "The driver runs with your user privileges: it can see the screen, operate any app,\nand is NOT isolated from your credentials or the network. If you do not trust the\nsession or the desktop you are looking at, click No.",
    );
    let caption = if request.high_risk {
        "Chiron - HIGH RISK: allow one desktop action?"
    } else {
        "Chiron - allow one desktop action?"
    };
    (text, caption.to_owned())
}

fn clamp(input: &str, max_chars: usize) -> String {
    let cleaned: String = input
        .chars()
        .filter(|character| !character.is_control())
        .take(max_chars)
        .collect();
    if input.chars().count() > max_chars {
        format!("{cleaned}…")
    } else {
        cleaned
    }
}

#[cfg(windows)]
mod platform {
    use std::time::Duration;

    use chiron_engine::cua::ConsentPromptRequest;
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_SETFOREGROUND, MB_SYSTEMMODAL, MB_TOPMOST,
        MB_YESNO, MESSAGEBOX_STYLE, MessageBoxW, WSF_VISIBLE,
    };

    pub(super) fn interactive() -> bool {
        // SAFETY: both calls only read the current process's window station flags.
        unsafe {
            let station = GetProcessWindowStation();
            if station.is_null() {
                return false;
            }
            let mut flags = USEROBJECTFLAGS {
                fInherit: 0,
                fReserved: 0,
                dwFlags: 0,
            };
            let mut needed = 0u32;
            let ok = GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                (&mut flags as *mut USEROBJECTFLAGS).cast(),
                u32::try_from(std::mem::size_of::<USEROBJECTFLAGS>()).unwrap_or(u32::MAX),
                &mut needed,
            );
            ok != 0 && (flags.dwFlags & (WSF_VISIBLE as u32)) != 0
        }
    }

    pub(super) fn confirm_once(request: &ConsentPromptRequest, timeout: Duration) -> bool {
        let (text, caption) = super::prompt_text(request, timeout);
        let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let caption: Vec<u16> = caption.encode_utf16().chain(std::iter::once(0)).collect();
        let flags: MESSAGEBOX_STYLE = MB_YESNO
            | MB_ICONWARNING
            | MB_DEFBUTTON2
            | MB_SETFOREGROUND
            | MB_TOPMOST
            | MB_SYSTEMMODAL;
        let millis = u32::try_from(timeout.as_millis().max(1)).unwrap_or(u32::MAX);
        // SAFETY: both pointers are NUL-terminated UTF-16 owned by this stack frame; the
        // resolved export has exactly the documented MessageBoxTimeoutW signature.
        let result = unsafe {
            match message_box_timeout() {
                Some(dialog) => dialog(
                    std::ptr::null_mut::<std::ffi::c_void>(),
                    text.as_ptr(),
                    caption.as_ptr(),
                    flags,
                    0,
                    millis,
                ),
                None => MessageBoxW(
                    std::ptr::null_mut::<std::ffi::c_void>(),
                    text.as_ptr(),
                    caption.as_ptr(),
                    flags,
                ),
            }
        };
        // IDYES is the only value that means "the user explicitly clicked Yes". IDNO, IDCANCEL,
        // IDOK, 32000 (MessageBoxTimeoutW timeout), 0 (failure) and anything else all deny.
        result == IDYES
    }

    type MessageBoxTimeoutW =
        unsafe extern "system" fn(HWND, *const u16, *const u16, MESSAGEBOX_STYLE, u16, u32) -> i32;

    /// `MessageBoxTimeoutW` is exported by user32.dll but not in the win32 metadata; resolve it
    /// dynamically. Returns `None` (→ plain `MessageBoxW`) when the export is absent.
    fn message_box_timeout() -> Option<MessageBoxTimeoutW> {
        // SAFETY: the module name and export name are NUL-terminated; the resolved function is
        // only called with the signature above.
        unsafe {
            let user32_name: Vec<u16> = "user32.dll"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let user32 = GetModuleHandleW(user32_name.as_ptr());
            if user32.is_null() {
                return None;
            }
            let export: Vec<u16> = "MessageBoxTimeoutW"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let procedure = GetProcAddress(user32, export.as_ptr().cast())?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                MessageBoxTimeoutW,
            >(procedure))
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use std::time::Duration;

    use chiron_engine::cua::ConsentPromptRequest;

    pub(super) fn interactive() -> bool {
        false
    }

    pub(super) fn confirm_once(_request: &ConsentPromptRequest, _timeout: Duration) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use chiron_engine::cua::{
        ConsentDecision, ConsentPrompt, ConsentPromptRequest, ConsentScope, ConsentSubject,
        build_consent_preview,
    };

    use super::*;

    fn request(allowed_scopes: Vec<ConsentScope>) -> (ConsentPromptRequest, Mutex<()>) {
        let request = ConsentPromptRequest {
            subject: ConsentSubject {
                server: "https://team.example.test".to_owned(),
                tenant: "t-1".to_owned(),
                user: "u-1".to_owned(),
                device_id: "device-1".to_owned(),
                session_id: "session-1".to_owned(),
                project_id: "project-1".to_owned(),
                capability: "cua-driver_click".to_owned(),
            },
            call_id: "cua-call-1".to_owned(),
            arguments_hash: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_owned(),
            arguments_bytes: 42,
            argument_keys: vec!["x".to_owned(), "y".to_owned()],
            action_preview: build_consent_preview(
                "cua-driver_click",
                &serde_json::Map::new(),
                false,
            ),
            allowed_scopes,
            default_scope: ConsentScope::Once,
            high_risk: false,
            approval_timeout: Duration::from_secs(60),
        };
        (request, Mutex::new(()))
    }

    #[test]
    fn prompt_text_names_the_tool_scope_and_keys_but_never_argument_values() {
        let (request, _guard) = request(vec![ConsentScope::Once]);
        let (text, caption) = prompt_text(&request, request.approval_timeout);
        assert!(caption.contains("allow one desktop action"));
        assert!(text.contains("cua-driver_click"));
        assert!(text.contains("https://team.example.test"));
        assert!(text.contains("device-1"));
        assert!(text.contains("session-1"));
        assert!(text.contains("project-1"));
        assert!(text.contains("x, y"));
        assert!(text.contains("Action preview"));
        assert!(text.contains("Action: click"));
        assert!(text.contains("0123456789ab"));
        assert!(text.contains("one") || text.contains("ONE"));
        assert!(text.contains("not remembered") || text.contains("never"));
        assert!(text.contains("NOT isolated"));
        // The request carries no argument values, and the text must not invent any.
        assert!(!text.contains("password"));
        assert!(!text.contains("{\""));
    }

    #[test]
    fn prompt_text_shows_a_redacted_high_risk_preview_with_prominent_warnings() {
        let (mut request, _guard) = request(vec![ConsentScope::Once]);
        let arguments = match serde_json::json!({
            "text": format!("hello {}", "x".repeat(400)),
            "password": "hunter2-TOPSECRET"
        }) {
            serde_json::Value::Object(map) => map,
            _ => unreachable!("json object"),
        };
        request.subject.capability = "cua-driver_type_text".to_owned();
        request.argument_keys = arguments.keys().cloned().collect();
        request.high_risk = true;
        request.action_preview = build_consent_preview("cua-driver_type_text", &arguments, true);

        let (text, caption) = prompt_text(&request, request.approval_timeout);
        assert!(caption.contains("HIGH RISK"));
        assert!(caption.contains("allow one desktop action"));
        assert!(text.contains("!!! HIGH RISK ACTION !!!"));
        assert!(text.contains("Action: type_text"));
        assert!(text.contains("password: <redacted>"));
        assert!(text.contains("HIGH RISK:"));
        assert!(text.contains("password/secret/token/key"));
        assert!(text.contains("your user privileges"));
        assert!(text.contains("see the screen"));
        assert!(text.contains("NOT isolated"));
        assert!(text.contains("network"));
        assert!(
            !text.contains("hunter2-TOPSECRET"),
            "sensitive argument values must never be shown"
        );
        assert!(
            !text.contains(&"x".repeat(200)),
            "long text must be truncated"
        );
        assert!(
            !text
                .chars()
                .any(|character| character.is_control() && character != '\n'),
            "dialog text must not contain control characters"
        );
        assert!(text.chars().count() < 2500, "dialog text must stay bounded");
    }

    #[test]
    fn prompt_text_shows_read_only_target_without_high_risk_banner() {
        let (mut request, _guard) = request(vec![ConsentScope::Once]);
        request.subject.capability = "cua-driver_get_screen_size".to_owned();
        request.argument_keys = Vec::new();
        request.high_risk = false;
        request.action_preview =
            build_consent_preview("cua-driver_get_screen_size", &serde_json::Map::new(), false);
        let (text, caption) = prompt_text(&request, request.approval_timeout);
        assert!(!caption.contains("HIGH RISK"));
        assert!(text.contains("Read-only: get_screen_size"));
        assert!(text.contains("current desktop / focused window"));
        assert!(!text.contains("!!! HIGH RISK"));
        // 即使没有高风险横幅，也必须始终说明以当前用户权限运行、可读屏、无隔离。
        assert!(text.contains("your user privileges"));
        assert!(text.contains("see the screen"));
        assert!(text.contains("NOT isolated"));
    }

    #[test]
    fn missing_once_scope_is_denied_without_a_dialog() {
        let (request, _guard) = request(vec![ConsentScope::Session, ConsentScope::Permanent]);
        let prompt = NativeConsentPrompt::new();
        let decision = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(prompt.request_consent(request));
        assert_eq!(decision, ConsentDecision::Deny);
    }

    #[test]
    fn headless_environment_never_claims_interactive_ui() {
        // On non-Windows this is always false; on Windows a service/session-0 window station
        // must not report a visible interactive station. A normal desktop session may be true.
        #[cfg(not(windows))]
        assert!(!NativeConsentPrompt::available());
        #[cfg(windows)]
        let _ = NativeConsentPrompt::available();
    }
}
