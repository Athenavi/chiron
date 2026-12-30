//! 敏感数据保护与本地持久化。
//!
//! [`DpapiSecretStore`] 在 Windows 上用 DPAPI（`CryptProtectData`/`CryptUnprotectData`）
//! 加密后再落盘：默认用户范围（只有当前 Windows 用户能解密，且不弹 UI）。
//! 其他平台上的同名类型会返回 [`PlatformError::Unsupported`]，便于上层保持同一套 API。
//!
//! [`PlaintextSecretStore`] 是**不安全**的明文实现，仅供本地开发与测试验证文件布局和
//! 生命周期，禁止在生产使用。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::PlatformError;
use crate::paths;

/// 密钥信封格式版本。
const ENVELOPE_VERSION: u32 = 1;

/// 密钥键允许的最大长度。
const MAX_KEY_LEN: usize = 128;

/// 敏感数据保护与持久化接口。
///
/// 实现者只需提供 [`root`](SecretStore::root)、[`protection`](SecretStore::protection) 与
/// 加解密原语 [`protect`](SecretStore::protect)/[`unprotect`](SecretStore::unprotect)；
/// `store`/`load`/`delete` 的默认实现会把密文以 JSON 信封写入
/// `<root>/secrets/<key>.secret.json`。
pub trait SecretStore {
    /// 存储根目录。
    fn root(&self) -> &Path;

    /// 保护方式标签，写入信封便于事后区分 DPAPI 与明文。
    fn protection(&self) -> &'static str;

    /// 保护（加密）明文，返回可落盘的 blob。
    ///
    /// # 错误
    ///
    /// 平台不支持、负载过大或底层 API 失败时返回错误。
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, PlatformError>;

    /// 还原 [`protect`](SecretStore::protect) 生成的 blob。
    ///
    /// # 错误
    ///
    /// blob 损坏、entropy/范围不匹配或底层 API 失败时返回错误。
    fn unprotect(&self, blob: &[u8]) -> Result<Vec<u8>, PlatformError>;

    /// 保护并保存 `key` 对应的 secret，覆盖已有值。
    ///
    /// # 错误
    ///
    /// 键非法、保护失败或写入失败时返回错误。
    fn store(&self, key: &str, secret: &[u8]) -> Result<(), PlatformError> {
        let path = secret_file_path(self.root(), key)?;
        let blob = self.protect(secret)?;
        let envelope = SecretEnvelope {
            version: ENVELOPE_VERSION,
            key: key.to_string(),
            protection: self.protection().to_string(),
            blob_hex: hex_encode(&blob),
        };
        let json = serde_json::to_vec(&envelope)?;
        paths::atomic_write(&path, &json)
    }

    /// 读取并还原 `key` 对应的 secret；不存在时返回 `Ok(None)`。
    ///
    /// # 错误
    ///
    /// 键非法、信封损坏、反序列化失败、还原失败或读取失败时返回错误。
    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, PlatformError> {
        let path = secret_file_path(self.root(), key)?;
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let envelope: SecretEnvelope = serde_json::from_slice(&raw)?;
        if envelope.version != ENVELOPE_VERSION {
            return Err(PlatformError::InvalidEnvelope(format!(
                "unsupported envelope version {}",
                envelope.version
            )));
        }
        let blob = hex_decode(&envelope.blob_hex)?;
        let plaintext = self.unprotect(&blob)?;
        Ok(Some(plaintext))
    }

    /// 删除 `key` 对应的 secret；返回是否确实删除了文件。
    ///
    /// # 错误
    ///
    /// 键非法或删除失败（非“不存在”）时返回错误。
    fn delete(&self, key: &str) -> Result<bool, PlatformError> {
        let path = secret_file_path(self.root(), key)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }
}

/// Windows DPAPI 实现的敏感数据存储。
///
/// 默认使用当前 Windows 用户范围（不带 `CRYPTPROTECT_LOCAL_MACHINE`），因此同机其他用户
/// 无法解密。可选的额外 entropy 用于把密文绑定到特定用途/租户。
///
/// 非 Windows 平台上 [`protect`](SecretStore::protect)/[`unprotect`](SecretStore::unprotect)
/// 返回 [`PlatformError::Unsupported`]。
#[derive(Debug, Clone)]
pub struct DpapiSecretStore {
    root: PathBuf,
    entropy: Option<Vec<u8>>,
    machine_scope: bool,
}

impl DpapiSecretStore {
    /// 以 `root` 为存储根目录创建实例（用户范围、无额外 entropy）。
    ///
    /// 不附加 entropy 的密文与旧 Electron 壳写入的 DPAPI 数据兼容，便于迁移。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            entropy: None,
            machine_scope: false,
        }
    }

    /// 附加额外 entropy（与旧数据兼容的密文请保持 `None`）。
    pub fn with_entropy(mut self, entropy: impl Into<Vec<u8>>) -> Self {
        self.entropy = Some(entropy.into());
        self
    }

    /// 是否使用机器范围（`CRYPTPROTECT_LOCAL_MACHINE`）：同机任意用户可解密。
    pub fn with_machine_scope(mut self, machine_scope: bool) -> Self {
        self.machine_scope = machine_scope;
        self
    }

    /// 当前附加的 entropy。
    pub fn entropy(&self) -> Option<&[u8]> {
        self.entropy.as_deref()
    }

    /// 是否使用机器范围。
    pub fn machine_scope(&self) -> bool {
        self.machine_scope
    }
}

impl SecretStore for DpapiSecretStore {
    fn root(&self) -> &Path {
        &self.root
    }

    fn protection(&self) -> &'static str {
        if self.machine_scope {
            "dpapi-local-machine"
        } else {
            "dpapi-user"
        }
    }

    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, PlatformError> {
        protect_with_platform(plaintext, self.entropy.as_deref(), self.machine_scope)
    }

    fn unprotect(&self, blob: &[u8]) -> Result<Vec<u8>, PlatformError> {
        unprotect_with_platform(blob, self.entropy.as_deref(), self.machine_scope)
    }
}

/// **不提供任何机密性**的明文存储实现，仅用于开发与跨平台测试。
///
/// 它把 secret 原样以十六进制写进 JSON 信封（`<root>/secrets/<key>.secret.json`），
/// 用于在没有 DPAPI 的平台上验证 `store`/`load`/`delete` 的文件布局与生命周期。
/// 生产代码禁止使用；Windows 上请用 [`DpapiSecretStore`]。
#[derive(Debug, Clone)]
pub struct PlaintextSecretStore {
    root: PathBuf,
}

impl PlaintextSecretStore {
    /// 以 `root` 为存储根目录创建明文实例。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl SecretStore for PlaintextSecretStore {
    fn root(&self) -> &Path {
        &self.root
    }

    fn protection(&self) -> &'static str {
        "plaintext-insecure"
    }

    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, PlatformError> {
        Ok(plaintext.to_vec())
    }

    fn unprotect(&self, blob: &[u8]) -> Result<Vec<u8>, PlatformError> {
        Ok(blob.to_vec())
    }
}

/// 落盘的密钥信封。
#[derive(Debug, Serialize, Deserialize)]
struct SecretEnvelope {
    version: u32,
    key: String,
    protection: String,
    blob_hex: String,
}

fn secret_file_path(root: &Path, key: &str) -> Result<PathBuf, PlatformError> {
    let name = sanitize_key(key)?;
    Ok(root.join("secrets").join(format!("{name}.secret.json")))
}

/// 校验调用方准备用作 `credential_ref`/secret key 的名称。
///
/// 名称只允许 1–128 字节的 ASCII 字母、数字、`.`、`_`、`-`，且不能以 `.` 开头；
/// 它会被直接用作 `<root>/secrets/<key>.secret.json` 的文件名组成部分，因此不是
/// 可自由展示的标签。该函数与 [`SecretStore`] 的内部校验共用同一实现。
pub fn validate_secret_key(key: &str) -> Result<(), PlatformError> {
    sanitize_key(key).map(|_| ())
}

fn sanitize_key(key: &str) -> Result<String, PlatformError> {
    if key.is_empty() || key.len() > MAX_KEY_LEN {
        return Err(PlatformError::InvalidSecretKey(format!(
            "key must be 1..={MAX_KEY_LEN} bytes"
        )));
    }
    if key.starts_with('.') {
        return Err(PlatformError::InvalidSecretKey(
            "key must not start with '.'".to_string(),
        ));
    }
    let allowed = key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !allowed {
        return Err(PlatformError::InvalidSecretKey(format!(
            "key contains unsupported characters: {key}"
        )));
    }
    Ok(key.to_string())
}

fn protect_with_platform(
    plaintext: &[u8],
    entropy: Option<&[u8]>,
    machine_scope: bool,
) -> Result<Vec<u8>, PlatformError> {
    #[cfg(windows)]
    {
        dpapi::protect(plaintext, entropy, machine_scope)
    }
    #[cfg(not(windows))]
    {
        let _ = (plaintext, entropy, machine_scope);
        Err(PlatformError::Unsupported(
            "DPAPI secret store (Windows only)",
        ))
    }
}

fn unprotect_with_platform(
    blob: &[u8],
    entropy: Option<&[u8]>,
    machine_scope: bool,
) -> Result<Vec<u8>, PlatformError> {
    #[cfg(windows)]
    {
        dpapi::unprotect(blob, entropy, machine_scope)
    }
    #[cfg(not(windows))]
    {
        let _ = (blob, entropy, machine_scope);
        Err(PlatformError::Unsupported(
            "DPAPI secret store (Windows only)",
        ))
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(text: &str) -> Result<Vec<u8>, PlatformError> {
    if !text.len().is_multiple_of(2) {
        return Err(PlatformError::InvalidEnvelope(
            "odd-length hex payload".to_string(),
        ));
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let high = hex_nibble(pair[0])
            .ok_or_else(|| PlatformError::InvalidEnvelope("invalid hex digit".to_string()))?;
        let low = hex_nibble(pair[1])
            .ok_or_else(|| PlatformError::InvalidEnvelope("invalid hex digit".to_string()))?;
        out.push((high << 4) | low);
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(windows)]
mod dpapi {
    //! DPAPI 绑定（`CryptProtectData` / `CryptUnprotectData`）。
    //!
    //! 所有 `unsafe` 块都只围绕 Win32 调用与 DPAPI 分配的缓冲区，且缓冲区在拷贝后立即
    //! 用 `LocalFree` 释放。

    use std::ptr;

    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
        CryptProtectData, CryptUnprotectData,
    };

    use crate::PlatformError;

    /// 用 DPAPI 加密 `plaintext`，返回由 DPAPI 生成的 blob。
    pub(super) fn protect(
        plaintext: &[u8],
        entropy: Option<&[u8]>,
        machine_scope: bool,
    ) -> Result<Vec<u8>, PlatformError> {
        let data_in = blob_from(plaintext)?;
        let entropy_blob = match entropy {
            Some(value) => Some(blob_from(value)?),
            None => None,
        };
        let entropy_ptr = match entropy_blob.as_ref() {
            Some(blob) => blob as *const CRYPT_INTEGER_BLOB,
            None => ptr::null(),
        };
        let flags = dpapi_flags(machine_scope);
        let mut data_out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };

        // SAFETY:
        // - `data_in` 与 `entropy_blob` 指向本栈帧内仍然存活的 Rust 内存（`plaintext`/`entropy` 借用），
        //   调用期间不会被移动或释放；
        // - `szdatadescr`、`pvreserved`、`ppromptstruct` 传 null 是文档允许的可选参数；
        // - 成功后 `data_out` 由 DPAPI 通过 LocalAlloc 分配，随后在 `copy_and_free` 中释放。
        let ok = unsafe {
            CryptProtectData(
                &data_in,
                ptr::null(),
                entropy_ptr,
                ptr::null(),
                ptr::null(),
                flags,
                &mut data_out,
            )
        };
        if ok == 0 {
            return Err(last_os_error("CryptProtectData"));
        }
        Ok(copy_and_free(data_out))
    }

    /// 用 DPAPI 还原 `blob`。
    pub(super) fn unprotect(
        blob: &[u8],
        entropy: Option<&[u8]>,
        machine_scope: bool,
    ) -> Result<Vec<u8>, PlatformError> {
        let data_in = blob_from(blob)?;
        let entropy_blob = match entropy {
            Some(value) => Some(blob_from(value)?),
            None => None,
        };
        let entropy_ptr = match entropy_blob.as_ref() {
            Some(blob) => blob as *const CRYPT_INTEGER_BLOB,
            None => ptr::null(),
        };
        let flags = dpapi_flags(machine_scope);
        let mut data_out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: ptr::null_mut(),
        };

        // SAFETY:
        // - `data_in` 与 `entropy_blob` 指向本栈帧内仍然存活的 Rust 内存；
        // - `ppszdatadescr`、`pvreserved`、`ppromptstruct` 传 null 是文档允许的可选参数
        //   （`ppszdatadescr` 传 null 表示不接收描述字符串，避免额外 LocalFree）；
        // - 成功后 `data_out` 由 DPAPI 通过 LocalAlloc 分配，随后在 `copy_and_free` 中释放。
        let ok = unsafe {
            CryptUnprotectData(
                &data_in,
                ptr::null_mut(),
                entropy_ptr,
                ptr::null(),
                ptr::null(),
                flags,
                &mut data_out,
            )
        };
        if ok == 0 {
            return Err(last_os_error("CryptUnprotectData"));
        }
        Ok(copy_and_free(data_out))
    }

    fn dpapi_flags(machine_scope: bool) -> u32 {
        // UI_FORBIDDEN：禁止弹出 DPAPI 提示框（桌面应用必须无交互）。
        let mut flags = CRYPTPROTECT_UI_FORBIDDEN;
        if machine_scope {
            flags |= CRYPTPROTECT_LOCAL_MACHINE;
        }
        flags
    }

    fn blob_from(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB, PlatformError> {
        let len = u32::try_from(data.len())
            .map_err(|_| PlatformError::Unsupported("DPAPI payload larger than 4 GiB"))?;
        Ok(CRYPT_INTEGER_BLOB {
            cbData: len,
            pbData: data.as_ptr().cast_mut(),
        })
    }

    /// 拷贝 DPAPI 输出缓冲区并释放它。
    fn copy_and_free(blob: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if blob.pbData.is_null() {
            return Vec::new();
        }
        let bytes = if blob.cbData == 0 {
            Vec::new()
        } else {
            // SAFETY: DPAPI 成功返回时 `pbData` 指向 `cbData` 字节的有效缓冲区，
            // 在被 LocalFree 释放前一直可读；这里立即拷贝成拥有所有权的 Vec。
            unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec()
        };
        // SAFETY: `pbData` 由 DPAPI 通过 LocalAlloc 分配，唯一配对的释放方式是 LocalFree；
        // 释放后不再使用该指针。
        let _ = unsafe { LocalFree(blob.pbData.cast()) };
        bytes
    }

    fn last_os_error(operation: &'static str) -> PlatformError {
        // SAFETY: `GetLastError` 只读取调用线程最近一次错误码，没有参数、指针或前置条件；
        // 调用紧跟在失败的 Win32 调用之后，中间没有其它可能覆盖错误码的 API。
        let code = unsafe { GetLastError() };
        PlatformError::Os { operation, code }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_store_roundtrips_and_deletes() {
        let temp = tempfile::tempdir().unwrap();
        let store = PlaintextSecretStore::new(temp.path().to_path_buf());

        assert_eq!(store.load("provider.openai").unwrap(), None);

        store.store("provider.openai", b"sk-test-value").unwrap();
        assert_eq!(
            store.load("provider.openai").unwrap().as_deref(),
            Some(&b"sk-test-value"[..])
        );

        let file = temp
            .path()
            .join("secrets")
            .join("provider.openai.secret.json");
        assert!(file.exists());

        assert!(store.delete("provider.openai").unwrap());
        assert!(!store.delete("provider.openai").unwrap());
        assert_eq!(store.load("provider.openai").unwrap(), None);
    }

    #[test]
    fn store_overwrites_existing_secret() {
        let temp = tempfile::tempdir().unwrap();
        let store = PlaintextSecretStore::new(temp.path().to_path_buf());

        store.store("token", b"one").unwrap();
        store.store("token", b"two").unwrap();
        assert_eq!(store.load("token").unwrap().as_deref(), Some(&b"two"[..]));
    }

    #[test]
    fn rejects_unsafe_keys() {
        let temp = tempfile::tempdir().unwrap();
        let store = PlaintextSecretStore::new(temp.path().to_path_buf());
        for key in [
            "",
            "../escape",
            "a/b",
            r"a\b",
            ".hidden",
            "key with space",
            "key:stream",
        ] {
            assert!(
                store.store(key, b"x").is_err(),
                "key should be rejected: {key:?}"
            );
            assert!(matches!(
                store.load(key),
                Err(PlatformError::InvalidSecretKey(_))
            ));
        }
    }

    #[test]
    fn secret_key_validator_matches_the_store_contract() {
        for valid in ["provider.fallback", "remote_token", "a-b.c_1"] {
            assert!(validate_secret_key(valid).is_ok(), "{valid}");
        }
        let too_long = "x".repeat(129);
        for invalid in [
            "",
            ".hidden",
            "../escape",
            "a/b",
            "has space",
            too_long.as_str(),
        ] {
            assert!(validate_secret_key(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn envelope_records_protection_scheme() {
        let temp = tempfile::tempdir().unwrap();
        let store = PlaintextSecretStore::new(temp.path().to_path_buf());
        store.store("token", b"secret").unwrap();

        let raw = fs::read(temp.path().join("secrets").join("token.secret.json")).unwrap();
        let envelope: SecretEnvelope = serde_json::from_slice(&raw).unwrap();
        assert_eq!(envelope.version, ENVELOPE_VERSION);
        assert_eq!(envelope.key, "token");
        assert_eq!(envelope.protection, "plaintext-insecure");
        assert_eq!(hex_decode(&envelope.blob_hex).unwrap(), b"secret");
    }

    #[test]
    fn corrupted_envelope_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let store = PlaintextSecretStore::new(temp.path().to_path_buf());
        store.store("token", b"secret").unwrap();

        let path = temp.path().join("secrets").join("token.secret.json");
        let broken =
            br#"{"version":1,"key":"token","protection":"plaintext-insecure","blob_hex":"zz"}"#;
        fs::write(&path, broken).unwrap();

        assert!(matches!(
            store.load("token"),
            Err(PlatformError::InvalidEnvelope(_))
        ));
    }

    #[test]
    fn hex_roundtrip_handles_binary_data() {
        let bytes: Vec<u8> = (0u8..=255).collect();
        let encoded = hex_encode(&bytes);
        assert_eq!(encoded.len(), bytes.len() * 2);
        assert_eq!(hex_decode(&encoded).unwrap(), bytes);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_roundtrip_matches_plaintext() {
        let temp = tempfile::tempdir().unwrap();
        let store = DpapiSecretStore::new(temp.path().to_path_buf());
        let plaintext = b"chiron-dpapi-roundtrip";

        let blob = store.protect(plaintext).expect("dpapi protect");
        assert_ne!(blob.as_slice(), plaintext);
        let restored = store.unprotect(&blob).expect("dpapi unprotect");
        assert_eq!(restored, plaintext);

        store.store("provider.openai", plaintext).unwrap();
        assert_eq!(
            store.load("provider.openai").unwrap().as_deref(),
            Some(&plaintext[..])
        );
        assert!(store.delete("provider.openai").unwrap());
        assert_eq!(store.load("provider.openai").unwrap(), None);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_envelope_contains_neither_plaintext_nor_raw_plaintext_hex() {
        let temp = tempfile::tempdir().unwrap();
        let store = DpapiSecretStore::new(temp.path().to_path_buf());
        let plaintext = b"chiron-dpapi-secret-sentinel";
        store.store("provider.openai", plaintext).unwrap();

        let path = temp
            .path()
            .join("secrets")
            .join("provider.openai.secret.json");
        let raw = fs::read_to_string(path).unwrap();
        assert!(!raw.contains("chiron-dpapi-secret-sentinel"));
        assert!(!raw.contains(&hex_encode(plaintext)));
        assert!(raw.contains("dpapi-user"));
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_entropy_binds_ciphertext() {
        let temp = tempfile::tempdir().unwrap();
        let scoped = DpapiSecretStore::new(temp.path().to_path_buf()).with_entropy(b"tenant-a");
        let other = DpapiSecretStore::new(temp.path().to_path_buf()).with_entropy(b"tenant-b");

        let blob = scoped.protect(b"top-secret").expect("dpapi protect");
        assert_eq!(scoped.unprotect(&blob).unwrap(), b"top-secret");
        assert!(
            other.unprotect(&blob).is_err(),
            "entropy mismatch must fail to decrypt"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn dpapi_reports_unsupported_off_windows() {
        let temp = tempfile::tempdir().unwrap();
        let store = DpapiSecretStore::new(temp.path().to_path_buf());
        assert!(matches!(
            store.protect(b"x"),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(matches!(
            store.unprotect(b"x"),
            Err(PlatformError::Unsupported(_))
        ));
        assert!(store.store("key", b"x").is_err());
        assert_eq!(store.load("key").unwrap(), None);
    }
}
