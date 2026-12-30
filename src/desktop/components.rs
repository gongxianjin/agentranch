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

/// Painter-drawn sidebar icons. egui's bundled fonts lack glyphs like ✚, so
/// the text version rendered blank on the real app (user feedback 2026-12-29);
/// stroking the icon directly has no font dependency and keeps the stroke
/// weight consistent. Same approach as the rail icon round: `Ui::interact` +
/// painter, never a Button (Button's padding/min-size fights small glyphs).
pub(crate) enum IconKind {
    /// Plus sign: create a new project.
    Plus,
    /// Trash can: delete the selected project.
    Trash,
    /// Left chevron: back to the workbench home.
    Back,
    /// Folder: pick a file / open a directory.
    Folder,
    /// Circular arrow (clockwise): refresh / re-prepare.
    Refresh,
    /// Circular arrow (counter-clockwise): retry with a fresh attempt.
    Retry,
}

/// Fixed-`id_salt` click target in a 26×26 box; the caller dispatches on
/// `response.clicked()` and also gates it with its own `enabled` (a disabled
/// icon only dims, the hover text still explains what it would do).
pub(crate) fn icon_button(ui: &mut egui::Ui, id_salt: &str, kind: IconKind, enabled: bool, tooltip: &str) -> egui::Response {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(26., 26.), egui::Sense::hover());
    let response = ui.interact(rect, egui::Id::new(id_salt), egui::Sense::click()).on_hover_text(tooltip);
    let stroke = if enabled {
        egui::Stroke::new(1.8, ui.style().interact(&response).text_color())
    } else {
        egui::Stroke::new(1.8, theme::MUTED.gamma_multiply(0.55))
    };
    let painter = ui.painter();
    match kind {
        IconKind::Plus => {
            let center = rect.center();
            let radius = 6.;
            painter.line_segment([center - egui::vec2(radius, 0.), center + egui::vec2(radius, 0.)], stroke);
            painter.line_segment([center - egui::vec2(0., radius), center + egui::vec2(0., radius)], stroke);
        }
        IconKind::Trash => {
            // 提手 + 盖板 + 桶身 + 两道内筋：五笔一个可辨识的垃圾桶。
            let (top, bottom, left, right) = (rect.top(), rect.bottom(), rect.left(), rect.right());
            let cx = rect.center().x;
            painter.line_segment([egui::pos2(cx - 3., top + 4.), egui::pos2(cx + 3., top + 4.)], stroke);
            painter.line_segment([egui::pos2(left + 4., top + 7.), egui::pos2(right - 4., top + 7.)], stroke);
            painter.rect_stroke(egui::Rect::from_min_max(egui::pos2(left + 6., top + 9.), egui::pos2(right - 6., bottom - 3.)), 2., stroke, egui::StrokeKind::Outside);
            painter.line_segment([egui::pos2(cx - 2.5, top + 12.), egui::pos2(cx - 2.5, bottom - 6.)], stroke);
            painter.line_segment([egui::pos2(cx + 2.5, top + 12.), egui::pos2(cx + 2.5, bottom - 6.)], stroke);
        }
        IconKind::Back => {
            // ‹ 左箭头：两段折线。
            let (top, bottom, left, right) = (rect.top(), rect.bottom(), rect.left(), rect.right());
            let cy = rect.center().y;
            painter.line_segment([egui::pos2(right - 9., top + 7.), egui::pos2(left + 8., cy)], stroke);
            painter.line_segment([egui::pos2(left + 8., cy), egui::pos2(right - 9., bottom - 7.)], stroke);
        }
        IconKind::Folder => {
            // 文件夹主体 + 顶部 tab 横线。
            let (top, bottom, left, right) = (rect.top(), rect.bottom(), rect.left(), rect.right());
            painter.rect_stroke(egui::Rect::from_min_max(egui::pos2(left + 4., top + 8.), egui::pos2(right - 4., bottom - 5.)), 2., stroke, egui::StrokeKind::Outside);
            painter.line_segment([egui::pos2(left + 4., top + 8.), egui::pos2(left + 9., top + 5.)], stroke);
            painter.line_segment([egui::pos2(left + 9., top + 5.), egui::pos2(right - 9., top + 5.)], stroke);
        }
        IconKind::Refresh => {
            // 顺时针圆弧箭头（⟳）：整圆 + 右上出口的两笔箭头。
            let center = rect.center();
            painter.circle_stroke(center, 6., stroke);
            painter.line_segment([center + egui::vec2(2., -8.), center + egui::vec2(6., -8.)], stroke);
            painter.line_segment([center + egui::vec2(6., -8.), center + egui::vec2(6., -4.)], stroke);
        }
        IconKind::Retry => {
            // 逆时针圆弧箭头（↺）：整圆 + 左上出口的两笔箭头，与 Refresh 镜像区分。
            let center = rect.center();
            painter.circle_stroke(center, 6., stroke);
            painter.line_segment([center + egui::vec2(-2., -8.), center + egui::vec2(-6., -8.)], stroke);
            painter.line_segment([center + egui::vec2(-6., -8.), center + egui::vec2(-6., -4.)], stroke);
        }
    }
    response
}
