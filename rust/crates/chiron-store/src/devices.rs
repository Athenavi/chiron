//! 按 `(tenant_id, user_id)` 隔离的设备身份绑定与证明 nonce 防重放（schema v15）。
//!
//! 本模块只保存设备公钥与状态，不保存私钥、明文票据或令牌：
//! - `devices` 以 `(tenant_id, user_id, device_id)` 为主键，所有读写 SQL 都同时匹配租户与
//!   用户；同一租户内的同一个 `device_id` 不允许绑定到第二个用户，防止截获的设备证明被
//!   改投到另一个账号；
//! - 首次绑定走 TOFU（首次见到的公钥即绑定）；之后同一设备的公钥 / key_id 变化返回
//!   [`DeviceBindOutcome::KeyMismatch`]，不会静默改绑；
//! - 撤销只写 `revoked_at` / `revoked_by`，记录保留；重复撤销幂等；
//! - `device_proof_nonces` 只保存 nonce 的 SHA-256（十六进制）与过期时间，全局唯一，
//!   同一个证明 nonce 无法被第二次使用；过期行在写入时清理；
//! - 票据本身不在数据库中（由服务端进程内一次性存储，只保存哈希），本表不接触票据明文。
//!
//! 所有调用方输入都经参数绑定；非法作用域、设备标识、key_id 或时间返回
//! [`StoreError::InvalidInput`]（fail-closed）。

use rusqlite::{OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::error::{StoreError, StoreResult};
use crate::store::SqliteStore;

/// 当前唯一支持的设备签名算法。
pub const DEVICE_ALGORITHM_ED25519: &str = "ed25519";
/// 设备标识允许的最大字符数（与 schema v15 CHECK 一致）。
pub const DEVICE_ID_MAX_CHARS: usize = 128;
/// `key_id` 的固定长度：SPKI SHA-256 前 16 字节的十六进制。
pub const DEVICE_KEY_ID_CHARS: usize = 32;
/// `public_key`（SPKI-DER base64）允许的最大字符数。
pub const DEVICE_PUBLIC_KEY_MAX_CHARS: usize = 256;
/// 证明 nonce 摘要（SHA-256 十六进制）的固定长度。
pub const DEVICE_NONCE_HASH_CHARS: usize = 64;

const DEVICE_COLUMNS: &str = "tenant_id, user_id, device_id, algorithm, key_id, public_key,
     created_at, updated_at, last_seen_at, revoked_at, revoked_by";

/// 一条已持久化的设备身份绑定（包含归属列，调用方按当前认证用户构造查询）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct DeviceRecord {
    /// 所属租户。
    pub tenant_id: i64,
    /// 所属用户 id。
    pub user_id: String,
    /// 客户端生成的稳定设备标识（不是凭据）。
    pub device_id: String,
    /// 签名算法；当前固定为 `ed25519`。
    pub algorithm: String,
    /// SPKI SHA-256 前 16 字节的小写十六进制。
    pub key_id: String,
    /// Ed25519 SPKI-DER 的 base64 文本。
    pub public_key: String,
    /// 首次绑定时间（Unix 毫秒）。
    pub created_at: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
    /// 最近一次成功证明 / 绑定的时间（Unix 毫秒）。
    pub last_seen_at: Option<i64>,
    /// 撤销时间；`None` 表示未撤销。
    pub revoked_at: Option<i64>,
    /// 执行撤销的认证用户 id；与 `revoked_at` 同时出现或同时为空。
    pub revoked_by: Option<String>,
}

impl DeviceRecord {
    /// 设备是否已被撤销。
    pub fn is_revoked(&self) -> bool {
        self.revoked_at.is_some()
    }
}

/// 首次绑定 / 再次证明的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceBindOutcome {
    /// 首次绑定：设备记录已创建。
    Created(DeviceRecord),
    /// 已绑定同一公钥：只刷新了 `last_seen_at` / `updated_at`。
    AlreadyBound(DeviceRecord),
    /// 设备已绑定不同的公钥或 key_id；记录保持不变。
    KeyMismatch(DeviceRecord),
    /// 设备已被撤销；记录保持不变，不能通过重新证明恢复。
    Revoked(DeviceRecord),
    /// 同一租户内该 `device_id` 已归属于另一个用户；不会绑定到调用方。
    DeviceOwnedByAnotherUser,
}

/// 撤销结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceRevokeOutcome {
    /// 本次调用把设备从未撤销改为已撤销。
    Revoked(DeviceRecord),
    /// 设备此前已撤销；返回原记录（幂等）。
    AlreadyRevoked(DeviceRecord),
}

impl SqliteStore {
    /// 绑定设备公钥（TOFU）或刷新已绑定设备的最近证明时间。
    ///
    /// 语义：
    /// - `(tenant_id, user_id, device_id)` 不存在且同租户没有其他用户占用该 `device_id`：
    ///   插入新记录并返回 [`DeviceBindOutcome::Created`]；
    /// - 已存在、未撤销且公钥与 `key_id` 完全一致：刷新 `last_seen_at` / `updated_at`，
    ///   返回 [`DeviceBindOutcome::AlreadyBound`]；
    /// - 已存在但公钥或 `key_id` 不同：返回 [`DeviceBindOutcome::KeyMismatch`]，不改绑；
    /// - 已撤销：返回 [`DeviceBindOutcome::Revoked`]，不恢复；
    /// - 同租户其他用户已使用同一 `device_id`：返回
    ///   [`DeviceBindOutcome::DeviceOwnedByAnotherUser`]。
    ///
    /// 整个检查与写入在一个 IMMEDIATE 事务内完成，并发首次绑定只有一个成功。
    pub fn bind_device(
        &self,
        tenant_id: i64,
        user_id: &str,
        device_id: &str,
        key_id: &str,
        public_key: &str,
        now_ms: i64,
    ) -> StoreResult<DeviceBindOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_device_id(device_id)?;
        validate_key_id(key_id)?;
        validate_public_key(public_key)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let other_owner: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM devices
                 WHERE tenant_id = ?1 AND user_id <> ?2 AND device_id = ?3
                 LIMIT 1",
                params![tenant_id, user_id, device_id],
                |row| row.get(0),
            )
            .optional()?;
        if other_owner.is_some() {
            tx.rollback()?;
            return Ok(DeviceBindOutcome::DeviceOwnedByAnotherUser);
        }

        let existing = select_device(&tx, tenant_id, user_id, device_id)?;
        let outcome = match existing {
            Some(record) if record.is_revoked() => {
                tx.rollback()?;
                return Ok(DeviceBindOutcome::Revoked(record));
            }
            Some(record) if record.key_id != key_id || record.public_key != public_key => {
                tx.rollback()?;
                return Ok(DeviceBindOutcome::KeyMismatch(record));
            }
            Some(mut record) => {
                tx.execute(
                    "UPDATE devices
                     SET last_seen_at = ?4, updated_at = ?4
                     WHERE tenant_id = ?1 AND user_id = ?2 AND device_id = ?3",
                    params![tenant_id, user_id, device_id, now_ms],
                )?;
                record.last_seen_at = Some(now_ms);
                record.updated_at = now_ms;
                DeviceBindOutcome::AlreadyBound(record)
            }
            None => {
                let record = DeviceRecord {
                    tenant_id,
                    user_id: user_id.to_owned(),
                    device_id: device_id.to_owned(),
                    algorithm: DEVICE_ALGORITHM_ED25519.to_owned(),
                    key_id: key_id.to_owned(),
                    public_key: public_key.to_owned(),
                    created_at: now_ms,
                    updated_at: now_ms,
                    last_seen_at: Some(now_ms),
                    revoked_at: None,
                    revoked_by: None,
                };
                tx.execute(
                    "INSERT INTO devices
                        (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                         created_at, updated_at, last_seen_at, revoked_at, revoked_by)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?7, NULL, NULL)",
                    params![
                        record.tenant_id,
                        record.user_id,
                        record.device_id,
                        record.algorithm,
                        record.key_id,
                        record.public_key,
                        now_ms,
                    ],
                )?;
                DeviceBindOutcome::Created(record)
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// 读取当前 `(tenant_id, user_id)` 作用域下的单个设备；不存在或属于他人返回 `None`。
    pub fn get_device(
        &self,
        tenant_id: i64,
        user_id: &str,
        device_id: &str,
    ) -> StoreResult<Option<DeviceRecord>> {
        validate_scope(tenant_id, user_id)?;
        validate_device_id(device_id)?;
        let conn = self.lock()?;
        select_device(&conn, tenant_id, user_id, device_id)
    }

    /// 列出当前 `(tenant_id, user_id)` 作用域下的全部设备（含已撤销），按绑定时间倒序。
    pub fn list_devices(&self, tenant_id: i64, user_id: &str) -> StoreResult<Vec<DeviceRecord>> {
        validate_scope(tenant_id, user_id)?;
        let conn = self.lock()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT {DEVICE_COLUMNS} FROM devices
             WHERE tenant_id = ?1 AND user_id = ?2
             ORDER BY created_at DESC, device_id ASC"
        ))?;
        let rows = stmt.query_map(params![tenant_id, user_id], device_from_row)?;
        let mut devices = Vec::new();
        for row in rows {
            devices.push(row?);
        }
        Ok(devices)
    }

    /// 撤销当前 `(tenant_id, user_id)` 作用域下的设备（幂等）。
    ///
    /// 返回 `None` 表示该作用域下不存在该设备；不会影响其他用户或租户的同名设备。
    /// 首次撤销写入 `revoked_at` / `revoked_by` / `updated_at`；已撤销设备保持原撤销信息。
    pub fn revoke_device(
        &self,
        tenant_id: i64,
        user_id: &str,
        device_id: &str,
        revoked_by: &str,
        now_ms: i64,
    ) -> StoreResult<Option<DeviceRevokeOutcome>> {
        validate_scope(tenant_id, user_id)?;
        validate_device_id(device_id)?;
        validate_revoked_by(revoked_by)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(existing) = select_device(&tx, tenant_id, user_id, device_id)? else {
            tx.rollback()?;
            return Ok(None);
        };
        if existing.is_revoked() {
            tx.rollback()?;
            return Ok(Some(DeviceRevokeOutcome::AlreadyRevoked(existing)));
        }
        tx.execute(
            "UPDATE devices
             SET revoked_at = ?4, revoked_by = ?5, updated_at = ?4
             WHERE tenant_id = ?1 AND user_id = ?2 AND device_id = ?3 AND revoked_at IS NULL",
            params![tenant_id, user_id, device_id, now_ms, revoked_by],
        )?;
        let mut record = existing;
        record.revoked_at = Some(now_ms);
        record.revoked_by = Some(revoked_by.to_owned());
        record.updated_at = now_ms;
        tx.commit()?;
        Ok(Some(DeviceRevokeOutcome::Revoked(record)))
    }

    /// 原子消费一个设备证明 nonce 摘要。
    ///
    /// 先清理所有已过期的 nonce 行，再尝试写入 `nonce_hash`。返回 `Ok(true)` 表示该 nonce
    /// 此前未使用且已被本次消费；`Ok(false)` 表示重复（重放）。`expires_at_ms` 必须晚于
    /// `now_ms`。
    pub fn consume_proof_nonce(
        &self,
        nonce_hash: &str,
        now_ms: i64,
        expires_at_ms: i64,
    ) -> StoreResult<bool> {
        validate_nonce_hash(nonce_hash)?;
        validate_timestamp(now_ms, "now_ms")?;
        validate_timestamp(expires_at_ms, "expires_at_ms")?;
        if expires_at_ms <= now_ms {
            return Err(StoreError::InvalidInput(
                "nonce expiry must be later than now".to_owned(),
            ));
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM device_proof_nonces WHERE expires_at <= ?1",
            params![now_ms],
        )?;
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO device_proof_nonces (nonce_hash, expires_at)
             VALUES (?1, ?2)",
            params![nonce_hash, expires_at_ms],
        )?;
        tx.commit()?;
        Ok(inserted == 1)
    }
}

fn select_device(
    conn: &rusqlite::Connection,
    tenant_id: i64,
    user_id: &str,
    device_id: &str,
) -> StoreResult<Option<DeviceRecord>> {
    let record = conn
        .query_row(
            &format!(
                "SELECT {DEVICE_COLUMNS} FROM devices
                 WHERE tenant_id = ?1 AND user_id = ?2 AND device_id = ?3"
            ),
            params![tenant_id, user_id, device_id],
            device_from_row,
        )
        .optional()?;
    Ok(record)
}

fn device_from_row(row: &Row<'_>) -> rusqlite::Result<DeviceRecord> {
    Ok(DeviceRecord {
        tenant_id: row.get(0)?,
        user_id: row.get(1)?,
        device_id: row.get(2)?,
        algorithm: row.get(3)?,
        key_id: row.get(4)?,
        public_key: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        last_seen_at: row.get(8)?,
        revoked_at: row.get(9)?,
        revoked_by: row.get(10)?,
    })
}

fn validate_scope(tenant_id: i64, user_id: &str) -> StoreResult<()> {
    if tenant_id <= 0 {
        return Err(StoreError::InvalidInput(
            "device tenant_id must be positive".to_owned(),
        ));
    }
    if user_id.trim().is_empty() || user_id.chars().count() > 128 || user_id.contains('\0') {
        return Err(StoreError::InvalidInput(
            "device user_id must be non-blank, at most 128 characters and contain no NUL"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_device_id(device_id: &str) -> StoreResult<()> {
    if device_id.trim().is_empty()
        || device_id != device_id.trim()
        || device_id.chars().count() > DEVICE_ID_MAX_CHARS
        || device_id.contains('\0')
    {
        return Err(StoreError::InvalidInput(
            "device_id must be non-blank, trimmed, at most 128 characters and contain no NUL"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_key_id(key_id: &str) -> StoreResult<()> {
    if key_id.len() != DEVICE_KEY_ID_CHARS
        || !key_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StoreError::InvalidInput(
            "device key_id must be 32 lowercase hexadecimal characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_public_key(public_key: &str) -> StoreResult<()> {
    if public_key.is_empty()
        || public_key.chars().count() > DEVICE_PUBLIC_KEY_MAX_CHARS
        || public_key != public_key.trim()
        || public_key.chars().any(char::is_whitespace)
    {
        return Err(StoreError::InvalidInput(
            "device public_key must be non-empty base64 text of at most 256 characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_revoked_by(revoked_by: &str) -> StoreResult<()> {
    if revoked_by.trim().is_empty() || revoked_by.chars().count() > 128 || revoked_by.contains('\0')
    {
        return Err(StoreError::InvalidInput(
            "device revoked_by must be non-blank, at most 128 characters and contain no NUL"
                .to_owned(),
        ));
    }
    Ok(())
}

fn validate_nonce_hash(nonce_hash: &str) -> StoreResult<()> {
    if nonce_hash.len() != DEVICE_NONCE_HASH_CHARS
        || !nonce_hash
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(StoreError::InvalidInput(
            "nonce hash must be 64 lowercase hexadecimal characters".to_owned(),
        ));
    }
    Ok(())
}

fn validate_timestamp(value: i64, field: &str) -> StoreResult<()> {
    if value < 0 {
        return Err(StoreError::InvalidInput(format!(
            "device {field} must not be negative"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TENANT: i64 = 1;
    const KEY_A: &str = "0123456789abcdef0123456789abcdef";
    const KEY_B: &str = "fedcba9876543210fedcba9876543210";
    const PUB_A: &str = "MCowBQYDK2VwAyEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    const PUB_B: &str = "MCowBQYDK2VwAyEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=";

    fn bind(
        store: &SqliteStore,
        user: &str,
        device: &str,
        key_id: &str,
        public_key: &str,
        now: i64,
    ) -> DeviceBindOutcome {
        store
            .bind_device(TENANT, user, device, key_id, public_key, now)
            .expect("bind device")
    }

    #[test]
    fn first_binding_is_tofu_and_key_changes_are_rejected_until_revoked() {
        let store = SqliteStore::open_in_memory().expect("store");
        let created = bind(&store, "user-a", "device-1", KEY_A, PUB_A, 100);
        let DeviceBindOutcome::Created(record) = created else {
            panic!("first bind must create: {created:?}");
        };
        assert_eq!(record.algorithm, DEVICE_ALGORITHM_ED25519);
        assert_eq!(record.last_seen_at, Some(100));
        assert!(!record.is_revoked());

        let again = bind(&store, "user-a", "device-1", KEY_A, PUB_A, 200);
        let DeviceBindOutcome::AlreadyBound(record) = again else {
            panic!("same key must be reused: {again:?}");
        };
        assert_eq!(record.created_at, 100);
        assert_eq!(record.last_seen_at, Some(200));

        let mismatch = bind(&store, "user-a", "device-1", KEY_B, PUB_B, 300);
        assert!(matches!(mismatch, DeviceBindOutcome::KeyMismatch(_)));
        let loaded = store
            .get_device(TENANT, "user-a", "device-1")
            .expect("get")
            .expect("bound");
        assert_eq!(loaded.key_id, KEY_A, "key mismatch must not rebind");
        assert_eq!(loaded.public_key, PUB_A);

        let revoked = store
            .revoke_device(TENANT, "user-a", "device-1", "user-a", 400)
            .expect("revoke")
            .expect("exists");
        let DeviceRevokeOutcome::Revoked(record) = revoked else {
            panic!("first revoke must be Revoked");
        };
        assert_eq!(record.revoked_at, Some(400));
        assert_eq!(record.revoked_by.as_deref(), Some("user-a"));

        // 已撤销的设备即使证明同钥也不能重新绑定/恢复。
        let after_revoke = bind(&store, "user-a", "device-1", KEY_A, PUB_A, 500);
        assert!(matches!(after_revoke, DeviceBindOutcome::Revoked(_)));
        let idempotent = store
            .revoke_device(TENANT, "user-a", "device-1", "admin", 600)
            .expect("revoke again")
            .expect("exists");
        match idempotent {
            DeviceRevokeOutcome::AlreadyRevoked(record) => {
                assert_eq!(record.revoked_at, Some(400));
                assert_eq!(record.revoked_by.as_deref(), Some("user-a"));
            }
            other => panic!("second revoke must be idempotent: {other:?}"),
        }
    }

    #[test]
    fn device_scope_is_tenant_and_user_scoped_and_device_ids_cannot_be_reclaimed() {
        let store = SqliteStore::open_in_memory().expect("store");
        bind(&store, "user-a", "device-1", KEY_A, PUB_A, 100);
        bind(&store, "user-b", "device-2", KEY_B, PUB_B, 100);

        // 同租户、不同用户：同一 device_id 不能绑定到第二个人。
        assert_eq!(
            bind(&store, "user-b", "device-1", KEY_B, PUB_B, 200),
            DeviceBindOutcome::DeviceOwnedByAnotherUser
        );

        // 不同租户可以各自拥有相同的 device_id / user_id 组合，互不可见。
        let other_tenant = store
            .bind_device(2, "user-a", "device-1", KEY_B, PUB_B, 100)
            .expect("other tenant bind");
        assert!(matches!(other_tenant, DeviceBindOutcome::Created(_)));

        // 列表与撤销只影响当前 (tenant, user)。
        let a = store.list_devices(TENANT, "user-a").expect("list a");
        let b = store.list_devices(TENANT, "user-b").expect("list b");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].device_id, "device-1");
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].device_id, "device-2");

        assert!(
            store
                .revoke_device(TENANT, "user-b", "device-1", "user-b", 300)
                .expect("scoped revoke")
                .is_none(),
            "user-b must not see or revoke user-a's device"
        );
        assert!(
            store
                .revoke_device(TENANT, "user-a", "missing", "user-a", 300)
                .expect("missing revoke")
                .is_none()
        );
        let still = store
            .get_device(TENANT, "user-a", "device-1")
            .expect("get")
            .expect("exists");
        assert!(!still.is_revoked());
        assert!(
            store
                .get_device(2, "user-a", "device-1")
                .expect("get other tenant")
                .is_some()
        );
    }

    #[test]
    fn proof_nonces_are_single_use_globally_and_expired_rows_are_pruned() {
        let store = SqliteStore::open_in_memory().expect("store");
        let hash_a = "a".repeat(64);
        let hash_b = "b".repeat(64);
        assert!(
            store
                .consume_proof_nonce(&hash_a, 1_000, 5_000)
                .expect("first")
        );
        assert!(
            !store
                .consume_proof_nonce(&hash_a, 1_001, 5_000)
                .expect("replay")
        );
        assert!(
            store
                .consume_proof_nonce(&hash_b, 2_000, 3_000)
                .expect("second")
        );
        // 过期清理后，同一摘要才重新可写入（模拟其证明时间窗已彻底过去）。
        assert!(
            store
                .consume_proof_nonce(&hash_b, 3_000, 4_000)
                .expect("after expiry")
        );
        // 过期时间必须晚于当前时间。
        assert!(store.consume_proof_nonce(&hash_a, 6_000, 6_000).is_err());
    }

    #[test]
    fn invalid_inputs_are_rejected_before_any_write() {
        let store = SqliteStore::open_in_memory().expect("store");
        for (tenant, user, device, key, public) in [
            (0, "u", "d", KEY_A, PUB_A),
            (TENANT, " ", "d", KEY_A, PUB_A),
            (TENANT, "u", " ", KEY_A, PUB_A),
            (TENANT, "u", " d", KEY_A, PUB_A),
            (TENANT, "u", "d", "not-a-key", PUB_A),
            (TENANT, "u", "d", KEY_A, "not base64 with spaces"),
        ] {
            assert!(
                store
                    .bind_device(tenant, user, device, key, public, 1)
                    .is_err(),
                "invalid bind input must be rejected: {tenant}/{user}/{device}/{key}/{public}"
            );
        }
        assert!(store.list_devices(0, "u").is_err());
        assert!(store.list_devices(TENANT, "").is_err());
        assert!(store.consume_proof_nonce("short", 1, 2).is_err());
        assert!(store.list_devices(TENANT, "u").expect("list").is_empty());
    }
}
