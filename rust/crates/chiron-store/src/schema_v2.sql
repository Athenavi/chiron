-- Chiron 桌面本地存储 schema，版本 2：账号、认证令牌摘要与设置。
-- 所有时间戳为 Unix 毫秒（INTEGER）。
-- 本脚本由 migrations::apply 在事务内执行，必须保持幂等（IF NOT EXISTS）。

-- 邮箱与用户名均可为空，但至少一个非空；写入 API 会先 trim 再转小写。
-- 列上的 COLLATE NOCASE 让直接写 SQL 的 ASCII 标识也按大小写不敏感判重与匹配。
CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY NOT NULL,
    email TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
    username TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
    password_hash TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (email <> '' OR username <> '')
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_users_email
    ON users (email) WHERE email <> '';

CREATE UNIQUE INDEX IF NOT EXISTS idx_users_username
    ON users (username) WHERE username <> '';

-- 支撑 list_users 的 (created_at, id) 稳定分页顺序。
CREATE INDEX IF NOT EXISTS idx_users_created_at
    ON users (created_at ASC, id ASC);

-- 只保存令牌摘要，明文令牌不落库；用户删除时级联删除其令牌。
CREATE TABLE IF NOT EXISTS auth_tokens (
    token_hash TEXT PRIMARY KEY NOT NULL,
    user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

-- 删除用户时按 user_id 做级联查找。
CREATE INDEX IF NOT EXISTS idx_auth_tokens_user_id
    ON auth_tokens (user_id);

-- 支撑 cleanup_expired_tokens 的过期清理。
CREATE INDEX IF NOT EXISTS idx_auth_tokens_expires_at
    ON auth_tokens (expires_at);

-- value 保存 JSON 文本，写入 API 用 serde_json 序列化，CHECK 兜底拦截直接 SQL 的非法 JSON。
CREATE TABLE IF NOT EXISTS settings (
    "key" TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL CHECK (json_valid(value)),
    updated_at INTEGER NOT NULL
);
