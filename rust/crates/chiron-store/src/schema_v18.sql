-- Chiron 本地存储 schema，版本 18：按 (tenant_id, user_id, session_id) 隔离的 Chat 附件元数据。
-- 真实字节存于服务端附件目录（storage_key 是服务端生成的 opaque 键），数据库不保存 base64、
-- 客户端路径或附件正文。所有对象使用 IF NOT EXISTS，脚本可重复执行；不修改 v1–v17 的数据。
--
-- 语义与安全边界：
--   * 附件必须属于同一租户、同一用户的会话（触发器校验 sessions.owner_id / tenant_id）；
--   * message_id 为空表示“已上传未绑定”（state = pending，即孤儿清理候选）；
--     绑定到消息后 state = bound，字节与展示元数据不可变；
--   * 已绑定的附件不能改绑到另一条消息（触发器拒绝）；消息被删除时外键把 message_id
--     置空，附件回到 pending，由调用方决定删除或清理；
--   * 会话被删除时附件行随外键级联删除；磁盘文件由仓储在删除会话时清理，残留文件可由
--     purge_orphan_files 按“文件存在但数据库无行”回收；
--   * 类型、单文件大小、sha256 形态与 storage_key 形态都由 CHECK 兜底；
--     size 上限 524288 = 512 KiB，与 ATTACHMENT_MAX_BYTES 一致。
CREATE TABLE IF NOT EXISTS attachments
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
    session_id TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    session_id
)) > 0 AND length
(
    session_id
) <= 128),
    message_id TEXT
    CHECK
(
    message_id
    IS
    NULL
    OR (
    length (
    trim
(
    message_id
)) > 0 AND length
(
    message_id
) <= 128)),
    filename TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    filename
)) > 0 AND length
(
    filename
) <= 255),
    media_type TEXT NOT NULL
    CHECK
(
    media_type
    IN
(
    'text/plain',
    'text/markdown',
    'application/json',
    'image/png',
    'image/jpeg',
    'image/webp',
    'image/gif'
)),
    size INTEGER NOT NULL
    CHECK
(
    typeof
(
    size
) = 'integer' AND size > 0 AND size <= 524288),
    sha256 TEXT NOT NULL
    CHECK
(
    length
(
    sha256
) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    storage_key TEXT NOT NULL UNIQUE
    CHECK
(
    length
(
    storage_key
) BETWEEN 8 AND 64 AND storage_key GLOB 'att_*'),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    state TEXT GENERATED ALWAYS AS
(
    CASE
    WHEN
    message_id
    IS
    NULL
    THEN
    'pending'
    ELSE
    'bound'
    END
) VIRTUAL,
    FOREIGN KEY
(
    session_id
) REFERENCES sessions
(
    id
) ON DELETE CASCADE,
    FOREIGN KEY
(
    message_id
) REFERENCES messages
(
    id
)
  ON DELETE SET NULL
    );

-- 会话内附件列表 / 删除会话时收集 storage_key。
CREATE INDEX IF NOT EXISTS idx_attachments_owner_session
    ON attachments (tenant_id, user_id, session_id, created_at, id);

-- 按消息查询已绑定附件。
CREATE INDEX IF NOT EXISTS idx_attachments_message
    ON attachments (message_id) WHERE message_id IS NOT NULL;

-- 附件只能属于同一租户中该用户的会话。
CREATE TRIGGER IF NOT EXISTS attachments_require_owned_session_insert
BEFORE INSERT ON attachments
WHEN NOT EXISTS (
    SELECT 1 FROM sessions s
     WHERE s.id = NEW.session_id
       AND s.owner_id = NEW.user_id
       AND s.tenant_id = NEW.tenant_id
)
BEGIN
SELECT RAISE(ABORT, 'attachments require a session owned by the same user and tenant');
END;

-- 归属与所属会话一经写入不可变更（不允许把附件“搬”到别人的会话/租户）。
CREATE TRIGGER IF NOT EXISTS attachments_immutable_scope
BEFORE
UPDATE OF tenant_id, user_id, session_id
ON attachments
    WHEN NEW.tenant_id <> OLD.tenant_id
    OR NEW.user_id <> OLD.user_id
    OR NEW.session_id <> OLD.session_id
BEGIN
SELECT RAISE(ABORT, 'attachment owner and session cannot change');
END;

-- 绑定的消息必须属于同一会话。
CREATE TRIGGER IF NOT EXISTS attachments_message_must_be_in_session_insert
BEFORE INSERT ON attachments
WHEN NEW.message_id IS NOT NULL
 AND NOT EXISTS (
    SELECT 1 FROM messages m
     WHERE m.id = NEW.message_id AND m.session_id = NEW.session_id
 )
BEGIN
SELECT RAISE(ABORT, 'attachments must bind to a message in the same session');
END;

CREATE TRIGGER IF NOT EXISTS attachments_message_must_be_in_session_update
BEFORE
UPDATE OF message_id
ON attachments
    WHEN NEW.message_id IS NOT NULL
    AND NOT EXISTS (
    SELECT 1 FROM messages m
    WHERE m.id = NEW.message_id AND m.session_id = NEW.session_id
    )
BEGIN
SELECT RAISE(ABORT, 'attachments must bind to a message in the same session');
END;

-- 已绑定的附件不能改绑到另一条消息；ON DELETE SET NULL（置空）不受影响。
CREATE TRIGGER IF NOT EXISTS attachments_forbid_rebind
BEFORE
UPDATE OF message_id
ON attachments
    WHEN OLD.message_id IS NOT NULL
    AND NEW.message_id IS NOT NULL
    AND NEW.message_id <> OLD.message_id
BEGIN
SELECT RAISE(ABORT, 'attachments cannot be moved between messages');
END;
