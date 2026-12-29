#![cfg(feature = "gui")]
//! 用户裁定 2026-12-28（下午）：终端页必须像 Windows Terminal——
//! 点「＋」图标直接开本地 shell，无任何表单；「☁」零表单直连 Worker
//! （2026-12-29 图标化 rail；tmux/断线重连机制保留，工具本身在远程跑）。
//! 旧「新建远程会话」表单整体删除。
#[path = "../src/desktop/mod.rs"]
mod desktop;
use agentranch::{config::Mode, connection_settings::{ConfiguredWorker, WorkerRole}, core::remote_ledger::RemoteSessionView, core::service::{AppSnapshot, Readiness, ServiceOptions}};
use eframe::egui;
use std::path::Path;

fn workbench_viewport() -> egui::Rect {
    egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 1200.))
}

fn app(state: &Path, mode: Mode) -> (desktop::Workbench, egui::Context) {
    let ctx = egui::Context::default();
    // 图标化 rail（2026-12-29）的悬停提示测试：egui tooltip 有真实时间门槛
    //（静止 delay/点击后 0.1s 抑制/同层「第一个赢」要等旧的自己关），headless
    // 连帧全部过不了。用 egui 的调试开关让所有悬停提示无条件渲染（生产不变）。
    ctx.memory_mut(|mem| mem.set_everything_is_visible(true));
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

/// 悬停模拟（图标化 rail 2026-12-29）：只移动指针不按键，随后 render 的
/// 输出里应出现 tooltip 文本（与 rust_gui_workbench 同一口径）。
fn hover_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> egui::FullOutput {
    fn center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
        match shape {
            egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.pos + s.galley.size() / 2.),
            egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|shape| center(shape, label)),
            _ => None,
        }
    }
    let output = render(app, ctx);
    let pos = output.shapes.iter().find_map(|shape| center(&shape.shape, label)).unwrap_or_else(|| panic!("missing hoverable label {label}; rendered text: {}", rendered_text(&output)));
    let viewport = workbench_viewport();
    let mut out = ctx.run_ui(egui::RawInput {
        screen_rect: Some(viewport),
        events: vec![egui::Event::PointerMoved(pos)],
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    out.textures_delta.clear();
    out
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

/// 「＋」与「☁」图标必须在场，旧表单三件套必须全部消失。
#[test]
fn terminal_page_shows_instant_local_entry_and_drops_creation_form() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("＋"), "instant local terminal entry must be offered: {text}");
    assert!(text.contains("☁"), "zero-form remote terminal entry must be offered: {text}");
    assert!(!text.contains("新建远程会话"), "the creation form header must be gone: {text}");
    assert!(!text.contains("远端仓库目录"), "the repo-directory field must be gone: {text}");
    assert!(!text.contains("启动（自动排队）"), "the queue-submit button must be gone: {text}");
}

/// 点「＋」立刻出现本地会话行（`>_ 本地 1`，标题悬停即显）；再点出现第二行；
/// 行右端 ✕ 点它关闭那个会话（Termius 会话条口径）。
/// 这里驱动的是真实 ConPTY（Windows 上直接可用）。
#[test]
fn local_tabs_open_instantly_and_close_individually() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "＋");
    hover_label(&mut app, &ctx, ">_ 本地 1");
    let one = rendered_text(&render(&mut app, &ctx));
    assert!(one.contains("本地 shell · 本地 1"), "first local tab must reveal its title on hover: {one}");
    click_label(&mut app, &ctx, "＋");
    let two = rendered_text(&render(&mut app, &ctx));
    assert!(two.contains(">_ 本地 1") && two.contains(">_ 本地 2"), "second local tab must appear with its own title: {two}");
    // 「本地 1」行右端的 ✕：点它关闭，「本地 2」幸存。
    hover_label(&mut app, &ctx, ">_ 本地 1");
    click_label(&mut app, &ctx, "✕");
    let after = rendered_text(&render(&mut app, &ctx));
    assert!(!after.contains("本地 1"), "closed tab must disappear from the rail: {after}");
    let survivor = rendered_text(&render(&mut app, &ctx));
    assert!(survivor.contains(">_ 本地 2"), "remaining tab must survive with its own title: {survivor}");
}

/// 没有配置 Worker 时点「☁」：必须可见地停在本地并说明原因（错误横幅在
/// 中央区，不得藏进悬停提示），不得静默无效。
#[test]
fn remote_terminal_without_worker_reports_visibly() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    click_label(&mut app, &ctx, "☁");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("先在“设置”"), "missing-worker click must surface the reason: {text}");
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

/// 左栏应可拖拽调宽（用户反馈 2026-12-29 第三轮）：拖右缘分隔条 +60px 后，
/// 行（含行右端 ✕）整体右移、文字不换行（仍是一个 Text shape）；同时 IP 行
/// 字号加大一档到 13。
/// 注意（本文件 harness 口径）：click_label 的返回输出是 release 帧渲染，
/// 点击后果（新 tab 行）在下一帧渲染里才出现——断言前必须再 render 一帧。
#[test]
fn terminal_rail_resizes_by_drag_and_rows_follow_width() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.set_configured_workers_for_test(["172.28.8.221", "", "", ""], "pw");
    app.set_page_for_test(desktop::Page::Terminal);
    let viewport = workbench_viewport();

    fn find_shape(output: &egui::FullOutput, label: &str) -> egui::epaint::TextShape {
        fn walk(shape: &egui::epaint::Shape, label: &str) -> Option<egui::epaint::TextShape> {
            match shape {
                egui::epaint::Shape::Text(s) if s.galley.job.text == label => Some(s.clone()),
                egui::epaint::Shape::Vec(shapes) => shapes.iter().find_map(|s| walk(s, label)),
                _ => None,
            }
        }
        output
            .shapes
            .iter()
            .find_map(|c| walk(&c.shape, label))
            .unwrap_or_else(|| panic!("text shape {label:?} missing; rendered: {}", rendered_text(output)))
    }

    // IP 行字号 = 13（用户裁定加大一档；第一轮是 12）。
    let output = render(&mut app, &ctx);
    let host = find_shape(&output, "○ 172.28.8.221");
    let size = host.galley.job.sections[0].format.font_id.size;
    assert!(
        (size - 13.0).abs() < 0.01,
        "host row text must render at 13px, got {size}"
    );

    // 建一个本地 tab（closable 行），让行右端出现 ✕；行在点击的下一帧出现。
    let _ = click_label(&mut app, &ctx, "＋");
    let mut output = render(&mut app, &ctx);
    assert!(rendered_text(&output).contains(">_ 本地 1"), "local tab row missing; rendered:\n{}", rendered_text(&output));

    // ✕ 字形 rect = 行右缘 -20..-3（宽 17），中心 = 右缘 - 11.5 → 反推行右缘。
    let close = find_shape(&output, "✕");
    let close_center = close.pos + close.galley.size() / 2.;
    let row_right = close_center.x + 11.5;
    let border = egui::pos2(row_right + 4., 300.);
    let drag = egui::vec2(60., 0.);

    // 悬停分隔条 → 按下 → 按住拖 +60 → 松开（每帧一次 run_ui）。
    let events_seq = [
        vec![egui::Event::PointerMoved(border)],
        vec![
            egui::Event::PointerMoved(border),
            egui::Event::PointerButton {
                pos: border,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            },
        ],
        vec![egui::Event::PointerMoved(border + drag)],
        vec![egui::Event::PointerButton {
            pos: border + drag,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: Default::default(),
        }],
    ];
    for events in events_seq {
        output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(viewport),
                events,
                ..Default::default()
            },
            |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); },
        );
        output.textures_delta.clear();
    }
    // 布局后果在下一帧渲染里收口（Panel 宽度随拖动即时更新，取一帧净渲染）。
    let output = render(&mut app, &ctx);

    // 拖完后行右移 ≈60（rail 变宽、行跟随），且文字仍是单行 galley（未换行）。
    let close2 = find_shape(&output, "✕");
    let close2_center = close2.pos + close2.galley.size() / 2.;
    let moved = close2_center.x - close_center.x;
    assert!(
        moved > 40.,
        "dragging the rail border +60 must widen the rail and move rows (✕ moved {moved:.1}px)"
    );
    let host2 = find_shape(&output, "○ 172.28.8.221");
    assert_eq!(host2.galley.rows.len(), 1, "host row must stay on one line after resize");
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
    assert!(error.contains("172.28.8.221"), "error must name the affected host: {error}");
}

/// Termius 化（2026-12-28，用户裁定「Worker 即主机」；2026-12-29 第二轮
/// 按用户截图改为完整 IP 行）：每台已配置 Worker 一行「色点 + 完整 IP」，
/// 悬停显状态说明，点行零表单直连**该台** Worker；没有存密码时可见报错
/// 并点名该主机（证明路由到的是被点的那台）。
#[test]
fn host_rows_click_connects_that_specific_worker() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.set_configured_workers_for_test(["172.28.8.221", "192.0.2.50", "", ""], "");
    app.set_page_for_test(desktop::Page::Terminal);
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("○ 172.28.8.221"), "each configured worker must be a full-IP row (unconfigured dot): {text}");
    assert!(text.contains("○ 192.0.2.50"), "second worker must also be a full-IP row: {text}");
    hover_label(&mut app, &ctx, "○ 192.0.2.50");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("192.0.2.50"), "hovering a host row must reveal the full host: {text}");
    assert!(text.contains("待配置"), "hover must reveal the host status: {text}");
    click_label(&mut app, &ctx, "○ 192.0.2.50");
    let after = rendered_text(&render(&mut app, &ctx));
    assert!(after.contains("192.0.2.50 密码为空"), "clicking a host with no stored password must name that host: {after}");
    assert!(!after.contains("172.28.8.221 密码为空"), "error must be about the clicked host only: {after}");
}

/// 会话行归属各自主机（Termius 分组）：worker 主机的会话行先于派生主机
/// 的会话行；没有 Worker 凭据的主机（203.0.113.9）的会话也有自己的行，
/// 完整主机身份悬停即显。
#[test]
fn sessions_render_grouped_under_their_host_rows() {
    fn session_row(id: &str, host: &str, label: &str, status: &str) -> RemoteSessionView {
        RemoteSessionView {
            run_id: format!("run-{id}"),
            session_id: id.into(),
            label: label.into(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            mode: "interactive".into(),
            session_status: status.into(),
            run_status: status.into(),
            exit_code: None,
            remote_session_id: None,
            reconnect_count: 0,
            last_output_seq: 0,
            diff_sha256: None,
            non_reattachable: false,
            updated_at: 0,
        }
    }
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.set_configured_workers_for_test(["172.28.8.221", "", "", ""], "pw");
    app.set_page_for_test(desktop::Page::Terminal);
    app.set_snapshot_for_test(AppSnapshot {
        mode: Mode::Local,
        role: "test".into(),
        readiness: Readiness::NotReady,
        actor: None,
        observed_at: 0,
        running: true,
        dependencies: vec![],
        runs: vec![],
        nodes: vec![],
        approvals: vec![],
        errors: vec![],
        unfinished: 0,
        projects: vec![],
        gateways: vec![],
        provision_ledger: None,
        remote_sessions: vec![
            session_row("sess-a", "172.28.8.221", "实时会话", "running"),
            session_row("sess-b", "203.0.113.9", "恢复会话", "unknown"),
        ],
        queued_projects: vec![],
    });
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("● 172.28.8.221"), "worker's session renders as a full-IP row: {text}");
    assert!(text.contains("● 203.0.113.9"), "session host without credentials still gets a full-IP row: {text}");
    let worker_row = text.find("● 172.28.8.221").unwrap();
    let orphan_row = text.find("● 203.0.113.9").unwrap();
    assert!(worker_row < orphan_row, "worker-host sessions precede derived-host sessions: {text}");
    hover_label(&mut app, &ctx, "● 172.28.8.221");
    let text = rendered_text(&render(&mut app, &ctx));
    // 状态点按 affordance（账本行还没有实时视图 → ○占位；与旧 host 行同款）。
    assert!(text.contains("172.28.8.221 · ○running 实时会话"),
        "hovering a session row reveals host + session identity: {text}");
    hover_label(&mut app, &ctx, "● 203.0.113.9");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("203.0.113.9 · ○unknown 恢复会话"),
        "orphan host identity lives in the hover too: {text}");
}

/// 新开的终端 tab 必须自动持有键盘焦点：点「＋ 新建终端」（或切任意 tab）
/// 后立即可敲命令，不需要再点一次终端内部。用户实测反馈（2026-12-28）：
/// 「连上了，但点远程终端没有反应」——切 tab 不聚焦时键入静默无效。
#[test]
fn new_tab_holds_keyboard_focus_immediately() {
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.set_page_for_test(desktop::Page::Terminal);
    click_label(&mut app, &ctx, "＋");
    let _ = render(&mut app, &ctx);
    assert!(
        ctx.memory(|memory| memory.focused()).is_some(),
        "a freshly opened terminal tab must hold keyboard focus; rendered: {}",
        rendered_text(&render(&mut app, &ctx)),
    );
    // 再开第二个并切换：焦点必须跟随激活 tab（不会留在旧 tab 上）。
    click_label(&mut app, &ctx, "＋");
    let _ = render(&mut app, &ctx);
    assert!(ctx.memory(|memory| memory.focused()).is_some(), "switching tabs must refocus the active terminal");
}

/// 会话行右端 ✕：点掉后该会话从 rail 消失（主机占位行保留）。
/// 用户需求（2026-12-28）：远程会话要像本地终端一样支持删除。
#[test]
fn session_row_close_button_dismisses_it_from_the_rail() {
    fn session_row(id: &str, host: &str, label: &str, status: &str) -> RemoteSessionView {
        RemoteSessionView {
            run_id: format!("run-{id}"),
            session_id: id.into(),
            label: label.into(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            mode: "interactive".into(),
            session_status: status.into(),
            run_status: status.into(),
            exit_code: None,
            remote_session_id: None,
            reconnect_count: 0,
            last_output_seq: 0,
            diff_sha256: None,
            non_reattachable: false,
            updated_at: 0,
        }
    }
    let t = tempfile::tempdir().unwrap();
    let (mut app, ctx) = app(t.path(), Mode::Local);
    app.set_configured_workers_for_test(["172.28.8.221", "", "", ""], "pw");
    app.set_page_for_test(desktop::Page::Terminal);
    app.set_snapshot_for_test(AppSnapshot {
        mode: Mode::Local,
        role: "test".into(),
        readiness: Readiness::NotReady,
        actor: None,
        observed_at: 0,
        running: true,
        dependencies: vec![],
        runs: vec![],
        nodes: vec![],
        approvals: vec![],
        errors: vec![],
        unfinished: 0,
        projects: vec![],
        gateways: vec![],
        provision_ledger: None,
        queued_projects: vec![],
        remote_sessions: vec![
            session_row("sess-x", "172.28.8.221", "实时会话", "exited"),
        ],
    });
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("● 172.28.8.221"), "session renders as a full-IP row: {text}");
    hover_label(&mut app, &ctx, "● 172.28.8.221");
    let text = rendered_text(&render(&mut app, &ctx));
    assert!(text.contains("■exited 实时会话"), "hover reveals the session identity before dismissal: {text}");
    click_label(&mut app, &ctx, "✕");
    let after = rendered_text(&render(&mut app, &ctx));
    assert!(after.contains("○ 172.28.8.221"), "the host placeholder row itself must stay (needs-config dot): {after}");
    hover_label(&mut app, &ctx, "○ 172.28.8.221");
    let after = rendered_text(&render(&mut app, &ctx));
    assert!(!after.contains("■exited 实时会话"), "dismissed session must vanish from the rail: {after}");
    assert!(after.contains("待配置"), "host identity now comes from the host placeholder row: {after}");
}
