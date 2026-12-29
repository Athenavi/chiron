//! 不透明标识与令牌的随机串生成。
//!
//! 随机字节一律来自操作系统的 CSPRNG（`getrandom`）；系统熵源不可用时直接 panic，
//! 绝不回退到时间戳、进程计数或其他可预测来源。签名与口令哈希由各自算法库负责。

use crate::config::RESOURCE_ID_RANDOM_BYTES;

/// 小写十六进制数字表。
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// 生成 `bytes` 字节随机数的十六进制小写串（长度正好 `2 * bytes`）。
///
/// 随机字节来自操作系统 CSPRNG；熵源不可用时 panic（fail-closed）。
pub fn random_hex(bytes: usize) -> String {
    let mut random = vec![0u8; bytes];
    getrandom::fill(&mut random).expect("operating system CSPRNG is unavailable");
    hex_encode(&random)
}

/// 把字节编码为小写十六进制串。
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// 生成带前缀的资源 id，例如 `usr_` 后跟 32 个小写十六进制字符（128 位随机数）。
pub fn prefixed_id(prefix: &str) -> String {
    format!("{prefix}{}", random_hex(RESOURCE_ID_RANDOM_BYTES))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn random_hex_has_exact_length() {
        assert_eq!(random_hex(0), "");
        assert_eq!(random_hex(1).len(), 2);
        assert_eq!(random_hex(16).len(), 32);
        assert_eq!(random_hex(32).len(), 64);
        for bytes in [1usize, 8, 16, 32, 64] {
            let value = random_hex(bytes);
            assert_eq!(value.len(), bytes * 2);
            assert!(
                value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                "unexpected characters in {value}"
            );
        }
    }

    #[test]
    fn random_hex_does_not_repeat() {
        let ids: HashSet<String> = (0..256).map(|_| random_hex(16)).collect();
        assert_eq!(ids.len(), 256);
    }

    #[test]
    fn prefixed_id_keeps_prefix() {
        let id = prefixed_id("usr_");
        assert!(id.starts_with("usr_"));
        assert_eq!(id.len(), "usr_".len() + RESOURCE_ID_RANDOM_BYTES * 2);
        let suffix = &id["usr_".len()..];
        assert!(
            suffix
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "unexpected suffix in {id}"
        );

        let ids: HashSet<String> = (0..128).map(|_| prefixed_id("sess_")).collect();
        assert_eq!(ids.len(), 128);
    }

    #[test]
    fn hex_encoding_is_lowercase_and_exact() {
        assert_eq!(hex_encode(&[]), "");
        assert_eq!(hex_encode(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
    }
}
