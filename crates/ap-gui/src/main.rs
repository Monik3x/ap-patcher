#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod state;
mod ui;
mod worker;

use eframe::egui;
use state::{AppState, CloseAction};

#[derive(Default)]
struct PatcherApp {
    state: AppState,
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
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([820.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Azur Promilia Open-Source Patcher",
        opts,
        Box::new(|_cc| Ok(Box::new(PatcherApp::default()))),
    )
}
