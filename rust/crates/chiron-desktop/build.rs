use std::env;
use std::fs;
use std::path::PathBuf;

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
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION");
    let [major, yy, mmdd, seq] = windows_file_version(&version)
        .unwrap_or_else(|error| panic!("invalid workspace version: {error}"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let rc_path = out_dir.join("chiron-desktop.rc");
    let rc = format!(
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
    fs::write(&rc_path, rc).expect("write generated rc");
    let _ = embed_resource::compile(&rc_path, embed_resource::NONE);
}
