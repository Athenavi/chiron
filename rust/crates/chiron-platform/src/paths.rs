//! 路径解析与路径守卫。
//!
//! 守卫函数（[`safe_join`]、[`is_within`]、[`is_approved_root`]）只做**词法**规范化，不访问
//! 文件系统：因此可离线单测，也不会因目标尚不存在而改变结论。词法守卫发现不了符号链接/
//! 目录联接（junction）造成的真实逃逸，真正打开文件之前调用方应再用
//! [`is_within_canonical`] 校验已解析的绝对路径。

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::PlatformError;

/// 覆盖应用数据目录的环境变量名。
pub const DATA_DIR_ENV: &str = "CHIRON_DATA_DIR";

#[cfg(windows)]
const APP_DIR_NAME: &str = "Chiron";
#[cfg(not(windows))]
const APP_DIR_NAME: &str = "chiron";

/// 解析应用数据目录（不创建目录）。
///
/// 优先级：`CHIRON_DATA_DIR` 环境变量 → 平台默认目录。
/// 平台默认：Windows 为 `%APPDATA%\Chiron`；其他平台为 `$XDG_DATA_HOME/chiron`，
/// 回退到 `~/.local/share/chiron`。
///
/// # 错误
///
/// 环境变量缺失（例如没有 `APPDATA`/`HOME`）时返回 [`PlatformError::DataDirUnavailable`]。
pub fn data_dir() -> Result<PathBuf, PlatformError> {
    resolve_data_dir(env::var_os(DATA_DIR_ENV))
}

/// 解析并创建应用数据目录。
///
/// 等价于 [`data_dir`] + `create_dir_all`，返回创建后的目录。
pub fn ensure_data_dir() -> Result<PathBuf, PlatformError> {
    let dir = data_dir()?;
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn resolve_data_dir(override_dir: Option<OsString>) -> Result<PathBuf, PlatformError> {
    if let Some(dir) = override_dir
        && !dir.to_string_lossy().trim().is_empty()
    {
        return Ok(PathBuf::from(dir));
    }
    platform_data_dir()
}

#[cfg(windows)]
fn platform_data_dir() -> Result<PathBuf, PlatformError> {
    match env::var_os("APPDATA").filter(|value| !value.is_empty()) {
        Some(base) => Ok(PathBuf::from(base).join(APP_DIR_NAME)),
        None => Err(PlatformError::DataDirUnavailable(
            "APPDATA is not set; set CHIRON_DATA_DIR to override".to_string(),
        )),
    }
}

#[cfg(not(windows))]
fn platform_data_dir() -> Result<PathBuf, PlatformError> {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(xdg).join(APP_DIR_NAME));
    }
    if let Some(home) = env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("share")
            .join(APP_DIR_NAME));
    }
    Err(PlatformError::DataDirUnavailable(
        "neither XDG_DATA_HOME nor HOME is set; set CHIRON_DATA_DIR to override".to_string(),
    ))
}

/// 把不受信任的相对路径安全地拼到 `root` 之下。
///
/// 拒绝：空串、NUL、以 `/` 或 `\` 开头的绝对路径、盘符（`C:`）、UNC/扩展长度前缀、
/// 任何 `..` 段、含 `:` 的段（NTFS 备用数据流）、Windows 保留设备名（`CON`、`NUL`、`COM1` 等），
/// 以及词法规范化后逃出 `root` 的路径。
///
/// 分隔符同时按 `/` 与 `\` 处理，因此在任一平台上结果一致；`.` 与空段被忽略。
/// 返回值为词法规范化后的绝对/相对路径（取决于 `root` 本身）。
///
/// # 错误
///
/// 上述任一条件不满足时返回对应的 [`PlatformError`] 变体。
pub fn safe_join(root: &Path, untrusted: &str) -> Result<PathBuf, PlatformError> {
    if untrusted.is_empty() {
        return Err(PlatformError::EmptyPath);
    }
    if untrusted.contains('\0') {
        return Err(PlatformError::NulInPath);
    }
    if has_drive_prefix(untrusted) {
        return Err(PlatformError::DrivePrefix(untrusted.to_string()));
    }
    if untrusted.starts_with('/') || untrusted.starts_with('\\') {
        return Err(PlatformError::AbsolutePath(untrusted.to_string()));
    }

    let normalized_root = normalize_lexical(root);
    let mut candidate = normalized_root.clone();
    for segment in untrusted.split(['/', '\\']) {
        match segment {
            "" | "." => continue,
            ".." => return Err(PlatformError::PathEscapesRoot(untrusted.to_string())),
            name => {
                if name.contains(':') {
                    return Err(PlatformError::StreamSeparator(untrusted.to_string()));
                }
                if is_reserved_device_name(name) {
                    return Err(PlatformError::ReservedDeviceName(untrusted.to_string()));
                }
                candidate.push(name);
            }
        }
    }

    let candidate = normalize_lexical(&candidate);
    if !is_within(&normalized_root, &candidate) {
        return Err(PlatformError::PathEscapesRoot(untrusted.to_string()));
    }
    Ok(candidate)
}

/// 词法判断 `path` 是否位于 `root` 之下（含等于 `root`）。
///
/// 两端都会先做词法规范化（处理 `.`、`..`、重复分隔符、尾部分隔符）。Windows 上按
/// ASCII 大小写不敏感比较（与文件系统语义一致），其他平台严格比较。
/// 空 `root` 或 `.` 这类无组件的根视为非法，返回 `false`。
pub fn is_within(root: &Path, path: &Path) -> bool {
    let root_norm = normalize_lexical(root);
    let path_norm = normalize_lexical(path);
    let root_parts: Vec<Component<'_>> = root_norm.components().collect();
    if root_parts.is_empty() {
        return false;
    }
    let path_parts: Vec<Component<'_>> = path_norm.components().collect();
    if root_parts.len() > path_parts.len() {
        return false;
    }
    root_parts
        .iter()
        .zip(path_parts.iter())
        .all(|(left, right)| components_eq(left, right))
}

/// 判断 `path` 是否位于任一已批准根目录之下。
pub fn is_approved_root(path: &Path, approved_roots: &[PathBuf]) -> bool {
    approved_roots.iter().any(|root| is_within(root, path))
}

/// 在文件系统上解析符号链接后判断 `path` 是否仍在 `root` 之下。
///
/// 与词法版 [`is_within`] 互补：需要 `root` 与 `path` 都已存在，用于在真正打开文件/
/// 执行工具前确认最终落点没有通过链接逃逸。
///
/// # 错误
///
/// 任一 `canonicalize` 失败时透传 [`PlatformError::Io`]。
pub fn is_within_canonical(root: &Path, path: &Path) -> Result<bool, PlatformError> {
    let resolved_root = fs::canonicalize(root)?;
    let resolved_path = fs::canonicalize(path)?;
    Ok(is_within(&resolved_root, &resolved_path))
}

/// 原子写入：同目录临时文件 → 写入 → 尽力 `fsync` → `rename` 覆盖目标。
///
/// 目标父目录不存在时会被创建。失败时清理临时文件，目标保持原样（若存在）。
/// `fsync` 失败不视为写入失败（部分文件系统不支持），仅尝试。
///
/// # 错误
///
/// 目标没有文件名时返回 [`PlatformError::NoFileName`]；其他 I/O 失败返回 [`PlatformError::Io`]。
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), PlatformError> {
    let file_name = path
        .file_name()
        .ok_or_else(|| PlatformError::NoFileName(path.display().to_string()))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent)?;

    let temp_path = parent.join(temp_file_name(file_name));
    let write_result = write_and_replace(&temp_path, path, bytes);
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// 写入临时文件并 rename 到目标；失败时不清理临时文件，由调用方处理。
fn write_and_replace(temp_path: &Path, target: &Path, bytes: &[u8]) -> Result<(), PlatformError> {
    let mut file = File::create(temp_path)?;
    file.write_all(bytes)?;
    // 尽力 fsync：不支持时忽略，但不因此判定写入失败。
    let _ = file.sync_all();
    drop(file);
    fs::rename(temp_path, target)?;
    Ok(())
}

/// 把损坏文件改名为 `<name>.corrupt-<unix 秒>`（重名时追加 `-1`、`-2`…），返回新路径。
///
/// 用于启动时把无法解析的数据文件移到旁边，保留现场供事后诊断，同时让应用继续启动。
///
/// # 错误
///
/// `path` 不存在或不是普通文件时返回 [`PlatformError::NotFound`]；重命名失败返回
/// [`PlatformError::Io`]。
pub fn backup_corrupt(path: &Path) -> Result<PathBuf, PlatformError> {
    if !path.is_file() {
        return Err(PlatformError::NotFound(path.display().to_string()));
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| PlatformError::NoFileName(path.display().to_string()))?
        .to_string_lossy()
        .into_owned();
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };

    let stamp = unix_seconds();
    let mut candidate = parent.join(format!("{file_name}.corrupt-{stamp}"));
    let mut suffix: u32 = 1;
    while candidate.exists() {
        candidate = parent.join(format!("{file_name}.corrupt-{stamp}-{suffix}"));
        suffix += 1;
    }
    fs::rename(path, &candidate)?;
    Ok(candidate)
}

fn temp_file_name(file_name: &OsStr) -> OsString {
    let name = file_name.to_string_lossy();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    OsString::from(format!(".{name}.tmp-{pid}-{nanos}"))
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn has_drive_prefix(raw: &str) -> bool {
    let mut chars = raw.chars();
    matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    )
}

fn is_reserved_device_name(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or(segment);
    let stem = stem.trim().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || is_numbered_device(&stem, "COM")
        || is_numbered_device(&stem, "LPT")
}

fn is_numbered_device(stem: &str, prefix: &str) -> bool {
    match stem.strip_prefix(prefix) {
        Some(rest) => rest.len() == 1 && matches!(rest.as_bytes()[0], b'1'..=b'9'),
        None => false,
    }
}

/// 词法规范化：消解 `.`、可消解的 `..`、重复与尾部分隔符，不访问文件系统。
fn normalize_lexical(path: &Path) -> PathBuf {
    let mut prefix: Option<OsString> = None;
    let mut has_root = false;
    let mut segments: Vec<OsString> = Vec::new();

    for component in path.components() {
        match component {
            Component::Prefix(value) => prefix = Some(value.as_os_str().to_os_string()),
            Component::RootDir => has_root = true,
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = segments
                    .last()
                    .is_some_and(|last| last.as_os_str() != OsStr::new(".."));
                if can_pop {
                    segments.pop();
                } else if !has_root {
                    segments.push(OsString::from(".."));
                }
            }
            Component::Normal(segment) => segments.push(segment.to_os_string()),
        }
    }

    let mut out = PathBuf::new();
    if let Some(prefix) = prefix {
        out.push(prefix);
    }
    if has_root {
        out.push(Path::new(std::path::MAIN_SEPARATOR_STR));
    }
    for segment in segments {
        out.push(segment);
    }
    out
}

fn components_eq(left: &Component<'_>, right: &Component<'_>) -> bool {
    match (left, right) {
        (Component::Normal(a), Component::Normal(b)) => os_str_eq(a, b),
        (Component::Prefix(a), Component::Prefix(b)) => os_str_eq(a.as_os_str(), b.as_os_str()),
        _ => left == right,
    }
}

#[cfg(windows)]
fn os_str_eq(left: &OsStr, right: &OsStr) -> bool {
    let left = left.to_string_lossy();
    let right = right.to_string_lossy();
    left.eq_ignore_ascii_case(&right)
}

#[cfg(not(windows))]
fn os_str_eq(left: &OsStr, right: &OsStr) -> bool {
    left == right
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> &'static Path {
        Path::new("root")
    }

    #[test]
    fn data_dir_prefers_env_override() {
        let resolved = resolve_data_dir(Some(OsString::from("/tmp/chiron-data"))).unwrap();
        assert_eq!(resolved, PathBuf::from("/tmp/chiron-data"));
    }

    #[test]
    fn data_dir_ignores_blank_env_override() {
        match resolve_data_dir(Some(OsString::from("   "))) {
            Ok(dir) => assert!(!dir.as_os_str().is_empty()),
            Err(PlatformError::DataDirUnavailable(_)) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn default_data_dir_uses_platform_app_folder() {
        if env::var_os(DATA_DIR_ENV).is_some() {
            return;
        }
        if let Ok(dir) = resolve_data_dir(None) {
            assert_eq!(dir.file_name().and_then(OsStr::to_str), Some(APP_DIR_NAME));
        }
    }

    #[test]
    fn safe_join_rejects_traversal_absolute_and_device_inputs() {
        for input in [
            r"..\..\x",
            "../x",
            "a/../../b",
            r"C:\Windows\System32",
            "c:relative.txt",
            r"\\server\share\file",
            r"\Windows\win.ini",
            "/etc/passwd",
            "nested/C:/windows",
            "file.txt:stream",
            "CON",
            "lpt1.txt",
            "sub/AUX",
        ] {
            let result = safe_join(root(), input);
            assert!(result.is_err(), "input should be rejected: {input}");
        }
    }

    #[test]
    fn safe_join_rejects_empty_and_nul() {
        assert!(matches!(
            safe_join(root(), ""),
            Err(PlatformError::EmptyPath)
        ));
        assert!(matches!(
            safe_join(root(), "a\0b"),
            Err(PlatformError::NulInPath)
        ));
    }

    #[test]
    fn safe_join_accepts_relative_paths_with_mixed_separators() {
        let joined = safe_join(root(), r"./notes\draft/final.md").unwrap();
        assert_eq!(
            joined,
            Path::new("root")
                .join("notes")
                .join("draft")
                .join("final.md")
        );
    }

    #[test]
    fn safe_join_allows_dot_only_input() {
        let joined = safe_join(root(), "./").unwrap();
        assert_eq!(joined, Path::new("root"));
    }

    #[test]
    fn safe_join_keeps_nested_segments_inside_root() {
        let joined = safe_join(Path::new("/workspace"), "src/main.rs").unwrap();
        assert_eq!(joined, Path::new("/workspace").join("src").join("main.rs"));
        assert!(is_within(Path::new("/workspace"), &joined));
    }

    #[test]
    fn is_within_matches_directory_prefix() {
        assert!(is_within(Path::new("root"), Path::new("root/sub/file.txt")));
        assert!(!is_within(
            Path::new("root"),
            Path::new("rootless/file.txt")
        ));
        assert!(!is_within(Path::new("root/sub"), Path::new("root")));
        assert!(!is_within(
            Path::new("root"),
            Path::new("root/../other/file.txt")
        ));
        assert!(is_within(Path::new("root/"), Path::new("root")));
    }

    #[test]
    fn is_within_treats_empty_root_as_invalid() {
        assert!(!is_within(Path::new(""), Path::new("root/file.txt")));
        assert!(!is_within(Path::new("."), Path::new("root/file.txt")));
    }

    #[test]
    fn is_approved_root_matches_any_listed_root() {
        let approved = vec![PathBuf::from("workspace"), PathBuf::from("shadow")];
        assert!(is_approved_root(
            Path::new("workspace/src/main.rs"),
            &approved
        ));
        assert!(is_approved_root(Path::new("shadow/draft.md"), &approved));
        assert!(!is_approved_root(Path::new("secrets/key.txt"), &approved));
    }

    #[test]
    fn atomic_write_creates_and_overwrites_file() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("config.json");

        atomic_write(&target, b"first").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first");

        atomic_write(&target, b"second").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"second");

        let leftovers: Vec<OsString> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![OsString::from("config.json")],
            "no temp files may remain"
        );
    }

    #[test]
    fn atomic_write_creates_parent_directories() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("nested").join("dir").join("file.bin");
        atomic_write(&target, &[0u8, 1, 2, 3]).unwrap();
        assert_eq!(fs::read(&target).unwrap(), vec![0u8, 1, 2, 3]);
    }

    #[test]
    fn backup_corrupt_moves_file_aside() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("store.db");
        fs::write(&target, b"garbage").unwrap();

        let backup = backup_corrupt(&target).unwrap();
        assert!(!target.exists());
        assert!(backup.exists());
        assert_eq!(fs::read(&backup).unwrap(), b"garbage");
        let name = backup.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with("store.db.corrupt-"),
            "unexpected backup name: {name}"
        );
    }

    #[test]
    fn backup_corrupt_errors_when_file_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("missing.db");
        assert!(matches!(
            backup_corrupt(&target),
            Err(PlatformError::NotFound(_))
        ));
    }

    #[test]
    fn backup_corrupt_avoids_name_collision() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("store.db");

        fs::write(&target, b"one").unwrap();
        let first = backup_corrupt(&target).unwrap();
        fs::write(&target, b"two").unwrap();
        let second = backup_corrupt(&target).unwrap();

        assert_ne!(first, second);
        assert!(first.exists());
        assert!(second.exists());
    }

    #[test]
    fn canonical_check_detects_paths_outside_root() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let inside = workspace.join("draft.md");
        fs::write(&inside, b"ok").unwrap();

        assert!(is_within_canonical(&workspace, &inside).unwrap());

        let outside = temp.path().join("secret.txt");
        fs::write(&outside, b"no").unwrap();
        assert!(!is_within_canonical(&workspace, &outside).unwrap());
    }
}
