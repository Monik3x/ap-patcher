#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod companion;
mod state;
mod theme;
mod ui;
mod worker;

use ap_core::updater::cleanup_stale_update_files;
use companion::{DockShared, DockView};
use eframe::egui;
use state::{AppState, CloseAction};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct LaunchArgs {
    /// Run the hidden launcher watcher instead of a window.
    watch: bool,
    /// Start as a frameless bar docked to the Yostar launcher.
    attach: bool,
    /// With `--attach`, do not start the launcher when it is not running.
    no_launch: bool,
}

fn parse_args(args: impl IntoIterator<Item = String>) -> LaunchArgs {
    let mut parsed = LaunchArgs::default();
    for arg in args {
        match arg.as_str() {
            "--watch" => parsed.watch = true,
            "--attach" => parsed.attach = true,
            "--no-launch" => parsed.no_launch = true,
            _ => {}
        }
    }
    parsed
}

struct PatcherApp {
    state: AppState,
    dock: Option<Arc<DockShared>>,
    last_install_poll: Option<Instant>,
}

impl PatcherApp {
    fn new(cc: &eframe::CreationContext<'_>, state: AppState) -> Self {
        theme::configure(&cc.egui_ctx);
        let dock = state
            .attach_mode
            .then(|| own_hwnd(cc))
            .flatten()
            .map(|hwnd| {
                let ctx = cc.egui_ctx.clone();
                companion::spawn_dock_thread(hwnd, move || ctx.request_repaint())
            });
        Self {
            state,
            dock,
            last_install_poll: None,
        }
    }

    fn restart_into_update(&mut self, ctx: &egui::Context) -> bool {
        let Some(exe) = self.state.take_restart_request() else {
            return false;
        };
        self.state.save_prefs();
        let args: &[&str] = if self.state.attach_mode {
            &["--attach", "--no-launch"]
        } else {
            &[]
        };
        match companion::spawn_exe(&exe, args) {
            Ok(()) => {
                let _ = self.state.handle_close_request();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                true
            }
            Err(e) => {
                self.state.log(format!("Restart the patcher manually: {e}"));
                false
            }
        }
    }
}

#[cfg(windows)]
fn own_hwnd(cc: &eframe::CreationContext<'_>) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match cc.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn own_hwnd(_cc: &eframe::CreationContext<'_>) -> Option<isize> {
    None
}

impl eframe::App for PatcherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.state.drain_messages().should_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        if let Some(dock) = &self.dock {
            dock.busy.store(self.state.is_busy(), Ordering::Relaxed);
            dock.expanded.store(
                self.state.dock_view == DockView::Expanded,
                Ordering::Relaxed,
            );
            self.state.launcher_attached = dock.launcher_attached.load(Ordering::Relaxed);
            // The launcher exited: close through the normal path so a running task finishes.
            if dock.close_requested.swap(false, Ordering::Relaxed) {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        if ctx.input(|i| i.viewport().close_requested())
            && self.state.handle_close_request() == CloseAction::CancelClose
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }

        if self.restart_into_update(ctx) {
            return;
        }

        if self.state.attach_mode && self.state.dock_view == DockView::Bar {
            ui::companion::render_bar(&mut self.state, ctx);
        } else {
            ui::render_top_bar(&mut self.state, ctx);
            ui::render_log_panel(&mut self.state, ctx);
            ui::render_central_panel(&mut self.state, ctx);
            ui::render_build_notice(&mut self.state, ctx);
        }
        worker::poll_install_changes(&mut self.state, ctx, &mut self.last_install_poll);
        worker::refresh_status_if_needed(&mut self.state, ctx);
        worker::check_updates_if_needed(&mut self.state, ctx);
        if self.state.should_auto_patch_on_attach() {
            self.state.auto_patch_triggered = true;
            self.state
                .log("Stock install detected; syncing and patching automatically.");
            worker::start_sync_and_apply(&mut self.state, ctx);
        }
        self.state.save_prefs();
    }
}

impl Drop for PatcherApp {
    fn drop(&mut self) {
        if let Some(dock) = &self.dock {
            dock.stop.store(true, Ordering::Relaxed);
        }
    }
}

fn main() -> eframe::Result<()> {
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|d| d.to_path_buf()))
    {
        cleanup_stale_update_files(&dir);
    }

    let args = parse_args(std::env::args().skip(1));
    if args.watch {
        companion::run_background_watcher();
        return Ok(());
    }

    // One docked companion at a time; a restarted one waits briefly for its predecessor.
    let _instance = if args.attach {
        match companion::acquire_companion_instance() {
            Some(guard) => Some(guard),
            None => return Ok(()),
        }
    } else {
        None
    };

    let mut state = AppState::default();
    let viewport = if args.attach {
        state.attach_mode = true;
        state.dock_view = DockView::Bar;
        if !args.no_launch {
            worker::launch_launcher_if_needed(&mut state);
        }
        egui::ViewportBuilder::default()
            .with_inner_size([640.0, companion::BAR_HEIGHT_DIP])
            .with_min_inner_size([200.0, companion::BAR_HEIGHT_DIP])
            .with_decorations(false)
            .with_taskbar(false)
            .with_active(false)
            // Created on top, never lowered: see `companion::DockCommand`.
            .with_window_level(egui::WindowLevel::AlwaysOnTop)
    } else {
        egui::ViewportBuilder::default()
            .with_inner_size([880.0, 680.0])
            .with_min_inner_size([700.0, 520.0])
    };
    let opts = eframe::NativeOptions {
        viewport: viewport.with_icon(Arc::new(theme::app_icon())),
        ..Default::default()
    };
    eframe::run_native(
        "Azur Promilia Patcher",
        opts,
        Box::new(move |cc| Ok(Box::new(PatcherApp::new(cc, state)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_parse_known_flags_and_ignore_others() {
        let parse = |a: &[&str]| parse_args(a.iter().map(|s| s.to_string()));
        assert_eq!(parse(&[]), LaunchArgs::default());
        assert_eq!(
            parse(&["--attach", "--no-launch", "--unknown"]),
            LaunchArgs {
                watch: false,
                attach: true,
                no_launch: true
            }
        );
        assert!(parse(&["--watch"]).watch);
    }
}
