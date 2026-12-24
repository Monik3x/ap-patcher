mod baseline;
mod bundles;
mod repack;
mod tables;

use crate::catalog::{default_user_game_cache_dir, CatalogIndex, PatchMapping};
use crate::channel::LoadedDataPack;
use crate::codec::{decode_protected_metadata, extract_game_keys, GameKeys};
use crate::error::{PatchError, Result};
use crate::hash::{file_size_and_sha256, sha256_hex};
use crate::health::{inspect_install_health, HealthCheckOptions, InstallHealthReport};
use crate::hotfix::{
    apply_hotfix_plan, hotfix_dir, prepare_hotfix_plan, KiboHudOptions, HOTFIX_ASSEMBLY_NAME,
    HOTFIX_MANIFEST_NAME, KIBO_HUD_ASSEMBLY_NAME, KIBO_HUD_CONFIG_NAME,
};
use crate::news::NewsApplyOutcome;
use crate::repair::{
    has_interrupted_cache_repair, recover_interrupted_cache_repair_locked, repair_cache_with_prefs,
    CacheRepairOptions, CacheRepairReport,
};
use crate::settings::{
    read_async_shaders, restore_taa, write_disable_taa, MemoryPrefsStore, PrefsStore,
};
use crate::sources::TranslationOverlay;
use crate::tx::{
    InstallReceipt, ReceiptBuildIdentity, ReceiptMetadata, StagedFile, TransactionManager,
    RECEIPT_FILENAME, REPAIR_JOURNAL_FILENAME,
};
use crate::yooasset::{
    list_temp_part_files, observe_active_packages, ObservedPackages, KNOWN_YOO_PACKAGES,
};
use baseline::BundleWorkspace;
pub use bundles::bundle_targets;
use bundles::{
    hook_hotfix_camera, patch_graphics, patch_packed_csvs, patch_static_ui,
    patch_ui_layouts_and_optional_mods, require_full_text_helper,
};
use repack::{
    apply_news_cache, plan_taa_backups, stage_boot_config, stage_dirty_bundles_and_manifests,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use tables::{patch_gameplay_and_vstrings, patch_resources_assets};

/// User-selectable mods and optional features.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PatchOptions {
    pub enable_ui_layouts: bool,
    pub enable_graphics: bool,
    pub enable_full_text: bool,
    pub enable_news_cache: bool,
    pub async_shaders: bool,
    pub disable_taa: bool,
    pub mob_distance_increase: Option<u16>,
    /// Declarative optional mod features from `mapping.json` (see `catalog::KNOWN_MOD_FEATURES`).
    pub optional_features: Vec<String>,
    /// Kibo HUD mods deployed as a HybridCLR hotfix. Cannot be combined with `enable_full_text`.
    pub kibo_hud: KiboHudOptions,
}

impl Default for PatchOptions {
    fn default() -> Self {
        Self {
            enable_ui_layouts: true,
            enable_graphics: true,
            enable_full_text: false,
            enable_news_cache: false,
            async_shaders: false,
            disable_taa: false,
            mob_distance_increase: None,
            optional_features: Vec::new(),
            kibo_hud: KiboHudOptions::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackageVersionDrift {
    pub package: String,
    pub receipt_version: String,
    pub current_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum BuildDrift {
    /// No patch receipt installed (stock client).
    Stock,
    /// Installed receipt matches all observed current package versions and GameAssembly digest.
    Aligned,
    /// Confirmed game client or YooAsset package update since the receipt was written.
    GameUpdated {
        assembly_changed: bool,
        changed_packages: Vec<PackageVersionDrift>,
    },
    /// Receipt build identity or current manifests are incomplete/unreadable; cannot prove alignment or drift.
    Unknown { reason: String },
}

impl BuildDrift {
    /// One-line description of a confirmed game update, e.g.
    /// `GameAssembly.dll changed, default_package: 1 -> 2`; `None` for every other state.
    pub fn change_summary(&self) -> Option<String> {
        let BuildDrift::GameUpdated {
            assembly_changed,
            changed_packages,
        } = self
        else {
            return None;
        };
        let mut details = Vec::new();
        if *assembly_changed {
            details.push("GameAssembly.dll changed".to_string());
        }
        details.extend(changed_packages.iter().map(|d| {
            format!(
                "{}: {} -> {}",
                d.package, d.receipt_version, d.current_version
            )
        }));
        Some(details.join(", "))
    }
}

/// Infer legacy receipt package versions from recorded `manifest_<pkg>` filenames when a receipt
/// predates explicit `package_versions` tracking (e.g. `0release_default_package_3299062.bytes`).
pub fn infer_legacy_receipt_package_versions(receipt: &InstallReceipt) -> BTreeMap<String, String> {
    let mut inferred = BTreeMap::new();
    for rec in &receipt.files {
        let Some(pkg) = rec.role.strip_prefix("manifest_") else {
            continue;
        };
        if pkg.starts_with("hash_") {
            continue;
        }
        let Some(stem) = Path::new(&rec.relative_path)
            .file_stem()
            .and_then(|s| s.to_str())
        else {
            continue;
        };
        if let Some(ver) = stem.rsplit('_').next() {
            if !ver.is_empty() && ver.chars().all(|c| c.is_ascii_digit()) {
                inferred.insert(pkg.to_string(), ver.to_string());
            }
        }
    }
    inferred
}

/// Compare an installed receipt against observed current build state without mislabeling
/// unreadable manifests or missing legacy fields as confirmed game updates.
pub fn evaluate_build_drift(
    receipt: Option<&InstallReceipt>,
    current_assembly_sha256: Option<&str>,
    current_packages: &BTreeMap<String, String>,
    manifest_errors: &BTreeMap<String, Vec<String>>,
) -> BuildDrift {
    let Some(r) = receipt else {
        return BuildDrift::Stock;
    };

    let assembly_changed = match (r.assembly_sha256.as_deref(), current_assembly_sha256) {
        (Some(rec_sha), Some(cur_sha)) => rec_sha != cur_sha,
        _ => false,
    };

    let mut changed_packages = Vec::new();
    let mut unverifiable_packages = Vec::new();

    if !r.package_versions.is_empty() {
        for (pkg, rec_ver) in &r.package_versions {
            match current_packages.get(pkg) {
                Some(cur_ver) if cur_ver != rec_ver => {
                    changed_packages.push(PackageVersionDrift {
                        package: pkg.clone(),
                        receipt_version: rec_ver.clone(),
                        current_version: cur_ver.clone(),
                    });
                }
                Some(_) => {}
                None => {
                    unverifiable_packages.push(pkg.clone());
                }
            }
        }
    } else {
        let inferred = infer_legacy_receipt_package_versions(r);
        for (pkg, rec_ver) in &inferred {
            if let Some(cur_ver) = current_packages.get(pkg) {
                if cur_ver != rec_ver {
                    changed_packages.push(PackageVersionDrift {
                        package: pkg.clone(),
                        receipt_version: rec_ver.clone(),
                        current_version: cur_ver.clone(),
                    });
                }
            }
        }
    }

    if assembly_changed || !changed_packages.is_empty() {
        return BuildDrift::GameUpdated {
            assembly_changed,
            changed_packages,
        };
    }

    if r.package_versions.is_empty() && r.assembly_sha256.is_none() {
        return BuildDrift::Unknown {
            reason: "legacy receipt predates build-identity tracking".into(),
        };
    }

    if r.assembly_sha256.is_some() && current_assembly_sha256.is_none() {
        return BuildDrift::Unknown {
            reason: "GameAssembly.dll is missing or unreadable".into(),
        };
    }

    if !unverifiable_packages.is_empty() {
        return BuildDrift::Unknown {
            reason: format!(
                "could not observe active manifest for receipt package(s): {}",
                unverifiable_packages.join(", ")
            ),
        };
    }

    if !manifest_errors.is_empty() {
        return BuildDrift::Unknown {
            reason: format!(
                "manifest load error(s) in package(s): {}",
                manifest_errors
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
    }

    BuildDrift::Aligned
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstallStatus {
    pub game_root: PathBuf,
    pub valid_game_layout: bool,
    pub assembly_sha256: Option<String>,
    pub async_shaders: bool,
    pub interrupted_transaction: bool,
    #[serde(default)]
    pub repair_journal_present: bool,
    pub installed_receipt: Option<InstallReceipt>,
    pub packages: BTreeMap<String, String>,
    pub build_drift: BuildDrift,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub manifest_errors: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub temp_part_files: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyReport {
    pub language: String,
    #[serde(default)]
    pub source: String,
    pub gameplay_replaced: usize,
    pub gameplay_total: usize,
    pub vstrings_appended: usize,
    pub static_ui_replaced: usize,
    pub startup_replaced: usize,
    pub csv_replaced: usize,
    pub sdk_replaced: usize,
    pub ui_layout_fields_patched: usize,
    #[serde(default)]
    pub ui_layout_objects_skipped: usize,
    #[serde(default)]
    pub ui_layout_assets_missing: usize,
    pub optional_mod_fields_patched: usize,
    pub graphics_replaced: usize,
    pub full_text_hooked: bool,
    #[serde(default)]
    pub kibo_hud_deployed: bool,
    pub mob_distance_value: Option<i32>,
    pub taa_disabled: bool,
    pub news: NewsApplyOutcome,
    pub files_committed: usize,
}

#[derive(Debug, Clone)]
pub struct ProgressEvent {
    pub fraction: f32,
    pub message: String,
}

/// Returned by [`PatchEngine::install_fingerprint`]; two values differ when the game, the
/// launcher, or another patcher process changed the installation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct InstallFingerprint(Vec<(PathBuf, Option<FileStamp>)>);

/// Length and modification time; `None` for a path that does not exist.
type FileStamp = (u64, Option<std::time::SystemTime>);

/// Files a Kibo HUD deployment writes to `HotfixDlls/`.
const HOTFIX_FILE_NAMES: [&str; 4] = [
    HOTFIX_ASSEMBLY_NAME,
    KIBO_HUD_ASSEMBLY_NAME,
    HOTFIX_MANIFEST_NAME,
    KIBO_HUD_CONFIG_NAME,
];

pub struct PatchEngine {
    pub game_root: PathBuf,
    pub state_dir: PathBuf,
    /// Optional override for the game's `LocalLow/YostarJP/AzurPromiliaJP` user cache directory
    /// (used for `HTTPCache/Library` and `CodeRes/HybridCLR/HotfixDlls`). Defaults to
    /// `default_user_game_cache_dir()` when `None`.
    pub user_cache_dir: Option<PathBuf>,
}

impl PatchEngine {
    pub fn new(game_root: impl AsRef<Path>, state_dir: impl AsRef<Path>) -> Self {
        Self {
            game_root: game_root.as_ref().to_path_buf(),
            state_dir: state_dir.as_ref().to_path_buf(),
            user_cache_dir: None,
        }
    }

    pub fn with_user_cache_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.user_cache_dir = Some(dir.as_ref().to_path_buf());
        self
    }

    pub fn resolved_user_cache_dir(&self) -> Result<PathBuf> {
        match &self.user_cache_dir {
            Some(p) => Ok(p.clone()),
            None => default_user_game_cache_dir(),
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.game_root.join("AzurPromiliaJP_Data")
    }

    pub fn tx(&self) -> TransactionManager {
        TransactionManager::new(&self.game_root, &self.state_dir)
    }

    /// Size and modification time of the files and directories an `inspect_status` or health
    /// result depends on, read without hashing. A launcher update rewrites `GameAssembly.dll` and
    /// `manifest.json`; an in-game update adds manifests under `ManifestFiles/` and moves
    /// downloads from `TempFiles/` into `BundleFiles/`, which changes those directories' mtimes.
    /// The deployed Kibo HUD files live outside the game folder, in the user cache's `HotfixDlls/`.
    pub fn install_fingerprint(&self) -> InstallFingerprint {
        let data_dir = self.data_dir();
        let mut paths = vec![
            self.game_root.join("GameAssembly.dll"),
            self.game_root.join("manifest.json"),
            data_dir.clone(),
            self.state_dir.clone(),
            self.state_dir.join(RECEIPT_FILENAME),
        ];
        for pkg in KNOWN_YOO_PACKAGES {
            let cache = data_dir.join(".res").join(pkg);
            for sub in ["ManifestFiles", "BundleFiles", "TempFiles"] {
                paths.push(cache.join(sub));
            }
            for part in list_temp_part_files(&data_dir, pkg) {
                paths.push(cache.join("TempFiles").join(part));
            }
            paths.push(cache);
        }
        let mut hotfix_dirs = Vec::new();
        if let Ok(user_cache) = self.resolved_user_cache_dir() {
            hotfix_dirs.push(hotfix_dir(&user_cache));
        }
        if let Ok(Some(receipt)) = self.tx().load_receipt() {
            if let Some(hotfix) = receipt.hotfix_backup {
                if !hotfix_dirs.contains(&hotfix.hotfix_dir) {
                    hotfix_dirs.push(hotfix.hotfix_dir);
                }
            }
        }
        for dir in hotfix_dirs {
            for name in HOTFIX_FILE_NAMES {
                paths.push(dir.join(name));
            }
            paths.push(dir);
        }
        InstallFingerprint(
            paths
                .into_iter()
                .map(|p| {
                    let stamp = fs::metadata(&p).ok().map(|m| (m.len(), m.modified().ok()));
                    (p, stamp)
                })
                .collect(),
        )
    }

    /// Inspect an installation directory without modifying any files or creating state directories.
    pub fn inspect_status(&self) -> Result<InstallStatus> {
        let data_dir = self.data_dir();
        let app_info = data_dir.join("app.info");
        let assembly = self.game_root.join("GameAssembly.dll");
        let valid_game_layout = data_dir.is_dir() && (app_info.is_file() || assembly.is_file());
        let assembly_sha256 = if assembly.is_file() {
            Some(file_size_and_sha256(&assembly)?.1)
        } else {
            None
        };
        let async_shaders = read_async_shaders(&data_dir.join("boot.config")).unwrap_or(false);
        let tx = self.tx();
        let interrupted_transaction = tx.has_interrupted_transaction();
        let repair_journal_present = self.state_dir.join(REPAIR_JOURNAL_FILENAME).is_file();
        let installed_receipt = tx.load_receipt()?;

        let ObservedPackages {
            packages,
            manifest_errors,
            temp_part_files,
        } = observe_active_packages(&self.game_root, &data_dir);

        let build_drift = evaluate_build_drift(
            installed_receipt.as_ref(),
            assembly_sha256.as_deref(),
            &packages,
            &manifest_errors,
        );

        Ok(InstallStatus {
            game_root: self.game_root.clone(),
            valid_game_layout,
            assembly_sha256,
            async_shaders,
            interrupted_transaction,
            repair_journal_present,
            installed_receipt,
            packages,
            build_drift,
            manifest_errors,
            temp_part_files,
        })
    }

    /// Resolve `GameAssembly.dll` + `global-metadata.dat` via `mapping.profiles` and extract runtime keys
    /// alongside the verified `GameAssembly.dll` SHA-256.
    pub fn extract_keys_with_assembly_sha(
        &self,
        mapping: &PatchMapping,
    ) -> Result<(GameKeys, String)> {
        let asm_path = self.game_root.join("GameAssembly.dll");
        let meta_path = self
            .data_dir()
            .join("il2cpp_data")
            .join("Metadata")
            .join("global-metadata.dat");
        let asm_bytes = fs::read(&asm_path)
            .map_err(|_| PatchError::MissingContent(format!("missing {}", asm_path.display())))?;
        let meta_bytes = fs::read(&meta_path)
            .map_err(|_| PatchError::MissingContent(format!("missing {}", meta_path.display())))?;
        let asm_sha = sha256_hex(&asm_bytes);

        let profile = mapping
            .profiles
            .iter()
            .find(|p| p.assembly_sha256 == asm_sha)
            .ok_or_else(|| {
                PatchError::Unsupported(format!(
                    "GameAssembly.dll SHA-256 ({asm_sha}) does not match any supported profile in mapping.json"
                ))
            })?;

        let decoded_meta = decode_protected_metadata(&asm_bytes, &meta_bytes, profile.dispatch)?;
        let keys = extract_game_keys(&decoded_meta, profile)?;
        Ok((keys, asm_sha))
    }

    pub fn extract_keys(&self, mapping: &PatchMapping) -> Result<GameKeys> {
        self.extract_keys_with_assembly_sha(mapping).map(|(k, _)| k)
    }

    /// Execute a full transactional patch pass with an optional community or external overlay,
    /// using the platform default PlayerPrefs store (Windows Registry HKCU on Windows when
    /// `disable_taa` is requested or being undone).
    pub fn apply_with_overlay(
        &self,
        pack: &LoadedDataPack,
        overlay: Option<&TranslationOverlay>,
        opts: &PatchOptions,
    ) -> Result<ApplyReport> {
        self.apply_with_overlay_and_progress(pack, overlay, opts, |_| {})
    }

    /// `apply_with_overlay` with progress reporting.
    pub fn apply_with_overlay_and_progress<F>(
        &self,
        pack: &LoadedDataPack,
        overlay: Option<&TranslationOverlay>,
        opts: &PatchOptions,
        on_progress: F,
    ) -> Result<ApplyReport>
    where
        F: FnMut(ProgressEvent),
    {
        #[cfg(windows)]
        {
            let prior_has_taa = self
                .tx()
                .load_receipt()?
                .and_then(|r| r.taa_backup)
                .is_some();
            if opts.disable_taa || prior_has_taa {
                let mut reg = crate::settings::WindowsRegistryPrefsStore::yostar_jp();
                return self.apply_with_prefs_overlay_and_progress(
                    pack,
                    overlay,
                    opts,
                    Some(&mut reg),
                    on_progress,
                );
            }
        }
        let none_store: Option<&mut MemoryPrefsStore> = None;
        self.apply_with_prefs_overlay_and_progress(pack, overlay, opts, none_store, on_progress)
    }

    /// Execute a full transactional patch pass with an explicit `PrefsStore` under a single
    /// OS-owned operation lock, persisting file AND settings recovery data into the WAL journal
    /// before mutating any file, `boot.config`, or registry value.
    pub fn apply_with_prefs_overlay_and_progress<S: PrefsStore, F>(
        &self,
        pack: &LoadedDataPack,
        overlay: Option<&TranslationOverlay>,
        opts: &PatchOptions,
        mut prefs: Option<&mut S>,
        mut on_progress: F,
    ) -> Result<ApplyReport>
    where
        F: FnMut(ProgressEvent),
    {
        let mut report_progress = |fraction: f32, msg: &str| {
            on_progress(ProgressEvent {
                fraction,
                message: msg.to_string(),
            });
        };

        report_progress(0.02, "Acquiring lock and validating patch options...");
        let tx = self.tx();
        let lock = tx.acquire_lock()?;
        if tx.has_interrupted_transaction() {
            return Err(PatchError::Recovery(
                "Interrupted transaction detected; run recover first".into(),
            ));
        }
        if self.state_dir.join(REPAIR_JOURNAL_FILENAME).is_file() {
            return Err(PatchError::Recovery(
                "Interrupted cache repair journal detected; run 'ap-patch repair-cache' or 'ap-patch recover' first"
                    .into(),
            ));
        }

        opts.kibo_hud.validate()?;
        if opts.enable_full_text && opts.kibo_hud.any_enabled() {
            return Err(PatchError::Mod(
                "full text and the Kibo HUD mods both need the game's single HybridCLR hotfix slot; enable only one of them"
                    .into(),
            ));
        }

        // Validate every requested optional mod feature up front against `mapping.optional_mods` (current scope).
        let available_features: BTreeSet<&str> = pack
            .mapping
            .optional_mods
            .iter()
            .filter(|m| m.scope.as_deref().unwrap_or("current") == "current")
            .map(|m| m.feature.as_str())
            .collect();
        for feat in &opts.optional_features {
            if !available_features.contains(feat.as_str()) {
                return Err(PatchError::Mod(format!(
                    "unknown or unsupported optional mod feature '{feat}'"
                )));
            }
        }

        let prior_receipt = tx.load_receipt()?;
        report_progress(0.05, "Building translation catalog index...");
        let mut catalog_idx = CatalogIndex::build_with_overlay(&pack.catalog, overlay)?;
        report_progress(
            0.10,
            "Decoding IL2CPP metadata and extracting runtime keys...",
        );
        let (keys, assembly_sha256) = self.extract_keys_with_assembly_sha(&pack.mapping)?;
        let data_dir = self.data_dir();

        // Capture active package versions under the lock and fail fast if the game updated while patched.
        let observed = observe_active_packages(&self.game_root, &data_dir);
        let drift = evaluate_build_drift(
            prior_receipt.as_ref(),
            Some(assembly_sha256.as_str()),
            &observed.packages,
            &observed.manifest_errors,
        );
        if let Some(summary) = drift.change_summary() {
            return Err(PatchError::Recovery(format!(
                "game installation updated while patched ({summary}). Run 'ap-patch inspect health' and 'ap-patch repair-cache --retire-stale-receipt' (or launcher/in-game repair) before applying"
            )));
        }

        let mut staged: Vec<StagedFile> = Vec::new();

        // Track gameplay binding keys referenced by UI layouts/graphics so external overlays
        // preserve matching layouts/artwork instead of skipping them blindly.
        let mut bound_gameplay_keys = std::collections::HashSet::new();
        if catalog_idx.has_external_overlay() {
            for b in pack
                .mapping
                .ui_layouts
                .iter()
                .flat_map(|u| &u.bindings)
                .chain(pack.catalog.graphics.iter().flat_map(|g| &g.bindings))
            {
                if b.table == "gameplay" {
                    bound_gameplay_keys.insert(b.key.clone());
                }
            }
        }

        // 1 & 2. Bootstrap VString pool and patch gameplay tables + mob distance.
        let tables_out = patch_gameplay_and_vstrings(
            &tx,
            &self.game_root,
            &data_dir,
            prior_receipt.as_ref(),
            &pack.mapping,
            &keys,
            &catalog_idx,
            &bound_gameplay_keys,
            opts,
            &mut staged,
            &mut report_progress,
        )?;
        catalog_idx.set_resolved_gameplay_bindings(tables_out.resolved_gameplay_bindings);
        let vpool = tables_out.vpool;

        // 2b. Patch `resources.assets` preserving exact launcher-checked byte size.
        report_progress(0.40, "Patching resources.assets (startup & SDK strings)...");
        let (startup_replaced, sdk_replaced) =
            patch_resources_assets(&tx, &self.game_root, &data_dir, &catalog_idx, &mut staged)?;

        // 3. Load packed UnityFS package manifests and patch bundles.
        let mut workspace = BundleWorkspace::load(
            &tx,
            &self.game_root,
            &data_dir,
            prior_receipt.as_ref(),
            keys.bundle_aes128_key,
        )?;

        let csv_replaced = patch_packed_csvs(&mut workspace, &pack.mapping, &vpool, &catalog_idx)?;

        report_progress(0.48, "Patching packed CSV and static UI text bundles...");
        let static_ui_replaced =
            patch_static_ui(&mut workspace, &pack.mapping, &vpool, &catalog_idx)?;

        report_progress(0.55, "Patching UI layouts and optional mods...");
        let ui_and_mods = patch_ui_layouts_and_optional_mods(
            &mut workspace,
            &pack.mapping,
            &vpool,
            &catalog_idx,
            opts,
        )?;

        let mut graphics_replaced = 0usize;
        let mut artwork_bundles = std::collections::HashSet::new();
        if opts.enable_graphics {
            report_progress(0.60, "Patching English UI artwork textures...");
            let (count, bundles) =
                patch_graphics(&mut workspace, &pack.catalog, &vpool, &catalog_idx)?;
            graphics_replaced = count;
            artwork_bundles = bundles;
        }

        let prior_hotfix = prior_receipt
            .as_ref()
            .and_then(|r| r.hotfix_backup.as_ref());
        let full_text_hooked = opts.enable_full_text;
        let kibo_hud_deployed = opts.kibo_hud.any_enabled();
        if full_text_hooked {
            require_full_text_helper(&tx, &self.resolved_user_cache_dir()?, prior_hotfix)?;
        }
        if full_text_hooked || kibo_hud_deployed {
            hook_hotfix_camera(
                &mut workspace,
                &pack.mapping,
                &vpool,
                &assembly_sha256,
                if full_text_hooked {
                    "Full text"
                } else {
                    "Kibo HUD"
                },
            )?;
        }

        // 4. Rebuild dirty UnityFS bundles and stage packs/manifests.
        let patched_slices = stage_dirty_bundles_and_manifests(
            workspace,
            &self.game_root,
            &data_dir,
            &artwork_bundles,
            &mut staged,
            &mut report_progress,
        )?;

        // 4b. Stage `boot.config` preserving launcher-checked file size.
        let prev_async_shaders = stage_boot_config(&tx, opts.async_shaders, &mut staged)?;

        // 5. Capture active TAA backup read-only before writing the WAL journal.
        let taa_plan = plan_taa_backups(
            prior_receipt.as_ref(),
            opts.disable_taa,
            prefs.as_deref(),
            &keys.prefs_xor_key,
        )?;

        // 5b. Plan the Kibo HUD deployment, or its removal when a prior apply installed it.
        let hotfix_plan = if kibo_hud_deployed || prior_hotfix.is_some() {
            prepare_hotfix_plan(
                &tx,
                &self.resolved_user_cache_dir()?,
                &opts.kibo_hud,
                prior_hotfix,
            )?
        } else {
            None
        };

        // 6. Phase 1: Persist WAL journal (files + boot.config + TAA + hotfix backups) BEFORE any
        // mutation.
        report_progress(
            0.92,
            &format!(
                "Backing up originals and staging {} file(s)...",
                staged.len()
            ),
        );
        let prep = tx.begin_transaction_locked(
            &lock,
            &staged,
            prev_async_shaders,
            taa_plan.journal_backup.clone(),
            taa_plan.switched_prior_backup.clone(),
            taa_plan.receipt_backup,
            hotfix_plan.as_ref(),
        )?;

        // 7. Phase 2: Apply all staged files (including boot.config), hotfix files, and TAA
        // mutations under the lock.
        report_progress(
            0.95,
            &format!("Committing {} patched file(s) atomically...", staged.len()),
        );
        tx.apply_files_locked(&lock, &prep, &staged)?;
        if let Some(plan) = &hotfix_plan {
            apply_hotfix_plan(&tx, plan)?;
        }

        let taa_disabled = if opts.disable_taa {
            let store = prefs.as_deref_mut().unwrap();
            if let Some(old_acct) = &taa_plan.switched_prior_backup {
                restore_taa(store, old_acct)?;
            }
            let bak = taa_plan.journal_backup.as_ref().unwrap();
            write_disable_taa(store, bak, &keys.prefs_xor_key)?;
            true
        } else {
            if let (Some(prev_bak), Some(store)) = (&taa_plan.journal_backup, prefs) {
                restore_taa(store, prev_bak)?;
            }
            false
        };

        // 8. Phase 3: Publish receipt derived strictly from verified applied features and clear WAL.
        let mut active_mods: Vec<String> =
            ui_and_mods.applied_optional_features.into_iter().collect();
        if full_text_hooked {
            active_mods.push("full_text_camera_hook".into());
        }
        active_mods.extend(opts.kibo_hud.active_mod_names());
        if opts.async_shaders {
            active_mods.push("async_shaders".into());
        }
        if taa_disabled {
            active_mods.push("disable_taa".into());
        }

        let build_identity = ReceiptBuildIdentity {
            assembly_sha256: Some(assembly_sha256),
            package_versions: observed.packages,
            patched_slices,
        };

        let receipt = tx.finalize_transaction_locked(
            &lock,
            prep,
            ReceiptMetadata {
                language: &catalog_idx.language,
                source: Some(&catalog_idx.source_id),
                data_revision: &pack.mapping.revision,
                catalog_sha256: &pack.catalog_gz_sha256,
                mapping_sha256: &pack.mapping_sha256,
                build_identity,
                mods: active_mods,
                mob_distance_increase: opts.mob_distance_increase,
                async_shaders: opts.async_shaders,
            },
        )?;

        // 9. Optional News cache written into HTTPCache (non-fatal to committed game patches).
        let news = if opts.enable_news_cache {
            report_progress(
                0.98,
                "Translating public JP announcements into HTTPCache...",
            );
            apply_news_cache(pack.news.as_ref(), self.resolved_user_cache_dir())
        } else {
            NewsApplyOutcome::default()
        };

        report_progress(1.0, "Patch complete.");
        Ok(ApplyReport {
            language: catalog_idx.language,
            source: catalog_idx.source_id,
            gameplay_replaced: tables_out.gp_stats.replaced_rows,
            gameplay_total: tables_out.gp_stats.total_rows,
            vstrings_appended: tables_out.gp_stats.appended_vstrings,
            static_ui_replaced,
            startup_replaced,
            csv_replaced,
            sdk_replaced,
            ui_layout_fields_patched: ui_and_mods.ui_layout_fields_patched,
            ui_layout_objects_skipped: ui_and_mods.ui_layout_objects_skipped,
            ui_layout_assets_missing: ui_and_mods.ui_layout_assets_missing,
            optional_mod_fields_patched: ui_and_mods.optional_mod_fields_patched,
            graphics_replaced,
            full_text_hooked,
            kibo_hud_deployed,
            mob_distance_value: tables_out.mob_distance_value,
            taa_disabled,
            news,
            files_committed: receipt.files.len(),
        })
    }

    pub fn restore(&self) -> Result<usize> {
        #[cfg(windows)]
        {
            if self
                .tx()
                .load_receipt()?
                .and_then(|r| r.taa_backup)
                .is_some()
            {
                let mut reg = crate::settings::WindowsRegistryPrefsStore::yostar_jp();
                return self.restore_with_prefs(Some(&mut reg));
            }
        }
        let none_store: Option<&mut MemoryPrefsStore> = None;
        self.restore_with_prefs(none_store)
    }

    /// Restore all files (including `boot.config` and Kibo HUD files) and TAA settings under a
    /// single lock, retaining the receipt until BOTH succeed.
    pub fn restore_with_prefs<S: PrefsStore>(&self, prefs: Option<&mut S>) -> Result<usize> {
        let tx = self.tx();
        let lock = tx.acquire_lock()?;
        let (count, receipt) = tx.restore_files_locked(&lock)?;

        if let Some(taa_bak) = &receipt.taa_backup {
            let store = prefs.ok_or_else(|| {
                PatchError::Settings(
                    "receipt contains TAA backup but PlayerPrefs store is unavailable".into(),
                )
            })?;
            restore_taa(store, taa_bak)?;
        }

        tx.finalize_restore_locked(&lock)?;
        Ok(count)
    }

    /// Perform a read-only, single-pass health check of the game installation (launcher manifest
    /// sizes, YooAsset packages, TempFiles, receipt files, and backups) without mutating disk or
    /// creating `.ap-patcher-state`.
    pub fn inspect_health(&self, opts: HealthCheckOptions) -> Result<InstallHealthReport> {
        inspect_install_health(&self.game_root, &self.state_dir, opts)
    }

    /// Repair contaminated `.res/<pkg>/BundleFiles/*.r` cache archives offline from verified
    /// backups, optionally purging unhealable cache overrides and retiring a stale post-update receipt.
    pub fn repair_cache(&self, opts: CacheRepairOptions) -> Result<CacheRepairReport> {
        #[cfg(windows)]
        {
            if opts.retire_stale_receipt
                && self
                    .tx()
                    .load_receipt()?
                    .and_then(|r| r.taa_backup)
                    .is_some()
            {
                let mut reg = crate::settings::WindowsRegistryPrefsStore::yostar_jp();
                return repair_cache_with_prefs(
                    &self.game_root,
                    &self.state_dir,
                    opts,
                    Some(&mut reg),
                );
            }
        }
        let none_store: Option<&mut MemoryPrefsStore> = None;
        repair_cache_with_prefs(&self.game_root, &self.state_dir, opts, none_store)
    }

    pub fn purge_reviewed_cache(&self, paths: &[String]) -> Result<CacheRepairReport> {
        crate::repair::repair_cache_with_reviewed_purge::<MemoryPrefsStore>(
            &self.game_root,
            &self.state_dir,
            CacheRepairOptions {
                purge_unhealable: true,
                ..Default::default()
            },
            None,
            Some(paths),
        )
    }

    pub fn recover(&self) -> Result<usize> {
        if !self.tx().has_interrupted_transaction() && has_interrupted_cache_repair(&self.state_dir)
        {
            let lock = self.tx().acquire_lock()?;
            return recover_interrupted_cache_repair_locked(
                &self.game_root,
                &self.state_dir,
                &lock,
            );
        }
        #[cfg(windows)]
        {
            let j = self.tx().load_journal()?;
            let r = self.tx().load_receipt()?;
            let needs_taa = j
                .as_ref()
                .map(|x| x.taa_backup.is_some() || x.prior_taa_backup.is_some())
                .unwrap_or(false)
                || r.as_ref().and_then(|x| x.taa_backup.as_ref()).is_some();
            if needs_taa {
                let mut reg = crate::settings::WindowsRegistryPrefsStore::yostar_jp();
                return self.recover_with_prefs(Some(&mut reg));
            }
        }
        let none_store: Option<&mut MemoryPrefsStore> = None;
        self.recover_with_prefs(none_store)
    }

    /// Recover interrupted files (including `boot.config` and Kibo HUD files) and TAA settings
    /// under a single lock, retaining journal/receipt until BOTH file and settings recovery succeed.
    /// If no apply WAL exists but an interrupted cache-repair journal exists, rolls back only the
    /// cache repair journal without touching `gameplay-installed.json` or TAA backups.
    pub fn recover_with_prefs<S: PrefsStore>(&self, mut prefs: Option<&mut S>) -> Result<usize> {
        let tx = self.tx();
        let lock = tx.acquire_lock()?;
        if !tx.has_interrupted_transaction() && has_interrupted_cache_repair(&self.state_dir) {
            return recover_interrupted_cache_repair_locked(
                &self.game_root,
                &self.state_dir,
                &lock,
            );
        }
        let (count, journal, stale_receipt) = tx.recover_files_locked(&lock)?;

        let taa_bak = journal
            .taa_backup
            .as_ref()
            .or_else(|| stale_receipt.as_ref().and_then(|r| r.taa_backup.as_ref()));
        if let Some(bak) = taa_bak {
            let store = prefs.as_deref_mut().ok_or_else(|| {
                PatchError::Settings(
                    "interrupted transaction contains TAA backup but PlayerPrefs store is unavailable"
                        .into(),
                )
            })?;
            restore_taa(store, bak)?;
        }
        if let Some(prior_bak) = journal.prior_taa_backup.as_ref() {
            let store = prefs.ok_or_else(|| {
                PatchError::Settings(
                    "interrupted transaction contains prior-account TAA backup but PlayerPrefs store is unavailable"
                        .into(),
                )
            })?;
            restore_taa(store, prior_bak)?;
        }

        tx.finalize_recover_locked(&lock)?;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_fingerprint_changes_only_when_watched_files_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("game");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("GameAssembly.dll"), b"asm-v1").unwrap();
        let engine = PatchEngine::new(&root, tmp.path().join("state"))
            .with_user_cache_dir(tmp.path().join("cache"));

        let before = engine.install_fingerprint();
        assert_eq!(before, engine.install_fingerprint());

        // An unrelated file elsewhere in the game folder is ignored.
        fs::write(root.join("notes.txt"), b"x").unwrap();
        assert_eq!(before, engine.install_fingerprint());

        // A finished in-game download creates BundleFiles/ and writes a bundle.
        let bundles = root.join("AzurPromiliaJP_Data/.res/default_package/BundleFiles");
        fs::create_dir_all(&bundles).unwrap();
        fs::write(bundles.join("abc.r"), b"bundle").unwrap();
        let downloaded = engine.install_fingerprint();
        assert_ne!(before, downloaded);

        // A launcher update rewrites GameAssembly.dll.
        fs::write(root.join("GameAssembly.dll"), b"asm-v2-longer").unwrap();
        let updated = engine.install_fingerprint();
        assert_ne!(downloaded, updated);

        // A growing .part file in TempFiles/ changes the stamp even if TempFiles mtime stays put.
        let temp_dir = root.join("AzurPromiliaJP_Data/.res/default_package/TempFiles");
        fs::create_dir_all(&temp_dir).unwrap();
        let part = temp_dir.join("active.part");
        fs::write(&part, b"chunk-1").unwrap();
        let part_started = engine.install_fingerprint();
        assert_ne!(updated, part_started);
        fs::write(&part, b"chunk-1-and-chunk-2").unwrap();
        assert_ne!(part_started, engine.install_fingerprint());
    }

    #[test]
    fn install_fingerprint_watches_deployed_hotfix_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let engine = PatchEngine::new(tmp.path().join("game"), tmp.path().join("state"))
            .with_user_cache_dir(&cache);
        let absent = engine.install_fingerprint();
        assert_eq!(absent, engine.install_fingerprint());

        let dir = hotfix_dir(&cache);
        fs::create_dir_all(&dir).unwrap();
        assert_ne!(absent, engine.install_fingerprint());

        for name in [
            "Assembly-CSharp.dll",
            "ApPatcher.KiboHud.dll",
            "hotfix_manifest.xml",
            "ap-kibo-hud.json",
        ] {
            let file = dir.join(name);
            let before = engine.install_fingerprint();
            fs::write(&file, b"v1").unwrap();
            let created = engine.install_fingerprint();
            assert_ne!(before, created, "{name} created");

            // Different lengths, so the result does not depend on the clock resolution.
            fs::write(&file, b"v2-longer").unwrap();
            let edited = engine.install_fingerprint();
            assert_ne!(created, edited, "{name} edited");

            // Unrelated user cache files are ignored.
            let unrelated = cache.join("Player.log");
            fs::write(&unrelated, name).unwrap();
            assert_eq!(edited, engine.install_fingerprint());
            fs::remove_file(&unrelated).unwrap();
            assert_eq!(edited, engine.install_fingerprint());

            fs::remove_file(&file).unwrap();
            assert_ne!(edited, engine.install_fingerprint(), "{name} removed");
        }
    }

    #[test]
    fn test_change_summary_describes_only_confirmed_updates() {
        let updated = |assembly_changed, changed_packages| BuildDrift::GameUpdated {
            assembly_changed,
            changed_packages,
        };
        let package = PackageVersionDrift {
            package: "default_package".into(),
            receipt_version: "1".into(),
            current_version: "2".into(),
        };
        assert_eq!(
            updated(true, vec![package.clone()])
                .change_summary()
                .as_deref(),
            Some("GameAssembly.dll changed, default_package: 1 -> 2")
        );
        assert_eq!(
            updated(false, vec![package]).change_summary().as_deref(),
            Some("default_package: 1 -> 2")
        );
        assert_eq!(BuildDrift::Aligned.change_summary(), None);
        let unknown = BuildDrift::Unknown {
            reason: "unreadable".into(),
        };
        assert_eq!(unknown.change_summary(), None);
    }
}
