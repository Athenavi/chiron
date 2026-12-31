//! 按 `(tenant_id, user_id)` 隔离的两步验证（TOTP）状态与一次性恢复码（schema v17）。
//!
//! 存储层刻意不实现 TOTP、不生成/校验恢复码、也不持有解密密钥：
//! - 调用方（网关）负责生成 TOTP 密钥、用认证加密把密钥加密成密文；本模块只把密文与
//!   nonce/版本一起作为不透明 BLOB 保存，读取时原样返回。待启用（pending）密钥与已启用
//!   密钥分开保存，只有成功验证过 TOTP 的启用动作才会把 pending 切换为 active；
//! - 恢复码明文永不进入本模块或数据库：调用方只提交每个码的不可逆哈希；每个哈希带独立
//!   随机盐（由网关生成），本模块只保存字符串并保证同一哈希全局唯一；
//! - [`TwoFactorRecord`] 的 `Debug` 对密文字段脱敏；HTTP 响应与审计只使用网关构造的
//!   状态视图，不包含密文或哈希。
//!
//! 原子性与防重放：
//! - [`SqliteStore::begin_two_factor_setup`] 只写 pending；已启用时返回
//!   [`TwoFactorSetupOutcome::AlreadyEnabled`]，不会覆盖已启用密钥；
//! - [`SqliteStore::activate_two_factor`] 校验“未启用 + 存在 pending + pending 密文等于
//!   调用方刚刚验证过的那一份”，在一个 IMMEDIATE 事务内完成切换、写入恢复码哈希与审计；
//!   并发启用只有一个能成功，被并发 setup 替换的旧 pending 也不会被激活；
//! - [`SqliteStore::consume_two_factor_step`] 只接受严格大于 `last_used_step` 的时间步，
//!   并且 active 密文必须仍是调用方验证时使用的那一份；比较与更新在同一 IMMEDIATE 事务
//!   内完成，因此并发重放同一个时间步只有一个能成功，停用/重新启用期间的旧密钥验证码
//!   也不能被记到新密钥上；
//! - [`SqliteStore::consume_two_factor_recovery_code`] 以 `used_at IS NULL` 为条件更新，
//!   同一个恢复码并发消费只有一个成功；重新生成会删除旧的全部哈希（含已用记录）；
//! - [`SqliteStore::disable_two_factor`] 清空两个密钥、时间步与全部恢复码，不依赖密钥
//!   能否解密，因此密文损坏时仍可通过已登录会话停用，不会锁死账号。
//!
//! 隔离与审计：
//! - 所有读写都带 `tenant_id = ? AND user_id = ?`；写事务另外校验用户在库中仍存在且属于
//!   同一租户，schema 触发器也拒绝跨租户写入；用户被移动租户时触发器让 2FA 状态随行；
//! - 每次状态变化、成功的时间步登录与恢复码消费都在同一事务内写入 `audit_events`，
//!   详情恒为空对象，只记录动作与用户 id，不包含密文、TOTP 码、恢复码或哈希。

use std::collections::HashSet;
use std::fmt;

use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde_json::json;

use crate::audit::AUDIT_TARGET_USER;
use crate::error::{StoreError, StoreResult};
use crate::store::{SqliteStore, new_id};

/// 审计动作：开始一次 2FA 待启用设置（生成 pending 密钥）。
pub const AUDIT_ACTION_TWO_FACTOR_SETUP_STARTED: &str = "user.two_factor.setup_started";
/// 审计动作：2FA 启用成功。
pub const AUDIT_ACTION_TWO_FACTOR_ENABLED: &str = "user.two_factor.enabled";
/// 审计动作：2FA 停用成功。
pub const AUDIT_ACTION_TWO_FACTOR_DISABLED: &str = "user.two_factor.disabled";
/// 审计动作：TOTP 登录验证成功（某个时间步被接受）。
pub const AUDIT_ACTION_TWO_FACTOR_LOGIN_VERIFIED: &str = "user.two_factor.login_verified";
/// 审计动作：恢复码登录成功（该码已被消耗）。
pub const AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODE_USED: &str = "user.two_factor.recovery_code_used";
/// 审计动作：重新生成恢复码（旧码全部失效）。
pub const AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODES_REGENERATED: &str =
    "user.two_factor.recovery_codes_regenerated";

/// 单次激活/重新生成允许携带的恢复码哈希数量上限（防御性配额）。
pub const TWO_FACTOR_RECOVERY_CODES_MAX: usize = 32;
/// 认证加密密文 BLOB 的最小/最大字节数（当前 AES-256-GCM 输出为 1 + 12 + 明文 + 16）。
pub const TWO_FACTOR_CIPHERTEXT_MIN_BYTES: usize = 40;
/// 认证加密密文 BLOB 的最大字节数。
pub const TWO_FACTOR_CIPHERTEXT_MAX_BYTES: usize = 4096;
/// 恢复码哈希字符串允许的最小字符数。
pub const TWO_FACTOR_CODE_HASH_MIN_CHARS: usize = 64;
/// 恢复码哈希字符串允许的最大字符数。
pub const TWO_FACTOR_CODE_HASH_MAX_CHARS: usize = 256;
/// 用户 id 允许的最大字符数（与 schema 检查一致）。
pub const TWO_FACTOR_USER_ID_MAX_CHARS: usize = 128;

/// 一条已持久化的 2FA 状态（含密文；**绝不**包含明文 TOTP 密钥或恢复码）。
///
/// `Debug` 对密文字段脱敏。该类型不实现 `Serialize`：对外响应必须使用网关构造的状态视图，
/// 避免把密文意外序列化给客户端。
#[derive(Clone, PartialEq, Eq)]
pub struct TwoFactorRecord {
    /// 所属租户。
    pub tenant_id: i64,
    /// 所属用户 id。
    pub user_id: String,
    /// 是否已启用第二因素。
    pub enabled: bool,
    /// 已启用 TOTP 密钥的认证加密密文（已启用时存在）。
    pub secret_enc: Option<Vec<u8>>,
    /// 待启用 TOTP 密钥的认证加密密文（未启用且正在设置时存在）。
    pub pending_secret_enc: Option<Vec<u8>>,
    /// 已接受的最大 TOTP 时间步；只接受严格更大的时间步。
    pub last_used_step: i64,
    /// 启用时间（Unix 毫秒）。
    pub enabled_at: Option<i64>,
    /// 当前 pending 密钥的生成时间（Unix 毫秒）。
    pub pending_created_at: Option<i64>,
    /// 尚未使用的恢复码数量。
    pub recovery_codes_left: i64,
    /// 最近更新时间（Unix 毫秒）。
    pub updated_at: i64,
}

impl TwoFactorRecord {
    /// 是否存在待启用的密钥（setup 已开始但尚未验证启用）。
    pub fn has_pending(&self) -> bool {
        !self.enabled && self.pending_secret_enc.is_some()
    }
}

impl fmt::Debug for TwoFactorRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TwoFactorRecord")
            .field("tenant_id", &self.tenant_id)
            .field("user_id", &self.user_id)
            .field("enabled", &self.enabled)
            .field(
                "secret_enc",
                &self.secret_enc.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "pending_secret_enc",
                &self.pending_secret_enc.as_ref().map(|_| "<redacted>"),
            )
            .field("last_used_step", &self.last_used_step)
            .field("enabled_at", &self.enabled_at)
            .field("pending_created_at", &self.pending_created_at)
            .field("recovery_codes_left", &self.recovery_codes_left)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

/// 开始设置（写入 pending 密钥）的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwoFactorSetupOutcome {
    /// pending 密钥已写入（替换此前的 pending），返回最新状态。
    Started(TwoFactorRecord),
    /// 用户已经启用 2FA；不得用 setup 覆盖已启用密钥。
    AlreadyEnabled,
    /// 用户在库中不存在或不属于给定租户。
    NotFound,
}

/// 启用动作的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TwoFactorActivationOutcome {
    /// 已激活并写入恢复码哈希与审计。
    Activated(TwoFactorRecord),
    /// 没有可用的 pending 密钥（可能已被并发启用或尚未 setup）。
    NotPending,
    /// 用户已经启用 2FA（并发启用或重复启用）。
    AlreadyEnabled,
    /// 用户在库中不存在或不属于给定租户。
    NotFound,
}

/// 一次性 TOTP 时间步的消费结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorStepOutcome {
    /// 时间步严格更新且已持久化；调用方可签发会话。
    Accepted,
    /// 命中时间步不大于已接受时间步；本次不得签发会话。
    Replayed,
    /// 校验时使用的 active 密文已不是当前密钥（期间停用/重新启用/密钥更换）；必须拒绝。
    SecretChanged,
    /// 用户未启用 2FA（或没有已激活密钥）；调用方不得把它当作验证通过。
    NotEnabled,
    /// 用户在库中不存在或不属于给定租户。
    NotFound,
}

/// 恢复码消费结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorRecoveryOutcome {
    /// 该恢复码此前未使用，现已标记为已用；调用方可签发会话。
    Consumed,
    /// 哈希不存在、已使用或不属于该用户。
    Invalid,
    /// 用户未启用 2FA 或没有激活密钥。
    NotEnabled,
    /// 用户在库中不存在或不属于给定租户。
    NotFound,
}

/// 恢复码重新生成结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorRecoveryReplaceOutcome {
    /// 旧恢复码已全部删除，新哈希已写入并审计。
    Replaced {
        /// 写入的恢复码数量。
        count: usize,
    },
    /// 用户未启用 2FA。
    NotEnabled,
    /// 用户在库中不存在或不属于给定租户。
    NotFound,
}

/// 停用结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TwoFactorDisableOutcome {
    /// 已处于停用状态（密钥、pending、时间步与恢复码均已清空）；`was_enabled`
    /// 表示本次调用前是否确实启用了 2FA。
    Disabled {
        /// 本次调用前是否处于启用状态。
        was_enabled: bool,
    },
    /// 用户在库中不存在或不属于给定租户。
    NotFound,
}

impl SqliteStore {
    /// 读取用户的 2FA 状态（含密文与剩余恢复码数量）；不存在返回 `None`。
    pub fn get_two_factor(
        &self,
        tenant_id: i64,
        user_id: &str,
    ) -> StoreResult<Option<TwoFactorRecord>> {
        validate_scope(tenant_id, user_id)?;
        let conn = self.lock()?;
        select_two_factor(&conn, tenant_id, user_id)
    }

    /// 开始 2FA 设置：写入（或替换）pending 密钥密文，绝不触碰已启用密钥。
    ///
    /// 已启用时返回 [`TwoFactorSetupOutcome::AlreadyEnabled`]；用户不存在/跨租户返回
    /// [`TwoFactorSetupOutcome::NotFound`]。写入 pending 时清除该用户遗留的恢复码，确保
    /// 半启用状态不会留下可用凭据；并写入 `setup_started` 审计（详情为空）。
    pub fn begin_two_factor_setup(
        &self,
        tenant_id: i64,
        user_id: &str,
        secret_enc: &[u8],
        now_ms: i64,
    ) -> StoreResult<TwoFactorSetupOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_ciphertext(secret_enc, "pending_secret_enc")?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !user_exists_in_tenant(&tx, tenant_id, user_id)? {
            tx.rollback()?;
            return Ok(TwoFactorSetupOutcome::NotFound);
        }
        let existing = select_two_factor(&tx, tenant_id, user_id)?;
        if existing.as_ref().is_some_and(|record| record.enabled) {
            tx.rollback()?;
            return Ok(TwoFactorSetupOutcome::AlreadyEnabled);
        }
        // 半启用状态不允许留下恢复码：清理后只保留 pending 密钥。
        tx.execute(
            "DELETE FROM user_two_factor_recovery_codes WHERE tenant_id = ?1 AND user_id = ?2",
            params![tenant_id, user_id],
        )?;
        match existing {
            Some(_) => {
                tx.execute(
                    "UPDATE user_two_factor
                        SET pending_secret_enc = ?3,
                            pending_created_at = ?4,
                            updated_at = ?4
                      WHERE tenant_id = ?1 AND user_id = ?2 AND enabled = 0",
                    params![tenant_id, user_id, secret_enc, now_ms],
                )?;
            }
            None => {
                tx.execute(
                    "INSERT INTO user_two_factor
                         (tenant_id, user_id, enabled, secret_enc, pending_secret_enc,
                          last_used_step, enabled_at, pending_created_at, created_at, updated_at)
                     VALUES (?1, ?2, 0, NULL, ?3, 0, NULL, ?4, ?4, ?4)",
                    params![tenant_id, user_id, secret_enc, now_ms],
                )?;
            }
        }
        insert_two_factor_audit(
            &tx,
            tenant_id,
            user_id,
            AUDIT_ACTION_TWO_FACTOR_SETUP_STARTED,
            now_ms,
        )?;
        let record = load_required_record(&tx, tenant_id, user_id)?;
        tx.commit()?;
        Ok(TwoFactorSetupOutcome::Started(record))
    }

    /// 启用 2FA：调用方已验证 pending 密钥上的 TOTP 后，原子地把 pending 切换为 active，
    /// 写入恢复码哈希与审计。
    ///
    /// 前置条件：用户未启用且存在 pending 密钥。`accepted_step` 是刚刚验证通过（并因此
    /// 被消耗）的时间步，写入后同一时间步不能再次用于登录。`recovery_code_hashes` 必须
    /// 非空、数量不超过 [`TWO_FACTOR_RECOVERY_CODES_MAX`]、彼此不重复。任何校验/写入失败
    /// 都会回滚，不会出现“启用了但没写恢复码/审计”的半成品。`expected_pending_enc` 必须
    /// 等于事务内读到的 pending 密文；并发 setup 已经替换 pending 时返回
    /// [`TwoFactorActivationOutcome::NotPending`]，不激活旧密钥。
    #[allow(clippy::too_many_arguments)]
    pub fn activate_two_factor(
        &self,
        tenant_id: i64,
        user_id: &str,
        expected_pending_enc: &[u8],
        secret_enc: &[u8],
        accepted_step: i64,
        recovery_code_hashes: &[String],
        now_ms: i64,
    ) -> StoreResult<TwoFactorActivationOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_ciphertext(expected_pending_enc, "pending_secret_enc")?;
        validate_ciphertext(secret_enc, "secret_enc")?;
        validate_step(accepted_step)?;
        validate_hashes(recovery_code_hashes)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !user_exists_in_tenant(&tx, tenant_id, user_id)? {
            tx.rollback()?;
            return Ok(TwoFactorActivationOutcome::NotFound);
        }
        let Some(record) = select_two_factor(&tx, tenant_id, user_id)? else {
            tx.rollback()?;
            return Ok(TwoFactorActivationOutcome::NotPending);
        };
        if record.enabled {
            tx.rollback()?;
            return Ok(TwoFactorActivationOutcome::AlreadyEnabled);
        }
        if record.pending_secret_enc.is_none() {
            tx.rollback()?;
            return Ok(TwoFactorActivationOutcome::NotPending);
        }
        // 幂等 CAS：只允许激活调用方刚刚验证过的那一份 pending 密钥；并发 setup 已经替换
        // pending 时必须拒绝，避免把旧二维码对应的密钥激活而让用户手里的新二维码失效。
        if record.pending_secret_enc.as_deref() != Some(expected_pending_enc) {
            tx.rollback()?;
            return Ok(TwoFactorActivationOutcome::NotPending);
        }
        // 防御性清理：正常路径在停用时已删除旧恢复码。
        tx.execute(
            "DELETE FROM user_two_factor_recovery_codes WHERE tenant_id = ?1 AND user_id = ?2",
            params![tenant_id, user_id],
        )?;
        let changed = tx.execute(
            "UPDATE user_two_factor
                SET enabled = 1,
                    secret_enc = ?3,
                    pending_secret_enc = NULL,
                    pending_created_at = NULL,
                    last_used_step = ?4,
                    enabled_at = ?5,
                    updated_at = ?5
              WHERE tenant_id = ?1 AND user_id = ?2
                AND enabled = 0 AND pending_secret_enc = ?6",
            params![
                tenant_id,
                user_id,
                secret_enc,
                accepted_step,
                now_ms,
                expected_pending_enc
            ],
        )?;
        if changed != 1 {
            tx.rollback()?;
            return Ok(TwoFactorActivationOutcome::NotPending);
        }
        for hash in recovery_code_hashes {
            tx.execute(
                "INSERT INTO user_two_factor_recovery_codes
                     (id, tenant_id, user_id, code_hash, created_at, used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![
                    format!("tfc_{}", new_id()),
                    tenant_id,
                    user_id,
                    hash,
                    now_ms
                ],
            )?;
        }
        insert_two_factor_audit(
            &tx,
            tenant_id,
            user_id,
            AUDIT_ACTION_TWO_FACTOR_ENABLED,
            now_ms,
        )?;
        let record = load_required_record(&tx, tenant_id, user_id)?;
        tx.commit()?;
        Ok(TwoFactorActivationOutcome::Activated(record))
    }

    /// 原子地消费一个已接受的 TOTP 时间步；只有 `matched_step > last_used_step` 才成功。
    /// `expected_secret_enc` 必须等于当前 active 密文（CAS）；期间发生停用/重新启用或密钥
    /// 更换时返回 [`TwoFactorStepOutcome::SecretChanged`]，不能把旧密钥的验证码记到新密钥。
    ///
    /// 成功时在同一 IMMEDIATE 事务内更新 `last_used_step` 并写入 `login_verified` 审计；
    /// 重放（含并发重放）返回 [`TwoFactorStepOutcome::Replayed`]，不写审计、不改状态。
    /// 未启用 2FA 时返回 [`TwoFactorStepOutcome::NotEnabled`]（调用方不得据此放行）。
    pub fn consume_two_factor_step(
        &self,
        tenant_id: i64,
        user_id: &str,
        expected_secret_enc: &[u8],
        matched_step: i64,
        now_ms: i64,
    ) -> StoreResult<TwoFactorStepOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_ciphertext(expected_secret_enc, "secret_enc")?;
        validate_step(matched_step)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !user_exists_in_tenant(&tx, tenant_id, user_id)? {
            tx.rollback()?;
            return Ok(TwoFactorStepOutcome::NotFound);
        }
        let Some(record) = select_two_factor(&tx, tenant_id, user_id)? else {
            tx.rollback()?;
            return Ok(TwoFactorStepOutcome::NotEnabled);
        };
        if !record.enabled || record.secret_enc.is_none() {
            tx.rollback()?;
            return Ok(TwoFactorStepOutcome::NotEnabled);
        }
        // 幂等 CAS：只接受基于当前 active 密文验证出的时间步。若期间发生了停用/重新启用
        // 或密钥轮换，旧密钥对应的验证码不能被记到新密钥的时间步上。
        if record.secret_enc.as_deref() != Some(expected_secret_enc) {
            tx.rollback()?;
            return Ok(TwoFactorStepOutcome::SecretChanged);
        }
        if matched_step <= record.last_used_step {
            tx.rollback()?;
            return Ok(TwoFactorStepOutcome::Replayed);
        }
        let changed = tx.execute(
            "UPDATE user_two_factor
                SET last_used_step = ?3, updated_at = ?4
              WHERE tenant_id = ?1 AND user_id = ?2
                AND enabled = 1 AND secret_enc = ?5 AND last_used_step < ?3",
            params![
                tenant_id,
                user_id,
                matched_step,
                now_ms,
                expected_secret_enc
            ],
        )?;
        if changed != 1 {
            // 理论上不可达（IMMEDIATE 事务内已重读）；保持 fail-closed 按重放处理。
            tx.rollback()?;
            return Ok(TwoFactorStepOutcome::Replayed);
        }
        insert_two_factor_audit(
            &tx,
            tenant_id,
            user_id,
            AUDIT_ACTION_TWO_FACTOR_LOGIN_VERIFIED,
            now_ms,
        )?;
        tx.commit()?;
        Ok(TwoFactorStepOutcome::Accepted)
    }

    /// 列出该用户尚未使用的恢复码哈希（用于网关逐个做加盐哈希校验）。
    ///
    /// 返回的是不可逆哈希，不是明文；仍只在服务端内部使用，绝不进入 HTTP 响应或日志。
    pub fn unused_two_factor_recovery_hashes(
        &self,
        tenant_id: i64,
        user_id: &str,
    ) -> StoreResult<Vec<String>> {
        validate_scope(tenant_id, user_id)?;
        let conn = self.lock()?;
        let mut stmt = conn.prepare(
            "SELECT code_hash FROM user_two_factor_recovery_codes
              WHERE tenant_id = ?1 AND user_id = ?2 AND used_at IS NULL
              ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![tenant_id, user_id], |row| row.get::<_, String>(0))?;
        let mut hashes = Vec::new();
        for row in rows {
            hashes.push(row?);
        }
        Ok(hashes)
    }

    /// 原子地消费一个恢复码哈希：只更新此前未使用且属于该用户且 2FA 已启用的行。
    ///
    /// 成功时写入 `used_at` 与 `recovery_code_used` 审计；同一码再次提交（含并发）返回
    /// [`TwoFactorRecoveryOutcome::Invalid`]。未启用时返回
    /// [`TwoFactorRecoveryOutcome::NotEnabled`]，不消费。
    pub fn consume_two_factor_recovery_code(
        &self,
        tenant_id: i64,
        user_id: &str,
        code_hash: &str,
        now_ms: i64,
    ) -> StoreResult<TwoFactorRecoveryOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_code_hash(code_hash)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !user_exists_in_tenant(&tx, tenant_id, user_id)? {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryOutcome::NotFound);
        }
        let Some(record) = select_two_factor(&tx, tenant_id, user_id)? else {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryOutcome::NotEnabled);
        };
        if !record.enabled || record.secret_enc.is_none() {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryOutcome::NotEnabled);
        }
        let changed = tx.execute(
            "UPDATE user_two_factor_recovery_codes
                SET used_at = ?4
              WHERE tenant_id = ?1 AND user_id = ?2 AND code_hash = ?3
                AND used_at IS NULL",
            params![tenant_id, user_id, code_hash, now_ms],
        )?;
        if changed != 1 {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryOutcome::Invalid);
        }
        insert_two_factor_audit(
            &tx,
            tenant_id,
            user_id,
            AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODE_USED,
            now_ms,
        )?;
        tx.commit()?;
        Ok(TwoFactorRecoveryOutcome::Consumed)
    }

    /// 重新生成恢复码：要求已启用，原子地删除全部旧哈希（含已用记录）并写入新哈希。
    ///
    /// 旧恢复码立即全部失效；写入 `recovery_codes_regenerated` 审计。
    pub fn replace_two_factor_recovery_codes(
        &self,
        tenant_id: i64,
        user_id: &str,
        recovery_code_hashes: &[String],
        now_ms: i64,
    ) -> StoreResult<TwoFactorRecoveryReplaceOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_hashes(recovery_code_hashes)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !user_exists_in_tenant(&tx, tenant_id, user_id)? {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryReplaceOutcome::NotFound);
        }
        let Some(record) = select_two_factor(&tx, tenant_id, user_id)? else {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryReplaceOutcome::NotEnabled);
        };
        if !record.enabled || record.secret_enc.is_none() {
            tx.rollback()?;
            return Ok(TwoFactorRecoveryReplaceOutcome::NotEnabled);
        }
        tx.execute(
            "DELETE FROM user_two_factor_recovery_codes WHERE tenant_id = ?1 AND user_id = ?2",
            params![tenant_id, user_id],
        )?;
        for hash in recovery_code_hashes {
            tx.execute(
                "INSERT INTO user_two_factor_recovery_codes
                     (id, tenant_id, user_id, code_hash, created_at, used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![
                    format!("tfc_{}", new_id()),
                    tenant_id,
                    user_id,
                    hash,
                    now_ms
                ],
            )?;
        }
        insert_two_factor_audit(
            &tx,
            tenant_id,
            user_id,
            AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODES_REGENERATED,
            now_ms,
        )?;
        tx.commit()?;
        Ok(TwoFactorRecoveryReplaceOutcome::Replaced {
            count: recovery_code_hashes.len(),
        })
    }

    /// 停用 2FA：清空 active/pending 密文、时间步与全部恢复码，不要求密文可解密。
    ///
    /// 这是密文损坏时的恢复路径：只要用户还有有效交互式会话（并经网关的当前口令复核），
    /// 就能回到仅口令登录。幂等；本次调用前确实启用过时才写 `disabled` 审计。
    pub fn disable_two_factor(
        &self,
        tenant_id: i64,
        user_id: &str,
        now_ms: i64,
    ) -> StoreResult<TwoFactorDisableOutcome> {
        validate_scope(tenant_id, user_id)?;
        validate_timestamp(now_ms, "now_ms")?;

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !user_exists_in_tenant(&tx, tenant_id, user_id)? {
            tx.rollback()?;
            return Ok(TwoFactorDisableOutcome::NotFound);
        }
        let Some(record) = select_two_factor(&tx, tenant_id, user_id)? else {
            tx.rollback()?;
            return Ok(TwoFactorDisableOutcome::Disabled { was_enabled: false });
        };
        tx.execute(
            "DELETE FROM user_two_factor_recovery_codes WHERE tenant_id = ?1 AND user_id = ?2",
            params![tenant_id, user_id],
        )?;
        tx.execute(
            "UPDATE user_two_factor
                SET enabled = 0,
                    secret_enc = NULL,
                    pending_secret_enc = NULL,
                    pending_created_at = NULL,
                    last_used_step = 0,
                    enabled_at = NULL,
                    updated_at = ?3
              WHERE tenant_id = ?1 AND user_id = ?2",
            params![tenant_id, user_id, now_ms],
        )?;
        if record.enabled {
            insert_two_factor_audit(
                &tx,
                tenant_id,
                user_id,
                AUDIT_ACTION_TWO_FACTOR_DISABLED,
                now_ms,
            )?;
        }
        tx.commit()?;
        Ok(TwoFactorDisableOutcome::Disabled {
            was_enabled: record.enabled,
        })
    }
}

/// 读取一条 2FA 状态（附带未使用恢复码数量）；不存在返回 `None`。
fn select_two_factor(
    conn: &rusqlite::Connection,
    tenant_id: i64,
    user_id: &str,
) -> StoreResult<Option<TwoFactorRecord>> {
    let row = conn
        .query_row(
            "SELECT tf.tenant_id,
                    tf.user_id,
                    tf.enabled,
                    tf.secret_enc,
                    tf.pending_secret_enc,
                    tf.last_used_step,
                    tf.enabled_at,
                    tf.pending_created_at,
                    tf.updated_at,
                    (SELECT COUNT(*)
                       FROM user_two_factor_recovery_codes c
                      WHERE c.tenant_id = tf.tenant_id
                        AND c.user_id = tf.user_id
                        AND c.used_at IS NULL)
               FROM user_two_factor tf
              WHERE tf.tenant_id = ?1 AND tf.user_id = ?2",
            params![tenant_id, user_id],
            two_factor_row,
        )
        .optional()?;
    row.map(parse_two_factor_row).transpose()
}

type TwoFactorRow = (
    i64,
    String,
    i64,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    i64,
    Option<i64>,
    Option<i64>,
    i64,
    i64,
);

fn two_factor_row(row: &Row<'_>) -> rusqlite::Result<TwoFactorRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
    ))
}

fn parse_two_factor_row(row: TwoFactorRow) -> StoreResult<TwoFactorRecord> {
    let (
        tenant_id,
        user_id,
        enabled,
        secret_enc,
        pending_secret_enc,
        last_used_step,
        enabled_at,
        pending_created_at,
        updated_at,
        recovery_codes_left,
    ) = row;
    // 库内 CHECK 已约束；这里再校验一次，外部手工写入的损坏行不会被当作可用状态。
    let enabled = match enabled {
        0 => false,
        1 => true,
        other => {
            return Err(StoreError::InvalidInput(format!(
                "two_factor enabled flag must be 0 or 1, found {other}"
            )));
        }
    };
    if enabled && (secret_enc.is_none() || enabled_at.is_none()) {
        return Err(StoreError::InvalidInput(
            "two_factor row is enabled without an active secret or enabled_at".to_owned(),
        ));
    }
    if !enabled && secret_enc.is_some() {
        return Err(StoreError::InvalidInput(
            "two_factor row is disabled but still carries an active secret".to_owned(),
        ));
    }
    if pending_secret_enc.is_some() && enabled {
        return Err(StoreError::InvalidInput(
            "two_factor row cannot carry a pending secret while enabled".to_owned(),
        ));
    }
    Ok(TwoFactorRecord {
        tenant_id,
        user_id,
        enabled,
        secret_enc,
        pending_secret_enc,
        last_used_step,
        enabled_at,
        pending_created_at,
        recovery_codes_left,
        updated_at,
    })
}

/// 在同一读事务内重新读取当前状态；调用方保证行存在。
fn load_required_record(
    tx: &Transaction<'_>,
    tenant_id: i64,
    user_id: &str,
) -> StoreResult<TwoFactorRecord> {
    select_two_factor(tx, tenant_id, user_id)?.ok_or_else(|| StoreError::NotFound {
        entity: "two_factor",
        id: user_id.to_owned(),
    })
}

/// 用户是否存在于给定租户；跨租户与不存在返回 false。
fn user_exists_in_tenant(tx: &Transaction<'_>, tenant_id: i64, user_id: &str) -> StoreResult<bool> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM users WHERE id = ?1 AND tenant_id = ?2",
            params![user_id, tenant_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(exists.is_some())
}

/// 在同一事务内写入一条 2FA 审计事件；详情恒为空对象，只含动作与用户 id。
fn insert_two_factor_audit(
    tx: &Transaction<'_>,
    tenant_id: i64,
    user_id: &str,
    action: &str,
    created_at: i64,
) -> StoreResult<()> {
    let details = serde_json::to_string(&json!({}))?;
    tx.execute(
        "INSERT INTO audit_events
             (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            format!("audit_{}", new_id()),
            tenant_id,
            user_id,
            action,
            AUDIT_TARGET_USER,
            user_id,
            details,
            created_at,
        ],
    )?;
    Ok(())
}

/// 校验 `(tenant_id, user_id)` 作用域。
fn validate_scope(tenant_id: i64, user_id: &str) -> StoreResult<()> {
    if tenant_id <= 0 {
        return Err(StoreError::InvalidInput(
            "two_factor tenant_id must be positive".to_owned(),
        ));
    }
    if user_id.trim().is_empty()
        || user_id.chars().count() > TWO_FACTOR_USER_ID_MAX_CHARS
        || user_id.contains('\0')
    {
        return Err(StoreError::InvalidInput(
            "two_factor user_id must be non-blank, at most 128 characters and contain no NUL"
                .to_owned(),
        ));
    }
    Ok(())
}

/// 校验不透明密文 BLOB 的长度/形态；存储层不解析密文内容。
fn validate_ciphertext(secret_enc: &[u8], field: &str) -> StoreResult<()> {
    if !(TWO_FACTOR_CIPHERTEXT_MIN_BYTES..=TWO_FACTOR_CIPHERTEXT_MAX_BYTES)
        .contains(&secret_enc.len())
    {
        return Err(StoreError::InvalidInput(format!(
            "two_factor {field} must be an opaque ciphertext blob of {TWO_FACTOR_CIPHERTEXT_MIN_BYTES}..={TWO_FACTOR_CIPHERTEXT_MAX_BYTES} bytes"
        )));
    }
    Ok(())
}

/// 校验恢复码哈希：非空、有限长度、无 NUL 控制字符。
fn validate_code_hash(code_hash: &str) -> StoreResult<()> {
    if code_hash.len() < TWO_FACTOR_CODE_HASH_MIN_CHARS
        || code_hash.len() > TWO_FACTOR_CODE_HASH_MAX_CHARS
        || code_hash.chars().any(char::is_control)
    {
        return Err(StoreError::InvalidInput(format!(
            "two_factor recovery code hash must be {TWO_FACTOR_CODE_HASH_MIN_CHARS}..={TWO_FACTOR_CODE_HASH_MAX_CHARS} printable characters"
        )));
    }
    Ok(())
}

/// 校验一组恢复码哈希：非空、数量上限、逐个合法且互不重复。
fn validate_hashes(hashes: &[String]) -> StoreResult<()> {
    if hashes.is_empty() {
        return Err(StoreError::InvalidInput(
            "two_factor recovery code hashes must not be empty".to_owned(),
        ));
    }
    if hashes.len() > TWO_FACTOR_RECOVERY_CODES_MAX {
        return Err(StoreError::InvalidInput(format!(
            "at most {TWO_FACTOR_RECOVERY_CODES_MAX} two_factor recovery code hashes are allowed"
        )));
    }
    let mut seen = HashSet::with_capacity(hashes.len());
    for hash in hashes {
        validate_code_hash(hash)?;
        if !seen.insert(hash.as_str()) {
            return Err(StoreError::InvalidInput(
                "two_factor recovery code hashes must be distinct".to_owned(),
            ));
        }
    }
    Ok(())
}

fn validate_step(step: i64) -> StoreResult<()> {
    if step < 0 {
        return Err(StoreError::InvalidInput(
            "two_factor time step must not be negative".to_owned(),
        ));
    }
    Ok(())
}

fn validate_timestamp(value: i64, field: &str) -> StoreResult<()> {
    if value < 0 {
        return Err(StoreError::InvalidInput(format!(
            "two_factor {field} must not be negative"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use super::*;
    use crate::model::{NewUser, UserUpdate};

    fn store() -> SqliteStore {
        let store = SqliteStore::open_in_memory().expect("open in-memory sqlite");
        for (id, tenant) in [("alice", 1_i64), ("bob", 1), ("carol", 2)] {
            store
                .create_user(
                    NewUser::new(format!("{id}@example.com"), "")
                        .with_id(id)
                        .with_tenant_id(tenant),
                )
                .expect("seed user");
        }
        store
    }

    fn blob(tag: &[u8]) -> Vec<u8> {
        // 48 字节的不透明密文样例（实际密文由网关用认证加密生成）。
        let mut value = vec![0u8; 48];
        for (index, byte) in value.iter_mut().enumerate() {
            *byte = tag[index % tag.len()].wrapping_add(index as u8);
        }
        value
    }

    fn hashes(labels: &[&str]) -> Vec<String> {
        labels
            .iter()
            .map(|label| format!("sha256${}{label:0>64}", "a".repeat(32)))
            .collect()
    }

    fn enabled_store() -> (SqliteStore, Vec<String>) {
        let store = store();
        let pending = blob(b"pending-secret");
        assert!(matches!(
            store
                .begin_two_factor_setup(1, "alice", &pending, 10)
                .expect("begin setup"),
            TwoFactorSetupOutcome::Started(_)
        ));
        let recovery = hashes(&["one", "two", "three"]);
        let active = blob(b"active-secret");
        let outcome = store
            .activate_two_factor(1, "alice", &pending, &active, 100, &recovery, 20)
            .expect("activate");
        let TwoFactorActivationOutcome::Activated(record) = outcome else {
            panic!("expected activated, got {outcome:?}");
        };
        assert!(record.enabled);
        assert_eq!(record.recovery_codes_left, 3);
        (store, recovery)
    }

    #[test]
    fn migration_creates_tables_without_seeding_rows() {
        let store = SqliteStore::open_in_memory().expect("open sqlite");
        assert!(store.schema_version().expect("schema version") >= 19);
        let mut conn = store.lock().expect("lock");
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                  WHERE type = 'table' AND name IN
                      ('user_two_factor', 'user_two_factor_recovery_codes')",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(tables, 2);
        let rows: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM user_two_factor)
                      + (SELECT COUNT(*) FROM user_two_factor_recovery_codes)",
                [],
                |row| row.get(0),
            )
            .expect("count rows");
        assert_eq!(rows, 0, "migration must not enable 2FA for anyone");
    }

    #[test]
    fn setup_writes_only_pending_and_activation_requires_pending() {
        let store = store();
        assert_eq!(store.get_two_factor(1, "alice").expect("get"), None);
        let pending = blob(b"pending-one");
        let TwoFactorSetupOutcome::Started(record) = store
            .begin_two_factor_setup(1, "alice", &pending, 10)
            .expect("begin")
        else {
            panic!("expected pending setup");
        };
        assert!(!record.enabled);
        assert_eq!(record.secret_enc, None);
        assert_eq!(
            record.pending_secret_enc.as_deref(),
            Some(pending.as_slice())
        );
        assert_eq!(record.pending_created_at, Some(10));
        assert_eq!(record.recovery_codes_left, 0);

        // 再次 setup 只替换 pending，不会启用，也不会留下恢复码。
        let replacement = blob(b"pending-two");
        let TwoFactorSetupOutcome::Started(record) = store
            .begin_two_factor_setup(1, "alice", &replacement, 11)
            .expect("replace pending")
        else {
            panic!("expected pending setup");
        };
        assert!(!record.enabled);
        assert_eq!(
            record.pending_secret_enc.as_deref(),
            Some(replacement.as_slice())
        );
        assert_eq!(record.pending_created_at, Some(11));
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 1, 12)
                .expect("consume while pending"),
            TwoFactorStepOutcome::NotEnabled
        );

        // 没有 pending 密钥的用户不能激活。
        assert_eq!(
            store
                .activate_two_factor(
                    1,
                    "bob",
                    &blob(b"x"),
                    &blob(b"active"),
                    5,
                    &hashes(&["x"]),
                    20
                )
                .expect("activate without pending"),
            TwoFactorActivationOutcome::NotPending
        );

        let recovery = hashes(&["one", "two"]);
        let active = blob(b"active-secret");
        let TwoFactorActivationOutcome::Activated(record) = store
            .activate_two_factor(1, "alice", &replacement, &active, 5, &recovery, 20)
            .expect("activate")
        else {
            panic!("expected activated");
        };
        assert!(record.enabled);
        assert_eq!(record.secret_enc.as_deref(), Some(active.as_slice()));
        assert_eq!(record.pending_secret_enc, None);
        assert_eq!(record.pending_created_at, None);
        assert_eq!(record.last_used_step, 5);
        assert_eq!(record.enabled_at, Some(20));
        assert_eq!(record.recovery_codes_left, 2);

        // 已启用后不能重放激活，也不能用 setup 覆盖已启用密钥。
        assert_eq!(
            store
                .activate_two_factor(
                    1,
                    "alice",
                    &blob(b"other"),
                    &blob(b"other"),
                    6,
                    &hashes(&["x"]),
                    30
                )
                .expect("activate again"),
            TwoFactorActivationOutcome::AlreadyEnabled
        );
        assert_eq!(
            store
                .begin_two_factor_setup(1, "alice", &blob(b"other"), 30)
                .expect("setup while enabled"),
            TwoFactorSetupOutcome::AlreadyEnabled
        );
        let stored = store
            .get_two_factor(1, "alice")
            .expect("get")
            .expect("record");
        assert_eq!(stored.secret_enc.as_deref(), Some(active.as_slice()));
        assert_eq!(stored.last_used_step, 5);
    }

    #[test]
    fn stale_pending_and_active_ciphertexts_are_rejected_by_compare_and_swap() {
        let store = store();
        let first = blob(b"pending-one");
        let second = blob(b"pending-two");
        assert!(matches!(
            store
                .begin_two_factor_setup(1, "alice", &first, 1)
                .expect("first setup"),
            TwoFactorSetupOutcome::Started(_)
        ));
        assert!(matches!(
            store
                .begin_two_factor_setup(1, "alice", &second, 2)
                .expect("second setup"),
            TwoFactorSetupOutcome::Started(_)
        ));
        // 用户拿着第一份二维码的验证码，但 pending 已被第二次 setup 替换：不能激活旧密钥。
        let recovery = hashes(&["one", "two"]);
        let active = blob(b"active-secret");
        assert_eq!(
            store
                .activate_two_factor(1, "alice", &first, &active, 5, &recovery, 20)
                .expect("activate stale pending"),
            TwoFactorActivationOutcome::NotPending
        );
        let still_pending = store
            .get_two_factor(1, "alice")
            .expect("get")
            .expect("record");
        assert!(!still_pending.enabled);
        assert_eq!(
            still_pending.pending_secret_enc.as_deref(),
            Some(second.as_slice())
        );
        // 用当前 pending 激活成功。
        assert!(matches!(
            store
                .activate_two_factor(1, "alice", &second, &active, 5, &recovery, 20)
                .expect("activate current pending"),
            TwoFactorActivationOutcome::Activated(_)
        ));
        // 旧 active 密文（或任意不是当前 active 的密文）验证出的时间步不能记账到新密钥。
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"old-active"), 6, 30)
                .expect("stale active"),
            TwoFactorStepOutcome::SecretChanged
        );
        assert_eq!(
            store
                .get_two_factor(1, "alice")
                .expect("get")
                .expect("record")
                .last_used_step,
            5
        );
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &active, 6, 30)
                .expect("current active"),
            TwoFactorStepOutcome::Accepted
        );
    }

    #[test]
    fn totp_steps_are_consumed_once_and_strictly_increasing_under_concurrency() {
        let (store, _) = enabled_store();
        // 启用时接受的时间步 100 已消耗，同一码/更早码都不能再用。
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 100, 30)
                .expect("replay accepted step"),
            TwoFactorStepOutcome::Replayed
        );
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 99, 30)
                .expect("older step"),
            TwoFactorStepOutcome::Replayed
        );
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 101, 30)
                .expect("next step"),
            TwoFactorStepOutcome::Accepted
        );
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 101, 31)
                .expect("replay next step"),
            TwoFactorStepOutcome::Replayed
        );
        assert_eq!(
            store
                .get_two_factor(1, "alice")
                .expect("get")
                .expect("record")
                .last_used_step,
            101
        );

        // 未启用账号与非属主租户不能被消费。
        assert_eq!(
            store
                .consume_two_factor_step(1, "bob", &blob(b"active-secret"), 200, 40)
                .expect("bob"),
            TwoFactorStepOutcome::NotEnabled
        );
        assert_eq!(
            store
                .consume_two_factor_step(2, "alice", &blob(b"active-secret"), 200, 40)
                .expect("cross tenant"),
            TwoFactorStepOutcome::NotFound
        );

        // 并发提交同一个新时间步：IMMEDIATE 事务 + 严格比较只允许一个成功。
        let store = Arc::new(store);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    store
                        .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 102, 50)
                        .expect("consume concurrently")
                })
            })
            .collect();
        let outcomes: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("join"))
            .collect();
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == TwoFactorStepOutcome::Accepted)
                .count(),
            1,
            "exactly one concurrent consumer may accept a step: {outcomes:?}"
        );
        assert_eq!(
            outcomes
                .iter()
                .filter(|outcome| **outcome == TwoFactorStepOutcome::Replayed)
                .count(),
            7
        );
    }

    #[test]
    fn recovery_codes_are_single_use_and_regeneration_invalidates_old_codes() {
        let (store, recovery) = enabled_store();
        let first = &recovery[0];
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", first, 30)
                .expect("consume first"),
            TwoFactorRecoveryOutcome::Consumed
        );
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", first, 31)
                .expect("reuse first"),
            TwoFactorRecoveryOutcome::Invalid
        );
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", &hashes(&["unknown"])[0], 32)
                .expect("unknown"),
            TwoFactorRecoveryOutcome::Invalid
        );
        let unused = store
            .unused_two_factor_recovery_hashes(1, "alice")
            .expect("unused hashes");
        assert_eq!(unused.len(), 2);
        assert!(!unused.contains(first));
        assert_eq!(
            store
                .get_two_factor(1, "alice")
                .expect("get")
                .expect("record")
                .recovery_codes_left,
            2
        );

        // 未启用用户不能消费恢复码。
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "bob", first, 33)
                .expect("bob"),
            TwoFactorRecoveryOutcome::NotEnabled
        );
        assert_eq!(
            store
                .consume_two_factor_recovery_code(2, "alice", first, 33)
                .expect("cross tenant"),
            TwoFactorRecoveryOutcome::NotFound
        );

        let replacement = hashes(&["new-one", "new-two", "new-three", "new-four"]);
        assert_eq!(
            store
                .replace_two_factor_recovery_codes(1, "alice", &replacement, 40)
                .expect("replace"),
            TwoFactorRecoveryReplaceOutcome::Replaced { count: 4 }
        );
        // 未使用的旧码也立即失效；新码全部可用状态。
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", &recovery[1], 41)
                .expect("old unused code"),
            TwoFactorRecoveryOutcome::Invalid
        );
        let unused = store
            .unused_two_factor_recovery_hashes(1, "alice")
            .expect("unused after replace");
        assert_eq!(unused, replacement);
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", &replacement[0], 42)
                .expect("new code"),
            TwoFactorRecoveryOutcome::Consumed
        );
        assert_eq!(
            store
                .replace_two_factor_recovery_codes(1, "bob", &hashes(&["x"]), 43)
                .expect("replace for disabled user"),
            TwoFactorRecoveryReplaceOutcome::NotEnabled
        );
    }

    #[test]
    fn disable_clears_everything_even_for_an_undecryptable_blob_and_allows_reenable() {
        let (store, recovery) = enabled_store();
        // 额外留下 pending（不应存在，但用直接 SQL 模拟脏状态不可通过 CHECK；
        // 这里验证正常停用会清空已启用密钥、时间步与全部恢复码）。
        let TwoFactorDisableOutcome::Disabled { was_enabled } =
            store.disable_two_factor(1, "alice", 200).expect("disable")
        else {
            panic!("expected disabled");
        };
        assert!(was_enabled);
        let record = store
            .get_two_factor(1, "alice")
            .expect("get")
            .expect("row remains disabled");
        assert!(!record.enabled);
        assert_eq!(record.secret_enc, None);
        assert_eq!(record.pending_secret_enc, None);
        assert_eq!(record.last_used_step, 0);
        assert_eq!(record.enabled_at, None);
        assert_eq!(record.recovery_codes_left, 0);
        assert!(
            store
                .unused_two_factor_recovery_hashes(1, "alice")
                .expect("hashes")
                .is_empty()
        );
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", &recovery[0], 201)
                .expect("consume after disable"),
            TwoFactorRecoveryOutcome::NotEnabled
        );
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 999, 202)
                .expect("consume step after disable"),
            TwoFactorStepOutcome::NotEnabled
        );
        // 再次停用是幂等空操作；之后可以重新 setup。
        assert_eq!(
            store
                .disable_two_factor(1, "alice", 203)
                .expect("disable again"),
            TwoFactorDisableOutcome::Disabled { was_enabled: false }
        );
        assert!(matches!(
            store
                .begin_two_factor_setup(1, "alice", &blob(b"new-pending"), 204)
                .expect("setup after disable"),
            TwoFactorSetupOutcome::Started(_)
        ));
        assert!(
            !store
                .get_two_factor(1, "alice")
                .expect("get")
                .expect("record")
                .enabled
        );
    }

    #[test]
    fn state_is_scoped_and_schema_triggers_reject_cross_tenant_rows() {
        let (store, recovery) = enabled_store();
        assert_eq!(store.get_two_factor(1, "bob").expect("bob"), None);
        assert_eq!(
            store.get_two_factor(2, "alice").expect("cross tenant"),
            None
        );
        assert_eq!(
            store.disable_two_factor(1, "bob", 1).expect("disable bob"),
            TwoFactorDisableOutcome::Disabled { was_enabled: false }
        );
        // bob 的停用不得影响 alice。
        assert!(
            store
                .get_two_factor(1, "alice")
                .expect("get alice")
                .expect("record")
                .enabled
        );

        let mut conn = store.lock().expect("lock");
        for sql in [
            // carol 属于租户 2，不能写入租户 1 的状态。
            "INSERT INTO user_two_factor
                 (tenant_id, user_id, enabled, secret_enc, last_used_step, enabled_at,
                  pending_secret_enc, pending_created_at, created_at, updated_at)
             VALUES (1, 'carol', 1, zeroblob(48), 0, 1, NULL, NULL, 1, 1)",
            // 恢复码同理。
            "INSERT INTO user_two_factor_recovery_codes
                 (id, tenant_id, user_id, code_hash, created_at)
             VALUES ('tfc_x', 1, 'carol', 'cross-tenant-hash', 1)",
            // 直接把 alice 的状态移动到租户 2 也会被触发器拒绝（alice 不在租户 2）。
            "UPDATE user_two_factor SET tenant_id = 2 WHERE tenant_id = 1 AND user_id = 'alice'",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "cross-tenant write must be rejected: {sql}"
            );
        }
        drop(conn);

        // 用户跨租户移动：2FA 状态与恢复码随用户迁移，不会在旧租户留下可被绕过的孤儿行。
        store
            .update_user("alice", UserUpdate::new().with_tenant_id(2))
            .expect("move alice to tenant 2");
        assert_eq!(store.get_two_factor(1, "alice").expect("old tenant"), None);
        let moved = store
            .get_two_factor(2, "alice")
            .expect("new tenant")
            .expect("2FA follows the user");
        assert!(moved.enabled);
        assert_eq!(moved.recovery_codes_left, 3);
        assert_eq!(
            store
                .unused_two_factor_recovery_hashes(2, "alice")
                .expect("hashes follow the user"),
            recovery
        );
        assert_eq!(
            store
                .consume_two_factor_step(2, "alice", &blob(b"active-secret"), 101, 50)
                .expect("consume in new tenant"),
            TwoFactorStepOutcome::Accepted
        );
    }

    #[test]
    fn invalid_inputs_are_rejected_without_writing_rows() {
        let store = store();
        assert!(matches!(
            store.begin_two_factor_setup(0, "alice", &blob(b"x"), 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.begin_two_factor_setup(1, "alice", &[0u8; 8], 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.begin_two_factor_setup(1, "alice", &vec![0u8; 4097], 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.begin_two_factor_setup(1, "alice", &blob(b"x"), -1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.begin_two_factor_setup(1, "   ", &blob(b"x"), 1),
            Err(StoreError::InvalidInput(_))
        ));

        assert!(matches!(
            store.activate_two_factor(1, "alice", &blob(b"y"), &blob(b"x"), 1, &[], 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.activate_two_factor(
                1,
                "alice",
                &blob(b"y"),
                &blob(b"x"),
                1,
                &[hashes(&["a"])[0].clone(), hashes(&["a"])[0].clone()],
                1
            ),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.activate_two_factor(
                1,
                "alice",
                &blob(b"y"),
                &blob(b"x"),
                1,
                &(0..TWO_FACTOR_RECOVERY_CODES_MAX + 1)
                    .map(|index| format!("{}{}", "h".repeat(63), index))
                    .collect::<Vec<_>>(),
                1
            ),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.activate_two_factor(
                1,
                "alice",
                &blob(b"y"),
                &blob(b"x"),
                1,
                &["short".to_owned()],
                1
            ),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.activate_two_factor(1, "alice", &blob(b"y"), &blob(b"x"), -1, &hashes(&["a"]), 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.consume_two_factor_step(1, "alice", &blob(b"x"), -1, 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert_eq!(
            store
                .consume_two_factor_step(1, "alice", &blob(b"x"), 1, 1)
                .expect("not enabled"),
            TwoFactorStepOutcome::NotEnabled
        );
        assert!(matches!(
            store.consume_two_factor_recovery_code(1, "alice", "short", 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            store.replace_two_factor_recovery_codes(1, "alice", &[], 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert_eq!(store.get_two_factor(1, "alice").expect("get"), None);
        assert!(
            store
                .unused_two_factor_recovery_hashes(1, "alice")
                .expect("hashes")
                .is_empty()
        );

        // 直接 SQL 写入的半启用/无密钥/非法哈希行被 schema 拒绝。
        let mut conn = store.lock().expect("lock");
        for sql in [
            "INSERT INTO user_two_factor
                 (tenant_id, user_id, enabled, secret_enc, last_used_step, enabled_at,
                  pending_secret_enc, pending_created_at, created_at, updated_at)
             VALUES (1, 'alice', 1, NULL, 0, 1, NULL, NULL, 1, 1)",
            "INSERT INTO user_two_factor
                 (tenant_id, user_id, enabled, secret_enc, last_used_step, enabled_at,
                  pending_secret_enc, pending_created_at, created_at, updated_at)
             VALUES (1, 'alice', 0, x'00', 0, NULL, NULL, NULL, 1, 1)",
            "INSERT INTO user_two_factor
                 (tenant_id, user_id, enabled, secret_enc, last_used_step, enabled_at,
                  pending_secret_enc, pending_created_at, created_at, updated_at)
             VALUES (1, 'alice', 1, x'00', 0, 1, x'01', 1, 1, 1)",
            "INSERT INTO user_two_factor
                 (tenant_id, user_id, enabled, secret_enc, last_used_step, enabled_at,
                  pending_secret_enc, pending_created_at, created_at, updated_at)
             VALUES (1, 'alice', 0, NULL, 5, NULL, x'00', 1, 1, 1)",
            "INSERT INTO user_two_factor
                 (tenant_id, user_id, enabled, secret_enc, last_used_step, enabled_at,
                  pending_secret_enc, pending_created_at, created_at, updated_at)
             VALUES (1, 'alice', 0, NULL, 0, NULL, x'01', 1, 1, 1)",
            "INSERT INTO user_two_factor_recovery_codes
                 (id, tenant_id, user_id, code_hash, created_at)
             VALUES ('tfc_short', 1, 'alice', 'short', 1)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "schema must reject malformed row: {sql}"
            );
        }
    }

    #[test]
    fn audit_records_only_actions_and_user_id_without_ciphertext_or_hashes() {
        let (store, recovery) = enabled_store();
        let step = store
            .consume_two_factor_step(1, "alice", &blob(b"active-secret"), 101, 30)
            .expect("consume step");
        assert_eq!(step, TwoFactorStepOutcome::Accepted);
        assert_eq!(
            store
                .consume_two_factor_recovery_code(1, "alice", &recovery[0], 31)
                .expect("consume recovery"),
            TwoFactorRecoveryOutcome::Consumed
        );
        let replacement = hashes(&["new-a", "new-b"]);
        assert!(matches!(
            store
                .replace_two_factor_recovery_codes(1, "alice", &replacement, 32)
                .expect("replace"),
            TwoFactorRecoveryReplaceOutcome::Replaced { count: 2 }
        ));
        assert!(matches!(
            store.disable_two_factor(1, "alice", 33).expect("disable"),
            TwoFactorDisableOutcome::Disabled { was_enabled: true }
        ));

        let events = store
            .list_audit_events(1, 100, 0, None)
            .expect("list audit");
        let actions: HashSet<&str> = events
            .items
            .iter()
            .map(|event| event.action.as_str())
            .collect();
        for action in [
            AUDIT_ACTION_TWO_FACTOR_SETUP_STARTED,
            AUDIT_ACTION_TWO_FACTOR_ENABLED,
            AUDIT_ACTION_TWO_FACTOR_LOGIN_VERIFIED,
            AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODE_USED,
            AUDIT_ACTION_TWO_FACTOR_RECOVERY_CODES_REGENERATED,
            AUDIT_ACTION_TWO_FACTOR_DISABLED,
        ] {
            assert!(actions.contains(action), "missing audit action {action}");
        }
        for event in &events.items {
            assert_eq!(event.actor_user_id, "alice");
            assert_eq!(event.target_type, AUDIT_TARGET_USER);
            assert_eq!(event.target_id, "alice");
            assert_eq!(event.details, serde_json::json!({}));
        }
        let serialized = serde_json::to_string(&events).expect("serialize audit");
        assert!(!serialized.contains("sha256$"));
        assert!(!serialized.contains("secret_enc"));
        assert!(!serialized.contains("pending-secret"));
        assert!(!serialized.contains("active-secret"));
        assert!(!serialized.contains(&recovery[0]));
        assert_eq!(
            events
                .items
                .iter()
                .filter(|event| event.action == AUDIT_ACTION_TWO_FACTOR_LOGIN_VERIFIED)
                .count(),
            1
        );
    }

    #[test]
    fn debug_output_redacts_ciphertext_and_record_is_not_serializable() {
        let store = store();
        let mut pending = b"PENDING-SECRET-MARKER-".to_vec();
        pending.resize(48, b'x');
        assert_eq!(pending.len(), 48);
        store
            .begin_two_factor_setup(1, "alice", &pending, 1)
            .expect("setup");
        let record = store
            .get_two_factor(1, "alice")
            .expect("get")
            .expect("record");
        let debug = format!("{record:?}");
        assert!(!debug.contains("PENDING-SECRET-MARKER"));
        assert!(debug.contains("<redacted>"));
        assert!(debug.contains("alice"));
        // 该类型刻意不实现 Serialize（见类型文档），因此密文无法被意外写入响应。
    }
}
