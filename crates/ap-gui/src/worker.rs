use crate::state::{send_msg, AppState, DoneGuard, PathField, PickerGuard, WorkerMsg};
use ap_core::catalog::{default_state_dir, DataPackSummary};
use ap_core::channel::{
    download_data_pack, fetch_channel, load_data_pack_file, LoadedDataPack, DEFAULT_CHANNEL_URL,
};
use ap_core::engine::PatchEngine;
use ap_core::news::verify_live_news;
use ap_core::selftest::run_synthetic_self_test;
use ap_core::sources::{load_overlay_file, sync_source_with_progress, TranslationSourceId};
use eframe::egui;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;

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
        match sync_source_with_progress(source, &language, &out_dir, None, None, |frac, detail| {
            send_msg(
                &tx_prog,
                &ctx_prog,
                WorkerMsg::Progress {
                    fraction: Some(frac),
                    detail: detail.to_string(),
                },
            );
        }) {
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

    if !state.begin_task("Applying Patch", "Preparing patch session...") {
        return;
    }
    let tx = state.sender();
    let ctx = ctx.clone();

    thread::spawn(move || {
        let _done = DoneGuard::new(tx.clone(), ctx.clone());
        let pack = match existing_pack {
            Some(p) => p,
            None => {
                send_msg(
                    &tx,
                    &ctx,
                    WorkerMsg::Progress {
                        fraction: Some(0.01),
                        detail: format!("Loading {}...", data_zip.display()),
                    },
                );
                match load_and_validate_pack(&data_zip) {
                    Ok((p, summary)) => {
                        send_msg(
                            &tx,
                            &ctx,
                            WorkerMsg::Log(format!(
                                "Loaded {} ({} entries, {} graphics, {} UI layouts, {} optional mods)",
                                data_zip.display(),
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
                                pack: Box::new(p.clone()),
                                summary,
                            },
                        );
                        p
                    }
                    Err(msg) => {
                        send_msg(&tx, &ctx, WorkerMsg::Log(msg));
                        return;
                    }
                }
            }
        };

        let overlay = match overlay_path {
            None => None,
            Some(path) => match load_overlay_file(&path) {
                Ok(p) => {
                    send_msg(
                        &tx,
                        &ctx,
                        WorkerMsg::Log(format!("Using overlay: {}", p.describe())),
                    );
                    Some(p)
                }
                Err(e) => {
                    send_msg(
                        &tx,
                        &ctx,
                        WorkerMsg::Log(format!("Failed to load overlay pack: {e}")),
                    );
                    return;
                }
            },
        };

        let state_dir = default_state_dir(&game);
        let engine = PatchEngine::new(&game, &state_dir);
        let tx_prog = tx.clone();
        let ctx_prog = ctx.clone();

        match engine.apply_with_overlay_and_progress(&pack, overlay.as_ref(), &opts, |ev| {
            send_msg(
                &tx_prog,
                &ctx_prog,
                WorkerMsg::Progress {
                    fraction: Some(ev.fraction),
                    detail: ev.message,
                },
            );
        }) {
            Ok(rep) => send_msg(
                &tx,
                &ctx,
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
            ),
            Err(e) => send_msg(&tx, &ctx, WorkerMsg::Log(format!("Apply failed: {e}"))),
        }
    });
}

pub fn start_restore(state: &mut AppState, ctx: &egui::Context) {
    let game = PathBuf::from(state.game_dir.trim());
    if !state.begin_task(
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

pub fn start_recover(state: &mut AppState, ctx: &egui::Context) {
    let game = PathBuf::from(state.game_dir.trim());
    if !state.begin_task(
        "Recovering Patch",
        "Rolling back interrupted WAL transaction...",
    ) {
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
                WorkerMsg::Log(format!("Recovered {n} file(s) from WAL journal.")),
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
