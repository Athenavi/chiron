-- Chiron 本地存储 schema，版本 19：按租户隔离的 MCP server 配置。
-- 只保存启动 MCP 子进程所需的结构化配置；环境变量只存“名称引用”，绝不保存值。
-- 所有对象使用 IF NOT EXISTS，脚本可重复执行；不修改 v1–v18 的数据。
--
-- 语义与安全边界：
--   * 配置按 tenant_id 隔离，由拥有 admin:write 的交互式会话管理；
--   * 默认没有任何行：迁移不预置任何 server，也不会因此启动任何进程；
--   * args / enabled_tools / disabled_tools / env 以 JSON 数组存文本，写入前由仓储校验类型、
--     数量与大小；env 数组的每一项只能是环境变量名（值永远不落库）；
--   * 时间/大小上限由 CHECK 兜底，与 mcp_plugins 模块导出的常量一致；
--   * approval_policy 默认要求所有 MCP 调用审批（require_for_all）。
CREATE TABLE IF NOT EXISTS mcp_servers
(
    tenant_id
    INTEGER
    NOT
    NULL
    CHECK (
    typeof
(
    tenant_id
) = 'integer' AND tenant_id > 0),
    id TEXT NOT NULL
    CHECK
(
    length
(
    id
) BETWEEN 1 AND 32
    AND id GLOB '[a-z0-9]*'
    AND id NOT GLOB '*[^a-z0-9_-]*'),
    program TEXT NOT NULL
    CHECK
(
    length (
    trim
(
    program
)) BETWEEN 1 AND 4096
    AND instr
(
    program,
    char
(
    0
)) = 0),
    args TEXT NOT NULL
    CHECK
(
    json_valid
(
    args
) AND json_type
(
    args
) = 'array'
    AND length
(
    CAST
(
    args AS
    BLOB
)) <= 16384),
    env TEXT NOT NULL
    CHECK
(
    json_valid
(
    env
) AND json_type
(
    env
) = 'array'
    AND length
(
    CAST
(
    env AS
    BLOB
)) <= 4096),
    enabled INTEGER NOT NULL
    CHECK
(
    typeof
(
    enabled
) = 'integer' AND enabled IN
(
    0,
    1
)),
    enabled_tools TEXT NOT NULL
    CHECK
(
    json_valid
(
    enabled_tools
) AND json_type
(
    enabled_tools
) = 'array'
    AND length
(
    CAST
(
    enabled_tools AS
    BLOB
)) <= 16384),
    disabled_tools TEXT NOT NULL
    CHECK
(
    json_valid
(
    disabled_tools
) AND json_type
(
    disabled_tools
) = 'array'
    AND length
(
    CAST
(
    disabled_tools AS
    BLOB
)) <= 16384),
    approval_policy TEXT NOT NULL
    CHECK
(
    approval_policy
    IN
(
    'require_for_all',
    'allow_annotated_read_only'
)),
    request_timeout_ms INTEGER NOT NULL
    CHECK
(
    typeof
(
    request_timeout_ms
) = 'integer'
    AND request_timeout_ms BETWEEN 1 AND 600000),
    call_timeout_ms INTEGER NOT NULL
    CHECK
(
    typeof
(
    call_timeout_ms
) = 'integer'
    AND call_timeout_ms BETWEEN 1 AND 36000000),
    shutdown_timeout_ms INTEGER NOT NULL
    CHECK
(
    typeof
(
    shutdown_timeout_ms
) = 'integer'
    AND shutdown_timeout_ms BETWEEN 1 AND 60000),
    max_frame_bytes INTEGER NOT NULL
    CHECK
(
    typeof
(
    max_frame_bytes
) = 'integer'
    AND max_frame_bytes BETWEEN 1024 AND 67108864),
    max_total_output_bytes INTEGER NOT NULL
    CHECK
(
    typeof
(
    max_total_output_bytes
) = 'integer'
    AND max_total_output_bytes BETWEEN 4096 AND 1073741824),
    max_in_flight INTEGER NOT NULL
    CHECK
(
    typeof
(
    max_in_flight
) = 'integer' AND max_in_flight BETWEEN 1 AND 64),
    max_tools_list_pages INTEGER NOT NULL
    CHECK
(
    typeof
(
    max_tools_list_pages
) = 'integer'
    AND max_tools_list_pages BETWEEN 1 AND 100),
    max_tools INTEGER NOT NULL
    CHECK
(
    typeof
(
    max_tools
) = 'integer' AND max_tools BETWEEN 1 AND 2048),
    max_result_chars INTEGER NOT NULL
    CHECK
(
    typeof
(
    max_result_chars
) = 'integer'
    AND max_result_chars BETWEEN 1 AND 1048576),
    created_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    created_at
) = 'integer' AND created_at >= 0),
    updated_at INTEGER NOT NULL
    CHECK
(
    typeof
(
    updated_at
) = 'integer' AND updated_at >= 0),
    PRIMARY KEY
(
    tenant_id,
    id
)
    );
