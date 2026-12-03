use crate::error::{PatchError, Result};
use crate::hash::crc32;
use crate::tx::{InstallReceipt, TransactionManager};
use crate::unityfs::UnityFsBundle;
use crate::vstring::VStringPool;
use crate::yooasset::{
    discover_package_manifests, locate_archive_file_named, locate_shipped_archive_named,
    ManifestOnDisk, YooManifest, PIPELINE_SCRIPTABLE,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub(super) fn package_dir_exists(data_dir: &Path, pkg: &str) -> bool {
    data_dir.join(".res").join(pkg).is_dir()
        || data_dir
            .join("StreamingAssets")
            .join(".res")
            .join(pkg)
            .is_dir()
        || data_dir
            .join("StreamingAssets")
            .join("yoo")
            .join(pkg)
            .is_dir()
}

pub(super) fn load_manifest_baseline(
    tx: &TransactionManager,
    game_root: &Path,
    data_dir: &Path,
    package_name: &str,
) -> Result<ManifestOnDisk> {
    let disc = discover_package_manifests(data_dir, package_name)?;
    if let Some(first_err) = disc.errors.first() {
        return Err(PatchError::Format(format!(
            "package '{package_name}' has corrupt/unreadable manifest '{}': {} (refusing to fall back to an older manifest)",
            first_err.bytes_path.display(),
            first_err.error
        )));
    }
    for cand in disc.manifests {
        let rel = rel_path(game_root, &cand.bytes_path)?;
        if let Some(orig_bytes) = tx.read_original_baseline_opt(&rel)? {
            let manifest = YooManifest::parse(&orig_bytes)?;
            return Ok(ManifestOnDisk {
                package_name: cand.package_name,
                bytes_path: cand.bytes_path,
                hash_path: cand.hash_path,
                manifest,
            });
        }
    }
    Err(PatchError::MissingContent(format!(
        "no original YooAsset manifest baseline found for package '{package_name}'"
    )))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn read_archive_baseline(
    tx: &TransactionManager,
    game_root: &Path,
    data_dir: &Path,
    prior_receipt: Option<&InstallReceipt>,
    package_name: &str,
    expected_filename: Option<&str>,
    expected_size: u64,
    expected_crc32: u32,
) -> Result<(PathBuf, Vec<u8>)> {
    if let Some(name) = expected_filename {
        let cache_rel = format!("AzurPromiliaJP_Data/.res/{package_name}/BundleFiles/{name}");
        let cache_path = game_root.join(&cache_rel);
        if cache_path.is_file() {
            if let Some(receipt) = prior_receipt {
                if let Some(rec) = receipt.files.iter().find(|r| r.relative_path == cache_rel) {
                    if rec.originally_absent {
                        // Verify our relocated cache override still matches the receipt before
                        // reading the clean shipped baseline behind it.
                        let _ = tx.read_original_baseline_opt(&rec.relative_path)?;
                        let shipped = locate_shipped_archive_named(
                            data_dir,
                            package_name,
                            name,
                            expected_size,
                            expected_crc32,
                        )?;
                        let rel = rel_path(game_root, &shipped)?;
                        let bytes = tx.read_original_baseline(&rel)?;
                        return Ok((shipped, bytes));
                    }
                    if rec.original_size == expected_size {
                        let bytes = tx.read_original_baseline(&rec.relative_path)?;
                        if crc32(&bytes) == expected_crc32 {
                            return Ok((cache_path, bytes));
                        }
                    }
                }
            }
            // Untracked cache override on disk: resolve directly with strict cache precedence
            // (never bypass it using a shipped receipt entry).
            let path = locate_archive_file_named(
                data_dir,
                package_name,
                Some(name),
                expected_size,
                expected_crc32,
            )?;
            let rel = rel_path(game_root, &path)?;
            let bytes = tx.read_original_baseline(&rel)?;
            return Ok((path, bytes));
        }

        // No cache override on disk: check prior receipt for the matching shipped path.
        if let Some(receipt) = prior_receipt {
            let suffix = format!("/{name}");
            let pkg_fragment = format!("/{package_name}/");
            for rec in &receipt.files {
                if !rec.originally_absent
                    && rec.original_size == expected_size
                    && rec.relative_path.contains(&pkg_fragment)
                    && rec.relative_path.ends_with(&suffix)
                {
                    let bytes = tx.read_original_baseline(&rec.relative_path)?;
                    if crc32(&bytes) == expected_crc32 {
                        return Ok((game_root.join(&rec.relative_path), bytes));
                    }
                }
            }
        }
        let path = locate_archive_file_named(
            data_dir,
            package_name,
            Some(name),
            expected_size,
            expected_crc32,
        )?;
        let rel = rel_path(game_root, &path)?;
        let bytes = tx.read_original_baseline(&rel)?;
        return Ok((path, bytes));
    }

    let pkg_fragment = format!("/{package_name}/");
    if let Some(receipt) = prior_receipt {
        for rec in &receipt.files {
            if !rec.originally_absent
                && rec.original_size == expected_size
                && rec.relative_path.contains(&pkg_fragment)
            {
                let bytes = tx.read_original_baseline(&rec.relative_path)?;
                if crc32(&bytes) == expected_crc32 {
                    return Ok((game_root.join(&rec.relative_path), bytes));
                }
            }
        }
    }
    let path =
        locate_archive_file_named(data_dir, package_name, None, expected_size, expected_crc32)?;
    let rel = rel_path(game_root, &path)?;
    let bytes = tx.read_original_baseline(&rel)?;
    Ok((path, bytes))
}

pub(super) fn rel_path(root: &Path, full: &Path) -> Result<String> {
    let rel = full.strip_prefix(root).map_err(|_| {
        PatchError::Format(format!(
            "path '{}' is outside game root '{}'",
            full.display(),
            root.display()
        ))
    })?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

pub(super) struct BundleWorkspace<'a> {
    tx: &'a TransactionManager,
    game_root: &'a Path,
    data_dir: &'a Path,
    prior_receipt: Option<&'a InstallReceipt>,
    bundle_aes128_key: [u8; 16],
    pub(super) pkg_manifests: HashMap<String, ManifestOnDisk>,
    pub(super) pack_baselines: HashMap<(String, usize), (PathBuf, Vec<u8>)>,
    pub(super) loaded_bundles: HashMap<(String, usize), (usize, PathBuf, UnityFsBundle)>,
}

impl<'a> BundleWorkspace<'a> {
    pub(super) fn load(
        tx: &'a TransactionManager,
        game_root: &'a Path,
        data_dir: &'a Path,
        prior_receipt: Option<&'a InstallReceipt>,
        bundle_aes128_key: [u8; 16],
    ) -> Result<Self> {
        let mut pkg_manifests = HashMap::new();
        for pkg in ["default_package", "static_package"] {
            if package_dir_exists(data_dir, pkg) {
                let m = load_manifest_baseline(tx, game_root, data_dir, pkg)?;
                pkg_manifests.insert(pkg.to_string(), m);
            }
        }
        Ok(Self {
            tx,
            game_root,
            data_dir,
            prior_receipt,
            bundle_aes128_key,
            pkg_manifests,
            pack_baselines: HashMap::new(),
            loaded_bundles: HashMap::new(),
        })
    }

    pub(super) fn ensure_bundle(
        &mut self,
        pkg: &str,
        asset_path: &str,
        vpool: &VStringPool,
    ) -> Result<Option<(String, usize)>> {
        let Some(m) = self.pkg_manifests.get(pkg) else {
            return Ok(None);
        };
        let Some(vid) = vpool.find_id(asset_path) else {
            return Ok(None);
        };
        let Some(entry) = m.manifest.find_asset_by_vstring_id(vid) else {
            return Ok(None);
        };
        let b_id = entry.bundle_id as usize;
        let key = (pkg.to_string(), b_id);
        if !self.loaded_bundles.contains_key(&key) {
            let brec = &m.manifest.bundles[b_id];
            let (pack_idx, file_path, slice_bytes) = if m.manifest.pipeline == PIPELINE_SCRIPTABLE
                && !m.manifest.pack_files.is_empty()
            {
                let p_idx = brec.pack_file_index as usize;
                let pf = &m.manifest.pack_files[p_idx];
                let expected_name = pf.filename();
                let pkey = (pkg.to_string(), p_idx);
                if !self.pack_baselines.contains_key(&pkey) {
                    let (p, bytes) = read_archive_baseline(
                        self.tx,
                        self.game_root,
                        self.data_dir,
                        self.prior_receipt,
                        pkg,
                        expected_name.as_deref(),
                        pf.size,
                        pf.crc32,
                    )?;
                    self.pack_baselines.insert(pkey.clone(), (p, bytes));
                }
                let (p, full) = self.pack_baselines.get(&pkey).unwrap();
                let off = brec.pack_offset as usize;
                let sz = brec.file_size as usize;
                if off + sz > full.len() {
                    return Err(PatchError::Format(
                        "packed bundle slice out of bounds".into(),
                    ));
                }
                (p_idx, p.clone(), full[off..off + sz].to_vec())
            } else {
                let expected_name = m.manifest.expected_archive_filename_for_bundle(b_id);
                let (p, bytes) = read_archive_baseline(
                    self.tx,
                    self.game_root,
                    self.data_dir,
                    self.prior_receipt,
                    pkg,
                    expected_name.as_deref(),
                    brec.file_size,
                    brec.crc32,
                )?;
                (usize::MAX, p, bytes)
            };
            let bundle = UnityFsBundle::parse(&slice_bytes, Some(&self.bundle_aes128_key))?;
            self.loaded_bundles
                .insert(key.clone(), (pack_idx, file_path, bundle));
        }
        Ok(Some(key))
    }

    pub(super) fn bundle_mut(&mut self, key: &(String, usize)) -> &mut UnityFsBundle {
        &mut self.loaded_bundles.get_mut(key).unwrap().2
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx::StagedFile;
    use std::fs;

    #[test]
    fn test_read_archive_baseline_does_not_bypass_new_cache_override_with_shipped_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let game = dir.path().join("AZUPRO_JP");
        let state = game.join(".ap-patcher-state");
        let data_dir = game.join("AzurPromiliaJP_Data");
        let sa_dir = data_dir.join("StreamingAssets/.res/default_package");
        let cache_dir = data_dir.join(".res/default_package/BundleFiles");
        fs::create_dir_all(&sa_dir).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();

        let orig = b"SHIPPED_ORIG_EXACT_BYTES";
        let patched = b"SHIPPED_PATC_EXACT_BYTES";
        let sa_path = sa_dir.join("006iwep27zienxygbz9ziw.r");
        fs::write(&sa_path, orig).unwrap();

        let tx = TransactionManager::new(&game, &state);
        let receipt = tx
            .commit(
                &[StagedFile {
                    relative_path:
                        "AzurPromiliaJP_Data/StreamingAssets/.res/default_package/006iwep27zienxygbz9ziw.r"
                            .into(),
                    role: "pack_default_package_0".into(),
                    new_bytes: patched.to_vec(),
                }],
                "en",
                "rev1",
                "c",
                "m",
                vec![],
                None,
                false,
                false,
                None,
            )
            .unwrap();

        // An untracked cache override appears under .res/default_package/BundleFiles/ after apply.
        // Reapply MUST NOT silently return the shipped baseline behind it!
        fs::write(
            cache_dir.join("006iwep27zienxygbz9ziw.r"),
            b"UNTRACKED_CACHE_OVERRIDE",
        )
        .unwrap();
        let err = read_archive_baseline(
            &tx,
            &game,
            &data_dir,
            Some(&receipt),
            "default_package",
            Some("006iwep27zienxygbz9ziw.r"),
            orig.len() as u64,
            crc32(orig),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("cache archive"));
    }
}
