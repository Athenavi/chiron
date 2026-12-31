-- Chiron 本地存储 schema，版本 15：按 (tenant_id, user_id) 隔离的设备身份绑定，
-- 以及全局单次使用的设备证明 nonce 摘要（防重放）。
-- 本迁移只新建 devices / device_proof_nonces 表及其索引，不修改 v1–v14 的任何表、
-- 数据或触发器；使用 IF NOT EXISTS，脚本可重复执行。
--
-- 语义与安全边界：
--   * devices 以 (tenant_id, user_id, device_id) 为主键；设备列表 / 撤销 / 绑定查询始终
--     同时匹配 tenant_id 与 user_id；
--   * device_id 在同一租户内不得绑定到第二个用户（服务端通过唯一性检查拒绝），避免把
--     截获的证明改投到另一用户账号；
--   * public_key 是 Ed25519 SPKI-DER 的 base64 文本，key_id 是 SPKI SHA-256 前 16 字节的
--     小写 hex（32 字符）；本表不保存任何私钥或明文票据；
--   * 撤销只写入 revoked_at / revoked_by，不物理删除，旧记录保留供审计与设备列表展示；
--   * device_proof_nonces 只保存 nonce 的 SHA-256 hex 与过期时间，全局唯一；
--     过期行由写入方清理。票据本身不落库（单实例内存票据，只存哈希）。
CREATE TABLE IF NOT EXISTS devices
(
    tenant_id INTEGER NOT NULL CHECK (tenant_id > 0),
    user_id TEXT NOT NULL CHECK (length(trim(user_id)) > 0 AND length(user_id) <= 128),
    device_id TEXT NOT NULL CHECK (
        length(trim(device_id)) > 0 AND length(device_id) <= 128
    ),
    algorithm TEXT NOT NULL CHECK (algorithm IN ('ed25519')),
    key_id TEXT NOT NULL CHECK (length(key_id) = 32),
    public_key TEXT NOT NULL CHECK (
        length(public_key) BETWEEN 1 AND 256 AND length(trim(public_key)) = length(public_key)
    ),
    created_at INTEGER NOT NULL CHECK (created_at >= 0),
    updated_at INTEGER NOT NULL CHECK (updated_at >= 0),
    last_seen_at INTEGER CHECK (last_seen_at IS NULL OR last_seen_at >= 0),
    revoked_at INTEGER CHECK (revoked_at IS NULL OR revoked_at >= 0),
    revoked_by TEXT,
    PRIMARY KEY (tenant_id, user_id, device_id),
    CHECK (
        (revoked_at IS NULL AND revoked_by IS NULL)
        OR (revoked_at IS NOT NULL AND revoked_by IS NOT NULL)
    )
);

CREATE INDEX IF NOT EXISTS idx_devices_tenant_user_created
    ON devices (tenant_id, user_id, created_at DESC, device_id ASC);

CREATE INDEX IF NOT EXISTS idx_devices_tenant_device
    ON devices (tenant_id, device_id);

CREATE TABLE IF NOT EXISTS device_proof_nonces
(
    nonce_hash TEXT NOT NULL PRIMARY KEY CHECK (length(nonce_hash) = 64),
    expires_at INTEGER NOT NULL CHECK (expires_at >= 0)
);

CREATE INDEX IF NOT EXISTS idx_device_proof_nonces_expires
    ON device_proof_nonces (expires_at);
