-- Chiron 本地存储 schema，版本 23：Memory 自动化（确定性规则抽取、候选审核、来源追踪、
-- 哈希去重整理、导入导出与保留）。
--
-- 真实性边界：本版本不创建 memory_embeddings / 向量索引表。仓库没有真实 embedding 模型，
-- 因此不伪造向量或语义相似度；抽取完全由 memory_automation 中的确定性规则完成，
-- 检索仍是 memory 模块既有的关键词 LIKE。
--
-- 语义与安全边界：
--   * 所有表冗余 tenant_id / user_id，仓储的读、写、删都同时匹配已认证用户与租户；
--   * memories 表由 migrations::apply_v23 以“改名 → 新建 → 复制 → 删旧 → 重建索引”的方式重建：
--     新增可空列 superseded_by / content_hash，并把 source 的允许值扩展为
--     manual / extraction / import。旧行全部保留（新列为 NULL，source 仍为 manual）。
--     因为需要按旧列布局选择复制语句，memories 的 CREATE 不在本脚本里，而在 apply_v23 中；
--   * memory_candidates 保存一次规则命中的候选（pending / accepted / rejected）。
--     content_hash 为规范化内容（小写、去标点、折叠空白）的 SHA-256；同一 owner 下唯一，
--     保证重复抽取与重复导入幂等。接受候选时若已有相同 hash 的活跃记忆，则只合并标签并
--     关联到已有记忆，不新建第二行；
--   * memory_sources 保存来源快照：会话 id、消息 id / seq / 角色、内容摘要（≤240 字符）与
--     来源消息绑定的附件元数据（id / 文件名 / 类型 / 大小）。它们刻意不设指向
--     sessions / messages / attachments 的外键：删除会话或消息后，记忆及其来源元数据仍可
--     追溯（快照保留）；删除记忆、清理记忆或拒绝候选时才删除对应来源行；
--   * 待审核候选 30 天后过期、已拒绝候选在决定 30 天后可被保留策略回收（见 memory_automation）；
--     已接受候选跟随其记忆，记忆被删除 / 清理时一并删除；
--   * 全部对象使用 IF NOT EXISTS，脚本可重复执行。

CREATE TABLE IF NOT EXISTS memory_sources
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
) <= 64),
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
    memory_id TEXT CHECK
(
    memory_id
    IS
    NULL
    OR (
    length (
    trim
(
    memory_id
)) > 0 AND length
(
    memory_id
) <= 64)
    ),
    candidate_id TEXT CHECK
(
    candidate_id
    IS
    NULL
    OR (
    length (
    trim
(
    candidate_id
)) > 0 AND length
(
    candidate_id
) <= 64)
    ),
    session_id TEXT NOT NULL CHECK
(
    length (
    trim
(
    session_id
)) > 0),
    message_id TEXT CHECK
(
    message_id
    IS
    NULL
    OR
    length (
    trim
(
    message_id
)) > 0
    ),
    message_seq INTEGER,
    message_role TEXT,
    excerpt TEXT NOT NULL DEFAULT '' CHECK
(
    length
(
    excerpt
) <= 240),
    attachment_id TEXT CHECK
(
    attachment_id
    IS
    NULL
    OR (
    length (
    trim
(
    attachment_id
)) > 0 AND length
(
    attachment_id
) <= 128)
    ),
    attachment_name TEXT CHECK
(
    attachment_name
    IS
    NULL
    OR
    length
(
    attachment_name
) <= 255
    ),
    attachment_media_type TEXT CHECK
(
    attachment_media_type
    IS
    NULL
    OR
    length
(
    attachment_media_type
) <= 64
    ),
    attachment_size INTEGER CHECK
(
    attachment_size
    IS
    NULL
    OR (
    typeof
(
    attachment_size
) = 'integer' AND attachment_size > 0)
    ),
    created_at INTEGER NOT NULL CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    CHECK
(
    memory_id
    IS
    NOT
    NULL
    OR
    candidate_id
    IS
    NOT
    NULL
)
    );

CREATE INDEX IF NOT EXISTS idx_memory_sources_owner_memory
    ON memory_sources (tenant_id, user_id, memory_id, created_at, id);

CREATE INDEX IF NOT EXISTS idx_memory_sources_owner_candidate
    ON memory_sources (tenant_id, user_id, candidate_id, created_at, id);

CREATE INDEX IF NOT EXISTS idx_memory_sources_owner_session
    ON memory_sources (tenant_id, user_id, session_id, created_at, id);

CREATE TABLE IF NOT EXISTS memory_candidates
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
) <= 64),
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
    session_id TEXT NOT NULL CHECK
(
    length (
    trim
(
    session_id
)) > 0),
    message_id TEXT CHECK
(
    message_id
    IS
    NULL
    OR
    length (
    trim
(
    message_id
)) > 0
    ),
    message_seq INTEGER,
    content TEXT NOT NULL CHECK
(
    length (
    trim
(
    content
)) > 0 AND length
(
    content
) <= 300
    ),
    content_hash TEXT NOT NULL CHECK
(
    length
(
    content_hash
) = 64 AND content_hash NOT GLOB '*[^0-9a-f]*'
    ),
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
    target_session_id TEXT CHECK
(
    target_session_id
    IS
    NULL
    OR
    length (
    trim
(
    target_session_id
)) > 0
    ),
    tags TEXT NOT NULL DEFAULT '[]' CHECK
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
) <= 16
    ),
    confidence REAL NOT NULL CHECK
(
    confidence
    >=
    0.0
    AND
    confidence
    <=
    1.0
),
    reason TEXT NOT NULL CHECK
(
    length (
    trim
(
    reason
)) > 0 AND length
(
    reason
) <= 120
    ),
    status TEXT NOT NULL DEFAULT 'pending' CHECK
(
    status
    IN
(
    'pending',
    'accepted',
    'rejected'
)
    ),
    source_excerpt TEXT NOT NULL DEFAULT '' CHECK
(
    length
(
    source_excerpt
) <= 240),
    memory_id TEXT CHECK
(
    memory_id
    IS
    NULL
    OR (
    length (
    trim
(
    memory_id
)) > 0 AND length
(
    memory_id
) <= 64)
    ),
    rejected_reason TEXT CHECK
(
    rejected_reason
    IS
    NULL
    OR (
    length (
    trim
(
    rejected_reason
)) > 0 AND length
(
    rejected_reason
) <= 240)
    ),
    created_at INTEGER NOT NULL CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    decided_at INTEGER CHECK
(
    decided_at
    IS
    NULL
    OR (
    typeof
(
    decided_at
) = 'integer' AND decided_at >= created_at)
    ),
    expires_at INTEGER CHECK
(
    expires_at
    IS
    NULL
    OR (
    typeof
(
    expires_at
) = 'integer' AND expires_at >= created_at)
    ),
    CHECK
(
(
    scope =
    'session'
    AND
    target_session_id
    IS
    NOT
    NULL
)
    OR
(
    scope =
    'user'
    AND
    target_session_id
    IS
    NULL
)
    ),
    CHECK
(
(
    status =
    'pending'
    AND
    memory_id
    IS
    NULL
    AND
    decided_at
    IS
    NULL
    AND
    rejected_reason
    IS
    NULL
)
    OR
(
    status =
    'accepted'
    AND
    memory_id
    IS
    NOT
    NULL
    AND
    decided_at
    IS
    NOT
    NULL
    AND
    rejected_reason
    IS
    NULL
)
    OR
(
    status =
    'rejected'
    AND
    memory_id
    IS
    NULL
    AND
    decided_at
    IS
    NOT
    NULL
    AND
    rejected_reason
    IS
    NOT
    NULL
)
    )
    );

-- 同一 owner 下同一规范化内容只允许一个候选（无论状态），重复抽取直接跳过。
CREATE UNIQUE INDEX IF NOT EXISTS uq_memory_candidates_owner_hash
    ON memory_candidates (tenant_id, user_id, content_hash);

CREATE INDEX IF NOT EXISTS idx_memory_candidates_owner_created
    ON memory_candidates (tenant_id, user_id, created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_memory_candidates_owner_status
    ON memory_candidates (tenant_id, user_id, status, created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_memory_candidates_owner_session
    ON memory_candidates (tenant_id, user_id, session_id, created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_memory_candidates_memory
    ON memory_candidates (memory_id) WHERE memory_id IS NOT NULL;

-- memories 索引：重建表时旧索引随旧表删除，因此这里带 IF NOT EXISTS 地重新建立。
CREATE INDEX IF NOT EXISTS idx_memories_owner_updated
    ON memories (tenant_id, user_id, updated_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_memories_owner_kind_scope
    ON memories (tenant_id, user_id, kind, scope, updated_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_memories_owner_session
    ON memories (tenant_id, user_id, session_id, updated_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_memories_owner_content_hash
    ON memories (tenant_id, user_id, content_hash);

-- superseded_by 只能指向同一 owner 的活跃记忆（合并 / 替代只发生在同一用户 + 租户内）。
CREATE TRIGGER IF NOT EXISTS memories_superseded_by_require_owned_insert
BEFORE INSERT ON memories
WHEN NEW.superseded_by IS NOT NULL
    AND NOT EXISTS (
        SELECT 1 FROM memories t
        WHERE t.id = NEW.superseded_by
          AND t.tenant_id = NEW.tenant_id
          AND t.user_id = NEW.user_id
          AND t.superseded_by IS NULL
    )
BEGIN
SELECT RAISE(ABORT, 'superseded_by must reference an active memory of the same owner');
END;

CREATE TRIGGER IF NOT EXISTS memories_superseded_by_require_owned_update
BEFORE
UPDATE OF superseded_by
ON memories
    WHEN NEW.superseded_by IS NOT NULL
    AND (
    NEW.superseded_by = NEW.id
    OR NOT EXISTS (
    SELECT 1 FROM memories t
    WHERE t.id = NEW.superseded_by
    AND t.tenant_id = NEW.tenant_id
    AND t.user_id = NEW.user_id
    AND t.superseded_by IS NULL
    )
    )
BEGIN
SELECT RAISE(ABORT, 'superseded_by must reference an active memory of the same owner');
END;
