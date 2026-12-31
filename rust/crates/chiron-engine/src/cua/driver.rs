//! 运行时 `cua-driver` 包清单（`resources/cua-driver/manifest.json`）解析、固定清单校验与
//! 逐文件完整性校验。
//!
//! 生产代码只接受随包分发的 `manifest.json`：它的字节数与 SHA-256 被编译进本 crate
//! （[`CUA_DRIVER_MANIFEST_SHA256`] / [`CUA_DRIVER_MANIFEST_BYTES`]），所以替换清单本身也会
//! 失败。清单通过后，再逐个校验 `win32-x64/` 下清单列出的每个文件（存在、字节数、SHA-256）。
//! 任何缺失/不符都返回结构化 `cua_unavailable.*` 错误，调用方不得启动驱动。
//!
//! 显式注入（开发/测试）用 [`DriverPackageTrust::UnpinnedDev`] 跳过“清单自身固定值”这一层，
//! 其余校验（版本、平台、文件集合、逐文件哈希）完全相同。该模式只在开发/测试的显式注入
//! 路径使用，生产入口永远使用 [`DriverPackageTrust::Pinned`]。
//!
//! 本模块只读文件，不启动进程；驱动启动仍由 [`super::CuaHost`] 负责（它还会在每次启动
//! 会话前重新校验 `cua-driver.exe` 的字节数与 SHA-256）。

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::consent::CuaPolicy;
use super::{CUA_DRIVER_VERSION, CuaError, CuaErrorCode, DriverManifest, capability_name};

/// 清单里的固定平台目录名。
pub const CUA_DRIVER_PLATFORM: &str = "win32-x64";
/// 驱动包清单文件名（位于包根目录）。
pub const CUA_DRIVER_MANIFEST_FILE: &str = "manifest.json";
/// 随包驱动包相对安装根目录的固定位置。
pub const CUA_DRIVER_PACKAGE_RELATIVE_DIR: &str = "resources/cua-driver";
/// 驱动包内固定平台目录与主可执行文件。
pub const CUA_DRIVER_EXE_RELATIVE_PATH: &str = "win32-x64/cua-driver.exe";
/// 驱动包内固定平台目录与 UIA helper 可执行文件。
pub const CUA_DRIVER_UIA_RELATIVE_PATH: &str = "win32-x64/cua-driver-uia.exe";
/// 清单期望的 `--version` 输出。
pub const CUA_DRIVER_VERSION_OUTPUT: &str = "cua-driver 0.73.7";
/// 固定清单（`resources/cua-driver/manifest.json`，6388 字节）的 SHA-256。
pub const CUA_DRIVER_MANIFEST_SHA256: &str =
    "b66a0bc239dea6d4f09a318f0ef4af68372d86be245b9b02b1e737f6d041ffae";
/// 固定清单的字节数。
pub const CUA_DRIVER_MANIFEST_BYTES: u64 = 6388;
/// 固定清单里的主程序字节数（`win32-x64/cua-driver.exe`）。
pub const CUA_DRIVER_EXE_BYTES: u64 = 33_989_968;
/// 固定清单里的主程序 SHA-256。
pub const CUA_DRIVER_EXE_SHA256: &str =
    "343d6e7667e2851e3c914c43bbdc9589220c9369e686665595c49f868e185042";

/// 清单信任模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverPackageTrust {
    /// 生产：`manifest.json` 的字节数/SHA-256 必须等于本 crate 编译进去的固定值。
    Pinned,
    /// 仅开发/测试的显式注入：不校验清单自身的固定哈希，但仍校验版本、平台与所有文件。
    UnpinnedDev,
}

/// 清单里的一个运行时文件（`win32-x64/` 下的相对路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverPackageFile {
    /// 相对包根目录的路径，固定为 `win32-x64/<文件名>`。
    pub relative_path: String,
    /// 字节数。
    pub bytes: u64,
    /// 64 位十六进制 SHA-256。
    pub sha256: String,
}

/// 解析后的驱动包清单（只保留运行时校验需要的字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverPackageManifest {
    /// 清单 schema 版本（必须为 1）。
    pub schema_version: u64,
    /// 包名（必须为 `cua-driver`）。
    pub name: String,
    /// 版本（必须等于 [`CUA_DRIVER_VERSION`]）。
    pub version: String,
    /// 平台（必须为 `win32-x64`）。
    pub platform: String,
    /// 运行时文件列表。
    pub files: Vec<DriverPackageFile>,
}

impl DriverPackageManifest {
    /// 解析并校验清单（不做文件 I/O，不校验清单自身的固定哈希）。
    pub fn parse(bytes: &[u8]) -> Result<Self, CuaError> {
        let value: Value = serde_json::from_slice(bytes).map_err(|_| manifest_invalid())?;
        let object = value.as_object().ok_or_else(manifest_invalid)?;
        let schema_version = object
            .get("schemaVersion")
            .and_then(Value::as_u64)
            .ok_or_else(manifest_invalid)?;
        if schema_version != 1 {
            return Err(manifest_invalid());
        }
        let name = string_field(object, "name")?;
        if name != "cua-driver" {
            return Err(manifest_invalid());
        }
        let version = string_field(object, "version")?;
        if version != CUA_DRIVER_VERSION {
            return Err(CuaError::driver_version_mismatch());
        }
        let platform = string_field(object, "platform")?;
        if platform != CUA_DRIVER_PLATFORM {
            return Err(manifest_invalid());
        }
        if let Some(output) = object.get("versionOutput") {
            if output.as_str() != Some(CUA_DRIVER_VERSION_OUTPUT) {
                return Err(manifest_invalid());
            }
        }
        let entries = object
            .get("files")
            .and_then(Value::as_array)
            .ok_or_else(manifest_invalid)?;
        if entries.is_empty() || entries.len() > 64 {
            return Err(manifest_invalid());
        }
        let mut files: Vec<DriverPackageFile> = Vec::with_capacity(entries.len());
        for entry in entries {
            let entry = entry.as_object().ok_or_else(manifest_invalid)?;
            let path = string_field(entry, "path")?;
            let name = path
                .strip_prefix("win32-x64/")
                .ok_or_else(manifest_invalid)?;
            if name.is_empty()
                || name.len() > 128
                || name == "."
                || name == ".."
                || name.contains(['/', '\\', ':'])
                || name.chars().any(|character| character.is_control())
                || !name.is_ascii()
            {
                return Err(manifest_invalid());
            }
            let bytes = entry
                .get("bytes")
                .and_then(Value::as_u64)
                .filter(|bytes| *bytes > 0)
                .ok_or_else(manifest_invalid)?;
            let sha256 = string_field(entry, "sha256")?;
            if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(manifest_invalid());
            }
            if files.iter().any(|existing| existing.relative_path == path) {
                return Err(manifest_invalid());
            }
            files.push(DriverPackageFile {
                relative_path: path.to_owned(),
                bytes,
                sha256: sha256.to_owned(),
            });
        }
        for required in [CUA_DRIVER_EXE_RELATIVE_PATH, CUA_DRIVER_UIA_RELATIVE_PATH] {
            if !files.iter().any(|file| file.relative_path == required) {
                return Err(manifest_invalid());
            }
        }
        Ok(Self {
            schema_version,
            name: name.to_owned(),
            version: version.to_owned(),
            platform: platform.to_owned(),
            files,
        })
    }
}

fn manifest_invalid() -> CuaError {
    CuaError::new(
        CuaErrorCode::DriverManifestInvalid,
        "the cua-driver package manifest is malformed, incomplete, or for a different platform",
    )
}

fn string_field<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, CuaError> {
    object
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(manifest_invalid)
}

/// 已通过清单解析（以及按信任模式校验）的驱动包；[`DriverPackage::load_verified`] 还会校验
/// 清单列出的全部文件。
#[derive(Debug, Clone)]
pub struct DriverPackage {
    root: PathBuf,
    manifest: DriverPackageManifest,
    manifest_sha256: String,
}

impl DriverPackage {
    /// 读取 `root/manifest.json`，按 `trust` 校验清单自身，解析并校验版本/平台/文件集合，
    /// 然后逐个校验 `win32-x64/` 下清单列出的文件（存在、字节数、SHA-256）。
    ///
    /// 清单缺失 → `cua_unavailable.driver_missing`；清单被替换/文件不符 →
    /// `cua_unavailable.driver_integrity_mismatch`；清单格式/平台不对 →
    /// `cua_unavailable.driver_manifest_invalid`；版本不符 →
    /// `cua_unavailable.driver_version_mismatch`。任何错误都不得启动驱动。
    pub fn load_verified(root: &Path, trust: DriverPackageTrust) -> Result<Self, CuaError> {
        let manifest_path = root.join(CUA_DRIVER_MANIFEST_FILE);
        let bytes = std::fs::read(&manifest_path).map_err(|_| CuaError::driver_missing())?;
        if trust == DriverPackageTrust::Pinned
            && (bytes.len() as u64 != CUA_DRIVER_MANIFEST_BYTES
                || !super::sha256_hex(&bytes).eq_ignore_ascii_case(CUA_DRIVER_MANIFEST_SHA256))
        {
            return Err(CuaError::driver_integrity_mismatch());
        }
        let manifest_sha256 = super::sha256_hex(&bytes);
        let manifest = DriverPackageManifest::parse(&bytes)?;
        let package = Self {
            root: root.to_path_buf(),
            manifest,
            manifest_sha256,
        };
        package.verify_files()?;
        Ok(package)
    }

    /// 包根目录（包含 `manifest.json` 与 `win32-x64/`）。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 解析后的清单。
    pub fn manifest(&self) -> &DriverPackageManifest {
        &self.manifest
    }

    /// 本次读取的 `manifest.json` 字节的 SHA-256（小写十六进制）。
    pub fn manifest_sha256(&self) -> &str {
        &self.manifest_sha256
    }

    /// 主可执行文件绝对路径。
    pub fn driver_exe(&self) -> PathBuf {
        self.root.join(CUA_DRIVER_EXE_RELATIVE_PATH)
    }

    /// UIA helper 绝对路径。
    pub fn uia_helper(&self) -> PathBuf {
        self.root.join(CUA_DRIVER_UIA_RELATIVE_PATH)
    }

    /// 重新校验清单列出的全部文件（存在、字节数、SHA-256）。
    pub fn verify_files(&self) -> Result<(), CuaError> {
        for file in &self.manifest.files {
            let path = self.root.join(&file.relative_path);
            let metadata = std::fs::metadata(&path).map_err(|_| CuaError::driver_missing())?;
            if !metadata.is_file() {
                return Err(CuaError::driver_missing());
            }
            if metadata.len() != file.bytes {
                return Err(CuaError::driver_integrity_mismatch());
            }
            let bytes = std::fs::read(&path).map_err(|_| CuaError::driver_missing())?;
            if bytes.len() as u64 != file.bytes
                || !super::sha256_hex(&bytes).eq_ignore_ascii_case(&file.sha256)
            {
                return Err(CuaError::driver_integrity_mismatch());
            }
        }
        Ok(())
    }

    /// 生成交给 [`super::CuaHost`] 的主程序单文件固定清单（固定版本/固定相对路径）。
    pub fn driver_manifest(&self) -> Result<DriverManifest, CuaError> {
        let exe = self
            .manifest
            .files
            .iter()
            .find(|file| file.relative_path == CUA_DRIVER_EXE_RELATIVE_PATH)
            .ok_or_else(manifest_invalid)?;
        Ok(DriverManifest::pinned(&exe.sha256, exe.bytes))
    }
}

/// `cua-driver 0.73.7` 通过 `tools/list` 暴露的全部本地工具名（按名称排序的快照）。
///
/// 这是清单/白名单的依据：不在该快照里的驱动工具永远不该出现在 [`CuaPolicy`] 中。
pub const CUA_DRIVER_0_73_7_TOOLS: [&str; 63] = [
    "bring_to_front",
    "browser_click",
    "browser_dialog",
    "browser_download",
    "browser_motion_policy",
    "browser_navigate",
    "browser_pointer",
    "browser_prepare",
    "browser_select",
    "browser_set_input_files",
    "browser_type",
    "check_for_update",
    "check_permissions",
    "click",
    "clipboard_read",
    "clipboard_write",
    "debug_window_info",
    "double_click",
    "drag",
    "end_session",
    "get_accessibility_tree",
    "get_agent_cursor_state",
    "get_browser_state",
    "get_config",
    "get_cursor_position",
    "get_desktop_state",
    "get_guide",
    "get_recording_state",
    "get_screen_size",
    "get_session",
    "get_window_state",
    "health_report",
    "hotkey",
    "install_extension",
    "install_ffmpeg",
    "invoke_menu",
    "kill_app",
    "launch_app",
    "list_apps",
    "list_sessions",
    "list_windows",
    "move_cursor",
    "page",
    "parse_visual_regions",
    "press_key",
    "replay_trajectory",
    "right_click",
    "run_script",
    "run_steps",
    "scroll",
    "set_agent_cursor_badge",
    "set_agent_cursor_enabled",
    "set_agent_cursor_motion",
    "set_agent_cursor_theme",
    "set_config",
    "set_value",
    "set_window_frame",
    "start_recording",
    "start_session",
    "stop_recording",
    "type_text",
    "verify_state",
    "zoom",
];

/// 默认允许的能力对应的本地工具名（`cua-driver 0.73.7` 已静态审查过的保守子集）。
///
/// 全部调用仍需设备本地逐次同意（默认策略只允许 `once`）。以下工具**不在**默认集合里：
/// `run_script` / `run_steps`（脚本或批量动作会绕过逐能力判断）、`launch_app` / `kill_app`
/// （进程生命周期）、`clipboard_read` / `clipboard_write`（剪贴板敏感数据）、`set_config`
/// （持久配置）、`install_extension` / `install_ffmpeg` / `check_for_update`（安装/联网）、
/// `browser_navigate` / `browser_download` / `browser_set_input_files`（任意 URL/文件外发）、
/// `start_recording` / `replay_trajectory`（录制/重放）。需要开放它们时应单独审查并由上层
/// 显式构造更宽的 [`CuaPolicy`]，不要直接改这个默认集合。
pub const CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS: [&str; 48] = [
    "bring_to_front",
    "browser_click",
    "browser_dialog",
    "browser_motion_policy",
    "browser_pointer",
    "browser_prepare",
    "browser_select",
    "browser_type",
    "check_permissions",
    "click",
    "debug_window_info",
    "double_click",
    "drag",
    "end_session",
    "get_accessibility_tree",
    "get_agent_cursor_state",
    "get_browser_state",
    "get_config",
    "get_cursor_position",
    "get_desktop_state",
    "get_guide",
    "get_recording_state",
    "get_screen_size",
    "get_session",
    "get_window_state",
    "health_report",
    "hotkey",
    "invoke_menu",
    "list_apps",
    "list_sessions",
    "list_windows",
    "move_cursor",
    "page",
    "parse_visual_regions",
    "press_key",
    "right_click",
    "scroll",
    "set_agent_cursor_badge",
    "set_agent_cursor_enabled",
    "set_agent_cursor_motion",
    "set_agent_cursor_theme",
    "set_value",
    "set_window_frame",
    "start_session",
    "stop_recording",
    "type_text",
    "verify_state",
    "zoom",
];

/// `cua-driver 0.73.7` 中按本地名标记为高风险的本地工具（按名称排序）。
///
/// 这些工具能注入输入、修改值/配置、运行脚本或批量动作、启动/结束进程、读写剪贴板、
/// 控制浏览器或录制/重放；**无论** [`CuaPolicy`] 的 `high_risk_tools` 是否包含它们，
/// [`CuaPolicy::scopes_for`] 都只允许 `once`（session/permanent 一律拒绝）。默认允许集合
/// 里不包含的 run_script/run_steps/launch_app/kill_app/clipboard_*/browser_navigate 等也
/// 在这一快照里，避免上层放宽 allowlist 时忘记同时收紧 scope。
pub const CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS: [&str; 44] = [
    "bring_to_front",
    "browser_click",
    "browser_dialog",
    "browser_download",
    "browser_motion_policy",
    "browser_navigate",
    "browser_pointer",
    "browser_prepare",
    "browser_select",
    "browser_set_input_files",
    "browser_type",
    "check_for_update",
    "click",
    "clipboard_read",
    "clipboard_write",
    "double_click",
    "drag",
    "end_session",
    "hotkey",
    "install_extension",
    "install_ffmpeg",
    "invoke_menu",
    "kill_app",
    "launch_app",
    "move_cursor",
    "page",
    "press_key",
    "replay_trajectory",
    "right_click",
    "run_script",
    "run_steps",
    "scroll",
    "set_agent_cursor_badge",
    "set_agent_cursor_enabled",
    "set_agent_cursor_motion",
    "set_agent_cursor_theme",
    "set_config",
    "set_value",
    "set_window_frame",
    "start_recording",
    "start_session",
    "stop_recording",
    "type_text",
    "zoom",
];

/// 能力名（`cua-driver_<localName>`）是否属于内建高风险快照。去掉一次前缀后按本地名匹配；
/// 内置工具/测试假工具不在快照里，不受影响。
pub fn is_builtin_high_risk(capability: &str) -> bool {
    let local = capability
        .strip_prefix(super::CUA_CAPABILITY_PREFIX)
        .unwrap_or(capability);
    CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS.contains(&local)
}

/// 生产默认的 `CuaPolicy`：只允许 [`CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS`] 中的工具，能力名
/// 统一为 `cua-driver_<localName>`；scope 只允许 `once`、默认 scope `once`、审批超时 60s。
///
/// 该策略本身不代表“安全隔离”：CUA 仍以当前用户权限运行、可读取屏幕与任意应用、可联网。
/// 凭据隔离/离线等要求必须由 [`super::IsolationPolicy`] 表达并被 fail-closed 拒绝。
pub fn default_driver_policy() -> CuaPolicy {
    CuaPolicy::allowing(
        CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS
            .iter()
            .map(|tool| capability_name(tool)),
    )
    .with_high_risk(
        CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS
            .iter()
            .map(|tool| capability_name(tool)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_and_default_tool_snapshots_are_sorted_subsets() {
        assert_eq!(CUA_DRIVER_0_73_7_TOOLS.len(), 63);
        assert_eq!(CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS.len(), 48);
        for window in CUA_DRIVER_0_73_7_TOOLS.windows(2) {
            assert!(window[0] < window[1], "known tools must be sorted & unique");
        }
        for window in CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS.windows(2) {
            assert!(
                window[0] < window[1],
                "default-allowed tools must be sorted & unique"
            );
        }
        for tool in CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS {
            assert!(
                CUA_DRIVER_0_73_7_TOOLS.contains(&tool),
                "{tool} must be in the known snapshot"
            );
        }
        for excluded in [
            "run_script",
            "run_steps",
            "install_extension",
            "install_ffmpeg",
            "check_for_update",
            "browser_navigate",
            "browser_download",
            "browser_set_input_files",
            "set_config",
            "launch_app",
            "kill_app",
            "clipboard_read",
            "clipboard_write",
            "start_recording",
            "replay_trajectory",
        ] {
            assert!(CUA_DRIVER_0_73_7_TOOLS.contains(&excluded));
            assert!(!CUA_DRIVER_0_73_7_DEFAULT_ALLOWED_TOOLS.contains(&excluded));
        }
    }

    #[test]
    fn default_policy_is_once_only() {
        let policy = default_driver_policy();
        assert_eq!(
            policy.scopes_for("cua-driver_click"),
            vec![super::super::ConsentScope::Once]
        );
        assert!(!policy.tool_allowed("cua-driver_run_script"));
        assert!(!policy.tool_allowed("cua-driver_launch_app"));
        assert!(policy.tool_allowed("cua-driver_click"));
        assert_eq!(policy.default_scope, super::super::ConsentScope::Once);
        // 输入/点击/剪贴板/浏览器等内建高风险工具即使在宽松策略里也只允许 once。
        for tool in [
            "type_text",
            "set_value",
            "click",
            "scroll",
            "run_script",
            "run_steps",
            "launch_app",
            "kill_app",
            "clipboard_read",
            "clipboard_write",
            "browser_navigate",
            "browser_type",
            "browser_click",
        ] {
            let capability = capability_name(tool);
            assert!(
                policy.is_high_risk(&capability),
                "{capability} must be high risk"
            );
            let permissive = super::super::CuaPolicy::allowing([capability.as_str()])
                .with_scopes(super::super::ConsentScope::ALL);
            assert_eq!(
                permissive.scopes_for(&capability),
                vec![super::super::ConsentScope::Once],
                "{capability} must be once only"
            );
        }
        for tool in ["get_screen_size", "list_windows", "get_accessibility_tree"] {
            let capability = capability_name(tool);
            assert!(
                !policy.is_high_risk(&capability),
                "read-only {capability} must not be high risk"
            );
        }
    }

    #[test]
    fn high_risk_snapshot_is_sorted_and_known() {
        assert_eq!(CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS.len(), 44);
        for window in CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS.windows(2) {
            assert!(
                window[0] < window[1],
                "high-risk tools must be sorted & unique"
            );
        }
        for tool in CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS {
            assert!(
                CUA_DRIVER_0_73_7_TOOLS.contains(&tool),
                "{tool} must be in the known snapshot"
            );
        }
        for read_only in [
            "get_screen_size",
            "get_window_state",
            "list_windows",
            "get_accessibility_tree",
            "verify_state",
        ] {
            assert!(!CUA_DRIVER_0_73_7_HIGH_RISK_TOOLS.contains(&read_only));
        }
    }
}
