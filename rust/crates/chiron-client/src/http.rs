//! Native HTTP transport for [`ChironClient`].
//!
//! Wire format, auth state, error redaction, and response parsing live in
//! [`crate::protocol`] so the browser transport shares them exactly.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use chiron_contract::{AuthUser, CreateSessionRequest, SessionListResponse, SessionSummary};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, Method, Response};
use serde_json::Value;
use url::Url;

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
use crate::config::ClientConfig;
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
    self, AuthState, RequestAuth, Token, parse_agent, parse_agent_page, parse_agent_run_result,
    parse_auth_payload, parse_json_body, parse_knowledge_base, parse_knowledge_base_page,
    parse_knowledge_chunk_page, parse_knowledge_chunk_search_page, parse_knowledge_document,
    parse_knowledge_document_page, parse_knowledge_ingest_job, parse_knowledge_search_page,
    parse_market_page, parse_media_asset, parse_media_content, parse_media_page, parse_memory,
    parse_memory_list, parse_memory_purge, parse_message, parse_message_list, parse_model_probe,
    parse_models, parse_notification_delete, parse_notification_list, parse_notification_read,
    parse_notifications_read_all, parse_preferences, parse_provider_list, parse_provider_record,
    parse_session, parse_session_list, parse_skill, parse_skill_page, parse_turn_result,
    parse_usage, parse_workspace_file, parse_workspace_git_diff, parse_workspace_git_status,
    parse_workspace_search_results, parse_workspace_tree, sanitize_server_message,
};
use crate::runtime_settings;
use crate::skills::{CreateSkillRequest, Skill, SkillPage, SkillQuery, UpdateSkillRequest};
use crate::two_factor::{
    TwoFactorRecoveryCodes, TwoFactorSetup, TwoFactorStatus, enable_body, parse_recovery_codes,
    parse_setup, parse_status, password_confirm_body,
};
use crate::workspace::{
    WorkspaceDeletion, WorkspaceEntry, WorkspaceFile, WorkspaceGitDiff, WorkspaceGitStatus,
    WorkspaceRename, WorkspaceSearchQuery, WorkspaceSearchResults, WorkspaceTree,
};

/// Native HTTP transport implementing [`ChironClient`] with `reqwest`.
///
/// The client owns an in-memory bearer token, adds it only as an `Authorization` header,
/// never places it in URLs, and redacts it from `Debug` output. Redirects are not followed
/// (a 3xx response is surfaced as [`ClientError::HttpStatus`]), and system proxy settings
/// are ignored so the bearer token is only sent to the configured gateway.
///
/// Clones share the same session state.
#[derive(Clone)]
pub struct HttpChironClient {
    http: Client,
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
    /// Build a native HTTP client for `config`.
    ///
    /// Returns [`ClientError::Config`] if the underlying TLS/HTTP transport cannot be
    /// initialized. No network connection is opened until a method is called.
    pub fn new(config: ClientConfig) -> Result<Self, ClientError> {
        Self::new_with_persistence(config, None)
    }

    /// Build a native HTTP client with optional encrypted token persistence.
    ///
    /// When supplied, a previously saved token is restored before the first request and
    /// newly issued tokens are written through the store. A 401 and logout clear it.
    pub fn new_with_persistence(
        config: ClientConfig,
        persistence: Option<std::sync::Arc<dyn crate::TokenPersistence>>,
    ) -> Result<Self, ClientError> {
        let auth = AuthState::with_persistence(persistence)?;
        let http = Client::builder()
            .user_agent(concat!("chiron-client/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(config.connect_timeout())
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|error| {
                ClientError::Config(format!(
                    "failed to initialize HTTP transport: {}",
                    error.without_url()
                ))
            })?;
        Ok(Self { http, config, auth })
    }

    /// The configuration this client was created with.
    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    pub(crate) fn config_ref(&self) -> &ClientConfig {
        &self.config
    }

    pub(crate) fn http_ref(&self) -> &Client {
        &self.http
    }

    pub(crate) fn auth_token(&self) -> Option<Token> {
        self.auth.token()
    }

    async fn execute(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
        body: Option<Vec<u8>>,
        extra_secrets: &[&str],
        timeout: Duration,
    ) -> Result<Response, ClientError> {
        let login = matches!(auth, RequestAuth::Login);
        let mut builder = self
            .http
            .request(method, url)
            .timeout(timeout)
            .header(ACCEPT, "application/json");
        let used_token = auth.resolve(&self.auth)?;
        if let Some(token) = &used_token {
            let value = HeaderValue::from_str(&token.bearer_value()).map_err(|_| {
                ClientError::InvalidResponse(
                    "stored session token cannot be sent as a bearer header".to_owned(),
                )
            })?;
            builder = builder.header(AUTHORIZATION, value);
        }
        if let Some(body) = body {
            builder = builder.header(CONTENT_TYPE, "application/json").body(body);
        }

        let response = builder.send().await.map_err(map_transport_error)?;
        if response.status().is_success() {
            Ok(response)
        } else if login {
            Err(self.map_login_http_error(response, extra_secrets).await)
        } else {
            Err(self
                .map_http_error(response, used_token.as_ref(), extra_secrets)
                .await)
        }
    }

    async fn send_json(
        &self,
        method: Method,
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
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
        body: Vec<u8>,
        extra_secrets: &[&str],
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        let response = self
            .execute(method, url, auth, Some(body), extra_secrets, timeout)
            .await?;
        self.read_json(response).await
    }

    async fn fetch_json(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<Value, ClientError> {
        let response = self
            .execute(method, url, auth, None, &[], self.config.request_timeout())
            .await?;
        self.read_json(response).await
    }

    async fn send_no_content(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<(), ClientError> {
        let _response = self
            .execute(method, url, auth, None, &[], self.config.request_timeout())
            .await?;
        Ok(())
    }

    /// Send a JSON body and accept any 2xx response without reading or interpreting it.
    async fn post_json_ignoring_response(
        &self,
        url: Url,
        body: Vec<u8>,
    ) -> Result<(), ClientError> {
        let _response = self
            .execute(
                Method::POST,
                url,
                RequestAuth::Stored,
                Some(body),
                &[],
                self.config.request_timeout(),
            )
            .await?;
        Ok(())
    }

    async fn read_json(&self, response: Response) -> Result<Value, ClientError> {
        let limit = self.config.max_response_bytes();
        let bytes = read_body_limited(response, limit)
            .await
            .map_err(|error| match error {
                ReadBodyError::TooLarge => ClientError::ResponseTooLarge { limit },
                ReadBodyError::Transport(error) => map_transport_error(error),
            })?;
        parse_json_body(&bytes)
    }

    /// Send an authenticated request and return the raw success body bytes.
    ///
    /// Used for the attachment content endpoint, which answers real bytes plus safe headers
    /// instead of the JSON envelope. Non-success responses go through the shared error
    /// mapping (401 clears the token); the body is bounded by the configured response limit.
    async fn fetch_bytes(
        &self,
        method: Method,
        url: Url,
        auth: RequestAuth<'_>,
    ) -> Result<Vec<u8>, ClientError> {
        let response = self
            .execute(method, url, auth, None, &[], self.config.request_timeout())
            .await?;
        let limit = self.config.max_response_bytes();
        read_body_limited(response, limit)
            .await
            .map_err(|error| match error {
                ReadBodyError::TooLarge => ClientError::ResponseTooLarge { limit },
                ReadBodyError::Transport(error) => map_transport_error(error),
            })
    }

    /// Map a non-success HTTP response to [`ClientError`], clearing the used token on 401.
    ///
    /// The body is read under the configured size limit. Only a redacted, truncated message
    /// and a sanitized error code ever leave this function; raw bodies are never included.
    pub(crate) async fn map_http_error(
        &self,
        response: Response,
        used_token: Option<&Token>,
        extra_secrets: &[&str],
    ) -> ClientError {
        let status = response.status();
        let limit = self.config.max_error_bytes();
        let body = read_body_limited(response, limit).await.ok();
        self.auth
            .map_http_error(status.as_u16(), body.as_deref(), used_token, extra_secrets)
    }

    /// Map a failed login response without touching any held session token.
    async fn map_login_http_error(
        &self,
        response: Response,
        extra_secrets: &[&str],
    ) -> ClientError {
        let status = response.status();
        let limit = self.config.max_error_bytes();
        let body = read_body_limited(response, limit).await.ok();
        self.auth
            .map_login_http_error(status.as_u16(), body.as_deref(), extra_secrets)
    }
}

#[async_trait]
impl ChironClient for HttpChironClient {
    async fn bootstrap_local(&self) -> Result<AuthUser, ClientError> {
        let body = protocol::bootstrap_local_body()?;
        let value = self
            .send_json(
                Method::POST,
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
                Method::POST,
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
                Method::POST,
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
                Method::GET,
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
            Method::DELETE,
            protocol::auth_endpoint(&self.config),
            RequestAuth::Token(&token),
        )
        .await
    }

    async fn server_meta(&self) -> Result<crate::ServerMeta, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::PATCH,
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
                Method::POST,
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
                Method::GET,
                crate::two_factor::status_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_status(value)
    }

    async fn setup_two_factor(&self) -> Result<TwoFactorSetup, ClientError> {
        let value = self
            .send_json(
                Method::POST,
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
                Method::POST,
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
                Method::POST,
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
                Method::POST,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
                protocol::session_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_session(value)
    }

    async fn delete_session(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            Method::DELETE,
            protocol::session_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn rename_session(&self, id: &str, title: &str) -> Result<SessionSummary, ClientError> {
        let body = protocol::rename_session_body(title)?;
        let value = self
            .send_json(
                Method::PATCH,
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
                Method::GET,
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
                Method::PUT,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::POST,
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
                Method::PUT,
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
            Method::DELETE,
            protocol::provider_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn set_default_provider(&self, id: &str) -> Result<ModelProviderRecord, ClientError> {
        let value = self
            .fetch_json(
                Method::POST,
                protocol::provider_default_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_provider_record(value)
    }

    async fn probe_provider(&self, id: &str) -> Result<ModelProbeResult, ClientError> {
        let value = self
            .fetch_json(
                Method::POST,
                protocol::provider_probe_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_model_probe(value)
    }

    async fn get_plugins(&self) -> Result<PluginsInfo, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::PUT,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::PUT,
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
            Method::DELETE,
            crate::mcp_plugins::mcp_server_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn get_mcp_server_status(&self, id: &str) -> Result<McpServerStatus, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                crate::mcp_plugins::mcp_server_status_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_status(value)
    }

    async fn check_mcp_server_health(&self, id: &str) -> Result<McpServerStatus, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                crate::mcp_plugins::mcp_server_health_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_status(value)
    }

    async fn list_mcp_server_tools(&self, id: &str) -> Result<McpServerTools, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                crate::mcp_plugins::mcp_server_tools_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_mcp_server_tools(value)
    }

    async fn get_usage(&self, query: &UsageQuery) -> Result<UsageSummary, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::GET,
                protocol::workspace_tree_endpoint(&self.config, path, depth, limit),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_tree(value)
    }

    async fn read_workspace_file(&self, path: &str) -> Result<WorkspaceFile, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::PUT,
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
                Method::POST,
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
                Method::POST,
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
                Method::POST,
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
                Method::POST,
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
                Method::GET,
                protocol::workspace_search_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_search_results(value)
    }

    async fn workspace_git_status(&self) -> Result<WorkspaceGitStatus, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::workspace_git_status_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        parse_workspace_git_status(value)
    }

    async fn workspace_git_diff(&self, staged: bool) -> Result<WorkspaceGitDiff, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::GET,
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
                Method::POST,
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
                Method::POST,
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
                Method::DELETE,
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
                Method::POST,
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
                Method::POST,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::PATCH,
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
            Method::DELETE,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::PATCH,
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
            Method::DELETE,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
                protocol::knowledge_document_ingest_endpoint(&self.config, doc_id),
                RequestAuth::Stored,
            )
            .await?;
        parse_knowledge_ingest_job(value)
    }

    async fn get_ingest_job(&self, job_id: &str) -> Result<KnowledgeIngestJob, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
                protocol::memories_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_memory_list(value)
    }

    async fn get_memory(&self, id: &str) -> Result<MemoryItem, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
                Method::PATCH,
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
            Method::DELETE,
            protocol::memory_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn purge_memories(&self, request: &MemoryPurgeRequest) -> Result<u64, ClientError> {
        let body = protocol::purge_memories_body(request)?;
        let value = self
            .send_json(
                Method::POST,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::PATCH,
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
                Method::PATCH,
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
            Method::DELETE,
            protocol::skill_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_market_catalog(&self, query: &MarketQuery) -> Result<MarketPage, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::PATCH,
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
                Method::PATCH,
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
            Method::DELETE,
            protocol::agent_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_admin_users(&self, query: &AdminUserQuery) -> Result<AdminUserPage, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::PATCH,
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
                Method::GET,
                protocol::admin_audit_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_admin_audit_page(value)
    }

    async fn list_devices(&self) -> Result<DeviceList, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::DELETE,
                protocol::device_endpoint(&self.config, device_id),
                RequestAuth::Stored,
            )
            .await?;
        protocol::parse_revoke_device_result(value)
    }

    async fn list_api_keys(&self) -> Result<Vec<ApiKey>, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                api_keys_endpoint(&self.config),
                RequestAuth::Stored,
            )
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
                Method::POST,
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
                Method::GET,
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
                Method::DELETE,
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
                Method::GET,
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
                Method::PUT,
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
                Method::POST,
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
                Method::GET,
                media_library::list_media_endpoint(&self.config, query),
                RequestAuth::Stored,
            )
            .await?;
        parse_media_page(value)
    }

    async fn get_media(&self, id: &str) -> Result<MediaAsset, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
                protocol::media_item_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        parse_media_asset(value)
    }

    async fn get_media_content(&self, id: &str) -> Result<MediaContent, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
            Method::DELETE,
            protocol::media_item_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn list_folders(&self) -> Result<Vec<MediaFolder>, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
                Method::PUT,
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
        let value = self
            .fetch_json(Method::DELETE, url, RequestAuth::Stored)
            .await?;
        media_library::parse_folder_deleted(value)
    }

    async fn list_tags(&self) -> Result<Vec<MediaTag>, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
                Method::PUT,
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
            Method::DELETE,
            media_library::tag_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn get_media_tags(&self, id: &str) -> Result<Vec<MediaTag>, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
                Method::GET,
                media_library::media_properties_endpoint(&self.config, id),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_properties(value)
    }

    async fn download_media(&self, id: &str) -> Result<MediaContent, ClientError> {
        let value = self
            .fetch_json(
                Method::GET,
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
                Method::POST,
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
                Method::POST,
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
                Method::POST,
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
                Method::GET,
                media_library::shares_endpoint(&self.config),
                RequestAuth::Stored,
            )
            .await?;
        media_library::parse_shares(value)
    }

    async fn revoke_share(&self, id: &str) -> Result<(), ClientError> {
        self.send_no_content(
            Method::DELETE,
            media_library::share_endpoint(&self.config, id),
            RequestAuth::Stored,
        )
        .await
    }

    async fn get_media_thumbnail(&self, id: &str) -> Result<Vec<u8>, ClientError> {
        self.fetch_bytes(
            Method::GET,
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
                Method::POST,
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
                Method::GET,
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
                Method::GET,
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
            Method::GET,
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
            Method::DELETE,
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
                Method::POST,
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
                Method::POST,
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
                Method::GET,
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
                Method::POST,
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
                Method::POST,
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
        let connection = crate::native_sse::open_event_stream(self, None, None).await?;
        Ok(crate::native_sse::event_stream(
            self.clone(),
            connection,
            None,
        ))
    }

    async fn subscribe_events_for_session(
        &self,
        session_id: &str,
    ) -> Result<EventStream, ClientError> {
        let connection = crate::native_sse::open_event_stream(self, Some(session_id), None).await?;
        Ok(crate::native_sse::event_stream(
            self.clone(),
            connection,
            Some(session_id.to_owned()),
        ))
    }

    fn is_authenticated(&self) -> bool {
        self.auth.is_authenticated()
    }
}

/// Why reading a finite response body stopped.
enum ReadBodyError {
    TooLarge,
    Transport(reqwest::Error),
}

/// Read a response body while enforcing `limit` on both `Content-Length` and actual bytes.
async fn read_body_limited(mut response: Response, limit: usize) -> Result<Vec<u8>, ReadBodyError> {
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    if let Some(length) = response.content_length()
        && length > limit_u64
    {
        return Err(ReadBodyError::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await.map_err(ReadBodyError::Transport)? {
            Some(chunk) => {
                if body.len().saturating_add(chunk.len()) > limit {
                    return Err(ReadBodyError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            None => return Ok(body),
        }
    }
}

/// Map a `reqwest` failure into a stable transport category without exposing URLs.
pub(crate) fn map_transport_error(error: reqwest::Error) -> ClientError {
    let kind = if error.is_timeout() {
        TransportErrorKind::Timeout
    } else if error.is_connect() {
        TransportErrorKind::Connect
    } else if error.is_body() {
        TransportErrorKind::Body
    } else {
        TransportErrorKind::Request
    };
    let message = sanitize_server_message(&error.without_url().to_string(), &[]);
    ClientError::Transport { kind, message }
}
