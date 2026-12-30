-- Chiron 本地存储 schema，版本 9：按 (tenant_id, user_id) 隔离的用户自建 Skills。
-- 本迁移只新建 skills 表及其索引，不修改 v1–v8 的任何表、数据或触发器；全部对象使用
-- IF NOT EXISTS，脚本可重复执行。
--
-- 技能内容是**用户直接输入的不可信文本**（Markdown / 纯文本指令）：本表不保存可执行脚本、
-- 代码路径、工具授权或网络地址，也不存在安装/发现/升级状态。启用（enabled=1）只表示
-- “在下一次 Agent 回合中以普通系统/上下文指令提供给模型”；不会授予工具权限、不会绕过审批，
-- 也不会被执行。单技能指令上限 16 KiB；命名在 (tenant_id, user_id) 内按 Unicode 小写键唯一。
CREATE TABLE IF NOT EXISTS skills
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
) <= 64),
    name_key TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    name_key
)) > 0 AND length
(
    name_key
) <= 256),
    description TEXT NOT NULL DEFAULT '' CHECK
(
    length
(
    description
) <= 280),
    instructions TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    instructions
)) > 0
    AND length
(
    CAST
(
    instructions AS
    BLOB
)) <= 16384),
    source TEXT NOT NULL DEFAULT 'manual'
    CHECK
(
    length (
    trim
(
    source
)) > 0 AND length
(
    source
) <= 64),
    tags TEXT NOT NULL DEFAULT '[]'
    CHECK
(
    json_valid
(
    tags
) AND json_type
(
    tags
) = 'array'
    AND length
(
    CAST
(
    tags AS
    BLOB
)) <= 2048),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK
(
    enabled
    IN
(
    0,
    1
)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    created_at
),
    UNIQUE
(
    tenant_id,
    user_id,
    name_key
)
    );

-- 列表 / 搜索按归属过滤，按更新时间倒序（同毫秒按 id 倒序）。
CREATE INDEX IF NOT EXISTS idx_skills_owner_updated
    ON skills (tenant_id, user_id, updated_at DESC, id DESC);

-- 每回合只取本人已启用技能；服务层另外限制最多 SKILL_MAX_ENABLED 个。
CREATE INDEX IF NOT EXISTS idx_skills_owner_enabled_updated
    ON skills (tenant_id, user_id, enabled, updated_at DESC, id DESC);
