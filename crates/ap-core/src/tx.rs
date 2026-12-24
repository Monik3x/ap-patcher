use crate::error::{PatchError, Result};
use crate::hash::{file_size_and_sha256, sha256_hex};
use crate::hotfix::{preflight_hotfix_restore, restore_hotfix_backup, HotfixBackup, HotfixPlan};
use crate::settings::TaaBackup;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

pub const RECEIPT_FILENAME: &str = "gameplay-installed.json";
pub const TRANSACTION_FILENAME: &str = "gameplay-transaction.json";
pub const REPAIR_JOURNAL_FILENAME: &str = "cache-repair-transaction.json";
pub const LOCK_FILENAME: &str = ".ap-patcher.lock";

/// Records a single packed sub-bundle modified during apply so post-update cache healing can
/// recover the exact original sub-bundle bytes directly from `.ap-patcher-state/originals/`
/// even after a game update deletes the previous build's YooAsset manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PatchedBundleSlice {
    pub package: String,
    /// Game-relative path of the source `.r` pack file that contained the clean original slice.
    pub pack_relative_path: String,
    /// SHA-256 of the clean original pack bytes (matches `<sha>.bak` in `originals/` when modified in place).
    pub original_pack_sha256: String,
    pub pack_offset: u32,
    pub original_size: u64,
    pub original_crc32: u32,
}

/// Game client build identity captured at apply time and stored in `InstallReceipt`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReceiptBuildIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub package_versions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patched_slices: Vec<PatchedBundleSlice>,
}

/// Descriptive `InstallReceipt` fields supplied when a transaction is finalized; file records and
/// prior settings come from the `PreparedTransaction`.
#[derive(Debug, Clone, Default)]
pub struct ReceiptMetadata<'a> {
    pub language: &'a str,
    pub source: Option<&'a str>,
    pub data_revision: &'a str,
    pub catalog_sha256: &'a str,
    pub mapping_sha256: &'a str,
    pub build_identity: ReceiptBuildIdentity,
    pub mods: Vec<String>,
    pub mob_distance_increase: Option<u16>,
    pub async_shaders: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilePatchRecord {
    /// Path relative to the game root directory (forward slashes).
    pub relative_path: String,
    pub role: String,
    /// True if this file did not exist before patching and must be removed on restore/recover.
    #[serde(default)]
    pub originally_absent: bool,
    pub original_sha256: String,
    pub original_size: u64,
    /// Verified on-disk SHA-256 immediately before this transaction began (equals `original_sha256`
    /// on fresh apply, or the prior installed revision's digest on re-apply).
    #[serde(default)]
    pub pre_tx_sha256: Option<String>,
    pub patched_sha256: String,
    pub patched_size: u64,
    /// Relative filename inside `<state_dir>/originals/` (empty when `originally_absent == true`).
    pub backup_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallReceipt {
    pub schema: u32,
    pub created_at: String,
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub data_revision: String,
    pub catalog_sha256: String,
    pub mapping_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub package_versions: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patched_slices: Vec<PatchedBundleSlice>,
    pub mods: Vec<String>,
    pub mob_distance_increase: Option<u16>,
    pub prev_async_shaders: bool,
    pub async_shaders: bool,
    pub taa_backup: Option<TaaBackup>,
    /// Kibo HUD files deployed outside the game root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotfix_backup: Option<HotfixBackup>,
    pub files: Vec<FilePatchRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionJournal {
    pub schema: u32,
    pub started_at: String,
    pub stage: String,
    #[serde(default)]
    pub prev_async_shaders: Option<bool>,
    #[serde(default)]
    pub taa_backup: Option<TaaBackup>,
    /// Additional previous-account TAA backup when switching `lastUid` during a re-apply.
    #[serde(default)]
    pub prior_taa_backup: Option<TaaBackup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hotfix_backup: Option<HotfixBackup>,
    pub files: Vec<FilePatchRecord>,
}

#[derive(Debug, Clone)]
pub struct StagedFile {
    pub relative_path: String,
    pub role: String,
    pub new_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PreparedTransaction {
    pub records: Vec<FilePatchRecord>,
    pub to_restore_dropped: Vec<FilePatchRecord>,
    pub true_prev_async: bool,
    pub taa_backup: Option<TaaBackup>,
    pub hotfix_backup: Option<HotfixBackup>,
}

/// Key under which a normalized game-relative path is deduplicated: Windows file names are
/// case-insensitive, so `Foo.r` and `foo.r` name the same file and must share one record.
fn path_identity(norm: &str) -> String {
    if cfg!(windows) {
        norm.to_lowercase()
    } else {
        norm.to_owned()
    }
}

/// OS-owned exclusive state-dir lock guard preventing concurrent patcher processes from racing.
/// Uses `File::try_lock()` (kernel `LockFileEx` on Windows, `flock` on Unix), which the OS
/// automatically releases if the process crashes or is forcibly terminated.
pub struct StateLock {
    _file: File,
}

impl StateLock {
    pub fn acquire(state_dir: &Path) -> Result<Self> {
        fs::create_dir_all(state_dir)?;
        let path = state_dir.join(LOCK_FILENAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock().map_err(|_| {
            PatchError::Recovery(format!(
                "another patcher operation is active (lock held on: {})",
                path.display()
            ))
        })?;
        Ok(Self { _file: file })
    }
}

/// Manages `<state_dir>/originals/`, `<state_dir>/gameplay-installed.json`, and
/// `<state_dir>/gameplay-transaction.json` for crash-safe atomic patching, multi-apply baseline
/// preservation, and byte-exact rollback.
pub struct TransactionManager {
    pub game_root: PathBuf,
    pub state_dir: PathBuf,
}

impl TransactionManager {
    pub fn new(game_root: &Path, state_dir: &Path) -> Self {
        Self {
            game_root: game_root.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
        }
    }

    pub fn originals_dir(&self) -> PathBuf {
        self.state_dir.join("originals")
    }

    pub fn receipt_path(&self) -> PathBuf {
        self.state_dir.join(RECEIPT_FILENAME)
    }

    pub fn journal_path(&self) -> PathBuf {
        self.state_dir.join(TRANSACTION_FILENAME)
    }

    pub fn acquire_lock(&self) -> Result<StateLock> {
        StateLock::acquire(&self.state_dir)
    }

    pub fn has_interrupted_transaction(&self) -> bool {
        self.journal_path().is_file()
    }

    pub fn has_interrupted_cache_repair(&self) -> bool {
        self.state_dir.join(REPAIR_JOURNAL_FILENAME).is_file()
    }

    pub fn load_receipt(&self) -> Result<Option<InstallReceipt>> {
        let p = self.receipt_path();
        if !p.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&p)?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub fn load_journal(&self) -> Result<Option<TransactionJournal>> {
        let p = self.journal_path();
        if !p.is_file() {
            return Ok(None);
        }
        let bytes = fs::read(&p)?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// Normalize and validate that `relative_path` is a strict relative descendant of
    /// `self.game_root` (no `..`, root/drive/UNC prefixes, NUL bytes, or symlink/reparse escapes).
    ///
    /// The returned string is the only accepted spelling: `.` and empty segments are rejected
    /// rather than normalized, as are `:` (NTFS streams) and trailing dots/spaces (which Win32
    /// strips), so one file cannot be addressed under two different receipt keys.
    fn resolve_game_path(&self, relative_path: &str) -> Result<(String, PathBuf)> {
        if relative_path.is_empty() || relative_path.contains('\0') {
            return Err(PatchError::Recovery(format!(
                "invalid empty or NUL-containing target path '{relative_path}'"
            )));
        }
        let norm = relative_path.replace('\\', "/");
        if norm.starts_with('/') || norm.ends_with('/') {
            return Err(PatchError::Recovery(format!(
                "target path '{relative_path}' must be relative to the game root"
            )));
        }
        for seg in norm.split('/') {
            if seg.is_empty()
                || seg == "."
                || seg.contains(':')
                || (seg.ends_with('.') && seg != "..")
                || seg.ends_with(' ')
            {
                return Err(PatchError::Recovery(format!(
                    "target path '{relative_path}' has a non-canonical segment '{seg}'"
                )));
            }
        }
        let mut clean = PathBuf::new();
        for comp in Path::new(&norm).components() {
            match comp {
                std::path::Component::Normal(seg) => clean.push(seg),
                _ => {
                    return Err(PatchError::Recovery(format!(
                        "target path '{relative_path}' escapes game root"
                    )));
                }
            }
        }
        let full = self.game_root.join(&clean);
        let root_canon = fs::canonicalize(&self.game_root).map_err(|e| {
            PatchError::Recovery(format!(
                "cannot resolve game root '{}': {e}",
                self.game_root.display()
            ))
        })?;
        let mut cur = self.game_root.clone();
        for seg in clean.iter() {
            cur.push(seg);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    if crate::health::is_symlink_or_reparse_point(&meta) {
                        return Err(PatchError::Recovery(format!(
                            "target path '{relative_path}' traverses a symlink at '{}'",
                            cur.display()
                        )));
                    }
                    let cur_canon = fs::canonicalize(&cur)?;
                    if !cur_canon.starts_with(&root_canon) {
                        return Err(PatchError::Recovery(format!(
                            "target path '{relative_path}' resolves outside game root"
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(PatchError::Io(e)),
            }
        }
        Ok((norm, full))
    }

    /// Validate that `backup_name` is a single filename under `self.originals_dir()`, and that
    /// neither `originals/` nor an existing snapshot is a symlink or reparse point resolving
    /// outside `state_dir`.
    pub(crate) fn resolve_backup_path(&self, backup_name: &str) -> Result<PathBuf> {
        if backup_name.is_empty()
            || backup_name.contains('\0')
            || backup_name.contains('/')
            || backup_name.contains('\\')
            || backup_name.contains(':')
        {
            return Err(PatchError::Recovery(format!(
                "invalid backup snapshot name '{backup_name}'"
            )));
        }
        let mut comps = Path::new(backup_name).components();
        let seg = match (comps.next(), comps.next()) {
            (Some(std::path::Component::Normal(seg)), None) => seg,
            _ => {
                return Err(PatchError::Recovery(format!(
                    "backup snapshot name '{backup_name}' escapes originals directory"
                )))
            }
        };
        let originals = self.checked_originals_dir()?;
        let path = originals.join(seg);
        match fs::symlink_metadata(&path) {
            Ok(meta) if crate::health::is_symlink_or_reparse_point(&meta) || !meta.is_file() => {
                Err(PatchError::Recovery(format!(
                    "backup snapshot '{}' is not a regular file inside originals/",
                    path.display()
                )))
            }
            Ok(_) | Err(_) => Ok(path),
        }
    }

    /// Return `originals_dir()` after verifying it is a real directory (not a symlink or
    /// junction) whose canonical path lies inside the canonical `state_dir`. A missing
    /// `originals/` is accepted; it is created by `ensure_originals_dir`.
    fn checked_originals_dir(&self) -> Result<PathBuf> {
        let dir = self.originals_dir();
        let meta = match fs::symlink_metadata(&dir) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(dir),
            Err(e) => return Err(PatchError::Io(e)),
        };
        let escapes = || {
            PatchError::Recovery(format!(
                "originals directory '{}' is a link or resolves outside the state directory",
                dir.display()
            ))
        };
        if crate::health::is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
            return Err(escapes());
        }
        let state_canon = fs::canonicalize(&self.state_dir)?;
        if fs::canonicalize(&dir)?.parent() != Some(state_canon.as_path()) {
            return Err(escapes());
        }
        Ok(dir)
    }

    fn ensure_originals_dir(&self) -> Result<PathBuf> {
        fs::create_dir_all(&self.state_dir)?;
        if let Err(e) = fs::create_dir(self.originals_dir()) {
            if e.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(PatchError::Io(e));
            }
        }
        self.checked_originals_dir()
    }

    /// Snapshot `original_bytes` as `originals/<sha256>.bak` and return `(backup_name, sha256)`.
    ///
    /// An existing snapshot is never trusted by filename alone: a missing or corrupt one is
    /// rewritten and verified by readback.
    pub(crate) fn store_verified_backup(&self, original_bytes: &[u8]) -> Result<(String, String)> {
        self.ensure_originals_dir()?;
        let sha = sha256_hex(original_bytes);
        let backup_name = format!("{sha}.bak");
        if self.read_verified_backup(&backup_name, &sha).is_err() {
            write_atomic(&self.resolve_backup_path(&backup_name)?, original_bytes)?;
            self.read_verified_backup(&backup_name, &sha)?;
        }
        Ok((backup_name, sha))
    }

    /// Read a snapshot contained in `originals/`, failing unless its bytes hash to
    /// `expected_sha256`.
    pub(crate) fn read_verified_backup(
        &self,
        backup_name: &str,
        expected_sha256: &str,
    ) -> Result<Vec<u8>> {
        let bytes = fs::read(self.resolve_backup_path(backup_name)?).map_err(|e| {
            PatchError::Recovery(format!("cannot read backup snapshot '{backup_name}': {e}"))
        })?;
        let actual = sha256_hex(&bytes);
        if actual != expected_sha256 {
            return Err(PatchError::ChecksumMismatch {
                target: format!("backup snapshot {backup_name}"),
                expected: expected_sha256.to_string(),
                actual,
            });
        }
        Ok(bytes)
    }

    /// Read the verified original baseline bytes for `relative_path`, returning `Ok(None)` if the
    /// file was originally absent on disk.
    pub fn read_original_baseline_opt(&self, relative_path: &str) -> Result<Option<Vec<u8>>> {
        let (norm, target_path) = self.resolve_game_path(relative_path)?;
        if let Some(receipt) = self.load_receipt()? {
            let key = path_identity(&norm);
            if let Some(rec) = receipt
                .files
                .iter()
                .find(|f| path_identity(&f.relative_path) == key)
            {
                if rec.originally_absent {
                    if target_path.is_file() {
                        let disk_sha = sha256_hex(&fs::read(&target_path)?);
                        if disk_sha != rec.patched_sha256 {
                            return Err(PatchError::Recovery(format!(
                                "file '{norm}' changed outside patcher since last apply; restore or repair before re-applying"
                            )));
                        }
                    }
                    return Ok(None);
                }
                let disk_bytes = fs::read(&target_path)?;
                let disk_sha = sha256_hex(&disk_bytes);
                if disk_sha != rec.patched_sha256 && disk_sha != rec.original_sha256 {
                    return Err(PatchError::Recovery(format!(
                        "file '{norm}' changed outside patcher since last apply; restore or repair before re-applying"
                    )));
                }
                return self
                    .read_verified_backup(&rec.backup_name, &rec.original_sha256)
                    .map(Some);
            }
        }
        if !target_path.is_file() {
            return Ok(None);
        }
        Ok(Some(fs::read(&target_path)?))
    }

    /// Read the verified original baseline bytes for `relative_path` (erroring if missing).
    pub fn read_original_baseline(&self, relative_path: &str) -> Result<Vec<u8>> {
        let norm = relative_path.replace('\\', "/");
        self.read_original_baseline_opt(&norm)?.ok_or_else(|| {
            PatchError::MissingContent(format!(
                "cannot read target '{}': file not found",
                self.game_root.join(&norm).display()
            ))
        })
    }

    /// Phase 1 (under an active `StateLock`): snapshot any newly touched originals (verifying any
    /// reused backup snapshot's SHA-256 BEFORE replacing the target), record each file's verified
    /// `pre_tx_sha256` alongside `original_sha256` and `patched_sha256`, and persist the WAL
    /// `TransactionJournal` BEFORE any game file or registry mutation occurs.
    pub fn begin_transaction_locked(
        &self,
        lock: &StateLock,
        staged: &[StagedFile],
        prev_async_shaders: bool,
        journal_taa_backup: Option<TaaBackup>,
        prior_taa_backup: Option<TaaBackup>,
        receipt_taa_backup: Option<TaaBackup>,
    ) -> Result<PreparedTransaction> {
        self.begin_transaction_with_hotfix_locked(
            lock,
            staged,
            prev_async_shaders,
            journal_taa_backup,
            prior_taa_backup,
            receipt_taa_backup,
            None,
        )
    }

    /// `begin_transaction_locked` that also journals a hotfix change. The caller applies the plan
    /// with `apply_hotfix_plan` in Phase 2.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_transaction_with_hotfix_locked(
        &self,
        _lock: &StateLock,
        staged: &[StagedFile],
        prev_async_shaders: bool,
        journal_taa_backup: Option<TaaBackup>,
        prior_taa_backup: Option<TaaBackup>,
        receipt_taa_backup: Option<TaaBackup>,
        hotfix: Option<&HotfixPlan>,
    ) -> Result<PreparedTransaction> {
        if self.has_interrupted_transaction() {
            return Err(PatchError::Recovery(
                "An interrupted transaction journal exists; run recovery first".into(),
            ));
        }
        if self.has_interrupted_cache_repair() {
            return Err(PatchError::Recovery(
                "An interrupted cache repair journal exists; run recovery before starting a new patch transaction"
                    .into(),
            ));
        }

        let prior_receipt = self.load_receipt()?;
        if hotfix.is_none()
            && prior_receipt
                .as_ref()
                .is_some_and(|r| r.hotfix_backup.is_some())
        {
            // Finalizing would drop the only record of the deployed hotfix files.
            return Err(PatchError::Recovery(
                "installed Kibo HUD files are not covered by this transaction".into(),
            ));
        }
        let mut prior_by_path: HashMap<String, FilePatchRecord> = HashMap::new();
        for f in prior_receipt.iter().flat_map(|r| &r.files) {
            if prior_by_path
                .insert(path_identity(&f.relative_path), f.clone())
                .is_some()
            {
                return Err(PatchError::Recovery(format!(
                    "receipt lists '{}' more than once",
                    f.relative_path
                )));
            }
        }

        let true_prev_async = prior_receipt
            .as_ref()
            .map(|r| r.prev_async_shaders)
            .unwrap_or(prev_async_shaders);

        self.ensure_originals_dir()?;
        let mut records = Vec::with_capacity(staged.len());
        let mut staged_paths = HashSet::new();

        for item in staged {
            let (norm, target_path) = self.resolve_game_path(&item.relative_path)?;
            let key = path_identity(&norm);
            if !staged_paths.insert(key.clone()) {
                return Err(PatchError::Recovery(format!(
                    "duplicate staged target '{norm}'"
                )));
            }
            let patched_sha = sha256_hex(&item.new_bytes);

            if let Some(prev_rec) = prior_by_path.get(&key) {
                if prev_rec.originally_absent {
                    let pre_sha = if target_path.is_file() {
                        let disk_sha = sha256_hex(&fs::read(&target_path)?);
                        if disk_sha != prev_rec.patched_sha256 {
                            return Err(PatchError::Recovery(format!(
                                "file '{norm}' modified externally; refusing to overwrite baseline"
                            )));
                        }
                        Some(disk_sha)
                    } else {
                        None
                    };
                    records.push(FilePatchRecord {
                        relative_path: norm,
                        role: item.role.clone(),
                        originally_absent: true,
                        original_sha256: String::new(),
                        original_size: 0,
                        pre_tx_sha256: pre_sha,
                        patched_sha256: patched_sha,
                        patched_size: item.new_bytes.len() as u64,
                        backup_name: String::new(),
                    });
                } else {
                    let disk_sha = sha256_hex(&fs::read(&target_path)?);
                    if disk_sha != prev_rec.patched_sha256 && disk_sha != prev_rec.original_sha256 {
                        return Err(PatchError::Recovery(format!(
                            "file '{norm}' modified externally; refusing to overwrite baseline"
                        )));
                    }
                    self.read_verified_backup(&prev_rec.backup_name, &prev_rec.original_sha256)?;
                    records.push(FilePatchRecord {
                        relative_path: norm,
                        role: item.role.clone(),
                        originally_absent: false,
                        original_sha256: prev_rec.original_sha256.clone(),
                        original_size: prev_rec.original_size,
                        pre_tx_sha256: Some(disk_sha),
                        patched_sha256: patched_sha,
                        patched_size: item.new_bytes.len() as u64,
                        backup_name: prev_rec.backup_name.clone(),
                    });
                }
            } else if !target_path.is_file() {
                records.push(FilePatchRecord {
                    relative_path: norm,
                    role: item.role.clone(),
                    originally_absent: true,
                    original_sha256: String::new(),
                    original_size: 0,
                    pre_tx_sha256: None,
                    patched_sha256: patched_sha,
                    patched_size: item.new_bytes.len() as u64,
                    backup_name: String::new(),
                });
            } else {
                let orig_bytes = fs::read(&target_path).map_err(|e| {
                    PatchError::MissingContent(format!(
                        "cannot read target '{}': {e}",
                        target_path.display()
                    ))
                })?;
                let (backup_name, orig_sha) = self.store_verified_backup(&orig_bytes)?;
                records.push(FilePatchRecord {
                    relative_path: norm,
                    role: item.role.clone(),
                    originally_absent: false,
                    original_sha256: orig_sha.clone(),
                    original_size: orig_bytes.len() as u64,
                    pre_tx_sha256: Some(orig_sha),
                    patched_sha256: patched_sha,
                    patched_size: item.new_bytes.len() as u64,
                    backup_name,
                });
            }
        }

        // Track any file patched in `prior_receipt` that is no longer in `staged` so both normal
        // commit and crash recovery know its verified pre-tx revision and original baseline.
        let mut to_restore_dropped: Vec<FilePatchRecord> = Vec::new();
        for prev_rec in prior_receipt.iter().flat_map(|r| &r.files) {
            if !staged_paths.contains(&path_identity(&prev_rec.relative_path)) {
                let path = &prev_rec.relative_path;
                let (_, target_path) = self.resolve_game_path(path)?;
                let pre_sha = if target_path.is_file() {
                    let disk_sha = sha256_hex(&fs::read(&target_path)?);
                    if disk_sha != prev_rec.patched_sha256
                        && (prev_rec.originally_absent || disk_sha != prev_rec.original_sha256)
                    {
                        return Err(PatchError::Recovery(format!(
                            "dropped file '{path}' modified externally; refusing to overwrite"
                        )));
                    }
                    Some(disk_sha)
                } else if prev_rec.originally_absent {
                    None
                } else {
                    return Err(PatchError::Recovery(format!(
                        "dropped file '{path}' missing on disk; refusing to silently overwrite"
                    )));
                };
                to_restore_dropped.push(FilePatchRecord {
                    relative_path: prev_rec.relative_path.clone(),
                    role: prev_rec.role.clone(),
                    originally_absent: prev_rec.originally_absent,
                    original_sha256: prev_rec.original_sha256.clone(),
                    original_size: prev_rec.original_size,
                    pre_tx_sha256: pre_sha,
                    patched_sha256: prev_rec.original_sha256.clone(),
                    patched_size: prev_rec.original_size,
                    backup_name: prev_rec.backup_name.clone(),
                });
            }
        }

        let mut journal_files = records.clone();
        journal_files.extend(to_restore_dropped.iter().cloned());

        let journal = TransactionJournal {
            schema: 1,
            started_at: Utc::now().to_rfc3339(),
            stage: "applying".into(),
            prev_async_shaders: Some(true_prev_async),
            taa_backup: journal_taa_backup,
            prior_taa_backup,
            hotfix_backup: hotfix.map(|p| p.journal_backup().clone()),
            files: journal_files,
        };
        write_atomic(&self.journal_path(), &serde_json::to_vec_pretty(&journal)?)?;

        Ok(PreparedTransaction {
            records,
            to_restore_dropped,
            true_prev_async,
            taa_backup: receipt_taa_backup,
            hotfix_backup: hotfix.and_then(|p| p.receipt_backup().cloned()),
        })
    }

    /// Phase 2 (under an active `StateLock`): restore dropped files and atomically write + verify
    /// all staged game files.
    pub fn apply_files_locked(
        &self,
        _lock: &StateLock,
        prep: &PreparedTransaction,
        staged: &[StagedFile],
    ) -> Result<()> {
        if !prep.to_restore_dropped.is_empty() {
            self.restore_file_list(&prep.to_restore_dropped, false)?;
        }
        for (item, rec) in staged.iter().zip(prep.records.iter()) {
            let (_, target_path) = self.resolve_game_path(&rec.relative_path)?;
            write_atomic(&target_path, &item.new_bytes)?;
            let readback = fs::read(&target_path)?;
            let actual_sha = sha256_hex(&readback);
            if actual_sha != rec.patched_sha256 {
                return Err(PatchError::ChecksumMismatch {
                    target: rec.relative_path.clone(),
                    expected: rec.patched_sha256.clone(),
                    actual: actual_sha,
                });
            }
        }
        Ok(())
    }

    /// Phase 3 (under an active `StateLock`): publish `InstallReceipt` and remove the WAL journal
    /// ONLY AFTER game files and settings mutations have all succeeded.
    pub fn finalize_transaction_locked(
        &self,
        _lock: &StateLock,
        prep: PreparedTransaction,
        meta: ReceiptMetadata<'_>,
    ) -> Result<InstallReceipt> {
        let receipt = InstallReceipt {
            schema: 1,
            created_at: Utc::now().to_rfc3339(),
            language: meta.language.to_string(),
            source: meta.source.map(str::to_string),
            data_revision: meta.data_revision.to_string(),
            catalog_sha256: meta.catalog_sha256.to_string(),
            mapping_sha256: meta.mapping_sha256.to_string(),
            assembly_sha256: meta.build_identity.assembly_sha256,
            package_versions: meta.build_identity.package_versions,
            patched_slices: meta.build_identity.patched_slices,
            mods: meta.mods,
            mob_distance_increase: meta.mob_distance_increase,
            prev_async_shaders: prep.true_prev_async,
            async_shaders: meta.async_shaders,
            taa_backup: prep.taa_backup,
            hotfix_backup: prep.hotfix_backup,
            files: prep.records,
        };
        write_atomic(&self.receipt_path(), &serde_json::to_vec_pretty(&receipt)?)?;
        if self.journal_path().is_file() {
            fs::remove_file(self.journal_path())?;
        }
        Ok(receipt)
    }

    /// Convenience single-call file-only commit (for callers without external settings mutations).
    #[allow(clippy::too_many_arguments)]
    pub fn commit(
        &self,
        staged: &[StagedFile],
        language: &str,
        data_revision: &str,
        catalog_sha256: &str,
        mapping_sha256: &str,
        mods: Vec<String>,
        mob_distance_increase: Option<u16>,
        prev_async_shaders: bool,
        async_shaders: bool,
        taa_backup: Option<TaaBackup>,
    ) -> Result<InstallReceipt> {
        let lock = self.acquire_lock()?;
        let prep = self.begin_transaction_locked(
            &lock,
            staged,
            prev_async_shaders,
            taa_backup.clone(),
            None,
            taa_backup,
        )?;
        self.apply_files_locked(&lock, &prep, staged)?;
        self.finalize_transaction_locked(
            &lock,
            prep,
            ReceiptMetadata {
                language,
                source: None,
                data_revision,
                catalog_sha256,
                mapping_sha256,
                build_identity: ReceiptBuildIdentity::default(),
                mods,
                mob_distance_increase,
                async_shaders,
            },
        )
    }

    /// Restore all files recorded in `gameplay-installed.json`, including deployed Kibo HUD files,
    /// under an active `StateLock`, retaining the receipt until the caller calls
    /// `finalize_restore_locked` after settings restore.
    pub fn restore_files_locked(&self, _lock: &StateLock) -> Result<(usize, InstallReceipt)> {
        if self.has_interrupted_transaction() {
            return Err(PatchError::Recovery(
                "An interrupted transaction journal exists; run recovery before restoring".into(),
            ));
        }
        if self.has_interrupted_cache_repair() {
            return Err(PatchError::Recovery(
                "An interrupted cache repair journal exists; run recovery before restoring".into(),
            ));
        }
        let receipt = self
            .load_receipt()?
            .ok_or_else(|| PatchError::Recovery("No installed patch receipt found".into()))?;
        let restored =
            self.restore_files_and_hotfix(&receipt.files, true, receipt.hotfix_backup.as_ref())?;
        Ok((restored, receipt))
    }

    /// Remove `gameplay-installed.json` once BOTH file and settings restoration have succeeded.
    pub fn finalize_restore_locked(&self, _lock: &StateLock) -> Result<()> {
        if self.receipt_path().is_file() {
            fs::remove_file(self.receipt_path())?;
        }
        Ok(())
    }

    /// Convenience single-call restore (for callers without external settings).
    pub fn restore_from_receipt(&self) -> Result<(usize, InstallReceipt)> {
        let lock = self.acquire_lock()?;
        let (restored, receipt) = self.restore_files_locked(&lock)?;
        self.finalize_restore_locked(&lock)?;
        Ok((restored, receipt))
    }

    /// Recover all files listed in `gameplay-transaction.json`, including deployed Kibo HUD files,
    /// under an active `StateLock`, retaining journal and receipt until `finalize_recover_locked`
    /// after settings recovery.
    pub fn recover_files_locked(
        &self,
        _lock: &StateLock,
    ) -> Result<(usize, TransactionJournal, Option<InstallReceipt>)> {
        let journal = self.load_journal()?.ok_or_else(|| {
            PatchError::Recovery("No interrupted transaction journal found".into())
        })?;
        let stale_receipt = self.load_receipt().ok().flatten();
        let restored =
            self.restore_files_and_hotfix(&journal.files, false, journal.hotfix_backup.as_ref())?;
        Ok((restored, journal, stale_receipt))
    }

    /// Restore game files, then the hotfix directory. The hotfix is checked first so a conflict
    /// there leaves the game files alone too.
    fn restore_files_and_hotfix(
        &self,
        files: &[FilePatchRecord],
        is_normal_restore: bool,
        hotfix: Option<&HotfixBackup>,
    ) -> Result<usize> {
        if let Some(backup) = hotfix {
            preflight_hotfix_restore(self, backup)?;
        }
        let mut restored = self.restore_file_list(files, is_normal_restore)?;
        if let Some(backup) = hotfix {
            restored += restore_hotfix_backup(self, backup)?;
        }
        Ok(restored)
    }

    /// Remove stale receipt and WAL journal once BOTH file and settings recovery have succeeded.
    pub fn finalize_recover_locked(&self, _lock: &StateLock) -> Result<()> {
        if self.receipt_path().is_file() {
            fs::remove_file(self.receipt_path())?;
        }
        if self.journal_path().is_file() {
            fs::remove_file(self.journal_path())?;
        }
        Ok(())
    }

    /// Convenience single-call recovery (for tests without external settings).
    #[cfg(test)]
    pub fn recover_interrupted(&self) -> Result<(usize, Option<InstallReceipt>)> {
        let lock = self.acquire_lock()?;
        let (restored, _journal, stale) = self.recover_files_locked(&lock)?;
        self.finalize_recover_locked(&lock)?;
        Ok((restored, stale))
    }

    /// Preflight every record before mutating any file on disk so a later conflict or corrupt
    /// backup cannot leave an installation half-restored.
    fn restore_file_list(
        &self,
        files: &[FilePatchRecord],
        is_normal_restore: bool,
    ) -> Result<usize> {
        enum PlannedAction<'a> {
            RemoveCreated(PathBuf),
            RestoreFromBackup {
                target_path: PathBuf,
                rec: &'a FilePatchRecord,
            },
        }

        let mut plan: Vec<PlannedAction<'_>> = Vec::with_capacity(files.len());
        let mut seen_targets: HashSet<String> = HashSet::with_capacity(files.len());
        let mut verified_backups: HashMap<String, String> = HashMap::new();

        for rec in files {
            let (norm, target_path) = self.resolve_game_path(&rec.relative_path)?;
            if !seen_targets.insert(path_identity(&norm)) {
                return Err(PatchError::Recovery(format!(
                    "duplicate target '{}' in restore list",
                    rec.relative_path
                )));
            }

            if rec.originally_absent {
                if !target_path.is_file() {
                    continue;
                }
                let (_, cur_sha) = file_size_and_sha256(&target_path)?;
                let matches_pre_tx = rec.pre_tx_sha256.as_deref() == Some(cur_sha.as_str());
                if cur_sha != rec.patched_sha256 && !matches_pre_tx {
                    return Err(PatchError::Recovery(format!(
                        "created file '{}' was modified externally; preserved unchanged",
                        rec.relative_path
                    )));
                }
                plan.push(PlannedAction::RemoveCreated(target_path));
                continue;
            }

            if !target_path.is_file() {
                if is_normal_restore {
                    if rec.relative_path.starts_with("AzurPromiliaJP_Data/.res/") {
                        // Removed by a game update's YooAsset cache cleanup; do not resurrect obsolete packs/manifests.
                        continue;
                    }
                    return Err(PatchError::Recovery(format!(
                        "tracked file '{}' is missing on disk; refusing to resurrect an obsolete shipped file (run 'ap-patch inspect health' or launcher repair)",
                        rec.relative_path
                    )));
                }
            } else {
                let (_, cur_sha) = file_size_and_sha256(&target_path)?;
                if cur_sha == rec.original_sha256 {
                    continue;
                }
                let matches_pre_tx = rec.pre_tx_sha256.as_deref() == Some(cur_sha.as_str());
                if cur_sha != rec.patched_sha256 && !matches_pre_tx {
                    return Err(PatchError::Recovery(format!(
                        "file '{}' matches neither recorded original, pre-transaction, nor patched SHA-256; preserved unchanged",
                        rec.relative_path
                    )));
                }
            }

            let backup_path = self.resolve_backup_path(&rec.backup_name)?;
            let backup_sha = match verified_backups.get(&rec.backup_name) {
                Some(sha) => sha.clone(),
                None => {
                    let (_, sha) = file_size_and_sha256(&backup_path).map_err(|_| {
                        PatchError::Recovery(format!(
                            "backup snapshot '{}' for '{}' is missing",
                            rec.backup_name, rec.relative_path
                        ))
                    })?;
                    verified_backups.insert(rec.backup_name.clone(), sha.clone());
                    sha
                }
            };
            if backup_sha != rec.original_sha256 {
                return Err(PatchError::ChecksumMismatch {
                    target: format!("backup snapshot {}", rec.backup_name),
                    expected: rec.original_sha256.clone(),
                    actual: backup_sha,
                });
            }

            plan.push(PlannedAction::RestoreFromBackup { target_path, rec });
        }

        let mut restored = 0usize;
        for action in plan {
            match action {
                PlannedAction::RemoveCreated(target_path) => {
                    fs::remove_file(&target_path)?;
                    restored += 1;
                }
                PlannedAction::RestoreFromBackup { target_path, rec } => {
                    let backup_bytes =
                        self.read_verified_backup(&rec.backup_name, &rec.original_sha256)?;
                    write_atomic(&target_path, &backup_bytes)?;
                    let (_, verify_sha) = file_size_and_sha256(&target_path)?;
                    if verify_sha != rec.original_sha256 {
                        return Err(PatchError::ChecksumMismatch {
                            target: rec.relative_path.clone(),
                            expected: rec.original_sha256.clone(),
                            actual: verify_sha,
                        });
                    }
                    restored += 1;
                }
            }
        }
        Ok(restored)
    }
}

/// Replace `target` atomically without an unguarded delete window on Windows (`MoveFileExW` with
/// `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`).
pub fn write_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    write_atomic_with_pre_replace_check(target, bytes, || Ok(()))
}

/// Guarded atomic replace for existing verified directories: never creates missing parent
/// directories, validates `check` BEFORE exclusively creating (`create_new`) and fsyncing the
/// sibling temp file, and re-validates `check` immediately before the atomic replace syscall.
pub(crate) fn write_atomic_with_pre_replace_check<F>(
    target: &Path,
    bytes: &[u8],
    mut check: F,
) -> Result<()>
where
    F: FnMut() -> Result<()>,
{
    check()?;

    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let pid = std::process::id();
    let tmp = target.with_extension(format!(
        "{}.{pid}-{seq}.ap_tmp",
        target.extension().and_then(|e| e.to_str()).unwrap_or("bin")
    ));
    {
        use std::io::Write;
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let write_res = f.write_all(bytes).and_then(|_| f.sync_all());
        drop(f);
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return Err(e.into());
        }
    }

    if let Err(e) = check() {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        extern "system" {
            fn MoveFileExW(src: *const u16, dst: *const u16, flags: u32) -> i32;
        }
        let src_w: Vec<u16> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_w: Vec<u16> = target.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            let _ = fs::remove_file(&tmp);
            return Err(PatchError::Io(err));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::rename(&tmp, target)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_state_lock_blocks_concurrent_holder_and_allows_recovery_with_leftover_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");

        // While live holder holds the lock, a second acquire must fail immediately.
        let lock1 = StateLock::acquire(&state).unwrap();
        assert!(StateLock::acquire(&state).is_err());
        drop(lock1);

        // Lockfile path still exists on disk (simulating a killed process that never ran Drop),
        // yet the OS released the handle lock, so the next operation succeeds immediately!
        assert!(state.join(LOCK_FILENAME).is_file());
        let _lock2 = StateLock::acquire(&state).unwrap();
    }

    #[test]
    fn test_interrupted_reapply_between_two_replacements_recovers_both_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let state = dir.path().join("state");
        fs::create_dir_all(&game).unwrap();
        let f1 = game.join("a.bin");
        let f2 = game.join("b.bin");
        let f3 = game.join("c.bin");
        fs::write(&f1, b"ORIG_A").unwrap();
        fs::write(&f2, b"ORIG_B").unwrap();
        fs::write(&f3, b"ORIG_C").unwrap();

        let tx = TransactionManager::new(&game, &state);
        // Apply #1 installs revision A across all 3 files.
        tx.commit(
            &[
                StagedFile {
                    relative_path: "a.bin".into(),
                    role: "a".into(),
                    new_bytes: b"REV_A_1".to_vec(),
                },
                StagedFile {
                    relative_path: "b.bin".into(),
                    role: "b".into(),
                    new_bytes: b"REV_A_2".to_vec(),
                },
                StagedFile {
                    relative_path: "c.bin".into(),
                    role: "c".into(),
                    new_bytes: b"REV_A_3".to_vec(),
                },
            ],
            "en",
            "rev1",
            "c1",
            "m1",
            vec!["mod1".into()],
            None,
            true,
            true,
            None,
        )
        .unwrap();

        // Begin Apply #2 targeting revision B for a.bin & b.bin, dropping c.bin.
        let staged_b = vec![
            StagedFile {
                relative_path: "a.bin".into(),
                role: "a".into(),
                new_bytes: b"REV_B_1".to_vec(),
            },
            StagedFile {
                relative_path: "b.bin".into(),
                role: "b".into(),
                new_bytes: b"REV_B_2".to_vec(),
            },
        ];
        {
            let lock = tx.acquire_lock().unwrap();
            let _prep = tx
                .begin_transaction_locked(&lock, &staged_b, true, None, None, None)
                .unwrap();
            // Simulate hard crash AFTER replacing a.bin with REV_B_1, while b.bin and c.bin
            // STILL hold REV_A_2 and REV_A_3!
            write_atomic(&f1, b"REV_B_1").unwrap();
            // Lock drops (as OS releases handle on process kill), leaving journal & lockfile on disk.
        }

        assert!(tx.has_interrupted_transaction());
        assert!(state.join(LOCK_FILENAME).is_file());

        // Recovery must accept REV_B_1 (patched), REV_A_2 (pre_tx), and REV_A_3 (dropped pre_tx)
        // and restore ALL three files back to ORIG_A, ORIG_B, ORIG_C!
        let (recovered, stale) = tx.recover_interrupted().unwrap();
        assert_eq!(recovered, 3);
        assert!(stale.is_some());
        assert_eq!(fs::read(&f1).unwrap(), b"ORIG_A");
        assert_eq!(fs::read(&f2).unwrap(), b"ORIG_B");
        assert_eq!(fs::read(&f3).unwrap(), b"ORIG_C");
        assert!(tx.load_receipt().unwrap().is_none());
        assert!(!tx.has_interrupted_transaction());
    }

    #[cfg(windows)]
    #[test]
    fn test_killed_child_process_releases_os_lock_for_recovery() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let state = dir.path().join("state");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&state).unwrap();
        let f1 = game.join("target.bin");
        fs::write(&f1, b"ORIG_DATA").unwrap();

        let tx = TransactionManager::new(&game, &state);
        {
            let lock = tx.acquire_lock().unwrap();
            let staged = vec![StagedFile {
                relative_path: "target.bin".into(),
                role: "test".into(),
                new_bytes: b"PATCHED_DATA".to_vec(),
            }];
            let _prep = tx
                .begin_transaction_locked(&lock, &staged, false, None, None, None)
                .unwrap();
            write_atomic(&f1, b"PATCHED_DATA").unwrap();
        }

        let lock_path = state.join(LOCK_FILENAME);
        let script = format!(
            "$fs = [System.IO.File]::Open('{}', [System.IO.FileMode]::OpenOrCreate, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::ReadWrite); $fs.Lock(0, 1); [Console]::Out.WriteLine('LOCKED'); [Console]::Out.Flush(); Start-Sleep -Seconds 30",
            lock_path.display().to_string().replace('\'', "''")
        );
        let mut child = Command::new("powershell")
            .args(["-NoProfile", "-Command", &script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn powershell lock holder");

        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "LOCKED");

        // While the child process is alive holding the OS lock, recovery MUST be blocked.
        assert!(tx.recover_interrupted().is_err());

        // Forcibly terminate the child process (no cleanup / Drop runs!).
        child.kill().unwrap();
        let _ = child.wait();

        // Lockfile path still exists on disk, yet the OS released the handle lock, so recovery MUST succeed!
        assert!(lock_path.is_file());
        let (recovered, _) = tx.recover_interrupted().unwrap();
        assert_eq!(recovered, 1);
        assert_eq!(fs::read(&f1).unwrap(), b"ORIG_DATA");
        assert!(!tx.has_interrupted_transaction());
    }

    #[test]
    fn test_corrupt_existing_backup_is_healed_before_target_write() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let state = dir.path().join("state");
        fs::create_dir_all(&game).unwrap();
        let f1 = game.join("data.bin");
        let orig_bytes = b"TRUE_ORIGINAL_CONTENT";
        fs::write(&f1, orig_bytes).unwrap();

        let tx = TransactionManager::new(&game, &state);
        fs::create_dir_all(tx.originals_dir()).unwrap();
        let corrupt_bak = tx
            .originals_dir()
            .join(format!("{}.bak", sha256_hex(orig_bytes)));
        fs::write(&corrupt_bak, b"CORRUPTED_STALE_BACKUP").unwrap();

        // Commit MUST detect the corrupt backup by SHA-256 and overwrite it with true original
        // bytes BEFORE modifying `data.bin`!
        tx.commit(
            &[StagedFile {
                relative_path: "data.bin".into(),
                role: "data".into(),
                new_bytes: b"PATCHED_CONTENT".to_vec(),
            }],
            "en",
            "rev1",
            "c1",
            "m1",
            vec![],
            None,
            false,
            false,
            None,
        )
        .unwrap();

        assert_eq!(fs::read(&corrupt_bak).unwrap(), orig_bytes);
        let (restored, _) = tx.restore_from_receipt().unwrap();
        assert_eq!(restored, 1);
        assert_eq!(fs::read(&f1).unwrap(), orig_bytes);
    }

    #[test]
    fn test_originally_absent_file_restored_to_absence() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let state = dir.path().join("state");
        fs::create_dir_all(&game).unwrap();
        let boot = game.join("AzurPromiliaJP_Data").join("boot.config");
        assert!(!boot.exists());

        let tx = TransactionManager::new(&game, &state);
        let receipt = tx
            .commit(
                &[StagedFile {
                    relative_path: "AzurPromiliaJP_Data/boot.config".into(),
                    role: "boot_config".into(),
                    new_bytes: b"d3d11-runtime-async-shader=1\n".to_vec(),
                }],
                "en",
                "rev1",
                "c1",
                "m1",
                vec!["async_shaders".into()],
                None,
                false,
                true,
                None,
            )
            .unwrap();
        assert!(receipt.files[0].originally_absent);
        assert!(boot.is_file());

        let (restored, _) = tx.restore_from_receipt().unwrap();
        assert_eq!(restored, 1);
        assert!(!boot.exists());
    }

    #[test]
    fn test_restore_skips_obsolete_res_cache_files_removed_by_game_update() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let state = dir.path().join("state");
        let res_pack = game.join("AzurPromiliaJP_Data/.res/default_package/BundleFiles/old_pack.r");
        let resources = game.join("AzurPromiliaJP_Data/resources.assets");
        fs::create_dir_all(res_pack.parent().unwrap()).unwrap();
        fs::write(&res_pack, b"OLD_PACK_ORIG").unwrap();
        fs::write(&resources, b"RES_ORIG").unwrap();

        let tx = TransactionManager::new(&game, &state);
        tx.commit(
            &[
                StagedFile {
                    relative_path:
                        "AzurPromiliaJP_Data/.res/default_package/BundleFiles/old_pack.r".into(),
                    role: "pack".into(),
                    new_bytes: b"OLD_PACK_PATCHED".to_vec(),
                },
                StagedFile {
                    relative_path: "AzurPromiliaJP_Data/resources.assets".into(),
                    role: "resources".into(),
                    new_bytes: b"RES_PATCHED".to_vec(),
                },
            ],
            "en",
            "rev1",
            "c1",
            "m1",
            vec![],
            None,
            false,
            false,
            None,
        )
        .unwrap();

        // Simulate YooAsset game update deleting obsolete `.res/` pack file.
        fs::remove_file(&res_pack).unwrap();

        let (restored, _) = tx.restore_from_receipt().unwrap();
        assert_eq!(restored, 1);
        assert!(
            !res_pack.exists(),
            "must not resurrect deleted .res/ cache file"
        );
        assert_eq!(fs::read(&resources).unwrap(), b"RES_ORIG");
    }

    #[test]
    fn test_restore_preflights_before_mutation_and_refuses_missing_shipped_file() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("game");
        let state = dir.path().join("state");
        let f1 = game.join("AzurPromiliaJP_Data/resources.assets");
        let f2 = game.join("AzurPromiliaJP_Data/boot.config");
        fs::create_dir_all(f1.parent().unwrap()).unwrap();
        fs::write(&f1, b"ORIG_RES").unwrap();
        fs::write(&f2, b"ORIG_BOOT").unwrap();

        let tx = TransactionManager::new(&game, &state);
        tx.commit(
            &[
                StagedFile {
                    relative_path: "AzurPromiliaJP_Data/resources.assets".into(),
                    role: "resources".into(),
                    new_bytes: b"PATCHED_RES".to_vec(),
                },
                StagedFile {
                    relative_path: "AzurPromiliaJP_Data/boot.config".into(),
                    role: "boot_config".into(),
                    new_bytes: b"PATCHED_BOOT".to_vec(),
                },
            ],
            "en",
            "rev1",
            "c1",
            "m1",
            vec![],
            None,
            false,
            false,
            None,
        )
        .unwrap();

        // Corrupt second file externally; preflight MUST reject before restoring the first file.
        fs::write(&f2, b"EXTERNAL_UPDATE").unwrap();
        assert!(tx.restore_from_receipt().is_err());
        assert_eq!(
            fs::read(&f1).unwrap(),
            b"PATCHED_RES",
            "preflight failure must not half-restore earlier files"
        );
        assert!(tx.load_receipt().unwrap().is_some());

        // Restore f2 to patched, remove shipped f1; normal restore MUST NOT resurrect missing shipped file.
        fs::write(&f2, b"PATCHED_BOOT").unwrap();
        fs::remove_file(&f1).unwrap();
        let err = tx.restore_from_receipt().unwrap_err().to_string();
        assert!(err.contains("refusing to resurrect"));
        assert!(!f1.exists());
        assert_eq!(fs::read(&f2).unwrap(), b"PATCHED_BOOT");

        // Legacy receipt JSON lacking build-identity fields must deserialize cleanly.
        let legacy_json = r#"{
            "schema": 1,
            "created_at": "2026-12-01T00:00:00Z",
            "language": "en",
            "data_revision": "old-rev",
            "catalog_sha256": "aa",
            "mapping_sha256": "bb",
            "mods": [],
            "mob_distance_increase": null,
            "prev_async_shaders": false,
            "async_shaders": false,
            "taa_backup": null,
            "files": []
        }"#;
        let legacy: InstallReceipt = serde_json::from_str(legacy_json).unwrap();
        assert!(legacy.assembly_sha256.is_none());
        assert!(legacy.package_versions.is_empty());
        assert!(legacy.patched_slices.is_empty());
    }

    #[test]
    fn test_shared_backup_with_conflicting_expected_digests_fails_before_any_restore_write() {
        let dir = tempfile::tempdir().unwrap();
        let (game, state) = (dir.path().join("game"), dir.path().join("state"));
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("a.bin"), [b'A'; 4096]).unwrap();
        fs::write(game.join("b.bin"), [b'B'; 2048]).unwrap();
        fs::write(game.join("c.bin"), b"ORIG_C").unwrap();

        let tx = TransactionManager::new(&game, &state);
        let staged = vec![
            StagedFile {
                relative_path: "a.bin".into(),
                role: "a".into(),
                new_bytes: b"PATCHED_A".to_vec(),
            },
            StagedFile {
                relative_path: "b.bin".into(),
                role: "b".into(),
                new_bytes: b"PATCHED_B".to_vec(),
            },
            StagedFile {
                relative_path: "c.bin".into(),
                role: "c".into(),
                new_bytes: b"PATCHED_C".to_vec(),
            },
        ];
        let mut receipt = tx
            .commit(
                &staged,
                "en",
                "rev",
                "c",
                "m",
                vec![],
                None,
                false,
                false,
                None,
            )
            .unwrap();
        // `c.bin` still expects its own original digest but now names `a.bin`'s snapshot.
        receipt.files[2].backup_name = receipt.files[0].backup_name.clone();
        receipt.assembly_sha256 = Some(sha256_hex(b"OLD_ASM"));
        fs::write(game.join("GameAssembly.dll"), b"NEW_ASM").unwrap();
        fs::create_dir_all(game.join("AzurPromiliaJP_Data")).unwrap();
        write_atomic(
            &tx.receipt_path(),
            &serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();

        let health = crate::health::inspect_install_health(
            &game,
            &state,
            crate::health::HealthCheckOptions::default(),
        )
        .unwrap();
        assert!(health.receipt.unwrap().backup_errors > 0);

        let retire = crate::repair::repair_cache_with_prefs::<crate::settings::MemoryPrefsStore>(
            &game,
            &state,
            crate::repair::CacheRepairOptions {
                purge_unhealable: false,
                retire_stale_receipt: true,
                dry_run: true,
            },
            None,
        )
        .unwrap();
        assert!(
            !retire.receipt_cleanup.unresolved.is_empty(),
            "stale-receipt retirement must detect conflicting expected digests on shared backup"
        );

        assert!(tx.restore_from_receipt().is_err());
        for (name, bytes) in [
            ("a.bin", &b"PATCHED_A"[..]),
            ("b.bin", b"PATCHED_B"),
            ("c.bin", b"PATCHED_C"),
        ] {
            assert_eq!(
                fs::read(game.join(name)).unwrap(),
                bytes,
                "{name} was written"
            );
        }
    }
}
