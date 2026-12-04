use super::pack::{
    default_source_pack_filename, write_external_source_pack_gz, ExternalSourcePack,
    ExternalSourceSummary, TranslationOverlay, TranslationSourceId,
};
use super::parsers::{
    parse_kibotl_zip, parse_kowa_lski_layers, parse_ph1_st_files, parse_ruza_lang_files,
    KowaRawLayers, RUZA_SUPPORTED_REVISION,
};
use crate::catalog::DataPackSummary;
use crate::channel::{
    build_http_agent, download_data_pack, download_hosted_language, fetch_channel, fetch_languages,
    http_get_with_agent, LoadedDataPack, DEFAULT_CHANNEL_URL, DEFAULT_LANGUAGES_URL,
};
use crate::error::{PatchError, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
const MAX_ZIP_BYTES: usize = 64 * 1024 * 1024;
const KOWA_LSKI_PROJECT_ID: &str = "89439849";

/// Which upstream commit a community source sync downloads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpstreamRevision {
    /// The descriptor's `pinned_commit`, shipped with this patcher release.
    #[default]
    Pinned,
    /// Whatever the upstream `main` branch points to right now.
    Latest,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncedSourceReport {
    pub source: TranslationSourceId,
    pub language: String,
    pub upstream_ref: String,
    /// `None` for Lani27, which is verified against its own channel digests instead of a pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<UpstreamRevision>,
    pub output_path: PathBuf,
    pub output_sha256: String,
    pub entry_count: usize,
    pub license: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub external_summary: Option<ExternalSourceSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_summary: Option<DataPackSummary>,
}

pub struct SyncedSourceOutcome {
    pub report: SyncedSourceReport,
    pub data_pack: Option<LoadedDataPack>,
    pub overlay: Option<TranslationOverlay>,
}

/// Extract the exact 40-hex commit SHA for `refs/heads/<branch>` from a git smart-HTTP `info/refs` response.
pub(crate) fn parse_git_info_refs_branch_sha(text: &str, branch: &str) -> Option<String> {
    let target_ref = format!("refs/heads/{branch}");
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        // Strip optional pkt-line 4-hex length prefix and optional NUL capability suffix.
        let body = if line.len() >= 4 && line[..4].bytes().all(|b| b.is_ascii_hexdigit()) {
            &line[4..]
        } else {
            line
        };
        let without_caps = body.split('\0').next().unwrap_or(body);
        if let Some((sha, ref_name)) = without_caps.split_once(' ') {
            if ref_name == target_ref
                && sha.len() == 40
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Some(sha.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Resolve the HEAD commit SHA for a GitHub repo branch using git smart-HTTP `info/refs`
/// (avoids the unauthenticated 60 req/hr GitHub REST API rate limit), falling back to the REST API.
fn resolve_github_branch_sha(
    agent: &ureq::Agent,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Result<String> {
    let refs_url =
        format!("https://github.com/{owner}/{repo}.git/info/refs?service=git-upload-pack");
    if let Ok(bytes) = http_get_with_agent(agent, &refs_url, 512 * 1024) {
        if let Ok(text) = std::str::from_utf8(&bytes) {
            if let Some(sha) = parse_git_info_refs_branch_sha(text, branch) {
                return Ok(sha);
            }
        }
    }

    #[derive(Deserialize)]
    struct GhCommit {
        sha: String,
    }
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/commits/{branch}");
    let bytes = http_get_with_agent(agent, &api_url, 1024 * 1024)?;
    let commit: GhCommit = serde_json::from_slice(&bytes)?;
    Ok(commit.sha)
}

pub(crate) fn resolve_commit(
    source: TranslationSourceId,
    revision: UpstreamRevision,
    resolve_head: impl FnOnce() -> Result<String>,
) -> Result<String> {
    match revision {
        UpstreamRevision::Pinned => source
            .descriptor()
            .pinned_commit
            .map(str::to_string)
            .ok_or_else(|| {
                PatchError::Unsupported(format!("source '{source}' has no pinned commit"))
            }),
        UpstreamRevision::Latest => resolve_head(),
    }
}

fn describe_commit(revision: UpstreamRevision, sha: &str) -> String {
    let short = &sha[..10.min(sha.len())];
    match revision {
        UpstreamRevision::Pinned => format!("pinned commit {short}"),
        UpstreamRevision::Latest => format!("latest main commit {short} (unpinned)"),
    }
}

fn resolve_gitlab_branch_sha(
    agent: &ureq::Agent,
    project_id: &str,
    branch: &str,
) -> Result<String> {
    #[derive(Deserialize)]
    struct GlCommit {
        id: String,
    }
    let api_url =
        format!("https://gitlab.com/api/v4/projects/{project_id}/repository/commits/{branch}");
    let bytes = http_get_with_agent(agent, &api_url, 1024 * 1024)?;
    let commit: GlCommit = serde_json::from_slice(&bytes)?;
    Ok(commit.id)
}

/// Sync a selected translation source + language into `out_dir`, verify integrity, and return the
/// loaded pack/overlay alongside a structured report.
pub fn sync_source(
    source: TranslationSourceId,
    language: &str,
    out_dir: &Path,
    channel_url: Option<&str>,
    languages_url: Option<&str>,
    revision: UpstreamRevision,
) -> Result<SyncedSourceOutcome> {
    sync_source_with_progress(
        source,
        language,
        out_dir,
        channel_url,
        languages_url,
        revision,
        |_, _| {},
    )
}

pub fn sync_source_with_progress<F>(
    source: TranslationSourceId,
    language: &str,
    out_dir: &Path,
    channel_url: Option<&str>,
    languages_url: Option<&str>,
    revision: UpstreamRevision,
    mut on_progress: F,
) -> Result<SyncedSourceOutcome>
where
    F: FnMut(f32, &str),
{
    let desc = source.descriptor();
    if source != TranslationSourceId::Lani27 && !source.supports_language(language) {
        return Err(PatchError::Unsupported(format!(
            "source '{}' supports languages [{}], not '{language}'",
            source,
            desc.languages.join(", ")
        )));
    }

    fs::create_dir_all(out_dir)?;

    match source {
        TranslationSourceId::Lani27 => {
            if language == "en" {
                on_progress(0.10, "Fetching Lani27 channel.json...");
                let channel = fetch_channel(channel_url.unwrap_or(DEFAULT_CHANNEL_URL))?;
                let dest = out_dir.join("english-data.zip");
                on_progress(
                    0.35,
                    &format!(
                        "Downloading english-data.zip ({}, {} bytes)...",
                        channel.data.version, channel.data.size
                    ),
                );
                let loaded = download_data_pack(&channel, &dest)?;
                on_progress(0.90, "Validating downloaded english-data.zip...");
                let summary = DataPackSummary::from_parts(
                    &loaded.catalog,
                    &loaded.mapping,
                    loaded.news.as_ref(),
                )?;
                let report = SyncedSourceReport {
                    source,
                    language: "en".into(),
                    upstream_ref: channel.data.version,
                    revision: None,
                    output_path: dest,
                    output_sha256: loaded.zip_sha256.clone(),
                    entry_count: summary.total_entries,
                    license: desc.license.into(),
                    external_summary: None,
                    base_summary: Some(summary),
                };
                on_progress(1.0, "Synced Lani27 base English pack.");
                Ok(SyncedSourceOutcome {
                    report,
                    data_pack: Some(loaded),
                    overlay: None,
                })
            } else {
                on_progress(0.10, "Fetching Lani27 languages.json...");
                let languages = fetch_languages(languages_url.unwrap_or(DEFAULT_LANGUAGES_URL))?;
                let spec = languages.languages.get(language).ok_or_else(|| {
                    PatchError::Unsupported(format!(
                        "Lani27 languages.json does not list language '{language}' (available: {})",
                        languages
                            .languages
                            .keys()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?;
                let dest = out_dir.join(default_source_pack_filename(source, language));
                on_progress(
                    0.40,
                    &format!(
                        "Downloading Lani27 {} ({}, {} bytes)...",
                        spec.name, spec.version, spec.size
                    ),
                );
                let pack = download_hosted_language(spec, &dest)?;
                let entry_count = pack.entries.len();
                let report = SyncedSourceReport {
                    source,
                    language: language.into(),
                    upstream_ref: format!("{} (rev {})", spec.version, spec.revision),
                    revision: None,
                    output_path: dest,
                    output_sha256: spec.sha256.clone(),
                    entry_count,
                    license: desc.license.into(),
                    external_summary: None,
                    base_summary: None,
                };
                on_progress(1.0, "Synced Lani27 hosted language overlay.");
                Ok(SyncedSourceOutcome {
                    report,
                    data_pack: None,
                    overlay: Some(TranslationOverlay::Community(pack)),
                })
            }
        }
        TranslationSourceId::KiboTl => {
            let agent = build_http_agent()?;
            on_progress(0.10, "Resolving KiboTL/text commit...");
            let sha = resolve_commit(source, revision, || {
                resolve_github_branch_sha(&agent, "KiboTL", "text", "main")
            })?;
            let zip_url = format!("https://codeload.github.com/KiboTL/text/zip/{sha}");
            on_progress(
                0.25,
                &format!(
                    "Downloading KiboTL snapshot ({})...",
                    describe_commit(revision, &sha)
                ),
            );
            let zip_bytes = http_get_with_agent(&agent, &zip_url, MAX_ZIP_BYTES)?;
            on_progress(0.75, &format!("Compiling KiboTL [{language}] pack..."));
            let pack = parse_kibotl_zip(&zip_bytes, language, &sha)?;
            finalize_external_sync(source, language, out_dir, pack, revision, &mut on_progress)
        }
        TranslationSourceId::Ph1St => {
            let agent = build_http_agent()?;
            on_progress(0.10, "Resolving ph1-st/ap-mod-launcher commit...");
            let sha = resolve_commit(source, revision, || {
                resolve_github_branch_sha(&agent, "ph1-st", "ap-mod-launcher", "main")
            })?;
            let raw_base =
                format!("https://raw.githubusercontent.com/ph1-st/ap-mod-launcher/{sha}/english");
            on_progress(
                0.25,
                &format!(
                    "Downloading ph1-st strings.translatable.jsonl ({})...",
                    describe_commit(revision, &sha)
                ),
            );
            let translatable = http_get_with_agent(
                &agent,
                &format!("{raw_base}/strings.translatable.jsonl"),
                MAX_JSON_BYTES,
            )?;
            on_progress(0.55, "Downloading ph1-st extras, UI, and startup maps...");
            let extra = http_get_with_agent(
                &agent,
                &format!("{raw_base}/strings.extra.jsonl"),
                4 * 1024 * 1024,
            )?;
            let ui_text =
                http_get_with_agent(&agent, &format!("{raw_base}/ui_text.json"), 4 * 1024 * 1024)?;
            let startup = http_get_with_agent(
                &agent,
                &format!("{raw_base}/startup_text.json"),
                1024 * 1024,
            )?;
            on_progress(0.80, "Compiling ph1-st [en] pack...");
            let pack = parse_ph1_st_files(&translatable, &extra, &ui_text, &startup, &sha)?;
            finalize_external_sync(source, language, out_dir, pack, revision, &mut on_progress)
        }
        TranslationSourceId::KowaLski => {
            let agent = build_http_agent()?;
            on_progress(0.10, "Resolving kowa-lski/azur-en-patch commit...");
            let sha = resolve_commit(source, revision, || {
                resolve_gitlab_branch_sha(&agent, KOWA_LSKI_PROJECT_ID, "main")
            })?;
            let raw_base =
                format!("https://gitlab.com/kowa-lski/azur-en-patch/-/raw/{sha}/translations");
            on_progress(
                0.25,
                &format!(
                    "Downloading kowa-lski jp-en-db base JSONL ({})...",
                    describe_commit(revision, &sha)
                ),
            );
            let jp_en_db_jsonl = http_get_with_agent(
                &agent,
                &format!("{raw_base}/jp/out/jp-en-db/jp-en.jsonl"),
                MAX_JSON_BYTES,
            )?;
            on_progress(0.55, "Downloading kowa-lski override layers...");
            let fetch_layer = |rel: &str| -> Result<Option<Vec<u8>>> {
                Ok(Some(http_get_with_agent(
                    &agent,
                    &format!("{raw_base}/{rel}"),
                    16 * 1024 * 1024,
                )?))
            };
            let layers = KowaRawLayers {
                jp_en_db_jsonl,
                jp_updates_json: fetch_layer("jp-updates.json")?,
                jp_kanji_combat_draft_json: fetch_layer("jp-kanji-combat-draft.json")?,
                jp_kanji_other_draft_json: fetch_layer("jp-kanji-other-draft.json")?,
                jp_ui_kanji_reviewed_json: fetch_layer("jp-ui-kanji-reviewed.json")?,
                official_multilingual_rows_json: fetch_layer(
                    "jp/resources/official-multilingual-rows.json",
                )?,
                jp_reviewed_json: fetch_layer("jp-reviewed.json")?,
                jp_ui_reviewed_json: fetch_layer("jp-ui-reviewed.json")?,
                kanji_only_jsonl: fetch_layer("jp/kanji-only.jsonl")?,
                terms_json: fetch_layer("terms.json")?,
                jp_ui_supplement_json: fetch_layer("jp-ui-supplement.json")?,
            };
            on_progress(0.80, "Compiling kowa-lski [en] override layers...");
            let pack = parse_kowa_lski_layers(&layers, &sha)?;
            finalize_external_sync(source, language, out_dir, pack, revision, &mut on_progress)
        }
        TranslationSourceId::RuzaLang => {
            let agent = build_http_agent()?;
            on_progress(0.10, "Resolving notnedar/ruza-lang commit...");
            let sha = resolve_commit(source, revision, || {
                resolve_github_branch_sha(&agent, "notnedar", "ruza-lang", "main")
            })?;
            let full_name = format!("full-{language}-{RUZA_SUPPORTED_REVISION}.json");
            let ui_name = format!("static-ui-{language}-{RUZA_SUPPORTED_REVISION}.json");
            let builtin_name = format!("builtin_{language}.bin.gz");
            let raw_root = format!("https://raw.githubusercontent.com/notnedar/ruza-lang/{sha}");
            on_progress(
                0.30,
                &format!(
                    "Downloading Ruza-Lang {full_name} ({})...",
                    describe_commit(revision, &sha)
                ),
            );
            let full_json = http_get_with_agent(
                &agent,
                &format!("{raw_root}/patches/{full_name}"),
                MAX_JSON_BYTES,
            )?;
            on_progress(0.60, &format!("Downloading Ruza-Lang {ui_name}..."));
            let static_ui_json = http_get_with_agent(
                &agent,
                &format!("{raw_root}/patches/{ui_name}"),
                8 * 1024 * 1024,
            )?;
            on_progress(0.75, &format!("Downloading Ruza-Lang {builtin_name}..."));
            let builtin_bin_gz = http_get_with_agent(
                &agent,
                &format!("{raw_root}/resources/{builtin_name}"),
                1024 * 1024,
            )?;
            on_progress(0.84, &format!("Compiling Ruza-Lang [{language}] pack..."));
            let pack = parse_ruza_lang_files(
                &full_json,
                &static_ui_json,
                Some(&builtin_bin_gz),
                language,
                RUZA_SUPPORTED_REVISION,
                &sha,
            )?;
            finalize_external_sync(source, language, out_dir, pack, revision, &mut on_progress)
        }
    }
}

fn finalize_external_sync<F>(
    source: TranslationSourceId,
    language: &str,
    out_dir: &Path,
    pack: ExternalSourcePack,
    revision: UpstreamRevision,
    on_progress: &mut F,
) -> Result<SyncedSourceOutcome>
where
    F: FnMut(f32, &str),
{
    let dest = out_dir.join(default_source_pack_filename(source, language));
    on_progress(0.92, &format!("Writing {}...", dest.display()));
    let output_sha256 = write_external_source_pack_gz(&pack, &dest)?;
    let summary = pack.summary();
    let entry_count = pack.total_mapped_entries();
    let report = SyncedSourceReport {
        source,
        language: language.into(),
        upstream_ref: pack.provenance.upstream_ref.clone(),
        revision: Some(revision),
        output_path: dest,
        output_sha256,
        entry_count,
        license: pack.provenance.license.clone(),
        external_summary: Some(summary),
        base_summary: None,
    };
    on_progress(1.0, &format!("Synced {source} [{language}] pack."));
    Ok(SyncedSourceOutcome {
        report,
        data_pack: None,
        overlay: Some(TranslationOverlay::External(Arc::new(pack))),
    })
}
