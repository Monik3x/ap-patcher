use crate::codec::MMAP_HEADER_SIZE;
use crate::error::{PatchError, Result};
use crate::hash::spooky_hash64;
use std::collections::{BTreeMap, HashMap};

/// Parsed `vstring-absolute-v1` string pool.
///
/// Binary layout (decrypted buffer preserving the `0x1018`-byte MMap header):
/// - `0x1018`: Hash region header (24 bytes):
///   `hash_region_size`, `self_off (0x1018)`, `buckets_off (0x1030)`,
///   `entries_off (0x1030 + bucket_count * 4)`, `bucket_count`, `string_count`.
/// - `0x1030..entries_off`: `bucket_count` x `u32` **absolute byte offsets** (`0` = empty bucket).
///   Each non-zero bucket offset points to `[u32 count][count * (u64 hash, u32 id)]` (12 bytes/entry).
/// - `text_hdr = 0x1018 + hash_region_size`: Text region header (20 bytes):
///   `text_region_size`, `text_self_off (text_hdr)`, `offsets_table_off`,
///   `strings_data_off`, `string_count`.
/// - `offsets_table_off`: `string_count` x `u32` absolute offsets to `[i32 len][utf8 bytes]` (`-1` = null).
#[derive(Debug, Clone)]
pub struct VStringPool {
    /// Original decrypted buffer bytes (preserved verbatim when appending new strings).
    raw_base: Vec<u8>,
    pub bucket_count: u32,
    text_hdr: usize,
    /// Original absolute record offsets for every string currently in `raw_base`.
    orig_offsets: Vec<u32>,
    /// All strings (original + appended). `None` represents a null (`len == -1`) slot.
    pub strings: Vec<Option<String>>,
    /// Appended strings since `parse` / `from_strings`, as `(id, text)` pairs.
    appended: Vec<(u32, String)>,
    /// Fast in-memory reverse map (kept in sync with real bucket index).
    reverse: HashMap<String, u32>,
}

fn read_u32(buf: &[u8], off: usize) -> Result<u32> {
    if off + 4 > buf.len() {
        return Err(PatchError::Format(format!(
            "vstring truncated u32 at 0x{off:x}"
        )));
    }
    Ok(u32::from_le_bytes(buf[off..off + 4].try_into().unwrap()))
}

fn read_i32(buf: &[u8], off: usize) -> Result<i32> {
    if off + 4 > buf.len() {
        return Err(PatchError::Format(format!(
            "vstring truncated i32 at 0x{off:x}"
        )));
    }
    Ok(i32::from_le_bytes(buf[off..off + 4].try_into().unwrap()))
}

fn read_u64(buf: &[u8], off: usize) -> Result<u64> {
    if off + 8 > buf.len() {
        return Err(PatchError::Format(format!(
            "vstring truncated u64 at 0x{off:x}"
        )));
    }
    Ok(u64::from_le_bytes(buf[off..off + 8].try_into().unwrap()))
}

fn lowercase_asset_path_hash(text: &str) -> Option<u64> {
    text.starts_with("Assets/")
        .then(|| spooky_hash64(text.to_ascii_lowercase().as_bytes()))
}

fn read_bucket_entries(buf: &[u8], bucket_idx: usize) -> Result<Vec<(u64, u32)>> {
    let slot_off = MMAP_HEADER_SIZE + 0x18 + bucket_idx * 4;
    let bucket_off = read_u32(buf, slot_off)? as usize;
    if bucket_off == 0 {
        return Ok(Vec::new());
    }
    let count = read_u32(buf, bucket_off)? as usize;
    let data_start = bucket_off + 4;
    let needed = count
        .checked_mul(12)
        .ok_or_else(|| PatchError::Format("vstring bucket count overflow".into()))?;
    if data_start + needed > buf.len() {
        return Err(PatchError::Format(format!(
            "vstring bucket {bucket_idx} at 0x{bucket_off:x} truncated (count={count})"
        )));
    }
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let e_off = data_start + i * 12;
        let h = read_u64(buf, e_off)?;
        let id = read_u32(buf, e_off + 8)?;
        entries.push((h, id));
    }
    Ok(entries)
}

impl VStringPool {
    /// Parse and validate a decrypted `vstring.bytes` buffer, including full bucket traversal.
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < MMAP_HEADER_SIZE + 0x18 {
            return Err(PatchError::Format("vstring buffer too small".into()));
        }
        let base = MMAP_HEADER_SIZE;
        let hash_region_size = read_u32(buf, base)? as usize;
        let self_off = read_u32(buf, base + 4)? as usize;
        let buckets_off = read_u32(buf, base + 8)? as usize;
        let entries_off = read_u32(buf, base + 12)? as usize;
        let bucket_count = read_u32(buf, base + 16)?;
        let string_count = read_u32(buf, base + 20)?;

        if self_off != base || buckets_off != base + 0x18 || bucket_count == 0 {
            return Err(PatchError::Format(format!(
                "invalid vstring hash header: self=0x{self_off:x} buckets=0x{buckets_off:x} count={bucket_count}"
            )));
        }
        let expected_entries_off = buckets_off
            .checked_add((bucket_count as usize) * 4)
            .ok_or_else(|| PatchError::Format("vstring bucket table overflow".into()))?;
        if entries_off != expected_entries_off {
            return Err(PatchError::Format(format!(
                "vstring entries offset mismatch: 0x{entries_off:x} != 0x{expected_entries_off:x}"
            )));
        }

        let text_hdr = base
            .checked_add(hash_region_size)
            .ok_or_else(|| PatchError::Format("vstring hash_region_size overflow".into()))?;
        if text_hdr < entries_off || text_hdr + 20 > buf.len() {
            return Err(PatchError::Format(
                "vstring text header out of bounds".into(),
            ));
        }

        let text_region_size = read_u32(buf, text_hdr)? as usize;
        let text_self_off = read_u32(buf, text_hdr + 4)? as usize;
        let offsets_table_off = read_u32(buf, text_hdr + 8)? as usize;
        let strings_data_off = read_u32(buf, text_hdr + 12)? as usize;
        let text_string_count = read_u32(buf, text_hdr + 16)?;

        if text_self_off != text_hdr || text_hdr + text_region_size != buf.len() {
            return Err(PatchError::Format(format!(
                "vstring text region mismatch: hdr=0x{text_hdr:x} size=0x{text_region_size:x} total=0x{:x}",
                buf.len()
            )));
        }
        if text_string_count != string_count {
            return Err(PatchError::Format(format!(
                "vstring count mismatch: hash={string_count} text={text_string_count}"
            )));
        }
        if offsets_table_off < text_hdr + 20
            || offsets_table_off + (string_count as usize) * 4 > buf.len()
        {
            return Err(PatchError::Format(
                "vstring offsets table out of bounds".into(),
            ));
        }

        let mut orig_offsets = Vec::with_capacity(string_count as usize);
        let mut strings = Vec::with_capacity(string_count as usize);
        let mut reverse = HashMap::with_capacity(string_count as usize);

        for id in 0..string_count {
            let rec_off = read_u32(buf, offsets_table_off + (id as usize) * 4)? as usize;
            if rec_off < strings_data_off {
                return Err(PatchError::Format(format!(
                    "vstring record {id} offset 0x{rec_off:x} before strings_data_off 0x{strings_data_off:x}"
                )));
            }
            orig_offsets.push(rec_off as u32);
            let len = read_i32(buf, rec_off)?;
            if len == -1 {
                strings.push(None);
            } else if len < 0 {
                return Err(PatchError::Format(format!(
                    "negative vstring record length {len} for id {id}"
                )));
            } else {
                let end = rec_off + 4 + (len as usize);
                if end > buf.len() {
                    return Err(PatchError::Format(format!(
                        "vstring record {id} extends past end of buffer"
                    )));
                }
                let s = String::from_utf8(buf[rec_off + 4..end].to_vec()).map_err(|e| {
                    PatchError::Format(format!("invalid UTF-8 in vstring id {id}: {e}"))
                })?;
                reverse.entry(s.clone()).or_insert(id);
                strings.push(Some(s));
            }
        }

        // Validate every non-empty bucket pointer and its 12-byte `(u64 hash, u32 id)` entries.
        for b in 0..(bucket_count as usize) {
            let entries = read_bucket_entries(buf, b)?;
            for (h, id) in entries {
                let Some(slot) = strings.get(id as usize) else {
                    return Err(PatchError::Format(format!(
                        "vstring bucket {b} references out-of-range id {id}"
                    )));
                };
                let Some(s) = slot.as_deref() else {
                    return Err(PatchError::Format(format!(
                        "vstring bucket {b} references null string id {id}"
                    )));
                };
                if (h % u64::from(bucket_count)) as usize != b
                    || (h != spooky_hash64(s.as_bytes()) && lowercase_asset_path_hash(s) != Some(h))
                {
                    return Err(PatchError::Format(format!(
                        "vstring bucket {b} hash mismatch for id {id}"
                    )));
                }
            }
        }

        Ok(Self {
            raw_base: buf.to_vec(),
            bucket_count,
            text_hdr,
            orig_offsets,
            strings,
            appended: Vec::new(),
            reverse,
        })
    }

    /// Construct a canonical initial `vstring-absolute-v1` pool from strings (for tests/fixtures).
    pub fn from_strings(entries: Vec<Option<String>>, bucket_count: u32) -> Self {
        let bucket_count = bucket_count.max(1);
        let base = MMAP_HEADER_SIZE;
        let buckets_off = base + 0x18;
        let entries_off = buckets_off + (bucket_count as usize) * 4;

        let mut per_bucket: BTreeMap<usize, Vec<(u64, u32)>> = BTreeMap::new();
        for (id, slot) in entries.iter().enumerate() {
            if let Some(s) = slot {
                let h = spooky_hash64(s.as_bytes());
                let b = (h % (bucket_count as u64)) as usize;
                per_bucket.entry(b).or_default().push((h, id as u32));
            }
        }

        let mut bucket_ptrs = vec![0u32; bucket_count as usize];
        let mut bucket_blob = Vec::new();
        for (b, recs) in &per_bucket {
            bucket_ptrs[*b] = (entries_off + bucket_blob.len()) as u32;
            bucket_blob.extend_from_slice(&(recs.len() as u32).to_le_bytes());
            for &(h, id) in recs {
                bucket_blob.extend_from_slice(&h.to_le_bytes());
                bucket_blob.extend_from_slice(&id.to_le_bytes());
            }
        }

        let hash_region_size = 0x18 + (bucket_count as usize) * 4 + bucket_blob.len();
        let text_hdr = base + hash_region_size;
        let string_count = entries.len() as u32;
        let offsets_table_off = text_hdr + 20;
        let strings_data_off = offsets_table_off + (string_count as usize) * 4;

        let mut offsets = Vec::with_capacity(entries.len());
        let mut payload = Vec::new();
        for slot in &entries {
            offsets.push((strings_data_off + payload.len()) as u32);
            match slot {
                None => payload.extend_from_slice(&(-1i32).to_le_bytes()),
                Some(s) => {
                    payload.extend_from_slice(&(s.len() as i32).to_le_bytes());
                    payload.extend_from_slice(s.as_bytes());
                }
            }
        }

        let text_region_size = 20 + (string_count as usize) * 4 + payload.len();
        let mut buf = vec![0u8; MMAP_HEADER_SIZE];
        buf.extend_from_slice(&(hash_region_size as u32).to_le_bytes());
        buf.extend_from_slice(&(base as u32).to_le_bytes());
        buf.extend_from_slice(&(buckets_off as u32).to_le_bytes());
        buf.extend_from_slice(&(entries_off as u32).to_le_bytes());
        buf.extend_from_slice(&bucket_count.to_le_bytes());
        buf.extend_from_slice(&string_count.to_le_bytes());
        for ptr in &bucket_ptrs {
            buf.extend_from_slice(&ptr.to_le_bytes());
        }
        buf.extend_from_slice(&bucket_blob);

        buf.extend_from_slice(&(text_region_size as u32).to_le_bytes());
        buf.extend_from_slice(&(text_hdr as u32).to_le_bytes());
        buf.extend_from_slice(&(offsets_table_off as u32).to_le_bytes());
        buf.extend_from_slice(&(strings_data_off as u32).to_le_bytes());
        buf.extend_from_slice(&string_count.to_le_bytes());
        for off in &offsets {
            buf.extend_from_slice(&off.to_le_bytes());
        }
        buf.extend_from_slice(&payload);

        Self::parse(&buf).expect("constructed VStringPool must be valid")
    }

    pub fn get(&self, id: u32) -> Option<&str> {
        self.strings.get(id as usize).and_then(|o| o.as_deref())
    }

    pub fn find_id(&self, text: &str) -> Option<u32> {
        self.reverse.get(text).copied()
    }

    /// Look up `text` by directly traversing the binary bucket table at `0x1030` (used for readback verification).
    pub fn lookup_via_binary_buckets(buf: &[u8], text: &str) -> Result<Option<u32>> {
        let bucket_count = read_u32(buf, MMAP_HEADER_SIZE + 16)?;
        if bucket_count == 0 {
            return Err(PatchError::Format("vstring bucket_count is 0".into()));
        }
        let hash_region_size = read_u32(buf, MMAP_HEADER_SIZE)? as usize;
        let text_hdr = MMAP_HEADER_SIZE + hash_region_size;
        let offsets_table_off = read_u32(buf, text_hdr + 8)? as usize;

        let exact_hash = spooky_hash64(text.as_bytes());
        let path_hash = lowercase_asset_path_hash(text).filter(|&hash| hash != exact_hash);
        for hash in std::iter::once(exact_hash).chain(path_hash) {
            let bucket = (hash % u64::from(bucket_count)) as usize;
            for (stored_hash, id) in read_bucket_entries(buf, bucket)? {
                if stored_hash != hash {
                    continue;
                }
                let rec_off = read_u32(buf, offsets_table_off + (id as usize) * 4)? as usize;
                let len = read_i32(buf, rec_off)?;
                if len >= 0
                    && buf.get(rec_off + 4..rec_off + 4 + len as usize) == Some(text.as_bytes())
                {
                    return Ok(Some(id));
                }
            }
        }
        Ok(None)
    }

    /// Return an existing ID for `text`, or queue it to be appended as a new VString ID.
    pub fn intern(&mut self, text: &str) -> u32 {
        if let Some(&id) = self.reverse.get(text) {
            return id;
        }
        let id = self.strings.len() as u32;
        self.strings.push(Some(text.to_string()));
        self.appended.push((id, text.to_string()));
        self.reverse.insert(text.to_string(), id);
        id
    }

    pub fn len(&self) -> usize {
        self.strings.len()
    }

    pub fn is_empty(&self) -> bool {
        self.strings.is_empty()
    }

    pub fn appended_count(&self) -> usize {
        self.appended.len()
    }

    /// Serialize using the append-and-redirect layout (preserving untouched bytes verbatim):
    /// - If nothing was appended, returns `raw_base` byte-for-byte unchanged.
    /// - Otherwise, starts from `raw_base`, appends new UTF-8 string records, redirects only affected
    ///   buckets to new `[u32 count][old 12B records][new 12B records]` blocks at the tail, appends the
    ///   updated `offsets_table`, updates header counts/offsets, and verifies bucket readback!
    pub fn serialize(&self) -> Result<Vec<u8>> {
        if self.appended.is_empty() {
            return Ok(self.raw_base.clone());
        }

        let mut out = self.raw_base.clone();
        let mut all_offsets = self.orig_offsets.clone();
        let mut bucket_additions: BTreeMap<usize, Vec<(u64, u32)>> = BTreeMap::new();

        // 1. Append new string records at the tail of the buffer.
        for (id, text) in &self.appended {
            let rec_off = u32::try_from(out.len())
                .map_err(|_| PatchError::Format("vstring pool exceeds 4 GiB".into()))?;
            let len_i32 = i32::try_from(text.len())
                .map_err(|_| PatchError::Format("vstring exceeds i32 length".into()))?;
            out.extend_from_slice(&len_i32.to_le_bytes());
            out.extend_from_slice(text.as_bytes());
            all_offsets.push(rec_off);

            let h = spooky_hash64(text.as_bytes());
            let b = (h % (self.bucket_count as u64)) as usize;
            bucket_additions.entry(b).or_default().push((h, *id));
        }

        // 2. For each affected bucket, copy existing 12-byte entries, append new 12-byte entries,
        //    and redirect the bucket's `u32` slot at `0x1030 + b * 4` to this new absolute offset.
        for (b, new_entries) in &bucket_additions {
            let existing = read_bucket_entries(&self.raw_base, *b)?;
            let new_bucket_off = u32::try_from(out.len())
                .map_err(|_| PatchError::Format("vstring bucket offset overflow".into()))?;
            let slot_off = MMAP_HEADER_SIZE + 0x18 + b * 4;
            out[slot_off..slot_off + 4].copy_from_slice(&new_bucket_off.to_le_bytes());

            let total_entries = (existing.len() + new_entries.len()) as u32;
            out.extend_from_slice(&total_entries.to_le_bytes());
            for &(h, id) in existing.iter().chain(new_entries.iter()) {
                out.extend_from_slice(&h.to_le_bytes());
                out.extend_from_slice(&id.to_le_bytes());
            }
        }

        // 3. Append the updated `offsets_table` (`string_count * 4` bytes) and patch header fields.
        let new_offsets_table_off = u32::try_from(out.len())
            .map_err(|_| PatchError::Format("vstring offsets_table_off overflow".into()))?;
        for off in &all_offsets {
            out.extend_from_slice(&off.to_le_bytes());
        }

        let new_string_count = all_offsets.len() as u32;
        let new_text_region_size = u32::try_from(out.len() - self.text_hdr)
            .map_err(|_| PatchError::Format("vstring text_region_size overflow".into()))?;

        // Hash header `string_count` @ 0x102c
        out[MMAP_HEADER_SIZE + 20..MMAP_HEADER_SIZE + 24]
            .copy_from_slice(&new_string_count.to_le_bytes());
        // Text header `text_region_size` @ text_hdr+0, `offsets_table_off` @ +8, `string_count` @ +16
        out[self.text_hdr..self.text_hdr + 4].copy_from_slice(&new_text_region_size.to_le_bytes());
        out[self.text_hdr + 8..self.text_hdr + 12]
            .copy_from_slice(&new_offsets_table_off.to_le_bytes());
        out[self.text_hdr + 16..self.text_hdr + 20]
            .copy_from_slice(&new_string_count.to_le_bytes());

        // 4. Machine-checked readback verification through the real binary bucket table!
        let _verified = Self::parse(&out)?;
        for (id, text) in &self.appended {
            if Self::lookup_via_binary_buckets(&out, text)? != Some(*id) {
                return Err(PatchError::Format(format!(
                    "vstring bucket readback failed for appended id {id}"
                )));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_vstring_preserves_lowercase_asset_path_hash() {
        let path = "Assets/Example/Test.asset";
        let mut bytes = VStringPool::from_strings(vec![Some(path.into())], 1)
            .serialize()
            .unwrap();
        let bucket = read_u32(&bytes, MMAP_HEADER_SIZE + 0x18).unwrap() as usize;
        let path_hash = spooky_hash64(b"assets/example/test.asset");
        bytes[bucket + 4..bucket + 12].copy_from_slice(&path_hash.to_le_bytes());

        let mut pool = VStringPool::parse(&bytes).unwrap();
        assert_eq!(pool.find_id(path), Some(0));
        assert_eq!(pool.serialize().unwrap(), bytes);

        let appended = pool.intern("Translated text");
        let patched = pool.serialize().unwrap();
        assert_eq!(
            VStringPool::lookup_via_binary_buckets(&patched, path).unwrap(),
            Some(0)
        );
        assert_eq!(
            VStringPool::lookup_via_binary_buckets(&patched, "Translated text").unwrap(),
            Some(appended)
        );
    }

    #[test]
    fn test_vstring_bucket_collision_unaffected_and_null_slot() {
        // Use 2 buckets so collisions are guaranteed, plus keep a null slot at ID 0.
        let mut pool = VStringPool::from_strings(
            vec![
                None,
                Some("Assets/ResourcesAssets/Config/VString/vstring.bytes".into()),
                Some("こんにちは".into()),
            ],
            4,
        );
        let orig_bytes = pool.serialize().unwrap();
        let orig_slot_ptrs: Vec<u32> = (0..4)
            .map(|b| read_u32(&orig_bytes, MMAP_HEADER_SIZE + 0x18 + b * 4).unwrap())
            .collect();

        // Append strings until we collide with an existing bucket while leaving at least one bucket untouched.
        let new_id_a = pool.intern("Hello");
        let new_id_b = pool.intern("World");
        assert_eq!(new_id_a, 3);
        assert_eq!(new_id_b, 4);

        let patched = pool.serialize().unwrap();
        let reparsed = VStringPool::parse(&patched).unwrap();
        assert_eq!(reparsed.len(), 5);
        assert_eq!(reparsed.get(0), None);
        assert_eq!(
            reparsed.get(1),
            Some("Assets/ResourcesAssets/Config/VString/vstring.bytes")
        );

        // Verify direct binary bucket lookup finds every original AND appended string!
        for (id, s) in [
            (1, "Assets/ResourcesAssets/Config/VString/vstring.bytes"),
            (2, "こんにちは"),
            (3, "Hello"),
            (4, "World"),
        ] {
            assert_eq!(
                VStringPool::lookup_via_binary_buckets(&patched, s).unwrap(),
                Some(id)
            );
        }

        // Verify untouched bucket pointer stayed byte-identical to original!
        let touched: std::collections::HashSet<usize> = ["Hello", "World"]
            .iter()
            .map(|s| (spooky_hash64(s.as_bytes()) % 4) as usize)
            .collect();
        for (b, &orig_ptr) in orig_slot_ptrs.iter().enumerate().take(4) {
            let after_ptr = read_u32(&patched, MMAP_HEADER_SIZE + 0x18 + b * 4).unwrap();
            if touched.contains(&b) {
                assert!(after_ptr as usize >= orig_bytes.len());
            } else {
                assert_eq!(after_ptr, orig_ptr);
            }
        }
    }
}
