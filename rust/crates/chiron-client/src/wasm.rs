//! Browser HTTP and SSE transport for [`ChironClient`] (wasm32).
//!
//! Requests use the Fetch API with an [`AbortController`] for a total timeout and with
//! `redirect: "manual"`, `credentials: "omit"`, and `cache: "no-store"`. Response bodies,
//! including the SSE stream, are read incrementally from `ReadableStream` so the same
//! byte limits and frame parser as the native transport apply. `EventSource` is not used
//! because it cannot send the bearer `Authorization` header.
//!
//! The gateway must allow this origin through CORS for the `Authorization` header (and
//! `Cache-Control`/`Last-Event-ID` for SSE). Browser fetch does not distinguish a CORS
//! rejection from a network failure; both are reported as
//! [`TransportErrorKind::Connect`] with a message naming both possibilities. Because the
//! Fetch API hides the status of a redirect when redirects are not followed, a redirect is
//! reported as [`ClientError::InvalidResponse`] rather than as an HTTP status.

use std::cell::Cell;
use std::fmt;
use std::rc::Rc;
use std::time::Duration;

use async_trait::async_trait;
use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use futures_util::stream;
use js_sys::{Function, Promise, Reflect, Uint8Array};
use serde_json::Value;
use url::Url;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    AbortController, AbortSignal, Headers, ReadableStreamDefaultReader, ReadableStreamReadResult,
    Request, RequestCache, RequestCredentials, RequestInit, RequestMode, RequestRedirect, Response,
    ResponseType, Window,
};

use crate::admin::{AdminUser, AdminUserPage, AdminUserQuery, AuditPage, AuditQuery};
use crate::agents::{
    AgentPage, AgentProfile, AgentQuery, AgentRunResult, CreateAgentRequest, UpdateAgentRequest,
};
use crate::api_keys::{
    ApiKey, CreatedApiKey, api_key_endpoint, api_keys_endpoint, create_api_key_body,
    ensure_api_key_id, parse_api_key, parse_api_key_list, parse_created_api_key,
    parse_revoked_api_key,
};
use crate::attachments::{Attachment, AttachmentList, UploadAttachmentRequest};
use crate::client::{
    ChangePasswordRequest, ChironClient, EventStream, MessageListResponse, MessageSummary,
    ModelProbeResult, ModelProviderInput, ModelProviderList, ModelProviderRecord, ModelsInfo,
    NotificationDeleteResult, NotificationListResponse, NotificationReadResult,
    NotificationsReadAllResult, TurnResult, UpdateProfileRequest, UsageQuery, UsageSummary,
    UserPreferences,
};
use crate::config::{
    ClientConfig, ClientTransportPolicy, sse_backoff_delay, sse_idle_timeout_error,
    sse_jitter_seed, sse_reconnect_base,
};
use crate::devices::{DeviceList, RevokeDeviceResult};
use crate::error::{ClientError, TransportErrorKind};
use crate::knowledge::{
    CreateKnowledgeBaseRequest, CreateKnowledgeDocumentRequest, KnowledgeBase, KnowledgeBasePage,
    KnowledgeChunkPage, KnowledgeChunkSearchPage, KnowledgeChunkSearchQuery, KnowledgeDocument,
    KnowledgeDocumentPage, KnowledgeIngestJob, KnowledgeSearchPage, KnowledgeSearchQuery,
    UpdateKnowledgeDocumentRequest,
};
use crate::market::{MarketPage, MarketQuery};
use crate::mcp_plugins::{
    McpServer, McpServerInput, McpServerList, McpServerStatus, McpServerTools,
    create_mcp_server_body, parse_mcp_server, parse_mcp_server_list, parse_mcp_server_status,
    parse_mcp_server_tools, update_mcp_server_body,
};
use crate::media::{MediaAsset, MediaContent, MediaPage, MediaQuery, UploadMediaRequest};
use crate::media_library::{
    self, MediaCopyConflict, MediaFolder, MediaFolderDeleted, MediaFolderUpdate, MediaProperties,
    MediaShare, MediaShareCreated, MediaTag, MediaTagMode,
};
use crate::memory::{
    MemoryCreateRequest, MemoryItem, MemoryListResponse, MemoryPurgeRequest, MemoryQuery,
    MemoryUpdateRequest,
};
use crate::plugins::{PluginsInfo, parse_plugins_info};
use crate::protocol::{
    self, AuthState, EVENT_STREAM_MIME, LAST_EVENT_ID_HEADER, RequestAuth, Token, parse_agent,
    parse_agent_page, parse_agent_run_result, parse_auth_payload, parse_json_body,
    parse_knowledge_base, parse_knowledge_base_page, parse_knowledge_chunk_page,
    parse_knowledge_chunk_search_page, parse_knowledge_document, parse_knowledge_document_page,
    parse_knowledge_ingest_job, parse_knowledge_search_page, parse_market_page, parse_media_asset,
    parse_media_content, parse_media_page, parse_memory, parse_memory_list, parse_memory_purge,
    parse_message, parse_message_list, parse_model_probe, parse_models, parse_notification_delete,
    parse_notification_list, parse_notification_read, parse_notifications_read_all,
    parse_preferences, parse_provider_list, parse_provider_record, parse_session,
    parse_session_list, parse_skill, parse_skill_page, parse_turn_result, parse_usage,
    parse_workspace_file, parse_workspace_git_diff, parse_workspace_git_status,
    parse_workspace_search_results, parse_workspace_tree,
};
use crate::runtime_settings;
use crate::skills::{CreateSkillRequest, Skill, SkillPage, SkillQuery, UpdateSkillRequest};
use crate::sse::{SseEvent, SseParser};
use crate::two_factor::{
    TwoFactorRecoveryCodes, TwoFactorSetup, TwoFactorStatus, enable_body, parse_recovery_codes,
    parse_setup, parse_status, password_confirm_body,
};
use crate::workspace::{
    WorkspaceDeletion, WorkspaceEntry, WorkspaceFile, WorkspaceGitDiff, WorkspaceGitStatus,
    WorkspaceRename, WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
};

/// Browser HTTP transport implementing [`ChironClient`] with Fetch and `ReadableStream`.
///
/// The client owns an in-memory bearer token, adds it only as the `Authorization` request
/// header, never places it in URLs, and redacts it from `Debug` output. Requests use the
/// Fetch API with:
///
/// - a total timeout enforced by an [`AbortController`] (including reading the response
///   body for finite requests); the SSE handshake uses the same request timeout, while an
///   open SSE stream is unbounded;
/// - `redirect: "manual"` and an explicit check that the response is a readable `basic` or
///   `cors` response that was not redirected (opaque responses and redirects are rejected
///   with [`ClientError::InvalidResponse`], because Fetch does not expose a redirect's
///   status when redirects are not followed);
/// - `credentials: "omit"` and `cache: "no-store"`, so ambient cookies and stale cached
///   responses are not used;
/// - incremental body reads with the configured `Content-Length`/byte limit, for finite
///   responses and SSE events alike.
///
/// `ClientConfig::connect_timeout` is accepted for platform parity but is not applied:
/// browsers expose no separate connection phase, so the total request timeout covers it.
/// Clones share the same session state.
#[derive(Clone)]
pub struct HttpChironClient {
    config: ClientConfig,
    auth: AuthState,
}

impl fmt::Debug for HttpChironClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpChironClient")
            .field("base_url", &self.config.base_url())
            .field("authenticated", &self.auth.is_authenticated())
            .finish_non_exhaustive()
    }
}

impl HttpChironClient {
    /// Build a browser HTTP client for `config`.
    ///
    /// Returns [`ClientError::Unsupported`] when the current environment has no browser
    /// window or Fetch API. No network request is made until a method is called.
    pub fn new(config: ClientConfig) -> Result<Self, ClientError> {
        browser_window()?;
        Ok(Self {
            config,
            auth: AuthState::new(),
        })
    }

    /// The configuration this client was created with.
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    pub(crate) fn config_ref(&self) -> &ClientConfig {
        &self.config
    }

    /// Send one request and map HTTP failures through the shared auth/error state.
    ///
    /// When `read_success_body` is false, a 2xx response is accepted as soon as its status
    /// is known and its payload is never read (matching the native transport).
    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &self,
        method: &str,
        url: &str,
        auth: RequestAuth<'_>,
        body: Option<Vec<u8>>,
        extra_secrets: &[&str],
        read_success_body: bool,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, ClientError> {
        let window = browser_window()?;
        let login = matches!(auth, RequestAuth::Login);
        let used_token = auth.resolve(&self.auth)?;
        let secrets = collect_secrets(used_token.as_ref(), extra_secrets);
        let headers =
            request_headers("application/json", used_token.as_ref(), body.is_some(), &[])?;
        let (response, pending) = start_fetch(
            &window,
            method,
            url,
            headers,
            body.as_deref(),
            timeout,
            &secrets,
        )
        .await?;
        check_response(&response)?;

        let limit = self.config.max_response_bytes();
        if (200..300).contains(&response.status()) {
            if read_success_body {
                read_body_limited(&response, limit, &pending, &secrets)
                    .await
                    .map(Some)
            } else {
                Ok(None)
            }
        } else {
            let error_limit = self.config.max_error_bytes();
            let error_body = read_body_limited(&response, error_limit, &pending, &secrets)
                .await
                .ok();
            if login {
                Err(self.auth.map_login_http_error(
                    response.status(),
                    error_body.as_deref(),
                    extra_secrets,
                ))
            } else {
                Err(self.auth.map_http_error(
                    response.status(),
                    error_body.as_deref(),
                    used_token.as_ref(),
                    extra_secrets,
                ))
            }
        }
    }

    async fn send_json(
        &self,
        method: &str,
        url: Url,
        auth: RequestAuth<'_>,
        body: Vec<u8>,
        extra_secrets: &[&str],
    ) -> Result<Value, ClientError> {
        self.send_json_with_timeout(
            method,
            url,
            auth,
            body,
            extra_secrets,
            self.config.request_timeout(),
        )
        .await
    }

    async fn send_json_with_timeout(
        &self,
        method: &str,
        url: Url,
        auth: RequestAuth<'_>,
        body: Vec<u8>,
        extra_secrets: &[&str],
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let bytes = self
            .execute(
                method,
                url.as_str(),
                auth,
                Some(body),
                extra_secrets,
                true,
                timeout,
            )
            .await?
            .unwrap_or_default();
        parse_json_body(&bytes)
    }

    async fn fetch_json(
        &self,
        method: &str,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<Value, ClientError> {
        let bytes = self
            .execute(
                method,
                url.as_str(),
                auth,
                None,
                &[],
                true,
                self.config.request_timeout(),
            )
            .await?
            .unwrap_or_default();
        parse_json_body(&bytes)
    }

    /// Send an authenticated request and return the raw success body bytes.
    ///
    /// Used for the attachment content endpoint, which answers real bytes (not the JSON
    /// envelope). Non-success responses go through the shared error mapping, including
    /// clearing the token on 401; body reads stay bounded by the configured response limit.
    async fn fetch_bytes(
        &self,
        method: &str,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<Vec<u8>, ClientError> {
        Ok(self
            .execute(
                method,
                url.as_str(),
                auth,
                None,
                &[],
                true,
                self.config.request_timeout(),
            )
            .await?
            .unwrap_or_default())
    }

    async fn send_no_content(
        &self,
        method: &str,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<(), ClientError> {
        let _bytes = self
            .execute(
                method,
                url.as_str(),
                auth,
                None,
                &[],
                false,
                self.config.request_timeout(),
            )
            .await?;
        Ok(())
    }

    /// Send a JSON body and accept any 2xx response without interpreting its payload.
    async fn post_json_ignoring_response(
        &self,
        url: Url,
        body: Vec<u8>,
    ) -> Result<(), ClientError> {
        let _bytes = self
            .execute(
                "POST",
                url.as_str(),
                RequestAuth::Stored,
                Some(body),
                &[],
                false,
                self.config.request_timeout(),
            )
            .await?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl ChironClient for HttpChironClient {
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
        let body = protocol::bootstrap_local_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::auth_endpoint(&self.config),
                RequestAuth::None,
                body,
                &[],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.auth.store_issued_token(token, user)
    }

    async fn login(&self, identifier: &str, password: &str) -> Result<AuthUser, ClientError> {
        // The contract DTO carries the login identifier in its `email` field; the gateway
        // resolves that field as the identifier (email first, then username).
        let body = protocol::password_login_body(identifier, password)?;
        let value = self
            .send_json(
                "POST",
                protocol::auth_endpoint(&self.config),
                RequestAuth::Login,
                body,
                &[password],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.auth.store_issued_token(token, user)
    }

    async fn login_with_second_factor(
        &self,
        identifier: &str,
        password: &str,
        code: &str,
    ) -> Result<AuthUser, ClientError> {
        let code = code.trim();
        let body = protocol::second_factor_login_body(identifier, password, code)?;
        let value = self
            .send_json(
                "POST",
                protocol::auth_endpoint(&self.config),
                RequestAuth::Login,
                body,
                &[password, code],
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        self.auth.store_issued_token(token, user)
    }

    async fn current_session(&self) -> Result<AuthUser, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::auth_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        let (token, user) = parse_auth_payload(value)?;
        if !token.is_empty() {
            self.auth.set(Token::new(token));
        }
        Ok(user)
    }

    async fn logout(&self) -> Result<(), ClientError> {
        // Drop the local token first: logout must sign the client out even if the request
        // fails, is cancelled, or a concurrent login replaces the token while it is in flight.
        let Some(token) = self.auth.take() else {
            return Ok(());
        };
        self.send_no_content(
            "DELETE",
            protocol::auth_endpoint(&self.config),
            RequestAuth::Token(&token),
        )
        .await
    }

    async fn server_meta(&self) -> Result<crate::ServerMeta, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::server_meta_endpoint(&self.config),
                RequestAuth::None,
            )
            .await?;
        protocol::parse_server_meta(value)
    }

    async fn update_profile(
        &self,
        request: &UpdateProfileRequest,
    ) -> Result<AuthUser, ClientError> {
        let body = protocol::update_profile_body(request)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::profile_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        protocol::parse_profile_payload(value)
    }

    async fn change_password(
        &self,
        request: &ChangePasswordRequest,
    ) -> Result<AuthUser, ClientError> {
        let body = protocol::change_password_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::password_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[request.old_password.as_str(), request.new_password.as_str()],
            )
            .await?;
        protocol::parse_profile_payload(value)
    }

    async fn two_factor_status(&self) -> Result<TwoFactorStatus, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::two_factor::status_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_status(value)
    }

    async fn setup_two_factor(&self) -> Result<TwoFactorSetup, ClientError> {
        let value = self
            .send_json(
                "POST",
                crate::two_factor::setup_endpoint(&self.config),
                RequestAuth::Stored,
                b"{}".to_vec(),
                &[],
            )
            .await?;
        parse_setup(value)
    }

    async fn enable_two_factor(&self, code: &str) -> Result<TwoFactorRecoveryCodes, ClientError> {
        let code = crate::two_factor::normalize_enable_code(code)?;
        let body = enable_body(&code)?;
        let value = self
            .send_json(
                "POST",
                crate::two_factor::enable_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[code.as_str()],
            )
            .await?;
        parse_recovery_codes(value)
    }

    async fn disable_two_factor(
        &self,
        password: Option<&str>,
    ) -> Result<TwoFactorStatus, ClientError> {
        let body = password_confirm_body(password)?;
        let extra_secrets: Vec<&str> = password.into_iter().collect();
        let value = self
            .send_json(
                "POST",
                crate::two_factor::disable_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &extra_secrets,
            )
            .await?;
        parse_status(value)
    }

    async fn regenerate_two_factor_recovery_codes(
        &self,
        password: Option<&str>,
    ) -> Result<TwoFactorRecoveryCodes, ClientError> {
        let body = password_confirm_body(password)?;
        let extra_secrets: Vec<&str> = password.into_iter().collect();
        let value = self
            .send_json(
                "POST",
                crate::two_factor::regenerate_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &extra_secrets,
            )
            .await?;
        parse_recovery_codes(value)
    }

    async fn list_sessions(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<SessionListResponse, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::sessions_page_endpoint(&self.config, limit, offset),
                RequestAuth::Stored,
            )
            .await?;
        parse_session_list(value)
    }

    async fn create_session(
        &self,
        request: &CreateSessionRequest,
    ) -> Result<SessionSummary, ClientError> {
        let body = protocol::create_session_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::sessions_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_session(value)
    }

    async fn get_session(&self, id: &str) -> Result<SessionSummary, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::session_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_session(value)
    }

    async fn delete_session(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::session_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn rename_session(&self, id: &str, title: &str) -> Result<SessionSummary, ClientError> {
        let body = protocol::rename_session_body(title)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::session_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_session(value)
    }

    async fn get_preferences(&self) -> Result<UserPreferences, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::preferences_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_preferences(value)
    }

    async fn save_preferences(
        &self,
        preferences: &UserPreferences,
    ) -> Result<UserPreferences, ClientError> {
        let body = protocol::save_preferences_body(preferences)?;
        let value = self
            .send_json(
                "PUT",
                protocol::preferences_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_preferences(value)
    }

    async fn get_models(&self) -> Result<ModelsInfo, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::models_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_models(value)
    }

    async fn probe_models(&self) -> Result<ModelProbeResult, ClientError> {
        let body = protocol::probe_models_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::models_probe_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_model_probe(value)
    }

    async fn get_providers(&self) -> Result<ModelProviderList, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::providers_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_provider_list(value)
    }

    async fn create_provider(
        &self,
        input: &ModelProviderInput,
    ) -> Result<ModelProviderRecord, ClientError> {
        let body = protocol::provider_body(input)?;
        let value = self
            .send_json(
                "POST",
                protocol::providers_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_provider_record(value)
    }

    async fn update_provider(
        &self,
        id: &str,
        input: &ModelProviderInput,
    ) -> Result<ModelProviderRecord, ClientError> {
        let body = protocol::provider_body(input)?;
        let value = self
            .send_json(
                "PUT",
                protocol::provider_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_provider_record(value)
    }

    async fn delete_provider(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::provider_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn set_default_provider(&self, id: &str) -> Result<ModelProviderRecord, ClientError> {
        let value = self
            .fetch_json(
                "POST",
                protocol::provider_default_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_provider_record(value)
    }

    async fn probe_provider(&self, id: &str) -> Result<ModelProbeResult, ClientError> {
        let value = self
            .fetch_json(
                "POST",
                protocol::provider_probe_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_model_probe(value)
    }

    async fn get_plugins(&self) -> Result<PluginsInfo, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::plugins::plugins_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_plugins_info(value)
    }

    async fn set_plugin_tool_enabled(
        &self,
        name: &str,
        enabled: bool,
    ) -> Result<PluginsInfo, ClientError> {
        let body = crate::plugins::set_plugin_tool_enabled_body(enabled)?;
        let value = self
            .send_json(
                "PUT",
                crate::plugins::plugin_tool_endpoint(&self.config, name),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_plugins_info(value)
    }

    async fn list_mcp_servers(&self) -> Result<McpServerList, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::mcp_plugins::mcp_servers_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_list(value)
    }

    async fn create_mcp_server(&self, input: &McpServerInput) -> Result<McpServer, ClientError> {
        let body = create_mcp_server_body(input)?;
        let value = self
            .send_json(
                "POST",
                crate::mcp_plugins::mcp_servers_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_mcp_server(value)
    }

    async fn get_mcp_server(&self, id: &str) -> Result<McpServer, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::mcp_plugins::mcp_server_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server(value)
    }

    async fn update_mcp_server(
        &self,
        id: &str,
        input: &McpServerInput,
    ) -> Result<McpServer, ClientError> {
        let body = update_mcp_server_body(id, input)?;
        let value = self
            .send_json(
                "PUT",
                crate::mcp_plugins::mcp_server_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_mcp_server(value)
    }

    async fn delete_mcp_server(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            crate::mcp_plugins::mcp_server_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn get_mcp_server_status(&self, id: &str) -> Result<McpServerStatus, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::mcp_plugins::mcp_server_status_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_status(value)
    }

    async fn check_mcp_server_health(&self, id: &str) -> Result<McpServerStatus, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::mcp_plugins::mcp_server_health_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_status(value)
    }

    async fn list_mcp_server_tools(&self, id: &str) -> Result<McpServerTools, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                crate::mcp_plugins::mcp_server_tools_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_tools(value)
    }

    async fn get_usage(&self, query: &UsageQuery) -> Result<UsageSummary, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::usage_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_usage(value)
    }

    async fn list_workspace(
        &self,
        path: &str,
        depth: u32,
        limit: u32,
    ) -> Result<WorkspaceTree, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::workspace_tree_endpoint(&self.config, path, depth, limit),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_tree(value)
    }

    async fn read_workspace_file(&self, path: &str) -> Result<WorkspaceFile, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::workspace_file_endpoint(&self.config, path),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_file(value)
    }

    async fn write_workspace_file(
        &self,
        path: &str,
        content: &str,
    ) -> Result<WorkspaceFile, ClientError> {
        let body = crate::workspace::workspace_write_body(content)?;
        let value = self
            .send_json(
                "PUT",
                crate::workspace::workspace_write_endpoint(&self.config, path),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_workspace_file(value)
    }

    async fn create_workspace_file(
        &self,
        path: &str,
        content: &str,
    ) -> Result<WorkspaceFile, ClientError> {
        let body = crate::workspace::workspace_create_file_body(content)?;
        let value = self
            .send_json(
                "POST",
                crate::workspace::workspace_create_file_endpoint(&self.config, path),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        crate::workspace::parse_created_workspace_file(value)
    }

    async fn create_workspace_directory(&self, path: &str) -> Result<WorkspaceEntry, ClientError> {
        let value = self
            .fetch_json(
                "POST",
                crate::workspace::workspace_directory_endpoint(&self.config, path),
                RequestAuth::Stored,
            )
            .await?;
        crate::workspace::parse_created_workspace_directory(value)
    }

    async fn rename_workspace_entry(
        &self,
        from: &str,
        to: &str,
    ) -> Result<WorkspaceRename, ClientError> {
        let body = crate::workspace::workspace_rename_body(from, to)?;
        let value = self
            .send_json(
                "POST",
                crate::workspace::workspace_rename_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        crate::workspace::parse_workspace_rename(value)
    }

    async fn delete_workspace_entry(&self, path: &str) -> Result<WorkspaceDeletion, ClientError> {
        let body = crate::workspace::workspace_delete_body(path)?;
        let value = self
            .send_json(
                "POST",
                crate::workspace::workspace_delete_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        crate::workspace::parse_workspace_deletion(value)
    }

    async fn search_workspace(
        &self,
        query: &WorkspaceSearchQuery,
    ) -> Result<WorkspaceSearchResults, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::workspace_search_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_search_results(value)
    }

    async fn workspace_git_status(&self) -> Result<WorkspaceGitStatus, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::workspace_git_status_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_git_status(value)
    }

    async fn workspace_git_diff(&self, staged: bool) -> Result<WorkspaceGitDiff, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::workspace_git_diff_endpoint(&self.config, staged),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_git_diff(value)
    }

    async fn list_notifications(
        &self,
        limit: u32,
        offset: u32,
        unread_only: bool,
    ) -> Result<NotificationListResponse, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::notifications_page_endpoint(&self.config, limit, offset, unread_only),
                RequestAuth::Stored,
            )
            .await?;
        parse_notification_list(value)
    }

    async fn mark_notification_read(
        &self,
        notification_id: &str,
    ) -> Result<NotificationReadResult, ClientError> {
        let body = protocol::notification_action_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::notification_read_endpoint(&self.config, notification_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_notification_read(value)
    }

    async fn mark_all_notifications_read(&self) -> Result<NotificationsReadAllResult, ClientError> {
        let body = protocol::notification_action_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::notifications_read_all_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_notifications_read_all(value)
    }

    async fn delete_notification(
        &self,
        notification_id: &str,
    ) -> Result<NotificationDeleteResult, ClientError> {
        let value = self
            .fetch_json(
                "DELETE",
                protocol::notification_item_endpoint(&self.config, notification_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_notification_delete(value)
    }

    async fn clear_read_notifications(&self) -> Result<NotificationDeleteResult, ClientError> {
        let body = protocol::notification_action_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::notifications_clear_read_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_notification_delete(value)
    }

    async fn clear_all_notifications(&self) -> Result<NotificationDeleteResult, ClientError> {
        let body = protocol::notification_action_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::notifications_clear_all_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_notification_delete(value)
    }

    async fn list_knowledge_bases(
        &self,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> Result<KnowledgeBasePage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_bases_endpoint(&self.config, limit, offset, search),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_base_page(value)
    }

    async fn create_knowledge_base(
        &self,
        request: &CreateKnowledgeBaseRequest,
    ) -> Result<KnowledgeBase, ClientError> {
        let body = protocol::create_knowledge_base_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::knowledge_bases_collection_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_knowledge_base(value)
    }

    async fn get_knowledge_base(&self, kb_id: &str) -> Result<KnowledgeBase, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_base_endpoint(&self.config, kb_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_base(value)
    }

    async fn rename_knowledge_base(
        &self,
        kb_id: &str,
        name: &str,
    ) -> Result<KnowledgeBase, ClientError> {
        let body = protocol::rename_knowledge_base_body(name)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::knowledge_base_endpoint(&self.config, kb_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_knowledge_base(value)
    }

    async fn delete_knowledge_base(&self, kb_id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::knowledge_base_endpoint(&self.config, kb_id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_knowledge_documents(
        &self,
        kb_id: &str,
        limit: u32,
        offset: u32,
        search: Option<&str>,
    ) -> Result<KnowledgeDocumentPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_documents_endpoint(&self.config, kb_id, limit, offset, search),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_document_page(value)
    }

    async fn create_knowledge_document(
        &self,
        kb_id: &str,
        request: &CreateKnowledgeDocumentRequest,
    ) -> Result<KnowledgeDocument, ClientError> {
        let body = protocol::create_knowledge_document_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::knowledge_documents_collection_endpoint(&self.config, kb_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_knowledge_document(value)
    }

    async fn get_knowledge_document(
        &self,
        kb_id: &str,
        doc_id: &str,
    ) -> Result<KnowledgeDocument, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_document_endpoint(&self.config, kb_id, doc_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_document(value)
    }

    async fn update_knowledge_document(
        &self,
        kb_id: &str,
        doc_id: &str,
        update: &UpdateKnowledgeDocumentRequest,
    ) -> Result<KnowledgeDocument, ClientError> {
        let body = protocol::update_knowledge_document_body(update)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::knowledge_document_endpoint(&self.config, kb_id, doc_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_knowledge_document(value)
    }

    async fn delete_knowledge_document(
        &self,
        kb_id: &str,
        doc_id: &str,
    ) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::knowledge_document_endpoint(&self.config, kb_id, doc_id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn search_knowledge(
        &self,
        query: &KnowledgeSearchQuery,
    ) -> Result<KnowledgeSearchPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_search_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_search_page(value)
    }

    async fn ingest_document(
        &self,
        doc_id: &str,
        content: Option<&str>,
        format: Option<&str>,
        filename: Option<&str>,
    ) -> Result<KnowledgeIngestJob, ClientError> {
        let body = protocol::ingest_knowledge_document_body(content, format, filename)?;
        let value = self
            .send_json(
                "POST",
                protocol::knowledge_document_ingest_endpoint(&self.config, doc_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_knowledge_ingest_job(value)
    }

    async fn get_latest_ingest_job(&self, doc_id: &str) -> Result<KnowledgeIngestJob, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_document_ingest_endpoint(&self.config, doc_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_ingest_job(value)
    }

    async fn get_ingest_job(&self, job_id: &str) -> Result<KnowledgeIngestJob, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_ingest_job_endpoint(&self.config, job_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_ingest_job(value)
    }

    async fn list_document_chunks(
        &self,
        doc_id: &str,
        limit: u32,
        offset: u32,
    ) -> Result<KnowledgeChunkPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::knowledge_document_chunks_endpoint(&self.config, doc_id, limit, offset),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_chunk_page(value)
    }

    async fn search_knowledge_chunks(
        &self,
        query: &KnowledgeChunkSearchQuery,
    ) -> Result<KnowledgeChunkSearchPage, ClientError> {
        let body = protocol::search_knowledge_chunks_body(query)?;
        let value = self
            .send_json(
                "POST",
                protocol::knowledge_chunk_search_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_knowledge_chunk_search_page(value)
    }

    async fn list_memories(&self, query: &MemoryQuery) -> Result<MemoryListResponse, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::memories_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_memory_list(value)
    }

    async fn get_memory(&self, id: &str) -> Result<MemoryItem, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::memory_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_memory(value)
    }

    async fn create_memory(
        &self,
        request: &MemoryCreateRequest,
    ) -> Result<MemoryItem, ClientError> {
        let body = protocol::create_memory_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::memories_collection_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_memory(value)
    }

    async fn update_memory(
        &self,
        id: &str,
        request: &MemoryUpdateRequest,
    ) -> Result<MemoryItem, ClientError> {
        let body = protocol::update_memory_body(request)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::memory_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_memory(value)
    }

    async fn delete_memory(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::memory_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn purge_memories(&self, request: &MemoryPurgeRequest) -> Result<u64, ClientError> {
        let body = protocol::purge_memories_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::memories_purge_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_memory_purge(value)
    }

    async fn list_skills(&self, query: &SkillQuery) -> Result<SkillPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::skills_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_skill_page(value)
    }

    async fn create_skill(&self, request: &CreateSkillRequest) -> Result<Skill, ClientError> {
        let body = protocol::create_skill_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::skills_collection_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_skill(value)
    }

    async fn get_skill(&self, id: &str) -> Result<Skill, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::skill_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_skill(value)
    }

    async fn update_skill(
        &self,
        id: &str,
        request: &UpdateSkillRequest,
    ) -> Result<Skill, ClientError> {
        let body = protocol::update_skill_body(request)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::skill_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_skill(value)
    }

    async fn set_skill_enabled(&self, id: &str, enabled: bool) -> Result<Skill, ClientError> {
        let request = UpdateSkillRequest::enabled(enabled);
        let body = protocol::update_skill_body(&request)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::skill_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_skill(value)
    }

    async fn delete_skill(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::skill_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_market_catalog(&self, query: &MarketQuery) -> Result<MarketPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::market_catalog_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_market_page(value)
    }

    async fn install_market_skill(&self, id: &str) -> Result<Skill, ClientError> {
        let body = protocol::install_market_item_body()?;
        let value = self
            .send_json(
                "POST",
                protocol::market_install_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_skill(value)
    }

    async fn list_agents(&self, query: &AgentQuery) -> Result<AgentPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::agents_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_agent_page(value)
    }

    async fn create_agent(
        &self,
        request: &CreateAgentRequest,
    ) -> Result<AgentProfile, ClientError> {
        let body = protocol::create_agent_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::agents_collection_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_agent(value)
    }

    async fn get_agent(&self, id: &str) -> Result<AgentProfile, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::agent_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_agent(value)
    }

    async fn update_agent(
        &self,
        id: &str,
        request: &UpdateAgentRequest,
    ) -> Result<AgentProfile, ClientError> {
        let body = protocol::update_agent_body(request)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::agent_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_agent(value)
    }

    async fn set_agent_enabled(
        &self,
        id: &str,
        enabled: bool,
    ) -> Result<AgentProfile, ClientError> {
        let request = UpdateAgentRequest::enabled(enabled);
        let body = protocol::update_agent_body(&request)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::agent_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_agent(value)
    }

    async fn delete_agent(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::agent_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_admin_users(&self, query: &AdminUserQuery) -> Result<AdminUserPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::admin_users_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_admin_user_page(value)
    }

    async fn change_admin_user_role(
        &self,
        user_id: &str,
        role: &str,
    ) -> Result<AdminUser, ClientError> {
        let body = protocol::change_admin_role_body(role)?;
        let value = self
            .send_json(
                "PATCH",
                protocol::admin_user_endpoint(&self.config, user_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        protocol::parse_admin_user(value)
    }

    async fn list_admin_audit(&self, query: &AuditQuery) -> Result<AuditPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::admin_audit_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_admin_audit_page(value)
    }

    async fn list_devices(&self) -> Result<DeviceList, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::devices_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_device_list(value)
    }

    async fn revoke_device(&self, device_id: &str) -> Result<RevokeDeviceResult, ClientError> {
        protocol::ensure_device_id(device_id)?;
        let value = self
            .fetch_json(
                "DELETE",
                protocol::device_endpoint(&self.config, device_id),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_revoke_device_result(value)
    }

    async fn list_api_keys(&self) -> Result<Vec<ApiKey>, ClientError> {
        let value = self
            .fetch_json("GET", api_keys_endpoint(&self.config), RequestAuth::Stored)
            .await?;
        parse_api_key_list(value)
    }

    async fn create_api_key(
        &self,
        name: &str,
        scopes: &[String],
    ) -> Result<CreatedApiKey, ClientError> {
        let body = create_api_key_body(name, scopes)?;
        let value = self
            .send_json(
                "POST",
                api_keys_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_created_api_key(value)
    }

    async fn get_api_key(&self, id: &str) -> Result<ApiKey, ClientError> {
        ensure_api_key_id(id)?;
        let value = self
            .fetch_json(
                "GET",
                api_key_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_api_key(value)
    }

    async fn revoke_api_key(&self, id: &str) -> Result<ApiKey, ClientError> {
        ensure_api_key_id(id)?;
        let value = self
            .fetch_json(
                "DELETE",
                api_key_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_revoked_api_key(value)
    }

    async fn get_runtime_settings(
        &self,
    ) -> Result<crate::runtime_settings::RuntimeSettingsView, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                runtime_settings::runtime_settings_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        runtime_settings::parse_runtime_settings(value)
    }

    async fn update_runtime_setting(
        &self,
        key: &str,
        value: Value,
        expected_revision: u64,
    ) -> Result<crate::runtime_settings::RuntimeSettingView, ClientError> {
        if key.trim().is_empty() {
            return Err(ClientError::Config(
                "runtime setting key must not be empty".to_owned(),
            ));
        }
        let body = runtime_settings::update_runtime_setting_body(value, expected_revision)?;
        let value = self
            .send_json(
                "PUT",
                runtime_settings::runtime_setting_endpoint(&self.config, key),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        runtime_settings::parse_runtime_setting(value)
    }

    async fn run_agent(&self, id: &str, message: &str) -> Result<AgentRunResult, ClientError> {
        let body = protocol::run_agent_body(message)?;
        let value = self
            .send_json_with_timeout(
                "POST",
                protocol::agent_run_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
                self.config.turn_timeout(),
            )
            .await?;
        parse_agent_run_result(value)
    }

    async fn list_media(&self, query: &MediaQuery) -> Result<MediaPage, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::list_media_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_media_page(value)
    }

    async fn get_media(&self, id: &str) -> Result<MediaAsset, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::media_item_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_media_asset(value)
    }

    async fn get_media_content(&self, id: &str) -> Result<MediaContent, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::media_content_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_media_content(value)
    }

    async fn upload_media(&self, request: &UploadMediaRequest) -> Result<MediaAsset, ClientError> {
        let body = media_library::upload_media_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::media_collection_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_media_asset(value)
    }

    async fn delete_media(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::media_item_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_folders(&self) -> Result<Vec<MediaFolder>, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::folders_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_folders(value)
    }

    async fn create_folder(
        &self,
        name: &str,
        parent_id: Option<&str>,
    ) -> Result<MediaFolder, ClientError> {
        let body = media_library::create_folder_body(name, parent_id)?;
        let value = self
            .send_json(
                "POST",
                media_library::folders_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        media_library::parse_folder(value)
    }

    async fn update_folder(
        &self,
        id: &str,
        update: &MediaFolderUpdate,
    ) -> Result<MediaFolder, ClientError> {
        let body = media_library::update_folder_body(update)?;
        let value = self
            .send_json(
                "PUT",
                media_library::folder_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        media_library::parse_folder(value)
    }

    async fn delete_folder(
        &self,
        id: &str,
        cascade: bool,
    ) -> Result<MediaFolderDeleted, ClientError> {
        let mut url = media_library::folder_endpoint(&self.config, id);
        if cascade {
            url.query_pairs_mut().append_pair("cascade", "1");
        }
        let value = self.fetch_json("DELETE", url, RequestAuth::Stored).await?;
        media_library::parse_folder_deleted(value)
    }

    async fn list_tags(&self) -> Result<Vec<MediaTag>, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::tags_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_tags(value)
    }

    async fn create_tag(&self, name: &str) -> Result<MediaTag, ClientError> {
        let body = media_library::tag_name_body(name)?;
        let value = self
            .send_json(
                "POST",
                media_library::tags_endpoint(&self.config),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        media_library::parse_tag(value)
    }

    async fn update_tag(&self, id: &str, name: &str) -> Result<MediaTag, ClientError> {
        let body = media_library::tag_name_body(name)?;
        let value = self
            .send_json(
                "PUT",
                media_library::tag_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        media_library::parse_tag(value)
    }

    async fn delete_tag(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            media_library::tag_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn get_media_tags(&self, id: &str) -> Result<Vec<MediaTag>, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::media_tags_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_tags(value)
    }

    async fn set_media_tags(
        &self,
        id: &str,
        tags: &[String],
        mode: MediaTagMode,
    ) -> Result<Vec<MediaTag>, ClientError> {
        let body = media_library::set_media_tags_body(tags, mode)?;
        let value = self
            .send_json(
                "POST",
                media_library::media_tags_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        media_library::parse_tags(value)
    }

    async fn get_media_properties(&self, id: &str) -> Result<MediaProperties, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::media_properties_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_properties(value)
    }

    async fn download_media(&self, id: &str) -> Result<MediaContent, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::media_download_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_media_content(value)
    }

    async fn move_media(
        &self,
        id: &str,
        folder_id: Option<&str>,
    ) -> Result<MediaAsset, ClientError> {
        let body = media_library::move_media_body(folder_id)?;
        let value = self
            .send_json(
                "POST",
                media_library::media_move_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_media_asset(value)
    }

    async fn copy_media(
        &self,
        id: &str,
        folder_id: Option<&str>,
        conflict: MediaCopyConflict,
    ) -> Result<MediaAsset, ClientError> {
        let body = media_library::copy_media_body(folder_id, conflict)?;
        let value = self
            .send_json(
                "POST",
                media_library::media_copy_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_media_asset(value)
    }

    async fn create_share(
        &self,
        id: &str,
        ttl_seconds: Option<u64>,
    ) -> Result<MediaShareCreated, ClientError> {
        let body = media_library::create_share_body(ttl_seconds)?;
        let value = self
            .send_json(
                "POST",
                media_library::media_shares_endpoint(&self.config, id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        media_library::parse_share_created(value)
    }

    async fn list_shares(&self) -> Result<Vec<MediaShare>, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                media_library::shares_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_shares(value)
    }

    async fn revoke_share(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            media_library::share_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn get_media_thumbnail(&self, id: &str) -> Result<Vec<u8>, ClientError> {
        self.fetch_bytes(
            "GET",
            media_library::media_thumbnail_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn upload_attachment(
        &self,
        session_id: &str,
        request: &UploadAttachmentRequest,
    ) -> Result<Attachment, ClientError> {
        let body = protocol::upload_attachment_body(request)?;
        let value = self
            .send_json(
                "POST",
                protocol::attachments_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        protocol::parse_attachment(value, session_id)
    }

    async fn list_session_attachments(
        &self,
        session_id: &str,
    ) -> Result<AttachmentList, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::attachments_endpoint(&self.config, session_id),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_attachment_list(value, session_id)
    }

    async fn get_attachment(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<Attachment, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::attachment_endpoint(&self.config, session_id, attachment_id),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_attachment(value, session_id)
    }

    async fn get_attachment_content(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<Vec<u8>, ClientError> {
        self.fetch_bytes(
            "GET",
            protocol::attachment_content_endpoint(&self.config, session_id, attachment_id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn delete_attachment(
        &self,
        session_id: &str,
        attachment_id: &str,
    ) -> Result<(), ClientError> {
        self.send_no_content(
            "DELETE",
            protocol::attachment_endpoint(&self.config, session_id, attachment_id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn send_message_with_attachments(
        &self,
        session_id: &str,
        content: &str,
        attachment_ids: &[String],
    ) -> Result<MessageSummary, ClientError> {
        let body = protocol::send_message_with_attachments_body(content, attachment_ids)?;
        let value = self
            .send_json(
                "POST",
                protocol::messages_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_message(value)
    }

    async fn run_turn_with_attachments(
        &self,
        session_id: &str,
        attachment_ids: &[String],
    ) -> Result<TurnResult, ClientError> {
        let body = protocol::run_turn_with_attachments_body(attachment_ids)?;
        let value = self
            .send_json_with_timeout(
                "POST",
                protocol::turns_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
                self.config.turn_timeout(),
            )
            .await?;
        parse_turn_result(value)
    }

    async fn list_messages(&self, session_id: &str) -> Result<MessageListResponse, ClientError> {
        let value = self
            .fetch_json(
                "GET",
                protocol::messages_endpoint(&self.config, session_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_message_list(value)
    }

    async fn send_message(
        &self,
        session_id: &str,
        content: &str,
    ) -> Result<MessageSummary, ClientError> {
        let body = protocol::send_message_body(content)?;
        let value = self
            .send_json(
                "POST",
                protocol::messages_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
            )
            .await?;
        parse_message(value)
    }

    async fn run_turn(&self, session_id: &str) -> Result<TurnResult, ClientError> {
        let body = protocol::run_turn_body()?;
        let value = self
            .send_json_with_timeout(
                "POST",
                protocol::turns_endpoint(&self.config, session_id),
                RequestAuth::Stored,
                body,
                &[],
                self.config.turn_timeout(),
            )
            .await?;
        parse_turn_result(value)
    }

    async fn cancel_turn(&self, session_id: &str) -> Result<(), ClientError> {
        let body = protocol::cancel_turn_body()?;
        self.post_json_ignoring_response(
            protocol::cancel_turn_endpoint(&self.config, session_id),
            body,
        )
        .await
    }

    async fn respond_approval(
        &self,
        session_id: &str,
        tool_call_id: &str,
        decision: &str,
        arguments: Option<serde_json::Value>,
        reason: Option<&str>,
    ) -> Result<(), ClientError> {
        let body = protocol::respond_approval_body(decision, arguments.as_ref(), reason)?;
        self.post_json_ignoring_response(
            protocol::approval_endpoint(&self.config, session_id, tool_call_id),
            body,
        )
        .await
    }

    async fn subscribe_events(&self) -> Result<EventStream, ClientError> {
        let connection = open_event_stream(self, None, None).await?;
        Ok(event_stream(self.clone(), connection, None))
    }

    async fn subscribe_events_for_session(
        &self,
        session_id: &str,
    ) -> Result<EventStream, ClientError> {
        let connection = open_event_stream(self, Some(session_id), None).await?;
        Ok(event_stream(
            self.clone(),
            connection,
            Some(session_id.to_owned()),
        ))
    }

    fn is_authenticated(&self) -> bool {
        self.auth.is_authenticated()
    }
}

/// The global `fetch` function, if this environment exposes one.
fn browser_fetch(window: &Window) -> Result<Function, ClientError> {
    match Reflect::get(window.as_ref(), &JsValue::from_str("fetch")) {
        Ok(fetch) if fetch.is_function() => Ok(fetch.unchecked_into()),
        _ => Err(ClientError::Unsupported(
            "browser fetch API is unavailable in this environment".to_owned(),
        )),
    }
}

/// The browser window, if this environment exposes a usable Fetch API.
fn browser_window() -> Result<Window, ClientError> {
    let Some(window) = web_sys::window() else {
        return Err(ClientError::Unsupported(
            "browser window is unavailable in this environment".to_owned(),
        ));
    };
    browser_fetch(&window)?;
    Ok(window)
}

/// The secrets (session token and caller-provided values such as a password) that must
/// never appear in a transport error message.
fn collect_secrets<'a>(token: Option<&'a Token>, extra: &[&'a str]) -> Vec<&'a str> {
    let mut secrets = Vec::new();
    if let Some(token) = token {
        secrets.push(token.as_str());
    }
    for secret in extra {
        if !secret.is_empty() {
            secrets.push(secret);
        }
    }
    secrets
}

/// Build the request headers. The token is only ever placed in `authorization`.
fn request_headers(
    accept: &str,
    token: Option<&Token>,
    json_body: bool,
    extra: &[(&str, &str)],
) -> Result<Headers, ClientError> {
    let headers = Headers::new().map_err(|_| {
        ClientError::Unsupported(
            "browser Headers API is unavailable in this environment".to_owned(),
        )
    })?;
    headers
        .set("accept", accept)
        .map_err(|_| header_build_error())?;
    if json_body {
        headers
            .set("content-type", "application/json")
            .map_err(|_| header_build_error())?;
    }
    if let Some(token) = token {
        headers
            .set("authorization", &token.bearer_value())
            .map_err(|_| {
                ClientError::InvalidResponse(
                    "stored session token cannot be sent as a bearer header".to_owned(),
                )
            })?;
    }
    for (name, value) in extra {
        headers.set(name, value).map_err(|_| header_build_error())?;
    }
    Ok(headers)
}

fn header_build_error() -> ClientError {
    ClientError::Config("failed to build browser HTTP headers".to_owned())
}

/// Build a `Request` with no ambient credentials, no cache, no automatic redirects, and
/// CORS mode so cross-origin responses are only exposed after an explicit CORS grant.
fn build_request(
    method: &str,
    url: &str,
    headers: Headers,
    body: Option<&[u8]>,
    signal: &AbortSignal,
) -> Result<Request, ClientError> {
    let headers_value: JsValue = headers.into();
    let init = RequestInit::new();
    init.set_method(method);
    init.set_mode(RequestMode::Cors);
    init.set_credentials(RequestCredentials::Omit);
    init.set_cache(RequestCache::NoStore);
    init.set_redirect(RequestRedirect::Manual);
    init.set_headers(&headers_value);
    init.set_signal(Some(signal));
    if let Some(bytes) = body {
        let array = Uint8Array::from(bytes);
        let body_value: JsValue = array.into();
        init.set_body(&body_value);
    }
    Request::new_with_str_and_init(url, &init)
        .map_err(|_| ClientError::Config("failed to build a browser HTTP request".to_owned()))
}

/// Timers are millisecond-based and bounded to a signed 32-bit delay.
fn timer_millis(duration: Duration) -> i32 {
    i32::try_from(duration.as_millis()).unwrap_or(i32::MAX)
}

/// An armed `setTimeout` that aborts the in-flight fetch and records that it fired.
struct TimeoutGuard {
    window: Window,
    handle: Option<i32>,
    closure: Option<Closure<dyn FnMut()>>,
    fired: Rc<Cell<bool>>,
}

impl TimeoutGuard {
    fn arm(
        window: &Window,
        controller: &AbortController,
        timeout: Duration,
    ) -> Result<Self, ClientError> {
        let fired = Rc::new(Cell::new(false));
        let flag = Rc::clone(&fired);
        let controller = controller.clone();
        let closure = Closure::<dyn FnMut()>::new(move || {
            flag.set(true);
            controller.abort();
        });
        let handle = window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                closure.as_ref().unchecked_ref(),
                timer_millis(timeout),
            )
            .map_err(|_| {
                ClientError::Config("failed to arm the browser request timeout".to_owned())
            })?;
        Ok(Self {
            window: window.clone(),
            handle: Some(handle),
            closure: Some(closure),
            fired,
        })
    }

    fn timed_out(&self) -> bool {
        self.fired.get()
    }

    fn disarm(&mut self) {
        if let Some(handle) = self.handle.take() {
            self.window.clear_timeout_with_handle(handle);
        }
        self.closure = None;
    }
}

impl Drop for TimeoutGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// A fetch in flight. Dropping it aborts the controller, which also cancels a response
/// body that is still being read.
struct PendingFetch {
    controller: AbortController,
    timeout_guard: Option<TimeoutGuard>,
    timeout: Duration,
}

impl PendingFetch {
    fn timed_out(&self) -> bool {
        self.timeout_guard
            .as_ref()
            .is_some_and(TimeoutGuard::timed_out)
    }

    /// Stop the total timeout while keeping the abort handle (used once SSE headers arrive).
    fn disarm_timeout(&mut self) {
        self.timeout_guard = None;
    }

    /// Arm a timeout that aborts the active fetch if no SSE bytes arrive in time.
    fn arm_timeout(&mut self, window: &Window, timeout: Duration) -> Result<(), ClientError> {
        self.timeout_guard = None;
        let guard = TimeoutGuard::arm(window, &self.controller, timeout)?;
        self.timeout = timeout;
        self.timeout_guard = Some(guard);
        Ok(())
    }
}

impl Drop for PendingFetch {
    fn drop(&mut self) {
        self.controller.abort();
    }
}

/// Start a fetch and arm the total timeout before the first network tick.
async fn start_fetch(
    window: &Window,
    method: &str,
    url: &str,
    headers: Headers,
    body: Option<&[u8]>,
    timeout: Duration,
    secrets: &[&str],
) -> Result<(Response, PendingFetch), ClientError> {
    let controller = AbortController::new().map_err(|_| {
        ClientError::Unsupported(
            "browser AbortController is unavailable in this environment".to_owned(),
        )
    })?;
    let request = build_request(method, url, headers, body, &controller.signal())?;
    let timeout_guard = TimeoutGuard::arm(window, &controller, timeout)?;
    let pending = PendingFetch {
        controller,
        timeout_guard: Some(timeout_guard),
        timeout,
    };
    // Call `fetch` dynamically so a synchronous exception (for example from a non-standard
    // fetch shim) becomes a classified error instead of escaping the wasm-bindgen boundary.
    let fetch = browser_fetch(window)?;
    let promise = match fetch.call1(window.as_ref(), request.as_ref()) {
        Ok(value) => value.unchecked_into::<Promise>(),
        Err(error) => {
            let timed_out = pending.timed_out();
            return Err(fetch_rejection(&error, timed_out, timeout, secrets));
        }
    };
    match JsFuture::from(promise).await {
        Ok(value) => {
            let response: Response = value.unchecked_into();
            Ok((response, pending))
        }
        Err(error) => {
            let timed_out = pending.timed_out();
            Err(fetch_rejection(&error, timed_out, timeout, secrets))
        }
    }
}

/// Reject opaque, redirected, or otherwise unreadable responses before looking at status.
fn check_response(response: &Response) -> Result<(), ClientError> {
    match response.type_() {
        ResponseType::Basic | ResponseType::Cors => {}
        ResponseType::Opaqueredirect => {
            return Err(ClientError::InvalidResponse(
                "gateway returned a redirect; redirects are not followed".to_owned(),
            ));
        }
        ResponseType::Opaque => {
            return Err(ClientError::InvalidResponse(
                "gateway response is opaque; CORS does not expose it to this origin".to_owned(),
            ));
        }
        _ => {
            return Err(ClientError::InvalidResponse(
                "gateway response is not a readable basic or CORS response".to_owned(),
            ));
        }
    }
    if response.redirected() {
        return Err(ClientError::InvalidResponse(
            "gateway redirected the request; redirects are not followed".to_owned(),
        ));
    }
    Ok(())
}

fn js_error_text(error: &JsValue) -> String {
    Reflect::get(error, &JsValue::from_str("message"))
        .ok()
        .and_then(|value| value.as_string())
        .or_else(|| error.as_string())
        .unwrap_or_default()
}

fn transport_from_js(
    error: &JsValue,
    kind: TransportErrorKind,
    context: &str,
    secrets: &[&str],
) -> ClientError {
    let detail = protocol::sanitize_server_message(&js_error_text(error), secrets);
    let message = if detail.is_empty() {
        context.to_owned()
    } else {
        format!("{context}: {detail}")
    };
    ClientError::Transport { kind, message }
}

/// Fetch rejections cover connection failures, CORS rejections, and blocked requests; the
/// browser intentionally does not expose which one happened. Timeouts are identified by
/// the timer flag instead of by the rejection's error name.
fn fetch_rejection(
    error: &JsValue,
    timed_out: bool,
    timeout: Duration,
    secrets: &[&str],
) -> ClientError {
    if timed_out {
        return ClientError::Transport {
            kind: TransportErrorKind::Timeout,
            message: format!("browser request timed out after {} ms", timeout.as_millis()),
        };
    }
    transport_from_js(
        error,
        TransportErrorKind::Connect,
        "browser fetch failed (network error, CORS rejection, or blocked request)",
        secrets,
    )
}

fn body_read_error(error: &JsValue, pending: &PendingFetch, secrets: &[&str]) -> ClientError {
    if pending.timed_out() {
        return ClientError::Transport {
            kind: TransportErrorKind::Timeout,
            message: format!(
                "browser request timed out after {} ms",
                pending.timeout.as_millis()
            ),
        };
    }
    transport_from_js(
        error,
        TransportErrorKind::Body,
        "reading the browser response body failed",
        secrets,
    )
}

/// Read a finite response body incrementally, enforcing `Content-Length` and actual bytes.
async fn read_body_limited(
    response: &Response,
    limit: usize,
    pending: &PendingFetch,
    secrets: &[&str],
) -> Result<Vec<u8>, ClientError> {
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    let declared = response
        .headers()
        .get("content-length")
        .ok()
        .flatten()
        .and_then(|value| value.trim().parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit_u64) {
        return Err(ClientError::ResponseTooLarge { limit });
    }
    let Some(stream) = response.body() else {
        if matches!(response.status(), 204 | 205 | 304) {
            return Ok(Vec::new());
        }
        return Err(ClientError::Unsupported(
            "this browser does not expose a readable fetch body stream".to_owned(),
        ));
    };
    let reader: ReadableStreamDefaultReader = stream.get_reader().unchecked_into();
    let mut body = Vec::new();
    loop {
        let promise = reader.read();
        let value = match JsFuture::from(promise).await {
            Ok(value) => value,
            Err(error) => return Err(body_read_error(&error, pending, secrets)),
        };
        let chunk: ReadableStreamReadResult = value.unchecked_into();
        if chunk.get_done().unwrap_or(false) {
            return Ok(body);
        }
        let value = chunk.get_value();
        if value.is_null() || value.is_undefined() {
            continue;
        }
        let bytes = Uint8Array::new(&value).to_vec();
        if body.len().saturating_add(bytes.len()) > limit {
            return Err(ClientError::ResponseTooLarge { limit });
        }
        body.extend_from_slice(&bytes);
    }
}

/// One open `text/event-stream` response and its incremental parser.
struct BrowserEventConnection {
    reader: ReadableStreamDefaultReader,
    parser: SseParser,
    /// Disarmed timeout guard kept for its abort handle: dropping it closes the fetch.
    pending: PendingFetch,
}

impl BrowserEventConnection {
    async fn next_event(
        &mut self,
        max_bytes: usize,
        idle_timeout: Duration,
    ) -> Result<Option<SseEvent>, ClientError> {
        loop {
            if let Some(event) = self.parser.pop_event() {
                return Ok(Some(event));
            }
            let window = browser_window()?;
            self.pending.arm_timeout(&window, idle_timeout)?;
            let promise = self.reader.read();
            let value = match JsFuture::from(promise).await {
                Ok(value) => value,
                Err(error) => {
                    let timed_out = self.pending.timed_out();
                    self.pending.disarm_timeout();
                    if timed_out {
                        return Err(sse_idle_timeout_error(idle_timeout));
                    }
                    return Err(body_read_error(&error, &self.pending, &[]));
                }
            };
            let timed_out = self.pending.timed_out();
            self.pending.disarm_timeout();
            if timed_out {
                return Err(sse_idle_timeout_error(idle_timeout));
            }
            let chunk: ReadableStreamReadResult = value.unchecked_into();
            if chunk.get_done().unwrap_or(false) {
                return Ok(None);
            }
            let value = chunk.get_value();
            if value.is_null() || value.is_undefined() {
                continue;
            }
            let bytes = Uint8Array::new(&value).to_vec();
            self.parser.feed(&bytes, max_bytes)?;
        }
    }

    fn last_event_id(&self) -> Option<&str> {
        self.parser.last_event_id()
    }

    fn retry_delay(&self) -> Option<Duration> {
        self.parser.retry_delay()
    }
}

/// Open `GET /v1/events` (or `/v1/events?session_id=...`), validating the status and content
/// type before returning.
///
/// A held token is sent as `Authorization: Bearer`; `Last-Event-ID` is added on reconnects.
/// A 401 clears the token used for this attempt and maps to [`ClientError::Unauthenticated`].
async fn open_event_stream(
    client: &HttpChironClient,
    session_id: Option<&str>,
    last_event_id: Option<&str>,
) -> Result<BrowserEventConnection, ClientError> {
    let window = browser_window()?;
    let config = client.config_ref();
    let token = client.auth.token();
    let mut extra: Vec<(&str, &str)> = vec![("cache-control", "no-cache")];
    if let Some(last_event_id) = last_event_id {
        protocol::validate_last_event_id(last_event_id)?;
        extra.push((LAST_EVENT_ID_HEADER, last_event_id));
    }
    let headers = request_headers(EVENT_STREAM_MIME, token.as_ref(), false, &extra)?;
    let mut secrets: Vec<&str> = Vec::new();
    if let Some(token) = token.as_ref() {
        secrets.push(token.as_str());
    }

    // Bound the handshake (fetch + response headers); the stream itself may stay open.
    let timeout = config.request_timeout();
    let url = match session_id {
        Some(session_id) => protocol::events_for_session_endpoint(config, session_id),
        None => protocol::events_endpoint(config),
    };
    let (response, mut pending) = start_fetch(
        &window,
        "GET",
        url.as_str(),
        headers,
        None,
        timeout,
        &secrets,
    )
    .await?;
    check_response(&response)?;
    if !(200..300).contains(&response.status()) {
        let limit = config.max_error_bytes();
        let error_body = read_body_limited(&response, limit, &pending, &secrets)
            .await
            .ok();
        return Err(client.auth.map_http_error(
            response.status(),
            error_body.as_deref(),
            token.as_ref(),
            &[],
        ));
    }
    let mime = response
        .headers()
        .get("content-type")
        .ok()
        .flatten()
        .unwrap_or_default();
    let mime = mime.split(';').next().map(str::trim).unwrap_or("");
    if !mime.eq_ignore_ascii_case(EVENT_STREAM_MIME) {
        return Err(ClientError::InvalidResponse(
            "event stream response is not `text/event-stream`".to_owned(),
        ));
    }
    let Some(stream) = response.body() else {
        return Err(ClientError::Unsupported(
            "this browser does not expose a readable fetch body stream for SSE".to_owned(),
        ));
    };
    let reader: ReadableStreamDefaultReader = stream.get_reader().unchecked_into();
    pending.disarm_timeout();
    Ok(BrowserEventConnection {
        reader,
        parser: SseParser::new(),
        pending,
    })
}

/// Wait before a reconnect using the browser timer queue.
async fn wait_before_reconnect(delay: Duration) -> Result<(), ClientError> {
    let window = browser_window()?;
    let millis = timer_millis(delay);
    let promise = Promise::new(&mut |resolve, _reject| {
        let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, millis);
    });
    JsFuture::from(promise)
        .await
        .map(|_| ())
        .map_err(|_| ClientError::Transport {
            kind: TransportErrorKind::Request,
            message: "failed to schedule the SSE reconnect delay".to_owned(),
        })
}

struct SseState {
    client: HttpChironClient,
    policy: ClientTransportPolicy,
    connection: Option<BrowserEventConnection>,
    session_id: Option<String>,
    last_event_id: Option<String>,
    server_retry: Option<Duration>,
    reconnect_attempts: u32,
    last_reconnect_error: Option<ClientError>,
    jitter_seed: u64,
    finished: bool,
}

/// Whether a stream error may be retried by reconnecting with `Last-Event-ID`.
///
/// Authentication, authorization, malformed responses, and size violations are terminal.
/// Transport failures and retryable HTTP statuses (429 and 5xx) are transient.
fn is_retryable_stream_error(error: &ClientError) -> bool {
    match error {
        ClientError::Transport { .. } => true,
        ClientError::HttpStatus { status, .. } => *status == 429 || *status >= 500,
        _ => false,
    }
}

/// Wrap an already-open connection in a stream that reconnects after a clean EOF or a
/// transient read/reconnect failure.
///
/// Reconnect attempts use bounded exponential backoff with jitter. The attempt counter
/// resets only after a real event is delivered; repeated empty connections eventually stop
/// with the last error. Authentication and protocol errors remain terminal. Dropping the
/// stream aborts the active fetch.
fn event_stream(
    client: HttpChironClient,
    connection: BrowserEventConnection,
    session_id: Option<String>,
) -> EventStream {
    let policy = client.config_ref().policy().clone();
    let state = SseState {
        client,
        policy,
        connection: Some(connection),
        session_id,
        last_event_id: None,
        server_retry: None,
        reconnect_attempts: 0,
        last_reconnect_error: None,
        jitter_seed: sse_jitter_seed(),
        finished: false,
    };
    Box::pin(stream::unfold(state, |mut state| async move {
        let item = next_event(&mut state).await?;
        Some((item, state))
    }))
}

async fn reconnect(state: &mut SseState) -> Option<Result<SseEvent, ClientError>> {
    loop {
        if state.reconnect_attempts >= state.policy.sse_reconnect_max_attempts() {
            state.finished = true;
            let error =
                state
                    .last_reconnect_error
                    .take()
                    .unwrap_or_else(|| ClientError::Transport {
                        kind: TransportErrorKind::Request,
                        message: "event stream reconnect attempts exhausted".to_owned(),
                    });
            return Some(Err(error));
        }
        let base = sse_reconnect_base(
            state.server_retry,
            state.policy.sse_reconnect_delay(),
            state.policy.sse_reconnect_max_delay(),
        );
        let delay = sse_backoff_delay(
            base,
            state.policy.sse_reconnect_max_delay(),
            state.reconnect_attempts,
            state.jitter_seed,
        );
        if let Err(error) = wait_before_reconnect(delay).await {
            state.finished = true;
            return Some(Err(error));
        }
        state.reconnect_attempts = state.reconnect_attempts.saturating_add(1);
        match open_event_stream(
            &state.client,
            state.session_id.as_deref(),
            state.last_event_id.as_deref(),
        )
        .await
        {
            Ok(connection) => {
                state.connection = Some(connection);
                return None;
            }
            Err(error) => {
                if !is_retryable_stream_error(&error) {
                    state.finished = true;
                    return Some(Err(error));
                }
                state.last_reconnect_error = Some(error);
            }
        }
    }
}

async fn next_event(state: &mut SseState) -> Option<Result<SseEvent, ClientError>> {
    loop {
        if state.finished {
            return None;
        }
        if let Some(connection) = state.connection.as_mut() {
            let max_bytes = state.policy.max_sse_event_bytes();
            let idle_timeout = state.policy.sse_idle_timeout();
            let step = connection.next_event(max_bytes, idle_timeout).await;
            state.server_retry = connection.retry_delay().or(state.server_retry);
            match step {
                Ok(Some(event)) => {
                    if let Some(id) = &event.id {
                        state.last_event_id = Some(id.clone());
                    }
                    state.reconnect_attempts = 0;
                    state.last_reconnect_error = None;
                    return Some(Ok(event));
                }
                Ok(None) => {
                    if let Some(connection) = state.connection.take() {
                        if let Some(retry) = connection.retry_delay() {
                            state.server_retry = Some(retry);
                        }
                        if let Some(id) = connection.last_event_id() {
                            state.last_event_id = Some(id.to_owned());
                        }
                    }
                    if let Some(outcome) = reconnect(state).await {
                        return Some(outcome);
                    }
                }
                Err(error) => {
                    state.connection = None;
                    if !is_retryable_stream_error(&error) {
                        state.finished = true;
                        return Some(Err(error));
                    }
                    state.last_reconnect_error = Some(error);
                    if let Some(outcome) = reconnect(state).await {
                        return Some(outcome);
                    }
                }
            }
        } else if let Some(outcome) = reconnect(state).await {
            return Some(outcome);
        }
    }
}
