//! DTOs for the deployment-configured local Market catalog (`/v1/market`).
//!
//! The gateway reads a strictly validated local JSON index chosen by the deployment
//! (`CHIRON_GATEWAY_MARKET_INDEX`). Clients cannot choose a path or fetch a remote index.
//! Catalog entries are untrusted display text: the native/wasm transports never execute
//! `instructions`; the only write path is installing a verified pure-data skill into the
//! signed-in user's existing Skills store (starting disabled).
//!
//! Limits mirror the gateway. The server remains the authority and rejects invalid queries,
//! malformed indexes, and un-installable entries.

use serde::{Deserialize, Serialize};

/// Default page size accepted by the catalog endpoint.
pub const MARKET_DEFAULT_PAGE_LIMIT: u32 = 20;
/// Maximum page size accepted by the catalog endpoint.
pub const MARKET_PAGE_MAX_LIMIT: u32 = 100;
/// Maximum character length of a keyword query.
pub const MARKET_SEARCH_MAX_CHARS: usize = 200;
/// Maximum character length of an entry id.
pub const MARKET_ID_MAX_CHARS: usize = 64;
/// Maximum character length of an entry name.
pub const MARKET_NAME_MAX_CHARS: usize = 64;
/// Maximum character length of an entry description.
pub const MARKET_DESCRIPTION_MAX_CHARS: usize = 280;
/// Maximum character length of an entry version string.
pub const MARKET_VERSION_MAX_CHARS: usize = 32;
/// Maximum number of tags on an entry.
pub const MARKET_TAGS_MAX_COUNT: usize = 8;
/// Maximum character length of one tag.
pub const MARKET_TAG_MAX_CHARS: usize = 32;
/// Maximum UTF-8 byte length of a skill's instructions.
pub const MARKET_INSTRUCTIONS_MAX_BYTES: usize = 16 * 1024;
/// Prefix of a verified instruction checksum.
pub const MARKET_CHECKSUM_PREFIX: &str = "sha256:";
/// Length of the lowercase hexadecimal checksum after the prefix.
pub const MARKET_CHECKSUM_HEX_CHARS: usize = 64;

/// Entry kind from the local index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarketKind {
    /// Pure-data instruction skill; the only kind that can be installed in this slice.
    Skill,
    /// Agent Profile metadata; installation is not implemented.
    Agent,
    /// Plugin metadata; installation is not implemented and no code is executed.
    Plugin,
}

impl MarketKind {
    /// All kinds in display order.
    pub const ALL: [MarketKind; 3] = [Self::Skill, Self::Agent, Self::Plugin];

    /// Stable wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Agent => "agent",
            Self::Plugin => "plugin",
        }
    }
}

/// One safe catalog entry from `GET /v1/market/catalog`.
///
/// `instructions` is untrusted text and is only displayed. The local index path and raw
/// index JSON are never part of this DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MarketEntry {
    /// Stable entry id (one path segment for the install request).
    pub id: String,
    /// Display name.
    pub name: String,
    /// Description.
    #[serde(default)]
    pub description: String,
    /// Deployment-provided version string.
    pub version: String,
    /// Entry kind.
    pub kind: MarketKind,
    /// Tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional pure-data skill instructions.
    #[serde(default)]
    pub instructions: Option<String>,
    /// Optional `sha256:` checksum of the instructions.
    #[serde(default)]
    pub checksum: Option<String>,
    /// Whether the gateway accepts a real install request for this entry.
    #[serde(default)]
    pub installable: bool,
}

/// One page of the local catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MarketPage {
    /// Entries on this page in index order.
    #[serde(default)]
    pub items: Vec<MarketEntry>,
    /// Total matching entries under the current filter.
    #[serde(default)]
    pub total: u64,
    /// Requested page size.
    #[serde(default)]
    pub limit: u32,
    /// Requested offset.
    #[serde(default)]
    pub offset: u32,
}

impl MarketPage {
    /// Whether another page exists after this page.
    pub fn has_more(&self) -> bool {
        !self.items.is_empty() && u64::from(self.offset) + (self.items.len() as u64) < self.total
    }
}

/// Query for `GET /v1/market/catalog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketQuery {
    /// Keyword filter; `None` or blank means no filter.
    pub search: Option<String>,
    /// Restrict to one kind.
    pub kind: Option<MarketKind>,
    /// Page size (1..=100).
    pub limit: u32,
    /// Offset into matching entries.
    pub offset: u32,
}

impl Default for MarketQuery {
    fn default() -> Self {
        Self {
            search: None,
            kind: None,
            limit: MARKET_DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

impl MarketQuery {
    /// An unfiltered catalog query with the default page size.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the keyword filter.
    pub fn with_search(mut self, search: impl Into<String>) -> Self {
        self.search = Some(search.into());
        self
    }

    /// Restrict the result to one kind.
    pub fn with_kind(mut self, kind: MarketKind) -> Self {
        self.kind = Some(kind);
        self
    }

    /// Set the page size and offset.
    pub fn with_pagination(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }
}
