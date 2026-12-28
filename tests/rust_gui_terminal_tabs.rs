#![cfg(feature = "gui")]
//! 用户裁定 2026-12-28（下午）：终端页必须像 Windows Terminal——
//! 点「＋ 新建终端」直接开本地 shell，无任何表单；远程终端零表单直连
//! Worker（tmux/断线重连机制保留，工具本身在远程跑）。旧「新建远程会话」
//! 表单（Worker 选择/仓库目录/命令/启动排队）整体删除。
#[path = "../src/desktop/mod.rs"]
mod desktop;
use agentranch::{config::Mode, connection_settings::{ConfiguredWorker, WorkerRole}, core::service::ServiceOptions};
use eframe::egui;
use std::path::Path;

fn workbench_viewport() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 1200.))
}

fn app(state: &Path, mode: Mode) -> (desktop::Workbench, egui::Context) {
    let ctx = egui::Context::default();
    let app = desktop::Workbench::new(ServiceOptions { mode, state_dir: state.into(), worker_exe: env!("CARGO_BIN_EXE_aw-cli").into(), gateway_key: None, gateway_model_token: None, remote_sessions: None }, &ctx).unwrap();
    (app, ctx)
}

fn render(app: &mut desktop::Workbench, ctx: &egui::Context) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(workbench_viewport()), ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    output
}

fn rendered_text(output: &egui::FullOutput) -> String {
    fn gather(shape: &egui::epaint::Shape, text: &mut String) {
        match shape {
            egui::epaint::Shape::Text(s) => { text.push_str(&s.galley.job.text); text.push('\n'); }
            egui::epaint::Shape::Vec(shapes) => for s in shapes { gather(s, text); },
            _ => {}
        }
    }
    let mut text = String::new();
    for shape in &output.shapes { gather(&shape.shape, &mut text); }
    text
}

/// 精确匹配 label 文本并点击（与 rust_gui_workbench 同一口径）。
fn click_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> egui::FullOutput {
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|shape| center(shape, label)),
            _ => None,
        }
    }
    let output = render(app, ctx);
    let pos = output.shapes.iter().find_map(|shape| center(&shape.shape, label)).unwrap_or_else(|| panic!("missing clickable label {label}; rendered text: {}", rendered_text(&output)));
    let viewport = workbench_viewport();
    let mut last = output;
    for pressed in [true, false] {
        last = ctx.run_ui(egui::RawInput {
            screen_rect: Some(viewport),
            events: vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() }],
            ..Default::default()
        }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        last.textures_delta.clear();
    }
    last
}

/// 「＋ 新建终端」必须在场，旧表单三件套必须全部消失。
#[test]
fn terminal_page_shows_instant_local_entry_and_drops_creation_form() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("＋ 新建终端"), "instant local terminal entry must be offered: {text}");
    assert!(text.contains("＋ 远程终端"), "zero-form remote terminal entry must be offered: {text}");
    assert!(!text.contains("新建远程会话"), "the creation form header must be gone: {text}");
    assert!(!text.contains("远端仓库目录"), "the repo-directory field must be gone: {text}");
    assert!(!text.contains("启动（自动排队）"), "the queue-submit button must be gone: {text}");
}

/// 点「＋ 新建终端」立刻出现本地 tab；再点出现第二个；✕ 关闭指定 tab。
/// 这里驱动的是真实 ConPTY（Windows 上直接可用）。
#[test]
fn local_tabs_open_instantly_and_close_individually() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "＋ 新建终端");
    let one = rendered_text(&render(&mut app, &ctx));
    assert!(one.contains("本地 1"), "first local tab must appear immediately: {one}");
    click_label(&mut app, &ctx, "＋ 新建终端");
    let two = rendered_text(&render(&mut app, &ctx));
    assert!(two.contains("本地 1") && two.contains("本地 2"), "second local tab must appear: {two}");
    // 第一个 ✕ 属于「本地 1」：关闭后它从 rail 消失，「本地 2」仍在。
    click_label(&mut app, &ctx, "✕");
    let after = rendered_text(&render(&mut app, &ctx));
    assert!(!after.contains("本地 1"), "closed tab must disappear from the rail: {after}");
    assert!(after.contains("本地 2"), "remaining tab must survive: {after}");
}

/// 没有配置 Worker 时点「＋ 远程终端」：必须可见地停在本地并说明原因，
/// 不得静默无效（沿旧页错误可见性口径）。
#[test]
fn remote_terminal_without_worker_reports_visibly() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "＋ 远程终端");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("先在连接设置"), "missing-worker click must surface the reason: {text}");
}

/// 零表单远程会话的 SessionSpec：登录 shell（claude 等工具在其 PATH 里）、
/// interactive 模式、140×40 PTY、凭据与 host 透传、label 可读。
#[test]
fn remote_shell_spec_targets_login_shell_of_the_worker() {
    let worker = ConfiguredWorker {
        id: "worker-221".into(),
        role: WorkerRole::Develop,
        host: "172.28.8.221".into(),
        username: "root".into(),
        password: "secret-pw".into(),
    };
    let spec = desktop::terminal_page::remote_shell_spec(&worker, "known-hosts-lines".into())
        .expect("spec must build for a valid worker");
    assert_eq!(spec.label, "远程 172.28.8.221");
    assert_eq!(spec.host, "172.28.8.221");
    assert_eq!(spec.username, "root");
    assert_eq!(spec.password, "secret-pw");
    assert_eq!(spec.port, 22);
    assert_eq!(spec.command, "bash -l", "remote tab must open a login shell so claude/bobot are on PATH");
    assert_eq!(spec.mode, "interactive");
    assert_eq!(spec.cols, 140);
    assert_eq!(spec.rows, 40);
    assert_eq!(spec.known_hosts, "known-hosts-lines");
}

/// 密码为空的 Worker：spec 构建必须失败并把原因写给操作者（不得静默）。
#[test]
fn remote_shell_spec_rejects_empty_password_visibly() {
    let worker = ConfiguredWorker {
        id: "worker-221".into(),
        role: WorkerRole::Develop,
        host: "172.28.8.221".into(),
        username: "root".into(),
        password: String::new(),
    };
    let error = desktop::terminal_page::remote_shell_spec(&worker, String::new())
        .expect_err("empty password must be rejected");
    assert!(error.contains("密码"), "error must explain the missing password: {error}");
}
