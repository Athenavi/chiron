//! Memory 自动化：确定性规则抽取、候选审核、来源追踪、哈希去重整理、导入导出与保留。
//!
//! # 真实性边界（重要）
//! - **不调用 LLM / Provider**：本模块不做语义理解、摘要生成或“智能”改写；抽取只执行下面
//!   写死的确定性规则（[`MEMORY_EXTRACTION_ALGORITHM`] = `deterministic-rules-v1`），
//!   响应里显式返回算法名。规则命中只产生**待审核候选**，不会直接变成记忆。
//! - **不做 embedding / 向量检索**：没有 `memory_embeddings` 表，没有相似度打分；v23 schema
//!   刻意不建这些对象，避免伪造能力。去重与整理只按规范化内容的 SHA-256 摘要做精确分组。
//! - **内容摘要规范化**：trim、Unicode 小写、标点 / 符号视作分隔符、连续空白折叠为单个空格。
//!   因此仅大小写或空白 / 标点不同的内容视为同一 hash；这不是语义相似度。
//!
//! # 抽取规则（`deterministic-rules-v1`）
//! 对最近 N 条（默认 20，最大 100）`role = user` 的消息，按“新→旧”扫描；每条消息按行、
//! 再按中英文句末标点 `。；;！？!?` 切分子句，去掉 Markdown / 编号列表前缀后：
//! 1. 若子句以明确的记忆标记开头（`remember:`、`remember that `、`please remember:`、
//!    `记住：`、`请记住`、`preference:`、`偏好：`、`fact:`、`事实：`、`todo:`、`待办：`、
//!    `note:`、`备注：`、`summary:`、`摘要：` 等，英文不区分 ASCII 大小写），取标记后的
//!    内容，置信度 0.95；
//! 2. 否则查找最早的提示短语：偏好类（`i prefer `、`i like `、`我喜欢`、`我偏好`、`我习惯`
//!    等，置信度 0.70）、事实类（`my name is `、`i live in `、`我叫`、`我住在` 等，0.70）、
//!    待办类（`todo `、`remind me to `、`待办：`、`别忘了`、`记得` 等，0.75 并带 `todo` 标签），
//!    取该短语起到子句末尾的原文，置信度见类型。
//! 抽取内容是规则给出的原文片段（不补写、不改写）；长度必须在 2..=300 字符且至少含一个
//! 字母 / 数字 / CJK 字符，否则丢弃并计入 `filtered`。每条消息最多 3 个候选、单次最多 50 个。
//! 规则会有误报（例如疑问句里的 `i like`）；因此候选必须由用户显式 accept 才会写入记忆。
//!
//! # 去重与幂等
//! - `memory_candidates` 的 `(tenant_id, user_id, content_hash)` 唯一；已存在任意状态的候选、
//!   或 owner 已有相同规范化 hash 的活跃记忆时，再次抽取直接跳过（`deduplicated` / `rejected`）；
//! - accept 时若 owner 已有相同 hash 的活跃记忆（任意作用域），不新建第二行：候选标记为
//!   已接受并指向该记忆，候选标签并入原记忆（最多 16 个），来源挂到原记忆上并返回
//!   `deduplicated: true`；
//! - 已接受候选幂等返回（`alreadyAccepted: true`）；已拒绝候选不能再接受；已接受候选不能拒绝。
//!
//! # 整理（consolidate）
//! 在 owner 的活跃记忆内，按 `(scope, session_id, content_hash)` 分组：同组只保留
//! `(created_at, id)` 最小的一条，合并标签（并集、ASCII 大小写去重、最多 16 个）并刷新
//! `updated_at`；其余行的 `superseded_by` 指向保留行，来源快照与已接受候选改挂到保留行；
//! 被替代行对读取 / 列表 / 检索 / 更新 / 导出不可见，也不再计入 500 条上限。`dryRun` 只返回
//! 计划，不写入任何行。分组键包含会话 id，因此不同会话的会话级记忆不会被合并。
//!
//! # 导入导出
//! - 导出是当前 owner 的活跃记忆的真实 JSON（默认 100 条、最多 500 条一页，分页给出
//!   `hasMore`），支持与列表相同的 kind / scope / session / 关键词过滤；
//! - 导入上限 100 条 / 批；逐条校验内容、标签、作用域与会话归属（会话必须属于当前 owner），
//!   任意一条非法则整批拒绝（不写入任何行）；按规范化 hash 与已有活跃记忆及批内条目去重；
//!   到达 500 条上限同样整批拒绝；来源固定写为 `import`。`dryRun` 只校验与计数。
//!
//! # 来源与保留
//! - 抽取命中时写入 `memory_sources` 快照：来源会话、消息 id / seq / 角色、≤240 字符摘要，
//!   以及绑定到该消息的附件元数据（id / 文件名 / 类型 / 大小，每条消息最多 8 个附件）。
//!   快照不设指向会话 / 消息 / 附件的外键，所以删除会话（消息、附件级联删除）后，记忆及其
//!   来源快照仍然可追溯；删除记忆、清理记忆或拒绝候选时才删除对应来源行；
//! - 保留策略：待审核候选 `expires_at = created_at + 30 天`，过期后由
//!   [`SqliteStore::retention_memories`] 清扫；已拒绝候选在决定 30 天后清扫；已接受候选跟随
//!   其记忆；保留策略同时支持按 `scope` / `kind` / `session_id` / `older_than`（`updated_at`
//!   严格早于给定毫秒时间戳，必须为不晚于当前时间的正数）清理记忆，`dryRun` 预览；
//!   全部 SQL 都绑定 `(tenant_id, user_id)`，不会触碰其他用户 / 租户的行。

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::types::Value;
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde::{Deserialize, Serialize};

use crate::attachments::sha256_hex;
use crate::error::{StoreError, StoreResult};
use crate::memory::{
    MEMORY_MAX_PER_OWNER, MEMORY_MAX_TAGS, MemoryKind, MemoryLevel, MemoryOwner, MemoryPurge,
    MemoryQuery, MemoryRecord, SELECT_MEMORY_COLUMNS, build_filter, build_purge_filter,
    like_patterns, memory_from_row, normalize_content, normalize_search, normalize_tags,
    purge_memories_in_tx, validate_owner,
};
use crate::store::{SqliteStore, new_id, now_ms};

/// 抽取算法标识：纯规则、确定性、无模型调用。响应中原样返回。
pub const MEMORY_EXTRACTION_ALGORITHM: &str = "deterministic-rules-v1";
/// 规则抽取写入的记忆来源值。
pub const MEMORY_SOURCE_EXTRACTION: &str = "extraction";
/// 导入写入的记忆来源值。
pub const MEMORY_SOURCE_IMPORT: &str = "import";
/// 候选状态：待审核。
pub const MEMORY_CANDIDATE_PENDING: &str = "pending";
/// 候选状态：已接受。
pub const MEMORY_CANDIDATE_ACCEPTED: &str = "accepted";
/// 候选状态：已拒绝。
pub const MEMORY_CANDIDATE_REJECTED: &str = "rejected";
/// 单次抽取默认扫描的最近用户消息数。
pub const MEMORY_EXTRACT_DEFAULT_MESSAGES: u32 = 20;
/// 单次抽取最多扫描的用户消息数。
pub const MEMORY_EXTRACT_MAX_MESSAGES: u32 = 100;
/// 单次抽取最多产生的候选数。
pub const MEMORY_EXTRACT_MAX_CANDIDATES: u64 = 50;
/// 每条消息最多产生的候选数。
pub const MEMORY_EXTRACT_MAX_PER_MESSAGE: usize = 3;
/// 候选内容最小字符数。
pub const MEMORY_CANDIDATE_CONTENT_MIN_CHARS: usize = 2;
/// 候选内容最大字符数（超长的规则命中原样丢弃，不截断）。
pub const MEMORY_CANDIDATE_CONTENT_MAX_CHARS: usize = 300;
/// 候选拒绝原因最大字符数。
pub const MEMORY_CANDIDATE_REJECT_REASON_MAX_CHARS: usize = 240;
/// 来源 / 候选摘要最多保留的字符数。
pub const MEMORY_SOURCE_EXCERPT_MAX_CHARS: usize = 240;
/// 待审核候选的保留时长（毫秒）；已拒绝候选从决定时间起保留同样时长。
pub const MEMORY_CANDIDATE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// 每条来源消息最多记录的附件元数据条数。
pub const MEMORY_SOURCE_MAX_ATTACHMENTS_PER_MESSAGE: usize = 8;
/// 候选分页默认 `limit`。
pub const MEMORY_CANDIDATE_PAGE_DEFAULT_LIMIT: u32 = 20;
/// 候选分页最大 `limit`。
pub const MEMORY_CANDIDATE_PAGE_MAX_LIMIT: u32 = 100;
/// 会话 id 的最大字符数（抽取 / 候选过滤 / 导入 / 保留共用）。
pub const MEMORY_SESSION_ID_MAX_CHARS: usize = 200;
/// 导出 JSON 的格式标识。
pub const MEMORY_EXPORT_FORMAT: &str = "chiron-memory-export";
/// 导出 JSON 的格式版本。
pub const MEMORY_EXPORT_VERSION: u32 = 1;
/// 导出默认每页条数。
pub const MEMORY_EXPORT_DEFAULT_LIMIT: u32 = 100;
/// 导出最大每页条数。
pub const MEMORY_EXPORT_MAX_LIMIT: u32 = 500;
/// 单次导入最多条目数。
pub const MEMORY_IMPORT_MAX_ITEMS: usize = 100;

const CANDIDATE_COLUMNS: &str = "id, session_id, message_id, message_seq, content, content_hash, \
    kind, scope, target_session_id, tags, confidence, reason, status, source_excerpt, memory_id, \
    rejected_reason, created_at, decided_at, expires_at";

const SOURCE_COLUMNS: &str = "id, memory_id, candidate_id, session_id, message_id, message_seq, \
    message_role, excerpt, attachment_id, attachment_name, attachment_media_type, attachment_size, \
    created_at";

// ------------------------------------------------------------------ 类型

/// `POST /v1/memories/extract` 的存储层输入。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExtractionRequest {
    /// 指定会话 id；`None` 表示扫描当前 owner 所有会话中最近的用户消息。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 扫描最近多少条用户消息；默认 20，范围 1..=100。
    #[serde(default)]
    pub limit: Option<u32>,
    /// 只预览、不写入候选。
    #[serde(default)]
    pub dry_run: bool,
    /// 接受候选后写入记忆的作用域；默认会话级（`session`）。
    #[serde(default)]
    pub scope: Option<MemoryLevel>,
}

/// 一条候选记忆（抽取规则命中、尚未或已经由用户决定）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCandidateRecord {
    /// 候选 id。
    pub id: String,
    /// 来源会话 id。
    pub session_id: String,
    /// 来源消息 id。
    pub message_id: Option<String>,
    /// 来源消息在会话内的序号。
    pub message_seq: Option<i64>,
    /// 候选内容（规则原文片段，最多 300 字符）。
    pub content: String,
    /// 规范化内容的 SHA-256 小写十六进制摘要。
    pub content_hash: String,
    /// 建议的记忆种类。
    pub kind: MemoryKind,
    /// 接受后写入的作用域。
    pub scope: MemoryLevel,
    /// 会话级候选接受后写入的会话 id；用户级为 `None`。
    pub target_session_id: Option<String>,
    /// 接受后写入的标签（如待办规则的 `todo`）。
    pub tags: Vec<String>,
    /// 规则置信度（0..=1，规则固定值，不是模型概率）。
    pub confidence: f64,
    /// 命中规则标识（如 `rule:explicit-remember`）。
    pub reason: String,
    /// `pending` / `accepted` / `rejected`。
    pub status: String,
    /// 来源消息内容前 240 字符（快照）。
    pub source_excerpt: String,
    /// 已接受时对应的记忆 id。
    pub memory_id: Option<String>,
    /// 已拒绝时的原因。
    pub rejected_reason: Option<String>,
    /// 创建时间（Unix 毫秒）。
    pub created_at: i64,
    /// 接受 / 拒绝时间（Unix 毫秒）。
    pub decided_at: Option<i64>,
    /// 待审核候选的过期时间（Unix 毫秒）。
    pub expires_at: Option<i64>,
}

/// 一次抽取（或 dry-run 预览）的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExtractionResult {
    /// 实际使用的抽取算法（固定为 [`MEMORY_EXTRACTION_ALGORITHM`]）。
    pub algorithm: String,
    /// 是否 dry-run。
    pub dry_run: bool,
    /// 指定抽取的会话 id；未指定为 `None`。
    pub session_id: Option<String>,
    /// 扫描的 `role = user` 消息数。
    pub scanned_messages: u64,
    /// 扫描到的不同会话数。
    pub scanned_sessions: u64,
    /// 本次新建（dry-run 时为“将新建”）的候选。
    pub candidates: Vec<MemoryCandidateRecord>,
    /// 实际写入的候选行数（dry-run 恒为 0）。
    pub created: u64,
    /// 新建（或将新建）的候选数。
    pub would_create: u64,
    /// 因相同 hash 的活跃记忆或已存在候选而跳过的规则命中数。
    pub deduplicated: u64,
    /// 因相同 hash 的候选此前已被用户拒绝而跳过的规则命中数。
    pub rejected: u64,
    /// 规则命中原样丢弃的数量（过短 / 过长 / 无字母数字 / 超出候选上限）。
    pub filtered: u64,
}

/// 候选列表查询。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryCandidateQuery {
    /// 只返回该状态（`pending` / `accepted` / `rejected`）。
    pub status: Option<String>,
    /// 只返回来自该会话的候选。
    pub session_id: Option<String>,
    /// 每页条数（1..=100）。
    pub limit: u32,
    /// 偏移量。
    pub offset: u32,
}

impl Default for MemoryCandidateQuery {
    fn default() -> Self {
        Self {
            status: None,
            session_id: None,
            limit: MEMORY_CANDIDATE_PAGE_DEFAULT_LIMIT,
            offset: 0,
        }
    }
}

/// 一页候选。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCandidatePage {
    /// 当前页候选。
    #[serde(default)]
    pub items: Vec<MemoryCandidateRecord>,
    /// 满足过滤条件的总数。
    #[serde(default)]
    pub total: u64,
    /// 请求的每页条数。
    #[serde(default)]
    pub limit: u32,
    /// 请求的偏移量。
    #[serde(default)]
    pub offset: u32,
}

/// 一条记忆的来源快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySourceRecord {
    /// 来源行 id。
    pub id: String,
    /// 已归属的记忆 id（接受后写入）。
    pub memory_id: Option<String>,
    /// 产生该来源的候选 id。
    pub candidate_id: Option<String>,
    /// 来源会话 id（快照，会话删除后仍保留）。
    pub session_id: String,
    /// 来源消息 id（快照）。
    pub message_id: Option<String>,
    /// 来源消息序号（快照）。
    pub message_seq: Option<i64>,
    /// 来源消息角色（快照，当前抽取只读取 `user`）。
    pub role: Option<String>,
    /// 来源消息内容前 240 字符（快照）。
    pub excerpt: String,
    /// 来源消息绑定附件的 id（快照）。
    pub attachment_id: Option<String>,
    /// 附件文件名（快照）。
    pub attachment_name: Option<String>,
    /// 附件媒体类型（快照）。
    pub attachment_media_type: Option<String>,
    /// 附件字节数（快照）。
    pub attachment_size: Option<i64>,
    /// 记录时间（Unix 毫秒）。
    pub created_at: i64,
}

/// 接受候选的结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryCandidateAcceptance {
    /// 更新后的候选（`accepted`）。
    pub candidate: MemoryCandidateRecord,
    /// 新建或复用的记忆。
    pub memory: MemoryRecord,
    /// 挂到该记忆上的来源快照。
    pub sources: Vec<MemorySourceRecord>,
    /// 是否因已有相同规范化 hash 的记忆而复用（未新建记忆）。
    pub deduplicated: bool,
    /// 候选此前已经接受（幂等重试）。
    pub already_accepted: bool,
}

/// 整理请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryConsolidationRequest {
    /// 只看该作用域的记忆；`None` 表示全部。
    #[serde(default)]
    pub scope: Option<MemoryLevel>,
    /// 只看同时带有这些标签的记忆（ASCII 大小写不敏感，全部满足）。
    #[serde(default)]
    pub tags: Vec<String>,
    /// 只预览计划，不写入。
    #[serde(default)]
    pub dry_run: bool,
}

/// 一个将被（或已经）整理的分组。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryConsolidationGroup {
    /// 保留的记忆 id（组内 `created_at`、`id` 最小者）。
    pub kept_id: String,
    /// 被标记为 superseded 的记忆 id。
    pub superseded_ids: Vec<String>,
    /// 保留记忆合并后的标签（去重、最多 16 个）。
    pub merged_tags: Vec<String>,
    /// 分组的规范化内容 hash。
    pub content_hash: String,
    /// 作用域。
    pub scope: MemoryLevel,
    /// 会话级记忆所属会话。
    pub session_id: Option<String>,
}

/// 整理结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryConsolidationResult {
    /// 是否 dry-run。
    pub dry_run: bool,
    /// 过滤后参与分组的活跃记忆数。
    pub scanned: u64,
    /// 参与合并的组数（计划或已执行）。
    pub merged: u64,
    /// 实际更新的保留记忆行数（dry-run 为 0）。
    pub updated: u64,
    /// 被标记为 superseded 的记忆数（计划或已执行）。
    pub superseded: u64,
    /// 分组明细（按分组键排序）。
    pub groups: Vec<MemoryConsolidationGroup>,
}

/// 导出的 JSON 文档（当前 owner 的活跃记忆）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryExport {
    /// 格式标识（[`MEMORY_EXPORT_FORMAT`]）。
    pub format: String,
    /// 格式版本（[`MEMORY_EXPORT_VERSION`]）。
    pub version: u32,
    /// 导出时间（Unix 毫秒）。
    pub exported_at: i64,
    /// 满足过滤条件的总数。
    pub total: u64,
    /// 本页条数上限。
    pub limit: u32,
    /// 本页偏移。
    pub offset: u32,
    /// 是否还有下一页。
    pub has_more: bool,
    /// 本页记忆。
    pub items: Vec<MemoryRecord>,
}

/// 一条待导入记忆；`kind` 缺省为 `note`，`scope` 缺省为 `user`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryImportItem {
    /// 内容（trim 后非空，最多 4000 字符）。
    pub content: String,
    /// 种类；缺省 `note`。
    #[serde(default)]
    pub kind: Option<MemoryKind>,
    /// 作用域；缺省 `user`。
    #[serde(default)]
    pub scope: Option<MemoryLevel>,
    /// 会话级条目所属会话；必须是当前 owner 的会话。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 标签；校验规则同手动创建。
    #[serde(default)]
    pub tags: Vec<String>,
}

/// 导入请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryImportRequest {
    /// 待导入条目（最多 100 条）。
    #[serde(default)]
    pub items: Vec<MemoryImportItem>,
    /// 只校验与计数，不写入。
    #[serde(default)]
    pub dry_run: bool,
}

/// 导入结果（整批原子：要么全部校验通过并写入，要么整批 400/404 不写入）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryImportResult {
    /// 是否 dry-run。
    pub dry_run: bool,
    /// 请求中的条目总数。
    pub total: u64,
    /// 实际写入条数（dry-run 为 0）。
    pub imported: u64,
    /// 将写入 / 已写入的条数（去重后）。
    pub would_import: u64,
    /// 因与已有记忆或批内先前条目重复而跳过的条数。
    pub skipped_duplicates: u64,
    /// 新建记忆 id（按输入顺序；dry-run 为空）。
    pub ids: Vec<String>,
}

/// 保留策略请求。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRetentionRequest {
    /// 只处理 `updated_at` 严格早于该 Unix 毫秒时间戳的记忆。
    #[serde(default)]
    pub older_than: Option<i64>,
    /// 只处理该作用域的记忆。
    #[serde(default)]
    pub scope: Option<MemoryLevel>,
    /// 只处理该种类的记忆。
    #[serde(default)]
    pub kind: Option<MemoryKind>,
    /// 只处理该会话的条目。
    #[serde(default)]
    pub session_id: Option<String>,
    /// 只预览数量，不删除。
    #[serde(default)]
    pub dry_run: bool,
}

/// 保留策略结果：各计数均为“将删除 / 已删除”的行数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryRetentionResult {
    /// 是否 dry-run。
    pub dry_run: bool,
    /// 命中的记忆数。
    pub memories: u64,
    /// 命中的候选数（过期待审核 + 超期已拒绝 + 随记忆删除的已接受候选）。
    pub candidates: u64,
    /// 命中的来源快照数。
    pub sources: u64,
}

// ------------------------------------------------------------------ 内容 hash

/// 规范化内容并计算 SHA-256 小写十六进制摘要（去重 / 整理共用）。
///
/// 规范化：trim、Unicode 小写、标点 / 符号视作空白、连续空白折叠、去掉首尾空白；若规范化后
/// 为空（内容只有标点 / 符号），回退为 trim 后的 Unicode 小写原文。这是确定性规则，不是语义
/// 相似度。手动创建 / 更新、导入、抽取与整理都用同一函数，因此已有记忆与候选的 hash 可比较。
pub(crate) fn memory_content_hash(content: &str) -> String {
    let mut normalized = String::with_capacity(content.len());
    let mut pending_space = false;
    for ch in content.trim().chars() {
        if !ch.is_alphanumeric() {
            pending_space = true;
            continue;
        }
        if pending_space && !normalized.is_empty() {
            normalized.push(' ');
        }
        pending_space = false;
        normalized.extend(ch.to_lowercase());
    }
    if normalized.is_empty() {
        for ch in content.trim().chars() {
            normalized.extend(ch.to_lowercase());
        }
    }
    sha256_hex(normalized.as_bytes())
}

// ------------------------------------------------------------------ 规则

struct ExtractedRule {
    content: String,
    kind: MemoryKind,
    tag: Option<&'static str>,
    confidence: f64,
    reason: &'static str,
}

struct ExplicitRule {
    prefix: &'static str,
    kind: MemoryKind,
    tag: Option<&'static str>,
    confidence: f64,
    reason: &'static str,
}

struct CueRule {
    cue: &'static str,
    kind: MemoryKind,
    tag: Option<&'static str>,
    confidence: f64,
    reason: &'static str,
}

/// 明确的记忆标记：只匹配子句开头，取标记后的内容。英文标记不区分 ASCII 大小写。
const EXPLICIT_RULES: &[ExplicitRule] = &[
    ExplicitRule {
        prefix: "please remember that ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "please remember:",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "remember that ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "remember:",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "remember：",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "请记住：",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "请记住:",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "请记住",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "请记得",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "记住：",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "记住:",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-remember",
    },
    ExplicitRule {
        prefix: "preference:",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-preference",
    },
    ExplicitRule {
        prefix: "偏好：",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-preference",
    },
    ExplicitRule {
        prefix: "偏好:",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-preference",
    },
    ExplicitRule {
        prefix: "fact:",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-fact",
    },
    ExplicitRule {
        prefix: "事实：",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-fact",
    },
    ExplicitRule {
        prefix: "事实:",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-fact",
    },
    ExplicitRule {
        prefix: "to-do:",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.95,
        reason: "rule:explicit-todo",
    },
    ExplicitRule {
        prefix: "todo:",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.95,
        reason: "rule:explicit-todo",
    },
    ExplicitRule {
        prefix: "todo：",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.95,
        reason: "rule:explicit-todo",
    },
    ExplicitRule {
        prefix: "待办：",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.95,
        reason: "rule:explicit-todo",
    },
    ExplicitRule {
        prefix: "待办:",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.95,
        reason: "rule:explicit-todo",
    },
    ExplicitRule {
        prefix: "note:",
        kind: MemoryKind::Note,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-note",
    },
    ExplicitRule {
        prefix: "备注：",
        kind: MemoryKind::Note,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-note",
    },
    ExplicitRule {
        prefix: "备注:",
        kind: MemoryKind::Note,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-note",
    },
    ExplicitRule {
        prefix: "summary:",
        kind: MemoryKind::Summary,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-summary",
    },
    ExplicitRule {
        prefix: "摘要：",
        kind: MemoryKind::Summary,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-summary",
    },
    ExplicitRule {
        prefix: "摘要:",
        kind: MemoryKind::Summary,
        tag: None,
        confidence: 0.95,
        reason: "rule:explicit-summary",
    },
];

/// 提示短语：匹配子句中出现最早的短语，取该短语起到子句末尾的原文。
const CUE_RULES: &[CueRule] = &[
    CueRule {
        cue: "i prefer ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "i like ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "i love ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "i always ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "i usually ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "i never ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "my favorite ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "my favourite ",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我更喜欢",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我最喜欢",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我不喜欢",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我喜欢",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我偏好",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我习惯",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我通常",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我一般",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "我爱",
        kind: MemoryKind::Preference,
        tag: None,
        confidence: 0.70,
        reason: "rule:preference-cue",
    },
    CueRule {
        cue: "my name is ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "i live in ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "i work at ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "i work for ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "i'm from ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "i am from ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "i’m from ",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "我的名字是",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "我叫",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "我住在",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "我来自",
        kind: MemoryKind::Fact,
        tag: None,
        confidence: 0.70,
        reason: "rule:fact-cue",
    },
    CueRule {
        cue: "todo:",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "todo：",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "todo ",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "to-do:",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "remind me to ",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "don't forget to ",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "don’t forget to ",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "待办：",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "待办:",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "待办事项",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "别忘了",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
    CueRule {
        cue: "记得",
        kind: MemoryKind::Note,
        tag: Some("todo"),
        confidence: 0.75,
        reason: "rule:todo-cue",
    },
];

/// 去掉行首的 Markdown 列表前缀（`- ` / `* ` / `+ `）与最多 3 位数字的编号（`1. ` / `2) `）。
fn strip_list_marker(line: &str) -> &str {
    let mut current = line.trim();
    loop {
        if let Some(rest) = current
            .strip_prefix("- ")
            .or_else(|| current.strip_prefix("* "))
            .or_else(|| current.strip_prefix("+ "))
        {
            current = rest.trim_start();
            continue;
        }
        let bytes = current.as_bytes();
        let mut index = 0;
        while index < bytes.len() && index < 3 && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index > 0
            && index < bytes.len()
            && (bytes[index] == b'.' || bytes[index] == b')')
            && index + 1 < bytes.len()
            && (bytes[index + 1] == b' ' || bytes[index + 1] == b'\t')
        {
            current = current[index + 1..].trim_start();
            continue;
        }
        break;
    }
    current.trim()
}

/// 把一行按中英文句末标点切成子句（不按英文句点切，避免拆开版本号 / 小数）。
fn split_clauses(line: &str) -> Vec<&str> {
    line.split(|ch| matches!(ch, '。' | '；' | ';' | '！' | '？' | '!' | '?'))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

/// 对单个子句应用规则，返回命中的原文片段与元数据（尚未做长度 / 去重校验）。
fn match_rule(clause: &str) -> Option<ExtractedRule> {
    // ASCII 小写不改变字节长度，因此 lower 中得到的字节位置可以安全地切原始子句。
    let lower = clause.to_ascii_lowercase();
    for rule in EXPLICIT_RULES {
        if lower.starts_with(rule.prefix) {
            let content = clause[rule.prefix.len()..].trim();
            return Some(ExtractedRule {
                content: content.to_owned(),
                kind: rule.kind,
                tag: rule.tag,
                confidence: rule.confidence,
                reason: rule.reason,
            });
        }
    }
    let mut best: Option<(usize, &CueRule)> = None;
    for rule in CUE_RULES {
        if let Some(position) = lower.find(rule.cue) {
            let earlier = match best {
                None => true,
                Some((best_position, _)) => position < best_position,
            };
            if earlier {
                best = Some((position, rule));
            }
        }
    }
    let (position, rule) = best?;
    Some(ExtractedRule {
        content: clause[position..].trim().to_owned(),
        kind: rule.kind,
        tag: rule.tag,
        confidence: rule.confidence,
        reason: rule.reason,
    })
}

/// 按 Unicode 标量值截取前 `max` 个字符。
fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

// ------------------------------------------------------------------ 辅助查询

struct SourceMessage {
    id: String,
    session_id: String,
    seq: i64,
    content: String,
}

struct SourceAttachment {
    id: String,
    filename: String,
    media_type: String,
    size: i64,
}

fn ensure_owned_session(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    session_id: &str,
) -> StoreResult<()> {
    let exists: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM sessions
             WHERE id = ?1 AND owner_id = ?2 AND tenant_id = ?3",
            params![session_id, owner.user_id(), owner.tenant_id()],
            |row| row.get(0),
        )
        .optional()?;
    if exists.is_some() {
        Ok(())
    } else {
        Err(StoreError::not_found("session", session_id))
    }
}

fn load_active_memory_hashes(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
) -> StoreResult<HashSet<String>> {
    let mut stmt = conn.prepare(
        "SELECT content FROM memories
         WHERE tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL",
    )?;
    let rows = stmt.query_map(params![owner.tenant_id(), owner.user_id()], |row| {
        row.get::<_, String>(0)
    })?;
    let mut hashes = HashSet::new();
    for content in rows {
        hashes.insert(memory_content_hash(&content?));
    }
    Ok(hashes)
}

fn load_candidate_hashes(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
) -> StoreResult<HashMap<String, String>> {
    let mut stmt = conn.prepare(
        "SELECT content_hash, status FROM memory_candidates
         WHERE tenant_id = ?1 AND user_id = ?2",
    )?;
    let rows = stmt.query_map(params![owner.tenant_id(), owner.user_id()], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut hashes = HashMap::new();
    for pair in rows {
        let (hash, status) = pair?;
        hashes.insert(hash, status);
    }
    Ok(hashes)
}

fn load_attachments(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    message_id: &str,
) -> StoreResult<Vec<SourceAttachment>> {
    let mut stmt = conn.prepare(
        "SELECT id, filename, media_type, size FROM attachments
         WHERE tenant_id = ?1 AND user_id = ?2 AND message_id = ?3
         ORDER BY created_at, id
         LIMIT ?4",
    )?;
    let limit = i64::try_from(MEMORY_SOURCE_MAX_ATTACHMENTS_PER_MESSAGE).unwrap_or(8);
    let rows = stmt.query_map(
        params![owner.tenant_id(), owner.user_id(), message_id, limit],
        |row| {
            Ok(SourceAttachment {
                id: row.get(0)?,
                filename: row.get(1)?,
                media_type: row.get(2)?,
                size: row.get(3)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn candidate_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryCandidateRecord> {
    let kind: String = row.get(6)?;
    let scope: String = row.get(7)?;
    let tags: String = row.get(9)?;
    Ok(MemoryCandidateRecord {
        id: row.get(0)?,
        session_id: row.get(1)?,
        message_id: row.get(2)?,
        message_seq: row.get(3)?,
        content: row.get(4)?,
        content_hash: row.get(5)?,
        kind: MemoryKind::from_db(&kind).ok_or(rusqlite::Error::InvalidQuery)?,
        scope: MemoryLevel::from_db(&scope).ok_or(rusqlite::Error::InvalidQuery)?,
        target_session_id: row.get(8)?,
        tags: serde_json::from_str(&tags).map_err(|_| rusqlite::Error::InvalidQuery)?,
        confidence: row.get(10)?,
        reason: row.get(11)?,
        status: row.get(12)?,
        source_excerpt: row.get(13)?,
        memory_id: row.get(14)?,
        rejected_reason: row.get(15)?,
        created_at: row.get(16)?,
        decided_at: row.get(17)?,
        expires_at: row.get(18)?,
    })
}

fn source_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemorySourceRecord> {
    Ok(MemorySourceRecord {
        id: row.get(0)?,
        memory_id: row.get(1)?,
        candidate_id: row.get(2)?,
        session_id: row.get(3)?,
        message_id: row.get(4)?,
        message_seq: row.get(5)?,
        role: row.get(6)?,
        excerpt: row.get(7)?,
        attachment_id: row.get(8)?,
        attachment_name: row.get(9)?,
        attachment_media_type: row.get(10)?,
        attachment_size: row.get(11)?,
        created_at: row.get(12)?,
    })
}

fn load_candidate(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    id: &str,
) -> StoreResult<Option<MemoryCandidateRecord>> {
    conn.query_row(
        &format!(
            "SELECT {CANDIDATE_COLUMNS} FROM memory_candidates
             WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3"
        ),
        params![id, owner.tenant_id(), owner.user_id()],
        candidate_from_row,
    )
    .optional()
    .map_err(StoreError::from)
}

fn load_sources_for_candidate(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    candidate_id: &str,
) -> StoreResult<Vec<MemorySourceRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SOURCE_COLUMNS} FROM memory_sources
         WHERE tenant_id = ?1 AND user_id = ?2 AND candidate_id = ?3
         ORDER BY created_at, id"
    ))?;
    let rows = stmt.query_map(
        params![owner.tenant_id(), owner.user_id(), candidate_id],
        source_from_row,
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_sources_for_memory(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    memory_id: &str,
) -> StoreResult<Vec<MemorySourceRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SOURCE_COLUMNS} FROM memory_sources
         WHERE tenant_id = ?1 AND user_id = ?2 AND memory_id = ?3
         ORDER BY created_at, id"
    ))?;
    let rows = stmt.query_map(
        params![owner.tenant_id(), owner.user_id(), memory_id],
        source_from_row,
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn load_active_memory(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    id: &str,
) -> StoreResult<Option<MemoryRecord>> {
    conn.query_row(
        &format!(
            "SELECT {SELECT_MEMORY_COLUMNS} FROM memories
             WHERE id = ?1 AND tenant_id = ?2 AND user_id = ?3 AND superseded_by IS NULL"
        ),
        params![id, owner.tenant_id(), owner.user_id()],
        memory_from_row,
    )
    .optional()
    .map_err(StoreError::from)
}

fn find_active_memory_by_hash(
    conn: &rusqlite::Connection,
    owner: &MemoryOwner,
    content_hash: &str,
) -> StoreResult<Option<MemoryRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_MEMORY_COLUMNS} FROM memories
         WHERE tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL
         ORDER BY created_at ASC, id ASC"
    ))?;
    let rows = stmt.query_map(params![owner.tenant_id(), owner.user_id()], memory_from_row)?;
    for record in rows {
        let record = record?;
        if memory_content_hash(&record.content) == content_hash {
            return Ok(Some(record));
        }
    }
    Ok(None)
}

fn validate_candidate_page(limit: u32, offset: u32) -> StoreResult<()> {
    let _ = offset;
    if !(1..=MEMORY_CANDIDATE_PAGE_MAX_LIMIT).contains(&limit) {
        return Err(StoreError::InvalidInput(format!(
            "memory candidate limit must be between 1 and {MEMORY_CANDIDATE_PAGE_MAX_LIMIT}"
        )));
    }
    Ok(())
}

// ------------------------------------------------------------------ 抽取 / 候选 / 整理 / 导入导出 / 保留

impl SqliteStore {
    /// 从当前 owner 的最近用户消息中按确定性规则抽取候选记忆。
    ///
    /// `request.session_id` 指定会话时必须属于当前 owner + 租户（否则 `NotFound`）；
    /// 未指定时跨该 owner 的所有会话按消息创建时间倒序扫描最近 `limit` 条。`dry_run` 不写入
    /// 候选或来源。重复调用幂等：已存在同 hash 的记忆 / 候选计入 `deduplicated`
    /// （已有 `rejected` 候选计入 `rejected`），不会重复插入。
    pub fn extract_memory_candidates(
        &self,
        owner: &MemoryOwner,
        request: &MemoryExtractionRequest,
    ) -> StoreResult<MemoryExtractionResult> {
        validate_owner(owner)?;
        let limit = request.limit.unwrap_or(MEMORY_EXTRACT_DEFAULT_MESSAGES);
        if !(1..=MEMORY_EXTRACT_MAX_MESSAGES).contains(&limit) {
            return Err(StoreError::InvalidInput(format!(
                "memory extraction limit must be between 1 and {MEMORY_EXTRACT_MAX_MESSAGES}"
            )));
        }
        let requested_session = match request.session_id.as_deref() {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.chars().count() > MEMORY_SESSION_ID_MAX_CHARS {
                    return Err(StoreError::InvalidInput(
                        "memory extraction session_id is invalid".to_owned(),
                    ));
                }
                Some(trimmed.to_owned())
            }
        };
        let scope = request.scope.unwrap_or(MemoryLevel::Session);

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(session_id) = &requested_session {
            ensure_owned_session(&tx, owner, session_id)?;
        }
        let messages: Vec<SourceMessage> = if let Some(session_id) = &requested_session {
            let mut stmt = tx.prepare(
                "SELECT id, session_id, seq, content FROM messages
                 WHERE session_id = ?1 AND role = 'user'
                 ORDER BY seq DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![session_id, i64::from(limit)], |row| {
                Ok(SourceMessage {
                    id: row.get(0)?,
                    session_id: row.get(1)?,
                    seq: row.get(2)?,
                    content: row.get(3)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            let mut stmt = tx.prepare(
                "SELECT m.id, m.session_id, m.seq, m.content
                 FROM messages m
                 JOIN sessions s ON s.id = m.session_id
                 WHERE s.owner_id = ?1 AND s.tenant_id = ?2 AND m.role = 'user'
                 ORDER BY m.created_at DESC, m.id DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![owner.user_id(), owner.tenant_id(), i64::from(limit)],
                |row| {
                    Ok(SourceMessage {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        seq: row.get(2)?,
                        content: row.get(3)?,
                    })
                },
            )?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let memory_hashes = load_active_memory_hashes(&tx, owner)?;
        let mut candidate_hashes = load_candidate_hashes(&tx, owner)?;
        let now = now_ms();
        let mut result = MemoryExtractionResult {
            algorithm: MEMORY_EXTRACTION_ALGORITHM.to_owned(),
            dry_run: request.dry_run,
            session_id: requested_session.clone(),
            scanned_messages: messages.len() as u64,
            scanned_sessions: 0,
            candidates: Vec::new(),
            created: 0,
            would_create: 0,
            deduplicated: 0,
            rejected: 0,
            filtered: 0,
        };
        let mut scanned_sessions: HashSet<String> = HashSet::new();

        for message in &messages {
            scanned_sessions.insert(message.session_id.clone());
            let attachments = if request.dry_run {
                Vec::new()
            } else {
                load_attachments(&tx, owner, &message.id)?
            };
            let excerpt = truncate_chars(message.content.trim(), MEMORY_SOURCE_EXCERPT_MAX_CHARS);
            let mut produced_in_message = 0usize;
            for raw_line in message.content.split('\n') {
                let line = strip_list_marker(raw_line);
                if line.is_empty() {
                    continue;
                }
                for raw_clause in split_clauses(line) {
                    let clause = strip_list_marker(raw_clause);
                    if clause.is_empty() {
                        continue;
                    }
                    let Some(rule) = match_rule(clause) else {
                        continue;
                    };
                    let char_count = rule.content.chars().count();
                    if !(MEMORY_CANDIDATE_CONTENT_MIN_CHARS..=MEMORY_CANDIDATE_CONTENT_MAX_CHARS)
                        .contains(&char_count)
                        || !rule.content.chars().any(char::is_alphanumeric)
                    {
                        result.filtered += 1;
                        continue;
                    }
                    let hash = memory_content_hash(&rule.content);
                    if memory_hashes.contains(&hash) {
                        result.deduplicated += 1;
                        continue;
                    }
                    if let Some(status) = candidate_hashes.get(&hash) {
                        if status == MEMORY_CANDIDATE_REJECTED {
                            result.rejected += 1;
                        } else {
                            result.deduplicated += 1;
                        }
                        continue;
                    }
                    if produced_in_message >= MEMORY_EXTRACT_MAX_PER_MESSAGE {
                        break;
                    }
                    if result.would_create >= MEMORY_EXTRACT_MAX_CANDIDATES {
                        result.filtered += 1;
                        continue;
                    }
                    let target_session_id = match scope {
                        MemoryLevel::Session => Some(message.session_id.clone()),
                        MemoryLevel::User => None,
                    };
                    let tags: Vec<String> =
                        rule.tag.map(|tag| vec![tag.to_owned()]).unwrap_or_default();
                    let tags_json = serde_json::to_string(&tags)?;
                    let candidate_id = new_id();
                    let candidate = MemoryCandidateRecord {
                        id: candidate_id.clone(),
                        session_id: message.session_id.clone(),
                        message_id: Some(message.id.clone()),
                        message_seq: Some(message.seq),
                        content: rule.content.clone(),
                        content_hash: hash.clone(),
                        kind: rule.kind,
                        scope,
                        target_session_id: target_session_id.clone(),
                        tags: tags.clone(),
                        confidence: rule.confidence,
                        reason: rule.reason.to_owned(),
                        status: MEMORY_CANDIDATE_PENDING.to_owned(),
                        source_excerpt: excerpt.clone(),
                        memory_id: None,
                        rejected_reason: None,
                        created_at: now,
                        decided_at: None,
                        expires_at: Some(now.saturating_add(MEMORY_CANDIDATE_TTL_MS)),
                    };
                    if !request.dry_run {
                        tx.execute(
                            "INSERT INTO memory_candidates
                                 (id, tenant_id, user_id, session_id, message_id, message_seq,
                                  content, content_hash, kind, scope, target_session_id, tags,
                                  confidence, reason, status, source_excerpt, memory_id,
                                  rejected_reason, created_at, decided_at, expires_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                                     ?15, ?16, ?17, ?18, ?19, ?20, ?21)",
                            params![
                                candidate.id,
                                owner.tenant_id(),
                                owner.user_id(),
                                candidate.session_id,
                                candidate.message_id,
                                candidate.message_seq,
                                candidate.content,
                                candidate.content_hash,
                                candidate.kind.as_str(),
                                candidate.scope.as_str(),
                                candidate.target_session_id,
                                tags_json,
                                candidate.confidence,
                                candidate.reason,
                                candidate.status,
                                candidate.source_excerpt,
                                candidate.memory_id,
                                candidate.rejected_reason,
                                candidate.created_at,
                                candidate.decided_at,
                                candidate.expires_at,
                            ],
                        )?;
                        tx.execute(
                            "INSERT INTO memory_sources
                                 (id, tenant_id, user_id, memory_id, candidate_id, session_id,
                                  message_id, message_seq, message_role, excerpt, attachment_id,
                                  attachment_name, attachment_media_type, attachment_size,
                                  created_at)
                             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, 'user', ?8, NULL, NULL,
                                     NULL, NULL, ?9)",
                            params![
                                new_id(),
                                owner.tenant_id(),
                                owner.user_id(),
                                candidate_id,
                                candidate.session_id,
                                candidate.message_id,
                                candidate.message_seq,
                                excerpt,
                                now,
                            ],
                        )?;
                        for attachment in &attachments {
                            tx.execute(
                                "INSERT INTO memory_sources
                                     (id, tenant_id, user_id, memory_id, candidate_id, session_id,
                                      message_id, message_seq, message_role, excerpt, attachment_id,
                                      attachment_name, attachment_media_type, attachment_size,
                                      created_at)
                                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6, ?7, 'user', ?8, ?9, ?10,
                                         ?11, ?12, ?13)",
                                params![
                                    new_id(),
                                    owner.tenant_id(),
                                    owner.user_id(),
                                    candidate_id,
                                    candidate.session_id,
                                    candidate.message_id,
                                    candidate.message_seq,
                                    excerpt,
                                    attachment.id,
                                    attachment.filename,
                                    attachment.media_type,
                                    attachment.size,
                                    now,
                                ],
                            )?;
                        }
                    }
                    candidate_hashes.insert(hash, MEMORY_CANDIDATE_PENDING.to_owned());
                    result.candidates.push(candidate);
                    result.would_create += 1;
                    if !request.dry_run {
                        result.created += 1;
                    }
                    produced_in_message += 1;
                }
                if produced_in_message >= MEMORY_EXTRACT_MAX_PER_MESSAGE {
                    break;
                }
            }
        }
        result.scanned_sessions = scanned_sessions.len() as u64;
        tx.commit()?;
        Ok(result)
    }

    /// 分页列出当前 owner 的候选，可按状态 / 来源会话过滤；按 `created_at DESC, id DESC`。
    pub fn list_memory_candidates(
        &self,
        owner: &MemoryOwner,
        query: &MemoryCandidateQuery,
    ) -> StoreResult<MemoryCandidatePage> {
        validate_owner(owner)?;
        validate_candidate_page(query.limit, query.offset)?;
        let status = match query.status.as_deref() {
            None => None,
            Some(raw) => match raw.trim() {
                "pending" | "accepted" | "rejected" => Some(raw.trim().to_owned()),
                _ => {
                    return Err(StoreError::InvalidInput(
                        "memory candidate status must be pending, accepted or rejected".to_owned(),
                    ));
                }
            },
        };
        let session_id = match query.session_id.as_deref() {
            None => None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.chars().count() > MEMORY_SESSION_ID_MAX_CHARS {
                    return Err(StoreError::InvalidInput(
                        "memory candidate session_id filter is invalid".to_owned(),
                    ));
                }
                Some(trimmed.to_owned())
            }
        };
        let mut where_sql = String::from("tenant_id = ?1 AND user_id = ?2");
        let mut values = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        if let Some(status) = status {
            values.push(Value::Text(status));
            where_sql.push_str(&format!(" AND status = ?{}", values.len()));
        }
        if let Some(session_id) = session_id {
            values.push(Value::Text(session_id));
            where_sql.push_str(&format!(" AND session_id = ?{}", values.len()));
        }
        let conn = self.lock()?;
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM memory_candidates WHERE {where_sql}"),
            params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        values.push(Value::Integer(i64::from(query.limit)));
        values.push(Value::Integer(i64::from(query.offset)));
        let sql = format!(
            "SELECT {CANDIDATE_COLUMNS} FROM memory_candidates WHERE {where_sql}
             ORDER BY created_at DESC, id DESC
             LIMIT ?{} OFFSET ?{}",
            values.len() - 1,
            values.len()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), candidate_from_row)?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(MemoryCandidatePage {
            items,
            total: u64::try_from(total).unwrap_or(0),
            limit: query.limit,
            offset: query.offset,
        })
    }

    /// 接受当前 owner 的一条待审核候选：真实写入 `memories`（`source = extraction`）并把
    /// 来源快照挂到新记忆上。
    ///
    /// - 不存在 / 属于他人 → `Ok(None)`；
    /// - 已接受 → 幂等返回原记忆（`already_accepted: true`）；
    /// - 已拒绝 → `InvalidInput`；
    /// - 已有相同规范化 hash 的活跃记忆 → 不新建，合并候选标签并把来源挂到已有记忆
    ///   （`deduplicated: true`）；
    /// - 达到每个 owner 500 条上限 → `InvalidInput`，不写入。
    pub fn accept_memory_candidate(
        &self,
        owner: &MemoryOwner,
        id: &str,
    ) -> StoreResult<Option<MemoryCandidateAcceptance>> {
        validate_owner(owner)?;
        let id = id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(mut candidate) = load_candidate(&tx, owner, id)? else {
            return Ok(None);
        };
        match candidate.status.as_str() {
            MEMORY_CANDIDATE_REJECTED => {
                return Err(StoreError::InvalidInput(
                    "memory candidate was rejected and cannot be accepted".to_owned(),
                ));
            }
            MEMORY_CANDIDATE_ACCEPTED => {
                let memory_id = candidate.memory_id.clone().unwrap_or_default();
                let Some(memory) = load_active_memory(&tx, owner, &memory_id)? else {
                    return Err(StoreError::InvalidInput(
                        "accepted candidate refers to a memory that no longer exists".to_owned(),
                    ));
                };
                let sources = load_sources_for_candidate(&tx, owner, &candidate.id)?;
                tx.commit()?;
                return Ok(Some(MemoryCandidateAcceptance {
                    candidate,
                    memory,
                    sources,
                    deduplicated: false,
                    already_accepted: true,
                }));
            }
            MEMORY_CANDIDATE_PENDING => {}
            _ => {
                return Err(StoreError::InvalidInput(
                    "memory candidate has an unknown status".to_owned(),
                ));
            }
        }
        let now = now_ms();
        let decided_at = now.max(candidate.created_at);
        let existing = find_active_memory_by_hash(&tx, owner, &candidate.content_hash)?;
        let (memory, deduplicated) = if let Some(mut memory) = existing {
            let mut tags = memory.tags.clone();
            for tag in &candidate.tags {
                if tags.len() >= MEMORY_MAX_TAGS {
                    break;
                }
                if !tags
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(tag))
                {
                    tags.push(tag.clone());
                }
            }
            let updated_at = now.max(memory.updated_at);
            if tags != memory.tags {
                let tags_json = serde_json::to_string(&tags)?;
                tx.execute(
                    "UPDATE memories SET tags = ?1, updated_at = ?2
                     WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5
                       AND superseded_by IS NULL",
                    params![
                        tags_json,
                        updated_at,
                        memory.id,
                        owner.tenant_id(),
                        owner.user_id()
                    ],
                )?;
                memory.tags = tags;
                memory.updated_at = updated_at;
            }
            (memory, true)
        } else {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM memories
                 WHERE tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL",
                params![owner.tenant_id(), owner.user_id()],
                |row| row.get(0),
            )?;
            if count >= i64::from(MEMORY_MAX_PER_OWNER) {
                return Err(StoreError::InvalidInput(format!(
                    "memory limit reached: at most {MEMORY_MAX_PER_OWNER} memories per user"
                )));
            }
            let record = MemoryRecord {
                id: new_id(),
                content: candidate.content.clone(),
                kind: candidate.kind,
                scope: candidate.scope,
                session_id: candidate.target_session_id.clone(),
                tags: candidate.tags.clone(),
                source: MEMORY_SOURCE_EXTRACTION.to_owned(),
                created_at: now,
                updated_at: now,
            };
            tx.execute(
                "INSERT INTO memories
                     (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                      created_at, updated_at, content_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    record.id,
                    owner.tenant_id(),
                    owner.user_id(),
                    record.content,
                    record.kind.as_str(),
                    record.scope.as_str(),
                    record.session_id,
                    serde_json::to_string(&record.tags)?,
                    record.source,
                    record.created_at,
                    record.updated_at,
                    candidate.content_hash,
                ],
            )?;
            (record, false)
        };
        tx.execute(
            "UPDATE memory_sources SET memory_id = ?1
             WHERE tenant_id = ?2 AND user_id = ?3 AND candidate_id = ?4",
            params![memory.id, owner.tenant_id(), owner.user_id(), candidate.id],
        )?;
        tx.execute(
            "UPDATE memory_candidates
             SET status = 'accepted', memory_id = ?1, decided_at = ?2, rejected_reason = NULL
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5 AND status = 'pending'",
            params![
                memory.id,
                decided_at,
                candidate.id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        candidate.status = MEMORY_CANDIDATE_ACCEPTED.to_owned();
        candidate.memory_id = Some(memory.id.clone());
        candidate.decided_at = Some(decided_at);
        candidate.rejected_reason = None;
        let sources = load_sources_for_candidate(&tx, owner, &candidate.id)?;
        tx.commit()?;
        Ok(Some(MemoryCandidateAcceptance {
            candidate,
            memory,
            sources,
            deduplicated,
            already_accepted: false,
        }))
    }

    /// 拒绝当前 owner 的一条待审核候选：写入 `rejected` 与原因，并删除其来源快照。
    ///
    /// - 不存在 / 属于他人 → `Ok(None)`；
    /// - 已拒绝 → 幂等返回原候选；
    /// - 已接受 → `InvalidInput`；
    /// - 原因缺省或空白时记为 `rejected by user`，超过 240 字符 → `InvalidInput`。
    pub fn reject_memory_candidate(
        &self,
        owner: &MemoryOwner,
        id: &str,
        reason: Option<&str>,
    ) -> StoreResult<Option<MemoryCandidateRecord>> {
        validate_owner(owner)?;
        let reason = match reason {
            None => "rejected by user".to_owned(),
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    "rejected by user".to_owned()
                } else if trimmed.chars().count() > MEMORY_CANDIDATE_REJECT_REASON_MAX_CHARS {
                    return Err(StoreError::InvalidInput(format!(
                        "memory candidate rejection reason must not exceed {MEMORY_CANDIDATE_REJECT_REASON_MAX_CHARS} characters"
                    )));
                } else {
                    trimmed.to_owned()
                }
            }
        };
        let id = id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some(mut candidate) = load_candidate(&tx, owner, id)? else {
            return Ok(None);
        };
        match candidate.status.as_str() {
            MEMORY_CANDIDATE_REJECTED => {
                tx.commit()?;
                return Ok(Some(candidate));
            }
            MEMORY_CANDIDATE_ACCEPTED => {
                return Err(StoreError::InvalidInput(
                    "memory candidate was already accepted".to_owned(),
                ));
            }
            MEMORY_CANDIDATE_PENDING => {}
            _ => {
                return Err(StoreError::InvalidInput(
                    "memory candidate has an unknown status".to_owned(),
                ));
            }
        }
        let now = now_ms();
        let decided_at = now.max(candidate.created_at);
        tx.execute(
            "UPDATE memory_candidates
             SET status = 'rejected', rejected_reason = ?1, decided_at = ?2, memory_id = NULL
             WHERE id = ?3 AND tenant_id = ?4 AND user_id = ?5 AND status = 'pending'",
            params![
                reason.as_str(),
                decided_at,
                candidate.id,
                owner.tenant_id(),
                owner.user_id()
            ],
        )?;
        tx.execute(
            "DELETE FROM memory_sources
             WHERE tenant_id = ?1 AND user_id = ?2 AND candidate_id = ?3 AND memory_id IS NULL",
            params![owner.tenant_id(), owner.user_id(), candidate.id],
        )?;
        tx.commit()?;
        candidate.status = MEMORY_CANDIDATE_REJECTED.to_owned();
        candidate.rejected_reason = Some(reason);
        candidate.decided_at = Some(decided_at);
        candidate.memory_id = None;
        Ok(Some(candidate))
    }

    /// 整理当前 owner 的活跃记忆：按 `(scope, session_id, content_hash)` 分组合并标签并标记
    /// 被替代行；来源快照与已接受候选改挂到保留行，不丢失来源。
    ///
    /// 过滤 `scope` / `tags` 只影响参与整理的范围；`dry_run` 返回计划而不写入。整理不改变
    /// 保留行的内容、种类、来源与作用域。
    pub fn consolidate_memories(
        &self,
        owner: &MemoryOwner,
        request: &MemoryConsolidationRequest,
    ) -> StoreResult<MemoryConsolidationResult> {
        validate_owner(owner)?;
        let required_tags = normalize_tags(&request.tags)?;
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut where_sql =
            String::from("tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL");
        let mut values = vec![
            Value::Integer(owner.tenant_id()),
            Value::Text(owner.user_id().to_owned()),
        ];
        if let Some(scope) = request.scope {
            values.push(Value::Text(scope.as_str().to_owned()));
            where_sql.push_str(&format!(" AND scope = ?{}", values.len()));
        }
        let memories: Vec<MemoryRecord> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {SELECT_MEMORY_COLUMNS} FROM memories
                 WHERE {where_sql}
                 ORDER BY created_at ASC, id ASC"
            ))?;
            let rows = stmt.query_map(params_from_iter(values.iter()), memory_from_row)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let filtered: Vec<MemoryRecord> = memories
            .into_iter()
            .filter(|memory| {
                required_tags.iter().all(|required| {
                    memory
                        .tags
                        .iter()
                        .any(|tag| tag.eq_ignore_ascii_case(required))
                })
            })
            .collect();
        let scanned = filtered.len() as u64;
        let mut groups_map: BTreeMap<(String, String, String), Vec<MemoryRecord>> = BTreeMap::new();
        for memory in filtered {
            let hash = memory_content_hash(&memory.content);
            let key = (
                memory.scope.as_str().to_owned(),
                memory.session_id.clone().unwrap_or_default(),
                hash,
            );
            groups_map.entry(key).or_default().push(memory);
        }
        let now = now_ms();
        let mut result = MemoryConsolidationResult {
            dry_run: request.dry_run,
            scanned,
            merged: 0,
            updated: 0,
            superseded: 0,
            groups: Vec::new(),
        };
        for ((_, _, content_hash), records) in groups_map {
            if records.len() < 2 {
                continue;
            }
            let canonical = &records[0];
            let others = &records[1..];
            let mut merged_tags = canonical.tags.clone();
            for other in others {
                for tag in &other.tags {
                    if merged_tags.len() >= MEMORY_MAX_TAGS {
                        break;
                    }
                    if !merged_tags
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(tag))
                    {
                        merged_tags.push(tag.clone());
                    }
                }
            }
            result.merged += 1;
            result.superseded += others.len() as u64;
            if !request.dry_run {
                let updated_at = now.max(canonical.updated_at);
                tx.execute(
                    "UPDATE memories SET tags = ?1, content_hash = ?2, updated_at = ?3
                     WHERE id = ?4 AND tenant_id = ?5 AND user_id = ?6
                       AND superseded_by IS NULL",
                    params![
                        serde_json::to_string(&merged_tags)?,
                        content_hash,
                        updated_at,
                        canonical.id,
                        owner.tenant_id(),
                        owner.user_id()
                    ],
                )?;
                for other in others {
                    tx.execute(
                        "UPDATE memory_sources SET memory_id = ?1
                         WHERE tenant_id = ?2 AND user_id = ?3 AND memory_id = ?4",
                        params![canonical.id, owner.tenant_id(), owner.user_id(), other.id],
                    )?;
                    tx.execute(
                        "UPDATE memory_candidates SET memory_id = ?1
                         WHERE tenant_id = ?2 AND user_id = ?3 AND memory_id = ?4",
                        params![canonical.id, owner.tenant_id(), owner.user_id(), other.id],
                    )?;
                    tx.execute(
                        "UPDATE memories SET superseded_by = ?1, content_hash = ?2, updated_at = ?3
                         WHERE id = ?4 AND tenant_id = ?5 AND user_id = ?6
                           AND superseded_by IS NULL",
                        params![
                            canonical.id,
                            content_hash,
                            now.max(other.updated_at),
                            other.id,
                            owner.tenant_id(),
                            owner.user_id()
                        ],
                    )?;
                }
                result.updated += 1;
            }
            result.groups.push(MemoryConsolidationGroup {
                kept_id: canonical.id.clone(),
                superseded_ids: others.iter().map(|other| other.id.clone()).collect(),
                merged_tags,
                content_hash,
                scope: canonical.scope,
                session_id: canonical.session_id.clone(),
            });
        }
        tx.commit()?;
        Ok(result)
    }

    /// 导出当前 owner 的活跃记忆（真实 JSON 文档）：支持列表同款过滤与分页，每页 1..=500。
    pub fn export_memories(
        &self,
        owner: &MemoryOwner,
        query: &MemoryQuery,
    ) -> StoreResult<MemoryExport> {
        validate_owner(owner)?;
        if !(1..=MEMORY_EXPORT_MAX_LIMIT).contains(&query.limit) {
            return Err(StoreError::InvalidInput(format!(
                "memory export limit must be between 1 and {MEMORY_EXPORT_MAX_LIMIT}"
            )));
        }
        if let Some(session_id) = &query.session_id {
            if session_id.trim().is_empty() {
                return Err(StoreError::InvalidInput(
                    "memory session_id filter must not be blank".to_owned(),
                ));
            }
            if query.scope == Some(MemoryLevel::User) {
                return Err(StoreError::InvalidInput(
                    "user-scoped memories never belong to a session".to_owned(),
                ));
            }
        }
        let search = normalize_search(query.search.as_deref())?;
        let patterns = search.as_deref().map(like_patterns).unwrap_or_default();
        let (filter, mut values) = build_filter(owner, query, &patterns);
        let conn = self.lock()?;
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM memories WHERE {filter}"),
            params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        values.push(Value::Integer(i64::from(query.limit)));
        values.push(Value::Integer(i64::from(query.offset)));
        let sql = format!(
            "SELECT {SELECT_MEMORY_COLUMNS} FROM memories WHERE {filter}
             ORDER BY updated_at DESC, id DESC
             LIMIT ?{} OFFSET ?{}",
            values.len() - 1,
            values.len()
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(values.iter()), memory_from_row)?;
        let items = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        let total = u64::try_from(total).unwrap_or(0);
        let has_more = u64::from(query.offset).saturating_add(items.len() as u64) < total;
        Ok(MemoryExport {
            format: MEMORY_EXPORT_FORMAT.to_owned(),
            version: MEMORY_EXPORT_VERSION,
            exported_at: now_ms(),
            total,
            limit: query.limit,
            offset: query.offset,
            has_more,
            items,
        })
    }

    /// 导入一批记忆：整批校验、按规范化 hash 去重、受 500 条上限约束，原子写入
    /// （`source = import`）。任意条目非法或会话不属于当前 owner 时整批不写入。
    pub fn import_memories(
        &self,
        owner: &MemoryOwner,
        request: &MemoryImportRequest,
    ) -> StoreResult<MemoryImportResult> {
        validate_owner(owner)?;
        if request.items.len() > MEMORY_IMPORT_MAX_ITEMS {
            return Err(StoreError::InvalidInput(format!(
                "memory import accepts at most {MEMORY_IMPORT_MAX_ITEMS} items"
            )));
        }
        struct PreparedItem {
            content: String,
            content_hash: String,
            kind: MemoryKind,
            scope: MemoryLevel,
            session_id: Option<String>,
            tags_json: String,
        }
        let mut prepared = Vec::with_capacity(request.items.len());
        for item in &request.items {
            let content = normalize_content(&item.content)?;
            let tags = normalize_tags(&item.tags)?;
            let scope = item.scope.unwrap_or(MemoryLevel::User);
            let session_id = match (scope, item.session_id.as_deref()) {
                (MemoryLevel::User, Some(_)) => {
                    return Err(StoreError::InvalidInput(
                        "user-scoped memories must not set session_id".to_owned(),
                    ));
                }
                (MemoryLevel::Session, None) => {
                    return Err(StoreError::InvalidInput(
                        "session-scoped memories require a session_id".to_owned(),
                    ));
                }
                (MemoryLevel::Session, Some(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() || trimmed.chars().count() > MEMORY_SESSION_ID_MAX_CHARS {
                        return Err(StoreError::InvalidInput(
                            "memory session_id is invalid".to_owned(),
                        ));
                    }
                    Some(trimmed.to_owned())
                }
                (MemoryLevel::User, None) => None,
            };
            prepared.push(PreparedItem {
                content_hash: memory_content_hash(&content),
                content,
                kind: item.kind.unwrap_or(MemoryKind::Note),
                scope,
                session_id,
                tags_json: serde_json::to_string(&tags)?,
            });
        }
        let total = request.items.len() as u64;
        if prepared.is_empty() {
            return Ok(MemoryImportResult {
                dry_run: request.dry_run,
                total: 0,
                imported: 0,
                would_import: 0,
                skipped_duplicates: 0,
                ids: Vec::new(),
            });
        }
        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let existing_hashes = load_active_memory_hashes(&tx, owner)?;
        let mut seen = existing_hashes;
        let mut to_insert = Vec::new();
        let mut skipped_duplicates = 0u64;
        for item in prepared {
            if let Some(session_id) = &item.session_id {
                ensure_owned_session(&tx, owner, session_id)?;
            }
            if !seen.insert(item.content_hash.clone()) {
                skipped_duplicates += 1;
                continue;
            }
            to_insert.push(item);
        }
        let active_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM memories
             WHERE tenant_id = ?1 AND user_id = ?2 AND superseded_by IS NULL",
            params![owner.tenant_id(), owner.user_id()],
            |row| row.get(0),
        )?;
        if active_count + to_insert.len() as i64 > i64::from(MEMORY_MAX_PER_OWNER) {
            return Err(StoreError::InvalidInput(format!(
                "memory limit reached: at most {MEMORY_MAX_PER_OWNER} memories per user"
            )));
        }
        if request.dry_run {
            tx.commit()?;
            return Ok(MemoryImportResult {
                dry_run: true,
                total,
                imported: 0,
                would_import: to_insert.len() as u64,
                skipped_duplicates,
                ids: Vec::new(),
            });
        }
        let now = now_ms();
        let mut ids = Vec::with_capacity(to_insert.len());
        for item in &to_insert {
            let id = new_id();
            tx.execute(
                "INSERT INTO memories
                     (id, tenant_id, user_id, content, kind, scope, session_id, tags, source,
                      created_at, updated_at, content_hash)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    id,
                    owner.tenant_id(),
                    owner.user_id(),
                    item.content,
                    item.kind.as_str(),
                    item.scope.as_str(),
                    item.session_id,
                    item.tags_json,
                    MEMORY_SOURCE_IMPORT,
                    now,
                    now,
                    item.content_hash,
                ],
            )?;
            ids.push(id);
        }
        tx.commit()?;
        let imported = ids.len() as u64;
        Ok(MemoryImportResult {
            dry_run: false,
            total,
            imported,
            would_import: imported,
            skipped_duplicates,
            ids,
        })
    }

    /// 保留策略：清扫过期待审核候选、超期已拒绝候选，并按 `scope` / `kind` / `session_id` /
    /// `older_than` 清理记忆（含其来源快照与随记忆删除的已接受候选）。`dry_run` 只返回计数。
    ///
    /// `older_than` 只匹配 `updated_at` 严格早于该毫秒时间戳的行；必须是正数且不晚于当前时间。
    pub fn retention_memories(
        &self,
        owner: &MemoryOwner,
        request: &MemoryRetentionRequest,
    ) -> StoreResult<MemoryRetentionResult> {
        validate_owner(owner)?;
        let purge = MemoryPurge {
            kind: request.kind,
            scope: request.scope,
            session_id: request.session_id.clone(),
            older_than: request.older_than,
        };
        let (where_sql, base_values) = build_purge_filter(owner, &purge)?;
        let now = now_ms();
        let stale_cutoff = now.saturating_sub(MEMORY_CANDIDATE_TTL_MS);
        let mut all_values = base_values.clone();
        all_values.push(Value::Integer(now));
        let now_index = all_values.len();
        all_values.push(Value::Integer(stale_cutoff));
        let cutoff_index = all_values.len();
        let sweep_sql = format!(
            "(status = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?{now_index})
             OR (status = 'rejected' AND decided_at IS NOT NULL AND decided_at <= ?{cutoff_index})"
        );

        let mut conn = self.lock()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let memories: i64 = tx.query_row(
            &format!("SELECT COUNT(*) FROM memories WHERE {where_sql}"),
            params_from_iter(base_values.iter()),
            |row| row.get(0),
        )?;
        let candidates_from_memories: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM memory_candidates
                 WHERE tenant_id = ?1 AND user_id = ?2
                   AND memory_id IN (SELECT id FROM memories WHERE {where_sql})"
            ),
            params_from_iter(base_values.iter()),
            |row| row.get(0),
        )?;
        let sweep_candidates: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM memory_candidates
                 WHERE tenant_id = ?1 AND user_id = ?2 AND ({sweep_sql})"
            ),
            params_from_iter(all_values.iter()),
            |row| row.get(0),
        )?;
        let sources: i64 = tx.query_row(
            &format!(
                "SELECT COUNT(*) FROM memory_sources
                 WHERE tenant_id = ?1 AND user_id = ?2
                   AND (memory_id IN (SELECT id FROM memories WHERE {where_sql})
                        OR candidate_id IN (
                            SELECT id FROM memory_candidates
                            WHERE tenant_id = ?1 AND user_id = ?2 AND ({sweep_sql})
                        ))"
            ),
            params_from_iter(all_values.iter()),
            |row| row.get(0),
        )?;
        if !request.dry_run {
            tx.execute(
                &format!(
                    "DELETE FROM memory_sources
                     WHERE tenant_id = ?1 AND user_id = ?2
                       AND candidate_id IN (
                           SELECT id FROM memory_candidates
                           WHERE tenant_id = ?1 AND user_id = ?2 AND ({sweep_sql})
                       )"
                ),
                params_from_iter(all_values.iter()),
            )?;
            tx.execute(
                &format!(
                    "DELETE FROM memory_candidates
                     WHERE tenant_id = ?1 AND user_id = ?2 AND ({sweep_sql})"
                ),
                params_from_iter(all_values.iter()),
            )?;
            let _ = purge_memories_in_tx(&tx, owner, &purge)?;
        }
        tx.commit()?;
        Ok(MemoryRetentionResult {
            dry_run: request.dry_run,
            memories: u64::try_from(memories).unwrap_or(0),
            candidates: u64::try_from(candidates_from_memories + sweep_candidates).unwrap_or(0),
            sources: u64::try_from(sources).unwrap_or(0),
        })
    }

    /// 列出当前 owner 某条活跃记忆的全部来源快照；记忆不存在 / 已被替代 / 属于他人时返回
    /// `Ok(None)`。
    pub fn list_memory_sources(
        &self,
        owner: &MemoryOwner,
        memory_id: &str,
    ) -> StoreResult<Option<Vec<MemorySourceRecord>>> {
        validate_owner(owner)?;
        let id = memory_id.trim();
        if id.is_empty() {
            return Ok(None);
        }
        let conn = self.lock()?;
        if load_active_memory(&conn, owner, id)?.is_none() {
            return Ok(None);
        }
        load_sources_for_memory(&conn, owner, id).map(Some)
    }
}
