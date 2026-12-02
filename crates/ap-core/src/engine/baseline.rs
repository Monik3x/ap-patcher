use crate::error::{PatchError, Result};
use crate::hash::crc32;
use crate::tx::{InstallReceipt, TransactionManager};
use crate::unityfs::UnityFsBundle;
use crate::vstring::VStringPool;
use crate::yooasset::{
    list_package_manifests, locate_archive_file, ManifestOnDisk, YooManifest, PIPELINE_SCRIPTABLE,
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
    for cand in list_package_manifests(data_dir, package_name)? {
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

pub(super) fn read_archive_baseline(
    tx: &TransactionManager,
    game_root: &Path,
    data_dir: &Path,
    prior_receipt: Option<&InstallReceipt>,
    package_name: &str,
    expected_size: u64,
    expected_crc32: u32,
) -> Result<(PathBuf, Vec<u8>)> {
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
    let path = locate_archive_file(data_dir, package_name, expected_size, expected_crc32)?;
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
                let pkey = (pkg.to_string(), p_idx);
                if !self.pack_baselines.contains_key(&pkey) {
                    let (p, bytes) = read_archive_baseline(
                        self.tx,
                        self.game_root,
                        self.data_dir,
                        self.prior_receipt,
                        pkg,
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
                let (p, bytes) = read_archive_baseline(
                    self.tx,
                    self.game_root,
                    self.data_dir,
                    self.prior_receipt,
                    pkg,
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
