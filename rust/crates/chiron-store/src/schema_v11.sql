-- Chiron 本地存储 schema，版本 11：按租户隔离的管理审计事件（audit_events）。
-- 本迁移只新建 audit_events 表及其索引，不修改 v1–v10 的任何表、数据或触发器；所有对象
-- 使用 IF NOT EXISTS，脚本可重复执行。升级不会回填或删除任何旧数据。
--
-- 设计约束：
--   * tenant_id 必须为正，所有读取都必须带 tenant_id 等值过滤；跨租户不可见。
--   * actor_user_id 记录发起动作的用户 id，不建外键：删除用户不能连带删除审计历史。
--   * details 是已脱敏的 JSON 对象文本（调用方/store 在写入前移除口令、令牌、密钥等字段），
--     限制 4 KiB；审计列表接口原样返回该对象，绝不回显 users 表中的口令哈希或令牌摘要。
--   * action / target_type 为短标识；target_id 允许为空（例如租户级动作）。
--   * created_at 为 Unix 毫秒时间戳；列表按时间倒序、同毫秒按 id 倒序稳定分页。
CREATE TABLE IF NOT EXISTS audit_events
(
    id TEXT NOT NULL PRIMARY KEY
        CHECK (length(trim(id)) > 0 AND length(id) <= 128),
    tenant_id INTEGER NOT NULL
        CHECK (tenant_id > 0),
    actor_user_id TEXT NOT NULL
        CHECK (length(trim(actor_user_id)) > 0 AND length(actor_user_id) <= 200),
    action TEXT NOT NULL
        CHECK (length(trim(action)) > 0 AND length(action) <= 100),
    target_type TEXT NOT NULL
        CHECK (length(trim(target_type)) > 0 AND length(target_type) <= 64),
    target_id TEXT NOT NULL DEFAULT ''
        CHECK (length(target_id) <= 200),
    details TEXT NOT NULL DEFAULT '{}'
        CHECK (json_valid(details)
            AND json_type(details) = 'object'
            AND length(CAST(details AS BLOB)) <= 4096),
    created_at INTEGER NOT NULL
        CHECK (typeof(created_at) = 'integer' AND created_at >= 0)
);

-- 当前租户的审计列表：按时间倒序、同毫秒按 id 倒序。
CREATE INDEX IF NOT EXISTS idx_audit_events_tenant_created
    ON audit_events (tenant_id, created_at DESC, id DESC);

-- 按动作过滤（可选）。
CREATE INDEX IF NOT EXISTS idx_audit_events_tenant_action_created
    ON audit_events (tenant_id, action, created_at DESC, id DESC);

-- 按目标对象追踪（可选）。
CREATE INDEX IF NOT EXISTS idx_audit_events_tenant_target_created
    ON audit_events (tenant_id, target_type, target_id, created_at DESC, id DESC);
