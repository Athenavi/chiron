-- Chiron 本地存储 schema，版本 13：按 (tenant_id, user_id) 隔离的工具启用偏好。
-- 本迁移只新建 tool_preferences 表，不修改 v1–v12 的任何表、数据或触发器；使用
-- IF NOT EXISTS，脚本可重复执行，且迁移本身不写入任何偏好行。
--
-- 语义：
--   * 没有记录表示“默认启用”；只有用户显式切换过工具才写入一行；
--   * tenant_id / user_id / tool_name 联合唯一，读写 SQL 始终同时匹配前两者，
--     不同用户或租户之间互不可见、互不影响；
--   * tool_name 是运行时工具注册表里的名称（仅非空白、不超过 256 字符、不含 NUL 的
--     不透明字符串；本表不判断工具当前是否存在，由网关结合实际注册表校验）；
--   * enabled = 1 表示启用，0 表示停用；updated_at 为 Unix 毫秒。
CREATE TABLE IF NOT EXISTS tool_preferences
(
    tenant_id
    INTEGER
    NOT
    NULL
    CHECK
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
    tool_name TEXT NOT NULL CHECK
(
    length
(
    tool_name
) BETWEEN 1 AND 256
    AND length
(
    trim
(
    tool_name
)) > 0
    ),
    enabled INTEGER NOT NULL CHECK
(
    enabled
    IN
(
    0,
    1
)),
    updated_at INTEGER NOT NULL CHECK
(
    updated_at
    >=
    0
),
    PRIMARY KEY
(
    tenant_id,
    user_id,
    tool_name
)
    );
