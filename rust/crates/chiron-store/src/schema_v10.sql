-- Chiron 本地存储 schema，版本 10：按 (tenant_id, user_id) 隔离的 Agent Profiles。
-- 本迁移只新建 agents 表及其索引，不修改 v1–v9 的任何表、数据或触发器；所有对象使用
-- IF NOT EXISTS，脚本可重复执行。
--
-- 当前切片保存用户自己编写的 Agent 配置：名称、描述、系统指令（instructions）、可选的
-- 模型名引用、工具名列表、可见性与启用状态。
--   * instructions 是**用户直接输入的不可信文本**，只会在经网关的 Agent 回合中作为
--     system 消息交给 Provider；不会被执行、加载为脚本、访问网络或授予工具权限。
--   * model / tools 仅为已保存的配置：当前 Provider 是进程级单一 Provider，工具注册表
--     是进程级全局表，二者都尚未按 Agent 切换；所以这两个字段目前不影响运行，不得把它们
--     展示为已生效的模型/工具选择。
--   * visibility 当前只允许 'private'（仅归属用户可见）。没有 team / public 可见性，
--     跨用户与跨租户的读取、修改、删除与运行一律按不存在处理。
--   * 名称在 (tenant_id, user_id) 内按 Unicode 小写键唯一；重名由唯一约束拒绝，不覆盖。
CREATE TABLE IF NOT EXISTS agents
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
) <= 100),
    name_key TEXT NOT NULL CHECK
(
    length (
    trim
(
    name_key
)) > 0 AND length
(
    name_key
) <= 400),
    description TEXT NOT NULL DEFAULT '' CHECK
(
    length
(
    description
) <= 1000),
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
    model TEXT
    CHECK
(
    model
    IS
    NULL
    OR (
    length (
    trim
(
    model
)) > 0 AND length
(
    model
) <= 200)),
    tools TEXT NOT NULL DEFAULT '[]'
    CHECK
(
    json_valid
(
    tools
) AND json_type
(
    tools
) = 'array'
    AND length
(
    CAST
(
    tools AS
    BLOB
)) <= 4096),
    visibility TEXT NOT NULL DEFAULT 'private' CHECK
(
    visibility =
    'private'
),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK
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
CREATE INDEX IF NOT EXISTS idx_agents_owner_updated
    ON agents (tenant_id, user_id, updated_at DESC, id DESC);

-- 按启用状态过滤（列表的 enabled 过滤）；服务层不限制启用数量。
CREATE INDEX IF NOT EXISTS idx_agents_owner_enabled_updated
    ON agents (tenant_id, user_id, enabled, updated_at DESC, id DESC);
