//! 不透明标识与令牌的随机串生成（不引入额外依赖）。
//!
//! 熵源是标准库 `RandomState`（进程启动时由操作系统熵初始化）叠加系统时间与进程内
//! 计数器，**不是**密码学安全随机；它只用于会话令牌与资源 id 这类不透明标识，
//! 一旦需要密码学强度（JWT 签名、口令重置令牌）必须换由专门的实现接管。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::RESOURCE_ID_RANDOM_BYTES;

/// 进程内单调计数器，保证同一时刻多次取值得到不同的哈希输入。
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 生成 `bytes` 字节随机数的十六进制小写串（长度正好 `2 * bytes`）。
pub fn random_hex(bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    let mut produced = 0;
    while produced < bytes {
        for byte in random_u64().to_be_bytes() {
            if produced == bytes {
                break;
            }
            out.push_str(&format!("{byte:02x}"));
            produced += 1;
        }
    }
    out
}

/// 生成带前缀的资源 id，例如 `usr_3f2ac1d4b0e9a771`。
pub fn prefixed_id(prefix: &str) -> String {
    format!("{prefix}{}", random_hex(RESOURCE_ID_RANDOM_BYTES))
}

/// 取一个 64 位混合值：系统时间 + 进程计数 + `RandomState`。
fn random_u64() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(nanos);
    hasher.write_u64(counter);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn random_hex_has_exact_length() {
        assert_eq!(random_hex(0), "");
        assert_eq!(random_hex(1).len(), 2);
        assert_eq!(random_hex(32).len(), 64);
        assert!(random_hex(16).chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn random_hex_does_not_repeat() {
        let ids: HashSet<String> = (0..64).map(|_| random_hex(16)).collect();
        assert_eq!(ids.len(), 64);
    }

    #[test]
    fn prefixed_id_keeps_prefix() {
        let id = prefixed_id("usr_");
        assert!(id.starts_with("usr_"));
        assert_eq!(
            id.len(),
            "usr_".len() + RESOURCE_ID_RANDOM_BYTES * 2
        );
    }
}
