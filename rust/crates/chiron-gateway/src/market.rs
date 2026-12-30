//! 只读的本地 Market 目录索引（marketplace JSON）与纯数据技能安装。
//!
//! # 索引格式
//!
//! 索引路径只能由部署配置提供（[`Config::market_index`](crate::Config::market_index) /
//! `CHIRON_GATEWAY_MARKET_INDEX`），客户端不能提交路径或 URL。文件是一个严格 JSON 对象：
//!
//! ```json
//! {
//!   "formatVersion": 1,
//!   "entries": [
//!     {
//!       "id": "code-review",
//!       "name": "Code Review",
//!       "description": "Review a change for correctness and missing tests.",
//!       "version": "1.0.0",
//!       "kind": "skill",
//!       "tags": ["review"],
//!       "instructions": "Review the change for bugs and missing tests.",
//!       "checksum": "sha256:<64 lowercase hex characters>"
//!     }
//!   ]
//! }
//! ```
//!
//! - 根对象只接受 `formatVersion`（当前为 `1`）与 `entries`；条目只接受
//!   `id/name/description/version/kind/tags` 以及可选的 `instructions/checksum`。未知字段、
//!   错误类型或非法版本都会被拒绝。
//! - 索引最多 [`MARKET_MAX_INDEX_BYTES`] 字节、[`MARKET_MAX_ENTRIES`] 个条目。每个字段都有
//!   长度 / 字节上限；`instructions` 最多 16 KiB。标签会 trim 并去重。
//! - 文本字段拒绝 NUL、控制字符与 `<` / `>`，因此索引不能夹带 HTML 标记；接口只返回这些
//!   安全字段，不返回索引路径、原始 JSON 或解析错误细节。
//! - `kind` 只能是 `skill`、`agent` 或 `plugin`。只有 `skill` 且带非空 `instructions` 与
//!   正确 `checksum` 的条目是 `installable`。`checksum` 是 `sha256:` 加指令正文 UTF-8
//!   字节的 SHA-256 小写十六进制；有 `checksum` 就必须同时有 `instructions`，且必须匹配。
//!   当前只有纯数据技能可以安装，Agent / Plugin 安装不会伪装存在。
//!
//! # HTTP 语义
//!
//! - `GET /v1/market/catalog?q=&kind=&limit=&offset=`：需要 `chat:read`；关键词（空白分词、
//!   全部命中名称 / 描述 / 标签 / id，大小写不敏感）与 kind 过滤、分页都在服务端完成。
//! - `POST /v1/market/items/{id}/install`：需要 `chat:write`；只允许安装本索引中
//!   `installable` 的纯数据技能。复用现有 Skills 存储，写入**当前认证用户 + 租户**、初始
//!   停用，不会覆盖同名技能；重名返回 409。
//! - 未配置索引返回 503 `market_not_configured`；配置了但文件不存在/不可读/不是普通文件
//!   返回 503 `market_index_unavailable`；JSON/schema/字段/大小校验失败返回 422
//!   `market_index_invalid`。未认证 401、缺少权限 403、非法查询 400、未知条目 404、安装
//!   非法条目 400、Skills 存储未注入或失败 500。所有错误文案固定，不包含本机路径。
//!
//! # 未实现
//!
//! 没有远程 HTTP 索引、来源 CRUD、下载/升级/卸载、插件或 Agent 安装、签名/信任链。
//! 索引文件由部署管理员放在本机并随部署更新；接口不会访问网络，也不会执行索引中的任何
//! 内容。安装只是把指令文本写入现有 Skills 表（来源字段仍由现有 Skills 存储固定为
//! `manual`），因此安装记录不会被标记为“来自市场”，也没有市场版本追踪。

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::AppState;
use crate::config::Config;
use crate::error::error_response;
use crate::rbac;
use crate::router::{internal_error, require_permission, success_json};
use chiron_store::NewSkill;

/// Market API 根路径。
pub const MARKET_PATH: &str = "/v1/market";
/// 目录列表路径。
pub const MARKET_CATALOG_PATH: &str = "/v1/market/catalog";
/// 当前索引格式版本。
pub const MARKET_INDEX_FORMAT_VERSION: u32 = 1;
/// 索引文件允许的最大字节数（512 KiB）。
pub const MARKET_MAX_INDEX_BYTES: usize = 512 * 1024;
/// 索引允许的最大条目数。
pub const MARKET_MAX_ENTRIES: usize = 100;
/// 目录列表默认每页条数。
pub const MARKET_DEFAULT_PAGE_LIMIT: u32 = 20;
/// 目录列表允许的最大每页条数。
pub const MARKET_PAGE_MAX_LIMIT: u32 = 100;
/// 关键词查询最大字符数。
pub const MARKET_SEARCH_MAX_CHARS: usize = 200;
/// 条目 id 最大字符数。
pub const MARKET_ID_MAX_CHARS: usize = 64;
/// 条目名称最大字符数（与 Skills 名称上限一致）。
pub const MARKET_NAME_MAX_CHARS: usize = 64;
/// 条目描述最大字符数（与 Skills 描述上限一致）。
pub const MARKET_DESCRIPTION_MAX_CHARS: usize = 280;
/// 条目版本字符串最大字符数。
pub const MARKET_VERSION_MAX_CHARS: usize = 32;
/// 条目标签最大数量（与 Skills 标签上限一致）。
pub const MARKET_TAGS_MAX_COUNT: usize = 8;
/// 单个标签最大字符数。
pub const MARKET_TAG_MAX_CHARS: usize = 32;
/// 指令正文最大 UTF-8 字节数（与 Skills 指令上限一致）。
pub const MARKET_INSTRUCTIONS_MAX_BYTES: usize = 16 * 1024;
/// 校验和前缀。
pub const MARKET_CHECKSUM_PREFIX: &str = "sha256:";
/// 校验和十六进制部分长度。
pub const MARKET_CHECKSUM_HEX_CHARS: usize = 64;

/// 未配置索引。
pub const ERROR_CODE_MARKET_NOT_CONFIGURED: &str = "market_not_configured";
/// 未配置索引的固定文案。
pub const ERROR_MESSAGE_MARKET_NOT_CONFIGURED: &str = "market index is not configured";
/// 索引文件不可用。
pub const ERROR_CODE_MARKET_INDEX_UNAVAILABLE: &str = "market_index_unavailable";
/// 索引文件不可用的固定文案。
pub const ERROR_MESSAGE_MARKET_INDEX_UNAVAILABLE: &str = "market index is unavailable";
/// 索引内容损坏 / 不符合 schema。
pub const ERROR_CODE_MARKET_INDEX_INVALID: &str = "market_index_invalid";
/// 索引内容无效的固定文案。
pub const ERROR_MESSAGE_MARKET_INDEX_INVALID: &str = "market index is invalid";
/// 查询参数非法。
pub const ERROR_MESSAGE_INVALID_MARKET_QUERY: &str = "market query parameters are invalid";
/// 条目不存在。
pub const ERROR_CODE_MARKET_NOT_FOUND: &str = "not_found";
/// 条目不存在的固定文案。
pub const ERROR_MESSAGE_MARKET_NOT_FOUND: &str = "market item not found";
/// 条目不是可安装的纯数据技能。
pub const ERROR_CODE_MARKET_NOT_INSTALLABLE: &str = "not_installable";
/// 不可安装条目的固定文案。
pub const ERROR_MESSAGE_MARKET_NOT_INSTALLABLE: &str =
    "only pure-data skill entries with a verified checksum can be installed";
/// 安装内容被 Skills 校验拒绝。
pub const ERROR_MESSAGE_INVALID_MARKET_INSTALL: &str = "market item cannot be installed as a skill";
/// 与当前用户的现有技能重名。
pub const ERROR_CODE_MARKET_CONFLICT: &str = "conflict";
/// 安装冲突的固定文案。
pub const ERROR_MESSAGE_MARKET_CONFLICT: &str = "market item conflicts with an existing skill";

/// 索引条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum IndexKind {
    Skill,
    Agent,
    Plugin,
}

impl IndexKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Agent => "agent",
            Self::Plugin => "plugin",
        }
    }
}

/// 目录查询的 kind 过滤值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    Skill,
    Agent,
    Plugin,
}

impl KindFilter {
    fn from_query(raw: &str) -> Option<Self> {
        match raw {
            "skill" => Some(Self::Skill),
            "agent" => Some(Self::Agent),
            "plugin" => Some(Self::Plugin),
            _ => None,
        }
    }

    fn matches(self, kind: IndexKind) -> bool {
        matches!(
            (self, kind),
            (Self::Skill, IndexKind::Skill)
                | (Self::Agent, IndexKind::Agent)
                | (Self::Plugin, IndexKind::Plugin)
        )
    }
}

/// 索引文件中的条目（严格反序列化，仅内部使用）。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IndexEntry {
    id: String,
    name: String,
    description: String,
    version: String,
    kind: IndexKind,
    tags: Vec<String>,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    checksum: Option<String>,
}

/// 经过校验的索引条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketCatalogEntry {
    /// 稳定条目 id（用于安装请求）。
    pub id: String,
    /// 展示名称。
    pub name: String,
    /// 描述（安全文本）。
    pub description: String,
    /// 部署者提供的版本字符串。
    pub version: String,
    /// 条目类型：`skill` / `agent` / `plugin`。
    pub kind: String,
    /// 已 trim 去重的标签。
    pub tags: Vec<String>,
    /// 纯数据技能指令；其它类型也可能携带，但不会被安装。
    pub instructions: Option<String>,
    /// 指令正文校验和（`sha256:` + 小写十六进制）。
    pub checksum: Option<String>,
    /// 是否可以在当前切片中安装（纯数据 skill + 已校验的 checksum）。
    pub installable: bool,
}

/// 当前过滤条件下的全部已验证条目。
#[derive(Debug, Clone)]
struct MarketIndex {
    entries: Vec<MarketCatalogEntry>,
}

/// 目录响应的一页。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketCatalogPage {
    /// 当前页条目，保持索引顺序。
    pub items: Vec<MarketCatalogEntry>,
    /// 当前过滤条件匹配的总数。
    pub total: u64,
    /// 本次请求的每页条数。
    pub limit: u32,
    /// 本次请求的偏移量。
    pub offset: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarketIndexError {
    NotConfigured,
    Unavailable,
    Invalid,
}

#[derive(Debug)]
struct CatalogQuery {
    search: Vec<String>,
    kind: Option<KindFilter>,
    limit: u32,
    offset: u32,
}

impl MarketCatalogPage {
    /// 是否还有下一页。
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// 读取并严格校验配置的索引。`Err` 只携带稳定类别，不携带路径或底层错误。
fn load_index(config: &Config) -> Result<MarketIndex, MarketIndexError> {
    let Some(path) = config.market_index.as_deref() else {
        return Err(MarketIndexError::NotConfigured);
    };
    read_index(path).map_err(|error| match error {
        ReadIndexError::Unavailable => MarketIndexError::Unavailable,
        ReadIndexError::Invalid => MarketIndexError::Invalid,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadIndexError {
    Unavailable,
    Invalid,
}

fn read_index(path: &Path) -> Result<MarketIndex, ReadIndexError> {
    let file = File::open(path).map_err(|_| ReadIndexError::Unavailable)?;
    let metadata = file.metadata().map_err(|_| ReadIndexError::Unavailable)?;
    if !metadata.is_file() {
        return Err(ReadIndexError::Unavailable);
    }
    if metadata.len() > MARKET_MAX_INDEX_BYTES as u64 {
        return Err(ReadIndexError::Invalid);
    }
    let mut bytes = Vec::new();
    file.take((MARKET_MAX_INDEX_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| ReadIndexError::Unavailable)?;
    if bytes.len() > MARKET_MAX_INDEX_BYTES {
        return Err(ReadIndexError::Invalid);
    }
    parse_index(&bytes).map_err(|_| ReadIndexError::Invalid)
}

/// 严格解析并验证索引字节。
fn parse_index(bytes: &[u8]) -> Result<MarketIndex, ()> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct IndexFile {
        format_version: u32,
        entries: Vec<IndexEntry>,
    }

    let file: IndexFile = serde_json::from_slice(bytes).map_err(|_| ())?;
    if file.format_version != MARKET_INDEX_FORMAT_VERSION {
        return Err(());
    }
    if file.entries.len() > MARKET_MAX_ENTRIES {
        return Err(());
    }

    let mut ids = HashSet::new();
    let mut entries = Vec::with_capacity(file.entries.len());
    for entry in file.entries {
        let entry = validate_entry(entry)?;
        if !ids.insert(entry.id.clone()) {
            return Err(());
        }
        entries.push(entry);
    }
    Ok(MarketIndex { entries })
}

fn validate_entry(entry: IndexEntry) -> Result<MarketCatalogEntry, ()> {
    // id: lowercase ASCII, used as one URL path segment.
    if entry.id.is_empty() || entry.id.len() > MARKET_ID_MAX_CHARS {
        return Err(());
    }
    let mut id_chars = entry.id.chars();
    let Some(first) = id_chars.next() else {
        return Err(());
    };
    if !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(());
    }
    if !id_chars
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '.' | '_' | '-'))
    {
        return Err(());
    }

    let name = entry.name.trim();
    validate_single_line(name, MARKET_NAME_MAX_CHARS, false)?;
    if name.is_empty() {
        return Err(());
    }

    let description = entry.description.trim();
    validate_text(description, MARKET_DESCRIPTION_MAX_CHARS, false, true)?;

    let version = entry.version.trim();
    validate_single_line(version, MARKET_VERSION_MAX_CHARS, true)?;
    if version.is_empty()
        || !version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '+' | '-'))
    {
        return Err(());
    }

    if entry.tags.len() > MARKET_TAGS_MAX_COUNT {
        return Err(());
    }
    let mut tags = Vec::with_capacity(entry.tags.len());
    for raw in entry.tags {
        let tag = raw.trim();
        validate_single_line(tag, MARKET_TAG_MAX_CHARS, false)?;
        if tag.is_empty() {
            return Err(());
        }
        if !tags.iter().any(|existing| existing == tag) {
            tags.push(tag.to_owned());
        }
    }

    if let Some(raw) = entry.checksum.as_deref() {
        validate_checksum(raw)?;
        if entry.instructions.is_none() {
            return Err(());
        }
    }
    let instructions = match entry.instructions {
        Some(raw) => {
            if raw.trim().is_empty() || raw.len() > MARKET_INSTRUCTIONS_MAX_BYTES {
                return Err(());
            }
            validate_text(&raw, MARKET_INSTRUCTIONS_MAX_BYTES, true, false)?;
            Some(raw)
        }
        None => None,
    };
    let installable = entry.kind == IndexKind::Skill
        && instructions.is_some()
        && entry.checksum.as_deref().is_some_and(|checksum| {
            instructions
                .as_deref()
                .is_some_and(|raw| checksum_matches(checksum, raw))
        });
    if let (Some(checksum), Some(raw)) = (entry.checksum.as_deref(), instructions.as_deref())
        && !checksum_matches(checksum, raw)
    {
        return Err(());
    }

    Ok(MarketCatalogEntry {
        id: entry.id,
        name: name.to_owned(),
        description: description.to_owned(),
        version: version.to_owned(),
        kind: entry.kind.as_str().to_owned(),
        tags,
        instructions,
        checksum: entry.checksum,
        installable,
    })
}

fn validate_single_line(raw: &str, max_chars: usize, allow_symbols: bool) -> Result<(), ()> {
    if raw.chars().count() > max_chars || raw.chars().any(|ch| matches!(ch, '<' | '>' | '\0')) {
        return Err(());
    }
    if raw.chars().any(char::is_control) {
        return Err(());
    }
    if allow_symbols && raw.chars().any(char::is_whitespace) {
        return Err(());
    }
    Ok(())
}

fn validate_text(
    raw: &str,
    max: usize,
    max_is_bytes: bool,
    allow_newlines: bool,
) -> Result<(), ()> {
    let over_limit = if max_is_bytes {
        raw.len() > max
    } else {
        raw.chars().count() > max
    };
    if over_limit || raw.chars().any(|ch| matches!(ch, '<' | '>' | '\0')) {
        return Err(());
    }
    if raw
        .chars()
        .any(|ch| ch.is_control() && !(allow_newlines && matches!(ch, '\n' | '\t')))
    {
        return Err(());
    }
    Ok(())
}

fn validate_checksum(raw: &str) -> Result<(), ()> {
    let Some(hex) = raw.strip_prefix(MARKET_CHECKSUM_PREFIX) else {
        return Err(());
    };
    if hex.len() != MARKET_CHECKSUM_HEX_CHARS
        || !hex
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    {
        return Err(());
    }
    Ok(())
}

fn checksum_for(instructions: &str) -> String {
    let digest = Sha256::digest(instructions.as_bytes());
    let mut hex = String::with_capacity(MARKET_CHECKSUM_HEX_CHARS);
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    for byte in digest {
        hex.push(DIGITS[(byte >> 4) as usize] as char);
        hex.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    format!("{MARKET_CHECKSUM_PREFIX}{hex}")
}

fn checksum_matches(checksum: &str, instructions: &str) -> bool {
    checksum == checksum_for(instructions)
}

fn parse_catalog_query(params: &HashMap<String, String>) -> Result<CatalogQuery, Response> {
    let limit = match params.get("limit") {
        None => MARKET_DEFAULT_PAGE_LIMIT,
        Some(raw) => match raw.trim().parse::<u32>() {
            Ok(value) if (1..=MARKET_PAGE_MAX_LIMIT).contains(&value) => value,
            _ => return Err(invalid_query()),
        },
    };
    let offset = match params.get("offset") {
        None => 0,
        Some(raw) => raw.trim().parse::<u32>().map_err(|_| invalid_query())?,
    };
    let kind = match params.get("kind") {
        None => None,
        Some(raw) if raw.is_empty() => None,
        Some(raw) => Some(KindFilter::from_query(raw).ok_or_else(invalid_query)?),
    };
    let search = match params.get("q") {
        None => Vec::new(),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.chars().count() > MARKET_SEARCH_MAX_CHARS
                || trimmed.chars().any(|ch| matches!(ch, '<' | '>' | '\0'))
                || trimmed.chars().any(char::is_control)
            {
                return Err(invalid_query());
            }
            trimmed
                .split_whitespace()
                .map(str::to_lowercase)
                .filter(|term| !term.is_empty())
                .collect()
        }
    };
    Ok(CatalogQuery {
        search,
        kind,
        limit,
        offset,
    })
}

fn filter_index(index: MarketIndex, query: &CatalogQuery) -> Vec<MarketCatalogEntry> {
    index
        .entries
        .into_iter()
        .filter(|entry| {
            query
                .kind
                .is_none_or(|kind| kind.matches(entry_kind(entry)))
        })
        .filter(|entry| {
            if query.search.is_empty() {
                return true;
            }
            let mut haystack = String::new();
            haystack.push_str(&entry.id.to_lowercase());
            haystack.push('\n');
            haystack.push_str(&entry.name.to_lowercase());
            haystack.push('\n');
            haystack.push_str(&entry.description.to_lowercase());
            for tag in &entry.tags {
                haystack.push('\n');
                haystack.push_str(&tag.to_lowercase());
            }
            query.search.iter().all(|term| haystack.contains(term))
        })
        .collect()
}

fn entry_kind(entry: &MarketCatalogEntry) -> IndexKind {
    match entry.kind.as_str() {
        "skill" => IndexKind::Skill,
        "agent" => IndexKind::Agent,
        _ => IndexKind::Plugin,
    }
}

fn invalid_query() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        crate::config::ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MARKET_QUERY,
    )
}

fn index_error_response(error: MarketIndexError) -> Response {
    match error {
        MarketIndexError::NotConfigured => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_MARKET_NOT_CONFIGURED,
            ERROR_MESSAGE_MARKET_NOT_CONFIGURED,
        ),
        MarketIndexError::Unavailable => error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            ERROR_CODE_MARKET_INDEX_UNAVAILABLE,
            ERROR_MESSAGE_MARKET_INDEX_UNAVAILABLE,
        ),
        MarketIndexError::Invalid => error_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            ERROR_CODE_MARKET_INDEX_INVALID,
            ERROR_MESSAGE_MARKET_INDEX_INVALID,
        ),
    }
}

fn invalid_install() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        crate::config::ERROR_CODE_BAD_REQUEST,
        ERROR_MESSAGE_INVALID_MARKET_INSTALL,
    )
}

fn not_installable() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        ERROR_CODE_MARKET_NOT_INSTALLABLE,
        ERROR_MESSAGE_MARKET_NOT_INSTALLABLE,
    )
}

fn not_found() -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        ERROR_CODE_MARKET_NOT_FOUND,
        ERROR_MESSAGE_MARKET_NOT_FOUND,
    )
}

fn conflict() -> Response {
    error_response(
        StatusCode::CONFLICT,
        ERROR_CODE_MARKET_CONFLICT,
        ERROR_MESSAGE_MARKET_CONFLICT,
    )
}

/// `GET /v1/market/catalog`：真实读取并分页返回服务器配置的本地索引（需要 `chat:read`）。
pub(crate) async fn list_catalog(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if let Err(response) = require_permission(&state, &headers, rbac::PERM_CHAT_READ) {
        return response;
    }
    let query = match parse_catalog_query(&params) {
        Ok(query) => query,
        Err(response) => return response,
    };
    let index = match load_index(state.config()) {
        Ok(index) => index,
        Err(error) => return index_error_response(error),
    };
    let filtered = filter_index(index, &query);
    let total = filtered.len() as u64;
    let start = usize::try_from(query.offset).unwrap_or(usize::MAX);
    let items = if start >= filtered.len() {
        Vec::new()
    } else {
        let end = start
            .saturating_add(query.limit as usize)
            .min(filtered.len());
        filtered[start..end].to_vec()
    };
    success_json(
        StatusCode::OK,
        MarketCatalogPage {
            items,
            total,
            limit: query.limit,
            offset: query.offset,
        },
    )
}

/// `POST /v1/market/items/{id}/install`：把索引中的纯数据技能安装到当前用户的 Skills（初始停用）。
pub(crate) async fn install_item(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let user = match require_permission(&state, &headers, rbac::PERM_CHAT_WRITE) {
        Ok(user) => user,
        Err(response) => return response,
    };
    let index = match load_index(state.config()) {
        Ok(index) => index,
        Err(error) => return index_error_response(error),
    };
    let Some(entry) = index.entries.into_iter().find(|entry| entry.id == id) else {
        return not_found();
    };
    if !entry.installable {
        return not_installable();
    }
    let Some(instructions) = entry.instructions else {
        return not_installable();
    };
    let Some(store) = state.skills_store() else {
        return internal_error();
    };
    let new = NewSkill {
        name: entry.name,
        description: entry.description,
        instructions,
        tags: entry.tags,
    };
    match store.try_create_skill(&user, new) {
        crate::skills::SkillOutcome::Success(skill) => success_json(StatusCode::CREATED, skill),
        crate::skills::SkillOutcome::Invalid => invalid_install(),
        crate::skills::SkillOutcome::Conflict => conflict(),
        _ => internal_error(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instruction() -> &'static str {
        "Review the change for correctness and missing tests."
    }

    fn valid_entry_json() -> serde_json::Value {
        serde_json::json!({
            "id": "code-review",
            "name": "Code Review",
            "description": "Review a change for correctness.",
            "version": "1.0.0",
            "kind": "skill",
            "tags": ["review"],
            "instructions": instruction(),
            "checksum": checksum_for(instruction())
        })
    }

    fn index_json(entries: Vec<serde_json::Value>) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "formatVersion": 1,
            "entries": entries
        }))
        .expect("serialize index")
    }

    #[test]
    fn valid_index_parses_with_safe_fields_and_installable_flag() {
        let index = parse_index(&index_json(vec![valid_entry_json()])).expect("valid index");
        assert_eq!(index.entries.len(), 1);
        let entry = &index.entries[0];
        assert_eq!(entry.id, "code-review");
        assert_eq!(entry.kind, "skill");
        assert!(entry.installable);
        assert_eq!(entry.instructions.as_deref(), Some(instruction()));
        assert_eq!(
            entry.checksum.as_deref(),
            Some(checksum_for(instruction()).as_str())
        );
    }

    #[test]
    fn empty_index_is_valid_and_not_an_error() {
        let index = parse_index(&index_json(vec![])).expect("empty index");
        assert!(index.entries.is_empty());
    }

    #[test]
    fn strict_schema_rejects_unknown_fields_bad_version_and_wrong_types() {
        let unknown_field = serde_json::to_vec(&serde_json::json!({
            "formatVersion": 1,
            "entries": [],
            "unexpected": true
        }))
        .expect("serialize");
        assert!(parse_index(&unknown_field).is_err());

        let bad_version = serde_json::to_vec(&serde_json::json!({
            "formatVersion": 2,
            "entries": []
        }))
        .expect("serialize");
        assert!(parse_index(&bad_version).is_err());

        let mut entry = valid_entry_json();
        entry["unknown"] = serde_json::json!("x");
        assert!(parse_index(&index_json(vec![entry])).is_err());

        let mut entry = valid_entry_json();
        entry["tags"] = serde_json::json!("review");
        assert!(parse_index(&index_json(vec![entry])).is_err());
    }

    #[test]
    fn html_control_characters_and_oversized_fields_are_rejected() {
        for field in ["name", "description", "version", "instructions"] {
            let mut entry = valid_entry_json();
            entry[field] = serde_json::json!("<script>alert(1)</script>");
            assert!(
                parse_index(&index_json(vec![entry])).is_err(),
                "field {field}"
            );
        }
        let mut entry = valid_entry_json();
        entry["tags"] = serde_json::json!(["ok", "<b>bad</b>"]);
        assert!(parse_index(&index_json(vec![entry])).is_err());

        let mut entry = valid_entry_json();
        entry["description"] = serde_json::json!("line\u{0000}break");
        assert!(parse_index(&index_json(vec![entry])).is_err());

        let mut entry = valid_entry_json();
        entry["name"] = serde_json::json!("n".repeat(MARKET_NAME_MAX_CHARS + 1));
        assert!(parse_index(&index_json(vec![entry])).is_err());

        let mut entry = valid_entry_json();
        entry["instructions"] = serde_json::json!("x".repeat(MARKET_INSTRUCTIONS_MAX_BYTES + 1));
        assert!(parse_index(&index_json(vec![entry])).is_err());
    }

    #[test]
    fn duplicate_ids_more_than_max_entries_and_bad_kinds_are_rejected() {
        let entry = valid_entry_json();
        assert!(parse_index(&index_json(vec![entry.clone(), entry.clone()])).is_err());

        let many = (0..=MARKET_MAX_ENTRIES)
            .map(|index| {
                let mut entry = valid_entry_json();
                entry["id"] = serde_json::json!(format!("entry-{index}"));
                entry
            })
            .collect();
        assert!(parse_index(&index_json(many)).is_err());

        let mut entry = valid_entry_json();
        entry["kind"] = serde_json::json!("mcp");
        assert!(parse_index(&index_json(vec![entry])).is_err());
    }

    #[test]
    fn checksum_must_be_lowercase_sha256_and_match_instructions() {
        let mut entry = valid_entry_json();
        entry["checksum"] = serde_json::json!(checksum_for(instruction()).to_uppercase());
        assert!(parse_index(&index_json(vec![entry])).is_err());

        let mut entry = valid_entry_json();
        entry["checksum"] = serde_json::json!(checksum_for("different instructions"));
        assert!(parse_index(&index_json(vec![entry])).is_err());

        let mut entry = valid_entry_json();
        entry
            .as_object_mut()
            .expect("object")
            .remove("instructions");
        assert!(
            parse_index(&index_json(vec![entry])).is_err(),
            "a checksum without instructions cannot be verified"
        );
    }

    #[test]
    fn missing_optional_instructions_or_checksum_is_not_installable_but_is_valid_catalog_data() {
        let mut no_checksum = valid_entry_json();
        no_checksum
            .as_object_mut()
            .expect("object")
            .remove("checksum");
        let index = parse_index(&index_json(vec![no_checksum])).expect("metadata-only skill");
        assert!(!index.entries[0].installable);
        assert!(index.entries[0].instructions.is_some());

        let mut no_instructions = valid_entry_json();
        no_instructions
            .as_object_mut()
            .expect("object")
            .remove("instructions");
        no_instructions
            .as_object_mut()
            .expect("object")
            .remove("checksum");
        let index = parse_index(&index_json(vec![no_instructions])).expect("metadata-only skill");
        assert!(!index.entries[0].installable);
        assert!(index.entries[0].instructions.is_none());
    }

    #[test]
    fn only_verified_skill_entries_are_installable() {
        for kind in ["agent", "plugin"] {
            let mut entry = valid_entry_json();
            entry["kind"] = serde_json::json!(kind);
            let index = parse_index(&index_json(vec![entry])).expect("valid metadata");
            assert!(!index.entries[0].installable, "kind {kind}");
        }
    }

    #[test]
    fn tags_are_trimmed_deduped_and_limited() {
        let mut entry = valid_entry_json();
        entry["tags"] = serde_json::json!([" review ", "review", "rust"]);
        let index = parse_index(&index_json(vec![entry])).expect("valid tags");
        assert_eq!(index.entries[0].tags, vec!["review", "rust"]);

        let mut entry = valid_entry_json();
        entry["tags"] = serde_json::json!(
            (0..MARKET_TAGS_MAX_COUNT)
                .map(|index| format!("tag-{index}"))
                .chain(std::iter::once("tag-extra".to_owned()))
                .collect::<Vec<_>>()
        );
        assert!(parse_index(&index_json(vec![entry])).is_err());
    }

    #[test]
    fn catalog_query_filters_search_and_kind() {
        let index = parse_index(&index_json(vec![valid_entry_json(), {
            let mut entry = valid_entry_json();
            entry["id"] = serde_json::json!("agent-helper");
            entry["name"] = serde_json::json!("Helper Agent");
            entry["kind"] = serde_json::json!("agent");
            entry["tags"] = serde_json::json!(["assistant"]);
            entry
        }]))
        .expect("index");

        let params = HashMap::from([
            ("q".to_owned(), "REVIEW".to_owned()),
            ("kind".to_owned(), "skill".to_owned()),
            ("limit".to_owned(), "10".to_owned()),
            ("offset".to_owned(), "0".to_owned()),
        ]);
        let query = parse_catalog_query(&params).expect("query");
        let matches = filter_index(index.clone(), &query);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "code-review");

        let params = HashMap::from([("kind".to_owned(), "agent".to_owned())]);
        let query = parse_catalog_query(&params).expect("query");
        let matches = filter_index(index.clone(), &query);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].id, "agent-helper");

        let params = HashMap::from([("q".to_owned(), "missing".to_owned())]);
        let query = parse_catalog_query(&params).expect("query");
        assert!(filter_index(index, &query).is_empty());
    }

    #[test]
    fn invalid_query_parameters_are_rejected() {
        for params in [
            HashMap::from([("limit".to_owned(), "0".to_owned())]),
            HashMap::from([("limit".to_owned(), "101".to_owned())]),
            HashMap::from([("offset".to_owned(), "-1".to_owned())]),
            HashMap::from([("kind".to_owned(), "plugin'".to_owned())]),
            HashMap::from([("kind".to_owned(), "mcp".to_owned())]),
            HashMap::from([("q".to_owned(), "<script>".to_owned())]),
            HashMap::from([("q".to_owned(), "x".repeat(MARKET_SEARCH_MAX_CHARS + 1))]),
        ] {
            assert!(parse_catalog_query(&params).is_err(), "params {params:?}");
        }
    }
}
