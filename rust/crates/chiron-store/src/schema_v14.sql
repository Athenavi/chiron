-- Chiron 本地存储 schema，版本 14：部署级模型 Provider 注册表（model_providers）。
-- 本迁移只新建 model_providers 表及其索引，不修改 v1–v13 的任何表、数据或触发器；
-- 使用 IF NOT EXISTS，脚本可重复执行。
--
-- 语义与安全边界：
--   * 配置是部署级的（无 tenant_id / user_id）；CRUD / 探活 / 设默认的 RBAC 由网关负责；
--   * 本表不保存 API key 明文：api_key_env 只保存环境变量名引用，由网关在构造 Provider 时
--     从进程环境读取；空字符串 / NULL 表示无密钥的本地端点；
--   * kind 当前只接受 openai_compatible；未知协议不写入；
--   * models 是模型名 JSON 数组（非空、去重、最多 32 项由存储层校验），default_model
--     必须属于该数组；模型列表与默认模型都不含任何密钥；
--   * 默认 Provider 至多一个（部分唯一索引），且默认 Provider 必须保持 enabled=1；
--   * name_key 是规范化（trim + Unicode 小写）名称，全局唯一（大小写不敏感重名拒绝）；
--   * base_url 必须由网关校验为 http(s) 且不含内嵌凭据 / query / fragment；存储层只做
--     非空、长度、空白与控制字符检查。
CREATE TABLE IF NOT EXISTS model_providers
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
    length
(
    name_key
) > 0),
    kind TEXT NOT NULL CHECK
(
    kind
    IN
(
    'openai_compatible'
)),
    base_url TEXT NOT NULL CHECK
(
    length (
    trim
(
    base_url
)) > 0 AND length
(
    base_url
) <= 2048),
    api_key_env TEXT CHECK
(
    api_key_env
    IS
    NULL
    OR (
    length
(
    api_key_env
) BETWEEN 1 AND 64 AND length
(
    trim
(
    api_key_env
)) > 0)
    ),
    models TEXT NOT NULL CHECK
(
    length
(
    models
) > 2),
    default_model TEXT NOT NULL CHECK
(
    length (
    trim
(
    default_model
)) > 0),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK
(
    enabled
    IN
(
    0,
    1
)),
    is_default INTEGER NOT NULL DEFAULT 0 CHECK
(
    is_default
    IN
(
    0,
    1
)),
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
    0
),
    CHECK
(
    is_default =
    0
    OR
    enabled =
    1
)
    );

CREATE UNIQUE INDEX IF NOT EXISTS idx_model_providers_name_key
    ON model_providers (name_key);

CREATE UNIQUE INDEX IF NOT EXISTS idx_model_providers_single_default
    ON model_providers (is_default) WHERE is_default = 1;

CREATE INDEX IF NOT EXISTS idx_model_providers_default_enabled
    ON model_providers (is_default, enabled);
