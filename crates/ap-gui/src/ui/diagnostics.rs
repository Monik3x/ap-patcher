use crate::state::{AppState, DiagnosticAction, InstallStatus, Tab};
use crate::theme::{self, palette, Tone};
use crate::worker;
use ap_core::engine::BuildDrift;
use ap_core::health::{ArchiveIssueKind, InstallHealthReport, PackageHealthReport};
use eframe::egui::{self, Align, Layout, Ui};

pub(super) fn status_badge(status: InstallStatus) -> (&'static str, Tone) {
    match status {
        InstallStatus::Invalid => ("Game folder needed", Tone::Warning),
        InstallStatus::Stock => ("Stock JP", Tone::Neutral),
        InstallStatus::Patched => ("Patched", Tone::Success),
        InstallStatus::Interrupted => ("Interrupted", Tone::Error),
        InstallStatus::GameUpdated => ("Game updated", Tone::Warning),
        InstallStatus::RepairNeeded => ("Repair needed", Tone::Error),
    }
}

fn compatibility(state: &AppState) -> (&'static str, Tone) {
    match state.profile_match() {
        Some(true) => ("Profile matched", Tone::Success),
        Some(false) => ("Unsupported build", Tone::Error),
        None if state.loaded_pack.is_none() => ("No pack loaded", Tone::Neutral),
        None => ("Digest unavailable", Tone::Warning),
    }
}

fn summary_rows(state: &AppState) -> Vec<(&'static str, String)> {
    let mut rows = vec![("Game folder", state.game_dir.clone())];
    if let Some(Err(error)) = &state.summary {
        rows.push(("Status error", error.clone()));
    } else if state.summary.is_none() {
        rows.push(("Build information", "Reading installation metadata…".into()));
    }
    let Some(Ok(summary)) = &state.summary else {
        return rows;
    };
    let status = &summary.status;
    let sha = status.assembly_sha256.as_deref().unwrap_or("Unavailable");
    rows.push((
        "GameAssembly.dll",
        format!("{} · {}", &sha[..sha.len().min(16)], compatibility(state).0),
    ));
    let mut packages = Vec::new();
    for (name, version) in &status.packages {
        let changed = match &status.build_drift {
            BuildDrift::GameUpdated {
                changed_packages, ..
            } => changed_packages.iter().find(|p| &p.package == name),
            _ => None,
        };
        let name = name.trim_end_matches("_package");
        packages.push(match changed {
            Some(p) => format!("{name} {} → {version}", p.receipt_version),
            None => format!("{name} {version}"),
        });
    }
    rows.push((
        "Active packages",
        if packages.is_empty() {
            "None found".into()
        } else {
            packages.join(" · ")
        },
    ));
    for (package, errors) in &status.manifest_errors {
        rows.push((
            "Manifest error",
            format!("{package} · {}", errors.join("\n")),
        ));
    }
    if let BuildDrift::Unknown { reason } = &status.build_drift {
        rows.push(("Build identity", reason.clone()));
    }
    if let BuildDrift::GameUpdated {
        assembly_changed: true,
        ..
    } = &status.build_drift
    {
        rows.push((
            "Build change",
            "GameAssembly.dll differs from the receipt".into(),
        ));
    }
    if let Some(r) = &status.installed_receipt {
        rows.push((
            "Receipt",
            format!(
                "{} [{}] · {} files",
                r.source.as_deref().unwrap_or("lani27"),
                r.language,
                r.files.len()
            ),
        ));
        rows.push(("Revision", r.data_revision.clone()));
        rows.push((
            "Mods",
            if r.mods.is_empty() {
                "None".into()
            } else {
                r.mods.join(", ")
            },
        ));
    } else {
        rows.push(("Receipt", "None installed".into()));
    }
    let backups = match &summary.backups {
        Ok((n, bytes)) => format!("{n} files · {:.1} MiB", *bytes as f64 / 1048576.0),
        Err(e) => format!("Unavailable · {e}"),
    };
    rows.push(("State backups", backups));
    rows
}

fn package_counts(p: &PackageHealthReport) -> String {
    format!("{} · {} archives · {} stock · {} patched · {} cache checked · {} issues · {} partial downloads",
        p.package, p.total_archives, p.ok_archives, p.patched_healthy_archives, p.cache_overrides_checked, p.issues.len(), p.temp_part_files.len())
}

fn receipt_counts(r: &ap_core::health::ReceiptHealthReport) -> String {
    format!("{} patched · {} original · {} missing cache · {} missing shipped · {} external · {} backup errors",
        r.matched_patched, r.matched_original, r.missing_cache_files, r.missing_shipped_files, r.modified_externally, r.backup_errors)
}

fn manifest_counts(m: &ap_core::health::ManifestDiffReport) -> String {
    format!(
        "{} matched · {} mismatched · {} missing · {} unreadable",
        m.matched,
        m.mismatched.len(),
        m.missing.len(),
        m.unreadable.len()
    )
}

fn diagnostic_text(state: &AppState) -> String {
    let mut lines = vec![format!(
        "Installation: {}",
        status_badge(state.install_status).0
    )];
    lines.extend(
        summary_rows(state)
            .into_iter()
            .map(|(key, value)| format!("{key}: {value}")),
    );
    if let Some(s) = state.health_snapshot() {
        let r = &s.report;
        lines.push(format!(
            "Health: {:?} · patch journal {} · repair journal {}",
            r.overall, r.interrupted_transaction, r.repair_journal_present
        ));
        lines.push(format!(
            "Launcher: {}",
            r.manifest_diff
                .as_ref()
                .map(manifest_counts)
                .unwrap_or_else(|| r
                    .manifest_diff_error
                    .clone()
                    .unwrap_or_else(|| "manifest.json missing".into()))
        ));
        lines.extend(r.packages.iter().map(package_counts));
        for p in &r.packages {
            lines.extend(p.manifest_errors.iter().cloned());
        }
        if let Some(receipt) = &r.receipt {
            lines.push(receipt_counts(receipt));
        }
        lines.push(format!(
            "Healable: {} · purge candidates: {}",
            r.total_healable_archives(),
            s.purge_plan
                .as_ref()
                .map(|p| p.len().to_string())
                .unwrap_or_else(|e| e.clone())
        ));
    } else if let Some(Err(e)) = &state.health {
        lines.push(format!("Health check failed: {e}"));
    } else {
        lines.push("Health check pending".into());
    }
    lines.join("\n")
}

fn result_row(ui: &mut Ui, title: &str, status: (&str, Tone), details: impl FnOnce(&mut Ui)) {
    let id = ui.make_persistent_id(title);
    let mut open = ui.data_mut(|d| d.get_temp::<bool>(id)).unwrap_or(false);
    if theme::disclosure_row(ui, open, title, status).clicked() {
        open = !open;
        ui.data_mut(|d| d.insert_temp(id, open));
    }
    if open {
        ui.indent(id, details);
    }
}

fn health_rows(ui: &mut Ui, state: &AppState) {
    let report = state.health_snapshot().map(|s| &s.report);
    let pending = if matches!(state.health, Some(Err(_))) {
        ("Check failed", Tone::Error)
    } else {
        ("Not checked", Tone::Neutral)
    };
    let manifest = report.and_then(|r| r.manifest_diff.as_ref());
    let launcher = match manifest {
        Some(m) if m.total_entries == m.matched => ("Sizes match", Tone::Success),
        Some(_) => ("Review files", Tone::Error),
        None if report.is_some() => ("Unavailable", Tone::Warning),
        None => pending,
    };
    result_row(ui, "Launcher manifest sizes", launcher, |ui| {
        if let Some(m) = manifest {
            ui.label(manifest_counts(m));
            for f in &m.mismatched {
                ui.label(format!(
                    "{} · {} bytes, expected {}",
                    f.path, f.actual_size, f.expected_size
                ));
            }
            for path in &m.missing {
                ui.label(format!("Missing · {path}"));
            }
            for f in &m.unreadable {
                ui.label(format!("{} · {}", f.path, f.error));
            }
        } else if let Some(r) = report {
            ui.label(
                r.manifest_diff_error
                    .as_deref()
                    .unwrap_or("manifest.json is missing."),
            );
        } else {
            ui.label("Run a health check to compare launcher file sizes.");
        }
    });
    let packages = match report {
        Some(r) if r.packages.is_empty() => ("No packages", Tone::Warning),
        Some(r)
            if r.total_archive_issues() > 0
                || r.packages.iter().any(|p| !p.manifest_errors.is_empty()) =>
        {
            ("Review packages", Tone::Error)
        }
        Some(r) if r.packages.iter().any(|p| !p.temp_part_files.is_empty()) => {
            ("Partial downloads", Tone::Warning)
        }
        Some(_) => ("Healthy", Tone::Success),
        None => pending,
    };
    result_row(ui, "YooAsset packages", packages, |ui| {
        let Some(r) = report else {
            ui.label("Run a health check to inspect archives and partial downloads.");
            return;
        };
        package_details(ui, r);
    });
    let receipt = report.and_then(|r| r.receipt.as_ref());
    let receipt_pill = match receipt {
        Some(r) if !r.issues.is_empty() || r.backup_errors > 0 => ("Review receipt", Tone::Error),
        Some(_) => ("Verified", Tone::Success),
        None if report.is_some() => ("No receipt", Tone::Neutral),
        None => pending,
    };
    result_row(ui, "Receipt & backup integrity", receipt_pill, |ui| {
        if let Some(r) = receipt {
            ui.label(receipt_counts(r));
            for f in &r.issues {
                ui.label(format!(
                    "{} · {:?} · {}",
                    f.relative_path,
                    f.state,
                    f.detail.as_deref().unwrap_or(&f.role)
                ));
            }
        } else if report.is_some() {
            ui.label("No patch receipt is installed.");
        } else {
            ui.label("Run a health check to verify receipt files and backup digests.");
        }
    });
    result_row(ui, "Data pack compatibility", compatibility(state), |ui| {
        if let Some(pack) = &state.loaded_pack {
            ui.label(format!(
                "mapping.json · {} profiles",
                pack.mapping.profiles.len()
            ));
            ui.label(
                state
                    .assembly_sha()
                    .unwrap_or("Assembly digest unavailable"),
            );
        } else {
            ui.label("Load a data pack on the Translation tab to compare its mapping profiles.");
        }
    });
}

fn package_details(ui: &mut Ui, r: &InstallHealthReport) {
    for p in &r.packages {
        ui.strong(package_counts(p));
        for error in &p.manifest_errors {
            ui.label(error);
        }
        for path in &p.temp_part_files {
            ui.label(format!("Partial download · {path}"));
        }
        for i in &p.issues {
            let path = i
                .relative_path
                .as_deref()
                .or(i.expected_filename.as_deref())
                .unwrap_or("Unknown archive");
            let label = match i.kind {
                ArchiveIssueKind::CacheCrcMismatch | ArchiveIssueKind::CacheSizeMismatch
                    if i.healable_from_backups =>
                {
                    "Healable from backups"
                }
                ArchiveIssueKind::CacheCrcMismatch | ArchiveIssueKind::CacheSizeMismatch
                    if i.actual_crc32.is_none() =>
                {
                    "Unreadable cache pack"
                }
                ArchiveIssueKind::CacheCrcMismatch | ArchiveIssueKind::CacheSizeMismatch => {
                    "Needs re-download"
                }
                ArchiveIssueKind::Missing => "Missing archive",
                ArchiveIssueKind::Ambiguous => "Ambiguous archive",
                ArchiveIssueKind::ShippedCrcMismatch | ArchiveIssueKind::ShippedSizeMismatch => {
                    "Damaged shipped file"
                }
                ArchiveIssueKind::PendingTempDownloadIncomplete => "Incomplete download",
                ArchiveIssueKind::PendingTempDownloadVerified => "Verified partial download",
            };
            ui.label(format!("{label} · {path}"));
            if let Some(detail) = &i.detail {
                ui.small(detail);
            }
        }
    }
}

pub(super) fn render(state: &mut AppState, ctx: &egui::Context, ui: &mut Ui) {
    let primary = state.primary_diagnostic_action();
    ui.horizontal(|ui| {
        theme::section_eyebrow(ui, "Installation health");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let label = match primary {
                DiagnosticAction::Recover => "Recover Interrupted Patch",
                DiagnosticAction::Recommended => "Run Recommended Workflow",
                DiagnosticAction::Heal => "Heal Dirty Packs from Backups",
                _ => "Run Health Check",
            };
            if theme::primary_button(ui, state.can_diagnose(primary), label).clicked() {
                worker::start_diagnostic(state, ctx, primary);
            }
        });
    });
    theme::divider(ui);
    ui.scope(|ui| {
        let scroll = &mut ui.spacing_mut().scroll;
        scroll.floating_allocated_width = scroll.bar_width + 8.0;
        egui::ScrollArea::vertical()
            .id_salt("diagnostics_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| diagnostics_body(ui, state, ctx));
    });
}

fn diagnostics_body(ui: &mut Ui, state: &mut AppState, ctx: &egui::Context) {
    if state.valid_game_dir {
        egui::Grid::new("installation_readout")
            .num_columns(2)
            .show(ui, |ui| {
                for (key, value) in summary_rows(state) {
                    ui.weak(key);
                    if key == "Revision" {
                        ui.add(egui::Label::new(&value).truncate())
                            .on_hover_text(&value);
                    } else {
                        ui.add(egui::Label::new(value).wrap());
                    }
                    ui.end_row();
                }
            });
    } else {
        ui.label("Select the JP game folder on the Translation tab.");
    }
    if let Some(Err(e)) = &state.health {
        ui.colored_label(palette::ERROR_FG, e);
    }
    ui.add_space(12.0);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        health_rows(ui, state);
    });
    ui.add_space(8.0);
    repair_actions(state, ctx, ui);
    theme::divider(ui);
    ui.horizontal_wrapped(|ui| {
        if theme::quiet_button(ui, state.valid_game_dir, "Copy Diagnostic Report").clicked() {
            ctx.copy_text(diagnostic_text(state));
            state.log("Copied diagnostic report.");
        }
        if state.primary_diagnostic_action() != DiagnosticAction::Check
            && theme::quiet_button(
                ui,
                state.can_diagnose(DiagnosticAction::Check),
                "Run Health Check",
            )
            .clicked()
        {
            worker::start_diagnostic(state, ctx, DiagnosticAction::Check);
        }
    });
    ui.collapsing("Self-test & upstream checks", |ui| {
        ui.horizontal_wrapped(|ui| {
            if theme::secondary_action_button(ui, !state.actions_blocked(), "Run Self-Test")
                .clicked()
            {
                worker::start_self_test(state, ctx);
            }
            let can_verify = !state.actions_blocked()
                && state.loaded_pack.as_ref().is_some_and(|p| p.news.is_some());
            if theme::secondary_action_button(ui, can_verify, "Verify Live JP News")
                .on_disabled_hover_text("Load a data pack containing the news catalog.")
                .clicked()
            {
                worker::start_verify_news(state, ctx);
            }
        });
    });
}

fn repair_actions(state: &mut AppState, ctx: &egui::Context, ui: &mut Ui) {
    theme::section_eyebrow(ui, "Repair actions");
    let count = state
        .health_snapshot()
        .and_then(|s| s.purge_plan.as_ref().ok())
        .map(Vec::len);
    let purge_label = count
        .map(|n| format!("Purge Broken Cache Packs ({n})"))
        .unwrap_or_else(|| "Purge Broken Cache Packs".into());
    let actions = [
        (DiagnosticAction::Heal, "Heal Dirty Packs", "Rebuild dirty cache packs from verified backups."),
        (DiagnosticAction::Purge, purge_label.as_str(), "Heal recoverable packs and remove the listed cache overrides for re-download."),
        (DiagnosticAction::Retire, "Retire Stale Receipt", "Heal recoverable packs and restore remaining patched files and settings after an update."),
        (DiagnosticAction::Recover, "Recover Interrupted Patch", "Roll back the interrupted patch or cache repair journal."),
    ];
    ui.horizontal_wrapped(|ui| {
        for (action, label, hint) in actions {
            if theme::secondary_action_button(ui, state.can_diagnose(action), label)
                .on_hover_text(hint)
                .clicked()
            {
                worker::start_diagnostic(state, ctx, action);
            }
        }
    });
    if let Some(s) = state.health_snapshot() {
        match &s.purge_plan {
            Ok(paths) if !paths.is_empty() => {
                ui.collapsing("Cache files selected for purge", |ui| {
                    for p in paths {
                        ui.label(p);
                    }
                });
            }
            Err(e) => {
                ui.label(format!("Purge plan unavailable · {e}"));
            }
            _ => {}
        }
    }
}

fn build_change_lines(drift: &BuildDrift) -> Vec<String> {
    let BuildDrift::GameUpdated {
        assembly_changed,
        changed_packages,
    } = drift
    else {
        return Vec::new();
    };
    let mut lines: Vec<String> = changed_packages
        .iter()
        .map(|p| {
            format!(
                "{}  {} → {}",
                p.package.trim_end_matches("_package"),
                p.receipt_version,
                p.current_version
            )
        })
        .collect();
    if *assembly_changed {
        lines.push("GameAssembly.dll changed".into());
    }
    lines
}

/// Modal shown when a status refresh finds the game was updated after the installed patch.
pub fn render_build_notice(state: &mut AppState, ctx: &egui::Context) {
    let Some(drift) = &state.build_notice else {
        return;
    };
    let assembly_changed = matches!(
        drift,
        BuildDrift::GameUpdated {
            assembly_changed: true,
            ..
        }
    );
    let changes = build_change_lines(drift);
    let can_run_recommended = state.can_diagnose(DiagnosticAction::Recommended);
    let frame = egui::Frame::new()
        .fill(palette::SURFACE)
        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(22));
    let mut run_recommended = false;
    let mut open_manual = false;
    let mut dismiss = false;
    let response = egui::Modal::new(egui::Id::new("build_notice"))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(470.0);
            theme::status_badge(ui, "Game updated", Tone::Warning);
            ui.add_space(8.0);
            ui.label(theme::semibold_text(
                "The game was updated after it was patched",
                17.0,
                palette::TEXT,
            ));
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(
                    "The updater can carry old patched files into the new build. The recommended \
                     workflow heals dirty cache packs from backups, clears broken cache overrides, \
                     restores remaining patched files, and retires the old receipt in one step.",
                )
                .color(palette::TEXT_SECONDARY),
            );
            if !changes.is_empty() {
                ui.add_space(10.0);
                for line in &changes {
                    ui.label(
                        egui::RichText::new(line)
                            .monospace()
                            .color(palette::TEXT_MUTED),
                    );
                }
            }
            if assembly_changed {
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(
                        "GameAssembly.dll also changed — sync the base pack for the new build before applying again.",
                    )
                    .color(palette::WARNING_FG),
                );
            }
            ui.add_space(16.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                run_recommended =
                    theme::primary_button(ui, can_run_recommended, "Run Recommended Workflow")
                        .clicked();
                open_manual = theme::secondary_action_button(ui, true, "I know what I'm doing")
                    .on_hover_text(
                        "Open Diagnostics without making changes so you can run checks and repair steps manually.",
                    )
                    .clicked();
                dismiss = theme::quiet_button(ui, true, "Later").clicked();
            });
        });
    if run_recommended {
        state.tab = Tab::Diagnostics;
        state.dismiss_build_notice();
        worker::start_diagnostic(state, ctx, DiagnosticAction::Recommended);
    } else if open_manual {
        state.tab = Tab::Diagnostics;
        state.dismiss_build_notice();
    } else if dismiss || response.should_close() {
        state.dismiss_build_notice();
    }
}
