//! 口令登录失败限流：进程内、线程安全、有界。
//!
//! 计数键是规范化后的登录标识 + 来源 IP；取不到来源 IP 时仅按标识计数。一次口令登录
//! 在 Argon2 校验前就占用一次尝试名额，校验成功后清除该键；因此并发尝试也无法越过阈值。
//! 窗口从该键的首次尝试开始计，达到 `max_attempts` 后窗口内后续尝试直接返回
//! `Retry-After`，不调用口令校验，也不延长窗口。
//!
//! 容量策略：每次插入新键前先清理过期窗口；仍达到 `max_keys` 时淘汰最早建立窗口的键。
//! 因此大量互不相同的键可以挤掉旧键，限流是单进程内的尽力而为，不是跨实例的强一致锁。
//! 多实例/重启不共享；反代后所有客户端共享代理 IP；不能用它锁定其他 IP 上的账号。

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

use crate::settings::RuntimeSettings;

/// 一次口令登录的限流键。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct LoginAttemptKey {
    identifier: String,
    peer: Option<IpAddr>,
}

impl LoginAttemptKey {
    /// 规范化标识（与账号查找一致：trim + ASCII 小写）并归一 IP 表示。
    pub(crate) fn new(identifier: &str, peer: Option<IpAddr>) -> Self {
        Self {
            identifier: identifier.trim().to_ascii_lowercase(),
            peer: peer.map(|ip| ip.to_canonical()),
        }
    }
}

/// 固定窗口中一个键的失败计数。
#[derive(Debug, Clone, Copy)]
struct Entry {
    started: Instant,
    failures: u32,
    order: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<LoginAttemptKey, Entry>,
    /// 活跃键按建立窗口的顺序排列，用于 O(log n) 淘汰最旧键与清理过期键。
    order: BTreeMap<u64, LoginAttemptKey>,
    next_order: u64,
}

/// 口令登录失败限流器；每个 [`crate::AppState`] 持有一份并用 `Arc` 在请求间共享。
pub(crate) struct LoginRateLimiter {
    settings: Arc<RwLock<RuntimeSettings>>,
    inner: Mutex<Inner>,
}

impl fmt::Debug for LoginRateLimiter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (max_attempts, window, max_keys) = self.limits();
        let inner = self.lock();
        f.debug_struct("LoginRateLimiter")
            .field("max_attempts", &max_attempts)
            .field("window", &window)
            .field("max_keys", &max_keys)
            .field("keys", &inner.entries.len())
            .finish()
    }
}

impl LoginRateLimiter {
    /// 用共享运行时设置构造；每次尝试读取当前阈值/窗口/容量，支持热更新。
    pub(crate) fn new(settings: Arc<RwLock<RuntimeSettings>>) -> Self {
        Self {
            settings,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// 读取当前生效限制；零值按 1 处理，避免直接构造的 [`crate::Config`] 绕过校验后
    /// 出现无界增长或窗口立即失效。
    fn limits(&self) -> (u32, Duration, usize) {
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            settings.login_rate_limit_max_attempts().max(1),
            settings
                .login_rate_limit_window()
                .max(Duration::from_millis(1)),
            settings.login_rate_limit_max_keys().max(1),
        )
    }

    /// 占用一次尝试名额。返回 `Err(retry_after)` 表示窗口内已达到阈值，调用方不应校验口令。
    ///
    /// 成功后调用方必须调用 [`LoginRateLimiter::clear`]；失败则保留本次计数。
    pub(crate) fn begin_attempt(
        &self,
        key: &LoginAttemptKey,
        now: Instant,
    ) -> Result<(), Duration> {
        let (max_attempts, window, max_keys) = self.limits();
        let mut inner = self.lock();
        self.purge_expired(&mut inner, now, window);

        if let Some(entry) = inner.entries.get_mut(key) {
            if entry.failures >= max_attempts {
                return Err(self.remaining(entry.started, now, window));
            }
            entry.failures = entry.failures.saturating_add(1);
            return Ok(());
        }

        while inner.entries.len() >= max_keys {
            let Some((_, evicted)) = inner.order.pop_first() else {
                break;
            };
            inner.entries.remove(&evicted);
        }
        let order = inner.next_order;
        inner.next_order = inner.next_order.wrapping_add(1);
        inner.entries.insert(
            key.clone(),
            Entry {
                started: now,
                failures: 1,
                order,
            },
        );
        inner.order.insert(order, key.clone());
        Ok(())
    }

    /// 成功登录后清除该键的失败计数；不存在的键无动作。
    pub(crate) fn clear(&self, key: &LoginAttemptKey) {
        let mut inner = self.lock();
        if let Some(entry) = inner.entries.remove(key) {
            inner.order.remove(&entry.order);
        }
    }

    fn purge_expired(&self, inner: &mut Inner, now: Instant, window: Duration) {
        while let Some((&order, oldest)) = inner.order.first_key_value() {
            let Some(entry) = inner.entries.get(oldest) else {
                inner.order.remove(&order);
                continue;
            };
            if now.saturating_duration_since(entry.started) < window {
                break;
            }
            let oldest = oldest.clone();
            inner.order.remove(&order);
            inner.entries.remove(&oldest);
        }
    }

    fn remaining(&self, started: Instant, now: Instant, window: Duration) -> Duration {
        started
            .checked_add(window)
            .map_or(window, |deadline| deadline.saturating_duration_since(now))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const WINDOW: Duration = Duration::from_secs(60);

    fn test_limiter(max_attempts: u32, window: Duration, max_keys: usize) -> LoginRateLimiter {
        let config = Config {
            login_rate_limit_max_attempts: max_attempts,
            login_rate_limit_window: window,
            login_rate_limit_max_keys: max_keys,
            ..Config::default()
        };
        LoginRateLimiter::new(Arc::new(RwLock::new(RuntimeSettings::from_config(&config))))
    }

    fn key(identifier: &str, peer: &str) -> LoginAttemptKey {
        LoginAttemptKey::new(identifier, Some(peer.parse().expect("valid test peer")))
    }

    #[test]
    fn key_normalizes_identifier_and_keeps_peers_separate() {
        let normalized = LoginAttemptKey::new(
            "  ALICE@Example.com ",
            Some("203.0.113.7".parse().expect("valid IPv4")),
        );
        assert_eq!(
            normalized,
            key("alice@example.com", "203.0.113.7"),
            "identifier casing and whitespace must not create fresh budgets"
        );
        assert_ne!(normalized, key("alice@example.com", "203.0.113.8"));
        assert_ne!(
            normalized,
            LoginAttemptKey::new("alice@example.com", None),
            "an unknown peer must not share a key with a known peer"
        );
    }

    #[test]
    fn blocks_after_threshold_and_recovers_after_window() {
        let limiter = test_limiter(2, WINDOW, 16);
        let key = key("alice@example.com", "203.0.113.7");
        let start = Instant::now();

        assert!(limiter.begin_attempt(&key, start).is_ok());
        assert!(
            limiter
                .begin_attempt(&key, start + Duration::from_secs(1))
                .is_ok()
        );
        let retry_after = limiter
            .begin_attempt(&key, start + Duration::from_secs(2))
            .expect_err("third attempt must be limited");
        assert_eq!(retry_after, WINDOW - Duration::from_secs(2));
        assert_eq!(limiter.lock().entries.len(), 1);

        // 被拒绝的尝试不延长窗口；窗口到点即可重新尝试。
        assert!(
            limiter.begin_attempt(&key, start + WINDOW).is_ok(),
            "window must expire from the first attempt"
        );
    }

    #[test]
    fn success_clears_reserved_failures() {
        let limiter = test_limiter(2, WINDOW, 16);
        let key = key("alice@example.com", "203.0.113.7");
        let start = Instant::now();

        assert!(limiter.begin_attempt(&key, start).is_ok());
        limiter.clear(&key);
        assert!(limiter.begin_attempt(&key, start).is_ok());
        assert!(limiter.begin_attempt(&key, start).is_ok());
        assert!(
            limiter.begin_attempt(&key, start).is_err(),
            "clear must reset the whole budget"
        );
    }

    #[test]
    fn capacity_evicts_oldest_key_and_stays_bounded() {
        let limiter = test_limiter(1, WINDOW, 2);
        let alice = key("alice@example.com", "203.0.113.7");
        let bob = key("bob@example.com", "203.0.113.7");
        let carol = key("carol@example.com", "203.0.113.7");
        let start = Instant::now();

        assert!(limiter.begin_attempt(&alice, start).is_ok());
        assert!(
            limiter
                .begin_attempt(&bob, start + Duration::from_secs(1))
                .is_ok()
        );
        assert!(
            limiter
                .begin_attempt(&carol, start + Duration::from_secs(2))
                .is_ok()
        );
        {
            let inner = limiter.lock();
            assert_eq!(inner.entries.len(), 2);
            assert_eq!(inner.order.len(), 2);
            assert!(!inner.entries.contains_key(&alice));
            assert!(inner.entries.contains_key(&bob));
            assert!(inner.entries.contains_key(&carol));
        }
        assert!(
            limiter
                .begin_attempt(&alice, start + Duration::from_secs(3))
                .is_ok(),
            "the evicted key must start a fresh window"
        );
        {
            let inner = limiter.lock();
            assert_eq!(inner.entries.len(), 2);
            assert!(!inner.entries.contains_key(&bob));
            assert!(inner.entries.contains_key(&carol));
        }
    }

    #[test]
    fn expired_keys_are_purged_before_capacity_eviction() {
        let limiter = test_limiter(1, WINDOW, 2);
        let alice = key("alice@example.com", "203.0.113.7");
        let bob = key("bob@example.com", "203.0.113.7");
        let carol = key("carol@example.com", "203.0.113.7");
        let start = Instant::now();

        assert!(limiter.begin_attempt(&alice, start).is_ok());
        assert!(
            limiter
                .begin_attempt(&bob, start + Duration::from_secs(1))
                .is_ok()
        );
        // alice 已过期，bob 仍活跃：插入 carol 只清理 alice，不应淘汰 bob。
        assert!(limiter.begin_attempt(&carol, start + WINDOW).is_ok());
        let inner = limiter.lock();
        assert_eq!(inner.entries.len(), 2);
        assert!(!inner.entries.contains_key(&alice));
        assert!(inner.entries.contains_key(&bob));
        assert!(inner.entries.contains_key(&carol));
    }
}
