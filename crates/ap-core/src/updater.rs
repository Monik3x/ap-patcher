//! GitHub Releases self-updater shared by `ap-patch` and `ap-patch-gui`.
//!
//! The release workflow publishes `ap-patcher-<ver>-windows-x64.zip` (flat: both executables plus
//! docs) and `ap-patcher-<ver>-windows-x64.zip.sha256` (`<hex>  <zip name>`). An update downloads
//! both, verifies the SHA-256 before touching disk, stages the files beside the install, and swaps
//! them in with renames that roll back if any step fails. Windows lets a running executable be
//! renamed but not deleted, so the running image stays behind under the private `.ap-update-old.*`
//! prefix until the next start calls [`cleanup_stale_update_files`].

use crate::channel::build_http_agent;
use crate::error::{PatchError, Result};
use crate::hash::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};

pub const GITHUB_REPO_OWNER: &str = "Monik3x";
pub const GITHUB_REPO_NAME: &str = "ap-patcher";
pub const DEFAULT_RELEASES_API_URL: &str =
    "https://api.github.com/repos/Monik3x/ap-patcher/releases/latest";
pub const DEFAULT_RELEASES_WEB_URL: &str = "https://github.com/Monik3x/ap-patcher/releases/latest";

pub const GUI_EXE_NAME: &str = "ap-patch-gui.exe";
pub const CLI_EXE_NAME: &str = "ap-patch.exe";

const STAGING_PREFIX: &str = ".ap-update-staging-";
const TX_BACKUP_PREFIX: &str = ".ap-update-tx.";
const BACKUP_PREFIX: &str = ".ap-update-old.";
const BACKUP_PID_PREFIX: &str = ".ap-update-old-";
const UPDATE_LOCK_FILENAME: &str = ".ap-update.lock";
const MAX_API_BYTES: usize = 1024 * 1024;
const MAX_SHA256_BYTES: usize = 4 * 1024;
const MAX_ZIP_BYTES: usize = 64 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Parse `major.minor.patch` with an optional leading `v`. Prerelease and build suffixes are
/// rejected because release tags never carry them.
pub fn parse_version(s: &str) -> Result<SemVer> {
    let trimmed = s.trim();
    let core = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let invalid = |why: &str| PatchError::Unsupported(format!("invalid version '{s}': {why}"));
    if core.contains(['-', '+']) {
        return Err(invalid("prerelease and build metadata are not supported"));
    }
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err(invalid("expected major.minor.patch"));
    }
    let mut nums = [0u64; 3];
    for (slot, part) in nums.iter_mut().zip(&parts) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid("components must be non-negative integers"));
        }
        *slot = part
            .parse()
            .map_err(|_| invalid("component does not fit in 64 bits"))?;
    }
    Ok(SemVer {
        major: nums[0],
        minor: nums[1],
        patch: nums[2],
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub html_url: String,
    pub notes: String,
    pub zip_asset_name: String,
    pub zip_download_url: String,
    pub zip_size: Option<u64>,
    pub sha256_download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum UpdateCheckResult {
    UpToDate {
        current: String,
        latest: String,
    },
    UpdateAvailable {
        current: String,
        release: ReleaseInfo,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SelfUpdateOutcome {
    /// The archive does not name its version; callers that know the release fill this in.
    pub version: String,
    pub install_dir: PathBuf,
    pub updated_files: Vec<String>,
    /// The updated copy of the running executable, to start in place of this process.
    pub restart_exe: Option<PathBuf>,
}

pub fn release_zip_name(version: &str) -> String {
    format!("ap-patcher-{version}-windows-x64.zip")
}

fn release_download_prefix() -> String {
    format!("https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/download/")
}

fn release_tag_prefix() -> String {
    format!("https://github.com/{GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}/releases/tag/")
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

/// Parse a GitHub `releases/latest` API response into the Windows release assets.
pub fn parse_github_release_api_json(bytes: &[u8]) -> Result<ReleaseInfo> {
    let api: ApiRelease = serde_json::from_slice(bytes)?;
    let version = parse_version(&api.tag_name)?.to_string();
    let zip_name = release_zip_name(&version);
    let sha_name = format!("{zip_name}.sha256");
    let asset = |name: &str| {
        api.assets.iter().find(|a| a.name == name).ok_or_else(|| {
            PatchError::MissingContent(format!("release {} has no {name} asset", api.tag_name))
        })
    };
    let zip = asset(&zip_name)?;
    let sha = asset(&sha_name)?;
    let prefix = release_download_prefix();
    for url in [&zip.browser_download_url, &sha.browser_download_url] {
        if !url.starts_with(&prefix) {
            return Err(PatchError::Network(format!(
                "release asset URL {url} is outside {prefix}"
            )));
        }
    }
    Ok(ReleaseInfo {
        version,
        tag_name: api.tag_name.clone(),
        html_url: api.html_url.clone(),
        notes: api.body.clone().unwrap_or_default(),
        zip_asset_name: zip_name,
        zip_download_url: zip.browser_download_url.clone(),
        zip_size: zip.size,
        sha256_download_url: sha.browser_download_url.clone(),
    })
}

/// Build release info from the final URL `github.com/.../releases/latest` redirects to
/// (`.../releases/tag/vX.Y.Z`), used when the API is rate limited.
pub fn parse_release_redirect_url(final_url: &str) -> Result<ReleaseInfo> {
    let url = final_url.split(['?', '#']).next().unwrap_or(final_url);
    let prefix = release_tag_prefix();
    let tag = url
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(&prefix))
        .map(|_| url[prefix.len()..].trim_end_matches('/'))
        .filter(|tag| !tag.is_empty() && !tag.contains('/'))
        .ok_or_else(|| {
            PatchError::Network(format!(
                "latest release redirect {final_url} does not point to a release tag"
            ))
        })?;
    let version = parse_version(tag)?.to_string();
    let zip_name = release_zip_name(&version);
    let base = format!("{}{tag}/", release_download_prefix());
    Ok(ReleaseInfo {
        version,
        tag_name: tag.to_string(),
        html_url: format!("{prefix}{tag}"),
        notes: String::new(),
        zip_download_url: format!("{base}{zip_name}"),
        sha256_download_url: format!("{base}{zip_name}.sha256"),
        zip_asset_name: zip_name,
        zip_size: None,
    })
}

/// Parse a `sha256sum`-style line (`<64 hex>  <filename>`), returning the lowercase digest.
pub fn parse_sha256_file(text: &str, expected_filename: &str) -> Result<String> {
    let line = text
        .trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| PatchError::Format("empty .sha256 file".into()))?;
    let (hash, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PatchError::Format(format!(
            "invalid SHA-256 digest '{hash}' in .sha256 file"
        )));
    }
    let name = rest.trim();
    let name = name.strip_prefix('*').unwrap_or(name);
    if !name.is_empty() && name != expected_filename {
        return Err(PatchError::Format(format!(
            ".sha256 file names '{name}', expected '{expected_filename}'"
        )));
    }
    Ok(hash.to_ascii_lowercase())
}

/// Check a downloaded release ZIP against the advertised size and the published SHA-256.
pub fn verify_release_zip(
    release: &ReleaseInfo,
    zip_bytes: &[u8],
    expected_sha256: &str,
) -> Result<()> {
    if let Some(size) = release.zip_size {
        if zip_bytes.len() as u64 != size {
            return Err(PatchError::ChecksumMismatch {
                target: format!("{} (size)", release.zip_asset_name),
                expected: size.to_string(),
                actual: zip_bytes.len().to_string(),
            });
        }
    }
    let actual = sha256_hex(zip_bytes);
    if actual != expected_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: release.zip_asset_name.clone(),
            expected: expected_sha256.to_string(),
            actual,
        });
    }
    Ok(())
}

/// Ask GitHub for the latest release and compare it with `current_version`.
pub fn check_latest_release(current_version: &str) -> Result<UpdateCheckResult> {
    let current = parse_version(current_version)?;
    let agent = build_http_agent()?;
    let release = fetch_latest_release(&agent)?;
    let latest = parse_version(&release.version)?;
    Ok(if latest > current {
        UpdateCheckResult::UpdateAvailable {
            current: current.to_string(),
            release,
        }
    } else {
        UpdateCheckResult::UpToDate {
            current: current.to_string(),
            latest: latest.to_string(),
        }
    })
}

fn fetch_latest_release(agent: &ureq::Agent) -> Result<ReleaseInfo> {
    let api = agent
        .get(DEFAULT_RELEASES_API_URL)
        .set("Accept", "application/vnd.github+json")
        .call();
    match api {
        Ok(resp) => {
            let bytes = read_body_capped(resp, DEFAULT_RELEASES_API_URL, MAX_API_BYTES, |_, _| {})?;
            parse_github_release_api_json(&bytes)
        }
        Err(ureq::Error::Status(403 | 429, _)) => {
            let resp = agent
                .get(DEFAULT_RELEASES_WEB_URL)
                .call()
                .map_err(|e| PatchError::Network(format!("GET {DEFAULT_RELEASES_WEB_URL}: {e}")))?;
            parse_release_redirect_url(resp.get_url())
        }
        Err(ureq::Error::Status(404, _)) => Err(PatchError::Network(format!(
            "no published release found for {GITHUB_REPO_OWNER}/{GITHUB_REPO_NAME}"
        ))),
        Err(e) => Err(PatchError::Network(format!(
            "GET {DEFAULT_RELEASES_API_URL}: {e}"
        ))),
    }
}

fn read_body_capped(
    resp: ureq::Response,
    url: &str,
    max_bytes: usize,
    mut on_chunk: impl FnMut(usize, Option<usize>),
) -> Result<Vec<u8>> {
    let too_large =
        || PatchError::Network(format!("GET {url} exceeded limit of {max_bytes} bytes"));
    let total = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<usize>().ok());
    if total.is_some_and(|t| t > max_bytes) {
        return Err(too_large());
    }
    let mut reader = resp.into_reader().take(max_bytes as u64 + 1);
    let mut out = Vec::with_capacity(total.unwrap_or(0));
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > max_bytes {
            return Err(too_large());
        }
        on_chunk(out.len(), total);
    }
    Ok(out)
}

fn get_capped(
    agent: &ureq::Agent,
    url: &str,
    max_bytes: usize,
    on_chunk: impl FnMut(usize, Option<usize>),
) -> Result<Vec<u8>> {
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| PatchError::Network(format!("GET {url}: {e}")))?;
    read_body_capped(resp, url, max_bytes, on_chunk)
}

/// Download the release ZIP and its `.sha256`, returning the ZIP only after its digest matches.
pub fn download_and_verify_release<F: FnMut(f32, &str)>(
    release: &ReleaseInfo,
    mut on_progress: F,
) -> Result<Vec<u8>> {
    let agent = build_http_agent()?;
    on_progress(0.0, "Fetching release checksum...");
    let sha_bytes = get_capped(
        &agent,
        &release.sha256_download_url,
        MAX_SHA256_BYTES,
        |_, _| {},
    )?;
    let sha_text = String::from_utf8(sha_bytes)
        .map_err(|_| PatchError::Format(".sha256 file is not UTF-8".into()))?;
    let expected = parse_sha256_file(&sha_text, &release.zip_asset_name)?;

    on_progress(0.02, &format!("Downloading {}...", release.zip_asset_name));
    let mut last_percent = None;
    let zip = get_capped(
        &agent,
        &release.zip_download_url,
        MAX_ZIP_BYTES,
        |read, total| {
            let total = total.or(release.zip_size.map(|s| s as usize));
            let Some(total) = total.filter(|t| *t > 0) else {
                return;
            };
            let frac = (read as f32 / total as f32).clamp(0.0, 1.0);
            let percent = (frac * 100.0) as u32;
            if last_percent != Some(percent) {
                last_percent = Some(percent);
                on_progress(
                    0.02 + frac * 0.93,
                    &format!(
                        "Downloading {} ({:.1} / {:.1} MiB)",
                        release.zip_asset_name,
                        read as f64 / 1_048_576.0,
                        total as f64 / 1_048_576.0
                    ),
                );
            }
        },
    )?;

    on_progress(0.96, "Verifying SHA-256...");
    verify_release_zip(release, &zip, &expected)?;
    on_progress(1.0, "Release verified.");
    Ok(zip)
}

fn validate_flat_entry_name(name: &str) -> Result<()> {
    let reject = |why: &str| {
        Err(PatchError::Format(format!(
            "release archive entry '{name}' rejected: {why}"
        )))
    };
    if name.is_empty() || name == "." {
        return reject("empty name");
    }
    if name.contains(['/', '\\']) {
        return reject("path separators are not allowed");
    }
    if name.contains("..") {
        return reject("'..' is not allowed");
    }
    if name.contains(':') {
        return reject("drive prefixes and streams are not allowed");
    }
    if name.chars().any(char::is_control) {
        return reject("control characters are not allowed");
    }
    if name.starts_with(STAGING_PREFIX)
        || name.starts_with(TX_BACKUP_PREFIX)
        || name.starts_with(BACKUP_PREFIX)
        || name.starts_with(BACKUP_PID_PREFIX)
        || name == UPDATE_LOCK_FILENAME
    {
        return reject("reserved name");
    }
    Ok(())
}

/// Read and validate every entry of a release ZIP: flat regular files only, no case-colliding
/// names, and both executables present with an `MZ` header.
fn extract_release_entries(zip_bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes))?;
    let mut out = BTreeMap::new();
    let mut seen_lower = BTreeSet::new();
    let mut total = 0u64;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().to_string();
        validate_flat_entry_name(&name)?;
        let mode_kind = entry.unix_mode().map(|m| m & 0o170000);
        if !entry.is_file() || mode_kind.is_some_and(|k| k != 0 && k != 0o100000) {
            return Err(PatchError::Format(format!(
                "release archive entry '{name}' is not a regular file"
            )));
        }
        if !seen_lower.insert(name.to_ascii_lowercase()) {
            return Err(PatchError::Format(format!(
                "release archive contains '{name}' more than once"
            )));
        }
        let mut bytes = Vec::new();
        (&mut entry)
            .take(MAX_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)?;
        total += bytes.len() as u64;
        if bytes.len() as u64 > MAX_ENTRY_BYTES || total > MAX_EXTRACTED_BYTES {
            return Err(PatchError::Format(format!(
                "release archive entry '{name}' exceeds the extraction limit"
            )));
        }
        out.insert(name, bytes);
    }
    for exe in [GUI_EXE_NAME, CLI_EXE_NAME] {
        match out.get(exe) {
            None => {
                return Err(PatchError::MissingContent(format!(
                    "release archive has no {exe}"
                )))
            }
            Some(bytes) if !bytes.starts_with(b"MZ") => {
                return Err(PatchError::Format(format!(
                    "{exe} in release archive is not a Windows executable"
                )))
            }
            Some(_) => {}
        }
    }
    Ok(out)
}

struct UpdateLock {
    _file: fs::File,
}

impl UpdateLock {
    fn try_acquire(install_dir: &Path) -> std::io::Result<Option<Self>> {
        let path = install_dir.join(UPDATE_LOCK_FILENAME);
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }
}

struct SwappedFile {
    target: PathBuf,
    backup: Option<PathBuf>,
}

fn rollback_swaps(swapped: &[SwappedFile]) -> Vec<String> {
    let mut issues = Vec::new();
    for s in swapped.iter().rev() {
        match &s.backup {
            Some(backup) => {
                if let Err(e) = fs::rename(backup, &s.target) {
                    issues.push(format!(
                        "could not restore {} from surviving backup {}: {e}",
                        s.target.display(),
                        backup.display()
                    ));
                }
            }
            None => {
                if let Err(e) = fs::remove_file(&s.target) {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        issues.push(format!("could not remove {}: {e}", s.target.display()));
                    }
                }
            }
        }
    }
    issues
}

/// Move the current `target` aside into a transaction-only backup path outside the startup
/// cleanup namespace so a failed rollback's surviving backups cannot be deleted on next launch.
fn move_aside(install_dir: &Path, name: &str, target: &Path) -> std::io::Result<PathBuf> {
    let tx_backup = install_dir.join(format!("{TX_BACKUP_PREFIX}{}.{name}", std::process::id()));
    fs::rename(target, &tx_backup).map(|()| tx_backup)
}

/// Promote a committed update's still-running image backup into the startup cleanup namespace.
fn mark_backup_for_cleanup(install_dir: &Path, name: &str, tx_backup: &Path) {
    let primary = install_dir.join(format!("{BACKUP_PREFIX}{name}"));
    if fs::rename(tx_backup, &primary).is_err() {
        let alt = install_dir.join(format!("{BACKUP_PID_PREFIX}{}.{name}", std::process::id()));
        let _ = fs::rename(tx_backup, &alt);
    }
}

fn format_swap_error(action: String, rollback_issues: Vec<String>) -> String {
    if rollback_issues.is_empty() {
        action
    } else {
        format!(
            "{action}; rollback incomplete: {}",
            rollback_issues.join("; ")
        )
    }
}

fn swap_staged_files(
    install_dir: &Path,
    staging: &Path,
    names: &[&String],
) -> Result<Vec<SwappedFile>> {
    let mut swapped: Vec<SwappedFile> = Vec::new();
    for name in names {
        let target = install_dir.join(name);
        let backup = if fs::symlink_metadata(&target).is_ok() {
            match move_aside(install_dir, name, &target) {
                Ok(b) => Some(b),
                Err(e) => {
                    let issues = rollback_swaps(&swapped);
                    return Err(PatchError::Io(std::io::Error::new(
                        e.kind(),
                        format_swap_error(
                            format!("cannot move {} aside: {e}", target.display()),
                            issues,
                        ),
                    )));
                }
            }
        } else {
            None
        };
        swapped.push(SwappedFile {
            target: target.clone(),
            backup,
        });
        if let Err(e) = fs::rename(staging.join(name), &target) {
            let issues = rollback_swaps(&swapped);
            return Err(PatchError::Io(std::io::Error::new(
                e.kind(),
                format_swap_error(format!("cannot install {}: {e}", target.display()), issues),
            )));
        }
    }
    Ok(swapped)
}

/// Install a verified release ZIP into `install_dir`. `current_exe_name` is the running
/// executable's file name, whose old image is left under `.ap-update-old.*` for the next start
/// to delete.
pub fn apply_release_zip_to_dir(
    zip_bytes: &[u8],
    install_dir: &Path,
    current_exe_name: Option<&str>,
) -> Result<SelfUpdateOutcome> {
    let entries = extract_release_entries(zip_bytes)?;

    let _lock = UpdateLock::try_acquire(install_dir)
        .map_err(|e| {
            PatchError::Io(std::io::Error::new(
                e.kind(),
                format!("{} is not writable: {e}", install_dir.display()),
            ))
        })?
        .ok_or_else(|| {
            PatchError::Recovery(format!(
                "another patcher update is already active in {}",
                install_dir.display()
            ))
        })?;

    let staging = install_dir.join(format!("{STAGING_PREFIX}{}", std::process::id()));
    if staging.exists() {
        fs::remove_dir_all(&staging)?;
    }
    fs::create_dir(&staging).map_err(|e| {
        PatchError::Io(std::io::Error::new(
            e.kind(),
            format!("{} is not writable: {e}", install_dir.display()),
        ))
    })?;

    let names: Vec<&String> = entries.keys().collect();
    let result = (|| -> Result<Vec<SwappedFile>> {
        for (name, bytes) in &entries {
            let mut f = fs::File::create(staging.join(name))?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        swap_staged_files(install_dir, &staging, &names)
    })();
    let _ = fs::remove_dir_all(&staging);
    let swapped = result?;

    for s in &swapped {
        let Some(backup) = &s.backup else { continue };
        let is_running =
            current_exe_name.is_some_and(|exe| s.target.file_name() == Some(exe.as_ref()));
        if is_running {
            if let Some(name) = s.target.file_name().and_then(|n| n.to_str()) {
                mark_backup_for_cleanup(install_dir, name, backup);
            }
        } else {
            let _ = fs::remove_file(backup);
        }
    }

    let restart_exe = current_exe_name
        .filter(|exe| entries.contains_key(*exe))
        .map(|exe| install_dir.join(exe));
    Ok(SelfUpdateOutcome {
        version: String::new(),
        install_dir: install_dir.to_path_buf(),
        updated_files: entries.into_keys().collect(),
        restart_exe,
    })
}

/// `.ap-update-old.<base>` or `.ap-update-old-<pid>.<base>` -> `<base>`.
fn backup_base_name(name: &str) -> Option<&str> {
    if let Some(base) = name.strip_prefix(BACKUP_PREFIX) {
        return (!base.is_empty()).then_some(base);
    }
    let rest = name.strip_prefix(BACKUP_PID_PREFIX)?;
    let (pid, base) = rest.split_once('.')?;
    if !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) && !base.is_empty() {
        return Some(base);
    }
    None
}

fn is_updater_artifact(name: &str) -> bool {
    name.starts_with(STAGING_PREFIX) || backup_base_name(name).is_some()
}

/// Best-effort removal of private `.ap-update-old.*` backups (only when their replacement exists
/// beside them) and stale staging directories. Skips cleanup whenever another update holds the
/// install-directory lock.
pub fn cleanup_stale_update_files(install_dir: &Path) {
    let Ok(scan) = fs::read_dir(install_dir) else {
        return;
    };
    let has_artifacts = scan
        .flatten()
        .any(|e| e.file_name().to_str().is_some_and(is_updater_artifact));
    if !has_artifacts {
        return;
    }
    let Ok(Some(_lock)) = UpdateLock::try_acquire(install_dir) else {
        return;
    };
    let Ok(read_dir) = fs::read_dir(install_dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if name.starts_with(STAGING_PREFIX) {
            if file_type.is_dir() {
                let _ = fs::remove_dir_all(entry.path());
            }
        } else if let Some(base) = backup_base_name(name) {
            if file_type.is_file() && install_dir.join(base).is_file() {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    fn make_zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, bytes) in files {
            w.start_file(*name, opts).unwrap();
            w.write_all(bytes).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    fn release_zip() -> Vec<u8> {
        make_zip(&[
            (GUI_EXE_NAME, b"MZnew-gui"),
            (CLI_EXE_NAME, b"MZnew-cli"),
            ("README.md", b"new readme"),
        ])
    }

    fn read(dir: &Path, name: &str) -> Vec<u8> {
        fs::read(dir.join(name)).unwrap()
    }

    fn names_in(dir: &Path) -> BTreeSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn semver_parsing_and_ordering() {
        assert_eq!(
            parse_version("v0.8.3").unwrap(),
            SemVer {
                major: 0,
                minor: 8,
                patch: 3
            }
        );
        assert_eq!(parse_version(" 1.10.0 ").unwrap().to_string(), "1.10.0");
        assert!(parse_version("0.10.0").unwrap() > parse_version("0.9.12").unwrap());
        assert!(parse_version("1.0.0").unwrap() > parse_version("0.99.99").unwrap());
        assert!(parse_version("0.8.3").unwrap() == parse_version("v0.8.3").unwrap());
        for bad in [
            "0.8",
            "0.8.3.1",
            "0.8.3-beta",
            "0.8.3+build",
            "v",
            "a.b.c",
            "0..3",
            "+1.0.0",
            "",
        ] {
            assert!(parse_version(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn github_api_json_selects_windows_assets() {
        let json = br#"{
            "tag_name": "v0.9.0",
            "html_url": "https://github.com/Monik3x/ap-patcher/releases/tag/v0.9.0",
            "body": "Fixes things.",
            "assets": [
                {"name": "other.txt", "browser_download_url": "https://github.com/Monik3x/ap-patcher/releases/download/v0.9.0/other.txt", "size": 3},
                {"name": "ap-patcher-0.9.0-windows-x64.zip", "browser_download_url": "https://github.com/Monik3x/ap-patcher/releases/download/v0.9.0/ap-patcher-0.9.0-windows-x64.zip", "size": 1234},
                {"name": "ap-patcher-0.9.0-windows-x64.zip.sha256", "browser_download_url": "https://github.com/Monik3x/ap-patcher/releases/download/v0.9.0/ap-patcher-0.9.0-windows-x64.zip.sha256", "size": 99}
            ]
        }"#;
        let rel = parse_github_release_api_json(json).unwrap();
        assert_eq!(rel.version, "0.9.0");
        assert_eq!(rel.tag_name, "v0.9.0");
        assert_eq!(rel.notes, "Fixes things.");
        assert_eq!(rel.zip_asset_name, "ap-patcher-0.9.0-windows-x64.zip");
        assert_eq!(rel.zip_size, Some(1234));
        assert!(rel
            .zip_download_url
            .ends_with("/v0.9.0/ap-patcher-0.9.0-windows-x64.zip"));
        assert!(rel.sha256_download_url.ends_with(".zip.sha256"));

        let missing_sha = br#"{"tag_name":"v0.9.0","html_url":"x","assets":[
            {"name":"ap-patcher-0.9.0-windows-x64.zip","browser_download_url":"https://github.com/Monik3x/ap-patcher/releases/download/v0.9.0/ap-patcher-0.9.0-windows-x64.zip"}]}"#;
        assert!(parse_github_release_api_json(missing_sha).is_err());

        let foreign = br#"{"tag_name":"v0.9.0","html_url":"x","assets":[
            {"name":"ap-patcher-0.9.0-windows-x64.zip","browser_download_url":"https://evil.example/ap-patcher-0.9.0-windows-x64.zip"},
            {"name":"ap-patcher-0.9.0-windows-x64.zip.sha256","browser_download_url":"https://evil.example/x.sha256"}]}"#;
        assert!(parse_github_release_api_json(foreign).is_err());

        assert!(
            parse_github_release_api_json(br#"{"tag_name":"v1.0.0-rc1","html_url":"x"}"#).is_err()
        );
    }

    #[test]
    fn redirect_url_fallback_builds_deterministic_asset_urls() {
        let rel = parse_release_redirect_url(
            "https://github.com/Monik3x/ap-patcher/releases/tag/v0.8.4?foo=1",
        )
        .unwrap();
        assert_eq!(rel.version, "0.8.4");
        assert_eq!(rel.tag_name, "v0.8.4");
        assert_eq!(
            rel.zip_download_url,
            "https://github.com/Monik3x/ap-patcher/releases/download/v0.8.4/ap-patcher-0.8.4-windows-x64.zip"
        );
        assert_eq!(
            rel.sha256_download_url,
            "https://github.com/Monik3x/ap-patcher/releases/download/v0.8.4/ap-patcher-0.8.4-windows-x64.zip.sha256"
        );
        assert_eq!(rel.zip_size, None);

        for bad in [
            "https://github.com/Monik3x/ap-patcher/releases/latest",
            "https://github.com/Monik3x/ap-patcher/releases/tag/",
            "https://github.com/someone/else/releases/tag/v1.0.0",
            "https://github.com/Monik3x/ap-patcher/releases/tag/v1.0.0/../x",
        ] {
            assert!(parse_release_redirect_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn sha256_file_parsing_and_mismatch_rejection() {
        let hex = "AB".repeat(32);
        let zip = "ap-patcher-0.9.0-windows-x64.zip";
        assert_eq!(
            parse_sha256_file(&format!("{hex}  {zip}\n"), zip).unwrap(),
            "ab".repeat(32)
        );
        assert_eq!(
            parse_sha256_file(&format!("\u{feff}{hex} *{zip}\r\n"), zip).unwrap(),
            "ab".repeat(32)
        );
        assert_eq!(parse_sha256_file(&hex, zip).unwrap(), "ab".repeat(32));
        assert!(parse_sha256_file(&format!("{hex}  other.zip"), zip).is_err());
        assert!(parse_sha256_file(&format!("{}  {zip}", "ab".repeat(31)), zip).is_err());
        assert!(parse_sha256_file(&format!("{}zz  {zip}", "ab".repeat(31)), zip).is_err());
        assert!(parse_sha256_file("\n\n", zip).is_err());

        let bytes = release_zip();
        let mut rel =
            parse_release_redirect_url("https://github.com/Monik3x/ap-patcher/releases/tag/v0.9.0")
                .unwrap();
        let good = sha256_hex(&bytes);
        verify_release_zip(&rel, &bytes, &good).unwrap();
        assert!(matches!(
            verify_release_zip(&rel, &bytes, &"0".repeat(64)),
            Err(PatchError::ChecksumMismatch { .. })
        ));
        rel.zip_size = Some(bytes.len() as u64 + 1);
        assert!(verify_release_zip(&rel, &bytes, &good).is_err());
    }

    #[test]
    fn apply_swaps_files_and_keeps_running_exe_as_old() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path();
        fs::write(install.join(GUI_EXE_NAME), b"MZold-gui").unwrap();
        fs::write(install.join(CLI_EXE_NAME), b"MZold-cli").unwrap();
        fs::write(install.join("english-data.zip"), b"user data").unwrap();

        let outcome =
            apply_release_zip_to_dir(&release_zip(), install, Some(GUI_EXE_NAME)).unwrap();
        assert_eq!(
            outcome.updated_files,
            vec!["README.md", GUI_EXE_NAME, CLI_EXE_NAME]
        );
        assert_eq!(outcome.restart_exe, Some(install.join(GUI_EXE_NAME)));
        assert_eq!(read(install, GUI_EXE_NAME), b"MZnew-gui");
        assert_eq!(read(install, CLI_EXE_NAME), b"MZnew-cli");
        assert_eq!(read(install, "README.md"), b"new readme");
        assert_eq!(read(install, "english-data.zip"), b"user data");
        assert_eq!(
            read(install, &format!("{BACKUP_PREFIX}{GUI_EXE_NAME}")),
            b"MZold-gui"
        );
        let names = names_in(install);
        assert!(!names.contains(&format!("{BACKUP_PREFIX}{CLI_EXE_NAME}")));
        assert!(!names.iter().any(|n| n.starts_with(STAGING_PREFIX)));

        cleanup_stale_update_files(install);
        assert!(!install
            .join(format!("{BACKUP_PREFIX}{GUI_EXE_NAME}"))
            .exists());
        assert_eq!(read(install, GUI_EXE_NAME), b"MZnew-gui");
    }

    #[test]
    fn apply_rejects_unsafe_or_incomplete_archives_without_touching_install() {
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "parent traversal",
                make_zip(&[
                    (GUI_EXE_NAME, b"MZ"),
                    (CLI_EXE_NAME, b"MZ"),
                    ("../evil.exe", b"MZ"),
                ]),
            ),
            (
                "subdirectory",
                make_zip(&[
                    (GUI_EXE_NAME, b"MZ"),
                    (CLI_EXE_NAME, b"MZ"),
                    ("sub/evil.exe", b"MZ"),
                ]),
            ),
            (
                "backslash",
                make_zip(&[
                    (GUI_EXE_NAME, b"MZ"),
                    (CLI_EXE_NAME, b"MZ"),
                    ("sub\\evil.exe", b"MZ"),
                ]),
            ),
            (
                "drive prefix",
                make_zip(&[
                    (GUI_EXE_NAME, b"MZ"),
                    (CLI_EXE_NAME, b"MZ"),
                    ("C:evil", b"MZ"),
                ]),
            ),
            (
                "missing cli",
                make_zip(&[(GUI_EXE_NAME, b"MZ"), ("README.md", b"x")]),
            ),
            ("missing gui", make_zip(&[(CLI_EXE_NAME, b"MZ")])),
            (
                "bad MZ header",
                make_zip(&[(GUI_EXE_NAME, b"MZ"), (CLI_EXE_NAME, b"PK\x03\x04")]),
            ),
            ("not a zip", b"not a zip at all".to_vec()),
        ];
        let mut with_dir = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let opts = SimpleFileOptions::default();
        with_dir.start_file(GUI_EXE_NAME, opts).unwrap();
        with_dir.write_all(b"MZ").unwrap();
        with_dir.start_file(CLI_EXE_NAME, opts).unwrap();
        with_dir.write_all(b"MZ").unwrap();
        with_dir.add_directory("payload", opts).unwrap();
        let with_dir = with_dir.finish().unwrap().into_inner();

        let mut with_link = zip::ZipWriter::new(Cursor::new(Vec::new()));
        with_link.start_file(GUI_EXE_NAME, opts).unwrap();
        with_link.write_all(b"MZ").unwrap();
        with_link.start_file(CLI_EXE_NAME, opts).unwrap();
        with_link.write_all(b"MZ").unwrap();
        with_link
            .add_symlink("README.md", "../../etc/passwd", opts)
            .unwrap();
        let with_link = with_link.finish().unwrap().into_inner();

        for (label, bytes) in cases
            .into_iter()
            .chain([("directory entry", with_dir), ("symlink", with_link)])
        {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join(CLI_EXE_NAME), b"MZold").unwrap();
            assert!(
                apply_release_zip_to_dir(&bytes, dir.path(), None).is_err(),
                "{label} must be rejected"
            );
            assert_eq!(
                names_in(dir.path()),
                BTreeSet::from([CLI_EXE_NAME.to_string()]),
                "{label} touched the install dir"
            );
            assert_eq!(read(dir.path(), CLI_EXE_NAME), b"MZold");
        }
    }

    #[test]
    fn failed_swap_rolls_back_already_swapped_files() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path();
        fs::write(install.join(GUI_EXE_NAME), b"MZold-gui").unwrap();
        fs::write(install.join(CLI_EXE_NAME), b"MZold-cli").unwrap();
        fs::write(install.join("README.md"), b"old readme").unwrap();
        // ap-patch.exe sorts last; block its transaction backup name so moving it aside fails
        // after README.md and ap-patch-gui.exe were already swapped.
        let blocker = format!("{TX_BACKUP_PREFIX}{}.{CLI_EXE_NAME}", std::process::id());
        fs::create_dir_all(install.join(&blocker).join("keep")).unwrap();
        let mut expected = names_in(install);
        expected.insert(UPDATE_LOCK_FILENAME.to_string());

        assert!(apply_release_zip_to_dir(&release_zip(), install, Some(GUI_EXE_NAME)).is_err());
        assert_eq!(read(install, GUI_EXE_NAME), b"MZold-gui");
        assert_eq!(read(install, CLI_EXE_NAME), b"MZold-cli");
        assert_eq!(read(install, "README.md"), b"old readme");
        assert_eq!(names_in(install), expected);
    }

    #[test]
    fn cleanup_leaves_user_old_files_and_active_update_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let install = dir.path();
        fs::write(install.join(GUI_EXE_NAME), b"MZ").unwrap();
        fs::write(install.join(format!("{GUI_EXE_NAME}.old")), b"user backup").unwrap();
        fs::write(
            install.join(format!("{BACKUP_PREFIX}{GUI_EXE_NAME}")),
            b"MZ",
        )
        .unwrap();
        fs::write(
            install.join(format!("{BACKUP_PID_PREFIX}4242.{GUI_EXE_NAME}")),
            b"MZ",
        )
        .unwrap();
        fs::write(install.join(format!("{BACKUP_PREFIX}orphan.txt")), b"keep").unwrap();
        let staging = format!("{STAGING_PREFIX}999999999");
        fs::create_dir_all(install.join(&staging).join("x")).unwrap();

        // While another update holds the lock, both startup cleanup and concurrent apply skip/fail.
        let lock = UpdateLock::try_acquire(install).unwrap().unwrap();
        cleanup_stale_update_files(install);
        assert!(install.join(&staging).is_dir());
        assert!(install
            .join(format!("{BACKUP_PREFIX}{GUI_EXE_NAME}"))
            .is_file());
        assert!(matches!(
            apply_release_zip_to_dir(&release_zip(), install, None),
            Err(PatchError::Recovery(_))
        ));
        drop(lock);

        // Once the lock is released, owned backups with replacements and stale staging are removed,
        // while user-created `<name>.old` files and orphan updater backups remain intact.
        cleanup_stale_update_files(install);
        assert_eq!(
            names_in(install),
            BTreeSet::from([
                GUI_EXE_NAME.to_string(),
                format!("{GUI_EXE_NAME}.old"),
                format!("{BACKUP_PREFIX}orphan.txt"),
                UPDATE_LOCK_FILENAME.to_string(),
            ])
        );
        cleanup_stale_update_files(&install.join("does-not-exist"));
    }

    #[test]
    fn rollback_reports_surviving_backup_paths_and_cleanup_preserves_them() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir
            .path()
            .join(format!("{TX_BACKUP_PREFIX}{}.a.exe", std::process::id()));
        let target = dir.path().join("a.exe");
        fs::write(&backup, b"MZold").unwrap();
        // Blocking target with a non-empty directory prevents rename(backup, target).
        fs::create_dir_all(target.join("block")).unwrap();

        let issues = rollback_swaps(&[SwappedFile {
            target: target.clone(),
            backup: Some(backup.clone()),
        }]);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains(&backup.display().to_string()));
        assert!(backup.is_file());

        // Even if a replacement file exists at target on next launch, startup cleanup must never
        // delete an uncommitted transaction backup.
        fs::remove_dir_all(&target).unwrap();
        fs::write(&target, b"MZpartial").unwrap();
        cleanup_stale_update_files(dir.path());
        assert!(backup.is_file());
    }
}
