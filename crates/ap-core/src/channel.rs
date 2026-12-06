use crate::catalog::{
    check_capabilities, parse_catalog_gz, parse_language_pack_gz, parse_mapping,
    parse_news_catalog, read_capped, CommunityLanguagePack, NewsCatalog, PatchMapping,
    TranslationCatalog,
};
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use crate::tx::write_atomic;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::Path;
use std::time::Duration;
use zip::ZipArchive;

pub const DEFAULT_CHANNEL_URL: &str =
    "https://raw.githubusercontent.com/Lani27/azur-promilia-english-patch/main/channel.json";
pub const DEFAULT_LANGUAGES_URL: &str =
    "https://raw.githubusercontent.com/Lani27/azur-promilia-english-patch/main/languages.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelManifest {
    pub schema: u32,
    pub sequence: u64,
    pub state: String,
    pub minimum_patcher: String,
    pub latest_patcher: String,
    pub minimum_engine: u32,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
    pub patcher_url: String,
    #[serde(default)]
    pub reason: Option<String>,
    pub data: ChannelDataSpec,
    #[serde(default)]
    pub game_content: Option<GameContentSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelDataSpec {
    pub version: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub files: BTreeMap<String, FileDigest>,
    #[serde(default)]
    pub news: Option<FileDigest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDigest {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GameContentSpec {
    pub schema: u32,
    pub launcher_version: String,
    pub packages: BTreeMap<String, u64>,
    pub verified_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanguagesManifest {
    pub schema: u32,
    pub sequence: u64,
    pub languages: BTreeMap<String, HostedLanguageSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostedLanguageSpec {
    pub name: String,
    pub version: String,
    pub revision: u64,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub minimum_engine: u32,
    pub minimum_patcher: String,
    #[serde(default)]
    pub required_capabilities: Vec<String>,
}

/// Verified in-memory data pack loaded from `english-data.zip`.
#[derive(Debug, Clone)]
pub struct LoadedDataPack {
    pub catalog: TranslationCatalog,
    pub mapping: PatchMapping,
    pub news: Option<NewsCatalog>,
    pub zip_sha256: String,
    pub catalog_gz_sha256: String,
    pub mapping_sha256: String,
    pub news_sha256: Option<String>,
}

pub fn build_http_agent() -> Result<ureq::Agent> {
    let tls = native_tls::TlsConnector::new()
        .map_err(|e| PatchError::Network(format!("TLS init failed: {e}")))?;
    Ok(ureq::AgentBuilder::new()
        .tls_connector(std::sync::Arc::new(tls))
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(60))
        .user_agent(concat!("ap-patcher/", env!("CARGO_PKG_VERSION")))
        .build())
}

pub(crate) fn http_get_with_agent(
    agent: &ureq::Agent,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| PatchError::Network(format!("GET {url}: {e}")))?;
    read_response_capped(resp, url, max_bytes)
}

fn read_response_capped(resp: ureq::Response, url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let mut reader = resp.into_reader().take((max_bytes + 1) as u64);
    let mut out = Vec::new();
    reader.read_to_end(&mut out)?;
    if out.len() > max_bytes {
        return Err(PatchError::Network(format!(
            "GET {url} exceeded limit of {max_bytes} bytes"
        )));
    }
    Ok(out)
}

pub(crate) fn http_get_bytes(url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let agent = build_http_agent()?;
    http_get_with_agent(&agent, url, max_bytes)
}

pub fn fetch_channel(url: &str) -> Result<ChannelManifest> {
    let bytes = http_get_bytes(url, 2 * 1024 * 1024)?;
    let manifest: ChannelManifest = serde_json::from_slice(&bytes)?;
    check_capabilities(&manifest.required_capabilities, manifest.minimum_engine)?;
    Ok(manifest)
}

pub fn fetch_languages(url: &str) -> Result<LanguagesManifest> {
    let bytes = http_get_bytes(url, 2 * 1024 * 1024)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn load_channel_file(path: &Path) -> Result<ChannelManifest> {
    let bytes = fs::read(path)?;
    let manifest: ChannelManifest = serde_json::from_slice(&bytes)?;
    check_capabilities(&manifest.required_capabilities, manifest.minimum_engine)?;
    Ok(manifest)
}

pub fn load_languages_file(path: &Path) -> Result<LanguagesManifest> {
    let bytes = fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Download `english-data.zip` from `channel.data.url` into `dest_zip` and verify size + SHA-256.
pub fn download_data_pack(channel: &ChannelManifest, dest_zip: &Path) -> Result<LoadedDataPack> {
    let max_size = (channel.data.size as usize).max(64 * 1024 * 1024);
    let bytes = http_get_bytes(&channel.data.url, max_size)?;
    verify_digest(
        "english-data.zip",
        &bytes,
        channel.data.size,
        &channel.data.sha256,
    )?;
    write_atomic(dest_zip, &bytes)?;
    load_data_pack_bytes(&bytes, Some(&channel.data))
}

/// Download a hosted community language overlay from `languages.json` into `dest_gz`, verifying
/// capabilities, exact byte size, SHA-256, and gzip JSON schema before writing atomically.
pub fn download_hosted_language(
    spec: &HostedLanguageSpec,
    dest_gz: &Path,
) -> Result<CommunityLanguagePack> {
    check_capabilities(&spec.required_capabilities, spec.minimum_engine)?;
    let max_size = (spec.size as usize).max(32 * 1024 * 1024);
    let bytes = http_get_bytes(&spec.url, max_size)?;
    verify_digest(&spec.name, &bytes, spec.size, &spec.sha256)?;
    let pack = parse_language_pack_gz(&bytes)?;
    write_atomic(dest_gz, &bytes)?;
    Ok(pack)
}

/// Load and verify `english-data.zip` from disk, optionally checking against `ChannelDataSpec`.
pub fn load_data_pack_file(
    zip_path: &Path,
    expected: Option<&ChannelDataSpec>,
) -> Result<LoadedDataPack> {
    let bytes = fs::read(zip_path)?;
    load_data_pack_bytes(&bytes, expected)
}

pub fn load_data_pack_bytes(
    zip_bytes: &[u8],
    expected: Option<&ChannelDataSpec>,
) -> Result<LoadedDataPack> {
    let zip_sha256 = sha256_hex(zip_bytes);
    if let Some(spec) = expected {
        verify_digest("english-data.zip", zip_bytes, spec.size, &spec.sha256)?;
    }

    let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
    let catalog_gz = read_zip_entry(&mut archive, "english.catalog.json.gz")?;
    let mapping_raw = read_zip_entry(&mut archive, "mapping.json")?;
    let news_raw = read_optional_zip_entry(&mut archive, "news.catalog.json")?;

    let catalog_gz_sha256 = sha256_hex(&catalog_gz);
    let mapping_sha256 = sha256_hex(&mapping_raw);
    let news_sha256 = news_raw.as_ref().map(|b| sha256_hex(b));

    if let Some(spec) = expected {
        if let Some(d) = spec.files.get("english.catalog.json.gz") {
            verify_digest("english.catalog.json.gz", &catalog_gz, d.size, &d.sha256)?;
        }
        if let Some(d) = spec.files.get("mapping.json") {
            verify_digest("mapping.json", &mapping_raw, d.size, &d.sha256)?;
        }
        if let Some(d) = &spec.news {
            let raw = news_raw.as_deref().ok_or_else(|| {
                PatchError::MissingContent(
                    "channel manifest advertises news.catalog.json, but it is absent from english-data.zip"
                        .into(),
                )
            })?;
            verify_digest("news.catalog.json", raw, d.size, &d.sha256)?;
        }
    }

    let catalog = parse_catalog_gz(&catalog_gz)?;
    let mapping = parse_mapping(&mapping_raw)?;
    let news = match news_raw {
        Some(raw) => Some(parse_news_catalog(&raw)?),
        None => None,
    };

    Ok(LoadedDataPack {
        catalog,
        mapping,
        news,
        zip_sha256,
        catalog_gz_sha256,
        mapping_sha256,
        news_sha256,
    })
}

fn read_zip_entry(archive: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> Result<Vec<u8>> {
    read_capped(archive.by_name(name)?, name)
}

fn read_optional_zip_entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
) -> Result<Option<Vec<u8>>> {
    match archive.by_name(name) {
        Ok(entry) => read_capped(entry, name).map(Some),
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn verify_digest(target: &str, bytes: &[u8], expected_size: u64, expected_sha: &str) -> Result<()> {
    if bytes.len() as u64 != expected_size {
        return Err(PatchError::ChecksumMismatch {
            target: format!("{target} (size)"),
            expected: expected_size.to_string(),
            actual: bytes.len().to_string(),
        });
    }
    let actual_sha = sha256_hex(bytes);
    if actual_sha != expected_sha {
        return Err(PatchError::ChecksumMismatch {
            target: target.to_string(),
            expected: expected_sha.to_string(),
            actual: actual_sha,
        });
    }
    Ok(())
}
