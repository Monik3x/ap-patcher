use super::baseline::{
    load_manifest_baseline, package_dir_exists, read_archive_baseline, rel_path,
};
use super::PatchOptions;
use crate::catalog::{CatalogIndex, PatchMapping};
use crate::codec::{mmap_decrypt, mmap_encrypt_with_key_table, GameKeys};
use crate::error::{PatchError, Result};
use crate::mmap_table::{
    apply_mob_distance_increase, patch_gameplay_tables_with_bindings, GameplayPatchStats,
};
use crate::serialized::{
    decode_text_asset, encode_text_asset, patch_csv_text_asset, patch_sdk_text_asset,
    SerializedFile, CLASS_TEXT_ASSET,
};
use crate::tx::{InstallReceipt, StagedFile, TransactionManager};
use crate::vstring::VStringPool;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub(super) struct GameplayTablesOutcome {
    pub(super) vpool: VStringPool,
    pub(super) gp_stats: GameplayPatchStats,
    pub(super) mob_distance_value: Option<i32>,
    pub(super) resolved_gameplay_bindings: HashMap<String, Option<String>>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn patch_gameplay_and_vstrings(
    tx: &TransactionManager,
    game_root: &Path,
    data_dir: &Path,
    prior_receipt: Option<&InstallReceipt>,
    mapping: &PatchMapping,
    keys: &GameKeys,
    catalog_idx: &CatalogIndex,
    bound_gameplay_keys: &HashSet<String>,
    opts: &PatchOptions,
    staged: &mut Vec<StagedFile>,
    report_progress: &mut dyn FnMut(f32, &str),
) -> Result<GameplayTablesOutcome> {
    // 1. Load original baseline of raw_base_package & bootstrap vstring.bytes via pool_self_id
    report_progress(
        0.22,
        "Loading YooAsset manifests and decrypting VString pool...",
    );
    let raw_base_manifest = load_manifest_baseline(tx, game_root, data_dir, "raw_base_package")?;
    let pool_entry = raw_base_manifest
        .manifest
        .find_asset_by_vstring_id(mapping.pool_self_id)
        .ok_or_else(|| {
            PatchError::MissingContent(format!(
                "pool_self_id={} not found in raw_base_package",
                mapping.pool_self_id
            ))
        })?
        .clone();
    let pool_bundle = raw_base_manifest.manifest.bundles[pool_entry.bundle_id as usize].clone();
    let pool_filename = raw_base_manifest
        .manifest
        .expected_archive_filename_for_bundle(pool_entry.bundle_id as usize);
    let (pool_path, pool_enc) = read_archive_baseline(
        tx,
        game_root,
        data_dir,
        prior_receipt,
        "raw_base_package",
        pool_filename.as_deref(),
        pool_bundle.file_size,
        pool_bundle.crc32,
    )?;
    let (pool_plain, pool_kt) = mmap_decrypt(&pool_enc, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;
    let mut vpool = VStringPool::parse(&pool_plain)?;
    let initial_vpool_count = vpool.len();

    if vpool.get(mapping.pool_self_id) != Some(mapping.pool_asset.as_str()) {
        return Err(PatchError::Format(format!(
            "vstring[{}] does not match pool_asset '{}'",
            mapping.pool_self_id, mapping.pool_asset
        )));
    }

    // 2. Locate and patch table_data.bytes canonically in `raw_streaming_package`
    let table_vstring_id = vpool.find_id(&mapping.table_asset).ok_or_else(|| {
        PatchError::MissingContent(format!(
            "table_asset '{}' not found in vstring pool",
            mapping.table_asset
        ))
    })?;

    let raw_streaming_manifest = if package_dir_exists(data_dir, "raw_streaming_package") {
        Some(load_manifest_baseline(
            tx,
            game_root,
            data_dir,
            "raw_streaming_package",
        )?)
    } else {
        None
    };
    let table_in_streaming = raw_streaming_manifest
        .as_ref()
        .and_then(|m| m.manifest.find_asset_by_vstring_id(table_vstring_id))
        .is_some();

    let (table_pkg_name, table_bundle, table_filename) = if table_in_streaming {
        let m = raw_streaming_manifest.as_ref().unwrap();
        let entry = m
            .manifest
            .find_asset_by_vstring_id(table_vstring_id)
            .unwrap()
            .clone();
        let brec = m.manifest.bundles[entry.bundle_id as usize].clone();
        let fname = m
            .manifest
            .expected_archive_filename_for_bundle(entry.bundle_id as usize);
        ("raw_streaming_package", brec, fname)
    } else {
        let entry = raw_base_manifest
            .manifest
            .find_asset_by_vstring_id(table_vstring_id)
            .ok_or_else(|| {
                PatchError::MissingContent(
                    "table_data.bytes asset not found in raw_streaming_package or raw_base_package"
                        .into(),
                )
            })?
            .clone();
        let brec = raw_base_manifest.manifest.bundles[entry.bundle_id as usize].clone();
        let fname = raw_base_manifest
            .manifest
            .expected_archive_filename_for_bundle(entry.bundle_id as usize);
        ("raw_base_package", brec, fname)
    };

    let (table_path, table_enc) = read_archive_baseline(
        tx,
        game_root,
        data_dir,
        prior_receipt,
        table_pkg_name,
        table_filename.as_deref(),
        table_bundle.file_size,
        table_bundle.crc32,
    )?;
    let (mut table_plain, table_kt) =
        mmap_decrypt(&table_enc, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;

    report_progress(0.30, "Patching gameplay tables and VString pool...");
    let (gp_stats, resolved_gameplay_bindings) = patch_gameplay_tables_with_bindings(
        &mut table_plain,
        &mut vpool,
        catalog_idx,
        bound_gameplay_keys,
    )?;

    let mob_distance_value = if let Some(inc) = opts.mob_distance_increase {
        Some(apply_mob_distance_increase(
            &mut table_plain,
            &mut vpool,
            inc,
        )?)
    } else {
        None
    };

    let vpool_dirty = vpool.len() != initial_vpool_count;
    let table_dirty = gp_stats.replaced_rows > 0 || mob_distance_value.is_some();

    if vpool_dirty {
        let new_pool_plain = vpool.serialize()?;
        let new_pool_enc = mmap_encrypt_with_key_table(
            &new_pool_plain,
            &pool_kt,
            &keys.mmap_aes_key,
            &keys.mmap_aes_iv,
        )?;
        staged.push(StagedFile {
            relative_path: rel_path(game_root, &pool_path)?,
            role: "vstring_pool".into(),
            new_bytes: new_pool_enc,
        });
    }

    if table_dirty {
        let new_table_enc = mmap_encrypt_with_key_table(
            &table_plain,
            &table_kt,
            &keys.mmap_aes_key,
            &keys.mmap_aes_iv,
        )?;
        staged.push(StagedFile {
            relative_path: rel_path(game_root, &table_path)?,
            role: "table_data".into(),
            new_bytes: new_table_enc,
        });
    }

    Ok(GameplayTablesOutcome {
        vpool,
        gp_stats,
        mob_distance_value,
        resolved_gameplay_bindings,
    })
}

/// Patch `resources.assets` (startup CSV and SDK `ja` key=value asset), preserving its exact
/// original byte size so the official launcher's `LocalGameStartCheck` passes.
pub(super) fn patch_resources_assets(
    tx: &TransactionManager,
    game_root: &Path,
    data_dir: &Path,
    catalog_idx: &CatalogIndex,
    staged: &mut Vec<StagedFile>,
) -> Result<(usize, usize)> {
    let mut startup_replaced = 0usize;
    let mut sdk_replaced = 0usize;
    let resources_assets_path = data_dir.join("resources.assets");
    if resources_assets_path.is_file() {
        let rel = rel_path(game_root, &resources_assets_path)?;
        let raw_res = tx.read_original_baseline(&rel)?;
        let mut sf = SerializedFile::parse(&raw_res)?;
        let mut changed = false;
        for obj in &mut sf.objects {
            if sf.types.get(obj.type_index as usize).map(|t| t.class_id) == Some(CLASS_TEXT_ASSET) {
                if let Ok((name, text)) = decode_text_asset(&obj.data) {
                    let (patched_text, n) = if name.eq_ignore_ascii_case("builtInLangString") {
                        let (patched, count) = patch_csv_text_asset(&text, "startup", catalog_idx)?;
                        startup_replaced += count;
                        (patched, count)
                    } else if name == "ja" {
                        let (patched, count) = patch_sdk_text_asset(&text, catalog_idx)?;
                        sdk_replaced += count;
                        (patched, count)
                    } else {
                        continue;
                    };
                    if n > 0 {
                        obj.data = encode_text_asset(&name, &patched_text);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            staged.push(StagedFile {
                relative_path: rel,
                role: "resources_assets".into(),
                new_bytes: sf.serialize_exact_size(&raw_res)?,
            });
        }
    }
    Ok((startup_replaced, sdk_replaced))
}
