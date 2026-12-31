-- Chiron 本地存储 schema，版本 16：按 (tenant_id, user_id) 隔离的用户 API Key 元数据。
-- 本迁移只新建 api_keys 表及其索引，不修改 v1–v15 的任何表、数据或触发器；
-- 所有对象使用 IF NOT EXISTS，脚本可重复执行。
--
-- 语义与安全边界：
--   * 明文 API Key 只在创建响应中返回一次，由网关用操作系统 CSPRNG 生成；本表只保存
--     明文的 SHA-256 小写十六进制摘要（key_hash），绝不保存明文、可逆密文或密钥材料；
--   * key_prefix / key_suffix 用于列表展示（如 chiron_ak_ab12…cd34），它们只是非秘密的
--     展示标识，不能用于认证；认证只按完整 key_hash 等值查找；
--   * scopes 是受支持权限点的 JSON 数组（当前仅 chat:read / chat:write / tools:execute），
--     不允许管理权限；有效权限还必须同时受创建者当前角色限制（由网关在鉴权时再次校验）；
--   * 所有列表 / 撤销 / 管理查询必须同时带 tenant_id 与 user_id 等值过滤，跨用户 / 租户
--     返回不存在（不泄漏 id 是否存在）；
--   * 撤销只写入 revoked_at，不物理删除，保留审计与“建过哪些 key”的历史；
--     已撤销的 key 在认证查询中立即不可见；
--   * last_used_at 记录最近一次成功通过 key_hash 认证的时间，由认证路径更新。
CREATE TABLE IF NOT EXISTS api_keys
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
    tenant_id >
    0
),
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
    name TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    name
)) > 0 AND length
(
    name
) <= 128),
    key_hash TEXT NOT NULL UNIQUE
    CHECK
(
    length
(
    key_hash
) = 64 AND key_hash NOT GLOB '*[^0-9a-f]*'),
    key_prefix TEXT NOT NULL
    CHECK
(
    length
(
    key_prefix
) BETWEEN 1 AND 32
    AND key_prefix NOT GLOB '*[^A-Za-z0-9_]*'),
    key_suffix TEXT NOT NULL
    CHECK
(
    length
(
    key_suffix
) BETWEEN 1 AND 16
    AND key_suffix NOT GLOB '*[^A-Za-z0-9_]*'),
    scopes TEXT NOT NULL
    CHECK
(
    json_valid
(
    scopes
)
    AND json_type
(
    scopes
) = 'array'
    AND length
(
    scopes
) BETWEEN 5 AND 512),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    last_used_at INTEGER
    CHECK
(
    last_used_at
    IS
    NULL
    OR (
    typeof
(
    last_used_at
) = 'integer' AND last_used_at >= 0)),
    revoked_at INTEGER
    CHECK
(
    revoked_at
    IS
    NULL
    OR (
    typeof
(
    revoked_at
) = 'integer' AND revoked_at >= 0))
    );

-- 某个用户的 key 列表（含已吊销）：按创建时间倒序、同毫秒按 id 倒序稳定排列。
CREATE INDEX IF NOT EXISTS idx_api_keys_owner_created
    ON api_keys (tenant_id, user_id, created_at DESC, id DESC);
