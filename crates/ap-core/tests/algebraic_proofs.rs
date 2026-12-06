//! Exhaustive and boundary checks for invariants that hold across their entire input domain:
//! - YooAsset base-38 filename bijection, canonicality, and overflow boundary.
//! - `boot.config` async-shader toggle exact-size preservation and round-trip properties.

use ap_core::settings::{format_async_shaders_config, read_async_shaders, BOOT_ASYNC_SHADER_KEY};
use ap_core::yooasset::{decode_yoo_base38, encode_yoo_base38, YooPackFileRecord};
use std::collections::HashSet;

const ALPHABET: &[u8; 37] = b"0123456789abcdefghijklmnopqrstuvwxyz.";
const BASE38_LOW_MOD: u64 = 9_065_737_908_494_995_456; // 38^12

// --- YooAsset base-38 bijection, canonicality, and overflow boundary -------------------------

#[test]
fn yooasset_base38_exhaustive_bijection_over_all_1_to_3_char_names() {
    // All 37 + 37^2 + 37^3 = 52,059 valid non-empty strings of length 1..=3.
    let mut seen_words = HashSet::with_capacity(52_059);
    let mut count = 0usize;

    let mut check = |s: &str| {
        let words = encode_yoo_base38(s).unwrap_or_else(|| panic!("failed to encode {s:?}"));
        assert!(
            words.1 < BASE38_LOW_MOD,
            "non-canonical u_lo={} >= 38^12 for {s:?}",
            words.1
        );
        assert!(
            seen_words.insert(words),
            "collision: {s:?} produced duplicate words {words:?}"
        );
        let decoded =
            decode_yoo_base38(words.0, words.1).unwrap_or_else(|| panic!("failed to decode {s:?}"));
        assert_eq!(decoded, s, "round-trip mismatch for {s:?}");
        count += 1;
    };

    for &a in ALPHABET {
        let s1 = [a];
        check(std::str::from_utf8(&s1).unwrap());
        for &b in ALPHABET {
            let s2 = [a, b];
            check(std::str::from_utf8(&s2).unwrap());
            for &c in ALPHABET {
                let s3 = [a, b, c];
                check(std::str::from_utf8(&s3).unwrap());
            }
        }
    }
    assert_eq!(count, 37 + 37 * 37 + 37 * 37 * 37);
}

#[test]
fn yooasset_base38_exhaustive_single_byte_alphabet_membership_and_empty_rejection() {
    assert_eq!(encode_yoo_base38(""), None);
    let mut accepted = 0usize;
    for byte in 0u8..=127u8 {
        let s = [byte];
        let s = std::str::from_utf8(&s).unwrap();
        let expected = ALPHABET.contains(&byte);
        let got = encode_yoo_base38(s).is_some();
        assert_eq!(got, expected, "ASCII byte 0x{byte:02x} ({s:?})");
        if got {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 37);
    for non_ascii in ["é", "あ", "a\0b", "A", "a_b", "a-b", "a/b", "a\\b"] {
        assert_eq!(
            encode_yoo_base38(non_ascii),
            None,
            "must reject {non_ascii:?}"
        );
    }
}

#[test]
fn yooasset_base38_exact_u64_u64_overflow_and_canonicality_boundaries() {
    // Every 24-char string fits because 38^24 - 1 < 2^64 * 38^12.
    let max_24 = ".".repeat(24);
    let (hi24, lo24) = encode_yoo_base38(&max_24).expect("max 24-char string must fit");
    assert_eq!(
        decode_yoo_base38(hi24, lo24).as_deref(),
        Some(max_24.as_str())
    );

    // `(u_hi, u_lo)` holds n = u_hi * 38^12 + u_lo with u_hi <= u64::MAX, so the first value the
    // codec cannot represent is N = 2^64 * 38^12. N's 25 base-38 digits end in twelve zeros, so
    // N - 1 has no zero digit: it is itself a string, and the exact largest encodable one.
    let n = (u64::MAX as u128 + 1) * BASE38_LOW_MOD as u128;
    let digits_of = |mut v: u128| {
        let mut d = Vec::new();
        while v > 0 {
            d.push((v % 38) as u8);
            v /= 38;
        }
        d.reverse();
        d
    };
    let to_str = |d: &[u8]| -> String {
        d.iter()
            .map(|&d| ALPHABET[(d - 1) as usize] as char)
            .collect()
    };

    let max_digits = digits_of(n - 1);
    assert_eq!(max_digits.len(), 25);
    assert!(!max_digits.contains(&0));
    let max_valid = to_str(&max_digits);
    assert_eq!(
        encode_yoo_base38(&max_valid),
        Some((u64::MAX, BASE38_LOW_MOD - 1)),
        "{max_valid} must encode to exactly N - 1"
    );
    assert_eq!(
        decode_yoo_base38(u64::MAX, BASE38_LOW_MOD - 1).as_deref(),
        Some(max_valid.as_str())
    );

    // N itself has zero digits, so no string has value N. The next string after N - 1 is N with
    // its trailing zeros replaced by digit 1 ('0'), i.e. N + (38^12 - 1) / 37; it must overflow.
    let mut next_digits = digits_of(n);
    let first_zero = next_digits.iter().position(|&d| d == 0).unwrap();
    assert_eq!(first_zero, 13);
    assert!(next_digits[first_zero..].iter().all(|&d| d == 0));
    next_digits[first_zero..].fill(1);
    let next_valid = to_str(&next_digits);
    assert!(next_digits.len() == max_digits.len() && next_digits > max_digits);
    assert_eq!(encode_yoo_base38(&next_valid), None);

    // Every 26-char string overflows because 38^25 > 2^64 * 38^12.
    assert_eq!(encode_yoo_base38(&"0".repeat(26)), None);
    // 25-char string starting with digit 3 ('2') overflows because 3 * 38^24 > 2^64 * 38^12.
    assert_eq!(encode_yoo_base38(&format!("2{}", "0".repeat(24))), None);

    // Canonicality & invalid word rejections:
    assert_eq!(decode_yoo_base38(0, 0), None);
    assert_eq!(decode_yoo_base38(0, BASE38_LOW_MOD), None);
    assert_eq!(decode_yoo_base38(0, u64::MAX), None);
    assert_eq!(decode_yoo_base38(1, BASE38_LOW_MOD), None);
    // Embedded zero digit (n divisible by 38).
    assert_eq!(decode_yoo_base38(0, 38), None);
    assert_eq!(decode_yoo_base38(1, 0), None);

    // YooPackFileRecord::with_filename / filename() round-trip and stem check:
    for name in ["a.r", "0123456789abcdef.r", "zzzzzzzzzzzzzzzzzzzzzz.r"] {
        let rec = YooPackFileRecord::with_filename(name, 42, 0x1234_5678)
            .unwrap_or_else(|| panic!("with_filename failed for {name}"));
        assert_eq!(rec.filename().as_deref(), Some(name));
    }
    assert!(YooPackFileRecord::with_filename("noext", 1, 1).is_none());
    assert!(YooPackFileRecord::with_filename(".r", 1, 1).is_none());
    assert!(YooPackFileRecord::with_filename("a.b.r", 1, 1).is_some());
    assert_eq!(
        YooPackFileRecord::with_filename("a.b.r", 1, 1)
            .unwrap()
            .filename(),
        None,
        "dotted stem must be rejected by filename()"
    );
}

// --- boot.config exact-size toggle and line-ending preservation ------------------------------

#[test]
fn boot_config_exhaustive_toggle_exact_size_and_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("boot.config");

    let eols = ["\n", "\r\n"];
    let prefixes = ["", "gfx-enable-gfx-jobs=1", "a=1\nb=2", "a=1\r\nb=2"];
    let suffixes = ["", "wait-for-native-debugger=0", "x=9\ny=8"];
    let key_forms = [
        None,
        Some(format!("{BOOT_ASYNC_SHADER_KEY}=0")),
        Some(format!("{BOOT_ASYNC_SHADER_KEY}=1")),
        Some(format!("  {BOOT_ASYNC_SHADER_KEY}=0  ")),
        Some(format!("\t{BOOT_ASYNC_SHADER_KEY}= 1\t")),
        // Duplicate occurrences: both must be toggled while preserving exact length.
        Some(format!(
            "{BOOT_ASYNC_SHADER_KEY}=0\n{BOOT_ASYNC_SHADER_KEY}=1"
        )),
    ];

    let mut cases = 0usize;
    for &eol in &eols {
        for &trailing_nl in &[false, true] {
            for &pre in &prefixes {
                for &suf in &suffixes {
                    for key in &key_forms {
                        let mut parts: Vec<&str> = Vec::new();
                        if !pre.is_empty() {
                            parts.push(pre);
                        }
                        if let Some(k) = key.as_deref() {
                            parts.push(k);
                        }
                        if !suf.is_empty() {
                            parts.push(suf);
                        }
                        let mut doc = parts.join(eol);
                        if trailing_nl && !doc.is_empty() {
                            doc.push_str(eol);
                        }

                        for enabled in [false, true] {
                            let out = format_async_shaders_config(&doc, enabled);

                            // 1. Disabling an absent key is an exact byte-for-byte no-op.
                            if key.is_none() && !enabled {
                                assert_eq!(out, doc, "absent+disable must be identity");
                            }

                            // 2. When the key already exists with 1-byte value '0'/'1', byte length
                            //    is strictly preserved (Yostar launcher checkStat invariant).
                            if key.is_some() {
                                assert_eq!(
                                    out.len(),
                                    doc.len(),
                                    "exact-size drift for doc={doc:?} enabled={enabled} -> {out:?}"
                                );
                            }

                            // 3. Idempotence: toggling twice to the same state is a fixed point.
                            assert_eq!(
                                format_async_shaders_config(&out, enabled),
                                out,
                                "not idempotent for doc={doc:?} enabled={enabled}"
                            );

                            // 4. Round-trip invertibility for single-occurrence present keys.
                            if let Some(k) = key.as_deref() {
                                if !k.contains('\n') {
                                    let initial_enabled = k.trim().ends_with('1');
                                    let toggled =
                                        format_async_shaders_config(&doc, !initial_enabled);
                                    let restored =
                                        format_async_shaders_config(&toggled, initial_enabled);
                                    assert_eq!(restored, doc, "round-trip failed for doc={doc:?}");
                                }
                            }

                            // 5. `read_async_shaders` agrees with `enabled`.
                            std::fs::write(&cfg_path, out.as_bytes()).unwrap();
                            assert_eq!(
                                read_async_shaders(&cfg_path).unwrap(),
                                enabled,
                                "readback mismatch for doc={doc:?} enabled={enabled} out={out:?}"
                            );
                            cases += 1;
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 2 * 2 * 4 * 3 * 6 * 2);
}
