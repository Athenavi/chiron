//! 幂等 schema 迁移，版本记录在 SQLite 的 `PRAGMA user_version` 中。
//!
//! 约定：`user_version` 即“已应用到第几版”。版本 0 表示空库，`apply` 会按序补齐到
//! [`SCHEMA_VERSION`]；每个版本各自在一个事务中执行并推进版本号，重复调用不会重复建表，
//! 也不会报错。

use rusqlite::Connection;

use crate::error::{StoreError, StoreResult};

/// 本 crate 支持的最高 schema 版本。
pub const SCHEMA_VERSION: u32 = 23;

/// 版本 1：会话 / 消息 / 回合 / 运行事件。
const MIGRATION_V1: &str = include_str!("schema.sql");

/// 版本 2：账号 / 认证令牌摘要 / 设置。
const MIGRATION_V2: &str = include_str!("schema_v2.sql");

/// 版本 5：按用户 / 租户隔离的 UI 偏好（`user_preferences`）。
const MIGRATION_V5: &str = include_str!("schema_v5.sql");

/// 版本 6：按用户 / 租户隔离的系统通知（`notifications`）。
const MIGRATION_V6: &str = include_str!("schema_v6.sql");

/// 版本 7：按用户 / 租户隔离的手动记忆（`memories`）。
const MIGRATION_V7: &str = include_str!("schema_v7.sql");

/// 版本 8：按用户 / 租户隔离的知识库与纯文本文档（`knowledge_bases` / `knowledge_documents`）。
const MIGRATION_V8: &str = include_str!("schema_v8.sql");

/// 版本 9：按用户 / 租户隔离的用户自建技能（`skills`）。
const MIGRATION_V9: &str = include_str!("schema_v9.sql");

/// 版本 10：按用户 / 租户隔离的 Agent Profiles（`agents`）。
const MIGRATION_V10: &str = include_str!("schema_v10.sql");

/// 版本 11：按租户隔离的管理审计事件（`audit_events`）。
const MIGRATION_V11: &str = include_str!("schema_v11.sql");

/// 版本 12：按用户 / 租户隔离的媒体资产元数据（`media_assets`；字节存于媒体目录）。
const MIGRATION_V12: &str = include_str!("schema_v12.sql");

/// 版本 13：按用户 / 租户隔离的工具启用偏好（`tool_preferences`；缺省行表示默认启用）。
const MIGRATION_V13: &str = include_str!("schema_v13.sql");

/// 版本 14：部署级模型 Provider 注册表（`model_providers`）。
const MIGRATION_V14: &str = include_str!("schema_v14.sql");

/// 版本 15：按 (tenant_id, user_id) 隔离的设备身份绑定与证明 nonce 防重放
/// （`devices` / `device_proof_nonces`）。
const MIGRATION_V15: &str = include_str!("schema_v15.sql");

/// 版本 16：按 (tenant_id, user_id) 隔离的用户 API Key 元数据（`api_keys`）。
const MIGRATION_V16: &str = include_str!("schema_v16.sql");

/// 版本 17：按 (tenant_id, user_id) 隔离的两步验证状态（密文密钥）与恢复码哈希。
const MIGRATION_V17: &str = include_str!("schema_v17.sql");

/// 版本 18：按 (tenant_id, user_id, session_id) 隔离的 Chat 附件元数据
/// （`attachments`；字节存于服务端附件目录）。
const MIGRATION_V18: &str = include_str!("schema_v18.sql");

/// 版本 19：按租户隔离的 MCP server 配置（`mcp_servers`；环境变量只存名称引用）。
const MIGRATION_V19: &str = include_str!("schema_v19.sql");

/// 版本 20：知识库文档的真实分块（`knowledge_chunks`）与摄取任务（`ingest_jobs`）。
const MIGRATION_V20: &str = include_str!("schema_v20.sql");

/// 版本 21：工具审批的持久记录（`turn_approvals`）、索引与状态机/作用域触发器。
const MIGRATION_V21: &str = include_str!("schema_v21.sql");

/// 版本 22：媒体库的文件夹、标签与媒体关联、分享链接（`media_folders` / `media_tags` /
/// `media_asset_tags` / `media_shares`），以及可选的 `media_assets.folder_id` 列。
const MIGRATION_V22: &str = include_str!("schema_v22.sql");

/// 版本 23：Memory 自动化的来源快照、审核候选表、索引与触发器（不含 `memories` 的重建，
/// `memories` 由 [`apply_v23`] 先重建再执行本脚本）。
const MIGRATION_V23: &str = include_str!("schema_v23.sql");

/// 版本 23 的 `memories` 最终表结构。相比 v7：`source` 允许 `extraction` / `import`，
/// 新增可空的 `superseded_by`（被哪条记忆替代）与 `content_hash`（规范化内容摘要）。
/// 旧行复制时新列为 `NULL`；`superseded_by` 不设外键（同一表自引用），由仓储与触发器约束。
const MEMORIES_TABLE_V23: &str = "
CREATE TABLE memories (
    id TEXT NOT NULL PRIMARY KEY CHECK (length(trim(id)) > 0),
    tenant_id INTEGER NOT NULL CHECK (tenant_id > 0),
    user_id TEXT NOT NULL CHECK (length(trim(user_id)) > 0),
    content TEXT NOT NULL CHECK (length(trim(content)) > 0 AND length(content) <= 4000),
    kind TEXT NOT NULL CHECK (kind IN ('fact', 'preference', 'summary', 'note')),
    scope TEXT NOT NULL CHECK (scope IN ('user', 'session')),
    session_id TEXT CHECK (session_id IS NULL OR length(trim(session_id)) > 0),
    tags TEXT NOT NULL DEFAULT '[]' CHECK (
        json_valid(tags) AND json_type(tags) = 'array' AND json_array_length(tags) <= 16
    ),
    source TEXT NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'extraction', 'import')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL CHECK (updated_at >= created_at),
    superseded_by TEXT CHECK (superseded_by IS NULL OR length(trim(superseded_by)) > 0),
    content_hash TEXT CHECK (
        content_hash IS NULL
        OR (length(content_hash) = 64 AND content_hash NOT GLOB '*[^0-9a-f]*')
    ),
    CHECK (
        (scope = 'session' AND session_id IS NOT NULL)
        OR (scope = 'user' AND session_id IS NULL)
    )
);
";

/// 版本 3 为 `users` 增加的列（列名、列定义）。
///
/// SQLite 的 `ALTER TABLE ADD COLUMN` 没有 `IF NOT EXISTS`，因此由 [`apply_v3`] 先读取
/// `PRAGMA table_info(users)` 再逐列补齐，使升级在版本号丢失或部分列已存在时仍可重放。
const V3_USER_COLUMNS: &[(&str, &str)] = &[
    ("name", "TEXT NOT NULL DEFAULT ''"),
    ("nickname", "TEXT NOT NULL DEFAULT ''"),
    ("role", "TEXT NOT NULL DEFAULT 'member'"),
    ("tenant_id", "INTEGER NOT NULL DEFAULT 1"),
    (
        "must_change_password",
        "INTEGER NOT NULL DEFAULT 0 CHECK (must_change_password IN (0, 1))",
    ),
];

/// 版本 4 为 `sessions` 增加的归属列（列名、列定义）。
///
/// 旧会话升级后两列均为 `NULL`：作用域查询按 `owner_id` + `tenant_id` 等值匹配，永远看不到它们，
/// 即 fail-closed；旧会话数据仍可通过未作用域的旧 API 读取，供迁移/恢复工具使用。
const V4_SESSION_COLUMNS: &[(&str, &str)] = &[("owner_id", "TEXT"), ("tenant_id", "INTEGER")];

/// 版本 4 的索引与写入触发器。
///
/// 触发器只约束 v4 之后的新写入（迁移前已存在的无归属行不受影响，继续保持隔离）；
/// 属主/租户任一缺失、属主空白或租户非正都会被数据库拒绝，避免绕过仓储 API 写入“公共会话”。
const MIGRATION_V4_OBJECTS: &str = "
CREATE INDEX IF NOT EXISTS idx_sessions_owner_created
    ON sessions (tenant_id, owner_id, created_at DESC, id DESC);

CREATE TRIGGER IF NOT EXISTS sessions_require_owner_insert
BEFORE INSERT ON sessions
WHEN NEW.owner_id IS NULL
    OR trim(NEW.owner_id) = ''
    OR NEW.tenant_id IS NULL
    OR NEW.tenant_id <= 0
BEGIN
    SELECT RAISE(ABORT, 'sessions require owner_id and a positive tenant_id');
END;
";

/// 读取数据库当前的 schema 版本（`PRAGMA user_version`）。
pub(crate) fn current_version(conn: &Connection) -> StoreResult<u32> {
    let raw: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    u32::try_from(raw)
        .map_err(|_| StoreError::InvalidInput(format!("invalid PRAGMA user_version: {raw}")))
}

/// 幂等执行所有待应用的迁移，返回迁移后的版本。
///
/// 数据库版本高于 [`SCHEMA_VERSION`] 时返回 [`StoreError::UnsupportedSchema`] 而不是破坏数据。
pub(crate) fn apply(conn: &mut Connection) -> StoreResult<u32> {
    let current = current_version(conn)?;
    if current > SCHEMA_VERSION {
        return Err(StoreError::UnsupportedSchema {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    if current == SCHEMA_VERSION {
        return Ok(current);
    }
    if current < 1 {
        apply_v1(conn)?;
    }
    if current < 2 {
        apply_v2(conn)?;
    }
    if current < 3 {
        apply_v3(conn)?;
    }
    if current < 4 {
        apply_v4(conn)?;
    }
    if current < 5 {
        apply_v5(conn)?;
    }
    if current < 6 {
        apply_v6(conn)?;
    }
    if current < 7 {
        apply_v7(conn)?;
    }
    if current < 8 {
        apply_v8(conn)?;
    }
    if current < 9 {
        apply_v9(conn)?;
    }
    if current < 10 {
        apply_v10(conn)?;
    }
    if current < 11 {
        apply_v11(conn)?;
    }
    if current < 12 {
        apply_v12(conn)?;
    }
    if current < 13 {
        apply_v13(conn)?;
    }
    if current < 14 {
        apply_v14(conn)?;
    }
    if current < 15 {
        apply_v15(conn)?;
    }
    if current < 16 {
        apply_v16(conn)?;
    }
    if current < 17 {
        apply_v17(conn)?;
    }
    if current < 18 {
        apply_v18(conn)?;
    }
    if current < 19 {
        apply_v19(conn)?;
    }
    if current < 20 {
        apply_v20(conn)?;
    }
    if current < 21 {
        apply_v21(conn)?;
    }
    if current < 22 {
        apply_v22(conn)?;
    }
    if current < 23 {
        apply_v23(conn)?;
    }
    // PRAGMA 不支持参数绑定，各版本迁移用写死的字面量推进版本号；升级版本时必须同步 SCHEMA_VERSION。
    debug_assert_eq!(SCHEMA_VERSION, 23, "同步更新 user_version 字面量");
    Ok(SCHEMA_VERSION)
}

/// 应用版本 1：整个建表脚本在单个事务内执行，失败则整体回滚。
fn apply_v1(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V1, "PRAGMA user_version = 1;")
}

/// 应用版本 2：整个建表脚本在单个事务内执行，失败则整体回滚。
fn apply_v2(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V2, "PRAGMA user_version = 2;")
}

/// 应用版本 3：为 `users` 补齐网关需要的显示名 / 角色 / 租户等列，并回填 v2 旧账号。
///
/// 整个升级（补列、回填、推进版本号）在单个事务内完成，失败则整体回滚。
fn apply_v3(conn: &mut Connection) -> StoreResult<()> {
    let tx = conn.transaction()?;
    let existing = {
        let mut stmt = tx.prepare("PRAGMA table_info(users)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // 列名与定义都是上面的内部常量，不包含调用方输入。
    for (column, definition) in V3_USER_COLUMNS {
        if !existing.iter().any(|name| name == column) {
            tx.execute_batch(&format!(
                "ALTER TABLE users ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    // v2 没有显示名/昵称：回填为邮箱（无邮箱时用户名），旧账号的角色与租户取列默认值。
    tx.execute_batch(
        "UPDATE users
         SET name = CASE WHEN email <> '' THEN email ELSE username END
         WHERE name = '';
         UPDATE users SET nickname = name WHERE nickname = '';",
    )?;
    tx.execute_batch("PRAGMA user_version = 3;")?;
    tx.commit()?;
    Ok(())
}

/// 应用版本 4：为 `sessions` 补齐归属列，并安装归属索引与“新会话必须有归属”的写入触发器。
///
/// 整个升级（补列、建索引/触发器、推进版本号）在单个事务内完成，失败则整体回滚。
/// 已存在的旧会话保持 `owner_id` / `tenant_id` 为 `NULL`，不会被任何作用域看到。
fn apply_v4(conn: &mut Connection) -> StoreResult<()> {
    let tx = conn.transaction()?;
    let existing = {
        let mut stmt = tx.prepare("PRAGMA table_info(sessions)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    // 列名与定义都是上面的内部常量，不包含调用方输入。
    for (column, definition) in V4_SESSION_COLUMNS {
        if !existing.iter().any(|name| name == column) {
            tx.execute_batch(&format!(
                "ALTER TABLE sessions ADD COLUMN {column} {definition}"
            ))?;
        }
    }
    tx.execute_batch(MIGRATION_V4_OBJECTS)?;
    tx.execute_batch("PRAGMA user_version = 4;")?;
    tx.commit()?;
    Ok(())
}

/// 应用版本 5：新建按 (tenant_id, user_id) 隔离的偏好表。
///
/// 建表脚本使用 `IF NOT EXISTS`，整个升级在单个事务内完成；失败时不会留下表或版本号。
fn apply_v5(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V5, "PRAGMA user_version = 5;")
}

/// 应用版本 6：新建按 (tenant_id, user_id) 隔离的系统通知表。
///
/// 建表脚本使用 `IF NOT EXISTS`，整个升级在单个事务内完成；失败时不会留下表或版本号，
/// 也不会触碰此前版本已有的会话 / 消息 / 回合 / 账号 / 偏好数据。
fn apply_v6(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V6, "PRAGMA user_version = 6;")
}

/// 应用版本 7：新建按 (tenant_id, user_id) 隔离的手动记忆表。
///
/// 建表脚本使用 `IF NOT EXISTS`，整个升级在单个事务内完成；失败时不会留下表或版本号，
/// 也不会触碰此前版本已有的任何数据。
fn apply_v7(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V7, "PRAGMA user_version = 7;")
}

/// 应用版本 8：新建按 (tenant_id, user_id) 隔离的知识库 / 文档表、索引与作用域触发器。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v7 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引、触发器或版本号。
fn apply_v8(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V8, "PRAGMA user_version = 8;")
}

/// 应用版本 9：新建按 (tenant_id, user_id) 隔离的用户自建技能表（`skills`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v8 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。
fn apply_v9(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V9, "PRAGMA user_version = 9;")
}

/// 应用版本 10：新建按 (tenant_id, user_id) 隔离的 Agent Profiles 表（`agents`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v9 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。
fn apply_v10(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V10, "PRAGMA user_version = 10;")
}

/// 应用版本 11：新建按租户隔离的管理审计事件表（`audit_events`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v10 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。审计只追加，不提供更新/删除迁移。
fn apply_v11(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V11, "PRAGMA user_version = 11;")
}

/// 应用版本 12：新建按 (tenant_id, user_id) 隔离的媒体资产元数据表（`media_assets`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v11 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。字节内容不在数据库中，由 `media` 模块写入
/// 服务端配置的媒体目录。
fn apply_v12(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V12, "PRAGMA user_version = 12;")
}

/// 应用版本 13：新建按 (tenant_id, user_id) 隔离的工具启用偏好表（`tool_preferences`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v12 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表或版本号。迁移不写入任何偏好行：没有记录即默认启用。
fn apply_v13(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V13, "PRAGMA user_version = 13;")
}

/// 应用版本 14：新建部署级模型 Provider 注册表（`model_providers`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v13 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。迁移不写入任何 Provider 行，也不保存任何 API key；
/// 运行时默认 Provider 由管理员通过网关显式设置，否则继续使用旧的环境变量 Provider。
fn apply_v14(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V14, "PRAGMA user_version = 14;")
}

/// 应用版本 15：新建设备身份绑定表与设备证明 nonce 防重放表。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v14 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。迁移不写入任何设备或 nonce 行，也不保存私钥或
/// 明文票据；设备绑定由服务端在首次 Ed25519 证明成功时通过存储 API 写入。
fn apply_v15(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V15, "PRAGMA user_version = 15;")
}

/// 应用版本 16：新建按 (tenant_id, user_id) 隔离的用户 API Key 元数据表（`api_keys`）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v15 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引或版本号。迁移不写入任何 Key 行；明文只由网关在创建时
/// 返回一次，本表只保存 SHA-256 摘要与非秘密展示标识。
fn apply_v16(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V16, "PRAGMA user_version = 16;")
}

/// 应用版本 17：新建按 (tenant_id, user_id) 隔离的 2FA 状态与恢复码表。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v16 的表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引、触发器或版本号。迁移不写入任何 2FA 行：启用 2FA
/// 是用户的显式动作，迁移不得替任何账号打开第二因素。
fn apply_v17(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V17, "PRAGMA user_version = 17;")
}

/// 应用版本 18：新建按 (tenant_id, user_id, session_id) 隔离的附件元数据表、索引与作用域
/// 触发器。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v17 的表或数据；整个升级在单个事务内完成，
/// 失败时不会留下表、索引、触发器或版本号。迁移不写入任何附件行，也不会创建附件目录。
fn apply_v18(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V18, "PRAGMA user_version = 18;")
}

/// 应用版本 19：新建按租户隔离的 MCP server 配置表。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v18 的表或数据；整个升级在单个事务内完成，
/// 失败时不会留下表或版本号。迁移不写入任何 server 行，因此默认不会启动任何 MCP 进程。
fn apply_v19(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V19, "PRAGMA user_version = 19;")
}

/// 应用版本 20：新建知识库分块表与摄取任务表（含索引、作用域触发器）。
///
/// 建表脚本只使用 `IF NOT EXISTS` 且不触碰 v1–v19 的表或数据；整个升级在单个事务内完成，
/// 失败时不会留下表、索引、触发器或版本号。迁移不写入任何 chunk 或 job 行：已有文档在
/// 第一次显式摄取前没有分块，检索也不会为它们伪造结果。
///
/// 事务提交后再尽力创建可选的 FTS5 索引（含同步触发器）；当前 SQLite 未编译 FTS5 时跳过，
/// 检索自动回退到 `LIKE`，版本号仍为 20。FTS5 对象不属于版本化 schema，缺失时会在下一次
/// 摄取 / 检索前重新尝试创建。
fn apply_v20(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V20, "PRAGMA user_version = 20;")?;
    let _ = crate::knowledge_ingest::ensure_knowledge_fts(conn);
    Ok(())
}

/// 应用版本 21：新建工具审批的持久记录表、索引与作用域/状态机触发器。
///
/// 建表脚本只使用 `IF NOT EXISTS`，不触碰 v1–v20 的任何表或数据；整个升级在单个事务内
/// 完成，失败时不会留下表、索引、触发器或版本号。迁移不写入任何审批记录：升级前不存在
/// 可恢复的待审批调用，旧回合的遗留审批只会在启动恢复时被显式标为 `expired`。
fn apply_v21(conn: &mut Connection) -> StoreResult<()> {
    apply_script(conn, MIGRATION_V21, "PRAGMA user_version = 21;")
}

/// 应用版本 22：新建媒体文件夹 / 标签 / 标签关联 / 分享表、索引与归属触发器，并为
/// `media_assets` 补齐可空的 `folder_id` 列。
///
/// 建表脚本只使用 `IF NOT EXISTS`；补列前先读取 `PRAGMA table_info(media_assets)`，使升级在
/// 版本号丢失或列已存在时仍可重放。整个升级在单个事务内完成，失败时不留下表、列或版本号，
/// 也不触碰 v1–v21 的任何数据。
fn apply_v22(conn: &mut Connection) -> StoreResult<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(MIGRATION_V22)?;
    let has_folder_id = {
        let mut stmt = tx.prepare("PRAGMA table_info(media_assets)")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "folder_id")
    };
    if !has_folder_id {
        tx.execute_batch(
            "ALTER TABLE media_assets
                 ADD COLUMN folder_id TEXT REFERENCES media_folders (id) ON DELETE SET NULL;",
        )?;
    }
    // 新建 / 移动媒体时的文件夹过滤与清理按归属 + 文件夹扫描。
    tx.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_media_library_owner_folder_created
             ON media_assets (tenant_id, user_id, folder_id, created_at DESC, id DESC);",
    )?;
    tx.execute_batch("PRAGMA user_version = 22;")?;
    tx.commit()?;
    Ok(())
}

/// 应用版本 23：重建 `memories`（扩展来源 / 替代关系 / 内容 hash）并新建 Memory 自动化的
/// 来源快照与候选表、索引、触发器。
///
/// 整个升级（改名、新建、复制、删除旧表、重建索引与触发器、推进版本号）在单个事务内完成，
/// 失败不留下半成品；`memories` 的全部旧行（含 v22 数据）按原 id 与时间戳复制，新增列先置
/// `NULL`。复制语句按旧表实际列布局选择（`superseded_by` / `content_hash` 可能不存在），
/// 因此版本号丢失后重放也不会丢列或丢数据。`memory_source` / 内存候选表刻意不引用
/// `memories` 外键，所以重命名旧表不会改写它们。
fn apply_v23(conn: &mut Connection) -> StoreResult<()> {
    let tx = conn.transaction()?;
    let has_superseded_by = table_has_column(&tx, "memories", "superseded_by")?;
    let has_content_hash = table_has_column(&tx, "memories", "content_hash")?;
    tx.execute_batch("ALTER TABLE memories RENAME TO memories_v23_rebuild_old;")?;
    tx.execute_batch(MEMORIES_TABLE_V23)?;
    let superseded_by = if has_superseded_by {
        "superseded_by"
    } else {
        "NULL"
    };
    let content_hash = if has_content_hash {
        "content_hash"
    } else {
        "NULL"
    };
    // 列名与表达式都是本函数内的内部常量，不包含调用方输入。
    tx.execute_batch(&format!(
        "INSERT INTO memories
             (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
              created_at, updated_at, superseded_by, content_hash)
         SELECT id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                created_at, updated_at, {superseded_by}, {content_hash}
         FROM memories_v23_rebuild_old;"
    ))?;
    tx.execute_batch("DROP TABLE memories_v23_rebuild_old;")?;
    tx.execute_batch(MIGRATION_V23)?;
    tx.execute_batch("PRAGMA user_version = 23;")?;
    tx.commit()?;
    Ok(())
}

/// 读取表是否已有某列（用于 v23 重放时的列布局判断）。表名 / 列名只来自内部常量。
fn table_has_column(conn: &Connection, table: &str, column: &str) -> StoreResult<bool> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in rows {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 在单个事务内执行一个版本的建表脚本并推进 `user_version`。
fn apply_script(conn: &mut Connection, script: &str, set_version_sql: &str) -> StoreResult<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(script)?;
    tx.execute_batch(set_version_sql)?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use rusqlite::{OptionalExtension, params};

    use super::*;

    /// v23 重建后读取 v22 `memories` 行的列：内容、种类、作用域、会话、标签、来源、
    /// 创建时间、更新时间、`superseded_by`、`content_hash`。
    type V22MemoryColumns = (
        String,
        String,
        String,
        Option<String>,
        String,
        String,
        i64,
        i64,
        Option<String>,
        Option<String>,
    );

    #[test]
    fn applies_latest_and_is_idempotent() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        assert_eq!(current_version(&conn).expect("fresh version"), 0);

        assert_eq!(apply(&mut conn).expect("apply latest"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("version after apply"),
            SCHEMA_VERSION
        );

        // 重复应用必须是无害的空操作。
        for _ in 0..3 {
            assert_eq!(apply(&mut conn).expect("re-apply"), SCHEMA_VERSION);
        }
        assert_eq!(
            current_version(&conn).expect("version after re-apply"),
            SCHEMA_VERSION
        );

        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN
                     ('sessions', 'messages', 'turns', 'run_events',
                      'users', 'auth_tokens', 'settings', 'user_preferences',
                      'notifications')",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(tables, 9);
    }

    #[test]
    fn rejects_newer_schema_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch("PRAGMA user_version = 99;")
            .expect("set user_version");
        let err = apply(&mut conn).expect_err("newer schema must be rejected");
        assert!(
            matches!(
                err,
                StoreError::UnsupportedSchema {
                    found: 99,
                    supported: SCHEMA_VERSION
                }
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn upgrades_v1_database_without_losing_data() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("apply v1 script");
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at) VALUES ('old', 'v1', 1, 2)",
            [],
        )
        .expect("seed v1 session");
        conn.execute_batch("PRAGMA user_version = 1;")
            .expect("mark v1");

        assert_eq!(apply(&mut conn).expect("upgrade"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("version after upgrade"),
            SCHEMA_VERSION
        );

        let title: String = conn
            .query_row("SELECT title FROM sessions WHERE id = 'old'", [], |row| {
                row.get(0)
            })
            .expect("v1 session survives upgrade");
        assert_eq!(title, "v1");
        let (owner, tenant): (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT owner_id, tenant_id FROM sessions WHERE id = 'old'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("legacy session ownership");
        assert_eq!(
            (owner, tenant),
            (None, None),
            "upgraded legacy sessions must carry no owner/tenant"
        );
        for table in ["users", "auth_tokens", "settings"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("count v2 table");
            assert_eq!(count, 1, "missing table {table}");
        }
    }

    #[test]
    fn failed_migration_rolls_back_objects_and_version() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("apply v1 script");
        conn.execute_batch("PRAGMA user_version = 1;")
            .expect("mark v1");
        // 同名但结构不兼容的 users 表会让 v2 的索引创建失败。
        conn.execute_batch("CREATE TABLE users (id TEXT PRIMARY KEY);")
            .expect("create conflicting users table");

        let err = apply(&mut conn).expect_err("v2 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            current_version(&conn).expect("version after failed migration"),
            1
        );
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name IN ('auth_tokens', 'settings')",
                [],
                |row| row.get(0),
            )
            .expect("count leftovers");
        assert_eq!(leftover, 0, "failed v2 must not leave tables behind");

        // 移除冲突对象后可以从版本 1 重试成功。
        conn.execute_batch("DROP TABLE users;")
            .expect("drop conflicting users table");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("version after retry"),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn v1_script_is_rerunnable_on_existing_tables() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("first pass");
        // 即使 user_version 丢失（例如外部工具重置），建表脚本仍可重放。
        conn.execute_batch(MIGRATION_V1).expect("second pass");
        assert_eq!(apply(&mut conn).expect("apply"), SCHEMA_VERSION);
    }

    fn open_v2() -> Connection {
        let conn = Connection::open_in_memory().expect("open in-memory sqlite");
        conn.execute_batch(MIGRATION_V1).expect("apply v1 script");
        conn.execute_batch(MIGRATION_V2).expect("apply v2 script");
        conn.execute_batch("PRAGMA user_version = 2;")
            .expect("mark v2");
        conn
    }

    fn open_v3() -> Connection {
        let mut conn = open_v2();
        apply_v3(&mut conn).expect("apply v3");
        conn
    }

    fn open_v4() -> Connection {
        let mut conn = open_v3();
        apply_v4(&mut conn).expect("apply v4");
        conn
    }

    fn open_v5() -> Connection {
        let mut conn = open_v4();
        apply_v5(&mut conn).expect("apply v5");
        conn
    }

    fn open_v6() -> Connection {
        let mut conn = open_v5();
        apply_v6(&mut conn).expect("apply v6");
        conn
    }

    fn user_columns(conn: &Connection) -> Vec<String> {
        let mut stmt = conn.prepare("PRAGMA table_info(users)").expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("query columns")
            .map(|row| row.expect("column name"))
            .collect()
    }

    fn session_columns(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("PRAGMA table_info(sessions)")
            .expect("prepare");
        stmt.query_map([], |row| row.get::<_, String>(1))
            .expect("query columns")
            .map(|row| row.expect("column name"))
            .collect()
    }

    #[test]
    fn upgrades_v2_users_with_gateway_defaults_and_keeps_credentials() {
        let mut conn = open_v2();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('email-user', 'alice@example.com', 'alice', '$argon2id$hash', 10, 20);
             INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('username-user', '', 'Bob', NULL, 30, 40);
             INSERT INTO auth_tokens (token_hash, user_id, created_at, expires_at)
                 VALUES ('digest', 'email-user', 50, 60);",
        )
        .expect("seed v2 rows");

        assert_eq!(apply(&mut conn).expect("upgrade"), SCHEMA_VERSION);
        assert_eq!(current_version(&conn).expect("version"), SCHEMA_VERSION);
        let columns = user_columns(&conn);
        for column in [
            "name",
            "nickname",
            "role",
            "tenant_id",
            "must_change_password",
        ] {
            assert!(columns.iter().any(|name| name == column), "{column}");
        }

        let alice: (String, String, String, i64, i64, Option<String>) = conn
            .query_row(
                "SELECT name, nickname, role, tenant_id, must_change_password, password_hash
                 FROM users WHERE id = 'email-user'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .expect("read upgraded alice");
        assert_eq!(alice.0, "alice@example.com");
        assert_eq!(alice.1, "alice@example.com");
        assert_eq!(alice.2, "member");
        assert_eq!(alice.3, 1);
        assert_eq!(alice.4, 0);
        assert_eq!(alice.5.as_deref(), Some("$argon2id$hash"));

        let bob: (String, String, String) = conn
            .query_row(
                "SELECT name, nickname, role FROM users WHERE id = 'username-user'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("read upgraded bob");
        assert_eq!(
            bob,
            ("Bob".to_owned(), "Bob".to_owned(), "member".to_owned())
        );
        let digest: Option<String> = conn
            .query_row(
                "SELECT token_hash FROM auth_tokens WHERE user_id = 'email-user'",
                [],
                |row| row.get(0),
            )
            .optional()
            .expect("read token");
        assert_eq!(digest.as_deref(), Some("digest"));
    }

    #[test]
    fn v3_upgrade_can_be_replayed_without_duplicating_columns() {
        let mut conn = open_v2();
        conn.execute(
            "INSERT INTO users (id, email, username, created_at, updated_at)
             VALUES ('u1', 'u1@example.com', '', 1, 2)",
            [],
        )
        .expect("seed v2 user");
        assert_eq!(apply(&mut conn).expect("first upgrade"), SCHEMA_VERSION);
        let columns_before = user_columns(&conn);

        // 模拟版本号丢失后重放迁移：补列步骤必须逐列判断，不能因列已存在而失败。
        conn.execute_batch("PRAGMA user_version = 2;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay"), SCHEMA_VERSION);
        assert_eq!(user_columns(&conn), columns_before);
        let name: String = conn
            .query_row("SELECT name FROM users WHERE id = 'u1'", [], |row| {
                row.get(0)
            })
            .expect("read user");
        assert_eq!(name, "u1@example.com");
    }

    #[test]
    fn failed_v3_migration_rolls_back_columns_and_version() {
        let mut conn = open_v2();
        conn.execute(
            "INSERT INTO users (id, email, username, created_at, updated_at)
             VALUES ('u1', 'u1@example.com', '', 1, 2)",
            [],
        )
        .expect("seed v2 user");
        conn.execute_batch(
            "CREATE TRIGGER block_user_updates BEFORE UPDATE ON users
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        )
        .expect("create blocking trigger");

        let err = apply(&mut conn).expect_err("backfill must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 2);
        let columns = user_columns(&conn);
        assert!(
            !columns.iter().any(|name| name == "name"),
            "failed v3 must not leave columns behind: {columns:?}"
        );

        conn.execute_batch("DROP TRIGGER block_user_updates;")
            .expect("drop trigger");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        let name: String = conn
            .query_row("SELECT name FROM users WHERE id = 'u1'", [], |row| {
                row.get(0)
            })
            .expect("read backfilled user");
        assert_eq!(name, "u1@example.com");
    }

    #[test]
    fn upgrades_v2_sessions_without_losing_data_or_exposing_them() {
        let mut conn = open_v2();
        conn.execute_batch(
            "INSERT INTO sessions (id, title, model, created_at, updated_at, archived)
                 VALUES ('v2-session', 'v2 title', 'm', 1, 2, 0);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
                 VALUES ('v2-message', 'v2-session', 1, 'user', 'from v2', 3, NULL);
             INSERT INTO turns (id, session_id, status, started_at)
                 VALUES ('v2-turn', 'v2-session', 'running', 4);
             INSERT INTO run_events (session_id, turn_id, kind, payload, created_at)
                 VALUES ('v2-session', 'v2-turn', 'run_event', '{}', 5);",
        )
        .expect("seed v2 rows");

        assert_eq!(apply(&mut conn).expect("upgrade"), SCHEMA_VERSION);

        let title: String = conn
            .query_row(
                "SELECT title FROM sessions WHERE id = 'v2-session'",
                [],
                |row| row.get(0),
            )
            .expect("v2 session survives");
        assert_eq!(title, "v2 title");
        let children: (i64, i64, i64) = conn
            .query_row(
                "SELECT
                     (SELECT COUNT(*) FROM messages WHERE session_id = 'v2-session'),
                     (SELECT COUNT(*) FROM turns WHERE session_id = 'v2-session'),
                     (SELECT COUNT(*) FROM run_events WHERE session_id = 'v2-session')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("v2 children survive");
        assert_eq!(children, (1, 1, 1));
        let ownership: (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT owner_id, tenant_id FROM sessions WHERE id = 'v2-session'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("legacy ownership");
        assert_eq!(ownership, (None, None));
        let scoped: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE owner_id = ?1 AND tenant_id = ?2",
                params!["alice", 1],
                |row| row.get(0),
            )
            .expect("scoped count");
        assert_eq!(scoped, 0, "v2 sessions must stay invisible to scoped reads");
    }

    #[test]
    fn upgrades_v3_sessions_without_exposing_them_and_requires_owner_on_insert() {
        let mut conn = open_v3();
        conn.execute_batch(
            "INSERT INTO sessions (id, title, created_at, updated_at, archived)
                 VALUES ('v3-session', 'v3 title', 10, 20, 0);",
        )
        .expect("seed v3 session");

        assert_eq!(apply(&mut conn).expect("upgrade"), SCHEMA_VERSION);
        let columns = session_columns(&conn);
        assert!(columns.iter().any(|name| name == "owner_id"));
        assert!(columns.iter().any(|name| name == "tenant_id"));

        let (title, owner, tenant): (String, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT title, owner_id, tenant_id FROM sessions WHERE id = 'v3-session'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("legacy row");
        assert_eq!(title, "v3 title");
        assert_eq!(
            (owner, tenant),
            (None, None),
            "v3 sessions must not be claimed by any user or tenant"
        );
        for (owner_id, tenant_id) in [("alice", 1_i64), ("owner@chiron.local", 1), ("alice", 2)] {
            let visible: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sessions WHERE owner_id = ?1 AND tenant_id = ?2",
                    params![owner_id, tenant_id],
                    |row| row.get(0),
                )
                .expect("scoped count");
            assert_eq!(
                visible, 0,
                "legacy session leaked to {owner_id}/{tenant_id}"
            );
        }

        for sql in [
            "INSERT INTO sessions (id, title, created_at, updated_at, archived)
             VALUES ('missing-owner', 'x', 1, 2, 0)",
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('blank-owner', 'x', 1, 2, 0, '   ', 1)",
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('missing-tenant', 'x', 1, 2, 0, 'alice', NULL)",
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('zero-tenant', 'x', 1, 2, 0, 'alice', 0)",
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('negative-tenant', 'x', 1, 2, 0, 'alice', -1)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "unowned insert must be rejected: {sql}"
            );
        }

        conn.execute(
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('owned', 'owned', 1, 2, 0, 'alice', 1)",
            [],
        )
        .expect("owned insert must succeed");
        let visible: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE owner_id = ?1 AND tenant_id = ?2",
                params!["alice", 1],
                |row| row.get(0),
            )
            .expect("scoped count");
        assert_eq!(visible, 1, "owned session must be visible to its scope");
    }

    #[test]
    fn v4_upgrade_can_be_replayed_without_duplicating_columns() {
        let mut conn = open_v3();
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at, archived)
             VALUES ('legacy', 'legacy', 1, 2, 0)",
            [],
        )
        .expect("seed v3 session");
        assert_eq!(apply(&mut conn).expect("first upgrade"), SCHEMA_VERSION);
        let columns_before = session_columns(&conn);

        conn.execute_batch("PRAGMA user_version = 3;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay"), SCHEMA_VERSION);
        assert_eq!(session_columns(&conn), columns_before);
        let ownership: (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT owner_id, tenant_id FROM sessions WHERE id = 'legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("legacy ownership");
        assert_eq!(ownership, (None, None));
        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger' AND name = 'sessions_require_owner_insert'",
                [],
                |row| row.get(0),
            )
            .expect("trigger count");
        assert_eq!(triggers, 1);
        assert!(
            conn.execute(
                "INSERT INTO sessions (id, title, created_at, updated_at, archived)
                 VALUES ('unowned', 'x', 1, 2, 0)",
                [],
            )
            .is_err(),
            "replayed trigger must still reject unowned inserts"
        );
    }

    #[test]
    fn failed_v4_migration_rolls_back_columns_and_version() {
        let mut conn = open_v3();
        conn.execute(
            "INSERT INTO sessions (id, title, created_at, updated_at, archived)
             VALUES ('legacy', 'legacy', 1, 2, 0)",
            [],
        )
        .expect("seed v3 session");
        // 同名对象会让 v4 的索引创建失败（IF NOT EXISTS 仍会因命名冲突报错）。
        conn.execute_batch("CREATE VIEW idx_sessions_owner_created AS SELECT 1;")
            .expect("create conflicting view");

        let err = apply(&mut conn).expect_err("v4 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 3);
        let columns = session_columns(&conn);
        assert!(
            !columns.iter().any(|name| name == "owner_id")
                && !columns.iter().any(|name| name == "tenant_id"),
            "failed v4 must not leave columns behind: {columns:?}"
        );
        let triggers: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'trigger' AND name = 'sessions_require_owner_insert'",
                [],
                |row| row.get(0),
            )
            .expect("trigger count");
        assert_eq!(triggers, 0, "failed v4 must not leave triggers behind");
        let title: String = conn
            .query_row(
                "SELECT title FROM sessions WHERE id = 'legacy'",
                [],
                |row| row.get(0),
            )
            .expect("legacy row survives rollback");
        assert_eq!(title, "legacy");

        conn.execute_batch("DROP VIEW idx_sessions_owner_created;")
            .expect("drop conflicting view");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        let ownership: (Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT owner_id, tenant_id FROM sessions WHERE id = 'legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("legacy ownership");
        assert_eq!(ownership, (None, None));
        assert!(
            conn.execute(
                "INSERT INTO sessions (id, title, created_at, updated_at, archived)
                 VALUES ('unowned', 'x', 1, 2, 0)",
                [],
            )
            .is_err(),
            "retried migration must install the ownership trigger"
        );
    }

    fn preference_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM user_preferences", [], |row| {
            row.get(0)
        })
        .expect("count preferences")
    }

    #[test]
    fn upgrades_v4_to_v5_without_losing_existing_data_and_is_idempotent() {
        let mut conn = open_v4();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('u1', 'u1@example.com', 'u1', '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
                 VALUES ('s1', 'kept session', 'm', 3, 4, 0, 'u1', 1);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
                 VALUES ('m1', 's1', 1, 'user', 'kept message', 5, NULL);
             INSERT INTO settings (\"key\", value, updated_at)
                 VALUES ('global', '{\"kept\":true}', 6);",
        )
        .expect("seed v4 rows");
        assert_eq!(current_version(&conn).expect("v4 version"), 4);

        assert_eq!(apply(&mut conn).expect("upgrade to latest"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );

        let table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'user_preferences'",
                [],
                |row| row.get(0),
            )
            .expect("preferences table exists");
        assert_eq!(table, 1);
        assert_eq!(preference_count(&conn), 0, "migration must not invent rows");

        let title: String = conn
            .query_row("SELECT title FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })
            .expect("session survives");
        assert_eq!(title, "kept session");
        let message: String = conn
            .query_row("SELECT content FROM messages WHERE id = 'm1'", [], |row| {
                row.get(0)
            })
            .expect("message survives");
        assert_eq!(message, "kept message");
        let setting: String = conn
            .query_row(
                "SELECT value FROM settings WHERE \"key\" = 'global'",
                [],
                |row| row.get(0),
            )
            .expect("global setting survives");
        assert_eq!(setting, r#"{"kept":true}"#);

        conn.execute(
            "INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
             VALUES (7, 'u1', '{\"theme\":\"chiron-light\",\"language\":\"ar\"}', 10)",
            [],
        )
        .expect("write a preference row");

        // 重复应用是无害空操作，不能清空或改写偏好。
        for _ in 0..3 {
            assert_eq!(apply(&mut conn).expect("re-apply"), SCHEMA_VERSION);
        }
        assert_eq!(preference_count(&conn), 1);

        // 模拟版本号丢失后重放 v5：建表 IF NOT EXISTS，已有偏好保留。
        conn.execute_batch("PRAGMA user_version = 4;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay from v4"), SCHEMA_VERSION);
        let value: String = conn
            .query_row(
                "SELECT value FROM user_preferences
                 WHERE tenant_id = 7 AND user_id = 'u1'",
                [],
                |row| row.get(0),
            )
            .expect("preference survives replay");
        assert_eq!(value, r#"{"theme":"chiron-light","language":"ar"}"#);
        assert_eq!(preference_count(&conn), 1);
    }

    #[test]
    fn failed_v5_migration_rolls_back_objects_and_version() {
        let mut conn = open_v4();
        // 同名视图会让 v5 的索引创建失败（IF NOT EXISTS 仍会因命名冲突报错）。
        conn.execute_batch("CREATE VIEW idx_user_preferences_tenant_updated AS SELECT 1;")
            .expect("create conflicting view");
        let err = apply(&mut conn).expect_err("v5 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 4);

        conn.execute_batch("DROP VIEW idx_user_preferences_tenant_updated;")
            .expect("drop conflicting view");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(preference_count(&conn), 0);
    }

    #[test]
    fn v5_table_rejects_invalid_or_oversized_documents_from_direct_sql() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        assert_eq!(apply(&mut conn).expect("apply latest"), SCHEMA_VERSION);

        let valid = r#"{"theme":"chiron-dark","language":"zh-CN"}"#;
        conn.execute(
            "INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
             VALUES (1, 'u1', ?1, 1)",
            params![valid],
        )
        .expect("valid preference row must be accepted");

        for (label, value) in [
            ("invalid json", "not-json".to_owned()),
            (
                "unknown theme",
                r#"{"theme":"light","language":"zh-CN"}"#.to_owned(),
            ),
            (
                "unknown language",
                r#"{"theme":"chiron-dark","language":"fr"}"#.to_owned(),
            ),
            (
                "oversized document",
                format!(
                    r#"{{"theme":"chiron-dark","language":"zh-CN","pad":"{}"}}"#,
                    "x".repeat(2048)
                ),
            ),
        ] {
            let result = conn.execute(
                "INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
                 VALUES (1, 'u2', ?1, 1)",
                params![value],
            );
            assert!(result.is_err(), "{label} must be rejected by the schema");
        }

        for (label, user_id, tenant_id) in [
            ("blank user", "   ", 1_i64),
            ("non-positive tenant", "u3", 0_i64),
        ] {
            let result = conn.execute(
                "INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
                 VALUES (?1, ?2, ?3, 1)",
                params![tenant_id, user_id, valid],
            );
            assert!(result.is_err(), "{label} must be rejected by the schema");
        }
    }

    fn notification_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM notifications", [], |row| row.get(0))
            .expect("count notifications")
    }

    #[test]
    fn upgrades_v5_to_v6_without_losing_existing_data_and_is_idempotent() {
        let mut conn = open_v5();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('u1', 'u1@example.com', 'u1', '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
                 VALUES ('s1', 'kept session', 'm', 3, 4, 0, 'u1', 1);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
                 VALUES ('m1', 's1', 1, 'user', 'kept message', 5, NULL);
             INSERT INTO turns
                 (id, session_id, status, started_at, finished_at, error, model,
                  input_tokens, output_tokens)
                 VALUES ('t1', 's1', 'completed', 7, 8, NULL, 'm', 11, 12);
             INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
                 VALUES (1, 'u1', '{\"theme\":\"chiron-light\",\"language\":\"ar\"}', 9);",
        )
        .expect("seed v5 rows");
        assert_eq!(current_version(&conn).expect("v5 version"), 5);
        let preexisting: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'notifications'",
                [],
                |row| row.get(0),
            )
            .expect("count notifications before v6");
        assert_eq!(preexisting, 0, "v5 must not have a notifications table");

        assert_eq!(apply(&mut conn).expect("upgrade to v6"), SCHEMA_VERSION);
        assert_eq!(current_version(&conn).expect("v6 version"), SCHEMA_VERSION);
        assert_eq!(notification_count(&conn), 0, "migration must not seed rows");

        let title: String = conn
            .query_row("SELECT title FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })
            .expect("session survives");
        assert_eq!(title, "kept session");
        let message: String = conn
            .query_row("SELECT content FROM messages WHERE id = 'm1'", [], |row| {
                row.get(0)
            })
            .expect("message survives");
        assert_eq!(message, "kept message");
        let turn: (String, i64, i64) = conn
            .query_row(
                "SELECT status, input_tokens, output_tokens FROM turns WHERE id = 't1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("turn survives");
        assert_eq!(turn, ("completed".to_owned(), 11, 12));
        let preference: String = conn
            .query_row(
                "SELECT value FROM user_preferences WHERE tenant_id = 1 AND user_id = 'u1'",
                [],
                |row| row.get(0),
            )
            .expect("preference survives");
        assert_eq!(preference, r#"{"theme":"chiron-light","language":"ar"}"#);

        conn.execute(
            "INSERT INTO notifications
                 (id, tenant_id, user_id, kind, session_id, turn_id, detail, dedupe_key,
                  read_at, created_at)
             VALUES ('n1', 1, 'u1', 'turn_failed', 's1', 't1', 'provider failed',
                     'turn_failed:t1', NULL, 10)",
            [],
        )
        .expect("write a notification row");

        for _ in 0..3 {
            assert_eq!(
                apply(&mut conn).expect("re-apply latest"),
                SCHEMA_VERSION,
                "re-applying the latest schema is a no-op"
            );
        }
        assert_eq!(notification_count(&conn), 1);

        // 模拟版本号丢失后重放 v6：建表/索引 IF NOT EXISTS，已有通知与旧数据都保留。
        conn.execute_batch("PRAGMA user_version = 5;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay v6"), SCHEMA_VERSION);
        assert_eq!(notification_count(&conn), 1);
        let kept: String = conn
            .query_row(
                "SELECT detail FROM notifications WHERE id = 'n1'",
                [],
                |row| row.get(0),
            )
            .expect("notification survives replay");
        assert_eq!(kept, "provider failed");
        assert_eq!(
            conn.query_row("SELECT title FROM sessions WHERE id = 's1'", [], |row| {
                let title: String = row.get(0)?;
                Ok(title)
            })
            .expect("session survives replay"),
            "kept session"
        );
    }

    #[test]
    fn failed_v6_migration_rolls_back_objects_and_version() {
        let mut conn = open_v5();
        // 同名视图会让 v6 的索引创建失败（IF NOT EXISTS 仍会因命名冲突报错）。
        conn.execute_batch("CREATE VIEW idx_notifications_owner_created AS SELECT 1;")
            .expect("create conflicting view");
        let err = apply(&mut conn).expect_err("v6 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 5);
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'notifications'",
                [],
                |row| row.get(0),
            )
            .expect("count notifications after failed v6");
        assert_eq!(leftover, 0, "a failed v6 must not leave its table behind");

        conn.execute_batch("DROP VIEW idx_notifications_owner_created;")
            .expect("drop conflicting view");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(notification_count(&conn), 0);
    }

    #[test]
    fn v6_table_rejects_invalid_notifications_from_direct_sql() {
        let mut conn = open_v5();
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("enable foreign keys");
        conn.execute_batch(
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
                 VALUES ('s1', 'notify', 1, 2, 0, 'u1', 1);
             INSERT INTO turns (id, session_id, status, started_at)
                 VALUES ('t1', 's1', 'failed', 3);",
        )
        .expect("seed session and turn");
        assert_eq!(apply(&mut conn).expect("upgrade"), SCHEMA_VERSION);

        let valid = "INSERT INTO notifications
             (id, tenant_id, user_id, kind, session_id, turn_id, detail, dedupe_key,
              read_at, created_at)
             VALUES (?1, 1, 'u1', 'turn_failed', 's1', 't1', NULL, ?2, NULL, 10)";
        conn.execute(valid, params!["n1", "turn_failed:t1"])
            .expect("valid notification must be accepted");
        // 同一回合的不同 kind 是不同事件，允许各有一条。
        conn.execute(valid, params!["n2", "turn_interrupted:t1"])
            .expect("a different kind for the same turn is a different event");
        // 同一 (tenant, user, dedupe_key) 只能有一条。
        let duplicate = conn.execute(valid, params!["n3", "turn_failed:t1"]);
        assert!(
            duplicate.is_err(),
            "duplicate dedupe_key must be rejected by the unique constraint"
        );

        let insert = "INSERT INTO notifications
             (id, tenant_id, user_id, kind, session_id, turn_id, detail, dedupe_key,
              read_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 10)";
        let too_long = "x".repeat(501);
        type NotificationCase<'a> = (
            &'a str,
            (
                &'a str,
                i64,
                &'a str,
                &'a str,
                &'a str,
                &'a str,
                Option<&'a str>,
                &'a str,
            ),
        );
        let cases: Vec<NotificationCase<'_>> = vec![
            (
                "unsupported kind (payment notification)",
                ("n4", 1, "u1", "payment_succeeded", "s1", "t1", None, "k1"),
            ),
            (
                "unsupported kind (completed turn)",
                ("n5", 1, "u1", "turn_completed", "s1", "t1", None, "k2"),
            ),
            (
                "blank user",
                ("n6", 1, "   ", "turn_failed", "s1", "t1", None, "k3"),
            ),
            (
                "non-positive tenant",
                ("n7", 0, "u1", "turn_failed", "s1", "t1", None, "k4"),
            ),
            (
                "oversized detail",
                (
                    "n8",
                    1,
                    "u1",
                    "turn_failed",
                    "s1",
                    "t1",
                    Some(too_long.as_str()),
                    "k5",
                ),
            ),
            (
                "blank dedupe key",
                ("n9", 1, "u1", "turn_failed", "s1", "t1", None, "  "),
            ),
            (
                "dangling session",
                (
                    "n10",
                    1,
                    "u1",
                    "turn_failed",
                    "missing-session",
                    "t1",
                    None,
                    "k6",
                ),
            ),
            (
                "dangling turn",
                (
                    "n11",
                    1,
                    "u1",
                    "turn_failed",
                    "s1",
                    "missing-turn",
                    None,
                    "k7",
                ),
            ),
        ];
        for (label, (id, tenant, user, kind, session, turn, detail, dedupe)) in cases {
            let result = conn.execute(
                insert,
                params![id, tenant, user, kind, session, turn, detail, dedupe],
            );
            assert!(result.is_err(), "{label} must be rejected by the schema");
        }
        let boundary = "y".repeat(500);
        conn.execute(valid, params!["n12", "turn_interrupted:other"])
            .expect("seed another row for the boundary check");
        conn.execute(
            "UPDATE notifications SET detail = ?1 WHERE id = 'n12'",
            params![boundary],
        )
        .expect("a 500-char detail is within the limit");
        assert!(
            conn.execute(
                "UPDATE notifications SET detail = ?1 WHERE id = 'n12'",
                params![format!("{boundary}z")],
            )
            .is_err(),
            "a 501-char detail must be rejected"
        );
    }

    fn memory_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .expect("count memories")
    }

    #[test]
    fn upgrades_v6_to_v7_without_losing_existing_data_and_is_idempotent() {
        let mut conn = open_v6();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('u1', 'u1@example.com', 'u1', '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
                 VALUES ('s1', 'kept session', 'm', 3, 4, 0, 'u1', 1);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
                 VALUES ('m1', 's1', 1, 'user', 'kept message', 5, NULL);
             INSERT INTO turns (id, session_id, status, started_at)
                 VALUES ('t1', 's1', 'failed', 6);
             INSERT INTO notifications
                 (id, tenant_id, user_id, kind, session_id, turn_id, detail, dedupe_key,
                  read_at, created_at)
                 VALUES ('n1', 1, 'u1', 'turn_failed', 's1', 't1', 'provider failed',
                         'turn_failed:t1', NULL, 7);
             INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
                 VALUES (1, 'u1', '{\"theme\":\"chiron-light\",\"language\":\"ar\"}', 8);",
        )
        .expect("seed v6 rows");
        assert_eq!(current_version(&conn).expect("v6 version"), 6);
        let preexisting: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'memories'",
                [],
                |row| row.get(0),
            )
            .expect("count memories before v7");
        assert_eq!(preexisting, 0, "v6 must not have a memories table");

        assert_eq!(apply(&mut conn).expect("upgrade to v7"), SCHEMA_VERSION);
        assert_eq!(current_version(&conn).expect("v7 version"), SCHEMA_VERSION);
        assert_eq!(memory_count(&conn), 0, "migration must not seed rows");

        let title: String = conn
            .query_row("SELECT title FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })
            .expect("session survives");
        assert_eq!(title, "kept session");
        let message: String = conn
            .query_row("SELECT content FROM messages WHERE id = 'm1'", [], |row| {
                row.get(0)
            })
            .expect("message survives");
        assert_eq!(message, "kept message");
        let notification: String = conn
            .query_row(
                "SELECT detail FROM notifications WHERE id = 'n1'",
                [],
                |row| row.get(0),
            )
            .expect("notification survives");
        assert_eq!(notification, "provider failed");
        let preference: String = conn
            .query_row(
                "SELECT value FROM user_preferences WHERE tenant_id = 1 AND user_id = 'u1'",
                [],
                |row| row.get(0),
            )
            .expect("preference survives");
        assert_eq!(preference, r#"{"theme":"chiron-light","language":"ar"}"#);

        conn.execute(
            "INSERT INTO memories
                 (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                  created_at, updated_at)
             VALUES ('mem1', 1, 'u1', 'prefers dark mode', 'preference', 'user', NULL,
                     '[\"ui\"]', 'manual', 9, 9)",
            [],
        )
        .expect("write a memory row");

        for _ in 0..3 {
            assert_eq!(
                apply(&mut conn).expect("re-apply latest"),
                SCHEMA_VERSION,
                "re-applying the latest schema is a no-op"
            );
        }
        assert_eq!(memory_count(&conn), 1);

        // 模拟版本号丢失后重放 v7：建表 / 索引 IF NOT EXISTS，已有记忆与旧数据都保留。
        conn.execute_batch("PRAGMA user_version = 6;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay v7"), SCHEMA_VERSION);
        assert_eq!(memory_count(&conn), 1);
        let kept: String = conn
            .query_row(
                "SELECT content FROM memories WHERE id = 'mem1'",
                [],
                |row| row.get(0),
            )
            .expect("memory survives replay");
        assert_eq!(kept, "prefers dark mode");
    }

    #[test]
    fn failed_v7_migration_rolls_back_objects_and_version() {
        let mut conn = open_v6();
        // 同名视图会让 v7 的索引创建失败（IF NOT EXISTS 仍会因命名冲突报错）。
        conn.execute_batch("CREATE VIEW idx_memories_owner_updated AS SELECT 1;")
            .expect("create conflicting view");
        let err = apply(&mut conn).expect_err("v7 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 6);
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'memories'",
                [],
                |row| row.get(0),
            )
            .expect("count memories after failed v7");
        assert_eq!(leftover, 0, "a failed v7 must not leave its table behind");

        conn.execute_batch("DROP VIEW idx_memories_owner_updated;")
            .expect("drop conflicting view");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(memory_count(&conn), 0);
    }

    #[test]
    fn v7_table_rejects_invalid_memories_from_direct_sql() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        assert_eq!(apply(&mut conn).expect("apply latest"), SCHEMA_VERSION);

        let valid = "INSERT INTO memories
             (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
              created_at, updated_at)
             VALUES (?1, 1, 'u1', ?2, 'fact', 'user', NULL, ?3, 'manual', 1, 1)";
        conn.execute(valid, params!["m-ok", "within limits", "[\"tag\"]"])
            .expect("valid memory must be accepted");
        // 标签数上限的边界：16 个标签可插入，17 个由 CHECK 拒绝。
        let sixteen = format!(
            "[{}]",
            (0..16)
                .map(|i| format!("\"t{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );
        conn.execute(valid, params!["m-16", "sixteen tags", sixteen])
            .expect("16 tags are within the limit");
        let seventeen = format!(
            "[{}]",
            (0..17)
                .map(|i| format!("\"t{i}\""))
                .collect::<Vec<_>>()
                .join(",")
        );

        let insert = "INSERT INTO memories
             (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
              created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)";
        let long_content = "x".repeat(4001);
        type MemoryCase<'a> = (
            &'a str,
            (
                String,
                i64,
                &'a str,
                &'a str,
                &'a str,
                &'a str,
                Option<&'a str>,
                &'a str,
                &'a str,
                i64,
                i64,
            ),
        );
        let cases: Vec<MemoryCase<'_>> = vec![
            (
                "blank id",
                (
                    "   ".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "blank user",
                (
                    "m2".to_owned(),
                    1,
                    "   ",
                    "x",
                    "fact",
                    "user",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "non-positive tenant",
                (
                    "m3".to_owned(),
                    0,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "blank content",
                (
                    "m4".to_owned(),
                    1,
                    "u1",
                    "   ",
                    "fact",
                    "user",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "oversized content",
                (
                    "m5".to_owned(),
                    1,
                    "u1",
                    &long_content,
                    "fact",
                    "user",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "unknown kind",
                (
                    "m6".to_owned(),
                    1,
                    "u1",
                    "x",
                    "automatic",
                    "user",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "unknown scope",
                (
                    "m7".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "global",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "user scope with session",
                (
                    "m8".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    Some("s1"),
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "session scope without session",
                (
                    "m9".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "session",
                    None,
                    "[]",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "invalid tags json",
                (
                    "m10".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    "not-json",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "tags not an array",
                (
                    "m11".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    "{\"tag\":1}",
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "too many tags",
                (
                    "m12".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    &seventeen,
                    "manual",
                    1,
                    1,
                ),
            ),
            (
                "unknown source",
                (
                    "m13".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    "[]",
                    "automatic",
                    1,
                    1,
                ),
            ),
            (
                "updated before created",
                (
                    "m14".to_owned(),
                    1,
                    "u1",
                    "x",
                    "fact",
                    "user",
                    None,
                    "[]",
                    "manual",
                    2,
                    1,
                ),
            ),
        ];
        for (
            label,
            (id, tenant, user, content, kind, scope, session, tags, source, created, updated),
        ) in cases
        {
            let result = conn.execute(
                insert,
                params![
                    id, tenant, user, content, kind, scope, session, tags, source, created, updated
                ],
            );
            assert!(result.is_err(), "{label} must be rejected by the schema");
        }

        let boundary = "z".repeat(4000);
        conn.execute(
            "UPDATE memories SET content = ?1 WHERE id = 'm-ok'",
            params![boundary],
        )
        .expect("a 4000-char content is within the limit");
        assert!(
            conn.execute(
                "UPDATE memories SET content = ?1 WHERE id = 'm-ok'",
                params![format!("{boundary}z")],
            )
            .is_err(),
            "a 4001-char content must be rejected"
        );
    }

    /// Apply v1..v9 to a fresh in-memory database (the immediately preceding schema).
    fn open_v9_for_agents() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        apply_v1(&mut conn).expect("apply v1");
        apply_v2(&mut conn).expect("apply v2");
        apply_v3(&mut conn).expect("apply v3");
        apply_v4(&mut conn).expect("apply v4");
        apply_v5(&mut conn).expect("apply v5");
        apply_v6(&mut conn).expect("apply v6");
        apply_v7(&mut conn).expect("apply v7");
        apply_v8(&mut conn).expect("apply v8");
        apply_v9(&mut conn).expect("apply v9");
        conn
    }

    fn agent_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM agents", [], |row| row.get(0))
            .expect("count agents")
    }

    #[test]
    fn upgrades_v9_to_v10_without_losing_existing_data_and_is_idempotent() {
        let mut conn = open_v9_for_agents();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, password_hash, created_at, updated_at)
                 VALUES ('u1', 'u1@example.com', 'u1', '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
                 VALUES ('s1', 'kept session', 'm', 3, 4, 0, 'u1', 1);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
                 VALUES ('m1', 's1', 1, 'user', 'kept message', 5, NULL);
             INSERT INTO knowledge_bases
                 (id, tenant_id, user_id, name, description, created_at, updated_at)
                 VALUES ('kb1', 1, 'u1', 'kept kb', '', 6, 6);
             INSERT INTO skills
                 (id, tenant_id, user_id, name, name_key, description, instructions, source,
                  tags, enabled, created_at, updated_at)
                 VALUES ('sk1', 1, 'u1', 'Kept Skill', 'kept skill', '', 'do a thing', 'manual',
                         '[]', 1, 7, 7);",
        )
        .expect("seed v9 rows");
        assert_eq!(current_version(&conn).expect("v9 version"), 9);
        let preexisting: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'agents'",
                [],
                |row| row.get(0),
            )
            .expect("count agents before v10");
        assert_eq!(preexisting, 0, "v9 must not have an agents table");

        assert_eq!(apply(&mut conn).expect("upgrade to v10"), SCHEMA_VERSION);
        assert_eq!(current_version(&conn).expect("v10 version"), SCHEMA_VERSION);
        assert_eq!(agent_count(&conn), 0, "migration must not seed agents");

        for (sql, expected) in [
            ("SELECT title FROM sessions WHERE id = 's1'", "kept session"),
            (
                "SELECT content FROM messages WHERE id = 'm1'",
                "kept message",
            ),
            (
                "SELECT name FROM knowledge_bases WHERE id = 'kb1'",
                "kept kb",
            ),
            ("SELECT name FROM skills WHERE id = 'sk1'", "Kept Skill"),
            ("SELECT email FROM users WHERE id = 'u1'", "u1@example.com"),
        ] {
            let value: String = conn
                .query_row(sql, [], |row| row.get(0))
                .expect("old row survives v10");
            assert_eq!(value, expected, "{sql}");
        }

        conn.execute(
            "INSERT INTO agents
                 (id, tenant_id, user_id, name, name_key, description, instructions, model,
                  tools, visibility, enabled, created_at, updated_at)
             VALUES ('ag1', 1, 'u1', 'Reviewer', 'reviewer', 'reviews code', 'be thorough',
                     'gpt-test', '[\"read_file\"]', 'private', 1, 8, 9)",
            [],
        )
        .expect("write an agent row");

        for _ in 0..3 {
            assert_eq!(
                apply(&mut conn).expect("re-apply latest"),
                SCHEMA_VERSION,
                "re-applying the latest schema is a no-op"
            );
        }
        assert_eq!(agent_count(&conn), 1);

        // Simulate a lost version number: replaying v10 must keep the existing agent row.
        conn.execute_batch("PRAGMA user_version = 9;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay v10"), SCHEMA_VERSION);
        assert_eq!(agent_count(&conn), 1);
        let kept: String = conn
            .query_row(
                "SELECT instructions FROM agents WHERE id = 'ag1'",
                [],
                |row| row.get(0),
            )
            .expect("agent survives replay");
        assert_eq!(kept, "be thorough");
    }

    #[test]
    fn failed_v10_migration_rolls_back_objects_and_version() {
        let mut conn = open_v9_for_agents();
        // A same-named view makes the v10 index creation fail (IF NOT EXISTS still conflicts).
        conn.execute_batch("CREATE VIEW idx_agents_owner_updated AS SELECT 1;")
            .expect("create conflicting view");
        let err = apply(&mut conn).expect_err("v10 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 9);
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'agents'",
                [],
                |row| row.get(0),
            )
            .expect("count agents after failed v10");
        assert_eq!(leftover, 0, "a failed v10 must not leave its table behind");

        conn.execute_batch("DROP VIEW idx_agents_owner_updated;")
            .expect("drop conflicting view");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(agent_count(&conn), 0);
    }

    #[test]
    fn v10_table_rejects_invalid_agents_from_direct_sql() {
        let mut conn = open_v9_for_agents();
        assert_eq!(apply(&mut conn).expect("apply latest"), SCHEMA_VERSION);

        let insert = "INSERT INTO agents
             (id, tenant_id, user_id, name, name_key, description, instructions, model,
              tools, visibility, enabled, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)";
        let valid = (
            "ag-ok",
            1_i64,
            "u1",
            "Reviewer",
            "reviewer",
            "reviews code",
            "be thorough",
            Some("gpt-test"),
            "[\"read_file\"]",
            "private",
            1_i64,
            1_i64,
            1_i64,
        );
        conn.execute(
            insert,
            params![
                valid.0, valid.1, valid.2, valid.3, valid.4, valid.5, valid.6, valid.7, valid.8,
                valid.9, valid.10, valid.11, valid.12
            ],
        )
        .expect("valid agent must be accepted");

        // Same lowercased name in one owner is a conflict and must not overwrite.
        let duplicate = conn.execute(
            insert,
            params![
                "ag-dup",
                1_i64,
                "u1",
                "REVIEWER",
                "reviewer",
                "",
                "other",
                None::<String>,
                "[]",
                "private",
                1_i64,
                2_i64,
                2_i64
            ],
        );
        assert!(duplicate.is_err(), "duplicate name_key must be rejected");
        // The same name is allowed for another user and another tenant.
        for (id, tenant, user) in [("ag-u2", 1_i64, "u2"), ("ag-t2", 2_i64, "u1")] {
            conn.execute(
                insert,
                params![
                    id,
                    tenant,
                    user,
                    "Reviewer",
                    "reviewer",
                    "",
                    "other",
                    None::<String>,
                    "[]",
                    "private",
                    1_i64,
                    3_i64,
                    3_i64
                ],
            )
            .expect("same name in another scope must be allowed");
        }

        let long_name = "n".repeat(101);
        let long_description = "d".repeat(1001);
        let long_model = "m".repeat(201);
        let long_tools = format!("[\"{}\"]", "t".repeat(5000));
        type AgentCase<'a> = (
            &'a str,
            (
                &'a str,
                i64,
                &'a str,
                &'a str,
                &'a str,
                &'a str,
                &'a str,
                Option<&'a str>,
                &'a str,
                &'a str,
                i64,
                i64,
                i64,
            ),
        );
        let cases: Vec<AgentCase<'_>> = vec![
            (
                "blank user",
                (
                    "a1", 1, "   ", "A", "a", "", "x", None, "[]", "private", 1, 1, 1,
                ),
            ),
            (
                "non-positive tenant",
                (
                    "a2", 0, "u1", "A", "a", "", "x", None, "[]", "private", 1, 1, 1,
                ),
            ),
            (
                "blank name",
                (
                    "a3", 1, "u1", "   ", "a", "", "x", None, "[]", "private", 1, 1, 1,
                ),
            ),
            (
                "overlong name",
                (
                    "a4",
                    1,
                    "u1",
                    long_name.as_str(),
                    "a",
                    "",
                    "x",
                    None,
                    "[]",
                    "private",
                    1,
                    1,
                    1,
                ),
            ),
            (
                "overlong description",
                (
                    "a5",
                    1,
                    "u1",
                    "A",
                    "a",
                    long_description.as_str(),
                    "x",
                    None,
                    "[]",
                    "private",
                    1,
                    1,
                    1,
                ),
            ),
            (
                "blank instructions",
                (
                    "a6", 1, "u1", "A", "a", "", "   ", None, "[]", "private", 1, 1, 1,
                ),
            ),
            (
                "blank model",
                (
                    "a7",
                    1,
                    "u1",
                    "A",
                    "a",
                    "",
                    "x",
                    Some("   "),
                    "[]",
                    "private",
                    1,
                    1,
                    1,
                ),
            ),
            (
                "overlong model",
                (
                    "a8",
                    1,
                    "u1",
                    "A",
                    "a",
                    "",
                    "x",
                    Some(long_model.as_str()),
                    "[]",
                    "private",
                    1,
                    1,
                    1,
                ),
            ),
            (
                "invalid tools json",
                (
                    "a9", 1, "u1", "A", "a", "", "x", None, "not-json", "private", 1, 1, 1,
                ),
            ),
            (
                "tools not an array",
                (
                    "a10", 1, "u1", "A", "a", "", "x", None, "{}", "private", 1, 1, 1,
                ),
            ),
            (
                "oversized tools",
                (
                    "a11",
                    1,
                    "u1",
                    "A",
                    "a",
                    "",
                    "x",
                    None,
                    long_tools.as_str(),
                    "private",
                    1,
                    1,
                    1,
                ),
            ),
            (
                "non-private visibility",
                (
                    "a12", 1, "u1", "A", "a", "", "x", None, "[]", "public", 1, 1, 1,
                ),
            ),
            (
                "invalid enabled flag",
                (
                    "a13", 1, "u1", "A", "a", "", "x", None, "[]", "private", 2, 1, 1,
                ),
            ),
            (
                "updated before created",
                (
                    "a14", 1, "u1", "A", "a", "", "x", None, "[]", "private", 1, 2, 1,
                ),
            ),
        ];
        for (
            label,
            (
                id,
                tenant,
                user,
                name,
                key,
                description,
                instructions,
                model,
                tools,
                visibility,
                enabled,
                created,
                updated,
            ),
        ) in cases
        {
            let result = conn.execute(
                insert,
                params![
                    id,
                    tenant,
                    user,
                    name,
                    key,
                    description,
                    instructions,
                    model,
                    tools,
                    visibility,
                    enabled,
                    created,
                    updated
                ],
            );
            assert!(result.is_err(), "{label} must be rejected by the schema");
        }

        // Boundary: exactly 16 KiB of instructions is accepted, one more byte is rejected.
        let ok = "x".repeat(16384);
        conn.execute(
            insert,
            params![
                "a-boundary",
                1_i64,
                "u1",
                "Boundary",
                "boundary",
                "",
                ok,
                None::<String>,
                "[]",
                "private",
                1_i64,
                4_i64,
                4_i64
            ],
        )
        .expect("16 KiB instructions are within the limit");
        assert!(
            conn.execute(
                "UPDATE agents SET instructions = ?1 WHERE id = 'a-boundary'",
                params![format!("{}y", "x".repeat(16384))],
            )
            .is_err(),
            "instructions larger than 16 KiB must be rejected"
        );
    }

    /// 依次应用 v1..v10，得到立即前一个版本的数据库。
    fn open_v10_for_audit() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        apply_v1(&mut conn).expect("apply v1");
        apply_v2(&mut conn).expect("apply v2");
        apply_v3(&mut conn).expect("apply v3");
        apply_v4(&mut conn).expect("apply v4");
        apply_v5(&mut conn).expect("apply v5");
        apply_v6(&mut conn).expect("apply v6");
        apply_v7(&mut conn).expect("apply v7");
        apply_v8(&mut conn).expect("apply v8");
        apply_v9(&mut conn).expect("apply v9");
        apply_v10(&mut conn).expect("apply v10");
        conn
    }

    fn audit_count(conn: &Connection) -> i64 {
        conn.query_row("SELECT COUNT(*) FROM audit_events", [], |row| row.get(0))
            .expect("count audit events")
    }

    #[test]
    fn upgrades_v10_to_v11_without_losing_existing_data_and_is_idempotent() {
        let mut conn = open_v10_for_audit();
        conn.execute_batch(
            "INSERT INTO users (id, email, username, name, role, tenant_id, password_hash,
                                created_at, updated_at)
             VALUES ('u1', 'owner@example.com', 'owner', 'Owner', 'owner', 1,
                     '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('s1', 'kept session', 'm', 3, 4, 0, 'u1', 1);
             INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES ('m1', 's1', 1, 'user', 'kept message', 5, NULL);
             INSERT INTO settings (\"key\", value, updated_at)
             VALUES ('global', '{\"kept\":true}', 6);
             INSERT INTO agents
                 (id, tenant_id, user_id, name, name_key, description, instructions, model,
                  tools, visibility, enabled, created_at, updated_at)
             VALUES ('ag1', 1, 'u1', 'Reviewer', 'reviewer', '', 'be thorough', NULL, '[]',
                     'private', 1, 7, 7);",
        )
        .expect("seed v10 rows");
        assert_eq!(current_version(&conn).expect("v10 version"), 10);
        let preexisting: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'audit_events'",
                [],
                |row| row.get(0),
            )
            .expect("count audit table before v11");
        assert_eq!(preexisting, 0, "v10 must not have an audit_events table");

        assert_eq!(apply(&mut conn).expect("upgrade to v11"), SCHEMA_VERSION);
        assert_eq!(current_version(&conn).expect("v11 version"), SCHEMA_VERSION);
        assert_eq!(
            audit_count(&conn),
            0,
            "migration must not invent audit rows"
        );

        for (sql, expected) in [
            ("SELECT title FROM sessions WHERE id = 's1'", "kept session"),
            (
                "SELECT content FROM messages WHERE id = 'm1'",
                "kept message",
            ),
            ("SELECT name FROM agents WHERE id = 'ag1'", "Reviewer"),
            ("SELECT role FROM users WHERE id = 'u1'", "owner"),
            (
                "SELECT password_hash FROM users WHERE id = 'u1'",
                "$argon2id$hash",
            ),
            (
                "SELECT value FROM settings WHERE \"key\" = 'global'",
                "{\"kept\":true}",
            ),
        ] {
            let value: String = conn
                .query_row(sql, [], |row| row.get(0))
                .expect("old row survives v11");
            assert_eq!(value, expected, "{sql}");
        }

        conn.execute(
            "INSERT INTO audit_events
                 (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES ('ev1', 1, 'u1', 'admin.user.role_updated', 'user', 'u2',
                     '{\"previous_role\":\"member\",\"new_role\":\"readonly\"}', 8)",
            [],
        )
        .expect("write an audit row");

        for _ in 0..3 {
            assert_eq!(
                apply(&mut conn).expect("re-apply latest"),
                SCHEMA_VERSION,
                "re-applying the latest schema is a no-op"
            );
        }
        assert_eq!(audit_count(&conn), 1);

        // 模拟版本号丢失后重放 v11：建表/索引 IF NOT EXISTS，已有审计与旧数据都保留。
        conn.execute_batch("PRAGMA user_version = 10;")
            .expect("reset version");
        assert_eq!(apply(&mut conn).expect("replay v11"), SCHEMA_VERSION);
        assert_eq!(audit_count(&conn), 1);
        let kept: String = conn
            .query_row(
                "SELECT details FROM audit_events WHERE id = 'ev1'",
                [],
                |row| row.get(0),
            )
            .expect("audit row survives replay");
        assert_eq!(
            kept,
            "{\"previous_role\":\"member\",\"new_role\":\"readonly\"}"
        );
        let title: String = conn
            .query_row("SELECT title FROM sessions WHERE id = 's1'", [], |row| {
                row.get(0)
            })
            .expect("session survives replay");
        assert_eq!(title, "kept session");
    }

    #[test]
    fn failed_v11_migration_rolls_back_objects_and_version() {
        let mut conn = open_v10_for_audit();
        // 同名视图会让 v11 的索引创建失败（IF NOT EXISTS 仍会因命名冲突报错）。
        conn.execute_batch("CREATE VIEW idx_audit_events_tenant_created AS SELECT 1;")
            .expect("create conflicting view");
        let err = apply(&mut conn).expect_err("v11 must fail");
        assert!(
            matches!(err, StoreError::Sqlite(_)),
            "unexpected error: {err:?}"
        );
        assert_eq!(current_version(&conn).expect("version"), 10);
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'audit_events'",
                [],
                |row| row.get(0),
            )
            .expect("count audit_events after failed v11");
        assert_eq!(leftover, 0, "a failed v11 must not leave its table behind");

        conn.execute_batch("DROP VIEW idx_audit_events_tenant_created;")
            .expect("drop conflicting view");
        assert_eq!(apply(&mut conn).expect("retry"), SCHEMA_VERSION);
        assert_eq!(audit_count(&conn), 0);
    }

    #[test]
    fn v11_table_rejects_invalid_audit_rows_from_direct_sql() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        assert_eq!(apply(&mut conn).expect("apply latest"), SCHEMA_VERSION);

        let insert = "INSERT INTO audit_events
             (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)";
        conn.execute(
            insert,
            params![
                "ev1",
                1_i64,
                "u1",
                "admin.user.role_updated",
                "user",
                "u2",
                "{\"previous_role\":\"member\",\"new_role\":\"readonly\"}",
                1_i64
            ],
        )
        .expect("valid audit row must be accepted");

        let too_long_id = "i".repeat(129);
        let too_long_actor = "a".repeat(201);
        let too_long_action = "x".repeat(101);
        let too_long_target_type = "t".repeat(65);
        let too_long_target_id = "u".repeat(201);
        let too_long_details = format!("{{\"pad\":\"{}\"}}", "x".repeat(4096));
        type AuditCase<'a> = (
            &'a str,
            (
                &'a str,
                i64,
                &'a str,
                &'a str,
                &'a str,
                &'a str,
                &'a str,
                i64,
            ),
        );
        let cases: Vec<AuditCase<'_>> = vec![
            ("blank id", ("   ", 1, "u1", "a", "user", "u2", "{}", 1)),
            (
                "overlong id",
                (too_long_id.as_str(), 1, "u1", "a", "user", "u2", "{}", 1),
            ),
            (
                "non-positive tenant",
                ("ev2", 0, "u1", "a", "user", "u2", "{}", 1),
            ),
            ("blank actor", ("ev3", 1, "   ", "a", "user", "u2", "{}", 1)),
            (
                "overlong actor",
                (
                    "ev4",
                    1,
                    too_long_actor.as_str(),
                    "a",
                    "user",
                    "u2",
                    "{}",
                    1,
                ),
            ),
            (
                "blank action",
                ("ev5", 1, "u1", "  ", "user", "u2", "{}", 1),
            ),
            (
                "overlong action",
                (
                    "ev6",
                    1,
                    "u1",
                    too_long_action.as_str(),
                    "user",
                    "u2",
                    "{}",
                    1,
                ),
            ),
            (
                "blank target type",
                ("ev7", 1, "u1", "a", "   ", "u2", "{}", 1),
            ),
            (
                "overlong target type",
                (
                    "ev8",
                    1,
                    "u1",
                    "a",
                    too_long_target_type.as_str(),
                    "u2",
                    "{}",
                    1,
                ),
            ),
            (
                "overlong target id",
                (
                    "ev9",
                    1,
                    "u1",
                    "a",
                    "user",
                    too_long_target_id.as_str(),
                    "{}",
                    1,
                ),
            ),
            (
                "invalid details json",
                ("ev10", 1, "u1", "a", "user", "u2", "not-json", 1),
            ),
            (
                "details not an object",
                ("ev11", 1, "u1", "a", "user", "u2", "[]", 1),
            ),
            (
                "oversized details",
                (
                    "ev12",
                    1,
                    "u1",
                    "a",
                    "user",
                    "u2",
                    too_long_details.as_str(),
                    1,
                ),
            ),
            (
                "negative created_at",
                ("ev13", 1, "u1", "a", "user", "u2", "{}", -1),
            ),
        ];
        for (label, (id, tenant, actor, action, target_type, target_id, details, created_at)) in
            cases
        {
            let result = conn.execute(
                insert,
                params![
                    id,
                    tenant,
                    actor,
                    action,
                    target_type,
                    target_id,
                    details,
                    created_at
                ],
            );
            assert!(result.is_err(), "{label} must be rejected by the schema");
        }

        // 边界：4096 字节的 details 可以写入，4097 字节被拒绝。
        let overhead = "{\"pad\":\"\"}".len();
        let exact = format!("{{\"pad\":\"{}\"}}", "x".repeat(4096 - overhead));
        assert_eq!(exact.len(), 4096);
        conn.execute(
            insert,
            params!["ev-boundary", 1_i64, "u1", "a", "user", "u2", exact, 2_i64],
        )
        .expect("4 KiB details are within the limit");
        assert!(
            conn.execute(
                "UPDATE audit_events SET details = ?1 WHERE id = 'ev-boundary'",
                params![format!("{}z", exact)],
            )
            .is_err(),
            "details larger than 4 KiB must be rejected"
        );
    }

    #[test]
    fn v11_to_latest_chain_preserves_audit_rows_and_constraints() {
        // Build a database that stopped exactly at v11, seed a real audit row, then upgrade
        // to the current latest schema (v12 media migration or later).
        let mut conn = open_v10_for_audit();
        apply_v11(&mut conn).expect("apply v11");
        assert_eq!(current_version(&conn).expect("v11 version"), 11);
        let details = r#"{"previous_role":"member","new_role":"readonly"}"#;
        conn.execute(
            "INSERT INTO audit_events
                 (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES ('ev-chain', 1, 'owner1', 'admin.user.role_updated', 'user', 'member1', ?1, 42)",
            params![details],
        )
        .expect("seed audit row at v11");

        assert_eq!(apply(&mut conn).expect("upgrade to latest"), SCHEMA_VERSION);
        const {
            assert!(
                SCHEMA_VERSION >= 12,
                "this test requires the v12 migration to be wired after v11"
            );
        }
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );

        let row: (String, i64, String, String, String, String, i64) = conn
            .query_row(
                "SELECT actor_user_id, tenant_id, action, target_type, target_id, details, created_at
                 FROM audit_events WHERE id = 'ev-chain'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .expect("audit row survives the v11 -> latest upgrade");
        assert_eq!(
            row,
            (
                "owner1".to_owned(),
                1,
                "admin.user.role_updated".to_owned(),
                "user".to_owned(),
                "member1".to_owned(),
                details.to_owned(),
                42,
            )
        );

        // Re-applying the latest schema and replaying from a lost version number (v11) are
        // both no-ops for existing audit data.
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 11;")
            .expect("rewind version to 11");
        assert_eq!(apply(&mut conn).expect("replay from v11"), SCHEMA_VERSION);
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM audit_events WHERE id = 'ev-chain'",
                [],
                |row| row.get(0),
            )
            .expect("count audit rows");
        assert_eq!(count, 1, "replaying from v11 must keep the audit row");

        // v11 constraints stay enforced after later migrations: bad tenant / details / JSON fail.
        for sql in [
            "INSERT INTO audit_events
                 (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES ('bad-tenant', 0, 'owner1', 'a', 'user', 'x', '{}', 1)",
            "INSERT INTO audit_events
                 (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES ('bad-json', 1, 'owner1', 'a', 'user', 'x', 'not-json', 1)",
            "INSERT INTO audit_events
                 (id, tenant_id, actor_user_id, action, target_type, target_id, details, created_at)
             VALUES ('bad-empty', 1, '   ', 'a', 'user', 'x', '{}', 1)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "audit constraint must remain enforced: {sql}"
            );
        }
        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM audit_events", [], |row| row.get(0))
            .expect("count all audit rows");
        assert_eq!(total, 1, "rejected rows must not be stored");
    }

    /// 依次应用 v1..v12，得到立即前一个版本（v12）的数据库。
    fn open_v12_for_tool_preferences() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        apply_v1(&mut conn).expect("apply v1");
        apply_v2(&mut conn).expect("apply v2");
        apply_v3(&mut conn).expect("apply v3");
        apply_v4(&mut conn).expect("apply v4");
        apply_v5(&mut conn).expect("apply v5");
        apply_v6(&mut conn).expect("apply v6");
        apply_v7(&mut conn).expect("apply v7");
        apply_v8(&mut conn).expect("apply v8");
        apply_v9(&mut conn).expect("apply v9");
        apply_v10(&mut conn).expect("apply v10");
        apply_v11(&mut conn).expect("apply v11");
        apply_v12(&mut conn).expect("apply v12");
        conn
    }

    /// 依次应用 v1..v13，得到立即前一个版本（v13）的数据库。
    fn open_v13_for_model_providers() -> Connection {
        let mut conn = open_v12_for_tool_preferences();
        apply_v13(&mut conn).expect("apply v13");
        conn
    }

    /// 依次应用 v1..v14，得到立即前一个版本（v14）的数据库。
    fn open_v14_for_devices() -> Connection {
        let mut conn = open_v13_for_model_providers();
        apply_v14(&mut conn).expect("apply v14");
        conn
    }

    #[test]
    fn v12_to_v13_adds_tool_preferences_without_touching_existing_data() {
        let mut conn = open_v12_for_tool_preferences();
        assert_eq!(current_version(&conn).expect("v12 version"), 12);
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        conn.execute_batch(
            "INSERT INTO users
                 (id, email, username, name, role, tenant_id, password_hash, created_at, updated_at)
             VALUES ('owner1', 'owner@example.com', 'owner', 'Owner', 'owner', 1,
                     '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('sess_v12', 'kept session', 'm', 3, 4, 0, 'owner1', 1);
             INSERT INTO user_preferences (tenant_id, user_id, value, updated_at)
             VALUES (1, 'owner1', '{\"theme\":\"chiron-dark\",\"language\":\"zh-CN\"}', 5);
             INSERT INTO media_assets
                 (id, tenant_id, user_id, filename, media_type, size, sha256, storage_key, created_at)
             VALUES ('media_v12', 1, 'owner1', 'kept.png', 'image/png', 4,
                     '0000000000000000000000000000000000000000000000000000000000000000',
                     'opaque_key_v12', 6);",
        )
        .expect("seed v12 data");

        assert_eq!(
            apply(&mut conn).expect("upgrade v12 -> latest"),
            SCHEMA_VERSION
        );
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );
        let table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'tool_preferences'",
                [],
                |row| row.get(0),
            )
            .expect("tool_preferences table");
        assert_eq!(table, 1);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM tool_preferences", [], |row| {
                row.get(0)
            })
            .expect("count tool preferences");
        assert_eq!(rows, 0, "migration must not insert default rows");

        // 旧数据全部保留。
        let email: String = conn
            .query_row("SELECT email FROM users WHERE id = 'owner1'", [], |row| {
                row.get(0)
            })
            .expect("old user survives");
        assert_eq!(email, "owner@example.com");
        let title: String = conn
            .query_row(
                "SELECT title FROM sessions WHERE id = 'sess_v12'",
                [],
                |row| row.get(0),
            )
            .expect("old session survives");
        assert_eq!(title, "kept session");
        let value: String = conn
            .query_row(
                "SELECT value FROM user_preferences WHERE tenant_id = 1 AND user_id = 'owner1'",
                [],
                |row| row.get(0),
            )
            .expect("old preferences survive");
        assert_eq!(value, "{\"theme\":\"chiron-dark\",\"language\":\"zh-CN\"}");
        let filename: String = conn
            .query_row(
                "SELECT filename FROM media_assets WHERE id = 'media_v12'",
                [],
                |row| row.get(0),
            )
            .expect("old media asset survives");
        assert_eq!(filename, "kept.png");

        // 偏好按 (tenant_id, user_id, tool_name) 隔离；同工具名可分别属于不同用户/租户。
        for sql in [
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner1', 'tool_a', 0, 10)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner2', 'tool_a', 1, 11)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (2, 'owner1', 'tool_a', 0, 12)",
        ] {
            conn.execute(sql, []).expect("scoped preference insert");
        }
        // v13 约束仍然生效：非法作用域 / 空工具名 / 非法布尔 / 负时间 / 重复主键均被拒绝。
        for sql in [
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (0, 'owner1', 'tool_b', 0, 1)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, '   ', 'tool_b', 0, 1)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner1', '   ', 0, 1)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner1', 'tool_b', 2, 1)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner1', 'tool_b', 0, -1)",
            "INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner1', 'tool_a', 1, 13)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "v13 constraint must reject: {sql}"
            );
        }

        // 重复应用是无害空操作；版本号丢失后从 v12 重放也不会丢失偏好或旧数据。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 12;")
            .expect("rewind version to 12");
        assert_eq!(apply(&mut conn).expect("replay from v12"), SCHEMA_VERSION);
        let kept: i64 = conn
            .query_row("SELECT COUNT(*) FROM tool_preferences", [], |row| {
                row.get(0)
            })
            .expect("count kept preferences");
        assert_eq!(kept, 3, "replaying latest must keep existing preferences");
        let media: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM media_assets WHERE id = 'media_v12'",
                [],
                |row| row.get(0),
            )
            .expect("count kept media rows");
        assert_eq!(media, 1, "replaying latest must keep v12 media data");
    }

    #[test]
    fn v13_to_v14_adds_model_providers_without_touching_existing_data() {
        let mut conn = open_v13_for_model_providers();
        assert_eq!(current_version(&conn).expect("v13 version"), 13);
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        conn.execute_batch(
            "INSERT INTO users
                 (id, email, username, name, role, tenant_id, password_hash, created_at, updated_at)
             VALUES ('owner14', 'owner14@example.com', 'owner14', 'Owner', 'owner', 1,
                     '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('sess_v13', 'kept v13 session', 'm', 3, 4, 0, 'owner14', 1);
             INSERT INTO tool_preferences (tenant_id, user_id, tool_name, enabled, updated_at)
             VALUES (1, 'owner14', 'kept_tool', 0, 5);",
        )
        .expect("seed v13 data");

        assert_eq!(
            apply(&mut conn).expect("upgrade v13 -> v14"),
            SCHEMA_VERSION
        );
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );

        // 新表存在且迁移本身不写入任何 Provider 行。
        let table: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name = 'model_providers'",
                [],
                |row| row.get(0),
            )
            .expect("model_providers table");
        assert_eq!(table, 1);
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM model_providers", [], |row| row.get(0))
            .expect("count model providers");
        assert_eq!(rows, 0, "migration must not insert provider rows");

        // 表结构只有环境变量引用列，没有任何明文密钥列。
        let columns: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(model_providers)")
                .expect("table_info");
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .expect("column names");
            names
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("collect columns")
        };
        assert!(columns.iter().any(|name| name == "api_key_env"));
        assert!(
            !columns
                .iter()
                .any(|name| name == "api_key" || name == "secret"),
            "model_providers must not have a plaintext secret column: {columns:?}"
        );

        // v13 及更早的数据全部保留。
        let email: String = conn
            .query_row("SELECT email FROM users WHERE id = 'owner14'", [], |row| {
                row.get(0)
            })
            .expect("old user survives");
        assert_eq!(email, "owner14@example.com");
        let title: String = conn
            .query_row(
                "SELECT title FROM sessions WHERE id = 'sess_v13'",
                [],
                |row| row.get(0),
            )
            .expect("old session survives");
        assert_eq!(title, "kept v13 session");
        let tool_enabled: i64 = conn
            .query_row(
                "SELECT enabled FROM tool_preferences
                 WHERE tenant_id = 1 AND user_id = 'owner14' AND tool_name = 'kept_tool'",
                [],
                |row| row.get(0),
            )
            .expect("old tool preference survives");
        assert_eq!(tool_enabled, 0);

        // 合法 Provider 行（环境变量引用、无密钥值）可写入。
        conn.execute_batch(
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_a', 'Provider A', 'provider a', 'openai_compatible',
                     'http://127.0.0.1:9/v1', 'MY_PROVIDER_KEY', '[\"model-a\",\"model-b\"]',
                     'model-a', 1, 0, 10, 10);",
        )
        .expect("valid provider row");

        // v14 约束：非法 kind、空名称/URL、非法布尔、默认但停用、重名、重复默认都被拒绝。
        for sql in [
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_bad_kind', 'Bad Kind', 'bad kind', 'anthropic_messages',
                     'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm', 1, 0, 1, 1)",
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_bad_name', '   ', '   ', 'openai_compatible',
                     'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm', 1, 0, 1, 1)",
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_bad_url', 'Bad URL', 'bad url', 'openai_compatible',
                     '   ', NULL, '[\"m\"]', 'm', 1, 0, 1, 1)",
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_bad_bool', 'Bad Bool', 'bad bool', 'openai_compatible',
                     'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm', 2, 0, 1, 1)",
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_off_default', 'Off Default', 'off default', 'openai_compatible',
                     'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm', 0, 1, 1, 1)",
            "INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_dup_name', 'PROVIDER A', 'provider a', 'openai_compatible',
                     'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm', 1, 0, 1, 1)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "v14 constraint must reject: {sql}"
            );
        }
        // 默认 Provider 至多一个。
        conn.execute(
            "UPDATE model_providers SET is_default = 1 WHERE id = 'prov_a'",
            [],
        )
        .expect("first default allowed");
        assert!(
            conn.execute(
                "INSERT INTO model_providers
                     (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                      enabled, is_default, created_at, updated_at)
                 VALUES ('prov_second_default', 'Second Default', 'second default',
                         'openai_compatible', 'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm',
                         1, 1, 1, 1)",
                [],
            )
            .is_err(),
            "v14 must allow at most one default provider"
        );

        // 重复应用无害；版本号丢失后从 v13 重放仍保留旧数据与 Provider。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 13;")
            .expect("rewind version to 13");
        assert_eq!(apply(&mut conn).expect("replay from v13"), SCHEMA_VERSION);
        let providers: i64 = conn
            .query_row("SELECT COUNT(*) FROM model_providers", [], |row| row.get(0))
            .expect("count kept providers");
        assert_eq!(providers, 1, "replaying v14 must keep provider rows");
        let sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'sess_v13'",
                [],
                |row| row.get(0),
            )
            .expect("count kept sessions");
        assert_eq!(sessions, 1, "replaying v14 must keep v13 sessions");
    }

    #[test]
    fn v14_to_v15_adds_device_identity_tables_without_touching_existing_data() {
        let mut conn = open_v14_for_devices();
        assert_eq!(current_version(&conn).expect("v14 version"), 14);
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        conn.execute_batch(
            "INSERT INTO users
                 (id, email, username, name, role, tenant_id, password_hash, created_at, updated_at)
             VALUES ('owner15', 'owner15@example.com', 'owner15', 'Owner', 'owner', 1,
                     '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('sess_v14', 'kept v14 session', 'm', 3, 4, 0, 'owner15', 1);
             INSERT INTO model_providers
                 (id, name, name_key, kind, base_url, api_key_env, models, default_model,
                  enabled, is_default, created_at, updated_at)
             VALUES ('prov_v15', 'Provider 15', 'provider 15', 'openai_compatible',
                     'http://127.0.0.1:9/v1', NULL, '[\"m\"]', 'm', 1, 0, 10, 10);",
        )
        .expect("seed v14 data");

        assert_eq!(
            apply(&mut conn).expect("upgrade v14 -> v15"),
            SCHEMA_VERSION
        );
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );

        // 新表存在且迁移本身不写入任何设备 / nonce 行。
        for table in ["devices", "device_proof_nonces"] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("table lookup");
            assert_eq!(exists, 1, "{table} must exist");
            let rows: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count rows");
            assert_eq!(rows, 0, "migration must not insert rows into {table}");
        }

        // 表结构不包含私钥或明文票据列。
        let device_columns: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(devices)")
                .expect("table_info devices");
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .expect("device column names");
            names
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("collect device columns")
        };
        for forbidden in ["private_key", "secret", "ticket", "token"] {
            assert!(
                !device_columns.iter().any(|name| name.contains(forbidden)),
                "devices must not store {forbidden}: {device_columns:?}"
            );
        }
        assert!(device_columns.iter().any(|name| name == "public_key"));
        assert!(device_columns.iter().any(|name| name == "key_id"));

        // 合法设备行可写入。
        conn.execute_batch(
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner15', 'device_v15', 'ed25519', '0123456789abcdef0123456789abcdef',
                     'MCowBQYDK2VwAyEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=',
                     10, 10, 10, NULL, NULL);
             INSERT INTO device_proof_nonces (nonce_hash, expires_at)
             VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 100);",
        )
        .expect("valid v15 rows");

        // v15 约束：非法作用域 / 算法 / key_id / 撤销一致性 / 空公钥 / 重复主键均被拒绝。
        for sql in [
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (0, 'owner15', 'd1', 'ed25519', '0123456789abcdef0123456789abcdef', 'cA==',
                     1, 1, 1, NULL, NULL)",
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, '   ', 'd2', 'ed25519', '0123456789abcdef0123456789abcdef', 'cA==',
                     1, 1, 1, NULL, NULL)",
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner15', 'd3', 'rsa', '0123456789abcdef0123456789abcdef', 'cA==',
                     1, 1, 1, NULL, NULL)",
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner15', 'd4', 'ed25519', 'short', 'cA==', 1, 1, 1, NULL, NULL)",
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner15', 'd5', 'ed25519', '0123456789abcdef0123456789abcdef', '   ',
                     1, 1, 1, NULL, NULL)",
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner15', 'd6', 'ed25519', '0123456789abcdef0123456789abcdef', 'cA==',
                     1, 1, 1, 5, NULL)",
            "INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner15', 'device_v15', 'ed25519', '0123456789abcdef0123456789abcdef',
                     'cA==', 1, 1, 1, NULL, NULL)",
            "INSERT INTO device_proof_nonces (nonce_hash, expires_at)
             VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 200)",
            "INSERT INTO device_proof_nonces (nonce_hash, expires_at) VALUES ('short', 10)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "v15 constraint must reject: {sql}"
            );
        }

        // 旧数据全部保留。
        let title: String = conn
            .query_row(
                "SELECT title FROM sessions WHERE id = 'sess_v14'",
                [],
                |row| row.get(0),
            )
            .expect("old session survives");
        assert_eq!(title, "kept v14 session");
        let provider: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM model_providers WHERE id = 'prov_v15'",
                [],
                |row| row.get(0),
            )
            .expect("old provider survives");
        assert_eq!(provider, 1);

        // 重复应用无害；版本号丢失后从 v14 重放仍保留旧数据与设备行。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 14;")
            .expect("rewind version to 14");
        assert_eq!(apply(&mut conn).expect("replay from v14"), SCHEMA_VERSION);
        let devices: i64 = conn
            .query_row("SELECT COUNT(*) FROM devices", [], |row| row.get(0))
            .expect("count kept devices");
        assert_eq!(devices, 1, "replaying v15 must keep device rows");
        let sessions: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'sess_v14'",
                [],
                |row| row.get(0),
            )
            .expect("count kept sessions");
        assert_eq!(sessions, 1, "replaying v15 must keep v14 sessions");
    }

    /// 依次应用 v1..v15，得到立即前一个版本（v15）的数据库。
    fn open_v15_for_api_keys() -> Connection {
        let mut conn = open_v14_for_devices();
        apply_v15(&mut conn).expect("apply v15");
        conn
    }

    #[test]
    fn v15_to_v16_adds_api_keys_without_touching_existing_data() {
        let mut conn = open_v15_for_api_keys();
        assert_eq!(current_version(&conn).expect("v15 version"), 15);
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        conn.execute_batch(
            "INSERT INTO users
                 (id, email, username, name, role, tenant_id, password_hash, created_at, updated_at)
             VALUES ('owner16', 'owner16@example.com', 'owner16', 'Owner', 'owner', 1,
                     '$argon2id$hash', 1, 2);
             INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('sess_v15', 'kept v15 session', 'm', 3, 4, 0, 'owner16', 1);
             INSERT INTO devices
                 (tenant_id, user_id, device_id, algorithm, key_id, public_key,
                  created_at, updated_at, last_seen_at, revoked_at, revoked_by)
             VALUES (1, 'owner16', 'device_v16', 'ed25519',
                     '0123456789abcdef0123456789abcdef',
                     'MCowBQYDK2VwAyEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=',
                     10, 10, 10, NULL, NULL);",
        )
        .expect("seed v15 data");

        assert_eq!(
            apply(&mut conn).expect("upgrade v15 -> v16"),
            SCHEMA_VERSION
        );
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );

        let columns: Vec<String> = {
            let mut stmt = conn
                .prepare("PRAGMA table_info(api_keys)")
                .expect("prepare");
            let names = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .expect("api key columns");
            names
                .collect::<rusqlite::Result<_>>()
                .expect("collect columns")
        };
        for required in [
            "id",
            "tenant_id",
            "user_id",
            "name",
            "key_hash",
            "key_prefix",
            "key_suffix",
            "scopes",
            "created_at",
            "last_used_at",
            "revoked_at",
        ] {
            assert!(
                columns.iter().any(|name| name == required),
                "api_keys must contain {required}: {columns:?}"
            );
        }
        for forbidden in ["key", "plaintext", "secret", "token"] {
            assert!(
                !columns.iter().any(|name| name == forbidden),
                "api_keys must not contain a plaintext column named {forbidden}: {columns:?}"
            );
        }
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM api_keys", [], |row| row.get(0))
            .expect("count api keys");
        assert_eq!(rows, 0, "migration must not insert API key rows");

        // v15 数据全部保留。
        let title: String = conn
            .query_row(
                "SELECT title FROM sessions WHERE id = 'sess_v15'",
                [],
                |row| row.get(0),
            )
            .expect("old session survives");
        assert_eq!(title, "kept v15 session");
        let devices: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM devices WHERE device_id = 'device_v16'",
                [],
                |row| row.get(0),
            )
            .expect("old device survives");
        assert_eq!(devices, 1);

        conn.execute(
            "INSERT INTO api_keys
                 (id, tenant_id, user_id, name, key_hash, key_prefix, key_suffix,
                  scopes, created_at, last_used_at, revoked_at)
             VALUES ('ak_v16', 1, 'owner16', 'laptop',
                     '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef',
                     'chiron_ak_012345', 'cdef', '[\"chat:read\"]', 20, NULL, NULL)",
            [],
        )
        .expect("valid v16 api key row");

        // 重复应用无害；版本号丢失后从 v15 重放仍保留 v15 数据与已有 Key 行。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 15;")
            .expect("rewind version to 15");
        assert_eq!(apply(&mut conn).expect("replay from v15"), SCHEMA_VERSION);
        let keys: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM api_keys WHERE id = 'ak_v16'",
                [],
                |row| row.get(0),
            )
            .expect("count kept api keys");
        assert_eq!(keys, 1, "replaying v16 must keep existing API key rows");
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'sess_v15'",
                [],
                |row| row.get::<_, i64>(0)
            )
            .expect("count kept sessions"),
            1,
            "replaying v16 must keep v15 sessions"
        );
    }

    #[test]
    fn v18_adds_scoped_attachments_and_preserves_v17_data() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        apply_v1(&mut conn).expect("v1");
        apply_v2(&mut conn).expect("v2");
        apply_v3(&mut conn).expect("v3");
        apply_v4(&mut conn).expect("v4");
        apply_v5(&mut conn).expect("v5");
        apply_v6(&mut conn).expect("v6");
        apply_v7(&mut conn).expect("v7");
        apply_v8(&mut conn).expect("v8");
        apply_v9(&mut conn).expect("v9");
        apply_v10(&mut conn).expect("v10");
        apply_v11(&mut conn).expect("v11");
        apply_v12(&mut conn).expect("v12");
        apply_v13(&mut conn).expect("v13");
        apply_v14(&mut conn).expect("v14");
        apply_v15(&mut conn).expect("v15");
        apply_v16(&mut conn).expect("v16");
        apply_v17(&mut conn).expect("v17");
        assert_eq!(current_version(&conn).expect("v17 version"), 17);
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        // v17 数据：用户、带归属的会话与消息。
        conn.execute(
            "INSERT INTO users (id, email, password_hash, created_at, updated_at)
             VALUES ('u18', 'u18@example.test', '', 10, 10)",
            [],
        )
        .expect("seed user");
        conn.execute(
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('s18', 'kept v17 session', 10, 11, 0, 'u18', 1)",
            [],
        )
        .expect("seed session");
        conn.execute(
            "INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES ('m18', 's18', 1, 'user', 'hello from v17', 12, NULL)",
            [],
        )
        .expect("seed message");

        // 从 v17 升级到最新：只新增附件对象，旧数据不变。
        assert_eq!(apply(&mut conn).expect("upgrade to latest"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );
        let kept: String = conn
            .query_row("SELECT content FROM messages WHERE id = 'm18'", [], |row| {
                row.get(0)
            })
            .expect("v17 message survives");
        assert_eq!(kept, "hello from v17");
        let attachments: i64 = conn
            .query_row("SELECT COUNT(*) FROM attachments", [], |row| row.get(0))
            .expect("count attachments");
        assert_eq!(attachments, 0, "migration must not insert attachment rows");

        let insert = "INSERT INTO attachments
                          (id, tenant_id, user_id, session_id, message_id, filename, media_type,
                           size, sha256, storage_key, created_at)
                      VALUES (?1, 1, 'u18', 's18', NULL, 'notes.md', 'text/markdown',
                              5, '2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824',
                              ?2, 20)";
        conn.execute(insert, params!["att_v18_a", "att_aaaaaaaaaaaaaaaa"])
            .expect("valid pending attachment");
        let state: String = conn
            .query_row(
                "SELECT state FROM attachments WHERE id = 'att_v18_a'",
                [],
                |row| row.get(0),
            )
            .expect("generated state");
        assert_eq!(state, "pending");

        // 绑定到同会话消息：state 变为 bound。
        conn.execute(
            "UPDATE attachments SET message_id = 'm18' WHERE id = 'att_v18_a'",
            [],
        )
        .expect("bind attachment");
        let state: String = conn
            .query_row(
                "SELECT state FROM attachments WHERE id = 'att_v18_a'",
                [],
                |row| row.get(0),
            )
            .expect("generated state after bind");
        assert_eq!(state, "bound");

        // 约束/触发器：错误 scope、错误消息归属、改绑、非法字段都被数据库拒绝。
        for sql in [
            "INSERT INTO attachments
                 (id, tenant_id, user_id, session_id, message_id, filename, media_type,
                  size, sha256, storage_key, created_at)
             VALUES ('att_bad_owner', 1, 'other', 's18', NULL, 'x.txt', 'text/plain',
                     1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                     'att_bbbbbbbbbbbbbbbb', 20)",
            "INSERT INTO attachments
                 (id, tenant_id, user_id, session_id, message_id, filename, media_type,
                  size, sha256, storage_key, created_at)
             VALUES ('att_bad_tenant', 2, 'u18', 's18', NULL, 'x.txt', 'text/plain',
                     1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                     'att_cccccccccccccccc', 20)",
            "INSERT INTO attachments
                 (id, tenant_id, user_id, session_id, message_id, filename, media_type,
                  size, sha256, storage_key, created_at)
             VALUES ('att_bad_type', 1, 'u18', 's18', NULL, 'x.svg', 'image/svg+xml',
                     1, 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                     'att_dddddddddddddddd', 20)",
            "UPDATE attachments SET message_id = 'missing' WHERE id = 'att_v18_a'",
            "UPDATE attachments SET user_id = 'other' WHERE id = 'att_v18_a'",
            "UPDATE attachments SET storage_key = '../escape' WHERE id = 'att_v18_a'",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "v18 constraint must reject: {sql}"
            );
        }

        // 改绑到另一条消息被触发器拒绝。
        conn.execute(
            "INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES ('m18b', 's18', 2, 'user', 'second', 13, NULL)",
            [],
        )
        .expect("seed second message");
        let rebind = conn.execute(
            "UPDATE attachments SET message_id = 'm18b' WHERE id = 'att_v18_a'",
            [],
        );
        assert!(
            rebind.is_err(),
            "bound attachments must not move between messages"
        );

        // 删除消息后附件回到 pending（ON DELETE SET NULL + 生成列）。
        conn.execute("DELETE FROM messages WHERE id = 'm18b'", [])
            .expect("delete unbound target");
        conn.execute("DELETE FROM messages WHERE id = 'm18'", [])
            .expect("delete bound message");
        let (message_id, state): (Option<String>, String) = conn
            .query_row(
                "SELECT message_id, state FROM attachments WHERE id = 'att_v18_a'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("orphaned attachment row");
        assert_eq!(message_id, None);
        assert_eq!(state, "pending");

        // 重复应用 / 从 v17 重放都幂等且保留数据。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 17;")
            .expect("rewind version to 17");
        assert_eq!(apply(&mut conn).expect("replay from v17"), SCHEMA_VERSION);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM attachments", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("count kept attachments"),
            1,
            "replaying v18 must keep existing attachment rows"
        );
    }

    #[test]
    fn v21_adds_turn_approvals_and_preserves_v20_data() {
        let mut conn = Connection::open_in_memory().expect("open in-memory sqlite");
        apply_v1(&mut conn).expect("v1");
        apply_v2(&mut conn).expect("v2");
        apply_v3(&mut conn).expect("v3");
        apply_v4(&mut conn).expect("v4");
        apply_v5(&mut conn).expect("v5");
        apply_v6(&mut conn).expect("v6");
        apply_v7(&mut conn).expect("v7");
        apply_v8(&mut conn).expect("v8");
        apply_v9(&mut conn).expect("v9");
        apply_v10(&mut conn).expect("v10");
        apply_v11(&mut conn).expect("v11");
        apply_v12(&mut conn).expect("v12");
        apply_v13(&mut conn).expect("v13");
        apply_v14(&mut conn).expect("v14");
        apply_v15(&mut conn).expect("v15");
        apply_v16(&mut conn).expect("v16");
        apply_v17(&mut conn).expect("v17");
        apply_v18(&mut conn).expect("v18");
        apply_v19(&mut conn).expect("v19");
        apply_v20(&mut conn).expect("v20");
        assert_eq!(current_version(&conn).expect("v20 version"), 20);
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        // v20 数据：用户、带归属的会话、消息与回合。
        conn.execute(
            "INSERT INTO users (id, email, password_hash, created_at, updated_at)
             VALUES ('u21', 'u21@example.test', '', 10, 10)",
            [],
        )
        .expect("seed user");
        conn.execute(
            "INSERT INTO sessions
                 (id, title, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('s21', 'kept v20 session', 10, 11, 0, 'u21', 1)",
            [],
        )
        .expect("seed session");
        conn.execute(
            "INSERT INTO messages (id, session_id, seq, role, content, created_at, metadata)
             VALUES ('m21', 's21', 1, 'user', 'hello from v20', 12, NULL)",
            [],
        )
        .expect("seed message");
        conn.execute(
            "INSERT INTO turns
                 (id, session_id, status, started_at, finished_at, error, model,
                  input_tokens, output_tokens)
             VALUES ('t21', 's21', 'completed', 13, 14, NULL, 'model', 1, 2)",
            [],
        )
        .expect("seed turn");

        // 从 v20 升级：只新增 turn_approvals 对象，旧数据保持原样。
        assert_eq!(apply(&mut conn).expect("upgrade to latest"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );
        let kept: String = conn
            .query_row("SELECT content FROM messages WHERE id = 'm21'", [], |row| {
                row.get(0)
            })
            .expect("v20 message survives");
        assert_eq!(kept, "hello from v20");
        let turn_status: String = conn
            .query_row("SELECT status FROM turns WHERE id = 't21'", [], |row| {
                row.get(0)
            })
            .expect("v20 turn survives");
        assert_eq!(turn_status, "completed");
        let approvals: i64 = conn
            .query_row("SELECT COUNT(*) FROM turn_approvals", [], |row| row.get(0))
            .expect("count approvals");
        assert_eq!(approvals, 0, "migration must not insert approval rows");

        // 合法的 waiting 插入。
        conn.execute(
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, expires_at, created_at, updated_at)
             VALUES ('apv_1', 't21', 's21', 1, 'u21', 'waiting_approval', 'call_1', 'guarded',
                     '{\"value\":\"original\"}', 20, 15, 15)",
            [],
        )
        .expect("insert waiting approval");

        // 跨用户、跨租户、错误回合/会话的插入都被触发器拒绝。
        for sql in [
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, expires_at, created_at, updated_at)
             VALUES ('apv_bad_user', 't21', 's21', 1, 'other', 'waiting_approval', 'call_x',
                     'guarded', '{}', 20, 15, 15)",
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, expires_at, created_at, updated_at)
             VALUES ('apv_bad_tenant', 't21', 's21', 2, 'u21', 'waiting_approval', 'call_x',
                     'guarded', '{}', 20, 15, 15)",
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, expires_at, created_at, updated_at)
             VALUES ('apv_bad_turn', 't_missing', 's21', 1, 'u21', 'waiting_approval', 'call_x',
                     'guarded', '{}', 20, 15, 15)",
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, expires_at, created_at, updated_at)
             VALUES ('apv_bad_status', 't21', 's21', 1, 'u21', 'running', 'call_x', 'guarded',
                     '{}', 20, 15, 15)",
        ] {
            assert!(
                conn.execute(sql, []).is_err(),
                "v21 constraint must reject: {sql}"
            );
        }

        // 归属与原始参数不可改写；已进入终态的记录不可再改。
        assert!(
            conn.execute(
                "UPDATE turn_approvals SET arguments = '{\"value\":\"tampered\"}' WHERE id = 'apv_1'",
                [],
            )
            .is_err(),
            "original arguments must be immutable"
        );
        assert!(
            conn.execute(
                "UPDATE turn_approvals SET user_id = 'other' WHERE id = 'apv_1'",
                [],
            )
            .is_err(),
            "approval owner must be immutable"
        );
        conn.execute(
            "UPDATE turn_approvals
             SET status = 'running', decision = 'approve', decided_at = 16, updated_at = 16
             WHERE id = 'apv_1'",
            [],
        )
        .expect("waiting -> running approve");
        conn.execute(
            "UPDATE turn_approvals
             SET status = 'completed', finished_at = 17, updated_at = 17
             WHERE id = 'apv_1'",
            [],
        )
        .expect("running -> completed");
        assert!(
            conn.execute(
                "UPDATE turn_approvals SET status = 'expired', updated_at = 18 WHERE id = 'apv_1'",
                [],
            )
            .is_err(),
            "terminal approval must be immutable"
        );

        // edit 决定必须带 edited_arguments；running 不能退回 waiting_approval。
        conn.execute(
            "INSERT INTO turn_approvals
                 (id, turn_id, session_id, tenant_id, user_id, status, tool_call_id, tool_name,
                  arguments, expires_at, created_at, updated_at)
             VALUES ('apv_2', 't21', 's21', 1, 'u21', 'waiting_approval', 'call_2', 'guarded',
                     '{\"value\":\"original\"}', 20, 15, 15)",
            [],
        )
        .expect("insert second waiting approval");
        assert!(
            conn.execute(
                "UPDATE turn_approvals
                 SET status = 'running', decision = 'edit', decided_at = 16, updated_at = 16
                 WHERE id = 'apv_2'",
                [],
            )
            .is_err(),
            "edit without edited arguments must be rejected"
        );
        conn.execute(
            "UPDATE turn_approvals
             SET status = 'running', decision = 'edit',
                 edited_arguments = '{\"value\":\"edited\"}', decided_at = 16, updated_at = 16
             WHERE id = 'apv_2'",
            [],
        )
        .expect("waiting -> running edit");
        assert!(
            conn.execute(
                "UPDATE turn_approvals SET status = 'waiting_approval' WHERE id = 'apv_2'",
                [],
            )
            .is_err(),
            "running must not return to waiting_approval"
        );

        // 重复应用 / 从 v20 重放都幂等，并保留已有审批记录。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 20;")
            .expect("rewind version to 20");
        assert_eq!(apply(&mut conn).expect("replay from v20"), SCHEMA_VERSION);
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM turn_approvals", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("count kept approvals"),
            2,
            "replaying v21 must keep existing approval rows"
        );
    }

    #[test]
    fn v22_adds_media_library_and_preserves_v21_data() {
        let mut conn = open_v6();
        apply_v7(&mut conn).expect("apply v7");
        apply_v8(&mut conn).expect("apply v8");
        apply_v9(&mut conn).expect("apply v9");
        apply_v10(&mut conn).expect("apply v10");
        apply_v11(&mut conn).expect("apply v11");
        apply_v12(&mut conn).expect("apply v12");
        apply_v13(&mut conn).expect("apply v13");
        apply_v14(&mut conn).expect("apply v14");
        apply_v15(&mut conn).expect("apply v15");
        apply_v16(&mut conn).expect("apply v16");
        apply_v17(&mut conn).expect("apply v17");
        apply_v18(&mut conn).expect("apply v18");
        apply_v19(&mut conn).expect("apply v19");
        apply_v20(&mut conn).expect("apply v20");
        apply_v21(&mut conn).expect("apply v21");
        assert_eq!(current_version(&conn).expect("v21 version"), 21);
        conn.execute(
            "INSERT INTO media_assets
                 (id, tenant_id, user_id, filename, media_type, size, sha256, storage_key, created_at)
             VALUES ('media_old', 1, 'u22', 'old.txt', 'text/plain', 3,
                     'a665a45920422f9d417e4867efdc4fb8a04a1f3fff1fa07e998e86f7f7a27ae3',
                     'blob_old', 10)",
            [],
        )
        .expect("seed v12 media row");
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        assert_eq!(apply(&mut conn).expect("upgrade to latest"), SCHEMA_VERSION);
        let (filename, folder_id): (String, Option<String>) = conn
            .query_row(
                "SELECT filename, folder_id FROM media_assets WHERE id = 'media_old'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("v21 media row survives");
        assert_eq!(filename, "old.txt");
        assert!(folder_id.is_none(), "legacy media starts unfiled");

        // v22 对象已建立；跨归属父目录 / 跨归属媒体标签 / 跨归属分享都会被触发器拒绝。
        conn.execute_batch(
            "INSERT INTO media_folders (id, tenant_id, user_id, name, created_at, updated_at)
                 VALUES ('folder_a', 1, 'u22', 'Docs', 11, 11);
             INSERT INTO media_tags (id, tenant_id, user_id, name, created_at, updated_at)
                 VALUES ('tag_a', 1, 'u22', 'work', 12, 12);",
        )
        .expect("insert v22 owner rows");
        assert!(
            conn.execute(
                "INSERT INTO media_folders (id, tenant_id, user_id, parent_id, name, created_at, updated_at)
                 VALUES ('folder_evil', 1, 'other', 'folder_a', 'Child', 13, 13)",
                [],
            )
            .is_err(),
            "cross-owner parent must be rejected"
        );
        assert!(
            conn.execute(
                "INSERT INTO media_asset_tags (media_id, tag_id, tenant_id, user_id, created_at)
                 VALUES ('media_old', 'tag_a', 1, 'other', 14)",
                [],
            )
            .is_err(),
            "cross-owner asset tag must be rejected"
        );
        // 兄弟重名（大小写不敏感）由唯一索引拒绝。
        assert!(
            conn.execute(
                "INSERT INTO media_folders (id, tenant_id, user_id, name, created_at, updated_at)
                 VALUES ('folder_dup', 1, 'u22', 'docs', 15, 15)",
                [],
            )
            .is_err(),
            "duplicate root folder name must be rejected"
        );

        // 重复应用 / 从 v21 重放都幂等，且保留已有 v22 行。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 21;")
            .expect("rewind version to 21");
        assert_eq!(apply(&mut conn).expect("replay from v21"), SCHEMA_VERSION);
        let folders: i64 = conn
            .query_row("SELECT COUNT(*) FROM media_folders", [], |row| row.get(0))
            .expect("count kept folders");
        assert_eq!(folders, 1, "replaying v22 must keep existing folders");
    }

    #[test]
    fn v23_rebuilds_memories_with_automation_tables_and_preserves_v22_data() {
        let mut conn = open_v6();
        apply_v7(&mut conn).expect("apply v7");
        apply_v8(&mut conn).expect("apply v8");
        apply_v9(&mut conn).expect("apply v9");
        apply_v10(&mut conn).expect("apply v10");
        apply_v11(&mut conn).expect("apply v11");
        apply_v12(&mut conn).expect("apply v12");
        apply_v13(&mut conn).expect("apply v13");
        apply_v14(&mut conn).expect("apply v14");
        apply_v15(&mut conn).expect("apply v15");
        apply_v16(&mut conn).expect("apply v16");
        apply_v17(&mut conn).expect("apply v17");
        apply_v18(&mut conn).expect("apply v18");
        apply_v19(&mut conn).expect("apply v19");
        apply_v20(&mut conn).expect("apply v20");
        apply_v21(&mut conn).expect("apply v21");
        apply_v22(&mut conn).expect("apply v22");
        assert_eq!(current_version(&conn).expect("v22 version"), 22);
        conn.execute_batch(
            "INSERT INTO sessions
                 (id, title, model, created_at, updated_at, archived, owner_id, tenant_id)
             VALUES ('sess_1', 'kept', 'm', 1, 2, 0, 'u23', 1);
             INSERT INTO memories
                 (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                  created_at, updated_at)
             VALUES ('mem_user', 1, 'u23', 'prefers dark mode', 'preference', 'user', NULL,
                     '[\"ui\"]', 'manual', 10, 11),
                    ('mem_session', 1, 'u23', 'session fact', 'fact', 'session', 'sess_1',
                     '[]', 'manual', 12, 13),
                    ('mem_other', 2, 'u23', 'other tenant', 'note', 'user', NULL,
                     '[]', 'manual', 14, 15);",
        )
        .expect("seed v22 memories");
        assert_eq!(SCHEMA_VERSION, 23, "v23 must be the latest schema version");

        assert_eq!(apply(&mut conn).expect("upgrade to latest"), SCHEMA_VERSION);
        assert_eq!(
            current_version(&conn).expect("latest version"),
            SCHEMA_VERSION
        );

        // 旧行逐一保留：内容 / 种类 / 作用域 / 会话 / 标签 / 来源 / 时间戳不变，新列为 NULL。
        let (content, kind, scope, session_id, tags, source, created, updated, superseded, hash):
            V22MemoryColumns = conn
            .query_row(
                "SELECT content, kind, scope, session_id, tags, source, created_at, updated_at,
                        superseded_by, content_hash
                 FROM memories WHERE id = 'mem_session'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                    ))
                },
            )
            .expect("v22 memory survives v23 rebuild");
        assert_eq!(content, "session fact");
        assert_eq!(kind, "fact");
        assert_eq!(scope, "session");
        assert_eq!(session_id.as_deref(), Some("sess_1"));
        assert_eq!(tags, "[]");
        assert_eq!(source, "manual");
        assert_eq!((created, updated), (12, 13));
        assert!(superseded.is_none());
        assert!(hash.is_none());
        let preserved: i64 = conn
            .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .expect("count kept memories");
        assert_eq!(preserved, 3, "all owners' v22 memories must survive");

        // 新来源值（extraction / import）被接受，未知来源仍被拒绝。
        conn.execute(
            "INSERT INTO memories
                 (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                  created_at, updated_at, content_hash)
             VALUES ('mem_extracted', 1, 'u23', 'extracted fact', 'fact', 'user', NULL, '[]',
                     'extraction', 20, 20, ?1)",
            params!["a".repeat(64)],
        )
        .expect("v23 allows extracted source");
        conn.execute(
            "INSERT INTO memories
                 (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                  created_at, updated_at)
             VALUES ('mem_imported', 1, 'u23', 'imported note', 'note', 'user', NULL, '[]',
                     'import', 21, 21)",
            [],
        )
        .expect("v23 allows import source");
        assert!(
            conn.execute(
                "INSERT INTO memories
                     (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                      created_at, updated_at)
                 VALUES ('mem_bad_source', 1, 'u23', 'x', 'note', 'user', NULL, '[]',
                         'automatic', 22, 22)",
                [],
            )
            .is_err(),
            "unknown sources must still be rejected"
        );

        // 自动化对象已建立；没有伪造的 embedding / 向量表。
        for table in ["memory_sources", "memory_candidates"] {
            let exists: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("count v23 table");
            assert_eq!(exists, 1, "missing v23 table {table}");
        }
        let embeddings: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'table' AND name LIKE 'memory_embedding%'",
                [],
                |row| row.get(0),
            )
            .expect("count embedding tables");
        assert_eq!(embeddings, 0, "v23 must not fake an embedding table");
        conn.execute(
            "INSERT INTO memory_sources
                 (id, tenant_id, user_id, memory_id, candidate_id, session_id, message_id,
                  message_seq, message_role, excerpt, created_at)
             VALUES ('src_1', 1, 'u23', 'mem_extracted', NULL, 'sess_1', 'msg_1', 1, 'user',
                     'extracted fact', 23)",
            [],
        )
        .expect("source snapshot row must be accepted");

        // superseded_by 只能指向同一 owner 的活跃记忆。
        assert!(
            conn.execute(
                "UPDATE memories SET superseded_by = 'mem_other' WHERE id = 'mem_session'",
                [],
            )
            .is_err(),
            "cross-owner supersede must be rejected by the trigger"
        );
        conn.execute(
            "UPDATE memories SET superseded_by = 'mem_user', content_hash = ?1
             WHERE id = 'mem_session'",
            params!["b".repeat(64)],
        )
        .expect("same-owner supersede must be accepted");

        // 重复应用是无害空操作；版本号丢失后从 v22 重放（再次重建 memories）仍保留数据与关联列。
        for _ in 0..2 {
            assert_eq!(apply(&mut conn).expect("re-apply latest"), SCHEMA_VERSION);
        }
        conn.execute_batch("PRAGMA user_version = 22;")
            .expect("rewind version to 22");
        assert_eq!(apply(&mut conn).expect("replay from v22"), SCHEMA_VERSION);
        let (superseded_by, content_hash): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT superseded_by, content_hash FROM memories WHERE id = 'mem_session'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("rebuilt row keeps new columns");
        assert_eq!(superseded_by.as_deref(), Some("mem_user"));
        let expected_hash = "b".repeat(64);
        assert_eq!(content_hash.as_deref(), Some(expected_hash.as_str()));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM memories", [], |row| row.get(0))
            .expect("count memories after replay");
        assert_eq!(count, 5, "replaying v23 must keep every memory row");
        let source: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memory_sources WHERE id = 'src_1'",
                [],
                |row| row.get(0),
            )
            .expect("count kept sources");
        assert_eq!(source, 1, "replaying v23 must keep source snapshots");
    }
}
