use ap_core::catalog::{default_state_dir, CatalogIndex, PatchMapping};
use ap_core::channel::load_data_pack_file;
use ap_core::codec::{mmap_decrypt, GameKeys};
use ap_core::engine::{bundle_targets, BuildDrift, PatchEngine, PatchOptions};
use ap_core::error::{PatchError, Result};
use ap_core::hash::sha256_hex;
use ap_core::health::{diff_manifest_sizes, HealthCheckOptions, OverallHealth};
use ap_core::hotfix::KiboHudOptions;
use ap_core::mmap_table::{parse_lrgb_table_header, parse_table_directory};
use ap_core::serialized::{map_typetree_fields, FieldLookup, SerializedFile};
use ap_core::unityfs::UnityFsBundle;
use ap_core::vstring::VStringPool;
use ap_core::yooasset::{
    discover_package_manifests, locate_archive_file_named, ManifestOnDisk, YooManifest,
    PIPELINE_SCRIPTABLE,
};
use clap::Subcommand;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Subcommand)]
pub enum InspectCommand {
    /// Inspect UnityFS bundle objects and TypeTree fields by asset path or bundle file
    Bundle {
        /// Game root directory (required when resolving --asset or decrypting UnityCN bundles)
        #[arg(long)]
        game_dir: Option<PathBuf>,
        /// Data pack zip containing mapping.json profiles (required when resolving --game-dir keys)
        #[arg(long)]
        zip: Option<PathBuf>,
        /// YooAsset package name to search when resolving --asset
        #[arg(long, default_value = "default_package")]
        package: String,
        /// Logical Unity asset path (e.g. Assets/...) resolved via VString pool + YooAsset manifest
        #[arg(long)]
        asset: Option<String>,
        /// Direct path to an unpacked UnityFS bundle file on disk
        #[arg(long)]
        bundle_file: Option<PathBuf>,
        /// Filter to a single SerializedObject path_id
        #[arg(long)]
        path_id: Option<i64>,
        /// Include TypeTree node definitions and mapped field spans for matched objects
        #[arg(long)]
        typetree: bool,
    },
    /// Dump LRGB1001 table headers from table_data.bytes (live encrypted install or decrypted file)
    Lrgb {
        /// Game root directory (resolves and decrypts table_data.bytes using mapping.json)
        #[arg(long)]
        game_dir: Option<PathBuf>,
        /// Data pack zip containing mapping.json (used with --game-dir)
        #[arg(long)]
        zip: Option<PathBuf>,
        /// Direct path to an already-decrypted table_data.bytes file
        #[arg(long)]
        file: Option<PathBuf>,
        /// Filter by scope: "base" or a locale name such as "jp"
        #[arg(long)]
        locale: Option<String>,
        /// Filter tables whose name contains this substring (case-insensitive)
        #[arg(long)]
        table: Option<String>,
    },
    /// Diff launcher manifest.json file sizes against a game directory
    ManifestDiff {
        #[arg(long)]
        game_dir: PathBuf,
        /// Path to manifest.json (defaults to <game-dir>/manifest.json)
        #[arg(long)]
        manifest: Option<PathBuf>,
        /// Ignore manifest entries that are not present on disk (useful for partial staged fixtures)
        #[arg(long)]
        only_present: bool,
        /// Exit non-zero if any size mismatch (or missing file when not --only-present) is found
        #[arg(long)]
        fail_on_diff: bool,
    },
    /// Run a read-only installation health check (launcher manifest.json, YooAsset packages, TempFiles, receipt & backups)
    Health {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Also CRC-verify untouched StreamingAssets archives (slower on full 40GB installs)
        #[arg(long)]
        verify_shipped: bool,
        /// Exit non-zero if any health issue or drift is detected
        #[arg(long)]
        fail_on_issues: bool,
    },
    /// Resolve the minimal set of game-relative files needed to stage an isolated verification fixture
    Targets {
        #[arg(long)]
        game_dir: PathBuf,
        #[arg(long)]
        zip: PathBuf,
        #[arg(long = "mod")]
        mods: Vec<String>,
        #[arg(long)]
        no_ui_layouts: bool,
        #[arg(long)]
        no_graphics: bool,
        /// Include the camera prefab archive that apply hooks for the Kibo HUD mods
        #[arg(long)]
        kibo_hud: bool,
        /// Include the camera prefab archive that apply hooks for --full-text
        #[arg(long, conflicts_with = "kibo_hud")]
        full_text: bool,
    },
}

pub fn run_inspect(cmd: InspectCommand, json: bool) -> Result<()> {
    match cmd {
        InspectCommand::Bundle {
            game_dir,
            zip,
            package,
            asset,
            bundle_file,
            path_id,
            typetree,
        } => run_inspect_bundle(
            game_dir.as_deref(),
            zip.as_deref(),
            &package,
            asset.as_deref(),
            bundle_file.as_deref(),
            path_id,
            typetree,
            json,
        ),
        InspectCommand::Lrgb {
            game_dir,
            zip,
            file,
            locale,
            table,
        } => run_inspect_lrgb(
            game_dir.as_deref(),
            zip.as_deref(),
            file.as_deref(),
            locale.as_deref(),
            table.as_deref(),
            json,
        ),
        InspectCommand::ManifestDiff {
            game_dir,
            manifest,
            only_present,
            fail_on_diff,
        } => run_manifest_diff(
            &game_dir,
            manifest.as_deref(),
            only_present,
            fail_on_diff,
            json,
        ),
        InspectCommand::Health {
            game_dir,
            state_dir,
            verify_shipped,
            fail_on_issues,
        } => run_inspect_health(
            &game_dir,
            state_dir.as_deref(),
            verify_shipped,
            fail_on_issues,
            json,
        ),
        InspectCommand::Targets {
            game_dir,
            zip,
            mods,
            no_ui_layouts,
            no_graphics,
            kibo_hud,
            full_text,
        } => {
            let opts = PatchOptions {
                enable_ui_layouts: !no_ui_layouts,
                enable_graphics: !no_graphics,
                enable_full_text: full_text,
                optional_features: mods,
                // Every Kibo HUD mod needs the same archive, so any one of them selects it.
                kibo_hud: KiboHudOptions {
                    hud_range: kibo_hud,
                    ..KiboHudOptions::default()
                },
                ..PatchOptions::default()
            };
            run_inspect_targets(&game_dir, &zip, &opts, json)
        }
    }
}

/// Load every manifest of `package`, newest first, failing on any corrupt one instead of
/// falling back to an older manifest (same policy as the patch engine). Empty when the package
/// has no manifests.
fn load_verified_manifests(data_dir: &Path, package: &str) -> Result<Vec<ManifestOnDisk>> {
    let discovery = discover_package_manifests(data_dir, package)?;
    if let Some(err) = discovery.errors.first() {
        return Err(PatchError::Format(format!(
            "package '{package}' has corrupt/unreadable manifest '{}': {}",
            err.bytes_path.display(),
            err.error
        )));
    }
    Ok(discovery.manifests)
}

/// Load the newest manifest of `package`, failing if any manifest is corrupt or none exist.
fn load_primary_verified_manifest(data_dir: &Path, package: &str) -> Result<ManifestOnDisk> {
    load_verified_manifests(data_dir, package)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            PatchError::MissingContent(format!("no manifest found for package '{package}'"))
        })
}

/// Whether bundles are slices of a shared pack archive rather than standalone archives.
fn has_packed_bundles(manifest: &YooManifest) -> bool {
    manifest.pipeline == PIPELINE_SCRIPTABLE && !manifest.pack_files.is_empty()
}

/// Locate the archive on disk that contains `bundle_id`.
fn locate_manifest_bundle_archive(
    data_dir: &Path,
    package: &ManifestOnDisk,
    bundle_id: u32,
) -> Result<PathBuf> {
    let manifest = &package.manifest;
    let bundle = &manifest.bundles[bundle_id as usize];
    let (size, crc32) = if has_packed_bundles(manifest) {
        let pack_file = &manifest.pack_files[bundle.pack_file_index as usize];
        (pack_file.size, pack_file.crc32)
    } else {
        (bundle.file_size, bundle.crc32)
    };
    locate_archive_file_named(
        data_dir,
        &package.package_name,
        manifest
            .expected_archive_filename_for_bundle(bundle_id as usize)
            .as_deref(),
        size,
        crc32,
    )
}

/// Locate, decrypt, and parse the VString pool, returning its archive path alongside it.
fn load_vstring_pool(
    data_dir: &Path,
    raw_base: &ManifestOnDisk,
    pool_self_id: u32,
    keys: &GameKeys,
) -> Result<(PathBuf, VStringPool)> {
    let entry = raw_base
        .manifest
        .find_asset_by_vstring_id(pool_self_id)
        .ok_or_else(|| {
            PatchError::MissingContent(format!(
                "pool_self_id={pool_self_id} not found in raw_base_package"
            ))
        })?;
    let path = locate_manifest_bundle_archive(data_dir, raw_base, entry.bundle_id)?;
    let (plain, _) = mmap_decrypt(&fs::read(&path)?, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;
    Ok((path, VStringPool::parse(&plain)?))
}

/// Locate the `table_data.bytes` archive, preferring `raw_streaming_package` when it lists it.
fn resolve_table_data_archive(
    data_dir: &Path,
    raw_streaming: Option<&ManifestOnDisk>,
    raw_base: &ManifestOnDisk,
    vpool: &VStringPool,
    table_asset: &str,
) -> Result<PathBuf> {
    let table_vid = vpool.find_id(table_asset).ok_or_else(|| {
        PatchError::MissingContent(format!(
            "table_asset '{table_asset}' not found in VString pool"
        ))
    })?;
    let (package, entry) = raw_streaming
        .into_iter()
        .chain([raw_base])
        .find_map(|m| Some((m, m.manifest.find_asset_by_vstring_id(table_vid)?)))
        .ok_or_else(|| {
            PatchError::MissingContent("table_data.bytes not found in raw manifests".into())
        })?;
    locate_manifest_bundle_archive(data_dir, package, entry.bundle_id)
}

/// Locate and decrypt `table_data.bytes` from an install.
fn load_table_data(
    data_dir: &Path,
    raw_base: &ManifestOnDisk,
    vpool: &VStringPool,
    table_asset: &str,
    keys: &GameKeys,
) -> Result<Vec<u8>> {
    let streaming = load_verified_manifests(data_dir, "raw_streaming_package")?;
    let path =
        resolve_table_data_archive(data_dir, streaming.first(), raw_base, vpool, table_asset)?;
    let (plain, _) = mmap_decrypt(&fs::read(&path)?, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;
    Ok(plain)
}

struct InstallContext {
    keys: GameKeys,
    vpool: VStringPool,
    mapping: PatchMapping,
    raw_base: ManifestOnDisk,
}

fn load_keys_and_vpool(game_dir: &Path, zip_path: &Path) -> Result<InstallContext> {
    let pack = load_data_pack_file(zip_path, None)?;
    let engine = PatchEngine::new(game_dir, default_state_dir(game_dir));
    let keys = engine.extract_keys(&pack.mapping)?;
    let data_dir = engine.data_dir();
    let raw_base = load_primary_verified_manifest(&data_dir, "raw_base_package")?;
    let (_, vpool) = load_vstring_pool(&data_dir, &raw_base, pack.mapping.pool_self_id, &keys)?;
    Ok(InstallContext {
        keys,
        vpool,
        mapping: pack.mapping,
        raw_base,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_inspect_bundle(
    game_dir: Option<&Path>,
    zip_path: Option<&Path>,
    package: &str,
    asset: Option<&str>,
    bundle_file: Option<&Path>,
    path_id_filter: Option<i64>,
    include_typetree: bool,
    json: bool,
) -> Result<()> {
    let (source_label, bundle) = if let Some(path) = bundle_file {
        let raw = fs::read(path)?;
        let key = match (game_dir, zip_path) {
            (Some(g), Some(z)) => {
                let pack = load_data_pack_file(z, None)?;
                let engine = PatchEngine::new(g, default_state_dir(g));
                Some(engine.extract_keys(&pack.mapping)?.bundle_aes128_key)
            }
            _ => None,
        };
        let bundle = UnityFsBundle::parse(&raw, key.as_ref())?;
        (path.display().to_string(), bundle)
    } else {
        let g = game_dir.ok_or_else(|| {
            PatchError::Settings("provide either --bundle-file or both --game-dir and --zip".into())
        })?;
        let z = zip_path.ok_or_else(|| {
            PatchError::Settings(
                "--zip is required when inspecting an asset from --game-dir".into(),
            )
        })?;
        let asset_path = asset.ok_or_else(|| {
            PatchError::Settings("provide --asset <Assets/...> or --bundle-file <path>".into())
        })?;
        let InstallContext { keys, vpool, .. } = load_keys_and_vpool(g, z)?;
        let data_dir = g.join("AzurPromiliaJP_Data");
        let manifest = load_primary_verified_manifest(&data_dir, package)?;
        let vid = vpool.find_id(asset_path).ok_or_else(|| {
            PatchError::MissingContent(format!("asset '{asset_path}' not in VString pool"))
        })?;
        let entry = manifest
            .manifest
            .find_asset_by_vstring_id(vid)
            .ok_or_else(|| {
                PatchError::MissingContent(format!(
                    "asset '{asset_path}' (vid={vid}) not found in '{package}'"
                ))
            })?;
        let brec = &manifest.manifest.bundles[entry.bundle_id as usize];
        let path = locate_manifest_bundle_archive(&data_dir, &manifest, entry.bundle_id)?;
        let archive = fs::read(&path)?;
        let slice = if has_packed_bundles(&manifest.manifest) {
            let off = brec.pack_offset as usize;
            let sz = brec.file_size as usize;
            if off + sz > archive.len() {
                return Err(PatchError::Format(
                    "packed bundle slice out of bounds".into(),
                ));
            }
            archive[off..off + sz].to_vec()
        } else {
            archive
        };
        let bundle = UnityFsBundle::parse(&slice, Some(&keys.bundle_aes128_key))?;
        (
            format!("{package}:{asset_path} (bundle_id={})", entry.bundle_id),
            bundle,
        )
    };

    let mut nodes_json = Vec::new();
    for node in &bundle.nodes {
        let Ok(sf) = SerializedFile::parse(&node.data) else {
            nodes_json.push(serde_json::json!({
                "node": node.path,
                "kind": "raw",
                "byte_size": node.data.len(),
            }));
            continue;
        };

        let mut objects_json = Vec::new();
        for obj in &sf.objects {
            if let Some(target_pid) = path_id_filter {
                if obj.path_id != target_pid {
                    continue;
                }
            }
            let ty = sf.object_type(obj);
            let class_id = ty.map(|t| t.class_id).unwrap_or(-1);
            let node_count = ty.map(|t| t.nodes.len()).unwrap_or(0);
            let mut obj_entry = serde_json::json!({
                "path_id": obj.path_id,
                "class_id": class_id,
                "type_index": obj.type_index,
                "byte_size": obj.data.len(),
                "sha256": sha256_hex(&obj.data),
                "typetree_nodes": node_count,
            });

            if include_typetree || path_id_filter.is_some() {
                if let Some(ty) = ty {
                    let tt_nodes: Vec<_> = ty
                        .nodes
                        .iter()
                        .map(|n| {
                            serde_json::json!({
                                "level": n.level,
                                "type": n.type_name,
                                "name": n.name,
                                "byte_size": n.byte_size,
                                "meta_flag": format!("0x{:x}", n.meta_flag),
                            })
                        })
                        .collect();
                    let mut fields_out = Vec::new();
                    if let Ok(spans) = map_typetree_fields(&ty.nodes, &obj.data) {
                        let mut sorted: Vec<_> = spans.into_iter().collect();
                        sorted.sort_by(|a, b| a.0.cmp(&b.0));
                        for (path, lookup) in sorted {
                            match lookup {
                                FieldLookup::Unique(span) => fields_out.push(serde_json::json!({
                                    "path": path,
                                    "type": span.type_name,
                                    "offset": span.offset,
                                    "size": span.size,
                                    "ambiguous": false,
                                })),
                                FieldLookup::Ambiguous => fields_out.push(serde_json::json!({
                                    "path": path,
                                    "ambiguous": true,
                                })),
                            }
                        }
                    }
                    obj_entry["typetree"] = serde_json::json!(tt_nodes);
                    obj_entry["fields"] = serde_json::json!(fields_out);
                }
            }
            objects_json.push(obj_entry);
        }

        nodes_json.push(serde_json::json!({
            "node": node.path,
            "kind": "serialized",
            "unity_version": sf.unity_version,
            "type_count": sf.types.len(),
            "object_count": sf.objects.len(),
            "objects": objects_json,
        }));
    }

    let report = serde_json::json!({
        "source": source_label,
        "node_count": bundle.nodes.len(),
        "nodes": nodes_json,
    });

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Bundle: {source_label} ({} node(s))", bundle.nodes.len());
        for node in report["nodes"].as_array().unwrap() {
            let name = node["node"].as_str().unwrap_or("");
            if node["kind"] == "raw" {
                println!("  [raw] {name} ({} bytes)", node["byte_size"]);
                continue;
            }
            let objs = node["objects"].as_array().unwrap();
            println!(
                "  [serialized] {name} (unity={}, {} types, {} objects, {} matched)",
                node["unity_version"].as_str().unwrap_or(""),
                node["type_count"],
                node["object_count"],
                objs.len()
            );
            for obj in objs {
                println!(
                    "    path_id={} class={} bytes={} tt_nodes={} sha256={}",
                    obj["path_id"],
                    obj["class_id"],
                    obj["byte_size"],
                    obj["typetree_nodes"],
                    obj["sha256"].as_str().unwrap_or("")
                );
                if let Some(fields) = obj.get("fields").and_then(|v| v.as_array()) {
                    for f in fields {
                        if f["ambiguous"].as_bool().unwrap_or(false) {
                            println!(
                                "      field {} [AMBIGUOUS]",
                                f["path"].as_str().unwrap_or("")
                            );
                        } else {
                            println!(
                                "      field {}: {} @ +{} ({} B)",
                                f["path"].as_str().unwrap_or(""),
                                f["type"].as_str().unwrap_or(""),
                                f["offset"],
                                f["size"]
                            );
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn run_inspect_lrgb(
    game_dir: Option<&Path>,
    zip_path: Option<&Path>,
    file: Option<&Path>,
    locale_filter: Option<&str>,
    table_filter: Option<&str>,
    json: bool,
) -> Result<()> {
    let table_plain = if let Some(path) = file {
        fs::read(path)?
    } else {
        let g = game_dir.ok_or_else(|| {
            PatchError::Settings(
                "provide either --file <decrypted_table_data> or --game-dir + --zip".into(),
            )
        })?;
        let z = zip_path.ok_or_else(|| {
            PatchError::Settings(
                "--zip is required when decrypting table_data.bytes from --game-dir".into(),
            )
        })?;
        let ctx = load_keys_and_vpool(g, z)?;
        load_table_data(
            &g.join("AzurPromiliaJP_Data"),
            &ctx.raw_base,
            &ctx.vpool,
            &ctx.mapping.table_asset,
            &ctx.keys,
        )?
    };

    let dir = parse_table_directory(&table_plain)?;
    let filter_lower = table_filter.map(str::to_ascii_lowercase);
    let matches_name = |name: &str| match &filter_lower {
        Some(needle) => name.to_ascii_lowercase().contains(needle),
        None => true,
    };

    let mut tables = Vec::new();
    let include_base = locale_filter
        .map(|l| l.eq_ignore_ascii_case("base"))
        .unwrap_or(true);
    if include_base {
        for (name, &off) in &dir.base_tables {
            if !matches_name(name) {
                continue;
            }
            match parse_lrgb_table_header(&table_plain, off) {
                Ok(hdr) => tables.push(serde_json::json!({
                    "scope": "base",
                    "name": name,
                    "header": hdr,
                })),
                Err(e) => tables.push(serde_json::json!({
                    "scope": "base",
                    "name": name,
                    "offset": off,
                    "error": e.to_string(),
                })),
            }
        }
    }

    for (loc, map) in &dir.locales {
        if let Some(lf) = locale_filter {
            if !loc.eq_ignore_ascii_case(lf) {
                continue;
            }
        }
        for (name, &off) in map {
            if !matches_name(name) {
                continue;
            }
            match parse_lrgb_table_header(&table_plain, off) {
                Ok(hdr) => tables.push(serde_json::json!({
                    "scope": loc,
                    "name": name,
                    "header": hdr,
                })),
                Err(e) => tables.push(serde_json::json!({
                    "scope": loc,
                    "name": name,
                    "offset": off,
                    "error": e.to_string(),
                })),
            }
        }
    }

    let report = serde_json::json!({
        "base_table_count": dir.base_tables.len(),
        "locales": dir.locales.keys().cloned().collect::<Vec<_>>(),
        "matched_count": tables.len(),
        "tables": tables,
    });

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "TableDirectory: {} base tables, locales={:?}, matched={}",
            dir.base_tables.len(),
            dir.locales.keys().collect::<Vec<_>>(),
            report["matched_count"]
        );
        for item in report["tables"].as_array().unwrap() {
            let scope = item["scope"].as_str().unwrap_or("");
            let name = item["name"].as_str().unwrap_or("");
            if let Some(err) = item.get("error").and_then(|v| v.as_str()) {
                println!("  [{scope}] {name}: ERROR {err}");
                continue;
            }
            let h = &item["header"];
            println!(
                "  [{scope}] {name} @ 0x{:x}: cols={} rows={} size={}B stride={} labels={:?} types={:?}",
                h["offset"].as_u64().unwrap_or(0),
                h["col_count"],
                h["row_count"],
                h["table_size"],
                h["key_stride"],
                h["column_labels"],
                h["column_types"]
            );
        }
    }
    Ok(())
}

fn run_manifest_diff(
    game_dir: &Path,
    manifest: Option<&Path>,
    only_present: bool,
    fail_on_diff: bool,
    json: bool,
) -> Result<()> {
    let manifest_path = manifest
        .map(Path::to_path_buf)
        .unwrap_or_else(|| game_dir.join("manifest.json"));
    let report = diff_manifest_sizes(game_dir, &manifest_path, only_present)?;

    if json {
        let mut payload = serde_json::json!({
            "manifest": report.manifest_path,
            "total_entries": report.total_entries,
            "checked": report.checked,
            "matched": report.matched,
            "mismatched": report.mismatched.iter().map(|m| serde_json::json!({
                "path": m.path,
                "expected_size": m.expected_size,
                "actual_size": m.actual_size,
                "delta": m.actual_size as i128 - m.expected_size as i128,
            })).collect::<Vec<_>>(),
            "missing": report.missing,
        });
        if !report.unreadable.is_empty() {
            payload["unreadable"] = serde_json::json!(report.unreadable);
        }
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        println!(
            "Manifest: {} ({} entries, {} checked, {} matched, {} mismatched, {} missing, {} unreadable)",
            report.manifest_path.display(),
            report.total_entries,
            report.checked,
            report.matched,
            report.mismatched.len(),
            report.missing.len(),
            report.unreadable.len()
        );
        for m in &report.mismatched {
            println!(
                "  MISMATCH {}: expected {} B, actual {} B (delta {:+})",
                m.path,
                m.expected_size,
                m.actual_size,
                m.actual_size as i128 - m.expected_size as i128
            );
        }
        for path in &report.missing {
            println!("  MISSING  {path}");
        }
        for u in &report.unreadable {
            println!("  UNREAD   {}: {}", u.path, u.error);
        }
    }

    if fail_on_diff
        && (!report.mismatched.is_empty()
            || !report.missing.is_empty()
            || !report.unreadable.is_empty())
    {
        return Err(PatchError::Format(format!(
            "manifest size diff failed: {} mismatched, {} missing, {} unreadable",
            report.mismatched.len(),
            report.missing.len(),
            report.unreadable.len()
        )));
    }
    Ok(())
}

fn run_inspect_health(
    game_dir: &Path,
    state_dir: Option<&Path>,
    verify_shipped: bool,
    fail_on_issues: bool,
    json: bool,
) -> Result<()> {
    let st = state_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| default_state_dir(game_dir));
    let engine = PatchEngine::new(game_dir, &st);
    let report = engine.inspect_health(HealthCheckOptions {
        verify_shipped_crc: verify_shipped,
    })?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Game root:       {}", report.game_root.display());
        println!("Overall health:  {:?}", report.overall);
        println!("Valid layout:    {}", report.valid_game_layout);
        if let Some(sha) = &report.assembly_sha256 {
            println!("GameAssembly:    {}...", &sha[..16.min(sha.len())]);
        }
        println!("Interrupted tx:  {}", report.interrupted_transaction);
        println!("Repair journal:  {}", report.repair_journal_present);
        match &report.build_drift {
            BuildDrift::Stock => println!("Build drift:     stock (unpatched)"),
            BuildDrift::Aligned => println!("Build drift:     aligned with receipt"),
            BuildDrift::GameUpdated { .. } => {
                let summary = report.build_drift.change_summary().unwrap_or_default();
                println!("Build drift:     GAME UPDATED ({summary})");
            }
            BuildDrift::Unknown { reason } => {
                println!("Build drift:     unknown ({reason})");
            }
        }

        if let Some(md) = &report.manifest_diff {
            println!(
                "manifest.json:   {}/{} matched ({} mismatched, {} missing, {} unreadable)",
                md.matched,
                md.total_entries,
                md.mismatched.len(),
                md.missing.len(),
                md.unreadable.len()
            );
        } else if let Some(err) = &report.manifest_diff_error {
            println!("manifest.json:   ERROR ({err})");
        }

        if let Some(rec) = &report.receipt {
            println!(
                "Receipt:         {} [{}] rev={} ({} files: {} patched, {} original, {} missing-cache, {} missing-shipped, {} external, {} backup-err)",
                rec.source,
                rec.language,
                rec.data_revision,
                rec.total_files,
                rec.matched_patched,
                rec.matched_original,
                rec.missing_cache_files,
                rec.missing_shipped_files,
                rec.modified_externally,
                rec.backup_errors
            );
        }

        for pkg in &report.packages {
            println!(
                "Package {:24} v={} archives={} (ok={} patched={} cache_checked={} issues={} temp_parts={})",
                pkg.package,
                pkg.active_version.as_deref().unwrap_or("none"),
                pkg.total_archives,
                pkg.ok_archives,
                pkg.patched_healthy_archives,
                pkg.cache_overrides_checked,
                pkg.issues.len(),
                pkg.temp_part_files.len()
            );
            for err in &pkg.manifest_errors {
                println!("  MANIFEST ERR: {err}");
            }
            for issue in &pkg.issues {
                let target = issue
                    .relative_path
                    .as_deref()
                    .or(issue.expected_filename.as_deref())
                    .unwrap_or("<unknown>");
                let heal_tag = if issue.healable_from_backups {
                    format!(" [HEALABLE: {} dirty slice(s)]", issue.dirty_bundle_count)
                } else if issue.dirty_bundle_count > 0 {
                    format!(
                        " [UNHEALABLE: {}/{} slices missing donors]",
                        issue.missing_donor_count, issue.dirty_bundle_count
                    )
                } else {
                    String::new()
                };
                println!("  {:?}: {target}{heal_tag}", issue.kind);
                if let Some(detail) = &issue.detail {
                    println!("    {detail}");
                }
            }
        }
    }

    if fail_on_issues
        && !matches!(
            report.overall,
            OverallHealth::HealthyStock | OverallHealth::HealthyPatched
        )
    {
        return Err(PatchError::Recovery(format!(
            "installation health check reported {:?} ({} archive issue(s), {} healable)",
            report.overall,
            report.total_archive_issues(),
            report.total_healable_archives()
        )));
    }
    Ok(())
}

fn rel_posix(root: &Path, full: &Path) -> Result<String> {
    let rel = full.strip_prefix(root).map_err(|_| {
        PatchError::Format(format!(
            "path '{}' is outside game root '{}'",
            full.display(),
            root.display()
        ))
    })?;
    Ok(rel.to_string_lossy().replace('\\', "/"))
}

/// Load the active manifest of each package used by a fixture, adding every manifest file on
/// disk to `files`. Packages without manifests are skipped; corrupt manifests are errors.
fn collect_package_manifests(
    game_dir: &Path,
    data_dir: &Path,
    files: &mut BTreeSet<String>,
) -> Result<HashMap<String, ManifestOnDisk>> {
    let mut manifests = HashMap::new();
    for pkg in [
        "raw_base_package",
        "raw_streaming_package",
        "default_package",
        "static_package",
    ] {
        let found = load_verified_manifests(data_dir, pkg)?;
        for m in &found {
            files.insert(rel_posix(game_dir, &m.bytes_path)?);
            files.insert(rel_posix(game_dir, &m.hash_path)?);
        }
        if let Some(active) = found.into_iter().next() {
            manifests.insert(pkg.to_string(), active);
        }
    }
    Ok(manifests)
}

fn run_inspect_targets(
    game_dir: &Path,
    zip_path: &Path,
    opts: &PatchOptions,
    json: bool,
) -> Result<()> {
    let pack = load_data_pack_file(zip_path, None)?;
    let catalog_idx = CatalogIndex::build(&pack.catalog, None)?;
    let engine = PatchEngine::new(game_dir, default_state_dir(game_dir));
    let keys = engine.extract_keys(&pack.mapping)?;
    let data_dir = engine.data_dir();

    let mut files: BTreeSet<String> = BTreeSet::new();
    for rel in [
        "GameAssembly.dll",
        "manifest.json",
        "AzurPromiliaJP_Data/app.info",
        "AzurPromiliaJP_Data/boot.config",
        "AzurPromiliaJP_Data/resources.assets",
        "AzurPromiliaJP_Data/il2cpp_data/Metadata/global-metadata.dat",
    ] {
        if game_dir.join(rel).is_file() {
            files.insert(rel.to_string());
        }
    }

    let manifests = collect_package_manifests(game_dir, &data_dir, &mut files)?;
    let raw_base = manifests
        .get("raw_base_package")
        .ok_or_else(|| PatchError::MissingContent("missing raw_base_package manifest".into()))?;
    let (pool_path, vpool) =
        load_vstring_pool(&data_dir, raw_base, pack.mapping.pool_self_id, &keys)?;
    files.insert(rel_posix(game_dir, &pool_path)?);

    let table_path = resolve_table_data_archive(
        &data_dir,
        manifests.get("raw_streaming_package"),
        raw_base,
        &vpool,
        &pack.mapping.table_asset,
    )?;
    files.insert(rel_posix(game_dir, &table_path)?);

    let mut add_asset = |pkg: &str, asset: &str| -> Result<()> {
        let Some(m) = manifests.get(pkg) else {
            return Ok(());
        };
        let Some(vid) = vpool.find_id(asset) else {
            return Ok(());
        };
        let Some(entry) = m.manifest.find_asset_by_vstring_id(vid) else {
            return Ok(());
        };
        let path = locate_manifest_bundle_archive(&data_dir, m, entry.bundle_id)?;
        files.insert(rel_posix(game_dir, &path)?);
        Ok(())
    };

    for (package, asset) in bundle_targets(
        &pack.mapping,
        &pack.catalog,
        &catalog_idx,
        manifests.get("default_package").map(|m| &m.manifest),
        &vpool,
        opts,
    ) {
        add_asset(package, asset)?;
    }

    let list: Vec<String> = files.into_iter().collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "file_count": list.len(),
                "files": list,
            }))?
        );
    } else {
        println!("Resolved {} fixture file(s):", list.len());
        for f in &list {
            println!("  {f}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ap_core::codec::mmap_encrypt_with_key_table;
    use ap_core::hash::{crc32, md5_hex};
    use ap_core::yooasset::{YooAssetEntry, YooBundleRecord, PIPELINE_RAW, YOOASSET_VERSION};

    const TABLE_ASSET: &str = "Assets/table_data.bytes";
    const KEYS: GameKeys = GameKeys {
        mmap_aes_key: [1; 32],
        mmap_aes_iv: [2; 16],
        bundle_aes128_key: [3; 16],
        prefs_xor_key: [4; 16],
    };

    /// Ship a raw package whose only bundle is `body`, listed as asset id 0 (`TABLE_ASSET`).
    /// Returns the decrypted archive contents.
    fn write_raw_package(data_dir: &Path, package: &str, version: &str, body: &[u8]) -> Vec<u8> {
        let mut plain = vec![0u8; 0x1018];
        plain[..4].copy_from_slice(&1u32.to_le_bytes());
        plain[4..8].copy_from_slice(&0x1010u32.to_le_bytes());
        plain.extend_from_slice(body);
        let archive =
            mmap_encrypt_with_key_table(&plain, &[7; 4096], &KEYS.mmap_aes_key, &KEYS.mmap_aes_iv)
                .unwrap();
        let (plain, _) = mmap_decrypt(&archive, &KEYS.mmap_aes_key, &KEYS.mmap_aes_iv).unwrap();

        let dir = data_dir.join("StreamingAssets/.res").join(package);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{version}.r")), &archive).unwrap();
        let manifest = YooManifest {
            version: YOOASSET_VERSION.into(),
            header_flags: [0; 11],
            pipeline: PIPELINE_RAW.into(),
            package_name: package.into(),
            package_version: version.into(),
            package_note: String::new(),
            assets: vec![YooAssetEntry {
                bundle_id: 0,
                path_vstring_id: 0,
                extra: [0; 4],
            }],
            asset_deps: vec![],
            bundles: vec![YooBundleRecord {
                file_size: archive.len() as u64,
                crc32: crc32(&archive),
                raw_fields: [0; 56],
                pack_file_index: 0,
                pack_offset: 0,
            }],
            bundle_deps: vec![],
            extra_records: vec![],
            pack_files: vec![],
            trailing_bytes: vec![],
        };
        let bytes = manifest.serialize().unwrap();
        fs::write(dir.join(format!("{version}.bytes")), &bytes).unwrap();
        fs::write(dir.join(format!("{version}.hash")), md5_hex(&bytes)).unwrap();
        plain
    }

    fn corrupt_manifest(data_dir: &Path, package: &str, version: &str) {
        let path = data_dir
            .join("StreamingAssets/.res")
            .join(package)
            .join(format!("{version}.bytes"));
        fs::write(path, b"corrupt").unwrap();
    }

    fn assert_corrupt_streaming_error(err: PatchError) {
        let msg = err.to_string();
        assert!(
            msg.contains("raw_streaming_package") && msg.contains("AP-CHECKSUM"),
            "{msg}"
        );
    }

    #[test]
    fn test_targets_rejects_kibo_hud_with_full_text() {
        #[derive(clap::Parser)]
        struct TestCli {
            #[command(subcommand)]
            cmd: InspectCommand,
        }
        let parse = |flags: &[&str]| {
            let base = ["inspect", "targets", "--game-dir", "g", "--zip", "z"];
            <TestCli as clap::Parser>::try_parse_from(base.iter().chain(flags)).map(|cli| match cli
                .cmd
            {
                InspectCommand::Targets {
                    kibo_hud,
                    full_text,
                    ..
                } => (kibo_hud, full_text),
                _ => panic!("not parsed as targets"),
            })
        };

        assert_eq!(parse(&[]).unwrap(), (false, false));
        assert_eq!(parse(&["--kibo-hud"]).unwrap(), (true, false));
        assert_eq!(parse(&["--full-text"]).unwrap(), (false, true));
        let err = parse(&["--kibo-hud", "--full-text"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn test_table_data_falls_back_to_raw_base_only_without_streaming_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();
        let base_plain = write_raw_package(data_dir, "raw_base_package", "1", b"base");
        let raw_base = load_primary_verified_manifest(data_dir, "raw_base_package").unwrap();
        let vpool = VStringPool::from_strings(vec![Some(TABLE_ASSET.into())], 1);
        let load = || load_table_data(data_dir, &raw_base, &vpool, TABLE_ASSET, &KEYS);

        assert_eq!(load().unwrap(), base_plain);

        let streaming_plain = write_raw_package(data_dir, "raw_streaming_package", "1", b"stream");
        assert_eq!(load().unwrap(), streaming_plain);

        // A corrupt manifest must surface even when an older valid one is available.
        write_raw_package(data_dir, "raw_streaming_package", "2", b"stream v2");
        corrupt_manifest(data_dir, "raw_streaming_package", "2");
        assert_corrupt_streaming_error(load().unwrap_err());

        corrupt_manifest(data_dir, "raw_streaming_package", "1");
        assert_corrupt_streaming_error(load().unwrap_err());
    }

    #[test]
    fn test_collect_package_manifests_skips_absent_and_rejects_corrupt_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("AzurPromiliaJP_Data");
        write_raw_package(&data_dir, "raw_base_package", "1", b"base");

        let mut files = BTreeSet::new();
        let manifests = collect_package_manifests(tmp.path(), &data_dir, &mut files).unwrap();
        assert_eq!(
            manifests.keys().collect::<Vec<_>>(),
            vec!["raw_base_package"]
        );
        let dir = "AzurPromiliaJP_Data/StreamingAssets/.res/raw_base_package";
        assert_eq!(
            files.into_iter().collect::<Vec<_>>(),
            vec![format!("{dir}/1.bytes"), format!("{dir}/1.hash")]
        );

        write_raw_package(&data_dir, "raw_streaming_package", "1", b"stream");
        corrupt_manifest(&data_dir, "raw_streaming_package", "1");
        assert_corrupt_streaming_error(
            collect_package_manifests(tmp.path(), &data_dir, &mut BTreeSet::new()).unwrap_err(),
        );
    }

    #[test]
    fn test_diff_manifest_sizes_handles_string_and_int_sizes_and_only_present() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("AzurPromiliaJP_Data");
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(data_dir.join("boot.config"), b"12345").unwrap();
        fs::write(data_dir.join("resources.assets"), b"1234567").unwrap();

        let manifest_path = tmp.path().join("manifest.json");
        fs::write(
            &manifest_path,
            serde_json::json!({
                "name": "AZUPRO_JP",
                "files": [
                    { "path": "/AzurPromiliaJP_Data/boot.config", "size": "5" },
                    { "path": "/AzurPromiliaJP_Data/resources.assets", "size": 10 },
                    { "path": "/AzurPromiliaJP_Data/missing.dat", "size": "99" }
                ]
            })
            .to_string(),
        )
        .unwrap();

        let full = diff_manifest_sizes(tmp.path(), &manifest_path, false).unwrap();
        assert_eq!(full.total_entries, 3);
        assert_eq!(full.checked, 2);
        assert_eq!(full.matched, 1);
        assert_eq!(full.mismatched.len(), 1);
        assert_eq!(
            full.mismatched[0].path,
            "AzurPromiliaJP_Data/resources.assets"
        );
        assert_eq!(full.mismatched[0].expected_size, 10);
        assert_eq!(full.mismatched[0].actual_size, 7);
        assert_eq!(full.missing, vec!["AzurPromiliaJP_Data/missing.dat"]);

        let partial = diff_manifest_sizes(tmp.path(), &manifest_path, true).unwrap();
        assert_eq!(partial.checked, 2);
        assert_eq!(partial.matched, 1);
        assert_eq!(partial.mismatched.len(), 1);
        assert!(partial.missing.is_empty());
    }
}
