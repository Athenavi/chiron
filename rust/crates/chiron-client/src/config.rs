//! Client configuration, transport policy, and base URL validation.

use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{SystemTime, UNIX_EPOCH};

use url::{Host, Url};

use crate::error::ClientError;

/// Default timeout for a complete finite request (connect, send, response body).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Default timeout for a blocking turn request (`run_turn` / `run_agent`).
///
/// The gateway's default Agent turn budget is 300 seconds, so this leaves a 30-second
/// margin for transport and persistence. Hosts can override it with
/// [`ClientTransportPolicy::with_turn_timeout`] or [`ClientConfig::with_turn_timeout`].
pub const DEFAULT_TURN_TIMEOUT: Duration = Duration::from_secs(330);
/// Default timeout for establishing a TCP/TLS connection.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default maximum buffered successful response body size, in bytes (8 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
/// Default maximum error response body size, in bytes (64 KiB).
pub const DEFAULT_MAX_ERROR_BYTES: usize = 64 * 1024;
/// Default maximum size of one decoded SSE event, in bytes (1 MiB).
pub const DEFAULT_MAX_SSE_EVENT_BYTES: usize = 1024 * 1024;
/// Default delay before reconnecting an SSE stream that ended cleanly.
pub const DEFAULT_SSE_RECONNECT_DELAY: Duration = Duration::from_millis(500);
/// Default upper bound for one SSE reconnect backoff delay.
pub const DEFAULT_SSE_RECONNECT_MAX_DELAY: Duration = Duration::from_secs(30);
/// Default maximum consecutive SSE reconnect attempts without a received event.
pub const DEFAULT_SSE_RECONNECT_MAX_ATTEMPTS: u32 = 5;
/// Default idle timeout for a read from an established SSE stream.
///
/// The gateway default heartbeat interval is 15 seconds, so this is three heartbeat
/// intervals: any heartbeat/comment or other bytes reset the timer.
pub const DEFAULT_SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

/// The smallest delay the client uses for an SSE reconnect, even if a server sends a
/// smaller `retry:` value.
const MIN_SSE_RECONNECT_DELAY: Duration = Duration::from_millis(10);

/// Validated, immutable connection endpoint shared by every client transport.
///
/// Only `http` and `https` URLs are accepted; userinfo, query strings and fragments are
/// rejected so credentials never end up in URLs. A non-root path is preserved, which lets
/// the client sit behind a reverse proxy that mounts the gateway under a prefix.
///
/// Plain `http` is accepted for loopback hosts (`localhost`, `127.0.0.0/8`, `::1`). A
/// non-loopback plain `http` endpoint requires an explicit
/// [`with_allow_insecure_http`](Self::with_allow_insecure_http) opt-in. This option only
/// permits plaintext HTTP; TLS certificate verification is never disabled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientEndpoint {
    base_url: Url,
    allow_insecure_http: bool,
}

impl ClientEndpoint {
    /// Validate `base_url` and build an endpoint with secure defaults.
    ///
    /// The URL must use `http` or `https`, carry a host, and contain no userinfo (`@`),
    /// query string, or fragment. Trailing slashes are removed from non-root paths in the
    /// normalized [`ClientEndpoint::base_url`] value; a root URL keeps its single `/`.
    ///
    /// A non-loopback `http://` URL is rejected; use
    /// [`new_allow_insecure`](Self::new_allow_insecure) for an explicit opt-in.
    pub fn new(base_url: &str) -> Result<Self, ClientError> {
        Self::new_with_allow_insecure(base_url, false)
    }

    /// Validate `base_url` while explicitly allowing non-loopback plain `http`.
    ///
    /// This is the constructor-level opt-in; [`with_allow_insecure_http`](Self::with_allow_insecure_http)
    /// can also be used on an endpoint whose URL is already permitted. Enabling this option
    /// never disables TLS certificate verification.
    pub fn new_allow_insecure(base_url: &str) -> Result<Self, ClientError> {
        Self::new_with_allow_insecure(base_url, true)
    }

    fn new_with_allow_insecure(
        base_url: &str,
        allow_insecure_http: bool,
    ) -> Result<Self, ClientError> {
        let base_url = validate_base_url(base_url)?;
        ensure_transport_security(&base_url, allow_insecure_http)?;
        Ok(Self {
            base_url,
            allow_insecure_http,
        })
    }

    /// Explicitly allow or reject plain `http` for a non-loopback host.
    ///
    /// Loopback hosts are always allowed. Enabling this flag never disables TLS
    /// certificate verification and never affects `https` URLs. Disabling it on a
    /// non-loopback `http` endpoint is rejected.
    pub fn with_allow_insecure_http(mut self, allow: bool) -> Result<Self, ClientError> {
        ensure_transport_security(&self.base_url, allow)?;
        self.allow_insecure_http = allow;
        Ok(self)
    }

    /// The normalized base URL, without trailing path slashes (except a root `/`), query,
    /// fragment, or userinfo.
    pub fn base_url(&self) -> &str {
        self.base_url.as_str()
    }

    /// Whether non-loopback plain `http` was explicitly allowed for this endpoint.
    pub fn allow_insecure_http(&self) -> bool {
        self.allow_insecure_http
    }

    /// Build an endpoint URL under the base URL, percent-encoding every path segment.
    ///
    /// Segments are treated as opaque path segments, so an id containing `/`, `?`, `#`
    /// or spaces can never change the path structure or introduce a query string.
    pub(crate) fn endpoint_url(&self, segments: &[&str]) -> Url {
        let mut url = self.base_url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        url
    }
}

/// Mutable-by-rebuild transport limits and timers shared by every client transport.
///
/// The endpoint is deliberately not part of this type: changing the base URL or its
/// transport-security policy requires rebuilding the client and clearing any stored token.
/// Every field has a validated builder; the defaults are safe for the gateway's documented
/// defaults (30-second finite requests, 300-second Agent turns, 15-second SSE heartbeats).
/// Hosts (and, later, a versioned server capabilities/meta contract) can populate this
/// policy without the client crate reading environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientTransportPolicy {
    request_timeout: Duration,
    turn_timeout: Duration,
    connect_timeout: Duration,
    max_response_bytes: usize,
    max_error_bytes: usize,
    max_sse_event_bytes: usize,
    sse_idle_timeout: Duration,
    sse_reconnect_delay: Duration,
    sse_reconnect_max_delay: Duration,
    sse_reconnect_max_attempts: u32,
}

impl Default for ClientTransportPolicy {
    fn default() -> Self {
        Self {
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            turn_timeout: DEFAULT_TURN_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_error_bytes: DEFAULT_MAX_ERROR_BYTES,
            max_sse_event_bytes: DEFAULT_MAX_SSE_EVENT_BYTES,
            sse_idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            sse_reconnect_delay: DEFAULT_SSE_RECONNECT_DELAY,
            sse_reconnect_max_delay: DEFAULT_SSE_RECONNECT_MAX_DELAY,
            sse_reconnect_max_attempts: DEFAULT_SSE_RECONNECT_MAX_ATTEMPTS,
        }
    }
}

impl ClientTransportPolicy {
    /// Create a policy with the documented defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the timeout for one complete finite request.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_request_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        require_positive("request timeout", timeout)?;
        self.request_timeout = timeout;
        Ok(self)
    }

    /// Set the timeout for a blocking Agent turn request (`run_turn` / `run_agent`).
    ///
    /// A zero duration is rejected with [`ClientError::Config`]. This is independent from
    /// [`request_timeout`](Self::request_timeout) so long turns do not inherit the shorter
    /// finite-request budget.
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        require_positive("turn timeout", timeout)?;
        self.turn_timeout = timeout;
        Ok(self)
    }

    /// Set the timeout for establishing a TCP/TLS connection.
    ///
    /// A zero duration is rejected with [`ClientError::Config`]. Native builds apply this
    /// connect timeout; the browser transport has no separate connect phase.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        require_positive("connect timeout", timeout)?;
        self.connect_timeout = timeout;
        Ok(self)
    }

    /// Set the maximum buffered successful response body size, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`]. Error bodies use
    /// [`max_error_bytes`](Self::max_error_bytes) and SSE events use
    /// [`max_sse_event_bytes`](Self::max_sse_event_bytes).
    pub fn with_max_response_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        require_nonzero("maximum response size", limit)?;
        self.max_response_bytes = limit;
        Ok(self)
    }

    /// Set the maximum error response body size, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`].
    pub fn with_max_error_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        require_nonzero("maximum error response size", limit)?;
        self.max_error_bytes = limit;
        Ok(self)
    }

    /// Set the maximum size of one decoded SSE event, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`].
    pub fn with_max_sse_event_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        require_nonzero("maximum SSE event size", limit)?;
        self.max_sse_event_bytes = limit;
        Ok(self)
    }

    /// Set the idle timeout for reading from an established SSE stream.
    ///
    /// The timer resets whenever any bytes arrive, including SSE comments/heartbeats. A
    /// zero duration is rejected with [`ClientError::Config`].
    pub fn with_sse_idle_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        require_positive("SSE idle timeout", timeout)?;
        self.sse_idle_timeout = timeout;
        Ok(self)
    }

    /// Set the initial delay before reconnecting an SSE stream.
    ///
    /// A zero duration is rejected with [`ClientError::Config`]. A server `retry:` value
    /// overrides this base when it is valid, and the exponential backoff is capped by
    /// [`sse_reconnect_max_delay`](Self::sse_reconnect_max_delay).
    pub fn with_sse_reconnect_delay(mut self, delay: Duration) -> Result<Self, ClientError> {
        require_positive("SSE reconnect delay", delay)?;
        self.sse_reconnect_delay = delay;
        Ok(self)
    }

    /// Set the maximum delay for one SSE reconnect backoff step.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_sse_reconnect_max_delay(mut self, delay: Duration) -> Result<Self, ClientError> {
        require_positive("SSE reconnect max delay", delay)?;
        self.sse_reconnect_max_delay = delay;
        Ok(self)
    }

    /// Set the maximum number of consecutive SSE reconnect attempts without a received event.
    ///
    /// A zero value is rejected with [`ClientError::Config`].
    pub fn with_sse_reconnect_max_attempts(mut self, attempts: u32) -> Result<Self, ClientError> {
        if attempts == 0 {
            return Err(ClientError::Config(
                "SSE reconnect max attempts must be greater than zero".to_owned(),
            ));
        }
        self.sse_reconnect_max_attempts = attempts;
        Ok(self)
    }

    /// Timeout for one complete finite request.
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// Timeout for a blocking turn request (`run_turn` / `run_agent`).
    pub fn turn_timeout(&self) -> Duration {
        self.turn_timeout
    }

    /// Timeout for establishing a connection.
    pub fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    /// Maximum buffered successful response body size in bytes.
    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Maximum buffered error response body size in bytes.
    pub fn max_error_bytes(&self) -> usize {
        self.max_error_bytes
    }

    /// Maximum decoded SSE event size in bytes.
    pub fn max_sse_event_bytes(&self) -> usize {
        self.max_sse_event_bytes
    }

    /// Idle timeout for an established SSE stream.
    pub fn sse_idle_timeout(&self) -> Duration {
        self.sse_idle_timeout
    }

    /// Initial SSE reconnect delay.
    pub fn sse_reconnect_delay(&self) -> Duration {
        self.sse_reconnect_delay
    }

    /// Maximum SSE reconnect backoff delay.
    pub fn sse_reconnect_max_delay(&self) -> Duration {
        self.sse_reconnect_max_delay
    }

    /// Maximum consecutive SSE reconnect attempts without a received event.
    pub fn sse_reconnect_max_attempts(&self) -> u32 {
        self.sse_reconnect_max_attempts
    }
}

/// Validated endpoint plus transport policy shared by all Chiron client transports.
///
/// `ClientConfig::new` keeps the historical constructor and default limits. Hosts that
/// need to tune timeouts, limits, or SSE behavior can use the builder methods here or
/// construct a [`ClientTransportPolicy`] and call [`ClientConfig::from_parts`]. Changing the
/// endpoint or policy requires rebuilding the client transport; tokens belong to the
/// endpoint and must not be reused across different base URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    endpoint: ClientEndpoint,
    policy: ClientTransportPolicy,
}

impl ClientConfig {
    /// Validate `base_url` and build a configuration with default transport limits.
    ///
    /// The URL rules are those of [`ClientEndpoint::new`]; in particular a non-loopback
    /// plain `http` URL is rejected. Use [`new_allow_insecure`](Self::new_allow_insecure) to
    /// opt in explicitly.
    pub fn new(base_url: &str) -> Result<Self, ClientError> {
        Ok(Self {
            endpoint: ClientEndpoint::new(base_url)?,
            policy: ClientTransportPolicy::default(),
        })
    }

    /// Validate `base_url` while explicitly allowing non-loopback plain `http`.
    ///
    /// This is the constructor-level opt-in; it never disables TLS certificate
    /// verification and has no effect on `https` URLs.
    pub fn new_allow_insecure(base_url: &str) -> Result<Self, ClientError> {
        Ok(Self {
            endpoint: ClientEndpoint::new_allow_insecure(base_url)?,
            policy: ClientTransportPolicy::default(),
        })
    }

    /// Combine an already validated endpoint and transport policy.
    pub fn from_parts(endpoint: ClientEndpoint, policy: ClientTransportPolicy) -> Self {
        Self { endpoint, policy }
    }

    /// Replace the transport policy while keeping the endpoint.
    pub fn with_policy(mut self, policy: ClientTransportPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Explicitly allow or reject plain `http` for a non-loopback host.
    ///
    /// See [`ClientEndpoint::with_allow_insecure_http`].
    pub fn with_allow_insecure_http(self, allow: bool) -> Result<Self, ClientError> {
        Ok(Self {
            endpoint: self.endpoint.with_allow_insecure_http(allow)?,
            policy: self.policy,
        })
    }

    /// Set the timeout for one complete finite request.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_request_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        self.policy = self.policy.with_request_timeout(timeout)?;
        Ok(self)
    }

    /// Set the timeout for a blocking Agent turn request (`run_turn` / `run_agent`).
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_turn_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        self.policy = self.policy.with_turn_timeout(timeout)?;
        Ok(self)
    }

    /// Set the timeout for establishing a TCP/TLS connection.
    ///
    /// A zero duration is rejected with [`ClientError::Config`]. Native builds apply this
    /// connect timeout to each request; the browser transport has no separate connect phase
    /// and relies on the total request timeout instead.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        self.policy = self.policy.with_connect_timeout(timeout)?;
        Ok(self)
    }

    /// Set the maximum buffered successful response body size, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`].
    pub fn with_max_response_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        self.policy = self.policy.with_max_response_bytes(limit)?;
        Ok(self)
    }

    /// Set the maximum error response body size, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`].
    pub fn with_max_error_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        self.policy = self.policy.with_max_error_bytes(limit)?;
        Ok(self)
    }

    /// Set the maximum decoded SSE event size, in bytes.
    ///
    /// A zero limit is rejected with [`ClientError::Config`].
    pub fn with_max_sse_event_bytes(mut self, limit: usize) -> Result<Self, ClientError> {
        self.policy = self.policy.with_max_sse_event_bytes(limit)?;
        Ok(self)
    }

    /// Set the idle timeout for reading from an established SSE stream.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_sse_idle_timeout(mut self, timeout: Duration) -> Result<Self, ClientError> {
        self.policy = self.policy.with_sse_idle_timeout(timeout)?;
        Ok(self)
    }

    /// Set the delay before reconnecting an SSE stream.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_sse_reconnect_delay(mut self, delay: Duration) -> Result<Self, ClientError> {
        self.policy = self.policy.with_sse_reconnect_delay(delay)?;
        Ok(self)
    }

    /// Set the maximum delay for one SSE reconnect backoff step.
    ///
    /// A zero duration is rejected with [`ClientError::Config`].
    pub fn with_sse_reconnect_max_delay(mut self, delay: Duration) -> Result<Self, ClientError> {
        self.policy = self.policy.with_sse_reconnect_max_delay(delay)?;
        Ok(self)
    }

    /// Set the maximum number of consecutive SSE reconnect attempts without a received event.
    ///
    /// A zero value is rejected with [`ClientError::Config`].
    pub fn with_sse_reconnect_max_attempts(mut self, attempts: u32) -> Result<Self, ClientError> {
        self.policy = self.policy.with_sse_reconnect_max_attempts(attempts)?;
        Ok(self)
    }

    /// The immutable endpoint (base URL and transport-security policy).
    pub fn endpoint(&self) -> &ClientEndpoint {
        &self.endpoint
    }

    /// The transport policy (timeouts, limits, and SSE behavior).
    pub fn policy(&self) -> &ClientTransportPolicy {
        &self.policy
    }

    /// The normalized base URL, without trailing path slashes (except a root `/`), query,
    /// fragment, or userinfo.
    pub fn base_url(&self) -> &str {
        self.endpoint.base_url()
    }

    /// Whether non-loopback plain `http` was explicitly allowed for this endpoint.
    pub fn allow_insecure_http(&self) -> bool {
        self.endpoint.allow_insecure_http()
    }

    /// Timeout for one complete finite request.
    pub fn request_timeout(&self) -> Duration {
        self.policy.request_timeout()
    }

    /// Timeout for a blocking turn request (`run_turn` / `run_agent`).
    pub fn turn_timeout(&self) -> Duration {
        self.policy.turn_timeout()
    }

    /// Timeout for establishing a connection.
    pub fn connect_timeout(&self) -> Duration {
        self.policy.connect_timeout()
    }

    /// Maximum buffered successful response body size in bytes.
    pub fn max_response_bytes(&self) -> usize {
        self.policy.max_response_bytes()
    }

    /// Maximum buffered error response body size in bytes.
    pub fn max_error_bytes(&self) -> usize {
        self.policy.max_error_bytes()
    }

    /// Maximum decoded SSE event size in bytes.
    pub fn max_sse_event_bytes(&self) -> usize {
        self.policy.max_sse_event_bytes()
    }

    /// Idle timeout for an established SSE stream.
    pub fn sse_idle_timeout(&self) -> Duration {
        self.policy.sse_idle_timeout()
    }

    /// Initial SSE reconnect delay.
    pub fn sse_reconnect_delay(&self) -> Duration {
        self.policy.sse_reconnect_delay()
    }

    /// Maximum SSE reconnect backoff delay.
    pub fn sse_reconnect_max_delay(&self) -> Duration {
        self.policy.sse_reconnect_max_delay()
    }

    /// Maximum consecutive SSE reconnect attempts without a received event.
    pub fn sse_reconnect_max_attempts(&self) -> u32 {
        self.policy.sse_reconnect_max_attempts()
    }

    /// Build an endpoint URL under the base URL.
    pub(crate) fn endpoint_url(&self, segments: &[&str]) -> Url {
        self.endpoint.endpoint_url(segments)
    }
}

fn require_positive(label: &str, value: Duration) -> Result<(), ClientError> {
    if value.is_zero() {
        return Err(ClientError::Config(format!(
            "{label} must be greater than zero"
        )));
    }
    Ok(())
}

fn require_nonzero(label: &str, value: usize) -> Result<(), ClientError> {
    if value == 0 {
        return Err(ClientError::Config(format!(
            "{label} must be greater than zero"
        )));
    }
    Ok(())
}

fn validate_base_url(raw: &str) -> Result<Url, ClientError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Config("base URL must not be empty".to_owned()));
    }
    if raw_authority_contains_at(trimmed) {
        return Err(ClientError::Config(
            "base URL must not contain userinfo".to_owned(),
        ));
    }

    let url = Url::parse(trimmed)
        .map_err(|_| ClientError::Config("base URL is not a valid absolute URL".to_owned()))?;
    match url.scheme() {
        "http" | "https" => {}
        scheme => {
            return Err(ClientError::Config(format!(
                "base URL scheme must be http or https, got `{scheme}`"
            )));
        }
    }
    if url.host().is_none() {
        return Err(ClientError::Config(
            "base URL must include a host".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ClientError::Config(
            "base URL must not contain userinfo".to_owned(),
        ));
    }
    if url.query().is_some() {
        return Err(ClientError::Config(
            "base URL must not contain a query string".to_owned(),
        ));
    }
    if url.fragment().is_some() {
        return Err(ClientError::Config(
            "base URL must not contain a fragment".to_owned(),
        ));
    }

    let canonical = url.as_str().trim_end_matches('/');
    Url::parse(canonical)
        .map_err(|_| ClientError::Config("base URL is not a valid absolute URL".to_owned()))
}

/// Whether the raw `scheme://authority...` part contains a `@` (userinfo separator).
///
/// This runs before parsing so even an empty userinfo such as `http://@host` is rejected.
fn raw_authority_contains_at(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    rest[..end].contains('@')
}

fn ensure_transport_security(url: &Url, allow_insecure_http: bool) -> Result<(), ClientError> {
    if url.scheme() == "http" && !allow_insecure_http && !is_loopback_host(url) {
        return Err(ClientError::Config(
            "plain http base URLs are only allowed for loopback hosts; use https or explicitly enable allow_insecure_http".to_owned(),
        ));
    }
    Ok(())
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

/// Effective base delay for an SSE reconnect before exponential growth.
///
/// A valid server `retry:` value overrides the configured base; both are clamped to the
/// client's minimum and maximum reconnect distance.
pub(crate) fn sse_reconnect_base(
    server_retry: Option<Duration>,
    configured: Duration,
    max_delay: Duration,
) -> Duration {
    let maximum = max_delay.max(MIN_SSE_RECONNECT_DELAY);
    server_retry
        .unwrap_or(configured)
        .max(MIN_SSE_RECONNECT_DELAY)
        .min(maximum)
}

/// Bounded exponential backoff with equal jitter for SSE reconnect attempts.
///
/// `point` must be deterministic for unit tests; transports pass a per-stream seed. The
/// returned delay is always at least half of the capped exponential step and never exceeds
/// `max_delay`.
pub(crate) fn sse_backoff_delay(
    base: Duration,
    max_delay: Duration,
    attempt: u32,
    jitter_seed: u64,
) -> Duration {
    let maximum = max_delay.max(MIN_SSE_RECONNECT_DELAY);
    let base = base.max(MIN_SSE_RECONNECT_DELAY).min(maximum);
    let factor = 1u32 << attempt.min(20);
    let scaled = base.saturating_mul(factor).min(maximum);
    let full_ms = u64::try_from(scaled.as_millis()).unwrap_or(u64::MAX);
    let half_ms = full_ms / 2;
    let span = full_ms.saturating_sub(half_ms);
    let random = splitmix64(jitter_seed ^ u64::from(attempt).wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let extra = if span == 0 {
        0
    } else if span == u64::MAX {
        random
    } else {
        random % (span + 1)
    };
    Duration::from_millis(half_ms.saturating_add(extra))
}

/// A per-stream jitter seed derived from the current time.
///
/// wasm32 uses the browser's `Date.now()` plus a process-local counter: std's
/// `SystemTime::now()` traps on wasm32-unknown-unknown.
pub(crate) fn sse_jitter_seed() -> u64 {
    #[cfg(not(target_arch = "wasm32"))]
    {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15)
    }
    #[cfg(target_arch = "wasm32")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let millis = js_sys::Date::now() as u64;
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        millis.rotate_left(17) ^ sequence.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }
}

/// The stable error returned when an SSE stream produces no bytes within its idle timeout.
pub(crate) fn sse_idle_timeout_error(timeout: Duration) -> ClientError {
    ClientError::Transport {
        kind: crate::error::TransportErrorKind::Timeout,
        message: format!("event stream was idle for {} ms", timeout.as_millis()),
    }
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut mixed = value;
    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_and_normalizes_trailing_slashes() {
        let config = ClientConfig::new("http://127.0.0.1:8787").expect("loopback http");
        assert_eq!(config.base_url(), "http://127.0.0.1:8787/");
        assert_eq!(config.request_timeout(), DEFAULT_REQUEST_TIMEOUT);
        assert_eq!(config.turn_timeout(), DEFAULT_TURN_TIMEOUT);
        assert_eq!(config.connect_timeout(), DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(config.max_response_bytes(), DEFAULT_MAX_RESPONSE_BYTES);
        assert_eq!(config.max_error_bytes(), DEFAULT_MAX_ERROR_BYTES);
        assert_eq!(config.max_sse_event_bytes(), DEFAULT_MAX_SSE_EVENT_BYTES);
        assert_eq!(config.sse_idle_timeout(), DEFAULT_SSE_IDLE_TIMEOUT);
        assert_eq!(config.sse_reconnect_delay(), DEFAULT_SSE_RECONNECT_DELAY);
        assert_eq!(
            config.sse_reconnect_max_delay(),
            DEFAULT_SSE_RECONNECT_MAX_DELAY
        );
        assert_eq!(
            config.sse_reconnect_max_attempts(),
            DEFAULT_SSE_RECONNECT_MAX_ATTEMPTS
        );
        assert!(!config.allow_insecure_http());

        let config = ClientConfig::new("  https://gateway.example.test/api///  ").expect("https");
        assert_eq!(config.base_url(), "https://gateway.example.test/api");

        let root = ClientConfig::new("https://gateway.example.test/").expect("root");
        assert_eq!(root.base_url(), "https://gateway.example.test/");

        for local in [
            "http://localhost:8787",
            "http://127.0.0.2:8787",
            "http://[::1]:8787",
        ] {
            ClientConfig::new(local).expect("loopback plain http");
        }
    }

    #[test]
    fn rejects_non_loopback_plain_http_unless_explicitly_allowed() {
        for raw in [
            "http://gateway.example.test",
            "http://gateway.example.test:8787/api",
            "http://10.0.0.1",
            "http://[2001:db8::1]",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("plain http")),
                "{raw}: {error}"
            );
            let endpoint = ClientEndpoint::new(raw).expect_err("endpoint must reject too");
            assert!(matches!(endpoint, ClientError::Config(_)));
        }

        let endpoint = ClientEndpoint::new("https://gateway.example.test")
            .expect("https")
            .with_allow_insecure_http(true)
            .expect("https remain allowed");
        assert!(endpoint.allow_insecure_http());
    }

    #[test]
    fn opt_in_allows_non_loopback_http_and_can_be_revoked() {
        let endpoint =
            ClientEndpoint::new_allow_insecure("http://gateway.example.test/api").expect("opt-in");
        assert_eq!(endpoint.base_url(), "http://gateway.example.test/api");
        assert!(endpoint.allow_insecure_http());
        let error = endpoint
            .with_allow_insecure_http(false)
            .expect_err("revoking on plain http must fail");
        assert!(matches!(error, ClientError::Config(_)));

        let config =
            ClientConfig::new_allow_insecure("http://gateway.example.test").expect("client");
        assert!(config.allow_insecure_http());
        let error = config
            .with_allow_insecure_http(false)
            .expect_err("revoking on plain http must fail");
        assert!(matches!(error, ClientError::Config(_)));

        // https is always allowed and the flag is not a TLS-verification switch.
        let https = ClientConfig::new("https://gateway.example.test")
            .expect("https")
            .with_allow_insecure_http(true)
            .expect("flag does not restrict https");
        assert!(https.allow_insecure_http());
        let https = https
            .with_allow_insecure_http(false)
            .expect("revoking is safe for https");
        assert!(!https.allow_insecure_http());
    }

    #[test]
    fn rejects_non_http_schemes() {
        for raw in [
            "ftp://gateway.example.test",
            "file:///tmp/gateway",
            "ws://gateway.example.test",
            "javascript:alert(1)",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("scheme")),
                "{raw}: {error}"
            );
        }
    }

    #[test]
    fn rejects_userinfo_query_fragment_and_garbage() {
        for raw in [
            "http://user:password@gateway.example.test",
            "http://user@gateway.example.test",
            "http://@gateway.example.test",
            "https://user:pw@127.0.0.1:8787/api",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("userinfo")),
                "{raw}: {error}"
            );
        }
        for raw in [
            "http://gateway.example.test/?token=abc",
            "http://gateway.example.test?",
            "http://gateway.example.test/api?x=1",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("query")),
                "{raw}: {error}"
            );
        }
        for raw in [
            "http://gateway.example.test/#fragment",
            "http://gateway.example.test/api#",
        ] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(
                matches!(&error, ClientError::Config(message) if message.contains("fragment")),
                "{raw}: {error}"
            );
        }
        for raw in ["", "   ", "not a url", "gateway.example.test", "http://"] {
            let error = ClientConfig::new(raw).expect_err(raw);
            assert!(matches!(error, ClientError::Config(_)), "{raw}: {error}");
        }
    }

    #[test]
    fn builder_rejects_zero_limits() {
        let base = ClientConfig::new("http://127.0.0.1:1").expect("base");
        assert!(matches!(
            base.clone().with_request_timeout(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_turn_timeout(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_connect_timeout(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_max_response_bytes(0),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_max_error_bytes(0),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_max_sse_event_bytes(0),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_sse_idle_timeout(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_sse_reconnect_delay(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_sse_reconnect_max_delay(Duration::ZERO),
            Err(ClientError::Config(_))
        ));
        assert!(matches!(
            base.clone().with_sse_reconnect_max_attempts(0),
            Err(ClientError::Config(_))
        ));

        let configured = base
            .with_request_timeout(Duration::from_millis(250))
            .expect("timeout")
            .with_turn_timeout(Duration::from_secs(400))
            .expect("turn timeout")
            .with_connect_timeout(Duration::from_millis(100))
            .expect("connect")
            .with_max_response_bytes(1024)
            .expect("limit")
            .with_max_error_bytes(256)
            .expect("error limit")
            .with_max_sse_event_bytes(128)
            .expect("SSE limit")
            .with_sse_idle_timeout(Duration::from_millis(75))
            .expect("idle")
            .with_sse_reconnect_delay(Duration::from_millis(25))
            .expect("delay")
            .with_sse_reconnect_max_delay(Duration::from_millis(500))
            .expect("max delay")
            .with_sse_reconnect_max_attempts(3)
            .expect("attempts");
        assert_eq!(configured.request_timeout(), Duration::from_millis(250));
        assert_eq!(configured.turn_timeout(), Duration::from_secs(400));
        assert_eq!(configured.connect_timeout(), Duration::from_millis(100));
        assert_eq!(configured.max_response_bytes(), 1024);
        assert_eq!(configured.max_error_bytes(), 256);
        assert_eq!(configured.max_sse_event_bytes(), 128);
        assert_eq!(configured.sse_idle_timeout(), Duration::from_millis(75));
        assert_eq!(configured.sse_reconnect_delay(), Duration::from_millis(25));
        assert_eq!(
            configured.sse_reconnect_max_delay(),
            Duration::from_millis(500)
        );
        assert_eq!(configured.sse_reconnect_max_attempts(), 3);
    }

    #[test]
    fn endpoint_preserves_base_path_and_encodes_segments() {
        let config = ClientConfig::new("https://gateway.example.test/api").expect("config");
        assert_eq!(
            config.endpoint_url(&["v1", "sessions"]).as_str(),
            "https://gateway.example.test/api/v1/sessions"
        );
        assert_eq!(
            config
                .endpoint_url(&["v1", "sessions", "sess/a b?c#d"])
                .as_str(),
            "https://gateway.example.test/api/v1/sessions/sess%2Fa%20b%3Fc%23d"
        );

        let root = ClientConfig::new("http://127.0.0.1:8787").expect("config");
        assert_eq!(
            root.endpoint_url(&["v1", "auth", "session"]).as_str(),
            "http://127.0.0.1:8787/v1/auth/session"
        );
    }

    #[test]
    fn turn_timeout_is_independent_and_covers_the_gateway_budget() {
        let config = ClientConfig::new("https://gateway.example.test").expect("config");
        assert_eq!(config.request_timeout(), Duration::from_secs(30));
        assert_eq!(config.turn_timeout(), Duration::from_secs(330));
        assert!(
            config.turn_timeout() > Duration::from_secs(300),
            "default turn timeout must exceed the gateway's 300-second Agent budget"
        );

        let shorter = config
            .clone()
            .with_request_timeout(Duration::from_secs(1))
            .expect("request timeout");
        assert_eq!(shorter.request_timeout(), Duration::from_secs(1));
        assert_eq!(
            shorter.turn_timeout(),
            DEFAULT_TURN_TIMEOUT,
            "changing the finite request timeout must not shorten turns"
        );

        let longer = client_with_parts(
            "https://gateway.example.test",
            ClientTransportPolicy::new()
                .with_turn_timeout(Duration::from_secs(360))
                .expect("turn timeout"),
        );
        assert_eq!(longer.turn_timeout(), Duration::from_secs(360));
    }

    fn client_with_parts(base_url: &str, policy: ClientTransportPolicy) -> ClientConfig {
        ClientConfig::from_parts(
            ClientEndpoint::new(base_url).expect("valid endpoint"),
            policy,
        )
    }

    #[test]
    fn reconnect_backoff_is_exponential_bounded_and_jittered() {
        let base = Duration::from_millis(100);
        let max = Duration::from_millis(1_000);
        for attempt in 0..8 {
            let delay = sse_backoff_delay(base, max, attempt, 42);
            assert!(delay <= max, "attempt {attempt}: {delay:?}");
            assert!(
                delay >= Duration::from_millis(50),
                "attempt {attempt}: {delay:?}"
            );
        }
        let first = sse_backoff_delay(base, max, 0, 42);
        assert!(first >= Duration::from_millis(50) && first <= Duration::from_millis(100));
        let second = sse_backoff_delay(base, max, 1, 42);
        assert!(second >= Duration::from_millis(100) && second <= Duration::from_millis(200));
        let capped = sse_backoff_delay(base, max, 10, 42);
        assert!(capped >= Duration::from_millis(500) && capped <= max);
    }

    #[test]
    fn server_retry_overrides_the_configured_reconnect_base_with_bounds() {
        let configured = Duration::from_secs(5);
        let max = Duration::from_secs(10);
        assert_eq!(
            sse_reconnect_base(Some(Duration::from_millis(1)), configured, max),
            Duration::from_millis(10)
        );
        assert_eq!(
            sse_reconnect_base(Some(Duration::from_secs(2)), configured, max),
            Duration::from_secs(2)
        );
        assert_eq!(
            sse_reconnect_base(Some(Duration::from_secs(60)), configured, max),
            max
        );
        assert_eq!(sse_reconnect_base(None, configured, max), configured);
    }
}
