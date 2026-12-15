use serde::Deserialize;
use std::collections::BTreeMap;

pub const HTTP_ROUTES_JSON: &str = include_str!("../../../../contracts/http-routes.json");
pub const DESKTOP_IPC_JSON: &str = include_str!("../../../../contracts/desktop-ipc.json");
pub const FRONTEND_API_PATHS_JSON: &str =
    include_str!("../../../../contracts/frontend-api-paths.json");
pub const SSE_FAMILIES_JSON: &str = include_str!("../../../../contracts/sse-families.json");
pub const CONTRACT_INDEX_JSON: &str = include_str!("../../../../contracts/contract-index.json");

const SSE_FAMILY_NAMES: [&str; 7] = [
    "checkpoint",
    "error",
    "mcp",
    "queue",
    "run_event",
    "terminal",
    "tool_approval",
];

#[derive(Debug, Clone, Deserialize)]
pub struct HttpRoute {
    pub file: String,
    pub handler: String,
    pub line: u32,
    pub method: String,
    pub mount: String,
    pub path: String,
    pub source_path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DesktopIpc {
    pub call: Option<String>,
    pub channel: String,
    pub method: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ContractIndex {
    pub counts: BTreeMap<String, usize>,
    pub generated_by: String,
    pub sources: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SseFamilies {
    pub contract: String,
    pub families: BTreeMap<String, serde_json::Value>,
    pub version: u32,
}

#[derive(Debug, Clone)]
pub struct ContractBundle {
    pub index: ContractIndex,
    pub http_routes: Vec<HttpRoute>,
    pub desktop_ipc: Vec<DesktopIpc>,
    pub frontend_api_paths: Vec<String>,
    pub sse_families: SseFamilies,
}

impl ContractBundle {
    pub fn load() -> Result<Self, String> {
        Ok(Self {
            index: parse(CONTRACT_INDEX_JSON, "contract-index.json")?,
            http_routes: parse(HTTP_ROUTES_JSON, "http-routes.json")?,
            desktop_ipc: parse(DESKTOP_IPC_JSON, "desktop-ipc.json")?,
            frontend_api_paths: parse(FRONTEND_API_PATHS_JSON, "frontend-api-paths.json")?,
            sse_families: parse(SSE_FAMILIES_JSON, "sse-families.json")?,
        })
    }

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
        }
        for ipc in &self.desktop_ipc {
            if ipc.channel.is_empty() {
                return Err("desktop ipc channel must not be empty".into());
            }
        }
        for path in &self.frontend_api_paths {
            if !path.starts_with('/') {
                return Err(format!("frontend api path must start with '/': {path}"));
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
}
