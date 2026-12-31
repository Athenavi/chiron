//! DTOs for the device-management API (`GET /v1/devices`, `DELETE /v1/devices/{id}`).
//!
//! The standalone server lists only the signed-in user's devices in the current tenant,
//! including revoked records, and revokes only devices owned by that same user. The list item
//! is deliberately shaped like the server's wire object: `device_id`, `key_id`, `algorithm`,
//! `created_at`, `updated_at`, `last_seen_at`, `revoked_at`, and the server-computed `online`
//! flag. Nothing here is derived or defaulted by the client: a missing `online` (or any other
//! required field) makes the whole response invalid instead of being shown as "offline".
//!
//! Current server slice: list and revoke. There is no device approval, pairing code, remote
//! command, or CUA operation endpoint, and no DTO here represents one. A successful revoke is
//! terminal for that device binding; the caller must re-list to observe the server's updated
//! `online` / `revoked_at` values.

use serde::{Deserialize, Serialize};

/// One device binding returned by `GET /v1/devices`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// Stable per-install device identifier (an identifier, not a credential).
    pub device_id: String,
    /// Server-computed key binding id (hex prefix of the SPKI hash).
    pub key_id: String,
    /// Signature algorithm bound to the device (currently `ed25519`).
    pub algorithm: String,
    /// First binding time in Unix milliseconds.
    pub created_at: i64,
    /// Last binding update time in Unix milliseconds.
    pub updated_at: i64,
    /// Last successful proof/binding time in Unix milliseconds, when the server knows one.
    pub last_seen_at: Option<i64>,
    /// Revocation time in Unix milliseconds; `None` means the device is not revoked.
    pub revoked_at: Option<i64>,
    /// Server-reported live-connection state at list time. Never inferred by the client.
    pub online: bool,
}

impl Device {
    /// Whether the server returned a revocation timestamp for this device.
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }
}

/// Response data of `GET /v1/devices`: every device binding of the signed-in user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeviceList {
    /// Devices owned by the signed-in user in the current tenant, including revoked ones.
    /// The field has no serde default: a missing `devices` key is rejected, never shown as empty.
    pub devices: Vec<Device>,
}

impl DeviceList {
    /// Whether the server returned no device bindings.
    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    /// Number of device bindings returned by the server.
    pub fn len(&self) -> usize {
        self.devices.len()
    }
}

/// Response data of `DELETE /v1/devices/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevokeDeviceResult {
    /// Identifier of the device the server acted on.
    pub device_id: String,
    /// Whether the server now treats the device as revoked (the contract only returns `true`).
    pub revoked: bool,
    /// Server-recorded revocation time in Unix milliseconds (also for an idempotent re-revoke).
    pub revoked_at: Option<i64>,
}
