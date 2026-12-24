use super::baseline::{rel_path, BundleWorkspace};
use crate::catalog::NewsCatalog;
use crate::error::{PatchError, Result};
use crate::hash::{crc32, md5_hex, sha256_hex};
use crate::news::{fetch_and_splice_article, write_news_to_http_cache, NewsApplyOutcome};
use crate::settings::{
    capture_taa_backup, format_async_shaders_config, parse_async_shaders_config, PrefsStore,
    TaaBackup,
};
use crate::tx::{InstallReceipt, PatchedBundleSlice, StagedFile, TransactionManager};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub(super) struct TaaPlan {
    pub(super) journal_backup: Option<TaaBackup>,
    pub(super) switched_prior_backup: Option<TaaBackup>,
    pub(super) receipt_backup: Option<TaaBackup>,
}

/// Rebuild ONLY dirty UnityFS bundles, preserving exact bundle slots and pack file sizes
/// so the official launcher's `LocalGameStartCheck` (exact byte-size check against
/// `manifest.json`) passes and official YooAsset manifests stay untouched unless an artwork
/// bundle overflows and relocates to `.res/<pkg>/BundleFiles` + `.res/<pkg>/ManifestFiles`.
pub(super) fn stage_dirty_bundles_and_manifests(
    workspace: BundleWorkspace<'_>,
    game_root: &Path,
    data_dir: &Path,
    artwork_bundles: &HashSet<(String, usize)>,
    staged: &mut Vec<StagedFile>,
    report_progress: &mut dyn FnMut(f32, &str),
) -> Result<Vec<PatchedBundleSlice>> {
    let BundleWorkspace {
        mut pkg_manifests,
        pack_baselines,
        loaded_bundles,
        ..
    } = workspace;

    type PackEditEntry = (PathBuf, HashMap<usize, Vec<u8>>);
    let mut pack_edits: HashMap<(String, usize), PackEditEntry> = HashMap::new();
    let mut dirty_packages: HashSet<String> = HashSet::new();
    let mut patched_slices: Vec<PatchedBundleSlice> = Vec::new();

    let dirty_bundle_total = loaded_bundles.values().filter(|(_, _, b)| b.dirty).count();
    let mut dirty_bundle_done = 0usize;
    for ((pkg, b_id), (pack_idx, file_path, bundle)) in loaded_bundles {
        if !bundle.dirty {
            continue;
        }
        dirty_bundle_done += 1;
        let frac = if dirty_bundle_total > 0 {
            0.66 + 0.24 * (dirty_bundle_done as f32 / dirty_bundle_total as f32)
        } else {
            0.90
        };
        report_progress(
            frac,
            &format!("Rebuilding UnityFS bundles ({dirty_bundle_done}/{dirty_bundle_total})..."),
        );
        let orig_slot_sz = pkg_manifests
            .get(&pkg)
            .and_then(|m| m.manifest.bundles.get(b_id))
            .map(|b| b.file_size as usize);
        let rebuilt = bundle.rebuild_to_fit(orig_slot_sz)?;
        if pack_idx == usize::MAX {
            let rel = rel_path(game_root, &file_path)?;
            if orig_slot_sz.map(|s| rebuilt.len() != s).unwrap_or(true) {
                if rel.contains("/StreamingAssets/") {
                    return Err(PatchError::Format(format!(
                        "rebuilt bundle {b_id} ({} B) exceeds launcher-checked size ({} B) in '{rel}'",
                        rebuilt.len(),
                        orig_slot_sz.unwrap_or(0)
                    )));
                }
                let m = pkg_manifests.get_mut(&pkg).unwrap();
                m.manifest.update_raw_bundle(b_id, &rebuilt)?;
                dirty_packages.insert(pkg.clone());
            }
            staged.push(StagedFile {
                relative_path: rel,
                role: format!("bundle_{pkg}_{b_id}"),
                new_bytes: rebuilt,
            });
        } else {
            pack_edits
                .entry((pkg, pack_idx))
                .or_insert_with(|| (file_path, HashMap::new()))
                .1
                .insert(b_id, rebuilt);
        }
    }

    for ((pkg, pack_idx), (pack_path, bundle_replacements)) in pack_edits {
        let rel = rel_path(game_root, &pack_path)?;
        let m = pkg_manifests.get_mut(&pkg).unwrap();
        let (_, orig_pack) = pack_baselines
            .get(&(pkg.clone(), pack_idx))
            .ok_or_else(|| PatchError::Format("missing cached pack baseline".into()))?;
        let orig_pack_sha = sha256_hex(orig_pack);

        for &b_id in bundle_replacements.keys() {
            let brec = &m.manifest.bundles[b_id];
            patched_slices.push(PatchedBundleSlice {
                package: pkg.clone(),
                pack_relative_path: rel.clone(),
                original_pack_sha256: orig_pack_sha.clone(),
                pack_offset: brec.pack_offset,
                original_size: brec.file_size,
                original_crc32: brec.crc32,
            });
        }

        let all_fit_in_place = bundle_replacements.iter().all(|(&b_id, rep)| {
            let brec = &m.manifest.bundles[b_id];
            rep.len() == brec.file_size as usize
        });

        if all_fit_in_place {
            let mut new_pack = orig_pack.clone();
            for (b_id, rep) in bundle_replacements {
                let brec = &m.manifest.bundles[b_id];
                let off = brec.pack_offset as usize;
                let sz = brec.file_size as usize;
                new_pack[off..off + sz].copy_from_slice(&rep);
            }
            staged.push(StagedFile {
                relative_path: rel,
                role: format!("pack_{pkg}_{pack_idx}"),
                new_bytes: new_pack,
            });
        } else {
            let is_streaming_pack = rel.contains("/StreamingAssets/");
            if is_streaming_pack {
                let disallowed: Vec<String> = bundle_replacements
                    .iter()
                    .filter_map(|(&b_id, rep)| {
                        let orig_sz = m.manifest.bundles[b_id].file_size as usize;
                        if rep.len() != orig_sz && !artwork_bundles.contains(&(pkg.clone(), b_id)) {
                            Some(format!("bundle {b_id}: {} B > slot {orig_sz} B", rep.len()))
                        } else {
                            None
                        }
                    })
                    .collect();
                if !disallowed.is_empty() {
                    return Err(PatchError::Format(format!(
                        "cannot preserve launcher-checked pack size for non-artwork bundle(s) in '{rel}': {}",
                        disallowed.join(", ")
                    )));
                }
            }

            let target_pack_path = if is_streaming_pack {
                let file_name = pack_path.file_name().ok_or_else(|| {
                    PatchError::Format(format!(
                        "pack path '{}' has no filename",
                        pack_path.display()
                    ))
                })?;
                data_dir
                    .join(".res")
                    .join(&pkg)
                    .join("BundleFiles")
                    .join(file_name)
            } else {
                pack_path.clone()
            };
            let target_rel = rel_path(game_root, &target_pack_path)?;

            let mut new_pack = orig_pack.clone();
            let mut sorted_reps: Vec<(usize, Vec<u8>)> = bundle_replacements.into_iter().collect();
            sorted_reps.sort_by_key(|&(b_id, _)| b_id);

            for (b_id, rep) in sorted_reps {
                let brec = &mut m.manifest.bundles[b_id];
                let orig_off = brec.pack_offset as usize;
                let orig_sz = brec.file_size as usize;
                if rep.len() == orig_sz {
                    new_pack[orig_off..orig_off + orig_sz].copy_from_slice(&rep);
                    brec.crc32 = crc32(&rep);
                } else {
                    let new_off = u32::try_from(new_pack.len()).map_err(|_| {
                        PatchError::Format(format!(
                            "relocated pack '{target_rel}' exceeds 4 GiB offset limit"
                        ))
                    })?;
                    new_pack.extend_from_slice(&rep);
                    brec.pack_offset = new_off;
                    brec.file_size = rep.len() as u64;
                    brec.crc32 = crc32(&rep);
                }
            }

            m.manifest.update_pack_file(pack_idx, &new_pack)?;
            dirty_packages.insert(pkg.clone());
            staged.push(StagedFile {
                relative_path: target_rel,
                role: format!("pack_{pkg}_{pack_idx}"),
                new_bytes: new_pack,
            });
        }
    }

    for (pkg, m) in &pkg_manifests {
        if !dirty_packages.contains(pkg) {
            continue;
        }
        let mbytes = m.manifest.serialize()?;
        let mhash = md5_hex(&mbytes).into_bytes();
        let orig_bytes_rel = rel_path(game_root, &m.bytes_path)?;
        let (target_bytes_path, target_hash_path) = if orig_bytes_rel.contains("/StreamingAssets/")
        {
            let bytes_name = m.bytes_path.file_name().ok_or_else(|| {
                PatchError::Format(format!(
                    "manifest path '{}' has no filename",
                    m.bytes_path.display()
                ))
            })?;
            let hash_name = m.hash_path.file_name().ok_or_else(|| {
                PatchError::Format(format!(
                    "manifest hash path '{}' has no filename",
                    m.hash_path.display()
                ))
            })?;
            let cache_dir = data_dir.join(".res").join(pkg).join("ManifestFiles");
            (cache_dir.join(bytes_name), cache_dir.join(hash_name))
        } else {
            (m.bytes_path.clone(), m.hash_path.clone())
        };
        staged.push(StagedFile {
            relative_path: rel_path(game_root, &target_bytes_path)?,
            role: format!("manifest_{pkg}"),
            new_bytes: mbytes,
        });
        staged.push(StagedFile {
            relative_path: rel_path(game_root, &target_hash_path)?,
            role: format!("manifest_hash_{pkg}"),
            new_bytes: mhash,
        });
    }

    patched_slices.sort_by(|a, b| {
        a.package
            .cmp(&b.package)
            .then_with(|| a.pack_relative_path.cmp(&b.pack_relative_path))
            .then_with(|| a.pack_offset.cmp(&b.pack_offset))
    });

    Ok(patched_slices)
}

/// Stage `AzurPromiliaJP_Data/boot.config` through the transactional pipeline so its exact
/// original bytes (or original absence) are preserved atomically across apply, restore, and
/// crash recovery while preserving launcher-checked byte size.
pub(super) fn stage_boot_config(
    tx: &TransactionManager,
    async_shaders: bool,
    staged: &mut Vec<StagedFile>,
) -> Result<bool> {
    let boot_rel = "AzurPromiliaJP_Data/boot.config";
    let orig_boot_opt = tx.read_original_baseline_opt(boot_rel)?;
    let prev_async_shaders = orig_boot_opt
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok())
        .is_some_and(parse_async_shaders_config);
    if orig_boot_opt.is_some() || async_shaders {
        let orig_text = match &orig_boot_opt {
            Some(b) => String::from_utf8(b.clone()).map_err(|e| {
                PatchError::Settings(format!("boot.config is not valid UTF-8: {e}"))
            })?,
            None => String::new(),
        };
        let new_boot_bytes = format_async_shaders_config(&orig_text, async_shaders).into_bytes();
        if let Some(orig_boot) = &orig_boot_opt {
            if new_boot_bytes.len() != orig_boot.len() {
                return Err(PatchError::Settings(format!(
                    "cannot toggle async shaders in boot.config without changing launcher-checked file size ({} B -> {} B)",
                    orig_boot.len(),
                    new_boot_bytes.len()
                )));
            }
        }
        if orig_boot_opt.as_deref() != Some(new_boot_bytes.as_slice()) {
            staged.push(StagedFile {
                relative_path: boot_rel.into(),
                role: "boot_config".into(),
                new_bytes: new_boot_bytes,
            });
        }
    }
    Ok(prev_async_shaders)
}

pub(super) fn plan_taa_backups<S: PrefsStore>(
    prior_receipt: Option<&InstallReceipt>,
    disable_taa: bool,
    prefs: Option<&S>,
    prefs_xor_key: &[u8; 16],
) -> Result<TaaPlan> {
    let prior_taa_backup = prior_receipt.and_then(|r| r.taa_backup.clone());
    let (journal_backup, switched_prior_backup, receipt_backup) = if disable_taa {
        let store = prefs.ok_or_else(|| {
            PatchError::Settings(
                "disable_taa requested but PlayerPrefs store is unavailable on this platform"
                    .into(),
            )
        })?;
        let active_backup = capture_taa_backup(store, prefs_xor_key)?;
        match prior_taa_backup {
            Some(existing) if existing.uid == active_backup.uid => {
                (Some(existing.clone()), None, Some(existing))
            }
            Some(existing) => (
                Some(active_backup.clone()),
                Some(existing),
                Some(active_backup),
            ),
            None => (Some(active_backup.clone()), None, Some(active_backup)),
        }
    } else {
        if prior_taa_backup.is_some() && prefs.is_none() {
            return Err(PatchError::Settings(
                "cannot undo disable_taa without PlayerPrefs store".into(),
            ));
        }
        (prior_taa_backup, None, None)
    };
    Ok(TaaPlan {
        journal_backup,
        switched_prior_backup,
        receipt_backup,
    })
}

pub(super) fn apply_news_cache(
    news_catalog: Option<&NewsCatalog>,
    user_cache_dir: Result<PathBuf>,
) -> NewsApplyOutcome {
    let mut news = NewsApplyOutcome::default();
    if let Some(news_cat) = news_catalog {
        let mut prepared = Vec::new();
        for art in &news_cat.articles {
            news.attempted += 1;
            match fetch_and_splice_article(art) {
                Ok(item) => prepared.push(item),
                Err(e) => news.failed.push(format!("{}: {e}", art.url)),
            }
        }
        if !prepared.is_empty() {
            match user_cache_dir {
                Ok(user_cache) => match write_news_to_http_cache(&user_cache, &prepared) {
                    Ok(n) => news.cached = n,
                    Err(e) => news.failed.push(format!("HTTPCache write failed: {e}")),
                },
                Err(e) => news.failed.push(e.to_string()),
            }
        }
    }
    news
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::read_async_shaders;

    #[test]
    fn stage_boot_config_agrees_with_read_async_shaders_on_duplicate_keys() {
        for (text, expected) in [
            (
                "d3d11-runtime-async-shader=0\nd3d11-runtime-async-shader=1\n",
                false,
            ),
            (
                "d3d11-runtime-async-shader=1\nd3d11-runtime-async-shader=0\n",
                true,
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let game = tmp.path().join("game");
            let boot = game.join("AzurPromiliaJP_Data").join("boot.config");
            std::fs::create_dir_all(boot.parent().unwrap()).unwrap();
            std::fs::write(&boot, text).unwrap();

            let tx = TransactionManager::new(&game, &tmp.path().join("state"));
            let prev = stage_boot_config(&tx, false, &mut Vec::new()).unwrap();
            assert_eq!(prev, expected);
            assert_eq!(read_async_shaders(&boot).unwrap(), expected);
        }
    }
}
