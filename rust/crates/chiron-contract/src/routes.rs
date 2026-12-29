//! HTTP 路由索引：在 `contracts/http-routes.json` 之上提供查询。
//!
//! 496 条路由全部编译进二进制，查询用线性扫描即可（每条只比较几段字符串），
//! 因此 [`ContractBundle`] 不额外保存索引结构。

use crate::validate::normalize_route_path;
use crate::{ContractBundle, RouteEntry};

/// 按 `/` 切出非空路径段；尾部 `/` 不产生空段。
fn split_segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|seg| !seg.is_empty()).collect()
}

/// 段是否为通配（`*` 或任意位置的 `...`）。
fn is_wildcard_segment(segment: &str) -> bool {
    segment == "*" || segment == "..." || segment.ends_with("...")
}

/// 段是否为路径参数（`{param}`、`{path...}`、`:param` 或在段内混排的花括号）。
fn is_param_segment(segment: &str) -> bool {
    if segment.contains('{') && segment.contains('}') {
        return true;
    }
    segment
        .strip_prefix(':')
        .is_some_and(|rest| !rest.is_empty())
}

/// 具体请求路径 `concrete` 被模板 `route` 匹配时返回模板的字面量段数。
///
/// 字面量段数用作「更具体」的打分：`/v1/kb/settings` 命中 `/v1/kb/settings`（3）
/// 而不是 `/v1/kb/{id}`（2）。`None` 表示不匹配。
fn template_specificity(route: &str, concrete: &str) -> Option<usize> {
    let template = split_segments(route);
    let actual = split_segments(concrete);
    let mut literals = 0usize;
    for (index, segment) in template.iter().enumerate() {
        if is_wildcard_segment(segment) {
            return Some(literals);
        }
        let current = *actual.get(index)?;
        if is_param_segment(segment) {
            continue;
        }
        if *segment != current {
            return None;
        }
        literals += 1;
    }
    (actual.len() == template.len()).then_some(literals)
}

/// 判断前端 API 路径模板（可含 `${...}`、`{id}`、`:id` 与尾部 `...`）能否落到路由模板上。
///
/// 规则：
///
/// - 字面量段必须与路由段字面量相等；
/// - 路由参数段（`{id}` / `:id` / `*`）接受任意单段，因此前端的字面量 id
///   （`/v1/agents/a-1`）与前端的占位段（`/v1/agents/${id}`）都能落到 `/v1/agents/{id}`；
/// - 反过来不成立：前端占位段**不**匹配路由的字面量段。提取产物里被截断的
///   `/v1/agent/interactions/${encodeURIComponent` 因此不会误配到
///   `/v1/agent/interactions/stream`；
/// - 前端以 `...` 结尾时按前缀通配（`/v1/kb/...` 命中 `/v1/kb` 与 `/v1/kb/{id}/stats`）；
/// - 段数必须一致（除非任一侧出现通配）。
pub fn frontend_path_matches_route(frontend: &str, route: &str) -> bool {
    let template = split_segments(frontend);
    let candidate = split_segments(route);
    for (index, segment) in template.iter().enumerate() {
        if is_wildcard_segment(segment) {
            return candidate.len() >= index;
        }
        let Some(route_segment) = candidate.get(index) else {
            return false;
        };
        if is_wildcard_segment(route_segment) {
            return true;
        }
        if !is_param_segment(route_segment) && *segment != *route_segment {
            return false;
        }
    }
    candidate.len() == template.len()
}

impl ContractBundle {
    /// 全部路由条目，顺序与 `http-routes.json` 一致（按 `path`、`method` 排序）。
    pub fn routes(&self) -> &[RouteEntry] {
        &self.http_routes
    }

    /// 路由条目总数（含旧 `mount` + 显式注册造成的重复，见
    /// [`ContractBundle::duplicate_routes`]）。
    pub fn routes_count(&self) -> usize {
        self.http_routes.len()
    }

    /// `path` 以 `/v1` 开头的路由条目数（其余是 `/health` 等根级路由与 `/ws/device-fs`）。
    pub fn v1_routes_count(&self) -> usize {
        self.http_routes
            .iter()
            .filter(|route| route.path.starts_with("/v1"))
            .count()
    }

    /// 按方法与路径查找路由。
    ///
    /// - `method` 不区分大小写；
    /// - `path` 可以是模板本身，也可以是**具体路径**：`/v1/kb/kb_1/stats` 会落到
    ///   `/v1/kb/{id}/stats`；
    /// - 字面量精确命中优先；多个模板都能匹配时取字面量段最多的那条。
    pub fn find_route(&self, method: &str, path: &str) -> Option<&RouteEntry> {
        let wanted = normalize_route_path(path);
        let mut best: Option<(&RouteEntry, usize)> = None;
        for route in &self.http_routes {
            if !route.method.eq_ignore_ascii_case(method) {
                continue;
            }
            if normalize_route_path(&route.path) == wanted {
                return Some(route);
            }
            let Some(score) = template_specificity(&route.path, wanted) else {
                continue;
            };
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((route, score));
            }
        }
        best.map(|(route, _)| route)
    }

    /// 某个前缀下的全部路由。
    ///
    /// `prefix` 按段比较：`/v1/kb` 命中 `/v1/kb`、`/v1/kb/{id}`、`/v1/kb/{id}/stats`，
    /// 但不命中 `/v1/kb2`；`/` 返回全部路由。`prefix` 也可以是模板片段
    /// （`/v1/kb/{id}` 命中 `/v1/kb/{id}/stats`）。
    pub fn routes_under(&self, prefix: &str) -> Vec<&RouteEntry> {
        let prefix = normalize_route_path(prefix);
        if prefix == "/" {
            return self.http_routes.iter().collect();
        }
        self.http_routes
            .iter()
            .filter(|route| {
                let path = normalize_route_path(&route.path);
                path == prefix
                    || (path.starts_with(prefix) && path[prefix.len()..].starts_with('/'))
            })
            .collect()
    }

    /// 前端路径中无法在 `http-routes.json` 找到对应路由的条目（保持原顺序）。
    ///
    /// 前端条目是扁平字符串（不带 method），匹配按
    /// [`frontend_path_matches_route`] 进行。未命中通常有两类原因：提取产物被截断
    /// （`/v1/chat/sessions/${encodeURIComponent` 缺了 `/messages` 后缀），或者该路径
    /// 只有前端/旧 `ent` 后端提供（`/v1/ent/*`、`/v1/auth/email/*`、`/v1/market` 等）。
    /// `validate` 只做格式与计数非零校验，不因为未命中而报错。
    pub fn unmatched_frontend_paths(&self) -> Vec<String> {
        self.frontend_api_paths
            .iter()
            .filter(|path| {
                !self
                    .http_routes
                    .iter()
                    .any(|route| frontend_path_matches_route(path, &route.path))
            })
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        EXPECTED_FRONTEND_API_PATH_COUNT, EXPECTED_ROUTE_COUNT,
        EXPECTED_UNMATCHED_FRONTEND_PATH_COUNT, EXPECTED_V1_ROUTE_COUNT,
    };

    #[test]
    fn route_counts_match_named_constants() {
        let bundle = ContractBundle::load().expect("contracts parse");
        assert_eq!(bundle.routes_count(), EXPECTED_ROUTE_COUNT);
        assert_eq!(bundle.routes().len(), bundle.routes_count());
        assert_eq!(bundle.v1_routes_count(), EXPECTED_V1_ROUTE_COUNT);
        // 剩余 10 条是根级路由与 /ws/device-fs。
        assert_eq!(
            bundle.routes_count() - bundle.v1_routes_count(),
            EXPECTED_ROUTE_COUNT - EXPECTED_V1_ROUTE_COUNT
        );
        assert_eq!(
            bundle.frontend_api_paths.len(),
            EXPECTED_FRONTEND_API_PATH_COUNT
        );
    }

    #[test]
    fn find_route_matches_exact_and_concrete_paths() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let exact = bundle
            .find_route("GET", "/v1/admin/api-keys")
            .expect("GET /v1/admin/api-keys");
        assert_eq!(exact.path, "/v1/admin/api-keys");
        assert_eq!(exact.method, "GET");

        let templated = bundle
            .find_route("delete", "/v1/admin/api-keys/abc123")
            .expect("DELETE /v1/admin/api-keys/{id}");
        assert_eq!(templated.path, "/v1/admin/api-keys/{id}");
        assert_eq!(templated.method, "DELETE");

        let trailing = bundle
            .find_route("POST", "/v1/device-browser/")
            .expect("POST /v1/device-browser/");
        assert_eq!(trailing.path, "/v1/device-browser/");

        assert!(bundle.find_route("TRACE", "/v1/admin/api-keys").is_none());
        assert!(bundle.find_route("GET", "/v1/does-not-exist").is_none());
    }

    #[test]
    fn find_route_prefers_literal_path_over_template() {
        let bundle = ContractBundle::load().expect("contracts parse");
        // `/v1/skills/{name}` 能吃掉 `/v1/skills/discover`，但必须命中字面量那条。
        let literal = bundle
            .routes()
            .iter()
            .find(|route| route.path == "/v1/skills/discover")
            .expect("literal /v1/skills/discover route");
        let found = bundle
            .find_route(&literal.method, "/v1/skills/discover")
            .expect("route");
        assert_eq!(found.path, "/v1/skills/discover");
    }

    #[test]
    fn routes_under_prefix_is_segment_aware() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let under = bundle.routes_under("/v1/kb");
        assert!(!under.is_empty());
        assert!(
            under
                .iter()
                .all(|route| route.path == "/v1/kb" || route.path.starts_with("/v1/kb/"))
        );
        assert_eq!(bundle.routes_under("/v1/kb/").len(), under.len());
        assert!(bundle.routes_under("/v1/does-not-exist").is_empty());
        assert_eq!(bundle.routes_under("/").len(), bundle.routes_count());
        // `/v1/kb` 不应吃掉 `/v1/kb2` 这类同前缀但不同段的路径。
        assert!(
            !bundle
                .routes_under("/v1/k")
                .iter()
                .any(|route| route.path == "/v1/kb")
        );
    }

    #[test]
    fn unmatched_frontend_paths_match_known_count() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let unmatched = bundle.unmatched_frontend_paths();
        assert_eq!(
            unmatched.len(),
            EXPECTED_UNMATCHED_FRONTEND_PATH_COUNT,
            "unmatched frontend paths: {unmatched:?}"
        );
        for path in [
            "/v1/market",
            "/v1/memory",
            "/v1/memory/purge",
            "/v1/ent/sso/providers",
            "/v1/auth/captcha/config",
            "/v1/admin/backup",
            "/v1/agent/interactions/${encodeURIComponent",
        ] {
            assert!(
                unmatched.iter().any(|entry| entry == path),
                "expected {path} to be unmatched: {unmatched:?}"
            );
        }
        let matched = bundle.frontend_api_paths.len() - unmatched.len();
        assert_eq!(
            matched,
            EXPECTED_FRONTEND_API_PATH_COUNT - EXPECTED_UNMATCHED_FRONTEND_PATH_COUNT
        );
    }

    #[test]
    fn frontend_path_matching_handles_wildcards_and_params() {
        assert!(frontend_path_matches_route("/v1/kb/...", "/v1/kb"));
        assert!(frontend_path_matches_route(
            "/v1/kb/...",
            "/v1/kb/{id}/stats"
        ));
        assert!(frontend_path_matches_route(
            "/v1/agents/a-1/run",
            "/v1/agents/{id}/run"
        ));
        assert!(frontend_path_matches_route(
            "/v1/admin/users/${encodeURIComponent",
            "/v1/admin/users/{id}"
        ));
        assert!(frontend_path_matches_route(
            "/v1/kb/{id}/stats",
            "/v1/kb/{id}/stats"
        ));
        assert!(!frontend_path_matches_route(
            "/v1/agent/interactions/${encodeURIComponent",
            "/v1/agent/interactions/stream"
        ));
        assert!(!frontend_path_matches_route(
            "/v1/kb/${id}",
            "/v1/kb/{id}/stats"
        ));
    }
}
