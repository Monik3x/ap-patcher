use super::pack::{
    ExternalSourcePack, SourceProvenance, SourceTextEntry, TranslationSourceId, VStringAnchor,
    EXTERNAL_SOURCE_FORMAT, EXTERNAL_SOURCE_SCHEMA,
};
use crate::catalog::{gunzip_capped, read_capped};
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use chrono::Utc;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use zip::ZipArchive;

/// Supported Ruza-Lang VStringPool data revision with verified wide-span JP anchors.
pub(crate) const RUZA_SUPPORTED_REVISION: &str = "3219598";

/// Wide-span JP VStringPool anchors (`1,495,183..=1,665,157`, verified across `r3219598` & `r3299062`)
/// guarding Ruza-Lang's numeric VString IDs against pool renumbering across low, mid, and high ID bands.
const RUZA_ANCHORS_3219598: &[(u32, &str)] = &[
    (1_495_183, "炎刃"),
    (1_509_733, "一瞬千閃"),
    (1_523_856, "ネビュリオンの砕爪"),
    (1_551_368, "しまった……この音は密猟者だよ！"),
    (1_665_157, "ティナナのディディ"),
];

enum UniqueText {
    Single(String),
    Ambiguous,
}

fn record_unambiguous(map: &mut HashMap<String, UniqueText>, sha: String, text: &str) {
    match map.get_mut(&sha) {
        None => {
            map.insert(sha, UniqueText::Single(text.to_string()));
        }
        Some(UniqueText::Single(existing)) if existing == text => {}
        Some(slot) => {
            *slot = UniqueText::Ambiguous;
        }
    }
}

fn finalize_unambiguous(map: HashMap<String, UniqueText>) -> BTreeMap<String, String> {
    map.into_iter()
        .filter_map(|(k, v)| match v {
            UniqueText::Single(t) => Some((k, t)),
            UniqueText::Ambiguous => None,
        })
        .collect()
}

fn is_usable_translation(source_jp: &str, translated: &str) -> bool {
    if translated.is_empty() {
        return false;
    }
    if translated.trim().is_empty() && !source_jp.trim().is_empty() {
        return false;
    }
    true
}

fn ensure_non_empty(pack: ExternalSourcePack) -> Result<ExternalSourcePack> {
    if pack.total_mapped_entries() == 0 {
        return Err(PatchError::Catalog(format!(
            "compiled source pack '{}' [{}] produced zero translation entries",
            pack.provenance.source_id, pack.provenance.language
        )));
    }
    Ok(pack)
}

fn combined_sha256(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for p in parts {
        hasher.update((p.len() as u64).to_le_bytes());
        hasher.update(p);
    }
    hex::encode(hasher.finalize())
}

/// Parse a GitHub zipball (or archive containing `official/` and `translations/` trees) from `KiboTL/text`.
pub fn parse_kibotl_zip(
    zip_bytes: &[u8],
    language: &str,
    upstream_ref: &str,
) -> Result<ExternalSourcePack> {
    if language != "en" && language != "ru" {
        return Err(PatchError::Unsupported(format!(
            "KiboTL supports 'en' and 'ru', not '{language}'"
        )));
    }

    #[derive(Deserialize)]
    struct KiboOfficialRow {
        id: String,
        #[serde(default)]
        text: String,
    }

    #[derive(Deserialize)]
    struct KiboTransRow {
        id: String,
        #[serde(default)]
        en: String,
        #[serde(default)]
        ru: String,
    }

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
    let mut official_files: HashMap<String, Vec<u8>> = HashMap::new();
    let mut translation_files: HashMap<String, Vec<u8>> = HashMap::new();

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx)?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().replace('\\', "/");
        let rel = if let Some(pos) = raw_name.find("/official/") {
            Some(("official", &raw_name[pos + "/official/".len()..]))
        } else if let Some(rest) = raw_name.strip_prefix("official/") {
            Some(("official", rest))
        } else if let Some(pos) = raw_name.find("/translations/") {
            Some(("translations", &raw_name[pos + "/translations/".len()..]))
        } else {
            raw_name
                .strip_prefix("translations/")
                .map(|rest| ("translations", rest))
        };

        let Some((bucket, subpath)) = rel else {
            continue;
        };
        if !subpath.ends_with(".jsonl") {
            continue;
        }
        if !(subpath.starts_with("table/")
            || subpath.starts_with("static/")
            || subpath.starts_with("startup/"))
        {
            continue;
        }

        let buf = read_capped(&mut entry, &raw_name)?;
        let files = if bucket == "official" {
            &mut official_files
        } else {
            &mut translation_files
        };
        if files.insert(subpath.to_string(), buf).is_some() {
            return Err(PatchError::Catalog(format!(
                "KiboTL archive has more than one {bucket}/{subpath}"
            )));
        }
    }

    if official_files.is_empty() || translation_files.is_empty() {
        return Err(PatchError::Catalog(
            "KiboTL archive is missing official/ or translations/ JSONL files".into(),
        ));
    }

    let mut gameplay_by_table_row = BTreeMap::new();
    let mut static_ui_by_entry_id = BTreeMap::new();
    let mut startup_by_key = BTreeMap::new();
    let mut unique_by_sha: HashMap<String, UniqueText> = HashMap::new();

    let mut sorted_paths: Vec<String> = translation_files.keys().cloned().collect();
    sorted_paths.sort();

    for subpath in sorted_paths {
        let Some(off_bytes) = official_files.get(&subpath) else {
            continue;
        };
        let trans_bytes = &translation_files[&subpath];

        let off_text = std::str::from_utf8(off_bytes)
            .map_err(|e| PatchError::Format(format!("KiboTL official/{subpath} UTF-8: {e}")))?;
        let mut jp_by_id: HashMap<String, String> = HashMap::new();
        for line in off_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let row: KiboOfficialRow = serde_json::from_str(trimmed).map_err(|e| {
                PatchError::Format(format!("KiboTL official/{subpath} JSONL error: {e}"))
            })?;
            if !row.text.is_empty() {
                jp_by_id.insert(row.id, row.text);
            }
        }

        let trans_text = std::str::from_utf8(trans_bytes)
            .map_err(|e| PatchError::Format(format!("KiboTL translations/{subpath} UTF-8: {e}")))?;
        for line in trans_text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let row: KiboTransRow = serde_json::from_str(trimmed).map_err(|e| {
                PatchError::Format(format!("KiboTL translations/{subpath} JSONL error: {e}"))
            })?;
            let target = if language == "ru" { &row.ru } else { &row.en };
            let Some(jp_text) = jp_by_id.get(&row.id) else {
                continue;
            };
            if !is_usable_translation(jp_text, target) {
                continue;
            }
            let src_sha = sha256_hex(jp_text.as_bytes());
            if subpath.starts_with("table/") {
                gameplay_by_table_row.insert(
                    row.id,
                    SourceTextEntry {
                        source_sha256: Some(src_sha.clone()),
                        text: target.clone(),
                    },
                );
                record_unambiguous(&mut unique_by_sha, src_sha, target);
            } else if subpath.starts_with("static/") {
                let entry_id = row
                    .id
                    .strip_prefix("static:")
                    .unwrap_or(&row.id)
                    .to_ascii_uppercase();
                static_ui_by_entry_id.insert(
                    entry_id,
                    SourceTextEntry {
                        source_sha256: Some(src_sha),
                        text: target.clone(),
                    },
                );
            } else if subpath.starts_with("startup/") {
                let key = row
                    .id
                    .strip_prefix("startup:")
                    .unwrap_or(&row.id)
                    .to_string();
                startup_by_key.insert(
                    key,
                    SourceTextEntry {
                        source_sha256: Some(src_sha),
                        text: target.clone(),
                    },
                );
            }
        }
    }

    let desc = TranslationSourceId::KiboTl.descriptor();
    ensure_non_empty(ExternalSourcePack {
        format: EXTERNAL_SOURCE_FORMAT.into(),
        schema: EXTERNAL_SOURCE_SCHEMA,
        provenance: SourceProvenance {
            source_id: desc.id.as_str().into(),
            display_name: desc.name.into(),
            language: language.into(),
            repo_url: desc.repo_url.into(),
            upstream_ref: upstream_ref.into(),
            synced_at_utc: Utc::now().to_rfc3339(),
            license: desc.license.into(),
            payload_sha256: sha256_hex(zip_bytes),
            notes: Some(
                "Compiled from KiboTL official/ + translations/ JSONL (table, static, startup)"
                    .into(),
            ),
        },
        vstring_anchors: Vec::new(),
        gameplay_by_table_row,
        gameplay_by_vstring_id: BTreeMap::new(),
        by_source_sha256: finalize_unambiguous(unique_by_sha),
        static_ui_by_entry_id,
        startup_by_key,
    })
}

/// Parse `translation/manifest.json` and `translation/english.jsonl` from `ph1-st/ap-mod-launcher`.
pub fn parse_ph1_st_database(
    manifest_json: &[u8],
    english_jsonl: &[u8],
    upstream_ref: &str,
) -> Result<ExternalSourcePack> {
    #[derive(Deserialize)]
    struct Ph1Manifest {
        schema: u32,
        version: String,
        size: u64,
        sha256: String,
    }
    #[derive(Deserialize)]
    struct Ph1Entry {
        jp: String,
        en: String,
        #[serde(default)]
        status: String,
        #[serde(default)]
        keys: BTreeMap<String, String>,
    }

    let manifest: Ph1Manifest = serde_json::from_slice(manifest_json)
        .map_err(|e| PatchError::Format(format!("ph1-st translation/manifest.json error: {e}")))?;
    if manifest.schema != 1 {
        return Err(PatchError::Unsupported(format!(
            "unsupported ph1-st translation manifest schema {}",
            manifest.schema
        )));
    }
    if english_jsonl.len() as u64 != manifest.size {
        return Err(PatchError::Format(format!(
            "ph1-st translation/english.jsonl size mismatch: manifest declares {} bytes, got {}",
            manifest.size,
            english_jsonl.len()
        )));
    }
    let expected_sha = manifest.sha256.to_ascii_lowercase();
    let actual_sha = sha256_hex(english_jsonl);
    if actual_sha != expected_sha {
        return Err(PatchError::ChecksumMismatch {
            target: "ph1-st translation/english.jsonl".into(),
            expected: expected_sha,
            actual: actual_sha,
        });
    }

    let mut unique_by_sha: HashMap<String, UniqueText> = HashMap::new();
    let mut static_ui_by_entry_id = BTreeMap::new();
    let mut startup_by_key = BTreeMap::new();

    let text = std::str::from_utf8(english_jsonl)
        .map_err(|e| PatchError::Format(format!("ph1-st translation/english.jsonl UTF-8: {e}")))?;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: Ph1Entry = serde_json::from_str(trimmed).map_err(|e| {
            PatchError::Format(format!("ph1-st translation/english.jsonl error: {e}"))
        })?;
        if row.status == "skip" || row.jp.is_empty() || !is_usable_translation(&row.jp, &row.en) {
            continue;
        }
        let src_sha = sha256_hex(row.jp.as_bytes());
        record_unambiguous(&mut unique_by_sha, src_sha.clone(), &row.en);

        for (k, v) in row.keys {
            if !is_usable_translation(&row.jp, &v) {
                continue;
            }
            if let Some(entry_id) = k.strip_prefix("menu/") {
                if !entry_id.is_empty() {
                    static_ui_by_entry_id.insert(
                        entry_id.to_ascii_uppercase(),
                        SourceTextEntry {
                            source_sha256: Some(src_sha.clone()),
                            text: v,
                        },
                    );
                }
            } else if let Some(startup_key) = k.strip_prefix("startup/") {
                if !startup_key.is_empty() {
                    startup_by_key.insert(
                        startup_key.to_string(),
                        SourceTextEntry {
                            source_sha256: Some(src_sha.clone()),
                            text: v,
                        },
                    );
                }
            }
        }
    }

    let desc = TranslationSourceId::Ph1St.descriptor();
    ensure_non_empty(ExternalSourcePack {
        format: EXTERNAL_SOURCE_FORMAT.into(),
        schema: EXTERNAL_SOURCE_SCHEMA,
        provenance: SourceProvenance {
            source_id: desc.id.as_str().into(),
            display_name: desc.name.into(),
            language: "en".into(),
            repo_url: desc.repo_url.into(),
            upstream_ref: upstream_ref.into(),
            synced_at_utc: Utc::now().to_rfc3339(),
            license: desc.license.into(),
            payload_sha256: actual_sha,
            notes: Some(format!(
                "Unified ph1-st translation database v{} (SHA-256 verified against manifest.json)",
                manifest.version
            )),
        },
        vstring_anchors: Vec::new(),
        gameplay_by_table_row: BTreeMap::new(),
        gameplay_by_vstring_id: BTreeMap::new(),
        by_source_sha256: finalize_unambiguous(unique_by_sha),
        static_ui_by_entry_id,
        startup_by_key,
    })
}

/// Raw byte inputs for `kowa-lski/azur-en-patch` in documented 8-stage override precedence order.
#[derive(Debug, Default)]
pub struct KowaRawLayers {
    pub jp_en_db_jsonl: Vec<u8>,
    pub jp_updates_json: Option<Vec<u8>>,
    pub jp_kanji_combat_draft_json: Option<Vec<u8>>,
    pub jp_kanji_other_draft_json: Option<Vec<u8>>,
    pub jp_ui_kanji_reviewed_json: Option<Vec<u8>>,
    pub official_multilingual_rows_json: Option<Vec<u8>>,
    pub jp_reviewed_json: Option<Vec<u8>>,
    pub jp_ui_reviewed_json: Option<Vec<u8>>,
    pub kanji_only_jsonl: Option<Vec<u8>>,
    pub terms_json: Option<Vec<u8>>,
    pub jp_ui_supplement_json: Option<Vec<u8>>,
}

/// Parse `kowa-lski/azur-en-patch` applying its exact 8-stage precedence order.
pub fn parse_kowa_lski_layers(
    layers: &KowaRawLayers,
    upstream_ref: &str,
) -> Result<ExternalSourcePack> {
    #[derive(Deserialize)]
    struct KowaJsonlRow {
        ja: String,
        #[serde(default)]
        en: String,
    }
    #[derive(Deserialize)]
    struct KowaMultilingualDoc {
        #[serde(default)]
        rows: BTreeMap<String, KowaMultilingualRow>,
    }
    #[derive(Deserialize)]
    struct KowaMultilingualRow {
        #[serde(default)]
        jp: String,
        #[serde(default)]
        en: String,
    }
    #[derive(Deserialize)]
    struct KowaTermsDoc {
        #[serde(default)]
        terms: Vec<KowaJsonlRow>,
    }

    let mut by_source_sha256: BTreeMap<String, String> = BTreeMap::new();
    let mut official_startup_keys: Vec<(String, String)> = Vec::new();
    let mut hasher = Sha256::new();

    let apply_jsonl = |bytes: &[u8],
                       label: &str,
                       target: &mut BTreeMap<String, String>,
                       h: &mut Sha256|
     -> Result<()> {
        h.update(bytes);
        let text = std::str::from_utf8(bytes)
            .map_err(|e| PatchError::Format(format!("kowa-lski {label} UTF-8: {e}")))?;
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let row: KowaJsonlRow = serde_json::from_str(trimmed)
                .map_err(|e| PatchError::Format(format!("kowa-lski {label} JSONL error: {e}")))?;
            if !row.ja.is_empty() && is_usable_translation(&row.ja, &row.en) {
                target.insert(sha256_hex(row.ja.as_bytes()), row.en);
            }
        }
        Ok(())
    };

    let apply_flat_map = |bytes: &[u8],
                          label: &str,
                          target: &mut BTreeMap<String, String>,
                          h: &mut Sha256|
     -> Result<()> {
        h.update(bytes);
        let map: BTreeMap<String, serde_json::Value> = serde_json::from_slice(bytes)
            .map_err(|e| PatchError::Format(format!("kowa-lski {label} JSON error: {e}")))?;
        for (ja, val) in map {
            if let Some(en) = val.as_str() {
                if !ja.is_empty() && is_usable_translation(&ja, en) {
                    target.insert(sha256_hex(ja.as_bytes()), en.to_string());
                }
            }
        }
        Ok(())
    };

    // 1. Base jp-en-db JSONL
    apply_jsonl(
        &layers.jp_en_db_jsonl,
        "jp-en.jsonl",
        &mut by_source_sha256,
        &mut hasher,
    )?;
    // 2. jp-updates.json
    if let Some(b) = &layers.jp_updates_json {
        apply_flat_map(b, "jp-updates.json", &mut by_source_sha256, &mut hasher)?;
    }
    // 3. Kanji drafts + UI kanji reviewed
    for (opt, name) in [
        (
            &layers.jp_kanji_combat_draft_json,
            "jp-kanji-combat-draft.json",
        ),
        (
            &layers.jp_kanji_other_draft_json,
            "jp-kanji-other-draft.json",
        ),
        (
            &layers.jp_ui_kanji_reviewed_json,
            "jp-ui-kanji-reviewed.json",
        ),
    ] {
        if let Some(b) = opt {
            apply_flat_map(b, name, &mut by_source_sha256, &mut hasher)?;
        }
    }
    // 4. Official multilingual rows: fallback only when absent from DB.
    // Startup keys are resolved against final `by_source_sha256` after Step 8 so Step 4 never
    // shadows Steps 1-3 or editorial override Steps 5-8.
    if let Some(b) = &layers.official_multilingual_rows_json {
        hasher.update(b);
        let doc: KowaMultilingualDoc = serde_json::from_slice(b).map_err(|e| {
            PatchError::Format(format!(
                "kowa-lski official-multilingual-rows.json error: {e}"
            ))
        })?;
        for (key, row) in doc.rows {
            if !row.jp.is_empty() && is_usable_translation(&row.jp, &row.en) {
                let sha = sha256_hex(row.jp.as_bytes());
                by_source_sha256.entry(sha.clone()).or_insert(row.en);
                official_startup_keys.push((key, sha));
            }
        }
    }
    // 5. jp-reviewed.json then jp-ui-reviewed.json
    for (opt, name) in [
        (&layers.jp_reviewed_json, "jp-reviewed.json"),
        (&layers.jp_ui_reviewed_json, "jp-ui-reviewed.json"),
    ] {
        if let Some(b) = opt {
            apply_flat_map(b, name, &mut by_source_sha256, &mut hasher)?;
        }
    }
    // 6. kanji-only.jsonl
    if let Some(b) = &layers.kanji_only_jsonl {
        apply_jsonl(b, "kanji-only.jsonl", &mut by_source_sha256, &mut hasher)?;
    }
    // 7. terms.json (last duplicate wins)
    if let Some(b) = &layers.terms_json {
        hasher.update(b);
        let doc: KowaTermsDoc = serde_json::from_slice(b)
            .map_err(|e| PatchError::Format(format!("kowa-lski terms.json error: {e}")))?;
        for term in doc.terms {
            if !term.ja.is_empty() && is_usable_translation(&term.ja, &term.en) {
                by_source_sha256.insert(sha256_hex(term.ja.as_bytes()), term.en);
            }
        }
    }
    // 8. jp-ui-supplement.json (final label override)
    if let Some(b) = &layers.jp_ui_supplement_json {
        apply_flat_map(
            b,
            "jp-ui-supplement.json",
            &mut by_source_sha256,
            &mut hasher,
        )?;
    }

    let mut startup_by_key: BTreeMap<String, SourceTextEntry> = BTreeMap::new();
    for (key, sha) in official_startup_keys {
        if let Some(final_text) = by_source_sha256.get(&sha) {
            startup_by_key.insert(
                key,
                SourceTextEntry {
                    source_sha256: Some(sha),
                    text: final_text.clone(),
                },
            );
        }
    }

    let desc = TranslationSourceId::KowaLski.descriptor();
    ensure_non_empty(ExternalSourcePack {
        format: EXTERNAL_SOURCE_FORMAT.into(),
        schema: EXTERNAL_SOURCE_SCHEMA,
        provenance: SourceProvenance {
            source_id: desc.id.as_str().into(),
            display_name: desc.name.into(),
            language: "en".into(),
            repo_url: desc.repo_url.into(),
            upstream_ref: upstream_ref.into(),
            synced_at_utc: Utc::now().to_rfc3339(),
            license: desc.license.into(),
            payload_sha256: hex::encode(hasher.finalize()),
            notes: Some(
                "Compiled from kowa-lski jp-en-db + 8 documented override layers (exact JP SHA-256 matching)"
                    .into(),
            ),
        },
        vstring_anchors: Vec::new(),
        gameplay_by_table_row: BTreeMap::new(),
        gameplay_by_vstring_id: BTreeMap::new(),
        by_source_sha256,
        static_ui_by_entry_id: BTreeMap::new(),
        startup_by_key,
    })
}

fn ruza_anchors_for_revision(data_revision: &str) -> Result<Vec<VStringAnchor>> {
    match data_revision {
        RUZA_SUPPORTED_REVISION => Ok(RUZA_ANCHORS_3219598
            .iter()
            .map(|(id, jp)| VStringAnchor {
                vstring_id: *id,
                expected_source_sha256: sha256_hex(jp.as_bytes()),
            })
            .collect()),
        other => Err(PatchError::Unsupported(format!(
            "unsupported Ruza-Lang data revision '{other}' (verified anchors exist only for '{RUZA_SUPPORTED_REVISION}')"
        ))),
    }
}

/// Parse Ruza-Lang `resources/builtin_<lang>.bin.gz`: gzipped `u32 count` followed by
/// `count` records of `(u16 key_len, utf8 key, u32 val_len, utf8 value)`.
pub fn parse_ruza_builtin_bin_gz(gz_bytes: &[u8]) -> Result<BTreeMap<String, SourceTextEntry>> {
    let raw = gunzip_capped(gz_bytes, "Ruza-Lang builtin.bin.gz")?;
    if raw.len() < 4 {
        return Err(PatchError::Format(
            "Ruza-Lang builtin.bin.gz payload truncated".into(),
        ));
    }
    let count = u32::from_le_bytes(raw[..4].try_into().unwrap()) as usize;
    let mut pos = 4usize;
    let mut out = BTreeMap::new();
    for _ in 0..count {
        if pos + 2 > raw.len() {
            return Err(PatchError::Format(
                "Ruza-Lang builtin.bin.gz truncated key length".into(),
            ));
        }
        let klen = u16::from_le_bytes(raw[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        if pos + klen + 4 > raw.len() {
            return Err(PatchError::Format(
                "Ruza-Lang builtin.bin.gz truncated key or value length".into(),
            ));
        }
        let key = std::str::from_utf8(&raw[pos..pos + klen])
            .map_err(|e| PatchError::Format(format!("Ruza-Lang builtin key UTF-8: {e}")))?
            .to_string();
        pos += klen;
        let vlen = u32::from_le_bytes(raw[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + vlen > raw.len() {
            return Err(PatchError::Format(
                "Ruza-Lang builtin.bin.gz truncated value".into(),
            ));
        }
        let val = std::str::from_utf8(&raw[pos..pos + vlen])
            .map_err(|e| PatchError::Format(format!("Ruza-Lang builtin value UTF-8: {e}")))?
            .to_string();
        pos += vlen;
        if !key.is_empty() && !val.is_empty() {
            out.insert(
                key,
                SourceTextEntry {
                    source_sha256: None,
                    text: val,
                },
            );
        }
    }
    if pos != raw.len() {
        return Err(PatchError::Format(format!(
            "Ruza-Lang builtin.bin.gz had {} trailing bytes",
            raw.len() - pos
        )));
    }
    Ok(out)
}

/// Parse `patches/full-<lang>-<rev>.json`, `patches/static-ui-<lang>-<rev>.json`, and optional
/// `resources/builtin_<lang>.bin.gz` from `notnedar/ruza-lang`.
pub fn parse_ruza_lang_files(
    full_json: &[u8],
    static_ui_json: &[u8],
    builtin_bin_gz: Option<&[u8]>,
    language: &str,
    data_revision: &str,
    upstream_ref: &str,
) -> Result<ExternalSourcePack> {
    if language != "en" && language != "id" {
        return Err(PatchError::Unsupported(format!(
            "Ruza-Lang supports 'en' and 'id', not '{language}'"
        )));
    }
    let vstring_anchors = ruza_anchors_for_revision(data_revision)?;

    let full_map: BTreeMap<String, serde_json::Value> = serde_json::from_slice(full_json)?;
    let mut gameplay_by_vstring_id = BTreeMap::new();
    for (k, v) in full_map {
        if k.starts_with('_') {
            continue;
        }
        let Ok(id) = k.parse::<u32>() else {
            continue;
        };
        if let Some(text) = v.as_str() {
            if !text.is_empty() {
                gameplay_by_vstring_id.insert(
                    id,
                    SourceTextEntry {
                        source_sha256: None,
                        text: text.to_string(),
                    },
                );
            }
        }
    }

    let ui_map: BTreeMap<String, serde_json::Value> = serde_json::from_slice(static_ui_json)?;
    let mut static_ui_by_entry_id = BTreeMap::new();
    for (k, v) in ui_map {
        if k.starts_with('_') {
            continue;
        }
        if let Some(text) = v.as_str() {
            if !text.is_empty() {
                static_ui_by_entry_id.insert(
                    k.to_ascii_uppercase(),
                    SourceTextEntry {
                        source_sha256: None,
                        text: text.to_string(),
                    },
                );
            }
        }
    }

    let startup_by_key = match builtin_bin_gz {
        Some(gz) => parse_ruza_builtin_bin_gz(gz)?,
        None => BTreeMap::new(),
    };

    let mut digest_parts: Vec<&[u8]> = vec![full_json, static_ui_json];
    if let Some(gz) = builtin_bin_gz {
        digest_parts.push(gz);
    }

    let desc = TranslationSourceId::RuzaLang.descriptor();
    ensure_non_empty(ExternalSourcePack {
        format: EXTERNAL_SOURCE_FORMAT.into(),
        schema: EXTERNAL_SOURCE_SCHEMA,
        provenance: SourceProvenance {
            source_id: desc.id.as_str().into(),
            display_name: desc.name.into(),
            language: language.into(),
            repo_url: desc.repo_url.into(),
            upstream_ref: upstream_ref.into(),
            synced_at_utc: Utc::now().to_rfc3339(),
            license: desc.license.into(),
            payload_sha256: combined_sha256(&digest_parts),
            notes: Some(format!(
                "Numeric VStringPool IDs (rev {data_revision}) guarded by 5 wide-span JP anchors at apply time"
            )),
        },
        vstring_anchors,
        gameplay_by_table_row: BTreeMap::new(),
        gameplay_by_vstring_id,
        by_source_sha256: BTreeMap::new(),
        static_ui_by_entry_id,
        startup_by_key,
    })
}
