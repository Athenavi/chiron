-- Chiron 桌面本地存储 schema，版本 7：手动记忆条目。
-- 每条记忆按 (tenant_id, user_id) 严格隔离；scope 可为 user（用户级）或 session（会话级，
-- 必须带一个属于同一 owner + tenant 的 session_id）。所有当前条目都是用户手动创建/编辑的，
-- source 固定为 manual：没有 LLM 自动抽取、摘要生成、embedding 或向量检索。
-- content 上限 4000 字符（SQLite length 对 TEXT 计字符数），tags 为至多 16 项的 JSON 字符串数组。
-- 该迁移只新建 memories 表与索引，不改写 v1–v6 的任何表或数据；脚本可重复执行。
CREATE TABLE IF NOT EXISTS memories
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
    content TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    content
)) > 0 AND length
(
    content
) <= 4000),
    kind TEXT NOT NULL CHECK
(
    kind
    IN
(
    'fact',
    'preference',
    'summary',
    'note'
)),
    scope TEXT NOT NULL CHECK
(
    scope
    IN
(
    'user',
    'session'
)),
    session_id TEXT CHECK
(
    session_id
    IS
    NULL
    OR
    length (
    trim
(
    session_id
)) > 0),
    tags TEXT NOT NULL DEFAULT '[]'
    CHECK
(
    json_valid
(
    tags
) AND json_type
(
    tags
) = 'array' AND json_array_length
(
    tags
) <= 16),
    source TEXT NOT NULL DEFAULT 'manual' CHECK
(
    source
    IN
(
    'manual'
)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    created_at
),
    CHECK
(
(
    scope =
    'session'
    AND
    session_id
    IS
    NOT
    NULL
)
    OR
(
    scope =
    'user'
    AND
    session_id
    IS
    NULL
)
    )
    );

-- 列表 / 分页：按归属与更新时间倒序（同毫秒按 id 倒序）。
CREATE INDEX IF NOT EXISTS idx_memories_owner_updated
    ON memories (tenant_id, user_id, updated_at DESC, id DESC);

-- 按 kind / scope 过滤。
CREATE INDEX IF NOT EXISTS idx_memories_owner_kind_scope
    ON memories (tenant_id, user_id, kind, scope, updated_at DESC, id DESC);

-- 按会话过滤与删除会话后的排查。
CREATE INDEX IF NOT EXISTS idx_memories_owner_session
    ON memories (tenant_id, user_id, session_id, updated_at DESC, id DESC);
