use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Rect,
    Response, RichText, Sense, Stroke, StrokeKind, TextStyle, Ui, Vec2,
};
use std::sync::Arc;

/// Cherry Noir palette derived from `cherry-noir.json` with high-contrast surface separation.
pub mod palette {
    use eframe::egui::Color32;

    pub const CANVAS: Color32 = Color32::from_rgb(13, 10, 12); // #0d0a0c
    pub const CHROME: Color32 = Color32::from_rgb(17, 12, 15); // #110c0f
    pub const TERMINAL_BG: Color32 = Color32::from_rgb(11, 8, 10); // #0b080a
    pub const INPUT_BG: Color32 = Color32::from_rgb(16, 11, 14); // #100b0e

    pub const SURFACE: Color32 = Color32::from_rgb(23, 16, 20); // #171014
    pub const SURFACE_RAISED: Color32 = Color32::from_rgb(33, 20, 27); // #21141b
    pub const SURFACE_HOVER: Color32 = Color32::from_rgb(50, 30, 40); // #321e28
    pub const SURFACE_OVERLAY: Color32 = Color32::from_rgb(40, 24, 32); // #281820

    pub const BORDER: Color32 = Color32::from_rgb(52, 32, 41); // #342029 (high-contrast border)
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(76, 46, 60); // #4c2e3c
    pub const BORDER_HOVER: Color32 = Color32::from_rgb(108, 58, 79); // #6c3a4f

    pub const TEXT: Color32 = Color32::from_rgb(236, 226, 230); // #ece2e6
    pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(198, 172, 182); // #c6acb6
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(166, 138, 150); // #a68a96
    pub const TEXT_DISABLED: Color32 = Color32::from_rgb(116, 94, 104); // #745e68

    pub const ACCENT: Color32 = Color32::from_rgb(194, 28, 74); // restrained cherry crimson
    pub const ACCENT_HOVER: Color32 = Color32::from_rgb(218, 36, 86); // #da2456
    pub const ACCENT_ACTIVE: Color32 = Color32::from_rgb(162, 22, 60); // #a2163c
    pub const ACCENT_FG: Color32 = Color32::from_rgb(255, 242, 245); // #fff2f5

    pub const ACCENT_UNDERLINE: Color32 = Color32::from_rgb(196, 46, 88); // subtle tab underline
    pub const SELECTED_BG: Color32 = Color32::from_rgb(38, 22, 30); // quiet plum selection tint
    pub const SELECTED_BG_HOVER: Color32 = Color32::from_rgb(48, 28, 38);
    pub const SELECTED_BORDER: Color32 = Color32::from_rgb(86, 50, 66); // restrained plum-rose border
    pub const ACCENT_SURFACE: Color32 = Color32::from_rgb(48, 22, 33); // muted plum-cherry tint
    pub const ACCENT_SURFACE_BORDER: Color32 = Color32::from_rgb(106, 46, 70);
    pub const ACCENT_SURFACE_FG: Color32 = Color32::from_rgb(245, 224, 231);

    pub const SUCCESS: Color32 = Color32::from_rgb(76, 217, 150); // #4cd996
    pub const SUCCESS_SURFACE: Color32 = Color32::from_rgb(16, 40, 30); // #10281e
    pub const SUCCESS_BORDER: Color32 = Color32::from_rgb(34, 86, 62); // #22563e
    pub const SUCCESS_FG: Color32 = Color32::from_rgb(176, 242, 208); // #b0f2d0

    pub const WARNING: Color32 = Color32::from_rgb(232, 132, 52); // #e88434
    pub const WARNING_SURFACE: Color32 = Color32::from_rgb(56, 32, 16); // #382010
    pub const WARNING_BORDER: Color32 = Color32::from_rgb(112, 64, 28); // #70401c
    pub const WARNING_FG: Color32 = Color32::from_rgb(255, 201, 143); // #ffc98f

    pub const ERROR: Color32 = Color32::from_rgb(224, 52, 92); // #e0345c
    pub const ERROR_SURFACE: Color32 = Color32::from_rgb(58, 17, 29); // #3a111d
    pub const ERROR_BORDER: Color32 = Color32::from_rgb(122, 34, 56); // #7a2238
    pub const ERROR_FG: Color32 = Color32::from_rgb(255, 217, 223); // #ffd9df
}

pub const FONT_SEMIBOLD: &str = "semibold";

pub fn semibold_family() -> FontFamily {
    FontFamily::Name(Arc::from(FONT_SEMIBOLD))
}

pub fn semibold_text(text: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(text)
        .font(FontId::new(size, semibold_family()))
        .color(color)
}

#[derive(Clone, Copy)]
pub enum Tone {
    Neutral,
    Accent,
    Success,
    Warning,
    Error,
}

impl Tone {
    pub fn colors(self) -> (Color32, Color32, Color32, Color32) {
        // (surface_bg, border, text_fg, dot_color)
        match self {
            Self::Neutral => (
                palette::SURFACE_RAISED,
                palette::BORDER_STRONG,
                palette::TEXT_SECONDARY,
                palette::TEXT_MUTED,
            ),
            Self::Accent => (
                palette::SURFACE_RAISED,
                palette::BORDER_STRONG,
                palette::TEXT_SECONDARY,
                palette::ACCENT_HOVER,
            ),
            Self::Success => (
                palette::SUCCESS_SURFACE,
                palette::SUCCESS_BORDER,
                palette::SUCCESS_FG,
                palette::SUCCESS,
            ),
            Self::Warning => (
                palette::WARNING_SURFACE,
                palette::WARNING_BORDER,
                palette::WARNING_FG,
                palette::WARNING,
            ),
            Self::Error => (
                palette::ERROR_SURFACE,
                palette::ERROR_BORDER,
                palette::ERROR_FG,
                palette::ERROR,
            ),
        }
    }
}

/// Configure fonts, Cherry Noir visuals, and crisp high-contrast spacing once at startup.
pub fn configure(ctx: &egui::Context) {
    install_fonts(ctx);

    let mut style = (*ctx.style()).clone();
    style.animation_time = 0.0;

    style.text_styles = [
        (TextStyle::Heading, FontId::new(17.5, semibold_family())),
        (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.5, semibold_family())),
        (
            TextStyle::Small,
            FontId::new(12.5, FontFamily::Proportional),
        ),
        (
            TextStyle::Monospace,
            FontId::new(13.0, FontFamily::Monospace),
        ),
    ]
    .into();

    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 6.0);
    style.spacing.interact_size = Vec2::new(36.0, 30.0);
    style.spacing.combo_height = 240.0;
    style.spacing.slider_width = 160.0;
    style.spacing.window_margin = Margin::same(12);
    style.spacing.scroll.bar_width = 7.0;
    style.spacing.scroll.handle_min_length = 24.0;

    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(palette::TEXT);
    v.panel_fill = palette::CANVAS;
    v.window_fill = palette::SURFACE_OVERLAY;
    v.faint_bg_color = palette::SURFACE;
    v.extreme_bg_color = palette::INPUT_BG;
    v.code_bg_color = palette::TERMINAL_BG;
    v.hyperlink_color = palette::ACCENT_HOVER;
    v.warn_fg_color = palette::WARNING_FG;
    v.error_fg_color = palette::ERROR_FG;

    v.window_corner_radius = CornerRadius::same(8);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);

    v.selection.bg_fill = palette::ACCENT_SURFACE;
    v.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT);

    v.widgets.noninteractive.bg_fill = palette::SURFACE;
    v.widgets.noninteractive.weak_bg_fill = palette::SURFACE;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(6);

    v.widgets.inactive.bg_fill = palette::SURFACE_RAISED;
    v.widgets.inactive.weak_bg_fill = palette::SURFACE_RAISED;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT);
    v.widgets.inactive.corner_radius = CornerRadius::same(6);

    v.widgets.hovered.bg_fill = palette::SURFACE_HOVER;
    v.widgets.hovered.weak_bg_fill = palette::SURFACE_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_HOVER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, palette::ACCENT_SURFACE_FG);
    v.widgets.hovered.corner_radius = CornerRadius::same(6);
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.bg_fill = palette::ACCENT_SURFACE;
    v.widgets.active.weak_bg_fill = palette::ACCENT_SURFACE;
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, palette::ACCENT_FG);
    v.widgets.active.corner_radius = CornerRadius::same(6);
    v.widgets.active.expansion = 0.0;

    v.widgets.open.bg_fill = palette::SURFACE_OVERLAY;
    v.widgets.open.weak_bg_fill = palette::SURFACE_OVERLAY;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT);
    v.widgets.open.fg_stroke = Stroke::new(1.0_f32, palette::TEXT);
    v.widgets.open.corner_radius = CornerRadius::same(6);

    v.popup_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(150),
    };

    style.visuals = v;
    ctx.set_style(style);
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    let mut installed_ui = false;
    if let Some(bytes) = load_first_existing_font(&[
        r"C:\Windows\Fonts\segoeui.ttf",
        "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    ]) {
        fonts
            .font_data
            .insert("ui_regular".into(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "ui_regular".into());
        installed_ui = true;
    }

    let mut semibold_chain: Vec<String> = Vec::new();
    if let Some(bytes) = load_first_existing_font(&[
        r"C:\Windows\Fonts\seguisb.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
        "/usr/share/fonts/truetype/inter/Inter-SemiBold.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
    ]) {
        fonts
            .font_data
            .insert("ui_semibold".into(), Arc::new(FontData::from_owned(bytes)));
        semibold_chain.push("ui_semibold".into());
    } else if installed_ui {
        semibold_chain.push("ui_regular".into());
    }
    if let Some(prop) = fonts.families.get(&FontFamily::Proportional) {
        for fallback in prop {
            if !semibold_chain.contains(fallback) {
                semibold_chain.push(fallback.clone());
            }
        }
    }
    fonts.families.insert(semibold_family(), semibold_chain);

    if let Some(bytes) = load_first_existing_font(&[
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\CascadiaMono.ttf",
        "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ]) {
        let mut mono = FontData::from_owned(bytes);
        mono.tweak.y_offset = 1.5;
        fonts.font_data.insert("ui_mono".into(), Arc::new(mono));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "ui_mono".into());
    }

    ctx.set_fonts(fonts);
}

fn load_first_existing_font(candidates: &[&str]) -> Option<Vec<u8>> {
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if !bytes.is_empty() {
                return Some(bytes);
            }
        }
    }
    None
}

/// Procedurally rendered 64x64 Cherry Noir starlight emblem so the window never shows the generic eframe icon.
pub fn app_icon() -> egui::IconData {
    const SIZE: usize = 64;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let half = SIZE as f32 * 0.5;
    let box_half = 27.5_f32;
    let corner_r = 13.5_f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5 - half;
            let py = y as f32 + 0.5 - half;

            // Signed distance to rounded square background.
            let qx = px.abs() - (box_half - corner_r);
            let qy = py.abs() - (box_half - corner_r);
            let outside = (qx.max(0.0).hypot(qy.max(0.0))) + qx.max(qy).min(0.0) - corner_r;
            let bg_alpha = (0.5 - outside).clamp(0.0, 1.0);
            if bg_alpha <= 0.0 {
                continue;
            }

            // Deep Cherry Noir plum vertical gradient.
            let t = ((y as f32) / (SIZE as f32 - 1.0)).clamp(0.0, 1.0);
            let mut r = 30.0 * (1.0 - t) + 14.0 * t;
            let mut g = 16.0 * (1.0 - t) + 9.0 * t;
            let mut b = 23.0 * (1.0 - t) + 13.0 * t;

            // Subtle cherry ambient glow behind the star.
            let dist = px.hypot(py);
            let glow = (1.0 - dist / 26.0).clamp(0.0, 1.0).powi(2) * 0.42;
            r = r * (1.0 - glow) + 185.0 * glow;
            g = g * (1.0 - glow) + 24.0 * glow;
            b = b * (1.0 - glow) + 68.0 * glow;

            // Crisp rim border inside the rounded square.
            let border = (1.0 - (outside + 1.4).abs() / 1.1).clamp(0.0, 1.0) * 0.85;
            r = r * (1.0 - border) + 138.0 * border;
            g = g * (1.0 - border) + 38.0 * border;
            b = b * (1.0 - border) + 72.0 * border;

            // 4-point star emblem (astroid-like pinched diamond).
            let ax = px.abs();
            let ay = py.abs();
            let star_val = (ax / 19.5).powf(0.62) + (ay / 19.5).powf(0.62);
            let star_edge = (1.0 - star_val) * 14.0;
            let star_cov = (0.5 + star_edge).clamp(0.0, 1.0);
            if star_cov > 0.0 {
                let core = (1.0 - dist / 14.0).clamp(0.0, 1.0);
                let sr = 224.0 * (1.0 - core * 0.3) + 255.0 * (core * 0.3);
                let sg = 34.0 * (1.0 - core * 0.55) + 160.0 * (core * 0.55);
                let sb = 86.0 * (1.0 - core * 0.55) + 190.0 * (core * 0.55);
                r = r * (1.0 - star_cov) + sr * star_cov;
                g = g * (1.0 - star_cov) + sg * star_cov;
                b = b * (1.0 - star_cov) + sb * star_cov;
            }

            // Bright star core dot.
            let core_cov = (3.4 - dist).clamp(0.0, 1.0);
            if core_cov > 0.0 {
                r = r * (1.0 - core_cov) + 255.0 * core_cov;
                g = g * (1.0 - core_cov) + 236.0 * core_cov;
                b = b * (1.0 - core_cov) + 242.0 * core_cov;
            }

            let idx = (y * SIZE + x) * 4;
            rgba[idx] = r.clamp(0.0, 255.0).round() as u8;
            rgba[idx + 1] = g.clamp(0.0, 255.0).round() as u8;
            rgba[idx + 2] = b.clamp(0.0, 255.0).round() as u8;
            rgba[idx + 3] = (bg_alpha * 255.0).round() as u8;
        }
    }

    egui::IconData {
        rgba,
        width: SIZE as u32,
        height: SIZE as u32,
    }
}

/// Borderless full-width section layout directly on the canvas (no enclosing card box).
pub fn section<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> R {
    let target_w = ui.available_width();
    ui.vertical(|ui| {
        ui.set_min_width(target_w.max(0.0));
        add_contents(ui)
    })
    .inner
}

/// Draw a full-width 1px hairline divider on the canvas.
pub fn divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(1.0), 1.0),
        Sense::hover(),
    );
    ui.painter().rect_filled(rect, 0.0, palette::BORDER);
}

/// Paint a crisp full-bleed 1px horizontal border along the top or bottom seam of the panel.
pub fn panel_edge_stroke(ui: &Ui, top: bool) {
    let rect = ui.clip_rect();
    let y = if top {
        rect.top() + 0.5
    } else {
        rect.bottom() - 0.5
    };
    ui.painter().line_segment(
        [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
        Stroke::new(1.0_f32, palette::BORDER),
    );
}

/// Clean borderless inline status indicator (colored dot + label, no enclosing pill outline).
pub fn status_badge(ui: &mut Ui, label: &str, tone: Tone) {
    let galley = status_badge_text(ui, label, tone);
    let desired = Vec2::new(
        STATUS_TEXT_OFFSET + galley.size().x,
        galley.size().y.max(22.0),
    );
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    paint_status_badge(ui, rect, galley, tone);
}

const STATUS_DOT_SIZE: f32 = 7.0;
const STATUS_TEXT_OFFSET: f32 = STATUS_DOT_SIZE + 7.0;

fn status_badge_text(ui: &Ui, label: &str, tone: Tone) -> Arc<egui::Galley> {
    let fg = match tone {
        Tone::Neutral => palette::TEXT_MUTED,
        Tone::Success | Tone::Accent => palette::TEXT_SECONDARY,
        Tone::Warning => palette::WARNING_FG,
        Tone::Error => palette::ERROR_FG,
    };
    let font = FontId::new(12.5, semibold_family());
    ui.painter().layout_no_wrap(label.to_string(), font, fg)
}

fn paint_status_badge(ui: &Ui, rect: Rect, galley: Arc<egui::Galley>, tone: Tone) {
    let (_, _, _, dot) = tone.colors();
    let painter = ui.painter();
    let radius = STATUS_DOT_SIZE * 0.5;
    let dot_center = egui::pos2(rect.left() + radius, rect.center().y + 0.5);
    painter.circle_filled(dot_center, radius, dot);
    let text_pos = egui::pos2(
        rect.left() + STATUS_TEXT_OFFSET,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.galley(text_pos, galley, palette::TEXT);
}

/// Outcome returned by `path_input` for inline text edits, folder browse, and optional clear.
pub struct PathInputResponse {
    pub changed: bool,
    pub browse_clicked: bool,
    pub clear_clicked: bool,
}

/// Full-width monospace path input with vertically centered text and an inline folder icon button.
pub fn path_input(
    ui: &mut Ui,
    enabled: bool,
    value: &mut String,
    hint: &str,
    browse_tooltip: &str,
    show_clear: bool,
) -> PathInputResponse {
    let mut changed = false;
    let mut browse_clicked = false;
    let mut clear_clicked = false;

    let total_w = ui.available_width().max(120.0);
    let box_h = 34.0;
    let icon_w = 26.0;
    let icons_reserved = if show_clear {
        icon_w * 2.0 + 10.0
    } else {
        icon_w + 6.0
    };
    let text_w = (total_w - icons_reserved - 16.0).max(60.0);

    let id = ui.make_persistent_id(ui.next_auto_id());
    let frame_focused = ui.memory(|m| m.has_focus(id));
    let border_color = if frame_focused {
        palette::SELECTED_BORDER
    } else {
        palette::BORDER_STRONG
    };

    egui::Frame::new()
        .fill(palette::INPUT_BG)
        .stroke(Stroke::new(1.0_f32, border_color))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin {
            left: 10,
            right: 5,
            top: 0,
            bottom: 0,
        })
        .show(ui, |ui| {
            let inner_w = (total_w - 15.0).max(80.0);
            ui.allocate_ui_with_layout(
                Vec2::new(inner_w, box_h),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let edit = egui::TextEdit::singleline(value)
                        .id(id)
                        .frame(false)
                        .font(FontId::monospace(13.0))
                        .vertical_align(egui::Align::Center)
                        .desired_width(text_w)
                        .min_size(Vec2::new(text_w, box_h))
                        .margin(Margin {
                            left: 0,
                            right: 0,
                            top: 2,
                            bottom: 0,
                        })
                        .hint_text(hint);
                    if ui.add_enabled(enabled, edit).changed() {
                        changed = true;
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;

                        let folder_resp =
                            inline_folder_button(ui, enabled).on_hover_text(browse_tooltip);
                        if folder_resp.clicked() && enabled {
                            browse_clicked = true;
                        }

                        if show_clear {
                            let clear_resp =
                                inline_clear_button(ui, enabled).on_hover_text("Clear");
                            if clear_resp.clicked() && enabled {
                                clear_clicked = true;
                            }
                        }
                    });
                },
            );
        });

    PathInputResponse {
        changed,
        browse_clicked,
        clear_clicked,
    }
}

fn inline_folder_button(ui: &mut Ui, enabled: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(26.0, 24.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let painter = ui.painter();
    if resp.hovered() && enabled {
        painter.rect_filled(rect, CornerRadius::same(4), palette::SURFACE_HOVER);
    }

    let stroke_color = if !enabled {
        palette::TEXT_DISABLED
    } else if resp.hovered() {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };

    // Crisp 14x11 vector folder outline.
    let cx = rect.center().x;
    let cy = rect.center().y;
    let left = cx - 7.0;
    let right = cx + 7.0;
    let top = cy - 5.2;
    let bottom = cy + 5.2;
    let tab_y = top + 2.4;
    let stroke = Stroke::new(1.3_f32, stroke_color);

    let pts = [
        egui::pos2(left, top + 1.0),
        egui::pos2(left + 4.8, top + 1.0),
        egui::pos2(left + 6.4, tab_y),
        egui::pos2(right, tab_y),
        egui::pos2(right, bottom),
        egui::pos2(left, bottom),
        egui::pos2(left, top + 1.0),
    ];
    painter.add(egui::Shape::line(pts.to_vec(), stroke));
    resp
}

fn inline_clear_button(ui: &mut Ui, enabled: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(
        Vec2::new(24.0, 24.0),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let painter = ui.painter();
    if resp.hovered() && enabled {
        painter.rect_filled(rect, CornerRadius::same(4), palette::SURFACE_HOVER);
    }

    let stroke_color = if !enabled {
        palette::TEXT_DISABLED
    } else if resp.hovered() {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };
    let c = rect.center();
    let d = 3.5;
    let stroke = Stroke::new(1.4_f32, stroke_color);
    painter.line_segment(
        [egui::pos2(c.x - d, c.y - d), egui::pos2(c.x + d, c.y + d)],
        stroke,
    );
    painter.line_segment(
        [egui::pos2(c.x + d, c.y - d), egui::pos2(c.x - d, c.y + d)],
        stroke,
    );
    resp
}

/// Crisp vector-painted disclosure chevron + label button (never relies on font glyphs).
pub fn disclosure_toggle(ui: &mut Ui, expanded: bool, label: &str, color: Color32) -> Response {
    disclosure(ui, expanded, label, color, None)
}

pub fn disclosure_row(ui: &mut Ui, expanded: bool, label: &str, status: (&str, Tone)) -> Response {
    disclosure(ui, expanded, label, palette::TEXT, Some(status))
}

fn disclosure(
    ui: &mut Ui,
    expanded: bool,
    label: &str,
    color: Color32,
    status: Option<(&str, Tone)>,
) -> Response {
    let text_galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::new(12.5, semibold_family()),
        color,
    );
    let desired = if status.is_some() {
        Vec2::new(ui.available_width(), 36.0)
    } else {
        Vec2::new(16.0 + text_galley.size().x + 4.0, 24.0)
    };
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    resp.widget_info(|| {
        let name = match status {
            Some((status, _)) => format!("{label}, {status}"),
            None => label.to_string(),
        };
        egui::WidgetInfo::labeled(egui::WidgetType::CollapsingHeader, ui.is_enabled(), name)
    });
    let fg = if resp.hovered() { palette::TEXT } else { color };

    let painter = ui.painter();
    if let Some((status, tone)) = status {
        if resp.hovered() {
            painter.rect_filled(rect, 4, palette::SURFACE);
        }
        if resp.has_focus() {
            painter.rect_stroke(rect, 4, (1.0, palette::BORDER_HOVER), StrokeKind::Inside);
        }
        let galley = status_badge_text(ui, status, tone);
        let mut badge = rect.shrink2(Vec2::new(8.0, 0.0));
        badge.min.x = badge.right() - STATUS_TEXT_OFFSET - galley.size().x;
        paint_status_badge(ui, badge, galley, tone);
    }
    let cx = rect.left() + 6.0;
    let cy = rect.center().y;
    let stroke = Stroke::new(1.6_f32, fg);
    if expanded {
        painter.line_segment(
            [egui::pos2(cx - 3.5, cy - 1.5), egui::pos2(cx, cy + 2.5)],
            stroke,
        );
        painter.line_segment(
            [egui::pos2(cx, cy + 2.5), egui::pos2(cx + 3.5, cy - 1.5)],
            stroke,
        );
    } else {
        painter.line_segment(
            [egui::pos2(cx - 1.5, cy - 3.5), egui::pos2(cx + 2.5, cy)],
            stroke,
        );
        painter.line_segment(
            [egui::pos2(cx + 2.5, cy), egui::pos2(cx - 1.5, cy + 3.5)],
            stroke,
        );
    }

    let text_pos = egui::pos2(
        rect.left() + 16.0,
        rect.center().y - text_galley.size().y * 0.5,
    );
    painter.text(
        text_pos,
        egui::Align2::LEFT_TOP,
        label,
        FontId::new(12.5, semibold_family()),
        fg,
    );
    resp
}

/// Crisp Cherry Noir square checkbox with crimson checked state and vector checkmark.
pub fn checkbox(ui: &mut Ui, checked: &mut bool, label: &str) -> Response {
    let enabled = ui.is_enabled();
    let fg = if enabled {
        palette::TEXT
    } else {
        palette::TEXT_DISABLED
    };
    let font = FontId::new(14.0, FontFamily::Proportional);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), fg);
    let box_size = 16.0;
    let gap = 9.0;
    let desired = Vec2::new(box_size + gap + galley.size().x, galley.size().y.max(22.0));
    let (rect, mut resp) = ui.allocate_exact_size(desired, Sense::click());
    if resp.clicked() && enabled {
        *checked = !*checked;
        resp.mark_changed();
    }

    let box_rect = Rect::from_center_size(
        egui::pos2(rect.left() + box_size * 0.5, rect.center().y),
        Vec2::splat(box_size),
    );
    let (fill, border_col) = if *checked {
        if enabled {
            let bg = if resp.hovered() {
                palette::ACCENT_HOVER
            } else {
                palette::ACCENT
            };
            (bg, palette::ACCENT_HOVER)
        } else {
            (palette::ACCENT_SURFACE, palette::BORDER)
        }
    } else if resp.hovered() && enabled {
        (palette::SURFACE_HOVER, palette::BORDER_HOVER)
    } else {
        (palette::INPUT_BG, palette::BORDER_STRONG)
    };

    let painter = ui.painter();
    painter.rect(
        box_rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(1.0_f32, border_col),
        StrokeKind::Inside,
    );

    if *checked {
        let check_col = if enabled {
            palette::ACCENT_FG
        } else {
            palette::TEXT_MUTED
        };
        let check_stroke = Stroke::new(1.8_f32, check_col);
        let p1 = egui::pos2(box_rect.left() + 3.8, box_rect.center().y + 0.3);
        let p2 = egui::pos2(box_rect.left() + 6.8, box_rect.bottom() - 4.0);
        let p3 = egui::pos2(box_rect.right() - 3.6, box_rect.top() + 4.4);
        painter.line_segment([p1, p2], check_stroke);
        painter.line_segment([p2, p3], check_stroke);
    }

    let text_pos = egui::pos2(
        box_rect.right() + gap,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.text(text_pos, egui::Align2::LEFT_TOP, label, font, fg);
    resp
}

/// Small uppercase section label inside cards.
pub fn section_eyebrow(ui: &mut Ui, label: &str) {
    ui.label(semibold_text(
        label.to_uppercase(),
        11.0,
        palette::TEXT_MUTED,
    ));
}

/// Primary Cherry Crimson CTA button (36px height).
pub fn primary_button(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        if enabled {
            v.widgets.inactive.weak_bg_fill = palette::ACCENT;
            v.widgets.inactive.bg_fill = palette::ACCENT;
            v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT);
            v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::ACCENT_FG);

            v.widgets.hovered.weak_bg_fill = palette::ACCENT_HOVER;
            v.widgets.hovered.bg_fill = palette::ACCENT_HOVER;
            v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_HOVER);
            v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, palette::ACCENT_FG);

            v.widgets.active.weak_bg_fill = palette::ACCENT_ACTIVE;
            v.widgets.active.bg_fill = palette::ACCENT_ACTIVE;
            v.widgets.active.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_ACTIVE);
            v.widgets.active.fg_stroke = Stroke::new(1.0_f32, palette::ACCENT_FG);
        } else {
            v.widgets.noninteractive.weak_bg_fill = palette::SURFACE_RAISED;
            v.widgets.noninteractive.bg_fill = palette::SURFACE_RAISED;
            v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
        }

        let text_color = if enabled {
            palette::ACCENT_FG
        } else {
            palette::TEXT_DISABLED
        };
        let btn = egui::Button::new(semibold_text(label, 14.0, text_color))
            .min_size(Vec2::new(124.0, 36.0))
            .corner_radius(CornerRadius::same(7));
        ui.add_enabled(enabled, btn)
    })
    .inner
}

/// Subtle highlighted utility button (quiet plum fill + soft rose border, never loud red).
pub fn accent_surface_button(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    ui.scope(|ui| {
        let v = ui.visuals_mut();
        v.widgets.inactive.weak_bg_fill = palette::SELECTED_BG;
        v.widgets.inactive.bg_fill = palette::SELECTED_BG;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::SELECTED_BORDER);
        v.widgets.hovered.weak_bg_fill = palette::SELECTED_BG_HOVER;
        v.widgets.hovered.bg_fill = palette::SELECTED_BG_HOVER;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT_SURFACE_BORDER);

        let text_color = if enabled {
            palette::TEXT
        } else {
            palette::TEXT_DISABLED
        };
        let btn = egui::Button::new(semibold_text(label, 13.0, text_color))
            .min_size(Vec2::new(0.0, 30.0))
            .corner_radius(CornerRadius::same(6));
        ui.add_enabled(enabled, btn)
    })
    .inner
}

/// Secondary raised button (comfortable 36px height for action bar peers).
pub fn secondary_action_button(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    let text_color = if enabled {
        palette::TEXT
    } else {
        palette::TEXT_DISABLED
    };
    let btn = egui::Button::new(semibold_text(label, 13.5, text_color))
        .fill(palette::SURFACE_RAISED)
        .stroke(Stroke::new(1.0_f32, palette::BORDER_STRONG))
        .min_size(Vec2::new(112.0, 36.0))
        .corner_radius(CornerRadius::same(7));
    ui.add_enabled(enabled, btn)
}

/// Compact inline utility button (Browse, Auto-Detect, Sync, Copy, Clear).
pub fn quiet_button(ui: &mut Ui, enabled: bool, label: &str) -> Response {
    let text_color = if enabled {
        palette::TEXT_SECONDARY
    } else {
        palette::TEXT_DISABLED
    };
    let btn = egui::Button::new(semibold_text(label, 12.5, text_color))
        .fill(palette::SURFACE_RAISED)
        .stroke(Stroke::new(1.0_f32, palette::BORDER))
        .min_size(Vec2::new(0.0, 28.0))
        .corner_radius(CornerRadius::same(6));
    ui.add_enabled(enabled, btn)
}

/// Borderless navigation tab with a crisp bottom underline for the active tab.
pub fn nav_tab(ui: &mut Ui, selected: bool, label: &str, badge: Option<&str>) -> Response {
    let display = match badge {
        Some(b) => format!("{label}  {b}"),
        None => label.to_string(),
    };
    let font = FontId::new(13.5, semibold_family());
    let fg = if selected {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };
    let galley = ui
        .painter()
        .layout_no_wrap(display.clone(), font.clone(), fg);
    let pad_x = 12.0;
    let desired = Vec2::new(galley.size().x + pad_x * 2.0, 32.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });

    let painter = ui.painter();
    if resp.hovered() && !selected {
        painter.rect_filled(rect, CornerRadius::same(6), palette::SURFACE_RAISED);
    }

    let text_color = if selected || resp.hovered() {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };
    let text_pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5,
    );
    painter.text(text_pos, egui::Align2::LEFT_TOP, display, font, text_color);

    if selected {
        let underline = Rect::from_min_max(
            egui::pos2(rect.left() + 8.0, rect.bottom() - 2.0),
            egui::pos2(rect.right() - 8.0, rect.bottom()),
        );
        painter.rect_filled(underline, CornerRadius::same(1), palette::ACCENT_UNDERLINE);
    }

    resp
}

/// Selectable chip button for small visible choice sets (quiet plum highlight + subtle underline).
pub fn choice_chip(ui: &mut Ui, enabled: bool, selected: bool, label: &str) -> Response {
    let font = FontId::new(12.5, semibold_family());
    let fg = if !enabled {
        palette::TEXT_DISABLED
    } else if selected {
        palette::TEXT
    } else {
        palette::TEXT_MUTED
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), fg);
    let desired = Vec2::new((galley.size().x + 20.0).max(38.0), 28.0);
    let (rect, resp) = ui.allocate_exact_size(
        desired,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );

    let (bg, border) = if selected {
        (palette::SELECTED_BG, palette::SELECTED_BORDER)
    } else if resp.hovered() && enabled {
        (palette::SURFACE_RAISED, palette::BORDER_HOVER)
    } else {
        (palette::INPUT_BG, palette::BORDER)
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(6),
        bg,
        Stroke::new(1.0_f32, border),
        StrokeKind::Inside,
    );

    if selected && enabled {
        let accent_bar = Rect::from_min_max(
            egui::pos2(rect.left() + 7.0, rect.bottom() - 2.0),
            egui::pos2(rect.right() - 7.0, rect.bottom() - 0.5),
        );
        painter.rect_filled(accent_bar, CornerRadius::same(1), palette::ACCENT_UNDERLINE);
    }

    let text_color = if !enabled {
        palette::TEXT_DISABLED
    } else if selected || resp.hovered() {
        palette::TEXT
    } else {
        palette::TEXT_SECONDARY
    };
    let text_pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5,
        rect.center().y - galley.size().y * 0.5 - if selected { 0.5 } else { 0.0 },
    );
    painter.text(text_pos, egui::Align2::LEFT_TOP, label, font, text_color);

    resp
}

/// Slim, single-indicator Cherry Noir progress bar (no duplicate spinners!).
/// Supports both determinate (`Some(0.0..=1.0)`) and smooth indeterminate (`None`) modes.
pub fn progress_bar(ui: &mut Ui, fraction: Option<f32>) {
    let desired = Vec2::new(ui.available_width().max(80.0), 7.0);
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let radius = CornerRadius::same(4);
    let painter = ui.painter();

    painter.rect(
        rect,
        radius,
        palette::SURFACE_RAISED,
        Stroke::new(1.0_f32, palette::BORDER),
        StrokeKind::Inside,
    );

    let inner = rect.shrink(1.0);
    if inner.width() <= 2.0 {
        return;
    }

    match fraction {
        Some(f) => {
            let clamped = f.clamp(0.0, 1.0);
            if clamped > 0.0 {
                let fill_w = (inner.width() * clamped).max(6.0).min(inner.width());
                let fill_rect = Rect::from_min_size(inner.min, Vec2::new(fill_w, inner.height()));
                painter.rect_filled(fill_rect, CornerRadius::same(3), palette::ACCENT);
                // Subtle cherry top sheen for crispness.
                let sheen = Rect::from_min_size(inner.min, Vec2::new(fill_w, 1.5));
                painter.rect_filled(sheen, CornerRadius::same(2), palette::ACCENT_HOVER);
            }
        }
        None => {
            let t = ui.ctx().input(|i| i.time) as f32;
            let phase = (t * 0.75) % 1.0;
            let seg_w = (inner.width() * 0.28).max(36.0);
            let travel = inner.width() + seg_w;
            let x0 = (inner.left() - seg_w + travel * phase).max(inner.left());
            let x1 = (inner.left() - seg_w + travel * phase + seg_w).min(inner.right());
            if x1 > x0 {
                let fill_rect =
                    Rect::from_min_max(egui::pos2(x0, inner.top()), egui::pos2(x1, inner.bottom()));
                painter.rect_filled(fill_rect, CornerRadius::same(3), palette::ACCENT);
            }
            ui.ctx().request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_app_icon_has_expected_rgba_dimensions() {
        let icon = app_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        // Center pixel should be opaque bright starlight core.
        let center = (32 * 64 + 32) * 4;
        assert_eq!(icon.rgba[center + 3], 255);
        assert!(icon.rgba[center] > 200);
        // Outer corner should be transparent (rounded squircle).
        assert_eq!(icon.rgba[3], 0);
    }
}
