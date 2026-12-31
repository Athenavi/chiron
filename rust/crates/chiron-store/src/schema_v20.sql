-- Chiron 本地存储 schema，版本 20：知识库文档的真实分块与摄取任务。
-- 只新建 knowledge_chunks / ingest_jobs 两张表及其索引、触发器，不改写 v1–v19 的任何表或数据；
-- 所有对象使用 IF NOT EXISTS，脚本可重复执行。
--
-- 语义与安全边界：
--   * 分块与任务都按 (tenant_id, user_id) 隔离，并通过触发器要求与所属知识文档一致；
--   * 删除文档（或删除知识库经外键级联删除文档）时，chunks 与 jobs 经外键 ON DELETE CASCADE 清理；
--   * chunk 的 char_offset / byte_offset 指向文档正文中的真实位置，content 是真实切片原文；
--   * content_hash 是 FNV-1a 64 位的 16 位十六进制文本（确定性内容指纹，不是加密摘要）；
--   * 可选 FTS5 索引由 knowledge_ingest 模块在运行时尽力创建（本脚本不依赖 FTS5 是否存在）。
CREATE TABLE IF NOT EXISTS knowledge_chunks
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
    doc_id TEXT NOT NULL
    REFERENCES knowledge_documents
(
    id
) ON DELETE CASCADE,
    kb_id TEXT NOT NULL
    REFERENCES knowledge_bases
(
    id
)
  ON DELETE CASCADE,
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
)) > 0),
    chunk_index INTEGER NOT NULL
    CHECK
(
    typeof
(
    chunk_index
) = 'integer' AND chunk_index >= 0),
    content TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    content
)) > 0
    AND length
(
    CAST
(
    content AS
    BLOB
)) <= 32768
    AND instr
(
    content,
    char
(
    0
)) = 0),
    content_hash TEXT NOT NULL
    CHECK
(
    length
(
    content_hash
) = 16),
    char_count INTEGER NOT NULL
    CHECK
(
    typeof
(
    char_count
) = 'integer' AND char_count > 0),
    byte_count INTEGER NOT NULL
    CHECK
(
    typeof
(
    byte_count
) = 'integer' AND byte_count > 0),
    char_offset INTEGER NOT NULL
    CHECK
(
    typeof
(
    char_offset
) = 'integer' AND char_offset >= 0),
    byte_offset INTEGER NOT NULL
    CHECK
(
    typeof
(
    byte_offset
) = 'integer' AND byte_offset >= 0),
    heading TEXT
    CHECK
(
    heading
    IS
    NULL
    OR (
    length (
    trim
(
    heading
)) BETWEEN 1 AND 200 AND instr
(
    heading,
    char
(
    0
)) = 0)),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    UNIQUE
(
    doc_id,
    chunk_index
)
    );

-- 按文档顺序列 chunks / 删除文档时级联查找。
CREATE INDEX IF NOT EXISTS idx_knowledge_chunks_owner_doc_index
    ON knowledge_chunks (tenant_id, user_id, doc_id, chunk_index);

-- 按知识库过滤 chunks。
CREATE INDEX IF NOT EXISTS idx_knowledge_chunks_owner_kb
    ON knowledge_chunks (tenant_id, user_id, kb_id);

-- chunk 的归属必须与所属文档完全一致，避免绕过仓储 API 写入“跨用户 / 跨租户”的分块。
CREATE TRIGGER IF NOT EXISTS knowledge_chunks_scope_insert
BEFORE INSERT ON knowledge_chunks
WHEN NOT EXISTS (
    SELECT 1 FROM knowledge_documents d
    WHERE d.id = NEW.doc_id
      AND d.kb_id = NEW.kb_id
      AND d.tenant_id = NEW.tenant_id
      AND d.user_id = NEW.user_id
)
BEGIN
SELECT RAISE(ABORT, 'knowledge chunk scope must match its document');
END;

-- 归属列创建后不可改写；chunk 的正文与偏移同样不可改写（重建 = 删除后重新插入）。
CREATE TRIGGER IF NOT EXISTS knowledge_chunks_scope_immutable
BEFORE
UPDATE OF doc_id, kb_id, tenant_id, user_id, content, chunk_index, char_offset, byte_offset
ON knowledge_chunks
    WHEN NEW.doc_id IS NOT OLD.doc_id
    OR NEW.kb_id IS NOT OLD.kb_id
    OR NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
    OR NEW.content IS NOT OLD.content
    OR NEW.chunk_index IS NOT OLD.chunk_index
    OR NEW.char_offset IS NOT OLD.char_offset
    OR NEW.byte_offset IS NOT OLD.byte_offset
BEGIN
SELECT RAISE(ABORT, 'knowledge chunk scope and content are immutable');
END;

CREATE TABLE IF NOT EXISTS ingest_jobs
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
    doc_id TEXT NOT NULL
    REFERENCES knowledge_documents
(
    id
) ON DELETE CASCADE,
    kb_id TEXT NOT NULL
    REFERENCES knowledge_bases
(
    id
)
  ON DELETE CASCADE,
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
)) > 0),
    status TEXT NOT NULL
    CHECK
(
    status
    IN
(
    'queued',
    'running',
    'succeeded',
    'failed'
)),
    total_chunks INTEGER NOT NULL DEFAULT 0
    CHECK
(
    typeof
(
    total_chunks
) = 'integer' AND total_chunks >= 0),
    processed_chunks INTEGER NOT NULL DEFAULT 0
    CHECK
(
    typeof
(
    processed_chunks
) = 'integer' AND processed_chunks >= 0),
    progress INTEGER NOT NULL DEFAULT 0
    CHECK
(
    typeof
(
    progress
) = 'integer' AND progress BETWEEN 0 AND 100),
    error TEXT
    CHECK
(
    error
    IS
    NULL
    OR (
    length
(
    error
) BETWEEN 1 AND 500 AND instr
(
    error,
    char
(
    0
)) = 0)),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    started_at INTEGER,
    finished_at INTEGER,
    updated_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    updated_at
) = 'integer' AND updated_at >= created_at),
    CHECK
(
    processed_chunks
    <=
    total_chunks
    OR
    total_chunks =
    0
)
    );

-- 每篇文档最近一次摄取任务（按创建时间倒序）。
CREATE INDEX IF NOT EXISTS idx_ingest_jobs_owner_doc_created
    ON ingest_jobs (tenant_id, user_id, doc_id, created_at DESC, id DESC);

-- 按任务 id 查询（含归属过滤）。
CREATE INDEX IF NOT EXISTS idx_ingest_jobs_owner
    ON ingest_jobs (tenant_id, user_id, id);

-- 任务的归属必须与所属文档完全一致。
CREATE TRIGGER IF NOT EXISTS ingest_jobs_scope_insert
BEFORE INSERT ON ingest_jobs
WHEN NOT EXISTS (
    SELECT 1 FROM knowledge_documents d
    WHERE d.id = NEW.doc_id
      AND d.kb_id = NEW.kb_id
      AND d.tenant_id = NEW.tenant_id
      AND d.user_id = NEW.user_id
)
BEGIN
SELECT RAISE(ABORT, 'ingest job scope must match its document');
END;

-- 归属列创建后不可改写。
CREATE TRIGGER IF NOT EXISTS ingest_jobs_scope_immutable
BEFORE
UPDATE OF doc_id, kb_id, tenant_id, user_id
ON ingest_jobs
    WHEN NEW.doc_id IS NOT OLD.doc_id
    OR NEW.kb_id IS NOT OLD.kb_id
    OR NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
BEGIN
SELECT RAISE(ABORT, 'ingest job scope is immutable');
END;
