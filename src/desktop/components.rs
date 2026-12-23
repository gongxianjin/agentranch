//! Reusable product components built on the shared dark tokens.
//! Display-only: no component reads or writes domain state.
use eframe::egui::{self, RichText};
use super::theme;

/// Standard page header: title, subtitle and an optional right-aligned action row.
pub(crate) fn page_header(ui: &mut egui::Ui, title: &str, subtitle: &str) {
    ui.add_space(2.);
    ui.label(RichText::new(title).color(theme::TEXT).size(26.).strong());
    ui.label(RichText::new(subtitle).color(theme::MUTED).size(14.));
    ui.add_space(12.);
}

/// Rounded section card with a consistent header.
pub(crate) fn section(ui: &mut egui::Ui, title: &str, content: impl FnOnce(&mut egui::Ui)) {
    theme::card(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).color(theme::TEXT).size(18.).strong());
            ui.add_space(6.);
            ui.label(RichText::new("·").color(theme::MUTED));
        });
        ui.add_space(6.);
        content(ui);
    });
    ui.add_space(10.);
}

/// A compact metric tile used in a horizontal stat row.
pub(crate) fn stat_tile(ui: &mut egui::Ui, label: &str, value: &str, hint: &str, tone: egui::Color32) {
    egui::Frame::new()
        .fill(theme::CARD_BG)
        .stroke(egui::Stroke::new(1., theme::CARD_STROKE))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(150.);
            ui.label(RichText::new(label).color(theme::MUTED).size(12.));
            ui.label(RichText::new(value).color(tone).size(20.).strong());
            ui.label(RichText::new(hint).color(theme::MUTED).size(12.));
        });
}

/// Horizontal stepper: done (green), current (brand), pending (muted).
pub(crate) fn stepper(ui: &mut egui::Ui, steps: &[(&str, bool, bool)]) {
    egui::Frame::new()
        .fill(egui::Color32::from_rgb(20, 24, 31))
        .stroke(egui::Stroke::new(1., theme::CARD_STROKE))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                for (index, (label, done, current)) in steps.iter().enumerate() {
                    if index > 0 { ui.label(RichText::new("›").color(theme::MUTED).size(16.)); }
                    let (color, mark) = if *done { (theme::OK_GREEN, "✓") }
                        else if *current { (theme::BRAND, "●") }
                        else { (theme::MUTED, "○") };
                    egui::Frame::new()
                        .fill(color.gamma_multiply(0.12))
                        .stroke(egui::Stroke::new(1., color.gamma_multiply(0.45)))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.label(RichText::new(format!("{mark} {label}")).color(color).strong());
                        });
                }
            });
        });
}

/// Centered empty-state block used before a project exists.
pub(crate) fn empty_state(ui: &mut egui::Ui, title: &str, body: &str) {
    theme::card(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.vertical_centered(|ui| {
            ui.add_space(18.);
            ui.label(RichText::new(title).color(theme::TEXT).size(20.).strong());
            ui.add_space(4.);
            ui.label(RichText::new(body).color(theme::MUTED));
            ui.add_space(18.);
        });
    });
}

/// Small section label used above dense lists.
pub(crate) fn eyebrow(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(theme::MUTED).size(12.).strong());
}

/// One-pixel divider between quiet groups (no card, no border box).
pub(crate) fn hairline(ui: &mut egui::Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 1.), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0., theme::HAIRLINE);
}

/// Quiet group: title + hairline + content, no card. Used where a card would
/// add noise (inbox sections, detail step groups).
pub(crate) fn quiet_section(ui: &mut egui::Ui, title: &str, content: impl FnOnce(&mut egui::Ui)) {
    ui.add_space(10.);
    ui.label(RichText::new(title).color(theme::TEXT).size(16.).strong());
    ui.add_space(4.);
    hairline(ui);
    ui.add_space(8.);
    content(ui);
}

/// Blue execution line marking the one thing to do now. It is a text marker,
/// not a colored card: it never changes size with the wrapped copy.
pub(crate) fn exec_line(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal_top(|ui| {
        ui.add_space(2.);
        ui.label(RichText::new("▎").color(theme::BRAND).size(20.));
        ui.add_space(2.);
        content(ui);
    });
}
