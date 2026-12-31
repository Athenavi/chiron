//! Deterministic content-defined `chrdelta-v1` patches.
//!
//! Format (little-endian):
//! `CHRDLT01` | format=1 u32 | compression=1 (zstd) | `reserved[3]` |
//! chunk_min u32 | chunk_avg u32 | chunk_max u32 | base_version str |
//! target_version str | base_tree_sha256 str | target_tree_sha256 str |
//! file_op_count u32 | operations...
//!
//! A string is `u16 length + UTF-8`; a replacement file operation records the
//! base/target size + SHA-256 and a sequence of COPY(base_offset, len) and
//! INSERT(raw_len, compressed_len, zstd bytes) steps. Delete operations contain
//! only the path. Patches are only trusted through a signed manifest; the
//! generator writes an unsigned delta asset and returns metadata for the
//! manifest generator, never a signature.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::UpdateError;
use crate::generate::collect_files;
use crate::hash::{hex_encode, is_sha256_hex, sha256_file, sha256_hex};
use crate::manifest::{
    DELTA_FORMAT_CDC_V1, DeltaRef, FileEntry, Manifest, is_safe_asset_name,
    parse_canonical_version, validate_relative_path,
};

pub const DELTA_ALGORITHM: &str = DELTA_FORMAT_CDC_V1;
pub const DELTA_FORMAT_VERSION: u32 = 1;
pub const DELTA_MAGIC: &[u8; 8] = b"CHRDLT01";
pub const DELTA_COMPRESSION_ZSTD: u8 = 1;

const CDC_MIN: usize = 2 * 1024;
const CDC_AVG: usize = 8 * 1024;
const CDC_MAX: usize = 64 * 1024;
const CDC_MASK: u64 = (CDC_AVG as u64) - 1;
const INSERT_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_INSERT_RAW_BYTES: usize = 2 * 1024 * 1024;
const MAX_INSERT_COMPRESSED_BYTES: usize = 4 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_DELTA_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_TREE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_FILE_OPS: usize = 200_000;
const MAX_OPS_PER_FILE: usize = 200_000;
const MAX_TOTAL_STEPS: usize = 2_000_000;
const MAX_STRING_BYTES: usize = 2048;
const MAX_TREE_SHA_BYTES: usize = 64;
const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Copy { offset: u64, len: u64 },
    Insert { raw_len: u32, compressed: Vec<u8> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReplaceOp {
    path: String,
    base_size: u64,
    base_sha256: String,
    target_size: u64,
    target_sha256: String,
    steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Bundle {
    base_version: String,
    target_version: String,
    base_tree_sha256: String,
    target_tree_sha256: String,
    replace: Vec<ReplaceOp>,
    delete: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeltaMetadata {
    pub algorithm: String,
    pub base_version: String,
    pub target_version: String,
    pub base_tree_sha256: String,
    pub target_tree_sha256: String,
    pub asset: String,
    pub asset_path: PathBuf,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub replace_files: usize,
    #[serde(default)]
    pub delete_files: usize,
    #[serde(default)]
    pub unchanged_files: usize,
}

#[derive(Debug, Clone)]
pub struct DeltaOutcome {
    pub staging_dir: PathBuf,
    pub base_version: String,
    pub target_version: String,
    pub base_tree_sha256: String,
    pub target_tree_sha256: String,
    pub asset: String,
    pub changed: Vec<FileEntry>,
    pub deleted: Vec<String>,
}

pub fn default_asset_name(target_version: &str, base_version: &str) -> String {
    format!("chiron-desktop-{target_version}-win-x64-delta-from-{base_version}.bin")
}

/// Canonical hash of a file tree: sorted by path, each entry contributes
/// `path NUL size_le_bytes NUL sha256_hex LF`.
pub fn tree_sha256(files: &[FileEntry]) -> String {
    let mut sorted: Vec<&FileEntry> = files.iter().collect();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    let mut hasher = Sha256::new();
    for file in sorted {
        hasher.update(file.path.as_bytes());
        hasher.update([0]);
        hasher.update(file.size.to_le_bytes());
        hasher.update([0]);
        hasher.update(file.sha256.as_bytes());
        hasher.update(b"\n");
    }
    hex_encode(&hasher.finalize())
}

fn validate_tree_entries(files: &[FileEntry]) -> Result<(), UpdateError> {
    if files.is_empty() {
        return Err(UpdateError::Delta("tree has no files".to_owned()));
    }
    let mut seen = HashSet::new();
    for file in files {
        validate_relative_path(&file.path)?;
        if !seen.insert(file.path.to_ascii_lowercase()) {
            return Err(UpdateError::Delta(format!(
                "duplicate tree path {}",
                file.path
            )));
        }
        if file.size == 0 || file.size > MAX_FILE_BYTES {
            return Err(UpdateError::Delta(format!(
                "file size is outside the supported range: {}",
                file.path
            )));
        }
        if !is_sha256_hex(&file.sha256) {
            return Err(UpdateError::Delta(format!(
                "invalid sha256 for {}",
                file.path
            )));
        }
    }
    Ok(())
}

fn validate_base_tree(base_tree: &[FileEntry]) -> Result<HashMap<String, FileEntry>, UpdateError> {
    validate_tree_entries(base_tree)?;
    Ok(base_tree
        .iter()
        .cloned()
        .map(|entry| (entry.path.clone(), entry))
        .collect())
}

fn read_limited_file(path: &Path) -> Result<Vec<u8>, UpdateError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| UpdateError::Delta(format!("cannot stat {}: {error}", path.display())))?;
    if !metadata.file_type().is_file() {
        return Err(UpdateError::UnsafePath(format!(
            "expected a regular file: {}",
            path.display()
        )));
    }
    if metadata.len() > MAX_FILE_BYTES {
        return Err(UpdateError::Delta(format!(
            "file exceeds the supported size limit: {}",
            path.display()
        )));
    }
    let bytes = fs::read(path)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(UpdateError::Delta(format!(
            "file exceeds the supported size limit: {}",
            path.display()
        )));
    }
    Ok(bytes)
}

fn read_verified_base(dir: &Path, entry: &FileEntry) -> Result<Vec<u8>, UpdateError> {
    let path = dir.join(&entry.path);
    let bytes = read_limited_file(&path)?;
    if bytes.len() as u64 != entry.size || sha256_hex(&bytes) != entry.sha256 {
        return Err(UpdateError::Delta(format!(
            "base file does not match the base manifest: {}",
            entry.path
        )));
    }
    Ok(bytes)
}

fn write_staging_file(staging_dir: &Path, relative: &str, bytes: &[u8]) -> Result<(), UpdateError> {
    validate_relative_path(relative)?;
    let path = staging_dir.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(metadata) = fs::symlink_metadata(&path)
        && (!metadata.file_type().is_file() || metadata.file_type().is_symlink())
    {
        return Err(UpdateError::UnsafePath(format!(
            "staging target is not a regular file: {}",
            path.display()
        )));
    }
    fs::write(&path, bytes)?;
    Ok(())
}

fn ensure_empty_staging(staging_dir: &Path) -> Result<(), UpdateError> {
    if staging_dir.exists() {
        if !staging_dir.is_dir() {
            return Err(UpdateError::UnsafePath(format!(
                "staging path is not a directory: {}",
                staging_dir.display()
            )));
        }
        if fs::read_dir(staging_dir)?.next().is_some() {
            return Err(UpdateError::Delta(
                "staging directory must be empty".to_owned(),
            ));
        }
    } else {
        fs::create_dir_all(staging_dir)?;
    }
    Ok(())
}

fn zstd_compress(bytes: &[u8]) -> Result<Vec<u8>, UpdateError> {
    zstd::bulk::compress(bytes, ZSTD_LEVEL)
        .map_err(|error| UpdateError::Delta(format!("zstd compression failed: {error}")))
}

fn zstd_decompress(bytes: &[u8], raw_len: usize) -> Result<Vec<u8>, UpdateError> {
    let out = zstd::bulk::decompress(bytes, raw_len)
        .map_err(|error| UpdateError::Delta(format!("zstd decompression failed: {error}")))?;
    if out.len() != raw_len {
        return Err(UpdateError::Delta(
            "zstd output length does not match the declared length".to_owned(),
        ));
    }
    Ok(out)
}

fn insert_step(out: &mut Vec<Step>, bytes: &[u8]) -> Result<(), UpdateError> {
    if bytes.is_empty() {
        return Ok(());
    }
    if bytes.len() > MAX_INSERT_RAW_BYTES {
        return Err(UpdateError::Delta("insert segment is too large".to_owned()));
    }
    let compressed = zstd_compress(bytes)?;
    if compressed.len() > MAX_INSERT_COMPRESSED_BYTES {
        return Err(UpdateError::Delta(
            "compressed insert segment is too large".to_owned(),
        ));
    }
    out.push(Step::Insert {
        raw_len: u32::try_from(bytes.len())
            .map_err(|_| UpdateError::Delta("insert length overflow".to_owned()))?,
        compressed,
    });
    Ok(())
}

const fn gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut index = 0;
    while index < 256 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        table[index] = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        index += 1;
    }
    table
}

const GEAR_TABLE: [u64; 256] = gear_table();

fn cdc_chunks(data: &[u8]) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut hash = 0u64;
    while index < data.len() {
        hash = (hash << 1).wrapping_add(GEAR_TABLE[data[index] as usize]);
        index += 1;
        let len = index - start;
        if len >= CDC_MAX || (len >= CDC_MIN && (hash & CDC_MASK) == 0) {
            chunks.push((start, len));
            start = index;
            hash = 0;
        }
    }
    if start < data.len() {
        chunks.push((start, data.len() - start));
    }
    chunks
}

fn chunk_digest(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

fn build_patch_steps(base: Option<&[u8]>, target: &[u8]) -> Result<Vec<Step>, UpdateError> {
    let mut steps = Vec::new();
    let Some(base) = base else {
        for chunk in target.chunks(INSERT_CHUNK_BYTES) {
            insert_step(&mut steps, chunk)?;
        }
        return Ok(steps);
    };

    let mut old_chunks: HashMap<[u8; 32], Vec<(usize, usize)>> = HashMap::new();
    for (offset, len) in cdc_chunks(base) {
        old_chunks
            .entry(chunk_digest(&base[offset..offset + len]))
            .or_default()
            .push((offset, len));
    }

    let mut pending_insert: Vec<u8> = Vec::new();
    let mut emitted = 0u64;
    let flush_insert = |steps: &mut Vec<Step>, pending: &mut Vec<u8>| -> Result<(), UpdateError> {
        if !pending.is_empty() {
            insert_step(steps, pending)?;
            pending.clear();
        }
        Ok(())
    };

    for (new_offset, len) in cdc_chunks(target) {
        let digest = chunk_digest(&target[new_offset..new_offset + len]);
        if let Some(candidate) = old_chunks
            .get(&digest)
            .and_then(|items| items.first())
            .copied()
        {
            flush_insert(&mut steps, &mut pending_insert)?;
            let (old_offset, old_len) = candidate;
            if old_len != len {
                return Err(UpdateError::Delta(
                    "content-defined chunk length mismatch".to_owned(),
                ));
            }
            let merge = match steps.last_mut() {
                Some(Step::Copy {
                    offset,
                    len: copy_len,
                }) if *offset + *copy_len == old_offset as u64 && emitted == new_offset as u64 => {
                    *copy_len += len as u64;
                    true
                }
                _ => false,
            };
            if !merge {
                steps.push(Step::Copy {
                    offset: old_offset as u64,
                    len: len as u64,
                });
            }
        } else {
            pending_insert.extend_from_slice(&target[new_offset..new_offset + len]);
            if pending_insert.len() >= INSERT_CHUNK_BYTES {
                flush_insert(&mut steps, &mut pending_insert)?;
            }
        }
        emitted += len as u64;
    }
    flush_insert(&mut steps, &mut pending_insert)?;
    if steps.len() > MAX_OPS_PER_FILE {
        return Err(UpdateError::Delta(
            "delta requires too many steps for one file".to_owned(),
        ));
    }
    Ok(steps)
}

fn render_steps(
    base: Option<&[u8]>,
    steps: &[Step],
    target_size: u64,
) -> Result<Vec<u8>, UpdateError> {
    if target_size > MAX_FILE_BYTES {
        return Err(UpdateError::Delta(
            "target size exceeds the supported limit".to_owned(),
        ));
    }
    let mut out = Vec::with_capacity(target_size as usize);
    for step in steps {
        match step {
            Step::Copy { offset, len } => {
                let base = base.ok_or_else(|| {
                    UpdateError::Delta("delta copies from a missing base file".to_owned())
                })?;
                let start = usize::try_from(*offset)
                    .map_err(|_| UpdateError::Delta("copy offset overflow".to_owned()))?;
                let len = usize::try_from(*len)
                    .map_err(|_| UpdateError::Delta("copy length overflow".to_owned()))?;
                let end = start
                    .checked_add(len)
                    .ok_or_else(|| UpdateError::Delta("copy range overflow".to_owned()))?;
                let slice = base.get(start..end).ok_or_else(|| {
                    UpdateError::Delta("copy range is outside the base file".to_owned())
                })?;
                out.extend_from_slice(slice);
            }
            Step::Insert {
                raw_len,
                compressed,
            } => {
                let raw_len = *raw_len as usize;
                if raw_len == 0 || raw_len > MAX_INSERT_RAW_BYTES {
                    return Err(UpdateError::Delta("invalid insert length".to_owned()));
                }
                let bytes = zstd_decompress(compressed, raw_len)?;
                out.extend_from_slice(&bytes);
            }
        }
        if out.len() as u64 > target_size {
            return Err(UpdateError::Delta(
                "delta output exceeds the declared target size".to_owned(),
            ));
        }
    }
    if out.len() as u64 != target_size {
        return Err(UpdateError::Delta(
            "delta output length does not match the declared target size".to_owned(),
        ));
    }
    Ok(out)
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, value: &str) -> Result<(), UpdateError> {
    if value.len() > u16::MAX as usize || value.len() > MAX_STRING_BYTES {
        return Err(UpdateError::Delta("delta string is too long".to_owned()));
    }
    put_u16(out, value.len() as u16);
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn encode_bundle(bundle: &Bundle) -> Result<Vec<u8>, UpdateError> {
    let mut out = Vec::new();
    out.extend_from_slice(DELTA_MAGIC);
    put_u32(&mut out, DELTA_FORMAT_VERSION);
    out.push(DELTA_COMPRESSION_ZSTD);
    out.extend_from_slice(&[0, 0, 0]);
    put_u32(&mut out, CDC_MIN as u32);
    put_u32(&mut out, CDC_AVG as u32);
    put_u32(&mut out, CDC_MAX as u32);
    put_str(&mut out, &bundle.base_version)?;
    put_str(&mut out, &bundle.target_version)?;
    put_str(&mut out, &bundle.base_tree_sha256)?;
    put_str(&mut out, &bundle.target_tree_sha256)?;
    let op_count = bundle
        .replace
        .len()
        .checked_add(bundle.delete.len())
        .ok_or_else(|| UpdateError::Delta("operation count overflow".to_owned()))?;
    put_u32(
        &mut out,
        u32::try_from(op_count)
            .map_err(|_| UpdateError::Delta("too many file operations".to_owned()))?,
    );
    for op in &bundle.replace {
        out.push(1);
        put_str(&mut out, &op.path)?;
        put_u64(&mut out, op.base_size);
        put_str(&mut out, &op.base_sha256)?;
        put_u64(&mut out, op.target_size);
        put_str(&mut out, &op.target_sha256)?;
        put_u32(
            &mut out,
            u32::try_from(op.steps.len())
                .map_err(|_| UpdateError::Delta("too many steps in one file".to_owned()))?,
        );
        for step in &op.steps {
            match step {
                Step::Copy { offset, len } => {
                    out.push(0);
                    put_u64(&mut out, *offset);
                    put_u64(&mut out, *len);
                }
                Step::Insert {
                    raw_len,
                    compressed,
                } => {
                    out.push(1);
                    put_u32(&mut out, *raw_len);
                    put_u32(
                        &mut out,
                        u32::try_from(compressed.len())
                            .map_err(|_| UpdateError::Delta("insert is too large".to_owned()))?,
                    );
                    out.extend_from_slice(compressed);
                }
            }
        }
    }
    for path in &bundle.delete {
        out.push(2);
        put_str(&mut out, path)?;
    }
    if out.len() as u64 > MAX_DELTA_ASSET_BYTES {
        return Err(UpdateError::Delta(
            "delta asset exceeds the supported size limit".to_owned(),
        ));
    }
    Ok(out)
}

struct Reader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.position)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], UpdateError> {
        let end = self
            .position
            .checked_add(len)
            .ok_or_else(|| UpdateError::Delta("delta reader overflow".to_owned()))?;
        let slice = self
            .data
            .get(self.position..end)
            .ok_or_else(|| UpdateError::Delta("delta is truncated".to_owned()))?;
        self.position = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, UpdateError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, UpdateError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, UpdateError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, UpdateError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn string(&mut self, max: usize) -> Result<String, UpdateError> {
        let len = self.u16()? as usize;
        if len > max {
            return Err(UpdateError::Delta("delta string is too long".to_owned()));
        }
        let bytes = self.take(len)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| UpdateError::Delta("delta string is not UTF-8".to_owned()))
    }
}

fn decode_bundle(data: &[u8]) -> Result<Bundle, UpdateError> {
    let mut reader = Reader::new(data);
    if reader.take(8)? != DELTA_MAGIC {
        return Err(UpdateError::Delta("unexpected delta magic".to_owned()));
    }
    if reader.u32()? != DELTA_FORMAT_VERSION {
        return Err(UpdateError::Delta(
            "unsupported delta format version".to_owned(),
        ));
    }
    if reader.u8()? != DELTA_COMPRESSION_ZSTD {
        return Err(UpdateError::Delta(
            "unsupported delta compression".to_owned(),
        ));
    }
    if reader.take(3)? != [0, 0, 0] {
        return Err(UpdateError::Delta(
            "reserved delta header bytes are non-zero".to_owned(),
        ));
    }
    if reader.u32()? as usize != CDC_MIN
        || reader.u32()? as usize != CDC_AVG
        || reader.u32()? as usize != CDC_MAX
    {
        return Err(UpdateError::Delta(
            "unsupported delta chunking parameters".to_owned(),
        ));
    }
    let base_version = reader.string(64)?;
    let target_version = reader.string(64)?;
    let base_tree_sha256 = reader.string(MAX_TREE_SHA_BYTES)?;
    let target_tree_sha256 = reader.string(MAX_TREE_SHA_BYTES)?;
    let base_version_raw = parse_canonical_version(&base_version)
        .map_err(|error| UpdateError::Delta(format!("invalid delta base version: {error}")))?;
    let target_version_raw = parse_canonical_version(&target_version)
        .map_err(|error| UpdateError::Delta(format!("invalid delta target version: {error}")))?;
    if base_version_raw >= target_version_raw {
        return Err(UpdateError::Delta(
            "delta target version must be newer than base version".to_owned(),
        ));
    }
    if !is_sha256_hex(&base_tree_sha256) || !is_sha256_hex(&target_tree_sha256) {
        return Err(UpdateError::Delta("invalid delta tree hash".to_owned()));
    }
    let op_count = reader.u32()? as usize;
    if op_count == 0 || op_count > MAX_FILE_OPS {
        return Err(UpdateError::Delta(
            "invalid delta file operation count".to_owned(),
        ));
    }
    let mut replace = Vec::new();
    let mut delete = Vec::new();
    let mut seen = HashSet::new();
    let mut total_steps = 0usize;
    let mut total_target_bytes = 0u64;
    for _ in 0..op_count {
        match reader.u8()? {
            1 => {
                let path = reader.string(MAX_STRING_BYTES)?;
                validate_relative_path(&path)?;
                if !seen.insert(path.to_ascii_lowercase()) {
                    return Err(UpdateError::Delta(
                        "duplicate delta file operation".to_owned(),
                    ));
                }
                let base_size = reader.u64()?;
                let base_sha256 = reader.string(MAX_TREE_SHA_BYTES)?;
                if base_size > MAX_FILE_BYTES {
                    return Err(UpdateError::Delta(
                        "delta base file is too large".to_owned(),
                    ));
                }
                if (base_size == 0 && !base_sha256.is_empty())
                    || (base_size > 0 && !is_sha256_hex(&base_sha256))
                {
                    return Err(UpdateError::Delta("invalid delta base hash".to_owned()));
                }
                let target_size = reader.u64()?;
                let target_sha256 = reader.string(MAX_TREE_SHA_BYTES)?;
                if target_size == 0 || target_size > MAX_FILE_BYTES {
                    return Err(UpdateError::Delta(
                        "delta target file size is invalid".to_owned(),
                    ));
                }
                if !is_sha256_hex(&target_sha256) {
                    return Err(UpdateError::Delta("invalid delta target hash".to_owned()));
                }
                total_target_bytes = total_target_bytes
                    .checked_add(target_size)
                    .ok_or_else(|| UpdateError::Delta("target tree is too large".to_owned()))?;
                if total_target_bytes > MAX_TREE_BYTES {
                    return Err(UpdateError::Delta("target tree is too large".to_owned()));
                }
                let step_count = reader.u32()? as usize;
                if step_count == 0 || step_count > MAX_OPS_PER_FILE {
                    return Err(UpdateError::Delta("invalid delta step count".to_owned()));
                }
                total_steps = total_steps
                    .checked_add(step_count)
                    .ok_or_else(|| UpdateError::Delta("delta has too many steps".to_owned()))?;
                if total_steps > MAX_TOTAL_STEPS {
                    return Err(UpdateError::Delta("delta has too many steps".to_owned()));
                }
                let mut steps = Vec::with_capacity(step_count);
                let mut output = 0u64;
                for _ in 0..step_count {
                    match reader.u8()? {
                        0 => {
                            let offset = reader.u64()?;
                            let len = reader.u64()?;
                            if len == 0 {
                                return Err(UpdateError::Delta("empty copy step".to_owned()));
                            }
                            let end = offset.checked_add(len).ok_or_else(|| {
                                UpdateError::Delta("copy range overflow".to_owned())
                            })?;
                            if end > base_size {
                                return Err(UpdateError::Delta(
                                    "copy step is outside the base file".to_owned(),
                                ));
                            }
                            output = output.checked_add(len).ok_or_else(|| {
                                UpdateError::Delta("output size overflow".to_owned())
                            })?;
                            steps.push(Step::Copy { offset, len });
                        }
                        1 => {
                            let raw_len = reader.u32()? as usize;
                            let compressed_len = reader.u32()? as usize;
                            if raw_len == 0
                                || raw_len > MAX_INSERT_RAW_BYTES
                                || compressed_len == 0
                                || compressed_len > MAX_INSERT_COMPRESSED_BYTES
                            {
                                return Err(UpdateError::Delta(
                                    "invalid insert step dimensions".to_owned(),
                                ));
                            }
                            let compressed = reader.take(compressed_len)?.to_vec();
                            output = output.checked_add(raw_len as u64).ok_or_else(|| {
                                UpdateError::Delta("output size overflow".to_owned())
                            })?;
                            steps.push(Step::Insert {
                                raw_len: raw_len as u32,
                                compressed,
                            });
                        }
                        _ => return Err(UpdateError::Delta("unknown delta step kind".to_owned())),
                    }
                    if output > target_size {
                        return Err(UpdateError::Delta(
                            "delta steps exceed the target file size".to_owned(),
                        ));
                    }
                }
                if output != target_size {
                    return Err(UpdateError::Delta(
                        "delta steps do not produce the declared target size".to_owned(),
                    ));
                }
                replace.push(ReplaceOp {
                    path,
                    base_size,
                    base_sha256,
                    target_size,
                    target_sha256,
                    steps,
                });
            }
            2 => {
                let path = reader.string(MAX_STRING_BYTES)?;
                validate_relative_path(&path)?;
                if !seen.insert(path.to_ascii_lowercase()) {
                    return Err(UpdateError::Delta(
                        "duplicate delta file operation".to_owned(),
                    ));
                }
                delete.push(path);
            }
            _ => {
                return Err(UpdateError::Delta(
                    "unknown delta file operation kind".to_owned(),
                ));
            }
        }
    }
    if reader.remaining() != 0 {
        return Err(UpdateError::Delta(
            "trailing bytes after the delta bundle".to_owned(),
        ));
    }
    Ok(Bundle {
        base_version,
        target_version,
        base_tree_sha256,
        target_tree_sha256,
        replace,
        delete,
    })
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), UpdateError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| UpdateError::UnsafePath(path.display().to_string()))?
        .to_string_lossy();
    let temp = path.with_file_name(format!(".{file_name}.tmp"));
    let mut file = fs::File::create(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&temp, path)?;
    Ok(())
}

pub fn generate_delta(
    asset_name: &str,
    base_version: &str,
    base_dir: &Path,
    target_version: &str,
    target_dir: &Path,
    out_path: &Path,
) -> Result<DeltaMetadata, UpdateError> {
    if !is_safe_asset_name(asset_name) {
        return Err(UpdateError::UnsafePath(asset_name.to_owned()));
    }
    let base_version_raw = parse_canonical_version(base_version)?;
    let target_version_raw = parse_canonical_version(target_version)?;
    if target_version_raw <= base_version_raw {
        return Err(UpdateError::Delta(
            "delta target version must be newer than base version".to_owned(),
        ));
    }
    let base_files = collect_files(base_dir)?;
    let target_files = collect_files(target_dir)?;
    validate_tree_entries(&base_files)?;
    validate_tree_entries(&target_files)?;
    let base_map: HashMap<String, FileEntry> = base_files
        .iter()
        .cloned()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let target_map: HashMap<String, FileEntry> = target_files
        .iter()
        .cloned()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let base_tree_sha256 = tree_sha256(&base_files);
    let target_tree_sha256 = tree_sha256(&target_files);

    let mut replace = Vec::new();
    let mut unchanged = 0usize;
    for target in &target_files {
        if let Some(base) = base_map.get(&target.path)
            && base.size == target.size
            && base.sha256 == target.sha256
        {
            unchanged += 1;
            continue;
        }
        let base_entry = base_map.get(&target.path);
        let base_bytes = match base_entry {
            Some(entry) => Some(read_verified_base(base_dir, entry)?),
            None => None,
        };
        let target_bytes = read_limited_file(&target_dir.join(&target.path))?;
        if target_bytes.len() as u64 != target.size || sha256_hex(&target_bytes) != target.sha256 {
            return Err(UpdateError::Delta(format!(
                "target file changed while generating the delta: {}",
                target.path
            )));
        }
        let steps = build_patch_steps(base_bytes.as_deref(), &target_bytes)?;
        let rendered = render_steps(base_bytes.as_deref(), &steps, target.size)?;
        if rendered != target_bytes {
            return Err(UpdateError::Delta(format!(
                "generated delta did not round-trip for {}",
                target.path
            )));
        }
        replace.push(ReplaceOp {
            path: target.path.clone(),
            base_size: base_entry.map(|entry| entry.size).unwrap_or(0),
            base_sha256: base_entry
                .map(|entry| entry.sha256.clone())
                .unwrap_or_default(),
            target_size: target.size,
            target_sha256: target.sha256.clone(),
            steps,
        });
    }
    let mut delete = Vec::new();
    for base in &base_files {
        if !target_map.contains_key(&base.path) {
            delete.push(base.path.clone());
        }
    }
    let bundle = Bundle {
        base_version: base_version.to_owned(),
        target_version: target_version.to_owned(),
        base_tree_sha256: base_tree_sha256.clone(),
        target_tree_sha256: target_tree_sha256.clone(),
        replace,
        delete,
    };
    let bytes = encode_bundle(&bundle)?;
    let size = bytes.len() as u64;
    if size == 0 || size > MAX_DELTA_ASSET_BYTES {
        return Err(UpdateError::Delta(
            "delta asset exceeds the supported size limit".to_owned(),
        ));
    }
    let sha256 = sha256_hex(&bytes);
    write_atomic(out_path, &bytes)?;
    Ok(DeltaMetadata {
        algorithm: DELTA_ALGORITHM.to_owned(),
        base_version: base_version.to_owned(),
        target_version: target_version.to_owned(),
        base_tree_sha256,
        target_tree_sha256,
        asset: asset_name.to_owned(),
        asset_path: out_path.to_path_buf(),
        size,
        sha256,
        replace_files: bundle.replace.len(),
        delete_files: bundle.delete.len(),
        unchanged_files: unchanged,
    })
}

/// Chooses the best matching delta for an already verified update. A delta is
/// only eligible when the current version is exactly its base version, the
/// installed tree (caller-supplied, verified by `apply_delta`) matches the
/// base tree hash, and the delta is smaller than the full payload.
pub fn select_delta<'a>(
    manifest: &'a Manifest,
    current_version: &str,
    base_tree: &[FileEntry],
) -> Result<Option<&'a DeltaRef>, UpdateError> {
    let current = parse_canonical_version(current_version)?;
    let target = manifest.version()?;
    if current >= target {
        return Ok(None);
    }
    validate_tree_entries(base_tree)?;
    let tree = tree_sha256(base_tree);
    let mut best = None;
    for delta in &manifest.deltas {
        if delta.algorithm != DELTA_ALGORITHM
            || delta.base_version != current.to_string()
            || delta.base_tree_sha256 != tree
            || delta.size >= manifest.full.size
        {
            continue;
        }
        if best
            .map(|candidate: &DeltaRef| delta.size < candidate.size)
            .unwrap_or(true)
        {
            best = Some(delta);
        }
    }
    Ok(best)
}

pub fn apply_delta(
    base_dir: &Path,
    base_tree: &[FileEntry],
    delta_path: &Path,
    delta_ref: &DeltaRef,
    target: &Manifest,
    staging_dir: &Path,
) -> Result<DeltaOutcome, UpdateError> {
    target.validate()?;
    if delta_ref.algorithm != DELTA_ALGORITHM {
        return Err(UpdateError::Delta(format!(
            "unsupported delta algorithm {}",
            delta_ref.algorithm
        )));
    }
    if !target.deltas.iter().any(|declared| declared == delta_ref) {
        return Err(UpdateError::Delta(
            "delta is not declared by the signed target manifest".to_owned(),
        ));
    }
    let base_version = parse_canonical_version(&delta_ref.base_version)?;
    let target_version = target.version()?;
    if base_version >= target_version {
        return Err(UpdateError::Delta(
            "delta base version is not older than the target version".to_owned(),
        ));
    }
    let (asset_size, asset_sha256) = sha256_file(delta_path)?;
    if asset_size != delta_ref.size || asset_sha256 != delta_ref.sha256 {
        return Err(UpdateError::Delta(
            "delta asset does not match the signed manifest reference".to_owned(),
        ));
    }
    if asset_size > MAX_DELTA_ASSET_BYTES {
        return Err(UpdateError::Delta(
            "delta asset exceeds the supported size limit".to_owned(),
        ));
    }
    let bytes = fs::read(delta_path)?;
    let bundle = decode_bundle(&bytes)?;
    if bundle.base_version != delta_ref.base_version
        || bundle.target_version != target.version
        || bundle.base_tree_sha256 != delta_ref.base_tree_sha256
        || bundle.target_tree_sha256 != tree_sha256(&target.files)
    {
        return Err(UpdateError::Delta(
            "delta header does not match the signed manifest".to_owned(),
        ));
    }

    let base_map = validate_base_tree(base_tree)?;
    if tree_sha256(base_tree) != bundle.base_tree_sha256 {
        return Err(UpdateError::Delta(
            "local base tree hash does not match the delta".to_owned(),
        ));
    }
    for entry in base_tree {
        let path = base_dir.join(&entry.path);
        let (size, sha256) = sha256_file(&path).map_err(|error| {
            UpdateError::Delta(format!("cannot hash base file {}: {error}", path.display()))
        })?;
        if size != entry.size || sha256 != entry.sha256 {
            return Err(UpdateError::Delta(format!(
                "base file does not match the base manifest: {}",
                entry.path
            )));
        }
    }

    let target_map: HashMap<String, FileEntry> = target
        .files
        .iter()
        .cloned()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let mut replace_map = HashMap::new();
    for op in &bundle.replace {
        let Some(target_entry) = target_map.get(&op.path) else {
            return Err(UpdateError::Delta(format!(
                "delta updates a file absent from the target manifest: {}",
                op.path
            )));
        };
        if target_entry.size != op.target_size || target_entry.sha256 != op.target_sha256 {
            return Err(UpdateError::Delta(format!(
                "delta target metadata differs from the manifest: {}",
                op.path
            )));
        }
        if let Some(base_entry) = base_map.get(&op.path) {
            if base_entry.size != op.base_size || base_entry.sha256 != op.base_sha256 {
                return Err(UpdateError::Delta(format!(
                    "delta base metadata differs from the base tree: {}",
                    op.path
                )));
            }
        } else if op.base_size != 0 || !op.base_sha256.is_empty() {
            return Err(UpdateError::Delta(format!(
                "delta expects a base file that is not in the base tree: {}",
                op.path
            )));
        }
        replace_map.insert(op.path.as_str(), op);
    }
    let expected_deleted: Vec<String> = base_tree
        .iter()
        .filter(|entry| !target_map.contains_key(&entry.path))
        .map(|entry| entry.path.clone())
        .collect();
    if bundle.delete.len() != expected_deleted.len()
        || bundle
            .delete
            .iter()
            .any(|path| !expected_deleted.contains(path))
        || expected_deleted
            .iter()
            .any(|path| !bundle.delete.contains(path))
    {
        return Err(UpdateError::Delta(
            "delta delete set does not match the base/target trees".to_owned(),
        ));
    }

    ensure_empty_staging(staging_dir)?;
    let mut changed = Vec::new();
    for target_entry in &target.files {
        let bytes = if let Some(op) = replace_map.get(target_entry.path.as_str()) {
            let base_bytes = match base_map.get(&op.path) {
                Some(entry) if !op.base_sha256.is_empty() => {
                    Some(read_verified_base(base_dir, entry)?)
                }
                None if op.base_sha256.is_empty() => None,
                _ => {
                    return Err(UpdateError::Delta(format!(
                        "delta base file is inconsistent: {}",
                        op.path
                    )));
                }
            };
            let output = render_steps(base_bytes.as_deref(), &op.steps, op.target_size)?;
            if sha256_hex(&output) != op.target_sha256 {
                return Err(UpdateError::Delta(format!(
                    "reconstructed file hash mismatch: {}",
                    op.path
                )));
            }
            output
        } else {
            let base_entry = base_map.get(&target_entry.path).ok_or_else(|| {
                UpdateError::Delta(format!(
                    "target file is neither patched nor present in the base: {}",
                    target_entry.path
                ))
            })?;
            if base_entry.size != target_entry.size || base_entry.sha256 != target_entry.sha256 {
                return Err(UpdateError::Delta(format!(
                    "target file is missing from the delta: {}",
                    target_entry.path
                )));
            }
            read_verified_base(base_dir, base_entry)?
        };
        if bytes.len() as u64 != target_entry.size || sha256_hex(&bytes) != target_entry.sha256 {
            return Err(UpdateError::Delta(format!(
                "target file verification failed: {}",
                target_entry.path
            )));
        }
        write_staging_file(staging_dir, &target_entry.path, &bytes)?;
        if base_map.get(&target_entry.path) != Some(target_entry) {
            changed.push(target_entry.clone());
        }
    }

    for target_entry in &target.files {
        let path = staging_dir.join(&target_entry.path);
        let (size, sha256) = sha256_file(&path).map_err(|error| {
            UpdateError::Delta(format!(
                "cannot verify staging file {}: {error}",
                path.display()
            ))
        })?;
        if size != target_entry.size || sha256 != target_entry.sha256 {
            return Err(UpdateError::Delta(format!(
                "staged target verification failed: {}",
                target_entry.path
            )));
        }
    }
    if tree_sha256(&target.files) != bundle.target_tree_sha256 {
        return Err(UpdateError::Delta(
            "final target tree hash mismatch".to_owned(),
        ));
    }
    Ok(DeltaOutcome {
        staging_dir: staging_dir.to_path_buf(),
        base_version: delta_ref.base_version.clone(),
        target_version: target.version.clone(),
        base_tree_sha256: bundle.base_tree_sha256,
        target_tree_sha256: bundle.target_tree_sha256,
        asset: delta_ref.asset.clone(),
        changed,
        deleted: expected_deleted,
    })
}

pub fn version_of(version: &str) -> Result<Version, UpdateError> {
    parse_canonical_version(version)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;
    use crate::manifest::{
        APP_ID, AssetRef, DeltaRef, MANIFEST_KIND, MANIFEST_SCHEMA, Manifest, STABLE_CHANNEL,
    };
    use std::fs;

    fn write_tree(root: &Path, files: &[(&str, &[u8])]) {
        fs::create_dir_all(root).unwrap();
        for (path, bytes) in files {
            let target = root.join(path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(target, bytes).unwrap();
        }
    }

    fn delta_ref(metadata: &DeltaMetadata) -> DeltaRef {
        DeltaRef {
            base_version: metadata.base_version.clone(),
            base_tree_sha256: metadata.base_tree_sha256.clone(),
            algorithm: metadata.algorithm.clone(),
            asset: metadata.asset.clone(),
            size: metadata.size,
            sha256: metadata.sha256.clone(),
        }
    }

    fn manifest_for(
        target_version: &str,
        target_dir: &Path,
        delta: DeltaRef,
        full_size: u64,
    ) -> Manifest {
        Manifest {
            schema: MANIFEST_SCHEMA,
            kind: MANIFEST_KIND.to_owned(),
            app: APP_ID.to_owned(),
            channel: STABLE_CHANNEL.to_owned(),
            version: target_version.to_owned(),
            tag: format!("V{target_version}"),
            published_at: None,
            min_updater_version: Some("2.270101.1".to_owned()),
            files: collect_files(target_dir).unwrap(),
            full: AssetRef {
                asset: "chiron-desktop-payload.zip".to_owned(),
                size: full_size.max(delta.size + 1),
                sha256: "a".repeat(64),
            },
            deltas: vec![delta],
            installer: None,
            requires_installer: false,
            notes: None,
        }
    }

    fn deterministic_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push((state >> 33) as u8);
        }
        out
    }

    #[test]
    fn round_trip_handles_large_binary_text_new_and_deleted_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let target = dir.path().join("target");
        let mut base_binary = deterministic_bytes(300_000, 7);
        let mut target_binary = base_binary.clone();
        target_binary[4096..4128].copy_from_slice(&[0x5a; 32]);
        target_binary.extend_from_slice(&deterministic_bytes(90_000, 9));
        base_binary.extend_from_slice(b"small tail");
        let base_text = "alpha\nbeta\ngamma\n".repeat(5000);
        let target_text = format!("{base_text}delta line\n{base_text}");
        write_tree(
            &base,
            &[
                ("chiron-desktop.exe", &base_binary),
                ("docs/readme.txt", base_text.as_bytes()),
                ("remove-me.bin", b"to be deleted"),
            ],
        );
        write_tree(
            &target,
            &[
                ("chiron-desktop.exe", &target_binary),
                ("docs/readme.txt", target_text.as_bytes()),
                ("added/new.txt", b"brand new file\n"),
            ],
        );
        let asset_name = default_asset_name("2.270101.2", "2.270101.1");
        let delta_path = dir.path().join(&asset_name);
        let metadata = generate_delta(
            &asset_name,
            "2.270101.1",
            &base,
            "2.270101.2",
            &target,
            &delta_path,
        )
        .expect("generate");
        assert!(metadata.size > 0);
        assert_eq!(metadata.delete_files, 1);
        assert_eq!(metadata.replace_files, 3);
        let reference = delta_ref(&metadata);
        let manifest = manifest_for("2.270101.2", &target, reference.clone(), metadata.size + 1);
        manifest.validate().expect("valid manifest");
        let base_tree = collect_files(&base).unwrap();
        let selected = select_delta(&manifest, "2.270101.1", &base_tree)
            .unwrap()
            .expect("matching delta");
        assert_eq!(selected, &reference);
        let staging = dir.path().join("staging");
        let outcome = apply_delta(
            &base,
            &base_tree,
            &delta_path,
            &reference,
            &manifest,
            &staging,
        )
        .expect("apply");
        assert_eq!(outcome.changed.len(), 3);
        assert_eq!(outcome.deleted, vec!["remove-me.bin".to_owned()]);
        assert_eq!(
            fs::read(staging.join("chiron-desktop.exe")).unwrap(),
            target_binary
        );
        assert_eq!(
            fs::read(staging.join("docs/readme.txt")).unwrap(),
            target_text.as_bytes()
        );
        assert_eq!(
            fs::read(staging.join("added/new.txt")).unwrap(),
            b"brand new file\n"
        );
        assert!(!staging.join("remove-me.bin").exists());
        assert_eq!(outcome.target_tree_sha256, tree_sha256(&manifest.files));
    }

    #[test]
    fn wrong_version_base_tamper_and_oversized_assets_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let target = dir.path().join("target");
        write_tree(&base, &[("app.bin", b"base contents")]);
        write_tree(&target, &[("app.bin", b"updated contents")]);
        let delta_path = dir.path().join("delta.bin");
        let metadata = generate_delta(
            "delta.bin",
            "2.270101.1",
            &base,
            "2.270101.2",
            &target,
            &delta_path,
        )
        .unwrap();
        let reference = delta_ref(&metadata);
        let manifest = manifest_for("2.270101.2", &target, reference.clone(), metadata.size + 1);
        let base_tree = collect_files(&base).unwrap();
        let staging = dir.path().join("staging");

        assert!(
            select_delta(&manifest, "2.270101.0", &base_tree)
                .unwrap()
                .is_none()
        );
        let wrong_tree = vec![FileEntry {
            path: "app.bin".to_owned(),
            size: 1,
            sha256: sha256_hex(b"x"),
        }];
        assert!(
            apply_delta(
                &base,
                &wrong_tree,
                &delta_path,
                &reference,
                &manifest,
                &staging
            )
            .is_err()
        );

        let mut tampered = fs::read(&delta_path).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        let tampered_path = dir.path().join("tampered.bin");
        fs::write(&tampered_path, &tampered).unwrap();
        assert!(
            apply_delta(
                &base,
                &base_tree,
                &tampered_path,
                &reference,
                &manifest,
                &staging
            )
            .is_err()
        );

        let mut oversize_ref = reference.clone();
        oversize_ref.size = MAX_DELTA_ASSET_BYTES + 1;
        let mut bad_manifest = manifest.clone();
        bad_manifest.deltas = vec![oversize_ref];
        assert!(
            apply_delta(
                &base,
                &base_tree,
                &delta_path,
                &bad_manifest.deltas[0],
                &bad_manifest,
                &staging
            )
            .is_err()
        );
    }

    #[test]
    fn downgrade_generation_and_manifest_selection_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let target = dir.path().join("target");
        write_tree(&base, &[("app.bin", b"same")]);
        write_tree(&target, &[("app.bin", b"same")]);
        let error = generate_delta(
            "delta.bin",
            "2.270101.2",
            &base,
            "2.270101.1",
            &target,
            &dir.path().join("delta.bin"),
        )
        .expect_err("downgrade must fail");
        assert!(matches!(error, UpdateError::Delta(_)));
        let error = generate_delta(
            "delta.bin",
            "2.270101.1",
            &base,
            "2.270101.1",
            &target,
            &dir.path().join("delta.bin"),
        )
        .expect_err("same version must fail");
        assert!(matches!(error, UpdateError::Delta(_)));
    }

    #[test]
    fn malicious_path_in_a_bundle_is_rejected_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let target = dir.path().join("target");
        write_tree(&base, &[("app.bin", b"base")]);
        write_tree(&target, &[("app.bin", b"target")]);
        let metadata = generate_delta(
            "delta.bin",
            "2.270101.1",
            &base,
            "2.270101.2",
            &target,
            &dir.path().join("delta.bin"),
        )
        .unwrap();
        let reference = delta_ref(&metadata);
        let manifest = manifest_for("2.270101.2", &target, reference.clone(), metadata.size + 1);
        let base_tree = collect_files(&base).unwrap();
        let delta_path = dir.path().join("bad.bin");
        let bytes = fs::read(dir.path().join("delta.bin")).unwrap();
        // Replace the valid target-operation path with a traversal path of the
        // same length, then adjust the length prefix? The original path is
        // longer than the malicious one; encode a fresh bundle instead.
        drop(bytes);
        let bad = Bundle {
            base_version: "2.270101.1".to_owned(),
            target_version: "2.270101.2".to_owned(),
            base_tree_sha256: tree_sha256(&base_tree),
            target_tree_sha256: tree_sha256(&manifest.files),
            replace: vec![ReplaceOp {
                path: "../escape".to_owned(),
                base_size: 0,
                base_sha256: String::new(),
                target_size: 1,
                target_sha256: sha256_hex(b"x"),
                steps: vec![Step::Insert {
                    raw_len: 1,
                    compressed: zstd_compress(b"x").unwrap(),
                }],
            }],
            delete: vec![],
        };
        fs::write(&delta_path, encode_bundle(&bad).unwrap()).unwrap();
        let (size, sha) = sha256_file(&delta_path).unwrap();
        let mut bad_ref = reference;
        bad_ref.size = size;
        bad_ref.sha256 = sha;
        let mut bad_manifest = manifest;
        bad_manifest.deltas = vec![bad_ref.clone()];
        let error = apply_delta(
            &base,
            &base_tree,
            &delta_path,
            &bad_ref,
            &bad_manifest,
            &dir.path().join("staging"),
        )
        .expect_err("traversal must be rejected");
        assert!(matches!(error, UpdateError::UnsafePath(_)));
    }

    #[test]
    fn oversized_declared_file_is_rejected_by_parser() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let target = dir.path().join("target");
        write_tree(&base, &[("app.bin", b"base")]);
        write_tree(&target, &[("app.bin", b"target")]);
        let delta_path = dir.path().join("delta.bin");
        let metadata = generate_delta(
            "delta.bin",
            "2.270101.1",
            &base,
            "2.270101.2",
            &target,
            &delta_path,
        )
        .unwrap();
        let mut bytes = fs::read(&delta_path).unwrap();
        // Locate the target_size field: header (8+4+1+3+12) + 4 strings +
        // op_count(4) + tag(1) + path(2+7) + base_size(8) + base_sha(2+64) = 133.
        let target_size_offset = 8
            + 4
            + 1
            + 3
            + 12
            + (2 + 13)
            + (2 + 13)
            + (2 + 64)
            + (2 + 64)
            + 4
            + 1
            + (2 + 7)
            + 8
            + (2 + 64);
        bytes[target_size_offset..target_size_offset + 8]
            .copy_from_slice(&(MAX_FILE_BYTES + 1).to_le_bytes());
        assert!(decode_bundle(&bytes).is_err(), "oversized target must fail");
        assert!(!metadata.sha256.is_empty());
    }
}
