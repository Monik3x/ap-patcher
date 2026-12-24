//! Kibo HUD mods: options, the four embedded or generated HybridCLR hotfix files (two DLLs, the
//! XML manifest, and the JSON config), and their transactional deployment into the game's
//! `CodeRes/HybridCLR/HotfixDlls` user cache directory.
//!
//! These files live outside the game root, so they are tracked by their own [`HotfixBackup`] in
//! the journal and receipt rather than as `FilePatchRecord`s.

use crate::error::{PatchError, Result};
use crate::hash::{file_size_and_sha256, sha256_hex};
use crate::health::is_symlink_or_reparse_point;
use crate::tx::{write_atomic_with_pre_replace_check, TransactionManager};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

pub const HOTFIX_ASSEMBLY_NAME: &str = "Assembly-CSharp.dll";
pub const KIBO_HUD_ASSEMBLY_NAME: &str = "ApPatcher.KiboHud.dll";
pub const HOTFIX_MANIFEST_NAME: &str = "hotfix_manifest.xml";
pub const KIBO_HUD_CONFIG_NAME: &str = "ap-kibo-hud.json";

/// The only files this module ever writes or removes. The manifest makes the game load the
/// loader shim (`Assembly-CSharp.dll`), which in turn loads `ApPatcher.KiboHud.dll`, so the
/// manifest is written last and removed first.
const HOTFIX_FILES: [&str; 4] = [
    KIBO_HUD_CONFIG_NAME,
    KIBO_HUD_ASSEMBLY_NAME,
    HOTFIX_ASSEMBLY_NAME,
    HOTFIX_MANIFEST_NAME,
];

const HOTFIX_DIR_LEVELS: [&str; 3] = ["CodeRes", "HybridCLR", "HotfixDlls"];

/// Single-method `CsHotfix.ApplyHotfix2` loader shim compiled from `hotfix/CsHotfix.cs`.
pub const HOTFIX_ASSEMBLY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/Assembly-CSharp.dll"));

/// Full Kibo HUD runtime compiled from `crates/ap-core/hotfix/` by `build.rs`.
pub const KIBO_HUD_ASSEMBLY: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/ApPatcher.KiboHud.dll"));

/// Tells the game which of its own methods the assembly replaces.
pub const HOTFIX_MANIFEST_XML: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<manifest>
  <assembly fullname="Assembly-CSharp">
    <type fullname="CsHotfix">
      <method name="ApplyHotfix2" />
    </type>
  </assembly>
</manifest>
"#;

pub const HUD_RANGE_LIMITS: RangeInclusive<u32> = 50..=50_000;
pub const CAPTURE_BOOK_RANGE_LIMITS: RangeInclusive<u32> = 50..=6_000;
pub const EGG_HUD_RANGE_LIMITS: RangeInclusive<u32> = 50..=50_000;

/// Which Kibo HUD mods to deploy. The runtime config read by the assembly is this struct as JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct KiboHudOptions {
    /// Show special Kibo on the HUD from farther away.
    pub hud_range: bool,
    pub hud_range_m: u32,
    /// Mark nearby Kibo whose capture record is below 5/5.
    pub capture_book: bool,
    pub capture_book_range_m: u32,
    /// Mark Kibo eggs in the open world.
    pub egg_hud: bool,
    pub egg_hud_range_m: u32,
    /// Write diagnostics to the game's `Player.log`.
    pub debug_log: bool,
}

impl Default for KiboHudOptions {
    fn default() -> Self {
        Self {
            hud_range: false,
            hud_range_m: 5_000,
            capture_book: false,
            capture_book_range_m: 1_500,
            egg_hud: false,
            egg_hud_range_m: 5_000,
            debug_log: false,
        }
    }
}

impl KiboHudOptions {
    pub fn any_enabled(&self) -> bool {
        self.hud_range || self.capture_book || self.egg_hud
    }

    /// Check every range, including those of disabled mods, because all are written to the config.
    pub fn validate(&self) -> Result<()> {
        for (name, value, limits) in [
            ("Kibo HUD range", self.hud_range_m, HUD_RANGE_LIMITS),
            (
                "Kibo capture book range",
                self.capture_book_range_m,
                CAPTURE_BOOK_RANGE_LIMITS,
            ),
            (
                "Kibo egg HUD range",
                self.egg_hud_range_m,
                EGG_HUD_RANGE_LIMITS,
            ),
        ] {
            if !limits.contains(&value) {
                return Err(PatchError::Mod(format!(
                    "{name} must be between {} and {} m, got {value}",
                    limits.start(),
                    limits.end()
                )));
            }
        }
        Ok(())
    }

    /// Names recorded in the install receipt.
    pub fn active_mod_names(&self) -> Vec<String> {
        [
            (self.hud_range, "kibo_hud_range"),
            (self.capture_book, "kibo_capture_book"),
            (self.egg_hud, "kibo_egg_hud"),
        ]
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, name)| name.to_string())
        .collect()
    }

    pub fn to_runtime_config_json(&self) -> Result<Vec<u8>> {
        self.validate()?;
        Ok(serde_json::to_vec_pretty(self)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotfixFileRecord {
    /// One of the four fixed hotfix file names (two DLLs, the XML manifest, or the JSON config).
    pub name: String,
    /// True if the file did not exist before patching and must be removed on restore.
    #[serde(default)]
    pub originally_absent: bool,
    pub original_sha256: String,
    pub original_size: u64,
    /// SHA-256 on disk immediately before this transaction, or `None` if the file was missing.
    #[serde(default)]
    pub pre_tx_sha256: Option<String>,
    pub patched_sha256: String,
    pub patched_size: u64,
    /// Filename inside `<state_dir>/originals/` (empty when `originally_absent`).
    pub backup_name: String,
}

/// Everything needed to put the hotfix directory back to its state before the first apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotfixBackup {
    pub hotfix_dir: PathBuf,
    /// How many trailing levels of `CodeRes/HybridCLR/HotfixDlls` did not exist before patching.
    /// Restore removes those again if they are empty.
    #[serde(default)]
    pub created_dir_levels: usize,
    pub files: Vec<HotfixFileRecord>,
}

impl HotfixBackup {
    /// Whether restoring this backup leaves no file called `name`.
    pub(crate) fn restores_to_absent(&self, name: &str) -> bool {
        self.files
            .iter()
            .any(|f| f.name == name && f.originally_absent)
    }

    /// Whether restoring this backup puts back a file called `name` that differs from the deployed
    /// one.
    pub(crate) fn restores_other_contents(&self, name: &str) -> bool {
        self.files.iter().any(|f| {
            f.name == name && !f.originally_absent && f.original_sha256 != f.patched_sha256
        })
    }
}

/// New contents of one hotfix file.
#[derive(Debug, Clone)]
pub(crate) struct HotfixDeployment {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// A verified hotfix change that has not touched the hotfix directory yet.
#[derive(Debug, Clone)]
pub struct HotfixPlan {
    backup: HotfixBackup,
    /// New contents for every file in `backup.files`, or `None` to restore the backup.
    deploy: Option<Vec<HotfixDeployment>>,
}

impl HotfixPlan {
    /// Recovery data to persist in the journal before the plan is applied.
    pub fn journal_backup(&self) -> &HotfixBackup {
        &self.backup
    }

    /// Recovery data to keep in the receipt after the plan is applied.
    pub fn receipt_backup(&self) -> Option<&HotfixBackup> {
        self.deploy.as_ref().map(|_| &self.backup)
    }
}

pub fn hotfix_dir(user_cache_dir: &Path) -> PathBuf {
    HOTFIX_DIR_LEVELS
        .iter()
        .fold(user_cache_dir.to_path_buf(), |dir, level| dir.join(level))
}

/// Whether `bytes` is the loader shim of this or another `ap-patcher` build. Every build names the
/// runtime assembly in a string literal, which .NET stores as UTF-16LE.
pub(crate) fn is_ap_patcher_hotfix_shim(bytes: &[u8]) -> bool {
    let marker: Vec<u8> = "ApPatcher.KiboHud"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    bytes == HOTFIX_ASSEMBLY || bytes.windows(marker.len()).any(|w| w == marker)
}

/// Names of the files in `dir` that some `ap-patcher` build deployed. The manifest has no marker of
/// its own, so it only counts next to our shim.
pub(crate) fn find_kibo_hud_files(dir: &Path) -> Result<Vec<&'static str>> {
    let read = |name: &str| -> Result<Option<Vec<u8>>> {
        let path = dir.join(name);
        Ok(if path.is_file() {
            Some(fs::read(path)?)
        } else {
            None
        })
    };
    let mut found: Vec<&'static str> = [KIBO_HUD_CONFIG_NAME, KIBO_HUD_ASSEMBLY_NAME]
        .into_iter()
        .filter(|name| fs::symlink_metadata(dir.join(name)).is_ok())
        .collect();
    if read(HOTFIX_ASSEMBLY_NAME)?.is_some_and(|b| is_ap_patcher_hotfix_shim(&b)) {
        found.push(HOTFIX_ASSEMBLY_NAME);
        if read(HOTFIX_MANIFEST_NAME)?.is_some_and(|b| b == HOTFIX_MANIFEST_XML.as_bytes()) {
            found.push(HOTFIX_MANIFEST_NAME);
        }
    }
    Ok(found)
}

/// Inspect the hotfix directory and back up any file about to be replaced, without modifying the
/// directory itself. Returns `None` when no Kibo HUD mod is enabled and none is installed.
pub fn prepare_hotfix_plan(
    tx: &TransactionManager,
    user_cache_dir: &Path,
    options: &KiboHudOptions,
    prior: Option<&HotfixBackup>,
) -> Result<Option<HotfixPlan>> {
    if !options.any_enabled() {
        let Some(prior) = prior else {
            return Ok(None);
        };
        inspect_restore(tx, prior, true)?.refuse_modified()?;
        return Ok(Some(HotfixPlan {
            backup: prior.clone(),
            deploy: None,
        }));
    }

    let dir = std::path::absolute(hotfix_dir(user_cache_dir))?;
    let missing_levels = check_hotfix_dir(&dir)?;
    if let Some(prior) = prior {
        check_backup(prior)?;
        if prior.hotfix_dir != dir {
            return Err(PatchError::Recovery(format!(
                "Kibo HUD files are installed in '{}', not '{}'; restore before applying again",
                prior.hotfix_dir.display(),
                dir.display()
            )));
        }
    } else {
        // Another install sharing this user cache may own these files and hold the only backup of
        // what they replaced, so neither adopt them nor back them up as originals.
        let found = find_kibo_hud_files(&dir)?;
        if !found.is_empty() {
            return Err(PatchError::Recovery(format!(
                "'{}' already contains ap-patcher Kibo HUD files that this game install has no record of: {}. Restore the install that deployed them, or delete those files, then retry",
                dir.display(),
                found.join(", ")
            )));
        }
    }

    let mut files = Vec::with_capacity(HOTFIX_FILES.len());
    let mut deploy = Vec::with_capacity(HOTFIX_FILES.len());
    for name in HOTFIX_FILES {
        let new_bytes = match name {
            HOTFIX_ASSEMBLY_NAME => HOTFIX_ASSEMBLY.to_vec(),
            KIBO_HUD_ASSEMBLY_NAME => KIBO_HUD_ASSEMBLY.to_vec(),
            HOTFIX_MANIFEST_NAME => HOTFIX_MANIFEST_XML.as_bytes().to_vec(),
            _ => options.to_runtime_config_json()?,
        };
        let target = dir.join(name);
        let current = current_sha256(&target)?;
        let mut record = match prior.and_then(|p| p.files.iter().find(|f| f.name == name)) {
            Some(prev) => {
                let ours = |sha: &String| {
                    *sha == prev.patched_sha256
                        || (!prev.originally_absent && *sha == prev.original_sha256)
                };
                if !current.as_ref().is_none_or(ours) {
                    return Err(modified_externally(&target));
                }
                if !prev.originally_absent {
                    tx.read_verified_backup(&prev.backup_name, &prev.original_sha256)?;
                }
                prev.clone()
            }
            None => {
                let mut record = HotfixFileRecord {
                    name: name.to_string(),
                    originally_absent: current.is_none(),
                    original_sha256: String::new(),
                    original_size: 0,
                    pre_tx_sha256: None,
                    patched_sha256: String::new(),
                    patched_size: 0,
                    backup_name: String::new(),
                };
                if let Some(sha) = &current {
                    let original = fs::read(&target)?;
                    record.original_size = original.len() as u64;
                    (record.backup_name, record.original_sha256) =
                        tx.store_verified_backup(&original)?;
                    if record.original_sha256 != *sha {
                        return Err(modified_externally(&target));
                    }
                }
                record
            }
        };
        record.pre_tx_sha256 = current;
        record.patched_sha256 = sha256_hex(&new_bytes);
        record.patched_size = new_bytes.len() as u64;
        files.push(record);
        deploy.push(HotfixDeployment {
            name: name.to_string(),
            bytes: new_bytes,
        });
    }

    Ok(Some(HotfixPlan {
        backup: HotfixBackup {
            hotfix_dir: dir,
            created_dir_levels: prior.map_or(missing_levels, |p| p.created_dir_levels),
            files,
        },
        deploy: Some(deploy),
    }))
}

/// Carry out a plan whose `journal_backup` is already persisted.
pub fn apply_hotfix_plan(tx: &TransactionManager, plan: &HotfixPlan) -> Result<()> {
    let Some(deploy) = &plan.deploy else {
        restore_hotfix_backup(tx, &plan.backup)?;
        return Ok(());
    };
    let records = &plan.backup.files;
    let paired: Vec<_> = records
        .iter()
        .filter_map(|r| Some((r, deploy.iter().find(|d| d.name == r.name)?)))
        .collect();
    if paired.len() != records.len() || paired.len() != deploy.len() {
        return Err(PatchError::Recovery(
            "hotfix plan does not have exactly one backup record per deployed file".into(),
        ));
    }
    let dir = &plan.backup.hotfix_dir;
    check_hotfix_dir(dir)?;
    fs::create_dir_all(dir)?;
    for (record, new) in paired {
        replace_file(dir, record, &new.bytes, &record.patched_sha256, |current| {
            current == record.pre_tx_sha256.as_deref()
        })?;
    }
    Ok(())
}

/// Fail if `restore_hotfix_backup` would, without changing anything.
pub fn preflight_hotfix_restore(tx: &TransactionManager, backup: &HotfixBackup) -> Result<()> {
    inspect_restore(tx, backup, true)?.refuse_modified()
}

/// Remove deployed hotfix files and put back the ones that existed before patching. Every file and
/// backup is checked before the first change. Returns the number of files changed.
pub fn restore_hotfix_backup(tx: &TransactionManager, backup: &HotfixBackup) -> Result<usize> {
    let inspection = inspect_restore(tx, backup, true)?;
    inspection.refuse_modified()?;
    let mut records = inspection.deployed;
    records.extend(inspection.missing);
    restore_records(tx, backup, &records)
}

/// How the files of a [`HotfixBackup`] look on disk now.
#[derive(Debug, Default)]
pub(crate) struct HotfixInspection<'a> {
    /// Still what the patcher wrote.
    pub(crate) deployed: Vec<&'a HotfixFileRecord>,
    /// Existed before patching but are gone now.
    pub(crate) missing: Vec<&'a HotfixFileRecord>,
    /// Changed by something else since.
    pub(crate) modified: Vec<PathBuf>,
    pub(crate) already_stock: usize,
}

impl HotfixInspection<'_> {
    fn refuse_modified(&self) -> Result<()> {
        match self.modified.first() {
            Some(path) => Err(modified_externally(path)),
            None => Ok(()),
        }
    }
}

/// Classify every recorded file and verify the backups that restoring them needs.
/// When `verify_missing_backups` is false, backups are only verified for still-deployed files
/// (stale-receipt retirement skips missing files rather than restoring them).
pub(crate) fn inspect_restore<'a>(
    tx: &TransactionManager,
    backup: &'a HotfixBackup,
    verify_missing_backups: bool,
) -> Result<HotfixInspection<'a>> {
    check_backup(backup)?;
    let mut result = HotfixInspection::default();
    for record in &backup.files {
        let path = backup.hotfix_dir.join(&record.name);
        let verify_backup = match current_sha256(&path)? {
            None if record.originally_absent => {
                result.already_stock += 1;
                continue;
            }
            None => {
                result.missing.push(record);
                verify_missing_backups
            }
            Some(sha) if !record.originally_absent && sha == record.original_sha256 => {
                result.already_stock += 1;
                continue;
            }
            Some(sha) if is_deployed(record, &sha) => {
                result.deployed.push(record);
                true
            }
            Some(_) => {
                result.modified.push(path);
                continue;
            }
        };
        if verify_backup && !record.originally_absent {
            tx.read_verified_backup(&record.backup_name, &record.original_sha256)?;
        }
    }
    Ok(result)
}

/// Restore `records` of an inspected backup, rechecking each file right before changing it, then
/// remove directories the deployment created.
pub(crate) fn restore_records(
    tx: &TransactionManager,
    backup: &HotfixBackup,
    records: &[&HotfixFileRecord],
) -> Result<usize> {
    let dir = &backup.hotfix_dir;
    // Reverse deployment order, so the manifest goes first.
    for name in HOTFIX_FILES.iter().rev() {
        let Some(record) = records.iter().find(|r| r.name == *name) else {
            continue;
        };
        check_hotfix_dir(dir)?;
        if record.originally_absent {
            let path = dir.join(name);
            if let Some(sha) = current_sha256(&path)? {
                if !is_deployed(record, &sha) {
                    return Err(modified_externally(&path));
                }
                fs::remove_file(&path)?;
            }
        } else {
            let original = tx.read_verified_backup(&record.backup_name, &record.original_sha256)?;
            fs::create_dir_all(dir)?;
            replace_file(dir, record, &original, &record.original_sha256, |current| {
                current.is_none_or(|sha| is_deployed(record, sha))
            })?;
        }
    }
    for created in dir.ancestors().take(backup.created_dir_levels) {
        // Fails harmlessly once a directory holds something else.
        if fs::remove_dir(created).is_err() {
            break;
        }
    }
    Ok(records.len())
}

fn is_deployed(record: &HotfixFileRecord, sha: &str) -> bool {
    sha == record.patched_sha256 || record.pre_tx_sha256.as_deref() == Some(sha)
}

fn modified_externally(path: &Path) -> PatchError {
    PatchError::Recovery(format!(
        "hotfix file '{}' was modified externally; preserved unchanged (move it elsewhere, then retry)",
        path.display()
    ))
}

/// Atomically replace one hotfix file if `expected` accepts its current SHA-256 (`None` when
/// missing), then verify what was written.
fn replace_file(
    dir: &Path,
    record: &HotfixFileRecord,
    bytes: &[u8],
    new_sha256: &str,
    expected: impl Fn(Option<&str>) -> bool,
) -> Result<()> {
    let target = dir.join(&record.name);
    write_atomic_with_pre_replace_check(&target, bytes, || {
        check_hotfix_dir(dir)?;
        if expected(current_sha256(&target)?.as_deref()) {
            Ok(())
        } else {
            Err(modified_externally(&target))
        }
    })?;
    let actual = file_size_and_sha256(&target)?.1;
    if actual != new_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: target.display().to_string(),
            expected: new_sha256.to_string(),
            actual,
        });
    }
    Ok(())
}

/// Reject a backup read from disk that names any other file or directory than this module writes.
pub(crate) fn check_backup(backup: &HotfixBackup) -> Result<()> {
    check_hotfix_dir(&backup.hotfix_dir)?;
    if backup.created_dir_levels > HOTFIX_DIR_LEVELS.len() {
        return Err(PatchError::Recovery(
            "hotfix backup lists too many created directories".into(),
        ));
    }
    for (i, record) in backup.files.iter().enumerate() {
        if !HOTFIX_FILES.contains(&record.name.as_str())
            || backup.files[..i].iter().any(|f| f.name == record.name)
        {
            return Err(PatchError::Recovery(format!(
                "hotfix backup has an unexpected or duplicate file '{}'",
                record.name
            )));
        }
    }
    Ok(())
}

/// Verify that `dir` is an absolute `…/CodeRes/HybridCLR/HotfixDlls` path whose three levels are
/// real directories where they exist. Returns how many of them are missing.
fn check_hotfix_dir(dir: &Path) -> Result<usize> {
    let suffix: PathBuf = HOTFIX_DIR_LEVELS.iter().collect();
    let has_parent_refs = dir
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if !dir.is_absolute() || has_parent_refs || !dir.ends_with(&suffix) {
        return Err(PatchError::Recovery(format!(
            "'{}' is not a CodeRes/HybridCLR/HotfixDlls directory",
            dir.display()
        )));
    }
    let mut missing = 0;
    for level in dir.ancestors().take(HOTFIX_DIR_LEVELS.len()) {
        match fs::symlink_metadata(level) {
            Ok(meta) if is_symlink_or_reparse_point(&meta) || !meta.is_dir() => {
                return Err(PatchError::Recovery(format!(
                    "'{}' is a link or not a directory",
                    level.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => missing += 1,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(missing)
}

/// SHA-256 of a regular file, or `None` if it does not exist. Links are rejected.
fn current_sha256(path: &Path) -> Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if is_symlink_or_reparse_point(&meta) || !meta.is_file() => {
            Err(PatchError::Recovery(format!(
                "'{}' is a link or not a regular file",
                path.display()
            )))
        }
        Ok(_) => Ok(Some(file_size_and_sha256(path)?.1)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        tx: TransactionManager,
        cache: PathBuf,
        dir: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let game = tmp.path().join("game");
            let cache = tmp.path().join("cache");
            fs::create_dir_all(&game).unwrap();
            fs::create_dir_all(&cache).unwrap();
            Self {
                tx: TransactionManager::new(&game, &tmp.path().join("state")),
                dir: hotfix_dir(&cache),
                cache,
                _tmp: tmp,
            }
        }

        /// Everything in the hotfix directory, by name.
        fn snapshot(&self) -> std::collections::BTreeMap<String, Vec<u8>> {
            fs::read_dir(&self.dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .map(|p| {
                    let name = p.file_name().unwrap().to_str().unwrap().to_string();
                    (name, fs::read(p).unwrap())
                })
                .collect()
        }

        fn plan(
            &self,
            options: &KiboHudOptions,
            prior: Option<&HotfixBackup>,
        ) -> Result<Option<HotfixPlan>> {
            prepare_hotfix_plan(&self.tx, &self.cache, options, prior)
        }

        /// Apply `options` and return what the receipt would keep.
        fn apply(
            &self,
            options: &KiboHudOptions,
            prior: Option<&HotfixBackup>,
        ) -> Option<HotfixBackup> {
            let plan = self.plan(options, prior).unwrap().unwrap();
            apply_hotfix_plan(&self.tx, &plan).unwrap();
            plan.receipt_backup().cloned()
        }

        fn write(&self, name: &str, bytes: &[u8]) {
            fs::create_dir_all(&self.dir).unwrap();
            fs::write(self.dir.join(name), bytes).unwrap();
        }

        fn read(&self, name: &str) -> Option<Vec<u8>> {
            fs::read(self.dir.join(name)).ok()
        }
    }

    fn egg_hud(meters: u32) -> KiboHudOptions {
        KiboHudOptions {
            egg_hud: true,
            egg_hud_range_m: meters,
            ..KiboHudOptions::default()
        }
    }

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn embedded_assembly_has_the_metadata_the_game_loads_it_by() {
        let check_pe = |dll: &[u8], present: &[&str], absent: &[&str]| {
            assert_eq!(&dll[..2], b"MZ");
            let pe = u32::from_le_bytes(dll[0x3c..0x40].try_into().unwrap()) as usize;
            assert_eq!(&dll[pe..pe + 4], b"PE\0\0");
            for needle in present {
                assert!(contains(dll, needle.as_bytes()), "{needle:?} missing");
            }
            for needle in absent {
                assert!(!contains(dll, needle.as_bytes()), "{needle:?} referenced");
            }
        };

        // Loader shim: only CsHotfix::ApplyHotfix2 (no .ctor or helper types that HotfixAssembly rejects).
        check_pe(
            HOTFIX_ASSEMBLY,
            &[
                "BSJB",
                "v4.0.30319",
                "\0CsHotfix\0",
                "\0ApplyHotfix2\0",
                "\0mscorlib\0",
                "\0UnityEngine.CoreModule\0",
            ],
            &[
                "\0HudRuntime\0",
                "\0HudRangeMod\0",
                "\0CaptureBookMod\0",
                "\0EggHudMod\0",
                "\0UnityEngine.UIModule\0",
                "\0MissingMemberException\0",
                "\0MissingMethodException\0",
                "\0MissingFieldException\0",
                "\0Newtonsoft.Json\0",
                "\0netstandard\0",
                "\0System.Runtime\0",
                "\0System.Core\0",
                "\0UnityEngine.UI\0",
            ],
        );

        // Runtime assembly loaded via Assembly.Load(byte[]).
        check_pe(
            KIBO_HUD_ASSEMBLY,
            &[
                "BSJB",
                "v4.0.30319",
                "\0ApPatcher.KiboHud\0",
                "\0HudRuntime\0",
                "\0mscorlib\0",
                "\0UnityEngine.CoreModule\0",
                "\0UnityEngine.UIModule\0",
            ],
            &[
                "\0MissingMemberException\0",
                "\0MissingMethodException\0",
                "\0MissingFieldException\0",
                "\0Newtonsoft.Json\0",
                "\0netstandard\0",
                "\0System.Runtime\0",
                "\0System.Core\0",
                "\0UnityEngine.UI\0",
            ],
        );

        for entry in ["Assembly-CSharp", "CsHotfix", "ApplyHotfix2"] {
            assert!(HOTFIX_MANIFEST_XML.contains(&format!("name=\"{entry}\"")));
        }
    }

    #[test]
    fn option_ranges_are_inclusive_and_checked_for_disabled_mods() {
        let defaults = KiboHudOptions::default();
        assert!(!defaults.any_enabled());
        defaults.validate().unwrap();

        type SetRange = fn(&mut KiboHudOptions, u32);
        let cases: [(SetRange, u32); 3] = [
            (|o, m| o.hud_range_m = m, 50_000),
            (|o, m| o.capture_book_range_m = m, 6_000),
            (|o, m| o.egg_hud_range_m = m, 50_000),
        ];
        for (set, max) in cases {
            for (meters, valid) in [(49, false), (50, true), (max, true), (max + 1, false)] {
                let mut options = KiboHudOptions::default();
                set(&mut options, meters);
                assert_eq!(options.validate().is_ok(), valid, "{meters} m");
                assert_eq!(options.to_runtime_config_json().is_ok(), valid);
            }
        }
    }

    /// The assembly parses only a flat object and looks these keys up by name.
    #[test]
    fn runtime_config_is_flat_json_with_the_keys_the_assembly_reads() {
        let json = egg_hud(800).to_runtime_config_json().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "hud_range": false,
                "hud_range_m": 5000,
                "capture_book": false,
                "capture_book_range_m": 1500,
                "egg_hud": true,
                "egg_hud_range_m": 800,
                "debug_log": false,
            })
        );
        let source = include_str!("../hotfix/Config.cs");
        for key in value.as_object().unwrap().keys() {
            assert!(source.contains(&format!("\"{key}\"")), "{key} not read");
        }

        let defaults = KiboHudOptions::default();
        for (field, key, default, limits) in [
            (
                "HudRangeMeters",
                "hud_range_m",
                defaults.hud_range_m,
                HUD_RANGE_LIMITS,
            ),
            (
                "CaptureBookMeters",
                "capture_book_range_m",
                defaults.capture_book_range_m,
                CAPTURE_BOOK_RANGE_LIMITS,
            ),
            (
                "EggHudMeters",
                "egg_hud_range_m",
                defaults.egg_hud_range_m,
                EGG_HUD_RANGE_LIMITS,
            ),
        ] {
            for expected in [
                format!("int {field} = {default};"),
                format!("Meters(values, \"{key}\", {default}, {})", limits.end()),
                format!("Math.Max({}.0,", limits.start()),
            ] {
                assert!(source.contains(&expected), "Config.cs lacks `{expected}`");
            }
        }
    }

    #[test]
    fn shims_of_any_build_are_recognized() {
        let older_shim = utf16("..\0ApPatcher.KiboHud.dll\0..");
        assert!(is_ap_patcher_hotfix_shim(HOTFIX_ASSEMBLY));
        assert!(is_ap_patcher_hotfix_shim(&older_shim));
        // Detecting older builds relies on the compiler emitting the name as UTF-16LE.
        assert!(contains(HOTFIX_ASSEMBLY, &utf16("ApPatcher.KiboHud")));

        assert!(!is_ap_patcher_hotfix_shim(b""));
        assert!(!is_ap_patcher_hotfix_shim(b"USER_DLL"));
    }

    #[test]
    fn orphaned_kibo_hud_files_are_refused_without_a_receipt() {
        let older_shim = utf16("ApPatcher.KiboHud.dll");
        let manifest = HOTFIX_MANIFEST_XML.as_bytes();
        let cases: [&[(&str, &[u8])]; 5] = [
            &[
                (KIBO_HUD_CONFIG_NAME, b"{}"),
                (KIBO_HUD_ASSEMBLY_NAME, KIBO_HUD_ASSEMBLY),
                (HOTFIX_ASSEMBLY_NAME, HOTFIX_ASSEMBLY),
                (HOTFIX_MANIFEST_NAME, manifest),
            ],
            &[(HOTFIX_ASSEMBLY_NAME, HOTFIX_ASSEMBLY)],
            &[(HOTFIX_ASSEMBLY_NAME, &older_shim)],
            &[(KIBO_HUD_ASSEMBLY_NAME, b"OLDER_RUNTIME")],
            &[(KIBO_HUD_CONFIG_NAME, b"{}")],
        ];
        for files in cases {
            let fx = Fixture::new();
            for (name, bytes) in files {
                fx.write(name, bytes);
            }
            let before = fx.snapshot();

            let err = fx.plan(&egg_hud(800), None).unwrap_err();
            assert!(matches!(err, PatchError::Recovery(_)), "{err}");
            let message = err.to_string();
            assert!(message.contains(&fx.dir.display().to_string()), "{message}");
            for (name, _) in files {
                assert!(message.contains(name), "{name} not in: {message}");
            }
            assert_eq!(fx.snapshot(), before);
            assert!(!fx.tx.originals_dir().exists(), "backed up our own files");

            // Following the advice in the message works.
            for (name, _) in files {
                fs::remove_file(fx.dir.join(name)).unwrap();
            }
            let backup = fx.apply(&egg_hud(800), None).unwrap();
            assert!(backup.files.iter().all(|f| f.originally_absent));
        }

        // A manifest next to a foreign DLL is not reported as ours.
        let fx = Fixture::new();
        fx.write(KIBO_HUD_CONFIG_NAME, b"{}");
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        fx.write(HOTFIX_MANIFEST_NAME, manifest);
        assert_eq!(
            find_kibo_hud_files(&fx.dir).unwrap(),
            [KIBO_HUD_CONFIG_NAME]
        );
        assert!(fx.plan(&egg_hud(800), None).is_err());
    }

    #[test]
    fn a_second_install_sharing_the_user_cache_leaves_the_first_restorable() {
        let a = Fixture::new();
        a.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        let backup = a.apply(&egg_hud(800), None).unwrap();
        let deployed = a.snapshot();

        let mut b = Fixture::new();
        b.cache = a.cache.clone();
        b.dir = a.dir.clone();
        assert!(b.plan(&egg_hud(900), None).is_err());
        assert!(b.plan(&KiboHudOptions::default(), None).unwrap().is_none());
        assert_eq!(a.snapshot(), deployed);
        assert!(!b.tx.originals_dir().exists());

        restore_hotfix_backup(&a.tx, &backup).unwrap();
        assert_eq!(a.snapshot().len(), 1);
        assert_eq!(a.read(HOTFIX_ASSEMBLY_NAME).unwrap(), b"USER_DLL");

        // With the first install restored, the second one can deploy.
        let backup = b.apply(&egg_hud(900), None).unwrap();
        restore_hotfix_backup(&b.tx, &backup).unwrap();
        assert_eq!(b.read(HOTFIX_ASSEMBLY_NAME).unwrap(), b"USER_DLL");
    }

    #[test]
    fn deployed_bytes_are_matched_to_records_by_name() {
        let fx = Fixture::new();
        let mut plan = fx.plan(&egg_hud(800), None).unwrap().unwrap();
        let mut incomplete = plan.clone();
        incomplete.deploy.as_mut().unwrap().pop();
        assert!(apply_hotfix_plan(&fx.tx, &incomplete).is_err());
        assert!(!fx.dir.exists());

        plan.deploy.as_mut().unwrap().reverse();
        apply_hotfix_plan(&fx.tx, &plan).unwrap();
        assert_eq!(fx.read(HOTFIX_ASSEMBLY_NAME).unwrap(), HOTFIX_ASSEMBLY);
        assert_eq!(fx.read(KIBO_HUD_ASSEMBLY_NAME).unwrap(), KIBO_HUD_ASSEMBLY);
    }

    #[test]
    fn disabling_removes_created_files_and_directories() {
        let fx = Fixture::new();
        fs::create_dir_all(fx.cache.join("CodeRes")).unwrap();
        assert!(fx.plan(&KiboHudOptions::default(), None).unwrap().is_none());

        let first = fx.apply(&egg_hud(800), None).unwrap();
        assert_eq!(fx.read(HOTFIX_ASSEMBLY_NAME).unwrap(), HOTFIX_ASSEMBLY);
        let second = fx.apply(&egg_hud(900), Some(&first)).unwrap();
        assert_eq!(
            fx.read(KIBO_HUD_CONFIG_NAME).unwrap(),
            egg_hud(900).to_runtime_config_json().unwrap()
        );

        assert_eq!(fx.apply(&KiboHudOptions::default(), Some(&second)), None);
        assert!(fx.cache.join("CodeRes").is_dir(), "existed before patching");
        assert!(!fx.cache.join("CodeRes/HybridCLR").exists());
    }

    #[test]
    fn existing_files_come_back_byte_for_byte_after_reapplying() {
        let fx = Fixture::new();
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        fx.write("other.dll", b"UNRELATED");

        let first = fx.apply(&egg_hud(800), None).unwrap();
        let second = fx.apply(&egg_hud(900), Some(&first)).unwrap();
        assert_eq!(restore_hotfix_backup(&fx.tx, &second).unwrap(), 4);
        assert_eq!(fx.read(HOTFIX_ASSEMBLY_NAME).unwrap(), b"USER_DLL");
        assert_eq!(fx.read(KIBO_HUD_ASSEMBLY_NAME), None);
        assert_eq!(fx.read(HOTFIX_MANIFEST_NAME), None);
        assert_eq!(fx.read(KIBO_HUD_CONFIG_NAME), None);
        assert_eq!(fx.read("other.dll").unwrap(), b"UNRELATED");

        // Restoring twice changes nothing.
        assert_eq!(restore_hotfix_backup(&fx.tx, &second).unwrap(), 0);
    }

    #[test]
    fn interrupted_reapply_restores_a_mix_of_revisions() {
        let fx = Fixture::new();
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        // The user's DLL is replaced, the config is from the old revision, the manifest is missing.
        let first = fx.apply(&egg_hud(800), None).unwrap();
        let plan = fx.plan(&egg_hud(900), Some(&first)).unwrap().unwrap();
        fs::remove_file(fx.dir.join(HOTFIX_MANIFEST_NAME)).unwrap();

        restore_hotfix_backup(&fx.tx, plan.journal_backup()).unwrap();
        assert_eq!(fx.read(HOTFIX_ASSEMBLY_NAME).unwrap(), b"USER_DLL");
        assert_eq!(fx.read(KIBO_HUD_CONFIG_NAME), None);
    }

    #[test]
    fn external_changes_are_refused_before_anything_is_touched() {
        let fx = Fixture::new();
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        let backup = fx.apply(&egg_hud(800), None).unwrap();
        fx.write(HOTFIX_MANIFEST_NAME, b"EDITED");

        assert!(fx.plan(&egg_hud(900), Some(&backup)).is_err());
        assert!(fx.plan(&KiboHudOptions::default(), Some(&backup)).is_err());
        assert!(restore_hotfix_backup(&fx.tx, &backup).is_err());
        assert_eq!(fx.read(HOTFIX_MANIFEST_NAME).unwrap(), b"EDITED");
        assert_eq!(fx.read(HOTFIX_ASSEMBLY_NAME).unwrap(), HOTFIX_ASSEMBLY);

        // A change between planning and writing is caught too.
        let fx = Fixture::new();
        let plan = fx.plan(&egg_hud(800), None).unwrap().unwrap();
        fx.write(KIBO_HUD_CONFIG_NAME, b"RACED");
        assert!(apply_hotfix_plan(&fx.tx, &plan).is_err());
        assert_eq!(fx.read(KIBO_HUD_CONFIG_NAME).unwrap(), b"RACED");
    }

    #[test]
    fn corrupt_backup_blocks_restore() {
        let fx = Fixture::new();
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        let backup = fx.apply(&egg_hud(800), None).unwrap();
        let saved = format!("{}.bak", sha256_hex(b"USER_DLL"));
        fs::write(fx.tx.originals_dir().join(saved), b"CORRUPT").unwrap();

        assert!(preflight_hotfix_restore(&fx.tx, &backup).is_err());
        assert!(restore_hotfix_backup(&fx.tx, &backup).is_err());
        assert_eq!(fx.read(HOTFIX_ASSEMBLY_NAME).unwrap(), HOTFIX_ASSEMBLY);
        assert!(fx.read(HOTFIX_MANIFEST_NAME).is_some());
    }

    #[test]
    fn skipping_missing_backups_does_not_block_stale_receipt_inspection() {
        let fx = Fixture::new();
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        let backup = fx.apply(&egg_hud(800), None).unwrap();
        // Remove the previously existing file and corrupt its now-unused backup.
        fs::remove_file(fx.dir.join(HOTFIX_ASSEMBLY_NAME)).unwrap();
        let saved = format!("{}.bak", sha256_hex(b"USER_DLL"));
        fs::write(fx.tx.originals_dir().join(saved), b"CORRUPT").unwrap();

        // Full restore needs the backup and must fail, whereas stale-receipt inspection skips
        // missing files and only checks backups for still-deployed files.
        assert!(inspect_restore(&fx.tx, &backup, true).is_err());
        let found = inspect_restore(&fx.tx, &backup, false).unwrap();
        assert_eq!(found.missing.len(), 1);
        assert_eq!(found.deployed.len(), 3);
    }

    #[test]
    fn health_check_reports_deleted_hotfix_or_corrupt_backup() {
        use crate::health::{inspect_install_health, HealthCheckOptions, OverallHealth};
        use crate::tx::InstallReceipt;
        use std::collections::BTreeMap;

        let fx = Fixture::new();
        let data_dir = fx.tx.game_root.join("AzurPromiliaJP_Data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("app.info"), b"test").unwrap();
        fx.write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        let backup = fx.apply(&egg_hud(800), None).unwrap();

        let receipt = InstallReceipt {
            schema: 1,
            created_at: "2026-12-23T00:00:00Z".into(),
            language: "en".into(),
            source: Some("lani27".into()),
            data_revision: "rev-test".into(),
            catalog_sha256: "00".into(),
            mapping_sha256: "11".into(),
            assembly_sha256: None,
            package_versions: BTreeMap::new(),
            patched_slices: Vec::new(),
            mods: vec!["kibo_egg_hud".into()],
            mob_distance_increase: None,
            prev_async_shaders: false,
            async_shaders: false,
            taa_backup: None,
            hotfix_backup: Some(backup),
            files: Vec::new(),
        };
        fs::create_dir_all(&fx.tx.state_dir).unwrap();
        fs::write(
            fx.tx.receipt_path(),
            serde_json::to_vec_pretty(&receipt).unwrap(),
        )
        .unwrap();

        let opts = HealthCheckOptions::default();
        let healthy = inspect_install_health(&fx.tx.game_root, &fx.tx.state_dir, opts).unwrap();
        assert_eq!(healthy.overall, OverallHealth::HealthyPatched);
        let rh = healthy.receipt.unwrap();
        assert_eq!(rh.total_files, 4);
        assert_eq!(rh.matched_patched, 4);
        assert!(rh.issues.is_empty());

        // Corrupt original backup -> AttentionNeeded with backup_errors == 1.
        let saved = format!("{}.bak", sha256_hex(b"USER_DLL"));
        let bak_path = fx.tx.originals_dir().join(&saved);
        let bak_orig = fs::read(&bak_path).unwrap();
        fs::write(&bak_path, b"CORRUPT").unwrap();
        let bad_bak = inspect_install_health(&fx.tx.game_root, &fx.tx.state_dir, opts).unwrap();
        assert_eq!(bad_bak.overall, OverallHealth::AttentionNeeded);
        assert_eq!(bad_bak.receipt.unwrap().backup_errors, 1);
        fs::write(&bak_path, bak_orig).unwrap();

        // Delete deployed config (originally absent) -> AttentionNeeded, not HealthyPatched.
        fs::remove_file(fx.dir.join(KIBO_HUD_CONFIG_NAME)).unwrap();
        let deleted = inspect_install_health(&fx.tx.game_root, &fx.tx.state_dir, opts).unwrap();
        assert_eq!(deleted.overall, OverallHealth::AttentionNeeded);
        assert_eq!(deleted.receipt.unwrap().issues.len(), 1);
    }

    #[test]
    fn a_tampered_backup_cannot_reach_other_files() {
        let fx = Fixture::new();
        let backup = fx.apply(&egg_hud(800), None).unwrap();
        let rejected = |change: &dyn Fn(&mut HotfixBackup)| {
            let mut tampered = backup.clone();
            change(&mut tampered);
            assert!(restore_hotfix_backup(&fx.tx, &tampered).is_err());
        };
        rejected(&|b| b.files[0].name = "../victim.txt".into());
        rejected(&|b| b.files[0].name = "other.dll".into());
        rejected(&|b| b.files[1] = b.files[0].clone());
        rejected(&|b| b.hotfix_dir = fx.cache.clone());
        rejected(&|b| b.hotfix_dir = hotfix_dir(Path::new("relative")));
        rejected(&|b| b.hotfix_dir = hotfix_dir(&fx.cache.join("x/..")));
        rejected(&|b| b.created_dir_levels = 4);
        assert!(fx.read(HOTFIX_ASSEMBLY_NAME).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn junctions_in_the_hotfix_path_are_rejected() {
        let junction = |link: &Path, target: &Path| {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap()
                .status;
            assert!(status.success());
        };

        for level in 0..HOTFIX_DIR_LEVELS.len() {
            let fx = Fixture::new();
            let outside = fx.cache.join("outside");
            fs::create_dir_all(&outside).unwrap();
            let link: PathBuf = HOTFIX_DIR_LEVELS[..=level]
                .iter()
                .fold(fx.cache.clone(), |p, l| p.join(l));
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            junction(&link, &outside);
            assert!(fx.plan(&egg_hud(800), None).is_err(), "level {level}");
            assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        }

        // Swapped in after an apply: restore must not follow it.
        let fx = Fixture::new();
        let backup = fx.apply(&egg_hud(800), None).unwrap();
        let moved = fx.cache.join("moved");
        fs::rename(&fx.dir, &moved).unwrap();
        junction(&fx.dir, &moved);
        assert!(restore_hotfix_backup(&fx.tx, &backup).is_err());
        assert!(moved.join(HOTFIX_ASSEMBLY_NAME).is_file());

        // A target file that is itself a link.
        let fx = Fixture::new();
        fs::create_dir_all(&fx.dir).unwrap();
        junction(&fx.dir.join(HOTFIX_ASSEMBLY_NAME), &fx.cache);
        assert!(fx.plan(&egg_hud(800), None).is_err());
    }
}
