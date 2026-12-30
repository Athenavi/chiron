-- Chiron 桌面本地存储 schema，版本 6：系统通知。
-- 通知只能由真实系统事件产生（回合进入 failed 终态、启动时恢复被中断的 running 回合），
-- 按 (tenant_id, user_id) 严格隔离；没有客户端创建通知的表单，也没有 seed/演示数据。
-- kind 只允许两种真实系统来源：CHECK 在数据库层拒绝其它类型（例如支付/套餐/演示通知）。
-- (tenant_id, user_id, dedupe_key) 唯一：同一回合的同一 kind 只会存在一条通知，
-- 生产者（与回合终态写入处于同一事务）重复执行也不会产生第二条。
-- 会话或回合被删除时，对应通知随外键级联清理，避免留下指向不存在会话的死链接。
CREATE TABLE IF NOT EXISTS notifications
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
)) > 0),
    tenant_id INTEGER NOT NULL CHECK
(
    tenant_id >
    0
),
    user_id TEXT NOT NULL CHECK
(
    length (
    trim
(
    user_id
)) > 0),
    kind TEXT NOT NULL CHECK
(
    kind
    IN
(
    'turn_failed',
    'turn_interrupted'
)),
    session_id TEXT NOT NULL CHECK
(
    length (
    trim
(
    session_id
)) > 0)
    REFERENCES sessions
(
    id
) ON DELETE CASCADE,
    turn_id TEXT NOT NULL CHECK
(
    length (
    trim
(
    turn_id
)) > 0)
    REFERENCES turns
(
    id
)
  ON DELETE CASCADE,
    detail TEXT CHECK
(
    detail
    IS
    NULL
    OR
    length
(
    detail
) <= 500),
    dedupe_key TEXT NOT NULL CHECK
(
    length (
    trim
(
    dedupe_key
)) > 0),
    read_at INTEGER,
    created_at INTEGER NOT NULL,
    UNIQUE
(
    tenant_id,
    user_id,
    dedupe_key
)
    );

-- 列表 / 分页：按归属倒序（created_at 降序，同毫秒按 id 降序）。
CREATE INDEX IF NOT EXISTS idx_notifications_owner_created
    ON notifications (tenant_id, user_id, created_at DESC, id DESC);

-- 未读计数与未读过滤。
CREATE INDEX IF NOT EXISTS idx_notifications_owner_unread
    ON notifications (tenant_id, user_id, read_at)
    WHERE read_at IS NULL;

-- 删除会话时按归属清理通知的外键索引。
CREATE INDEX IF NOT EXISTS idx_notifications_session
    ON notifications (session_id);
