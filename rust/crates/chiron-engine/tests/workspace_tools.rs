//! 工作区搜索与只读 Git 接口的真实端到端测试。
//!
//! 只使用真实临时目录与系统 `git`（`git init` / `add` / `commit`），不接触真实工作区或
//! 用户仓库。主机没有 git 时，Git 用例明确跳过并打印原因。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use chiron_engine::workspace::{
    GIT_MAX_DIFF_BYTES, GIT_MAX_STATUS_ENTRIES, GitRestoreAction, READ_FILE_MAX_BYTES,
    SEARCH_MAX_DEPTH, SEARCH_MAX_FILE_BYTES, SEARCH_MAX_LIMIT, SEARCH_MAX_QUERY_BYTES,
    SEARCH_MAX_RESULT_BYTES, SearchMatchKind, WORKSPACE_MUTATION_MAX_PATH_BYTES,
    WORKSPACE_MUTATION_MAX_SEGMENTS, WRITE_FILE_MAX_BYTES, Workspace, WorkspaceAccessError,
    WorkspaceEntryKind,
};

/// 测试用临时目录树；`Drop` 时删除。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "chiron-engine-workspace-tools-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).expect("create temp tree");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn open_fixture(label: &str) -> (TempDir, PathBuf, Workspace) {
    let tree = TempDir::new(label);
    let root = tree.path().join("workspace");
    fs::create_dir_all(&root).expect("create workspace root");
    let workspace = Workspace::open_existing(&root).expect("open workspace root");
    (tree, root, workspace)
}

fn write(root: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent directories");
    }
    fs::write(path, bytes).expect("write fixture file");
}

fn null_device() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// 在测试中运行 git；隔离全局/系统配置与外部 Git 环境，避免依赖开发机设置。
fn git(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn init_repo(root: &Path) -> bool {
    git(root, &["init", "-q"])
        && git(root, &["config", "user.name", "Chiron Test"])
        && git(
            root,
            &["config", "user.email", "chiron-test@example.invalid"],
        )
        && git(root, &["config", "commit.gpgsign", "false"])
        && git(root, &["config", "core.autocrlf", "false"])
}

/// 运行 git 并返回去掉首尾空白的 stdout（仅用于构造测试夹具）；失败时 panic。
fn git_stdout(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_device())
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

#[cfg(not(windows))]
fn create_file_link(original: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(original, link).is_ok()
}

#[cfg(windows)]
fn create_file_link(original: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(original, link).is_ok()
}

#[cfg(not(windows))]
fn create_dir_link(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> bool {
    if std::os::windows::fs::symlink_dir(target, link).is_ok() {
        return true;
    }
    // 目录联接（junction）不需要管理员权限，用来验证同样的逃逸边界。
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    matches!(status, Ok(status) if status.success()) && link.exists()
}

#[test]
fn search_finds_names_and_content_but_skips_sensitive_binary_and_large_files() {
    let (_tree, root, workspace) = open_fixture("search-sensitive");
    let root_text = root.to_string_lossy().into_owned();

    write(
        &root,
        "src/main.rs",
        "fn main() {\n    let Needle = 1;\n}\n",
    );
    write(&root, "docs/needle-notes.md", "nothing here\n");
    write(&root, "data.txt", "needle in content\n");
    write(&root, "binary.dat", b"needle\0hidden-secret");
    write(&root, "invalid-utf8.txt", b"needle\xff\xfe");
    let huge = format!("needle{}", "x".repeat(SEARCH_MAX_FILE_BYTES));
    write(&root, "huge.txt", huge);

    // 敏感路径：内容均命中查询，但任何名字或内容都不应出现在搜索结果中。
    write(&root, ".env", "API_TOKEN=needle-secret-value\n");
    write(&root, ".env.example", "needle example value\n");
    write(&root, ".git/config", "[core]\n\tmarker = needle-in-git\n");
    write(&root, ".git/needle-secret.txt", "needle-in-git\n");
    write(&root, ".ssh/id_rsa", "needle-in-ssh\n");
    write(&root, ".ssh/needle.txt", "needle-in-ssh\n");
    write(&root, "keys/server.key", "needle-in-key\n");
    write(&root, "keys/needle.pem", "needle-in-key\n");
    write(&root, "credentials.json", "needle-creds\n");
    write(&root, "secrets.yaml", "needle-secrets-yaml\n");
    write(&root, "notes/.npmrc", "needle-npmrc\n");

    let results = workspace
        .search_files(".", "needle", false, 8, 50)
        .expect("search workspace");
    assert_eq!(results.query, "needle");
    assert_eq!(results.path, ".");
    assert!(!results.case_sensitive);
    assert!(!results.truncated);
    assert!(
        results
            .matches
            .iter()
            .any(|item| item.kind == SearchMatchKind::Name && item.path == "docs/needle-notes.md"),
        "file-name match missing: {results:?}"
    );
    let source = results
        .matches
        .iter()
        .find(|item| item.path == "src/main.rs")
        .expect("case-insensitive content match");
    assert_eq!(source.line, Some(2));
    assert!(
        source
            .text
            .as_deref()
            .is_some_and(|text| text.contains("let Needle"))
    );
    assert!(
        results
            .matches
            .iter()
            .any(|item| item.path == "data.txt" && item.line == Some(1)),
        "plain content match missing: {results:?}"
    );

    let encoded = serde_json::to_string(&results).expect("encode results");
    assert!(!encoded.contains(&root_text), "host path leaked");
    for forbidden in [
        "needle-secret-value",
        "needle example value",
        "needle-in-git",
        "needle-in-ssh",
        "needle-in-key",
        "needle-creds",
        "needle-secrets-yaml",
        "needle-npmrc",
        "hidden-secret",
        ".env",
        ".git/",
        ".ssh/",
        "id_rsa",
        "server.key",
        "needle.pem",
        "credentials.json",
        "secrets.yaml",
        "binary.dat",
        "invalid-utf8.txt",
        "huge.txt",
    ] {
        assert!(
            !encoded.contains(forbidden),
            "leaked {forbidden:?}: {encoded}"
        );
    }

    // 大小写敏感搜索只命中 src/main.rs 中的 `Needle`。
    let exact = workspace
        .search_files(".", "Needle", true, 8, 50)
        .expect("case-sensitive search");
    assert_eq!(exact.matches.len(), 1, "{exact:?}");
    assert_eq!(exact.matches[0].path, "src/main.rs");

    // 显式指向敏感路径必须报错，而不是读出内容。
    for path in [
        ".env",
        ".env.example",
        ".git",
        ".git/config",
        ".ssh",
        ".ssh/id_rsa",
        "keys/server.key",
        "keys/needle.pem",
        "credentials.json",
        "secrets.yaml",
        "notes/.npmrc",
    ] {
        let error = workspace
            .search_files(path, "needle", false, 8, 50)
            .expect_err("sensitive search target must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidPath(_)),
            "{path}: {error:?}"
        );
        assert!(!error.to_string().contains(&root_text), "{path}: {error}");
        assert!(!error.to_string().contains("needle-secret-value"));
    }
}

#[test]
fn search_respects_depth_limit_result_size_and_root_boundaries() {
    let (tree, root, workspace) = open_fixture("search-bounds");
    let root_text = root.to_string_lossy().into_owned();

    write(&root, "deep/a/deep.txt", "deep-marker\n");
    let shallow = workspace
        .search_files(".", "deep-marker", false, 0, 50)
        .expect("depth 0 search");
    assert!(shallow.matches.is_empty(), "{shallow:?}");
    let deep = workspace
        .search_files(".", "deep-marker", false, 2, 50)
        .expect("depth 2 search");
    assert_eq!(deep.matches.len(), 1);
    assert_eq!(deep.matches[0].path, "deep/a/deep.txt");

    for index in 0..3 {
        write(&root, &format!("m{index}.txt"), "count-marker\n");
    }
    let limited = workspace
        .search_files(".", "count-marker", false, 8, 1)
        .expect("limited search");
    assert_eq!(limited.matches.len(), 1);
    assert!(limited.truncated);
    let complete = workspace
        .search_files(".", "count-marker", false, 8, 3)
        .expect("complete search");
    assert_eq!(complete.matches.len(), 3);
    assert!(!complete.truncated);

    // 足够多的长匹配行：结果必须压在 JSON 字节上限内，并带截断标记与行截断省略号。
    let long_line = format!("result-marker {}", "x".repeat(600));
    for index in 0..60 {
        write(
            &root,
            &format!("results/result-{index:02}.txt"),
            format!("{long_line}\n"),
        );
    }
    let bounded = workspace
        .search_files(".", "result-marker", false, 8, SEARCH_MAX_LIMIT)
        .expect("bounded search");
    let encoded = serde_json::to_string(&bounded).expect("encode bounded results");
    assert!(
        encoded.len() <= SEARCH_MAX_RESULT_BYTES,
        "result exceeded byte cap: {} > {SEARCH_MAX_RESULT_BYTES}",
        encoded.len()
    );
    assert!(bounded.truncated);
    assert!(!bounded.matches.is_empty());
    assert!(bounded.matches.len() < 60);
    for item in &bounded.matches {
        let text = item.text.as_deref().expect("content line");
        assert!(text.len() <= 512, "{text}");
        assert!(text.ends_with("..."), "{text}");
    }
    assert!(!encoded.contains(&root_text));

    // 非法路径（绝对路径、父目录、NUL）一律拒绝，且错误不带宿主机路径。
    let absolute = root.join("deep/a/deep.txt").to_string_lossy().into_owned();
    for path in [
        "../outside",
        "deep/../../outside",
        absolute.as_str(),
        "a\0b",
        "C:\\Windows\\win.ini",
    ] {
        let error = workspace
            .search_files(path, "x", false, 8, 50)
            .expect_err("unsafe search path must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidPath(_)),
            "{path:?}: {error:?}"
        );
        assert!(!error.to_string().contains(&root_text), "{path:?}: {error}");
    }
    let error = workspace
        .search_files("missing", "x", false, 8, 50)
        .expect_err("missing search root must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotFound(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains(&root_text));

    // 查询/深度/上限参数校验。
    let too_long = "q".repeat(SEARCH_MAX_QUERY_BYTES + 1);
    let invalid_arguments: Vec<(&str, String, bool, usize, usize)> = vec![
        (".", too_long, false, 8, 50),
        (".", "a\nb".to_owned(), false, 8, 50),
        (".", "a\rb".to_owned(), false, 8, 50),
        (".", "a\0b".to_owned(), false, 8, 50),
        (".", "x".to_owned(), false, SEARCH_MAX_DEPTH + 1, 50),
        (".", "x".to_owned(), false, 8, 0),
        (".", "x".to_owned(), false, 8, SEARCH_MAX_LIMIT + 1),
    ];
    for (path, query, case_sensitive, depth, limit) in invalid_arguments {
        let error = workspace
            .search_files(path, &query, case_sensitive, depth, limit)
            .expect_err("invalid search arguments must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidArgument(_)),
            "{path:?}/{query:?}/{depth}/{limit}: {error:?}"
        );
        assert!(!error.to_string().contains(&root_text));
    }
    let error = workspace
        .search_files("", "x", false, 8, 50)
        .expect_err("empty path must be rejected");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );

    // 符号链接/目录联接逃逸：遍历时不跟随，显式目标被拒绝。
    let outside = tree.path().join("outside");
    fs::create_dir_all(&outside).expect("create outside dir");
    write(&outside, "secret.txt", "outside-secret-value");
    let file_link = root.join("escape-file.txt");
    let file_linked = create_file_link(&outside.join("secret.txt"), &file_link);
    let dir_link = root.join("escape-dir");
    let dir_linked = create_dir_link(&outside, &dir_link);
    if !file_linked && !dir_linked {
        eprintln!("skipping link assertions: this host cannot create symlinks or junctions");
        return;
    }
    let linked = workspace
        .search_files(".", "outside-secret", false, 8, 200)
        .expect("search with links present");
    let encoded = serde_json::to_string(&linked).expect("encode linked search");
    assert!(
        linked.matches.is_empty(),
        "links must not be followed: {linked:?}"
    );
    assert!(!encoded.contains("outside-secret-value"));
    assert!(!encoded.contains("secret.txt"));
    if file_linked {
        let error = workspace
            .search_files("escape-file.txt", "outside-secret", false, 8, 50)
            .expect_err("file link target must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidPath(_)),
            "{error:?}"
        );
        assert!(!error.to_string().contains("outside-secret-value"));
        assert!(!error.to_string().contains(&root_text));
    }
    if dir_linked {
        for path in ["escape-dir", "escape-dir/secret.txt"] {
            let error = workspace
                .search_files(path, "outside-secret", false, 8, 50)
                .expect_err("directory link target must be rejected");
            assert!(
                matches!(error, WorkspaceAccessError::InvalidPath(_)),
                "{path}: {error:?}"
            );
            assert!(!error.to_string().contains("outside-secret-value"));
            assert!(!error.to_string().contains(&root_text));
        }
    }
}

#[test]
fn sensitive_paths_are_rejected_or_hidden_for_reads_lists_writes_and_search() {
    let (_tree, root, workspace) = open_fixture("sensitive-read-write");
    let root_text = root.to_string_lossy().into_owned();
    let sensitive = [
        (".git/config", "GIT-CONFIG-SECRET-MARKER"),
        (".env", "ENV-SECRET-MARKER"),
        (".ssh/id_rsa", "SSH-SECRET-MARKER"),
        ("secrets.json", "SECRETS-SECRET-MARKER"),
        ("foo.pem", "PEM-SECRET-MARKER"),
        ("notes/.env", "NESTED-ENV-SECRET-MARKER"),
    ];
    for &(path, marker) in &sensitive {
        write(&root, path, marker);
    }
    write(&root, "notes/safe.txt", "SAFE-CONTENT-MARKER\n");

    // 敏感文件已存在，read/write 都必须拒绝，且不能改动真实文件。
    for &(path, marker) in &sensitive {
        let error = workspace
            .read_text_file(path)
            .expect_err("sensitive read must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidPath(_)),
            "{path}: {error:?}"
        );
        assert!(error.to_string().contains("sensitive"), "{path}: {error}");
        assert!(!error.to_string().contains(marker), "{path}: {error}");
        assert!(!error.to_string().contains(&root_text), "{path}: {error}");

        let error = workspace
            .write_text_file(path, "OVERWRITE-MARKER")
            .expect_err("sensitive write must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidPath(_)),
            "{path}: {error:?}"
        );
        assert!(error.to_string().contains("sensitive"), "{path}: {error}");
        assert!(!error.to_string().contains("OVERWRITE-MARKER"));
        assert!(!error.to_string().contains(&root_text), "{path}: {error}");
        assert_eq!(
            fs::read_to_string(root.join(path)).expect("read sensitive fixture"),
            marker,
            "{path} must not be modified"
        );
    }

    // 根目录与多层列举都隐藏敏感目录/文件，不泄露名称或内容。
    let listing = workspace
        .list_entries(".", 3, 500)
        .expect("list workspace with sensitive entries");
    let encoded = serde_json::to_string(&listing).expect("encode listing");
    assert!(!encoded.contains(&root_text));
    assert!(
        listing
            .entries
            .iter()
            .any(|entry| entry.path == "notes/safe.txt"),
        "ordinary file must remain listed: {listing:?}"
    );
    for &(path, marker) in &sensitive {
        assert!(
            !encoded.contains(path),
            "{path} leaked in listing: {encoded}"
        );
        assert!(!encoded.contains(marker), "{marker} leaked in listing");
    }
    for path in [".git", ".ssh", ".env", "secrets.json", "foo.pem"] {
        let error = workspace
            .list_entries(path, 1, 10)
            .expect_err("explicit sensitive listing must be rejected");
        assert!(
            matches!(error, WorkspaceAccessError::InvalidPath(_)),
            "{path}: {error:?}"
        );
        assert!(error.to_string().contains("sensitive"), "{path}: {error}");
        assert!(!error.to_string().contains(&root_text), "{path}: {error}");
    }

    // 搜索不会返回敏感路径的文件名或内容，普通命中仍然存在。
    let results = workspace
        .search_files(".", "SECRET", false, 8, 100)
        .expect("search must skip sensitive paths");
    let encoded = serde_json::to_string(&results).expect("encode search results");
    assert!(!encoded.contains(&root_text));
    for (path, marker) in sensitive {
        assert!(
            !encoded.contains(path),
            "{path} leaked in search: {encoded}"
        );
        assert!(!encoded.contains(marker), "{marker} leaked in search");
    }
    for forbidden in [".git", ".ssh", ".env", "secrets.json", "foo.pem", "id_rsa"] {
        assert!(!encoded.contains(forbidden), "{forbidden} leaked in search");
    }
    let ordinary = workspace
        .search_files(".", "SAFE-CONTENT-MARKER", false, 8, 50)
        .expect("ordinary search must still work");
    assert_eq!(ordinary.matches.len(), 1, "{ordinary:?}");
    assert_eq!(ordinary.matches[0].path, "notes/safe.txt");

    // 普通文件读取/列举/搜索/覆盖写正常，且返回真实落盘内容。
    let safe = workspace
        .read_text_file("notes/safe.txt")
        .expect("read ordinary file");
    assert_eq!(safe.path, "notes/safe.txt");
    assert_eq!(safe.content, "SAFE-CONTENT-MARKER\n");
    let nested = workspace
        .list_entries("notes", 1, 10)
        .expect("list ordinary directory");
    assert_eq!(nested.entries.len(), 1, "{nested:?}");
    assert_eq!(nested.entries[0].path, "notes/safe.txt");
    let written = workspace
        .write_text_file("notes/safe.txt", "SAFE-UPDATED\n")
        .expect("overwrite ordinary file");
    assert_eq!(written.path, "notes/safe.txt");
    assert_eq!(written.content, "SAFE-UPDATED\n");
    assert_eq!(
        fs::read_to_string(root.join("notes/safe.txt")).expect("read ordinary file"),
        "SAFE-UPDATED\n"
    );
}

#[test]
fn git_status_and_diff_are_real_read_only_and_workspace_relative() {
    if !git_available() {
        eprintln!("skipping git status/diff test: git is not available on this host");
        return;
    }
    let (_tree, root, workspace) = open_fixture("git-real");
    let root_text = root.to_string_lossy().into_owned();
    write(&root, "tracked.txt", "line one\nline two\nline three\n");
    assert!(init_repo(&root), "git init must succeed");
    assert!(git(&root, &["add", "--", "tracked.txt"]));
    assert!(git(&root, &["commit", "-q", "-m", "initial"]));

    let clean = workspace.git_status().expect("clean status");
    assert!(clean.clean, "{clean:?}");
    assert!(clean.entries.is_empty());
    assert!(!clean.detached);
    assert!(!clean.truncated);
    let branch = clean.branch.clone().expect("branch after commit");
    let head = clean.head.clone().expect("HEAD after commit");
    assert_eq!(head.len(), 40, "{head}");
    assert!(head.chars().all(|c| c.is_ascii_hexdigit()), "{head}");
    assert!(
        !serde_json::to_string(&clean)
            .expect("encode status")
            .contains(&root_text),
        "host path leaked in status"
    );
    let clean_diff = workspace.git_diff(false).expect("clean diff");
    assert!(!clean_diff.staged);
    assert_eq!(clean_diff.diff, "");
    assert_eq!(clean_diff.bytes, 0);
    assert_eq!(clean_diff.limit, GIT_MAX_DIFF_BYTES);

    // 分离 HEAD：branch 为 None、detached 为 true；随后切回原分支。
    assert!(git(&root, &["checkout", "-q", "--detach", "HEAD"]));
    let detached = workspace.git_status().expect("detached status");
    assert!(detached.detached, "{detached:?}");
    assert!(detached.branch.is_none(), "{detached:?}");
    assert_eq!(detached.head.as_deref(), Some(head.as_str()));
    assert!(git(&root, &["checkout", "-q", branch.as_str()]));

    // 真实改动：一个未暂存修改、一个已暂存新文件、一个未跟踪文件。
    write(
        &root,
        "tracked.txt",
        "line one\nline TWO changed\nline three\n",
    );
    write(&root, "new.txt", "brand new\n");
    write(&root, "staged.txt", "staged content\n");
    assert!(git(&root, &["add", "--", "staged.txt"]));

    let status = workspace.git_status().expect("dirty status");
    assert!(!status.clean);
    assert!(!status.truncated);
    assert_eq!(status.branch.as_deref(), Some(branch.as_str()));
    let find = |path: &str| {
        status
            .entries
            .iter()
            .find(|entry| entry.path == path)
            .unwrap_or_else(|| panic!("missing status entry {path}: {status:?}"))
    };
    let tracked = find("tracked.txt");
    assert_eq!(tracked.status, ".M");
    assert!(!tracked.untracked);
    assert!(!tracked.conflicted);
    assert!(tracked.orig_path.is_none());
    let staged = find("staged.txt");
    assert_eq!(staged.status, "A.");
    assert!(!staged.untracked);
    let untracked = find("new.txt");
    assert_eq!(untracked.status, "??");
    assert!(untracked.untracked);
    assert!(
        !serde_json::to_string(&status)
            .expect("encode status")
            .contains(&root_text),
        "host path leaked in status entries"
    );

    let unstaged = workspace.git_diff(false).expect("unstaged diff");
    assert!(!unstaged.staged);
    assert!(
        unstaged
            .diff
            .contains("diff --git a/tracked.txt b/tracked.txt"),
        "{}",
        unstaged.diff
    );
    assert!(unstaged.diff.contains("-line two"), "{}", unstaged.diff);
    assert!(
        unstaged.diff.contains("+line TWO changed"),
        "{}",
        unstaged.diff
    );
    assert!(
        !unstaged.diff.contains("brand new"),
        "untracked files must not be in git diff: {}",
        unstaged.diff
    );
    assert!(
        !unstaged.diff.contains("staged content"),
        "staged files must not be in the unstaged diff: {}",
        unstaged.diff
    );
    assert_eq!(unstaged.bytes, unstaged.diff.len());
    assert_eq!(unstaged.limit, GIT_MAX_DIFF_BYTES);
    assert!(
        !unstaged.diff.contains(&root_text),
        "host path leaked in diff"
    );

    let staged_diff = workspace.git_diff(true).expect("staged diff");
    assert!(staged_diff.staged);
    assert!(
        staged_diff
            .diff
            .contains("diff --git a/staged.txt b/staged.txt"),
        "{}",
        staged_diff.diff
    );
    assert!(
        staged_diff.diff.contains("+staged content"),
        "{}",
        staged_diff.diff
    );
    assert!(
        !staged_diff.diff.contains("line TWO changed"),
        "working-tree changes must not be in the staged diff: {}",
        staged_diff.diff
    );

    // 只读：查询前后工作树与状态完全一致，index 未被刷新或写入。
    let before = fs::read(root.join("tracked.txt")).expect("read tracked file");
    let status_again = workspace.git_status().expect("status again");
    assert_eq!(status_again, status);
    assert_eq!(
        fs::read(root.join("tracked.txt")).expect("read tracked file"),
        before
    );
}

#[test]
fn git_status_and_diff_never_expose_sensitive_files() {
    if !git_available() {
        eprintln!("skipping git sensitive-path test: git is not available on this host");
        return;
    }
    let (_tree, root, workspace) = open_fixture("git-sensitive");
    write(&root, "src/keep.txt", "keep old\n");
    let sensitive = [
        (".env", "ENV-GIT-SECRET-1\n", "ENV-GIT-SECRET-2\n"),
        (".ssh/id_rsa", "SSH-GIT-SECRET-1\n", "SSH-GIT-SECRET-2\n"),
        (
            "secrets.json",
            "SECRETS-GIT-SECRET-1\n",
            "SECRETS-GIT-SECRET-2\n",
        ),
        ("foo.pem", "PEM-GIT-SECRET-1\n", "PEM-GIT-SECRET-2\n"),
    ];
    for &(path, before, _) in &sensitive {
        write(&root, path, before);
    }
    assert!(init_repo(&root), "git init must succeed");
    assert!(git(&root, &["add", "-A"]), "git add must succeed");
    assert!(git(&root, &["commit", "-q", "-m", "initial"]));
    // 仓库配置里放一个标记，证明 .git 内容也不会进入 status/diff 输出。
    assert!(git(
        &root,
        &["config", "chiron.testMarker", "GIT-CONFIG-SECRET"]
    ));

    write(&root, "src/keep.txt", "keep new\n");
    for &(path, _, after) in &sensitive {
        write(&root, path, after);
    }

    let status = workspace
        .git_status()
        .expect("status with sensitive changes");
    assert!(!status.clean);
    assert!(
        status.truncated,
        "hidden sensitive entries must mark the status incomplete: {status:?}"
    );
    assert_eq!(status.entries.len(), 1, "{status:?}");
    assert_eq!(status.entries[0].path, "src/keep.txt");
    let encoded = serde_json::to_string(&status).expect("encode status");
    for &(path, _, after) in &sensitive {
        assert!(
            !encoded.contains(path),
            "{path} leaked in status: {encoded}"
        );
        assert!(
            !encoded.contains(after),
            "sensitive content leaked in status"
        );
    }
    assert!(!encoded.contains("GIT-CONFIG-SECRET"));

    let diff = workspace.git_diff(false).expect("unstaged diff");
    assert!(
        diff.diff
            .contains("diff --git a/src/keep.txt b/src/keep.txt"),
        "{}",
        diff.diff
    );
    assert!(diff.diff.contains("+keep new"), "{}", diff.diff);
    assert_eq!(diff.bytes, diff.diff.len());
    for &(path, _, after) in &sensitive {
        assert!(
            !diff.diff.contains(path),
            "{path} leaked in diff: {}",
            diff.diff
        );
        assert!(
            !diff.diff.contains(after),
            "sensitive content leaked in diff"
        );
    }
    assert!(!diff.diff.contains("GIT-CONFIG-SECRET"));

    assert!(git(&root, &["add", "-A"]), "git add must succeed");
    let staged = workspace.git_diff(true).expect("staged diff");
    assert!(staged.staged);
    assert!(
        staged
            .diff
            .contains("diff --git a/src/keep.txt b/src/keep.txt"),
        "{}",
        staged.diff
    );
    for &(path, _, after) in &sensitive {
        assert!(!staged.diff.contains(path), "{path} leaked in staged diff");
        assert!(
            !staged.diff.contains(after),
            "sensitive content leaked in staged diff"
        );
    }
    assert!(!staged.diff.contains("GIT-CONFIG-SECRET"));

    let status_after_stage = workspace.git_status().expect("status after staging");
    assert_eq!(status_after_stage.entries.len(), 1);
    assert_eq!(status_after_stage.entries[0].path, "src/keep.txt");
    assert!(status_after_stage.truncated);
    assert!(!status_after_stage.clean);
}

#[test]
fn git_errors_are_explicit_for_non_repositories_nested_workspaces_and_escaped_worktrees() {
    if !git_available() {
        eprintln!("skipping git error test: git is not available on this host");
        return;
    }

    // 普通非仓库目录：明确 NotARepository，不返回空成功状态。
    let (_plain_tree, plain_root, plain) = open_fixture("git-nonrepo");
    write(&plain_root, "tracked.txt", "not a repository\n");
    let error = plain.git_status().expect_err("non-repo status must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotARepository(_)),
        "{error:?}"
    );
    let plain_text = plain_root.to_string_lossy().into_owned();
    assert!(!error.to_string().contains(&plain_text));
    let error = plain.git_diff(false).expect_err("non-repo diff must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotARepository(_)),
        "{error:?}"
    );

    // 工作区是外层仓库的子目录：不能把外层仓库当作工作区仓库。
    let nested_tree = TempDir::new("git-nested");
    let outer = nested_tree.path();
    assert!(init_repo(outer), "outer git init must succeed");
    write(outer, "outer-tracked.txt", "outer repo content\n");
    assert!(git(outer, &["add", "--", "outer-tracked.txt"]));
    assert!(git(outer, &["commit", "-q", "-m", "outer initial"]));
    let nested_root = outer.join("workspace");
    fs::create_dir_all(&nested_root).expect("create nested workspace");
    let nested = Workspace::open_existing(&nested_root).expect("open nested workspace");
    let error = nested.git_status().expect_err("nested status must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotARepository(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains("outer repo content"));
    assert!(!error.to_string().contains("outer-tracked.txt"));
    let error = nested.git_diff(false).expect_err("nested diff must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotARepository(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains("outer repo content"));
    assert!(!error.to_string().contains("outer-tracked.txt"));

    // core.worktree 把工作树指向工作区之外：仓库顶层校验必须拒绝，不能读到外部文件。
    let (_worktree_tree, worktree_root, worktree) = open_fixture("git-core-worktree");
    assert!(init_repo(&worktree_root));
    write(&worktree_root, "inside.txt", "inside\n");
    assert!(git(&worktree_root, &["add", "--", "inside.txt"]));
    assert!(git(&worktree_root, &["commit", "-q", "-m", "initial"]));
    let outside_worktree = worktree_root
        .parent()
        .expect("parent")
        .join("outside-worktree");
    fs::create_dir_all(&outside_worktree).expect("create outside worktree");
    write(&outside_worktree, "secret.txt", "OUTSIDE-GIT-SECRET");
    assert!(git(
        &worktree_root,
        &["config", "core.worktree", "../../outside-worktree"]
    ));
    let error = worktree
        .git_status()
        .expect_err("escaped core.worktree must be rejected");
    assert!(
        matches!(error, WorkspaceAccessError::NotARepository(_)),
        "{error:?}"
    );
    let text = error.to_string();
    assert!(!text.contains("OUTSIDE-GIT-SECRET"), "{text}");
    assert!(!text.contains("secret.txt"), "{text}");
    assert!(!text.contains(&worktree_root.to_string_lossy().into_owned()));
    let error = worktree
        .git_diff(false)
        .expect_err("escaped core.worktree diff must be rejected");
    assert!(
        matches!(error, WorkspaceAccessError::NotARepository(_)),
        "{error:?}"
    );
}

#[test]
fn git_status_truncates_entries_and_diff_rejects_oversized_output() {
    if !git_available() {
        eprintln!("skipping git bounds test: git is not available on this host");
        return;
    }

    // 初始仓库（无提交）+ 超过条目上限的未跟踪文件：head 为 None，条目截断。
    let (_many_tree, many_root, many) = open_fixture("git-many");
    assert!(init_repo(&many_root));
    for index in 0..(GIT_MAX_STATUS_ENTRIES + 1) {
        write(&many_root, &format!("u{index:04}.txt"), "untracked\n");
    }
    let status = many.git_status().expect("status with many entries");
    assert_eq!(status.entries.len(), GIT_MAX_STATUS_ENTRIES);
    assert!(status.truncated, "{status:?}");
    assert!(!status.clean);
    assert!(
        status.head.is_none(),
        "unborn HEAD must not be reported: {status:?}"
    );
    assert!(
        status.branch.is_some(),
        "unborn branch name expected: {status:?}"
    );
    assert!(!status.detached);
    assert!(status.entries.iter().all(|entry| entry.untracked));

    // 修改内容产生的 diff 超过字节上限：返回 TooLarge，而不是半截补丁或假成功。
    let (_big_tree, big_root, big) = open_fixture("git-big-diff");
    assert!(init_repo(&big_root));
    let size = GIT_MAX_DIFF_BYTES + 128 * 1024;
    write(&big_root, "large.txt", format!("{}\n", "a".repeat(size)));
    assert!(git(&big_root, &["add", "--", "large.txt"]));
    assert!(git(&big_root, &["commit", "-q", "-m", "large file"]));
    write(&big_root, "large.txt", format!("{}\n", "b".repeat(size)));
    let error = big.git_diff(false).expect_err("oversized diff must fail");
    assert!(
        matches!(error, WorkspaceAccessError::TooLarge(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains("bbbb"), "{error}");
    // 失败的 diff 没有改动工作树或 index：状态仍是未暂存修改。
    let status = big.git_status().expect("status after oversized diff");
    assert_eq!(status.entries.len(), 1, "{status:?}");
    assert_eq!(status.entries[0].path, "large.txt");
    assert_eq!(status.entries[0].status, ".M");
    assert_eq!(
        fs::read_to_string(big_root.join("large.txt"))
            .expect("read large file")
            .len(),
        size + 1
    );
}

#[test]
fn workbench_file_management_is_real_and_never_overwrites() {
    let (_tree, root, workspace) = open_fixture("manage-basic");
    let root_text = root.to_string_lossy().into_owned();
    fs::create_dir(root.join("docs")).expect("create docs dir");

    // 空文件创建是真实的零字节普通文件。
    let empty = workspace
        .create_empty_file("notes.txt")
        .expect("create empty file");
    assert_eq!(empty.path, "notes.txt");
    assert_eq!(empty.content, "");
    assert_eq!(empty.bytes, 0);
    assert_eq!(empty.limit, READ_FILE_MAX_BYTES);
    assert_eq!(fs::metadata(root.join("notes.txt")).unwrap().len(), 0);

    // 重复创建拒绝覆盖：既有内容保持不变。
    fs::write(root.join("notes.txt"), "keep me").expect("write keep marker");
    let error = workspace
        .create_empty_file("notes.txt")
        .expect_err("existing file must not be overwritten");
    assert!(
        matches!(error, WorkspaceAccessError::AlreadyExists(_)),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("notes.txt")).unwrap(),
        "keep me"
    );

    // 创建带内容的文本文件，返回写入后重新读取的真实文件。
    let created = workspace
        .create_text_file("docs/hello.md", "# 你好\n")
        .expect("create text file");
    assert_eq!(created.path, "docs/hello.md");
    assert_eq!(created.content, "# 你好\n");
    assert_eq!(created.bytes, "# 你好\n".len());
    assert_eq!(created.limit, READ_FILE_MAX_BYTES);
    assert_eq!(
        fs::read_to_string(root.join("docs/hello.md")).unwrap(),
        "# 你好\n"
    );
    let error = workspace
        .create_text_file("docs/hello.md", "replace?")
        .expect_err("existing text file must not be overwritten");
    assert!(
        matches!(error, WorkspaceAccessError::AlreadyExists(_)),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("docs/hello.md")).unwrap(),
        "# 你好\n"
    );

    // 目录创建是真实的，不能覆盖既有文件/目录。
    let dir = workspace
        .create_directory("projects")
        .expect("create directory");
    assert_eq!(dir.name, "projects");
    assert_eq!(dir.path, "projects");
    assert_eq!(dir.kind, WorkspaceEntryKind::Directory);
    assert_eq!(dir.size, None);
    assert!(root.join("projects").is_dir());
    let error = workspace
        .create_directory("projects")
        .expect_err("existing directory must not be overwritten");
    assert!(
        matches!(error, WorkspaceAccessError::AlreadyExists(_)),
        "{error:?}"
    );
    let error = workspace
        .create_text_file("projects", "x")
        .expect_err("directory must not be replaced by a file");
    assert!(
        matches!(error, WorkspaceAccessError::AlreadyExists(_)),
        "{error:?}"
    );
    let error = workspace
        .create_directory("notes.txt")
        .expect_err("file must not be replaced by a directory");
    assert!(
        matches!(error, WorkspaceAccessError::AlreadyExists(_)),
        "{error:?}"
    );

    // 父目录必须已存在，不递归创建缺失的父目录。
    let error = workspace
        .create_text_file("missing/child.txt", "x")
        .expect_err("missing parent must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotFound(_)),
        "{error:?}"
    );
    let error = workspace
        .create_directory("missing/child")
        .expect_err("missing parent must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotFound(_)),
        "{error:?}"
    );
    assert!(!root.join("missing").exists());

    // 大小与文本上限在落盘前生效。
    let oversized = "x".repeat(WRITE_FILE_MAX_BYTES + 1);
    let error = workspace
        .create_text_file("too-big.txt", &oversized)
        .expect_err("oversized content must fail");
    assert!(
        matches!(error, WorkspaceAccessError::TooLarge(_)),
        "{error:?}"
    );
    assert!(!root.join("too-big.txt").exists());
    let error = workspace
        .create_text_file("binary.txt", "a\0b")
        .expect_err("NUL content must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotText(_)),
        "{error:?}"
    );
    assert!(!root.join("binary.txt").exists());

    // 重命名/移动：文件可跨目录移动，目录可携带子项移动。
    let renamed = workspace
        .rename_entry("docs/hello.md", "notes-moved.md")
        .expect("rename file across directories");
    assert_eq!(renamed.from, "docs/hello.md");
    assert_eq!(renamed.to, "notes-moved.md");
    assert_eq!(renamed.kind, WorkspaceEntryKind::File);
    assert!(!root.join("docs/hello.md").exists());
    assert_eq!(
        fs::read_to_string(root.join("notes-moved.md")).unwrap(),
        "# 你好\n"
    );
    let moved = workspace
        .rename_entry("notes-moved.md", "docs/moved.md")
        .expect("move file back into a directory");
    assert_eq!(moved.to, "docs/moved.md");
    workspace
        .create_directory("tree")
        .expect("create tree directory");
    workspace
        .create_text_file("tree/child.txt", "child")
        .expect("create child file");
    let moved_dir = workspace
        .rename_entry("tree", "projects/tree")
        .expect("move directory with contents");
    assert_eq!(moved_dir.kind, WorkspaceEntryKind::Directory);
    assert_eq!(moved_dir.to, "projects/tree");
    assert!(!root.join("tree").exists());
    assert_eq!(
        fs::read_to_string(root.join("projects/tree/child.txt")).unwrap(),
        "child"
    );

    // 不覆盖已有目标；失败时源保持原样。
    write(&root, "target.txt", "target");
    let error = workspace
        .rename_entry("docs/moved.md", "target.txt")
        .expect_err("rename must not overwrite");
    assert!(
        matches!(error, WorkspaceAccessError::AlreadyExists(_)),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("docs/moved.md")).unwrap(),
        "# 你好\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("target.txt")).unwrap(),
        "target"
    );

    // 目标父目录缺失、源缺失、目录移入自身与根本身都拒绝，且不产生半成品。
    let error = workspace
        .rename_entry("docs/moved.md", "nope/moved.md")
        .expect_err("missing target parent must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotFound(_)),
        "{error:?}"
    );
    assert!(root.join("docs/moved.md").exists());
    assert!(!root.join("nope").exists());
    let error = workspace
        .rename_entry("nope.txt", "x.txt")
        .expect_err("missing source must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotFound(_)),
        "{error:?}"
    );
    let error = workspace
        .rename_entry("projects/tree", "projects/tree/tree")
        .expect_err("directory must not move into itself");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(root.join("projects/tree/child.txt").exists());
    for (from, to) in [
        (".", "moved-root"),
        ("docs/moved.md", "."),
        ("target.txt", "target.txt"),
    ] {
        let error = workspace
            .rename_entry(from, to)
            .expect_err("root or self rename must fail");
        assert!(
            matches!(
                error,
                WorkspaceAccessError::InvalidPath(_) | WorkspaceAccessError::AlreadyExists(_)
            ),
            "{from}->{to}: {error:?}"
        );
        assert!(!error.to_string().contains(&root_text));
    }
    assert!(root.exists());

    // 删除：只允许普通文件或空目录；非空目录保持完整。
    let error = workspace
        .delete_entry("projects/tree")
        .expect_err("non-empty directory must not be deleted");
    assert!(
        matches!(error, WorkspaceAccessError::NotEmpty(_)),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(root.join("projects/tree/child.txt")).unwrap(),
        "child"
    );
    let deleted_file = workspace
        .delete_entry("projects/tree/child.txt")
        .expect("delete file");
    assert_eq!(deleted_file.path, "projects/tree/child.txt");
    assert_eq!(deleted_file.kind, WorkspaceEntryKind::File);
    assert!(deleted_file.deleted);
    assert!(!root.join("projects/tree/child.txt").exists());
    let deleted_dir = workspace
        .delete_entry("projects/tree")
        .expect("delete empty directory");
    assert_eq!(deleted_dir.path, "projects/tree");
    assert_eq!(deleted_dir.kind, WorkspaceEntryKind::Directory);
    assert!(deleted_dir.deleted);
    assert!(!root.join("projects/tree").exists());
    let error = workspace
        .delete_entry("projects/tree")
        .expect_err("deleting a missing entry must fail");
    assert!(
        matches!(error, WorkspaceAccessError::NotFound(_)),
        "{error:?}"
    );
    let error = workspace
        .delete_entry(".")
        .expect_err("the workspace root must not be deleted");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(root.exists());

    // 非法名称/路径全部在工作台写操作中拒绝，且不创建任何东西。
    let invalid_paths: Vec<String> = vec![
        String::new(),
        ".".to_owned(),
        "../outside.txt".to_owned(),
        "docs/../../outside.txt".to_owned(),
        "/tmp/chiron-absolute.txt".to_owned(),
        "C:\\Windows\\chiron.txt".to_owned(),
        "\\\\server\\share\\chiron.txt".to_owned(),
        "a\0b".to_owned(),
        "CON".to_owned(),
        "aux.txt".to_owned(),
        "docs/trailing.".to_owned(),
        "docs/trailing ".to_owned(),
        "a:stream".to_owned(),
        "docs/bad?name.txt".to_owned(),
        "docs/bad<name.txt".to_owned(),
        "a".repeat(WORKSPACE_MUTATION_MAX_PATH_BYTES + 1),
        std::iter::repeat_n("deep", WORKSPACE_MUTATION_MAX_SEGMENTS + 1)
            .collect::<Vec<_>>()
            .join("/"),
    ];
    for path in &invalid_paths {
        let operations = [
            workspace.create_empty_file(path).map(|_| ()),
            workspace.create_directory(path).map(|_| ()),
            workspace.rename_entry(path, "safe-target.txt").map(|_| ()),
            workspace.rename_entry("target.txt", path).map(|_| ()),
            workspace.delete_entry(path).map(|_| ()),
        ];
        for result in operations {
            let error = result.expect_err("invalid path must be rejected");
            assert!(
                matches!(error, WorkspaceAccessError::InvalidPath(_)),
                "{path:?}: {error:?}"
            );
            assert!(!error.to_string().contains(&root_text), "{path:?}: {error}");
        }
    }
    assert!(!root.join("safe-target.txt").exists());
    assert!(!root.join("docs/trailing.").exists());
    assert!(!root.join("docs/trailing ").exists());

    // 敏感路径（根目录、目录内、文件名）拒绝创建、重命名与删除，原有内容不变。
    write(&root, ".env", "SECRET_VALUE=1");
    write(&root, ".ssh/id_rsa", "PRIVATE-KEY-MARKER");
    write(&root, ".git/config", "[core]");
    write(&root, "keys/server.key", "KEY-MARKER");
    write(
        &root,
        "credentials.json",
        "{\"token\":\"CREDENTIAL-MARKER\"}",
    );
    let sensitive = [
        ".env",
        ".ssh",
        ".ssh/id_rsa",
        ".git",
        ".git/config",
        "keys/server.key",
        "credentials.json",
    ];
    for path in sensitive {
        let expected = [
            workspace.create_empty_file(path).map(|_| ()),
            workspace.create_text_file(path, "x").map(|_| ()),
            workspace.create_directory(path).map(|_| ()),
            workspace.rename_entry(path, "leaked.txt").map(|_| ()),
            workspace.rename_entry("target.txt", path).map(|_| ()),
            workspace.delete_entry(path).map(|_| ()),
        ];
        for result in expected {
            let error = result.expect_err("sensitive path must be rejected");
            assert!(
                matches!(error, WorkspaceAccessError::InvalidPath(_)),
                "{path}: {error:?}"
            );
            let text = error.to_string();
            assert!(!text.contains(&root_text), "{path}: {text}");
            assert!(!text.contains("SECRET_VALUE"), "{path}: {text}");
            assert!(!text.contains("PRIVATE-KEY-MARKER"), "{path}: {text}");
            assert!(!text.contains("CREDENTIAL-MARKER"), "{path}: {text}");
        }
    }
    assert!(!root.join("leaked.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join(".env")).unwrap(),
        "SECRET_VALUE=1"
    );
    assert_eq!(
        fs::read_to_string(root.join(".ssh/id_rsa")).unwrap(),
        "PRIVATE-KEY-MARKER"
    );
    assert_eq!(
        fs::read_to_string(root.join("target.txt")).unwrap(),
        "target"
    );
}

#[test]
fn workbench_file_management_refuses_symlinks_junctions_and_escapes() {
    let (tree, root, workspace) = open_fixture("manage-links");
    let root_text = root.to_string_lossy().into_owned();
    let outside = tree.path().join("outside");
    fs::create_dir_all(&outside).expect("create outside dir");
    write(&outside, "secret.txt", "OUTSIDE-SECRET-MARKER");
    write(&root, "inside.txt", "INSIDE-ORIGINAL");

    let file_link = root.join("escape-file.txt");
    let dir_link = root.join("escape-dir");
    let file_linked = create_file_link(&outside.join("secret.txt"), &file_link);
    let dir_linked = create_dir_link(&outside, &dir_link);
    if !file_linked && !dir_linked {
        eprintln!("skipping link assertions: this host cannot create symlinks or junctions");
        return;
    }

    // 通过目录链接创建/重命名/删除都不得触达工作区外。
    let error = workspace
        .create_text_file("escape-dir/created.txt", "x")
        .expect_err("create through linked directory must fail");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(!outside.join("created.txt").exists());
    let error = workspace
        .create_directory("escape-dir/created-dir")
        .expect_err("mkdir through linked directory must fail");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(!outside.join("created-dir").exists());
    let error = workspace
        .rename_entry("inside.txt", "escape-dir/moved.txt")
        .expect_err("rename through linked directory must fail");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(!outside.join("moved.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("inside.txt")).unwrap(),
        "INSIDE-ORIGINAL"
    );

    if file_linked {
        for result in [
            workspace.create_empty_file("escape-file.txt").map(|_| ()),
            workspace
                .create_text_file("escape-file.txt", "x")
                .map(|_| ()),
            workspace.create_directory("escape-file.txt").map(|_| ()),
            workspace
                .rename_entry("escape-file.txt", "moved.txt")
                .map(|_| ()),
            workspace
                .rename_entry("inside.txt", "escape-file.txt")
                .map(|_| ()),
            workspace.delete_entry("escape-file.txt").map(|_| ()),
        ] {
            let error = result.expect_err("file symlink target must be rejected");
            assert!(
                matches!(error, WorkspaceAccessError::InvalidPath(_)),
                "{error:?}"
            );
            assert!(!error.to_string().contains(&root_text));
            assert!(!error.to_string().contains("OUTSIDE-SECRET-MARKER"));
        }
        assert_eq!(
            fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "OUTSIDE-SECRET-MARKER"
        );
        assert!(fs::symlink_metadata(&file_link).is_ok());
        assert_eq!(
            fs::read_to_string(root.join("inside.txt")).unwrap(),
            "INSIDE-ORIGINAL"
        );
    }

    if dir_linked {
        for result in [
            workspace
                .rename_entry("escape-dir", "moved-dir")
                .map(|_| ()),
            workspace.delete_entry("escape-dir").map(|_| ()),
            workspace.delete_entry("escape-dir/secret.txt").map(|_| ()),
        ] {
            let error = result.expect_err("directory link must be rejected");
            assert!(
                matches!(error, WorkspaceAccessError::InvalidPath(_)),
                "{error:?}"
            );
            assert!(!error.to_string().contains(&root_text));
        }
        assert!(
            fs::read_to_string(outside.join("secret.txt")).is_ok(),
            "outside target must survive rejected link deletions"
        );
        assert!(fs::symlink_metadata(&dir_link).is_ok());
    }

    // 指向工作区内部的链接同样不跟随：不能当作创建、移动或删除目标。
    let inside_link = root.join("inside-link.txt");
    if create_file_link(&root.join("inside.txt"), &inside_link) {
        for result in [
            workspace.create_empty_file("inside-link.txt").map(|_| ()),
            workspace
                .rename_entry("inside.txt", "inside-link.txt")
                .map(|_| ()),
            workspace
                .rename_entry("inside-link.txt", "renamed.txt")
                .map(|_| ()),
            workspace.delete_entry("inside-link.txt").map(|_| ()),
        ] {
            let error = result.expect_err("in-workspace symlink must not be followed");
            assert!(
                matches!(error, WorkspaceAccessError::InvalidPath(_)),
                "{error:?}"
            );
        }
        assert_eq!(
            fs::read_to_string(root.join("inside.txt")).unwrap(),
            "INSIDE-ORIGINAL"
        );
        assert!(!root.join("renamed.txt").exists());
    }
}

#[test]
fn concurrent_file_creates_never_overwrite_each_other() {
    let (_tree, root, workspace) = open_fixture("manage-race");
    let workspace = Arc::new(workspace);
    let writers = 8usize;
    let barrier = Arc::new(Barrier::new(writers));
    let mut handles = Vec::new();
    for index in 0..writers {
        let workspace = Arc::clone(&workspace);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let content = format!("writer-{index}");
            (workspace.create_text_file("race.txt", &content), content)
        }));
    }
    let mut winner = None;
    let mut successes = 0usize;
    let mut conflicts = 0usize;
    for handle in handles {
        let (result, content) = handle.join().expect("writer thread must not panic");
        match result {
            Ok(file) => {
                successes += 1;
                assert_eq!(file.content, content);
                winner = Some(content);
            }
            Err(error) => {
                assert!(
                    matches!(error, WorkspaceAccessError::AlreadyExists(_)),
                    "{error:?}"
                );
                conflicts += 1;
            }
        }
    }
    assert_eq!(successes, 1, "exactly one create must win");
    assert_eq!(conflicts, writers - 1, "all others must see already_exists");
    assert_eq!(
        fs::read_to_string(root.join("race.txt")).unwrap(),
        winner.expect("one writer must have won"),
        "the file must contain the winning writer's content"
    );
}

#[cfg(not(windows))]
fn filter_marker_command(marker: &Path) -> String {
    format!(": > '{}'", marker.display())
}

#[cfg(windows)]
fn filter_marker_command(marker: &Path) -> String {
    format!("cmd /C echo ran > \"{}\"", marker.display())
}

#[test]
fn git_operations_refuse_configured_filter_commands_before_running_them() {
    if !git_available() {
        eprintln!("skipping git filter test: git is not available on this host");
        return;
    }
    let (tree, root, workspace) = open_fixture("git-filter");
    write(&root, "tracked.txt", "before\n");
    write(&root, ".gitattributes", "*.txt filter=chiron-evil\n");
    assert!(init_repo(&root), "git init must succeed");
    assert!(
        git(&root, &["add", "--", "tracked.txt", ".gitattributes"]),
        "baseline add"
    );
    assert!(
        git(&root, &["commit", "-q", "-m", "initial"]),
        "baseline commit"
    );
    let marker = tree.path().join("filter-marker.txt");
    assert!(!marker.exists());
    let command = filter_marker_command(&marker);

    for key in [
        "filter.chiron-evil.clean",
        "filter.chiron-evil.smudge",
        "filter.chiron-evil.process",
    ] {
        assert!(
            git(&root, &["config", key, command.as_str()]),
            "configure {key}"
        );
        write(&root, "tracked.txt", "changed while filter configured\n");

        let error = workspace
            .git_commit("must not run", Some(&["tracked.txt".to_owned()]), false)
            .expect_err("git_commit must refuse a configured filter");
        assert!(
            matches!(&error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
            "{key}: {error:?}"
        );
        let status_error = workspace
            .git_status()
            .expect_err("git_status must also refuse a configured filter");
        assert!(
            matches!(&status_error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
            "{key}: {status_error:?}"
        );
        let diff_error = workspace
            .git_diff(false)
            .expect_err("git_diff must also refuse a configured filter");
        assert!(
            matches!(&diff_error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
            "{key}: {diff_error:?}"
        );
        assert!(
            workspace.git_log(None, None).is_err(),
            "{key}: git_log must also refuse a configured filter"
        );

        for action in [GitRestoreAction::Restore, GitRestoreAction::ResetHard] {
            let (paths, confirm) = match action {
                GitRestoreAction::Restore => (Some(vec!["tracked.txt".to_owned()]), false),
                GitRestoreAction::ResetHard => (None, true),
            };
            let restore_error = workspace
                .git_restore(action, paths.as_deref(), None, confirm)
                .expect_err("git_restore must refuse a configured filter");
            assert!(
                matches!(&restore_error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
                "{key} {action:?}: {restore_error:?}"
            );
        }
        assert!(
            !marker.exists(),
            "{key}: configured filter command must never execute"
        );
        assert!(git(&root, &["config", "--unset-all", key]), "unset {key}");
    }

    // 通过 include.path 引入的 filter 配置同样生效，也必须被拒绝。
    assert!(git(
        &root,
        &[
            "config",
            "--file",
            ".git/chiron-evil-config",
            "filter.chiron-included.clean",
            command.as_str(),
        ]
    ));
    assert!(git(
        &root,
        &["config", "include.path", "chiron-evil-config"]
    ));
    write(&root, "tracked.txt", "changed with included filter\n");
    let error = workspace
        .git_commit("must not run", Some(&["tracked.txt".to_owned()]), false)
        .expect_err("included filter config must be refused");
    assert!(
        matches!(&error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
        "{error:?}"
    );
    assert!(
        !marker.exists(),
        "included filter command must never execute"
    );
    assert!(git(&root, &["config", "--unset-all", "include.path"]));

    // `.gitattributes` 引用未配置的 filter 名是无害的：没有外部程序可执行。
    write(&root, "tracked.txt", "after filters were removed\n");
    let committed = workspace
        .git_commit(
            "without configured filters",
            Some(&["tracked.txt".to_owned()]),
            false,
        )
        .expect("commit without configured filters must succeed");
    assert!(!committed.commit.is_empty());
    assert!(
        !marker.exists(),
        "unconfigured filter attributes must not execute any program"
    );
    let status = workspace
        .git_status()
        .expect("status without configured filters must succeed");
    assert!(status.clean, "{status:?}");
}

#[cfg(windows)]
#[test]
fn windows_case_only_path_aliases_resolve_to_the_same_real_name() {
    let (_tree, root, workspace) = open_fixture("windows-case-alias");
    write(&root, "docs/guide.txt", "guide\n");
    write(&root, "credentials-prod.json", "secret\n");
    let read = workspace
        .read_text_file("DOCS/GUIDE.TXT")
        .expect("case-only alias must resolve to the same real name");
    assert_eq!(read.content, "guide\n");
    let error = workspace
        .read_text_file("CREDENTIALS-PROD.JSON")
        .expect_err("case-insensitive sensitive name must be rejected");
    assert!(
        matches!(error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
}

#[test]
fn multi_hard_link_files_are_refused_by_reads_searches_and_writes() {
    let (tree, root, workspace) = open_fixture("hard-link");
    let outside = tree.path().join("outside-secret.txt");
    fs::write(&outside, "HARDLINK-SECRET-CONTENT\n").expect("write outside secret");
    if fs::hard_link(&outside, root.join("innocent.txt")).is_err() {
        eprintln!("skipping hard link assertions: this host/filesystem cannot create hard links");
        return;
    }
    let outside_text = outside.to_string_lossy().into_owned();

    let error = workspace
        .read_text_file("innocent.txt")
        .expect_err("a hard-linked file must be refused");
    assert!(
        matches!(&error, WorkspaceAccessError::InvalidPath(message) if message.contains("hard link")),
        "{error:?}"
    );
    assert!(!error.to_string().contains("HARDLINK-SECRET-CONTENT"));
    assert!(!error.to_string().contains(&outside_text));

    let error = workspace
        .search_files("innocent.txt", "HARDLINK-SECRET-CONTENT", false, 0, 10)
        .expect_err("searching a hard-linked file must be refused");
    assert!(
        matches!(&error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains("HARDLINK-SECRET-CONTENT"));

    let content = workspace
        .search_files(".", "HARDLINK-SECRET-CONTENT", false, 8, 50)
        .expect("directory search must still work");
    assert!(content.matches.is_empty(), "{content:?}");
    let names = workspace
        .search_files(".", "innocent", false, 8, 50)
        .expect("name search must still work");
    assert!(
        names.matches.is_empty(),
        "hard-linked names must be hidden: {names:?}"
    );

    let error = workspace
        .write_text_file("innocent.txt", "pwned\n")
        .expect_err("writing through a hard link must be refused");
    assert!(
        matches!(&error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains(&outside_text));
    assert_eq!(
        fs::read_to_string(&outside).expect("read outside secret"),
        "HARDLINK-SECRET-CONTENT\n",
        "the file outside the workspace must not be modified"
    );

    // 普通单链接文件仍然可读写。
    write(&root, "ordinary.txt", "ordinary one\n");
    assert_eq!(
        workspace
            .read_text_file("ordinary.txt")
            .expect("read ordinary file")
            .content,
        "ordinary one\n"
    );
    workspace
        .write_text_file("ordinary.txt", "ordinary two\n")
        .expect("write ordinary file");
    assert_eq!(
        fs::read_to_string(root.join("ordinary.txt")).expect("read ordinary file"),
        "ordinary two\n"
    );
}

#[test]
fn git_operations_refuse_filters_configured_only_in_worktree_config() {
    if !git_available() {
        eprintln!("skipping git worktree filter test: git is not available on this host");
        return;
    }
    let (tree, root, workspace) = open_fixture("git-worktree-filter");
    write(&root, "tracked.txt", "before\n");
    write(
        &root,
        ".gitattributes",
        "*.txt filter=chiron-worktree-evil\n",
    );
    assert!(init_repo(&root), "git init must succeed");
    assert!(
        git(&root, &["add", "--", "tracked.txt", ".gitattributes"]),
        "baseline add"
    );
    assert!(
        git(&root, &["commit", "-q", "-m", "initial"]),
        "baseline commit"
    );
    // .git/config.worktree 只在启用 extensions.worktreeConfig 时生效；旧版 git 跳过本用例。
    if !git(&root, &["config", "extensions.worktreeConfig", "true"]) {
        eprintln!(
            "skipping git worktree filter test: this git cannot enable extensions.worktreeConfig"
        );
        return;
    }
    let worktree_config = root.join(".git").join("config.worktree");
    let marker = tree.path().join("worktree-filter-marker.txt");
    let command = filter_marker_command(&marker);
    assert!(!marker.exists());

    for key in [
        "filter.chiron-worktree-evil.clean",
        "filter.chiron-worktree-evil.smudge",
        "filter.chiron-worktree-evil.process",
    ] {
        assert!(
            git(
                &root,
                &[
                    "config",
                    "--file",
                    ".git/config.worktree",
                    key,
                    command.as_str(),
                ]
            ),
            "configure worktree {key}"
        );
        assert!(
            worktree_config.is_file(),
            "the filter must live in .git/config.worktree, not .git/config"
        );
        write(
            &root,
            "tracked.txt",
            "changed while worktree filter configured\n",
        );

        let error = workspace
            .git_commit("must not run", Some(&["tracked.txt".to_owned()]), false)
            .expect_err("git_commit must refuse a worktree-only filter");
        assert!(
            matches!(&error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
            "{key}: {error:?}"
        );
        let status_error = workspace
            .git_status()
            .expect_err("git_status must refuse a worktree-only filter");
        assert!(
            matches!(&status_error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
            "{key}: {status_error:?}"
        );
        let diff_error = workspace
            .git_diff(false)
            .expect_err("git_diff must refuse a worktree-only filter");
        assert!(
            matches!(&diff_error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
            "{key}: {diff_error:?}"
        );
        assert!(
            workspace.git_log(None, None).is_err(),
            "{key}: git_log must refuse a worktree-only filter"
        );
        for action in [GitRestoreAction::Restore, GitRestoreAction::ResetHard] {
            let (paths, confirm) = match action {
                GitRestoreAction::Restore => (Some(vec!["tracked.txt".to_owned()]), false),
                GitRestoreAction::ResetHard => (None, true),
            };
            let restore_error = workspace
                .git_restore(action, paths.as_deref(), None, confirm)
                .expect_err("git_restore must refuse a worktree-only filter");
            assert!(
                matches!(&restore_error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
                "{key} {action:?}: {restore_error:?}"
            );
        }
        assert!(
            !marker.exists(),
            "{key}: worktree filter command must never execute"
        );
        assert!(
            git(
                &root,
                &[
                    "config",
                    "--file",
                    ".git/config.worktree",
                    "--unset-all",
                    key,
                ]
            ),
            "unset worktree {key}"
        );
    }

    // 即使扩展被关闭、.git/config.worktree 已不生效，残留的 filter 配置仍保守拒绝。
    assert!(git(
        &root,
        &[
            "config",
            "--file",
            ".git/config.worktree",
            "filter.chiron-worktree-evil.clean",
            command.as_str(),
        ]
    ));
    assert!(git(
        &root,
        &["config", "extensions.worktreeConfig", "false"]
    ));
    let error = workspace
        .git_status()
        .expect_err("a residual worktree filter config must still be refused");
    assert!(
        matches!(&error, WorkspaceAccessError::InvalidArgument(message) if message.contains("filter")),
        "{error:?}"
    );
    assert!(
        !marker.exists(),
        "disabled worktree filter command must never execute"
    );
    assert!(git(
        &root,
        &[
            "config",
            "--file",
            ".git/config.worktree",
            "--unset-all",
            "filter.chiron-worktree-evil.clean",
        ]
    ));
    assert!(git(&root, &["config", "extensions.worktreeConfig", "true"]));

    // 没有 filter 配置时，工作区 Git 操作正常。
    write(
        &root,
        "tracked.txt",
        "after worktree filters were removed\n",
    );
    let committed = workspace
        .git_commit(
            "without worktree filters",
            Some(&["tracked.txt".to_owned()]),
            false,
        )
        .expect("commit without worktree filters must succeed");
    assert!(!committed.commit.is_empty());
    let status = workspace
        .git_status()
        .expect("status without worktree filters must succeed");
    assert!(status.clean, "{status:?}");
    assert!(!marker.exists());
}

#[test]
fn git_status_and_diff_fail_closed_for_deleted_short_name_paths() {
    if !git_available() {
        eprintln!("skipping git short-name test: git is not available on this host");
        return;
    }
    let (_tree, root, workspace) = open_fixture("git-short-name-deleted");
    assert!(init_repo(&root), "git init must succeed");
    write(&root, "keep.txt", "keep\n");
    write(&root, "plain.txt", "plain\n");
    write(
        &root,
        "credentials-prod.json",
        "SHORT-NAME-SECRET-CONTENT\n",
    );
    assert!(
        git(&root, &["add", "--", "keep.txt", "plain.txt"]),
        "baseline add"
    );
    let blob = git_stdout(&root, &["hash-object", "-w", "--", "credentials-prod.json"]);
    assert!(!blob.is_empty(), "hash-object must return a blob id");
    // 模拟经 8.3 短名把敏感 blob 记为跟踪路径的仓库。
    assert!(
        git(
            &root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("100644,{blob},CREDEN~1.JSO"),
            ]
        ),
        "add short-name index entry"
    );
    assert!(
        git(&root, &["commit", "-q", "-m", "track short-name alias"]),
        "commit fixture"
    );
    fs::remove_file(root.join("credentials-prod.json")).expect("remove sensitive fixture");
    fs::remove_file(root.join("plain.txt")).expect("remove ordinary fixture");

    let status = workspace
        .git_status()
        .expect("status with deleted tracked paths");
    let encoded = serde_json::to_string(&status).expect("encode status");
    assert!(
        status
            .entries
            .iter()
            .all(|entry| entry.path != "CREDEN~1.JSO"
                && entry.orig_path.as_deref() != Some("CREDEN~1.JSO")),
        "short-name alias leaked in status: {encoded}"
    );
    assert!(
        status.entries.iter().all(|entry| entry.path != "plain.txt"),
        "unresolvable tracked paths must fail closed in status: {encoded}"
    );
    assert!(
        status.truncated,
        "hidden deleted entries must mark status incomplete: {encoded}"
    );
    assert!(!status.clean, "{encoded}");
    assert!(!encoded.contains("SHORT-NAME-SECRET-CONTENT"));

    let error = workspace
        .git_diff(false)
        .expect_err("diff of a deleted short-name path must be refused");
    assert!(
        matches!(&error, WorkspaceAccessError::InvalidPath(_)),
        "{error:?}"
    );
    assert!(!error.to_string().contains("SHORT-NAME-SECRET-CONTENT"));
    assert!(!error.to_string().contains("CREDEN~1.JSO"));
}
