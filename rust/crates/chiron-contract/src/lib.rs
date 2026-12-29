//! Chiron 前端 / 网关 / 桌面壳共享契约的嵌入式索引与校验。
//!
//! 本 crate 用 `include_str!` 把 `contracts/*.json` 编进二进制，在此之上提供：
//!
//! - [`ContractBundle::load`] 解析 5 份契约（`contract-index.json`、`http-routes.json`、
//!   `desktop-ipc.json`、`frontend-api-paths.json`、`sse-families.json`）；
//! - [`ContractBundle::validate`] 做一致性校验（索引计数、路径格式、SSE 版本与 7 族）；
//! - 路由索引查询：[`ContractBundle::routes`]、[`ContractBundle::find_route`]、
//!   [`ContractBundle::routes_under`]、[`ContractBundle::routes_count`]、
//!   [`ContractBundle::v1_routes_count`]；
//! - 前端路径与路由的一致性：[`ContractBundle::unmatched_frontend_paths`]；
//! - desktop IPC 频道查询：[`ContractBundle::desktop_channels`]、
//!   [`ContractBundle::unmapped_desktop_channels`]、[`ContractBundle::find_desktop_channel`]；
//! - 共享 DTO：[`AuthSessionRequest`]、[`AuthSessionResponse`]、[`AuthUser`]、
//!   [`SessionSummary`]、[`SessionListResponse`]、[`CreateSessionRequest`]；
//! - 校验辅助：[`validate_path_template`]、[`is_valid_http_method`]、
//!   [`normalize_route_path`]，以及重复注册查询 [`ContractBundle::duplicate_routes`]。
//!
//! 查询都在内嵌数组上线性扫描（几百条、每条比较几段字符串），因此 [`ContractBundle`]
//! 不额外保存索引结构。

mod desktop;
mod dto;
mod routes;
mod validate;

use serde::Deserialize;
use std::collections::BTreeMap;

pub use dto::{
    AUTH_MODE_LOCAL, AUTH_MODE_PASSWORD, AuthSessionRequest, AuthSessionResponse, AuthUser,
    CreateSessionRequest, SessionListResponse, SessionSummary,
};
pub use routes::frontend_path_matches_route;
pub use validate::{
    is_valid_http_method, normalize_route_path, validate_method, validate_path_template,
};

/// `http-routes.json` 原文。
pub const HTTP_ROUTES_JSON: &str = include_str!("../../../../contracts/http-routes.json");
/// `desktop-ipc.json` 原文。
pub const DESKTOP_IPC_JSON: &str = include_str!("../../../../contracts/desktop-ipc.json");
/// `frontend-api-paths.json` 原文。
pub const FRONTEND_API_PATHS_JSON: &str =
    include_str!("../../../../contracts/frontend-api-paths.json");
/// `sse-families.json` 原文。
pub const SSE_FAMILIES_JSON: &str = include_str!("../../../../contracts/sse-families.json");
/// `contract-index.json` 原文。
pub const CONTRACT_INDEX_JSON: &str = include_str!("../../../../contracts/contract-index.json");

/// `http-routes.json` 的路由条目总数（等于 `contract-index.json` 的 `http_routes`）。
pub const EXPECTED_ROUTE_COUNT: usize = 496;
/// 其中 `path` 以 `/v1` 开头的条目数。
///
/// 实测契约里是 486 条（496 − 10）：非 `/v1` 的是 9 条根级路由（`/health`、`/ready`、
/// `/metrics`、`/docs/`、`/events`、`/search`、`/submit`、`/cancel`、`/media/s/{assetID}`）
/// 与 `/ws/device-fs`。任务书里的 475 与真实数据不符，这里以真实数据为准。
pub const EXPECTED_V1_ROUTE_COUNT: usize = 486;
/// `frontend-api-paths.json` 的前端路径总数。
pub const EXPECTED_FRONTEND_API_PATH_COUNT: usize = 192;
/// 前端路径中无法在 `http-routes.json` 找到对应路由的条数（见
/// [`ContractBundle::unmatched_frontend_paths`]）。
///
/// 现有差异全部来自两类原因：提取时模板字符串被截断（`/v1/xxx/${encodeURIComponent`），
/// 或该路径只由旧 `ent` 后端 / 前端自身提供。
pub const EXPECTED_UNMATCHED_FRONTEND_PATH_COUNT: usize = 29;
/// `desktop-ipc.json` 的 desktop 频道总数。
pub const EXPECTED_DESKTOP_CHANNEL_COUNT: usize = 54;
/// desktop 频道中未映射到 preload 方法名（`method: null`）的条数。
pub const EXPECTED_UNMAPPED_DESKTOP_CHANNEL_COUNT: usize = 23;

const SSE_FAMILY_NAMES: [&str; 7] = [
    "checkpoint",
    "error",
    "mcp",
    "queue",
    "run_event",
    "terminal",
    "tool_approval",
];

/// `http-routes.json` 里的一条路由；字段与 JSON 一一对应。
#[derive(Debug, Clone, Deserialize)]
pub struct HttpRoute {
    /// 定义该路由的 Go 源文件名（如 `routes_admin.go`）。
    pub file: String,
    /// 提取到的 handler 表达式（截断的 Go 源码片段，仅作参考，不参与校验）。
    pub handler: String,
    /// 该路由在 `file` 中的行号。
    pub line: u32,
    /// HTTP 方法（大写）。
    pub method: String,
    /// 旧式 `mux.Handle(path, ...)` 的挂载前缀；显式注册时为空串。
    pub mount: String,
    /// 完整路由路径模板（`/v1/...` 或根级路径）。
    pub path: String,
    /// 相对于 `mount` 的路径片段；显式注册时与 `path` 相同。
    pub source_path: String,
}

/// 路由条目别名，语义上等同 [`HttpRoute`]。
pub type RouteEntry = HttpRoute;

/// `desktop-ipc.json` 里的一条 preload 频道记录。
#[derive(Debug, Clone, Deserialize)]
pub struct DesktopIpc {
    /// preload 暴露的调用方式（`"invoke"`）或 `null`。
    pub call: Option<String>,
    /// IPC 频道名，均以 `desktop:` 开头。
    pub channel: String,
    /// 映射到的 preload 方法名；未暴露独立方法时为 `null`。
    pub method: Option<String>,
}

/// `contract-index.json`：各契约的条目计数与生成信息。
#[derive(Debug, Clone, Deserialize)]
pub struct ContractIndex {
    /// `http_routes` / `desktop_ipc` / `frontend_api_paths` / `sse_families` 的期望条数。
    pub counts: BTreeMap<String, usize>,
    /// 生成脚本（当前为 `scripts/extract_contracts.py`）。
    pub generated_by: String,
    /// 各契约对应的源文件 glob。
    pub sources: BTreeMap<String, String>,
}

/// `sse-families.json`：SSE 契约版本与 7 个家族的定义。
#[derive(Debug, Clone, Deserialize)]
pub struct SseFamilies {
    /// 契约标识（`chiron.contract`）。
    pub contract: String,
    /// 家族名到家族定义的映射（`description` / `fields` / `rules`）。
    pub families: BTreeMap<String, serde_json::Value>,
    /// SSE 契约版本，当前只支持 2。
    pub version: u32,
}

/// 5 份内嵌契约的完整视图。
#[derive(Debug, Clone)]
pub struct ContractBundle {
    /// `contract-index.json`。
    pub index: ContractIndex,
    /// `http-routes.json`；查询请用 [`ContractBundle::routes`] 等路由索引方法。
    pub http_routes: Vec<HttpRoute>,
    /// `desktop-ipc.json`；查询请用 [`ContractBundle::desktop_channels`] 等方法。
    pub desktop_ipc: Vec<DesktopIpc>,
    /// `frontend-api-paths.json`：前端 API 路径模板（字符串数组，不区分 method）。
    pub frontend_api_paths: Vec<String>,
    /// `sse-families.json`。
    pub sse_families: SseFamilies,
}

impl ContractBundle {
    /// 解析 5 份内嵌契约（只解析，不校验；校验用 [`ContractBundle::validate`]）。
    pub fn load() -> Result<Self, String> {
        Ok(Self {
            index: parse(CONTRACT_INDEX_JSON, "contract-index.json")?,
            http_routes: parse(HTTP_ROUTES_JSON, "http-routes.json")?,
            desktop_ipc: parse(DESKTOP_IPC_JSON, "desktop-ipc.json")?,
            frontend_api_paths: parse(FRONTEND_API_PATHS_JSON, "frontend-api-paths.json")?,
            sse_families: parse(SSE_FAMILIES_JSON, "sse-families.json")?,
        })
    }

    /// 校验契约的基本一致性。
    ///
    /// 检查项：索引计数与实际条数一致；路由方法合法、路径是合法模板；desktop 频道非空
    /// 且以 `desktop:` 开头、已映射的方法名非空；前端路径以 `/` 开头且不含空白、计数非零；
    /// SSE 版本为 2 且 7 个家族齐全。
    ///
    /// 有意**不**在这里报错的两种情况（均为 `contracts/*.json` 的现状，需要单独查询）：
    ///
    /// - 同一 `(method, path)` 被重复登记（旧 `mount` + 显式 `HandleFunc`），见
    ///   [`ContractBundle::duplicate_routes`] 与 [`ContractBundle::validate_route_uniqueness`]；
    /// - 前端路径在 `http-routes.json` 里找不到对应路由，见
    ///   [`ContractBundle::unmatched_frontend_paths`]。
    pub fn validate(&self) -> Result<(), String> {
        for (key, actual) in [
            ("http_routes", self.http_routes.len()),
            ("desktop_ipc", self.desktop_ipc.len()),
            ("frontend_api_paths", self.frontend_api_paths.len()),
            ("sse_families", self.sse_families.families.len()),
        ] {
            match self.index.counts.get(key) {
                Some(expected) if *expected == actual => {}
                Some(expected) => {
                    return Err(format!("{key}: index says {expected}, actual {actual}"));
                }
                None => return Err(format!("contract-index.json missing count {key}")),
            }
        }

        for route in &self.http_routes {
            if !route.path.starts_with('/') {
                return Err(format!("route path must start with '/': {}", route.path));
            }
            if route.method.is_empty() || route.handler.is_empty() {
                return Err(format!("route is missing method/handler: {}", route.path));
            }
            validate_method(&route.method).map_err(|err| format!("{err}: {}", route.path))?;
            validate_path_template(&route.path)?;
        }
        for ipc in &self.desktop_ipc {
            if ipc.channel.is_empty() {
                return Err("desktop ipc channel must not be empty".into());
            }
            if !ipc.channel.starts_with("desktop:") {
                return Err(format!(
                    "desktop ipc channel must start with 'desktop:': {}",
                    ipc.channel
                ));
            }
            if let Some(method) = &ipc.method
                && method.is_empty()
            {
                return Err(format!(
                    "desktop ipc method must not be empty: {}",
                    ipc.channel
                ));
            }
        }
        if self.frontend_api_paths.is_empty() {
            return Err("frontend-api-paths.json must not be empty".into());
        }
        for path in &self.frontend_api_paths {
            if !path.starts_with('/') {
                return Err(format!("frontend api path must start with '/': {path}"));
            }
            if path.chars().any(char::is_whitespace) {
                return Err(format!(
                    "frontend api path must not contain whitespace: {path}"
                ));
            }
        }
        if self.sse_families.version != 2 {
            return Err(format!(
                "unsupported sse contract version {}",
                self.sse_families.version
            ));
        }
        for name in SSE_FAMILY_NAMES {
            if !self.sse_families.families.contains_key(name) {
                return Err(format!("sse-families.json missing family {name}"));
            }
        }
        Ok(())
    }
}

fn parse<T: for<'de> Deserialize<'de>>(raw: &str, name: &str) -> Result<T, String> {
    serde_json::from_str(raw).map_err(|err| format!("{name}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_loads_and_matches_index() {
        let bundle = ContractBundle::load().expect("contracts parse");
        bundle.validate().expect("contracts validate");
        assert_eq!(bundle.sse_families.contract, "chiron.contract");
        assert!(!bundle.http_routes.is_empty());
        assert!(!bundle.desktop_ipc.is_empty());
        assert!(!bundle.frontend_api_paths.is_empty());
    }

    #[test]
    fn route_surface_is_v1_dominant() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let v1 = bundle
            .http_routes
            .iter()
            .filter(|route| route.path.starts_with("/v1"))
            .count();
        assert!(v1 * 10 >= bundle.http_routes.len() * 9, "v1 routes: {v1}");
    }

    #[test]
    fn named_count_constants_match_contracts() {
        let bundle = ContractBundle::load().expect("contracts parse");
        assert_eq!(bundle.routes_count(), EXPECTED_ROUTE_COUNT);
        assert_eq!(bundle.v1_routes_count(), EXPECTED_V1_ROUTE_COUNT);
        assert_eq!(
            bundle.frontend_api_paths.len(),
            EXPECTED_FRONTEND_API_PATH_COUNT
        );
        assert_eq!(
            bundle.desktop_channels().len(),
            EXPECTED_DESKTOP_CHANNEL_COUNT
        );
        assert_eq!(
            bundle.unmapped_desktop_channels().len(),
            EXPECTED_UNMAPPED_DESKTOP_CHANNEL_COUNT
        );
        assert_eq!(
            bundle.unmatched_frontend_paths().len(),
            EXPECTED_UNMATCHED_FRONTEND_PATH_COUNT
        );
    }
}
