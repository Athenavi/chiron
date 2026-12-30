-- Chiron 桌面本地存储 schema，版本 8：按 (tenant_id, user_id) 隔离的知识库与纯文本文档。
-- 该迁移只新建 knowledge_bases / knowledge_documents 两张表及其索引、触发器，
-- 不改写 v1–v7 的任何表或数据；所有对象使用 IF NOT EXISTS，脚本可重复执行。
-- 当前切片只保存用户直接输入的 UTF-8 文本 / Markdown：没有附件上传、PDF 解析、crawler、
-- embedding 或向量检索；检索是对 title / content 的真实 LIKE 关键词匹配（见 knowledge.rs）。
-- 文档同时保存 kb_id 与 tenant_id / user_id：写入时由触发器要求与所属知识库一致，
-- 读取时所有查询都同时匹配 tenant_id 与 user_id，跨用户 / 跨租户的 id 一律按不存在处理。
-- 删除知识库通过外键级联删除其全部文档（连接已启用 PRAGMA foreign_keys = ON）。
CREATE TABLE IF NOT EXISTS knowledge_bases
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
    name TEXT NOT NULL CHECK
(
    length (
    trim
(
    name
)) > 0 AND length
(
    name
) <= 200),
    description TEXT NOT NULL DEFAULT '' CHECK
(
    length
(
    description
) <= 1000),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    created_at
)
    );

-- 知识库列表：按归属与更新时间倒序（同毫秒按 id 倒序）。
CREATE INDEX IF NOT EXISTS idx_knowledge_bases_owner_updated
    ON knowledge_bases (tenant_id, user_id, updated_at DESC, id DESC);

CREATE TABLE IF NOT EXISTS knowledge_documents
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
    kb_id TEXT NOT NULL CHECK
(
    length (
    trim
(
    kb_id
)) > 0)
    REFERENCES knowledge_bases
(
    id
) ON DELETE CASCADE,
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
    title TEXT NOT NULL CHECK
(
    length (
    trim
(
    title
)) > 0 AND length
(
    title
) <= 200),
    content TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    content
)) > 0 AND length
(
    CAST
(
    content AS
    BLOB
)) <= 32768),
    format TEXT NOT NULL CHECK
(
    format
    IN
(
    'markdown',
    'text'
)),
    source TEXT CHECK
(
    source
    IS
    NULL
    OR (
    length (
    trim
(
    source
)) > 0 AND length
(
    source
) <= 300)),
    tags TEXT NOT NULL DEFAULT '[]'
    CHECK
(
    json_valid
(
    tags
) AND json_type
(
    tags
) = 'array' AND length
(
    CAST
(
    tags AS
    BLOB
)) <= 2048),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    created_at
)
    );

-- 文档列表：按知识库与归属过滤、按更新时间倒序。
CREATE INDEX IF NOT EXISTS idx_knowledge_documents_owner_kb_updated
    ON knowledge_documents (tenant_id, user_id, kb_id, updated_at DESC, id DESC);

-- 删除知识库时级联清理文档的外键索引。
CREATE INDEX IF NOT EXISTS idx_knowledge_documents_kb
    ON knowledge_documents (kb_id);

-- 文档的归属必须与所属知识库一致，避免绕过仓储 API 写入“跨用户”文档。
CREATE TRIGGER IF NOT EXISTS knowledge_documents_scope_insert
BEFORE INSERT ON knowledge_documents
WHEN NOT EXISTS (
    SELECT 1 FROM knowledge_bases kb
    WHERE kb.id = NEW.kb_id
      AND kb.tenant_id = NEW.tenant_id
      AND kb.user_id = NEW.user_id
)
BEGIN
SELECT RAISE(ABORT, 'knowledge document scope must match its knowledge base');
END;

-- 归属列创建后不可改写；标题 / 正文 / 标签等普通字段的更新不受影响。
CREATE TRIGGER IF NOT EXISTS knowledge_documents_scope_immutable
BEFORE
UPDATE OF kb_id, tenant_id, user_id
ON knowledge_documents
    WHEN NEW.kb_id IS NOT OLD.kb_id
    OR NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
BEGIN
SELECT RAISE(ABORT, 'knowledge document scope is immutable');
END;
