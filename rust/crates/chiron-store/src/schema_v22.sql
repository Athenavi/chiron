-- Chiron 本地存储 schema，版本 22：媒体库的文件夹、标签、标签关联、分享链接与归属校验。
-- 只新建表、索引、触发器；不修改 v1–v21 的表或数据。所有对象使用 IF NOT EXISTS，脚本可重复执行。
-- 可选列 media_assets.folder_id 由 migrations::apply_v22 在建表后按 PRAGMA table_info 判断补齐
-- （SQLite 的 ALTER TABLE ADD COLUMN 不支持 IF NOT EXISTS，因此不放本脚本里重放）。
--
-- 语义与安全边界：
--   * 所有表都冗余 tenant_id / user_id，仓储读、写、删除 SQL 同时匹配二者；跨用户 / 跨租户的
--     文件夹、标签、媒体一律按不存在处理；
--   * 文件夹是隐式根（parent_id IS NULL）下的层级；兄弟节点同名（大小写不敏感）由唯一索引拒绝；
--     触发器要求父目录存在且属于同一归属；成环由仓储在移动时用递归 CTE 拒绝；
--   * 标签名在仓储内规范化（trim、去前导 #、折叠空白、小写），同一归属下唯一；
--   * media_asset_tags 的触发器要求媒体与标签同属一个归属；删除媒体 / 标签时外键级联清理关联，
--     删除文件夹时 media_assets.folder_id 置 NULL（仓储的级联删除会先删字节与媒体行）；
--   * media_shares 只保存 token 的 SHA-256 摘要（不保存明文 token），过期时间必填；撤销写入
--     revoked_at，过期 / 撤销 / 摘要不存在时读取一律按不存在处理。

CREATE TABLE IF NOT EXISTS media_folders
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
    parent_id TEXT REFERENCES media_folders
(
    id
) ON DELETE CASCADE,
    name TEXT NOT NULL CHECK
(
    length (
    trim
(
    name
)) > 0 AND length
(
    name
) <= 100),
    created_at INTEGER NOT NULL CHECK
(
    created_at
    >=
    0
),
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    created_at
)
    );

-- 隐式根目录下的同级重名（大小写不敏感）。
CREATE UNIQUE INDEX IF NOT EXISTS uq_media_folders_root_name
    ON media_folders (tenant_id, user_id, name COLLATE NOCASE)
    WHERE parent_id IS NULL;

-- 同一父目录下的同级重名（大小写不敏感）。
CREATE UNIQUE INDEX IF NOT EXISTS uq_media_folders_parent_name
    ON media_folders (tenant_id, user_id, parent_id, name COLLATE NOCASE)
    WHERE parent_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_media_folders_owner_parent
    ON media_folders (tenant_id, user_id, parent_id, name COLLATE NOCASE);

-- 父目录必须是同一归属下真实存在的文件夹。
CREATE TRIGGER IF NOT EXISTS media_folders_require_owned_parent_insert
BEFORE INSERT ON media_folders
WHEN NEW.parent_id IS NOT NULL
    AND NOT EXISTS (
        SELECT 1 FROM media_folders p
        WHERE p.id = NEW.parent_id
          AND p.tenant_id = NEW.tenant_id
          AND p.user_id = NEW.user_id
    )
BEGIN
SELECT RAISE(ABORT, 'media folder parent must belong to the same user and tenant');
END;

-- 移动时同样不得把父目录指向其它归属或自己；后代环由仓储拒绝。
CREATE TRIGGER IF NOT EXISTS media_folders_require_owned_parent_update
BEFORE
UPDATE OF parent_id
ON media_folders
    WHEN NEW.parent_id IS NOT NULL
    AND (
    NEW.parent_id = NEW.id
    OR NOT EXISTS (
    SELECT 1 FROM media_folders p
    WHERE p.id = NEW.parent_id
    AND p.tenant_id = NEW.tenant_id
    AND p.user_id = NEW.user_id
    )
    )
BEGIN
SELECT RAISE(ABORT, 'media folder parent must belong to the same user and tenant');
END;

-- 归属与创建时间写入后不可变更。
CREATE TRIGGER IF NOT EXISTS media_folders_immutable_scope
BEFORE
UPDATE OF tenant_id, user_id, created_at
ON media_folders
    WHEN NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
    OR NEW.created_at IS NOT OLD.created_at
BEGIN
SELECT RAISE(ABORT, 'media folder scope and created_at are immutable');
END;

CREATE TABLE IF NOT EXISTS media_tags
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
    name TEXT NOT NULL CHECK
(
    length
(
    name
) BETWEEN 1 AND 32
    AND name = lower
(
    name
)
    AND length
(
    trim
(
    name
)) = length
(
    name
)
    AND instr
(
    name,
    char
(
    0
)) = 0
    ),
    created_at INTEGER NOT NULL CHECK
(
    created_at
    >=
    0
),
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    created_at
)
    );

CREATE UNIQUE INDEX IF NOT EXISTS uq_media_tags_owner_name
    ON media_tags (tenant_id, user_id, name);

CREATE TRIGGER IF NOT EXISTS media_tags_immutable_scope
BEFORE
UPDATE OF tenant_id, user_id, created_at
ON media_tags
    WHEN NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
    OR NEW.created_at IS NOT OLD.created_at
BEGIN
SELECT RAISE(ABORT, 'media tag scope and created_at are immutable');
END;

CREATE TABLE IF NOT EXISTS media_asset_tags
(
    media_id
    TEXT
    NOT
    NULL
    REFERENCES
    media_assets
(
    id
) ON DELETE CASCADE,
    tag_id TEXT NOT NULL REFERENCES media_tags
(
    id
)
  ON DELETE CASCADE,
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
    created_at INTEGER NOT NULL CHECK
(
    created_at
    >=
    0
),
    PRIMARY KEY
(
    media_id,
    tag_id
)
    );

CREATE INDEX IF NOT EXISTS idx_media_asset_tags_owner_tag
    ON media_asset_tags (tenant_id, user_id, tag_id, media_id);

CREATE INDEX IF NOT EXISTS idx_media_asset_tags_media
    ON media_asset_tags (media_id);

-- 关联只能连接同一归属下的媒体与标签。
CREATE TRIGGER IF NOT EXISTS media_asset_tags_require_owned_scope
BEFORE INSERT ON media_asset_tags
WHEN NOT EXISTS (
        SELECT 1 FROM media_assets m
        WHERE m.id = NEW.media_id
          AND m.tenant_id = NEW.tenant_id
          AND m.user_id = NEW.user_id
    )
    OR NOT EXISTS (
        SELECT 1 FROM media_tags t
        WHERE t.id = NEW.tag_id
          AND t.tenant_id = NEW.tenant_id
          AND t.user_id = NEW.user_id
    )
BEGIN
SELECT RAISE(ABORT, 'media asset tag requires asset and tag to share an owner');
END;

CREATE TRIGGER IF NOT EXISTS media_asset_tags_immutable_scope
BEFORE
UPDATE OF media_id, tag_id, tenant_id, user_id, created_at
ON media_asset_tags
    WHEN NEW.media_id IS NOT OLD.media_id
    OR NEW.tag_id IS NOT OLD.tag_id
    OR NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
    OR NEW.created_at IS NOT OLD.created_at
BEGIN
SELECT RAISE(ABORT, 'media asset tag links are immutable; delete and re-create instead');
END;

CREATE TABLE IF NOT EXISTS media_shares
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
    token_hash TEXT NOT NULL UNIQUE CHECK
(
    length
(
    token_hash
) = 64 AND token_hash NOT GLOB '*[^0-9a-f]*'
    ),
    media_id TEXT NOT NULL REFERENCES media_assets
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
    created_at INTEGER NOT NULL CHECK
(
    created_at
    >=
    0
),
    expires_at INTEGER NOT NULL CHECK
(
    expires_at >
    created_at
),
    revoked_at INTEGER CHECK
(
    revoked_at
    IS
    NULL
    OR
    revoked_at
    >=
    created_at
)
    );

CREATE INDEX IF NOT EXISTS idx_media_shares_owner_created
    ON media_shares (tenant_id, user_id, created_at DESC, id DESC);

CREATE INDEX IF NOT EXISTS idx_media_shares_media
    ON media_shares (media_id);

-- 分享只能指向同一归属下的真实媒体；删除媒体时外键级联清理其分享。
CREATE TRIGGER IF NOT EXISTS media_shares_require_owned_media_insert
BEFORE INSERT ON media_shares
WHEN NOT EXISTS (
    SELECT 1 FROM media_assets m
    WHERE m.id = NEW.media_id
      AND m.tenant_id = NEW.tenant_id
      AND m.user_id = NEW.user_id
)
BEGIN
SELECT RAISE(ABORT, 'media share requires an asset owned by the same user and tenant');
END;

-- 分享的归属、媒体、token 摘要与创建时间不可变更；过期时间可调整（例如缩短 / 延长），
-- 撤销写入 revoked_at，或按外键清理。
CREATE TRIGGER IF NOT EXISTS media_shares_immutable_identity
BEFORE
UPDATE OF id, token_hash, media_id, tenant_id, user_id, created_at
ON media_shares
    WHEN NEW.id IS NOT OLD.id
    OR NEW.token_hash IS NOT OLD.token_hash
    OR NEW.media_id IS NOT OLD.media_id
    OR NEW.tenant_id IS NOT OLD.tenant_id
    OR NEW.user_id IS NOT OLD.user_id
    OR NEW.created_at IS NOT OLD.created_at
BEGIN
SELECT RAISE(ABORT, 'media share identity and scope are immutable');
END;
