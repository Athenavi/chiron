-- Chiron 桌面本地存储 schema，版本 5：按用户 / 租户隔离的 UI 偏好。
-- 偏好键是 (tenant_id, user_id)，与全局、无作用域的 settings 表完全分开。
-- value 保存 {"theme":...,"language":...} JSON 文本：
--   * 主题/语言只接受枚举内的取值，下方 CHECK 兜底拦截直接 SQL 写入；
--   * 字节上限 1024，避免把偏好表当作无界 JSON 存储；
--   * 读取时由仓储用拒绝未知字段的结构反序列化，未知字段/非法值 fail-closed。
-- 没有记录时表示“使用默认值”，由仓储返回默认偏好，不预先写入行。
CREATE TABLE IF NOT EXISTS user_preferences (
    tenant_id INTEGER NOT NULL CHECK (tenant_id > 0),
    user_id TEXT NOT NULL CHECK (length(trim(user_id)) > 0),
    value TEXT NOT NULL CHECK (
        json_valid(value)
        AND length(CAST(value AS BLOB)) <= 1024
        AND json_extract(value, '$.theme') IN ('chiron-light', 'chiron-dark')
        AND json_extract(value, '$.language') IN ('zh-CN', 'en-US', 'ar')
    ),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (tenant_id, user_id)
);

-- 支撑按租户查看最近更新的偏好记录（维护 / 诊断用）。
CREATE INDEX IF NOT EXISTS idx_user_preferences_tenant_updated
    ON user_preferences (tenant_id, updated_at DESC);
