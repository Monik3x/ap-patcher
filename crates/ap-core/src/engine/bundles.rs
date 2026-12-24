use super::baseline::BundleWorkspace;
use super::PatchOptions;
use crate::catalog::{
    CatalogIndex, FieldKind, GraphicPatch, OptionalModPatch, PatchMapping, TranslationCatalog,
    TypedFieldEdit, UiLayoutPatch,
};
use crate::error::{PatchError, Result};
use crate::hotfix::{
    find_kibo_hud_files, hotfix_dir, is_ap_patcher_hotfix_shim, HotfixBackup, HOTFIX_ASSEMBLY_NAME,
    HOTFIX_MANIFEST_NAME,
};
use crate::serialized::{
    apply_full_text_camera_hook, apply_graphic_patch_in_bundle, apply_grouped_object_edits,
    decode_text_asset, encode_text_asset, find_hud_uid_text_components, hide_text_component,
    parse_unity_aligned_string, patch_packed_startup_csv, patch_static_ui_table,
    resolve_assetbundle_container_path_ids, SerializedFile, CLASS_MONO_BEHAVIOUR, CLASS_TEXT_ASSET,
};
use crate::tx::TransactionManager;
use crate::vstring::VStringPool;
use crate::yooasset::YooManifest;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

#[derive(Debug, Clone)]
struct GroupedObjectEdits {
    class_id: i32,
    source_sha256: String,
    edits: Vec<TypedFieldEdit>,
    ui_layout_count: usize,
    optional_mod_count: usize,
    optional_features: BTreeSet<String>,
}

#[derive(Debug)]
pub(super) struct UiAndModsOutcome {
    pub(super) ui_layout_fields_patched: usize,
    pub(super) ui_layout_objects_skipped: usize,
    pub(super) ui_layout_assets_missing: usize,
    pub(super) optional_mod_fields_patched: usize,
    pub(super) applied_optional_features: BTreeSet<String>,
}

pub(super) fn patch_packed_csvs(
    workspace: &mut BundleWorkspace<'_>,
    mapping: &PatchMapping,
    vpool: &VStringPool,
    catalog_idx: &CatalogIndex,
) -> Result<usize> {
    let mut csv_replaced = 0usize;
    for csv_spec in &mapping.packed_csv_assets {
        if let Some(bkey) = workspace.ensure_bundle(&csv_spec.package, &csv_spec.asset, vpool)? {
            let bundle = workspace.bundle_mut(&bkey);
            let expected_name = Path::new(&csv_spec.asset)
                .file_stem()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    PatchError::Format(format!("invalid packed CSV path '{}'", csv_spec.asset))
                })?;
            let mut matched_targets = 0;
            for node in &mut bundle.nodes {
                if let Ok(mut sf) = SerializedFile::parse(&node.data) {
                    let mut changed = false;
                    for obj in &mut sf.objects {
                        if sf.types.get(obj.type_index as usize).map(|t| t.class_id)
                            == Some(CLASS_TEXT_ASSET)
                        {
                            if let Ok((name, text)) = decode_text_asset(&obj.data) {
                                if !name.eq_ignore_ascii_case(expected_name) {
                                    continue;
                                }
                                matched_targets += 1;
                                let (patched_csv, n) =
                                    patch_packed_startup_csv(&text, catalog_idx)?;
                                if n > 0 {
                                    obj.data = encode_text_asset(&name, &patched_csv);
                                    csv_replaced += n;
                                    changed = true;
                                }
                            }
                        }
                    }
                    if changed {
                        node.data = sf.serialize_preserving_layout(&node.data);
                        bundle.dirty = true;
                    }
                }
            }
            if matched_targets != 1 {
                return Err(PatchError::Format(format!(
                    "packed CSV '{}' resolved to {matched_targets} TextAssets",
                    csv_spec.asset
                )));
            }
        }
    }
    Ok(csv_replaced)
}

/// Every `(package, asset)` bundle an apply with `opts` may load, built from the same filters the
/// bundle stages use. `default_manifest` is the active `default_package` manifest, which lists
/// the static UI assets.
pub fn bundle_targets<'a>(
    mapping: &'a PatchMapping,
    catalog: &'a TranslationCatalog,
    catalog_idx: &CatalogIndex,
    default_manifest: Option<&YooManifest>,
    vpool: &'a VStringPool,
    opts: &PatchOptions,
) -> Vec<(&'a str, &'a str)> {
    let static_ui = default_manifest
        .map(|m| static_ui_assets(m, vpool, mapping))
        .unwrap_or_default();
    let hide_hud_uid = opts.optional_features.iter().any(|f| f == HIDE_HUD_UID);
    mapping
        .packed_csv_assets
        .iter()
        .map(|c| (c.package.as_str(), c.asset.as_str()))
        .chain(
            static_ui
                .into_iter()
                .map(|asset| (STATIC_UI_PACKAGE, asset)),
        )
        .chain(
            mapping
                .ui_layouts
                .iter()
                .filter(|ui| ui_layout_active(ui, catalog_idx, opts))
                .map(|ui| (ui.package.as_str(), ui.asset.as_str())),
        )
        .chain(
            mapping
                .optional_mods
                .iter()
                .filter(|m| optional_mod_active(m, opts))
                .map(|m| (m.package.as_str(), m.asset.as_str())),
        )
        .chain(hide_hud_uid.then_some((HUD_ROOT_PACKAGE, HUD_ROOT_ASSET)))
        .chain(
            catalog
                .graphics
                .iter()
                .filter(|g| opts.enable_graphics && graphic_active(g, catalog_idx))
                .map(|g| (g.package.as_str(), g.asset.as_str())),
        )
        .chain(
            mapping
                .full_text_camera
                .iter()
                .filter(|_| opts.enable_full_text || opts.kibo_hud.any_enabled())
                .flat_map(|ft| ft.assets.iter().map(|a| (ft.package.as_str(), a.as_str()))),
        )
        .collect()
}

fn ui_layout_active(ui: &UiLayoutPatch, catalog_idx: &CatalogIndex, opts: &PatchOptions) -> bool {
    opts.enable_ui_layouts && (ui.bindings.is_empty() || catalog_idx.bindings_match(&ui.bindings))
}

fn optional_mod_active(omod: &OptionalModPatch, opts: &PatchOptions) -> bool {
    opts.optional_features.contains(&omod.feature)
        && omod.scope.as_deref().unwrap_or("current") == "current"
}

fn graphic_active(g: &GraphicPatch, catalog_idx: &CatalogIndex) -> bool {
    g.bindings.is_empty() || catalog_idx.bindings_match(&g.bindings)
}

/// `.asset` paths in a `default_package` manifest that fall under the mapping's static UI prefixes.
fn static_ui_assets<'a>(
    manifest: &YooManifest,
    vpool: &'a VStringPool,
    mapping: &PatchMapping,
) -> Vec<&'a str> {
    manifest
        .assets
        .iter()
        .filter_map(|a| vpool.get(a.path_vstring_id))
        .filter(|path| {
            path.ends_with(".asset")
                && mapping
                    .static_ui_prefixes
                    .iter()
                    .any(|p| path.starts_with(p))
        })
        .collect()
}

pub(super) fn patch_static_ui(
    workspace: &mut BundleWorkspace<'_>,
    mapping: &PatchMapping,
    vpool: &VStringPool,
    catalog_idx: &CatalogIndex,
) -> Result<usize> {
    let mut static_ui_replaced = 0usize;
    let Some(def_m) = workspace.pkg_manifests.get(STATIC_UI_PACKAGE) else {
        return Ok(0);
    };
    let static_assets: Vec<String> = static_ui_assets(&def_m.manifest, vpool, mapping)
        .into_iter()
        .map(str::to_string)
        .collect();

    for asset_path in static_assets {
        if let Some(bkey) = workspace.ensure_bundle(STATIC_UI_PACKAGE, &asset_path, vpool)? {
            let bundle = workspace.bundle_mut(&bkey);
            let mut matched_targets = 0usize;
            for node in &mut bundle.nodes {
                let Ok(mut sf) = SerializedFile::parse(&node.data) else {
                    continue;
                };
                let container_ids = resolve_assetbundle_container_path_ids(&sf, &asset_path)?;
                if container_ids.is_empty() {
                    continue;
                }
                if container_ids.len() != 1 {
                    return Err(PatchError::Format(format!(
                        "static UI asset '{asset_path}' resolved ambiguously to {} objects in AssetBundle.m_Container",
                        container_ids.len()
                    )));
                }
                let target_pid = container_ids[0];
                let obj = sf
                    .objects
                    .iter_mut()
                    .find(|o| o.path_id == target_pid)
                    .ok_or_else(|| {
                        PatchError::Format(format!(
                            "static UI asset '{asset_path}' container path_id={target_pid} not found in SerializedFile"
                        ))
                    })?;
                if sf.types.get(obj.type_index as usize).map(|t| t.class_id)
                    != Some(CLASS_MONO_BEHAVIOUR)
                {
                    return Err(PatchError::Format(format!(
                        "static UI asset '{asset_path}' path_id={target_pid} is not MonoBehaviour (114)"
                    )));
                }
                let mut list_offset = 28;
                if sf.types[obj.type_index as usize]
                    .nodes
                    .iter()
                    .any(|node| node.level == 1 && node.name == "version")
                {
                    let _name = parse_unity_aligned_string(&obj.data, &mut list_offset)?;
                    let _version = parse_unity_aligned_string(&obj.data, &mut list_offset)?;
                }
                let (patched, n) =
                    patch_static_ui_table(&asset_path, &obj.data, list_offset, catalog_idx)?;
                matched_targets += 1;
                if n > 0 {
                    obj.data = patched;
                    static_ui_replaced += n;
                    node.data = sf.serialize_preserving_layout(&node.data);
                    bundle.dirty = true;
                }
            }
            if matched_targets != 1 {
                return Err(PatchError::Format(format!(
                    "static UI asset '{asset_path}' missing or ambiguous in AssetBundle.m_Container (found {matched_targets})"
                )));
            }
        }
    }
    Ok(static_ui_replaced)
}

pub(super) fn patch_ui_layouts_and_optional_mods(
    workspace: &mut BundleWorkspace<'_>,
    mapping: &PatchMapping,
    vpool: &VStringPool,
    catalog_idx: &CatalogIndex,
    opts: &PatchOptions,
) -> Result<UiAndModsOutcome> {
    let mut grouped: BTreeMap<(String, String, i64), GroupedObjectEdits> = BTreeMap::new();

    for ui in mapping
        .ui_layouts
        .iter()
        .filter(|ui| ui_layout_active(ui, catalog_idx, opts))
    {
        for obj_patch in &ui.objects {
            merge_grouped_edits(
                &mut grouped,
                &ui.package,
                &ui.asset,
                obj_patch.path_id,
                obj_patch.class_id,
                &obj_patch.source_sha256,
                &obj_patch.fields,
                None,
            )?;
        }
    }

    for omod in mapping
        .optional_mods
        .iter()
        .filter(|m| optional_mod_active(m, opts))
    {
        for obj_patch in &omod.objects {
            let normalized_fields = normalize_optional_mod_fields(&omod.feature, &obj_patch.fields);
            merge_grouped_edits(
                &mut grouped,
                &omod.package,
                &omod.asset,
                obj_patch.path_id,
                obj_patch.class_id,
                &obj_patch.source_sha256,
                &normalized_fields,
                Some(&omod.feature),
            )?;
        }
    }

    let mut by_asset: BTreeMap<(String, String), Vec<(i64, GroupedObjectEdits)>> = BTreeMap::new();
    for ((pkg, asset, path_id), spec) in grouped {
        by_asset
            .entry((pkg, asset))
            .or_default()
            .push((path_id, spec));
    }

    let mut ui_layout_fields_patched = 0usize;
    let mut ui_layout_objects_skipped = 0usize;
    let mut ui_layout_assets_missing = 0usize;
    let mut optional_mod_fields_patched = 0usize;
    let mut applied_optional_features: BTreeSet<String> = BTreeSet::new();

    for ((pkg, asset), obj_specs) in by_asset {
        let requires_optional_mod = obj_specs
            .iter()
            .any(|(_, s)| !s.optional_features.is_empty());
        let bkey_opt = workspace.ensure_bundle(&pkg, &asset, vpool)?;
        let Some(bkey) = bkey_opt else {
            if requires_optional_mod {
                return Err(PatchError::Mod(format!(
                    "optional mod target asset '{asset}' not found in package '{pkg}'"
                )));
            }
            ui_layout_assets_missing += 1;
            continue;
        };
        let bundle = workspace.bundle_mut(&bkey);
        let mut matched_path_ids: HashSet<i64> = HashSet::new();
        for node in &mut bundle.nodes {
            let Ok(mut sf) = SerializedFile::parse(&node.data) else {
                continue;
            };
            let mut changed = false;
            for (path_id, spec) in &obj_specs {
                if sf.objects.iter().any(|o| o.path_id == *path_id) {
                    let applied = match apply_grouped_object_edits(
                        &mut sf,
                        *path_id,
                        spec.class_id,
                        &spec.source_sha256,
                        &spec.edits,
                    ) {
                        Ok(n) => n,
                        Err(PatchError::ChecksumMismatch { .. })
                            if spec.optional_features.is_empty() =>
                        {
                            // Pure UI layout entry whose target object changed in a newer game build;
                            // unmatched layout targets are counted once after searching all nodes.
                            continue;
                        }
                        Err(e) => return Err(e),
                    };
                    if spec.optional_features.contains(HIDE_HUD_UID) {
                        let _ = hide_text_component(&mut sf, *path_id)?;
                    }
                    matched_path_ids.insert(*path_id);
                    if applied > 0 {
                        ui_layout_fields_patched += spec.ui_layout_count;
                        optional_mod_fields_patched += spec.optional_mod_count;
                        for f in &spec.optional_features {
                            applied_optional_features.insert(f.clone());
                        }
                        changed = true;
                    }
                }
            }
            if changed {
                node.data = sf.serialize_preserving_layout(&node.data);
                bundle.dirty = true;
            }
        }
        for (path_id, spec) in &obj_specs {
            if !spec.optional_features.is_empty() && !matched_path_ids.contains(path_id) {
                return Err(PatchError::Mod(format!(
                    "optional mod target object path_id={path_id} not found in '{asset}'"
                )));
            }
            if spec.optional_features.is_empty() && !matched_path_ids.contains(path_id) {
                ui_layout_objects_skipped += 1;
            }
        }
    }

    if applied_optional_features.contains(HIDE_HUD_UID) {
        optional_mod_fields_patched += hide_baked_hud_uid(workspace, vpool)?;
    }

    Ok(UiAndModsOutcome {
        ui_layout_fields_patched,
        ui_layout_objects_skipped,
        ui_layout_assets_missing,
        optional_mod_fields_patched,
        applied_optional_features,
    })
}

pub(super) fn patch_graphics(
    workspace: &mut BundleWorkspace<'_>,
    catalog: &TranslationCatalog,
    vpool: &VStringPool,
    catalog_idx: &CatalogIndex,
) -> Result<(usize, HashSet<(String, usize)>)> {
    let mut graphics_replaced = 0usize;
    let mut artwork_bundles = HashSet::new();
    for g in catalog
        .graphics
        .iter()
        .filter(|g| graphic_active(g, catalog_idx))
    {
        if let Some(bkey) = workspace.ensure_bundle(&g.package, &g.asset, vpool)? {
            let bundle = workspace.bundle_mut(&bkey);
            if apply_graphic_patch_in_bundle(bundle, g)? {
                graphics_replaced += 1;
                artwork_bundles.insert(bkey);
            }
        }
    }
    Ok((graphics_replaced, artwork_bundles))
}

/// Check that the user supplied the managed helper full text needs. Kibo HUD files from an earlier
/// apply do not count, because this apply is about to remove them. Kibo HUD files that would stay
/// are refused, because our own shim is not that helper.
pub(super) fn require_full_text_helper(
    tx: &TransactionManager,
    user_cache_dir: &Path,
    prior_hotfix: Option<&HotfixBackup>,
) -> Result<()> {
    let dir = hotfix_dir(user_cache_dir);
    let ours = find_kibo_hud_files(&dir)?;
    let ours_would_stay = match prior_hotfix {
        None => !ours.is_empty(),
        Some(b) => {
            if !ours.contains(&HOTFIX_ASSEMBLY_NAME) || b.restores_to_absent(HOTFIX_ASSEMBLY_NAME) {
                false
            } else if !b.restores_other_contents(HOTFIX_ASSEMBLY_NAME) {
                true
            } else {
                match b
                    .files
                    .iter()
                    .find(|f| f.name == HOTFIX_ASSEMBLY_NAME && !f.originally_absent)
                {
                    Some(rec) => {
                        let original =
                            tx.read_verified_backup(&rec.backup_name, &rec.original_sha256)?;
                        is_ap_patcher_hotfix_shim(&original)
                    }
                    None => true,
                }
            }
        }
    };
    if ours_would_stay {
        return Err(PatchError::Mod(format!(
            "Full text requires a third-party HybridCLR helper, but these files in '{}' belong to ap-patcher's own Kibo HUD: {}. Restore the install that deployed them, or delete those files, then retry --full-text",
            dir.display(),
            ours.join(", ")
        )));
    }
    let supplied = |name: &str| {
        dir.join(name).is_file() && !prior_hotfix.is_some_and(|b| b.restores_to_absent(name))
    };
    if !supplied(HOTFIX_ASSEMBLY_NAME) || !supplied(HOTFIX_MANIFEST_NAME) {
        return Err(PatchError::Mod(format!(
            "Full text requires the managed HybridCLR helper (Assembly-CSharp.dll and hotfix_manifest.xml) under {}; this clean-room patcher does not bundle managed game binaries",
            dir.display()
        )));
    }
    Ok(())
}

/// Make the world camera prefab call the hotfix entry point. `feature` names the option that needs
/// it in error messages.
pub(super) fn hook_hotfix_camera(
    workspace: &mut BundleWorkspace<'_>,
    mapping: &PatchMapping,
    vpool: &VStringPool,
    assembly_sha256: &str,
    feature: &str,
) -> Result<()> {
    let ft = mapping.full_text_camera.as_ref().ok_or_else(|| {
        PatchError::Mod(format!(
            "{feature} enabled but mapping.full_text_camera is missing"
        ))
    })?;
    if ft.native_sha256 != assembly_sha256 {
        return Err(PatchError::ChecksumMismatch {
            target: "full_text_camera.native_sha256".into(),
            expected: ft.native_sha256.clone(),
            actual: assembly_sha256.to_string(),
        });
    }
    let target_script = hex::decode(&ft.script_id)
        .map_err(|e| PatchError::Catalog(format!("invalid script_id hex: {e}")))?;
    for asset in &ft.assets {
        let bkey = workspace
            .ensure_bundle(&ft.package, asset, vpool)?
            .ok_or_else(|| {
                PatchError::Mod(format!(
                    "{feature}: camera prefab '{}' not found in '{}'",
                    asset, ft.package
                ))
            })?;
        let bundle = workspace.bundle_mut(&bkey);
        let mut hooked_in_asset = false;
        for node in &mut bundle.nodes {
            let Ok(mut sf) = SerializedFile::parse(&node.data) else {
                continue;
            };
            let has_script = sf.types.iter().any(|t| {
                t.class_id == CLASS_MONO_BEHAVIOUR
                    && t.script_id.as_ref().map(|a| a.as_slice()) == Some(target_script.as_slice())
            });
            if !has_script {
                continue;
            }
            apply_full_text_camera_hook(&mut sf, ft)?;
            node.data = sf.serialize_preserving_layout(&node.data);
            bundle.dirty = true;
            hooked_in_asset = true;
        }
        if !hooked_in_asset {
            return Err(PatchError::Mod(format!(
                "{feature}: camera script component missing in '{asset}'"
            )));
        }
    }
    Ok(())
}

const STATIC_UI_PACKAGE: &str = "default_package";
const HIDE_HUD_UID: &str = "hide_hud_uid";
const HUD_ROOT_PACKAGE: &str = "default_package";
const HUD_ROOT_ASSET: &str = "Assets/ResourcesAssets/Scene/Prefab/[Game UI Root].prefab";

/// The in-game HUD shows the network-info module baked into `[Game UI Root].prefab`
/// (`NetworkInfo/moduleNetworkInfo/txt_uid`), not the standalone `moduleNetworkInfo.prefab` that
/// the mapping targets. Hide that copy too, found by its hierarchy. Returns the number of text
/// components hidden and fails if the asset or label is missing.
fn hide_baked_hud_uid(workspace: &mut BundleWorkspace<'_>, vpool: &VStringPool) -> Result<usize> {
    let bkey = workspace
        .ensure_bundle(HUD_ROOT_PACKAGE, HUD_ROOT_ASSET, vpool)?
        .ok_or_else(|| {
            PatchError::Mod(format!(
                "hide_hud_uid: '{HUD_ROOT_ASSET}' not found in '{HUD_ROOT_PACKAGE}'"
            ))
        })?;
    let bundle = workspace.bundle_mut(&bkey);
    let mut hidden = 0usize;
    for node in &mut bundle.nodes {
        let Ok(mut sf) = SerializedFile::parse(&node.data) else {
            continue;
        };
        let targets = find_hud_uid_text_components(&sf)?;
        if targets.is_empty() {
            continue;
        }
        let mut changed = false;
        for path_id in &targets {
            changed |= hide_text_component(&mut sf, *path_id)?;
        }
        hidden += targets.len();
        if changed {
            node.data = sf.serialize_preserving_layout(&node.data);
            bundle.dirty = true;
        }
    }
    if hidden == 0 {
        return Err(PatchError::Mod(format!(
            "hide_hud_uid: network-info UID label not found in '{HUD_ROOT_ASSET}'"
        )));
    }
    Ok(hidden)
}

/// Upstream moved `hide_hud_uid` to a proprietary HybridCLR runtime helper and left a no-op
/// (`m_Enabled: 1 -> 1`) on `moduleNetworkInfo.prefab`'s `txt_uid` text component so its own
/// patcher re-enables the old edit. In this clean-room patcher, convert that no-op back into
/// `m_Enabled: 1 -> 0` so `hide_hud_uid` disables the UID text component directly.
fn normalize_optional_mod_fields(feature: &str, fields: &[TypedFieldEdit]) -> Vec<TypedFieldEdit> {
    fields
        .iter()
        .cloned()
        .map(|mut edit| {
            if feature == HIDE_HUD_UID
                && edit.path == "m_Enabled"
                && edit.kind == FieldKind::Bool
                && edit.before == serde_json::json!(1)
                && edit.after == serde_json::json!(1)
            {
                edit.after = serde_json::json!(0);
            }
            edit
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn merge_grouped_edits(
    grouped: &mut BTreeMap<(String, String, i64), GroupedObjectEdits>,
    package: &str,
    asset: &str,
    path_id: i64,
    class_id: i32,
    source_sha256: &str,
    fields: &[TypedFieldEdit],
    optional_feature: Option<&str>,
) -> Result<()> {
    let key = (package.to_string(), asset.to_string(), path_id);
    match grouped.get_mut(&key) {
        Some(existing) => {
            if existing.class_id != class_id || existing.source_sha256 != source_sha256 {
                return Err(PatchError::Mod(format!(
                    "inconsistent target identity for ({package}, {asset}, path_id={path_id})"
                )));
            }
            existing.edits.extend(fields.iter().cloned());
            if let Some(feat) = optional_feature {
                existing.optional_mod_count += fields.len();
                existing.optional_features.insert(feat.to_string());
            } else {
                existing.ui_layout_count += fields.len();
            }
        }
        None => {
            let mut optional_features = BTreeSet::new();
            if let Some(feat) = optional_feature {
                optional_features.insert(feat.to_string());
            }
            grouped.insert(
                key,
                GroupedObjectEdits {
                    class_id,
                    source_sha256: source_sha256.to_string(),
                    edits: fields.to_vec(),
                    ui_layout_count: if optional_feature.is_none() {
                        fields.len()
                    } else {
                        0
                    },
                    optional_mod_count: if optional_feature.is_some() {
                        fields.len()
                    } else {
                        0
                    },
                    optional_features,
                },
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{OptionalModPatch, TranslationCatalog, UiLayoutPatch, UnityObjectPatch};
    use crate::hash::sha256_hex;
    use crate::serialized::{
        hud_file, SerializedObject, SerializedType, TypeTreeNode, SERIALIZED_VERSION_22,
        TARGET_WIN64,
    };
    use crate::tx::TransactionManager;
    use crate::unityfs::{UnityFsBundle, UnityFsNode};
    use crate::vstring::VStringPool;
    use crate::yooasset::{
        ManifestOnDisk, YooAssetEntry, YooBundleRecord, YooManifest, PIPELINE_SCRIPTABLE,
        YOOASSET_VERSION,
    };
    use std::path::PathBuf;

    #[test]
    fn test_hide_hud_uid_noop_normalized_to_disable() {
        let fields = vec![TypedFieldEdit {
            path: "m_Enabled".into(),
            kind: FieldKind::Bool,
            before: serde_json::json!(1),
            after: serde_json::json!(1),
        }];
        let norm = normalize_optional_mod_fields("hide_hud_uid", &fields);
        assert_eq!(norm[0].before, serde_json::json!(1));
        assert_eq!(norm[0].after, serde_json::json!(0));

        // Unrelated features keep their exact mapping values untouched.
        let other = normalize_optional_mod_fields("disable_motion_blur", &fields);
        assert_eq!(other[0].after, serde_json::json!(1));
    }

    #[test]
    fn full_text_helper_must_not_be_our_own_shim() {
        use crate::hotfix::{
            HotfixFileRecord, HOTFIX_ASSEMBLY, HOTFIX_MANIFEST_XML, KIBO_HUD_ASSEMBLY_NAME,
            KIBO_HUD_CONFIG_NAME,
        };
        let tmp = tempfile::tempdir().unwrap();
        let game = tmp.path().join("game");
        let state = tmp.path().join("state");
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&game).unwrap();
        let tx = TransactionManager::new(&game, &state);
        let dir = hotfix_dir(&cache);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, bytes: &[u8]| std::fs::write(dir.join(name), bytes).unwrap();
        let error =
            |prior: Option<&HotfixBackup>| match require_full_text_helper(&tx, &cache, prior) {
                Err(PatchError::Mod(message)) => message,
                other => panic!("expected a mod error, got {other:?}"),
            };
        let prior = |originally_absent, original: &[u8]| {
            let (backup_name, original_sha256) = if originally_absent {
                (String::new(), String::new())
            } else {
                tx.store_verified_backup(original).unwrap()
            };
            HotfixBackup {
                hotfix_dir: dir.clone(),
                created_dir_levels: 0,
                files: vec![HotfixFileRecord {
                    name: HOTFIX_ASSEMBLY_NAME.into(),
                    originally_absent,
                    original_sha256,
                    original_size: original.len() as u64,
                    pre_tx_sha256: None,
                    patched_sha256: sha256_hex(HOTFIX_ASSEMBLY),
                    patched_size: HOTFIX_ASSEMBLY.len() as u64,
                    backup_name,
                }],
            }
        };

        write(HOTFIX_ASSEMBLY_NAME, b"USER_DLL");
        write(HOTFIX_MANIFEST_NAME, HOTFIX_MANIFEST_XML.as_bytes());
        require_full_text_helper(&tx, &cache, None).unwrap();

        // Orphaned shims of this and an older build.
        let older_shim: Vec<u8> = "ApPatcher.KiboHud.dll"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        for shim in [HOTFIX_ASSEMBLY, &older_shim] {
            write(HOTFIX_ASSEMBLY_NAME, shim);
            let message = error(None);
            for expected in ["Kibo HUD", HOTFIX_ASSEMBLY_NAME, HOTFIX_MANIFEST_NAME] {
                assert!(message.contains(expected), "{message}");
            }
            assert!(message.contains(&dir.display().to_string()), "{message}");
        }

        // With a receipt, what matters is what this apply puts back — including when a pre-fix
        // receipt backed up an older ap-patcher shim as its "original".
        write(HOTFIX_ASSEMBLY_NAME, HOTFIX_ASSEMBLY);
        require_full_text_helper(&tx, &cache, Some(&prior(false, b"USER_DLL"))).unwrap();
        assert!(error(Some(&prior(false, HOTFIX_ASSEMBLY))).contains("Kibo HUD"));
        assert!(error(Some(&prior(false, &older_shim))).contains("Kibo HUD"));
        assert!(!error(Some(&prior(true, b""))).contains("Kibo HUD"));

        for name in [KIBO_HUD_ASSEMBLY_NAME, KIBO_HUD_CONFIG_NAME] {
            write(HOTFIX_ASSEMBLY_NAME, b"UNKNOWN_DLL");
            write(name, b"LEFTOVER");
            assert!(error(None).contains(name));
            std::fs::remove_file(dir.join(name)).unwrap();
        }
    }

    /// `inspect targets` stages fixtures from `bundle_targets`, so an apply stage must never load a
    /// bundle outside it. Only the enumerated bundles are in memory here; any other load goes to
    /// disk and fails, like apply on an incomplete fixture.
    #[test]
    fn test_hide_hud_uid_loads_only_enumerated_bundles() {
        let dir = tempfile::tempdir().unwrap();
        let tx = TransactionManager::new(dir.path(), &dir.path().join("state"));
        let module = "Assets/ResourcesAssets/UI/moduleNetworkInfo.prefab";
        let vpool =
            VStringPool::from_strings(vec![Some(module.into()), Some(HUD_ROOT_ASSET.into())], 4);
        let gos = [
            (1, "moduleNetworkInfo", 0),
            (2, "txt_uid", 1),
            (3, "txt_net", 1),
            (4, "imgNet", 1),
        ];
        let sf = hud_file(&gos);
        let label = sf.objects.iter().find(|o| o.path_id == 202).unwrap();
        let mapping = PatchMapping {
            schema: 1,
            revision: "test".into(),
            layouts: BTreeMap::new(),
            pool_asset: String::new(),
            table_asset: String::new(),
            pool_self_id: 0,
            static_ui_prefixes: vec![],
            packed_csv_assets: vec![],
            ui_layouts: vec![],
            optional_mods: vec![OptionalModPatch {
                feature: HIDE_HUD_UID.into(),
                package: HUD_ROOT_PACKAGE.into(),
                asset: module.into(),
                scope: None,
                objects: vec![UnityObjectPatch {
                    class_id: CLASS_MONO_BEHAVIOUR,
                    path_id: 202,
                    source_sha256: sha256_hex(&label.data),
                    fields: vec![TypedFieldEdit {
                        path: "m_Enabled".into(),
                        kind: FieldKind::Bool,
                        before: serde_json::json!(1),
                        after: serde_json::json!(1),
                    }],
                }],
            }],
            full_text_camera: None,
            profiles: vec![],
        };
        let record = YooBundleRecord {
            file_size: 0,
            crc32: 0,
            raw_fields: [0; 56],
            pack_file_index: 0,
            pack_offset: 0,
        };
        let manifest = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_SCRIPTABLE.into(),
            package_name: HUD_ROOT_PACKAGE.into(),
            package_version: "1".into(),
            package_note: String::new(),
            assets: [module, HUD_ROOT_ASSET]
                .iter()
                .enumerate()
                .map(|(i, a)| YooAssetEntry {
                    bundle_id: i as u32,
                    path_vstring_id: vpool.find_id(a).unwrap(),
                    extra: [0; 4],
                })
                .collect(),
            asset_deps: vec![],
            bundles: vec![record.clone(), record],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![],
            trailing_bytes: vec![],
        };
        let catalog = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: String::new(),
            minimum_engine: 0,
            required_capabilities: vec![],
            entries: vec![],
            graphics: vec![],
            normalization: None,
            metadata: None,
        };
        let catalog_idx = CatalogIndex::build(&catalog, None).unwrap();
        let opts = PatchOptions {
            optional_features: vec![HIDE_HUD_UID.into()],
            ..PatchOptions::default()
        };

        let mut ws = BundleWorkspace::load(&tx, dir.path(), dir.path(), None, [0u8; 16]).unwrap();
        for (package, asset) in bundle_targets(
            &mapping,
            &catalog,
            &catalog_idx,
            Some(&manifest),
            &vpool,
            &opts,
        ) {
            let vid = vpool.find_id(asset).unwrap();
            let bundle_id = manifest.find_asset_by_vstring_id(vid).unwrap().bundle_id as usize;
            let node = UnityFsNode {
                path: "CAB-hud".into(),
                flags: 4,
                data: sf.serialize(),
            };
            let bundle = UnityFsBundle::new(
                8,
                "5.x.x".into(),
                "0.0.0".into(),
                0x43,
                None,
                0x40,
                131_072,
                vec![node],
            );
            ws.loaded_bundles.insert(
                (package.into(), bundle_id),
                (usize::MAX, PathBuf::from("b.r"), bundle),
            );
        }
        ws.pkg_manifests.insert(
            HUD_ROOT_PACKAGE.into(),
            ManifestOnDisk {
                package_name: HUD_ROOT_PACKAGE.into(),
                bytes_path: PathBuf::from("m.bytes"),
                hash_path: PathBuf::from("m.hash"),
                manifest,
            },
        );

        let out =
            patch_ui_layouts_and_optional_mods(&mut ws, &mapping, &vpool, &catalog_idx, &opts)
                .unwrap();
        // One label in the standalone prefab, one baked into `[Game UI Root].prefab`.
        assert_eq!(out.optional_mod_fields_patched, 2);
    }

    #[test]
    fn test_ui_layout_skips_stale_source_sha_while_optional_mod_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().join("state");
        let tx = TransactionManager::new(dir.path(), &state_dir);
        let asset_path = "Assets/UI/pagePetDuelMain.prefab";

        let vpool = VStringPool::from_strings(vec![Some(asset_path.to_string())], 4);
        let vid = vpool.find_id(asset_path).unwrap();

        let obj_bytes = 21.0f32.to_le_bytes().to_vec();
        let real_sha = sha256_hex(&obj_bytes);
        let stale_sha = "0".repeat(64);

        let sf = SerializedFile {
            version: SERIALIZED_VERSION_22,
            unity_version: "0.0.0".into(),
            target_platform: TARGET_WIN64,
            enable_type_tree: true,
            types: vec![SerializedType {
                class_id: CLASS_MONO_BEHAVIOUR,
                is_stripped: 0,
                script_type_index: 0,
                script_id: Some([0u8; 16]),
                old_type_hash: [0u8; 16],
                nodes: vec![
                    TypeTreeNode::synthetic(0, "MonoBehaviour", "Base", -1, 0),
                    TypeTreeNode::synthetic(1, "float", "m_fontSize", 4, 0),
                ],
                raw_string_buffer: None,
                type_dependencies: Vec::new(),
            }],
            objects: vec![
                SerializedObject {
                    path_id: 100,
                    type_index: 0,
                    data: obj_bytes.clone(),
                },
                SerializedObject {
                    path_id: 200,
                    type_index: 0,
                    data: obj_bytes,
                },
            ],
            trailing_metadata: Vec::new(),
        };
        let sf_bytes = sf.serialize();
        assert!(SerializedFile::parse(&sf_bytes).is_ok());
        let bundle = UnityFsBundle::new(
            8,
            "5.x.x".into(),
            "0.0.0".into(),
            0x43,
            None,
            0x40,
            131_072,
            vec![UnityFsNode {
                path: "CAB-test".into(),
                flags: 4,
                data: sf_bytes,
            }],
        );

        let manifest = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_SCRIPTABLE.into(),
            package_name: "default_package".into(),
            package_version: "3330236".into(),
            package_note: String::new(),
            assets: vec![YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: vid,
                extra: [0; 4],
            }],
            asset_deps: vec![],
            bundles: vec![YooBundleRecord {
                file_size: 0,
                crc32: 0,
                raw_fields: [0; 56],
                pack_file_index: 0,
                pack_offset: 0,
            }],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![],
            trailing_bytes: vec![],
        };

        let make_ws = |b: UnityFsBundle| {
            let mut ws =
                BundleWorkspace::load(&tx, dir.path(), dir.path(), None, [0u8; 16]).unwrap();
            ws.pkg_manifests.insert(
                "default_package".into(),
                ManifestOnDisk {
                    package_name: "default_package".into(),
                    bytes_path: PathBuf::from("m.bytes"),
                    hash_path: PathBuf::from("m.hash"),
                    manifest: manifest.clone(),
                },
            );
            ws.loaded_bundles.insert(
                ("default_package".into(), 0),
                (usize::MAX, PathBuf::from("b.r"), b),
            );
            ws
        };

        let cat = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: String::new(),
            minimum_engine: 0,
            required_capabilities: vec![],
            entries: vec![],
            graphics: vec![],
            normalization: None,
            metadata: None,
        };
        let cat_idx = CatalogIndex::build(&cat, None).unwrap();

        let mapping = PatchMapping {
            schema: 1,
            revision: "test".into(),
            layouts: Default::default(),
            pool_asset: String::new(),
            table_asset: String::new(),
            pool_self_id: 0,
            static_ui_prefixes: vec![],
            packed_csv_assets: vec![],
            ui_layouts: vec![UiLayoutPatch {
                package: "default_package".into(),
                asset: asset_path.into(),
                bindings: vec![],
                objects: vec![
                    UnityObjectPatch {
                        path_id: 100,
                        class_id: CLASS_MONO_BEHAVIOUR,
                        source_sha256: stale_sha.clone(),
                        fields: vec![TypedFieldEdit {
                            path: "m_fontSize".into(),
                            kind: FieldKind::Float,
                            before: serde_json::json!(21.0),
                            after: serde_json::json!(21.0),
                        }],
                    },
                    UnityObjectPatch {
                        path_id: 200,
                        class_id: CLASS_MONO_BEHAVIOUR,
                        source_sha256: real_sha,
                        fields: vec![TypedFieldEdit {
                            path: "m_fontSize".into(),
                            kind: FieldKind::Float,
                            before: serde_json::json!(21.0),
                            after: serde_json::json!(18.0),
                        }],
                    },
                ],
            }],
            optional_mods: vec![OptionalModPatch {
                feature: "hide_hud_uid".into(),
                package: "default_package".into(),
                asset: asset_path.into(),
                scope: Some("current".into()),
                objects: vec![UnityObjectPatch {
                    path_id: 100,
                    class_id: CLASS_MONO_BEHAVIOUR,
                    source_sha256: stale_sha,
                    fields: vec![TypedFieldEdit {
                        path: "m_fontSize".into(),
                        kind: FieldKind::Float,
                        before: serde_json::json!(21.0),
                        after: serde_json::json!(18.0),
                    }],
                }],
            }],
            full_text_camera: None,
            profiles: vec![],
        };

        // 1. Pure UI layout: stale path_id=100 is skipped cleanly while matching path_id=200 applies.
        let mut ws1 = make_ws(bundle.clone());
        let opts_ui = PatchOptions {
            enable_ui_layouts: true,
            ..PatchOptions::default()
        };
        let out =
            patch_ui_layouts_and_optional_mods(&mut ws1, &mapping, &vpool, &cat_idx, &opts_ui)
                .unwrap();
        assert_eq!(out.ui_layout_fields_patched, 1);
        assert_eq!(out.ui_layout_objects_skipped, 1);
        assert_eq!(out.ui_layout_assets_missing, 0);

        // 1b. If an earlier node mismatches checksum for path_id=200 but a later node matches,
        //     path_id=200 must NOT be counted as skipped.
        let mut multi_node_bundle = bundle.clone();
        let mut stale_sf = sf.clone();
        stale_sf.objects[1].data = 99.0f32.to_le_bytes().to_vec();
        multi_node_bundle.nodes.insert(
            0,
            UnityFsNode {
                path: "CAB-stale-first".into(),
                flags: 4,
                data: stale_sf.serialize(),
            },
        );
        let mut ws1b = make_ws(multi_node_bundle);
        let out_multi =
            patch_ui_layouts_and_optional_mods(&mut ws1b, &mapping, &vpool, &cat_idx, &opts_ui)
                .unwrap();
        assert_eq!(out_multi.ui_layout_fields_patched, 1);
        assert_eq!(out_multi.ui_layout_objects_skipped, 1);

        // 1c. A layout object whose path_id disappeared from the bundle is also counted as skipped.
        let mut mapping_missing_pid = mapping.clone();
        mapping_missing_pid.ui_layouts[0]
            .objects
            .push(UnityObjectPatch {
                path_id: 999,
                class_id: CLASS_MONO_BEHAVIOUR,
                source_sha256: "f".repeat(64),
                fields: vec![TypedFieldEdit {
                    path: "m_fontSize".into(),
                    kind: FieldKind::Float,
                    before: serde_json::json!(21.0),
                    after: serde_json::json!(18.0),
                }],
            });
        let mut ws1c = make_ws(bundle.clone());
        let out_missing_pid = patch_ui_layouts_and_optional_mods(
            &mut ws1c,
            &mapping_missing_pid,
            &vpool,
            &cat_idx,
            &opts_ui,
        )
        .unwrap();
        assert_eq!(out_missing_pid.ui_layout_fields_patched, 1);
        assert_eq!(out_missing_pid.ui_layout_objects_skipped, 2);

        // 2. Requested optional mod targeting stale path_id=100 MUST still fail with ChecksumMismatch.
        let mut ws2 = make_ws(bundle);
        let opts_mod = PatchOptions {
            enable_ui_layouts: false,
            optional_features: vec!["hide_hud_uid".into()],
            ..PatchOptions::default()
        };
        let err =
            patch_ui_layouts_and_optional_mods(&mut ws2, &mapping, &vpool, &cat_idx, &opts_mod)
                .unwrap_err();
        assert!(matches!(err, PatchError::ChecksumMismatch { .. }));
    }
}
