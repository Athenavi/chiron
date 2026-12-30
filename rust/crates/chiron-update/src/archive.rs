//! Minimal, strict ZIP reader for full update payloads.
//!
//! Release payloads are built with `Compress-Archive`, so entries are either
//! stored or raw-deflated. This module supports exactly that subset and rejects
//! encryption, ZIP64, multi-disk archives, symlinks, path traversal, duplicate
//! names, entries that are not declared by the signed manifest, and any
//! size/CRC/SHA-256 mismatch. It intentionally has no external dependencies so
//! the production update path does not pull a new crate into the license
//! inventory.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::UpdateError;
use crate::hash::sha256_hex;
use crate::manifest::{FileEntry, validate_relative_path};

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const MAX_ZIP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const MAX_CENTRAL_DIRECTORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_COMMENT_BYTES: usize = 65_535;
const MAX_DEFLATE_BITS: usize = 15;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractionReport {
    pub files: usize,
    pub bytes: u64,
}

fn archive_error(message: impl Into<String>) -> UpdateError {
    UpdateError::Archive(message.into())
}

fn le_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn le_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn read_exact_at(reader: &mut File, offset: u64, buffer: &mut [u8]) -> Result<(), UpdateError> {
    reader.seek(SeekFrom::Start(offset))?;
    reader.read_exact(buffer).map_err(|error| {
        if error.kind() == std::io::ErrorKind::UnexpectedEof {
            archive_error("zip is truncated")
        } else {
            UpdateError::Io(error)
        }
    })
}

fn find_eocd_offset(tail: &[u8]) -> Result<usize, UpdateError> {
    if tail.len() < 22 {
        return Err(archive_error("zip is too small"));
    }
    for position in (0..=tail.len() - 22).rev() {
        if le_u32(tail, position) == EOCD_SIGNATURE {
            let comment_len = usize::from(le_u16(tail, position + 20));
            if position + 22 + comment_len == tail.len() {
                return Ok(position);
            }
        }
    }
    Err(archive_error(
        "zip end-of-central-directory record was not found",
    ))
}

fn ensure_empty_staging(staging_dir: &Path) -> Result<(), UpdateError> {
    match fs::symlink_metadata(staging_dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                return Err(UpdateError::UnsafePath(format!(
                    "staging path is not a regular directory: {}",
                    staging_dir.display()
                )));
            }
            if fs::read_dir(staging_dir)?.next().is_some() {
                return Err(archive_error("staging directory must be empty"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(staging_dir)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Extracts a full payload zip into `staging_dir`, which must be empty.
///
/// Only files declared in `expected` are accepted and every one of them must
/// be present. Content is checked against each entry's size and SHA-256. On
/// failure the staging directory is emptied again so a partial extraction can
/// never be mistaken for a prepared target tree.
pub fn extract_zip_to_staging(
    zip_path: &Path,
    staging_dir: &Path,
    expected: &[FileEntry],
) -> Result<ExtractionReport, UpdateError> {
    ensure_empty_staging(staging_dir)?;
    let result = extract_zip_inner(zip_path, staging_dir, expected);
    if result.is_err() {
        let _ = fs::remove_dir_all(staging_dir);
        let _ = fs::create_dir_all(staging_dir);
    }
    result
}

fn extract_zip_inner(
    zip_path: &Path,
    staging_dir: &Path,
    expected: &[FileEntry],
) -> Result<ExtractionReport, UpdateError> {
    if expected.is_empty() {
        return Err(archive_error("manifest has no expected files"));
    }
    let mut expected_map: HashMap<&str, &FileEntry> = HashMap::new();
    for entry in expected {
        validate_relative_path(&entry.path)?;
        if expected_map.insert(entry.path.as_str(), entry).is_some() {
            return Err(archive_error(format!(
                "duplicate manifest path: {}",
                entry.path
            )));
        }
    }

    let mut reader = File::open(zip_path)?;
    let file_len = reader.metadata()?.len();
    if file_len == 0 || file_len > MAX_ZIP_BYTES {
        return Err(archive_error("zip size is outside the supported range"));
    }
    let tail_len = usize::try_from(file_len.min((MAX_COMMENT_BYTES + 22) as u64))
        .map_err(|_| archive_error("zip size is outside the supported range"))?;
    let mut tail = vec![0u8; tail_len];
    read_exact_at(&mut reader, file_len - tail_len as u64, &mut tail)?;
    let eocd = find_eocd_offset(&tail)?;
    let disk = le_u16(&tail, eocd + 4);
    let central_disk = le_u16(&tail, eocd + 6);
    let entries_on_disk = le_u16(&tail, eocd + 8);
    let entries_total = le_u16(&tail, eocd + 10);
    let central_size = u64::from(le_u32(&tail, eocd + 12));
    let central_offset = u64::from(le_u32(&tail, eocd + 16));
    if disk != 0 || central_disk != 0 || entries_on_disk != entries_total {
        return Err(archive_error("multi-disk zip archives are not supported"));
    }
    if entries_total == 0xffff || central_size == 0xffff_ffff || central_offset == 0xffff_ffff {
        return Err(archive_error("ZIP64 archives are not supported"));
    }
    if usize::from(entries_total) > MAX_ENTRIES {
        return Err(archive_error("zip contains too many entries"));
    }
    if central_size > MAX_CENTRAL_DIRECTORY_BYTES {
        return Err(archive_error(
            "zip central directory exceeds the supported size",
        ));
    }
    let eocd_file_offset = file_len - tail_len as u64 + eocd as u64;
    let central_end = central_offset
        .checked_add(central_size)
        .ok_or_else(|| archive_error("zip central directory offset overflow"))?;
    if central_end > eocd_file_offset {
        return Err(archive_error(
            "zip central directory overlaps the end record",
        ));
    }
    let mut central = vec![
        0u8;
        usize::try_from(central_size)
            .map_err(|_| archive_error("zip central directory is too large"))?
    ];
    read_exact_at(&mut reader, central_offset, &mut central)?;

    let mut position = 0usize;
    let mut seen_names = HashSet::new();
    let mut extracted = HashSet::new();
    let mut extracted_bytes = 0u64;

    for _ in 0..entries_total {
        let header = central
            .get(position..position.saturating_add(46))
            .ok_or_else(|| archive_error("zip central directory entry is truncated"))?;
        if le_u32(header, 0) != CENTRAL_SIGNATURE {
            return Err(archive_error(
                "zip central directory entry has a bad signature",
            ));
        }
        let flags = le_u16(header, 8);
        let method = le_u16(header, 10);
        let crc = le_u32(header, 16);
        let compressed_size = u64::from(le_u32(header, 20));
        let uncompressed_size = u64::from(le_u32(header, 24));
        let name_len = usize::from(le_u16(header, 28));
        let extra_len = usize::from(le_u16(header, 30));
        let comment_len = usize::from(le_u16(header, 32));
        let disk_start = le_u16(header, 34);
        let external_attrs = le_u32(header, 38);
        let local_offset = u64::from(le_u32(header, 42));

        let name_start = position + 46;
        let name_end = name_start
            .checked_add(name_len)
            .ok_or_else(|| archive_error("zip entry name offset overflow"))?;
        let raw_name = central
            .get(name_start..name_end)
            .ok_or_else(|| archive_error("zip entry name is truncated"))?;
        let advance = 46usize
            .checked_add(name_len)
            .and_then(|value| value.checked_add(extra_len))
            .and_then(|value| value.checked_add(comment_len))
            .ok_or_else(|| archive_error("zip central directory entry overflow"))?;
        position = position
            .checked_add(advance)
            .ok_or_else(|| archive_error("zip central directory position overflow"))?;
        if position > central.len() {
            return Err(archive_error("zip central directory entry is truncated"));
        }

        if flags & 0x0001 != 0 {
            return Err(archive_error("encrypted zip entries are not supported"));
        }
        if disk_start != 0 {
            return Err(archive_error("multi-disk zip archives are not supported"));
        }
        if local_offset == 0xffff_ffff
            || compressed_size == 0xffff_ffff
            || uncompressed_size == 0xffff_ffff
        {
            return Err(archive_error("ZIP64 entries are not supported"));
        }
        let raw_name = std::str::from_utf8(raw_name)
            .map_err(|_| archive_error("zip entry name is not valid UTF-8"))?;
        let name = raw_name.replace('\\', "/");
        let unix_type = (external_attrs >> 16) & 0o170000;
        let is_directory =
            name.ends_with('/') || external_attrs & 0x10 != 0 || unix_type == 0o040000;
        if is_directory {
            continue;
        }
        if unix_type != 0 && unix_type != 0o100000 {
            return Err(UpdateError::UnsafePath(format!(
                "zip entry is not a regular file: {name}"
            )));
        }
        validate_relative_path(&name)?;
        if !seen_names.insert(name.to_ascii_lowercase()) {
            return Err(archive_error(format!("duplicate zip entry: {name}")));
        }
        let Some(expected_entry) = expected_map.get(name.as_str()) else {
            return Err(archive_error(format!(
                "zip entry is not declared by the manifest: {name}"
            )));
        };
        if method != 0 && method != 8 {
            return Err(archive_error(format!(
                "unsupported zip compression method {method} for {name}"
            )));
        }
        if uncompressed_size != expected_entry.size {
            return Err(UpdateError::SizeMismatch {
                path: PathBuf::from(&name),
                expected: expected_entry.size,
                actual: uncompressed_size,
            });
        }
        if compressed_size > MAX_ZIP_BYTES {
            return Err(archive_error("zip entry exceeds the supported size"));
        }

        let mut local_header = [0u8; 30];
        read_exact_at(&mut reader, local_offset, &mut local_header)?;
        if le_u32(&local_header, 0) != LOCAL_SIGNATURE {
            return Err(archive_error("zip local file header has a bad signature"));
        }
        let local_flags = le_u16(&local_header, 6);
        let local_method = le_u16(&local_header, 8);
        let local_name_len = usize::from(le_u16(&local_header, 26));
        let local_extra_len = usize::from(le_u16(&local_header, 28));
        if local_flags & 0x0001 != 0 {
            return Err(archive_error("encrypted zip entries are not supported"));
        }
        if local_method != method {
            return Err(archive_error(format!(
                "zip local header method differs for {name}"
            )));
        }
        let mut local_name = vec![0u8; local_name_len];
        read_exact_at(
            &mut reader,
            local_offset
                .checked_add(30)
                .ok_or_else(|| archive_error("zip local header offset overflow"))?,
            &mut local_name,
        )?;
        let local_name = std::str::from_utf8(&local_name)
            .map_err(|_| archive_error("zip entry name is not valid UTF-8"))?
            .replace('\\', "/");
        if local_name != name {
            return Err(archive_error(format!(
                "zip local header name differs for {name}"
            )));
        }
        let data_start = local_offset
            .checked_add(30)
            .and_then(|value| value.checked_add(local_name_len as u64))
            .and_then(|value| value.checked_add(local_extra_len as u64))
            .ok_or_else(|| archive_error("zip entry data offset overflow"))?;
        let data_end = data_start
            .checked_add(compressed_size)
            .ok_or_else(|| archive_error("zip entry data offset overflow"))?;
        if data_end > file_len {
            return Err(archive_error("zip entry data is truncated"));
        }
        let mut compressed = vec![
            0u8;
            usize::try_from(compressed_size)
                .map_err(|_| archive_error("zip entry is too large"))?
        ];
        read_exact_at(&mut reader, data_start, &mut compressed)?;
        let data = if method == 0 {
            if compressed_size != uncompressed_size {
                return Err(archive_error(format!(
                    "stored zip entry has inconsistent sizes: {name}"
                )));
            }
            compressed
        } else {
            inflate_raw(
                &compressed,
                usize::try_from(uncompressed_size)
                    .map_err(|_| archive_error("zip entry is too large"))?,
            )?
        };
        if data.len() as u64 != uncompressed_size {
            return Err(UpdateError::SizeMismatch {
                path: PathBuf::from(&name),
                expected: uncompressed_size,
                actual: data.len() as u64,
            });
        }
        if crc32(&data) != crc {
            return Err(archive_error(format!("zip CRC mismatch for {name}")));
        }
        let actual_sha256 = sha256_hex(&data);
        if !actual_sha256.eq_ignore_ascii_case(&expected_entry.sha256) {
            return Err(UpdateError::DigestMismatch {
                path: PathBuf::from(&name),
                expected: expected_entry.sha256.clone(),
                actual: actual_sha256,
            });
        }
        let destination = staging_dir.join(&name);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut output = File::create(&destination)?;
        output.write_all(&data)?;
        output.sync_all()?;
        extracted_bytes += data.len() as u64;
        extracted.insert(name);
    }

    for entry in expected {
        if !extracted.contains(&entry.path) {
            return Err(archive_error(format!(
                "zip is missing staged file: {}",
                entry.path
            )));
        }
    }
    Ok(ExtractionReport {
        files: extracted.len(),
        bytes: extracted_bytes,
    })
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_position: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bit_position: 0,
        }
    }

    fn read_bits(&mut self, count: u8) -> Result<u32, UpdateError> {
        let count = usize::from(count);
        if count == 0 {
            return Ok(0);
        }
        let total_bits = self
            .data
            .len()
            .checked_mul(8)
            .ok_or_else(|| archive_error("deflate stream is too large"))?;
        let end = self
            .bit_position
            .checked_add(count)
            .ok_or_else(|| archive_error("deflate bit offset overflow"))?;
        if end > total_bits {
            return Err(archive_error("unexpected end of deflate stream"));
        }
        let mut value = 0u32;
        for index in 0..count {
            let position = self.bit_position + index;
            let bit = (self.data[position / 8] >> (position % 8)) & 1;
            value |= u32::from(bit) << index;
        }
        self.bit_position = end;
        Ok(value)
    }

    fn align_to_byte(&mut self) {
        self.bit_position = (self.bit_position + 7) & !7;
    }

    fn read_aligned_bytes(&mut self, len: usize, output: &mut Vec<u8>) -> Result<(), UpdateError> {
        let start = self.bit_position / 8;
        let end = start
            .checked_add(len)
            .ok_or_else(|| archive_error("deflate block offset overflow"))?;
        let bytes = self
            .data
            .get(start..end)
            .ok_or_else(|| archive_error("unexpected end of deflate stream"))?;
        output.extend_from_slice(bytes);
        self.bit_position = end
            .checked_mul(8)
            .ok_or_else(|| archive_error("deflate bit offset overflow"))?;
        Ok(())
    }
}

struct Huffman {
    count: [u16; 16],
    symbol: Vec<u16>,
}

impl Huffman {
    fn from_lengths(lengths: &[u8]) -> Result<Self, UpdateError> {
        let mut count = [0u16; 16];
        for &len in lengths {
            if usize::from(len) > MAX_DEFLATE_BITS {
                return Err(archive_error("invalid Huffman code length"));
            }
            count[usize::from(len)] += 1;
        }
        if usize::from(count[0]) == lengths.len() {
            return Ok(Self {
                count,
                symbol: Vec::new(),
            });
        }
        let mut left: i32 = 1;
        for &value in &count[1..] {
            left <<= 1;
            left -= i32::from(value);
            if left < 0 {
                return Err(archive_error("over-subscribed Huffman tree"));
            }
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 {
            offsets[len + 1] = offsets[len] + count[len];
        }
        let mut symbol = vec![0u16; lengths.len()];
        for (index, &len) in lengths.iter().enumerate() {
            if len != 0 {
                let slot = usize::from(offsets[usize::from(len)]);
                let Some(destination) = symbol.get_mut(slot) else {
                    return Err(archive_error("invalid Huffman table"));
                };
                *destination = index as u16;
                offsets[usize::from(len)] += 1;
            }
        }
        Ok(Self { count, symbol })
    }

    fn decode(&self, bits: &mut BitReader<'_>) -> Result<u16, UpdateError> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=MAX_DEFLATE_BITS {
            code |= bits.read_bits(1)? as i32;
            let count = i32::from(self.count[len]);
            if code - count < first {
                let slot = usize::try_from(index + (code - first))
                    .map_err(|_| archive_error("invalid Huffman code"))?;
                return self
                    .symbol
                    .get(slot)
                    .copied()
                    .ok_or_else(|| archive_error("invalid Huffman code"));
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(archive_error("invalid Huffman code"))
    }
}

fn literal_length_codes() -> [u8; 288] {
    let mut lengths = [0u8; 288];
    lengths[..144].fill(8);
    lengths[144..256].fill(9);
    lengths[256..280].fill(7);
    lengths[280..].fill(8);
    lengths
}

fn fixed_trees() -> Result<(Huffman, Huffman), UpdateError> {
    let literal = Huffman::from_lengths(&literal_length_codes())?;
    let distance = Huffman::from_lengths(&[5u8; 32])?;
    Ok((literal, distance))
}

fn dynamic_trees(bits: &mut BitReader<'_>) -> Result<(Huffman, Huffman), UpdateError> {
    let literal_count = bits.read_bits(5)? as usize + 257;
    let distance_count = bits.read_bits(5)? as usize + 1;
    let code_length_count = bits.read_bits(4)? as usize + 4;
    if literal_count > 286 || distance_count > 30 {
        return Err(archive_error("invalid dynamic Huffman header"));
    }
    const ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    let mut code_lengths = [0u8; 19];
    for &index in &ORDER[..code_length_count] {
        code_lengths[index] = bits.read_bits(3)? as u8;
    }
    let code_tree = Huffman::from_lengths(&code_lengths)?;
    let total = literal_count + distance_count;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        match code_tree.decode(bits)? {
            value @ 0..=15 => lengths.push(value as u8),
            16 => {
                let previous = *lengths
                    .last()
                    .ok_or_else(|| archive_error("Huffman repeat has no previous length"))?;
                let repeat = bits.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(archive_error("Huffman repeat exceeds the table size"));
                }
                lengths.resize(lengths.len() + repeat, previous);
            }
            17 => {
                let repeat = bits.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(archive_error("Huffman zero repeat exceeds the table size"));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = bits.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err(archive_error("Huffman zero repeat exceeds the table size"));
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => return Err(archive_error("invalid Huffman code-length symbol")),
        }
    }
    if lengths[256] == 0 {
        return Err(archive_error(
            "dynamic Huffman tree has no end-of-block code",
        ));
    }
    let literal = Huffman::from_lengths(&lengths[..literal_count])?;
    let distance = Huffman::from_lengths(&lengths[literal_count..])?;
    Ok((literal, distance))
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

fn inflate_block(
    bits: &mut BitReader<'_>,
    literal: &Huffman,
    distance: &Huffman,
    output: &mut Vec<u8>,
    limit: usize,
) -> Result<(), UpdateError> {
    loop {
        let symbol = literal.decode(bits)?;
        if symbol < 256 {
            if output.len() >= limit {
                return Err(archive_error(
                    "deflate output exceeds the declared uncompressed size",
                ));
            }
            output.push(symbol as u8);
        } else if symbol == 256 {
            return Ok(());
        } else if symbol <= 285 {
            let index = usize::from(symbol - 257);
            let length =
                usize::from(LENGTH_BASE[index]) + bits.read_bits(LENGTH_EXTRA[index])? as usize;
            let distance_symbol = distance.decode(bits)?;
            let distance_index = usize::from(distance_symbol);
            if distance_index >= DISTANCE_BASE.len() {
                return Err(archive_error("invalid deflate distance code"));
            }
            let back = usize::from(DISTANCE_BASE[distance_index])
                + bits.read_bits(DISTANCE_EXTRA[distance_index])? as usize;
            if back == 0 || back > output.len() {
                return Err(archive_error("deflate distance points before the output"));
            }
            let remaining = limit
                .checked_sub(output.len())
                .ok_or_else(|| archive_error("deflate output overflow"))?;
            if length > remaining {
                return Err(archive_error(
                    "deflate output exceeds the declared uncompressed size",
                ));
            }
            let start = output.len() - back;
            for offset in 0..length {
                let byte = output[start + offset];
                output.push(byte);
            }
        } else {
            return Err(archive_error("invalid deflate literal/length code"));
        }
    }
}

fn inflate_raw(input: &[u8], expected_len: usize) -> Result<Vec<u8>, UpdateError> {
    let mut bits = BitReader::new(input);
    let mut output = Vec::with_capacity(expected_len.min(1024 * 1024));
    loop {
        let is_final = bits.read_bits(1)? != 0;
        let block_type = bits.read_bits(2)?;
        match block_type {
            0 => {
                bits.align_to_byte();
                let length = bits.read_bits(16)?;
                let complement = bits.read_bits(16)?;
                if length as u16 != !(complement as u16) {
                    return Err(archive_error("stored deflate block has an invalid length"));
                }
                let length = length as usize;
                let remaining = expected_len
                    .checked_sub(output.len())
                    .ok_or_else(|| archive_error("deflate output overflow"))?;
                if length > remaining {
                    return Err(archive_error(
                        "deflate output exceeds the declared uncompressed size",
                    ));
                }
                bits.read_aligned_bytes(length, &mut output)?;
            }
            1 => {
                let (literal, distance) = fixed_trees()?;
                inflate_block(&mut bits, &literal, &distance, &mut output, expected_len)?;
            }
            2 => {
                let (literal, distance) = dynamic_trees(&mut bits)?;
                inflate_block(&mut bits, &literal, &distance, &mut output, expected_len)?;
            }
            _ => return Err(archive_error("invalid deflate block type")),
        }
        if is_final {
            break;
        }
    }
    if output.len() != expected_len {
        return Err(archive_error(format!(
            "deflate size mismatch: expected {expected_len}, got {}",
            output.len()
        )));
    }
    Ok(output)
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;

    fn entry(path: &str, bytes: &[u8]) -> FileEntry {
        FileEntry {
            path: path.to_owned(),
            size: bytes.len() as u64,
            sha256: sha256_hex(bytes),
        }
    }

    fn stored_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut output = Vec::new();
        let mut central = Vec::new();
        for (name, bytes) in files {
            let crc = crc32(bytes);
            let offset = output.len() as u32;
            output.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            output.extend_from_slice(&20u16.to_le_bytes());
            output.extend_from_slice(&0u16.to_le_bytes());
            output.extend_from_slice(&0u16.to_le_bytes());
            output.extend_from_slice(&0u16.to_le_bytes());
            output.extend_from_slice(&0u16.to_le_bytes());
            output.extend_from_slice(&crc.to_le_bytes());
            output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            output.extend_from_slice(&(name.len() as u16).to_le_bytes());
            output.extend_from_slice(&0u16.to_le_bytes());
            output.extend_from_slice(name.as_bytes());
            output.extend_from_slice(bytes);

            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            central.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let central_offset = output.len() as u32;
        let central_size = central.len() as u32;
        output.extend_from_slice(&central);
        output.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output.extend_from_slice(&(files.len() as u16).to_le_bytes());
        output.extend_from_slice(&(files.len() as u16).to_le_bytes());
        output.extend_from_slice(&central_size.to_le_bytes());
        output.extend_from_slice(&central_offset.to_le_bytes());
        output.extend_from_slice(&0u16.to_le_bytes());
        output
    }

    #[test]
    fn extracts_and_verifies_stored_zip_entries() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("payload.zip");
        let stage = dir.path().join("stage");
        let files: &[(&str, &[u8])] = &[
            ("chiron-desktop.exe", b"desktop-binary"),
            ("resources/data.txt", b"resource-data"),
        ];
        fs::write(&zip, stored_zip(files)).unwrap();
        let expected: Vec<FileEntry> = files
            .iter()
            .map(|(path, bytes)| entry(path, bytes))
            .collect();
        let report = extract_zip_to_staging(&zip, &stage, &expected).unwrap();
        assert_eq!(report.files, 2);
        assert_eq!(report.bytes, 14 + 13);
        assert_eq!(
            fs::read(stage.join("chiron-desktop.exe")).unwrap(),
            b"desktop-binary"
        );
        assert_eq!(
            fs::read(stage.join("resources/data.txt")).unwrap(),
            b"resource-data"
        );
    }

    #[test]
    fn rejects_traversal_undeclared_missing_and_tampered_entries() {
        let dir = tempfile::tempdir().unwrap();
        let stage = dir.path().join("stage");
        let zip = dir.path().join("payload.zip");

        fs::write(
            &zip,
            stored_zip(&[("../escape.txt", b"escape"), ("app.exe", b"app")]),
        )
        .unwrap();
        let expected = vec![entry("app.exe", b"app")];
        assert!(matches!(
            extract_zip_to_staging(&zip, &stage, &expected),
            Err(UpdateError::UnsafePath(_))
        ));
        assert!(!stage.join("escape.txt").exists());

        fs::write(
            &zip,
            stored_zip(&[("app.exe", b"app"), ("extra.txt", b"extra")]),
        )
        .unwrap();
        assert!(matches!(
            extract_zip_to_staging(&zip, &stage, &expected),
            Err(UpdateError::Archive(_))
        ));

        fs::write(&zip, stored_zip(&[("other.exe", b"app")])).unwrap();
        assert!(matches!(
            extract_zip_to_staging(&zip, &stage, &expected),
            Err(UpdateError::Archive(_))
        ));

        fs::write(&zip, stored_zip(&[("app.exe", b"bad")])).unwrap();
        assert!(matches!(
            extract_zip_to_staging(&zip, &stage, &expected),
            Err(UpdateError::DigestMismatch { .. })
        ));
        assert!(!stage.join("app.exe").exists());
    }

    #[test]
    fn deflate_round_trip_handles_fixed_dynamic_and_stored_blocks() {
        // Deflate bytes (raw, wbits=-15) for "hello hello hello hello\n",
        // generated with zlib.
        let hello = b"hello hello hello hello\n";
        let stream = [
            0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0xb9, 0x00,
        ];
        assert_eq!(inflate_raw(&stream, hello.len()).unwrap(), hello);

        // A larger payload compresses with dynamic Huffman codes. The expected
        // bytes and the raw-deflate stream were generated with zlib.
        let mut dynamic_plain = b"The quick brown fox jumps over the lazy dog. ".repeat(200);
        dynamic_plain.extend_from_slice(b"end");
        let dynamic_stream = "edcad11182301400b055de044cc30202054569114485e9750deef29dd4d714cfedd6dea359ca27475fbe316ed3bc4679a7255e7f7e5c8e3dba325451cbb22ccbb22ccbb22ccbb22ccbb22ccbb22ccbb22ccbb22ccbf23973cadd0f";
        let dynamic_bytes = (0..dynamic_stream.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&dynamic_stream[index..index + 2], 16).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            inflate_raw(&dynamic_bytes, dynamic_plain.len()).unwrap(),
            dynamic_plain
        );

        // A stored block: final=1, type=0, 3 bits; align; LEN/NLEN; data.
        let mut stored = vec![0x01u8];
        let len = hello.len() as u16;
        stored.extend_from_slice(&len.to_le_bytes());
        stored.extend_from_slice(&(!len).to_le_bytes());
        stored.extend_from_slice(hello);
        assert_eq!(inflate_raw(&stored, hello.len()).unwrap(), hello);
    }
}
