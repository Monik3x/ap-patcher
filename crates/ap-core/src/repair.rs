use crate::engine::{evaluate_build_drift, BuildDrift};
use crate::error::{PatchError, Result};
use crate::hash::{crc32, file_size_and_crc32, file_size_and_sha256, sha256_hex};
use crate::health::{
    load_stock_manifest_for_repair, plan_pack_slice_heal, verify_contained_cache_path,
    verify_contained_non_streaming_path, verify_contained_receipt_restore_path, DonorIndex,
    StockManifestLookup,
};
use crate::hotfix::{inspect_restore, restore_records, HotfixFileRecord};
use crate::settings::{restore_taa, PrefsStore};
use crate::tx::{
    write_atomic, write_atomic_with_pre_replace_check, FilePatchRecord, InstallReceipt, StateLock,
    TransactionManager, REPAIR_JOURNAL_FILENAME,
};
use crate::yooasset::{
    observe_active_packages, rel_posix, KNOWN_YOO_PACKAGES, PIPELINE_SCRIPTABLE,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const REPAIR_BACKUPS_DIR: &str = "repair-backups";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRepairAction {
    Heal,
    Purge,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheRepairJournalEntry {
    pub relative_path: String,
    pub action: CacheRepairAction,
    pub pre_repair_sha256: String,
    pub pre_repair_backup_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_post_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_post_crc32: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_post_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheRepairJournal {
    pub schema: u32,
    pub started_at: String,
    pub entries: Vec<CacheRepairJournalEntry>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CacheRepairOptions {
    /// Delete proven corrupt `.r` files under `AzurPromiliaJP_Data/.res/<pkg>/BundleFiles/` that
    /// cannot be healed offline from backups (never touches `StreamingAssets/`).
    pub purge_unhealable: bool,
    /// When confirmed `GameUpdated` drift exists, restore any files still holding our patched
    /// SHA-256 (plus TAA settings) and retire `gameplay-installed.json` once accounted for.
    pub retire_stale_receipt: bool,
    /// Compute the exact repair plan without creating state directories or mutating any file.
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairedCacheFile {
    pub package: String,
    pub relative_path: String,
    pub action: CacheRepairAction,
    pub dirty_bundles_healed: usize,
    pub expected_size: u64,
    pub expected_crc32: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedCacheFile {
    pub package: String,
    pub relative_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StaleReceiptCleanupReport {
    pub attempted: bool,
    pub retired: bool,
    pub files_restored: usize,
    pub files_already_stock: usize,
    pub missing_cache_skipped: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded_by_update: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<String>,
    pub taa_restored: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheRepairReport {
    pub dry_run: bool,
    pub build_drift: BuildDrift,
    pub healed: Vec<RepairedCacheFile>,
    pub purged: Vec<RepairedCacheFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedCacheFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_temp_downloads: Vec<String>,
    pub receipt_cleanup: StaleReceiptCleanupReport,
}

struct PlannedCacheEdit {
    package: String,
    target_path: PathBuf,
    relative_path: String,
    action: CacheRepairAction,
    pre_repair_sha256: String,
    pre_repair_bytes: Vec<u8>,
    healed_bytes: Option<Vec<u8>>,
    dirty_bundles_healed: usize,
    expected_size: u64,
    expected_crc32: u32,
}

pub fn has_interrupted_cache_repair(state_dir: &Path) -> bool {
    state_dir.join(REPAIR_JOURNAL_FILENAME).is_file()
}

pub fn load_cache_repair_journal(state_dir: &Path) -> Result<Option<CacheRepairJournal>> {
    let p = state_dir.join(REPAIR_JOURNAL_FILENAME);
    if !p.is_file() {
        return Ok(None);
    }
    let raw = fs::read(&p)?;
    Ok(Some(serde_json::from_slice(&raw)?))
}

/// Roll back an interrupted `cache-repair-transaction.json` using its saved preimages without
/// modifying `gameplay-installed.json` or PlayerPrefs TAA backups.
pub fn recover_interrupted_cache_repair(game_root: &Path, state_dir: &Path) -> Result<usize> {
    let tx = TransactionManager::new(game_root, state_dir);
    let lock = tx.acquire_lock()?;
    recover_interrupted_cache_repair_locked(game_root, state_dir, &lock)
}

pub(crate) fn recover_interrupted_cache_repair_locked(
    game_root: &Path,
    state_dir: &Path,
    _lock: &StateLock,
) -> Result<usize> {
    let journal = load_cache_repair_journal(state_dir)?
        .ok_or_else(|| PatchError::Recovery("No interrupted cache repair journal found".into()))?;
    let backups_dir = state_dir.join(REPAIR_BACKUPS_DIR);

    // Preflight EVERY entry (containment, backup integrity, and on-disk state) before writing
    // anything so conflicting external/game-update bytes are never overwritten and the journal
    // stays intact if any conflict exists.
    struct PlannedRecovery<'a> {
        entry: &'a CacheRepairJournalEntry,
        target_path: PathBuf,
        backup_path: PathBuf,
    }
    let mut plan: Vec<PlannedRecovery<'_>> = Vec::new();
    let mut backup_digests: HashMap<String, String> = HashMap::new();

    for entry in &journal.entries {
        let target_path = verify_contained_cache_path(game_root, &entry.relative_path, false)?;

        let bak = backups_dir.join(&entry.pre_repair_backup_name);
        let bak_sha = match backup_digests.get(&entry.pre_repair_backup_name) {
            Some(sha) => sha.clone(),
            None => {
                let (_, sha) = file_size_and_sha256(&bak).map_err(|_| {
                    PatchError::Recovery(format!(
                        "cache repair backup '{}' for '{}' is missing",
                        entry.pre_repair_backup_name, entry.relative_path
                    ))
                })?;
                backup_digests.insert(entry.pre_repair_backup_name.clone(), sha.clone());
                sha
            }
        };
        if bak_sha != entry.pre_repair_sha256 {
            return Err(PatchError::ChecksumMismatch {
                target: format!("cache repair backup {}", entry.pre_repair_backup_name),
                expected: entry.pre_repair_sha256.clone(),
                actual: bak_sha,
            });
        }

        if target_path.is_file() {
            let (_, cur_sha) = file_size_and_sha256(&target_path)?;
            if cur_sha == entry.pre_repair_sha256 {
                // Target was never modified before interruption; nothing to roll back.
                continue;
            }
            match entry.action {
                CacheRepairAction::Heal => {
                    if entry.expected_post_sha256.as_deref() != Some(cur_sha.as_str()) {
                        return Err(PatchError::Recovery(format!(
                            "cache file '{}' matches neither pre-repair nor expected repaired SHA-256; preserving external/updated bytes and keeping repair journal",
                            entry.relative_path
                        )));
                    }
                }
                CacheRepairAction::Purge => {
                    return Err(PatchError::Recovery(format!(
                        "purged cache file '{}' reappeared with unexpected SHA-256; preserving external/updated bytes and keeping repair journal",
                        entry.relative_path
                    )));
                }
            }
        } else if entry.action == CacheRepairAction::Heal {
            return Err(PatchError::Recovery(format!(
                "healed cache file '{}' is missing on disk; refusing to recreate externally removed file and keeping repair journal",
                entry.relative_path
            )));
        }

        plan.push(PlannedRecovery {
            entry,
            target_path,
            backup_path: bak,
        });
    }

    let mut restored = 0usize;
    for item in plan {
        let bytes = fs::read(&item.backup_path)?;
        if sha256_hex(&bytes) != item.entry.pre_repair_sha256 {
            return Err(PatchError::ChecksumMismatch {
                target: format!("cache repair backup {}", item.entry.pre_repair_backup_name),
                expected: item.entry.pre_repair_sha256.clone(),
                actual: sha256_hex(&bytes),
            });
        }
        // Stage and fsync replacement first, then recheck containment and action-specific live
        // target state immediately before the atomic replace syscall.
        write_atomic_with_pre_replace_check(&item.target_path, &bytes, || {
            let safe = verify_contained_cache_path(game_root, &item.entry.relative_path, false)?;
            match item.entry.action {
                CacheRepairAction::Heal => {
                    if !safe.is_file() {
                        return Err(PatchError::Recovery(format!(
                            "healed cache file '{}' disappeared during recovery; refusing to recreate and keeping repair journal",
                            item.entry.relative_path
                        )));
                    }
                    let (_, live_sha) = file_size_and_sha256(&safe)?;
                    if item.entry.expected_post_sha256.as_deref() != Some(live_sha.as_str()) {
                        return Err(PatchError::Recovery(format!(
                            "healed cache file '{}' changed concurrently during recovery; preserving live file and keeping repair journal",
                            item.entry.relative_path
                        )));
                    }
                }
                CacheRepairAction::Purge => {
                    if safe.exists() {
                        return Err(PatchError::Recovery(format!(
                            "purged cache file '{}' reappeared during recovery; preserving live file and keeping repair journal",
                            item.entry.relative_path
                        )));
                    }
                }
            }
            Ok(())
        })?;
        let (_, verify_sha) = file_size_and_sha256(&item.target_path)?;
        if verify_sha != item.entry.pre_repair_sha256 {
            return Err(PatchError::ChecksumMismatch {
                target: item.entry.relative_path.clone(),
                expected: item.entry.pre_repair_sha256.clone(),
                actual: verify_sha,
            });
        }
        restored += 1;
    }

    let journal_path = state_dir.join(REPAIR_JOURNAL_FILENAME);
    if journal_path.is_file() {
        fs::remove_file(&journal_path)?;
    }
    if backups_dir.is_dir() {
        let _ = fs::remove_dir_all(&backups_dir);
    }
    Ok(restored)
}

/// Inspect and repair contaminated `.res/<pkg>/BundleFiles/*.r` cache archives offline using
/// verified `.ap-patcher-state/originals/*.bak` sub-bundle donors, optionally purging proven
/// unhealable cache archives and retiring a stale post-update receipt.
pub fn repair_cache_with_prefs<S: PrefsStore>(
    game_root: &Path,
    state_dir: &Path,
    opts: CacheRepairOptions,
    prefs: Option<&mut S>,
) -> Result<CacheRepairReport> {
    repair_cache_with_reviewed_purge(game_root, state_dir, opts, prefs, None)
}

pub(crate) fn repair_cache_with_reviewed_purge<S: PrefsStore>(
    game_root: &Path,
    state_dir: &Path,
    opts: CacheRepairOptions,
    prefs: Option<&mut S>,
    reviewed_purge: Option<&[String]>,
) -> Result<CacheRepairReport> {
    let tx = TransactionManager::new(game_root, state_dir);
    let _lock = if opts.dry_run {
        None
    } else {
        let lock = tx.acquire_lock()?;
        if tx.has_interrupted_transaction() {
            return Err(PatchError::Recovery(
                "An interrupted patch transaction exists; run 'ap-patch recover' first".into(),
            ));
        }
        if has_interrupted_cache_repair(state_dir) {
            return Err(PatchError::Recovery(
                "An interrupted cache repair journal exists; run 'ap-patch recover' first".into(),
            ));
        }
        Some(lock)
    };

    let data_dir = game_root.join("AzurPromiliaJP_Data");
    let assembly_path = game_root.join("GameAssembly.dll");
    let assembly_sha256 = if assembly_path.is_file() {
        Some(file_size_and_sha256(&assembly_path)?.1)
    } else {
        None
    };

    let receipt = tx.load_receipt()?;
    let observed = observe_active_packages(game_root, &data_dir);
    let build_drift = evaluate_build_drift(
        receipt.as_ref(),
        assembly_sha256.as_deref(),
        &observed.packages,
        &observed.manifest_errors,
    );
    let is_game_updated = matches!(build_drift, BuildDrift::GameUpdated { .. });

    // Preflight stale-receipt retirement BEFORE planning or mutating any cache files so a rejected
    // retirement on the same build never commits a partial purge first.
    if opts.retire_stale_receipt && receipt.is_some() && !is_game_updated {
        return Err(PatchError::Recovery(
            "refusing to retire receipt: no confirmed game update detected (use 'ap-patch restore' for same-build rollback)"
                .into(),
        ));
    }

    let receipt_by_path: HashMap<&str, &FilePatchRecord> = receipt
        .as_ref()
        .map(|r| {
            r.files
                .iter()
                .map(|f| (f.relative_path.as_str(), f))
                .collect()
        })
        .unwrap_or_default();

    let mut planned: Vec<PlannedCacheEdit> = Vec::new();
    let mut skipped: Vec<SkippedCacheFile> = Vec::new();
    let mut pending_temp_downloads: Vec<String> = Vec::new();

    for pkg in KNOWN_YOO_PACKAGES {
        let bundle_files_dir = data_dir.join(".res").join(pkg).join("BundleFiles");
        let temp_dir = data_dir.join(".res").join(pkg).join("TempFiles");
        if !bundle_files_dir.is_dir() && !temp_dir.is_dir() {
            continue;
        }

        let (active, all_manifests) = match load_stock_manifest_for_repair(
            game_root,
            &data_dir,
            pkg,
            receipt.as_ref(),
        )? {
            StockManifestLookup::Stock(active, all) => (active, all),
            StockManifestLookup::CorruptCandidates(errs) => {
                skipped.push(SkippedCacheFile {
                    package: (*pkg).to_string(),
                    relative_path: format!("AzurPromiliaJP_Data/.res/{pkg}/ManifestFiles"),
                    reason: format!(
                        "package has corrupt/unreadable manifest(s); refusing to repair against an unverified active manifest ({})",
                        errs.join("; ")
                    ),
                });
                continue;
            }
            StockManifestLookup::NonePresent | StockManifestLookup::ReceiptPatched => continue,
        };

        if active.manifest.pack_files.is_empty() {
            continue;
        }

        let cache_entries: HashSet<String> = fs::read_dir(&bundle_files_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        let temp_entries: HashSet<String> = fs::read_dir(&temp_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();

        let mut donor_index: Option<DonorIndex> = None;

        for (p_idx, pf) in active.manifest.pack_files.iter().enumerate() {
            let Some(filename) = pf.filename() else {
                continue;
            };
            if !cache_entries.contains(&filename) {
                // Report verified pending `.part` files in TempFiles (do not auto-promote in v1).
                let part_name = format!("{filename}.part");
                if temp_entries.contains(&part_name) {
                    let part_path = temp_dir.join(&part_name);
                    if part_path.is_file() {
                        if let Ok((sz, crc)) = file_size_and_crc32(&part_path) {
                            if sz == pf.size && crc == pf.crc32 {
                                pending_temp_downloads.push(rel_posix(game_root, &part_path));
                            }
                        }
                    }
                }
                continue;
            }
            let rel = format!("AzurPromiliaJP_Data/.res/{pkg}/BundleFiles/{filename}");
            let cache_path = match verify_contained_cache_path(game_root, &rel, true) {
                Ok(p) => p,
                Err(e) => {
                    skipped.push(SkippedCacheFile {
                        package: (*pkg).to_string(),
                        relative_path: rel,
                        reason: e.to_string(),
                    });
                    continue;
                }
            };

            let (actual_size, actual_crc) = file_size_and_crc32(&cache_path)?;
            if actual_size == pf.size && actual_crc == pf.crc32 {
                continue;
            }

            // On a healthy same-build patched install, never treat a receipt-owned patched pack as corrupt.
            if !is_game_updated {
                if let Some(rec) = receipt_by_path.get(rel.as_str()) {
                    let (_, sha) = file_size_and_sha256(&cache_path)?;
                    if sha == rec.patched_sha256 {
                        continue;
                    }
                }
            }

            if actual_size == pf.size && active.manifest.pipeline == PIPELINE_SCRIPTABLE {
                let donors = donor_index.get_or_insert_with(|| {
                    DonorIndex::build_for_package(
                        game_root,
                        state_dir,
                        pkg,
                        receipt.as_ref(),
                        &all_manifests,
                        Some(active.manifest.package_version.as_str()),
                    )
                });
                let pack_bytes = fs::read(&cache_path)?;
                let plan = plan_pack_slice_heal(
                    &pack_bytes,
                    &active.manifest,
                    p_idx,
                    pf.crc32,
                    donors,
                    true,
                );
                if plan.healable {
                    let pre_sha = sha256_hex(&pack_bytes);
                    planned.push(PlannedCacheEdit {
                        package: (*pkg).to_string(),
                        target_path: cache_path,
                        relative_path: rel,
                        action: CacheRepairAction::Heal,
                        pre_repair_sha256: pre_sha,
                        pre_repair_bytes: pack_bytes,
                        healed_bytes: plan.healed_bytes,
                        dirty_bundles_healed: plan.dirty_bundles,
                        expected_size: pf.size,
                        expected_crc32: pf.crc32,
                    });
                    continue;
                }

                if opts.purge_unhealable {
                    let pre_sha = sha256_hex(&pack_bytes);
                    planned.push(PlannedCacheEdit {
                        package: (*pkg).to_string(),
                        target_path: cache_path,
                        relative_path: rel,
                        action: CacheRepairAction::Purge,
                        pre_repair_sha256: pre_sha,
                        pre_repair_bytes: pack_bytes,
                        healed_bytes: None,
                        dirty_bundles_healed: 0,
                        expected_size: pf.size,
                        expected_crc32: pf.crc32,
                    });
                } else {
                    skipped.push(SkippedCacheFile {
                        package: (*pkg).to_string(),
                        relative_path: rel,
                        reason: plan
                            .reason
                            .unwrap_or_else(|| "cannot heal from backups; pass --purge-unhealable to remove cache override".into()),
                    });
                }
                continue;
            }

            // Wrong-size cache file (e.g. overflowed artwork pack) or raw-pipeline CRC mismatch.
            if opts.purge_unhealable {
                let pack_bytes = fs::read(&cache_path)?;
                let pre_sha = sha256_hex(&pack_bytes);
                planned.push(PlannedCacheEdit {
                    package: (*pkg).to_string(),
                    target_path: cache_path,
                    relative_path: rel,
                    action: CacheRepairAction::Purge,
                    pre_repair_sha256: pre_sha,
                    pre_repair_bytes: pack_bytes,
                    healed_bytes: None,
                    dirty_bundles_healed: 0,
                    expected_size: pf.size,
                    expected_crc32: pf.crc32,
                });
            } else {
                skipped.push(SkippedCacheFile {
                    package: (*pkg).to_string(),
                    relative_path: rel,
                    reason: format!(
                        "cache archive size/CRC mismatch (actual {} B crc=0x{:08x}, expected {} B crc=0x{:08x}); pass --purge-unhealable to delete so YooAsset re-downloads it",
                        actual_size, actual_crc, pf.size, pf.crc32
                    ),
                });
            }
        }
    }

    if let Some(reviewed) = reviewed_purge {
        let current: HashSet<_> = planned
            .iter()
            .filter(|item| item.action == CacheRepairAction::Purge)
            .map(|item| &item.relative_path)
            .collect();
        if current != reviewed.iter().collect() {
            return Err(PatchError::Recovery(
                "Cache purge targets changed. Run a new health check to review the current files."
                    .into(),
            ));
        }
    }

    // Build the receipt cleanup plan BEFORE mutating any cache file so dry-run and real execution
    // share the exact same preflighted plan (accounting for cache files scheduled to be healed/purged).
    let planned_cache_actions: HashMap<&str, CacheRepairAction> = planned
        .iter()
        .map(|p| (p.relative_path.as_str(), p.action))
        .collect();
    let mut planned_receipt_cleanup = if opts.retire_stale_receipt {
        Some(plan_stale_receipt_cleanup(
            game_root,
            &tx,
            receipt.as_ref(),
            &planned_cache_actions,
            prefs.is_some(),
        )?)
    } else {
        None
    };

    let mut healed = Vec::new();
    let mut purged = Vec::new();

    if opts.dry_run {
        for item in &planned {
            let entry = RepairedCacheFile {
                package: item.package.clone(),
                relative_path: item.relative_path.clone(),
                action: item.action,
                dirty_bundles_healed: item.dirty_bundles_healed,
                expected_size: item.expected_size,
                expected_crc32: item.expected_crc32,
            };
            match item.action {
                CacheRepairAction::Heal => healed.push(entry),
                CacheRepairAction::Purge => purged.push(entry),
            }
        }
    } else if !planned.is_empty() {
        // Phase 1: persist preimage backups and write cache-repair-transaction.json BEFORE mutating any file.
        let backups_dir = state_dir.join(REPAIR_BACKUPS_DIR);
        fs::create_dir_all(&backups_dir)?;
        let mut journal_entries = Vec::with_capacity(planned.len());
        let mut written_backups: HashSet<String> = HashSet::new();

        for item in &planned {
            let bak_name = format!("{}.bak", item.pre_repair_sha256);
            if written_backups.insert(bak_name.clone()) {
                let bak_path = backups_dir.join(&bak_name);
                write_atomic(&bak_path, &item.pre_repair_bytes)?;
                let (_, verify_sha) = file_size_and_sha256(&bak_path)?;
                if verify_sha != item.pre_repair_sha256 {
                    return Err(PatchError::ChecksumMismatch {
                        target: format!("cache repair backup {bak_name}"),
                        expected: item.pre_repair_sha256.clone(),
                        actual: verify_sha,
                    });
                }
            }
            let expected_post_sha256 = item.healed_bytes.as_deref().map(sha256_hex);
            journal_entries.push(CacheRepairJournalEntry {
                relative_path: item.relative_path.clone(),
                action: item.action,
                pre_repair_sha256: item.pre_repair_sha256.clone(),
                pre_repair_backup_name: bak_name,
                expected_post_size: (item.action == CacheRepairAction::Heal)
                    .then_some(item.expected_size),
                expected_post_crc32: (item.action == CacheRepairAction::Heal)
                    .then_some(item.expected_crc32),
                expected_post_sha256,
            });
        }

        let journal = CacheRepairJournal {
            schema: 1,
            started_at: Utc::now().to_rfc3339(),
            entries: journal_entries,
        };
        let journal_path = state_dir.join(REPAIR_JOURNAL_FILENAME);
        write_atomic(&journal_path, &serde_json::to_vec_pretty(&journal)?)?;

        // Phase 2: re-verify preimage right before mutating and verify readback CRC32 on writes.
        for item in planned {
            let (_, live_sha) = file_size_and_sha256(&item.target_path)?;
            if live_sha != item.pre_repair_sha256 {
                return Err(PatchError::Recovery(format!(
                    "cache file '{}' changed concurrently during repair; run 'ap-patch recover' to roll back",
                    item.relative_path
                )));
            }

            match item.action {
                CacheRepairAction::Heal => {
                    let bytes = item
                        .healed_bytes
                        .as_deref()
                        .ok_or_else(|| PatchError::Format("missing healed bytes".into()))?;
                    if crc32(bytes) != item.expected_crc32 {
                        return Err(PatchError::ChecksumMismatch {
                            target: item.relative_path.clone(),
                            expected: format!("0x{:08x}", item.expected_crc32),
                            actual: format!("0x{:08x}", crc32(bytes)),
                        });
                    }
                    write_atomic(&item.target_path, bytes)?;
                    let (rb_size, rb_crc) = file_size_and_crc32(&item.target_path)?;
                    if rb_size != item.expected_size || rb_crc != item.expected_crc32 {
                        return Err(PatchError::ChecksumMismatch {
                            target: item.relative_path.clone(),
                            expected: format!(
                                "size={} crc32=0x{:08x}",
                                item.expected_size, item.expected_crc32
                            ),
                            actual: format!("size={rb_size} crc32=0x{rb_crc:08x}"),
                        });
                    }
                    healed.push(RepairedCacheFile {
                        package: item.package,
                        relative_path: item.relative_path,
                        action: CacheRepairAction::Heal,
                        dirty_bundles_healed: item.dirty_bundles_healed,
                        expected_size: item.expected_size,
                        expected_crc32: item.expected_crc32,
                    });
                }
                CacheRepairAction::Purge => {
                    fs::remove_file(&item.target_path)?;
                    purged.push(RepairedCacheFile {
                        package: item.package,
                        relative_path: item.relative_path,
                        action: CacheRepairAction::Purge,
                        dirty_bundles_healed: 0,
                        expected_size: item.expected_size,
                        expected_crc32: item.expected_crc32,
                    });
                }
            }
        }

        // Phase 3: clear repair journal and temporary repair backups after all edits verify.
        if journal_path.is_file() {
            fs::remove_file(&journal_path)?;
        }
        if backups_dir.is_dir() {
            let _ = fs::remove_dir_all(&backups_dir);
        }
    }

    let receipt_cleanup = match planned_receipt_cleanup.take() {
        Some(plan) => execute_stale_receipt_cleanup(
            game_root,
            &tx,
            _lock.as_ref(),
            receipt.as_ref(),
            plan,
            opts.dry_run,
            prefs,
        )?,
        None => StaleReceiptCleanupReport::default(),
    };

    Ok(CacheRepairReport {
        dry_run: opts.dry_run,
        build_drift,
        healed,
        purged,
        skipped,
        pending_temp_downloads,
        receipt_cleanup,
    })
}

enum ReceiptCleanupAction<'a> {
    RemoveCreated {
        target_path: PathBuf,
        rec: &'a FilePatchRecord,
    },
    RestoreOriginal {
        target_path: PathBuf,
        backup_path: PathBuf,
        rec: &'a FilePatchRecord,
    },
}

struct PlannedReceiptCleanup<'a> {
    report: StaleReceiptCleanupReport,
    actions: Vec<ReceiptCleanupAction<'a>>,
    /// Kibo HUD files that still hold what the patcher wrote.
    hotfix_records: Vec<&'a HotfixFileRecord>,
    has_receipt: bool,
}

fn plan_stale_receipt_cleanup<'a>(
    game_root: &Path,
    tx: &TransactionManager,
    receipt: Option<&'a InstallReceipt>,
    planned_cache_actions: &HashMap<&str, CacheRepairAction>,
    has_prefs_store: bool,
) -> Result<PlannedReceiptCleanup<'a>> {
    let mut rep = StaleReceiptCleanupReport {
        attempted: true,
        ..Default::default()
    };
    let Some(receipt) = receipt else {
        return Ok(PlannedReceiptCleanup {
            report: rep,
            actions: Vec::new(),
            hotfix_records: Vec::new(),
            has_receipt: false,
        });
    };

    let mut backup_digests: HashMap<String, Option<String>> = HashMap::new();
    let mut actions: Vec<ReceiptCleanupAction<'a>> = Vec::new();

    for rec in &receipt.files {
        // Cache overrides already handled by this repair-cache pass (healed to current build or purged).
        if let Some(action) = planned_cache_actions.get(rec.relative_path.as_str()) {
            match action {
                CacheRepairAction::Heal => rep.superseded_by_update.push(rec.relative_path.clone()),
                CacheRepairAction::Purge => rep.missing_cache_skipped += 1,
            }
            continue;
        }

        let target_path = game_root.join(&rec.relative_path);
        if rec.originally_absent {
            if !target_path.is_file() {
                rep.files_already_stock += 1;
                continue;
            }
            let (_, cur_sha) = file_size_and_sha256(&target_path)?;
            if cur_sha == rec.patched_sha256 {
                match verify_contained_non_streaming_path(game_root, &rec.relative_path) {
                    Ok(safe_target) => {
                        actions.push(ReceiptCleanupAction::RemoveCreated {
                            target_path: safe_target,
                            rec,
                        });
                    }
                    Err(e) => {
                        rep.unresolved.push(format!("{} ({e})", rec.relative_path));
                    }
                }
            } else {
                rep.superseded_by_update.push(rec.relative_path.clone());
            }
            continue;
        }

        if !target_path.is_file() {
            if rec.relative_path.starts_with("AzurPromiliaJP_Data/.res/") {
                rep.missing_cache_skipped += 1;
            } else {
                rep.unresolved.push(format!(
                    "{} (shipped file missing on disk)",
                    rec.relative_path
                ));
            }
            continue;
        }

        let (_, cur_sha) = file_size_and_sha256(&target_path)?;
        if cur_sha == rec.original_sha256 {
            rep.files_already_stock += 1;
            continue;
        }
        if cur_sha != rec.patched_sha256 {
            rep.superseded_by_update.push(rec.relative_path.clone());
            continue;
        }

        // Restore verified receipt-owned original backups (including shipped `StreamingAssets/`
        // files that still hold our exact `patched_sha256`), while rejecting traversal and
        // symlink/junction escapes.
        let safe_target = match verify_contained_receipt_restore_path(game_root, &rec.relative_path)
        {
            Ok(p) => p,
            Err(e) => {
                rep.unresolved.push(format!("{} ({e})", rec.relative_path));
                continue;
            }
        };

        let backup_path = match tx.resolve_backup_path(&rec.backup_name) {
            Ok(p) => p,
            Err(e) => {
                rep.unresolved.push(format!("{} ({e})", rec.relative_path));
                continue;
            }
        };
        let backup_ok = backup_digests
            .entry(rec.backup_name.clone())
            .or_insert_with(|| file_size_and_sha256(&backup_path).ok().map(|(_, s)| s))
            .as_deref()
            == Some(rec.original_sha256.as_str());
        if !backup_ok {
            rep.unresolved.push(format!(
                "{} (backup snapshot '{}' missing or corrupt)",
                rec.relative_path, rec.backup_name
            ));
            continue;
        }
        actions.push(ReceiptCleanupAction::RestoreOriginal {
            target_path: safe_target,
            backup_path,
            rec,
        });
    }

    let mut hotfix_records = Vec::new();
    if let Some(backup) = &receipt.hotfix_backup {
        match inspect_restore(tx, backup, false) {
            Ok(found) => {
                rep.files_already_stock += found.already_stock;
                // An original from the previous build that the update removed stays removed.
                rep.missing_cache_skipped += found.missing.len();
                rep.superseded_by_update
                    .extend(found.modified.iter().map(|p| p.display().to_string()));
                hotfix_records = found.deployed;
            }
            Err(e) => rep.unresolved.push(format!("Kibo HUD hotfix files ({e})")),
        }
    }

    if receipt.taa_backup.is_some() && !has_prefs_store {
        rep.unresolved.push(
            "PlayerPrefs TAA backup present in receipt but registry store is unavailable".into(),
        );
    }

    Ok(PlannedReceiptCleanup {
        report: rep,
        actions,
        hotfix_records,
        has_receipt: true,
    })
}

fn execute_stale_receipt_cleanup<S: PrefsStore>(
    game_root: &Path,
    tx: &TransactionManager,
    lock: Option<&StateLock>,
    receipt: Option<&InstallReceipt>,
    plan: PlannedReceiptCleanup<'_>,
    dry_run: bool,
    prefs: Option<&mut S>,
) -> Result<StaleReceiptCleanupReport> {
    let mut rep = plan.report;
    if !plan.has_receipt {
        return Ok(rep);
    }
    let receipt = receipt.expect("receipt present when plan.has_receipt is true");

    if !rep.unresolved.is_empty() {
        // Keep receipt intact until every unresolved file/setting is accounted for.
        return Ok(rep);
    }

    if dry_run {
        rep.files_restored = plan.actions.len() + plan.hotfix_records.len();
        rep.taa_restored = receipt.taa_backup.is_some();
        rep.retired = true;
        return Ok(rep);
    }

    for action in plan.actions {
        match action {
            ReceiptCleanupAction::RemoveCreated { target_path, rec } => {
                // Revalidate containment and patched SHA-256 right before deletion so a concurrent
                // update during cache repair is never deleted.
                let safe_path = verify_contained_non_streaming_path(game_root, &rec.relative_path)?;
                let (_, live_sha) = file_size_and_sha256(&safe_path)?;
                if live_sha != rec.patched_sha256 {
                    return Err(PatchError::Recovery(format!(
                        "receipt file '{}' changed concurrently during repair-cache; preserving updated file and keeping receipt",
                        rec.relative_path
                    )));
                }
                debug_assert_eq!(safe_path, target_path);
                fs::remove_file(&safe_path)?;
                rep.files_restored += 1;
            }
            ReceiptCleanupAction::RestoreOriginal {
                target_path,
                backup_path,
                rec,
            } => {
                // Read, verify, and stage the replacement backup first, then recheck containment
                // and live patched SHA-256 immediately before the atomic replace syscall.
                let bytes = fs::read(&backup_path)?;
                if sha256_hex(&bytes) != rec.original_sha256 {
                    return Err(PatchError::ChecksumMismatch {
                        target: format!("backup snapshot {}", rec.backup_name),
                        expected: rec.original_sha256.clone(),
                        actual: sha256_hex(&bytes),
                    });
                }
                write_atomic_with_pre_replace_check(&target_path, &bytes, || {
                    let safe_path =
                        verify_contained_receipt_restore_path(game_root, &rec.relative_path)?;
                    let (_, live_sha) = file_size_and_sha256(&safe_path)?;
                    if live_sha != rec.patched_sha256 {
                        return Err(PatchError::Recovery(format!(
                            "receipt file '{}' changed concurrently during repair-cache; preserving updated file and keeping receipt",
                            rec.relative_path
                        )));
                    }
                    Ok(())
                })?;
                let (_, verify_sha) = file_size_and_sha256(&target_path)?;
                if verify_sha != rec.original_sha256 {
                    return Err(PatchError::ChecksumMismatch {
                        target: rec.relative_path.clone(),
                        expected: rec.original_sha256.clone(),
                        actual: verify_sha,
                    });
                }
                rep.files_restored += 1;
            }
        }
    }

    if let Some(backup) = &receipt.hotfix_backup {
        rep.files_restored += restore_records(tx, backup, &plan.hotfix_records)?;
    }

    if let Some(taa_bak) = &receipt.taa_backup {
        let store = prefs.ok_or_else(|| {
            PatchError::Settings(
                "receipt contains TAA backup but PlayerPrefs store is unavailable".into(),
            )
        })?;
        restore_taa(store, taa_bak)?;
        rep.taa_restored = true;
    }

    if let Some(lock) = lock {
        tx.finalize_restore_locked(lock)?;
        rep.retired = true;
    }
    Ok(rep)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::md5_hex;
    use crate::health::{
        inspect_install_health, ArchiveIssueKind, HealthCheckOptions, OverallHealth,
    };
    use crate::settings::{MemoryPrefsStore, TaaBackup};
    use crate::tx::{PatchedBundleSlice, ReceiptBuildIdentity, ReceiptMetadata, StagedFile};
    use crate::yooasset::{
        YooAssetEntry, YooBundleRecord, YooManifest, YooPackFileRecord, PIPELINE_SCRIPTABLE,
        YOOASSET_VERSION,
    };
    use std::collections::BTreeMap;

    fn make_bundle(bytes: &[u8], pack_idx: u32, offset: u32) -> YooBundleRecord {
        YooBundleRecord {
            file_size: bytes.len() as u64,
            crc32: crc32(bytes),
            raw_fields: [0u8; 56],
            pack_file_index: pack_idx,
            pack_offset: offset,
        }
    }

    #[test]
    fn test_health_self_heal_purge_containment_and_repair_journal_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("AZUPRO_JP");
        let state = game.join(".ap-patcher-state");
        let data_dir = game.join("AzurPromiliaJP_Data");
        let cache_dir = data_dir.join(".res/default_package/BundleFiles");
        let manifest_dir = data_dir.join(".res/default_package/ManifestFiles");
        let temp_dir = data_dir.join(".res/default_package/TempFiles");
        let shipped_dir = data_dir.join("StreamingAssets/.res/default_package");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::create_dir_all(&temp_dir).unwrap();
        fs::create_dir_all(&shipped_dir).unwrap();

        fs::write(data_dir.join("app.info"), "YostarJP\nAzurPromiliaJP\n").unwrap();
        fs::write(game.join("GameAssembly.dll"), b"FAKE_ASM_V1").unwrap();
        let asm_sha = sha256_hex(b"FAKE_ASM_V1");
        fs::write(
            data_dir.join("boot.config"),
            "d3d11-runtime-async-shader=0\n",
        )
        .unwrap();
        fs::write(data_dir.join("resources.assets"), b"RES_3299062").unwrap();

        // Pack A (0hgdzxjlellgtst3q0rva.r): 2 sub-bundles; slice 1 patched on 3299062, then carried over into 3330236.
        let slice_a0_clean = b"BUNDLE_A0_UNCHANGED_0000"; // 24 B
        let slice_a1_clean = b"BUNDLE_A1_ORIGINAL_JP_01"; // 24 B
        let slice_a1_patch = b"BUNDLE_A1_PATCHED_EN__01"; // 24 B (same size)
        assert_eq!(slice_a1_clean.len(), slice_a1_patch.len());

        let mut pack_a_orig_3299062 = Vec::new();
        pack_a_orig_3299062.extend_from_slice(slice_a0_clean);
        pack_a_orig_3299062.extend_from_slice(slice_a1_clean);
        let mut pack_a_patched_3299062 = Vec::new();
        pack_a_patched_3299062.extend_from_slice(slice_a0_clean);
        pack_a_patched_3299062.extend_from_slice(slice_a1_patch);

        // Pack B (qdfevq5hs3qgubrgdwoyua.r): clean shipped copy in StreamingAssets + corrupt overflow cache override.
        let pack_b_clean = b"PACK_B_CLEAN_SHIPPED_DATA_3330236";
        let pack_b_corrupt_cache = b"PACK_B_CORRUPT_OVERFLOWED_CACHE_OVERRIDE_EXTRA_BYTES";
        fs::write(shipped_dir.join("qdfevq5hs3qgubrgdwoyua.r"), pack_b_clean).unwrap();

        // Pack C (006iwep27zienxygbz9ziw.r): unrelated clean cache pack with the EXACT SAME SIZE as Pack A!
        let pack_c_clean = b"UNRELATED_PACK_C_EXACT_SAME_SIZE_48_BYTES_CLEAN!";
        assert_eq!(pack_c_clean.len(), pack_a_orig_3299062.len());
        fs::write(cache_dir.join("006iwep27zienxygbz9ziw.r"), pack_c_clean).unwrap();

        // Pack D (59ptcpl3vpfm9gglplifq.r): missing from BundleFiles & StreamingAssets, waiting verified in TempFiles.
        let pack_d_clean = b"PACK_D_VERIFIED_TEMPFILE_DOWNLOAD_BYTES";
        fs::write(temp_dir.join("59ptcpl3vpfm9gglplifq.r.part"), pack_d_clean).unwrap();

        // Start on 3299062 and commit a real patch via TransactionManager (so originals/*.bak + receipt exist).
        let pack_a_path = cache_dir.join("0hgdzxjlellgtst3q0rva.r");
        fs::write(&pack_a_path, &pack_a_orig_3299062).unwrap();

        let tx = TransactionManager::new(&game, &state);
        let mut prefs = MemoryPrefsStore::default();
        prefs.set_binary("setting_42_36_h1", &[1, 2, 3]).unwrap();
        let taa_bak = TaaBackup {
            uid: "42".into(),
            key_36: "setting_42_36_h1".into(),
            prev_36: Some(vec![1, 2, 3]),
            key_42: "setting_42_42_h2".into(),
            prev_42: None,
        };
        prefs.set_binary("setting_42_36_h1", &[9, 9, 9]).unwrap();

        let lock = tx.acquire_lock().unwrap();
        let staged = vec![
            StagedFile {
                relative_path:
                    "AzurPromiliaJP_Data/.res/default_package/BundleFiles/0hgdzxjlellgtst3q0rva.r"
                        .into(),
                role: "pack_default_package_0".into(),
                new_bytes: pack_a_patched_3299062.clone(),
            },
            StagedFile {
                relative_path: "AzurPromiliaJP_Data/boot.config".into(),
                role: "boot_config".into(),
                new_bytes: b"d3d11-runtime-async-shader=1\n".to_vec(),
            },
            StagedFile {
                relative_path: "AzurPromiliaJP_Data/resources.assets".into(),
                role: "resources_assets".into(),
                new_bytes: b"RES_3299062_PAT".to_vec(),
            },
        ];
        let prep = tx
            .begin_transaction_locked(
                &lock,
                &staged,
                false,
                Some(taa_bak.clone()),
                None,
                Some(taa_bak),
                None,
            )
            .unwrap();
        tx.apply_files_locked(&lock, &prep, &staged).unwrap();
        let mut pkg_vers_3299062 = BTreeMap::new();
        pkg_vers_3299062.insert("default_package".into(), "3299062".into());
        let build_id = ReceiptBuildIdentity {
            assembly_sha256: Some(asm_sha),
            package_versions: pkg_vers_3299062,
            patched_slices: vec![PatchedBundleSlice {
                package: "default_package".into(),
                pack_relative_path:
                    "AzurPromiliaJP_Data/.res/default_package/BundleFiles/0hgdzxjlellgtst3q0rva.r"
                        .into(),
                original_pack_sha256: sha256_hex(&pack_a_orig_3299062),
                pack_offset: slice_a0_clean.len() as u32,
                original_size: slice_a1_clean.len() as u64,
                original_crc32: crc32(slice_a1_clean),
            }],
        };
        tx.finalize_transaction_locked(
            &lock,
            prep,
            ReceiptMetadata {
                language: "en",
                source: Some("lani27"),
                data_revision: "rev-3299062",
                catalog_sha256: "c1",
                mapping_sha256: "m1",
                build_identity: build_id,
                mods: vec!["disable_taa".into()],
                async_shaders: true,
                ..ReceiptMetadata::default()
            },
        )
        .unwrap();
        drop(lock);

        // Simulate game update 3299062 -> 3330236 while patched:
        // - Pack A gets a new slice_a0_3330236, while YooAsset copies our patched slice_a1_patch without CRC checking!
        // - Pack B gets a corrupt overflowed cache override alongside clean StreamingAssets copy.
        // - resources.assets gets cleanly updated to 3330236 bytes; boot.config remains patched.
        let slice_a0_3330236 = b"BUNDLE_A0_NEW_3330236_!!"; // 24 B
        let mut pack_a_clean_3330236 = Vec::new();
        pack_a_clean_3330236.extend_from_slice(slice_a0_3330236);
        pack_a_clean_3330236.extend_from_slice(slice_a1_clean);
        let mut pack_a_dirty_3330236 = Vec::new();
        pack_a_dirty_3330236.extend_from_slice(slice_a0_3330236);
        pack_a_dirty_3330236.extend_from_slice(slice_a1_patch);

        fs::write(&pack_a_path, &pack_a_dirty_3330236).unwrap();
        let pack_b_cache_path = cache_dir.join("qdfevq5hs3qgubrgdwoyua.r");
        fs::write(&pack_b_cache_path, pack_b_corrupt_cache).unwrap();
        fs::write(data_dir.join("resources.assets"), b"RES_3330236_NEW").unwrap();

        let manifest_3330236 = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_SCRIPTABLE.into(),
            package_name: "default_package".into(),
            package_version: "3330236".into(),
            package_note: String::new(),
            assets: vec![YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: 1,
                extra: [0; 4],
            }],
            asset_deps: vec![],
            bundles: vec![
                make_bundle(slice_a0_3330236, 0, 0),
                make_bundle(slice_a1_clean, 0, slice_a0_3330236.len() as u32),
                make_bundle(pack_b_clean, 1, 0),
                make_bundle(pack_c_clean, 2, 0),
                make_bundle(pack_d_clean, 3, 0),
            ],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![
                YooPackFileRecord::with_filename(
                    "0hgdzxjlellgtst3q0rva.r",
                    pack_a_clean_3330236.len() as u64,
                    crc32(&pack_a_clean_3330236),
                )
                .unwrap(),
                YooPackFileRecord::with_filename(
                    "qdfevq5hs3qgubrgdwoyua.r",
                    pack_b_clean.len() as u64,
                    crc32(pack_b_clean),
                )
                .unwrap(),
                YooPackFileRecord::with_filename(
                    "006iwep27zienxygbz9ziw.r",
                    pack_c_clean.len() as u64,
                    crc32(pack_c_clean),
                )
                .unwrap(),
                YooPackFileRecord::with_filename(
                    "59ptcpl3vpfm9gglplifq.r",
                    pack_d_clean.len() as u64,
                    crc32(pack_d_clean),
                )
                .unwrap(),
            ],
            trailing_bytes: vec![],
        };
        let m_bytes = manifest_3330236.serialize().unwrap();
        fs::write(
            manifest_dir.join("0release_default_package_3330236.bytes"),
            &m_bytes,
        )
        .unwrap();
        fs::write(
            manifest_dir.join("0release_default_package_3330236.hash"),
            md5_hex(&m_bytes),
        )
        .unwrap();

        // 1. Health check detects GameUpdated + all 3 issues accurately while Pack C stays clean.
        let health = inspect_install_health(&game, &state, HealthCheckOptions::default()).unwrap();
        assert_eq!(health.overall, OverallHealth::GameUpdated);
        assert!(matches!(health.build_drift, BuildDrift::GameUpdated { .. }));
        assert_eq!(health.packages.len(), 1);
        let pkg_rep = &health.packages[0];
        assert_eq!(pkg_rep.ok_archives, 1); // Pack C
        assert_eq!(pkg_rep.issues.len(), 3);
        let issue_a = pkg_rep
            .issues
            .iter()
            .find(|i| i.expected_filename.as_deref() == Some("0hgdzxjlellgtst3q0rva.r"))
            .unwrap();
        assert_eq!(issue_a.kind, ArchiveIssueKind::CacheCrcMismatch);
        assert!(issue_a.healable_from_backups);
        assert_eq!(issue_a.dirty_bundle_count, 1);

        let issue_b = pkg_rep
            .issues
            .iter()
            .find(|i| i.expected_filename.as_deref() == Some("qdfevq5hs3qgubrgdwoyua.r"))
            .unwrap();
        assert_eq!(issue_b.kind, ArchiveIssueKind::CacheSizeMismatch);
        assert!(issue_b.shipped_copy_present);
        assert!(!issue_b.healable_from_backups);

        let issue_d = pkg_rep
            .issues
            .iter()
            .find(|i| i.expected_filename.as_deref() == Some("59ptcpl3vpfm9gglplifq.r"))
            .unwrap();
        assert_eq!(issue_d.kind, ArchiveIssueKind::PendingTempDownloadVerified);

        // 2. Simulate an interrupted cache repair after writing Pack A; recovery must restore Pack A's
        //    pre-repair bytes and clear ONLY cache-repair-transaction.json without touching gameplay-installed.json!
        let pre_a_sha = sha256_hex(&pack_a_dirty_3330236);
        let rbak_dir = state.join(REPAIR_BACKUPS_DIR);
        fs::create_dir_all(&rbak_dir).unwrap();
        fs::write(
            rbak_dir.join(format!("{pre_a_sha}.bak")),
            &pack_a_dirty_3330236,
        )
        .unwrap();
        let fake_journal = CacheRepairJournal {
            schema: 1,
            started_at: Utc::now().to_rfc3339(),
            entries: vec![CacheRepairJournalEntry {
                relative_path:
                    "AzurPromiliaJP_Data/.res/default_package/BundleFiles/0hgdzxjlellgtst3q0rva.r"
                        .into(),
                action: CacheRepairAction::Heal,
                pre_repair_sha256: pre_a_sha,
                pre_repair_backup_name: format!("{}.bak", sha256_hex(&pack_a_dirty_3330236)),
                expected_post_size: Some(pack_a_clean_3330236.len() as u64),
                expected_post_crc32: Some(crc32(&pack_a_clean_3330236)),
                expected_post_sha256: Some(sha256_hex(&pack_a_clean_3330236)),
            }],
        };
        fs::write(
            state.join(REPAIR_JOURNAL_FILENAME),
            serde_json::to_vec_pretty(&fake_journal).unwrap(),
        )
        .unwrap();

        // S5: restore MUST be blocked while cache-repair-transaction.json exists.
        assert!(tx.restore_from_receipt().is_err());

        // S6: if external/newer game bytes appeared on disk, OR if a Heal target was externally removed,
        // recovery MUST refuse and keep the repair journal.
        fs::write(&pack_a_path, b"CONCURRENT_GAME_UPDATE_BYTES").unwrap();
        assert!(recover_interrupted_cache_repair(&game, &state).is_err());
        assert_eq!(
            fs::read(&pack_a_path).unwrap(),
            b"CONCURRENT_GAME_UPDATE_BYTES"
        );
        assert!(has_interrupted_cache_repair(&state));

        fs::remove_file(&pack_a_path).unwrap();
        assert!(recover_interrupted_cache_repair(&game, &state).is_err());
        assert!(!pack_a_path.exists());
        assert!(has_interrupted_cache_repair(&state));

        // Now place the recognized repaired bytes on disk: recovery restores pre-repair bytes and preserves receipt.
        fs::write(&pack_a_path, &pack_a_clean_3330236).unwrap();

        let rec_count = recover_interrupted_cache_repair(&game, &state).unwrap();
        assert_eq!(rec_count, 1);
        assert_eq!(fs::read(&pack_a_path).unwrap(), pack_a_dirty_3330236);
        assert!(!has_interrupted_cache_repair(&state));
        assert!(
            tx.load_receipt().unwrap().is_some(),
            "cache repair recovery must preserve gameplay-installed.json and TAA backups"
        );

        // S8: dry-run without a PrefsStore MUST report TAA unresolved (matching real execution).
        let dry_no_prefs = repair_cache_with_prefs::<MemoryPrefsStore>(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: true,
                retire_stale_receipt: true,
                dry_run: true,
            },
            None,
        )
        .unwrap();
        assert!(!dry_no_prefs.receipt_cleanup.retired);
        assert!(!dry_no_prefs.receipt_cleanup.unresolved.is_empty());

        // 3. Dry-run plans heal + purge + receipt cleanup without mutating disk.
        let dry = repair_cache_with_prefs(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: true,
                retire_stale_receipt: true,
                dry_run: true,
            },
            Some(&mut prefs),
        )
        .unwrap();
        assert_eq!(dry.healed.len(), 1);
        assert_eq!(dry.purged.len(), 1);
        let engine = crate::engine::PatchEngine::new(&game, &state);
        assert!(engine
            .purge_reviewed_cache(&["different-cache-pack.r".into()])
            .is_err());
        assert!(!has_interrupted_cache_repair(&state));
        assert!(dry.receipt_cleanup.retired);
        assert_eq!(fs::read(&pack_a_path).unwrap(), pack_a_dirty_3330236);
        assert!(pack_b_cache_path.is_file());

        // 4. Execute real repair: heal Pack A, purge Pack B cache override (leaving shipped copy intact!),
        //    leave unrelated same-size Pack C untouched, keep Pack D .part for YooAsset, restore boot.config + TAA,
        //    preserve updated resources.assets, and retire the stale receipt!
        let rep = repair_cache_with_prefs(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: true,
                retire_stale_receipt: true,
                dry_run: false,
            },
            Some(&mut prefs),
        )
        .unwrap();
        assert_eq!(rep.healed.len(), 1);
        assert_eq!(rep.healed[0].dirty_bundles_healed, 1);
        assert_eq!(rep.purged.len(), 1);
        assert_eq!(rep.pending_temp_downloads.len(), 1);
        assert!(rep.receipt_cleanup.retired);
        assert_eq!(rep.receipt_cleanup.files_restored, 1); // boot.config
        assert!(rep.receipt_cleanup.taa_restored);
        assert!(rep
            .receipt_cleanup
            .superseded_by_update
            .iter()
            .any(|p| p == "AzurPromiliaJP_Data/resources.assets"));

        assert_eq!(fs::read(&pack_a_path).unwrap(), pack_a_clean_3330236);
        assert!(!pack_b_cache_path.exists());
        assert_eq!(
            fs::read(shipped_dir.join("qdfevq5hs3qgubrgdwoyua.r")).unwrap(),
            pack_b_clean
        );
        assert_eq!(
            fs::read(cache_dir.join("006iwep27zienxygbz9ziw.r")).unwrap(),
            pack_c_clean
        );
        assert!(temp_dir.join("59ptcpl3vpfm9gglplifq.r.part").is_file());
        assert_eq!(
            fs::read(data_dir.join("boot.config")).unwrap(),
            b"d3d11-runtime-async-shader=0\n"
        );
        assert_eq!(
            fs::read(data_dir.join("resources.assets")).unwrap(),
            b"RES_3330236_NEW"
        );
        assert_eq!(
            prefs.get_binary("setting_42_36_h1").unwrap(),
            Some(vec![1, 2, 3])
        );
        assert!(tx.load_receipt().unwrap().is_none());

        // Post-repair health check: Pack A, B (now resolved from clean StreamingAssets!), and C are OK;
        // only Pack D remains pending in TempFiles.
        let after = inspect_install_health(&game, &state, HealthCheckOptions::default()).unwrap();
        assert_eq!(after.packages[0].ok_archives, 3);
        assert_eq!(after.packages[0].issues.len(), 1);
        assert_eq!(
            after.packages[0].issues[0].kind,
            ArchiveIssueKind::PendingTempDownloadVerified
        );
    }

    #[test]
    fn test_health_is_read_only_and_recognizes_healthy_patched_install() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("CleanStock");
        let state = game.join(".ap-patcher-state");
        let data_dir = game.join("AzurPromiliaJP_Data");
        let cache_dir = data_dir.join(".res/default_package/BundleFiles");
        let manifest_dir = data_dir.join(".res/default_package/ManifestFiles");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::write(data_dir.join("app.info"), "YostarJP\nAzurPromiliaJP\n").unwrap();
        fs::write(game.join("GameAssembly.dll"), b"ASM_V1").unwrap();

        let pack_orig = b"PACK_ORIG_EXACT_FIT_BYTES";
        let pack_patched = b"PACK_PATC_EXACT_FIT_BYTES";
        assert_eq!(pack_orig.len(), pack_patched.len());
        let pack_path = cache_dir.join("006iwep27zienxygbz9ziw.r");
        fs::write(&pack_path, pack_orig).unwrap();

        let m = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_SCRIPTABLE.into(),
            package_name: "default_package".into(),
            package_version: "3330236".into(),
            package_note: String::new(),
            assets: vec![],
            asset_deps: vec![],
            bundles: vec![make_bundle(pack_orig, 0, 0)],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![YooPackFileRecord::with_filename(
                "006iwep27zienxygbz9ziw.r",
                pack_orig.len() as u64,
                crc32(pack_orig),
            )
            .unwrap()],
            trailing_bytes: vec![],
        };
        let mb = m.serialize().unwrap();
        fs::write(
            manifest_dir.join("0release_default_package_3330236.bytes"),
            &mb,
        )
        .unwrap();
        fs::write(
            manifest_dir.join("0release_default_package_3330236.hash"),
            md5_hex(&mb),
        )
        .unwrap();

        // Read-only health check on clean stock install MUST NOT create .ap-patcher-state.
        let stock = inspect_install_health(&game, &state, HealthCheckOptions::default()).unwrap();
        assert_eq!(stock.overall, OverallHealth::HealthyStock);
        assert!(
            !state.exists(),
            "inspect_install_health must never create .ap-patcher-state"
        );

        // Apply an exact-fit patch (manifest CRC stays stock while pack bytes change) and verify
        // inspect_install_health classifies it as HealthyPatched, NOT CacheCrcMismatch.
        let tx = TransactionManager::new(&game, &state);
        let lock = tx.acquire_lock().unwrap();
        let staged = vec![StagedFile {
            relative_path:
                "AzurPromiliaJP_Data/.res/default_package/BundleFiles/006iwep27zienxygbz9ziw.r"
                    .into(),
            role: "pack_default_package_0".into(),
            new_bytes: pack_patched.to_vec(),
        }];
        let prep = tx
            .begin_transaction_locked(&lock, &staged, false, None, None, None, None)
            .unwrap();
        tx.apply_files_locked(&lock, &prep, &staged).unwrap();
        let mut vers = BTreeMap::new();
        vers.insert("default_package".into(), "3330236".into());
        tx.finalize_transaction_locked(
            &lock,
            prep,
            ReceiptMetadata {
                language: "en",
                source: Some("lani27"),
                data_revision: "rev-1",
                catalog_sha256: "c1",
                mapping_sha256: "m1",
                build_identity: ReceiptBuildIdentity {
                    assembly_sha256: Some(sha256_hex(b"ASM_V1")),
                    package_versions: vers,
                    patched_slices: vec![],
                },
                ..ReceiptMetadata::default()
            },
        )
        .unwrap();
        drop(lock);

        let patched = inspect_install_health(&game, &state, HealthCheckOptions::default()).unwrap();
        assert_eq!(patched.overall, OverallHealth::HealthyPatched);
        assert_eq!(patched.packages[0].patched_healthy_archives, 1);
        assert!(patched.packages[0].issues.is_empty());

        // S8: combined purge + retire on the SAME build (no GameUpdated) must reject BEFORE mutating cache.
        fs::write(&pack_path, b"CORRUPT_CACHE_BYTES_DIFFERENT_LEN").unwrap();
        let err = repair_cache_with_prefs::<MemoryPrefsStore>(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: true,
                retire_stale_receipt: true,
                dry_run: false,
            },
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("no confirmed game update"));
        assert!(
            pack_path.is_file(),
            "rejected retire-stale-receipt must not purge cache files first"
        );
    }

    #[test]
    fn retiring_a_stale_receipt_removes_kibo_hud_files() {
        use crate::hotfix::{
            apply_hotfix_plan, hotfix_dir, prepare_hotfix_plan, KiboHudOptions, HOTFIX_ASSEMBLY,
            HOTFIX_ASSEMBLY_NAME, HOTFIX_MANIFEST_NAME, KIBO_HUD_CONFIG_NAME,
        };
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("AZUPRO_JP");
        let state = game.join(".ap-patcher-state");
        let cache = dir.path().join("cache");
        let hotfix = hotfix_dir(&cache);
        fs::create_dir_all(game.join("AzurPromiliaJP_Data")).unwrap();
        fs::write(game.join("GameAssembly.dll"), b"ASM_V1").unwrap();
        fs::create_dir_all(&hotfix).unwrap();
        fs::write(hotfix.join(HOTFIX_ASSEMBLY_NAME), b"USER_DLL").unwrap();

        let tx = TransactionManager::new(&game, &state);
        let lock = tx.acquire_lock().unwrap();
        let options = KiboHudOptions {
            egg_hud: true,
            ..KiboHudOptions::default()
        };
        let plan = prepare_hotfix_plan(&tx, &cache, &options, None)
            .unwrap()
            .unwrap();
        let prep = tx
            .begin_transaction_locked(&lock, &[], false, None, None, None, Some(&plan))
            .unwrap();
        apply_hotfix_plan(&tx, &plan).unwrap();
        tx.finalize_transaction_locked(
            &lock,
            prep,
            ReceiptMetadata {
                language: "en",
                source: None,
                data_revision: "rev",
                catalog_sha256: "c",
                mapping_sha256: "m",
                build_identity: ReceiptBuildIdentity {
                    assembly_sha256: Some(sha256_hex(b"ASM_V1")),
                    ..Default::default()
                },
                ..ReceiptMetadata::default()
            },
        )
        .unwrap();
        // A transaction that does not know about the hotfix must not drop its record.
        assert!(tx
            .begin_transaction_locked(&lock, &[], false, None, None, None, None)
            .is_err());
        drop(lock);

        // The game updates and ships its own hotfix manifest.
        fs::write(game.join("GameAssembly.dll"), b"ASM_V2").unwrap();
        fs::write(hotfix.join(HOTFIX_MANIFEST_NAME), b"NEW_GAME_MANIFEST").unwrap();
        let retire = |dry_run| {
            let options = CacheRepairOptions {
                retire_stale_receipt: true,
                dry_run,
                ..Default::default()
            };
            repair_cache_with_prefs::<MemoryPrefsStore>(&game, &state, options, None)
                .unwrap()
                .receipt_cleanup
        };

        // A damaged backup keeps the receipt and every file.
        let saved = tx
            .originals_dir()
            .join(format!("{}.bak", sha256_hex(b"USER_DLL")));
        fs::write(&saved, b"CORRUPT").unwrap();
        let blocked = retire(false);
        assert!(!blocked.retired && blocked.unresolved.len() == 1);
        assert!(hotfix.join(KIBO_HUD_CONFIG_NAME).is_file());
        fs::write(&saved, b"USER_DLL").unwrap();

        let dry = retire(true);
        assert_eq!(dry.files_restored, 3);
        assert_eq!(
            fs::read(hotfix.join(HOTFIX_ASSEMBLY_NAME)).unwrap(),
            HOTFIX_ASSEMBLY
        );

        let done = retire(false);
        assert!(done.retired);
        assert_eq!(done.files_restored, 3);
        assert_eq!(done.superseded_by_update.len(), 1);
        assert_eq!(
            fs::read(hotfix.join(HOTFIX_ASSEMBLY_NAME)).unwrap(),
            b"USER_DLL"
        );
        assert_eq!(
            fs::read(hotfix.join(HOTFIX_MANIFEST_NAME)).unwrap(),
            b"NEW_GAME_MANIFEST"
        );
        assert!(!hotfix.join(KIBO_HUD_CONFIG_NAME).exists());
        assert!(!hotfix.join(crate::hotfix::KIBO_HUD_ASSEMBLY_NAME).exists());
        assert!(tx.load_receipt().unwrap().is_none());
    }

    #[test]
    fn test_repair_guards_shipped_files_corrupt_manifests_empty_pkg_and_junctions() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("AZUPRO_JP");
        let state = game.join(".ap-patcher-state");
        let data_dir = game.join("AzurPromiliaJP_Data");
        let sa_dir = data_dir.join("StreamingAssets/.res/default_package");
        let cache_dir = data_dir.join(".res/default_package/BundleFiles");
        let m_dir = data_dir.join(".res/default_package/ManifestFiles");
        fs::create_dir_all(&sa_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&m_dir).unwrap();
        fs::write(data_dir.join("app.info"), "YostarJP\nAzurPromiliaJP\n").unwrap();
        fs::write(game.join("GameAssembly.dll"), b"ASM_V1").unwrap();

        // S7: existing package directory with NO manifests must fail health (AttentionNeeded), not HealthyStock.
        let empty_health =
            inspect_install_health(&game, &state, HealthCheckOptions::default()).unwrap();
        assert_eq!(empty_health.overall, OverallHealth::AttentionNeeded);
        assert!(!empty_health.packages[0].manifest_errors.is_empty());

        // Commit a receipt for v20 patching a StreamingAssets file directly.
        let sa_pack = sa_dir.join("006iwep27zienxygbz9ziw.r");
        let sa_orig = b"SHIPPED_ORIG_PACK_BYTES";
        let sa_patched = b"SHIPPED_PATC_PACK_BYTES";
        fs::write(&sa_pack, sa_orig).unwrap();

        let tx = TransactionManager::new(&game, &state);
        let lock = tx.acquire_lock().unwrap();
        let staged = vec![StagedFile {
            relative_path:
                "AzurPromiliaJP_Data/StreamingAssets/.res/default_package/006iwep27zienxygbz9ziw.r"
                    .into(),
            role: "pack_default_package_0".into(),
            new_bytes: sa_patched.to_vec(),
        }];
        let prep = tx
            .begin_transaction_locked(&lock, &staged, false, None, None, None, None)
            .unwrap();
        tx.apply_files_locked(&lock, &prep, &staged).unwrap();
        let mut vers_20 = BTreeMap::new();
        vers_20.insert("default_package".into(), "20".into());
        tx.finalize_transaction_locked(
            &lock,
            prep,
            ReceiptMetadata {
                language: "en",
                source: Some("lani27"),
                data_revision: "rev-20",
                catalog_sha256: "c",
                mapping_sha256: "m",
                build_identity: ReceiptBuildIdentity {
                    assembly_sha256: Some(sha256_hex(b"ASM_V1")),
                    package_versions: vers_20,
                    patched_slices: vec![],
                },
                ..ReceiptMetadata::default()
            },
        )
        .unwrap();
        drop(lock);

        // S3: valid older v10 manifest in StreamingAssets + corrupt v20 manifest in ManifestFiles.
        // MUST report BuildDrift::Unknown (NOT GameUpdated 20 -> 10!) and refuse repair purge.
        let old_m = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_SCRIPTABLE.into(),
            package_name: "default_package".into(),
            package_version: "10".into(),
            package_note: String::new(),
            assets: vec![],
            asset_deps: vec![],
            bundles: vec![make_bundle(sa_orig, 0, 0)],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![YooPackFileRecord::with_filename(
                "006iwep27zienxygbz9ziw.r",
                sa_orig.len() as u64,
                crc32(sa_orig),
            )
            .unwrap()],
            trailing_bytes: vec![],
        };
        let old_mb = old_m.serialize().unwrap();
        fs::write(sa_dir.join("0release_default_package_10.bytes"), &old_mb).unwrap();
        fs::write(
            sa_dir.join("0release_default_package_10.hash"),
            md5_hex(&old_mb),
        )
        .unwrap();
        fs::write(m_dir.join("0release_default_package_20.bytes"), b"CORRUPT").unwrap();
        fs::write(
            m_dir.join("0release_default_package_20.hash"),
            "00000000000000000000000000000000",
        )
        .unwrap();
        let cache_pack = cache_dir.join("006iwep27zienxygbz9ziw.r");
        fs::write(&cache_pack, b"V20_CACHE_BYTES_LONGER").unwrap();

        let corrupt_health =
            inspect_install_health(&game, &state, HealthCheckOptions::default()).unwrap();
        assert!(
            matches!(corrupt_health.build_drift, BuildDrift::Unknown { .. }),
            "corrupt active manifest must yield Unknown, got {:?}",
            corrupt_health.build_drift
        );
        let rep_corrupt = repair_cache_with_prefs::<MemoryPrefsStore>(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: true,
                retire_stale_receipt: false,
                dry_run: false,
            },
            None,
        )
        .unwrap();
        assert!(rep_corrupt.purged.is_empty());
        assert!(
            cache_pack.is_file(),
            "must not purge against fallback older manifest when a manifest candidate is corrupt"
        );

        // S2: replace corrupt v20 with valid v30 manifest (confirmed GameUpdated 20 -> 30).
        // `verify_contained_non_streaming_path` still rejects `StreamingAssets/` (deletions never
        // touch shipped files), and missing/corrupt backups keep the receipt unresolved.
        fs::remove_file(m_dir.join("0release_default_package_20.bytes")).unwrap();
        fs::remove_file(m_dir.join("0release_default_package_20.hash")).unwrap();
        fs::remove_file(&cache_pack).unwrap();
        let mut new_m = old_m.clone();
        new_m.package_version = "30".into();
        let new_mb = new_m.serialize().unwrap();
        fs::write(m_dir.join("0release_default_package_30.bytes"), &new_mb).unwrap();
        fs::write(
            m_dir.join("0release_default_package_30.hash"),
            md5_hex(&new_mb),
        )
        .unwrap();

        assert!(verify_contained_non_streaming_path(
            &game,
            "azurpromiliajp_data/streamingassets/.res/default_package/006iwep27zienxygbz9ziw.r"
        )
        .is_err());

        // S2a: corrupt backup snapshot must refuse retiring and leave StreamingAssets untouched.
        let sa_bak = state
            .join("originals")
            .join(format!("{}.bak", sha256_hex(sa_orig)));
        fs::write(&sa_bak, b"CORRUPT_BACKUP").unwrap();
        let rep_bad_bak = repair_cache_with_prefs::<MemoryPrefsStore>(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: false,
                retire_stale_receipt: true,
                dry_run: false,
            },
            None,
        )
        .unwrap();
        assert!(!rep_bad_bak.receipt_cleanup.retired);
        assert_eq!(rep_bad_bak.receipt_cleanup.unresolved.len(), 1);
        assert_eq!(fs::read(&sa_pack).unwrap(), sa_patched);
        assert!(tx.load_receipt().unwrap().is_some());
        fs::write(&sa_bak, sa_orig).unwrap();

        // S4: Windows junction BundleFiles -> StreamingAssets/.res/default_package MUST be rejected!
        #[cfg(windows)]
        {
            fs::remove_dir_all(&cache_dir).unwrap();
            let link_win = cache_dir.to_string_lossy().replace('/', "\\");
            let target_win = sa_dir.to_string_lossy().replace('/', "\\");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J", &link_win, &target_win])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
            let j_rep = repair_cache_with_prefs::<MemoryPrefsStore>(
                &game,
                &state,
                CacheRepairOptions {
                    purge_unhealable: true,
                    retire_stale_receipt: false,
                    dry_run: false,
                },
                None,
            )
            .unwrap();
            assert!(j_rep.purged.is_empty());
            assert!(!j_rep.skipped.is_empty());
            assert!(
                sa_pack.is_file(),
                "junctioned BundleFiles must never allow purging StreamingAssets/"
            );
            fs::remove_dir(&cache_dir).unwrap();
            fs::create_dir_all(&cache_dir).unwrap();
        }

        // S2b: with a verified backup, stale-receipt retirement restores a StreamingAssets/ file
        // that still holds our exact patched_sha256 and cleanly retires the receipt.
        let rep_s2 = repair_cache_with_prefs::<MemoryPrefsStore>(
            &game,
            &state,
            CacheRepairOptions {
                purge_unhealable: false,
                retire_stale_receipt: true,
                dry_run: false,
            },
            None,
        )
        .unwrap();
        assert!(rep_s2.receipt_cleanup.retired);
        assert_eq!(rep_s2.receipt_cleanup.files_restored, 1);
        assert!(rep_s2.receipt_cleanup.unresolved.is_empty());
        assert_eq!(
            fs::read(&sa_pack).unwrap(),
            sa_orig,
            "verified receipt-owned StreamingAssets/ backup must restore cleanly on retire"
        );
        assert!(tx.load_receipt().unwrap().is_none());
    }
}
