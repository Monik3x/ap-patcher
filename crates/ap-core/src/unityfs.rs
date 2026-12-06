use crate::codec::UnityCnCipher;
use crate::error::{PatchError, Result};
use lzma_rust2::{LzmaOptions, LzmaReader, LzmaWriter};
use std::io::{Cursor, Read, Write};

pub const UNITYFS_SIGNATURE: &[u8] = b"UnityFS\0";
pub const FLAG_COMPRESSION_MASK: u32 = 0x3f;
pub const FLAG_BLOCKS_INFO_AT_END: u32 = 0x80;
pub const FLAG_BLOCK_INFO_NEED_PADDING: u32 = 0x200;
pub const FLAG_UNITYCN_MASK: u32 = 0x1400;
pub const BLOCK_FLAG_ENCRYPTED: u16 = 0x100;

/// Blocks-info bytes per block: uncompressed size, compressed size, flags.
const BLOCK_INFO_SIZE: usize = 4 + 4 + 2;
/// Blocks-info bytes per node with an empty path: offset, size, flags, NUL.
const MIN_NODE_INFO_SIZE: usize = 8 + 8 + 4 + 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnityFsBlockInfo {
    pub uncompressed_size: u32,
    pub compressed_size: u32,
    pub flags: u16,
}

#[derive(Debug, Clone)]
pub struct UnityFsNode {
    pub path: String,
    pub flags: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct UnityFsBundle {
    pub format_version: u32,
    pub unity_version: String,
    pub generator_version: String,
    pub flags: u32,
    pub unitycn: Option<UnityCnCipher>,
    pub original_data_hash: [u8; 16],
    pub original_blocks: Vec<UnityFsBlockInfo>,
    /// Raw on-disk bytes (compressed and, if flagged, UnityCN-encrypted) for each original block,
    /// allowing unchanged blocks to be copied verbatim without recompression.
    original_block_raws: Vec<Vec<u8>>,
    /// Original concatenated uncompressed stream when parsed from disk.
    original_stream: Option<Vec<u8>>,
    pub block_flags_template: u16,
    pub block_chunk_size: usize,
    pub nodes: Vec<UnityFsNode>,
    /// Original raw bundle bytes when parsed from disk; returned verbatim by `rebuild()` if `dirty == false`.
    original_raw: Option<Vec<u8>>,
    pub dirty: bool,
}

struct BeReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BeReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn read_bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(PatchError::Format(format!(
                "UnityFS truncated at 0x{:x} (need {n} bytes)",
                self.pos
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    /// Read a `u32` element count and reject it unless `count * min_elem_size` bytes remain.
    fn read_count(&mut self, min_elem_size: usize, what: &str) -> Result<usize> {
        let count = self.read_u32()? as usize;
        let remaining = self.buf.len().saturating_sub(self.pos);
        if count.saturating_mul(min_elem_size) > remaining {
            return Err(PatchError::Format(format!(
                "UnityFS {what} count {count} exceeds the remaining {remaining} bytes"
            )));
        }
        Ok(count)
    }
    fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_be_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }
    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }
    fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }
    fn read_cstr(&mut self) -> Result<String> {
        let start = self.pos;
        while self.pos < self.buf.len() && self.buf[self.pos] != 0 {
            self.pos += 1;
        }
        if self.pos >= self.buf.len() {
            return Err(PatchError::Format("unterminated UnityFS C-string".into()));
        }
        let s = String::from_utf8(self.buf[start..self.pos].to_vec())
            .map_err(|e| PatchError::Format(format!("invalid UTF-8 in UnityFS string: {e}")))?;
        self.pos += 1;
        Ok(s)
    }
    fn align(&mut self, alignment: usize) {
        let rem = self.pos % alignment;
        if rem != 0 {
            self.pos += alignment - rem;
        }
    }
}

/// Largest output an LZ4 block can produce per input byte. A sequence of `b` match-length
/// extension bytes costs at least `3 + b` input bytes (token, offset, extensions) and yields at
/// most `19 + 255 * b` output bytes; literals copy one byte per input byte.
const LZ4_MAX_EXPANSION: usize = 255;

/// Upper bound on LZMA output per input byte. The range coder's most probable binary decision
/// costs at least -log2(1 - 31/2048) ~= 0.022 bits, and the cheapest 273-byte rep match takes
/// about 14 decisions, so real streams stay below ~7,000x; 16,384x leaves headroom.
const LZMA_MAX_EXPANSION: usize = 1 << 14;

/// Largest LZMA dictionary the decoder will allocate (the `-9` preset maximum).
const LZMA_MAX_DICT: usize = 64 << 20;

/// Decompress one block (or the blocks-info section) to exactly `uncompressed_size` bytes.
fn decompress_chunk(
    comp_type: u32,
    compressed: &[u8],
    uncompressed_size: usize,
) -> Result<Vec<u8>> {
    let out = decompress_unchecked_len(comp_type, compressed, uncompressed_size)?;
    if out.len() != uncompressed_size {
        return Err(PatchError::Format(format!(
            "UnityFS chunk decompressed to {} bytes, header declares {uncompressed_size}",
            out.len()
        )));
    }
    Ok(out)
}

fn decompress_unchecked_len(
    comp_type: u32,
    compressed: &[u8],
    uncompressed_size: usize,
) -> Result<Vec<u8>> {
    match comp_type {
        0 => {
            if compressed.len() != uncompressed_size {
                return Err(PatchError::Format(format!(
                    "uncompressed UnityFS block size mismatch: {} != {uncompressed_size}",
                    compressed.len()
                )));
            }
            Ok(compressed.to_vec())
        }
        1 => {
            if compressed.len() < 5 {
                return Err(PatchError::Format("truncated LZMA props in UnityFS".into()));
            }
            let props = compressed[0];
            let dict_size = u32::from_le_bytes(compressed[1..5].try_into().unwrap());
            if uncompressed_size > compressed.len().saturating_mul(LZMA_MAX_EXPANSION) {
                return Err(PatchError::Format(format!(
                    "LZMA chunk of {} bytes cannot expand to {uncompressed_size} bytes",
                    compressed.len()
                )));
            }
            // The decoder allocates min(dict_size, uncompressed_size) up front.
            if (dict_size as usize).min(uncompressed_size) > LZMA_MAX_DICT {
                return Err(PatchError::Format(format!(
                    "LZMA dictionary of {dict_size} bytes exceeds {LZMA_MAX_DICT}"
                )));
            }
            let mut reader = LzmaReader::new_with_props(
                Cursor::new(&compressed[5..]),
                uncompressed_size as u64,
                props,
                dict_size,
                None,
            )
            .map_err(|e| PatchError::Format(format!("LZMA init failed: {e}")))?;
            let mut out = Vec::new();
            reader
                .read_to_end(&mut out)
                .map_err(|e| PatchError::Format(format!("LZMA decompress failed: {e}")))?;
            Ok(out)
        }
        2 | 3 => {
            if uncompressed_size > compressed.len().saturating_mul(LZ4_MAX_EXPANSION) {
                return Err(PatchError::Format(format!(
                    "LZ4 chunk of {} bytes cannot expand to {uncompressed_size} bytes",
                    compressed.len()
                )));
            }
            lz4_flex::block::decompress(compressed, uncompressed_size)
                .map_err(|e| PatchError::Format(format!("LZ4 decompress failed: {e}")))
        }
        other => Err(PatchError::Unsupported(format!(
            "unsupported UnityFS compression type {other}"
        ))),
    }
}

fn compress_lzma_compact(raw: &[u8]) -> Result<Vec<u8>> {
    let mut opts = LzmaOptions::with_preset(6);
    opts.dict_size = raw.len().next_power_of_two().clamp(0x1000, 1 << 20) as u32;
    let mut out = Vec::new();
    let mut writer = LzmaWriter::new_no_header(&mut out, &opts, false)
        .map_err(|e| PatchError::Format(format!("LZMA writer init failed: {e}")))?;
    writer
        .write_all(raw)
        .map_err(|e| PatchError::Format(format!("LZMA write failed: {e}")))?;
    writer
        .finish()
        .map_err(|e| PatchError::Format(format!("LZMA finish failed: {e}")))?;
    let mut with_props = Vec::with_capacity(5 + out.len());
    with_props.push(opts.get_props());
    with_props.extend_from_slice(&opts.dict_size.to_le_bytes());
    with_props.extend_from_slice(&out);
    let check = decompress_chunk(1, &with_props, raw.len())?;
    if check != raw {
        return Err(PatchError::Format(
            "LZMA compact block readback mismatch".into(),
        ));
    }
    Ok(with_props)
}

/// Pure-Rust LZ4HC block compressor using a 32K hash-chain table and lazy match evaluation.
/// Produces standard LZ4 raw blocks compatible with Unity's LZ4/LZ4HC decoder and UnityCN cipher.
pub fn compress_lz4_hc(raw: &[u8]) -> Vec<u8> {
    const MIN_MATCH: usize = 4;
    const LAST_LITERALS: usize = 5;
    const MF_LIMIT: usize = 12;
    const MAX_DISTANCE: usize = 65_535;
    const HASH_BITS: u32 = 15;
    const HASH_SIZE: usize = 1 << HASH_BITS;
    const MAX_CHAIN: usize = 128;

    let len = raw.len();
    if len == 0 {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(len + (len / 255) + 16);
    if len < MF_LIMIT {
        emit_lz4_literals(&mut out, raw);
        return out;
    }

    #[inline]
    fn hash4(data: &[u8], pos: usize) -> usize {
        let v = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        ((v.wrapping_mul(2_654_435_761)) >> (32 - HASH_BITS)) as usize
    }

    fn emit_ext_len(out: &mut Vec<u8>, mut extra: usize) {
        while extra >= 255 {
            out.push(255);
            extra -= 255;
        }
        out.push(extra as u8);
    }

    fn emit_lz4_literals(out: &mut Vec<u8>, lits: &[u8]) {
        let lit_len = lits.len();
        if lit_len >= 15 {
            out.push(0xf0);
            emit_ext_len(out, lit_len - 15);
        } else {
            out.push((lit_len as u8) << 4);
        }
        out.extend_from_slice(lits);
    }

    fn emit_lz4_sequence(out: &mut Vec<u8>, lits: &[u8], offset: u16, match_len: usize) {
        let lit_len = lits.len();
        let ml_code = match_len - MIN_MATCH;
        let tok_lit = lit_len.min(15) as u8;
        let tok_ml = ml_code.min(15) as u8;
        out.push((tok_lit << 4) | tok_ml);
        if lit_len >= 15 {
            emit_ext_len(out, lit_len - 15);
        }
        out.extend_from_slice(lits);
        out.extend_from_slice(&offset.to_le_bytes());
        if ml_code >= 15 {
            emit_ext_len(out, ml_code - 15);
        }
    }

    let mut head = vec![-1i32; HASH_SIZE];
    let mut prev = vec![-1i32; 65_536];
    let match_start_limit = len - MF_LIMIT;
    let match_end_limit = len - LAST_LITERALS;
    let hash_limit = len - MIN_MATCH;

    let mut inserted_up_to: usize = 0;
    let insert_pos = |p: usize, head: &mut [i32], prev: &mut [i32]| {
        if p <= hash_limit {
            let h = hash4(raw, p);
            prev[p & 0xffff] = head[h];
            head[h] = p as i32;
        }
    };

    let find_best = |pos: usize, head: &[i32], prev: &[i32]| -> (usize, usize) {
        if pos > match_start_limit {
            return (0, 0);
        }
        let h = hash4(raw, pos);
        let mut cand = head[h];
        let mut best_len = 0usize;
        let mut best_off = 0usize;
        let mut steps = 0usize;
        let max_len = match_end_limit - pos;
        let target4 = &raw[pos..pos + 4];

        while cand >= 0 && steps < MAX_CHAIN {
            let c = cand as usize;
            if c >= pos {
                break;
            }
            let dist = pos - c;
            if dist > MAX_DISTANCE {
                break;
            }
            steps += 1;

            if (best_len < MIN_MATCH || raw[c + best_len] == raw[pos + best_len])
                && &raw[c..c + 4] == target4
            {
                let mut mlen = 4usize;
                while mlen < max_len && raw[c + mlen] == raw[pos + mlen] {
                    mlen += 1;
                }
                if mlen > best_len {
                    best_len = mlen;
                    best_off = dist;
                    if best_len >= 1024 || best_len == max_len {
                        break;
                    }
                }
            }

            let next = prev[c & 0xffff];
            if next >= cand {
                break;
            }
            cand = next;
        }
        (best_len, best_off)
    };

    let mut anchor = 0usize;
    let mut pos = 0usize;

    while pos <= match_start_limit {
        while inserted_up_to < pos {
            insert_pos(inserted_up_to, &mut head, &mut prev);
            inserted_up_to += 1;
        }
        let (mut mlen, mut moff) = find_best(pos, &head, &prev);
        insert_pos(pos, &mut head, &mut prev);
        inserted_up_to = pos + 1;

        if mlen < MIN_MATCH {
            pos += 1;
            continue;
        }

        // Lazy evaluation: check pos + 1 for a strictly longer match.
        while pos < match_start_limit {
            let (nlen, noff) = find_best(pos + 1, &head, &prev);
            insert_pos(pos + 1, &mut head, &mut prev);
            inserted_up_to = pos + 2;
            if nlen > mlen {
                pos += 1;
                mlen = nlen;
                moff = noff;
            } else {
                break;
            }
        }

        emit_lz4_sequence(&mut out, &raw[anchor..pos], moff as u16, mlen);
        pos += mlen;
        anchor = pos;
    }

    if anchor < len {
        emit_lz4_literals(&mut out, &raw[anchor..]);
    }
    out
}

fn compress_chunk(comp_type: u32, raw: &[u8]) -> Result<Vec<u8>> {
    match comp_type {
        0 => Ok(raw.to_vec()),
        1 => compress_lzma_compact(raw),
        2 | 3 => Ok(compress_lz4_hc(raw)),
        other => Err(PatchError::Unsupported(format!(
            "unsupported UnityFS compression type {other}"
        ))),
    }
}

impl UnityFsBundle {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        format_version: u32,
        unity_version: String,
        generator_version: String,
        flags: u32,
        unitycn: Option<UnityCnCipher>,
        block_flags_template: u16,
        block_chunk_size: usize,
        nodes: Vec<UnityFsNode>,
    ) -> Self {
        Self {
            format_version,
            unity_version,
            generator_version,
            flags,
            unitycn,
            original_data_hash: [0u8; 16],
            original_blocks: Vec::new(),
            original_block_raws: Vec::new(),
            original_stream: None,
            block_flags_template,
            block_chunk_size,
            nodes,
            original_raw: None,
            dirty: true,
        }
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Parse a UnityFS v6/v7/v8 bundle, preserving original bytes so untouched bundles stay byte-identical.
    pub fn parse(data: &[u8], aes128_key: Option<&[u8; 16]>) -> Result<Self> {
        let mut r = BeReader::new(data);
        let sig = r.read_cstr()?;
        if sig != "UnityFS" {
            return Err(PatchError::Format(format!(
                "unexpected bundle signature '{sig}'"
            )));
        }
        let format_version = r.read_u32()?;
        let unity_version = r.read_cstr()?;
        let generator_version = r.read_cstr()?;
        let file_size = r.read_u64()? as usize;
        let comp_blocks_info_size = r.read_u32()? as usize;
        let uncomp_blocks_info_size = r.read_u32()? as usize;
        let flags = r.read_u32()?;

        if file_size != data.len() {
            return Err(PatchError::Format(format!(
                "UnityFS size mismatch: header {file_size} != actual {}",
                data.len()
            )));
        }

        let unitycn = if (flags & FLAG_UNITYCN_MASK) != 0 {
            let key = aes128_key
                .ok_or_else(|| PatchError::Crypto("UnityCN bundle requires AES-128 key".into()))?;
            let hdr_bytes = r.read_bytes(70)?;
            Some(UnityCnCipher::from_header(key, hdr_bytes)?)
        } else {
            None
        };

        if format_version >= 7 {
            r.align(16);
        }

        let info_comp_type = flags & FLAG_COMPRESSION_MASK;
        let (blocks_info_raw, data_start, data_end) = if (flags & FLAG_BLOCKS_INFO_AT_END) != 0 {
            let start = r.pos;
            let info_off = data
                .len()
                .checked_sub(comp_blocks_info_size)
                .filter(|&off| off >= start)
                .ok_or_else(|| PatchError::Format("blocks_info_size exceeds bundle size".into()))?;
            let info_slice = &data[info_off..];
            (
                decompress_chunk(info_comp_type, info_slice, uncomp_blocks_info_size)?,
                start,
                info_off,
            )
        } else {
            let info_slice = r.read_bytes(comp_blocks_info_size)?;
            if (flags & FLAG_BLOCK_INFO_NEED_PADDING) != 0 {
                r.align(16);
            }
            (
                decompress_chunk(info_comp_type, info_slice, uncomp_blocks_info_size)?,
                r.pos,
                data.len(),
            )
        };

        let mut ir = BeReader::new(&blocks_info_raw);
        let mut original_data_hash = [0u8; 16];
        original_data_hash.copy_from_slice(ir.read_bytes(16)?);
        let block_count = ir.read_count(BLOCK_INFO_SIZE, "block")?;
        let mut blocks = Vec::with_capacity(block_count);
        for _ in 0..block_count {
            blocks.push(UnityFsBlockInfo {
                uncompressed_size: ir.read_u32()?,
                compressed_size: ir.read_u32()?,
                flags: ir.read_u16()?,
            });
        }
        let node_count = ir.read_count(MIN_NODE_INFO_SIZE, "node")?;
        let mut node_meta = Vec::with_capacity(node_count);
        for _ in 0..node_count {
            let offset = ir.read_u64()? as usize;
            let size = ir.read_u64()? as usize;
            let nflags = ir.read_u32()?;
            let path = ir.read_cstr()?;
            node_meta.push((offset, size, nflags, path));
        }

        // Every block must sit between the header and `data_end` (the trailing blocks-info
        // section, when present) before any block is copied or decompressed.
        let mut block_ranges = Vec::with_capacity(block_count);
        let mut cursor = data_start;
        for (idx, blk) in blocks.iter().enumerate() {
            let end = cursor
                .checked_add(blk.compressed_size as usize)
                .filter(|&end| end <= data_end)
                .ok_or_else(|| {
                    PatchError::Format(format!(
                        "UnityFS block {idx} extends past the block data region"
                    ))
                })?;
            block_ranges.push(cursor..end);
            cursor = end;
        }

        // Declared sizes are untrusted until each block decompresses to its exact length.
        let mut stream = Vec::new();
        let mut original_block_raws = Vec::with_capacity(block_count);
        for (idx, (blk, range)) in blocks.iter().zip(block_ranges).enumerate() {
            let raw_slice = &data[range];
            original_block_raws.push(raw_slice.to_vec());
            let comp_type = (blk.flags & 0x3f) as u32;
            let encrypted = (blk.flags & BLOCK_FLAG_ENCRYPTED) != 0;
            let chunk = if encrypted {
                if comp_type == 1 {
                    return Err(PatchError::Crypto(
                        "UnityCN cannot encrypt LZMA blocks".into(),
                    ));
                }
                let cipher = unitycn.as_ref().ok_or_else(|| {
                    PatchError::Crypto("encrypted block without UnityCN header".into())
                })?;
                let mut tmp = raw_slice.to_vec();
                cipher.decrypt_lz4_block(&mut tmp, idx)?;
                decompress_chunk(comp_type, &tmp, blk.uncompressed_size as usize)?
            } else {
                decompress_chunk(comp_type, raw_slice, blk.uncompressed_size as usize)?
            };
            stream.extend_from_slice(&chunk);
        }

        let mut node_spans: Vec<(usize, usize, usize)> = Vec::with_capacity(node_count);
        for (idx, (offset, size, _, path)) in node_meta.iter().enumerate() {
            let end = offset.checked_add(*size).ok_or_else(|| {
                PatchError::Format(format!(
                    "UnityFS node '{path}' ({offset}+{size}) exceeds stream ({})",
                    stream.len()
                ))
            })?;
            if end > stream.len() {
                return Err(PatchError::Format(format!(
                    "UnityFS node '{path}' ({offset}+{size}) exceeds stream ({})",
                    stream.len()
                )));
            }
            if *size > 0 {
                node_spans.push((*offset, end, idx));
            }
        }
        node_spans.sort_unstable();
        if let Some(pair) = node_spans.windows(2).find(|w| w[1].0 < w[0].1) {
            return Err(PatchError::Format(format!(
                "UnityFS nodes '{}' and '{}' overlap",
                node_meta[pair[0].2].3, node_meta[pair[1].2].3
            )));
        }

        let mut nodes = Vec::with_capacity(node_count);
        for (offset, size, nflags, path) in node_meta {
            nodes.push(UnityFsNode {
                path,
                flags: nflags,
                data: stream[offset..offset + size].to_vec(),
            });
        }

        let block_flags_template = blocks
            .iter()
            .find(|b| (b.flags & 0x3f) != 0)
            .or_else(|| blocks.first())
            .map(|b| b.flags)
            .unwrap_or(2);
        let block_chunk_size = blocks
            .iter()
            .map(|b| b.uncompressed_size as usize)
            .max()
            .filter(|&s| s >= 0x1000)
            .unwrap_or(0x20000);

        Ok(Self {
            format_version,
            unity_version,
            generator_version,
            flags,
            unitycn,
            original_data_hash,
            original_blocks: blocks,
            original_block_raws,
            original_stream: Some(stream),
            block_flags_template,
            block_chunk_size,
            nodes,
            original_raw: Some(data.to_vec()),
            dirty: false,
        })
    }

    /// Rebuild this bundle. If unmodified (`!dirty`) and parsed from raw bytes, returns the original
    /// bundle byte-for-byte unchanged.
    pub fn rebuild(&self) -> Result<Vec<u8>> {
        self.rebuild_to_fit(None)
    }

    /// Rebuild this bundle, preserving untouched blocks raw verbatim and using LZ4HC + optional
    /// compact unencrypted LZMA fallback + trailing zero padding to fit `target_slot_size` exactly
    /// when possible.
    pub fn rebuild_to_fit(&self, target_slot_size: Option<usize>) -> Result<Vec<u8>> {
        if !self.dirty {
            if let Some(orig) = &self.original_raw {
                if target_slot_size.map(|s| s == orig.len()).unwrap_or(true) {
                    return Ok(orig.clone());
                }
            }
        }

        let mut stream = Vec::new();
        let mut node_entries = Vec::with_capacity(self.nodes.len());
        for node in &self.nodes {
            let offset = stream.len() as u64;
            let size = node.data.len() as u64;
            stream.extend_from_slice(&node.data);
            node_entries.push((offset, size, node.flags, node.path.as_str()));
        }

        let default_comp_type = (self.block_flags_template & 0x3f) as u32;
        let default_encrypted =
            (self.block_flags_template & BLOCK_FLAG_ENCRYPTED) != 0 && self.unitycn.is_some();
        let chunk_size = self.block_chunk_size.max(0x4000);

        // Slice stream into chunks, keeping original block boundaries when total length matches.
        let orig_stream_ref = self.original_stream.as_deref();
        let can_reuse_orig_blocks = orig_stream_ref.is_some()
            && !self.original_blocks.is_empty()
            && self.original_block_raws.len() == self.original_blocks.len();

        let mut chunk_ranges: Vec<(usize, usize)> = Vec::new();
        if can_reuse_orig_blocks && orig_stream_ref.unwrap().len() == stream.len() {
            let mut off = 0usize;
            for blk in &self.original_blocks {
                let end = off + blk.uncompressed_size as usize;
                chunk_ranges.push((off, end));
                off = end;
            }
            debug_assert_eq!(off, stream.len());
        } else {
            let mut off = 0usize;
            while off < stream.len() {
                let end = (off + chunk_size).min(stream.len());
                chunk_ranges.push((off, end));
                off = end;
            }
            if chunk_ranges.is_empty() {
                chunk_ranges.push((0, 0));
            }
        }

        struct BuiltBlock {
            uncomp_start: usize,
            uncomp_end: usize,
            comp_bytes: Vec<u8>,
            flags: u16,
            dirty: bool,
        }

        let mut built_blocks: Vec<BuiltBlock> = Vec::with_capacity(chunk_ranges.len());
        let mut orig_cursor = 0usize;
        let mut prefix_aligned = can_reuse_orig_blocks;

        for (idx, &(start, end)) in chunk_ranges.iter().enumerate() {
            let chunk = &stream[start..end];
            let reused = if prefix_aligned && idx < self.original_blocks.len() {
                let orig_blk = &self.original_blocks[idx];
                let orig_len = orig_blk.uncompressed_size as usize;
                let orig_end = orig_cursor + orig_len;
                let orig_stream = orig_stream_ref.unwrap();
                if orig_len == chunk.len()
                    && orig_end <= orig_stream.len()
                    && chunk == &orig_stream[orig_cursor..orig_end]
                {
                    orig_cursor = orig_end;
                    Some((self.original_block_raws[idx].clone(), orig_blk.flags))
                } else {
                    if orig_len == chunk.len() && orig_end <= orig_stream.len() {
                        orig_cursor = orig_end;
                    } else {
                        prefix_aligned = false;
                    }
                    None
                }
            } else {
                None
            };

            if let Some((raw_bytes, orig_flags)) = reused {
                built_blocks.push(BuiltBlock {
                    uncomp_start: start,
                    uncomp_end: end,
                    comp_bytes: raw_bytes,
                    flags: orig_flags,
                    dirty: false,
                });
                continue;
            }

            let target_flags = self
                .original_blocks
                .get(idx)
                .map(|b| b.flags)
                .unwrap_or_else(|| {
                    if default_encrypted {
                        (default_comp_type as u16) | BLOCK_FLAG_ENCRYPTED
                    } else {
                        default_comp_type as u16
                    }
                });
            let comp_type = (target_flags & 0x3f) as u32;
            let encrypted = (target_flags & BLOCK_FLAG_ENCRYPTED) != 0 && self.unitycn.is_some();

            let mut comp = compress_chunk(comp_type, chunk)?;
            let mut final_flags = if encrypted {
                (comp_type as u16) | BLOCK_FLAG_ENCRYPTED
            } else {
                comp_type as u16
            };

            if encrypted {
                let cipher = self.unitycn.as_ref().unwrap();
                cipher.encrypt_lz4_block(&mut comp, idx)?;
            } else if comp_type != 0 && comp.len() >= chunk.len() {
                comp = chunk.to_vec();
                final_flags = 0;
            }

            built_blocks.push(BuiltBlock {
                uncomp_start: start,
                uncomp_end: end,
                comp_bytes: comp,
                flags: final_flags,
                dirty: true,
            });
        }

        let assemble = |blocks: &[BuiltBlock], pad_to: Option<usize>| -> Result<(Vec<u8>, usize)> {
            let mut info_uncomp = Vec::new();
            info_uncomp.extend_from_slice(&self.original_data_hash);
            info_uncomp.extend_from_slice(&(blocks.len() as u32).to_be_bytes());
            for b in blocks {
                let usz = (b.uncomp_end - b.uncomp_start) as u32;
                info_uncomp.extend_from_slice(&usz.to_be_bytes());
                info_uncomp.extend_from_slice(&(b.comp_bytes.len() as u32).to_be_bytes());
                info_uncomp.extend_from_slice(&b.flags.to_be_bytes());
            }
            info_uncomp.extend_from_slice(&(node_entries.len() as u32).to_be_bytes());
            for &(off, size, nflags, path) in &node_entries {
                info_uncomp.extend_from_slice(&off.to_be_bytes());
                info_uncomp.extend_from_slice(&size.to_be_bytes());
                info_uncomp.extend_from_slice(&nflags.to_be_bytes());
                info_uncomp.extend_from_slice(path.as_bytes());
                info_uncomp.push(0);
            }

            let info_comp_type = self.flags & FLAG_COMPRESSION_MASK;
            let info_comp = compress_chunk(info_comp_type, &info_uncomp)?;

            let mut out = Vec::new();
            out.extend_from_slice(UNITYFS_SIGNATURE);
            out.extend_from_slice(&self.format_version.to_be_bytes());
            out.extend_from_slice(self.unity_version.as_bytes());
            out.push(0);
            out.extend_from_slice(self.generator_version.as_bytes());
            out.push(0);

            let file_size_pos = out.len();
            out.extend_from_slice(&0u64.to_be_bytes());
            out.extend_from_slice(&(info_comp.len() as u32).to_be_bytes());
            out.extend_from_slice(&(info_uncomp.len() as u32).to_be_bytes());
            out.extend_from_slice(&self.flags.to_be_bytes());

            if let Some(cn) = &self.unitycn {
                out.extend_from_slice(&cn.raw_header);
            }
            if self.format_version >= 7 {
                while out.len() % 16 != 0 {
                    out.push(0);
                }
            }

            let blocks_total_bytes: usize = blocks.iter().map(|b| b.comp_bytes.len()).sum();
            if (self.flags & FLAG_BLOCKS_INFO_AT_END) != 0 {
                let raw_total = out.len() + blocks_total_bytes + info_comp.len();
                for b in blocks {
                    out.extend_from_slice(&b.comp_bytes);
                }
                if let Some(slot) = pad_to {
                    if raw_total < slot {
                        out.resize(out.len() + (slot - raw_total), 0);
                    }
                }
                out.extend_from_slice(&info_comp);
                let total_len = out.len() as u64;
                out[file_size_pos..file_size_pos + 8].copy_from_slice(&total_len.to_be_bytes());
                Ok((out, raw_total))
            } else {
                out.extend_from_slice(&info_comp);
                if (self.flags & FLAG_BLOCK_INFO_NEED_PADDING) != 0 {
                    while out.len() % 16 != 0 {
                        out.push(0);
                    }
                }
                let raw_total = out.len() + blocks_total_bytes;
                for b in blocks {
                    out.extend_from_slice(&b.comp_bytes);
                }
                if let Some(slot) = pad_to {
                    if raw_total < slot {
                        out.resize(slot, 0);
                    }
                }
                let total_len = out.len() as u64;
                out[file_size_pos..file_size_pos + 8].copy_from_slice(&total_len.to_be_bytes());
                Ok((out, raw_total))
            }
        };

        let (mut best_out, mut raw_total) = assemble(&built_blocks, target_slot_size)?;
        let Some(slot) = target_slot_size else {
            return Ok(best_out);
        };
        if raw_total <= slot {
            return Ok(best_out);
        }

        // Stage 1 fallback: try unencrypted compact LZMA (flags = 1) on dirty blocks.
        let mut improved = false;
        for b in &mut built_blocks {
            if !b.dirty || (b.flags & 0x3f) == 1 {
                continue;
            }
            let chunk = &stream[b.uncomp_start..b.uncomp_end];
            if chunk.is_empty() {
                continue;
            }
            if let Ok(lzma_bytes) = compress_lzma_compact(chunk) {
                if lzma_bytes.len() < b.comp_bytes.len() {
                    b.comp_bytes = lzma_bytes;
                    b.flags = 1;
                    improved = true;
                }
            }
        }
        if improved {
            let (out, rt) = assemble(&built_blocks, Some(slot))?;
            if rt < raw_total {
                best_out = out;
                raw_total = rt;
            }
            if raw_total <= slot {
                return Ok(best_out);
            }
        }

        // Stage 2 fallback: compress remaining largest non-LZMA blocks with unencrypted LZMA
        // until the bundle fits inside `slot`.
        let mut candidates: Vec<usize> = built_blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| (b.flags & 0x3f) != 1 && b.uncomp_end > b.uncomp_start)
            .map(|(i, _)| i)
            .collect();
        candidates.sort_by(|&a, &b| {
            built_blocks[b]
                .comp_bytes
                .len()
                .cmp(&built_blocks[a].comp_bytes.len())
        });

        for idx in candidates {
            let chunk = &stream[built_blocks[idx].uncomp_start..built_blocks[idx].uncomp_end];
            if let Ok(lzma_bytes) = compress_lzma_compact(chunk) {
                if lzma_bytes.len() < built_blocks[idx].comp_bytes.len() {
                    built_blocks[idx].comp_bytes = lzma_bytes;
                    built_blocks[idx].flags = 1;
                    let (out, rt) = assemble(&built_blocks, Some(slot))?;
                    if rt < raw_total {
                        best_out = out;
                        raw_total = rt;
                    }
                    if raw_total <= slot {
                        return Ok(best_out);
                    }
                }
            }
        }

        Ok(best_out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_unityfs_unitycn_roundtrip_and_untouched_byte_identity() {
        let aes_key = *b"manjuu_test_key!";
        let sbox = [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
        let k = [[1, 3, 5, 7], [2, 4, 6, 8], [9, 11, 13, 15], [0, 2, 4, 6]];
        let cn = UnityCnCipher::build_header(&aes_key, sbox, k, [0x11; 16], [0x22; 16]).unwrap();

        let payload =
            b"CAB-test payload repeated repeated repeated repeated 1234567890!".repeat(10);
        let bundle = UnityFsBundle::new(
            7,
            "5.x.x".into(),
            "2022.3.42f1".into(),
            0x0043 | FLAG_UNITYCN_MASK,
            Some(cn),
            0x0103,
            0x20000,
            vec![UnityFsNode {
                path: "CAB-test123".into(),
                flags: 4,
                data: payload.clone(),
            }],
        );

        let raw = bundle.rebuild().unwrap();
        let parsed = UnityFsBundle::parse(&raw, Some(&aes_key)).unwrap();
        assert!(!parsed.dirty);
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.nodes[0].data, payload);
        // Untouched bundle must remain byte-identical!
        assert_eq!(parsed.rebuild().unwrap(), raw);
    }

    #[test]
    fn test_lz4_hc_roundtrip_and_rebuild_to_fit_reuse_and_lzma_fallback() {
        let aes_key = *b"manjuu_test_key!";
        let sbox = [15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0];
        let k = [[1, 3, 5, 7], [2, 4, 6, 8], [9, 11, 13, 15], [0, 2, 4, 6]];
        let cn = UnityCnCipher::build_header(&aes_key, sbox, k, [0x11; 16], [0x22; 16]).unwrap();

        // Multi-block payload: 2 blocks (256 KiB total) so block 0 stays clean while block 1 changes.
        let mut block0 = Vec::with_capacity(0x20000);
        for i in 0..(0x20000 / 16) {
            block0.extend_from_slice(&(i as u32).to_le_bytes());
            block0.extend_from_slice(b"BLOCK0_DATA!");
        }
        // Block 1 starts moderately compressible with LZ4HC, then becomes harder to compress with
        // LZ4 while remaining much smaller under LZMA (long-distance / skewed-entropy pattern).
        let mut block1 = vec![0x41u8; 0x20000];
        for i in (0..block1.len()).step_by(37) {
            block1[i] = ((i * 73 + 19) & 0xff) as u8;
        }
        let mut stream = Vec::with_capacity(0x40000);
        stream.extend_from_slice(&block0);
        stream.extend_from_slice(&block1);

        // Direct LZ4HC roundtrip check.
        let hc = compress_lz4_hc(&stream);
        assert_eq!(
            lz4_flex::block::decompress(&hc, stream.len()).unwrap(),
            stream
        );

        let bundle = UnityFsBundle::new(
            7,
            "5.x.x".into(),
            "2022.3.42f1".into(),
            0x0043 | FLAG_UNITYCN_MASK,
            Some(cn),
            0x0103,
            0x20000,
            vec![UnityFsNode {
                path: "CAB-multi".into(),
                flags: 4,
                data: stream,
            }],
        );
        let orig_raw = bundle.rebuild().unwrap();
        let mut parsed = UnityFsBundle::parse(&orig_raw, Some(&aes_key)).unwrap();
        assert_eq!(parsed.original_blocks.len(), 2);
        let orig_block0_raw = parsed.original_block_raws[0].clone();

        // 1. Mutate only block 1 slightly so it fits inside `orig_raw.len()` with zero-padding;
        // block 0 must be reused raw verbatim.
        parsed.nodes[0].data[0x20000..0x20020].fill(0x41);
        parsed.dirty = true;
        let fitted = parsed.rebuild_to_fit(Some(orig_raw.len())).unwrap();
        assert_eq!(fitted.len(), orig_raw.len());
        let reparsed = UnityFsBundle::parse(&fitted, Some(&aes_key)).unwrap();
        assert_eq!(reparsed.original_block_raws[0], orig_block0_raw);
        assert_eq!(reparsed.nodes[0].data, parsed.nodes[0].data);

        // 2. Make block 1 exceed its LZ4HC size while LZMA compresses it well below the slot.
        // A 4-symbol deterministic PRNG stream is poorly compressed by LZ4 (short matches) but
        // compresses ~4x with LZMA's range coder.
        let mut state: u32 = 0x1234_5678;
        for b in &mut parsed.nodes[0].data[0x20000..] {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = match (state >> 30) & 3 {
                0 => b'A',
                1 => b'B',
                2 => b'C',
                _ => b'D',
            };
        }
        let tight_slot = orig_raw.len() + 30_000;
        let lz4_only = parsed.rebuild_to_fit(None).unwrap();
        assert!(lz4_only.len() > tight_slot);

        let lzma_fitted = parsed.rebuild_to_fit(Some(tight_slot)).unwrap();
        assert_eq!(lzma_fitted.len(), tight_slot);
        let reparsed_lzma = UnityFsBundle::parse(&lzma_fitted, Some(&aes_key)).unwrap();
        assert_eq!(reparsed_lzma.original_blocks[1].flags & 0x3f, 1);
        assert_eq!(reparsed_lzma.nodes[0].data, parsed.nodes[0].data);

        // 3. Even when an impossible slot forces every LZMA fallback stage to run, the returned
        // archive must never grow larger than the baseline `rebuild_to_fit(None)` output.
        let impossible = parsed.rebuild_to_fit(Some(1)).unwrap();
        assert!(impossible.len() <= lz4_only.len());
        let reparsed_impossible = UnityFsBundle::parse(&impossible, Some(&aes_key)).unwrap();
        assert_eq!(reparsed_impossible.nodes[0].data, parsed.nodes[0].data);
    }
}
