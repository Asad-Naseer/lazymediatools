//! egui front-end: a sidebar for navigating sections plus the Home and placeholder pages.

use egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Sense,
    Stroke, Vec2,
};

use crate::ffmpeg::{self, FfmpegStatus, ToolInfo};
use crate::tools::{self, APP_VERSION, PlannedFeature, Section, ToolPage};

const ACCENT: Color32 = Color32::from_rgb(0x5B, 0x6B, 0xF5);
const OK_GREEN: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
const WARN_AMBER: Color32 = Color32::from_rgb(0xF5, 0xA5, 0x24);

pub struct LazyMediaApp {
    section: Section,
    theme: egui::ThemePreference,
    ffmpeg: FfmpegStatus,
}

impl LazyMediaApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = Vec2::new(10.0, 8.0);
            style.spacing.button_padding = Vec2::new(12.0, 7.0);
        });
        cc.egui_ctx.set_theme(egui::ThemePreference::System);

        Self {
            section: Section::Home,
            theme: egui::ThemePreference::System,
            ffmpeg: FfmpegStatus::detect(),
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        egui::Panel::left("sidebar")
            .resizable(false)
            .exact_size(228.0)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(sidebar_bg(dark))
                    .inner_margin(Margin::symmetric(14, 16)),
            )
            .show(ui, |ui| {
                // Brand
                ui.horizontal(|ui| {
                    paint_brand_mark(ui);
                    ui.add_space(2.0);
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 1.0;
                        ui.label(
                            RichText::new(tools::APP_NAME)
                                .size(15.5)
                                .strong()
                                .color(text_primary(dark)),
                        );
                        ui.label(
                            RichText::new(format!("v{APP_VERSION} · local ffmpeg"))
                                .size(11.0)
                                .color(muted_text(dark)),
                        );
                    });
                });
                ui.add_space(18.0);

                // Section navigation
                ui.spacing_mut().item_spacing.y = 4.0;
                for section in Section::ALL {
                    if nav_item(ui, section, self.section == section, dark) {
                        self.section = section;
                    }
                }

                // Footer, pinned to the bottom (first item added ends up lowest).
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;

                    let next_theme = next_theme(self.theme);
                    let theme_button = egui::Button::new(
                        RichText::new(format!("Theme: {}", theme_name(self.theme)))
                            .size(12.5)
                            .color(text_primary(dark)),
                    )
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::new(1.0, border(dark)))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(ui.available_width(), 30.0));
                    if ui
                        .add(theme_button)
                        .on_hover_text("Click to cycle between System, Dark and Light themes")
                        .clicked()
                    {
                        self.theme = next_theme;
                        ui.ctx().set_theme(self.theme);
                    }

                    sidebar_status(ui, &self.ffmpeg, dark);
                    ui.add_space(2.0);
                    ui.separator();
                    ui.label(
                        RichText::new("Everything runs on this machine.")
                            .size(11.0)
                            .color(muted_text(dark)),
                    );
                });
            });
    }

    fn home_page(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;

        ui.label(
            RichText::new("MEDIA TOOLBOX")
                .size(11.5)
                .strong()
                .color(accent_text(dark)),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new("What are we working on?")
                .size(28.0)
                .strong()
                .color(text_primary(dark)),
        );
        ui.add_space(7.0);
        ui.label(
            RichText::new(
                "A local-first toolbox for images, videos and small edits. Every job runs through \
                 the ffmpeg already installed on your machine — nothing is uploaded and there are \
                 no accounts.",
            )
            .size(14.0)
            .color(muted_text(dark)),
        );
        ui.add_space(18.0);

        let mut navigate_to = None;
        ui.columns(3, |cols| {
            let sections = [Section::Image, Section::Video, Section::Editor];
            for (col, section) in cols.iter_mut().zip(sections) {
                if let Some(page) = section.tool_page()
                    && section_card(col, page, dark)
                {
                    navigate_to = Some(section);
                }
            }
        });
        if let Some(section) = navigate_to {
            self.section = section;
        }

        ui.add_space(16.0);
        runtime_section(ui, &mut self.ffmpeg, dark);
    }

    fn tool_page(&self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;
        let Some(page) = self.section.tool_page() else {
            return;
        };

        ui.horizontal(|ui| {
            ui.label(RichText::new(page.glyph).size(25.0));
            ui.label(
                RichText::new(page.title)
                    .size(28.0)
                    .strong()
                    .color(text_primary(dark)),
            );
            ui.add_space(4.0);
            badge(ui, "In progress", dark);
        });
        ui.add_space(2.0);
        ui.label(
            RichText::new(page.tagline)
                .size(15.5)
                .color(accent_text(dark)),
        );
        ui.add_space(8.0);
        ui.label(RichText::new(page.intro).size(14.0).color(muted_text(dark)));
        ui.add_space(24.0);

        ui.label(
            RichText::new("PLANNED TOOLS")
                .size(11.5)
                .strong()
                .color(muted_text(dark)),
        );
        ui.add_space(8.0);
        for (index, feature) in page.planned.iter().enumerate() {
            planned_card(ui, index + 1, feature, dark);
            ui.add_space(10.0);
        }

        ui.add_space(8.0);
        Frame::new()
            .fill(accent_soft(dark))
            .stroke(Stroke::new(1.0, accent_border(dark)))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.label(
                    RichText::new("Placeholder page")
                        .size(13.0)
                        .strong()
                        .color(accent_text(dark)),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "The GUI shell, ffmpeg detection and AppImage packaging are already set \
                         up. The tools listed above are placeholders and will be built out one by \
                         one once their exact behaviour is specified.",
                    )
                    .size(13.0)
                    .color(text_primary(dark)),
                );
            });
    }
}

impl eframe::App for LazyMediaApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.sidebar(ui);

        let dark = ui.visuals().dark_mode;
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(page_bg(dark))
                    .inner_margin(Margin::symmetric(28, 20)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.section {
                        Section::Home => self.home_page(ui),
                        Section::Image | Section::Video | Section::Editor => self.tool_page(ui),
                    });
            });
    }
}

/// Brand tile: accent rounded square with a white play triangle.
fn paint_brand_mark(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(9), ACCENT);

    let center = rect.center();
    let triangle = vec![
        egui::pos2(center.x - 3.5, center.y - 6.5),
        egui::pos2(center.x - 3.5, center.y + 6.5),
        egui::pos2(center.x + 6.5, center.y),
    ];
    painter.add(egui::Shape::convex_polygon(
        triangle,
        Color32::WHITE,
        Stroke::NONE,
    ));
}

/// One clickable sidebar row. Returns `true` when clicked.
fn nav_item(ui: &mut egui::Ui, section: Section, selected: bool, dark: bool) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 36.0), Sense::click());

    if selected {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(9), accent_soft(dark));
        let bar = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 4.0, rect.center().y),
            Vec2::new(3.0, 18.0),
        );
        ui.painter().rect_filled(bar, CornerRadius::same(2), ACCENT);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(9), hover_bg(dark));
    }

    let text_color = if selected {
        accent_text(dark)
    } else {
        text_primary(dark)
    };
    let painter = ui.painter();
    painter.text(
        egui::pos2(rect.left() + 21.0, rect.center().y),
        Align2::CENTER_CENTER,
        section.glyph(),
        FontId::proportional(15.0),
        text_color,
    );
    painter.text(
        egui::pos2(rect.left() + 38.0, rect.center().y),
        Align2::LEFT_CENTER,
        section.title(),
        FontId::proportional(14.5),
        text_color,
    );

    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

/// Compact ffmpeg status shown at the bottom of the sidebar.
fn sidebar_status(ui: &mut egui::Ui, ffmpeg: &FfmpegStatus, dark: bool) {
    let ready = ffmpeg.is_ready();
    Frame::new()
        .fill(if ready {
            ok_soft(dark)
        } else {
            warn_soft(dark)
        })
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                status_dot(ui, if ready { OK_GREEN } else { WARN_AMBER });
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    ui.label(
                        RichText::new(if ready {
                            "ffmpeg ready"
                        } else {
                            "ffmpeg missing"
                        })
                        .size(12.5)
                        .strong()
                        .color(text_primary(dark)),
                    );
                    ui.label(
                        RichText::new(if ready {
                            "Detected on PATH"
                        } else {
                            "Needed for every tool"
                        })
                        .size(11.0)
                        .color(muted_text(dark)),
                    );
                });
            });
        });
}

/// Navigation card for a tool section on the Home page. Returns `true` when opened.
fn section_card(ui: &mut egui::Ui, page: ToolPage, dark: bool) -> bool {
    let mut open = false;
    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(page.glyph).size(22.0));
                ui.label(
                    RichText::new(page.title)
                        .size(19.0)
                        .strong()
                        .color(text_primary(dark)),
                );
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(page.tagline)
                    .size(13.0)
                    .color(muted_text(dark)),
            );
            ui.add_space(10.0);
            ui.label(
                RichText::new(format!("{} planned tools", page.planned.len()))
                    .size(11.5)
                    .color(muted_text(dark)),
            );
            ui.add_space(8.0);
            let button = egui::Button::new(
                RichText::new("Open section")
                    .size(13.0)
                    .strong()
                    .color(Color32::WHITE),
            )
            .fill(ACCENT)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(8));
            if ui.add(button).clicked() {
                open = true;
            }
        });
    open
}

/// Home-page card that reports whether ffmpeg and ffprobe are usable.
fn runtime_section(ui: &mut egui::Ui, ffmpeg: &mut FfmpegStatus, dark: bool) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Runtime check")
                .size(18.0)
                .strong()
                .color(text_primary(dark)),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let button = egui::Button::new(
                RichText::new("Re-check")
                    .size(13.0)
                    .color(text_primary(dark)),
            )
            .fill(card_bg(dark))
            .stroke(Stroke::new(1.0, border(dark)))
            .corner_radius(CornerRadius::same(8));
            if ui
                .add(button)
                .on_hover_text("Look for ffmpeg and ffprobe on PATH again")
                .clicked()
            {
                *ffmpeg = FfmpegStatus::detect();
            }
        });
    });
    ui.add_space(10.0);

    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(14))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            tool_row(ui, "ffmpeg", ffmpeg.ffmpeg.as_ref(), dark);
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);
            tool_row(ui, "ffprobe", ffmpeg.ffprobe.as_ref(), dark);

            if !ffmpeg.is_ready() {
                ui.add_space(14.0);
                Frame::new()
                    .fill(warn_soft(dark))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(ffmpeg::INSTALL_HINT)
                                .size(12.5)
                                .color(text_primary(dark)),
                        );
                    });
            }
        });
}

fn tool_row(ui: &mut egui::Ui, name: &str, info: Option<&ToolInfo>, dark: bool) {
    let found = info.is_some();
    let status_color = if found { OK_GREEN } else { WARN_AMBER };

    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.add_space(3.0);
            status_dot(ui, status_color);
        });
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(name)
                        .size(14.0)
                        .strong()
                        .color(text_primary(dark)),
                );
                ui.label(
                    RichText::new(if found { "found" } else { "missing" })
                        .size(11.5)
                        .color(status_color),
                );
            });
            match info {
                Some(info) => {
                    ui.label(
                        RichText::new(format!("{}  ·  {}", info.version, info.path.display()))
                            .size(12.0)
                            .color(muted_text(dark)),
                    );
                }
                None => {
                    ui.label(
                        RichText::new(format!("`{name}` was not found on PATH."))
                            .size(12.0)
                            .color(muted_text(dark)),
                    );
                }
            }
        });
    });
}

fn badge(ui: &mut egui::Ui, text: &str, dark: bool) {
    Frame::new()
        .fill(accent_soft(dark))
        .corner_radius(CornerRadius::same(20))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .size(11.5)
                    .strong()
                    .color(accent_text(dark)),
            );
        });
}

fn planned_card(ui: &mut egui::Ui, number: usize, feature: &PlannedFeature, dark: bool) {
    Frame::new()
        .fill(card_bg(dark))
        .stroke(Stroke::new(1.0, border(dark)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(
                    RichText::new(format!("{number:02}"))
                        .size(12.5)
                        .strong()
                        .color(accent_text(dark)),
                );
                ui.label(
                    RichText::new(feature.title)
                        .size(15.0)
                        .strong()
                        .color(text_primary(dark)),
                );
            });
            ui.add_space(1.0);
            ui.label(
                RichText::new(feature.summary)
                    .size(13.0)
                    .color(muted_text(dark)),
            );
        });
}

// ---------------------------------------------------------------------------
// Theme helpers
// ---------------------------------------------------------------------------

fn next_theme(theme: egui::ThemePreference) -> egui::ThemePreference {
    use egui::ThemePreference::{Dark, Light, System};
    match theme {
        System => Dark,
        Dark => Light,
        Light => System,
    }
}

fn theme_name(theme: egui::ThemePreference) -> &'static str {
    use egui::ThemePreference::{Dark, Light, System};
    match theme {
        System => "System",
        Dark => "Dark",
        Light => "Light",
    }
}

fn page_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(15, 19, 30)
    } else {
        Color32::from_rgb(244, 246, 251)
    }
}

fn sidebar_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(11, 14, 23)
    } else {
        Color32::from_rgb(255, 255, 255)
    }
}

fn card_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(22, 28, 43)
    } else {
        Color32::from_rgb(255, 255, 255)
    }
}

fn border(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(36, 45, 66)
    } else {
        Color32::from_rgb(219, 226, 238)
    }
}

fn hover_bg(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(148, 163, 184, 24)
    } else {
        Color32::from_rgb(241, 244, 249)
    }
}

fn text_primary(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(231, 236, 245)
    } else {
        Color32::from_rgb(15, 23, 42)
    }
}

fn muted_text(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(148, 163, 184)
    } else {
        Color32::from_rgb(90, 102, 122)
    }
}

fn accent_text(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgb(165, 180, 252)
    } else {
        Color32::from_rgb(67, 56, 202)
    }
}

fn accent_soft(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(91, 107, 245, 40)
    } else {
        Color32::from_rgb(238, 241, 254)
    }
}

fn accent_border(dark: bool) -> Color32 {
    if dark {
        Color32::from_rgba_unmultiplied(129, 140, 248, 90)
    } else {
        Color32::from_rgb(199, 210, 254)
    }
}

fn ok_soft(dark: bool) -> Color32 {
    Color32::from_rgba_unmultiplied(34, 197, 94, if dark { 26 } else { 22 })
}

fn warn_soft(dark: bool) -> Color32 {
    Color32::from_rgba_unmultiplied(245, 158, 11, if dark { 28 } else { 24 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_cycle_visits_every_mode() {
        use egui::ThemePreference::{Dark, Light, System};
        assert_eq!(next_theme(System), Dark);
        assert_eq!(next_theme(Dark), Light);
        assert_eq!(next_theme(Light), System);
    }

    #[test]
    fn ui_symbols_are_covered_by_the_default_fonts() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let nav_glyphs: String = Section::ALL.iter().map(|section| section.glyph()).collect();
            let text_glyphs = "v0.1.0 · —";

            ui.ctx().fonts_mut(|fonts| {
                let font = FontId::proportional(14.0);
                for c in nav_glyphs.chars().chain(text_glyphs.chars()) {
                    assert!(
                        fonts.has_glyph(&font, c),
                        "default egui fonts are missing glyph {c:?} (U+{:04X})",
                        c as u32
                    );
                }
            });
        });
        output.textures_delta.clear();
    }
}
