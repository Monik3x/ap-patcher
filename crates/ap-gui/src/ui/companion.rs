use super::diagnostics;
use crate::companion::DockView;
use crate::state::{AppState, DiagnosticAction, InstallStatus, PathField, Tab, UpdateState};
use crate::theme::{self, palette};
use crate::worker;
use ap_core::settings::detect_launcher_exe;
use eframe::egui::{self, Align, Layout, Margin, RichText, Stroke, Ui};
use std::path::Path;

const NOTES_PREVIEW_CHARS: usize = 600;

pub(super) fn update_status_text(state: &AppState) -> String {
    match &state.update_status {
        UpdateState::Idle => "Click to check GitHub for a newer patcher.".into(),
        UpdateState::Checking => "Checking GitHub for updates...".into(),
        UpdateState::UpToDate(latest) => format!("Up to date (latest release v{latest})."),
        UpdateState::Available(rel) => format!("v{} is available.", rel.version),
        UpdateState::Failed(e) => format!("Update check failed: {e}"),
    }
}

fn target_text(state: &AppState) -> String {
    if let Some(task) = &state.busy {
        let percent = task
            .fraction
            .map(|f| format!(" · {:.0}%", f.clamp(0.0, 1.0) * 100.0))
            .unwrap_or_default();
        return format!("{} · {}{percent}", task.title, task.detail);
    }
    if state.is_custom_overlay() {
        "Custom overlay".into()
    } else {
        format!(
            "{} · {}",
            state.selected_source.descriptor().name,
            state.selected_language
        )
    }
}

fn expand_to(state: &mut AppState, tab: Tab) {
    state.tab = tab;
    state.dock_view = DockView::Expanded;
}

/// The single-row strip docked against the launcher.
pub fn render_bar(state: &mut AppState, ctx: &egui::Context) {
    let frame = egui::Frame::new()
        .fill(palette::CHROME)
        .stroke(Stroke::new(1.0_f32, palette::BORDER_STRONG))
        .inner_margin(Margin::symmetric(12, 4));

    egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(theme::semibold_text("AP Patcher", 13.5, palette::TEXT));
            let (label, tone) = diagnostics::status_badge(state.install_status);
            theme::status_badge(ui, label, tone);

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let blocked = state.actions_blocked();

                if theme::quiet_button(ui, true, "×")
                    .on_hover_text("Close the launcher companion")
                    .clicked()
                {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if theme::quiet_button(ui, true, "Expand").clicked() {
                    state.dock_view = DockView::Expanded;
                }

                match state.install_status {
                    InstallStatus::Stock => {
                        if theme::primary_button(ui, !blocked, "Sync & Patch").clicked() {
                            worker::start_sync_and_apply(state, ctx);
                        }
                    }
                    InstallStatus::Patched => {
                        if theme::quiet_button(ui, !blocked, "Sync & Reapply").clicked() {
                            worker::start_sync_and_apply(state, ctx);
                        }
                    }
                    InstallStatus::GameUpdated | InstallStatus::RepairNeeded => {
                        if theme::primary_button(ui, !blocked, "Diagnostics").clicked() {
                            expand_to(state, Tab::Diagnostics);
                        }
                    }
                    InstallStatus::Interrupted => {
                        let can = state.can_diagnose(DiagnosticAction::Recover);
                        if theme::primary_button(ui, can, "Recover").clicked() {
                            worker::start_recover(state, ctx);
                        }
                    }
                    InstallStatus::Invalid => {
                        if theme::primary_button(ui, !blocked, "Setup").clicked() {
                            expand_to(state, Tab::Translation);
                        }
                    }
                }

                if let UpdateState::Available(rel) = &state.update_status {
                    let label = format!("Update v{}", rel.version);
                    if theme::accent_surface_button(ui, !blocked, &label).clicked() {
                        worker::start_self_update(state, ctx);
                    }
                }

                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(target_text(state))
                                .size(12.5)
                                .color(palette::TEXT_MUTED),
                        )
                        .truncate(),
                    );
                });
            });
        });
    });
}

pub fn render_launcher_tab(state: &mut AppState, ctx: &egui::Context, ui: &mut Ui, busy: bool) {
    ui.spacing_mut().item_spacing.y = 11.0;

    theme::section(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 7.0;
        ui.horizontal(|ui| {
            theme::section_eyebrow(ui, "Launcher Companion");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::quiet_button(ui, !busy, "Auto-Detect").clicked() {
                    let game = state.game_dir.trim().to_string();
                    let game = (!game.is_empty()).then(|| Path::new(&game).to_path_buf());
                    match detect_launcher_exe(game.as_deref()) {
                        Some(p) => {
                            state.launcher_exe = p.to_string_lossy().into_owned();
                            state.log(format!("Auto-detected launcher: {}", state.launcher_exe));
                        }
                        None => state.log(
                            "Could not find AZUPRO_JP_Gamelauncher.exe. Use the folder icon to pick it.",
                        ),
                    }
                }
            });
        });

        let input = theme::path_input(
            ui,
            !busy,
            &mut state.launcher_exe,
            r"D:\Games\YostarGames\AZUPRO_JP_Gamelauncher\AZUPRO_JP_Gamelauncher.exe",
            "Browse for AZUPRO_JP_Gamelauncher.exe",
            false,
        );
        if input.browse_clicked {
            worker::spawn_path_picker(state, ctx, PathField::LauncherExe);
        }
        ui.label(
            RichText::new(
                "Docks a slim patcher bar beside the official Yostar launcher. The launcher and its files are never modified.",
            )
            .size(12.5)
            .color(palette::TEXT_MUTED),
        );

        if state.attach_mode {
            if theme::primary_button(ui, true, "Collapse to Launcher Bar").clicked() {
                state.dock_view = DockView::Bar;
            }
        } else {
            let resp = theme::primary_button(ui, !state.actions_blocked(), "Launch & Attach");
            if resp.clicked() {
                worker::dock_to_launcher(state, ctx);
            } else if state.actions_blocked() {
                resp.on_disabled_hover_text("Available when no task is running.");
            }
        }

        ui.add_enabled_ui(!busy, |ui| {
            let mut auto_attach = state.auto_attach_enabled;
            if theme::checkbox(
                ui,
                &mut auto_attach,
                "Auto-attach when Yostar Launcher starts (Windows startup)",
            )
            .changed()
            {
                worker::set_auto_attach(state, auto_attach);
            }
            theme::checkbox(
                ui,
                &mut state.auto_sync_and_patch_on_attach,
                "Auto-sync & patch automatically when stock on attach",
            );
        });
    });

    theme::divider(ui);

    theme::section(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 7.0;
        theme::section_eyebrow(ui, "Patcher Updates");
        ui.horizontal(|ui| {
            ui.label(theme::semibold_text(
                concat!("Current version v", env!("CARGO_PKG_VERSION")),
                13.0,
                palette::TEXT,
            ));
            let color = match state.update_status {
                UpdateState::Available(_) => palette::SUCCESS_FG,
                UpdateState::Failed(_) => palette::WARNING_FG,
                _ => palette::TEXT_MUTED,
            };
            ui.label(
                RichText::new(update_status_text(state))
                    .size(12.5)
                    .color(color),
            );
        });

        if let UpdateState::Available(rel) = &state.update_status {
            let notes = rel.notes.trim();
            if !notes.is_empty() {
                let mut preview: String = notes.chars().take(NOTES_PREVIEW_CHARS).collect();
                if preview.len() < notes.len() {
                    preview.push('…');
                }
                ui.label(
                    RichText::new(preview)
                        .size(12.5)
                        .color(palette::TEXT_SECONDARY),
                );
            }
            ui.hyperlink_to(
                RichText::new("Release page").size(12.5),
                rel.html_url.clone(),
            );
        }

        theme::checkbox(
            ui,
            &mut state.auto_check_updates,
            "Check GitHub for updates on startup",
        );

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let available = match &state.update_status {
                UpdateState::Available(rel) => Some(rel.version.clone()),
                _ => None,
            };
            if let Some(version) = available {
                let label = format!("Download & Update to v{version}");
                if theme::primary_button(ui, !state.actions_blocked(), &label).clicked() {
                    worker::start_self_update(state, ctx);
                }
            }
            if theme::quiet_button(ui, !state.is_checking_update(), "Check for Updates").clicked() {
                worker::start_check_updates(state, ctx);
            }
        });
    });
}
