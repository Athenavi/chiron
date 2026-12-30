//! 按用户 / 租户隔离的 UI 偏好存储抽象。
//!
//! 最小闭环：进程内存储（[`InMemoryPreferencesStore`]），供本地模式与测试使用；持久化实现
//! [`crate::SqlitePreferencesStore`] 通过同一个 [`PreferencesStore`] trait 写入独立的
//! `user_preferences` 表（schema v5，复合主键 `(tenant_id, user_id)`），与全局无作用域的
//! `settings` 表分开。路由与处理器只依赖 trait。
//!
//! 安全边界：
//! - 所有读写都必须携带已认证的 [`AuthUser`]，作用域是 `user.id` + `user.tenant_id`；用户 id
//!   为空或租户非正的作用域一律拒绝（fail-closed），不同用户、不同租户互不可见；
//! - 当前偏好域只包含主题与语言：取值必须命中 [`AVAILABLE_THEMES`] / [`AVAILABLE_LANGUAGES`]，
//!   没有记录时返回 [`UserPreferences::default`]（Chiron Dark + zh-CN，与桌面 / Web 启动默认
//!   一致），不会把缺省数据当作已保存的偏好；
//! - 存储失败返回 `None`，调用方必须拒绝请求（HTTP 500），不能回退成默认值或假装保存成功。
//!
//! 线上传输值（`chiron-light` / `chiron-dark`、`zh-CN` / `en-US` / `ar`）与 `chiron-ui` 的
//! `ThemeName` / `Lang` 序列化值一致，客户端 crate 导出同名常量，避免 UI 与后端漂移。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::auth::AuthUser;

/// Chiron Light 主题的线上取值（与 `chiron-ui` 的 `ThemeName` 序列化一致）。
pub const THEME_LIGHT: &str = "chiron-light";
/// Chiron Dark 主题的线上取值（与 `chiron-ui` 的 `ThemeName` 序列化一致）。
pub const THEME_DARK: &str = "chiron-dark";
/// 支持的主题取值。
pub const AVAILABLE_THEMES: [&str; 2] = [THEME_LIGHT, THEME_DARK];
/// 默认主题：Chiron Dark（与桌面 / Web 启动默认 `ThemeName::ChironDark` 一致）。
pub const DEFAULT_THEME: &str = THEME_DARK;
/// 简体中文的线上取值。
pub const LANGUAGE_ZH_CN: &str = "zh-CN";
/// 英文的线上取值。
pub const LANGUAGE_EN_US: &str = "en-US";
/// 阿拉伯语（RTL）的线上取值。
pub const LANGUAGE_AR: &str = "ar";
/// 支持的语言取值（顺序即设置页展示顺序）。
pub const AVAILABLE_LANGUAGES: [&str; 3] = [LANGUAGE_ZH_CN, LANGUAGE_EN_US, LANGUAGE_AR];
/// 默认语言：简体中文（与桌面 / Web 启动默认 `Lang::ZhCn` 一致）。
pub const DEFAULT_LANGUAGE: &str = LANGUAGE_ZH_CN;

/// 用户偏好 DTO（同时用于 `GET /v1/preferences` 响应与 `PUT /v1/preferences` 请求体）。
///
/// 字段名为 `theme` / `language`；请求体拒绝未知字段（路由使用 `deny_unknown_fields` 的反序列化
/// 结构），因此未来新增偏好域必须显式扩展，不能顺带写入任意 JSON。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPreferences {
    /// 主题（[`AVAILABLE_THEMES`] 之一）。
    pub theme: String,
    /// 语言（[`AVAILABLE_LANGUAGES`] 之一）。
    pub language: String,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            theme: DEFAULT_THEME.to_owned(),
            language: DEFAULT_LANGUAGE.to_owned(),
        }
    }
}

impl UserPreferences {
    /// 用主题与语言构造偏好；不自动纠正非法取值，写入前由 [`UserPreferences::is_valid`] 校验。
    pub fn new(theme: impl Into<String>, language: impl Into<String>) -> Self {
        Self {
            theme: theme.into(),
            language: language.into(),
        }
    }

    /// 主题与语言是否都在受支持取值内（严格匹配，不做大小写或别名转换）。
    pub fn is_valid(&self) -> bool {
        AVAILABLE_THEMES.contains(&self.theme.as_str())
            && AVAILABLE_LANGUAGES.contains(&self.language.as_str())
    }
}

/// 用户偏好存储（按已认证用户的 `id` + `tenant_id` 作用域隔离）。
///
/// 实现必须线程安全（会被 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享）。
/// 两个方法返回 `None` 表示存储不可用或作用域非法；调用方必须拒绝请求（fail-closed）。
pub trait PreferencesStore: Send + Sync {
    /// 读取当前用户 / 租户的偏好；没有记录时返回默认偏好。
    fn try_load(&self, user: &AuthUser) -> Option<UserPreferences>;
    /// 覆盖保存当前用户 / 租户的偏好；成功时返回落库后的偏好。
    fn try_save(&self, user: &AuthUser, preferences: &UserPreferences) -> Option<UserPreferences>;
}

/// 进程内偏好存储：按 `(tenant_id, user_id)` 保存最近一次写入的偏好。
///
/// 语义与 SQLite 实现一致：未写入的作用域返回默认值；写入校验取值；非法作用域返回 `None`。
pub struct InMemoryPreferencesStore {
    records: Mutex<HashMap<(i64, String), UserPreferences>>,
}

impl fmt::Debug for InMemoryPreferencesStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InMemoryPreferencesStore")
            .finish_non_exhaustive()
    }
}

impl Default for InMemoryPreferencesStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryPreferencesStore {
    /// 创建空的偏好存储（不预置任何记录；所有作用域读取默认值）。
    pub fn new() -> Self {
        Self {
            records: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<(i64, String), UserPreferences>> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl PreferencesStore for InMemoryPreferencesStore {
    fn try_load(&self, user: &AuthUser) -> Option<UserPreferences> {
        if !valid_scope(user) {
            return None;
        }
        let records = self.lock();
        Some(
            records
                .get(&(user.tenant_id, user.id.clone()))
                .cloned()
                .unwrap_or_default(),
        )
    }

    fn try_save(&self, user: &AuthUser, preferences: &UserPreferences) -> Option<UserPreferences> {
        if !valid_scope(user) || !preferences.is_valid() {
            return None;
        }
        self.lock()
            .insert((user.tenant_id, user.id.clone()), preferences.clone());
        Some(preferences.clone())
    }
}

/// 作用域必须同时有非空用户 id 与正租户 id，否则 fail-closed。
fn valid_scope(user: &AuthUser) -> bool {
    !user.id.trim().is_empty() && user.tenant_id > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: &str, tenant_id: i64) -> AuthUser {
        AuthUser {
            id: id.to_owned(),
            email: format!("{id}@example.com"),
            username: String::new(),
            name: id.to_owned(),
            nickname: id.to_owned(),
            role: "member".to_owned(),
            tenant_id,
            password_set: true,
            must_change_password: false,
        }
    }

    #[test]
    fn defaults_match_documented_ui_values() {
        assert_eq!(AVAILABLE_THEMES, ["chiron-light", "chiron-dark"]);
        assert_eq!(DEFAULT_THEME, "chiron-dark");
        assert_eq!(AVAILABLE_LANGUAGES, ["zh-CN", "en-US", "ar"]);
        assert_eq!(DEFAULT_LANGUAGE, "zh-CN");
        assert_eq!(
            UserPreferences::default(),
            UserPreferences::new("chiron-dark", "zh-CN")
        );
    }

    #[test]
    fn in_memory_store_defaults_saves_overwrites_and_isolates() {
        let store = InMemoryPreferencesStore::new();
        let alice = user("alice", 1);
        let bob = user("bob", 1);
        let alice_elsewhere = user("alice", 2);

        assert_eq!(
            store.try_load(&alice),
            Some(UserPreferences::default()),
            "empty scope must return defaults"
        );

        let saved = UserPreferences::new("chiron-light", "ar");
        assert_eq!(store.try_save(&alice, &saved), Some(saved.clone()));
        assert_eq!(store.try_load(&alice), Some(saved.clone()));
        assert_eq!(
            store.try_load(&bob),
            Some(UserPreferences::default()),
            "another user in the same tenant must not see alice's preferences"
        );
        assert_eq!(
            store.try_load(&alice_elsewhere),
            Some(UserPreferences::default()),
            "the same user id in another tenant must not see alice's preferences"
        );

        let overwritten = UserPreferences::new("chiron-dark", "en-US");
        assert_eq!(
            store.try_save(&alice, &overwritten),
            Some(overwritten.clone())
        );
        assert_eq!(store.try_load(&alice), Some(overwritten));
        assert_eq!(store.try_load(&bob), Some(UserPreferences::default()));
    }

    #[test]
    fn in_memory_store_rejects_invalid_scopes_and_values() {
        let store = InMemoryPreferencesStore::new();
        let valid = UserPreferences::default();
        for invalid_user in [
            user("   ", 1),
            user("alice", 0),
            user("alice", -1),
            user("", 1),
        ] {
            assert!(store.try_load(&invalid_user).is_none());
            assert!(store.try_save(&invalid_user, &valid).is_none());
        }

        let alice = user("alice", 1);
        for invalid in [
            UserPreferences::new("light", "zh-CN"),
            UserPreferences::new("ChironDark", "zh-CN"),
            UserPreferences::new("chiron-dark", "fr"),
            UserPreferences::new("chiron-dark", "ZH-CN"),
            UserPreferences::new("", ""),
        ] {
            assert!(
                store.try_save(&alice, &invalid).is_none(),
                "invalid preferences must be rejected: {invalid:?}"
            );
        }
        assert_eq!(
            store.try_load(&alice),
            Some(UserPreferences::default()),
            "failed writes must not change stored values"
        );
    }
}
