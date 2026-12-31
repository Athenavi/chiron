-- Chiron 本地存储 schema，版本 17：按 (tenant_id, user_id) 隔离的两步验证（TOTP）状态与恢复码。
-- 本迁移只新建 user_two_factor / user_two_factor_recovery_codes 表、索引与作用域触发器，
-- 并新增一条“用户跨租户移动时 2FA 状态随行迁移”的触发器；不修改 v1–v16 已有数据。
-- 所有对象使用 IF NOT EXISTS，脚本可重复执行。
--
-- 语义与安全边界：
--   * TOTP 密钥绝不落明文。secret_enc / pending_secret_enc 是网关用认证加密（当前为
--     AES-256-GCM，AAD 绑定 user_id + active/pending；不绑定 tenant 以便租户迁移后仍能解密）
--     产生的密文 BLOB；
--     存储层不持有解密密钥、不解析或记录密文内容，只校验长度形态；
--   * 待启用（pending）密钥与已启用密钥分开保存：setup 只写 pending_secret_enc；enable
--     在用户提交有效 TOTP 后由网关原子地切换到 secret_enc 并清空 pending；已启用时
--     不允许存在 pending 密钥；
--   * enabled 必须与 secret_enc / enabled_at 同时存在或同时为空，避免“声称已启用却没有
--     密钥”的半启用状态；解除启用会清空两个密钥、时间步与恢复码，因此不会锁死账号；
--   * last_used_step 记录已接受的 TOTP 时间步，同一用户只能接受严格更大的时间步；
--     该比较与更新在同一 IMMEDIATE 事务内完成，并发重放只有一个能成功；
--   * 恢复码只保存不可逆哈希（网关生成的高熵一次性码 + 每码独立随机盐的摘要）；明文只在
--     启用/重新生成响应中出现一次。used_at 一旦写入即不可再次消费；
--   * 恢复码与 2FA 状态都按 tenant_id + user_id 等值限定；触发器要求对应用户存在且租户
--     一致，跨租户/跨用户的直接写入会被数据库拒绝；用户删除时级联删除恢复码与状态；
--   * 用户 tenant_id 变化时，2FA 状态与恢复码的 tenant_id 随之迁移（AFTER UPDATE 触发器），
--     不会因“换了租户”而悄悄丢失第二因素保护。
CREATE TABLE IF NOT EXISTS user_two_factor
(
    tenant_id
    INTEGER
    NOT
    NULL
    CHECK (
    typeof
(
    tenant_id
) = 'integer' AND tenant_id > 0),
    user_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    user_id
)) > 0 AND length
(
    user_id
) <= 128),
    enabled INTEGER NOT NULL DEFAULT 0
    CHECK
(
    enabled
    IN
(
    0,
    1
)),
    secret_enc BLOB
    CHECK
(
    secret_enc
    IS
    NULL
    OR (
    typeof
(
    secret_enc
) = 'blob' AND length
(
    secret_enc
) BETWEEN 40 AND 4096)),
    pending_secret_enc BLOB
    CHECK
(
    pending_secret_enc
    IS
    NULL
    OR (
    typeof
(
    pending_secret_enc
) = 'blob'
    AND length
(
    pending_secret_enc
) BETWEEN 40 AND 4096)),
    last_used_step INTEGER NOT NULL DEFAULT 0
    CHECK
(
    typeof
(
    last_used_step
) = 'integer' AND last_used_step >= 0),
    enabled_at INTEGER
    CHECK
(
    enabled_at
    IS
    NULL
    OR (
    typeof
(
    enabled_at
) = 'integer' AND enabled_at >= 0)),
    pending_created_at INTEGER
    CHECK
(
    pending_created_at
    IS
    NULL
    OR (
    typeof
(
    pending_created_at
) = 'integer' AND pending_created_at >= 0)),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    updated_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    updated_at
) = 'integer' AND updated_at >= 0),
    PRIMARY KEY
(
    tenant_id,
    user_id
),
    FOREIGN KEY
(
    user_id
) REFERENCES users
(
    id
) ON DELETE CASCADE,
    CHECK
(
(
    enabled =
    0
    AND
    secret_enc
    IS
    NULL
    AND
    enabled_at
    IS
    NULL
)
    OR
(
    enabled =
    1
    AND
    secret_enc
    IS
    NOT
    NULL
    AND
    enabled_at
    IS
    NOT
    NULL
)),
    CHECK
(
    pending_secret_enc
    IS
    NULL
    OR
    enabled =
    0
),
    CHECK
(
(
    pending_secret_enc
    IS
    NULL
) =
(
    pending_created_at
    IS
    NULL
)),
    CHECK
(
    enabled =
    1
    OR
    last_used_step =
    0
)
    );

CREATE TABLE IF NOT EXISTS user_two_factor_recovery_codes
(
    id
    TEXT
    NOT
    NULL
    PRIMARY
    KEY
    CHECK (
    length (
    trim
(
    id
)) > 0 AND length
(
    id
) <= 128),
    tenant_id INTEGER NOT NULL
    CHECK
(
    typeof
(
    tenant_id
) = 'integer' AND tenant_id > 0),
    user_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    user_id
)) > 0 AND length
(
    user_id
) <= 128),
    code_hash TEXT NOT NULL UNIQUE
    CHECK
(
    length
(
    code_hash
) BETWEEN 64 AND 256),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    used_at INTEGER
    CHECK
(
    used_at
    IS
    NULL
    OR (
    typeof
(
    used_at
) = 'integer' AND used_at >= 0)),
    FOREIGN KEY
(
    user_id
) REFERENCES users
(
    id
) ON DELETE CASCADE
    );

-- 按属主查询未使用/已使用恢复码；唯一 code_hash 索引同时防止同一个摘要重复入库。
CREATE INDEX IF NOT EXISTS idx_two_factor_recovery_owner_unused
    ON user_two_factor_recovery_codes (tenant_id, user_id, created_at, id)
    WHERE used_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_two_factor_recovery_owner_used
    ON user_two_factor_recovery_codes (tenant_id, user_id, used_at)
    WHERE used_at IS NOT NULL;

-- 2FA 状态/恢复码只能属于同一租户中真实存在的用户。
CREATE TRIGGER IF NOT EXISTS user_two_factor_require_same_tenant_insert
BEFORE INSERT ON user_two_factor
WHEN NOT EXISTS (
    SELECT 1 FROM users WHERE id = NEW.user_id AND tenant_id = NEW.tenant_id
)
BEGIN
SELECT RAISE(ABORT, 'user_two_factor requires an existing user in the same tenant');
END;

CREATE TRIGGER IF NOT EXISTS user_two_factor_require_same_tenant_update
BEFORE
UPDATE OF tenant_id, user_id
ON user_two_factor
    WHEN NOT EXISTS (
    SELECT 1 FROM users WHERE id = NEW.user_id AND tenant_id = NEW.tenant_id
    )
BEGIN
SELECT RAISE(ABORT, 'user_two_factor requires an existing user in the same tenant');
END;

CREATE TRIGGER IF NOT EXISTS two_factor_recovery_require_same_tenant_insert
BEFORE INSERT ON user_two_factor_recovery_codes
WHEN NOT EXISTS (
    SELECT 1 FROM users WHERE id = NEW.user_id AND tenant_id = NEW.tenant_id
)
BEGIN
SELECT RAISE(ABORT, 'two_factor recovery codes require an existing user in the same tenant');
END;

CREATE TRIGGER IF NOT EXISTS two_factor_recovery_require_same_tenant_update
BEFORE
UPDATE OF tenant_id, user_id
ON user_two_factor_recovery_codes
    WHEN NOT EXISTS (
    SELECT 1 FROM users WHERE id = NEW.user_id AND tenant_id = NEW.tenant_id
    )
BEGIN
SELECT RAISE(ABORT, 'two_factor recovery codes require an existing user in the same tenant');
END;

-- 用户被移动到另一个租户时，把 2FA 状态与恢复码一起迁移，防止旧行留在旧租户后
-- 新租户的登录查询不到 2FA 状态而静默降级。users 先更新，因此下面的作用域触发器
-- 看到的是已迁移的用户行。
CREATE TRIGGER IF NOT EXISTS users_tenant_move_two_factor
AFTER
UPDATE OF tenant_id
ON users
    WHEN OLD.tenant_id <> NEW.tenant_id
BEGIN
UPDATE user_two_factor
SET tenant_id = NEW.tenant_id
WHERE tenant_id = OLD.tenant_id
  AND user_id = NEW.id;
UPDATE user_two_factor_recovery_codes
SET tenant_id = NEW.tenant_id
WHERE tenant_id = OLD.tenant_id
  AND user_id = NEW.id;
END;
