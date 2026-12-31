//! Read-only workspace file service for the desktop device bridge.
//!
//! Only one locally configured directory (`DesktopSettings.workspace_root`, or
//! `<data_dir>/workspace` when empty) is exposed under the opaque root id `workspace`. Every
//! request is re-validated here: relative-path lexical rules, canonicalization, and canonical
//! containment under the root. No host absolute path ever appears in a response, error, or log
//! line produced by this module (the startup log separately records the local root mapping).

use std::env;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Serialize;
use serde_json::{Value, json};

use super::protocol::{
    DEVICE_FS_LIST_DEFAULT_LIMIT, DEVICE_FS_LIST_MAX_LIMIT, DEVICE_FS_READ_MAX_BYTES, OP_FS_LIST,
    OP_FS_READ, WORKSPACE_ROOT_ID, valid_relative_path,
};

/// Maximum directory entries inspected for a single `fs.list` before the deterministic sort.
/// The response itself is capped at 500 entries; this bounds local work for huge directories.
const LIST_SCAN_CAP: usize = 10_000;

/// Stable `fs.*` (or bridge-level) error. Messages are the server-authored generic texts so no
/// local path, OS error, or raw argument can reach the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FsOpError {
    pub(crate) code: &'static str,
    pub(crate) message: &'static str,
}

impl FsOpError {
    pub(crate) const fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }
    pub(crate) const fn not_found() -> Self {
        Self::new("fs.not_found", "file or directory not found")
    }
    pub(crate) const fn outside_root() -> Self {
        Self::new("fs.outside_root", "path is outside the approved root")
    }
    pub(crate) const fn invalid_path() -> Self {
        Self::new("fs.invalid_path", "path is not a valid relative path")
    }
    pub(crate) const fn too_large() -> Self {
        Self::new("fs.too_large", "file exceeds the requested size limit")
    }
    pub(crate) const fn denied() -> Self {
        Self::new("fs.denied", "the device denied access to this path")
    }
    pub(crate) const fn invalid_request() -> Self {
        Self::new("device.invalid_request", "invalid device operation request")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceRootError {
    NotAbsolute,
    CreateFailed,
    NotDirectory,
    CanonicalizeFailed,
    Sensitive(&'static str),
}

impl WorkspaceRootError {
    pub(crate) fn class(self) -> &'static str {
        match self {
            Self::NotAbsolute => "workspace_root_not_absolute",
            Self::CreateFailed => "workspace_root_create_failed",
            Self::NotDirectory => "workspace_root_not_directory",
            Self::CanonicalizeFailed => "workspace_root_canonicalize_failed",
            Self::Sensitive(reason) => reason,
        }
    }
}

/// Canonical local paths that must never be exposed through the device bridge. Populated from
/// the process environment once at startup; tests build it explicitly.
#[derive(Debug, Default, Clone)]
pub(crate) struct SensitivePaths {
    pub(crate) dirs: Vec<(PathBuf, &'static str)>,
    pub(crate) users_dir: Option<PathBuf>,
    pub(crate) profile: Option<PathBuf>,
}

impl SensitivePaths {
    fn from_env() -> Self {
        #[cfg(windows)]
        {
            let mut paths = Self::default();
            let canonical = |key: &str| {
                env::var_os(key)
                    .map(PathBuf::from)
                    .and_then(|path| fs::canonicalize(path).ok())
            };
            if let Some(dir) = canonical("WINDIR").or_else(|| canonical("SystemRoot")) {
                paths.dirs.push((dir, "sensitive_windows_directory"));
            }
            if let Some(dir) = canonical("ProgramFiles") {
                paths.dirs.push((dir, "sensitive_program_files"));
            }
            if let Some(dir) = canonical("ProgramFiles(x86)") {
                paths.dirs.push((dir, "sensitive_program_files"));
            }
            if let Some(dir) = canonical("ProgramData") {
                paths.dirs.push((dir, "sensitive_program_data"));
            }
            if let Some(profile) = canonical("USERPROFILE").or_else(|| canonical("HOME")) {
                // Only treat `<something>/<user>` profiles as having a per-user container;
                // never let a drive root or a top-level directory become a blanket rejector.
                if let Some(users_dir) = profile.parent()
                    && users_dir.parent().is_some()
                {
                    paths.users_dir = Some(users_dir.to_path_buf());
                    paths.profile = Some(profile);
                }
            }
            paths
        }
        #[cfg(not(windows))]
        {
            Self::default()
        }
    }
}

/// Reason the canonical root must not be served, or `None` when it is an ordinary directory.
pub(crate) fn root_is_sensitive(root: &Path, sensitive: &SensitivePaths) -> Option<&'static str> {
    if root.parent().is_none() {
        return Some("sensitive_filesystem_root");
    }
    for (dir, reason) in &sensitive.dirs {
        if root.starts_with(dir) {
            return Some(reason);
        }
    }
    if let (Some(users_dir), Some(profile)) = (&sensitive.users_dir, &sensitive.profile) {
        if root == users_dir {
            return Some("sensitive_user_profiles_directory");
        }
        if root.starts_with(users_dir) {
            if root == profile {
                return Some("sensitive_user_profile_root");
            }
            if !root.starts_with(profile) {
                return Some("sensitive_other_user_profile");
            }
        }
    }
    None
}

/// A validated, canonical workspace root plus the read-only operations allowed on it.
#[derive(Debug, Clone)]
pub(crate) struct WorkspaceFs {
    root: Option<PathBuf>,
}

impl WorkspaceFs {
    /// Prepare the single authorized root. An empty `configured` value means
    /// `<data_dir>/workspace`. The directory is created if needed, canonicalized, and checked
    /// against the sensitive-directory deny list before it can be exposed.
    pub(crate) fn open(
        configured: Option<&Path>,
        data_dir: &Path,
    ) -> Result<Self, WorkspaceRootError> {
        let raw = configured
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_dir.join("workspace"));
        if !raw.is_absolute() {
            return Err(WorkspaceRootError::NotAbsolute);
        }
        fs::create_dir_all(&raw).map_err(|_| WorkspaceRootError::CreateFailed)?;
        if !raw.is_dir() {
            return Err(WorkspaceRootError::NotDirectory);
        }
        let canonical =
            fs::canonicalize(&raw).map_err(|_| WorkspaceRootError::CanonicalizeFailed)?;
        if !canonical.is_dir() {
            return Err(WorkspaceRootError::NotDirectory);
        }
        if let Some(reason) = root_is_sensitive(&canonical, &SensitivePaths::from_env()) {
            return Err(WorkspaceRootError::Sensitive(reason));
        }
        Ok(Self {
            root: Some(canonical),
        })
    }

    /// A workspace that is not authorized (sensitive/invalid root); every request fails closed.
    pub(crate) fn unavailable() -> Self {
        Self { root: None }
    }

    pub(crate) fn available(&self) -> bool {
        self.root.is_some()
    }

    /// Canonical local root. Only for local status/logging, never returned to the server.
    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Validate the opaque root id and execute one `fs.list` / `fs.read` request.
    pub(crate) fn execute(
        &self,
        root_id: Option<&str>,
        op: &str,
        params: &Value,
    ) -> Result<Value, FsOpError> {
        if root_id != Some(WORKSPACE_ROOT_ID) {
            return Err(FsOpError::outside_root());
        }
        let Some(root) = self.root.as_ref() else {
            return Err(FsOpError::outside_root());
        };
        match op {
            OP_FS_LIST => {
                let request = parse_list(params)?;
                list_dir(root, &request.path, request.limit)
            }
            OP_FS_READ => {
                let request = parse_read(params)?;
                read_file(root, &request.path, request.max_bytes)
            }
            _ => Err(FsOpError::new(
                "op.unsupported",
                "the device does not support this operation",
            )),
        }
    }
}

struct ListRequest {
    path: String,
    limit: usize,
}

struct ReadRequest {
    path: String,
    max_bytes: u64,
}

fn parse_list(params: &Value) -> Result<ListRequest, FsOpError> {
    let object = params.as_object().ok_or_else(FsOpError::invalid_request)?;
    let path = match object.get("path") {
        None => ".".to_owned(),
        Some(value) => value
            .as_str()
            .ok_or_else(FsOpError::invalid_request)?
            .to_owned(),
    };
    if !valid_relative_path(&path, true) {
        return Err(FsOpError::invalid_path());
    }
    let limit = match object.get("limit") {
        None => DEVICE_FS_LIST_DEFAULT_LIMIT,
        Some(value) => {
            let limit = value.as_u64().ok_or_else(FsOpError::invalid_request)?;
            if limit == 0 || limit > u64::from(DEVICE_FS_LIST_MAX_LIMIT) {
                return Err(FsOpError::invalid_request());
            }
            u16::try_from(limit).map_err(|_| FsOpError::invalid_request())?
        }
    };
    Ok(ListRequest {
        path,
        limit: usize::from(limit),
    })
}

fn parse_read(params: &Value) -> Result<ReadRequest, FsOpError> {
    let object = params.as_object().ok_or_else(FsOpError::invalid_request)?;
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(FsOpError::invalid_request)?;
    if !valid_relative_path(path, false) {
        return Err(FsOpError::invalid_path());
    }
    let max_bytes = match object.get("max_bytes") {
        None => DEVICE_FS_READ_MAX_BYTES,
        Some(value) => {
            let max_bytes = value.as_u64().ok_or_else(FsOpError::invalid_request)?;
            if max_bytes == 0 || max_bytes > DEVICE_FS_READ_MAX_BYTES {
                return Err(FsOpError::invalid_request());
            }
            max_bytes
        }
    };
    Ok(ReadRequest {
        path: path.to_owned(),
        max_bytes,
    })
}

/// Canonicalize `root/relative` and require the result to stay under `root`. Any `..`, drive,
/// UNC, ADS or symlink/junction escape is resolved by the OS and then rejected here; there is
/// no lexical fallback.
fn resolve_under(root: &Path, relative: &str) -> Result<PathBuf, FsOpError> {
    let mut candidate = root.to_path_buf();
    for segment in relative.split('/') {
        candidate.push(segment);
    }
    let canonical = fs::canonicalize(&candidate).map_err(map_io)?;
    if !canonical.starts_with(root) {
        return Err(FsOpError::outside_root());
    }
    Ok(canonical)
}

/// Re-canonicalize the path **after** the directory iterator or file handle has been opened.
///
/// This closes most of the canonicalize/open TOCTOU window: if a checked component was swapped
/// for a symlink/junction pointing outside the root before the open, the second resolution
/// either lands outside the root (rejected as `fs.outside_root`) or differs from the canonical
/// path we opened (rejected as `fs.denied`). The already-opened handle is what gets read/listed,
/// so a swap after this second check cannot change the bytes returned. A local attacker who
/// can swap the path to an outside target for the open and swap it back before this
/// re-canonicalization could still win a narrow race; a handle-based
/// `GetFinalPathNameByHandleW` check with `FILE_FLAG_OPEN_REPARSE_POINT` is the remaining
/// hardening step for that same-user-threat case.
fn revalidate_after_open(root: &Path, path: &Path, expected: &Path) -> Result<(), FsOpError> {
    let current = fs::canonicalize(path).map_err(map_io)?;
    if !current.starts_with(root) {
        return Err(FsOpError::outside_root());
    }
    if current != expected {
        return Err(FsOpError::denied());
    }
    Ok(())
}

fn map_io(error: std::io::Error) -> FsOpError {
    match error.kind() {
        std::io::ErrorKind::NotFound => FsOpError::not_found(),
        std::io::ErrorKind::PermissionDenied => FsOpError::denied(),
        _ => FsOpError::denied(),
    }
}

fn valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 255
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(':')
        && !name.chars().any(char::is_control)
}

#[derive(Serialize)]
struct ListEntry {
    name: String,
    kind: &'static str,
    size: Option<u64>,
}

fn list_dir(root: &Path, path: &str, limit: usize) -> Result<Value, FsOpError> {
    let target = if path == "." {
        root.to_path_buf()
    } else {
        resolve_under(root, path)?
    };
    let metadata = fs::metadata(&target).map_err(map_io)?;
    if !metadata.is_dir() {
        return Err(FsOpError::denied());
    }
    let iterator = fs::read_dir(&target).map_err(map_io)?;
    // The directory handle now exists; make sure the path still resolves to the checked,
    // contained directory before returning anything from that handle.
    revalidate_after_open(root, &target, &target)?;
    let mut entries: Vec<ListEntry> = Vec::new();
    for entry in iterator.take(LIST_SCAN_CAP) {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !valid_entry_name(&name) {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let kind = if file_type.is_symlink() {
            "symlink"
        } else if file_type.is_dir() {
            "dir"
        } else if file_type.is_file() {
            "file"
        } else {
            "other"
        };
        let size = if kind == "file" {
            entry.metadata().ok().map(|metadata| metadata.len())
        } else {
            None
        };
        entries.push(ListEntry { name, kind, size });
    }
    // Deterministic ordering of the inspected window; the response is truncated to the
    // caller's (already validated) limit.
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    entries.truncate(limit);
    Ok(json!({ "path": path, "entries": entries }))
}

fn read_file(root: &Path, path: &str, max_bytes: u64) -> Result<Value, FsOpError> {
    let target = resolve_under(root, path)?;
    // Open first, then validate the handle's metadata and re-resolve the path. The read below
    // uses this handle, so later path swaps cannot redirect the bytes.
    let file = fs::File::open(&target).map_err(map_io)?;
    let metadata = file.metadata().map_err(map_io)?;
    if !metadata.is_file() {
        return Err(FsOpError::denied());
    }
    revalidate_after_open(root, &target, &target)?;
    if metadata.len() > max_bytes {
        return Err(FsOpError::too_large());
    }
    let mut data = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut data)
        .map_err(map_io)?;
    if data.len() as u64 > max_bytes {
        return Err(FsOpError::too_large());
    }
    Ok(json!({
        "encoding": "base64",
        "data": STANDARD.encode(&data),
        "size": data.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chiron_server::device_contract::{validate_fs_list_result, validate_fs_read_result};

    fn workspace() -> (tempfile::TempDir, WorkspaceFs, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("workspace");
        fs::create_dir_all(root.join("sub")).expect("create root");
        fs::write(root.join("hello.txt"), b"hello world").expect("write file");
        fs::write(root.join("sub").join("nested.txt"), b"nested").expect("write nested");
        fs::write(root.join("empty.txt"), b"").expect("write empty");
        let fs_root = WorkspaceFs::open(Some(&root), dir.path()).expect("workspace root");
        (dir, fs_root, root)
    }

    #[test]
    fn default_root_is_created_under_data_dir_and_bad_roots_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = WorkspaceFs::open(None, dir.path()).expect("default workspace");
        let expected = fs::canonicalize(dir.path()).unwrap().join("workspace");
        assert_eq!(workspace.root(), Some(expected.as_path()));
        assert!(workspace.available());
        assert!(expected.is_dir());

        let relative = Path::new("relative/workspace");
        assert_eq!(
            WorkspaceFs::open(Some(relative), dir.path()).expect_err("relative root"),
            WorkspaceRootError::NotAbsolute
        );
        let file = dir.path().join("blocker");
        fs::write(&file, b"x").expect("write blocker");
        assert!(WorkspaceFs::open(Some(&file), dir.path()).is_err());

        let unavailable = WorkspaceFs::unavailable();
        assert!(!unavailable.available());
        let error = unavailable
            .execute(Some(WORKSPACE_ROOT_ID), OP_FS_LIST, &json!({"path": "."}))
            .expect_err("unavailable root must fail closed");
        assert_eq!(error.code, "fs.outside_root");
    }

    #[test]
    fn list_and_read_outputs_pass_the_real_server_result_validators() {
        let (_dir, workspace, _root) = workspace();
        let list = workspace
            .execute(
                Some("workspace"),
                "fs.list",
                &json!({"path": ".", "limit": 200}),
            )
            .expect("list root");
        let validated = validate_fs_list_result(&list, ".", 200).expect("server list validator");
        assert_eq!(validated, list);
        let names: Vec<&str> = list["entries"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        assert_eq!(names, ["empty.txt", "hello.txt", "sub"]);
        assert_eq!(list["entries"][0]["kind"], "file");
        assert_eq!(list["entries"][0]["size"], 0);
        assert_eq!(list["entries"][2]["kind"], "dir");
        assert!(list["entries"][2]["size"].is_null());
        assert_eq!(list["path"], ".");
        let text = list.to_string();
        assert!(!text.contains(":\\"), "no host path may leak: {text}");
        assert!(!text.contains("/tmp"), "no host path may leak: {text}");

        let nested = workspace
            .execute(Some("workspace"), "fs.list", &json!({"path": "sub"}))
            .expect("list sub");
        assert_eq!(nested["path"], "sub");
        assert_eq!(nested["entries"][0]["name"], "nested.txt");
        assert!(validate_fs_list_result(&nested, "sub", 200).is_some());

        let limited = workspace
            .execute(
                Some("workspace"),
                "fs.list",
                &json!({"path": ".", "limit": 1}),
            )
            .expect("limited list");
        assert_eq!(limited["entries"].as_array().unwrap().len(), 1);
        assert!(validate_fs_list_result(&limited, ".", 1).is_some());

        let read = workspace
            .execute(
                Some("workspace"),
                "fs.read",
                &json!({"path": "hello.txt", "max_bytes": 64}),
            )
            .expect("read file");
        let validated = validate_fs_read_result(&read, 64).expect("server read validator");
        assert_eq!(validated, read);
        assert_eq!(read["encoding"], "base64");
        assert_eq!(read["size"], 11);
        let data = STANDARD
            .decode(read["data"].as_str().expect("base64 string"))
            .expect("decode");
        assert_eq!(data, b"hello world");
    }

    #[test]
    fn read_size_limit_is_enforced_and_server_bounds_are_mirrored() {
        let (_dir, workspace, _root) = workspace();
        let error = workspace
            .execute(
                Some("workspace"),
                "fs.read",
                &json!({"path": "hello.txt", "max_bytes": 10}),
            )
            .expect_err("oversized read");
        assert_eq!(error.code, "fs.too_large");
        let exact = workspace
            .execute(
                Some("workspace"),
                "fs.read",
                &json!({"path": "hello.txt", "max_bytes": 11}),
            )
            .expect("exact bound");
        assert_eq!(exact["size"], 11);

        for params in [
            json!({"path": "hello.txt", "max_bytes": 0}),
            json!({"path": "hello.txt", "max_bytes": DEVICE_FS_READ_MAX_BYTES + 1}),
            json!({"path": 7, "max_bytes": 10}),
            json!({"max_bytes": 10}),
        ] {
            let error = workspace
                .execute(Some("workspace"), "fs.read", &params)
                .expect_err("invalid read params");
            assert_eq!(error.code, "device.invalid_request", "{params}");
        }
        for params in [
            json!({"path": ".", "limit": 0}),
            json!({"path": ".", "limit": DEVICE_FS_LIST_MAX_LIMIT + 1}),
            json!({"path": 1}),
        ] {
            let error = workspace
                .execute(Some("workspace"), "fs.list", &params)
                .expect_err("invalid list params");
            assert_eq!(error.code, "device.invalid_request", "{params}");
        }
        // A read must never accept the current-directory form, and a listing of the root
        // itself is only accepted through ".".
        assert_eq!(
            workspace
                .execute(Some("workspace"), "fs.read", &json!({"path": "."}))
                .expect_err("read root")
                .code,
            "fs.invalid_path"
        );
    }

    #[test]
    fn every_traversal_spelling_and_wrong_root_is_rejected_as_fs_errors() {
        let (dir, workspace, _root) = workspace();
        fs::write(dir.path().join("outside.txt"), b"secret").expect("outside file");
        for path in [
            "../outside.txt",
            "sub/../../outside.txt",
            "/etc/passwd",
            "C:/Windows/win.ini",
            "C:\\Windows\\win.ini",
            "\\\\server\\share\\file",
            "\\\\?\\C:\\Windows\\win.ini",
            "hello.txt:stream",
            "CON",
            "sub\\nested.txt",
            "hello.txt.",
            "hello.txt ",
            "",
            "sub/",
            "./hello.txt",
            "sub/./nested.txt",
        ] {
            let error = workspace
                .execute(Some("workspace"), "fs.read", &json!({"path": path}))
                .expect_err("must reject path");
            assert!(
                matches!(error.code, "fs.invalid_path" | "fs.outside_root"),
                "{path:?} produced {}",
                error.code
            );
            assert!(
                !error
                    .message
                    .contains(dir.path().to_string_lossy().as_ref())
            );
        }
        for root_id in [None, Some(""), Some("workspace/.."), Some("default")] {
            let error = workspace
                .execute(root_id, "fs.list", &json!({"path": "."}))
                .expect_err("foreign root id");
            assert_eq!(error.code, "fs.outside_root");
        }
        let link = workspace
            .execute(
                Some("workspace"),
                "fs.read",
                &json!({"path": "missing.txt"}),
            )
            .expect_err("missing file");
        assert_eq!(link.code, "fs.not_found");
        assert!(!link.message.contains("missing.txt"));
        let dir_read = workspace
            .execute(Some("workspace"), "fs.read", &json!({"path": "sub"}))
            .expect_err("read directory");
        assert_eq!(dir_read.code, "fs.denied");
    }

    #[cfg(unix)]
    fn try_dir_link(link: &Path, target: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn try_dir_link(link: &Path, target: &Path) -> bool {
        if std::os::windows::fs::symlink_dir(target, link).is_ok() {
            return true;
        }
        // Unprivileged fallback: a directory junction needs no SeCreateSymbolicLinkPrivilege.
        std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|output| output.status.success())
    }

    #[cfg(not(any(unix, windows)))]
    fn try_dir_link(_link: &Path, _target: &Path) -> bool {
        false
    }

    #[test]
    fn post_open_revalidation_rejects_a_directory_swapped_for_an_escaping_link() {
        let (dir, workspace, _raw_root) = workspace();
        let root = workspace.root().expect("canonical root").to_path_buf();
        let sub = root.join("swapped-subdir");
        fs::create_dir_all(&sub).expect("create subdir");
        fs::write(sub.join("inside.txt"), b"inside").expect("write inside");
        let expected = fs::canonicalize(&sub).expect("canonical subdir");
        assert_eq!(revalidate_after_open(&root, &sub, &expected), Ok(()));

        fs::remove_dir_all(&sub).expect("remove subdir");
        let outside = dir.path().join("outside-revalidation");
        fs::create_dir_all(&outside).expect("outside dir");
        if !try_dir_link(&sub, &outside) {
            eprintln!("skipping swapped-link revalidation test: cannot create a link here");
            return;
        }
        let error = revalidate_after_open(&root, &sub, &expected)
            .expect_err("a swapped link escaping the root must be rejected");
        assert_eq!(error.code, "fs.outside_root");
    }

    #[test]
    fn directory_links_outside_the_root_are_rejected_and_never_followed_for_listing() {
        let (dir, workspace, root) = workspace();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("secret.txt"), b"top secret").expect("outside secret");
        let link = root.join("escape");
        if !try_dir_link(&link, &outside) {
            eprintln!("skipping link test: the environment cannot create a directory link");
            return;
        }
        // Listing the link itself resolves outside the root and is rejected.
        let error = workspace
            .execute(Some("workspace"), "fs.list", &json!({"path": "escape"}))
            .expect_err("listing an escaping link");
        assert_eq!(error.code, "fs.outside_root");
        // Reading through the link is rejected even though the relative path looks harmless.
        let error = workspace
            .execute(
                Some("workspace"),
                "fs.read",
                &json!({"path": "escape/secret.txt"}),
            )
            .expect_err("reading through an escaping link");
        assert_eq!(error.code, "fs.outside_root");
        // Listing the root still works and reports the link itself as a symlink, not a dir,
        // and never descends into it.
        let listing = workspace
            .execute(
                Some("workspace"),
                "fs.list",
                &json!({"path": ".", "limit": 200}),
            )
            .expect("list root with link");
        let escape = listing["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["name"] == "escape")
            .expect("link entry");
        assert_eq!(escape["kind"], "symlink");
        assert!(!listing.to_string().contains("secret.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn file_links_outside_the_root_are_rejected() {
        let (dir, workspace, root) = workspace();
        let outside = dir.path().join("outside-file.txt");
        fs::write(&outside, b"top secret").expect("outside file");
        std::os::unix::fs::symlink(&outside, root.join("escape.txt")).expect("file symlink");
        let error = workspace
            .execute(Some("workspace"), "fs.read", &json!({"path": "escape.txt"}))
            .expect_err("file symlink escape");
        assert_eq!(error.code, "fs.outside_root");
    }

    #[cfg(windows)]
    #[test]
    fn file_links_outside_the_root_are_rejected_when_the_os_permits_creating_them() {
        let (dir, workspace, root) = workspace();
        let outside = dir.path().join("outside-file.txt");
        fs::write(&outside, b"top secret").expect("outside file");
        if std::os::windows::fs::symlink_file(&outside, root.join("escape.txt")).is_err() {
            eprintln!("skipping file-symlink test: symlink privilege is not available");
            return;
        }
        let error = workspace
            .execute(Some("workspace"), "fs.read", &json!({"path": "escape.txt"}))
            .expect_err("file symlink escape");
        assert_eq!(error.code, "fs.outside_root");
    }

    #[test]
    fn sensitive_root_policy_rejects_system_directories_and_profile_roots() {
        let base = tempfile::tempdir().expect("tempdir").path().to_path_buf();
        let windir = base.join("windir");
        let program_files = base.join("program files");
        let program_data = base.join("program data");
        let users = base.join("users");
        let profile = users.join("alice");
        let sensitive = SensitivePaths {
            dirs: vec![
                (windir.clone(), "sensitive_windows_directory"),
                (program_files.clone(), "sensitive_program_files"),
                (program_data.clone(), "sensitive_program_data"),
            ],
            users_dir: Some(users.clone()),
            profile: Some(profile.clone()),
        };
        assert_eq!(
            root_is_sensitive(&windir, &sensitive),
            Some("sensitive_windows_directory")
        );
        assert_eq!(
            root_is_sensitive(&windir.join("System32"), &sensitive),
            Some("sensitive_windows_directory")
        );
        assert_eq!(
            root_is_sensitive(&program_files.join("Chiron"), &sensitive),
            Some("sensitive_program_files")
        );
        assert_eq!(
            root_is_sensitive(&program_data.join("Chiron"), &sensitive),
            Some("sensitive_program_data")
        );
        assert_eq!(
            root_is_sensitive(&users, &sensitive),
            Some("sensitive_user_profiles_directory")
        );
        assert_eq!(
            root_is_sensitive(&profile, &sensitive),
            Some("sensitive_user_profile_root")
        );
        assert_eq!(
            root_is_sensitive(&users.join("bob").join("docs"), &sensitive),
            Some("sensitive_other_user_profile")
        );
        assert_eq!(
            root_is_sensitive(&profile.join("Documents").join("work"), &sensitive),
            None
        );
        assert_eq!(
            root_is_sensitive(&base.join("other-work"), &sensitive),
            None
        );
    }
}
