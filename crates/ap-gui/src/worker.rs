use crate::companion;
use crate::state::{
    send_msg, AppState, DiagnosticAction, DoneGuard, HealthSnapshot, InstallStatus, InstallSummary,
    OverlaySelection, PathField, PickerGuard, UpdateState, WorkerMsg,
};
use ap_core::catalog::{default_state_dir, DataPackSummary};
use ap_core::channel::{
    download_data_pack, fetch_channel, load_data_pack_file, LoadedDataPack, DEFAULT_CHANNEL_URL,
};
use ap_core::engine::{BuildDrift, PatchEngine, PatchOptions};
use ap_core::health::{ArchiveIssueKind, InstallHealthReport, OverallHealth};
use ap_core::news::verify_live_news;
use ap_core::repair::{CacheRepairOptions, CacheRepairReport};
use ap_core::selftest::run_synthetic_self_test;
use ap_core::settings::detect_launcher_exe;
use ap_core::sources::{
    load_overlay_file, sync_source_with_progress, TranslationOverlay, TranslationSourceId,
    UpstreamRevision,
};
use ap_core::updater::{
    apply_release_zip_to_dir, check_latest_release, download_and_verify_release, GUI_EXE_NAME,
};
use eframe::egui;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::{Duration, Instant};

fn load_and_validate_pack(path: &Path) -> Result<(LoadedDataPack, DataPackSummary), String> {
    let pack = load_data_pack_file(path, None)
        .map_err(|e| format!("Failed to load {}: {e}", path.display()))?;
    let summary = DataPackSummary::from_parts(&pack.catalog, &pack.mapping, pack.news.as_ref())
        .map_err(|e| format!("Data validation failed: {e}"))?;
    Ok((pack, summary))
}

pub fn spawn_path_picker(state: &mut AppState, ctx: &egui::Context, field: PathField) {
    if !state.begin_picker() {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();
    let initial_dir = match field {
        PathField::GameDir => {
            let p = PathBuf::from(state.game_dir.trim());
            p.is_dir().then_some(p)
        }
        PathField::DataZip => PathBuf::from(state.data_zip.trim())
            .parent()
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf),
        PathField::LangPack => PathBuf::from(state.lang_pack.trim())
            .parent()
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf),
        PathField::LauncherExe => PathBuf::from(state.launcher_exe.trim())
            .parent()
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf),
    };

    thread::spawn(move || {
        let mut guard = PickerGuard::new(tx.clone(), ctx.clone());
        let picked = match field {
            PathField::GameDir => {
                let mut d = rfd::FileDialog::new()
                    .set_title("Select Azur Promilia JP Game Folder (AZUPRO_JP)");
                if let Some(dir) = initial_dir {
                    d = d.set_directory(dir);
                }
                d.pick_folder()
            }
            PathField::DataZip => {
                let mut d = rfd::FileDialog::new()
                    .set_title("Select Translation Data Pack (.zip)")
                    .add_filter("Data Pack", &["zip"]);
                if let Some(dir) = initial_dir {
                    d = d.set_directory(dir);
                }
                d.pick_file()
            }
            PathField::LangPack => {
                let mut d = rfd::FileDialog::new()
                    .set_title("Select Translation Overlay Pack (.gz)")
                    .add_filter("Translation Overlay Pack", &["gz"]);
                if let Some(dir) = initial_dir {
                    d = d.set_directory(dir);
                }
                d.pick_file()
            }
            PathField::LauncherExe => {
                let mut d = rfd::FileDialog::new()
                    .set_title("Select AZUPRO_JP_Gamelauncher.exe")
                    .add_filter("Yostar Launcher", &["exe"]);
                if let Some(dir) = initial_dir {
                    d = d.set_directory(dir);
                }
                d.pick_file()
            }
        };
        if let Some(path) = picked {
            guard.completed = true;
            send_msg(&tx, &ctx, WorkerMsg::PathPicked { field, path });
        }
    });
}

pub fn start_load_local_zip(state: &mut AppState, ctx: &egui::Context) {
    let p = PathBuf::from(state.data_zip.trim());
    if !state.begin_task("Loading Data Pack", format!("Reading {}...", p.display())) {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        match load_and_validate_pack(&p) {
            Ok((pack, summary)) => {
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Log(format!(
                        "Loaded {} ({} entries, {} graphics, {} UI layouts, {} optional mods)",
                        p.display(),
                        summary.total_entries,
                        summary.graphics_count,
                        summary.ui_layouts_count,
                        summary.optional_mods_count
                    )),
                );
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::PackLoaded {
                        pack: Box::new(pack),
                        summary,
                    },
                );
            }
            Err(msg) => send_msg(&tx, &ctx, WorkerMsg::Log(msg)),
        }
    });
}

pub fn start_sync_from_github(state: &mut AppState, ctx: &egui::Context) {
    let dest = PathBuf::from(state.data_zip.trim());
    if !state.begin_task("Syncing Data Pack", "Checking GitHub channel.json...") {
        return;
    }
    state.log("Checking GitHub channel.json...");
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        match fetch_channel(DEFAULT_CHANNEL_URL) {
            Ok(channel) => {
                let msg = format!(
                    "Downloading data {} ({} bytes)...",
                    channel.data.version, channel.data.size
                );
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Progress {
                        fraction: Some(0.25),
                        detail: msg.clone(),
                    },
                );
                send_msg(&tx, &ctx, WorkerMsg::Log(msg));

                match download_data_pack(&channel, &dest) {
                    Ok(pack) => {
                        send_msg(
                            &tx,
                            &ctx,
                            WorkerMsg::Progress {
                                fraction: Some(0.85),
                                detail: "Verifying downloaded data pack...".into(),
                            },
                        );
                        match DataPackSummary::from_parts(
                            &pack.catalog,
                            &pack.mapping,
                            pack.news.as_ref(),
                        ) {
                            Ok(summary) => {
                                send_msg(
                                    &tx,
                                    &ctx,
                                    WorkerMsg::Log(format!(
                                        "Synced & verified {} ({} entries).",
                                        channel.data.version, summary.total_entries
                                    )),
                                );
                                send_msg(
                                    &tx,
                                    &ctx,
                                    WorkerMsg::PackLoaded {
                                        pack: Box::new(pack),
                                        summary,
                                    },
                                );
                            }
                            Err(e) => send_msg(
                                &tx,
                                &ctx,
                                WorkerMsg::Log(format!("Validation error: {e}")),
                            ),
                        }
                    }
                    Err(e) => send_msg(&tx, &ctx, WorkerMsg::Log(format!("Download failed: {e}"))),
                }
            }
            Err(e) => send_msg(
                &tx,
                &ctx,
                WorkerMsg::Log(format!("Channel sync failed: {e}")),
            ),
        }
    });
}

pub fn start_sync_selected_source(state: &mut AppState, ctx: &egui::Context) {
    let source = state.selected_source;
    let language = state.selected_language.clone();
    if source == TranslationSourceId::Lani27 && language == "en" {
        start_sync_from_github(state, ctx);
        return;
    }

    let out_dir = PathBuf::from(state.data_zip.trim())
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    let title = format!("Syncing {} [{}]", source.descriptor().name, language);
    if !state.begin_task(title, format!("Syncing {source} [{language}]...")) {
        return;
    }
    state.log(format!(
        "Syncing {} [{}] into {}...",
        source.descriptor().name,
        language,
        out_dir.display()
    ));

    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();
        match sync_source_with_progress(
            source,
            &language,
            &out_dir,
            None,
            None,
            UpstreamRevision::Pinned,
            |frac, detail| {
                send_msg(
                    &tx_prog,
                    &ctx_prog,
                    WorkerMsg::Progress {
                        fraction: Some(frac),
                        detail: detail.to_string(),
                    },
                );
            },
        ) {
            Ok(outcome) => {
                let summary = outcome
                    .overlay
                    .as_ref()
                    .map(|ov| ov.describe())
                    .unwrap_or_else(|| {
                        format!(
                            "{} [{}] @ {} ({} entries)",
                            source.descriptor().name,
                            language,
                            outcome.report.upstream_ref,
                            outcome.report.entry_count
                        )
                    });
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Log(format!(
                        "Synced {} -> {} (SHA-256: {})",
                        summary,
                        outcome.report.output_path.display(),
                        outcome.report.output_sha256
                    )),
                );
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::OverlaySynced {
                        source,
                        language,
                        path: outcome.report.output_path,
                        summary,
                    },
                );
            }
            Err(e) => send_msg(
                &tx,
                &ctx,
                WorkerMsg::Log(format!("Source sync failed ({source} [{language}]): {e}")),
            ),
        }
    });
}

fn send_progress(tx: &Sender<WorkerMsg>, ctx: &egui::Context, fraction: f32, detail: String) {
    send_msg(
        tx,
        ctx,
        WorkerMsg::Progress {
            fraction: Some(fraction),
            detail,
        },
    );
}

fn log_pack_loaded(
    tx: &Sender<WorkerMsg>,
    ctx: &egui::Context,
    path: &Path,
    pack: &LoadedDataPack,
    summary: DataPackSummary,
) {
    send_msg(
        tx,
        ctx,
        WorkerMsg::Log(format!(
            "Loaded {} ({} entries, {} graphics, {} UI layouts, {} optional mods)",
            path.display(),
            summary.total_entries,
            summary.graphics_count,
            summary.ui_layouts_count,
            summary.optional_mods_count
        )),
    );
    send_msg(
        tx,
        ctx,
        WorkerMsg::PackLoaded {
            pack: Box::new(pack.clone()),
            summary,
        },
    );
}

/// Load the overlay and apply the patch; `scale` maps engine progress into the caller's range.
fn run_apply(
    tx: &Sender<WorkerMsg>,
    ctx: &egui::Context,
    game: &Path,
    pack: &LoadedDataPack,
    overlay_path: Option<PathBuf>,
    opts: &PatchOptions,
    scale: impl Fn(f32) -> f32,
) {
    let overlay = match overlay_path {
        None => None,
        Some(path) => match load_overlay_file(&path) {
            Ok(p) => {
                send_msg(
                    tx,
                    ctx,
                    WorkerMsg::Log(format!("Using overlay: {}", p.describe())),
                );
                Some(p)
            }
            Err(e) => {
                send_msg(
                    tx,
                    ctx,
                    WorkerMsg::Log(format!("Failed to load overlay pack: {e}")),
                );
                return;
            }
        },
    };

    let state_dir = default_state_dir(game);
    let engine = PatchEngine::new(game, &state_dir);

    match engine.apply_with_overlay_and_progress(pack, overlay.as_ref(), opts, |ev| {
        send_progress(tx, ctx, scale(ev.fraction), ev.message);
    }) {
        Ok(rep) => {
            if rep.ui_layout_objects_skipped > 0 || rep.ui_layout_assets_missing > 0 {
                send_msg(
                    tx,
                    ctx,
                    WorkerMsg::Log(format!(
                        "UI layouts: {} objects skipped, {} assets missing.",
                        rep.ui_layout_objects_skipped, rep.ui_layout_assets_missing
                    )),
                );
            }
            send_msg(
                tx,
                ctx,
                WorkerMsg::Log(format!(
                    "Patch applied ({} [{}])! Gameplay {}/{}, StaticUI {}, Startup {}, CSV {}, SDK {}, UI fields {}, Mod fields {}, Graphics {}, TAA {}, Files {}",
                    rep.source,
                    rep.language,
                    rep.gameplay_replaced,
                    rep.gameplay_total,
                    rep.static_ui_replaced,
                    rep.startup_replaced,
                    rep.csv_replaced,
                    rep.sdk_replaced,
                    rep.ui_layout_fields_patched,
                    rep.optional_mod_fields_patched,
                    rep.graphics_replaced,
                    rep.taa_disabled,
                    rep.files_committed
                )),
            )
        }
        Err(e) => send_msg(tx, ctx, WorkerMsg::Log(format!("Apply failed: {e}"))),
    }
}

pub fn start_apply_patch(state: &mut AppState, ctx: &egui::Context) {
    let overlay_path = match state.resolve_apply_overlay() {
        Ok(p) => p,
        Err(msg) => {
            state.log(msg);
            return;
        }
    };
    let game = PathBuf::from(state.game_dir.trim());
    let data_zip = PathBuf::from(state.data_zip.trim());
    let existing_pack = state.loaded_pack.clone();
    let opts = state.current_options();

    if !state.begin_install_task("Applying Patch", "Preparing patch session...") {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let pack = match existing_pack {
            Some(p) => p,
            None => {
                send_progress(
                    &tx,
                    &ctx,
                    0.01,
                    format!("Loading {}...", data_zip.display()),
                );
                match load_and_validate_pack(&data_zip) {
                    Ok((p, summary)) => {
                        log_pack_loaded(&tx, &ctx, &data_zip, &p, summary);
                        p
                    }
                    Err(msg) => {
                        send_msg(&tx, &ctx, WorkerMsg::Log(msg));
                        return;
                    }
                }
            }
        };
        run_apply(&tx, &ctx, &game, &pack, overlay_path, &opts, |f| f);
    });
}

/// Make sure the base pack matches the published channel, downloading it when missing or stale.
/// Falls back to the local copy when GitHub is unreachable.
fn ensure_base_pack(
    tx: &Sender<WorkerMsg>,
    ctx: &egui::Context,
    data_zip: &Path,
    existing: Option<LoadedDataPack>,
) -> Option<LoadedDataPack> {
    send_progress(tx, ctx, 0.02, "Checking GitHub channel.json...".into());
    let channel = match fetch_channel(DEFAULT_CHANNEL_URL) {
        Ok(channel) => channel,
        Err(e) => {
            send_msg(
                tx,
                ctx,
                WorkerMsg::Log(format!(
                    "Channel check failed ({e}); using the local base pack."
                )),
            );
            if existing.is_some() {
                return existing;
            }
            return match load_and_validate_pack(data_zip) {
                Ok((p, summary)) => {
                    log_pack_loaded(tx, ctx, data_zip, &p, summary);
                    Some(p)
                }
                Err(msg) => {
                    send_msg(tx, ctx, WorkerMsg::Log(msg));
                    None
                }
            };
        }
    };

    let current = existing
        .filter(|p| p.zip_sha256 == channel.data.sha256 && data_zip.is_file())
        .or_else(|| load_data_pack_file(data_zip, Some(&channel.data)).ok());
    let pack = match current {
        Some(pack) => {
            send_msg(
                tx,
                ctx,
                WorkerMsg::Log(format!("Base pack {} is current.", channel.data.version)),
            );
            pack
        }
        None => {
            let msg = format!(
                "Downloading data {} ({} bytes)...",
                channel.data.version, channel.data.size
            );
            send_progress(tx, ctx, 0.05, msg.clone());
            send_msg(tx, ctx, WorkerMsg::Log(msg));
            match download_data_pack(&channel, data_zip) {
                Ok(pack) => pack,
                Err(e) => {
                    send_msg(tx, ctx, WorkerMsg::Log(format!("Download failed: {e}")));
                    return None;
                }
            }
        }
    };
    match DataPackSummary::from_parts(&pack.catalog, &pack.mapping, pack.news.as_ref()) {
        Ok(summary) => {
            log_pack_loaded(tx, ctx, data_zip, &pack, summary);
            Some(pack)
        }
        Err(e) => {
            send_msg(tx, ctx, WorkerMsg::Log(format!("Validation error: {e}")));
            None
        }
    }
}

enum OverlayPlan {
    None,
    Use(PathBuf),
    Managed {
        source: TranslationSourceId,
        language: String,
        cached_path: Option<PathBuf>,
    },
}

fn cached_pinned_overlay_is_current(source: TranslationSourceId, path: &Path) -> bool {
    let Some(pin) = source.descriptor().pinned_commit else {
        return false;
    };
    matches!(
        load_overlay_file(path),
        Ok(TranslationOverlay::External(pack)) if pack.provenance.upstream_ref == pin
    )
}

/// One-click workflow: sync the base pack and the selected overlay when needed, then apply,
/// all inside one install task.
pub fn start_sync_and_apply(state: &mut AppState, ctx: &egui::Context) {
    if !state.valid_game_dir
        || !matches!(
            state.install_status,
            InstallStatus::Stock | InstallStatus::Patched
        )
    {
        state.log("Sync & Patch needs a stock or patched install; open Diagnostics first.");
        return;
    }
    let plan = match &state.overlay_selection {
        OverlaySelection::BaseOnly => OverlayPlan::None,
        OverlaySelection::Custom(p) if p.as_os_str().is_empty() => OverlayPlan::None,
        OverlaySelection::Custom(p) => OverlayPlan::Use(p.clone()),
        OverlaySelection::Managed {
            source,
            language,
            synced_path,
        } => OverlayPlan::Managed {
            source: *source,
            language: language.clone(),
            cached_path: synced_path.clone(),
        },
    };
    let game = PathBuf::from(state.game_dir.trim());
    let data_zip = PathBuf::from(state.data_zip.trim());
    let out_dir = data_zip
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let existing_pack = state.loaded_pack.clone();
    let opts = state.current_options();

    if !state.begin_install_task("Sync & Patch", "Checking GitHub channel.json...") {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let Some(pack) = ensure_base_pack(&tx, &ctx, &data_zip, existing_pack) else {
            return;
        };
        let overlay_path = match plan {
            OverlayPlan::None => None,
            OverlayPlan::Use(p) => Some(p),
            OverlayPlan::Managed {
                source,
                language,
                cached_path,
            } => {
                if let Some(p) = cached_path
                    .as_deref()
                    .filter(|p| p.is_file() && cached_pinned_overlay_is_current(source, p))
                {
                    send_msg(
                        &tx,
                        &ctx,
                        WorkerMsg::Log(format!("Overlay {source} [{language}] is current.")),
                    );
                    Some(p.to_path_buf())
                } else {
                    send_progress(&tx, &ctx, 0.2, format!("Syncing {source} [{language}]..."));
                    match sync_source_with_progress(
                        source,
                        &language,
                        &out_dir,
                        None,
                        None,
                        UpstreamRevision::Pinned,
                        |frac, detail| {
                            send_progress(&tx, &ctx, 0.2 + frac * 0.15, detail.to_string())
                        },
                    ) {
                        Ok(outcome) => {
                            let path = outcome.report.output_path.clone();
                            let summary = outcome
                                .overlay
                                .as_ref()
                                .map(|ov| ov.describe())
                                .unwrap_or_else(|| format!("{source} [{language}]"));
                            send_msg(
                                &tx,
                                &ctx,
                                WorkerMsg::Log(format!("Synced {summary} -> {}", path.display())),
                            );
                            send_msg(
                                &tx,
                                &ctx,
                                WorkerMsg::OverlaySynced {
                                    source,
                                    language,
                                    path: path.clone(),
                                    summary,
                                },
                            );
                            Some(path)
                        }
                        Err(e) => {
                            send_msg(
                                &tx,
                                &ctx,
                                WorkerMsg::Log(format!(
                                    "Source sync failed ({source} [{language}]): {e}"
                                )),
                            );
                            return;
                        }
                    }
                }
            }
        };
        run_apply(&tx, &ctx, &game, &pack, overlay_path, &opts, |f| {
            0.35 + f * 0.65
        });
    });
}

pub fn start_restore(state: &mut AppState, ctx: &egui::Context) {
    let game = PathBuf::from(state.game_dir.trim());
    if !state.begin_install_task(
        "Restoring Japanese",
        "Restoring original Japanese game files...",
    ) {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let engine = PatchEngine::new(&game, default_state_dir(&game));
        match engine.restore() {
            Ok(n) => send_msg(
                &tx,
                &ctx,
                WorkerMsg::Log(format!("Restored {n} original Japanese file(s).")),
            ),
            Err(e) => send_msg(&tx, &ctx, WorkerMsg::Log(format!("Restore failed: {e}"))),
        }
    });
}

fn backup_totals(state_dir: &Path) -> std::io::Result<(usize, u64)> {
    let mut count = 0;
    let mut bytes = 0;
    for subdir in ["originals", "repair-backups"] {
        let entries = match fs::read_dir(state_dir.join(subdir)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            if entry.path().extension().is_some_and(|ext| ext == "bak")
                && entry.file_type()?.is_file()
            {
                count += 1;
                bytes += entry.metadata()?.len();
            }
        }
    }
    Ok((count, bytes))
}

pub fn refresh_status_if_needed(state: &mut AppState, ctx: &egui::Context) {
    if !state.begin_status_refresh() {
        return;
    }
    let game = PathBuf::from(state.game_dir.trim());
    let (tx, ctx) = (state.sender(), ctx.clone());
    thread::spawn(move || {
        let _done = DoneGuard::status(tx.clone(), ctx.clone());
        let engine = PatchEngine::new(&game, default_state_dir(&game));
        let summary = engine
            .inspect_status()
            .map(|status| {
                Box::new(InstallSummary {
                    status,
                    backups: backup_totals(&engine.state_dir).map_err(|e| e.to_string()),
                })
            })
            .map_err(|e| e.to_string());
        send_msg(&tx, &ctx, WorkerMsg::Status(summary));
    });
}

const INSTALL_POLL_INTERVAL: Duration = Duration::from_secs(3);

/// Notice game, launcher, or CLI changes to the install while the window stays open: a cheap
/// metadata stamp every few seconds, with the status refresh itself on a worker thread.
pub fn poll_install_changes(
    state: &mut AppState,
    ctx: &egui::Context,
    last_poll: &mut Option<Instant>,
) {
    let due = last_poll.is_none_or(|t| t.elapsed() >= INSTALL_POLL_INTERVAL);
    if !state.game_dir.trim().is_empty() && (due || state.install_stamp_missing()) {
        *last_poll = Some(Instant::now());
        let game = PathBuf::from(state.game_dir.trim());
        let stamp = PatchEngine::new(&game, default_state_dir(&game)).install_fingerprint();
        state.observe_install_fingerprint(stamp);
    }
    ctx.request_repaint_after(INSTALL_POLL_INTERVAL);
}

fn inspect_health(engine: &PatchEngine) -> Result<Box<HealthSnapshot>, String> {
    let report = engine
        .inspect_health(Default::default())
        .map_err(|e| e.to_string())?;
    let needs_plan = report.packages.iter().any(|p| {
        !p.active_manifest_is_receipt_patched
            && p.issues.iter().any(|i| {
                i.proven_target
                    && !i.healable_from_backups
                    && matches!(
                        i.kind,
                        ArchiveIssueKind::CacheCrcMismatch | ArchiveIssueKind::CacheSizeMismatch
                    )
            })
    });
    let purge_plan =
        if needs_plan && !report.interrupted_transaction && !report.repair_journal_present {
            engine
                .repair_cache(CacheRepairOptions {
                    dry_run: true,
                    purge_unhealable: true,
                    retire_stale_receipt: false,
                })
                .map(|r| r.purged.into_iter().map(|f| f.relative_path).collect())
                .map_err(|e| e.to_string())
        } else {
            Ok(Vec::new())
        };
    Ok(Box::new(HealthSnapshot { report, purge_plan }))
}

fn recommended_workflow_summary(
    repair: &CacheRepairReport,
    health: &InstallHealthReport,
) -> &'static str {
    if !repair.receipt_cleanup.retired {
        return "Old receipt kept because some files still need attention. Review Diagnostics above.";
    }
    let assembly_changed = matches!(
        repair.build_drift,
        BuildDrift::GameUpdated {
            assembly_changed: true,
            ..
        }
    );
    let downloads_pending = health.packages.iter().any(|p| {
        !p.temp_part_files.is_empty()
            || p.issues.iter().any(|i| {
                matches!(
                    i.kind,
                    ArchiveIssueKind::Missing
                        | ArchiveIssueKind::PendingTempDownloadIncomplete
                        | ArchiveIssueKind::PendingTempDownloadVerified
                )
            })
    });
    if downloads_pending {
        if assembly_changed {
            "Recommended workflow complete. Launch the game to finish downloading the update, then sync the base pack before applying."
        } else {
            "Recommended workflow complete. Launch the game to finish downloading the update, then apply your patch."
        }
    } else if assembly_changed {
        "Recommended workflow complete. Sync the base pack for the new game build, then apply your patch."
    } else if health.overall == OverallHealth::HealthyStock {
        "Recommended workflow complete. Installation is clean Stock JP and ready to patch."
    } else {
        "Recommended workflow finished. Review the remaining Diagnostics items above."
    }
}

pub fn start_diagnostic(state: &mut AppState, ctx: &egui::Context, action: DiagnosticAction) {
    if !state.can_diagnose(action) {
        return;
    }
    if action == DiagnosticAction::Recover {
        start_recover(state, ctx);
        return;
    }
    let title = match action {
        DiagnosticAction::Check => "Checking installation",
        DiagnosticAction::Recommended => "Running recommended workflow",
        DiagnosticAction::Heal => "Healing dirty packs",
        DiagnosticAction::Purge => "Purging broken cache packs",
        DiagnosticAction::Retire => "Retiring stale receipt",
        DiagnosticAction::Recover => unreachable!(),
    };
    let detail = match action {
        DiagnosticAction::Recommended => {
            "Healing dirty packs, clearing broken cache overrides, and retiring old receipt…"
        }
        _ => "Verifying files and backups…",
    };
    let reviewed = if action == DiagnosticAction::Purge {
        state
            .health_snapshot()
            .and_then(|s| s.purge_plan.as_ref().ok())
            .cloned()
    } else {
        None
    };
    let game = PathBuf::from(state.game_dir.trim());
    let generation = state.folder_generation();
    let started = if action == DiagnosticAction::Check {
        state.begin_health_check()
    } else {
        state.begin_install_task(title, detail)
    };
    if !started {
        return;
    }
    let (tx, ctx) = (state.sender(), ctx.clone());
    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let engine = PatchEngine::new(&game, default_state_dir(&game));
        let mut repair_report = None;
        if action != DiagnosticAction::Check {
            let result = match action {
                DiagnosticAction::Purge => {
                    engine.purge_reviewed_cache(reviewed.as_deref().unwrap_or_default())
                }
                DiagnosticAction::Recommended => engine.repair_cache(CacheRepairOptions {
                    purge_unhealable: true,
                    retire_stale_receipt: true,
                    dry_run: false,
                }),
                _ => engine.repair_cache(CacheRepairOptions {
                    retire_stale_receipt: action == DiagnosticAction::Retire,
                    ..Default::default()
                }),
            };
            match result {
                Ok(r) => {
                    let mut lines = vec![format!(
                        "Cache repair: {} healed, {} purged, {} skipped.",
                        r.healed.len(),
                        r.purged.len(),
                        r.skipped.len()
                    )];
                    for f in &r.skipped {
                        lines.push(format!("{}: {}", f.relative_path, f.reason));
                    }
                    if r.receipt_cleanup.attempted {
                        lines.push(format!(
                            "Receipt retired: {}. Restored {} files.",
                            r.receipt_cleanup.retired, r.receipt_cleanup.files_restored
                        ));
                        lines.extend(r.receipt_cleanup.unresolved.iter().cloned());
                    }
                    send_msg(&tx, &ctx, WorkerMsg::Log(lines.join("\n")));
                    repair_report = Some(r);
                }
                Err(e) => {
                    send_msg(&tx, &ctx, WorkerMsg::Log(format!("{title} failed: {e}")));
                    return;
                }
            }
        }
        let result = inspect_health(&engine);
        let line = match &result {
            Ok(s) => format!("Health check: {:?}.", s.report.overall),
            Err(e) => format!("Health check failed: {e}"),
        };
        send_msg(&tx, &ctx, WorkerMsg::Log(line));
        if action == DiagnosticAction::Recommended {
            if let (Some(rep), Ok(snapshot)) = (repair_report.as_ref(), result.as_ref()) {
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Log(recommended_workflow_summary(rep, &snapshot.report).into()),
                );
            }
        }
        send_msg(&tx, &ctx, WorkerMsg::Health { generation, result });
    });
}

pub fn start_recover(state: &mut AppState, ctx: &egui::Context) {
    let game = PathBuf::from(state.game_dir.trim());
    if !state.can_diagnose(DiagnosticAction::Recover)
        || !state.begin_install_task(
            "Recovering Patch",
            "Rolling back the interrupted transaction...",
        )
    {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let engine = PatchEngine::new(&game, default_state_dir(&game));
        match engine.recover() {
            Ok(n) => send_msg(
                &tx,
                &ctx,
                WorkerMsg::Log(format!(
                    "Recovered {n} file(s) from the transaction journal."
                )),
            ),
            Err(e) => send_msg(&tx, &ctx, WorkerMsg::Log(format!("Recovery failed: {e}"))),
        }
    });
}

pub fn start_self_test(state: &mut AppState, ctx: &egui::Context) {
    if !state.begin_task(
        "Running Self-Test",
        "Executing synthetic end-to-end round-trip...",
    ) {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = std::env::temp_dir().join(format!(
            "ap_patcher_gui_selftest_{}_{stamp}",
            std::process::id()
        ));
        match run_synthetic_self_test(&tmp) {
            Ok(rep) => send_msg(
                &tx,
                &ctx,
                WorkerMsg::Log(format!(
                    "Self-test PASSED: gameplay {}/{}, mob_dist={:?}, byte-exact restore={}, WAL recovery={}",
                    rep.apply_report.gameplay_replaced,
                    rep.apply_report.gameplay_total,
                    rep.apply_report.mob_distance_value,
                    rep.byte_exact_restore_verified,
                    rep.interrupted_recovery_verified
                )),
            ),
            Err(e) => send_msg(&tx, &ctx, WorkerMsg::Log(format!("Self-test FAILED: {e}"))),
        }
        let _ = fs::remove_dir_all(&tmp);
    });
}

pub fn start_verify_news(state: &mut AppState, ctx: &egui::Context) {
    if state.actions_blocked() {
        return;
    }
    let Some(pack) = state.loaded_pack.clone() else {
        state.log("Load english-data.zip first.");
        return;
    };
    let Some(news) = pack.news.clone() else {
        state.log("Loaded zip has no news.catalog.json.");
        return;
    };
    if !state.begin_task(
        "Verifying Live News",
        "Fetching first 5 public JP announcements...",
    ) {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let rep = verify_live_news(&news, 5);
        send_msg(
            &tx,
            &ctx,
            WorkerMsg::Log(format!(
                "Live news check: {}/{} matched ({} failed)",
                rep.matched,
                rep.checked,
                rep.failed.len()
            )),
        );
    });
}

pub fn check_updates_if_needed(state: &mut AppState, ctx: &egui::Context) {
    if state.update_check_pending() {
        start_check_updates(state, ctx);
    }
}

pub fn start_check_updates(state: &mut AppState, ctx: &egui::Context) {
    if !state.begin_update_check() {
        return;
    }
    let (tx, ctx) = (state.sender(), ctx.clone());
    thread::spawn(move || {
        let _done = DoneGuard::update_check(tx.clone(), ctx.clone());
        let result = check_latest_release(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string());
        send_msg(&tx, &ctx, WorkerMsg::UpdateCheck(result));
    });
}

/// Download, verify, and install the available release beside this executable, then ask the
/// shell to restart into it.
pub fn start_self_update(state: &mut AppState, ctx: &egui::Context) {
    let UpdateState::Available(release) = &state.update_status else {
        return;
    };
    let release = release.clone();
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            state.log(format!("Cannot locate the patcher executable: {e}"));
            return;
        }
    };
    let Some(install_dir) = exe.parent().map(Path::to_path_buf) else {
        return;
    };
    let exe_name = exe.file_name().map(|n| n.to_string_lossy().into_owned());
    let restart_watcher = state.auto_attach_enabled;
    if !state.begin_task(
        "Updating Patcher",
        format!("Downloading v{}...", release.version),
    ) {
        return;
    }
    let (tx, ctx) = (state.sender(), ctx.clone());
    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let installed = download_and_verify_release(&release, |f, detail| {
            send_progress(&tx, &ctx, f * 0.9, detail.to_string());
        })
        .and_then(|zip| {
            send_progress(&tx, &ctx, 0.92, "Installing update...".into());
            apply_release_zip_to_dir(&zip, &install_dir, exe_name.as_deref())
        });
        let outcome = match installed {
            Ok(o) => o,
            Err(e) => {
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Log(format!("Patcher update failed: {e}")),
                );
                return;
            }
        };
        send_msg(
            &tx,
            &ctx,
            WorkerMsg::Log(format!(
                "Installed patcher v{} into {} ({}).",
                release.version,
                install_dir.display(),
                outcome.updated_files.join(", ")
            )),
        );
        if restart_watcher {
            if let Err(e) = companion::restart_background_watcher(&install_dir.join(GUI_EXE_NAME)) {
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Log(format!("Could not restart the launcher watcher: {e}")),
                );
            }
        }
        match outcome.restart_exe {
            Some(exe_path) => send_msg(
                &tx,
                &ctx,
                WorkerMsg::UpdateReadyToRestart {
                    exe_path,
                    version: release.version.clone(),
                },
            ),
            None => send_msg(
                &tx,
                &ctx,
                WorkerMsg::Log("Restart the patcher to use the new version.".into()),
            ),
        }
    });
}

/// Start the official launcher unless it is already running. Returns `true` when the launcher
/// is already running or was launched cleanly.
pub fn launch_launcher_if_needed(state: &mut AppState) -> bool {
    if companion::find_launcher_window() != companion::LauncherObservation::NotFound {
        return true;
    }
    let configured = PathBuf::from(state.launcher_exe.trim());
    let exe = if configured.is_file() {
        configured
    } else {
        let game = PathBuf::from(state.game_dir.trim());
        match detect_launcher_exe((!state.game_dir.trim().is_empty()).then_some(game.as_path())) {
            Some(found) => {
                state.launcher_exe = found.to_string_lossy().into_owned();
                found
            }
            None => {
                state.log("Yostar launcher not found; set its path in the Launcher tab.");
                return false;
            }
        }
    };
    match companion::launch_yostar_launcher(&exe) {
        Ok(()) => {
            state.log(format!("Started {}", exe.display()));
            true
        }
        Err(e) => {
            state.log(format!("Could not start the launcher: {e}"));
            false
        }
    }
}

/// Launch the official launcher (if needed) from the standalone window, then hand off to a
/// launcher-docked companion process only once the launcher is running.
pub fn dock_to_launcher(state: &mut AppState, ctx: &egui::Context) {
    if state.actions_blocked() {
        return;
    }
    if !launch_launcher_if_needed(state) {
        return;
    }
    state.force_save_prefs();
    match companion::spawn_self(&["--attach", "--no-launch"]) {
        Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        Err(e) => state.log(format!("Could not start the launcher companion: {e}")),
    }
}

pub fn set_auto_attach(state: &mut AppState, enabled: bool) {
    if enabled {
        state.force_save_prefs();
    }
    let result = std::env::current_exe()
        .map_err(|e| e.to_string())
        .and_then(|exe| companion::set_startup_watcher_enabled(enabled, &exe));
    match result {
        Ok(()) => {
            state.auto_attach_enabled = enabled;
            state.log(if enabled {
                "The patcher will attach to the Yostar launcher whenever it starts."
            } else {
                "Launcher auto-attach disabled."
            });
        }
        Err(e) => state.log(format!("Could not change launcher auto-attach: {e}")),
    }
}
