use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// 可执行文件内应用图标的资源 ID（`RT_GROUP_ICON`，数值 ID 1）。
///
/// 必须保持为 1：Explorer 取 exe 的首个图标作为快捷方式/文件图标；gpui-fast-windows 的
/// `load_icon()` 也硬编码加载资源 ID 1 作为窗口类图标；托盘用 `TrayIconSource::Resource(1)`。
/// 与下面 `1 VERSIONINFO` 不冲突：Windows 的资源 ID 只在同一资源类型内唯一。
const APP_ICON_RESOURCE_ID: u16 = 1;
const APP_ICON_RELATIVE_PATH: &str = "resources/icon.ico";

/// 在把图标交给 rc.exe 之前，只校验 ICO 头和目录是否完整；具体图像格式由 rc.exe 再校验。
fn validate_icon(path: &Path) -> Result<(), String> {
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() < 6 {
        return Err(format!(
            "{}: shorter than the 6-byte ICO header",
            path.display()
        ));
    }
    let reserved = u16::from_le_bytes([bytes[0], bytes[1]]);
    let kind = u16::from_le_bytes([bytes[2], bytes[3]]);
    let images = u16::from_le_bytes([bytes[4], bytes[5]]);
    if reserved != 0 || kind != 1 || images == 0 {
        return Err(format!(
            "{}: not a valid ICO (reserved={reserved}, type={kind}, images={images})",
            path.display()
        ));
    }
    let directory_end = 6 + 16 * usize::from(images);
    if bytes.len() < directory_end {
        return Err(format!(
            "{}: truncated ICO directory ({images} entries need {directory_end} bytes, file has {})",
            path.display(),
            bytes.len()
        ));
    }
    Ok(())
}

/// 生成 RC 语句里的文件名。RC 把反斜杠当转义符，因此统一用 rc.exe 也接受的 `/`，
/// 避免每级目录都要写成 `\\`。
fn rc_filename(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Must match `chiron_update::version::windows_file_version` and the release
/// checks. Windows fixed version fields are four 16-bit numbers, so the
/// project date `2.270101.1` maps to `2.27.101.1`.
fn windows_file_version(raw: &str) -> Result<[u16; 4], String> {
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() != 3 {
        return Err(format!("{raw}: expected major.YYMMDD.seq"));
    }
    let major = parts[0]
        .parse::<u16>()
        .map_err(|_| format!("{raw}: invalid major"))?;
    let date = parts[1];
    if date.len() != 6 || !date.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{raw}: minor must be YYMMDD"));
    }
    let yy = date[0..2]
        .parse::<u16>()
        .map_err(|_| format!("{raw}: invalid YY"))?;
    let mmdd = date[2..6]
        .parse::<u16>()
        .map_err(|_| format!("{raw}: invalid MMDD"))?;
    let seq = parts[2]
        .parse::<u16>()
        .map_err(|_| format!("{raw}: invalid sequence"))?;
    let month = (mmdd / 100) as u8;
    let day = (mmdd % 100) as u8;
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 29,
        _ => 0,
    };
    if month == 0 || day == 0 || day > days || seq == 0 {
        return Err(format!("{raw}: invalid date or sequence"));
    }
    Ok([major, yy, mmdd, seq])
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=resources/icon.ico");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let [major, yy, mmdd, seq] = windows_file_version(&version)
        .unwrap_or_else(|error| panic!("invalid workspace version: {error}"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_file = out_dir.join("chiron-desktop.rc");
    let mut rc = format!(
        "1 VERSIONINFO\n\
         FILEVERSION {major},{yy},{mmdd},{seq}\n\
         PRODUCTVERSION {major},{yy},{mmdd},{seq}\n\
         FILEFLAGSMASK 0x3fL\n\
         FILEFLAGS 0x0L\n\
         FILEOS 0x40004L\n\
         FILETYPE 0x1L\n\
         FILESUBTYPE 0x0L\n\
         BEGIN\n\
           BLOCK \"StringFileInfo\"\n\
           BEGIN\n\
             BLOCK \"040904b0\"\n\
             BEGIN\n\
               VALUE \"CompanyName\", \"Athenavi\"\n\
               VALUE \"FileDescription\", \"Chiron Desktop\"\n\
               VALUE \"FileVersion\", \"{version}\"\n\
               VALUE \"InternalName\", \"chiron-desktop\"\n\
               VALUE \"LegalCopyright\", \"Copyright (c) 2026 Chiron\"\n\
               VALUE \"OriginalFilename\", \"chiron-desktop.exe\"\n\
               VALUE \"ProductName\", \"Chiron\"\n\
               VALUE \"ProductVersion\", \"{version}\"\n\
             END\n\
           END\n\
           BLOCK \"VarFileInfo\"\n\
           BEGIN\n\
             VALUE \"Translation\", 0x409, 1200\n\
           END\n\
         END\n"
    );
    if target_os == "windows" {
        let manifest_dir =
            PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
        let icon_path = manifest_dir.join(APP_ICON_RELATIVE_PATH);
        validate_icon(&icon_path)
            .unwrap_or_else(|error| panic!("invalid application icon: {error}"));
        rc.push_str(&format!(
            "\n{APP_ICON_RESOURCE_ID} ICON \"{}\"\n",
            rc_filename(&icon_path)
        ));
    }
    fs::write(&rc_file, rc).expect("write generated rc");
    // 非 Windows 目标不编译资源；Windows 目标则必须真的嵌进去，否则 exe 会静默退回系统默认图标。
    if target_os == "windows"
        && let Err(error) =
            embed_resource::compile(&rc_file, embed_resource::NONE).manifest_required()
    {
        panic!("failed to compile the Windows resource script (VERSIONINFO + icon): {error}");
    }
}
