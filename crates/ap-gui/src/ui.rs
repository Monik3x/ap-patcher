use crate::state::{AppState, PathField, Tab};
use crate::worker;
use ap_core::catalog::KNOWN_MOD_FEATURES;
use ap_core::settings::detect_game_dir;
use ap_core::sources::KNOWN_TRANSLATION_SOURCES;
use eframe::egui;

pub fn render_top_bar(state: &mut AppState, ctx: &egui::Context) {
    egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
        ui.horizontal(|ui| {
            ui.heading("Azur Promilia Open-Source Patcher");
            ui.separator();
            ui.selectable_value(&mut state.tab, Tab::Translation, "Translation");
            ui.selectable_value(&mut state.tab, Tab::Mods, "Mods");
            ui.selectable_value(&mut state.tab, Tab::Diagnostics, "Diagnostics");
        });
    });
}

pub fn render_log_panel(state: &mut AppState, ctx: &egui::Context) {
    egui::TopBottomPanel::bottom("log_panel")
        .resizable(true)
        .default_height(170.0)
        .min_height(130.0)
        .show(ctx, |ui| {
            if let Some(task) = &state.busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.strong(&task.title);
                    ui.label(&task.detail);
                });
                if let Some(frac) = task.fraction {
                    ui.add(
                        egui::ProgressBar::new(frac.clamp(0.0, 1.0))
                            .show_percentage()
                            .animate(true),
                    );
                }
                ui.separator();
            }

            ui.horizontal(|ui| {
                ui.strong("Activity log");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Clear").clicked() {
                        state.log_text.clear();
                    }
                    if ui.small_button("Copy All").clicked() {
                        ctx.copy_text(state.log_text.clone());
                    }
                });
            });

            egui::ScrollArea::vertical()
                .id_salt("activity_log_scroll")
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    // Passing `&mut &str` gives a read-only TextEdit with full cross-line
                    // drag selection, scroll-safe highlights, Ctrl+A, and Ctrl+C.
                    let mut view: &str = state.log_text.as_str();
                    ui.add(
                        egui::TextEdit::multiline(&mut view)
                            .id_salt("activity_log_text")
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .desired_rows(6),
                    );
                });
        });
}

pub fn render_central_panel(state: &mut AppState, ctx: &egui::Context) {
    let busy = state.actions_blocked();
    let valid_game = state.valid_game_dir;

    egui::CentralPanel::default().show(ctx, |ui| match state.tab {
        Tab::Translation => render_translation_tab(state, ctx, ui, busy, valid_game),
        Tab::Mods => render_mods_tab(state, ui, busy),
        Tab::Diagnostics => render_diagnostics_tab(state, ctx, ui, busy),
    });
}

fn render_translation_tab(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    busy: bool,
    valid_game: bool,
) {
    ui.heading("Game & Translation Data");
    ui.add_space(4.0);

    egui::Grid::new("paths_grid")
        .num_columns(3)
        .spacing([8.0, 6.0])
        .show(ui, |ui| {
            ui.label("Game folder:");
            if ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut state.game_dir)
                        .desired_width(380.0)
                        .hint_text(r"D:\Games\YostarGames\AZUPRO_JP"),
                )
                .changed()
            {
                state.refresh_valid_game_dir();
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("Browse..."))
                    .clicked()
                {
                    worker::spawn_path_picker(state, ctx, PathField::GameDir);
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Auto-Detect"))
                    .clicked()
                {
                    match detect_game_dir() {
                        Some(p) => {
                            let s = p.to_string_lossy().into_owned();
                            state.game_dir = s.clone();
                            state.refresh_valid_game_dir();
                            state.log(format!("Auto-detected game folder: {s}"));
                        }
                        None => {
                            state.log("Could not auto-detect AZUPRO_JP. Use Browse... to pick the folder containing GameAssembly.dll.");
                        }
                    }
                }
            });
            ui.end_row();

            ui.label("Base pack (.zip):");
            if ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut state.data_zip).desired_width(380.0),
                )
                .changed()
            {
                state.on_data_zip_changed();
            }
            if ui
                .add_enabled(!busy, egui::Button::new("Browse..."))
                .clicked()
            {
                worker::spawn_path_picker(state, ctx, PathField::DataZip);
            }
            ui.end_row();

            ui.label("Translation source:");
            let current_desc = state.selected_source.descriptor();
            let mut next_source = state.selected_source;
            let mut next_lang = state.selected_language.clone();
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("translation_source_combo")
                        .width(240.0)
                        .selected_text(current_desc.name)
                        .show_ui(ui, |ui| {
                            for desc in KNOWN_TRANSLATION_SOURCES {
                                ui.selectable_value(&mut next_source, desc.id, desc.name);
                            }
                        });
                    ui.label("Language:");
                    egui::ComboBox::from_id_salt("translation_lang_combo")
                        .width(80.0)
                        .selected_text(&next_lang)
                        .show_ui(ui, |ui| {
                            for lang in current_desc.languages {
                                ui.selectable_value(&mut next_lang, (*lang).to_string(), *lang);
                            }
                        });
                });
            });
            if next_source != state.selected_source {
                state.select_source(next_source);
            } else if next_lang != state.selected_language {
                state.select_language(next_lang);
            }
            ui.label(format!("License: {}", state.selected_source.descriptor().license));
            ui.end_row();

            ui.label("Overlay pack (.gz):");
            let mut overlay_buf = state.lang_pack.clone();
            if ui
                .add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut overlay_buf)
                        .desired_width(380.0)
                        .hint_text("Optional (.language-pack.json.gz or .source-pack.json.gz)"),
                )
                .changed()
            {
                state.set_custom_overlay_path(overlay_buf);
            }
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, egui::Button::new("Browse..."))
                    .clicked()
                {
                    worker::spawn_path_picker(state, ctx, PathField::LangPack);
                }
                if !state.lang_pack.is_empty()
                    && ui.add_enabled(!busy, egui::Button::new("Clear")).clicked()
                {
                    state.set_custom_overlay_path(String::new());
                }
            });
            ui.end_row();
        });

    let active_desc = state.selected_source.descriptor();
    ui.add_space(2.0);
    if state.is_custom_overlay() {
        ui.small("Custom overlay file active (overrides source dropdown). Clear to return to managed sources.");
    } else {
        ui.small(format!("{} {}", active_desc.summary, active_desc.caveat));
        if state.needs_overlay_sync() && !state.can_apply_overlay() {
            ui.colored_label(
                egui::Color32::from_rgb(230, 160, 60),
                format!(
                    "Click 'Sync Selected Source' to download {} [{}] before applying.",
                    active_desc.name, state.selected_language
                ),
            );
        }
    }

    ui.add_space(4.0);
    if valid_game {
        ui.colored_label(
            egui::Color32::from_rgb(76, 175, 80),
            "Valid Azur Promilia JP installation found.",
        );
    } else {
        ui.colored_label(
            egui::Color32::from_rgb(230, 160, 60),
            "Select the AZUPRO_JP folder containing GameAssembly.dll and AzurPromiliaJP_Data.",
        );
    }

    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!busy, egui::Button::new("Load Local Base Zip"))
            .clicked()
        {
            worker::start_load_local_zip(state, ctx);
        }
        if ui
            .add_enabled(!busy, egui::Button::new("Sync Base Pack (Lani27)"))
            .clicked()
        {
            worker::start_sync_from_github(state, ctx);
        }
        if state.needs_overlay_sync()
            && ui
                .add_enabled(
                    !busy,
                    egui::Button::new(format!(
                        "Sync Selected Source ({} [{}])",
                        state.selected_source, state.selected_language
                    )),
                )
                .clicked()
        {
            worker::start_sync_selected_source(state, ctx);
        }
    });

    if state.pack_summary.is_some() || state.overlay_summary.is_some() {
        ui.add_space(8.0);
        ui.group(|ui| {
            if let Some(summary) = &state.pack_summary {
                ui.label(format!(
                    "Base pack: {} | Revision: {} | Entries: {} | Graphics: {} | UI Layouts: {} | Mods: {} | News: {}",
                    summary.language,
                    summary.revision,
                    summary.total_entries,
                    summary.graphics_count,
                    summary.ui_layouts_count,
                    summary.optional_mods_count,
                    summary.news_articles_count
                ));
            }
            if let Some(ov) = &state.overlay_summary {
                ui.label(format!("Active overlay: {ov}"));
            }
        });
    }

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let apply_btn = egui::Button::new("Apply Patch").min_size(egui::vec2(120.0, 32.0));
        if ui
            .add_enabled(!busy && valid_game && state.can_apply_overlay(), apply_btn)
            .clicked()
        {
            worker::start_apply_patch(state, ctx);
        }

        let restore_btn = egui::Button::new("Restore Japanese").min_size(egui::vec2(120.0, 32.0));
        if ui.add_enabled(!busy && valid_game, restore_btn).clicked() {
            worker::start_restore(state, ctx);
        }

        let recover_btn =
            egui::Button::new("Recover Interrupted Patch").min_size(egui::vec2(150.0, 32.0));
        if ui.add_enabled(!busy && valid_game, recover_btn).clicked() {
            worker::start_recover(state, ctx);
        }
    });
}

fn render_mods_tab(state: &mut AppState, ui: &mut egui::Ui, busy: bool) {
    ui.add_enabled_ui(!busy, |ui| {
        ui.heading("Visual, UI & Camera Mods");
        ui.checkbox(
            &mut state.enable_ui_layouts,
            "Apply UI layout auto-sizing & wrapping fixes",
        );
        ui.checkbox(
            &mut state.enable_graphics,
            "Replace Japanese UI textures with English artwork",
        );
        ui.checkbox(
            &mut state.enable_full_text,
            "Full-text camera hook (requires managed HybridCLR helper in LocalLow)",
        );
        ui.checkbox(
            &mut state.enable_news_cache,
            "Translate public JP announcements into HTTPCache",
        );
        ui.separator();

        for (id, label) in KNOWN_MOD_FEATURES {
            let mut checked = state.selected_features.contains(*id);
            if ui.checkbox(&mut checked, *label).changed() {
                if checked {
                    state.selected_features.insert((*id).to_string());
                } else {
                    state.selected_features.remove(*id);
                }
            }
        }

        ui.separator();
        ui.heading("Engine & Rendering Settings");
        ui.checkbox(
            &mut state.async_shaders,
            "DX11 Async Shader Compilation (boot.config)",
        );
        ui.checkbox(&mut state.disable_taa, "Disable TAA (Windows PlayerPrefs)");

        ui.horizontal(|ui| {
            ui.checkbox(
                &mut state.mob_distance_enabled,
                "Increase Mob Rendering Distance:",
            );
            ui.add_enabled(
                state.mob_distance_enabled,
                egui::Slider::new(&mut state.mob_distance_delta, 0..=250).prefix("+"),
            );
        });
    });
}

fn render_diagnostics_tab(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    busy: bool,
) {
    ui.heading("Verification & Self-Test");
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                !busy,
                egui::Button::new("Run Synthetic End-to-End Self-Test"),
            )
            .clicked()
        {
            worker::start_self_test(state, ctx);
        }

        if ui
            .add_enabled(!busy, egui::Button::new("Verify Live JP News (first 5)"))
            .clicked()
        {
            worker::start_verify_news(state, ctx);
        }
    });
}
