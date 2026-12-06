use crate::catalog::CatalogIndex;
use crate::codec::MMAP_HEADER_SIZE;
use crate::error::{PatchError, Result};
use crate::hash::{gameplay_context_key, sha256_hex};
use crate::vstring::VStringPool;
use serde::Serialize;
use std::collections::BTreeMap;

pub const LRGB_MAGIC: &[u8; 8] = b"LRGB1001";
pub const MOB_PROFILE_VALUE_COUNT: usize = 15;

pub const MOB_GROUND_PROFILES: [&str; 4] = [
    "BIG_WORLD_AOI2D_LOW_PC",
    "BIG_WORLD_AOI2D_MIDDLE_PC",
    "BIG_WORLD_AOI2D_HIGH_PC",
    "BIG_WORLD_AOI2D_BEST_PC",
];

pub const MOB_FLY_PROFILES: [&str; 4] = [
    "BIG_WORLD_AOI2D_LOW_PCFly",
    "BIG_WORLD_AOI2D_MIDDLE_PCFly",
    "BIG_WORLD_AOI2D_HIGH_PCFly",
    "BIG_WORLD_AOI2D_BEST_PCFly",
];

#[derive(Debug, Clone)]
pub struct TableDirectory {
    pub base_tables: BTreeMap<String, usize>,
    pub locales: BTreeMap<String, BTreeMap<String, usize>>,
}

#[derive(Debug, Clone)]
pub struct Lrgb2ColRow {
    pub table_name: String,
    pub row_key: i64,
    pub vstring_id_offset: usize,
    pub vstring_id: u32,
}

#[derive(Debug, Clone)]
pub struct MobDistanceProfile {
    pub title: String,
    pub value_vstring_id_offset: usize,
    pub value_vstring_id: u32,
    pub values: Vec<i32>,
}

#[derive(Debug, Clone)]
pub struct GameplayPatchStats {
    pub total_rows: usize,
    pub matched_rows: usize,
    pub replaced_rows: usize,
    pub appended_vstrings: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct LrgbTableHeader {
    pub offset: usize,
    pub table_size: usize,
    pub col_count: u32,
    pub total_rows: u32,
    pub row_count: usize,
    pub section_sizes: [usize; 4],
    pub row_data_bytes: usize,
    pub key_stride: u32,
    pub keys_bytes: usize,
    pub column_types: Vec<String>,
    pub column_labels: Vec<String>,
}

/// Parse the header and optional `0x16`-tagged column type/label sections of any `LRGB1001` table.
pub fn parse_lrgb_table_header(buf: &[u8], off: usize) -> Result<LrgbTableHeader> {
    let table_size = read_u32_le(buf, off)? as usize;
    let table_end = off
        .checked_add(4)
        .and_then(|v| v.checked_add(table_size))
        .ok_or_else(|| PatchError::Format("LRGB table size overflow".into()))?;
    if table_end > buf.len() || off + 0x28 > table_end {
        return Err(PatchError::Format(format!(
            "LRGB table at 0x{off:x} out of bounds"
        )));
    }
    if &buf[off + 4..off + 12] != LRGB_MAGIC {
        return Err(PatchError::Format(format!(
            "table at 0x{off:x} missing LRGB1001 magic"
        )));
    }
    let col_count = read_u32_be(buf, off + 0x0c)?;
    let total_rows = read_u32_be(buf, off + 0x10)?;
    if total_rows < 3 {
        return Err(PatchError::Format(format!(
            "invalid total_rows {total_rows} in LRGB table at 0x{off:x}"
        )));
    }
    let row_count = (total_rows - 3) as usize;
    let s0 = read_u32_be(buf, off + 0x14)? as usize;
    let s1 = read_u32_be(buf, off + 0x18)? as usize;
    let s2 = read_u32_be(buf, off + 0x1c)? as usize;
    let s3 = read_u32_be(buf, off + 0x20)? as usize;
    let row_data_bytes = read_u32_le(buf, off + 0x24)? as usize;

    let sec2_off = off
        .checked_add(0x28)
        .and_then(|v| v.checked_add(s0))
        .and_then(|v| v.checked_add(s1))
        .ok_or_else(|| PatchError::Format("LRGB section offset overflow".into()))?;
    let sec3_off = sec2_off
        .checked_add(s2)
        .ok_or_else(|| PatchError::Format("LRGB section offset overflow".into()))?;
    let keys_hdr = sec3_off
        .checked_add(s3)
        .ok_or_else(|| PatchError::Format("LRGB section offset overflow".into()))?;
    if keys_hdr + 8 > table_end {
        return Err(PatchError::Format(format!(
            "LRGB table at 0x{off:x} header out of bounds"
        )));
    }

    let column_types = read_lrgb_string_section(&buf[sec2_off..sec3_off]).unwrap_or_default();
    let column_labels = read_lrgb_string_section(&buf[sec3_off..keys_hdr]).unwrap_or_default();
    let key_stride = read_u32_le(buf, keys_hdr)?;
    let keys_bytes = read_u32_le(buf, keys_hdr + 4)? as usize;

    Ok(LrgbTableHeader {
        offset: off,
        table_size,
        col_count,
        total_rows,
        row_count,
        section_sizes: [s0, s1, s2, s3],
        row_data_bytes,
        key_stride,
        keys_bytes,
        column_types,
        column_labels,
    })
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32> {
    if off + 4 > buf.len() {
        return Err(PatchError::Format(format!("truncated u32 LE at 0x{off:x}")));
    }
    Ok(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()))
}

fn read_u32_be(buf: &[u8], off: usize) -> Result<u32> {
    if off + 4 > buf.len() {
        return Err(PatchError::Format(format!("truncated u32 BE at 0x{off:x}")));
    }
    Ok(u32::from_be_bytes(buf[off..off + 4].try_into().unwrap()))
}

fn read_i64_le(buf: &[u8], off: usize) -> Result<i64> {
    if off + 8 > buf.len() {
        return Err(PatchError::Format(format!("truncated i64 LE at 0x{off:x}")));
    }
    Ok(i64::from_le_bytes(buf[off..off + 8].try_into().unwrap()))
}

fn read_len_str(buf: &[u8], pos: &mut usize) -> Result<String> {
    let len = read_u32_le(buf, *pos)? as usize;
    *pos += 4;
    if *pos + len > buf.len() {
        return Err(PatchError::Format(
            "truncated length-prefixed string in TableDir".into(),
        ));
    }
    let s = String::from_utf8(buf[*pos..*pos + len].to_vec())
        .map_err(|e| PatchError::Format(format!("invalid UTF-8 in TableDir: {e}")))?;
    *pos += len;
    Ok(s)
}

fn read_table_dir(buf: &[u8], pos: &mut usize) -> Result<BTreeMap<String, usize>> {
    let count = read_u32_le(buf, *pos)? as usize;
    *pos += 4;
    if count > 100_000 {
        return Err(PatchError::Format(format!(
            "excessive TableDir count: {count}"
        )));
    }
    let mut map = BTreeMap::new();
    for _ in 0..count {
        let name = read_len_str(buf, pos)?;
        let off = read_u32_le(buf, *pos)? as usize;
        *pos += 4;
        if map.contains_key(&name) {
            return Err(PatchError::Format(format!("duplicate table '{name}'")));
        }
        map.insert(name, off);
    }
    Ok(map)
}

/// Parse the top-level directory of a decrypted `table_data.bytes` buffer starting at `0x1018`.
pub fn parse_table_directory(buf: &[u8]) -> Result<TableDirectory> {
    if buf.len() < MMAP_HEADER_SIZE + 8 {
        return Err(PatchError::Format("table_data.bytes too small".into()));
    }
    let mut pos = MMAP_HEADER_SIZE;
    let base_tables = read_table_dir(buf, &mut pos)?;
    let locale_count = read_u32_le(buf, pos)? as usize;
    pos += 4;
    if locale_count > 100 {
        return Err(PatchError::Format(format!(
            "excessive locale count: {locale_count}"
        )));
    }
    let mut locales = BTreeMap::new();
    for _ in 0..locale_count {
        let loc_name = read_len_str(buf, &mut pos)?;
        let dir = read_table_dir(buf, &mut pos)?;
        if locales.insert(loc_name.clone(), dir).is_some() {
            return Err(PatchError::Format(format!("duplicate locale '{loc_name}'")));
        }
    }
    Ok(TableDirectory {
        base_tables,
        locales,
    })
}

/// Parse all rows from a 2-column `LRGB1001-qI` localization table at `off`.
pub fn parse_lrgb_2col_table(buf: &[u8], table_name: &str, off: usize) -> Result<Vec<Lrgb2ColRow>> {
    let table_size = read_u32_le(buf, off)? as usize;
    let table_end = off + 4 + table_size;
    if table_end > buf.len() || off + 0x28 > table_end {
        return Err(PatchError::Format(format!(
            "LRGB table '{table_name}' out of bounds"
        )));
    }
    if &buf[off + 4..off + 12] != LRGB_MAGIC {
        return Err(PatchError::Format(format!(
            "table '{table_name}' missing LRGB1001 magic"
        )));
    }
    let col_count = read_u32_be(buf, off + 0x0c)?;
    if col_count != 2 {
        return Err(PatchError::Format(format!(
            "expected 2 columns in localization table '{table_name}', got {col_count}"
        )));
    }
    let total_rows = read_u32_be(buf, off + 0x10)?;
    if total_rows < 3 {
        return Err(PatchError::Format(format!(
            "invalid total_rows {total_rows} in '{table_name}'"
        )));
    }
    let row_count = (total_rows - 3) as usize;
    let s0 = read_u32_be(buf, off + 0x14)? as usize;
    let s1 = read_u32_be(buf, off + 0x18)? as usize;
    let s2 = read_u32_be(buf, off + 0x1c)? as usize;
    let s3 = read_u32_be(buf, off + 0x20)? as usize;
    let row_data_bytes = read_u32_le(buf, off + 0x24)? as usize;

    if row_data_bytes != row_count * 12 {
        return Err(PatchError::Format(format!(
            "table '{table_name}' row_data_bytes {row_data_bytes} != {row_count} * 12"
        )));
    }

    let keys_hdr = off + 0x28 + s0 + s1 + s2 + s3;
    let stride = read_u32_le(buf, keys_hdr)?;
    let keys_bytes = read_u32_le(buf, keys_hdr + 4)? as usize;
    let expected_stride = if row_count > 0 { 12 } else { 0 };
    if stride != expected_stride || keys_bytes != row_count * 8 {
        return Err(PatchError::Format(format!(
            "table '{table_name}' invalid key index (stride={stride}, keys_bytes={keys_bytes})"
        )));
    }

    let keys_off = keys_hdr + 8;
    let rows_off = keys_off + keys_bytes;
    if rows_off + row_data_bytes != table_end {
        return Err(PatchError::Format(format!(
            "table '{table_name}' row data end 0x{:x} != table_end 0x{table_end:x}",
            rows_off + row_data_bytes
        )));
    }

    let mut rows = Vec::with_capacity(row_count);
    let mut prev_key: Option<i64> = None;
    for i in 0..row_count {
        let idx_key = read_i64_le(buf, keys_off + i * 8)?;
        if let Some(pk) = prev_key {
            if idx_key <= pk {
                return Err(PatchError::Format(format!(
                    "table '{table_name}' keys not strictly sorted"
                )));
            }
        }
        prev_key = Some(idx_key);

        let r_off = rows_off + i * 12;
        let row_key = read_i64_le(buf, r_off)?;
        if row_key != idx_key {
            return Err(PatchError::Format(format!(
                "table '{table_name}' key index mismatch at row {i}"
            )));
        }
        let vstring_id = read_u32_le(buf, r_off + 8)?;
        rows.push(Lrgb2ColRow {
            table_name: table_name.to_string(),
            row_key,
            vstring_id_offset: r_off + 8,
            vstring_id,
        });
    }

    Ok(rows)
}

/// Patch all `"jp"` localization rows in `table_data` in-place using the native context-key grouping:
/// groups all `(table_name, row_id_decimal)` references by `vstring_id` across every `"jp"` table,
/// computes `gameplay_context_key(jp_text, &refs)`, looks up `("gameplay", key, source_sha256)`,
/// interns the translation once in `pool`, updates all referencing rows, and verifies readback.
pub fn patch_gameplay_tables(
    table_data: &mut [u8],
    pool: &mut VStringPool,
    catalog: &CatalogIndex,
) -> Result<GameplayPatchStats> {
    let empty = std::collections::HashSet::new();
    patch_gameplay_tables_with_bindings(table_data, pool, catalog, &empty).map(|(stats, _)| stats)
}

pub(crate) fn patch_gameplay_tables_with_bindings(
    table_data: &mut [u8],
    pool: &mut VStringPool,
    catalog: &CatalogIndex,
    bound_keys: &std::collections::HashSet<String>,
) -> Result<(
    GameplayPatchStats,
    std::collections::HashMap<String, Option<String>>,
)> {
    let dir = parse_table_directory(table_data)?;
    let jp_tables = dir.locales.get("jp").ok_or_else(|| {
        PatchError::Format("Japanese ('jp') locale missing from table_data.bytes".into())
    })?;

    // Group all row references by VString ID.
    let mut by_vstring: BTreeMap<u32, Vec<Lrgb2ColRow>> = BTreeMap::new();
    let mut total_rows = 0usize;
    for (table_name, &off) in jp_tables {
        let rows = parse_lrgb_2col_table(table_data, table_name, off)?;
        for row in rows {
            total_rows += 1;
            by_vstring.entry(row.vstring_id).or_default().push(row);
        }
    }

    if let Some(ext) = catalog.external_pack() {
        ext.verify_vstring_anchors(pool)?;
    }

    let initial_vstrings = pool.len();
    let mut matched_rows = 0usize;
    let mut replaced_rows = 0usize;
    let mut expected_readback: Vec<(usize, u32, String)> = Vec::new();
    let mut resolved_bindings: std::collections::HashMap<String, Option<String>> =
        std::collections::HashMap::with_capacity(bound_keys.len());
    let has_row_table = catalog
        .external_pack()
        .is_some_and(|ext| !ext.gameplay_by_table_row.is_empty());

    for (vstring_id, rows) in by_vstring {
        let Some(jp_text) = pool.get(vstring_id).map(str::to_string) else {
            continue;
        };
        let refs: Vec<(String, String)> = rows
            .iter()
            .map(|r| (r.table_name.clone(), r.row_key.to_string()))
            .collect();
        let src_sha = sha256_hex(jp_text.as_bytes());
        let ctx_key = gameplay_context_key(&jp_text, &refs);
        let track_binding = bound_keys.contains(&ctx_key);

        if has_row_table {
            let mut fallback_cached: Option<Option<&str>> = None;
            let mut unanimous: Option<Option<&str>> = None;
            for (row, (table_name, row_key_str)) in rows.iter().zip(refs.iter()) {
                let target = catalog
                    .lookup_gameplay_row(table_name, row_key_str, &src_sha)
                    .or_else(|| {
                        *fallback_cached.get_or_insert_with(|| {
                            catalog.lookup_gameplay(&ctx_key, vstring_id, &src_sha)
                        })
                    });
                if track_binding {
                    let effective = target.unwrap_or(jp_text.as_str());
                    match unanimous {
                        None => unanimous = Some(Some(effective)),
                        Some(Some(prev)) if prev == effective => {}
                        _ => unanimous = Some(None),
                    }
                }
                if let Some(target_text) = target {
                    matched_rows += 1;
                    if target_text != jp_text {
                        let new_id = pool.intern(target_text);
                        table_data[row.vstring_id_offset..row.vstring_id_offset + 4]
                            .copy_from_slice(&new_id.to_le_bytes());
                        expected_readback.push((
                            row.vstring_id_offset,
                            new_id,
                            target_text.to_string(),
                        ));
                        replaced_rows += 1;
                    }
                }
            }
            if track_binding {
                let val = unanimous.flatten().map(str::to_string);
                resolved_bindings.insert(ctx_key, val);
            }
        } else if let Some(target_text) = catalog.lookup_gameplay(&ctx_key, vstring_id, &src_sha) {
            if track_binding {
                resolved_bindings.insert(ctx_key, Some(target_text.to_string()));
            }
            matched_rows += rows.len();
            if target_text != jp_text {
                let new_id = pool.intern(target_text);
                for row in &rows {
                    table_data[row.vstring_id_offset..row.vstring_id_offset + 4]
                        .copy_from_slice(&new_id.to_le_bytes());
                    expected_readback.push((
                        row.vstring_id_offset,
                        new_id,
                        target_text.to_string(),
                    ));
                    replaced_rows += 1;
                }
            }
        } else if track_binding {
            resolved_bindings.insert(ctx_key, Some(jp_text));
        }
    }

    for (off, expected_id, expected_text) in &expected_readback {
        let actual_id = read_u32_le(table_data, *off)?;
        if actual_id != *expected_id {
            return Err(PatchError::Format("locale readback ID mismatch".into()));
        }
        if pool.get(actual_id) != Some(expected_text.as_str()) {
            return Err(PatchError::Format("locale readback string mismatch".into()));
        }
    }

    Ok((
        GameplayPatchStats {
            total_rows,
            matched_rows,
            replaced_rows,
            appended_vstrings: pool.len() - initial_vstrings,
        },
        resolved_bindings,
    ))
}

// ---------------------------------------------------------------------------
// Mob Rendering Distance (+0 .. +250) — 3-column LRGB1001 table (`title, type, value`)
// ---------------------------------------------------------------------------

const LRGB_HEADER_STRING_TAG: u8 = 0x16;

fn read_lrgb_string_section(slice: &[u8]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < slice.len() {
        if pos + 2 > slice.len() || slice[pos] != LRGB_HEADER_STRING_TAG {
            return Err(PatchError::Format("invalid LRGB header string tag".into()));
        }
        let len = slice[pos + 1] as usize;
        pos += 2;
        if pos + len > slice.len() {
            return Err(PatchError::Format(
                "truncated LRGB header string section".into(),
            ));
        }
        let s = String::from_utf8(slice[pos..pos + len].to_vec())
            .map_err(|e| PatchError::Format(format!("invalid UTF-8 in LRGB header: {e}")))?;
        pos += len;
        out.push(s);
    }
    Ok(out)
}

/// Locate and parse the 8 `BIG_WORLD_AOI2D_*_PC` / `*Fly` mob distance rows in `table_data.bytes`.
pub fn read_mob_distance_profiles(
    table_data: &[u8],
    pool: &VStringPool,
) -> Result<Vec<MobDistanceProfile>> {
    let dir = parse_table_directory(table_data)?;
    for &off in dir.base_tables.values() {
        if let Ok(profiles) = try_read_mob_table_at(table_data, pool, off) {
            return Ok(profiles);
        }
    }
    Err(PatchError::Mod(
        "Mob distance game table (BIG_WORLD_AOI2D_*_PC) not found or invalid in table_data.bytes"
            .into(),
    ))
}

fn try_read_mob_table_at(
    buf: &[u8],
    pool: &VStringPool,
    off: usize,
) -> Result<Vec<MobDistanceProfile>> {
    let table_size = read_u32_le(buf, off)? as usize;
    let table_end = off + 4 + table_size;
    if table_end > buf.len() || off + 0x28 > table_end || &buf[off + 4..off + 12] != LRGB_MAGIC {
        return Err(PatchError::Format("not an LRGB1001 table".into()));
    }
    let col_count = read_u32_be(buf, off + 0x0c)?;
    if col_count != 3 {
        return Err(PatchError::Format("not a 3-col table".into()));
    }
    let total_rows = read_u32_be(buf, off + 0x10)?;
    if total_rows < 3 {
        return Err(PatchError::Format("invalid row count".into()));
    }
    let row_count = (total_rows - 3) as usize;
    let s0 = read_u32_be(buf, off + 0x14)? as usize;
    let s1 = read_u32_be(buf, off + 0x18)? as usize;
    let s2 = read_u32_be(buf, off + 0x1c)? as usize;
    let s3 = read_u32_be(buf, off + 0x20)? as usize;
    let row_data_bytes = read_u32_le(buf, off + 0x24)? as usize;

    let sec2_off = off + 0x28 + s0 + s1;
    let sec3_off = sec2_off
        .checked_add(s2)
        .ok_or_else(|| PatchError::Format("mob table header overflow".into()))?;
    let keys_hdr = sec3_off
        .checked_add(s3)
        .ok_or_else(|| PatchError::Format("mob table header overflow".into()))?;
    if keys_hdr + 8 > table_end {
        return Err(PatchError::Format("mob table header out of bounds".into()));
    }
    let types = read_lrgb_string_section(&buf[sec2_off..sec3_off])?;
    let labels = read_lrgb_string_section(&buf[sec3_off..keys_hdr])?;
    if types != ["string", "string", "string"] || labels != ["title", "type", "value"] {
        return Err(PatchError::Format("mob table schema mismatch".into()));
    }

    let stride = read_u32_le(buf, keys_hdr)?;
    let keys_bytes = read_u32_le(buf, keys_hdr + 4)? as usize;
    if stride != 12 || keys_bytes != row_count * 4 || row_data_bytes != row_count * 12 {
        return Err(PatchError::Format("mob table index mismatch".into()));
    }
    let rows_off = keys_hdr + 8 + keys_bytes;
    if rows_off + row_data_bytes != table_end {
        return Err(PatchError::Format("mob table end mismatch".into()));
    }

    let wanted: [&str; 8] = [
        MOB_GROUND_PROFILES[0],
        MOB_GROUND_PROFILES[1],
        MOB_GROUND_PROFILES[2],
        MOB_GROUND_PROFILES[3],
        MOB_FLY_PROFILES[0],
        MOB_FLY_PROFILES[1],
        MOB_FLY_PROFILES[2],
        MOB_FLY_PROFILES[3],
    ];

    let mut found = Vec::new();
    for i in 0..row_count {
        let r_off = rows_off + i * 12;
        let title_id = read_u32_le(buf, r_off)?;
        let type_id = read_u32_le(buf, r_off + 4)?;
        let value_id = read_u32_le(buf, r_off + 8)?;
        let Some(title) = pool.get(title_id) else {
            continue;
        };
        if !wanted.contains(&title) {
            continue;
        }
        if pool.get(type_id) != Some("list<int>") {
            return Err(PatchError::Format(format!(
                "mob profile '{title}' type is not list<int>"
            )));
        }
        let val_str = pool
            .get(value_id)
            .ok_or_else(|| PatchError::Format(format!("missing value string for '{title}'")))?;
        let values: Vec<i32> = val_str
            .split('|')
            .map(|p| {
                p.trim()
                    .parse::<i32>()
                    .map_err(|e| PatchError::Format(format!("invalid mob distance int '{p}': {e}")))
            })
            .collect::<Result<Vec<_>>>()?;
        // Profile validation: exactly 15 ints, first 5 in 1..=1000.
        if values.len() != MOB_PROFILE_VALUE_COUNT
            || values[..5].iter().any(|&v| !(1..=1000).contains(&v))
        {
            return Err(PatchError::Format(format!(
                "unexpected mob distance values for '{title}' (len={}, first5={:?})",
                values.len(),
                &values[..values.len().min(5)]
            )));
        }
        found.push(MobDistanceProfile {
            title: title.to_string(),
            value_vstring_id_offset: r_off + 8,
            value_vstring_id: value_id,
            values,
        });
    }

    if found.len() != 8 {
        return Err(PatchError::Format(format!(
            "expected 8 mob distance profiles, found {}",
            found.len()
        )));
    }
    Ok(found)
}

/// Apply the Mob Rendering Distance mod (`increase` in `0..=250`), matching `mob_distance_patch`:
/// computes `max_val = max(ground_profiles[0..4][0..5])`, sets `[0..5]` of all 8 profiles to
/// `max_val + increase`, preserves elements `[5..15]`, interns the pipe-joined strings into `pool`,
/// and updates `table_data` in place.
pub fn apply_mob_distance_increase(
    table_data: &mut [u8],
    pool: &mut VStringPool,
    increase: u16,
) -> Result<i32> {
    if increase > 250 {
        return Err(PatchError::Mod(
            "Mob distance increase must be between +0 and +250".into(),
        ));
    }
    let profiles = read_mob_distance_profiles(table_data, pool)?;
    let max_ground = profiles
        .iter()
        .filter(|p| MOB_GROUND_PROFILES.contains(&p.title.as_str()))
        .flat_map(|p| p.values[..5].iter().copied())
        .max()
        .ok_or_else(|| PatchError::Mod("missing ground mob distances".into()))?;

    let target_val = max_ground + (increase as i32);
    if !(1..=1000).contains(&target_val) {
        return Err(PatchError::Mod(format!(
            "Mob distance target {target_val} exceeds supported range 1..=1000"
        )));
    }

    for p in &profiles {
        let mut updated = p.values.clone();
        for slot in &mut updated[..5] {
            *slot = target_val;
        }
        let joined = updated
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("|");
        let new_id = pool.intern(&joined);
        table_data[p.value_vstring_id_offset..p.value_vstring_id_offset + 4]
            .copy_from_slice(&new_id.to_le_bytes());
    }

    let verify = read_mob_distance_profiles(table_data, pool)?;
    for p in &verify {
        if p.values[..5].iter().any(|&v| v != target_val) {
            return Err(PatchError::Mod(
                "Mob distance profile readback failed".into(),
            ));
        }
    }
    Ok(target_val)
}

// ---------------------------------------------------------------------------
// Synthetic table builder helpers (used by unit tests & `selftest`)
// ---------------------------------------------------------------------------

fn encode_lrgb_string_section(items: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for s in items {
        assert!(s.len() <= u8::MAX as usize);
        out.push(LRGB_HEADER_STRING_TAG);
        out.push(s.len() as u8);
        out.extend_from_slice(s.as_bytes());
    }
    out
}

pub fn build_lrgb_2col_table(rows: &[(i64, u32)]) -> Vec<u8> {
    let mut sorted = rows.to_vec();
    sorted.sort_by_key(|(k, _)| *k);

    let s2 = encode_lrgb_string_section(&["long", "string"]);
    let s3 = encode_lrgb_string_section(&["id", "text"]);
    let total_rows = (sorted.len() + 3) as u32;
    let row_data_bytes = (sorted.len() * 12) as u32;

    let mut body = Vec::new();
    body.extend_from_slice(LRGB_MAGIC);
    body.extend_from_slice(&2u32.to_be_bytes());
    body.extend_from_slice(&total_rows.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&(s2.len() as u32).to_be_bytes());
    body.extend_from_slice(&(s3.len() as u32).to_be_bytes());
    body.extend_from_slice(&row_data_bytes.to_le_bytes());
    body.extend_from_slice(&s2);
    body.extend_from_slice(&s3);

    let stride: u32 = if sorted.is_empty() { 0 } else { 12 };
    body.extend_from_slice(&stride.to_le_bytes());
    body.extend_from_slice(&((sorted.len() * 8) as u32).to_le_bytes());
    for (k, _) in &sorted {
        body.extend_from_slice(&k.to_le_bytes());
    }
    for (k, vid) in &sorted {
        body.extend_from_slice(&k.to_le_bytes());
        body.extend_from_slice(&vid.to_le_bytes());
    }

    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

pub fn build_lrgb_3col_const_table(rows: &[(u32, u32, u32)]) -> Vec<u8> {
    let s2 = encode_lrgb_string_section(&["string", "string", "string"]);
    let s3 = encode_lrgb_string_section(&["title", "type", "value"]);
    let total_rows = (rows.len() + 3) as u32;
    let row_data_bytes = (rows.len() * 12) as u32;

    let mut body = Vec::new();
    body.extend_from_slice(LRGB_MAGIC);
    body.extend_from_slice(&3u32.to_be_bytes());
    body.extend_from_slice(&total_rows.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&0u32.to_be_bytes());
    body.extend_from_slice(&(s2.len() as u32).to_be_bytes());
    body.extend_from_slice(&(s3.len() as u32).to_be_bytes());
    body.extend_from_slice(&row_data_bytes.to_le_bytes());
    body.extend_from_slice(&s2);
    body.extend_from_slice(&s3);

    body.extend_from_slice(&12u32.to_le_bytes());
    body.extend_from_slice(&((rows.len() * 4) as u32).to_le_bytes());
    for (title_id, _, _) in rows {
        body.extend_from_slice(&title_id.to_le_bytes());
    }
    for (title_id, type_id, val_id) in rows {
        body.extend_from_slice(&title_id.to_le_bytes());
        body.extend_from_slice(&type_id.to_le_bytes());
        body.extend_from_slice(&val_id.to_le_bytes());
    }

    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

pub type NamedTable<'a> = (&'a str, Vec<u8>);
pub type LocaleTableGroup<'a> = (&'a str, Vec<NamedTable<'a>>);

pub fn build_table_data_bytes(
    base_tables: &[NamedTable<'_>],
    locales: &[LocaleTableGroup<'_>],
) -> Vec<u8> {
    let mut dir_size = 4usize;
    for (name, _) in base_tables {
        dir_size += 4 + name.len() + 4;
    }
    dir_size += 4;
    for (loc, tbls) in locales {
        dir_size += 4 + loc.len() + 4;
        for (name, _) in tbls {
            dir_size += 4 + name.len() + 4;
        }
    }

    let mut next_off = MMAP_HEADER_SIZE + dir_size;
    let mut payloads = Vec::new();

    let mut out = vec![0u8; MMAP_HEADER_SIZE];
    out.extend_from_slice(&(base_tables.len() as u32).to_le_bytes());
    for (name, blob) in base_tables {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&(next_off as u32).to_le_bytes());
        next_off += blob.len();
        payloads.extend_from_slice(blob);
    }

    out.extend_from_slice(&(locales.len() as u32).to_le_bytes());
    for (loc, tbls) in locales {
        out.extend_from_slice(&(loc.len() as u32).to_le_bytes());
        out.extend_from_slice(loc.as_bytes());
        out.extend_from_slice(&(tbls.len() as u32).to_le_bytes());
        for (name, blob) in tbls {
            out.extend_from_slice(&(name.len() as u32).to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&(next_off as u32).to_le_bytes());
            next_off += blob.len();
            payloads.extend_from_slice(blob);
        }
    }
    out.extend_from_slice(&payloads);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogEntry, TranslationCatalog};

    #[test]
    fn test_gameplay_shared_vstring_and_15_int_mob_distance() {
        let mut pool = VStringPool::from_strings(
            vec![
                None,
                Some("Assets/ResourcesAssets/Config/VString/vstring.bytes".into()),
                Some("烈風".into()),
                Some("list<int>".into()),
            ],
            16,
        );
        let type_id = pool.find_id("list<int>").unwrap();
        let mut const_rows = Vec::new();
        for (i, name) in MOB_GROUND_PROFILES
            .iter()
            .chain(MOB_FLY_PROFILES.iter())
            .enumerate()
        {
            let tid = pool.intern(name);
            let base = 40 + (i as i32 % 4) * 20; // max ground = 100 + 20 = 120
            let vals: Vec<String> = (0..15)
                .map(|j| {
                    if j < 5 {
                        (base + j * 5).to_string()
                    } else {
                        (10 + j).to_string()
                    }
                })
                .collect();
            let vid = pool.intern(&vals.join("|"));
            const_rows.push((tid, type_id, vid));
        }

        // Single reference matching independent pinned digest b6a184ee...
        let jp_tbl = build_lrgb_2col_table(&[(1001, 2)]);
        let const_tbl = build_lrgb_3col_const_table(&const_rows);
        let mut table_data = build_table_data_bytes(
            &[("game_const", const_tbl)],
            &[("jp", vec![("lang_skill", jp_tbl)])],
        );

        let catalog = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: "test".into(),
            minimum_engine: 1,
            required_capabilities: vec![],
            entries: vec![CatalogEntry {
                table: "gameplay".into(),
                // Independent pre-computed digest for ["烈風", [["lang_skill", "1001"]]]
                key: "b6a184ee70edd1179319703829f5ad1dda3955b124a4857b2f9072fa83447806".into(),
                source_sha256: sha256_hex("烈風".as_bytes()),
                en: "Gale".into(),
                display_en: None,
            }],
            graphics: vec![],
            metadata: None,
            normalization: None,
        };
        let index = CatalogIndex::build(&catalog, None).unwrap();

        let stats = patch_gameplay_tables(&mut table_data, &mut pool, &index).unwrap();
        assert_eq!(stats.replaced_rows, 1);

        let new_dist = apply_mob_distance_increase(&mut table_data, &mut pool, 100).unwrap();
        assert_eq!(new_dist, 220);

        // Verify trailing elements [5..15] remained untouched
        let profiles = read_mob_distance_profiles(&table_data, &pool).unwrap();
        assert_eq!(profiles[0].values.len(), 15);
        assert_eq!(profiles[0].values[5], 15);
    }

    #[test]
    fn test_mob_table_rejects_non_15_int_profile() {
        let mut pool = VStringPool::from_strings(vec![None, Some("list<int>".into())], 16);
        let type_id = pool.find_id("list<int>").unwrap();
        let mut const_rows = Vec::new();
        for name in MOB_GROUND_PROFILES.iter().chain(MOB_FLY_PROFILES.iter()) {
            let tid = pool.intern(name);
            let vid = pool.intern("40|50|60|70|80"); // only 5 ints — must be rejected!
            const_rows.push((tid, type_id, vid));
        }
        let table_data = build_table_data_bytes(
            &[("game_const", build_lrgb_3col_const_table(&const_rows))],
            &[],
        );
        assert!(read_mob_distance_profiles(&table_data, &pool).is_err());
    }

    #[test]
    fn test_lrgb_header_reads_0x16_tagged_string_sections() {
        let sec2 = b"\x16\x06string\x16\x06string\x16\x06string";
        let sec3 = b"\x16\x05title\x16\x04type\x16\x05value";
        assert_eq!(
            read_lrgb_string_section(sec2).unwrap(),
            vec!["string", "string", "string"]
        );
        assert_eq!(
            read_lrgb_string_section(sec3).unwrap(),
            vec!["title", "type", "value"]
        );
        assert!(read_lrgb_string_section(b"\x16\x06short").is_err());
    }

    #[test]
    fn test_mob_distance_rejects_target_above_1000_without_mutating() {
        let mut pool = VStringPool::from_strings(vec![None, Some("list<int>".into())], 16);
        let type_id = pool.find_id("list<int>").unwrap();
        let mut const_rows = Vec::new();
        for name in MOB_GROUND_PROFILES.iter().chain(MOB_FLY_PROFILES.iter()) {
            let tid = pool.intern(name);
            let vid = pool.intern("950|950|950|950|950|15|15|15|15|15|0|0|0|0|0");
            const_rows.push((tid, type_id, vid));
        }
        let mut table_data = build_table_data_bytes(
            &[("game_const", build_lrgb_3col_const_table(&const_rows))],
            &[],
        );
        let before = table_data.clone();
        let before_pool_len = pool.strings.len();

        let err = apply_mob_distance_increase(&mut table_data, &mut pool, 100)
            .unwrap_err()
            .to_string();
        assert!(err.contains("1..=1000"), "{err}");
        assert_eq!(table_data, before);
        assert_eq!(pool.strings.len(), before_pool_len);
    }
}
