//! 对话会话存储抽象。
//!
//! 最小闭环：进程内存储（[`InMemorySessionStore`]）；桌面持久化实现
//! [`crate::SqliteSessionStore`] 通过同一个 [`SessionStore`] trait 接入，路由与处理器无需改动。
//!
//! 所有操作都按已认证 [`AuthUser`] 的 `id` + `tenant_id` 作用域隔离；跨用户/跨租户的
//! 读写返回 `None`/`false`（路由按 404 处理），存储本身不提供未作用域入口。
//!
//! 时间戳使用 RFC 3339 UTC 字符串（秒精度），不引入 `chrono` 依赖。

use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::auth::AuthUser;
use crate::config::{DEFAULT_SESSION_TITLE, SESSION_ID_PREFIX, SESSION_TITLE_MAX_CHARS};
use crate::id::prefixed_id;

/// 一条对话会话的对外视图（字段命名对齐旧 Go / 前端 `ChatSession`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionRecord {
    /// 会话 id。
    pub id: String,
    /// 会话标题。
    pub title: String,
    /// 创建时间（RFC 3339 UTC）。
    pub created_at: String,
    /// 最近更新时间（RFC 3339 UTC）。
    pub updated_at: String,
}

/// 创建会话的入参。
#[derive(Debug, Clone)]
pub struct NewSession {
    /// 会话标题；空串由存储回落到 [`DEFAULT_SESSION_TITLE`]。
    pub title: String,
}

/// 一页会话列表（字段命名与分页参数 `limit` / `offset` 一致）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionPage {
    /// 当前页的会话，按创建时间倒序。
    pub items: Vec<SessionRecord>,
    /// 总数（不受分页影响）。
    pub total: usize,
    /// 本次请求的页大小。
    pub limit: usize,
    /// 本次请求的偏移量。
    pub offset: usize,
}

/// 会话存储（按已认证用户作用域隔离）。
///
/// 实现必须线程安全（会被 [`crate::AppState`] 放进 `Arc` 并在多个请求间共享），并且只读写
/// `user.id` 与 `user.tenant_id` 同时匹配的记录。调用方必须传入从有效 Bearer 解析出的
/// [`AuthUser`]，不能自行拼接归属字段。
pub trait SessionStore: Send + Sync {
    /// 按创建时间倒序分页列出当前用户/租户的会话。
    fn list(&self, user: &AuthUser, limit: usize, offset: usize) -> SessionPage;
    /// 可失败的会话列表；默认委托给 [`SessionStore::list`]。
    ///
    /// 持久化实现返回 `None` 表示存储不可用，调用方应拒绝请求而不是返回空列表。
    fn try_list(&self, user: &AuthUser, limit: usize, offset: usize) -> Option<SessionPage> {
        Some(self.list(user, limit, offset))
    }
    /// 为当前用户/租户创建会话并返回落库后的记录。
    fn create(&self, user: &AuthUser, input: NewSession) -> SessionRecord;
    /// 可失败的会话创建；默认委托给 [`SessionStore::create`]。
    ///
    /// 持久化实现返回 `None` 表示会话未落库，调用方应拒绝请求。
    fn try_create(&self, user: &AuthUser, input: NewSession) -> Option<SessionRecord> {
        Some(self.create(user, input))
    }
    /// 按 id 查询当前用户/租户的会话；不存在或不属于当前范围返回 `None`。
    fn get(&self, user: &AuthUser, id: &str) -> Option<SessionRecord>;
    /// 重命名当前用户/租户的会话；不存在或不属于当前范围返回 `None`。
    fn rename(&self, user: &AuthUser, id: &str, title: &str) -> Option<SessionRecord>;
    /// 删除当前用户/租户的会话；返回它此前是否存在。
    fn delete(&self, user: &AuthUser, id: &str) -> bool;
}

/// 一条带归属的进程内会话记录。
#[derive(Debug, Clone)]
struct StoredSession {
    owner_id: String,
    tenant_id: i64,
    record: SessionRecord,
}

impl StoredSession {
    fn belongs_to(&self, user: &AuthUser) -> bool {
        self.owner_id.as_str() == user.id.as_str() && self.tenant_id == user.tenant_id
    }
}

/// 进程内会话存储：按创建顺序追加，列表返回倒序。
#[derive(Debug, Default)]
pub struct InMemorySessionStore {
    records: Mutex<Vec<StoredSession>>,
}

impl InMemorySessionStore {
    /// 创建空存储。
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<StoredSession>> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl SessionStore for InMemorySessionStore {
    fn list(&self, user: &AuthUser, limit: usize, offset: usize) -> SessionPage {
        if !valid_scope(user) {
            return SessionPage {
                items: Vec::new(),
                total: 0,
                limit,
                offset,
            };
        }
        let records = self.lock();
        let matching = records
            .iter()
            .filter(|stored| stored.belongs_to(user))
            .collect::<Vec<_>>();
        let total = matching.len();
        let items = matching
            .iter()
            .rev()
            .skip(offset)
            .take(limit)
            .map(|stored| stored.record.clone())
            .collect::<Vec<_>>();
        SessionPage {
            items,
            total,
            limit,
            offset,
        }
    }

    fn create(&self, user: &AuthUser, input: NewSession) -> SessionRecord {
        match self.try_create(user, input.clone()) {
            Some(record) => record,
            None => fallback_record(&input.title),
        }
    }

    fn try_create(&self, user: &AuthUser, input: NewSession) -> Option<SessionRecord> {
        if !valid_scope(user) {
            return None;
        }
        let record = new_record(&input.title);
        self.lock().push(StoredSession {
            owner_id: user.id.clone(),
            tenant_id: user.tenant_id,
            record: record.clone(),
        });
        Some(record)
    }

    fn get(&self, user: &AuthUser, id: &str) -> Option<SessionRecord> {
        if !valid_scope(user) {
            return None;
        }
        self.lock()
            .iter()
            .find(|stored| stored.belongs_to(user) && stored.record.id == id)
            .map(|stored| stored.record.clone())
    }

    fn rename(&self, user: &AuthUser, id: &str, title: &str) -> Option<SessionRecord> {
        if !valid_scope(user) {
            return None;
        }
        let mut records = self.lock();
        let stored = records
            .iter_mut()
            .find(|stored| stored.belongs_to(user) && stored.record.id == id)?;
        stored.record.title = title.to_owned();
        stored.record.updated_at = now_rfc3339();
        Some(stored.record.clone())
    }

    fn delete(&self, user: &AuthUser, id: &str) -> bool {
        if !valid_scope(user) {
            return false;
        }
        let mut records = self.lock();
        let before = records.len();
        records.retain(|stored| !(stored.belongs_to(user) && stored.record.id == id));
        records.len() != before
    }
}

/// 认证范围必须同时有非空用户 id 与正租户 id，否则 fail-closed。
fn valid_scope(user: &AuthUser) -> bool {
    !user.id.trim().is_empty() && user.tenant_id > 0
}

/// 以标题生成一条新会话记录（含 id 与时间戳）。
fn new_record(raw_title: &str) -> SessionRecord {
    let timestamp = now_rfc3339();
    SessionRecord {
        id: prefixed_id(SESSION_ID_PREFIX),
        title: title_from_input(raw_title),
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}

/// 存储不可用时的占位记录：id 为空，路由据此拒绝而不把它当作成功。
fn fallback_record(raw_title: &str) -> SessionRecord {
    let timestamp = now_rfc3339();
    SessionRecord {
        id: String::new(),
        title: title_from_input(raw_title),
        created_at: timestamp.clone(),
        updated_at: timestamp,
    }
}

/// 存储层只做防御性标题规整：空标题用默认值，超长截断（真正的拒绝发生在处理器）。
fn title_from_input(raw: &str) -> String {
    match normalize_title(raw) {
        Some(title) => title,
        None => raw.trim().chars().take(SESSION_TITLE_MAX_CHARS).collect(),
    }
}

/// 规整会话标题：空标题回落到 [`DEFAULT_SESSION_TITLE`]，超长返回 `None`。
pub fn normalize_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Some(DEFAULT_SESSION_TITLE.to_owned());
    }
    if trimmed.chars().count() > SESSION_TITLE_MAX_CHARS {
        return None;
    }
    Some(trimmed.to_owned())
}

/// 当前时间（RFC 3339 UTC，秒精度）。
pub(crate) fn now_rfc3339() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    rfc3339_utc(seconds)
}

/// 把 Unix 秒格式化成 `YYYY-MM-DDTHH:MM:SSZ`（不引入日期库依赖）。
pub fn rfc3339_utc(unix_seconds: u64) -> String {
    let days = unix_seconds / 86_400;
    let remaining = unix_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = remaining / 3600;
    let minute = (remaining % 3600) / 60;
    let second = remaining % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant 的 `civil_from_days` 算法：Unix 天数 → (年, 月, 日)。
fn civil_from_days(days: u64) -> (i64, u32, u32) {
    let z = i64::try_from(days).unwrap_or(i64::MAX) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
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
    fn create_get_and_delete_roundtrip() {
        let store = InMemorySessionStore::new();
        let user = user("alice", 1);
        let record = store.create(
            &user,
            NewSession {
                title: "  First chat  ".to_owned(),
            },
        );

        assert!(record.id.starts_with(SESSION_ID_PREFIX));
        assert_eq!(record.title, "First chat");
        assert_eq!(record.created_at, record.updated_at);
        assert!(record.created_at.ends_with('Z'));
        assert_eq!(store.get(&user, &record.id), Some(record.clone()));

        assert!(store.delete(&user, &record.id));
        assert!(!store.delete(&user, &record.id));
        assert!(store.get(&user, &record.id).is_none());
    }

    #[test]
    fn blank_title_falls_back_to_the_default() {
        let store = InMemorySessionStore::new();
        let record = store.create(
            &user("alice", 1),
            NewSession {
                title: "   ".to_owned(),
            },
        );
        assert_eq!(record.title, DEFAULT_SESSION_TITLE);
    }

    #[test]
    fn oversized_title_is_truncated_by_the_store() {
        let store = InMemorySessionStore::new();
        let record = store.create(
            &user("alice", 1),
            NewSession {
                title: "x".repeat(SESSION_TITLE_MAX_CHARS + 10),
            },
        );
        assert_eq!(record.title.chars().count(), SESSION_TITLE_MAX_CHARS);
    }

    #[test]
    fn list_is_newest_first_and_paginates() {
        let store = InMemorySessionStore::new();
        let user = user("alice", 1);
        let ids: Vec<String> = (0..3)
            .map(|index| {
                store
                    .create(
                        &user,
                        NewSession {
                            title: format!("chat {index}"),
                        },
                    )
                    .id
            })
            .collect();

        let first_page = store.list(&user, 2, 0);
        assert_eq!(first_page.total, 3);
        assert_eq!(first_page.limit, 2);
        assert_eq!(first_page.offset, 0);
        assert_eq!(
            first_page.items.iter().map(|r| &r.id).collect::<Vec<_>>(),
            vec![&ids[2], &ids[1]]
        );

        let second_page = store.list(&user, 2, 2);
        assert_eq!(second_page.total, 3);
        assert_eq!(
            second_page.items.iter().map(|r| &r.id).collect::<Vec<_>>(),
            vec![&ids[0]]
        );

        let beyond = store.list(&user, 2, 10);
        assert!(beyond.items.is_empty());
        assert_eq!(beyond.total, 3);
    }

    #[test]
    fn sessions_are_isolated_by_user_and_tenant() {
        let store = InMemorySessionStore::new();
        let alice = user("alice", 1);
        let bob = user("bob", 1);
        let alice_elsewhere = user("alice", 2);

        let alice_record = store.create(
            &alice,
            NewSession {
                title: "alice".to_owned(),
            },
        );
        let bob_record = store.create(
            &bob,
            NewSession {
                title: "bob".to_owned(),
            },
        );
        let elsewhere_record = store.create(
            &alice_elsewhere,
            NewSession {
                title: "elsewhere".to_owned(),
            },
        );

        assert_eq!(store.list(&alice, 10, 0).total, 1);
        assert_eq!(store.list(&bob, 10, 0).total, 1);
        assert_eq!(store.list(&alice_elsewhere, 10, 0).total, 1);
        assert_eq!(
            store.get(&alice, &alice_record.id),
            Some(alice_record.clone())
        );
        assert!(store.get(&bob, &alice_record.id).is_none());
        assert!(store.get(&alice_elsewhere, &alice_record.id).is_none());

        assert!(store.rename(&bob, &alice_record.id, "hijacked").is_none());
        assert!(
            store
                .rename(&alice_elsewhere, &alice_record.id, "hijacked")
                .is_none()
        );
        assert!(!store.delete(&bob, &alice_record.id));
        assert!(!store.delete(&alice_elsewhere, &alice_record.id));
        assert_eq!(
            store.get(&alice, &alice_record.id),
            Some(alice_record.clone())
        );

        let renamed = store
            .rename(&alice, &alice_record.id, "alice renamed")
            .expect("owner may rename");
        assert_eq!(renamed.title, "alice renamed");
        assert!(store.delete(&alice, &alice_record.id));
        assert!(store.get(&alice, &alice_record.id).is_none());
        assert_eq!(store.get(&bob, &bob_record.id), Some(bob_record));
        assert_eq!(
            store.get(&alice_elsewhere, &elsewhere_record.id),
            Some(elsewhere_record)
        );
    }

    #[test]
    fn blank_user_or_non_positive_tenant_cannot_read_or_write() {
        let store = InMemorySessionStore::new();
        let owner = user("alice", 1);
        let record = store.create(
            &owner,
            NewSession {
                title: "owned".to_owned(),
            },
        );
        for invalid in [user("   ", 1), user("alice", 0), user("alice", -1)] {
            assert!(
                store
                    .try_create(
                        &invalid,
                        NewSession {
                            title: "must fail".to_owned(),
                        },
                    )
                    .is_none()
            );
            let page = store.list(&invalid, 10, 0);
            assert_eq!(page.total, 0);
            assert!(page.items.is_empty());
            assert!(store.get(&invalid, &record.id).is_none());
            assert!(store.rename(&invalid, &record.id, "x").is_none());
            assert!(!store.delete(&invalid, &record.id));
        }
        assert_eq!(store.list(&owner, 10, 0).total, 1);
    }

    #[test]
    fn normalize_title_accepts_defaults_and_rejects_overflow() {
        assert_eq!(
            normalize_title("   "),
            Some(DEFAULT_SESSION_TITLE.to_owned())
        );
        assert_eq!(normalize_title(" hi "), Some("hi".to_owned()));
        assert!(normalize_title(&"y".repeat(SESSION_TITLE_MAX_CHARS)).is_some());
        assert!(normalize_title(&"y".repeat(SESSION_TITLE_MAX_CHARS + 1)).is_none());
    }

    #[test]
    fn rfc3339_matches_known_timestamps() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        // 闰年 2 月 29 日。
        assert_eq!(rfc3339_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }
}
