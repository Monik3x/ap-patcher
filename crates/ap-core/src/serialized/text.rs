use super::align4;
use crate::catalog::CatalogIndex;
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;

pub fn parse_unity_aligned_string(buf: &[u8], pos: &mut usize) -> Result<String> {
    if *pos + 4 > buf.len() {
        return Err(PatchError::Format("truncated Unity string length".into()));
    }
    let len = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap()) as usize;
    *pos += 4;
    if *pos + len > buf.len() {
        return Err(PatchError::Format("truncated Unity string bytes".into()));
    }
    let s = String::from_utf8(buf[*pos..*pos + len].to_vec())
        .map_err(|e| PatchError::Format(format!("invalid UTF-8 in Unity string: {e}")))?;
    *pos = align4(*pos + len);
    Ok(s)
}

pub fn write_unity_aligned_string(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

pub fn decode_text_asset(data: &[u8]) -> Result<(String, String)> {
    let mut pos = 0;
    let name = parse_unity_aligned_string(data, &mut pos)?;
    let script = parse_unity_aligned_string(data, &mut pos)?;
    Ok((name, script))
}

pub fn encode_text_asset(name: &str, script: &str) -> Vec<u8> {
    let mut out = Vec::new();
    write_unity_aligned_string(&mut out, name);
    write_unity_aligned_string(&mut out, script);
    out
}

/// Patch the Japanese column of a built-in or packed locale CSV.
/// Looks up column `key` and column `jp` (case-insensitive), verifies `source_sha256`, and replaces `jp` cell.
pub fn patch_csv_text_asset(
    csv_text: &str,
    catalog_table: &str,
    catalog: &CatalogIndex,
) -> Result<(String, usize)> {
    patch_locale_csv(csv_text, &[catalog_table], catalog)
}

pub(crate) fn patch_packed_startup_csv(
    csv_text: &str,
    catalog: &CatalogIndex,
) -> Result<(String, usize)> {
    patch_locale_csv(csv_text, &["startup", "sdk"], catalog)
}

fn patch_locale_csv(
    csv_text: &str,
    catalog_tables: &[&str],
    catalog: &CatalogIndex,
) -> Result<(String, usize)> {
    let mut rdr = csv::ReaderBuilder::new()
        .has_headers(true)
        .from_reader(csv_text.as_bytes());
    let headers = rdr
        .headers()
        .map_err(|e| PatchError::Format(format!("CSV header error: {e}")))?
        .clone();

    let key_col = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("key"))
        .ok_or_else(|| PatchError::Format("missing CSV 'key' column".into()))?;
    let jp_col = headers
        .iter()
        .position(|h| h.eq_ignore_ascii_case("jp"))
        .ok_or_else(|| PatchError::Format("missing CSV 'jp' column".into()))?;

    let output = if csv_text.starts_with('\u{feff}') {
        "\u{feff}".as_bytes().to_vec()
    } else {
        Vec::new()
    };
    let mut wtr = csv::WriterBuilder::new().from_writer(output);
    wtr.write_record(&headers)
        .map_err(|e| PatchError::Format(format!("CSV write header error: {e}")))?;

    let mut replaced = 0usize;
    for rec in rdr.records() {
        let rec = rec.map_err(|e| PatchError::Format(format!("CSV record error: {e}")))?;
        let mut fields: Vec<String> = rec.iter().map(str::to_string).collect();
        if let (Some(k), Some(jp)) = (fields.get(key_col).cloned(), fields.get(jp_col).cloned()) {
            let src_sha = sha256_hex(jp.as_bytes());
            if let Some(target) = catalog_tables.iter().find_map(|table| match *table {
                "startup" => catalog.lookup_startup(&k, &src_sha),
                "sdk" => catalog.lookup_sdk(&k, &src_sha),
                other => catalog.lookup(other, &k, &src_sha),
            }) {
                if target != jp {
                    fields[jp_col] = target.to_string();
                    replaced += 1;
                }
            }
        }
        wtr.write_record(&fields)
            .map_err(|e| PatchError::Format(format!("CSV write record error: {e}")))?;
    }

    let bytes = wtr
        .into_inner()
        .map_err(|e| PatchError::Format(format!("CSV flush error: {e}")))?;
    let out = String::from_utf8(bytes)
        .map_err(|e| PatchError::Format(format!("CSV UTF-8 error: {e}")))?;
    Ok((out, replaced))
}

pub(crate) fn patch_sdk_text_asset(text: &str, catalog: &CatalogIndex) -> Result<(String, usize)> {
    let mut out = String::with_capacity(text.len());
    let mut replaced = 0;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\r', '\n']);
        let record = body.strip_prefix('\u{feff}').unwrap_or(body);
        let replacement = record.split_once('=').and_then(|(key, jp)| {
            let target = catalog.lookup_sdk(key, &sha256_hex(jp.as_bytes()))?;
            (target != jp).then_some((key, target))
        });
        if let Some((key, target)) = replacement {
            if target.contains(['\r', '\n']) {
                return Err(PatchError::Format(format!(
                    "SDK translation for '{key}' contains a line break"
                )));
            }
            out.push_str(&body[..body.len() - record.len()]);
            out.push_str(key);
            out.push('=');
            out.push_str(target);
            out.push_str(&line[body.len()..]);
            replaced += 1;
        } else {
            out.push_str(line);
        }
    }
    Ok((out, replaced))
}

/// Patch a Unity `StaticText` MonoBehaviour (prefix bytes + `u32 count` + `count` x `(UnityString key, UnityString value)`).
pub fn patch_static_ui_table(
    asset_path: &str,
    blob: &[u8],
    header_prefix_len: usize,
    catalog: &CatalogIndex,
) -> Result<(Vec<u8>, usize)> {
    if blob.len() < header_prefix_len + 4 {
        return Err(PatchError::Format("StaticText blob too small".into()));
    }
    let rows_start = header_prefix_len + 4;
    let count =
        u32::from_le_bytes(blob[header_prefix_len..rows_start].try_into().unwrap()) as usize;
    if count > (blob.len() - rows_start) / 8 {
        return Err(PatchError::Format(
            "StaticText row count exceeds object size".into(),
        ));
    }

    let mut pos = rows_start;
    let mut rows = Vec::with_capacity(count);
    for _ in 0..count {
        let entry_id = parse_unity_aligned_string(blob, &mut pos)?;
        let jp_val = parse_unity_aligned_string(blob, &mut pos)?;
        let src_sha = sha256_hex(jp_val.as_bytes());
        rows.push((entry_id, jp_val, src_sha));
    }

    let base_lookup = |namespace: &str, id: &str, sha: &str| {
        catalog.lookup("static_ui", &format!("{namespace}:{id}"), sha)
    };
    let path_hash = sha256_hex(asset_path.as_bytes());
    let namespaces = catalog.static_ui_namespaces();
    let namespace: Option<&str> = if namespaces.contains(path_hash.as_str()) {
        Some(path_hash.as_str())
    } else {
        let mut matches = namespaces.into_iter().filter(|namespace| {
            rows.iter()
                .any(|(id, _, sha)| base_lookup(namespace, id, sha).is_some())
        });
        match matches.next() {
            Some(ns) => {
                if matches.next().is_some() {
                    return Err(PatchError::Format(format!(
                        "StaticText '{asset_path}' matches multiple catalog namespaces"
                    )));
                }
                Some(ns)
            }
            None if catalog.has_external_overlay() => None,
            None => return Ok((blob.to_vec(), 0)),
        }
    };

    let mut out = Vec::with_capacity(blob.len());
    out.extend_from_slice(&blob[..rows_start]);
    let mut replaced = 0;
    for (entry_id, jp_val, src_sha) in rows {
        let final_val = catalog
            .lookup_static_ui(namespace, &entry_id, &src_sha)
            .unwrap_or(jp_val.as_str());
        replaced += usize::from(final_val != jp_val);
        write_unity_aligned_string(&mut out, &entry_id);
        write_unity_aligned_string(&mut out, final_val);
    }
    if pos < blob.len() {
        out.extend_from_slice(&blob[pos..]);
    }
    Ok((out, replaced))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{CatalogEntry, TranslationCatalog};
    use crate::hash::static_ui_catalog_key;

    #[test]
    fn test_csv_and_static_ui_patch() {
        let asset_path = "Assets/ResourcesLang/jp/UI/StaticText/ui_main.asset";
        let cat = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: "test".into(),
            minimum_engine: 1,
            required_capabilities: vec![],
            entries: vec![
                CatalogEntry {
                    table: "startup".into(),
                    key: "confirm".into(),
                    source_sha256: sha256_hex("確認".as_bytes()),
                    en: "Confirm".into(),
                    display_en: None,
                },
                CatalogEntry {
                    table: "static_ui".into(),
                    key: static_ui_catalog_key(asset_path, "2F7A37CE"),
                    source_sha256: sha256_hex("編成".as_bytes()),
                    en: "Party Setup".into(),
                    display_en: None,
                },
            ],
            graphics: vec![],
            metadata: None,
            normalization: None,
        };
        let index = CatalogIndex::build(&cat, None).unwrap();

        let csv_in = "key,jp\nconfirm,確認\nother,そのまま\n";
        let (csv_out, n) = patch_csv_text_asset(csv_in, "startup", &index).unwrap();
        assert_eq!(n, 1);
        assert!(csv_out.contains("confirm,Confirm"));
        assert!(csv_out.contains("other,そのまま"));

        let mut overlay: crate::catalog::CommunityLanguagePack =
            serde_json::from_value(serde_json::json!({
                "language": "fr",
                "entries": [{
                    "table": "startup",
                    "key": "confirm",
                    "source_sha256": sha256_hex("確認".as_bytes()),
                    "reference_sha256": sha256_hex(b"Old English"),
                    "target": "Confirmer"
                }]
            }))
            .unwrap();
        let overlay_index = CatalogIndex::build(&cat, Some(&overlay)).unwrap();
        let (stale_csv, _) = patch_csv_text_asset(csv_in, "startup", &overlay_index).unwrap();
        assert_eq!(stale_csv, csv_out);
        overlay.entries[0].reference_sha256 = Some(sha256_hex(b"Confirm"));
        let fresh_index = CatalogIndex::build(&cat, Some(&overlay)).unwrap();
        let (fresh_csv, _) = patch_csv_text_asset(csv_in, "startup", &fresh_index).unwrap();
        assert!(fresh_csv.contains("confirm,Confirmer"));

        let mut multiline = cat.clone();
        multiline.entries[0].table = "sdk".into();
        multiline.entries[0].en = "First line\nSecond line".into();
        let multiline_index = CatalogIndex::build(&multiline, None).unwrap();
        assert!(patch_sdk_text_asset("confirm=確認\n", &multiline_index).is_err());

        let mut static_blob = vec![0u8; 8]; // 8-byte MonoBehaviour prefix
        static_blob.extend_from_slice(&1u32.to_le_bytes());
        write_unity_aligned_string(&mut static_blob, "2F7A37CE");
        write_unity_aligned_string(&mut static_blob, "編成");
        let (patched_blob, sn) =
            patch_static_ui_table(asset_path, &static_blob, 8, &index).unwrap();
        assert_eq!(sn, 1);
        let mut p = 12;
        assert_eq!(
            parse_unity_aligned_string(&patched_blob, &mut p).unwrap(),
            "2F7A37CE"
        );
        assert_eq!(
            parse_unity_aligned_string(&patched_blob, &mut p).unwrap(),
            "Party Setup"
        );

        let renamed_asset = "Assets/ResourcesLang/jp/UI/StaticText/renamed.asset";
        assert_eq!(
            patch_static_ui_table(renamed_asset, &static_blob, 8, &index).unwrap(),
            (patched_blob, 1)
        );

        let mut ambiguous = cat;
        let mut duplicate = ambiguous.entries[1].clone();
        duplicate.key = static_ui_catalog_key("Assets/Other.asset", "2F7A37CE");
        ambiguous.entries.push(duplicate);
        let ambiguous_index = CatalogIndex::build(&ambiguous, None).unwrap();
        assert!(patch_static_ui_table(renamed_asset, &static_blob, 8, &ambiguous_index).is_err());
    }
}
