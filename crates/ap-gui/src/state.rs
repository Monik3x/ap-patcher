use ap_core::catalog::{default_state_dir, DataPackSummary};
use ap_core::channel::LoadedDataPack;
use ap_core::engine::{BuildDrift, InstallStatus as CoreStatus, PatchOptions};
use ap_core::health::{InstallHealthReport, OverallHealth};
use ap_core::settings::{detect_game_dir, is_valid_game_dir};
use ap_core::sources::{default_source_pack_path, TranslationSourceId};
use ap_core::tx::{RECEIPT_FILENAME, REPAIR_JOURNAL_FILENAME, TRANSACTION_FILENAME};
use eframe::egui;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Translation,
    Mods,
    Diagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStatus {
    Invalid,
    Stock,
    Patched,
    GameUpdated,
    RepairNeeded,
    Interrupted,
}

pub struct InstallSummary {
    pub status: CoreStatus,
    pub backups: Result<(usize, u64), String>,
}

pub struct HealthSnapshot {
    pub report: InstallHealthReport,
    pub purge_plan: Result<Vec<String>, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticAction {
    Check,
    Recover,
    Heal,
    Purge,
    Retire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathField {
    GameDir,
    DataZip,
    LangPack,
}

#[derive(Debug, Clone)]
pub struct BusyTask {
    pub title: String,
    pub detail: String,
    pub fraction: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverlaySelection {
    BaseOnly,
    Managed {
        source: TranslationSourceId,
        language: String,
        synced_path: Option<PathBuf>,
    },
    Custom(PathBuf),
}

pub enum WorkerMsg {
    Status(Result<Box<InstallSummary>, String>),
    StatusDone,
    /// `generation` is the `folder_generation()` the check was started under; a report for an
    /// earlier folder selection is dropped.
    Health {
        generation: u64,
        result: Result<Box<HealthSnapshot>, String>,
    },
    Progress {
        fraction: Option<f32>,
        detail: String,
    },
    Log(String),
    PackLoaded {
        pack: Box<LoadedDataPack>,
        summary: DataPackSummary,
    },
    OverlaySynced {
        source: TranslationSourceId,
        language: String,
        path: PathBuf,
        summary: String,
    },
    PathPicked {
        field: PathField,
        path: PathBuf,
    },
    PickerCanceled,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    AllowClose,
    CancelClose,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrainOutcome {
    pub should_close: bool,
}

/// Sink notified whenever a background worker pushes a `WorkerMsg`.
/// Implemented for `egui::Context` in production and for no-op sinks in headless tests.
pub trait RepaintSink: Clone + Send + 'static {
    fn request_repaint(&self);
}

impl RepaintSink for egui::Context {
    fn request_repaint(&self) {
        egui::Context::request_repaint(self);
    }
}

pub fn send_msg<R: RepaintSink>(tx: &Sender<WorkerMsg>, sink: &R, msg: WorkerMsg) {
    let _ = tx.send(msg);
    sink.request_repaint();
}

pub struct DoneGuard<R: RepaintSink> {
    tx: Sender<WorkerMsg>,
    sink: R,
    status_only: bool,
}

impl<R: RepaintSink> DoneGuard<R> {
    pub fn new(tx: Sender<WorkerMsg>, sink: R) -> Self {
        Self {
            tx,
            sink,
            status_only: false,
        }
    }

    pub fn status(tx: Sender<WorkerMsg>, sink: R) -> Self {
        Self {
            tx,
            sink,
            status_only: true,
        }
    }
}

impl<R: RepaintSink> Drop for DoneGuard<R> {
    fn drop(&mut self) {
        if thread::panicking() {
            send_msg(
                &self.tx,
                &self.sink,
                WorkerMsg::Log("Background operation panicked unexpectedly.".into()),
            );
            if self.status_only {
                send_msg(
                    &self.tx,
                    &self.sink,
                    WorkerMsg::Status(Err("Status inspection was interrupted.".into())),
                );
            }
        }
        send_msg(
            &self.tx,
            &self.sink,
            if self.status_only {
                WorkerMsg::StatusDone
            } else {
                WorkerMsg::Done
            },
        );
    }
}

pub struct PickerGuard<R: RepaintSink> {
    tx: Sender<WorkerMsg>,
    sink: R,
    pub completed: bool,
}

impl<R: RepaintSink> PickerGuard<R> {
    pub fn new(tx: Sender<WorkerMsg>, sink: R) -> Self {
        Self {
            tx,
            sink,
            completed: false,
        }
    }
}

impl<R: RepaintSink> Drop for PickerGuard<R> {
    fn drop(&mut self) {
        if !self.completed {
            send_msg(&self.tx, &self.sink, WorkerMsg::PickerCanceled);
        }
    }
}

pub struct AppState {
    pub tab: Tab,
    pub game_dir: String,
    pub valid_game_dir: bool,
    pub install_status: InstallStatus,
    pub summary: Option<Result<Box<InstallSummary>, String>>,
    pub health: Option<Result<Box<HealthSnapshot>, String>>,
    /// Game update detected since the installed patch, waiting for the user to acknowledge it.
    pub build_notice: Option<BuildDrift>,
    acknowledged_drift: Option<BuildDrift>,
    status_pending: bool,
    refreshing_status: bool,
    folder_generation: u64,
    pub data_zip: String,
    pub selected_source: TranslationSourceId,
    pub selected_language: String,
    pub overlay_selection: OverlaySelection,
    pub lang_pack: String,
    pub overlay_summary: Option<String>,
    pub show_advanced_paths: bool,
    pub log_expanded: bool,
    pub enable_ui_layouts: bool,
    pub enable_graphics: bool,
    pub enable_full_text: bool,
    pub enable_news_cache: bool,
    pub async_shaders: bool,
    pub disable_taa: bool,
    pub mob_distance_enabled: bool,
    pub mob_distance_delta: u16,
    pub selected_features: BTreeSet<String>,
    pub loaded_pack: Option<LoadedDataPack>,
    pub pack_summary: Option<DataPackSummary>,
    pub log_text: String,
    pub busy: Option<BusyTask>,
    pub picker_active: bool,
    pub closing: bool,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
}

fn default_data_zip_path() -> String {
    let cwd_candidate = PathBuf::from("english-data.zip");
    if cwd_candidate.is_file() {
        return cwd_candidate.to_string_lossy().into_owned();
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let exe_candidate = dir.join("english-data.zip");
            if exe_candidate.is_file() {
                return exe_candidate.to_string_lossy().into_owned();
            }
        }
    }
    "english-data.zip".into()
}

impl Default for AppState {
    fn default() -> Self {
        let mut log_text = String::from("Azur Promilia Open-Source Patcher ready.");
        let game_dir = match detect_game_dir() {
            Some(p) => {
                let s = p.to_string_lossy().into_owned();
                log_text.push_str(&format!("\nAuto-detected game folder: {s}"));
                s
            }
            None => String::new(),
        };
        let mut state = Self::new_headless(game_dir, default_data_zip_path());
        state.log_text = log_text;
        state
    }
}

fn detect_install_status(game_dir: &str) -> (bool, InstallStatus) {
    let trimmed = game_dir.trim();
    if trimmed.is_empty() {
        return (false, InstallStatus::Invalid);
    }
    let root = Path::new(trimmed);
    if !is_valid_game_dir(root) {
        return (false, InstallStatus::Invalid);
    }
    let state_dir = default_state_dir(root);
    let status = if state_dir.join(TRANSACTION_FILENAME).is_file()
        || state_dir.join(REPAIR_JOURNAL_FILENAME).is_file()
    {
        InstallStatus::Interrupted
    } else if state_dir.join(RECEIPT_FILENAME).is_file() {
        InstallStatus::Patched
    } else {
        InstallStatus::Stock
    };
    (true, status)
}

impl AppState {
    pub fn new_headless(game_dir: String, data_zip: String) -> Self {
        let (tx, rx) = mpsc::channel();
        let (valid_game_dir, install_status) = detect_install_status(&game_dir);
        Self {
            tab: Tab::Translation,
            game_dir,
            valid_game_dir,
            install_status,
            summary: None,
            health: None,
            build_notice: None,
            acknowledged_drift: None,
            status_pending: valid_game_dir,
            refreshing_status: false,
            folder_generation: 0,
            data_zip,
            selected_source: TranslationSourceId::Lani27,
            selected_language: "en".into(),
            overlay_selection: OverlaySelection::BaseOnly,
            lang_pack: String::new(),
            overlay_summary: None,
            show_advanced_paths: false,
            log_expanded: true,
            enable_ui_layouts: true,
            enable_graphics: true,
            enable_full_text: false,
            enable_news_cache: false,
            async_shaders: false,
            disable_taa: false,
            mob_distance_enabled: false,
            mob_distance_delta: 0,
            selected_features: BTreeSet::new(),
            loaded_pack: None,
            pack_summary: None,
            log_text: String::new(),
            busy: None,
            picker_active: false,
            closing: false,
            tx,
            rx,
        }
    }

    pub fn sender(&self) -> Sender<WorkerMsg> {
        self.tx.clone()
    }

    pub fn log(&mut self, msg: impl AsRef<str>) {
        if !self.log_text.is_empty() {
            self.log_text.push('\n');
        }
        self.log_text.push_str(msg.as_ref());
    }

    /// Incremented by every folder selection; workers tag folder-specific results with it.
    pub fn folder_generation(&self) -> u64 {
        self.folder_generation
    }

    pub fn refresh_valid_game_dir(&mut self) {
        self.folder_generation = self.folder_generation.wrapping_add(1);
        self.summary = None;
        self.health = None;
        self.build_notice = None;
        self.acknowledged_drift = None;
        self.refresh_install_status();
        self.status_pending = self.valid_game_dir;
    }

    fn refresh_install_status(&mut self) {
        let (valid, status) = detect_install_status(&self.game_dir);
        self.valid_game_dir = valid;
        let inspection = self.inspection();
        let report = self.health_snapshot().map(|s| &s.report);
        self.install_status = if !valid || status == InstallStatus::Interrupted {
            status
        } else if inspection.is_some_and(|s| s.interrupted_transaction || s.repair_journal_present)
            || report.is_some_and(|r| r.overall == OverallHealth::Interrupted)
        {
            InstallStatus::Interrupted
        } else if self.game_updated() {
            InstallStatus::GameUpdated
        } else if self.summary.as_ref().is_some_and(Result::is_err)
            || self.health.as_ref().is_some_and(Result::is_err)
            || inspection.is_some_and(|s| !s.manifest_errors.is_empty())
            || report.is_some_and(|r| r.overall == OverallHealth::AttentionNeeded)
        {
            InstallStatus::RepairNeeded
        } else {
            status
        };
        self.update_build_notice();
    }

    pub fn inspection(&self) -> Option<&CoreStatus> {
        Some(&self.summary.as_ref()?.as_ref().ok()?.status)
    }

    pub fn health_snapshot(&self) -> Option<&HealthSnapshot> {
        self.health.as_ref()?.as_deref().ok()
    }

    fn game_updated(&self) -> bool {
        let drift = self
            .inspection()
            .map(|s| &s.build_drift)
            .or_else(|| self.health_snapshot().map(|s| &s.report.build_drift));
        matches!(drift, Some(BuildDrift::GameUpdated { .. }))
    }

    /// Raise the update notice once per distinct drift, and drop it when interrupted or resolved.
    fn update_build_notice(&mut self) {
        if self.install_status == InstallStatus::Interrupted {
            self.build_notice = None;
            return;
        }
        match self.inspection().map(|s| &s.build_drift) {
            Some(drift @ BuildDrift::GameUpdated { .. }) => {
                self.build_notice =
                    (self.acknowledged_drift.as_ref() != Some(drift)).then(|| drift.clone());
            }
            Some(BuildDrift::Stock | BuildDrift::Aligned) => {
                self.build_notice = None;
                self.acknowledged_drift = None;
            }
            Some(BuildDrift::Unknown { .. }) | None => self.build_notice = None,
        }
    }

    pub fn dismiss_build_notice(&mut self) {
        if let Some(drift) = self.build_notice.take() {
            self.acknowledged_drift = Some(drift);
        }
    }

    pub fn assembly_sha(&self) -> Option<&str> {
        self.inspection()
            .and_then(|s| s.assembly_sha256.as_deref())
            .or_else(|| self.health_snapshot()?.report.assembly_sha256.as_deref())
    }

    pub fn profile_match(&self) -> Option<bool> {
        let pack = self.loaded_pack.as_ref()?;
        let sha = self.assembly_sha()?;
        Some(
            pack.mapping
                .profiles
                .iter()
                .any(|p| p.assembly_sha256 == sha),
        )
    }

    pub fn primary_diagnostic_action(&self) -> DiagnosticAction {
        if self.install_status == InstallStatus::Interrupted {
            DiagnosticAction::Recover
        } else if self
            .health_snapshot()
            .is_some_and(|s| s.report.total_healable_archives() > 0)
        {
            DiagnosticAction::Heal
        } else {
            DiagnosticAction::Check
        }
    }

    pub fn can_diagnose(&self, action: DiagnosticAction) -> bool {
        if !self.valid_game_dir || self.actions_blocked() {
            return false;
        }
        let interrupted = self.install_status == InstallStatus::Interrupted;
        match action {
            DiagnosticAction::Check => true,
            DiagnosticAction::Recover => interrupted,
            DiagnosticAction::Heal => {
                !interrupted && self.primary_diagnostic_action() == DiagnosticAction::Heal
            }
            DiagnosticAction::Purge => {
                !interrupted
                    && self
                        .health_snapshot()
                        .is_some_and(|s| s.purge_plan.as_ref().is_ok_and(|p| !p.is_empty()))
            }
            DiagnosticAction::Retire => !interrupted && self.game_updated(),
        }
    }

    pub fn begin_status_refresh(&mut self) -> bool {
        if !self.status_pending || self.refreshing_status || self.actions_blocked() {
            return false;
        }
        self.status_pending = false;
        self.refreshing_status = true;
        true
    }

    pub fn begin_install_task(&mut self, title: &str, detail: &str) -> bool {
        if !self.begin_task(title, detail) {
            return false;
        }
        self.health = None;
        self.summary = None;
        self.status_pending = true;
        self.refresh_install_status();
        true
    }

    pub fn begin_health_check(&mut self) -> bool {
        if !self.begin_task("Checking installation", "Verifying files and backups…") {
            return false;
        }
        self.health = None;
        self.refresh_install_status();
        true
    }

    pub fn base_zip_exists(&self) -> bool {
        let trimmed = self.data_zip.trim();
        !trimmed.is_empty() && Path::new(trimmed).is_file()
    }

    pub fn latest_log_line(&self) -> &str {
        self.log_text
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("Ready.")
    }

    /// Count optional mods and rendering tweaks enabled beyond the base defaults.
    pub fn extra_mods_count(&self) -> usize {
        self.selected_features.len()
            + usize::from(self.enable_full_text)
            + usize::from(self.enable_news_cache)
            + usize::from(self.async_shaders)
            + usize::from(self.disable_taa)
            + usize::from(self.mob_distance_enabled)
    }

    pub fn invalidate_pack_cache(&mut self) {
        self.loaded_pack = None;
        self.pack_summary = None;
    }

    /// Call whenever `data_zip` changes so both the cached ZIP and any managed overlay path refresh.
    pub fn on_data_zip_changed(&mut self) {
        self.invalidate_pack_cache();
        if !matches!(self.overlay_selection, OverlaySelection::Custom(_)) {
            self.sync_overlay_path_from_selection();
        }
    }

    pub fn needs_overlay_sync(&self) -> bool {
        !matches!(self.overlay_selection, OverlaySelection::Custom(_))
            && (self.selected_source != TranslationSourceId::Lani27
                || self.selected_language != "en")
    }

    pub fn is_custom_overlay(&self) -> bool {
        matches!(self.overlay_selection, OverlaySelection::Custom(_))
    }

    pub fn expected_overlay_path(&self) -> Option<PathBuf> {
        if self.selected_source == TranslationSourceId::Lani27 && self.selected_language == "en" {
            return None;
        }
        Some(default_source_pack_path(
            Path::new(self.data_zip.trim()),
            self.selected_source,
            &self.selected_language,
        ))
    }

    /// Single source of truth for whether `Apply Patch` has the selected overlay available.
    pub fn can_apply_overlay(&self) -> bool {
        match &self.overlay_selection {
            OverlaySelection::BaseOnly => true,
            OverlaySelection::Managed {
                synced_path: Some(p),
                ..
            } => p.is_file(),
            OverlaySelection::Managed {
                synced_path: None, ..
            } => false,
            OverlaySelection::Custom(p) => !p.as_os_str().is_empty(),
        }
    }

    /// Resolve the exact overlay path that `Apply Patch` must use, refusing silent fallback when
    /// a managed non-base source is selected but not yet synced.
    pub fn resolve_apply_overlay(&self) -> Result<Option<PathBuf>, String> {
        match &self.overlay_selection {
            OverlaySelection::BaseOnly => Ok(None),
            OverlaySelection::Managed {
                source,
                language,
                synced_path,
            } => match synced_path {
                Some(p) if p.is_file() => Ok(Some(p.clone())),
                _ => Err(format!(
                    "Selected source {} [{}] is not synced yet. Click 'Sync Selected Source' before applying.",
                    source.descriptor().name,
                    language
                )),
            },
            OverlaySelection::Custom(p) => {
                if p.as_os_str().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(p.clone()))
                }
            }
        }
    }

    pub fn select_source(&mut self, source: TranslationSourceId) {
        self.selected_source = source;
        if !source.supports_language(&self.selected_language) {
            self.selected_language = source.default_language().to_string();
        }
        self.sync_overlay_path_from_selection();
    }

    pub fn select_language(&mut self, language: String) {
        self.selected_language = language;
        self.sync_overlay_path_from_selection();
    }

    pub fn set_custom_overlay_path(&mut self, path_str: String) {
        self.overlay_summary = None;
        self.lang_pack = path_str;
        let trimmed = self.lang_pack.trim();
        if trimmed.is_empty() {
            // Clearing a custom overlay reverts cleanly to the managed/base selection.
            self.selected_source = TranslationSourceId::Lani27;
            self.selected_language = "en".into();
            self.overlay_selection = OverlaySelection::BaseOnly;
        } else {
            self.overlay_selection = OverlaySelection::Custom(PathBuf::from(trimmed));
        }
    }

    fn sync_overlay_path_from_selection(&mut self) {
        self.overlay_summary = None;
        match self.expected_overlay_path() {
            None => {
                self.lang_pack.clear();
                self.overlay_selection = OverlaySelection::BaseOnly;
            }
            Some(candidate) if candidate.is_file() => {
                self.lang_pack = candidate.to_string_lossy().into_owned();
                self.overlay_selection = OverlaySelection::Managed {
                    source: self.selected_source,
                    language: self.selected_language.clone(),
                    synced_path: Some(candidate),
                };
            }
            Some(_) => {
                self.lang_pack.clear();
                self.overlay_selection = OverlaySelection::Managed {
                    source: self.selected_source,
                    language: self.selected_language.clone(),
                    synced_path: None,
                };
            }
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy.is_some()
    }

    pub fn actions_blocked(&self) -> bool {
        self.is_busy() || self.picker_active || self.closing
    }

    pub fn begin_task(&mut self, title: impl Into<String>, detail: impl Into<String>) -> bool {
        if self.actions_blocked() {
            return false;
        }
        self.busy = Some(BusyTask {
            title: title.into(),
            detail: detail.into(),
            fraction: None,
        });
        true
    }

    pub fn begin_picker(&mut self) -> bool {
        if self.actions_blocked() {
            return false;
        }
        self.picker_active = true;
        true
    }

    pub fn handle_close_request(&mut self) -> CloseAction {
        let was_closing = self.closing;
        self.closing = true;
        if self.is_busy() || self.refreshing_status {
            if !was_closing {
                self.log("Waiting for the current operation to finish before closing...");
            }
            CloseAction::CancelClose
        } else {
            CloseAction::AllowClose
        }
    }

    pub fn drain_messages(&mut self) -> DrainOutcome {
        let mut should_close = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Status(result) => {
                    if self.status_pending || !self.valid_game_dir {
                        continue;
                    }
                    if let Some(previous) = self.health_snapshot() {
                        if !result.as_ref().is_ok_and(|s| {
                            let r = &previous.report;
                            r.assembly_sha256 == s.status.assembly_sha256
                                && r.build_drift == s.status.build_drift
                                && r.interrupted_transaction == s.status.interrupted_transaction
                                && r.repair_journal_present == s.status.repair_journal_present
                                && r.packages.iter().all(|p| {
                                    p.active_version.as_ref() == s.status.packages.get(&p.package)
                                })
                        }) {
                            self.health = None;
                        }
                    }
                    self.summary = Some(result);
                    self.refresh_install_status();
                }
                WorkerMsg::StatusDone => {
                    self.refreshing_status = false;
                    should_close |= self.closing && !self.is_busy();
                }
                WorkerMsg::Health { generation, result } => {
                    if generation != self.folder_generation || !self.valid_game_dir {
                        continue;
                    }
                    self.health = Some(result);
                    self.refresh_install_status();
                }
                WorkerMsg::Progress { fraction, detail } => {
                    if let Some(task) = &mut self.busy {
                        task.detail = detail;
                        task.fraction = fraction;
                    }
                }
                WorkerMsg::Log(line) => self.log(line),
                WorkerMsg::PackLoaded { pack, summary } => {
                    self.loaded_pack = Some(*pack);
                    self.pack_summary = Some(summary);
                }
                WorkerMsg::OverlaySynced {
                    source,
                    language,
                    path,
                    summary,
                } => {
                    self.selected_source = source;
                    self.selected_language = language.clone();
                    self.lang_pack = path.to_string_lossy().into_owned();
                    self.overlay_selection = OverlaySelection::Managed {
                        source,
                        language,
                        synced_path: Some(path),
                    };
                    self.overlay_summary = Some(summary);
                }
                WorkerMsg::PathPicked { field, path } => {
                    self.picker_active = false;
                    let s = path.to_string_lossy().into_owned();
                    match field {
                        PathField::GameDir => {
                            self.game_dir = s.clone();
                            self.refresh_valid_game_dir();
                            self.log(format!("Selected game folder: {s}"));
                        }
                        PathField::DataZip => {
                            let changed = self.data_zip != s;
                            self.data_zip = s.clone();
                            if changed {
                                self.on_data_zip_changed();
                            }
                            self.log(format!("Selected data pack: {s}"));
                        }
                        PathField::LangPack => {
                            self.set_custom_overlay_path(s.clone());
                            self.log(format!("Selected custom overlay pack: {s}"));
                        }
                    }
                }
                WorkerMsg::PickerCanceled => {
                    self.picker_active = false;
                }
                WorkerMsg::Done => {
                    self.busy = None;
                    self.refresh_install_status();
                    self.status_pending = self.valid_game_dir;
                    if self.closing && !self.refreshing_status {
                        should_close = true;
                    }
                }
            }
        }
        DrainOutcome { should_close }
    }

    pub fn current_options(&self) -> PatchOptions {
        PatchOptions {
            enable_ui_layouts: self.enable_ui_layouts,
            enable_graphics: self.enable_graphics,
            enable_full_text: self.enable_full_text,
            enable_news_cache: self.enable_news_cache,
            async_shaders: self.async_shaders,
            disable_taa: self.disable_taa,
            mob_distance_increase: if self.mob_distance_enabled {
                Some(self.mob_distance_delta)
            } else {
                None
            },
            optional_features: self.selected_features.iter().cloned().collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ap_core::catalog::{PatchMapping, TranslationCatalog};
    use std::collections::BTreeMap;

    #[derive(Clone, Default)]
    struct NoopRepaint;

    impl RepaintSink for NoopRepaint {
        fn request_repaint(&self) {}
    }

    fn dummy_pack() -> (LoadedDataPack, DataPackSummary) {
        let catalog = TranslationCatalog {
            schema: 1,
            language: "en".into(),
            source_locale: "jp".into(),
            policy: "test".into(),
            minimum_engine: 1,
            required_capabilities: vec![],
            entries: vec![],
            graphics: vec![],
            metadata: None,
            normalization: None,
        };
        let mapping = PatchMapping {
            schema: 1,
            revision: "rev-test".into(),
            layouts: BTreeMap::new(),
            pool_asset: "pool".into(),
            table_asset: "table".into(),
            pool_self_id: 1,
            static_ui_prefixes: vec![],
            packed_csv_assets: vec![],
            ui_layouts: vec![],
            optional_mods: vec![],
            full_text_camera: None,
            profiles: vec![],
        };
        let summary = DataPackSummary::from_parts(&catalog, &mapping, None).unwrap();
        let pack = LoadedDataPack {
            catalog,
            mapping,
            news: None,
            zip_sha256: "00".into(),
            catalog_gz_sha256: "11".into(),
            mapping_sha256: "22".into(),
            news_sha256: None,
        };
        (pack, summary)
    }

    #[test]
    fn test_picker_cancel_during_apply_keeps_busy_state() {
        let mut state = AppState::new_headless(String::new(), "english-data.zip".into());
        assert!(state.begin_picker());
        assert!(state.actions_blocked());
        assert!(!state.begin_task("Applying Patch", "Blocked while picker active"));

        send_msg(&state.sender(), &NoopRepaint, WorkerMsg::PickerCanceled);
        let outcome = state.drain_messages();
        assert!(!outcome.should_close);
        assert!(!state.picker_active);
        assert!(!state.actions_blocked());

        assert!(state.begin_task("Applying Patch", "Working..."));
        assert!(state.is_busy());
        assert!(state.actions_blocked());

        // A stray PickerCanceled arriving during an active apply must not clear busy.
        send_msg(&state.sender(), &NoopRepaint, WorkerMsg::PickerCanceled);
        let outcome = state.drain_messages();
        assert!(!outcome.should_close);
        assert!(state.is_busy());
        assert!(state.actions_blocked());

        send_msg(&state.sender(), &NoopRepaint, WorkerMsg::Done);
        let outcome = state.drain_messages();
        assert!(!outcome.should_close);
        assert!(!state.is_busy());
        assert!(!state.actions_blocked());
    }

    #[test]
    fn test_zip_change_invalidates_pack_cache() {
        let mut state = AppState::new_headless(String::new(), "a/english-data.zip".into());
        let (pack, summary) = dummy_pack();
        send_msg(
            &state.sender(),
            &NoopRepaint,
            WorkerMsg::PackLoaded {
                pack: Box::new(pack.clone()),
                summary: summary.clone(),
            },
        );
        state.drain_messages();
        assert!(state.loaded_pack.is_some());
        assert!(state.pack_summary.is_some());

        // Picking the exact same ZIP path preserves the loaded cache.
        assert!(state.begin_picker());
        send_msg(
            &state.sender(),
            &NoopRepaint,
            WorkerMsg::PathPicked {
                field: PathField::DataZip,
                path: PathBuf::from("a/english-data.zip"),
            },
        );
        state.drain_messages();
        assert!(!state.picker_active);
        assert!(state.loaded_pack.is_some());
        assert!(state.pack_summary.is_some());

        // Picking a different ZIP path invalidates both pack and summary.
        assert!(state.begin_picker());
        send_msg(
            &state.sender(),
            &NoopRepaint,
            WorkerMsg::PathPicked {
                field: PathField::DataZip,
                path: PathBuf::from("b/english-data.zip"),
            },
        );
        state.drain_messages();
        assert_eq!(state.data_zip, "b/english-data.zip");
        assert!(state.loaded_pack.is_none());
        assert!(state.pack_summary.is_none());

        // Reload and verify manual edit invalidation too.
        send_msg(
            &state.sender(),
            &NoopRepaint,
            WorkerMsg::PackLoaded {
                pack: Box::new(pack),
                summary,
            },
        );
        state.drain_messages();
        assert!(state.loaded_pack.is_some());
        state.invalidate_pack_cache();
        assert!(state.loaded_pack.is_none());
        assert!(state.pack_summary.is_none());
    }

    #[test]
    fn test_close_during_busy_is_sticky_and_closes_on_done() {
        let mut state = AppState::new_headless(String::new(), "english-data.zip".into());
        assert!(state.begin_task("Applying Patch", "Committing..."));

        // First close request cancels close, marks closing sticky, and logs once.
        assert_eq!(state.handle_close_request(), CloseAction::CancelClose);
        assert!(state.closing);
        assert!(state.actions_blocked());
        let log_after_first = state.log_text.clone();
        assert!(log_after_first.contains("Waiting for the current operation to finish"));

        // Repeated close request stays cancelled without duplicating the log message.
        assert_eq!(state.handle_close_request(), CloseAction::CancelClose);
        assert_eq!(state.log_text, log_after_first);

        // Once the worker completes, drain_messages requests viewport close and keeps closing sticky.
        send_msg(&state.sender(), &NoopRepaint, WorkerMsg::Done);
        let outcome = state.drain_messages();
        assert!(outcome.should_close);
        assert!(!state.is_busy());
        assert!(state.closing);
        assert!(state.actions_blocked());
        assert!(!state.begin_task("New Task", "Should stay blocked while closing"));

        // Idle state allows immediate close.
        let mut idle = AppState::new_headless(String::new(), "english-data.zip".into());
        assert_eq!(idle.handle_close_request(), CloseAction::AllowClose);
        assert!(idle.closing);
    }

    #[test]
    fn test_worker_panic_unwind_clears_busy_and_honors_pending_close() {
        let mut state = AppState::new_headless(String::new(), "english-data.zip".into());
        assert!(state.begin_task("Applying Patch", "Running..."));
        assert_eq!(state.handle_close_request(), CloseAction::CancelClose);

        let tx = state.sender();
        let handle = thread::spawn(move || {
            let _guard = DoneGuard::new(tx, NoopRepaint);
            panic!("simulated worker panic");
        });
        assert!(handle.join().is_err());

        let outcome = state.drain_messages();
        assert!(!state.is_busy());
        assert!(outcome.should_close);
        assert!(state
            .log_text
            .contains("Background operation panicked unexpectedly."));
    }

    #[test]
    fn test_source_and_language_selection_resets_and_discovers_synced_overlay() {
        let dir = std::env::temp_dir().join(format!("ap-gui-source-test-{}", std::process::id()));
        let dir_b =
            std::env::temp_dir().join(format!("ap-gui-source-test-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_b);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let zip_path = dir.join("english-data.zip");
        let zip_b = dir_b.join("english-data.zip");
        let kibotl_ru = dir.join("kibotl-ru.source-pack.json.gz");
        std::fs::write(&kibotl_ru, b"stub").unwrap();

        let mut state =
            AppState::new_headless(String::new(), zip_path.to_string_lossy().into_owned());
        assert_eq!(state.selected_source, TranslationSourceId::Lani27);
        assert_eq!(state.selected_language, "en");
        assert!(!state.needs_overlay_sync());
        assert!(state.can_apply_overlay());
        assert!(state.resolve_apply_overlay().unwrap().is_none());

        // Switching to KiboTL -> 'en' (not present on disk) blocks Apply instead of silent fallback.
        state.select_source(TranslationSourceId::KiboTl);
        assert_eq!(state.selected_language, "en");
        assert!(state.needs_overlay_sync());
        assert!(!state.can_apply_overlay());
        assert!(state.resolve_apply_overlay().is_err());

        // Switching KiboTL language to 'ru' auto-selects the existing sibling pack and enables Apply.
        state.select_language("ru".into());
        assert_eq!(state.lang_pack, kibotl_ru.to_string_lossy());
        assert!(state.can_apply_overlay());
        assert_eq!(
            state.resolve_apply_overlay().unwrap(),
            Some(kibotl_ru.clone())
        );

        // Changing data_zip to another folder without kibotl-ru refreshes synced_path to None.
        state.data_zip = zip_b.to_string_lossy().into_owned();
        state.on_data_zip_changed();
        assert!(!state.can_apply_overlay());
        assert!(state.lang_pack.is_empty());

        // Switching to Ruza-Lang resets unsupported 'ru' back to 'en'.
        state.select_source(TranslationSourceId::RuzaLang);
        assert_eq!(state.selected_language, "en");
        assert!(!state.can_apply_overlay());

        // OverlaySynced updates path, selection, and summary.
        let synced_path = dir_b.join("ruza-lang-en.source-pack.json.gz");
        std::fs::write(&synced_path, b"stub").unwrap();
        send_msg(
            &state.sender(),
            &NoopRepaint,
            WorkerMsg::OverlaySynced {
                source: TranslationSourceId::RuzaLang,
                language: "en".into(),
                path: synced_path.clone(),
                summary: "Ruza-Lang [en] @ 9eeb1307 (79316 entries)".into(),
            },
        );
        state.drain_messages();
        assert_eq!(state.lang_pack, synced_path.to_string_lossy());
        assert!(state.can_apply_overlay());
        assert!(state
            .overlay_summary
            .as_deref()
            .is_some_and(|s| s.contains("Ruza-Lang [en]")));

        // Custom overlay overrides managed selection; clearing returns cleanly to BaseOnly.
        state.set_custom_overlay_path("custom.gz".into());
        assert!(state.is_custom_overlay());
        assert_eq!(
            state.resolve_apply_overlay().unwrap(),
            Some(PathBuf::from("custom.gz"))
        );
        state.set_custom_overlay_path(String::new());
        assert!(!state.is_custom_overlay());
        assert_eq!(state.selected_source, TranslationSourceId::Lani27);
        assert_eq!(state.selected_language, "en");
        assert!(state.can_apply_overlay());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn repair_actions_require_a_current_scan_or_confirmed_drift() {
        use ap_core::engine::PatchEngine;
        use ap_core::health::{ArchiveHealthIssue, ArchiveIssueKind};

        let dir = std::env::temp_dir().join(format!("ap-gui-actions-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("AzurPromiliaJP_Data/.res/default_package")).unwrap();
        std::fs::write(dir.join("GameAssembly.dll"), b"stub").unwrap();
        let engine = PatchEngine::new(&dir, default_state_dir(&dir));
        let mut state = AppState::new_headless(dir.display().to_string(), String::new());
        assert_eq!(state.primary_diagnostic_action(), DiagnosticAction::Check);
        assert!(!state.can_diagnose(DiagnosticAction::Purge));
        assert!(!state.can_diagnose(DiagnosticAction::Retire));
        let mut report = engine.inspect_health(Default::default()).unwrap();
        report.packages[0].issues.push(ArchiveHealthIssue {
            package: "default_package".into(),
            pack_index: Some(0),
            expected_filename: Some("a.r".into()),
            relative_path: None,
            kind: ArchiveIssueKind::CacheCrcMismatch,
            expected_size: 1,
            expected_crc32: 1,
            actual_size: Some(1),
            actual_crc32: Some(0),
            proven_target: true,
            shipped_copy_present: false,
            healable_from_backups: true,
            dirty_bundle_count: 1,
            missing_donor_count: 0,
            detail: None,
        });
        let tx = state.sender();
        let generation = state.folder_generation();
        let publish = |report| {
            tx.send(WorkerMsg::Health {
                generation,
                result: Ok(Box::new(HealthSnapshot {
                    report,
                    purge_plan: Ok(vec!["broken.r".into()]),
                })),
            })
            .unwrap()
        };
        publish(report.clone());
        state.drain_messages();
        assert_eq!(state.install_status, InstallStatus::RepairNeeded);
        assert_eq!(state.primary_diagnostic_action(), DiagnosticAction::Heal);
        assert!(state.can_diagnose(DiagnosticAction::Heal));
        assert!(state.can_diagnose(DiagnosticAction::Purge));
        assert!(!state.can_diagnose(DiagnosticAction::Retire));
        report.build_drift = BuildDrift::GameUpdated {
            assembly_changed: true,
            changed_packages: vec![],
        };
        publish(report);
        state.drain_messages();
        assert_eq!(state.install_status, InstallStatus::GameUpdated);
        assert!(state.can_diagnose(DiagnosticAction::Retire));
        assert!(state.begin_install_task("Repair", "Working"));
        tx.send(WorkerMsg::Done).unwrap();
        state.drain_messages();
        assert_eq!(state.primary_diagnostic_action(), DiagnosticAction::Check);
        assert!(!state.can_diagnose(DiagnosticAction::Purge));
        assert!(!state.can_diagnose(DiagnosticAction::Retire));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn game_update_notice_shows_once_per_drift_and_clears_when_resolved() {
        use ap_core::engine::{PackageVersionDrift, PatchEngine};
        let dir = std::env::temp_dir().join(format!("ap-gui-notice-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("AzurPromiliaJP_Data")).unwrap();
        std::fs::write(dir.join("GameAssembly.dll"), b"stub").unwrap();
        let engine = PatchEngine::new(&dir, default_state_dir(&dir));
        let mut state = AppState::new_headless(dir.display().to_string(), String::new());
        let tx = state.sender();
        let publish = |state: &mut AppState, drift: BuildDrift| {
            let mut status = engine.inspect_status().unwrap();
            status.build_drift = drift;
            assert!(state.begin_status_refresh());
            tx.send(WorkerMsg::Status(Ok(Box::new(InstallSummary {
                status,
                backups: Ok((0, 0)),
            }))))
            .unwrap();
            drop(DoneGuard::status(tx.clone(), NoopRepaint));
            state.drain_messages();
            state.status_pending = true;
        };
        let update = |package: &str| BuildDrift::GameUpdated {
            assembly_changed: false,
            changed_packages: vec![PackageVersionDrift {
                package: package.into(),
                receipt_version: "3299062".into(),
                current_version: "3330236".into(),
            }],
        };

        publish(&mut state, BuildDrift::Aligned);
        assert!(state.build_notice.is_none());

        publish(&mut state, update("default_package"));
        assert_eq!(state.build_notice, Some(update("default_package")));
        state.dismiss_build_notice();
        assert!(state.build_notice.is_none());

        publish(&mut state, update("default_package"));
        assert!(state.build_notice.is_none(), "same drift must not reappear");

        publish(&mut state, update("static_package"));
        assert_eq!(state.build_notice, Some(update("static_package")));

        // Switching back to the already-acknowledged drift must clear the stale unacknowledged notice.
        publish(&mut state, update("default_package"));
        assert!(
            state.build_notice.is_none(),
            "returning to an already-acknowledged drift must clear stale build_notice"
        );

        publish(&mut state, BuildDrift::Stock);
        assert!(
            state.build_notice.is_none(),
            "retired receipt clears notice"
        );

        // Resolving drift clears acknowledgement so the same drift raises a notice again.
        publish(&mut state, update("default_package"));
        assert_eq!(
            state.build_notice,
            Some(update("default_package")),
            "resolving drift must clear acknowledged drift"
        );
        state.dismiss_build_notice();
        assert!(state.build_notice.is_none());

        // Switching game folders clears acknowledged drift so the same drift notifies on the new folder.
        state.refresh_valid_game_dir();
        publish(&mut state, update("default_package"));
        assert_eq!(
            state.build_notice,
            Some(update("default_package")),
            "folder switch must reset acknowledged drift"
        );

        // Interrupted transaction suppresses the update notice because Retire is disabled until recovered.
        let mut interrupted = engine.inspect_status().unwrap();
        interrupted.interrupted_transaction = true;
        interrupted.build_drift = update("static_package");
        assert!(state.begin_status_refresh());
        tx.send(WorkerMsg::Status(Ok(Box::new(InstallSummary {
            status: interrupted,
            backups: Ok((0, 0)),
        }))))
        .unwrap();
        drop(DoneGuard::status(tx.clone(), NoopRepaint));
        state.drain_messages();
        assert_eq!(state.install_status, InstallStatus::Interrupted);
        assert!(
            state.build_notice.is_none(),
            "interrupted install must not show update modal pointing to disabled Retire action"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn health_from_previous_folder_selection_is_discarded() {
        let dir = std::env::temp_dir().join(format!("ap-gui-health-gen-{}", std::process::id()));
        for root in [&dir, &dir.join("second")] {
            std::fs::create_dir_all(root.join("AzurPromiliaJP_Data")).unwrap();
            std::fs::write(root.join("GameAssembly.dll"), b"stub").unwrap();
        }
        let mut state = AppState::new_headless(dir.display().to_string(), String::new());
        let report = |root: &Path| HealthSnapshot {
            report: InstallHealthReport {
                game_root: root.to_path_buf(),
                valid_game_layout: true,
                overall: OverallHealth::AttentionNeeded,
                assembly_sha256: None,
                interrupted_transaction: false,
                repair_journal_present: false,
                build_drift: BuildDrift::Stock,
                manifest_diff: None,
                manifest_diff_error: None,
                receipt: None,
                packages: vec![],
            },
            purge_plan: Ok(vec![]),
        };

        assert!(state.begin_health_check());
        let first_generation = state.folder_generation();
        state.game_dir = dir.join("second").display().to_string();
        state.refresh_valid_game_dir();
        assert!(state.valid_game_dir);
        let tx = state.sender();
        tx.send(WorkerMsg::Health {
            generation: first_generation,
            result: Ok(Box::new(report(&dir))),
        })
        .unwrap();
        drop(DoneGuard::new(tx.clone(), NoopRepaint));
        state.drain_messages();
        assert!(state.health.is_none(), "stale health report was accepted");
        assert_ne!(state.install_status, InstallStatus::RepairNeeded);

        assert!(state.begin_health_check());
        tx.send(WorkerMsg::Health {
            generation: state.folder_generation(),
            result: Ok(Box::new(report(&dir.join("second")))),
        })
        .unwrap();
        drop(DoneGuard::new(tx.clone(), NoopRepaint));
        state.drain_messages();
        assert_eq!(
            state.health_snapshot().unwrap().report.game_root,
            dir.join("second")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn late_status_from_previous_folder_cannot_replace_current_results_or_finish_another_task() {
        let dir = std::env::temp_dir().join(format!("ap-gui-refresh-{}", std::process::id()));
        for root in [&dir, &dir.join("second")] {
            std::fs::create_dir_all(root.join("AzurPromiliaJP_Data")).unwrap();
            std::fs::write(root.join("GameAssembly.dll"), b"stub").unwrap();
        }
        let mut state = AppState::new_headless(dir.display().to_string(), String::new());
        assert!(state.begin_status_refresh());
        assert!(!state.actions_blocked());
        state.game_dir = dir.join("second").display().to_string();
        state.refresh_valid_game_dir();
        let tx = state.sender();
        tx.send(WorkerMsg::Status(Err("Error from first folder".into())))
            .unwrap();
        drop(DoneGuard::status(tx.clone(), NoopRepaint));
        state.drain_messages();
        assert!(state.summary.is_none());
        assert!(state.begin_status_refresh());
        assert!(state.begin_health_check());
        assert_eq!(state.handle_close_request(), CloseAction::CancelClose);
        drop(DoneGuard::status(tx.clone(), NoopRepaint));
        assert!(!state.drain_messages().should_close);
        assert!(state.is_busy());
        drop(DoneGuard::new(tx, NoopRepaint));
        assert!(state.drain_messages().should_close);
        assert!(!state.begin_status_refresh());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_install_status_transitions_and_helpers() {
        let dir = std::env::temp_dir().join(format!("ap-gui-status-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("AzurPromiliaJP_Data")).unwrap();
        std::fs::write(dir.join("GameAssembly.dll"), b"stub").unwrap();

        let mut state = AppState::new_headless(String::new(), "english-data.zip".into());
        assert_eq!(state.install_status, InstallStatus::Invalid);
        assert_eq!(state.latest_log_line(), "Ready.");
        assert_eq!(state.extra_mods_count(), 0);

        state.game_dir = dir.to_string_lossy().into_owned();
        state.refresh_valid_game_dir();
        assert!(state.valid_game_dir);
        assert_eq!(state.install_status, InstallStatus::Stock);

        let state_dir = default_state_dir(&dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join(RECEIPT_FILENAME), b"{}").unwrap();
        // Done message refreshes install status automatically.
        send_msg(&state.sender(), &NoopRepaint, WorkerMsg::Done);
        state.drain_messages();
        assert_eq!(state.install_status, InstallStatus::Patched);

        // Journal overrides receipt as Interrupted.
        std::fs::write(state_dir.join(TRANSACTION_FILENAME), b"{}").unwrap();
        state.refresh_valid_game_dir();
        assert_eq!(state.install_status, InstallStatus::Interrupted);

        std::fs::remove_file(state_dir.join(TRANSACTION_FILENAME)).unwrap();
        std::fs::write(state_dir.join(REPAIR_JOURNAL_FILENAME), b"{}").unwrap();
        state.refresh_valid_game_dir();
        assert_eq!(state.install_status, InstallStatus::Interrupted);
        assert_eq!(state.primary_diagnostic_action(), DiagnosticAction::Recover);
        assert!(state.can_diagnose(DiagnosticAction::Recover));
        assert!(!state.can_diagnose(DiagnosticAction::Retire));

        state.log("First line");
        state.log("Second line");
        assert_eq!(state.latest_log_line(), "Second line");

        state.selected_features.insert("hide_hud_uid".into());
        state.disable_taa = true;
        assert_eq!(state.extra_mods_count(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
