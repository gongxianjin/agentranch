//! Product visual tokens: one dark palette shared by every panel.
//! Display-only; never gates or carries domain state.
use eframe::egui;

/// App background behind panels and cards.
pub(crate) const BG: egui::Color32 = egui::Color32::from_rgb(17, 19, 24);
/// Card and modal surface.
pub(crate) const CARD_BG: egui::Color32 = egui::Color32::from_rgb(24, 28, 36);
/// Primary brand color: main buttons, current-step markers, links.
/// Apple system blue, dark-mode variant (用户 2026-12-30：苹果设计语言)。
pub(crate) const BRAND: egui::Color32 = egui::Color32::from_rgb(10, 132, 255);
/// Completed-step / healthy green.
pub(crate) const OK_GREEN: egui::Color32 = egui::Color32::from_rgb(69, 211, 154);
/// Blocker/warning amber for ⚠ cards.
pub(crate) const WARN: egui::Color32 = egui::Color32::from_rgb(240, 180, 92);
/// Secondary/helper text. Apple secondaryLabel, dark variant.
pub(crate) const MUTED: egui::Color32 = egui::Color32::from_rgb(142, 142, 147);
/// Primary text.
pub(crate) const TEXT: egui::Color32 = egui::Color32::from_rgb(232, 236, 244);
/// Subtle card border. Apple separator, dark variant (#3A3A3C).
pub(crate) const CARD_STROKE: egui::Color32 = egui::Color32::from_rgb(58, 58, 62);
/// Hairline used for quiet group dividers; quieter than a card border (#2C2C2E).
pub(crate) const HAIRLINE: egui::Color32 = egui::Color32::from_rgb(44, 44, 46);

/// Install the dark commercial-style workspace visuals.
pub(crate) fn apply(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = CARD_BG;
    visuals.extreme_bg_color = egui::Color32::from_rgb(11, 13, 17);
    visuals.faint_bg_color = egui::Color32::from_rgb(20, 24, 31);
    visuals.override_text_color = Some(TEXT);
    visuals.hyperlink_color = BRAND;
    visuals.selection.bg_fill = BRAND.gamma_multiply(0.35);
    visuals.selection.stroke = egui::Stroke::new(1., BRAND);
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1., CARD_STROKE);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1., MUTED);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(10);
    visuals.widgets.inactive.bg_fill = egui::Color32::from_rgb(30, 30, 32);
    visuals.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(28, 28, 30);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1., TEXT);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(18);
    visuals.widgets.hovered.bg_fill = egui::Color32::from_rgb(44, 44, 46);
    visuals.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(40, 40, 42);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1., egui::Color32::WHITE);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(18);
    visuals.widgets.active.bg_fill = BRAND;
    visuals.widgets.active.weak_bg_fill = BRAND;
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1., egui::Color32::WHITE);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(18);
    visuals.window_corner_radius = egui::CornerRadius::same(14);
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.set_visuals_of(egui::Theme::Dark, visuals);
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(15.));
    style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(15.));
    style.text_styles.insert(egui::TextStyle::Heading, egui::FontId::proportional(24.));
    style.text_styles.insert(egui::TextStyle::Small, egui::FontId::proportional(13.));
    style.spacing.item_spacing = egui::vec2(12., 10.);
    style.spacing.button_padding = egui::vec2(16., 9.);
    ctx.set_style_of(egui::Theme::Dark, style);
}

/// Dark rounded card used for the current-step panel and task groups.
pub(crate) fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(CARD_BG)
        .stroke(egui::Stroke::new(1., CARD_STROKE))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::same(16))
        .show(ui, content);
}

/// Compact status pill used for the live stage and terminal result.
pub(crate) fn pill(ui: &mut egui::Ui, text: &str, color: egui::Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.18))
        .stroke(egui::Stroke::new(1., color.gamma_multiply(0.55)))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).color(color).strong());
        })
        .response
}

/// 苹果式居中限宽内容列（2026-12-30 用户反馈「整个页面看起来不对称」）：
/// 面板宽时内容收成两侧对称留白的窄列（苹果官网签名式排版），面板窄时铺满如旧。
pub(crate) fn centered<R>(ui: &mut egui::Ui, max_width: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> egui::InnerResponse<R> {
    let margin = ((ui.available_width() - max_width) / 2.).max(0.).round() as i8;
    egui::Frame::new()
        .outer_margin(egui::Margin { left: margin, right: margin, ..Default::default() })
        .show(ui, add)
}
