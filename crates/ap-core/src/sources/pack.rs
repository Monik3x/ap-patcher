use crate::catalog::parse_language_pack_json;
use crate::catalog::CommunityLanguagePack;
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use crate::tx::write_atomic;
use crate::vstring::VStringPool;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

pub const EXTERNAL_SOURCE_FORMAT: &str = "ap-external-source-v1";
pub const EXTERNAL_SOURCE_SCHEMA: u32 = 1;

pub(crate) const KIBOTL_REPO_URL: &str = "https://github.com/KiboTL/text";
pub(crate) const PH1_ST_REPO_URL: &str = "https://github.com/ph1-st/ap-mod-launcher";
pub(crate) const KOWA_LSKI_REPO_URL: &str = "https://gitlab.com/kowa-lski/azur-en-patch";
pub(crate) const RUZA_LANG_REPO_URL: &str = "https://github.com/notnedar/ruza-lang";
pub(crate) const LANI27_REPO_URL: &str = "https://github.com/Lani27/azur-promilia-english-patch";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TranslationSourceId {
    Lani27,
    #[serde(rename = "kibotl")]
    KiboTl,
    #[serde(rename = "ph1-st")]
    Ph1St,
    #[serde(rename = "kowa-lski")]
    KowaLski,
    #[serde(rename = "ruza-lang")]
    RuzaLang,
}

impl TranslationSourceId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lani27 => "lani27",
            Self::KiboTl => "kibotl",
            Self::Ph1St => "ph1-st",
            Self::KowaLski => "kowa-lski",
            Self::RuzaLang => "ruza-lang",
        }
    }

    pub fn descriptor(self) -> &'static TranslationSourceDescriptor {
        KNOWN_TRANSLATION_SOURCES
            .iter()
            .find(|d| d.id == self)
            .expect("every TranslationSourceId has a descriptor")
    }

    pub fn default_language(self) -> &'static str {
        self.descriptor().default_language
    }

    pub fn supports_language(self, lang: &str) -> bool {
        self.descriptor().languages.contains(&lang)
    }
}

impl fmt::Display for TranslationSourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TranslationSourceId {
    type Err = PatchError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lani27" | "lani" | "cpdd" => Ok(Self::Lani27),
            "kibotl" | "kibo" => Ok(Self::KiboTl),
            "ph1-st" | "ph1" | "ap-mod-launcher" => Ok(Self::Ph1St),
            "kowa-lski" | "kowa" | "azur-en-patch" => Ok(Self::KowaLski),
            "ruza-lang" | "ruza" | "notnedar" => Ok(Self::RuzaLang),
            other => Err(PatchError::Unsupported(format!(
                "unknown translation source '{other}' (expected one of: lani27, kibotl, ph1-st, kowa-lski, ruza-lang)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TranslationSourceDescriptor {
    pub id: TranslationSourceId,
    pub name: &'static str,
    pub repo_url: &'static str,
    pub languages: &'static [&'static str],
    pub default_language: &'static str,
    pub license: &'static str,
    pub sync_method: &'static str,
    /// Upstream commit synced by default. `None` for Lani27, whose packs are verified against the
    /// SHA-256 digests in its own `channel.json` and `languages.json`.
    pub pinned_commit: Option<&'static str>,
    pub summary: &'static str,
    pub caveat: &'static str,
}

/// Single source of truth for selectable & syncable translation sources shared by CLI and GUI.
pub const KNOWN_TRANSLATION_SOURCES: &[TranslationSourceDescriptor] = &[
    TranslationSourceDescriptor {
        id: TranslationSourceId::Lani27,
        name: "Lani27 / CPDD (Canonical)",
        repo_url: LANI27_REPO_URL,
        languages: &["en", "de", "es", "fr", "id", "pt-BR"],
        default_language: "en",
        license: "Upstream community (NOASSERTION)",
        sync_method: "channel.json + languages.json (SHA-256 verified)",
        pinned_commit: None,
        summary: "Canonical base pack (72.2k entries, 89 graphics, 69 UI layouts, 28 mods, news) plus hosted DE/ES/FR/ID/PT-BR overlays.",
        caveat: "Required base zip (english-data.zip) supplies mapping.json and fallback rows for all other sources. Thai/Korean SDF font packs are not yet supported.",
    },
    TranslationSourceDescriptor {
        id: TranslationSourceId::KiboTl,
        name: "KiboTL",
        repo_url: KIBOTL_REPO_URL,
        languages: &["en", "ru"],
        default_language: "en",
        license: "Undeclared (check upstream)",
        sync_method: "Pinned GitHub commit zipball (official/ + translations/)",
        pinned_commit: Some("a65a9ed825b4c1ff6ce0751591214085e18fe967"),
        summary: "Broadest structured corpus (180k JP-source rows across table, static UI, and startup) with polished English and Russian.",
        caveat: "SDK strings fall back to base pack.",
    },
    TranslationSourceDescriptor {
        id: TranslationSourceId::Ph1St,
        name: "AP Mod Launcher (ph1-st)",
        repo_url: PH1_ST_REPO_URL,
        languages: &["en"],
        default_language: "en",
        license: "MIT",
        sync_method: "Pinned GitHub commit raw files (english/*.jsonl + ui/startup JSON)",
        pinned_commit: Some("c789971a371fca92c6b2e4a2ee9880c08fec5293"),
        summary: "Curated acedy/phist English corpus (74.1k gameplay + 3.6k static UI + 83 startup) with very clean tag/placeholder parity.",
        caveat: "Strictly subsumes wadorudu/i18n (byte-identical gameplay file). SDK strings fall back to base pack.",
    },
    TranslationSourceDescriptor {
        id: TranslationSourceId::KowaLski,
        name: "Azur EN Patch (kowa-lski)",
        repo_url: KOWA_LSKI_REPO_URL,
        languages: &["en"],
        default_language: "en",
        license: "AGPL-3.0",
        sync_method: "Pinned GitLab commit raw files (jp-en-db + 8 editorial override layers)",
        pinned_commit: Some("dbfdb22271c30a3a361802b2b8886cd0598418a7"),
        summary: "Editorially reviewed English corpus (76.8k unique exact-JP strings, 0 leftover kana) matched by exact Japanese SHA-256.",
        caveat: "Uses distinctive terminology (Starcall Art / Heavy Attack / Stardecree) and targets r3273853+ via exact source match.",
    },
    TranslationSourceDescriptor {
        id: TranslationSourceId::RuzaLang,
        name: "Ruza-Lang (notnedar)",
        repo_url: RUZA_LANG_REPO_URL,
        languages: &["en", "id"],
        default_language: "en",
        license: "MIT",
        sync_method: "Pinned GitHub commit raw patches (full-<lang>-3219598 + static-ui-<lang>-3219598)",
        pinned_commit: Some("70bd51c93d5963ad648b504d4dbd65d8b2aa5633"),
        summary: "Concise RPG English and Indonesian maps (76.2k VString IDs + 3.1k static UI, 0 leftover kana).",
        caveat: "Numeric VString IDs are guarded by 5 wide-span JP pool anchors and fail loudly if a future hotfix renumbers IDs.",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceProvenance {
    pub source_id: String,
    pub display_name: String,
    pub language: String,
    pub repo_url: String,
    pub upstream_ref: String,
    pub synced_at_utc: String,
    pub license: String,
    pub payload_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceTextEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VStringAnchor {
    pub vstring_id: u32,
    pub expected_source_sha256: String,
}

/// Normalized, self-contained external translation pack stored as `<source>-<lang>.source-pack.json.gz`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalSourcePack {
    pub format: String,
    pub schema: u32,
    pub provenance: SourceProvenance,
    #[serde(default)]
    pub vstring_anchors: Vec<VStringAnchor>,
    #[serde(default)]
    pub gameplay_by_table_row: BTreeMap<String, SourceTextEntry>,
    #[serde(default)]
    pub gameplay_by_vstring_id: BTreeMap<u32, SourceTextEntry>,
    #[serde(default)]
    pub by_source_sha256: BTreeMap<String, String>,
    #[serde(default)]
    pub static_ui_by_entry_id: BTreeMap<String, SourceTextEntry>,
    #[serde(default)]
    pub startup_by_key: BTreeMap<String, SourceTextEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalSourceSummary {
    pub source_id: String,
    pub display_name: String,
    pub language: String,
    pub upstream_ref: String,
    pub license: String,
    pub payload_sha256: String,
    pub gameplay_table_row_entries: usize,
    pub gameplay_vstring_entries: usize,
    pub source_sha_entries: usize,
    pub static_ui_entries: usize,
    pub startup_entries: usize,
    pub vstring_anchors: usize,
}

impl ExternalSourcePack {
    pub fn summary(&self) -> ExternalSourceSummary {
        ExternalSourceSummary {
            source_id: self.provenance.source_id.clone(),
            display_name: self.provenance.display_name.clone(),
            language: self.provenance.language.clone(),
            upstream_ref: self.provenance.upstream_ref.clone(),
            license: self.provenance.license.clone(),
            payload_sha256: self.provenance.payload_sha256.clone(),
            gameplay_table_row_entries: self.gameplay_by_table_row.len(),
            gameplay_vstring_entries: self.gameplay_by_vstring_id.len(),
            source_sha_entries: self.by_source_sha256.len(),
            static_ui_entries: self.static_ui_by_entry_id.len(),
            startup_entries: self.startup_by_key.len(),
            vstring_anchors: self.vstring_anchors.len(),
        }
    }

    pub fn total_mapped_entries(&self) -> usize {
        let gameplay = self
            .gameplay_by_table_row
            .len()
            .max(self.gameplay_by_vstring_id.len())
            .max(self.by_source_sha256.len());
        gameplay + self.static_ui_by_entry_id.len() + self.startup_by_key.len()
    }

    /// Verify all embedded `VStringPool` anchors before allowing unhashed numeric-ID lookups.
    /// Packs carrying unhashed (`source_sha256: None`) `gameplay_by_vstring_id` entries must
    /// supply at least one anchor.
    pub fn verify_vstring_anchors(&self, pool: &VStringPool) -> Result<()> {
        let has_unhashed_vstring_ids = self
            .gameplay_by_vstring_id
            .values()
            .any(|e| e.source_sha256.is_none());
        if has_unhashed_vstring_ids && self.vstring_anchors.is_empty() {
            return Err(PatchError::Unsupported(format!(
                "source '{}' contains unhashed numeric VString IDs without anchor guards; refuse to apply",
                self.provenance.source_id
            )));
        }
        for anchor in &self.vstring_anchors {
            let actual = pool.get(anchor.vstring_id).ok_or_else(|| {
                PatchError::Unsupported(format!(
                    "source '{}' numeric VString anchor {} is out of range for this game client (pool len={}); refuse to apply potentially shifted IDs",
                    self.provenance.source_id,
                    anchor.vstring_id,
                    pool.len()
                ))
            })?;
            let actual_sha = sha256_hex(actual.as_bytes());
            if actual_sha != anchor.expected_source_sha256 {
                return Err(PatchError::Unsupported(format!(
                    "source '{}' numeric VString anchor {} does not match live game text (expected sha {}, got {}); game update likely shifted VString IDs",
                    self.provenance.source_id,
                    anchor.vstring_id,
                    anchor.expected_source_sha256,
                    actual_sha
                )));
            }
        }
        Ok(())
    }
}

/// Unified overlay accepted by `CatalogIndex` and `PatchEngine`.
#[derive(Debug, Clone)]
pub enum TranslationOverlay {
    Community(CommunityLanguagePack),
    External(Arc<ExternalSourcePack>),
}

impl TranslationOverlay {
    pub fn language(&self) -> &str {
        match self {
            Self::Community(p) => &p.language,
            Self::External(p) => &p.provenance.language,
        }
    }

    pub fn source_id(&self) -> &str {
        match self {
            Self::Community(_) => TranslationSourceId::Lani27.as_str(),
            Self::External(p) => &p.provenance.source_id,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Self::Community(p) => {
                let name = p.language_name.as_deref().unwrap_or(&p.language);
                format!(
                    "Lani27 hosted overlay '{}' ({}, {} entries)",
                    name,
                    p.language,
                    p.entries.len()
                )
            }
            Self::External(p) => {
                let short_ref: String = p.provenance.upstream_ref.chars().take(12).collect();
                format!(
                    "{} [{}] @ {} ({} entries)",
                    p.provenance.display_name,
                    p.provenance.language,
                    short_ref,
                    p.total_mapped_entries()
                )
            }
        }
    }
}

/// Canonical filename for a synced pack for `(source, language)`.
pub fn default_source_pack_filename(source: TranslationSourceId, language: &str) -> String {
    match source {
        TranslationSourceId::Lani27 if language == "en" => "english-data.zip".to_string(),
        TranslationSourceId::Lani27 => format!("{language}.language-pack.json.gz"),
        other => format!("{}-{language}.source-pack.json.gz", other.as_str()),
    }
}

/// Resolve the sibling path alongside `base_zip` where synced packs are stored by default.
pub fn default_source_pack_path(
    base_zip: &Path,
    source: TranslationSourceId,
    language: &str,
) -> PathBuf {
    let dir = base_zip
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    dir.join(default_source_pack_filename(source, language))
}

pub fn write_external_source_pack_gz(pack: &ExternalSourcePack, dest: &Path) -> Result<String> {
    let json = serde_json::to_vec(pack)?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&json)?;
    let gz = encoder.finish()?;
    let digest = sha256_hex(&gz);
    write_atomic(dest, &gz)?;
    Ok(digest)
}

pub fn parse_external_source_pack_gz(gz_bytes: &[u8]) -> Result<ExternalSourcePack> {
    let mut decoder = GzDecoder::new(gz_bytes);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw)?;
    let pack: ExternalSourcePack = serde_json::from_slice(&raw)?;
    validate_external_pack(&pack)?;
    Ok(pack)
}

fn validate_external_pack(pack: &ExternalSourcePack) -> Result<()> {
    if pack.format != EXTERNAL_SOURCE_FORMAT {
        return Err(PatchError::Unsupported(format!(
            "unexpected external source pack format '{}'",
            pack.format
        )));
    }
    if pack.schema != EXTERNAL_SOURCE_SCHEMA {
        return Err(PatchError::Unsupported(format!(
            "unsupported external source pack schema {}",
            pack.schema
        )));
    }
    Ok(())
}

/// Auto-detect and parse either a Lani27 `CommunityLanguagePack` or an `ExternalSourcePack` from gzip bytes
/// in a single decompression pass.
pub fn parse_overlay_gz(gz_bytes: &[u8]) -> Result<TranslationOverlay> {
    let mut decoder = GzDecoder::new(gz_bytes);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw)?;

    #[derive(Deserialize)]
    struct FormatProbe {
        #[serde(default)]
        format: Option<String>,
    }
    let probe: FormatProbe = serde_json::from_slice(&raw)?;
    if probe.format.as_deref() == Some(EXTERNAL_SOURCE_FORMAT) {
        let pack: ExternalSourcePack = serde_json::from_slice(&raw)?;
        validate_external_pack(&pack)?;
        Ok(TranslationOverlay::External(Arc::new(pack)))
    } else {
        let pack = parse_language_pack_json(&raw)?;
        Ok(TranslationOverlay::Community(pack))
    }
}

pub fn load_overlay_file(path: &Path) -> Result<TranslationOverlay> {
    let bytes = fs::read(path)?;
    parse_overlay_gz(&bytes)
}
