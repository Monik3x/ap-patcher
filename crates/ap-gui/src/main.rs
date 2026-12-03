#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod state;
mod theme;
mod ui;
mod worker;

use eframe::egui;
use state::{AppState, CloseAction};
use std::sync::Arc;

struct PatcherApp {
    state: AppState,
}

impl PatcherApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme::configure(&cc.egui_ctx);
        Self {
            state: AppState::default(),
        }
    }
}

impl eframe::App for PatcherApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.state.drain_messages().should_close {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        if ctx.input(|i| i.viewport().close_requested())
            && self.state.handle_close_request() == CloseAction::CancelClose
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }

        ui::render_top_bar(&mut self.state, ctx);
        ui::render_log_panel(&mut self.state, ctx);
        ui::render_central_panel(&mut self.state, ctx);
        ui::render_build_notice(&mut self.state, ctx);
        worker::refresh_status_if_needed(&mut self.state, ctx);
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([880.0, 680.0])
            .with_min_inner_size([700.0, 520.0])
            .with_icon(Arc::new(theme::app_icon())),
        ..Default::default()
    };
    eframe::run_native(
        "Azur Promilia Patcher",
        opts,
        Box::new(|cc| Ok(Box::new(PatcherApp::new(cc)))),
    )
}
