use md5::{Digest, Md5};
use sha2::Sha256;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Compute lowercase hex SHA-256 of bytes.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Compute lowercase hex MD5 of bytes (used for YooAsset `.hash` manifest verification).
pub fn md5_hex(data: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Compute standard IEEE CRC32 (used for YooAsset `.r` archive and bundle matching).
pub fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

/// Stream a file once to compute `(byte_len, crc32)` without loading it entirely into RAM.
pub fn file_size_and_crc32(path: &Path) -> io::Result<(u64, u32)> {
    let mut file = File::open(path)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hasher.finalize()))
}

/// Stream a file once to compute `(byte_len, sha256_hex)` without loading it entirely into RAM.
pub fn file_size_and_sha256(path: &Path) -> io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(hasher.finalize())))
}

/// Stream a file once to compute `(byte_len, crc32, sha256_hex)` in a single I/O pass.
pub fn file_size_crc32_and_sha256(path: &Path) -> io::Result<(u64, u32, String)> {
    let mut file = File::open(path)?;
    let mut crc_hasher = crc32fast::Hasher::new();
    let mut sha_hasher = Sha256::new();
    let mut buf = [0u8; 65_536];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        crc_hasher.update(&buf[..n]);
        sha_hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((
        total,
        crc_hasher.finalize(),
        hex::encode(sha_hasher.finalize()),
    ))
}

/// Unity Windows Registry PlayerPrefs key hash (DJB2 with XOR).
/// Produces `{name}_h{hash}` matching Unity's `PlayerPrefs` Windows registry storage.
pub fn playerprefs_djb2(name: &str) -> u32 {
    let mut h: u32 = 5381;
    for b in name.as_bytes() {
        h = h.wrapping_mul(33) ^ (*b as u32);
    }
    h
}

pub fn playerprefs_reg_key(name: &str) -> String {
    format!("{}_h{}", name, playerprefs_djb2(name))
}

/// Compute a catalog `key` for a `static_ui` entry: `{sha256(asset_path)}:{entry_id}`.
pub fn static_ui_catalog_key(asset_path: &str, entry_id: &str) -> String {
    format!("{}:{}", sha256_hex(asset_path.as_bytes()), entry_id)
}

/// Compute the canonical `gameplay` catalog key: groups all `(table_name, row_id_decimal)` references for a
/// VString ID, sorts and deduplicates them, formats as UTF-8 JSON with `", "` separators
/// `["<jp_text>", [["<table_name>", "<row_id>"], ...]]`, and hashes with SHA-256.
pub fn gameplay_context_key(jp_text: &str, refs: &[(String, String)]) -> String {
    let mut sorted: Vec<(&str, &str)> = refs
        .iter()
        .map(|(t, id)| (t.as_str(), id.as_str()))
        .collect();
    sorted.sort_unstable();
    sorted.dedup();

    let mut json = String::new();
    json.push('[');
    json.push_str(&serde_json::to_string(jp_text).expect("string JSON serialization cannot fail"));
    json.push_str(", [");
    for (i, (tbl, id)) in sorted.iter().enumerate() {
        if i > 0 {
            json.push_str(", ");
        }
        json.push('[');
        json.push_str(&serde_json::to_string(tbl).expect("string JSON serialization cannot fail"));
        json.push_str(", ");
        json.push_str(&serde_json::to_string(id).expect("string JSON serialization cannot fail"));
        json.push(']');
    }
    json.push_str("]]");
    sha256_hex(json.as_bytes())
}

// ---------------------------------------------------------------------------
// SpookyHashV2 (Bob Jenkins) — used by `vstring.bytes` hash buckets.
// ---------------------------------------------------------------------------

const SC_CONST: u64 = 0xdeadbeefdeadbeef;

#[inline]
fn rot64(x: u64, k: u32) -> u64 {
    x.rotate_left(k)
}

#[inline]
fn short_mix(c: &mut u64, d: &mut u64, a: &mut u64, b: &mut u64) {
    *c = rot64(*c, 50);
    *c = c.wrapping_add(*d);
    *a ^= *c;
    *d = rot64(*d, 52);
    *d = d.wrapping_add(*a);
    *b ^= *d;
    *a = rot64(*a, 30);
    *a = a.wrapping_add(*b);
    *c ^= *a;
    *b = rot64(*b, 41);
    *b = b.wrapping_add(*c);
    *d ^= *b;
    *c = rot64(*c, 54);
    *c = c.wrapping_add(*d);
    *a ^= *c;
    *d = rot64(*d, 48);
    *d = d.wrapping_add(*a);
    *b ^= *d;
    *a = rot64(*a, 38);
    *a = a.wrapping_add(*b);
    *c ^= *a;
    *b = rot64(*b, 37);
    *b = b.wrapping_add(*c);
    *d ^= *b;
    *c = rot64(*c, 62);
    *c = c.wrapping_add(*d);
    *a ^= *c;
    *d = rot64(*d, 34);
    *d = d.wrapping_add(*a);
    *b ^= *d;
    *a = rot64(*a, 5);
    *a = a.wrapping_add(*b);
    *c ^= *a;
    *b = rot64(*b, 36);
    *b = b.wrapping_add(*c);
    *d ^= *b;
}

#[inline]
fn short_end(c: &mut u64, d: &mut u64, a: &mut u64, b: &mut u64) {
    *d ^= *c;
    *c = rot64(*c, 15);
    *d = d.wrapping_add(*c);
    *a ^= *d;
    *d = rot64(*d, 52);
    *a = a.wrapping_add(*d);
    *b ^= *a;
    *a = rot64(*a, 26);
    *b = b.wrapping_add(*a);
    *c ^= *b;
    *b = rot64(*b, 51);
    *c = c.wrapping_add(*b);
    *d ^= *c;
    *c = rot64(*c, 28);
    *d = d.wrapping_add(*c);
    *a ^= *d;
    *d = rot64(*d, 9);
    *a = a.wrapping_add(*d);
    *b ^= *a;
    *a = rot64(*a, 47);
    *b = b.wrapping_add(*a);
    *c ^= *b;
    *b = rot64(*b, 54);
    *c = c.wrapping_add(*b);
    *d ^= *c;
    *c = rot64(*c, 32);
    *d = d.wrapping_add(*c);
    *a ^= *d;
    *d = rot64(*d, 25);
    *a = a.wrapping_add(*d);
    *b ^= *a;
    *a = rot64(*a, 63);
    *b = b.wrapping_add(*a);
}

#[inline]
fn mix(data: &[u64; 12], s: &mut [u64; 12]) {
    s[0] = s[0].wrapping_add(data[0]);
    s[2] ^= s[10];
    s[11] ^= s[0];
    s[0] = rot64(s[0], 11);
    s[11] = s[11].wrapping_add(s[1]);
    s[1] = s[1].wrapping_add(data[1]);
    s[3] ^= s[11];
    s[0] ^= s[1];
    s[1] = rot64(s[1], 32);
    s[0] = s[0].wrapping_add(s[2]);
    s[2] = s[2].wrapping_add(data[2]);
    s[4] ^= s[0];
    s[1] ^= s[2];
    s[2] = rot64(s[2], 43);
    s[1] = s[1].wrapping_add(s[3]);
    s[3] = s[3].wrapping_add(data[3]);
    s[5] ^= s[1];
    s[2] ^= s[3];
    s[3] = rot64(s[3], 31);
    s[2] = s[2].wrapping_add(s[4]);
    s[4] = s[4].wrapping_add(data[4]);
    s[6] ^= s[2];
    s[3] ^= s[4];
    s[4] = rot64(s[4], 17);
    s[3] = s[3].wrapping_add(s[5]);
    s[5] = s[5].wrapping_add(data[5]);
    s[7] ^= s[3];
    s[4] ^= s[5];
    s[5] = rot64(s[5], 28);
    s[4] = s[4].wrapping_add(s[6]);
    s[6] = s[6].wrapping_add(data[6]);
    s[8] ^= s[4];
    s[5] ^= s[6];
    s[6] = rot64(s[6], 39);
    s[5] = s[5].wrapping_add(s[7]);
    s[7] = s[7].wrapping_add(data[7]);
    s[9] ^= s[5];
    s[6] ^= s[7];
    s[7] = rot64(s[7], 57);
    s[6] = s[6].wrapping_add(s[8]);
    s[8] = s[8].wrapping_add(data[8]);
    s[10] ^= s[6];
    s[7] ^= s[8];
    s[8] = rot64(s[8], 55);
    s[7] = s[7].wrapping_add(s[9]);
    s[9] = s[9].wrapping_add(data[9]);
    s[11] ^= s[7];
    s[8] ^= s[9];
    s[9] = rot64(s[9], 54);
    s[8] = s[8].wrapping_add(s[10]);
    s[10] = s[10].wrapping_add(data[10]);
    s[0] ^= s[8];
    s[9] ^= s[10];
    s[10] = rot64(s[10], 22);
    s[9] = s[9].wrapping_add(s[11]);
    s[11] = s[11].wrapping_add(data[11]);
    s[1] ^= s[9];
    s[10] ^= s[11];
    s[11] = rot64(s[11], 46);
    s[10] = s[10].wrapping_add(s[0]);
}

#[inline]
fn end_partial(h: &mut [u64; 12]) {
    h[11] = h[11].wrapping_add(h[1]);
    h[2] ^= h[11];
    h[1] = rot64(h[1], 44);
    h[0] = h[0].wrapping_add(h[2]);
    h[3] ^= h[0];
    h[2] = rot64(h[2], 15);
    h[1] = h[1].wrapping_add(h[3]);
    h[4] ^= h[1];
    h[3] = rot64(h[3], 34);
    h[2] = h[2].wrapping_add(h[4]);
    h[5] ^= h[2];
    h[4] = rot64(h[4], 21);
    h[3] = h[3].wrapping_add(h[5]);
    h[6] ^= h[3];
    h[5] = rot64(h[5], 38);
    h[4] = h[4].wrapping_add(h[6]);
    h[7] ^= h[4];
    h[6] = rot64(h[6], 33);
    h[5] = h[5].wrapping_add(h[7]);
    h[8] ^= h[5];
    h[7] = rot64(h[7], 10);
    h[6] = h[6].wrapping_add(h[8]);
    h[9] ^= h[6];
    h[8] = rot64(h[8], 13);
    h[7] = h[7].wrapping_add(h[9]);
    h[10] ^= h[7];
    h[9] = rot64(h[9], 38);
    h[8] = h[8].wrapping_add(h[10]);
    h[11] ^= h[8];
    h[10] = rot64(h[10], 53);
    h[9] = h[9].wrapping_add(h[11]);
    h[0] ^= h[9];
    h[11] = rot64(h[11], 42);
    h[10] = h[10].wrapping_add(h[0]);
    h[1] ^= h[10];
    h[0] = rot64(h[0], 54);
}

#[inline]
fn read_u64_le(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

#[inline]
fn read_u32_le(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

fn spooky_short(msg: &[u8], seed1: u64, seed2: u64) -> (u64, u64) {
    let mut a = seed1;
    let mut b = seed2;
    let mut c = SC_CONST;
    let mut d = SC_CONST;

    let mut pos = 0;
    let len = msg.len();
    if len > 15 {
        let end = (len / 32) * 32;
        while pos < end {
            c = c.wrapping_add(read_u64_le(&msg[pos..]));
            d = d.wrapping_add(read_u64_le(&msg[pos + 8..]));
            short_mix(&mut c, &mut d, &mut a, &mut b);
            a = a.wrapping_add(read_u64_le(&msg[pos + 16..]));
            b = b.wrapping_add(read_u64_le(&msg[pos + 24..]));
            pos += 32;
        }
        if len - pos >= 16 {
            c = c.wrapping_add(read_u64_le(&msg[pos..]));
            d = d.wrapping_add(read_u64_le(&msg[pos + 8..]));
            short_mix(&mut c, &mut d, &mut a, &mut b);
            pos += 16;
        }
    }

    d = d.wrapping_add((len as u64) << 56);
    let rem = &msg[pos..];
    match rem.len() {
        15 => {
            d = d.wrapping_add((rem[14] as u64) << 48);
            d = d.wrapping_add((rem[13] as u64) << 40);
            d = d.wrapping_add((rem[12] as u64) << 32);
            d = d.wrapping_add(read_u32_le(&rem[8..]) as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        14 => {
            d = d.wrapping_add((rem[13] as u64) << 40);
            d = d.wrapping_add((rem[12] as u64) << 32);
            d = d.wrapping_add(read_u32_le(&rem[8..]) as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        13 => {
            d = d.wrapping_add((rem[12] as u64) << 32);
            d = d.wrapping_add(read_u32_le(&rem[8..]) as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        12 => {
            d = d.wrapping_add(read_u32_le(&rem[8..]) as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        11 => {
            d = d.wrapping_add((rem[10] as u64) << 16);
            d = d.wrapping_add((rem[9] as u64) << 8);
            d = d.wrapping_add(rem[8] as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        10 => {
            d = d.wrapping_add((rem[9] as u64) << 8);
            d = d.wrapping_add(rem[8] as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        9 => {
            d = d.wrapping_add(rem[8] as u64);
            c = c.wrapping_add(read_u64_le(rem));
        }
        8 => {
            c = c.wrapping_add(read_u64_le(rem));
        }
        7 => {
            c = c.wrapping_add((rem[6] as u64) << 48);
            c = c.wrapping_add((rem[5] as u64) << 40);
            c = c.wrapping_add((rem[4] as u64) << 32);
            c = c.wrapping_add(read_u32_le(rem) as u64);
        }
        6 => {
            c = c.wrapping_add((rem[5] as u64) << 40);
            c = c.wrapping_add((rem[4] as u64) << 32);
            c = c.wrapping_add(read_u32_le(rem) as u64);
        }
        5 => {
            c = c.wrapping_add((rem[4] as u64) << 32);
            c = c.wrapping_add(read_u32_le(rem) as u64);
        }
        4 => {
            c = c.wrapping_add(read_u32_le(rem) as u64);
        }
        3 => {
            c = c.wrapping_add((rem[2] as u64) << 16);
            c = c.wrapping_add((rem[1] as u64) << 8);
            c = c.wrapping_add(rem[0] as u64);
        }
        2 => {
            c = c.wrapping_add((rem[1] as u64) << 8);
            c = c.wrapping_add(rem[0] as u64);
        }
        1 => {
            c = c.wrapping_add(rem[0] as u64);
        }
        0 => {
            c = c.wrapping_add(SC_CONST);
            d = d.wrapping_add(SC_CONST);
        }
        _ => unreachable!(),
    }

    short_end(&mut c, &mut d, &mut a, &mut b);
    (a, b)
}

/// SpookyHashV2 128-bit hash returning `(h1, h2)`.
pub fn spooky_hash128(msg: &[u8], seed1: u64, seed2: u64) -> (u64, u64) {
    if msg.len() < 192 {
        return spooky_short(msg, seed1, seed2);
    }

    let mut h = [
        seed1, seed2, SC_CONST, seed1, seed2, SC_CONST, seed1, seed2, SC_CONST, seed1, seed2,
        SC_CONST,
    ];

    let mut pos = 0;
    while msg.len() - pos >= 96 {
        let mut block = [0u64; 12];
        for (i, slot) in block.iter_mut().enumerate() {
            *slot = read_u64_le(&msg[pos + i * 8..]);
        }
        mix(&block, &mut h);
        pos += 96;
    }

    let mut buf = [0u8; 96];
    let rem = msg.len() - pos;
    buf[..rem].copy_from_slice(&msg[pos..]);
    buf[95] = rem as u8;

    let mut tail = [0u64; 12];
    for (i, slot) in tail.iter_mut().enumerate() {
        *slot = read_u64_le(&buf[i * 8..]);
    }
    for i in 0..12 {
        h[i] = h[i].wrapping_add(tail[i]);
    }
    end_partial(&mut h);
    end_partial(&mut h);
    end_partial(&mut h);
    (h[0], h[1])
}

/// SpookyHashV2 64-bit hash (`seed1 = 0, seed2 = 0`).
pub fn spooky_hash64(msg: &[u8]) -> u64 {
    spooky_hash128(msg, 0, 0).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_playerprefs_djb2() {
        assert_eq!(playerprefs_djb2(""), 5381);
        assert_eq!(
            playerprefs_reg_key("lastUid"),
            format!("lastUid_h{}", playerprefs_djb2("lastUid"))
        );
    }

    #[test]
    fn test_gameplay_context_key_independent_vectors() {
        // Independently verified JSON preimage: ["烈風", [["lang_skill", "1001"]]]
        let single = gameplay_context_key("烈風", &[("lang_skill".into(), "1001".into())]);
        assert_eq!(
            single,
            "b6a184ee70edd1179319703829f5ad1dda3955b124a4857b2f9072fa83447806"
        );

        // Multi-table shared VString must sort and deduplicate reference pairs identically.
        let multi_a = gameplay_context_key(
            "烈風",
            &[
                ("lang_skill".into(), "2002".into()),
                ("lang_item".into(), "10".into()),
                ("lang_skill".into(), "2002".into()),
            ],
        );
        let multi_b = gameplay_context_key(
            "烈風",
            &[
                ("lang_item".into(), "10".into()),
                ("lang_skill".into(), "2002".into()),
            ],
        );
        assert_eq!(multi_a, multi_b);
        assert_eq!(
            multi_a,
            sha256_hex(
                "[\"烈風\", [[\"lang_item\", \"10\"], [\"lang_skill\", \"2002\"]]]".as_bytes()
            )
        );
    }

    #[test]
    fn test_spooky_hash64_pinned_vectors() {
        // Independent SpookyHashV2 (seed 0, 0) test vectors covering empty, short-path max (191B),
        // and long-path min (192B) boundaries.
        assert_eq!(spooky_hash64(b""), 0x2327_06fc_6bf5_0919);
        assert_eq!(spooky_hash64(&[b'a'; 191]), 0x3558_b3f7_3df8_40b3);
        assert_eq!(spooky_hash64(&[b'a'; 192]), 0x0508_209d_0525_1212);
    }
}
