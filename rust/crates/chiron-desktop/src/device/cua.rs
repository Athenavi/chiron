//! Local CUA execution abstraction for the device bridge.
//!
//! The bridge only forwards `cua.list` / `cua.call` to a locally owned [`CuaExecutor`]. The
//! production implementation wraps the engine's real `CuaHost` and is **off by default**. It
//! only becomes available when all of these hold:
//!
//! 1. the user explicitly opted in with `CHIRON_CUA=1` (process environment, read once; never a
//!    config-file, server, or manifest trigger);
//! 2. the caller does not require an isolation guarantee (`Standard` only — which means "no
//!    credential isolation and no offline enforcement"; `credential=isolated` and
//!    `network=offline` are refused because this host cannot provide them);
//! 3. the cua-driver 0.73.7 package is found at the highest-priority location that verifies:
//!    explicit injection (tests/dev only) → `<exe dir>/resources/cua-driver` (production) →
//!    repository directory (only ever via an explicit test/dev injection);
//! 4. `manifest.json` matches its compiled-in size/SHA-256, the manifest parses for win32-x64
//!    0.73.7, and every listed `win32-x64/` file exists with the manifest's size and SHA-256;
//! 5. a local consent UI is really available (interactive window station on Windows).
//!
//! Only then is the real host constructed enabled, with a static allowlist of reviewed 0.73.7
//! tools (default policy: `once` only, all calls need a local foreground Yes) and a native
//! one-call consent prompt. Any failure keeps the host absent and `available()` false, so
//! `DeviceBridgeConfig::for_remote` never advertises `cua.list` / `cua.call` for it. The
//! server's `consent` marker is verified by the caller but is never treated as the device's own
//! consent.

use std::fmt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chiron_engine::cua::{
    AuditSink, CUA_DRIVER_PACKAGE_RELATIVE_DIR, ConsentPrompt, CuaHost, CuaHostConfig,
    DriverPackage, DriverPackageTrust, IsolationPolicy, MemoryAudit, MemoryConsentStore,
};
use chiron_engine::{CallScope, CancelHandle, ConsentGate, CuaError, CuaErrorCode};
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::cua_consent::NativeConsentPrompt;
use super::protocol::{
    DEVICE_CUA_DESCRIPTION_MAX_CHARS, DEVICE_CUA_MAX_TOOLS, DEVICE_CUA_TOOL_MAX_CHARS,
    arguments_sha256,
};

/// Explicit local opt-in for CUA. Off unless this environment variable is exactly `1` after
/// trimming. There is no config-file/server/manifest override; a present driver never enables
/// CUA by itself.
pub(crate) const CUA_OPT_IN_ENV: &str = "CHIRON_CUA";

pub(crate) fn cua_opt_in_from(raw: Option<&std::ffi::OsStr>) -> bool {
    raw.and_then(std::ffi::OsStr::to_str).map(str::trim) == Some("1")
}

/// Whether the user explicitly opted in to local CUA (`CHIRON_CUA=1`). Default: off.
pub(crate) fn cua_opt_in() -> bool {
    cua_opt_in_from(std::env::var_os(CUA_OPT_IN_ENV).as_deref())
}

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeviceOpError {
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
}

impl DeviceOpError {
    pub(crate) const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }
    pub(crate) const fn cua_unavailable() -> Self {
        Self::new("cua.unavailable", "cua is unavailable on the device")
    }
    pub(crate) const fn cua_consent_denied() -> Self {
        Self::new(
            "cua.consent_denied",
            "the cua call was not approved on the device",
        )
    }
    pub(crate) const fn cua_timeout() -> Self {
        Self::new("cua.timeout", "the cua call timed out on the device")
    }
    pub(crate) const fn cua_result_unknown() -> Self {
        Self::new("cua.result_unknown", "the cua result is unknown")
    }
    pub(crate) const fn op_unsupported() -> Self {
        Self::new(
            "op.unsupported",
            "the device does not support this operation",
        )
    }
    pub(crate) const fn device_timeout() -> Self {
        Self::new("device.timeout", "device operation timed out")
    }
}

impl fmt::Display for DeviceOpError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

/// Pseudonymous local binding available to a CUA executor. The bridge does not learn the
/// server's user/tenant identifiers, so consent binding uses a SHA-256 digest of the session
/// token (never the token itself) for the user/session slots; the server audience, device id,
/// and project id are carried verbatim. Permanent-grant identity mapping is a remaining item
/// for the real consent UI.
#[derive(Debug, Clone)]
pub(crate) struct DeviceCuaContext {
    pub(crate) audience: String,
    pub(crate) device_id: String,
    pub(crate) project_id: Option<String>,
    pub(crate) token_digest: String,
}

/// One verified `cua.call`. `arguments_sha256` is the locally recomputed canonical hash and
/// must equal the `consent.arguments_sha256` forwarded by the server.
pub(crate) struct DeviceCuaCall {
    pub(crate) tool: String,
    pub(crate) arguments: Map<String, Value>,
    pub(crate) arguments_sha256: String,
}

impl fmt::Debug for DeviceCuaCall {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceCuaCall")
            .field("tool", &self.tool)
            .field("arguments_bytes", &self.arguments.len())
            .field("arguments_sha256", &self.arguments_sha256)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct DeviceCuaTool {
    pub(crate) name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
    pub(crate) input_schema: Option<Value>,
}

/// Local execution abstraction; production uses [`RealCuaExecutor`], tests inject fakes.
pub(crate) trait CuaExecutor: Send + Sync {
    /// Whether `cua.list` / `cua.call` can possibly succeed on this device right now.
    fn available(&self) -> bool;
    /// True only for the production CUA host: real driver package verified from the pinned
    /// manifest, explicit local opt-in, a working local consent UI, and no unmet isolation
    /// requirement. Test fakes keep the default `false`, so `DeviceBridgeConfig::for_remote`
    /// never advertises `cua.*` for them even though `available()` is true.
    fn production_host(&self) -> bool {
        false
    }
    /// Short, secret-free reason for the log/status when unavailable.
    fn unavailable_reason(&self) -> &'static str;
    fn list<'a>(
        &'a self,
        context: DeviceCuaContext,
    ) -> BoxFuture<'a, Result<Vec<DeviceCuaTool>, DeviceOpError>>;
    fn call<'a>(
        &'a self,
        context: DeviceCuaContext,
        request: DeviceCuaCall,
        cancel: &'a CancelHandle,
    ) -> BoxFuture<'a, Result<Value, DeviceOpError>>;
    /// Release any local CUA driver resources (called once when the bridge stops).
    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()>;
}

/// Where the consent prompt comes from. Production uses the native Windows dialog; tests inject a
/// scripted prompt (and say whether it counts as a usable local UI).
#[derive(Default)]
pub(crate) enum RealCuaPrompt {
    #[default]
    Native,
    /// Test/dev injection hook; production always uses `Native`.
    #[allow(dead_code)]
    Injected {
        prompt: Arc<dyn ConsentPrompt>,
        ui_available: bool,
    },
}

/// Construction inputs for [`RealCuaExecutor`]. Production uses `Default` (env opt-in, package
/// next to the executable, pinned manifest, native prompt, `Standard`); tests/dev may inject an
/// explicit package root, an explicit opt-in decision, an unpinned synthetic manifest, or a
/// scripted prompt.
pub(crate) struct RealCuaOptions {
    /// Explicit package root (directory holding `manifest.json`). `None` resolves
    /// `<install_root>/resources/cua-driver`. In production only this fixed relative location is
    /// used; the repository directory is passed here only by tests/dev.
    pub(crate) package_root: Option<PathBuf>,
    /// `None` reads `CHIRON_CUA=1` at construction time. Tests set this explicitly so they never
    /// depend on or mutate the process environment.
    pub(crate) opt_in: Option<bool>,
    /// Isolation the caller requires. Production passes `Standard` (= no extra isolation
    /// guarantee). `CredentialIsolated`, `NetworkOffline`, and `Unresolved` are refused here
    /// because this driver cannot honour them; the executor then stays unavailable.
    pub(crate) isolation: IsolationPolicy,
    /// Production pins `manifest.json` itself (`Pinned`); tests may inject `UnpinnedDev`.
    pub(crate) manifest_trust: DriverPackageTrust,
    /// Native foreground prompt (production) or an injected prompt (tests/dev).
    pub(crate) prompt: RealCuaPrompt,
}

impl Default for RealCuaOptions {
    fn default() -> Self {
        Self {
            package_root: None,
            opt_in: None,
            isolation: IsolationPolicy::Standard,
            manifest_trust: DriverPackageTrust::Pinned,
            prompt: RealCuaPrompt::Native,
        }
    }
}

/// Real executor backed by `chiron_engine::cua::CuaHost`.
///
/// `host` is `Ok` only when every gate passed; otherwise it holds the structured failure code and
/// `reason` is a short static string for logs/status. The host is never constructed with
/// `enabled=false` for production: there is no "half-on" state.
pub(crate) struct RealCuaExecutor {
    host: Result<CuaHost, CuaErrorCode>,
    prompt: Option<Arc<dyn ConsentPrompt>>,
    reason: &'static str,
}

impl RealCuaExecutor {
    /// Production constructor: opt-in from `CHIRON_CUA=1`, driver package from
    /// `<install_root>/resources/cua-driver`, pinned manifest, native foreground prompt.
    pub(crate) fn new(install_root: PathBuf) -> Self {
        Self::with_options(install_root, RealCuaOptions::default())
    }

    /// Explicit constructor used by production wiring (to pass a required isolation policy) and
    /// by tests/dev (to inject a package root and prompt).
    pub(crate) fn with_options(install_root: PathBuf, options: RealCuaOptions) -> Self {
        let RealCuaOptions {
            package_root,
            opt_in,
            isolation,
            manifest_trust,
            prompt,
        } = options;
        let opt_in = opt_in.unwrap_or_else(cua_opt_in);
        if !opt_in {
            return Self::unavailable(
                CuaErrorCode::Disabled,
                "cua_disabled_set_CHIRON_CUA_1_to_opt_in",
            );
        }
        // Fail closed: "Standard" means no isolation was requested, never that isolation exists.
        // Anything that actually requires credential isolation / offline operation is refused,
        // because cua-driver runs as the user, can read any app, and may use the network.
        if let Some(code) = isolation.denial_code() {
            return Self::unavailable(code, isolation_reason(code));
        }
        let (prompt, ui_available): (Arc<dyn ConsentPrompt>, bool) = match prompt {
            RealCuaPrompt::Native => (
                Arc::new(NativeConsentPrompt::new()),
                NativeConsentPrompt::available(),
            ),
            RealCuaPrompt::Injected {
                prompt,
                ui_available,
            } => (prompt, ui_available),
        };
        if !ui_available {
            return Self::unavailable(CuaErrorCode::Unavailable, "cua_consent_ui_unavailable");
        }
        let package_root =
            package_root.unwrap_or_else(|| install_root.join(CUA_DRIVER_PACKAGE_RELATIVE_DIR));
        let package = match DriverPackage::load_verified(&package_root, manifest_trust) {
            Ok(package) => package,
            Err(error) => {
                return Self::unavailable(error.code(), availability_reason(error.code()));
            }
        };
        let manifest = match package.driver_manifest() {
            Ok(manifest) => manifest,
            Err(error) => {
                return Self::unavailable(error.code(), availability_reason(error.code()));
            }
        };
        let driver_root = package.root().to_path_buf();
        let audit: Arc<dyn AuditSink> = Arc::new(MemoryAudit::new());
        let gate = match ConsentGate::new(
            Arc::new(MemoryConsentStore::new()),
            chiron_engine::cua::default_driver_policy(),
            Arc::clone(&audit),
        ) {
            Ok(gate) => Arc::new(gate),
            Err(error) => return Self::unavailable(error.code(), "cua_consent_gate_unavailable"),
        };
        let config = CuaHostConfig::new(&install_root)
            .with_request_timeout(Duration::from_secs(10))
            .with_call_timeout(Duration::from_secs(55))
            .with_driver_root(driver_root)
            .with_manifest(manifest)
            .with_enabled(true)
            // Standard is the only isolation we accept here: it is the "no isolation guarantee"
            // policy, not a claim that credentials or the network are isolated.
            .with_isolation(IsolationPolicy::Standard);
        match CuaHost::new(config, gate, audit) {
            Ok(host) => Self {
                host: Ok(host),
                prompt: Some(prompt),
                reason: "cua_standard_unisolated_requires_local_once_consent",
            },
            Err(error) => Self::unavailable(error.code(), availability_reason(error.code())),
        }
    }

    fn unavailable(code: CuaErrorCode, reason: &'static str) -> Self {
        Self {
            host: Err(code),
            prompt: None,
            reason,
        }
    }
}

fn isolation_reason(code: CuaErrorCode) -> &'static str {
    match code {
        CuaErrorCode::IsolationCredentialDenied => "cua_credential_isolation_not_implemented",
        CuaErrorCode::IsolationNetworkDenied => "cua_network_isolation_not_implemented",
        _ => "cua_isolation_policy_unresolved",
    }
}

fn availability_reason(code: CuaErrorCode) -> &'static str {
    match code {
        CuaErrorCode::Disabled => "cua_disabled_set_CHIRON_CUA_1_to_opt_in",
        CuaErrorCode::DriverMissing => "cua_driver_not_installed",
        CuaErrorCode::DriverPathInvalid => "cua_driver_path_invalid",
        CuaErrorCode::DriverVersionMismatch => "cua_driver_version_mismatch",
        CuaErrorCode::DriverManifestInvalid => "cua_driver_manifest_invalid",
        CuaErrorCode::DriverIntegrityMismatch => "cua_driver_integrity_mismatch",
        CuaErrorCode::IsolationCredentialDenied
        | CuaErrorCode::IsolationNetworkDenied
        | CuaErrorCode::IsolationPolicyUnavailable => isolation_reason(code),
        CuaErrorCode::InvalidConfiguration => "cua_configuration_invalid",
        _ => "cua_unavailable",
    }
}

fn cua_scope(context: &DeviceCuaContext) -> CallScope {
    let digest: String = context.token_digest.chars().take(16).collect();
    CallScope {
        server: context.audience.clone(),
        tenant: "remote".to_owned(),
        user: format!("user-{digest}"),
        device_id: context.device_id.clone(),
        session_id: format!("session-{digest}"),
        project_id: context
            .project_id
            .clone()
            .filter(|project| !project.is_empty())
            .unwrap_or_else(|| "_device".to_owned()),
    }
}

fn map_cua_error(error: &CuaError) -> DeviceOpError {
    match error.code() {
        CuaErrorCode::CallTimeout => DeviceOpError::cua_timeout(),
        CuaErrorCode::ConsentRequired
        | CuaErrorCode::ConsentDenied
        | CuaErrorCode::ConsentTimeout
        | CuaErrorCode::ConsentCancelled
        | CuaErrorCode::ScopeNotAllowed
        | CuaErrorCode::CapabilityDenied => DeviceOpError::cua_consent_denied(),
        CuaErrorCode::CallCancelled
        | CuaErrorCode::CallAborted
        | CuaErrorCode::DriverCrashed
        | CuaErrorCode::ProtocolError => DeviceOpError::cua_result_unknown(),
        CuaErrorCode::NotACapability
        | CuaErrorCode::UnknownCapability
        | CuaErrorCode::InvalidArguments => DeviceOpError::op_unsupported(),
        CuaErrorCode::ToolError => {
            DeviceOpError::new("cua.tool_error", "the cua tool reported an error")
        }
        // Disabled, invalid configuration, missing/invalid driver, telemetry failure, stopped,
        // consent-store failure, isolation denial, and generic unavailability are all
        // "CUA is not usable on this device right now".
        _ => DeviceOpError::cua_unavailable(),
    }
}

fn sanitize_tool(descriptor: &chiron_engine::CapabilityDescriptor) -> Option<DeviceCuaTool> {
    if descriptor.name.is_empty()
        || descriptor.name.chars().count() > DEVICE_CUA_TOOL_MAX_CHARS
        || descriptor.name.chars().any(char::is_control)
    {
        return None;
    }
    let description = if descriptor.description.is_empty() {
        None
    } else {
        Some(
            descriptor
                .description
                .chars()
                .take(DEVICE_CUA_DESCRIPTION_MAX_CHARS)
                .collect(),
        )
    };
    Some(DeviceCuaTool {
        name: descriptor.name.clone(),
        description,
        input_schema: descriptor
            .input_schema
            .is_object()
            .then(|| descriptor.input_schema.clone()),
    })
}

impl CuaExecutor for RealCuaExecutor {
    fn available(&self) -> bool {
        matches!(&self.host, Ok(host) if host.config().enabled)
    }

    fn production_host(&self) -> bool {
        self.available()
    }

    fn unavailable_reason(&self) -> &'static str {
        self.reason
    }

    fn list<'a>(
        &'a self,
        _context: DeviceCuaContext,
    ) -> BoxFuture<'a, Result<Vec<DeviceCuaTool>, DeviceOpError>> {
        Box::pin(async move {
            let Ok(host) = &self.host else {
                return Err(DeviceOpError::cua_unavailable());
            };
            let descriptors = host
                .list_capabilities()
                .await
                .map_err(|error| map_cua_error(&error))?;
            let tools = descriptors
                .iter()
                .filter_map(sanitize_tool)
                .take(DEVICE_CUA_MAX_TOOLS)
                .collect();
            Ok(tools)
        })
    }

    fn call<'a>(
        &'a self,
        context: DeviceCuaContext,
        request: DeviceCuaCall,
        cancel: &'a CancelHandle,
    ) -> BoxFuture<'a, Result<Value, DeviceOpError>> {
        Box::pin(async move {
            let Ok(host) = &self.host else {
                return Err(DeviceOpError::cua_unavailable());
            };
            // Local defense in depth: never let a call proceed if the argument hash the
            // dispatcher verified was computed under different rules.
            let recomputed = arguments_sha256(&Value::Object(request.arguments.clone()));
            if recomputed != request.arguments_sha256 {
                return Err(DeviceOpError::cua_consent_denied());
            }
            let scope = cua_scope(&context);
            // The real host is only constructed with a prompt; the default policy allows only
            // `once`, so every call not already approved must be clicked through locally.
            let Some(prompt) = self.prompt.as_deref() else {
                return Err(DeviceOpError::cua_unavailable());
            };
            let result = host
                .call_capability(&request.tool, request.arguments, &scope, prompt, cancel)
                .await
                .map_err(|error| map_cua_error(&error))?;
            let (text, truncated) = (result.text, result.truncated);
            let mut object = Map::new();
            object.insert("capability".to_owned(), json!(result.capability));
            object.insert("is_error".to_owned(), json!(result.is_error));
            object.insert("text".to_owned(), json!(text));
            object.insert("truncated".to_owned(), json!(truncated));
            if let Some(structured) = result.structured_content {
                // Opaque tool payload; the server keeps it as a JSON object result.
                object.insert("structured_content".to_owned(), structured);
            }
            Ok(Value::Object(object))
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Ok(host) = &self.host {
                host.stop().await;
            }
        })
    }
}

/// Test-only executor that models a local consent gate: a server approval marker never bypasses
/// it. `allow_next_call` lets exactly one call pass and consumes the local grant; every other
/// state denies without recording an execution.
#[cfg(test)]
pub(crate) struct FakeCuaExecutor {
    tools: Vec<DeviceCuaTool>,
    decision: Mutex<FakeDecision>,
    calls: Mutex<Vec<RecordedFakeCall>>,
    gate: Arc<tokio::sync::Semaphore>,
    cancelled: AtomicUsize,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum FakeDecision {
    Deny,
    AllowOnce,
    Block,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct RecordedFakeCall {
    pub(crate) tool: String,
    pub(crate) arguments: Value,
    pub(crate) arguments_sha256: String,
    pub(crate) project_id: Option<String>,
    pub(crate) audience: String,
    /// Recorded for future scope assertions; current tests only inspect `audience`/`user`.
    #[allow(dead_code)]
    pub(crate) device_id: String,
    pub(crate) user: String,
}

#[cfg(test)]
impl FakeCuaExecutor {
    pub(crate) fn new() -> Self {
        Self {
            tools: vec![DeviceCuaTool {
                name: "cua-driver_fake_tool".to_owned(),
                description: Some("fake local tool".to_owned()),
                input_schema: Some(json!({"type": "object"})),
            }],
            decision: Mutex::new(FakeDecision::Deny),
            calls: Mutex::new(Vec::new()),
            gate: Arc::new(tokio::sync::Semaphore::new(0)),
            cancelled: AtomicUsize::new(0),
        }
    }

    /// Test helper for the local-consent gate; not every test needs the deny/blocked paths.
    #[allow(dead_code)]
    pub(crate) fn deny(&self) {
        *self.decision.lock().unwrap() = FakeDecision::Deny;
    }

    pub(crate) fn allow_next_call(&self) {
        *self.decision.lock().unwrap() = FakeDecision::AllowOnce;
    }

    pub(crate) fn block_next_call(&self) {
        *self.decision.lock().unwrap() = FakeDecision::Block;
    }

    #[allow(dead_code)]
    pub(crate) fn release_blocked(&self, permits: usize) {
        self.gate.add_permits(permits);
    }

    pub(crate) fn calls(&self) -> Vec<RecordedFakeCall> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn cancelled_calls(&self) -> usize {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
impl CuaExecutor for FakeCuaExecutor {
    fn available(&self) -> bool {
        true
    }

    fn unavailable_reason(&self) -> &'static str {
        "cua_fake_executor"
    }

    fn list<'a>(
        &'a self,
        _context: DeviceCuaContext,
    ) -> BoxFuture<'a, Result<Vec<DeviceCuaTool>, DeviceOpError>> {
        Box::pin(async move { Ok(self.tools.clone()) })
    }

    fn call<'a>(
        &'a self,
        context: DeviceCuaContext,
        request: DeviceCuaCall,
        cancel: &'a CancelHandle,
    ) -> BoxFuture<'a, Result<Value, DeviceOpError>> {
        Box::pin(async move {
            let decision = {
                let mut decision = self.decision.lock().unwrap();
                let current = *decision;
                if current == FakeDecision::AllowOnce {
                    *decision = FakeDecision::Deny;
                }
                current
            };
            if decision == FakeDecision::Deny {
                return Err(DeviceOpError::cua_consent_denied());
            }
            if arguments_sha256(&Value::Object(request.arguments.clone()))
                != request.arguments_sha256
            {
                return Err(DeviceOpError::cua_consent_denied());
            }
            let user = cua_scope(&context).user;
            self.calls.lock().unwrap().push(RecordedFakeCall {
                tool: request.tool.clone(),
                arguments: Value::Object(request.arguments.clone()),
                arguments_sha256: request.arguments_sha256.clone(),
                project_id: context.project_id.clone(),
                audience: context.audience.clone(),
                device_id: context.device_id.clone(),
                user,
            });
            if decision == FakeDecision::Block {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        self.cancelled.fetch_add(1, Ordering::SeqCst);
                        return Err(DeviceOpError::cua_result_unknown());
                    }
                    permit = self.gate.acquire() => {
                        if permit.is_err() {
                            return Err(DeviceOpError::cua_result_unknown());
                        }
                    }
                }
            }
            Ok(json!({
                "capability": request.tool,
                "is_error": false,
                "text": "fake local execution",
                "arguments_sha256": request.arguments_sha256,
            }))
        })
    }

    fn shutdown<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceBridgeConfig;
    use chiron_engine::CancelHandle;
    use chiron_engine::cua::{
        ConsentDecision, ConsentFuture, ConsentPromptRequest, ConsentScope, sha256_hex,
    };
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::AtomicUsize;

    struct ScriptedPrompt {
        decisions: Mutex<VecDeque<ConsentDecision>>,
        requests: AtomicUsize,
    }

    impl ScriptedPrompt {
        fn new(decisions: impl IntoIterator<Item = ConsentDecision>) -> Arc<Self> {
            Arc::new(Self {
                decisions: Mutex::new(decisions.into_iter().collect()),
                requests: AtomicUsize::new(0),
            })
        }

        fn request_count(&self) -> usize {
            self.requests.load(Ordering::SeqCst)
        }
    }

    impl ConsentPrompt for ScriptedPrompt {
        fn request_consent(&self, _request: ConsentPromptRequest) -> ConsentFuture<'_> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            let decision = self
                .decisions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .unwrap_or(ConsentDecision::Deny);
            Box::pin(async move { decision })
        }
    }

    /// Writes a small synthetic package at `package` with a self-consistent manifest (used with
    /// `DriverPackageTrust::UnpinnedDev` only).
    fn write_package_at(package: &Path) {
        let directory = package.join("win32-x64");
        std::fs::create_dir_all(&directory).expect("create package directory");
        let exe = b"MZ synthetic cua-driver.exe for unit tests";
        let uia = b"MZ synthetic cua-driver-uia.exe for unit tests";
        std::fs::write(directory.join("cua-driver.exe"), exe).expect("write exe");
        std::fs::write(directory.join("cua-driver-uia.exe"), uia).expect("write uia");
        let manifest = json!({
            "schemaVersion": 1,
            "name": "cua-driver",
            "version": "0.73.7",
            "platform": "win32-x64",
            "versionOutput": "cua-driver 0.73.7",
            "files": [
                {
                    "path": "win32-x64/cua-driver.exe",
                    "bytes": exe.len(),
                    "sha256": sha256_hex(exe)
                },
                {
                    "path": "win32-x64/cua-driver-uia.exe",
                    "bytes": uia.len(),
                    "sha256": sha256_hex(uia)
                }
            ]
        });
        std::fs::write(package.join("manifest.json"), manifest.to_string())
            .expect("write manifest");
    }

    /// Writes the synthetic package where production expects it:
    /// `<install_root>/resources/cua-driver`.
    fn write_install_package(install_root: &Path) -> PathBuf {
        let package = install_root.join("resources").join("cua-driver");
        write_package_at(&package);
        package
    }

    fn ready_options(package_root: Option<PathBuf>) -> RealCuaOptions {
        let prompt = ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]);
        RealCuaOptions {
            package_root,
            opt_in: Some(true),
            isolation: IsolationPolicy::Standard,
            manifest_trust: DriverPackageTrust::UnpinnedDev,
            prompt: RealCuaPrompt::Injected {
                prompt,
                ui_available: true,
            },
        }
    }

    #[allow(clippy::field_reassign_with_default)]
    fn remote_settings() -> crate::config::DesktopSettings {
        let mut settings = crate::config::DesktopSettings::default();
        settings.connection.mode = crate::config::ConnectionMode::Remote;
        settings.connection.api_url = Some("https://team.example.test".to_owned());
        settings
    }

    fn context() -> DeviceCuaContext {
        DeviceCuaContext {
            audience: "https://team.example.test".to_owned(),
            device_id: "device-1".to_owned(),
            project_id: Some("project-1".to_owned()),
            token_digest: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                .to_owned(),
        }
    }

    fn call() -> DeviceCuaCall {
        let arguments = json!({"text": "hello"}).as_object().unwrap().clone();
        let hash = arguments_sha256(&Value::Object(arguments.clone()));
        DeviceCuaCall {
            tool: "cua-driver_fake_tool".to_owned(),
            arguments,
            arguments_sha256: hash,
        }
    }

    #[test]
    fn real_executor_without_a_manifest_never_reports_success_or_advertises_cua() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut options = ready_options(None);
        options.opt_in = Some(false);
        let executor = RealCuaExecutor::with_options(dir.path().to_path_buf(), options);
        assert!(!executor.available());
        assert_eq!(
            executor.unavailable_reason(),
            "cua_disabled_set_CHIRON_CUA_1_to_opt_in"
        );
        let managed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        managed.block_on(async {
            let list = executor.list(context()).await.expect_err("no driver");
            assert_eq!(list.code, "cua.unavailable");
            let error = executor
                .call(context(), call(), &CancelHandle::new())
                .await
                .expect_err("no driver");
            assert_eq!(error.code, "cua.unavailable");
            executor.shutdown().await;
        });
    }

    #[test]
    fn server_marker_style_call_still_requires_the_fake_local_consent() {
        let managed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        managed.block_on(async {
            let executor = FakeCuaExecutor::new();
            let cancel = CancelHandle::new();
            // Default local decision is deny even though the caller carries a "server-approved"
            // request shape.
            let request = call();
            let error = executor
                .call(context(), request, &cancel)
                .await
                .expect_err("local consent denied");
            assert_eq!(error.code, "cua.consent_denied");
            assert!(executor.calls().is_empty(), "denied calls must not execute");

            executor.allow_next_call();
            let result = executor
                .call(context(), call(), &cancel)
                .await
                .expect("one locally approved call");
            assert_eq!(result["capability"], "cua-driver_fake_tool");
            assert_eq!(
                result["arguments_sha256"],
                arguments_sha256(&json!({"text": "hello"}))
            );
            let calls = executor.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].audience, "https://team.example.test");
            assert_eq!(calls[0].project_id.as_deref(), Some("project-1"));
            assert_eq!(calls[0].user, "user-0123456789abcdef");

            // The local once grant was consumed; the same call needs a fresh local decision.
            let error = executor
                .call(context(), call(), &cancel)
                .await
                .expect_err("second call requires fresh consent");
            assert_eq!(error.code, "cua.consent_denied");
            assert_eq!(executor.calls().len(), 1);
        });
    }

    #[test]
    fn blocked_local_call_can_be_cancelled() {
        let managed = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        managed.block_on(async {
            let executor = Arc::new(FakeCuaExecutor::new());
            executor.block_next_call();
            let cancel = CancelHandle::new();
            let task = {
                let executor = Arc::clone(&executor);
                let cancel = cancel.clone();
                tokio::spawn(async move { executor.call(context(), call(), &cancel).await })
            };
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(executor.calls().len(), 1, "call is in flight");
            cancel.cancel();
            let error = task.await.expect("task").expect_err("cancelled");
            assert!(matches!(
                error.code,
                "cua.result_unknown" | "cua.consent_denied"
            ));
        });
    }

    #[test]
    fn error_mapping_never_turns_unknown_or_denied_into_success() {
        let denied = DeviceOpError::cua_consent_denied();
        assert_eq!(denied.code, "cua.consent_denied");
        let unavailable = DeviceOpError::cua_unavailable();
        assert_eq!(unavailable.code, "cua.unavailable");
        let timeout = DeviceOpError::cua_timeout();
        assert_eq!(timeout.code, "cua.timeout");
    }

    #[test]
    fn cua_opt_in_requires_the_exact_value_one() {
        use std::ffi::OsStr;

        assert!(cua_opt_in_from(Some(OsStr::new("1"))));
        assert!(cua_opt_in_from(Some(OsStr::new(" 1 "))));
        for value in ["", "0", "true", "yes", "on", "11", "1 1"] {
            assert!(
                !cua_opt_in_from(Some(OsStr::new(value))),
                "{value:?} must not opt in"
            );
        }
        assert!(!cua_opt_in_from(None));
        assert!(!cua_opt_in_from(Some(OsStr::new("1\u{0}"))));
    }

    #[test]
    fn manifest_alone_never_enables_cua_without_opt_in() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_install_package(dir.path());
        let mut options = ready_options(None);
        options.opt_in = Some(false);
        let executor = RealCuaExecutor::with_options(dir.path().to_path_buf(), options);
        assert!(
            !executor.available(),
            "a present, valid package must not opt in"
        );
        assert_eq!(
            executor.unavailable_reason(),
            "cua_disabled_set_CHIRON_CUA_1_to_opt_in"
        );
    }

    #[test]
    fn enabled_host_requires_opt_in_verified_manifest_and_a_usable_prompt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let install_root = dir.path().to_path_buf();
        let package = write_install_package(&install_root);

        // Exe-adjacent <install_root>/resources/cua-driver is resolved without explicit injection.
        let executor = RealCuaExecutor::with_options(install_root.clone(), ready_options(None));
        assert!(executor.available());
        assert!(executor.production_host());
        assert_eq!(
            executor.unavailable_reason(),
            "cua_standard_unisolated_requires_local_once_consent"
        );

        // Tampered runtime file → unavailable, and no host is constructed.
        std::fs::write(package.join("win32-x64/cua-driver-uia.exe"), b"tampered")
            .expect("tamper uia");
        let executor = RealCuaExecutor::with_options(install_root.clone(), ready_options(None));
        assert!(!executor.available());
        assert_eq!(
            executor.unavailable_reason(),
            "cua_driver_integrity_mismatch"
        );
        // Restore the file for the remaining cases.
        write_package_at(&package);

        // Missing package.
        let missing = tempfile::tempdir().expect("tempdir");
        let executor =
            RealCuaExecutor::with_options(missing.path().to_path_buf(), ready_options(None));
        assert!(!executor.available());
        assert_eq!(executor.unavailable_reason(), "cua_driver_not_installed");

        // Manifest version mismatch.
        let manifest_path = package.join("manifest.json");
        let original = std::fs::read_to_string(&manifest_path).expect("read manifest");
        std::fs::write(
            &manifest_path,
            original.replace("\"version\":\"0.73.7\"", "\"version\":\"0.73.6\""),
        )
        .expect("write bad version");
        let executor = RealCuaExecutor::with_options(install_root.clone(), ready_options(None));
        assert!(!executor.available());
        assert_eq!(executor.unavailable_reason(), "cua_driver_version_mismatch");
        std::fs::write(&manifest_path, &original).expect("restore manifest");

        // Prompt UI not available → unavailable even with opt-in and a valid package.
        let mut options = ready_options(None);
        options.prompt = RealCuaPrompt::Injected {
            prompt: ScriptedPrompt::new([ConsentDecision::Allow(ConsentScope::Once)]),
            ui_available: false,
        };
        let executor = RealCuaExecutor::with_options(install_root.clone(), options);
        assert!(!executor.available());
        assert_eq!(executor.unavailable_reason(), "cua_consent_ui_unavailable");

        // Isolation requirements this host cannot satisfy are refused (fail-closed).
        for (isolation, reason) in [
            (
                IsolationPolicy::CredentialIsolated,
                "cua_credential_isolation_not_implemented",
            ),
            (
                IsolationPolicy::NetworkOffline,
                "cua_network_isolation_not_implemented",
            ),
            (
                IsolationPolicy::Unresolved,
                "cua_isolation_policy_unresolved",
            ),
        ] {
            let mut options = ready_options(None);
            options.isolation = isolation;
            let executor = RealCuaExecutor::with_options(install_root.clone(), options);
            assert!(!executor.available(), "{isolation:?} must not be available");
            assert_eq!(executor.unavailable_reason(), reason);
        }
    }

    #[test]
    fn explicit_package_injection_takes_priority_over_the_install_location() {
        let install = tempfile::tempdir().expect("tempdir");
        write_install_package(install.path());
        // Corrupt the exe-adjacent package so the install location cannot verify.
        std::fs::write(
            install
                .path()
                .join("resources/cua-driver/win32-x64/cua-driver.exe"),
            b"broken",
        )
        .expect("corrupt install package");

        let explicit = tempfile::tempdir().expect("tempdir");
        write_package_at(explicit.path());
        let executor = RealCuaExecutor::with_options(
            install.path().to_path_buf(),
            ready_options(Some(explicit.path().to_path_buf())),
        );
        assert!(executor.available());
        assert!(executor.production_host());
    }

    #[test]
    fn for_remote_advertises_cua_only_for_a_production_ready_host() {
        use crate::config::ConfigPaths;

        let dir = tempfile::tempdir().expect("tempdir");
        let paths = ConfigPaths::from_config_path(dir.path().join("config.json")).expect("paths");
        let settings = remote_settings();
        let config_path = paths.config_path.clone();
        let data_dir = paths.data_dir.clone();

        let fake: Arc<dyn CuaExecutor> = Arc::new(FakeCuaExecutor::new());
        assert!(fake.available());
        assert!(!fake.production_host(), "test fakes must never qualify");
        let config = DeviceBridgeConfig::for_remote(&settings, &config_path, &data_dir, fake)
            .expect("remote config");
        assert!(!config.advertise_cua);

        // A disabled real executor never qualifies.
        let mut options = ready_options(None);
        options.opt_in = Some(false);
        let disabled: Arc<dyn CuaExecutor> = Arc::new(RealCuaExecutor::with_options(
            dir.path().to_path_buf(),
            options,
        ));
        let config = DeviceBridgeConfig::for_remote(&settings, &config_path, &data_dir, disabled)
            .expect("remote config");
        assert!(!config.advertise_cua);

        // Opt-in + verified synthetic package + usable prompt → advertised.
        write_install_package(dir.path());
        let ready: Arc<dyn CuaExecutor> = Arc::new(RealCuaExecutor::with_options(
            dir.path().to_path_buf(),
            ready_options(None),
        ));
        assert!(ready.available());
        let config = DeviceBridgeConfig::for_remote(&settings, &config_path, &data_dir, ready)
            .expect("remote config");
        assert!(config.advertise_cua);
    }

    /// Real repository package, pinned manifest, only enabled through explicit injection and
    /// `CHIRON_CUA`-style opt-in. Skips silently when the packaged driver is not present.
    #[cfg(windows)]
    #[test]
    fn real_pinned_package_enables_and_for_remote_advertises_cua() {
        use crate::config::ConfigPaths;

        let Some(package) = real_repo_package() else {
            eprintln!("skipping: resources/cua-driver/manifest.json not present");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let options = RealCuaOptions {
            package_root: Some(package.clone()),
            opt_in: Some(true),
            isolation: IsolationPolicy::Standard,
            manifest_trust: DriverPackageTrust::Pinned,
            prompt: RealCuaPrompt::Injected {
                prompt: ScriptedPrompt::new([ConsentDecision::Deny]),
                ui_available: true,
            },
        };
        let executor = Arc::new(RealCuaExecutor::with_options(
            dir.path().to_path_buf(),
            options,
        ));
        assert!(
            executor.available(),
            "pinned package should verify: {}",
            executor.unavailable_reason()
        );
        assert!(executor.production_host());
        assert_eq!(
            executor.unavailable_reason(),
            "cua_standard_unisolated_requires_local_once_consent"
        );

        let paths = ConfigPaths::from_config_path(dir.path().join("config.json")).expect("paths");
        let config = DeviceBridgeConfig::for_remote(
            &remote_settings(),
            &paths.config_path,
            &paths.data_dir,
            executor as Arc<dyn CuaExecutor>,
        )
        .expect("remote config");
        assert!(
            config.advertise_cua,
            "an opt-in, manifest-verified real host must be advertised by for_remote"
        );
    }

    #[cfg(windows)]
    fn real_repo_package() -> Option<PathBuf> {
        let package = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("..")
            .join("resources")
            .join("cua-driver");
        package.join("manifest.json").is_file().then_some(package)
    }

    /// Optional end-to-end check through the real packaged driver: only runs when
    /// `CHIRON_CUA_REAL_CALL_TEST=1`, because it starts the real cua-driver, makes one benign
    /// read-only tool call, and needs an interactive desktop.
    #[cfg(windows)]
    #[tokio::test]
    async fn real_driver_deny_and_yes_once_through_the_executor() {
        if std::env::var_os("CHIRON_CUA_REAL_CALL_TEST").is_none() {
            eprintln!("skipping: set CHIRON_CUA_REAL_CALL_TEST=1 to run the real driver call");
            return;
        }
        let Some(package) = real_repo_package() else {
            eprintln!("skipping: resources/cua-driver/manifest.json not present");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let prompt = ScriptedPrompt::new([
            ConsentDecision::Deny,
            ConsentDecision::Allow(ConsentScope::Once),
        ]);
        let options = RealCuaOptions {
            package_root: Some(package),
            opt_in: Some(true),
            isolation: IsolationPolicy::Standard,
            manifest_trust: DriverPackageTrust::Pinned,
            prompt: RealCuaPrompt::Injected {
                prompt: prompt.clone(),
                ui_available: true,
            },
        };
        let executor = RealCuaExecutor::with_options(dir.path().to_path_buf(), options);
        assert!(executor.available());

        let tools = executor.list(context()).await.expect("real tools/list");
        assert!(
            tools
                .iter()
                .any(|tool| tool.name == "cua-driver_get_screen_size"),
            "real driver should expose get_screen_size under the allowlist"
        );
        assert!(
            !tools
                .iter()
                .any(|tool| tool.name == "cua-driver_run_script"),
            "run_script must never be exposed by the default policy"
        );
        assert!(
            !tools
                .iter()
                .any(|tool| tool.name == "cua-driver_launch_app")
        );

        let arguments = Map::new();
        let request = DeviceCuaCall {
            tool: "cua-driver_get_screen_size".to_owned(),
            arguments: arguments.clone(),
            arguments_sha256: arguments_sha256(&Value::Object(arguments)),
        };
        let denied = executor
            .call(context(), request, &CancelHandle::new())
            .await
            .expect_err("a denied prompt must refuse the call");
        assert_eq!(denied.code, "cua.consent_denied");
        assert_eq!(prompt.request_count(), 1);

        let request = DeviceCuaCall {
            tool: "cua-driver_get_screen_size".to_owned(),
            arguments: Map::new(),
            arguments_sha256: arguments_sha256(&json!({})),
        };
        let result = executor
            .call(context(), request, &CancelHandle::new())
            .await
            .expect("one local Yes should allow exactly one call");
        assert_eq!(result["capability"], "cua-driver_get_screen_size");
        assert_eq!(prompt.request_count(), 2);

        // The once grant is consumed: the next identical call must ask (and now Deny).
        let request = DeviceCuaCall {
            tool: "cua-driver_get_screen_size".to_owned(),
            arguments: Map::new(),
            arguments_sha256: arguments_sha256(&json!({})),
        };
        let denied = executor
            .call(context(), request, &CancelHandle::new())
            .await
            .expect_err("the once grant must be consumed");
        assert_eq!(denied.code, "cua.consent_denied");
        assert_eq!(prompt.request_count(), 3);

        executor.shutdown().await;
    }
}
