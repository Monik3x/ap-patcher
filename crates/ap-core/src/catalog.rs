use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use crate::sources::pack::{
    ExternalSourcePack, SourceTextEntry, TranslationOverlay, TranslationSourceId,
};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Single source of truth for optional declarative mod features shared by CLI and GUI.
pub const KNOWN_MOD_FEATURES: &[(&str, &str)] = &[
    ("no_camera_fade", "Disable Character Fade on Close Camera"),
    ("disable_motion_blur", "Disable Motion Blur"),
    ("disable_radial_blur", "Disable Radial Blur"),
    ("disable_shared_camera_shake", "Disable Shared Camera Shake"),
    ("disable_camera_smoothing", "Disable Camera Smoothing"),
    ("hide_hud_uid", "Hide On-Screen HUD UID"),
];

/// Canonical default patcher state directory for a given game installation root.
pub fn default_state_dir(game_root: &Path) -> PathBuf {
    game_root.join(".ap-patcher-state")
}

/// Canonical Unity `LocalLow` user cache directory used by Azur Promilia JP PC for both
/// `Library` + `HTTPCache/<HEX>` and `CodeRes/HybridCLR/HotfixDlls`.
pub fn default_user_game_cache_dir() -> Result<PathBuf> {
    let profile = std::env::var_os("USERPROFILE").ok_or_else(|| {
        PatchError::MissingContent(
            "Windows USERPROFILE is unavailable; pass an explicit user cache directory".into(),
        )
    })?;
    Ok(PathBuf::from(profile)
        .join("AppData")
        .join("LocalLow")
        .join("YostarJP")
        .join("AzurPromiliaJP"))
}

/// Capabilities implemented and contract-verified by this clean-room engine.
pub const SUPPORTED_CAPABILITIES: &[&str] = &[
    "builtin",
    "community-language-v1",
    "community-text-growth-v1",
    "hosted-language-updates-v1",
    "declarative-mapping-v1",
    "declarative-static-ui-locations-v1",
    "gameplay-label-wrap-v1",
    "gameplay-positioned-text-flow-v1",
    "gameplay-ruby-inline-v1",
    "mmap-jp-v1",
    "source-context-sha256",
    "unity-startup-sdk-v1",
    "unity-packed-static-ui-v1",
    "unity-packed-csv-jp-v1",
    "unity-ui-layout-v1",
    "unity-ui-layout-sizing-v1",
    "unity-ui-layout-fixed-height-v1",
    "unity-ui-text-flow-v1",
    "unity-duel-card-tag-bounds-v1",
    "unity-duel-tag-stacking-v1",
    "unity-graphics-bc3-v1",
    "unity-reviewed-artwork-v2",
    "unity-relocated-artwork-v1",
    "optional-local-mods-v1",
    "motion-comfort-mods-v1",
    "photo-camera-fade-v1",
    "camera-distance-fade-v1",
    "camera-npc-mount-pitch-v1",
    "camera-smoothing-mod-v1",
    "hud-uid-visibility-v1",
    "hud-uid-runtime-opacity-v1",
    "reviewed-full-text-camera-v1",
    "public-news-http-cache-v1",
];

pub const ENGINE_VERSION: u32 = 1;

pub fn check_capabilities(required: &[String], minimum_engine: u32) -> Result<()> {
    if minimum_engine > ENGINE_VERSION {
        return Err(PatchError::Unsupported(format!(
            "requires engine >= {minimum_engine}, current is {ENGINE_VERSION}"
        )));
    }
    let supported: HashSet<&str> = SUPPORTED_CAPABILITIES.iter().copied().collect();
    let missing: Vec<&str> = required
        .iter()
        .map(String::as_str)
        .filter(|cap| !supported.contains(cap))
        .collect();
    if !missing.is_empty() {
        return Err(PatchError::Unsupported(format!(
            "missing required capabilities: {}",
            missing.join(", ")
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// english.catalog.json.gz
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslationCatalog {
    pub schema: u32,
    pub language: String,
    pub source_locale: String,
    #[serde(default)]
    pub policy: String,
    #[serde(default = "default_engine")]
    pub minimum_engine: u32,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    pub entries: Vec<CatalogEntry>,
    #[serde(default)]
    pub graphics: Vec<GraphicPatch>,
    #[serde(default)]
    pub metadata: Option<CatalogMetadata>,
    #[serde(default)]
    pub normalization: Option<serde_json::Value>,
}

fn default_engine() -> u32 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub table: String,
    pub key: String,
    pub source_sha256: String,
    pub en: String,
    #[serde(default)]
    pub display_en: Option<String>,
}

impl CatalogEntry {
    pub fn effective_text(&self) -> &str {
        self.display_en.as_deref().unwrap_or(self.en.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogMetadata {
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub japanese_rows: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphicPatch {
    pub asset: String,
    #[serde(default = "default_package")]
    pub package: String,
    pub path_id: i64,
    pub width: u32,
    pub height: u32,
    pub source_sha256: String,
    pub source_data_sha256: String,
    #[serde(default)]
    pub data_hex: String,
    #[serde(default)]
    pub reviewed: Option<ReviewedArtworkSpec>,
    #[serde(default)]
    pub bindings: Vec<BindingRef>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReviewedArtworkSpec {
    #[serde(default)]
    pub encoded_sha256: String,
    #[serde(default)]
    pub texture_format: Option<i32>,
    #[serde(default)]
    pub root_path_id: Option<i64>,
    #[serde(default)]
    pub root_class: Option<i32>,
    #[serde(default)]
    pub root_sha256: Option<String>,
    #[serde(default)]
    pub patches: Vec<TextureUnitPatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextureUnitPatch {
    /// Starting unit index (`byte_offset = first * unit_bytes`: 4 for RGBA32, 8 for BC1, 16 for BC3).
    pub first: usize,
    pub data_hex: String,
}

/// Return `(unit_bytes, total_units)` for a Unity `TextureFormat` (4=RGBA32, 10=DXT1/BC1, 12=DXT5/BC3).
pub fn texture_format_geometry(
    texture_format: i32,
    width: u32,
    height: u32,
) -> Result<(usize, usize)> {
    match texture_format {
        4 => Ok((4, (width as usize) * (height as usize))),
        10 => Ok((
            8,
            (width as usize).div_ceil(4) * (height as usize).div_ceil(4),
        )),
        12 => Ok((
            16,
            (width as usize).div_ceil(4) * (height as usize).div_ceil(4),
        )),
        other => Err(PatchError::Unsupported(format!(
            "unsupported graphic texture_format {other}"
        ))),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BindingRef {
    pub table: String,
    pub key: String,
    pub en: String,
}

fn default_package() -> String {
    "default_package".to_string()
}

// ---------------------------------------------------------------------------
// mapping.json
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatchMapping {
    pub schema: u32,
    pub revision: String,
    pub layouts: BTreeMap<String, String>,
    pub pool_asset: String,
    pub table_asset: String,
    pub pool_self_id: u32,
    #[serde(default)]
    pub static_ui_prefixes: Vec<String>,
    #[serde(default)]
    pub packed_csv_assets: Vec<PackedCsvAsset>,
    #[serde(default)]
    pub ui_layouts: Vec<UiLayoutPatch>,
    #[serde(default)]
    pub optional_mods: Vec<OptionalModPatch>,
    #[serde(default)]
    pub full_text_camera: Option<FullTextCameraSpec>,
    #[serde(default)]
    pub profiles: Vec<BinaryProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedCsvAsset {
    pub asset: String,
    pub package: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiLayoutPatch {
    pub asset: String,
    #[serde(default = "default_package")]
    pub package: String,
    #[serde(default)]
    pub bindings: Vec<BindingRef>,
    pub objects: Vec<UnityObjectPatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptionalModPatch {
    pub feature: String,
    pub asset: String,
    #[serde(default = "default_package")]
    pub package: String,
    #[serde(default)]
    pub scope: Option<String>,
    pub objects: Vec<UnityObjectPatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnityObjectPatch {
    pub class_id: i32,
    pub path_id: i64,
    pub source_sha256: String,
    pub fields: Vec<TypedFieldEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypedFieldEdit {
    pub path: String,
    pub kind: FieldKind,
    pub before: serde_json::Value,
    pub after: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldKind {
    Bool,
    Int,
    Float,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FullTextCameraSpec {
    pub schema: u32,
    pub package: String,
    pub assets: Vec<String>,
    pub native_sha256: String,
    pub script_id: String,
    pub component_sha256: Vec<String>,
    pub event: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryProfile {
    pub assembly_sha256: String,
    pub dispatch: [u32; 3],
    pub codec_field_references: [u32; 2],
    pub bundle_key_literal: u32,
    pub prefs_key_reference: u32,
}

// ---------------------------------------------------------------------------
// news.catalog.json
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewsCatalog {
    pub schema: u32,
    pub articles: Vec<NewsArticle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewsArticle {
    pub url: String,
    pub source_sha256: String,
    pub source_size: usize,
    pub replacements: Vec<NewsReplacement>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewsReplacement {
    pub start: usize,
    pub end: usize,
    pub sha256: String,
    pub en: String,
}

// ---------------------------------------------------------------------------
// Community language pack overlay (.language-pack.json.gz)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunityLanguagePack {
    #[serde(default = "default_engine")]
    pub schema: u32,
    pub language: String,
    #[serde(default)]
    pub language_name: Option<String>,
    #[serde(default)]
    pub entries: Vec<CommunityPackEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunityPackEntry {
    pub table: String,
    pub key: String,
    pub source_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_sha256: Option<String>,
    #[serde(alias = "target", alias = "text", alias = "en")]
    pub text: String,
}

// ---------------------------------------------------------------------------
// Indexed catalog & loading helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CatalogIndex {
    pub language: String,
    pub source_id: String,
    by_table_key: HashMap<(String, String), (String, String)>,
    counts_by_table: BTreeMap<String, usize>,
    external: Option<Arc<ExternalSourcePack>>,
    /// Effective gameplay text observed during `patch_gameplay_tables` for bound `ctx_key`s
    /// (`Some(text)` if all referencing rows resolved to `text`, `None` if split or unmatched).
    resolved_gameplay_bindings: HashMap<String, Option<String>>,
}

fn match_source_entry<'a>(entry: &'a SourceTextEntry, source_sha256: &str) -> Option<&'a str> {
    match &entry.source_sha256 {
        Some(expected) if expected != source_sha256 => None,
        _ => Some(entry.text.as_str()),
    }
}

/// Lookups compare against `sha256_hex`, so any other spelling of a digest could never match.
fn is_sha256_hex(digest: &str) -> bool {
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl CatalogIndex {
    pub fn build(
        catalog: &TranslationCatalog,
        overlay: Option<&CommunityLanguagePack>,
    ) -> Result<Self> {
        let wrapped = overlay.cloned().map(TranslationOverlay::Community);
        Self::build_with_overlay(catalog, wrapped.as_ref())
    }

    pub fn build_with_overlay(
        catalog: &TranslationCatalog,
        overlay: Option<&TranslationOverlay>,
    ) -> Result<Self> {
        check_capabilities(&catalog.required_capabilities, catalog.minimum_engine)?;
        let mut by_table_key = HashMap::with_capacity(catalog.entries.len());
        let mut counts_by_table: BTreeMap<String, usize> = BTreeMap::new();

        for entry in &catalog.entries {
            if !is_sha256_hex(&entry.source_sha256) {
                return Err(PatchError::Catalog(format!(
                    "source_sha256 for {}/{} is not 64 lowercase hex digits",
                    entry.table, entry.key
                )));
            }
            let k = (entry.table.clone(), entry.key.clone());
            if by_table_key
                .insert(
                    k,
                    (
                        entry.source_sha256.clone(),
                        entry.effective_text().to_string(),
                    ),
                )
                .is_some()
            {
                return Err(PatchError::Catalog(format!(
                    "duplicate catalog entry for {}/{}",
                    entry.table, entry.key
                )));
            }
            *counts_by_table.entry(entry.table.clone()).or_insert(0) += 1;
        }

        let mut language = catalog.language.clone();
        let mut source_id = TranslationSourceId::Lani27.as_str().to_string();
        let mut external = None;

        match overlay {
            Some(TranslationOverlay::Community(pack)) => {
                language = pack.language.clone();
                let english_references: HashMap<_, _> = catalog
                    .entries
                    .iter()
                    .map(|entry| ((entry.table.as_str(), entry.key.as_str()), &entry.en))
                    .collect();
                for item in &pack.entries {
                    if item.text.is_empty() {
                        continue;
                    }
                    if let Some((expected_src_sha, target)) =
                        by_table_key.get_mut(&(item.table.clone(), item.key.clone()))
                    {
                        let reference_matches =
                            item.reference_sha256.as_deref().is_none_or(|sha| {
                                english_references
                                    .get(&(item.table.as_str(), item.key.as_str()))
                                    .is_some_and(|english| sha256_hex(english.as_bytes()) == sha)
                            });
                        if *expected_src_sha == item.source_sha256 && reference_matches {
                            *target = item.text.clone();
                        }
                    }
                }
            }
            Some(TranslationOverlay::External(pack)) => {
                language = pack.provenance.language.clone();
                source_id = pack.provenance.source_id.clone();
                external = Some(Arc::clone(pack));
            }
            None => {}
        }

        Ok(Self {
            language,
            source_id,
            by_table_key,
            counts_by_table,
            external,
            resolved_gameplay_bindings: HashMap::new(),
        })
    }

    pub fn set_resolved_gameplay_bindings(&mut self, resolved: HashMap<String, Option<String>>) {
        self.resolved_gameplay_bindings = resolved;
    }

    pub fn has_external_overlay(&self) -> bool {
        self.external.is_some()
    }

    pub fn external_pack(&self) -> Option<&ExternalSourcePack> {
        self.external.as_deref()
    }

    pub fn lookup(&self, table: &str, key: &str, source_sha256: &str) -> Option<&str> {
        let (expected_sha, text) = self
            .by_table_key
            .get(&(table.to_string(), key.to_string()))?;
        if expected_sha == source_sha256 {
            Some(text.as_str())
        } else {
            None
        }
    }

    pub fn lookup_gameplay_row(
        &self,
        table_name: &str,
        row_key: &str,
        source_sha256: &str,
    ) -> Option<&str> {
        let ext = self.external.as_ref()?;
        if ext.gameplay_by_table_row.is_empty() {
            return None;
        }
        let key = format!("{table_name}:{row_key}");
        ext.gameplay_by_table_row
            .get(&key)
            .and_then(|entry| match_source_entry(entry, source_sha256))
    }

    pub fn lookup_gameplay(
        &self,
        ctx_key: &str,
        vstring_id: u32,
        source_sha256: &str,
    ) -> Option<&str> {
        if let Some(ext) = &self.external {
            if let Some(entry) = ext.gameplay_by_vstring_id.get(&vstring_id) {
                if let Some(text) = match_source_entry(entry, source_sha256) {
                    return Some(text);
                }
            }
            if let Some(text) = ext.by_source_sha256.get(source_sha256) {
                return Some(text.as_str());
            }
        }
        self.lookup("gameplay", ctx_key, source_sha256)
    }

    pub fn lookup_static_ui(
        &self,
        namespace: Option<&str>,
        entry_id: &str,
        source_sha256: &str,
    ) -> Option<&str> {
        if let Some(ext) = &self.external {
            if !ext.static_ui_by_entry_id.is_empty() {
                if let Some(entry) = ext
                    .static_ui_by_entry_id
                    .get(&entry_id.to_ascii_uppercase())
                {
                    if let Some(text) = match_source_entry(entry, source_sha256) {
                        return Some(text);
                    }
                }
            }
            if let Some(text) = ext.by_source_sha256.get(source_sha256) {
                return Some(text.as_str());
            }
        }
        let ns = namespace?;
        self.lookup("static_ui", &format!("{ns}:{entry_id}"), source_sha256)
    }

    pub fn lookup_startup(&self, key: &str, source_sha256: &str) -> Option<&str> {
        if let Some(ext) = &self.external {
            if let Some(entry) = ext.startup_by_key.get(key) {
                if let Some(text) = match_source_entry(entry, source_sha256) {
                    return Some(text);
                }
            }
            if let Some(text) = ext.by_source_sha256.get(source_sha256) {
                return Some(text.as_str());
            }
        }
        self.lookup("startup", key, source_sha256)
    }

    pub fn lookup_sdk(&self, key: &str, source_sha256: &str) -> Option<&str> {
        self.lookup("sdk", key, source_sha256)
    }

    pub(crate) fn static_ui_namespaces(&self) -> HashSet<&str> {
        self.by_table_key
            .keys()
            .filter(|(table, _)| table == "static_ui")
            .filter_map(|(_, key)| key.split_once(':').map(|(namespace, _)| namespace))
            .collect()
    }

    /// Verify that all `BindingRef` entries match the active catalog's target text (used to guard
    /// layout tweaks and artwork replacements against drifted/overridden translations).
    pub fn bindings_match(&self, bindings: &[BindingRef]) -> bool {
        bindings.iter().all(|b| {
            let Some((expected_src_sha, base_text)) =
                self.by_table_key.get(&(b.table.clone(), b.key.clone()))
            else {
                return false;
            };
            let Some(ext) = &self.external else {
                return base_text == &b.en;
            };
            match b.table.as_str() {
                "static_ui" => b
                    .key
                    .split_once(':')
                    .and_then(|(ns, entry_id)| {
                        self.lookup_static_ui(Some(ns), entry_id, expected_src_sha)
                    })
                    .is_some_and(|text| text == b.en),
                "startup" => self
                    .lookup_startup(&b.key, expected_src_sha)
                    .is_some_and(|text| text == b.en),
                "sdk" => self
                    .lookup_sdk(&b.key, expected_src_sha)
                    .is_some_and(|text| text == b.en),
                "gameplay" => {
                    if let Some(resolved) = self.resolved_gameplay_bindings.get(&b.key) {
                        resolved.as_deref() == Some(b.en.as_str())
                    } else if !ext.gameplay_by_table_row.is_empty()
                        || !ext.gameplay_by_vstring_id.is_empty()
                    {
                        false
                    } else {
                        ext.by_source_sha256
                            .get(expected_src_sha)
                            .map(String::as_str)
                            .unwrap_or(base_text.as_str())
                            == b.en
                    }
                }
                _ => base_text == &b.en,
            }
        })
    }

    pub fn total_entries(&self) -> usize {
        self.by_table_key.len()
    }

    pub fn counts_by_table(&self) -> &BTreeMap<String, usize> {
        &self.counts_by_table
    }
}

/// Largest decompressed payload accepted from one gzip stream or zip member of a data or source
/// pack. Declared and compressed sizes are untrusted, so reads stop here instead.
pub const MAX_DECOMPRESSED_BYTES: u64 = 256 << 20;

/// Read `reader` to the end, failing once it yields more than `MAX_DECOMPRESSED_BYTES`.
pub(crate) fn read_capped(reader: impl Read, what: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    reader
        .take(MAX_DECOMPRESSED_BYTES + 1)
        .read_to_end(&mut out)?;
    if out.len() as u64 > MAX_DECOMPRESSED_BYTES {
        return Err(PatchError::Format(format!(
            "{what} decompresses past the {} MiB limit",
            MAX_DECOMPRESSED_BYTES >> 20
        )));
    }
    Ok(out)
}

pub(crate) fn gunzip_capped(gz_bytes: &[u8], what: &str) -> Result<Vec<u8>> {
    read_capped(GzDecoder::new(gz_bytes), what)
}

pub fn parse_catalog_gz(gz_bytes: &[u8]) -> Result<TranslationCatalog> {
    let raw = gunzip_capped(gz_bytes, "translation catalog")?;
    let catalog: TranslationCatalog = serde_json::from_slice(&raw)?;
    if catalog.schema != 1 {
        return Err(PatchError::Unsupported(format!(
            "unsupported catalog schema {}",
            catalog.schema
        )));
    }
    Ok(catalog)
}

pub fn parse_mapping(bytes: &[u8]) -> Result<PatchMapping> {
    let mapping: PatchMapping = serde_json::from_slice(bytes)?;
    if mapping.schema != 1 {
        return Err(PatchError::Unsupported(format!(
            "unsupported mapping schema {}",
            mapping.schema
        )));
    }
    Ok(mapping)
}

pub fn parse_news_catalog(bytes: &[u8]) -> Result<NewsCatalog> {
    let news: NewsCatalog = serde_json::from_slice(bytes)?;
    if news.schema != 1 {
        return Err(PatchError::Unsupported(format!(
            "unsupported news catalog schema {}",
            news.schema
        )));
    }
    Ok(news)
}

pub(crate) fn parse_language_pack_json(raw: &[u8]) -> Result<CommunityLanguagePack> {
    let pack: CommunityLanguagePack = serde_json::from_slice(raw)?;
    if pack.schema != 1 {
        return Err(PatchError::Unsupported(format!(
            "community language pack schema {} (e.g. embedded SDF fonts for Thai/Korean) is not yet supported",
            pack.schema
        )));
    }
    Ok(pack)
}

pub fn parse_language_pack_gz(gz_bytes: &[u8]) -> Result<CommunityLanguagePack> {
    let raw = gunzip_capped(gz_bytes, "community language pack")?;
    parse_language_pack_json(&raw)
}

/// Summary of verifying a downloaded data pack (pack-level verification only, separate from installation checks).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataPackSummary {
    pub language: String,
    pub revision: String,
    pub total_entries: usize,
    pub entries_by_table: BTreeMap<String, usize>,
    pub graphics_count: usize,
    pub ui_layouts_count: usize,
    pub optional_mods_count: usize,
    pub optional_mod_features: Vec<String>,
    pub news_articles_count: usize,
    pub profiles_count: usize,
    pub pack_capabilities_declared: bool,
}

impl DataPackSummary {
    pub fn from_parts(
        catalog: &TranslationCatalog,
        mapping: &PatchMapping,
        news: Option<&NewsCatalog>,
    ) -> Result<Self> {
        let index = CatalogIndex::build(catalog, None)?;
        let mut features: Vec<String> = mapping
            .optional_mods
            .iter()
            .map(|m| m.feature.clone())
            .collect();
        features.sort();
        features.dedup();

        for g in &catalog.graphics {
            if !g.data_hex.is_empty() {
                let (unit_bytes, total_units) = texture_format_geometry(12, g.width, g.height)?;
                let expected_bc3_bytes = total_units * unit_bytes;
                if g.data_hex.len() != expected_bc3_bytes * 2 {
                    return Err(PatchError::Catalog(format!(
                        "graphic {} BC3 data_hex length {} does not match {}x{} ({} bytes)",
                        g.asset,
                        g.data_hex.len(),
                        g.width,
                        g.height,
                        expected_bc3_bytes
                    )));
                }
            } else if let Some(rev) = &g.reviewed {
                if rev.patches.is_empty() {
                    return Err(PatchError::Catalog(format!(
                        "graphic {} has neither data_hex nor reviewed.patches",
                        g.asset
                    )));
                }
                let tf = rev.texture_format.unwrap_or(12);
                let (unit_bytes, total_units) = texture_format_geometry(tf, g.width, g.height)?;
                for p in &rev.patches {
                    if p.data_hex.len() % (unit_bytes * 2) != 0 {
                        return Err(PatchError::Catalog(format!(
                            "graphic {} (fmt={tf}) patch at unit {} is not a multiple of {unit_bytes}-byte units",
                            g.asset, p.first
                        )));
                    }
                    let unit_cnt = p.data_hex.len() / (unit_bytes * 2);
                    if p.first + unit_cnt > total_units {
                        return Err(PatchError::Catalog(format!(
                            "graphic {} patch units {}..{} exceed texture unit count {}",
                            g.asset,
                            p.first,
                            p.first + unit_cnt,
                            total_units
                        )));
                    }
                }
            } else {
                return Err(PatchError::Catalog(format!(
                    "graphic {} has empty data_hex and no reviewed patches",
                    g.asset
                )));
            }
        }

        Ok(Self {
            language: catalog.language.clone(),
            revision: mapping.revision.clone(),
            total_entries: index.total_entries(),
            entries_by_table: index.counts_by_table().clone(),
            graphics_count: catalog.graphics.len(),
            ui_layouts_count: mapping.ui_layouts.len(),
            optional_mods_count: mapping.optional_mods.len(),
            optional_mod_features: features,
            news_articles_count: news.map(|n| n.articles.len()).unwrap_or(0),
            profiles_count: mapping.profiles.len(),
            pack_capabilities_declared: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_capabilities_accepts_base_pack_capabilities_and_rejects_unknown() {
        check_capabilities(
            &[
                "gameplay-label-wrap-v1".into(),
                "gameplay-positioned-text-flow-v1".into(),
                "gameplay-ruby-inline-v1".into(),
                "unity-duel-card-tag-bounds-v1".into(),
                "unity-duel-tag-stacking-v1".into(),
            ],
            ENGINE_VERSION,
        )
        .expect("supported capabilities should pass");

        let err = check_capabilities(&["future-unknown-cap-v1".into()], ENGINE_VERSION)
            .expect_err("unknown capability must fail");
        assert!(err.to_string().contains("future-unknown-cap-v1"));

        assert!(check_capabilities(&[], ENGINE_VERSION + 1).is_err());
    }

    #[test]
    fn catalog_index_prefers_display_en_for_ruby_and_positioned_text_and_keeps_en_reference() {
        let src_sha = sha256_hex(b"jp-source");
        let en_ruby = "Previous <ruby=Hawkgal>Hawk Lord</ruby>!";
        let display_ruby = "Previous Hawk Lord (Hawkgal)!";
        let en_pos = "No.<pos=5em>Name";
        let display_pos = "No. — Name";

        let catalog = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: String::new(),
            minimum_engine: ENGINE_VERSION,
            required_capabilities: vec![
                "gameplay-positioned-text-flow-v1".into(),
                "gameplay-ruby-inline-v1".into(),
            ],
            entries: vec![
                CatalogEntry {
                    table: "gameplay".into(),
                    key: "ruby_key".into(),
                    source_sha256: src_sha.clone(),
                    en: en_ruby.into(),
                    display_en: Some(display_ruby.into()),
                },
                CatalogEntry {
                    table: "gameplay".into(),
                    key: "pos_key".into(),
                    source_sha256: src_sha.clone(),
                    en: en_pos.into(),
                    display_en: Some(display_pos.into()),
                },
            ],
            graphics: Vec::new(),
            metadata: None,
            normalization: None,
        };

        let en_index = CatalogIndex::build(&catalog, None).expect("build EN index");
        assert_eq!(
            en_index.lookup("gameplay", "ruby_key", &src_sha),
            Some(display_ruby)
        );
        assert_eq!(
            en_index.lookup("gameplay", "pos_key", &src_sha),
            Some(display_pos)
        );

        // Community overlay reference_sha256 hashes clean `en`, not `display_en`.
        let overlay = CommunityLanguagePack {
            schema: 1,
            language: "es".into(),
            language_name: Some("Español".into()),
            entries: vec![CommunityPackEntry {
                table: "gameplay".into(),
                key: "ruby_key".into(),
                source_sha256: src_sha.clone(),
                reference_sha256: Some(sha256_hex(en_ruby.as_bytes())),
                text: "Anterior Señor Halcón (Hawkgal)!".into(),
            }],
        };
        let es_index = CatalogIndex::build(&catalog, Some(&overlay)).expect("build ES index");
        assert_eq!(
            es_index.lookup("gameplay", "ruby_key", &src_sha),
            Some("Anterior Señor Halcón (Hawkgal)!")
        );
        assert_eq!(
            es_index.lookup("gameplay", "pos_key", &src_sha),
            Some(display_pos)
        );
    }
}
