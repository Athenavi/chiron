//! DTOs and shared wire helpers for the typed runtime settings admin API.
//!
//! The gateway owns the setting whitelist, value validation, defaults, and restart semantics.
//! The client only validates response structure and forwards typed JSON values; it does not
//! duplicate the gateway's range checks or assume a fixed set of key names.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

use crate::config::ClientConfig;
use crate::error::ClientError;
use crate::protocol::{serialize_request_body, unwrap_envelope};

/// Runtime settings wire schema version understood by this client.
pub const RUNTIME_SETTINGS_SCHEMA_VERSION: u32 = 1;

/// One typed runtime setting as returned by `GET /v1/admin/settings` and
/// `PUT /v1/admin/settings/{key}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingView {
    /// Stable setting key from the gateway whitelist.
    pub key: String,
    /// Value currently active in this gateway process.
    pub effective: Value,
    /// Persisted value, or the startup config value when no database override exists.
    pub stored: Value,
    /// Compiled default reported by the gateway.
    pub default: Value,
    /// Value origin: `default`, `config`, or `database`.
    pub source: String,
    /// Whether changing this setting requires a gateway restart.
    pub requires_restart: bool,
    /// Whether a stored restart-requiring value has not been applied yet.
    pub restart_pending: bool,
    /// Persisted revision used for compare-and-swap updates; zero when not persisted.
    pub revision: u64,
    /// Last write time in Unix milliseconds, or `None` when never persisted.
    #[serde(default)]
    pub updated_at: Option<i64>,
}

/// Complete runtime settings view returned by `GET /v1/admin/settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSettingsView {
    /// Runtime settings wire schema version.
    pub schema_version: u32,
    /// Current per-key views in the order returned by the gateway.
    pub settings: Vec<RuntimeSettingView>,
}

/// Request body for `PUT /v1/admin/settings/{key}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UpdateRuntimeSettingRequest {
    /// Typed value to validate, persist, and (for hot keys) apply.
    pub value: Value,
    /// Revision observed by the caller; zero means the key is not persisted yet.
    pub expected_revision: u64,
}

impl UpdateRuntimeSettingRequest {
    /// Build a compare-and-swap runtime setting update.
    pub fn new(value: Value, expected_revision: u64) -> Self {
        Self {
            value,
            expected_revision,
        }
    }
}

/// Endpoint of the runtime settings collection (`/v1/admin/settings`).
pub(crate) fn runtime_settings_endpoint(config: &ClientConfig) -> Url {
    config.endpoint_url(&["v1", "admin", "settings"])
}

/// Endpoint of one runtime setting (`/v1/admin/settings/{key}`), key percent-encoded.
pub(crate) fn runtime_setting_endpoint(config: &ClientConfig, key: &str) -> Url {
    config.endpoint_url(&["v1", "admin", "settings", key])
}

/// Serialize the exact camelCase compare-and-swap request body.
pub(crate) fn update_runtime_setting_body(
    value: Value,
    expected_revision: u64,
) -> Result<Vec<u8>, ClientError> {
    serialize_request_body(&UpdateRuntimeSettingRequest::new(value, expected_revision))
}

fn invalid_runtime_settings() -> ClientError {
    ClientError::InvalidResponse("runtime settings response does not match the contract".to_owned())
}

fn validate_setting(setting: &RuntimeSettingView) -> Result<(), ClientError> {
    if setting.key.trim().is_empty()
        || !matches!(setting.source.as_str(), "default" | "config" | "database")
        || setting.effective.is_null()
        || setting.stored.is_null()
        || setting.default.is_null()
        || (setting.restart_pending && !setting.requires_restart)
        || (setting.source == "database" && setting.revision == 0)
        || setting.updated_at.is_some_and(|updated_at| updated_at < 0)
    {
        return Err(invalid_runtime_settings());
    }
    Ok(())
}

/// Parse one runtime setting view from the gateway envelope or a bare camelCase object.
pub(crate) fn parse_runtime_setting(value: Value) -> Result<RuntimeSettingView, ClientError> {
    let payload = unwrap_envelope(value)?;
    let setting: RuntimeSettingView =
        serde_json::from_value(payload).map_err(|_| invalid_runtime_settings())?;
    validate_setting(&setting)?;
    Ok(setting)
}

/// Parse the complete settings view and reject malformed, duplicated, or unknown-schema data.
pub(crate) fn parse_runtime_settings(value: Value) -> Result<RuntimeSettingsView, ClientError> {
    let payload = unwrap_envelope(value)?;
    let view: RuntimeSettingsView =
        serde_json::from_value(payload).map_err(|_| invalid_runtime_settings())?;
    if view.schema_version != RUNTIME_SETTINGS_SCHEMA_VERSION || view.settings.is_empty() {
        return Err(invalid_runtime_settings());
    }
    let mut keys = BTreeSet::new();
    for setting in &view.settings {
        validate_setting(setting)?;
        if !keys.insert(setting.key.as_str()) {
            return Err(invalid_runtime_settings());
        }
    }
    Ok(view)
}
