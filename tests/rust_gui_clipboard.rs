#![cfg(feature = "gui")]

#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::{config::Mode, core::service::ServiceOptions};
use eframe::egui;

fn app(context: &egui::Context) -> desktop::Workbench {
    let root = tempfile::tempdir().unwrap();
    let state_dir = Box::leak(Box::new(root)).path().join("ui");
    desktop::Workbench::new(
        ServiceOptions {
            mode: Mode::Real,
            state_dir,
            worker_exe: "unused.exe".into(),
            gateway_key: None,
            gateway_model_token: None, remote_sessions: None,
        },
        context,
    )
    .unwrap()
}

fn frame(
    workbench: &mut desktop::Workbench,
    context: &egui::Context,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    // Modal areas perform an initial sizing pass; settle it before addressing fields.
    for _ in 0..3 {
        let mut sizing = context.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400., 1400.))),
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| workbench.show(ui)); });
        sizing.textures_delta.clear();
    }
    let mut output = context.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1400.0),
            )),
            events,
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| workbench.show(ui));
        },
    );
    output.textures_delta.clear();
    output
}

fn rendered_text(output: &egui::FullOutput) -> String {
    fn collect(shape: &egui::epaint::Shape, text: &mut String) {
        match shape {
            egui::epaint::Shape::Text(value) => {
                text.push_str(&value.galley.job.text);
                text.push('\n');
            }
            egui::epaint::Shape::Vec(values) => {
                for value in values {
                    collect(value, text);
                }
            }
            _ => {}
        }
    }

    let mut text = String::new();
    for shape in &output.shapes {
        collect(&shape.shape, &mut text);
    }
    text
}

fn text_shape_rect(shape: &egui::epaint::Shape, needle: &str) -> Option<egui::Rect> {
    match shape {
        egui::epaint::Shape::Text(value) if value.galley.job.text == needle => {
            Some(egui::Rect::from_min_size(value.pos, value.galley.size()))
        }
        egui::epaint::Shape::Vec(values) => values
            .iter()
            .find_map(|value| text_shape_rect(value, needle)),
        _ => None,
    }
}

fn field_rect(
    context: &egui::Context,
    output: &egui::FullOutput,
    label: &str,
) -> egui::Rect {
    let label_rect = output
        .shapes
        .iter()
        .find_map(|shape| text_shape_rect(&shape.shape, label))
        .unwrap_or_else(|| panic!("onboarding label did not render: {label}"));
    let label_y = label_rect.center().y;
    let mut candidates: Vec<_> = context
        .interactive_rects_last_pass()
        .into_iter()
        .filter(|rect| {
            rect.min.x >= label_rect.max.x
                && rect.width() >= 80.0
                && (rect.center().y - label_y).abs() < 18.0
        })
        .collect();
    candidates.sort_by(|left, right| right.width().total_cmp(&left.width()));
    candidates.first().copied().unwrap_or_else(|| {
        panic!(
            "editable control did not render beside {label}; interactive rects: {candidates:?}"
        )
    })
}

fn click_field(
    workbench: &mut desktop::Workbench,
    context: &egui::Context,
    label: &str,
) {
    let output = frame(workbench, context, vec![]);
    let position = field_rect(context, &output, label).center();
    for pressed in [true, false] {
        frame(
            workbench,
            context,
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
}

fn select_all_field(
    workbench: &mut desktop::Workbench,
    context: &egui::Context,
    label: &str,
) -> egui::FullOutput {
    let output = frame(workbench, context, vec![]);
    let rect = field_rect(context, &output, label);
    let start = egui::pos2(rect.left() + 2.0, rect.center().y);
    let end = egui::pos2(rect.right() - 2.0, rect.center().y);
    frame(
        workbench,
        context,
        vec![
            egui::Event::PointerMoved(start),
            egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
    );
    frame(
        workbench,
        context,
        vec![egui::Event::PointerMoved(end)],
    );
    frame(
        workbench,
        context,
        vec![
            egui::Event::PointerMoved(end),
            egui::Event::PointerButton {
                pos: end,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            },
        ],
    )
}

fn copy_selected(workbench: &mut desktop::Workbench, context: &egui::Context) -> egui::FullOutput {
    frame(workbench, context, vec![egui::Event::Copy])
}

fn paste(
    workbench: &mut desktop::Workbench,
    context: &egui::Context,
    text: &str,
) -> egui::FullOutput {
    frame(
        workbench,
        context,
        vec![egui::Event::Paste(text.to_owned())],
    )
}

fn copy_commands(output: &egui::FullOutput) -> Vec<String> {
    output
        .platform_output
        .commands
        .iter()
        .filter_map(|command| match command {
            egui::OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// 整屏文本在四页 IA 下含背景页内容（如终端页 Worker 下拉渲染已配置 host）；
/// 需要字段级断言时用它取矩形内的文本。
fn text_inside(output: &egui::FullOutput, rect: egui::Rect) -> String {
    fn collect(shape: &egui::epaint::Shape, rect: egui::Rect, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(value) if rect.contains(value.pos) => out.push(value.galley.job.text.clone()),
            egui::epaint::Shape::Vec(values) => for value in values { collect(value, rect, out) },
            _ => {}
        }
    }
    let mut parts = Vec::new();
    for shape in &output.shapes {
        collect(&shape.shape, rect, &mut parts);
    }
    parts.join("\n")
}

fn click_label(workbench: &mut desktop::Workbench, context: &egui::Context, label: &str) {
    let output = frame(workbench, context, vec![]);
    let rect = output
        .shapes
        .iter()
        .find_map(|shape| text_shape_rect(&shape.shape, label))
        .unwrap_or_else(|| panic!("label did not render: {label}"));
    let position = rect.center();
    for pressed in [true, false] {
        frame(
            workbench,
            context,
            vec![
                egui::Event::PointerMoved(position),
                egui::Event::PointerButton {
                    pos: position,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
}

/// The settings wizard opens on the model page; the worker's IP/账号/密码 live
/// on their own page, so the clipboard tests must walk there first.
fn open_worker_page(workbench: &mut desktop::Workbench, context: &egui::Context) {
    click_label(workbench, context, "下一步");
}

fn onboarding_fields(workbench: &mut desktop::Workbench) {
    workbench.reprepare_for_test();
    workbench.set_onboarding_fields_for_test(
        "192.0.2.10",
        "root",
        "synthetic-root-password",
        "https://model.example",
        "synthetic-api-key",
        "test-model",
    );
}

#[test]
fn ordinary_onboarding_field_paste_replaces_selection_and_preserves_other_fields() {
    let context = egui::Context::default();
    let mut workbench = app(&context);
    onboarding_fields(&mut workbench);
    open_worker_page(&mut workbench, &context);

    click_field(&mut workbench, &context, "IP");
    select_all_field(&mut workbench, &context, "IP");
    let output = paste(&mut workbench, &context, "节点-Δ-東京");
    let text = rendered_text(&output);

    assert!(text.contains("节点-Δ-東京"), "Unicode paste result missing: {text}");
    // 四页 IA：背景终端页的 Worker 下拉也显示已配置 host；粘贴正确性改在
    // 字段矩形内判定，不再对整屏做 !contains。
    let field = field_rect(&context, &output, "IP");
    let field_text = text_inside(&output, field);
    assert!(field_text.contains("节点-Δ-東京"), "paste did not replace the selected host: {field_text}");
    assert!(!field_text.contains("192.0.2.10"), "paste left the old host in the field: {field_text}");
    assert!(text.contains("root"), "other ordinary field changed or disappeared: {text}");
    // The credentials are entered in plaintext, like the host: the paste must leave them as they were.
    assert!(text.contains("synthetic-root-password"), "worker password is shown in plaintext: {text}");
    // The model page is a different page and must be untouched by this paste.
    click_label(&mut workbench, &context, "上一步");
    let model_text = rendered_text(&frame(&mut workbench, &context, vec![]));
    assert!(model_text.contains("test-model"), "the model page changed: {model_text}");
    assert!(model_text.contains("https://model.example"), "the model page changed: {model_text}");
}

#[test]
fn password_paste_replaces_selection_and_shows_the_new_value_in_plaintext() {
    let context = egui::Context::default();
    let mut workbench = app(&context);
    onboarding_fields(&mut workbench);
    open_worker_page(&mut workbench, &context);

    click_field(&mut workbench, &context, "密码");
    select_all_field(&mut workbench, &context, "密码");
    let output = paste(&mut workbench, &context, "新密码-秘密");
    let text = rendered_text(&output);

    assert!(text.contains("新密码-秘密"), "password is entered in plaintext, like the IP: {text}");
    assert!(!text.contains("synthetic-root-password"), "paste did not replace the selected password: {text}");
    assert!(text.contains("密码"), "password control disappeared: {text}");
}

#[test]
fn selected_ordinary_text_is_copied_but_selection_alone_does_not_copy() {
    let context = egui::Context::default();
    let mut workbench = app(&context);
    onboarding_fields(&mut workbench);
    open_worker_page(&mut workbench, &context);

    click_field(&mut workbench, &context, "IP");
    let selected = select_all_field(&mut workbench, &context, "IP");
    assert!(
        copy_commands(&selected).is_empty(),
        "selection must not auto-copy: {:?}",
        copy_commands(&selected)
    );

    let copied = copy_selected(&mut workbench, &context);
    assert_eq!(copy_commands(&copied), vec!["192.0.2.10".to_owned()]);
}

#[test]
fn selected_password_text_is_copied_as_its_real_value() {
    let context = egui::Context::default();
    let mut workbench = app(&context);
    onboarding_fields(&mut workbench);
    open_worker_page(&mut workbench, &context);

    click_field(&mut workbench, &context, "密码");
    select_all_field(&mut workbench, &context, "密码");
    let copied = copy_selected(&mut workbench, &context);

    assert_eq!(copy_commands(&copied), vec!["synthetic-root-password".to_owned()]);
}

#[test]
fn onboarding_clipboard_guidance_is_one_concise_form_level_hint() {
    let context = egui::Context::default();
    let mut workbench = app(&context);
    onboarding_fields(&mut workbench);
    let text = rendered_text(&frame(&mut workbench, &context, vec![]));

    assert_eq!(text.matches("支持 Ctrl+C/Ctrl+V").count(), 1, "clipboard hint must be form-level: {text}");
}

/// Focus and selection alone never copy. The credentials are entered in plaintext, so the
/// accessibility tree exposes the same text the screen shows; the model page is not rendered
/// here, so its API key must not appear in this page's update.
#[test]
fn focus_and_selection_never_emit_a_copy_and_accessibility_text_matches_the_plaintext_screen() {
    let context = egui::Context::default();
    context.enable_accesskit();
    let mut workbench = app(&context);
    onboarding_fields(&mut workbench);
    open_worker_page(&mut workbench, &context);

    let focused = frame(&mut workbench, &context, vec![]);
    assert!(copy_commands(&focused).is_empty());

    click_field(&mut workbench, &context, "密码");
    let selected = select_all_field(&mut workbench, &context, "密码");
    assert!(
        copy_commands(&selected).is_empty(),
        "focus/selection emitted CopyText: {:?}",
        copy_commands(&selected)
    );
    let accesskit = format!("{:?}", selected.platform_output.accesskit_update);
    assert!(accesskit.contains("synthetic-root-password"), "accessibility text must match the plaintext screen: {accesskit}");
    assert!(!accesskit.contains("synthetic-api-key"), "the API key belongs to the model page, which is not shown: {accesskit}");
}
