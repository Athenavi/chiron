//! 校验辅助：HTTP 方法、路由路径模板与重复注册检查。

use std::collections::BTreeMap;

use crate::ContractBundle;

/// 合法的 HTTP 方法（覆盖 `http-routes.json` 里出现的全部方法）。
const HTTP_METHODS: [&str; 9] = [
    "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "CONNECT", "OPTIONS", "TRACE",
];

/// 判断 `method` 是否为合法 HTTP 方法（不区分大小写）。
pub fn is_valid_http_method(method: &str) -> bool {
    HTTP_METHODS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(method))
}

/// 校验 `method` 是合法 HTTP 方法；错误信息带上原始取值。
pub fn validate_method(method: &str) -> Result<(), String> {
    if is_valid_http_method(method) {
        Ok(())
    } else {
        Err(format!("invalid http method {method:?}"))
    }
}

/// 去掉路径末尾的 `/`；根路径保持为 `/`。
pub fn normalize_route_path(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() { "/" } else { trimmed }
}

/// 校验路由路径模板，规则对齐 `contracts/http-routes.json` 的真实形状：
///
/// - 非空且以 `/` 开头；
/// - 不含空白、`?`、`#`、`\`；
/// - 不允许空段（`//`），但允许尾部 `/`（例如 `/docs/`、`/v1/skills/`、`/v1/device-browser/`）；
/// - `{param}`：花括号成对、内容非空、不嵌套；`{path...}` 这类 Go 通配同样接受；
/// - `:param`：整段为 `:` 后跟字母、数字或下划线；
/// - `*`：单段通配；拒绝 `**`。
///
/// 前端模板里的 `${...}` 不在本函数的适用范围：那些字符串是提取产物（可能被截断），
/// 只做「以 `/` 开头 + 无空白」的最小格式校验。
pub fn validate_path_template(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Err("route path must not be empty".to_string());
    }
    if !path.starts_with('/') {
        return Err(format!("route path must start with '/': {path}"));
    }
    if path.chars().any(char::is_whitespace) {
        return Err(format!("route path must not contain whitespace: {path}"));
    }
    if let Some(found) = path.chars().find(|ch| matches!(*ch, '?' | '#' | '\\')) {
        return Err(format!("route path must not contain '{found}': {path}"));
    }
    if path[1..].contains("//") {
        return Err(format!(
            "route path must not contain empty segments: {path}"
        ));
    }
    for segment in path.split('/').filter(|seg| !seg.is_empty()) {
        validate_segment(segment, path)?;
    }
    Ok(())
}

/// 校验单个路径段（参数、通配与字面量）。
fn validate_segment(segment: &str, path: &str) -> Result<(), String> {
    let mut depth = 0usize;
    let mut name_len = 0usize;
    for ch in segment.chars() {
        match ch {
            '{' => {
                if depth > 0 {
                    return Err(format!("nested '{{' in route path: {path}"));
                }
                depth = 1;
                name_len = 0;
            }
            '}' => {
                if depth == 0 {
                    return Err(format!("unmatched '}}' in route path: {path}"));
                }
                if name_len == 0 {
                    return Err(format!("empty parameter '{{}}' in route path: {path}"));
                }
                depth = 0;
            }
            _ if depth > 0 => name_len += 1,
            _ => {}
        }
    }
    if depth != 0 {
        return Err(format!("unclosed '{{' in route path: {path}"));
    }
    if let Some(rest) = segment.strip_prefix(':') {
        if rest.is_empty() {
            return Err(format!("empty ':param' in route path: {path}"));
        }
        let mut chars = rest.chars();
        let starts_valid = chars
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_');
        if !starts_valid || !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
            return Err(format!("invalid ':param' name in route path: {path}"));
        }
    }
    if segment.contains("**") {
        return Err(format!("invalid wildcard in route path: {path}"));
    }
    Ok(())
}

impl ContractBundle {
    /// 重复注册的 `(method, path)` 组合，按 `path`、`method` 排序。
    ///
    /// `http-routes.json` 里同一路径会登记两次：一次是 `admin.go` 的旧 `mount` 写法
    /// （`mount: "/v1/admin"` + `source_path: "/api-keys"`），一次是 `routes_*.go` 的显式
    /// `HandleFunc`。这些重复是**数据现状**，因此不计入
    /// [`ContractBundle::validate`]（否则既有契约测试会红），由本方法与
    /// [`ContractBundle::validate_route_uniqueness`] 单独暴露。
    pub fn duplicate_routes(&self) -> Vec<(String, String)> {
        let mut counts: BTreeMap<(String, String), usize> = BTreeMap::new();
        for route in &self.http_routes {
            *counts
                .entry((route.path.clone(), route.method.clone()))
                .or_insert(0) += 1;
        }
        counts
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|((path, method), _)| (method, path))
            .collect()
    }

    /// 严格版唯一性校验：存在重复 `(method, path)` 即报错。
    pub fn validate_route_uniqueness(&self) -> Result<(), String> {
        let duplicates = self.duplicate_routes();
        if duplicates.is_empty() {
            return Ok(());
        }
        let sample: Vec<String> = duplicates
            .iter()
            .take(3)
            .map(|(method, path)| format!("{method} {path}"))
            .collect();
        Err(format!(
            "{} duplicated (method, path) registrations, e.g. {}",
            duplicates.len(),
            sample.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_method_validation() {
        for method in ["GET", "post", "Patch", "DELETE", "OPTIONS"] {
            assert!(is_valid_http_method(method), "{method}");
            assert!(validate_method(method).is_ok(), "{method}");
        }
        for method in ["", "GET ", "FETCH", "PURGE"] {
            assert!(!is_valid_http_method(method), "{method:?}");
            assert!(validate_method(method).is_err(), "{method:?}");
        }
    }

    #[test]
    fn path_template_accepts_contract_shapes() {
        for path in [
            "/",
            "/docs/",
            "/v1/media/s/{assetID}",
            "/v1/kb/{id}/stats",
            "/v1/kb/{id}/documents/{doc_id}/preview",
            "/v1/skills/",
            "/v1/device-browser/",
            "/v1/admin/audit-logs/export.csv",
            "/v1/users/:id",
            "/v1/files/*",
            "/v1/kb/{path...}",
        ] {
            validate_path_template(path).unwrap_or_else(|err| panic!("{path}: {err}"));
        }
    }

    #[test]
    fn path_template_rejects_malformed_shapes() {
        for path in [
            "",
            "v1/kb",
            "/v1/kb /stats",
            "/v1/kb/{id",
            "/v1/kb/id}",
            "/v1/kb/{}",
            "/v1/kb//stats",
            "/v1/kb?x=1",
            "/v1/users/:",
            "/v1/users/:1d",
            "/v1/files/**",
        ] {
            assert!(validate_path_template(path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn every_contract_route_path_is_a_valid_template() {
        let bundle = ContractBundle::load().expect("contracts parse");
        for route in &bundle.http_routes {
            assert!(
                is_valid_http_method(&route.method),
                "invalid method {} on {}",
                route.method,
                route.path
            );
            validate_path_template(&route.path)
                .unwrap_or_else(|err| panic!("route path rejects template: {err}"));
        }
    }

    #[test]
    fn route_uniqueness_reports_legacy_dual_registrations() {
        let bundle = ContractBundle::load().expect("contracts parse");
        let duplicates = bundle.duplicate_routes();
        assert!(!duplicates.is_empty(), "legacy mount + explicit path");
        let api_keys = ("GET".to_string(), "/v1/admin/api-keys".to_string());
        assert!(duplicates.contains(&api_keys), "{duplicates:?}");
        let add_api_keys = ("POST".to_string(), "/v1/admin/api-keys".to_string());
        assert!(duplicates.contains(&add_api_keys), "{duplicates:?}");
        let err = bundle
            .validate_route_uniqueness()
            .expect_err("duplicates must be reported");
        assert!(err.contains("/v1/admin/api-keys"), "{err}");
    }
}
