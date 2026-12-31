//! P0-0 parity 台账回归测试。
//!
//! 这里直接读取仓库内冻结的 JSON 台账（不写文件、不联网），验证：
//! - 四份台账可加载，冻结计数精确；
//! - 台账 id 集合与源契约/冻结源完全一致（无缺失、无孤儿、无重复）；
//! - 只允许 done/partial/retired/pending 四态；
//! - done/partial 必须带真实存在的实现与验收测试文件。

use chiron_contract::ContractBundle;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const HTTP_LEDGER: &str = include_str!("../../../../contracts/parity/http-routes.json");
const IPC_LEDGER: &str = include_str!("../../../../contracts/parity/desktop-ipc.json");
const TOOLS_LEDGER: &str = include_str!("../../../../contracts/parity/tools.json");
const PAGES_LEDGER: &str = include_str!("../../../../contracts/parity/pages.json");
const TOOLS_SOURCE: &str = include_str!("../../../../contracts/parity/sources/tools.json");
const PAGES_SOURCE: &str = include_str!("../../../../contracts/parity/sources/pages.json");

const STATUSES: [&str; 4] = ["done", "partial", "retired", "pending"];
const WORK_PACKAGES: [&str; 8] = ["P0-1", "P0-2", "P0-3", "P0-4", "P0-5A", "P0-5B", "P1", "P2"];

fn load(text: &str, name: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{name} must be valid JSON: {error}"))
}

fn items<'a>(doc: &'a Value, name: &str) -> &'a Vec<Value> {
    doc["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{name}: items must be an array"))
}

fn ids(doc: &Value, name: &str) -> BTreeSet<String> {
    items(doc, name)
        .iter()
        .map(|item| {
            item["id"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: item id must be a string"))
                .to_owned()
        })
        .collect()
}

fn repo_root() -> PathBuf {
    // crates/chiron-contract -> rust -> repository root
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn legacy_rows(doc: &Value) -> Vec<&Value> {
    items(doc, "http ledger")
        .iter()
        .map(|item| &item["legacy"])
        .collect()
}

#[test]
fn ledgers_load_and_frozen_counts_are_exact() {
    let http = load(HTTP_LEDGER, "http ledger");
    let ipc = load(IPC_LEDGER, "ipc ledger");
    let tools = load(TOOLS_LEDGER, "tools ledger");
    let pages = load(PAGES_LEDGER, "pages ledger");

    // 522 source rows; 515 unique legacy registrations; 447 unique resolved URLs.
    assert_eq!(items(&http, "http ledger").len(), 522);
    assert_eq!(http["counts"]["items"].as_u64(), Some(522));
    assert_eq!(http["counts"]["unique_method_path"].as_u64(), Some(515));
    assert_eq!(http["counts"]["unique_url_endpoints"].as_u64(), Some(447));
    assert_eq!(
        http["counts"]["duplicate_url_endpoint_pairs"].as_u64(),
        Some(75)
    );

    let mut registrations = BTreeSet::new();
    let mut urls = BTreeSet::new();
    for legacy in legacy_rows(&http) {
        registrations.insert((
            legacy["method"].as_str().unwrap().to_owned(),
            legacy["mount"].as_str().unwrap().to_owned(),
            legacy["path"].as_str().unwrap().to_owned(),
        ));
        urls.insert((
            legacy["method"].as_str().unwrap().to_owned(),
            legacy["path"].as_str().unwrap().to_owned(),
        ));
    }
    assert_eq!(registrations.len(), 515);
    assert_eq!(urls.len(), 447);

    assert_eq!(items(&ipc, "ipc ledger").len(), 65);
    assert_eq!(ipc["counts"]["items"].as_u64(), Some(65));

    assert_eq!(items(&tools, "tools ledger").len(), 74);
    assert_eq!(tools["counts"]["items"].as_u64(), Some(74));
    assert_eq!(tools["counts"]["groups"].as_u64(), Some(18));

    assert_eq!(items(&pages, "pages ledger").len(), 38);
    assert_eq!(pages["counts"]["items"].as_u64(), Some(38));
    assert_eq!(pages["counts"]["top_level_views"].as_u64(), Some(25));
    assert_eq!(pages["counts"]["admin_named_routes"].as_u64(), Some(13));

    for (name, doc, expected_items) in [
        ("http ledger", &http, 522usize),
        ("ipc ledger", &ipc, 65),
        ("tools ledger", &tools, 74),
        ("pages ledger", &pages, 38),
    ] {
        let statuses = &doc["counts"]["by_status"];
        for status in STATUSES {
            assert!(
                statuses[status].is_u64(),
                "{name}: counts.by_status.{status} must be a number"
            );
        }
        let sum: u64 = STATUSES
            .iter()
            .map(|status| statuses[status].as_u64().unwrap())
            .sum();
        assert_eq!(sum as usize, expected_items, "{name}: status sum");
        let work_packages = &doc["counts"]["by_work_package"];
        let wp_sum: u64 = WORK_PACKAGES
            .iter()
            .map(|wp| work_packages[wp].as_u64().unwrap())
            .sum();
        assert_eq!(wp_sum as usize, expected_items, "{name}: work-package sum");
    }
}

#[test]
fn http_ledger_matches_source_contract_without_orphans() {
    let ledger = load(HTTP_LEDGER, "http ledger");
    let bundle = ContractBundle::load().expect("embedded contracts must load");
    let expected: BTreeSet<String> = bundle
        .http_routes
        .iter()
        .map(|route| {
            format!(
                "http:{}:{}@{}:{}",
                route.method, route.path, route.file, route.line
            )
        })
        .collect();
    let actual = ids(&ledger, "http ledger");
    assert_eq!(actual.len(), items(&ledger, "http ledger").len());
    assert_eq!(actual, expected, "http ledger ids must equal source ids");
}

#[test]
fn ipc_ledger_matches_source_contract_without_orphans() {
    let ledger = load(IPC_LEDGER, "ipc ledger");
    let bundle = ContractBundle::load().expect("embedded contracts must load");
    let expected: BTreeSet<String> = bundle
        .desktop_ipc
        .iter()
        .map(|row| format!("ipc:{}", row.channel))
        .collect();
    let actual = ids(&ledger, "ipc ledger");
    assert_eq!(actual.len(), items(&ledger, "ipc ledger").len());
    assert_eq!(actual, expected, "ipc ledger ids must equal source ids");
}

#[test]
fn tools_ledger_matches_frozen_groups_without_orphans() {
    let ledger = load(TOOLS_LEDGER, "tools ledger");
    let source = load(TOOLS_SOURCE, "tools source");
    let groups = source["groups"]
        .as_array()
        .expect("groups must be an array");
    assert_eq!(groups.len(), 18);
    let mut expected = BTreeSet::new();
    let mut tool_count = 0usize;
    for group in groups {
        let group_id = group["id"].as_str().expect("group id");
        for tool in group["tools"].as_array().expect("tools must be an array") {
            let tool = tool.as_str().expect("tool name");
            expected.insert(format!("tool:{group_id}/{tool}"));
            tool_count += 1;
        }
    }
    assert_eq!(tool_count, 74);
    let actual = ids(&ledger, "tools ledger");
    assert_eq!(actual.len(), items(&ledger, "tools ledger").len());
    assert_eq!(
        actual, expected,
        "tools ledger ids must equal frozen group ids"
    );
}

#[test]
fn pages_ledger_matches_frozen_views_and_admin_routes_without_orphans() {
    let ledger = load(PAGES_LEDGER, "pages ledger");
    let source = load(PAGES_SOURCE, "pages source");
    let views = source["views"].as_array().expect("views must be an array");
    let admin_routes = source["admin_routes"]
        .as_array()
        .expect("admin_routes must be an array");
    assert_eq!(views.len(), 25);
    assert_eq!(admin_routes.len(), 13);
    let mut expected = BTreeSet::new();
    for view in views {
        expected.insert(format!(
            "view:{}",
            view["view"].as_str().expect("view name")
        ));
    }
    for admin in admin_routes {
        expected.insert(format!(
            "admin:{}",
            admin["name"].as_str().expect("admin route name")
        ));
    }
    let actual = ids(&ledger, "pages ledger");
    assert_eq!(actual.len(), items(&ledger, "pages ledger").len());
    assert_eq!(
        actual, expected,
        "pages ledger ids must equal frozen route ids"
    );
}

#[test]
fn statuses_and_work_packages_are_legal() {
    let docs = [
        ("http ledger", load(HTTP_LEDGER, "http ledger")),
        ("ipc ledger", load(IPC_LEDGER, "ipc ledger")),
        ("tools ledger", load(TOOLS_LEDGER, "tools ledger")),
        ("pages ledger", load(PAGES_LEDGER, "pages ledger")),
    ];
    for (name, doc) in &docs {
        for item in items(doc, name) {
            let id = item["id"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}: missing id"));
            let status = item["status"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}/{id}: status must be a string"));
            assert!(
                STATUSES.contains(&status),
                "{name}/{id}: illegal status {status}"
            );
            let expected_disposition = match status {
                "done" => "equivalent",
                "partial" => "alternative",
                "retired" => "retired",
                "pending" => "pending",
                _ => unreachable!(),
            };
            assert_eq!(
                item["disposition"].as_str(),
                Some(expected_disposition),
                "{name}/{id}: disposition must match status"
            );
            let work_package = item["work_package"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}/{id}: missing work_package"));
            assert!(
                WORK_PACKAGES.contains(&work_package),
                "{name}/{id}: illegal work_package {work_package}"
            );
            assert!(
                item["notes"]
                    .as_str()
                    .is_some_and(|notes| !notes.trim().is_empty()),
                "{name}/{id}: notes must be non-empty"
            );
            assert!(
                item["legacy"].is_object()
                    && item["legacy"].as_object().is_some_and(|v| !v.is_empty()),
                "{name}/{id}: legacy evidence must be a non-empty object"
            );
        }
    }
}

#[test]
fn done_and_partial_entries_have_real_implementation_and_test_paths() {
    let root = repo_root();
    let docs = [
        ("http ledger", load(HTTP_LEDGER, "http ledger")),
        ("ipc ledger", load(IPC_LEDGER, "ipc ledger")),
        ("tools ledger", load(TOOLS_LEDGER, "tools ledger")),
        ("pages ledger", load(PAGES_LEDGER, "pages ledger")),
    ];
    let required_statuses = ["done", "partial"];
    for (name, doc) in &docs {
        for item in items(doc, name) {
            let status = item["status"].as_str().unwrap_or_default();
            if !required_statuses.contains(&status) {
                continue;
            }
            let id = item["id"].as_str().unwrap_or_default();
            for (field, must_be_test) in [("implementation", false), ("tests", true)] {
                let paths = item[field]
                    .as_array()
                    .unwrap_or_else(|| panic!("{name}/{id}: {field} must be an array"));
                assert!(
                    !paths.is_empty(),
                    "{name}/{id}: status {status} requires non-empty {field}"
                );
                for value in paths {
                    let rel = value
                        .as_str()
                        .unwrap_or_else(|| panic!("{name}/{id}: {field} path must be a string"));
                    let path = root.join(rel);
                    assert!(path.is_file(), "{name}/{id}: missing {field} path {rel}");
                    let len = fs::metadata(&path)
                        .unwrap_or_else(|error| panic!("{name}/{id}: stat {rel}: {error}"))
                        .len();
                    assert!(len > 0, "{name}/{id}: empty {field} path {rel}");
                    if must_be_test {
                        let integration = rel.contains("/tests/");
                        if !integration {
                            let text = fs::read_to_string(&path)
                                .unwrap_or_else(|error| panic!("{name}/{id}: read {rel}: {error}"));
                            let marker = [
                                "#[test",
                                "#[tokio::test",
                                "#[gpui_kit::test",
                                "#[core::prelude::v1::test",
                                "#[async_std::test",
                            ]
                            .iter()
                            .any(|marker| text.contains(marker));
                            assert!(marker, "{name}/{id}: test path has no test marker: {rel}");
                        }
                    } else {
                        assert!(
                            !rel.contains("/tests/"),
                            "{name}/{id}: implementation must not be a test-only path: {rel}"
                        );
                        assert!(
                            !rel.ends_with(".md"),
                            "{name}/{id}: implementation must not be documentation: {rel}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn retired_entries_carry_complete_product_decisions() {
    let docs = [
        ("http ledger", load(HTTP_LEDGER, "http ledger")),
        ("ipc ledger", load(IPC_LEDGER, "ipc ledger")),
        ("tools ledger", load(TOOLS_LEDGER, "tools ledger")),
        ("pages ledger", load(PAGES_LEDGER, "pages ledger")),
    ];
    for (name, doc) in &docs {
        for item in items(doc, name) {
            let id = item["id"].as_str().unwrap_or_default();
            if item["status"] != "retired" {
                assert!(
                    item["retirement"].is_null(),
                    "{name}/{id}: retirement is only allowed for retired entries"
                );
                continue;
            }
            let retirement = item["retirement"]
                .as_object()
                .unwrap_or_else(|| panic!("{name}/{id}: retired entry needs retirement object"));
            for field in ["product_decision", "decided_by", "decided_at", "evidence"] {
                assert!(
                    retirement
                        .get(field)
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty()),
                    "{name}/{id}: retired entry needs retirement.{field}"
                );
            }
        }
    }
}
