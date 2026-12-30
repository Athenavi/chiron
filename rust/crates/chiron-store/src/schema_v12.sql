-- Chiron 本地存储 schema，版本 12：按 (tenant_id, user_id) 隔离的媒体资产元数据。
-- 本迁移只新建 media_assets 表及其索引，不修改 v1–v11 的任何表、数据或触发器；所有对象
-- 使用 IF NOT EXISTS，脚本可重复执行。
--
-- 当前切片只保存元数据；字节内容**不**存数据库，而是写入服务端配置的媒体目录，文件名是
-- 服务端生成的 opaque storage_key（不包含客户端文件名、不包含路径分隔符）：
--   * 每条记录的 tenant_id / user_id 来自已认证用户；读取、删除与列表 SQL 都同时匹配二者，
--     跨用户 / 跨租户按不存在处理；
--   * filename 只是展示用的不可信文本（trim 后 1..=255 字符，仓储层拒绝路径分隔符与控制字符），
--     从不用于拼接磁盘路径；
--   * media_type 只允许 png / jpeg / webp / gif / text/plain；内容必须通过 magic bytes 与
--     UTF-8 校验（仓储层校验，数据库 CHECK 只做静态范围约束）；
--   * size 以字节计，上限 524288（512 KiB）；sha256 为内容的小写十六进制摘要，读取时重新
--     计算并比对，缺文件 / 摘要不符 / 尺寸不符一律 fail-closed；
--   * storage_key 全局唯一，长度 1..=64，只由服务端生成。
CREATE TABLE IF NOT EXISTS media_assets (
    id TEXT NOT NULL PRIMARY KEY CHECK (length(trim(id)) > 0),
    tenant_id INTEGER NOT NULL CHECK (tenant_id > 0),
    user_id TEXT NOT NULL CHECK (length(trim(user_id)) > 0),
    filename TEXT NOT NULL CHECK (length(trim(filename)) > 0 AND length(filename) <= 255),
    media_type TEXT NOT NULL CHECK (
        media_type IN ('image/png', 'image/jpeg', 'image/webp', 'image/gif', 'text/plain')
    ),
    size INTEGER NOT NULL CHECK (size > 0 AND size <= 524288),
    sha256 TEXT NOT NULL CHECK (
        length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'
    ),
    storage_key TEXT NOT NULL UNIQUE CHECK (length(storage_key) BETWEEN 1 AND 64),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
);

-- 列表按归属过滤，创建时间倒序（同毫秒按 id 倒序）。
CREATE INDEX IF NOT EXISTS idx_media_assets_owner_created
    ON media_assets (tenant_id, user_id, created_at DESC, id DESC);

-- 按真实媒体类型筛选（同一归属下）。
CREATE INDEX IF NOT EXISTS idx_media_assets_owner_type_created
    ON media_assets (tenant_id, user_id, media_type, created_at DESC, id DESC);
