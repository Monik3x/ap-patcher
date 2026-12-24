pub mod companion;
mod diagnostics;
use crate::companion::DockView;
use crate::state::{AppState, InstallStatus, PathField, Tab, UpdateState};
use crate::theme::{self, palette, Tone};
use crate::worker;
use ap_core::catalog::KNOWN_MOD_FEATURES;
use ap_core::hotfix::{CAPTURE_BOOK_RANGE_LIMITS, EGG_HUD_RANGE_LIMITS, HUD_RANGE_LIMITS};
use ap_core::settings::detect_game_dir;
use ap_core::sources::KNOWN_TRANSLATION_SOURCES;
pub use diagnostics::render_build_notice;
use eframe::egui::{self, Align, FontId, Layout, Margin, RichText, Ui, Vec2};

pub fn render_top_bar(state: &mut AppState, ctx: &egui::Context) {
    let frame = egui::Frame::new()
        .fill(palette::CHROME)
        .inner_margin(Margin::symmetric(20, 9));

    egui::TopBottomPanel::top("top_bar")
        .frame(frame)
        .show_separator_line(false)
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                if theme::nav_tab(ui, state.tab == Tab::Translation, "Translation", None).clicked()
                {
                    state.tab = Tab::Translation;
                }

                let mods_count = state.extra_mods_count();
                let mods_badge = (mods_count > 0).then(|| mods_count.to_string());
                if theme::nav_tab(ui, state.tab == Tab::Mods, "Mods", mods_badge.as_deref())
                    .clicked()
                {
                    state.tab = Tab::Mods;
                }

                if theme::nav_tab(ui, state.tab == Tab::Diagnostics, "Diagnostics", None).clicked()
                {
                    state.tab = Tab::Diagnostics;
                }

                if theme::nav_tab(ui, state.tab == Tab::Companion, "Launcher", None).clicked() {
                    state.tab = Tab::Companion;
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let blocked = state.actions_blocked();
                    if state.attach_mode {
                        if theme::quiet_button(ui, true, "×")
                            .on_hover_text("Close the launcher companion")
                            .clicked()
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        if theme::quiet_button(ui, true, "Collapse").clicked() {
                            state.dock_view = DockView::Bar;
                        }
                    } else {
                        let dock = theme::quiet_button(ui, !blocked, "Dock to Launcher");
                        if dock.clicked() {
                            worker::dock_to_launcher(state, ctx);
                        } else if blocked {
                            dock.on_disabled_hover_text("Available when no task is running.");
                        }
                    }

                    if let UpdateState::Available(rel) = &state.update_status {
                        let label = format!("Update v{}", rel.version);
                        if theme::accent_surface_button(ui, !blocked, &label).clicked() {
                            worker::start_self_update(state, ctx);
                        }
                    } else {
                        let version = theme::quiet_button(
                            ui,
                            !state.is_checking_update(),
                            concat!("v", env!("CARGO_PKG_VERSION")),
                        )
                        .on_hover_text(companion::update_status_text(state));
                        if version.clicked() {
                            worker::start_check_updates(state, ctx);
                        }
                    }

                    let (label, tone) = diagnostics::status_badge(state.install_status);
                    theme::status_badge(ui, label, tone);

                    if state.attach_mode {
                        // The companion window is frameless; empty top-bar space moves it.
                        let rest = ui.available_rect_before_wrap();
                        let drag = ui.interact(
                            rest,
                            ui.id().with("companion_drag"),
                            egui::Sense::click_and_drag(),
                        );
                        if drag.drag_started() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                    }
                });
            });
            theme::panel_edge_stroke(ui, false);
        });
}

pub fn render_log_panel(state: &mut AppState, ctx: &egui::Context) {
    let frame = egui::Frame::new()
        .fill(palette::TERMINAL_BG)
        .inner_margin(Margin::symmetric(20, 10));

    let mut panel = egui::TopBottomPanel::bottom("log_panel")
        .frame(frame)
        .show_separator_line(false);

    if state.log_expanded {
        panel = panel.resizable(true).default_height(116.0).min_height(92.0);
    } else {
        panel = panel.resizable(false);
    }

    panel.show(ctx, |ui| {
        theme::panel_edge_stroke(ui, true);
        ui.horizontal(|ui| {
            if theme::disclosure_toggle(
                ui,
                state.log_expanded,
                "Activity Log",
                palette::TEXT_SECONDARY,
            )
            .clicked()
            {
                state.log_expanded = !state.log_expanded;
            }

            if !state.log_expanded {
                egui::Frame::NONE
                    .inner_margin(Margin {
                        top: 5,
                        ..Margin::ZERO
                    })
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(state.latest_log_line())
                                    .font(FontId::monospace(12.0))
                                    .color(palette::TEXT_MUTED),
                            )
                            .truncate(),
                        );
                    });
            } else {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if theme::quiet_button(ui, !state.log_text.is_empty(), "Clear").clicked() {
                        state.log_text.clear();
                    }
                    if theme::quiet_button(ui, !state.log_text.is_empty(), "Copy").clicked() {
                        ctx.copy_text(state.log_text.clone());
                    }
                });
            }
        });

        if state.log_expanded {
            ui.add_space(5.0);
            egui::ScrollArea::vertical()
                .id_salt("activity_log_scroll")
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let mut view: &str = state.log_text.as_str();
                    ui.add(
                        egui::TextEdit::multiline(&mut view)
                            .id_salt("activity_log_text")
                            .frame(false)
                            .font(FontId::monospace(12.5))
                            .text_color(palette::TEXT_SECONDARY)
                            .desired_width(f32::INFINITY)
                            .desired_rows(4),
                    );
                });
        }
    });

    if let Some(task) = &state.busy {
        let progress_frame = egui::Frame::new()
            .fill(palette::CHROME)
            .inner_margin(Margin::symmetric(20, 10));

        egui::TopBottomPanel::bottom("progress_panel")
            .frame(progress_frame)
            .show_separator_line(false)
            .show(ctx, |ui| {
                theme::panel_edge_stroke(ui, true);
                ui.horizontal(|ui| {
                    ui.label(theme::semibold_text(&task.title, 13.5, palette::TEXT));
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&task.detail)
                                .size(13.0)
                                .color(palette::TEXT_MUTED),
                        )
                        .truncate(),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let status_text = match task.fraction {
                            Some(f) => format!("{:.0}%", (f.clamp(0.0, 1.0) * 100.0)),
                            None => "Working...".into(),
                        };
                        ui.label(
                            RichText::new(status_text)
                                .font(FontId::monospace(12.5))
                                .color(palette::ACCENT_SURFACE_FG),
                        );
                    });
                });
                ui.add_space(6.0);
                theme::progress_bar(ui, task.fraction);
            });
    }
}

pub fn render_central_panel(state: &mut AppState, ctx: &egui::Context) {
    let busy = state.actions_blocked();
    let valid_game = state.valid_game_dir;

    if state.tab == Tab::Translation && !state.is_busy() {
        render_translation_action_bar(state, ctx, busy, valid_game);
    }

    let frame = egui::Frame::new()
        .fill(palette::CANVAS)
        .inner_margin(Margin::symmetric(22, 14));

    egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
        if state.tab == Tab::Diagnostics {
            diagnostics::render(state, ctx, ui);
            return;
        }
        egui::ScrollArea::vertical()
            .id_salt("main_content_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| match state.tab {
                Tab::Translation => render_translation_tab(state, ctx, ui, busy, valid_game),
                Tab::Mods => render_mods_tab(state, ui, busy),
                Tab::Companion => companion::render_launcher_tab(state, ctx, ui, busy),
                Tab::Diagnostics => unreachable!(),
            });
    });
}

fn render_translation_action_bar(
    state: &mut AppState,
    ctx: &egui::Context,
    busy: bool,
    valid_game: bool,
) {
    let frame = egui::Frame::new()
        .fill(palette::CHROME)
        .inner_margin(Margin::symmetric(22, 11));

    egui::TopBottomPanel::bottom("translation_action_bar")
        .frame(frame)
        .show_separator_line(false)
        .show(ctx, |ui| {
            theme::panel_edge_stroke(ui, true);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if state.install_status == InstallStatus::Interrupted {
                        ui.label(theme::semibold_text(
                            "Interrupted patch journal detected",
                            13.0,
                            palette::WARNING_FG,
                        ));
                        ui.label(
                            RichText::new("Recover the previous transaction before applying.")
                                .size(12.0)
                                .color(palette::TEXT_MUTED),
                        );
                    } else if state.install_status == InstallStatus::GameUpdated {
                        ui.label(theme::semibold_text(
                            "Game updated since last patch",
                            13.0,
                            palette::WARNING_FG,
                        ));
                        ui.label(
                            RichText::new(
                                "Open Diagnostics to run the recommended workflow or inspect manually.",
                            )
                            .size(12.0)
                            .color(palette::TEXT_MUTED),
                        );
                    } else if !valid_game {
                        ui.label(theme::semibold_text(
                            "Waiting for game folder",
                            13.0,
                            palette::WARNING_FG,
                        ));
                        ui.label(
                            RichText::new("Point to AZUPRO_JP to enable patching.")
                                .size(12.0)
                                .color(palette::TEXT_MUTED),
                        );
                    } else if state.needs_overlay_sync() && !state.can_apply_overlay() {
                        ui.label(theme::semibold_text(
                            format!(
                                "Sync {} [{}] first",
                                state.selected_source.descriptor().name,
                                state.selected_language
                            ),
                            13.0,
                            palette::WARNING_FG,
                        ));
                        ui.label(
                            RichText::new("Download the selected overlay pack above to apply.")
                                .size(12.0)
                                .color(palette::TEXT_MUTED),
                        );
                    } else {
                        let target_desc = if state.is_custom_overlay() {
                            "Custom overlay pack".to_string()
                        } else {
                            format!(
                                "{} · {}",
                                state.selected_source.descriptor().name,
                                state.selected_language
                            )
                        };
                        ui.label(theme::semibold_text(target_desc, 13.0, palette::TEXT));

                        let extra = state.extra_mods_count();
                        let (sub, sub_color) =
                            if !state.base_zip_exists() && state.loaded_pack.is_none() {
                                (
                                    "Base pack missing locally — click Sync Base Pack above"
                                        .to_string(),
                                    palette::WARNING_FG,
                                )
                            } else if extra > 0 {
                                (
                                    format!("Ready to patch ({extra} optional mod(s) enabled)"),
                                    palette::TEXT_MUTED,
                                )
                            } else {
                                ("Ready to patch".into(), palette::TEXT_MUTED)
                            };
                        ui.label(RichText::new(sub).size(12.0).color(sub_color));
                    }
                });

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    if state.install_status == InstallStatus::Interrupted {
                        if theme::primary_button(ui, !busy && valid_game, "Recover Patch").clicked()
                        {
                            worker::start_recover(state, ctx);
                        }
                    } else {
                        let has_receipt = state.install_status == InstallStatus::Patched
                            || state
                                .inspection()
                                .is_some_and(|s| s.installed_receipt.is_some());
                        if state.install_status == InstallStatus::GameUpdated {
                            if theme::primary_button(ui, !busy, "Open Diagnostics").clicked() {
                                state.tab = Tab::Diagnostics;
                            }
                        } else {
                            let can_apply = !busy && valid_game && state.can_apply_overlay();
                            let apply_label = if has_receipt {
                                "Reapply Patch"
                            } else {
                                "Apply Patch"
                            };
                            let apply_resp = theme::primary_button(ui, can_apply, apply_label);
                            if apply_resp.clicked() {
                                worker::start_apply_patch(state, ctx);
                            } else if !can_apply && !busy {
                                apply_resp.on_disabled_hover_text(if !valid_game {
                                    "Select a valid AZUPRO_JP installation folder first."
                                } else {
                                    "Sync the selected translation source before applying."
                                });
                            }
                        }

                        let can_restore = !busy && has_receipt;
                        let restore_resp =
                            theme::secondary_action_button(ui, can_restore, "Restore Japanese");
                        if restore_resp.clicked() {
                            worker::start_restore(state, ctx);
                        } else if !can_restore && !busy {
                            restore_resp.on_disabled_hover_text(
                                "Available after a patch receipt is installed.",
                            );
                        }
                    }
                });
            });
        });
}

fn render_translation_tab(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut Ui,
    busy: bool,
    valid_game: bool,
) {
    ui.spacing_mut().item_spacing.y = 11.0;

    // 1. Game Installation
    theme::section(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.horizontal(|ui| {
            theme::section_eyebrow(ui, "Game Installation");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::quiet_button(ui, !busy, "Auto-Detect").clicked() {
                    match detect_game_dir() {
                        Some(p) => {
                            let s = p.to_string_lossy().into_owned();
                            state.game_dir = s.clone();
                            state.refresh_valid_game_dir();
                            state.log(format!("Auto-detected game folder: {s}"));
                        }
                        None => {
                            state.log("Could not auto-detect AZUPRO_JP. Use the folder icon to pick the folder containing GameAssembly.dll.");
                        }
                    }
                }
            });
        });

        let game_input = theme::path_input(
            ui,
            !busy,
            &mut state.game_dir,
            r"D:\Games\YostarGames\AZUPRO_JP",
            "Browse for game folder",
            false,
        );
        if game_input.changed {
            state.refresh_valid_game_dir();
        }
        if game_input.browse_clicked {
            worker::spawn_path_picker(state, ctx, PathField::GameDir);
        }

        if !valid_game {
            ui.label(
                RichText::new(
                    "Select the AZUPRO_JP folder containing GameAssembly.dll and AzurPromiliaJP_Data.",
                )
                .size(12.5)
                .color(palette::WARNING_FG),
            );
        }
    });

    // 2. Translation Source & Language
    ui.add_space(2.0);
    theme::section(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        let current_desc = state.selected_source.descriptor();

        ui.horizontal(|ui| {
            theme::section_eyebrow(ui, "Translation Source");
            if state.is_custom_overlay() {
                if theme::quiet_button(ui, !busy, "Clear Custom").clicked() {
                    state.set_custom_overlay_path(String::new());
                }
                theme::status_badge(ui, "Custom Overlay Active", Tone::Accent);
            } else {
                ui.label(
                    RichText::new(format!("License: {}", current_desc.license))
                        .size(12.0)
                        .color(palette::TEXT_MUTED),
                );
            }
        });

        let mut next_source = state.selected_source;
        let mut next_lang = state.selected_language.clone();

        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                egui::ComboBox::from_id_salt("translation_source_combo")
                    .width(248.0)
                    .selected_text(current_desc.name)
                    .show_ui(ui, |ui| {
                        for desc in KNOWN_TRANSLATION_SOURCES {
                            ui.selectable_value(&mut next_source, desc.id, desc.name);
                        }
                    });

                ui.add_space(4.0);
                for lang in current_desc.languages {
                    let selected = !state.is_custom_overlay() && next_lang == *lang;
                    if theme::choice_chip(ui, !busy, selected, lang).clicked() {
                        next_lang = (*lang).to_string();
                    }
                }
            });
        });

        if next_source != state.selected_source {
            state.select_source(next_source);
        } else if next_lang != state.selected_language {
            state.select_language(next_lang);
        }

        let active_desc = state.selected_source.descriptor();
        if state.is_custom_overlay() {
            ui.label(
                RichText::new(format!("Using custom overlay file: {}", state.lang_pack))
                    .size(12.5)
                    .color(palette::TEXT_SECONDARY),
            );
        } else {
            let summary_resp = ui.label(
                RichText::new(active_desc.summary)
                    .size(12.5)
                    .color(palette::TEXT_MUTED),
            );
            let mut hover = format!(
                "{}\n\nSync method: {}",
                active_desc.caveat, active_desc.sync_method
            );
            if let Some(sha) = active_desc.pinned_commit {
                hover.push_str(&format!("\nPinned commit: {}", &sha[..10.min(sha.len())]));
            }
            summary_resp.on_hover_text(hover);
        }

        ui.add_space(2.0);

        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), ui.spacing().interact_size.y),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                if state.needs_overlay_sync() {
                    let sync_label = format!(
                        "Sync {} [{}]",
                        state.selected_source, state.selected_language
                    );
                    let resp = if !state.can_apply_overlay() {
                        theme::accent_surface_button(ui, !busy, &sync_label)
                    } else {
                        theme::quiet_button(ui, !busy, &sync_label)
                    };
                    if resp.clicked() {
                        worker::start_sync_selected_source(state, ctx);
                    }
                }

                let base_sync_resp = if !state.base_zip_exists() {
                    theme::accent_surface_button(ui, !busy, "Sync Base Pack")
                } else {
                    theme::quiet_button(ui, !busy, "Sync Base Pack")
                };
                if base_sync_resp.clicked() {
                    worker::start_sync_from_github(state, ctx);
                }

                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    if let Some(summary) = &state.pack_summary {
                        ui.label(
                            RichText::new(format!(
                                "{} entries  ·  {} graphics  ·  {} UI layouts  ·  {} mods",
                                summary.total_entries,
                                summary.graphics_count,
                                summary.ui_layouts_count,
                                summary.optional_mods_count,
                            ))
                            .size(12.5)
                            .color(palette::TEXT_SECONDARY),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Base rev {}", summary.revision))
                                    .size(12.0)
                                    .color(palette::TEXT_MUTED),
                            )
                            .truncate(),
                        );
                    } else {
                        let status = if state.base_zip_exists() {
                            RichText::new(format!("Base pack ready: {}", state.data_zip))
                                .color(palette::TEXT_SECONDARY)
                        } else {
                            RichText::new("Base pack (english-data.zip) not found locally.")
                                .color(palette::WARNING_FG)
                        };
                        let label = egui::Label::new(status.size(12.5)).truncate();
                        if state.overlay_summary.is_some()
                            || (state.needs_overlay_sync() && state.can_apply_overlay())
                        {
                            ui.add(label);
                        } else {
                            ui.horizontal(|ui| ui.add(label));
                        }
                    }

                    if let Some(ov) = &state.overlay_summary {
                        ui.label(
                            RichText::new(format!("Overlay: {ov}"))
                                .size(12.0)
                                .color(palette::TEXT_MUTED),
                        );
                    } else if state.needs_overlay_sync() && state.can_apply_overlay() {
                        ui.label(
                            RichText::new(format!(
                                "Overlay cached: {} [{}]",
                                state.selected_source, state.selected_language
                            ))
                            .size(12.0)
                            .color(palette::SUCCESS_FG),
                        );
                    }
                });
            },
        );
    });

    theme::divider(ui);

    // 3. Collapsible Advanced Pack & Overlay Paths
    let expanded = state.show_advanced_paths || state.is_custom_overlay();
    ui.horizontal(|ui| {
        if theme::disclosure_toggle(
            ui,
            expanded,
            "Custom pack & overlay paths",
            palette::TEXT_SECONDARY,
        )
        .clicked()
        {
            state.show_advanced_paths = !expanded;
        }
        if !expanded {
            ui.label(
                RichText::new("Base .zip path, local inspect, and custom .gz overlays")
                    .size(12.0)
                    .color(palette::TEXT_DISABLED),
            );
        }
    });

    if expanded {
        theme::section(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;

            ui.horizontal(|ui| {
                theme::section_eyebrow(ui, "Base Pack (.zip)");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::quiet_button(ui, !busy, "Load & Inspect").clicked() {
                        worker::start_load_local_zip(state, ctx);
                    }
                });
            });
            let zip_input = theme::path_input(
                ui,
                !busy,
                &mut state.data_zip,
                "english-data.zip",
                "Browse for base pack (.zip)",
                false,
            );
            if zip_input.changed {
                state.on_data_zip_changed();
            }
            if zip_input.browse_clicked {
                worker::spawn_path_picker(state, ctx, PathField::DataZip);
            }

            ui.add_space(4.0);

            theme::section_eyebrow(ui, "Custom Overlay Pack (.gz)");
            let mut overlay_buf = state.lang_pack.clone();
            let ov_input = theme::path_input(
                ui,
                !busy,
                &mut overlay_buf,
                "Optional (.language-pack.json.gz or .source-pack.json.gz)",
                "Browse for custom overlay (.gz)",
                !state.lang_pack.is_empty(),
            );
            if ov_input.changed {
                state.set_custom_overlay_path(overlay_buf);
            }
            if ov_input.clear_clicked {
                state.set_custom_overlay_path(String::new());
            }
            if ov_input.browse_clicked {
                worker::spawn_path_picker(state, ctx, PathField::LangPack);
            }
        });
    }
}

fn render_mods_tab(state: &mut AppState, ui: &mut Ui, busy: bool) {
    ui.spacing_mut().item_spacing.y = 14.0;

    ui.add_enabled_ui(!busy, |ui| {
        theme::section(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;
            theme::section_eyebrow(ui, "Translation & UI Enhancements");
            ui.add_space(2.0);
            theme::checkbox(
                ui,
                &mut state.enable_ui_layouts,
                "Apply UI layout auto-sizing & wrapping fixes",
            );
            theme::checkbox(
                ui,
                &mut state.enable_graphics,
                "Replace Japanese UI textures with English artwork",
            );
            theme::checkbox(
                ui,
                &mut state.enable_news_cache,
                "Translate public JP announcements into HTTPCache",
            );
            ui.add_enabled_ui(!state.full_text_locked(), |ui| {
                theme::checkbox(
                    ui,
                    &mut state.enable_full_text,
                    "Full-text camera hook (requires managed HybridCLR helper in LocalLow)",
                );
            });
        });

        theme::divider(ui);

        theme::section(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;
            theme::section_eyebrow(ui, "Camera & Comfort Mods");
            ui.add_space(2.0);
            egui::Grid::new("comfort_mods_grid")
                .num_columns(2)
                .min_row_height(0.0)
                .spacing([28.0, 7.0])
                .show(ui, |ui| {
                    for (idx, (id, label)) in KNOWN_MOD_FEATURES.iter().enumerate() {
                        let mut checked = state.selected_features.contains(*id);
                        if theme::checkbox(ui, &mut checked, label).changed() {
                            if checked {
                                state.selected_features.insert((*id).to_string());
                            } else {
                                state.selected_features.remove(*id);
                            }
                        }
                        if idx % 2 == 1 {
                            ui.end_row();
                        }
                    }
                    if KNOWN_MOD_FEATURES.len() % 2 == 1 {
                        ui.end_row();
                    }
                });
        });

        theme::divider(ui);

        theme::section(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 7.0;
            theme::section_eyebrow(ui, "Engine & Rendering");
            ui.add_space(2.0);
            theme::checkbox(
                ui,
                &mut state.async_shaders,
                "DX11 Async Shader Compilation (boot.config)",
            );
            theme::checkbox(
                ui,
                &mut state.disable_taa,
                "Disable TAA (Windows PlayerPrefs)",
            );

            ui.horizontal(|ui| {
                theme::checkbox(
                    ui,
                    &mut state.mob_distance_enabled,
                    "Increase Mob Rendering Distance",
                );
                ui.add_space(8.0);
                ui.add_enabled(
                    state.mob_distance_enabled,
                    egui::Slider::new(&mut state.mob_distance_delta, 0..=250).prefix("+"),
                );
            });
        });

        theme::divider(ui);

        theme::section(ui, |ui| render_kibo_hud_section(state, ui));
    });
}

fn render_kibo_hud_section(state: &mut AppState, ui: &mut Ui) {
    ui.spacing_mut().item_spacing.y = 7.0;
    theme::section_eyebrow(ui, "Kibo HUD Overlays (HybridCLR)");
    if state.kibo_hud.any_enabled() || state.enable_full_text {
        ui.label(
            RichText::new("Cannot be used together with the full-text camera hook.")
                .size(12.0)
                .color(palette::TEXT_MUTED),
        );
    }
    ui.add_space(2.0);
    ui.add_enabled_ui(!state.kibo_hud_locked(), |ui| {
        let kibo = &mut state.kibo_hud;
        for (enabled, label, meters, limits) in [
            (
                &mut kibo.hud_range,
                "Show special Kibo on the HUD from farther away",
                &mut kibo.hud_range_m,
                HUD_RANGE_LIMITS,
            ),
            (
                &mut kibo.capture_book,
                "Mark nearby Kibo not yet caught 5 times",
                &mut kibo.capture_book_range_m,
                CAPTURE_BOOK_RANGE_LIMITS,
            ),
            (
                &mut kibo.egg_hud,
                "Mark Kibo eggs in the open world",
                &mut kibo.egg_hud_range_m,
                EGG_HUD_RANGE_LIMITS,
            ),
        ] {
            ui.horizontal(|ui| {
                theme::checkbox(ui, enabled, label);
                ui.add_space(8.0);
                ui.add_enabled(
                    *enabled,
                    egui::Slider::new(meters, limits)
                        .logarithmic(true)
                        .suffix(" m"),
                );
            });
        }
        theme::checkbox(
            ui,
            &mut kibo.debug_log,
            "Write Kibo HUD diagnostics to Player.log",
        );
    });
}
