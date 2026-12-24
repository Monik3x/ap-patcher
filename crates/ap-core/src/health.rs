use crate::engine::{evaluate_build_drift, BuildDrift};
use crate::error::{PatchError, Result};
use crate::hash::{crc32, file_size_and_crc32, file_size_and_sha256, file_size_crc32_and_sha256};
use crate::tx::{
    FilePatchRecord, InstallReceipt, TransactionManager, RECEIPT_FILENAME, REPAIR_JOURNAL_FILENAME,
    TRANSACTION_FILENAME,
};
use crate::yooasset::{
    discover_package_manifests, list_temp_part_files, observe_active_packages, rel_posix,
    ManifestOnDisk, YooManifest, KNOWN_YOO_PACKAGES, PIPELINE_SCRIPTABLE,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestSizeMismatch {
    pub path: String,
    pub expected_size: u64,
    pub actual_size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestUnreadableEntry {
    pub path: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestDiffReport {
    pub manifest_path: PathBuf,
    pub total_entries: usize,
    pub checked: usize,
    pub matched: usize,
    pub mismatched: Vec<ManifestSizeMismatch>,
    pub missing: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<ManifestUnreadableEntry>,
}

/// Compare launcher `manifest.json` expected byte sizes against on-disk files without mutating
/// anything. Distinguishes `NotFound` (`missing`) from permission or other I/O errors (`unreadable`).
pub fn diff_manifest_sizes(
    game_root: &Path,
    manifest_path: &Path,
    only_present: bool,
) -> Result<ManifestDiffReport> {
    let raw = fs::read_to_string(manifest_path)?;
    let val: serde_json::Value = serde_json::from_str(&raw)?;
    let files = val
        .get("files")
        .and_then(|v| v.as_array())
        .ok_or_else(|| PatchError::Format("manifest.json missing 'files' array".into()))?;

    let mut checked = 0usize;
    let mut matched = 0usize;
    let mut mismatched = Vec::new();
    let mut missing = Vec::new();
    let mut unreadable = Vec::new();

    for entry in files {
        let raw_path = entry
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or_else(|| PatchError::Format("manifest entry missing 'path'".into()))?;
        let rel = raw_path.trim_start_matches(['/', '\\']);
        let norm = rel.replace('\\', "/");
        let expected_size = match entry.get("size") {
            Some(serde_json::Value::Number(n)) => n
                .as_u64()
                .ok_or_else(|| PatchError::Format(format!("invalid numeric size for '{rel}'")))?,
            Some(serde_json::Value::String(s)) => s.parse::<u64>().map_err(|e| {
                PatchError::Format(format!("invalid string size '{s}' for '{rel}': {e}"))
            })?,
            _ => {
                return Err(PatchError::Format(format!(
                    "manifest entry '{rel}' missing 'size'"
                )))
            }
        };

        let full = game_root.join(rel);
        match fs::metadata(&full) {
            Ok(meta) if meta.is_file() => {
                checked += 1;
                let actual_size = meta.len();
                if actual_size == expected_size {
                    matched += 1;
                } else {
                    mismatched.push(ManifestSizeMismatch {
                        path: norm,
                        expected_size,
                        actual_size,
                    });
                }
            }
            Ok(_) => {
                unreadable.push(ManifestUnreadableEntry {
                    path: norm,
                    error: "path exists but is not a regular file".into(),
                });
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if !only_present {
                    missing.push(norm);
                }
            }
            Err(e) => {
                unreadable.push(ManifestUnreadableEntry {
                    path: norm,
                    error: e.to_string(),
                });
            }
        }
    }

    Ok(ManifestDiffReport {
        manifest_path: manifest_path.to_path_buf(),
        total_entries: files.len(),
        checked,
        matched,
        mismatched,
        missing,
        unreadable,
    })
}

#[derive(Debug, Clone, Copy, Default)]
pub struct HealthCheckOptions {
    /// When true, also CRC-verify untouched `StreamingAssets/` archives (can scan tens of GBs).
    /// When false (default), shipped archives are verified by presence + exact byte size while
    /// all `.res/<pkg>/BundleFiles/` cache overrides and all receipt-tracked files are full-hashed.
    pub verify_shipped_crc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptFileState {
    MatchesPatched,
    MatchesOriginal,
    MissingCacheFile,
    MissingShippedFile,
    ModifiedExternally,
    Unreadable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptFileHealth {
    pub relative_path: String,
    pub role: String,
    pub state: ReceiptFileState,
    pub backup_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceiptHealthReport {
    pub source: String,
    pub language: String,
    pub data_revision: String,
    pub total_files: usize,
    pub matched_patched: usize,
    pub matched_original: usize,
    pub missing_cache_files: usize,
    pub missing_shipped_files: usize,
    pub modified_externally: usize,
    pub backup_errors: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<ReceiptFileHealth>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchiveIssueKind {
    CacheCrcMismatch,
    CacheSizeMismatch,
    ShippedCrcMismatch,
    ShippedSizeMismatch,
    PendingTempDownloadVerified,
    PendingTempDownloadIncomplete,
    Missing,
    Ambiguous,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveHealthIssue {
    pub package: String,
    pub pack_index: Option<usize>,
    pub expected_filename: Option<String>,
    pub relative_path: Option<String>,
    pub kind: ArchiveIssueKind,
    pub expected_size: u64,
    pub expected_crc32: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_crc32: Option<u32>,
    /// True when the active manifest's base-38 pack record proves this exact physical filename.
    pub proven_target: bool,
    /// True when a shipped copy of the same filename exists under `StreamingAssets/`.
    pub shipped_copy_present: bool,
    pub healable_from_backups: bool,
    #[serde(default)]
    pub dirty_bundle_count: usize,
    #[serde(default)]
    pub missing_donor_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageHealthReport {
    pub package: String,
    pub active_version: Option<String>,
    pub active_manifest_path: Option<String>,
    pub active_manifest_is_receipt_patched: bool,
    pub total_archives: usize,
    pub ok_archives: usize,
    pub patched_healthy_archives: usize,
    pub cache_overrides_checked: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manifest_errors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub temp_part_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<ArchiveHealthIssue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverallHealth {
    HealthyStock,
    HealthyPatched,
    GameUpdated,
    AttentionNeeded,
    Interrupted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallHealthReport {
    pub game_root: PathBuf,
    pub valid_game_layout: bool,
    pub overall: OverallHealth,
    pub assembly_sha256: Option<String>,
    pub interrupted_transaction: bool,
    pub repair_journal_present: bool,
    pub build_drift: BuildDrift,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_diff: Option<ManifestDiffReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_diff_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ReceiptHealthReport>,
    pub packages: Vec<PackageHealthReport>,
}

impl InstallHealthReport {
    pub fn total_archive_issues(&self) -> usize {
        self.packages.iter().map(|p| p.issues.len()).sum()
    }

    pub fn total_healable_archives(&self) -> usize {
        self.packages
            .iter()
            .flat_map(|p| &p.issues)
            .filter(|i| i.healable_from_backups)
            .count()
    }
}

/// Verified clean sub-bundle donor located in `.ap-patcher-state/originals/` (or an untouched
/// game pack matching the recorded SHA-256).
#[derive(Debug, Clone)]
pub(crate) struct DonorSliceRef {
    pub(crate) source_path: PathBuf,
    pub(crate) pack_offset: usize,
    pub(crate) size: usize,
    pub(crate) crc32: u32,
}

#[derive(Debug, Clone)]
enum DonorSlot {
    Unique(DonorSliceRef),
    Ambiguous,
}

/// Read-only index of verified original sub-bundle slices keyed by `(file_size, crc32)`.
#[derive(Debug, Default)]
pub(crate) struct DonorIndex {
    slots: HashMap<(u64, u32), DonorSlot>,
    pub(crate) donor_count: usize,
    pub(crate) donor_boundary_warning: Option<String>,
}

impl DonorIndex {
    pub(crate) fn build_for_package(
        game_root: &Path,
        state_dir: &Path,
        package: &str,
        receipt: Option<&InstallReceipt>,
        all_manifests_for_pkg: &[ManifestOnDisk],
        active_version: Option<&str>,
    ) -> Self {
        let mut idx = Self::default();
        let Some(receipt) = receipt else {
            return idx;
        };

        let tx = TransactionManager::new(game_root, state_dir);
        let mut verified_pack_cache: HashMap<PathBuf, Option<String>> = HashMap::new();

        // 1. Primary path: explicit `patched_slices` stored in the receipt (works even when the
        //    game update deleted the old build's manifest).
        let pkg_slices: Vec<_> = receipt
            .patched_slices
            .iter()
            .filter(|s| s.package == package)
            .collect();
        if !pkg_slices.is_empty() {
            let mut loaded_packs: HashMap<PathBuf, Vec<u8>> = HashMap::new();
            for slice in pkg_slices {
                let Some(source_path) = resolve_verified_donor_pack(
                    game_root,
                    &tx,
                    &slice.pack_relative_path,
                    &slice.original_pack_sha256,
                    &mut verified_pack_cache,
                ) else {
                    continue;
                };
                let bytes = match loaded_packs.entry(source_path.clone()) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => match fs::read(&source_path) {
                        Ok(b) => e.insert(b),
                        Err(_) => continue,
                    },
                };
                let off = slice.pack_offset as usize;
                let sz = slice.original_size as usize;
                if let Some(end) = off.checked_add(sz) {
                    if end <= bytes.len() && crc32(&bytes[off..end]) == slice.original_crc32 {
                        idx.insert_slice(
                            DonorSliceRef {
                                source_path,
                                pack_offset: off,
                                size: sz,
                                crc32: slice.original_crc32,
                            },
                            &bytes[off..end],
                        );
                    }
                }
            }
            return idx;
        }

        // 2. Legacy receipt fallback: pair verified pack backups with an older manifest (either
        //    from a backed-up `manifest_<pkg>` snapshot or an older on-disk manifest for `package`).
        let mut old_manifests: Vec<YooManifest> = Vec::new();
        let manifest_role = format!("manifest_{package}");
        for rec in &receipt.files {
            if rec.role == manifest_role && !rec.originally_absent && !rec.backup_name.is_empty() {
                let Ok(bak_path) = tx.resolve_backup_path(&rec.backup_name) else {
                    continue;
                };
                if verify_file_sha_cached(&bak_path, &rec.original_sha256, &mut verified_pack_cache)
                {
                    if let Ok(raw) = fs::read(&bak_path) {
                        if let Ok(m) = YooManifest::parse(&raw) {
                            old_manifests.push(m);
                        }
                    }
                }
            }
        }
        for cand in all_manifests_for_pkg {
            if active_version != Some(cand.manifest.package_version.as_str()) {
                old_manifests.push(cand.manifest.clone());
            }
        }

        if old_manifests.is_empty() {
            let pkg_frag = format!("/{package}/");
            let has_pack_backups = receipt
                .files
                .iter()
                .any(|f| !f.originally_absent && f.relative_path.contains(&pkg_frag));
            if has_pack_backups {
                idx.donor_boundary_warning = Some(format!(
                    "legacy receipt has pack backups for '{package}' without patched_slices or a previous manifest; donor sub-bundle boundaries are unavailable"
                ));
            }
            return idx;
        }

        let pkg_frag = format!("/{package}/");
        for rec in &receipt.files {
            if rec.originally_absent
                || rec.backup_name.is_empty()
                || !rec.relative_path.contains(&pkg_frag)
                || !rec.relative_path.ends_with(".r")
            {
                continue;
            }
            let Ok(bak_path) = tx.resolve_backup_path(&rec.backup_name) else {
                continue;
            };
            if !verify_file_sha_cached(&bak_path, &rec.original_sha256, &mut verified_pack_cache) {
                continue;
            }
            let Ok(pack_bytes) = fs::read(&bak_path) else {
                continue;
            };
            let pack_crc = crc32(&pack_bytes);
            let pack_size = pack_bytes.len() as u64;
            let bak_fname = Path::new(&rec.relative_path)
                .file_name()
                .and_then(|n| n.to_str());

            for old_m in &old_manifests {
                if old_m.pipeline != PIPELINE_SCRIPTABLE || old_m.pack_files.is_empty() {
                    continue;
                }
                let matched_pack_idx = old_m.pack_files.iter().position(|pf| {
                    pf.size == pack_size
                        && pf.crc32 == pack_crc
                        && (pf.filename().as_deref().is_none()
                            || pf.filename().as_deref() == bak_fname)
                });
                let Some(p_idx) = matched_pack_idx else {
                    continue;
                };
                for b in &old_m.bundles {
                    if b.pack_file_index as usize != p_idx {
                        continue;
                    }
                    let off = b.pack_offset as usize;
                    let sz = b.file_size as usize;
                    if let Some(end) = off.checked_add(sz) {
                        if end <= pack_bytes.len() && crc32(&pack_bytes[off..end]) == b.crc32 {
                            idx.insert_slice(
                                DonorSliceRef {
                                    source_path: bak_path.clone(),
                                    pack_offset: off,
                                    size: sz,
                                    crc32: b.crc32,
                                },
                                &pack_bytes[off..end],
                            );
                        }
                    }
                }
            }
        }
        idx
    }

    fn insert_slice(&mut self, slice: DonorSliceRef, slice_bytes: &[u8]) {
        let key = (slice.size as u64, slice.crc32);
        match self.slots.get(&key) {
            None => {
                self.slots.insert(key, DonorSlot::Unique(slice));
                self.donor_count += 1;
            }
            Some(DonorSlot::Ambiguous) => {}
            Some(DonorSlot::Unique(existing)) => {
                // Only keep if byte-identical; reject distinct donor bytes colliding on (size, crc32).
                let same_bytes = read_slice_bytes(existing)
                    .map(|b| b.as_slice() == slice_bytes)
                    .unwrap_or(false);
                if !same_bytes {
                    self.slots.insert(key, DonorSlot::Ambiguous);
                }
            }
        }
    }

    pub(crate) fn get_unique(&self, size: u64, expected_crc: u32) -> Option<&DonorSliceRef> {
        match self.slots.get(&(size, expected_crc)) {
            Some(DonorSlot::Unique(s)) => Some(s),
            _ => None,
        }
    }
}

pub(crate) fn read_slice_bytes(donor: &DonorSliceRef) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(&donor.source_path)?;
    f.seek(SeekFrom::Start(donor.pack_offset as u64))?;
    let mut buf = vec![0u8; donor.size];
    f.read_exact(&mut buf)?;
    if crc32(&buf) != donor.crc32 {
        return Err(PatchError::ChecksumMismatch {
            target: donor.source_path.display().to_string(),
            expected: format!("0x{:08x}", donor.crc32),
            actual: format!("0x{:08x}", crc32(&buf)),
        });
    }
    Ok(buf)
}

fn verify_file_sha_cached(
    path: &Path,
    expected_sha: &str,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> bool {
    let actual = cache
        .entry(path.to_path_buf())
        .or_insert_with(|| file_size_and_sha256(path).ok().map(|(_, s)| s));
    actual.as_deref() == Some(expected_sha)
}

fn resolve_verified_donor_pack(
    game_root: &Path,
    tx: &TransactionManager,
    pack_rel: &str,
    expected_sha: &str,
    cache: &mut HashMap<PathBuf, Option<String>>,
) -> Option<PathBuf> {
    if let Ok(bak) = tx.resolve_backup_path(&format!("{expected_sha}.bak")) {
        if bak.is_file() && verify_file_sha_cached(&bak, expected_sha, cache) {
            return Some(bak);
        }
    }
    let live = game_root.join(pack_rel);
    if live.is_file() && verify_file_sha_cached(&live, expected_sha, cache) {
        return Some(live);
    }
    None
}

#[derive(Debug)]
pub(crate) struct PackHealOutcome {
    pub(crate) healable: bool,
    pub(crate) dirty_bundles: usize,
    pub(crate) missing_donors: usize,
    pub(crate) healed_bytes: Option<Vec<u8>>,
    pub(crate) reason: Option<String>,
}

/// Attempt to rebuild a same-size CRC-mismatched packed `.r` archive in memory by replacing only
/// dirty sub-bundle slices with verified clean donors from `donor_index`.
/// Succeeds (`healable == true`) ONLY if all slice bounds are valid and non-conflicting AND the
/// rebuilt full pack matches `expected_pack_crc` byte-for-byte.
pub(crate) fn plan_pack_slice_heal(
    pack_bytes: &[u8],
    manifest: &YooManifest,
    pack_idx: usize,
    expected_pack_crc: u32,
    donor_index: &DonorIndex,
    keep_healed_bytes: bool,
) -> PackHealOutcome {
    if manifest.pipeline != PIPELINE_SCRIPTABLE || pack_idx >= manifest.pack_files.len() {
        return PackHealOutcome {
            healable: false,
            dirty_bundles: 0,
            missing_donors: 0,
            healed_bytes: None,
            reason: Some("not a ScriptableBuildPipeline pack".into()),
        };
    }

    let mut dirty_slices: Vec<(usize, usize, u32)> = Vec::new();
    for b in &manifest.bundles {
        if b.pack_file_index as usize != pack_idx {
            continue;
        }
        let off = b.pack_offset as usize;
        let sz = b.file_size as usize;
        let Some(end) = off.checked_add(sz) else {
            return PackHealOutcome {
                healable: false,
                dirty_bundles: 0,
                missing_donors: 0,
                healed_bytes: None,
                reason: Some("manifest bundle slice offset overflow".into()),
            };
        };
        if end > pack_bytes.len() {
            return PackHealOutcome {
                healable: false,
                dirty_bundles: 0,
                missing_donors: 0,
                healed_bytes: None,
                reason: Some("manifest bundle slice exceeds pack length".into()),
            };
        }
        if crc32(&pack_bytes[off..end]) != b.crc32 {
            dirty_slices.push((off, sz, b.crc32));
        }
    }

    if dirty_slices.is_empty() {
        return PackHealOutcome {
            healable: false,
            dirty_bundles: 0,
            missing_donors: 0,
            healed_bytes: None,
            reason: Some(
                "all manifest sub-bundle slices matched CRC32, yet whole-pack CRC32 still mismatched"
                    .into(),
            ),
        };
    }

    // Deduplicate identical ranges and reject overlapping conflicting ranges.
    dirty_slices.sort_unstable();
    let mut normalized: Vec<(usize, usize, u32)> = Vec::with_capacity(dirty_slices.len());
    for (off, sz, crc) in dirty_slices {
        if let Some(&(prev_off, prev_sz, prev_crc)) = normalized.last() {
            if prev_off == off && prev_sz == sz {
                if prev_crc != crc {
                    return PackHealOutcome {
                        healable: false,
                        dirty_bundles: normalized.len(),
                        missing_donors: 0,
                        healed_bytes: None,
                        reason: Some("conflicting manifest CRC32 for identical slice range".into()),
                    };
                }
                continue;
            }
            if off < prev_off + prev_sz {
                return PackHealOutcome {
                    healable: false,
                    dirty_bundles: normalized.len(),
                    missing_donors: 0,
                    healed_bytes: None,
                    reason: Some("overlapping dirty bundle slice ranges in manifest".into()),
                };
            }
        }
        normalized.push((off, sz, crc));
    }

    let dirty_bundles = normalized.len();
    let mut missing_donors = 0usize;
    let mut replacements: Vec<(usize, Vec<u8>)> = Vec::with_capacity(dirty_bundles);

    for (off, sz, want_crc) in &normalized {
        match donor_index.get_unique(*sz as u64, *want_crc) {
            Some(donor) => match read_slice_bytes(donor) {
                Ok(bytes) => replacements.push((*off, bytes)),
                Err(_) => missing_donors += 1,
            },
            None => missing_donors += 1,
        }
    }

    if missing_donors > 0 {
        return PackHealOutcome {
            healable: false,
            dirty_bundles,
            missing_donors,
            healed_bytes: None,
            reason: donor_index.donor_boundary_warning.clone().or_else(|| {
                Some(format!(
                    "{missing_donors}/{dirty_bundles} dirty sub-bundle(s) have no verified backup donor"
                ))
            }),
        };
    }

    let mut rebuilt = pack_bytes.to_vec();
    for (off, bytes) in replacements {
        rebuilt[off..off + bytes.len()].copy_from_slice(&bytes);
    }
    let rebuilt_crc = crc32(&rebuilt);
    if rebuilt_crc != expected_pack_crc {
        return PackHealOutcome {
            healable: false,
            dirty_bundles,
            missing_donors: 0,
            healed_bytes: None,
            reason: Some(format!(
                "rebuilt pack CRC32 0x{rebuilt_crc:08x} still does not match manifest 0x{expected_pack_crc:08x}"
            )),
        };
    }

    PackHealOutcome {
        healable: true,
        dirty_bundles,
        missing_donors: 0,
        healed_bytes: keep_healed_bytes.then_some(rebuilt),
        reason: None,
    }
}

fn verify_receipt_health(
    game_root: &Path,
    state_dir: &Path,
    receipt: &InstallReceipt,
) -> ReceiptHealthReport {
    let tx = TransactionManager::new(game_root, state_dir);
    let mut backup_digests: HashMap<String, Option<String>> = HashMap::new();

    let mut matched_patched = 0usize;
    let mut matched_original = 0usize;
    let mut missing_cache_files = 0usize;
    let mut missing_shipped_files = 0usize;
    let mut modified_externally = 0usize;
    let mut backup_errors = 0usize;
    let mut issues = Vec::new();

    for rec in &receipt.files {
        let backup_ok = if rec.originally_absent {
            true
        } else {
            backup_digests
                .entry(rec.backup_name.clone())
                .or_insert_with(|| {
                    tx.resolve_backup_path(&rec.backup_name)
                        .ok()
                        .and_then(|bak_path| file_size_and_sha256(&bak_path).ok())
                        .map(|(_, sha)| sha)
                })
                .as_deref()
                == Some(rec.original_sha256.as_str())
        };
        if !backup_ok {
            backup_errors += 1;
        }

        let full = game_root.join(&rec.relative_path);
        let (state, detail) = match fs::metadata(&full) {
            Ok(meta) if meta.is_file() => match file_size_and_sha256(&full) {
                Ok((_, sha)) => {
                    if sha == rec.patched_sha256 {
                        matched_patched += 1;
                        (ReceiptFileState::MatchesPatched, None)
                    } else if !rec.originally_absent && sha == rec.original_sha256 {
                        matched_original += 1;
                        (ReceiptFileState::MatchesOriginal, None)
                    } else {
                        modified_externally += 1;
                        (
                            ReceiptFileState::ModifiedExternally,
                            Some(format!(
                                "on-disk SHA-256 {} differs from receipt",
                                &sha[..12]
                            )),
                        )
                    }
                }
                Err(e) => (ReceiptFileState::Unreadable, Some(e.to_string())),
            },
            Ok(_) => (
                ReceiptFileState::Unreadable,
                Some("target path is not a regular file".into()),
            ),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if rec.relative_path.starts_with("AzurPromiliaJP_Data/.res/") {
                    missing_cache_files += 1;
                    (
                        ReceiptFileState::MissingCacheFile,
                        Some("cache file removed (typical after a game update)".into()),
                    )
                } else if rec.originally_absent {
                    matched_original += 1;
                    (ReceiptFileState::MatchesOriginal, None)
                } else {
                    missing_shipped_files += 1;
                    (
                        ReceiptFileState::MissingShippedFile,
                        Some("shipped file missing on disk".into()),
                    )
                }
            }
            Err(e) => (ReceiptFileState::Unreadable, Some(e.to_string())),
        };

        if state != ReceiptFileState::MatchesPatched || !backup_ok {
            issues.push(ReceiptFileHealth {
                relative_path: rec.relative_path.clone(),
                role: rec.role.clone(),
                state,
                backup_ok,
                detail: if !backup_ok {
                    Some(format!(
                        "backup snapshot '{}' is missing or failed SHA-256 verification",
                        rec.backup_name
                    ))
                } else {
                    detail
                },
            });
        }
    }

    let mut total_files = receipt.files.len();
    if let Some(hotfix) = &receipt.hotfix_backup {
        if let Err(e) = crate::hotfix::check_backup(hotfix) {
            total_files += hotfix.files.len().max(1);
            issues.push(ReceiptFileHealth {
                relative_path: "CodeRes/HybridCLR/HotfixDlls".into(),
                role: "kibo_hud_hotfix".into(),
                state: ReceiptFileState::Unreadable,
                backup_ok: false,
                detail: Some(e.to_string()),
            });
        } else {
            total_files += hotfix.files.len();
            for rec in &hotfix.files {
                let backup_ok = if rec.originally_absent {
                    true
                } else {
                    backup_digests
                        .entry(rec.backup_name.clone())
                        .or_insert_with(|| {
                            tx.resolve_backup_path(&rec.backup_name)
                                .ok()
                                .and_then(|bak_path| file_size_and_sha256(&bak_path).ok())
                                .map(|(_, sha)| sha)
                        })
                        .as_deref()
                        == Some(rec.original_sha256.as_str())
                };
                if !backup_ok {
                    backup_errors += 1;
                }

                let full = hotfix.hotfix_dir.join(&rec.name);
                let (state, detail) = match fs::symlink_metadata(&full) {
                    Ok(meta) if !is_symlink_or_reparse_point(&meta) && meta.is_file() => {
                        match file_size_and_sha256(&full) {
                            Ok((_, sha)) => {
                                if sha == rec.patched_sha256 {
                                    matched_patched += 1;
                                    (ReceiptFileState::MatchesPatched, None)
                                } else if !rec.originally_absent && sha == rec.original_sha256 {
                                    matched_original += 1;
                                    (ReceiptFileState::MatchesOriginal, None)
                                } else {
                                    modified_externally += 1;
                                    (
                                        ReceiptFileState::ModifiedExternally,
                                        Some(format!(
                                            "on-disk SHA-256 {} differs from receipt",
                                            &sha[..12]
                                        )),
                                    )
                                }
                            }
                            Err(e) => (ReceiptFileState::Unreadable, Some(e.to_string())),
                        }
                    }
                    Ok(_) => (
                        ReceiptFileState::Unreadable,
                        Some("hotfix target is a link or not a regular file".into()),
                    ),
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        if rec.originally_absent {
                            matched_original += 1;
                            (
                                ReceiptFileState::MatchesOriginal,
                                Some("deployed hotfix file is missing on disk".into()),
                            )
                        } else {
                            missing_shipped_files += 1;
                            (
                                ReceiptFileState::MissingShippedFile,
                                Some("hotfix file missing on disk".into()),
                            )
                        }
                    }
                    Err(e) => (ReceiptFileState::Unreadable, Some(e.to_string())),
                };

                if state != ReceiptFileState::MatchesPatched || !backup_ok {
                    issues.push(ReceiptFileHealth {
                        relative_path: format!("CodeRes/HybridCLR/HotfixDlls/{}", rec.name),
                        role: "kibo_hud_hotfix".into(),
                        state,
                        backup_ok,
                        detail: if !backup_ok {
                            Some(format!(
                                "backup snapshot '{}' is missing or failed SHA-256 verification",
                                rec.backup_name
                            ))
                        } else {
                            detail
                        },
                    });
                }
            }
        }
    }

    ReceiptHealthReport {
        source: receipt.source.clone().unwrap_or_else(|| "lani27".into()),
        language: receipt.language.clone(),
        data_revision: receipt.data_revision.clone(),
        total_files,
        matched_patched,
        matched_original,
        missing_cache_files,
        missing_shipped_files,
        modified_externally,
        backup_errors,
        issues,
    }
}

fn index_r_files_in_dir(dir: &Path) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("r") {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                map.insert(name.to_string(), p);
            }
        }
    }
    map
}

fn index_temp_files_in_dir(dir: &Path) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                map.insert(name.to_string(), p);
            }
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn inspect_single_package(
    game_root: &Path,
    data_dir: &Path,
    state_dir: &Path,
    package: &str,
    receipt: Option<&InstallReceipt>,
    receipt_by_path: &HashMap<&str, &FilePatchRecord>,
    is_game_updated: bool,
    opts: HealthCheckOptions,
) -> Option<PackageHealthReport> {
    let cache_pkg_dir = data_dir.join(".res").join(package);
    let shipped_pkg_dir = data_dir.join("StreamingAssets").join(".res").join(package);
    if !cache_pkg_dir.is_dir() && !shipped_pkg_dir.is_dir() {
        return None;
    }

    let disc = match discover_package_manifests(data_dir, package) {
        Ok(d) => d,
        Err(e) => {
            return Some(PackageHealthReport {
                package: package.to_string(),
                active_version: None,
                active_manifest_path: None,
                active_manifest_is_receipt_patched: false,
                total_archives: 0,
                ok_archives: 0,
                patched_healthy_archives: 0,
                cache_overrides_checked: 0,
                manifest_errors: vec![e.to_string()],
                temp_part_files: list_temp_part_files(data_dir, package),
                issues: Vec::new(),
            });
        }
    };

    let mut manifest_errors: Vec<String> = disc
        .errors
        .iter()
        .map(|e| format!("{}: {}", rel_posix(game_root, &e.bytes_path), e.error))
        .collect();
    let temp_part_files = list_temp_part_files(data_dir, package);

    // If any manifest in this package failed verification, we cannot safely promote an older
    // candidate as the active manifest; report the manifest error(s) directly.
    if !manifest_errors.is_empty() {
        return Some(PackageHealthReport {
            package: package.to_string(),
            active_version: None,
            active_manifest_path: None,
            active_manifest_is_receipt_patched: false,
            total_archives: 0,
            ok_archives: 0,
            patched_healthy_archives: 0,
            cache_overrides_checked: 0,
            manifest_errors,
            temp_part_files,
            issues: Vec::new(),
        });
    }

    let Some(active) = disc.manifests.first() else {
        manifest_errors.push(format!(
            "no YooAsset manifest (.bytes + .hash) found in package '{package}'"
        ));
        return Some(PackageHealthReport {
            package: package.to_string(),
            active_version: None,
            active_manifest_path: None,
            active_manifest_is_receipt_patched: false,
            total_archives: 0,
            ok_archives: 0,
            patched_healthy_archives: 0,
            cache_overrides_checked: 0,
            manifest_errors,
            temp_part_files,
            issues: Vec::new(),
        });
    };

    let active_manifest_rel = rel_posix(game_root, &active.bytes_path);
    let active_manifest_is_receipt_patched = receipt_by_path
        .get(active_manifest_rel.as_str())
        .map(|rec| {
            file_size_and_sha256(&active.bytes_path)
                .map(|(_, sha)| sha == rec.patched_sha256)
                .unwrap_or(false)
        })
        .unwrap_or(false);

    let cache_dir = cache_pkg_dir.join("BundleFiles");
    let cache_files = index_r_files_in_dir(&cache_dir);
    let mut shipped_files = index_r_files_in_dir(&shipped_pkg_dir);
    for (k, v) in index_r_files_in_dir(&shipped_pkg_dir.join("BundleFiles")) {
        shipped_files.entry(k).or_insert(v);
    }
    let temp_files = index_temp_files_in_dir(&cache_pkg_dir.join("TempFiles"));

    let use_pack_records = !active.manifest.pack_files.is_empty();
    let total_archives = if use_pack_records {
        active.manifest.pack_files.len()
    } else {
        active.manifest.bundles.len()
    };

    let mut donor_index: Option<DonorIndex> = None;
    let mut ok_archives = 0usize;
    let mut patched_healthy_archives = 0usize;
    let mut cache_overrides_checked = 0usize;
    let mut issues = Vec::new();

    // Pre-index fallback map by size ONLY if any archive record lacks a decoded base-38 filename.
    let mut fallback_by_size: Option<HashMap<u64, Vec<(bool, PathBuf)>>> = None;

    for idx in 0..total_archives {
        let (expected_filename, expected_size, expected_crc, pack_idx) = if use_pack_records {
            let pf = &active.manifest.pack_files[idx];
            (pf.filename(), pf.size, pf.crc32, Some(idx))
        } else {
            let b = &active.manifest.bundles[idx];
            (None, b.file_size, b.crc32, None)
        };

        if let Some(ref name) = expected_filename {
            let shipped_path = shipped_files.get(name);
            let shipped_copy_present = shipped_path.is_some();

            if let Some(cache_path) = cache_files.get(name) {
                cache_overrides_checked += 1;
                let rel = rel_posix(game_root, cache_path);
                let rec_opt = receipt_by_path.get(rel.as_str()).copied();

                let hash_res = if rec_opt.is_some() {
                    file_size_crc32_and_sha256(cache_path).map(|(sz, c, s)| (sz, c, Some(s)))
                } else {
                    file_size_and_crc32(cache_path).map(|(sz, c)| (sz, c, None))
                };

                let Ok((actual_size, actual_crc, actual_sha)) = hash_res else {
                    issues.push(ArchiveHealthIssue {
                        package: package.to_string(),
                        pack_index: pack_idx,
                        expected_filename: Some(name.clone()),
                        relative_path: Some(rel),
                        kind: ArchiveIssueKind::CacheCrcMismatch,
                        expected_size,
                        expected_crc32: expected_crc,
                        actual_size: None,
                        actual_crc32: None,
                        proven_target: true,
                        shipped_copy_present,
                        healable_from_backups: false,
                        dirty_bundle_count: 0,
                        missing_donor_count: 0,
                        detail: Some("failed to read cache archive".into()),
                    });
                    continue;
                };

                if !is_game_updated {
                    if let (Some(rec), Some(sha)) = (rec_opt, actual_sha.as_deref()) {
                        if sha == rec.patched_sha256 {
                            patched_healthy_archives += 1;
                            continue;
                        }
                    }
                }

                if actual_size == expected_size && actual_crc == expected_crc {
                    ok_archives += 1;
                    continue;
                }

                let kind = if actual_size != expected_size {
                    ArchiveIssueKind::CacheSizeMismatch
                } else {
                    ArchiveIssueKind::CacheCrcMismatch
                };

                let mut healable = false;
                let mut dirty_bundles = 0usize;
                let mut missing_donors = 0usize;
                let mut detail = if shipped_copy_present {
                    Some("corrupt cache override masks a shipped copy in StreamingAssets".into())
                } else {
                    None
                };

                if kind == ArchiveIssueKind::CacheCrcMismatch
                    && !active_manifest_is_receipt_patched
                    && active.manifest.pipeline == PIPELINE_SCRIPTABLE
                {
                    if let Some(p_idx) = pack_idx {
                        let donors = donor_index.get_or_insert_with(|| {
                            DonorIndex::build_for_package(
                                game_root,
                                state_dir,
                                package,
                                receipt,
                                &disc.manifests,
                                Some(active.manifest.package_version.as_str()),
                            )
                        });
                        if let Ok(pack_bytes) = fs::read(cache_path) {
                            let plan = plan_pack_slice_heal(
                                &pack_bytes,
                                &active.manifest,
                                p_idx,
                                expected_crc,
                                donors,
                                false,
                            );
                            healable = plan.healable;
                            dirty_bundles = plan.dirty_bundles;
                            missing_donors = plan.missing_donors;
                            if plan.reason.is_some() {
                                detail = plan.reason;
                            }
                        }
                    }
                }

                issues.push(ArchiveHealthIssue {
                    package: package.to_string(),
                    pack_index: pack_idx,
                    expected_filename: Some(name.clone()),
                    relative_path: Some(rel),
                    kind,
                    expected_size,
                    expected_crc32: expected_crc,
                    actual_size: Some(actual_size),
                    actual_crc32: Some(actual_crc),
                    proven_target: true,
                    shipped_copy_present,
                    healable_from_backups: healable,
                    dirty_bundle_count: dirty_bundles,
                    missing_donor_count: missing_donors,
                    detail,
                });
                continue;
            }

            if let Some(shipped) = shipped_path {
                let rel = rel_posix(game_root, shipped);
                let rec_opt = receipt_by_path.get(rel.as_str()).copied();
                let meta_len = fs::metadata(shipped).map(|m| m.len()).ok();
                if meta_len != Some(expected_size) {
                    issues.push(ArchiveHealthIssue {
                        package: package.to_string(),
                        pack_index: pack_idx,
                        expected_filename: Some(name.clone()),
                        relative_path: Some(rel),
                        kind: ArchiveIssueKind::ShippedSizeMismatch,
                        expected_size,
                        expected_crc32: expected_crc,
                        actual_size: meta_len,
                        actual_crc32: None,
                        proven_target: true,
                        shipped_copy_present: true,
                        healable_from_backups: false,
                        dirty_bundle_count: 0,
                        missing_donor_count: 0,
                        detail: Some("shipped archive size disagrees with active manifest".into()),
                    });
                    continue;
                }

                if opts.verify_shipped_crc || rec_opt.is_some() {
                    let hash_res = if rec_opt.is_some() {
                        file_size_crc32_and_sha256(shipped).map(|(sz, c, s)| (sz, c, Some(s)))
                    } else {
                        file_size_and_crc32(shipped).map(|(sz, c)| (sz, c, None))
                    };
                    match hash_res {
                        Ok((actual_size, actual_crc, actual_sha)) => {
                            if !is_game_updated {
                                if let (Some(rec), Some(sha)) = (rec_opt, actual_sha.as_deref()) {
                                    if sha == rec.patched_sha256 {
                                        patched_healthy_archives += 1;
                                        continue;
                                    }
                                }
                            }
                            if actual_size == expected_size && actual_crc == expected_crc {
                                ok_archives += 1;
                            } else {
                                issues.push(ArchiveHealthIssue {
                                    package: package.to_string(),
                                    pack_index: pack_idx,
                                    expected_filename: Some(name.clone()),
                                    relative_path: Some(rel),
                                    kind: ArchiveIssueKind::ShippedCrcMismatch,
                                    expected_size,
                                    expected_crc32: expected_crc,
                                    actual_size: Some(actual_size),
                                    actual_crc32: Some(actual_crc),
                                    proven_target: true,
                                    shipped_copy_present: true,
                                    healable_from_backups: false,
                                    dirty_bundle_count: 0,
                                    missing_donor_count: 0,
                                    detail: Some(
                                        "shipped archive CRC32 disagrees with active manifest; run launcher repair"
                                            .into(),
                                    ),
                                });
                            }
                        }
                        Err(e) => {
                            issues.push(ArchiveHealthIssue {
                                package: package.to_string(),
                                pack_index: pack_idx,
                                expected_filename: Some(name.clone()),
                                relative_path: Some(rel),
                                kind: ArchiveIssueKind::ShippedCrcMismatch,
                                expected_size,
                                expected_crc32: expected_crc,
                                actual_size: meta_len,
                                actual_crc32: None,
                                proven_target: true,
                                shipped_copy_present: true,
                                healable_from_backups: false,
                                dirty_bundle_count: 0,
                                missing_donor_count: 0,
                                detail: Some(format!("failed to read shipped archive: {e}")),
                            });
                        }
                    }
                } else {
                    ok_archives += 1;
                }
                continue;
            }

            // Missing from both BundleFiles and StreamingAssets: check TempFiles/<name>.part.
            let part_name = format!("{name}.part");
            if let Some(part_path) = temp_files.get(&part_name) {
                let rel = rel_posix(game_root, part_path);
                let (actual_size, actual_crc, verified) = match file_size_and_crc32(part_path) {
                    Ok((sz, crc)) => (
                        Some(sz),
                        Some(crc),
                        sz == expected_size && crc == expected_crc,
                    ),
                    Err(_) => (None, None, false),
                };
                issues.push(ArchiveHealthIssue {
                    package: package.to_string(),
                    pack_index: pack_idx,
                    expected_filename: Some(name.clone()),
                    relative_path: Some(rel),
                    kind: if verified {
                        ArchiveIssueKind::PendingTempDownloadVerified
                    } else {
                        ArchiveIssueKind::PendingTempDownloadIncomplete
                    },
                    expected_size,
                    expected_crc32: expected_crc,
                    actual_size,
                    actual_crc32: actual_crc,
                    proven_target: true,
                    shipped_copy_present: false,
                    healable_from_backups: false,
                    dirty_bundle_count: 0,
                    missing_donor_count: 0,
                    detail: Some(if verified {
                        "complete verified download waiting in TempFiles; launch the game once so YooAsset commits it".into()
                    } else {
                        "incomplete download in TempFiles; launch the game once so YooAsset finishes downloading it".into()
                    }),
                });
            } else {
                issues.push(ArchiveHealthIssue {
                    package: package.to_string(),
                    pack_index: pack_idx,
                    expected_filename: Some(name.clone()),
                    relative_path: None,
                    kind: ArchiveIssueKind::Missing,
                    expected_size,
                    expected_crc32: expected_crc,
                    actual_size: None,
                    actual_crc32: None,
                    proven_target: true,
                    shipped_copy_present: false,
                    healable_from_backups: false,
                    dirty_bundle_count: 0,
                    missing_donor_count: 0,
                    detail: Some("archive missing from BundleFiles and StreamingAssets".into()),
                });
            }
            continue;
        }

        // Fallback for synthetic manifests whose `raw_fields` do not encode a base-38 filename.
        let by_size = fallback_by_size.get_or_insert_with(|| {
            let mut m: HashMap<u64, Vec<(bool, PathBuf)>> = HashMap::new();
            for p in cache_files.values() {
                if let Ok(meta) = fs::metadata(p) {
                    m.entry(meta.len()).or_default().push((true, p.clone()));
                }
            }
            for p in shipped_files.values() {
                if let Ok(meta) = fs::metadata(p) {
                    m.entry(meta.len()).or_default().push((false, p.clone()));
                }
            }
            m
        });

        let mut matched = false;
        let mut patched = false;
        let mut cache_mismatches: Vec<(String, u32)> = Vec::new();
        if let Some(cands) = by_size.get(&expected_size) {
            for (is_cache, path) in cands {
                let rel = rel_posix(game_root, path);
                let rec_opt = receipt_by_path.get(rel.as_str()).copied();
                if let Ok((_, crc, sha)) = if rec_opt.is_some() {
                    file_size_crc32_and_sha256(path).map(|(sz, c, s)| (sz, c, Some(s)))
                } else {
                    file_size_and_crc32(path).map(|(sz, c)| (sz, c, None))
                } {
                    if !is_game_updated {
                        if let (Some(rec), Some(s)) = (rec_opt, sha.as_deref()) {
                            if s == rec.patched_sha256 {
                                patched = true;
                                break;
                            }
                        }
                    }
                    if crc == expected_crc {
                        matched = true;
                        break;
                    }
                    if *is_cache {
                        cache_mismatches.push((rel, crc));
                    }
                }
            }
        }
        if patched {
            patched_healthy_archives += 1;
        } else if matched {
            ok_archives += 1;
        } else if !cache_mismatches.is_empty() {
            issues.push(ArchiveHealthIssue {
                package: package.to_string(),
                pack_index: pack_idx,
                expected_filename: None,
                relative_path: (cache_mismatches.len() == 1)
                    .then(|| cache_mismatches[0].0.clone()),
                kind: ArchiveIssueKind::Ambiguous,
                expected_size,
                expected_crc32: expected_crc,
                actual_size: Some(expected_size),
                actual_crc32: Some(cache_mismatches[0].1),
                proven_target: false,
                shipped_copy_present: false,
                healable_from_backups: false,
                dirty_bundle_count: 0,
                missing_donor_count: 0,
                detail: Some(
                    "manifest record lacks base-38 filename; refusing to guess target by size alone"
                        .into(),
                ),
            });
        } else {
            issues.push(ArchiveHealthIssue {
                package: package.to_string(),
                pack_index: pack_idx,
                expected_filename: None,
                relative_path: None,
                kind: ArchiveIssueKind::Missing,
                expected_size,
                expected_crc32: expected_crc,
                actual_size: None,
                actual_crc32: None,
                proven_target: false,
                shipped_copy_present: false,
                healable_from_backups: false,
                dirty_bundle_count: 0,
                missing_donor_count: 0,
                detail: None,
            });
        }
    }

    Some(PackageHealthReport {
        package: package.to_string(),
        active_version: Some(active.manifest.package_version.clone()),
        active_manifest_path: Some(active_manifest_rel),
        active_manifest_is_receipt_patched,
        total_archives,
        ok_archives,
        patched_healthy_archives,
        cache_overrides_checked,
        manifest_errors,
        temp_part_files,
        issues,
    })
}

/// Perform a strictly read-only, single-pass health inspection of a game installation without
/// creating `.ap-patcher-state` or acquiring `.ap-patcher.lock`.
pub fn inspect_install_health(
    game_root: &Path,
    state_dir: &Path,
    opts: HealthCheckOptions,
) -> Result<InstallHealthReport> {
    let data_dir = game_root.join("AzurPromiliaJP_Data");
    let app_info = data_dir.join("app.info");
    let assembly = game_root.join("GameAssembly.dll");
    let valid_game_layout = data_dir.is_dir() && (app_info.is_file() || assembly.is_file());
    let assembly_sha256 = if assembly.is_file() {
        Some(file_size_and_sha256(&assembly)?.1)
    } else {
        None
    };

    let interrupted_transaction = state_dir.join(TRANSACTION_FILENAME).is_file();
    let repair_journal_present = state_dir.join(REPAIR_JOURNAL_FILENAME).is_file();
    let tx = TransactionManager::new(game_root, state_dir);
    let receipt = if state_dir.join(RECEIPT_FILENAME).is_file() {
        tx.load_receipt()?
    } else {
        None
    };

    // First collect observed package versions & manifest errors to establish build drift.
    let observed = observe_active_packages(game_root, &data_dir);

    let build_drift = evaluate_build_drift(
        receipt.as_ref(),
        assembly_sha256.as_deref(),
        &observed.packages,
        &observed.manifest_errors,
    );
    let is_game_updated = matches!(build_drift, BuildDrift::GameUpdated { .. });

    let receipt_by_path: HashMap<&str, &FilePatchRecord> = receipt
        .as_ref()
        .map(|r| {
            r.files
                .iter()
                .map(|f| (f.relative_path.as_str(), f))
                .collect()
        })
        .unwrap_or_default();

    let manifest_json_path = game_root.join("manifest.json");
    let (manifest_diff, manifest_diff_error) = if manifest_json_path.is_file() {
        match diff_manifest_sizes(game_root, &manifest_json_path, false) {
            Ok(rep) => (Some(rep), None),
            Err(e) => (None, Some(e.to_string())),
        }
    } else {
        (None, None)
    };

    let receipt_report = receipt
        .as_ref()
        .map(|r| verify_receipt_health(game_root, state_dir, r));

    let mut packages = Vec::new();
    for pkg in KNOWN_YOO_PACKAGES {
        if let Some(rep) = inspect_single_package(
            game_root,
            &data_dir,
            state_dir,
            pkg,
            receipt.as_ref(),
            &receipt_by_path,
            is_game_updated,
            opts,
        ) {
            packages.push(rep);
        }
    }

    let has_manifest_diff_problems = manifest_diff_error.is_some()
        || manifest_diff.as_ref().is_some_and(|m| {
            !m.mismatched.is_empty() || !m.missing.is_empty() || !m.unreadable.is_empty()
        });
    let has_package_problems = packages
        .iter()
        .any(|p| !p.issues.is_empty() || !p.manifest_errors.is_empty());
    let has_receipt_problems = receipt_report
        .as_ref()
        .is_some_and(|r| !r.issues.is_empty() || r.backup_errors > 0);

    let overall = if interrupted_transaction || repair_journal_present {
        OverallHealth::Interrupted
    } else if is_game_updated {
        OverallHealth::GameUpdated
    } else if !valid_game_layout
        || has_manifest_diff_problems
        || has_package_problems
        || has_receipt_problems
    {
        OverallHealth::AttentionNeeded
    } else if receipt.is_some() {
        OverallHealth::HealthyPatched
    } else {
        OverallHealth::HealthyStock
    };

    Ok(InstallHealthReport {
        game_root: game_root.to_path_buf(),
        valid_game_layout,
        overall,
        assembly_sha256,
        interrupted_transaction,
        repair_journal_present,
        build_drift,
        manifest_diff,
        manifest_diff_error,
        receipt: receipt_report,
        packages,
    })
}

pub(crate) fn is_symlink_or_reparse_point(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return true;
        }
    }
    false
}

/// Anchor containment at `canonicalize(game_root)` and walk every component of
/// `AzurPromiliaJP_Data/.res/<pkg>/BundleFiles/<filename>.r` to reject symlinks and Windows
/// directory junctions at any level of the cache subtree (including `BundleFiles/` itself).
pub(crate) fn verify_contained_cache_path(
    game_root: &Path,
    relative_path: &str,
    require_leaf_exists: bool,
) -> Result<PathBuf> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    if parts.len() != 5
        || parts[0] != "AzurPromiliaJP_Data"
        || parts[1] != ".res"
        || parts[3] != "BundleFiles"
        || parts[2].is_empty()
        || parts[2] == "."
        || parts[2] == ".."
        || parts[4].is_empty()
        || parts[4] == "."
        || parts[4] == ".."
        || !parts[4].ends_with(".r")
        || parts.iter().any(|p| p.contains('\\') || p.contains(':'))
    {
        return Err(PatchError::Recovery(format!(
            "refusing to mutate non-cache path '{relative_path}'"
        )));
    }

    let root_canon = fs::canonicalize(game_root)?;
    let mut cur = game_root.to_path_buf();
    for dir_part in &parts[..4] {
        cur.push(dir_part);
        let meta = fs::symlink_metadata(&cur)?;
        if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
            return Err(PatchError::Recovery(format!(
                "cache directory component '{}' is not a real directory (symlink/junction?)",
                cur.display()
            )));
        }
    }

    let expected_parent_canon = root_canon
        .join(parts[0])
        .join(parts[1])
        .join(parts[2])
        .join(parts[3]);
    let actual_parent_canon = fs::canonicalize(&cur)?;
    if actual_parent_canon != expected_parent_canon {
        return Err(PatchError::Recovery(format!(
            "cache directory '{}' resolves outside expected subtree '{}'",
            cur.display(),
            expected_parent_canon.display()
        )));
    }

    cur.push(parts[4]);
    match fs::symlink_metadata(&cur) {
        Ok(leaf_meta) => {
            if is_symlink_or_reparse_point(&leaf_meta) || !leaf_meta.is_file() {
                return Err(PatchError::Recovery(format!(
                    "refusing to mutate non-regular or symlinked cache path '{}'",
                    cur.display()
                )));
            }
            let leaf_canon = fs::canonicalize(&cur)?;
            if leaf_canon.parent() != Some(expected_parent_canon.as_path()) {
                return Err(PatchError::Recovery(format!(
                    "cache path '{}' escapes expected directory '{}'",
                    cur.display(),
                    expected_parent_canon.display()
                )));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound && !require_leaf_exists => {}
        Err(e) => return Err(PatchError::Io(e)),
    }

    Ok(cur)
}

fn path_starts_with_fs_case(path: &Path, prefix: &Path) -> bool {
    #[cfg(windows)]
    {
        let p_comps: Vec<String> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        let pre_comps: Vec<String> = prefix
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect();
        p_comps.len() >= pre_comps.len() && p_comps[..pre_comps.len()] == pre_comps[..]
    }
    #[cfg(not(windows))]
    {
        path.starts_with(prefix)
    }
}

pub(crate) fn is_streaming_assets_rel(relative_path: &str) -> bool {
    let mut parts = relative_path.split('/');
    matches!(
        (parts.next(), parts.next()),
        (Some(d), Some(sa))
            if d.eq_ignore_ascii_case("AzurPromiliaJP_Data")
                && sa.eq_ignore_ascii_case("StreamingAssets")
    )
}

/// Anchor containment at `canonicalize(game_root)` for stale-receipt deletions: rejects
/// symlinks/Windows junctions on every component and ensures the resolved path stays inside
/// `game_root` and outside the filesystem-resolved `StreamingAssets` directory (case-insensitively
/// on Windows).
pub(crate) fn verify_contained_non_streaming_path(
    game_root: &Path,
    relative_path: &str,
) -> Result<PathBuf> {
    verify_contained_receipt_path(game_root, relative_path, false)
}

/// Anchor containment at `canonicalize(game_root)` for restoring a receipt-owned original backup
/// (including shipped files under `StreamingAssets/` whose live SHA-256 still matches the receipt's
/// `patched_sha256`). Rejects traversal, trailing dot/space segments, and symlinks/Windows
/// junctions on every component.
pub(crate) fn verify_contained_receipt_restore_path(
    game_root: &Path,
    relative_path: &str,
) -> Result<PathBuf> {
    verify_contained_receipt_path(game_root, relative_path, true)
}

fn verify_contained_receipt_path(
    game_root: &Path,
    relative_path: &str,
    allow_streaming_assets: bool,
) -> Result<PathBuf> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    if parts.is_empty()
        || parts.iter().any(|p| {
            p.is_empty()
                || *p == "."
                || *p == ".."
                || p.contains('\\')
                || p.contains(':')
                || p.ends_with('.')
                || p.ends_with(' ')
        })
    {
        return Err(PatchError::Recovery(format!(
            "refusing to mutate invalid receipt path '{relative_path}'"
        )));
    }
    if !allow_streaming_assets && is_streaming_assets_rel(relative_path) {
        return Err(PatchError::Recovery(format!(
            "refusing to mutate shipped path '{relative_path}' during repair-cache"
        )));
    }

    let root_canon = fs::canonicalize(game_root)?;
    let streaming_canon = (!allow_streaming_assets).then(|| {
        fs::canonicalize(
            game_root
                .join("AzurPromiliaJP_Data")
                .join("StreamingAssets"),
        )
        .unwrap_or_else(|_| {
            root_canon
                .join("AzurPromiliaJP_Data")
                .join("StreamingAssets")
        })
    });
    let mut cur = game_root.to_path_buf();
    for dir_part in &parts[..parts.len() - 1] {
        cur.push(dir_part);
        let meta = fs::symlink_metadata(&cur)?;
        if is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
            return Err(PatchError::Recovery(format!(
                "receipt directory component '{}' is not a real directory (symlink/junction?)",
                cur.display()
            )));
        }
    }
    let parent_canon = fs::canonicalize(&cur)?;
    if !path_starts_with_fs_case(&parent_canon, &root_canon)
        || streaming_canon
            .as_deref()
            .is_some_and(|sc| path_starts_with_fs_case(&parent_canon, sc))
    {
        return Err(PatchError::Recovery(format!(
            "receipt path '{relative_path}' resolves outside allowed game subtree"
        )));
    }

    cur.push(parts[parts.len() - 1]);
    let leaf_meta = fs::symlink_metadata(&cur)?;
    if is_symlink_or_reparse_point(&leaf_meta) || !leaf_meta.is_file() {
        return Err(PatchError::Recovery(format!(
            "refusing to mutate non-regular or symlinked receipt path '{}'",
            cur.display()
        )));
    }
    let leaf_canon = fs::canonicalize(&cur)?;
    if !path_starts_with_fs_case(&leaf_canon, &root_canon)
        || streaming_canon
            .as_deref()
            .is_some_and(|sc| path_starts_with_fs_case(&leaf_canon, sc))
    {
        return Err(PatchError::Recovery(format!(
            "receipt path '{relative_path}' escapes allowed game subtree"
        )));
    }
    Ok(cur)
}

/// Helper used by `repair.rs` to locate and verify an independently established current stock
/// manifest (never a receipt-owned patched manifest, and never an older fallback when another
/// manifest in the package failed verification).
pub(crate) enum StockManifestLookup {
    Stock(Box<ManifestOnDisk>, Vec<ManifestOnDisk>),
    NonePresent,
    ReceiptPatched,
    CorruptCandidates(Vec<String>),
}

pub(crate) fn load_stock_manifest_for_repair(
    game_root: &Path,
    data_dir: &Path,
    package: &str,
    receipt: Option<&InstallReceipt>,
) -> Result<StockManifestLookup> {
    let disc = discover_package_manifests(data_dir, package)?;
    if !disc.errors.is_empty() {
        return Ok(StockManifestLookup::CorruptCandidates(
            disc.errors
                .iter()
                .map(|e| format!("{}: {}", rel_posix(game_root, &e.bytes_path), e.error))
                .collect(),
        ));
    }
    let Some(active) = disc.manifests.first().cloned() else {
        return Ok(StockManifestLookup::NonePresent);
    };
    if let Some(r) = receipt {
        let active_rel = rel_posix(game_root, &active.bytes_path);
        if let Some(rec) = r.files.iter().find(|f| f.relative_path == active_rel) {
            if let Ok((_, sha)) = file_size_and_sha256(&active.bytes_path) {
                if sha == rec.patched_sha256 {
                    return Ok(StockManifestLookup::ReceiptPatched);
                }
            }
        }
    }
    Ok(StockManifestLookup::Stock(Box::new(active), disc.manifests))
}
