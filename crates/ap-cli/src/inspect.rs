use ap_core::catalog::{default_state_dir, CatalogIndex};
use ap_core::channel::load_data_pack_file;
use ap_core::codec::{mmap_decrypt, GameKeys};
use ap_core::engine::{BuildDrift, PatchEngine};
use ap_core::error::{PatchError, Result};
use ap_core::hash::sha256_hex;
use ap_core::health::{diff_manifest_sizes, HealthCheckOptions, OverallHealth};
use ap_core::mmap_table::{parse_lrgb_table_header, parse_table_directory};
use ap_core::serialized::{map_typetree_fields, FieldLookup, SerializedFile};
use ap_core::unityfs::UnityFsBundle;
use ap_core::vstring::VStringPool;
use ap_core::yooasset::{
    list_package_manifests, load_package_manifest, locate_archive_file_named, ManifestOnDisk,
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
        } => run_inspect_targets(&game_dir, &zip, &mods, no_ui_layouts, no_graphics, json),
    }
}

fn load_keys_and_vpool(
    game_dir: &Path,
    zip_path: &Path,
) -> Result<(GameKeys, VStringPool, ap_core::catalog::PatchMapping)> {
    let pack = load_data_pack_file(zip_path, None)?;
    let engine = PatchEngine::new(game_dir, game_dir.join(".ap-patcher-state"));
    let keys = engine.extract_keys(&pack.mapping)?;
    let data_dir = engine.data_dir();
    let raw_base = load_package_manifest(&data_dir, "raw_base_package")?;
    let pool_entry = raw_base
        .manifest
        .find_asset_by_vstring_id(pack.mapping.pool_self_id)
        .ok_or_else(|| {
            PatchError::MissingContent(format!(
                "pool_self_id={} not found in raw_base_package",
                pack.mapping.pool_self_id
            ))
        })?;
    let pool_bundle = &raw_base.manifest.bundles[pool_entry.bundle_id as usize];
    let pool_fname = raw_base
        .manifest
        .expected_archive_filename_for_bundle(pool_entry.bundle_id as usize);
    let pool_path = locate_archive_file_named(
        &data_dir,
        "raw_base_package",
        pool_fname.as_deref(),
        pool_bundle.file_size,
        pool_bundle.crc32,
    )?;
    let pool_enc = fs::read(&pool_path)?;
    let (pool_plain, _) = mmap_decrypt(&pool_enc, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;
    let vpool = VStringPool::parse(&pool_plain)?;
    Ok((keys, vpool, pack.mapping))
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
                let engine = PatchEngine::new(g, g.join(".ap-patcher-state"));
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
        let (keys, vpool, _) = load_keys_and_vpool(g, z)?;
        let data_dir = g.join("AzurPromiliaJP_Data");
        let manifest = load_package_manifest(&data_dir, package)?;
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
        let slice = if manifest.manifest.pipeline == PIPELINE_SCRIPTABLE
            && !manifest.manifest.pack_files.is_empty()
        {
            let pf = &manifest.manifest.pack_files[brec.pack_file_index as usize];
            let pack_path = locate_archive_file_named(
                &data_dir,
                package,
                pf.filename().as_deref(),
                pf.size,
                pf.crc32,
            )?;
            let full = fs::read(&pack_path)?;
            let off = brec.pack_offset as usize;
            let sz = brec.file_size as usize;
            if off + sz > full.len() {
                return Err(PatchError::Format(
                    "packed bundle slice out of bounds".into(),
                ));
            }
            full[off..off + sz].to_vec()
        } else {
            let fname = manifest
                .manifest
                .expected_archive_filename_for_bundle(entry.bundle_id as usize);
            let path = locate_archive_file_named(
                &data_dir,
                package,
                fname.as_deref(),
                brec.file_size,
                brec.crc32,
            )?;
            fs::read(&path)?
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
        let (keys, vpool, mapping) = load_keys_and_vpool(g, z)?;
        let data_dir = g.join("AzurPromiliaJP_Data");
        let table_vid = vpool.find_id(&mapping.table_asset).ok_or_else(|| {
            PatchError::MissingContent(format!(
                "table_asset '{}' not found in VString pool",
                mapping.table_asset
            ))
        })?;
        let (pkg_name, manifest) = match load_package_manifest(&data_dir, "raw_streaming_package") {
            Ok(m) if m.manifest.find_asset_by_vstring_id(table_vid).is_some() => {
                ("raw_streaming_package", m)
            }
            _ => (
                "raw_base_package",
                load_package_manifest(&data_dir, "raw_base_package")?,
            ),
        };
        let entry = manifest
            .manifest
            .find_asset_by_vstring_id(table_vid)
            .ok_or_else(|| {
                PatchError::MissingContent("table_data.bytes not found in manifest".into())
            })?;
        let brec = &manifest.manifest.bundles[entry.bundle_id as usize];
        let fname = manifest
            .manifest
            .expected_archive_filename_for_bundle(entry.bundle_id as usize);
        let path = locate_archive_file_named(
            &data_dir,
            pkg_name,
            fname.as_deref(),
            brec.file_size,
            brec.crc32,
        )?;
        let enc = fs::read(&path)?;
        let (plain, _) = mmap_decrypt(&enc, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;
        plain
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
            BuildDrift::GameUpdated {
                assembly_changed,
                changed_packages,
            } => {
                let mut parts = Vec::new();
                if *assembly_changed {
                    parts.push("GameAssembly.dll changed".to_string());
                }
                for p in changed_packages {
                    parts.push(format!(
                        "{} {} -> {}",
                        p.package, p.receipt_version, p.current_version
                    ));
                }
                println!("Build drift:     GAME UPDATED ({})", parts.join(", "));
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

fn run_inspect_targets(
    game_dir: &Path,
    zip_path: &Path,
    mods: &[String],
    no_ui_layouts: bool,
    no_graphics: bool,
    json: bool,
) -> Result<()> {
    let pack = load_data_pack_file(zip_path, None)?;
    let catalog_idx = CatalogIndex::build(&pack.catalog, None)?;
    let engine = PatchEngine::new(game_dir, game_dir.join(".ap-patcher-state"));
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

    let mut manifests: HashMap<String, ManifestOnDisk> = HashMap::new();
    for pkg in [
        "raw_base_package",
        "raw_streaming_package",
        "default_package",
        "static_package",
    ] {
        if let Ok(cands) = list_package_manifests(&data_dir, pkg) {
            for c in &cands {
                if c.bytes_path.is_file() {
                    files.insert(rel_posix(game_dir, &c.bytes_path)?);
                }
                if c.hash_path.is_file() {
                    files.insert(rel_posix(game_dir, &c.hash_path)?);
                }
            }
            if let Some(first) = cands.into_iter().next() {
                manifests.insert(pkg.to_string(), first);
            }
        }
    }

    let raw_base = manifests
        .get("raw_base_package")
        .ok_or_else(|| PatchError::MissingContent("missing raw_base_package manifest".into()))?;
    let pool_entry = raw_base
        .manifest
        .find_asset_by_vstring_id(pack.mapping.pool_self_id)
        .ok_or_else(|| {
            PatchError::MissingContent(format!(
                "pool_self_id={} not found in raw_base_package",
                pack.mapping.pool_self_id
            ))
        })?;
    let pool_bundle = &raw_base.manifest.bundles[pool_entry.bundle_id as usize];
    let pool_fname = raw_base
        .manifest
        .expected_archive_filename_for_bundle(pool_entry.bundle_id as usize);
    let pool_path = locate_archive_file_named(
        &data_dir,
        "raw_base_package",
        pool_fname.as_deref(),
        pool_bundle.file_size,
        pool_bundle.crc32,
    )?;
    files.insert(rel_posix(game_dir, &pool_path)?);
    let pool_enc = fs::read(&pool_path)?;
    let (pool_plain, _) = mmap_decrypt(&pool_enc, &keys.mmap_aes_key, &keys.mmap_aes_iv)?;
    let vpool = VStringPool::parse(&pool_plain)?;

    let table_vid = vpool.find_id(&pack.mapping.table_asset).ok_or_else(|| {
        PatchError::MissingContent(format!(
            "table_asset '{}' not found in VString pool",
            pack.mapping.table_asset
        ))
    })?;
    let (table_pkg, table_bundle, table_fname) = match manifests
        .get("raw_streaming_package")
        .and_then(|m| {
            m.manifest
                .find_asset_by_vstring_id(table_vid)
                .map(|e| (m, e))
        }) {
        Some((m, e)) => (
            "raw_streaming_package",
            &m.manifest.bundles[e.bundle_id as usize],
            m.manifest
                .expected_archive_filename_for_bundle(e.bundle_id as usize),
        ),
        None => {
            let e = raw_base
                .manifest
                .find_asset_by_vstring_id(table_vid)
                .ok_or_else(|| {
                    PatchError::MissingContent("table_data.bytes not found in raw manifests".into())
                })?;
            (
                "raw_base_package",
                &raw_base.manifest.bundles[e.bundle_id as usize],
                raw_base
                    .manifest
                    .expected_archive_filename_for_bundle(e.bundle_id as usize),
            )
        }
    };
    let table_path = locate_archive_file_named(
        &data_dir,
        table_pkg,
        table_fname.as_deref(),
        table_bundle.file_size,
        table_bundle.crc32,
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
        let brec = &m.manifest.bundles[entry.bundle_id as usize];
        let path = if m.manifest.pipeline == PIPELINE_SCRIPTABLE
            && !m.manifest.pack_files.is_empty()
        {
            let pf = &m.manifest.pack_files[brec.pack_file_index as usize];
            locate_archive_file_named(&data_dir, pkg, pf.filename().as_deref(), pf.size, pf.crc32)?
        } else {
            let fname = m
                .manifest
                .expected_archive_filename_for_bundle(entry.bundle_id as usize);
            locate_archive_file_named(&data_dir, pkg, fname.as_deref(), brec.file_size, brec.crc32)?
        };
        files.insert(rel_posix(game_dir, &path)?);
        Ok(())
    };

    for csv_spec in &pack.mapping.packed_csv_assets {
        add_asset(&csv_spec.package, &csv_spec.asset)?;
    }

    if let Some(def_m) = manifests.get("default_package") {
        let static_assets: Vec<String> = def_m
            .manifest
            .assets
            .iter()
            .filter_map(|a| vpool.get(a.path_vstring_id))
            .filter(|path| {
                path.ends_with(".asset")
                    && pack
                        .mapping
                        .static_ui_prefixes
                        .iter()
                        .any(|p| path.starts_with(p))
            })
            .map(str::to_string)
            .collect();
        for asset in static_assets {
            add_asset("default_package", &asset)?;
        }
    }

    if !no_ui_layouts {
        for ui in &pack.mapping.ui_layouts {
            if !ui.bindings.is_empty() && !catalog_idx.bindings_match(&ui.bindings) {
                continue;
            }
            add_asset(&ui.package, &ui.asset)?;
        }
    }

    for omod in &pack.mapping.optional_mods {
        if !mods.contains(&omod.feature) {
            continue;
        }
        if omod.scope.as_deref().unwrap_or("current") != "current" {
            continue;
        }
        add_asset(&omod.package, &omod.asset)?;
    }

    if !no_graphics {
        for g in &pack.catalog.graphics {
            if !g.bindings.is_empty() && !catalog_idx.bindings_match(&g.bindings) {
                continue;
            }
            add_asset(&g.package, &g.asset)?;
        }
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
