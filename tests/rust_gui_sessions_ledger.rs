#![cfg(feature="gui")]
//! P4 UI 收口：会话页账本化 + 工作台首页收件箱。快照数据为唯一来源，
//! 合成 AppSnapshot 驱动 egui 渲染，断言文案与按钮只提交明确 UiCommand。
#[path="../src/desktop/mod.rs"]
mod desktop;

use agentranch::config::Mode;
use agentranch::core::provision::{ProvisionFailure, Provisioner};
use agentranch::core::service::{AppSnapshot, ProvisionRequest, ServiceOptions};
use eframe::egui;
use serde_json::json;

struct MissingHelperProvisioner;
impl Provisioner for MissingHelperProvisioner {
    fn provision(&self, _: &ProvisionRequest) -> Result<agentranch::core::provision::ProvisionResult, ProvisionFailure> {
        Err(ProvisionFailure::new("helper_unavailable"))
    }
}

fn frame(app: &mut desktop::Workbench, context: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    let mut output = context.run_ui(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 2000.))),
        events,
        ..Default::default()
    }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    output
}

fn rendered_text(output: &egui::FullOutput) -> String {
    let mut text = String::new();
    fn collect(shape: &egui::epaint::Shape, text: &mut String) {
        match shape {
            egui::epaint::Shape::Text(value) => {
                text.push_str(&value.galley.job.text);
                text.push('\n');
            }
            egui::epaint::Shape::Vec(values) => {
                for value in values { collect(value, text); }
            }
            _ => {}
        }
    }
    for shape in &output.shapes { collect(&shape.shape, &mut text); }
    text
}

fn rendered(app: &mut desktop::Workbench, context: &egui::Context) -> String {
    for _ in 0..3 { frame(app, context, vec![]); }
    rendered_text(&frame(app, context, vec![]))
}

fn label_center(shape: &egui::epaint::Shape, label: &str) -> Option<egui::Pos2> {
    match shape {
        egui::epaint::Shape::Text(value) if value.galley.job.text == label => Some(value.pos + value.galley.size() / 2.),
        egui::epaint::Shape::Vec(values) => values.iter().find_map(|value| label_center(value, label)),
        _ => None,
    }
}

fn click_label(app: &mut desktop::Workbench, context: &egui::Context, label: &str) {
    let output = frame(app, context, vec![]);
    let position = output.shapes.iter().find_map(|shape| label_center(&shape.shape, label))
        .unwrap_or_else(|| panic!("button label must render: {label}"));
    for pressed in [true, false] {
        frame(app, context, vec![
            egui::Event::PointerButton { pos: position, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() },
        ]);
    }
    for _ in 0..3 { frame(app, context, vec![]); }
}

fn row(run_id: &str, session_id: &str, label: &str, session_status: &str, run_status: &str, mode: &str, exit_code: Option<i32>, diff: Option<&str>) -> serde_json::Value {
    json!({
        "run_id": run_id, "session_id": session_id, "label": label,
        "host": "worker-1", "port": 22, "username": "root", "mode": mode,
        "session_status": session_status, "run_status": run_status,
        "exit_code": exit_code, "remote_session_id": null,
        "reconnect_count": 0, "last_output_seq": 0, "diff_sha256": diff,
        "non_reattachable": true, "updated_at": 1
    })
}

fn snapshot_with(rows: Vec<serde_json::Value>) -> AppSnapshot {
    serde_json::from_value(json!({
        "mode": "real", "role": "controller", "readiness": "ready", "actor": null,
        "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
        "approvals": [], "errors": [], "unfinished": 0, "projects": [],
        "gateway": null, "provision_ledger": null, "remote_sessions": rows
    })).unwrap()
}

fn snapshot_with_projects(rows: Vec<serde_json::Value>) -> AppSnapshot {
    serde_json::from_value(json!({
        "mode": "real", "role": "controller", "readiness": "ready", "actor": null,
        "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
        "approvals": [], "errors": [], "unfinished": 0,
        "projects": [one_project()],
        "gateway": null, "provision_ledger": null, "remote_sessions": rows
    })).unwrap()
}

fn workbench(context: &egui::Context, rows: Vec<serde_json::Value>) -> (desktop::Workbench, tempfile::TempDir) {
    let root = tempfile::tempdir().unwrap();
    let mut app = desktop::Workbench::new_with_provisioner(ServiceOptions {
        mode: Mode::Real, state_dir: root.path().join("ui"), worker_exe: "unused.exe".into(),
        gateway_key: None, gateway_model_token: None, remote_sessions: None,
    }, context, Box::new(MissingHelperProvisioner)).unwrap();
    // 首次启动落在设置向导；先关闭，让注入快照的断言覆盖主界面。
    if app.onboarding_form_open_for_test() {
        for _ in 0..3 { frame(&mut app, context, vec![]); }
        click_label(&mut app, context, "关闭设置");
        for _ in 0..3 { frame(&mut app, context, vec![]); }
    }
    app.set_snapshot_for_test(snapshot_with(rows));
    for _ in 0..3 { frame(&mut app, context, vec![]); }
    (app, root)
}

/// 注入快照落在项目详情；左栏点“会话”进入会话页（与真实用户路径一致）。
fn open_sessions(app: &mut desktop::Workbench, context: &egui::Context) {
    for _ in 0..6 {
        if rendered(app, context).contains("新建远程会话") { return; }
        click_label(app, context, "会话");
    }
    panic!("sessions page never opened");
}

/// 注入快照落在项目详情；左栏点“工作台”回到首页收件箱。
fn open_home(app: &mut desktop::Workbench, context: &egui::Context) {
    click_label(app, context, "工作台");
    for _ in 0..3 { frame(app, context, vec![]); }
}

fn one_project() -> serde_json::Value {
    json!({"id": "p-home", "name": "示例项目", "phase": "needs_document",
        "project_path": "", "product_path": "", "document": null, "tasks": [],
        "actions": [], "blockers": [], "can_confirm": false, "can_split": false,
        "can_start": false, "can_test": false, "can_repair": false, "can_accept": false})
}

#[test]
fn history_lists_ledger_rows() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-r1", "sess-r1", "实时会话", "running", "running", "interactive", None, None),
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
    ]);
    open_sessions(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("实时会话"), "running ledger row must render in history: {text}");
    assert!(text.contains("恢复会话"), "unknown ledger row must render in history: {text}");
    // selected 默认第一行，界面不得崩溃且显示状态列。
    assert!(text.contains("运行中") && text.contains("未知"), "status labels must render: {text}");
}

#[test]
fn unknown_session_disables_input_and_shows_recover() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
    ]);
    open_sessions(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("查询远端"), "unknown row must offer the query button: {text}");
    assert!(text.contains("未知"), "unknown row must show the unknown/recover copy: {text}");
    assert!(!text.contains("发送"), "unknown row must not offer a send button: {text}");
    assert!(!text.contains("接管已证明"), "AO takeover claims must never show for unknown rows: {text}");
}

#[test]
fn disconnected_shows_reconnect_button() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-d1", "sess-d1", "断线会话", "disconnected", "running", "interactive", None, None),
    ]);
    open_sessions(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("重连"), "disconnected row must offer reconnect: {text}");
    assert!(!text.contains("发送"), "disconnected row must not offer a send button: {text}");
}

#[test]
fn simple_task_result_shows_diff_hash() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-t1", "sess-t1", "简单任务", "exited", "done", "simple_task", Some(0),
            Some("abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890")),
    ]);
    open_sessions(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("diff 摘要") && text.contains("abcdef123456"),
        "terminal simple_task row must show the 12-hex diff digest prefix: {text}");
    assert!(text.contains("查看 diff"), "terminal simple_task row must offer the diff tail view: {text}");
    assert!(text.contains("退出码 0"), "terminal row must show the exit code: {text}");
}

#[test]
fn inbox_lists_unknown_and_terminal_simple_tasks() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
        row("run-t1", "sess-t1", "简单任务", "exited", "done", "simple_task", Some(0),
            Some("abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890")),
        // running 的普通会话不进收件箱。
        row("run-r1", "sess-r1", "实时会话", "running", "running", "interactive", None, None),
    ]);
    // 首页收件箱只有存在项目时渲染（现状守卫）；合成一个最小项目撑起首页。
    app.set_snapshot_for_test(snapshot_with_projects(vec![
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
        row("run-t1", "sess-t1", "简单任务", "exited", "done", "simple_task", Some(0),
            Some("abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890")),
        row("run-r1", "sess-r1", "实时会话", "running", "running", "interactive", None, None),
    ]));
    open_home(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("远程会话"), "home inbox must have the remote-session section: {text}");
    assert!(text.contains("恢复会话 · 需恢复"), "unknown run must appear as an inbox entry: {text}");
    assert!(text.contains("简单任务 · 已结束"), "terminal simple-task run must appear as an inbox entry: {text}");
    // 点击 unknown 条目 → 导航到会话页并选中该行。
    click_label(&mut app, &context, "恢复会话 · 需恢复（查询远端）");
    let text = rendered(&mut app, &context);
    assert!(text.contains("新建远程会话"), "inbox entry must navigate to the sessions page: {text}");
    assert!(text.contains("查询远端"), "navigated page must select the unknown row: {text}");
    assert!(text.contains("会话状态未知"), "navigated page must show the unknown copy for the selected row: {text}");
}

// ---------------------------------------------------------------------------
// 修复轮：恢复条目的密码回填。Workbench 构造器在账本文件已存在时走真实
// restore 路径；预建一条已回填身份的 disconnected 行，验证点击“重连”时
// 从连接设置的明文密码回填条目（只落内存，不写账本）。
// ---------------------------------------------------------------------------

fn ledger_seed(ui_dir: &std::path::Path) -> String {
    let mut projects = agentranch::core::projects::Projects::open(ui_dir).unwrap();
    let ledger = projects.ledger();
    let run = ledger
        .admit_remote_run(
            &agentranch::config::Actor::Local("gui".into()),
            "remote-session-v1",
            &agentranch::core::store::RemoteRunAdmission {
                mode: "interactive".into(), host: "worker-1".into(), port: 22,
                username: "root".into(), command: "cd /repo && claude".into(),
                queued: false, session_id: "sess-d1".into(), label: "断线会话".into(),
            },
            1000,
        )
        .unwrap();
    ledger.set_remote_session_identity(&run.id, "ao-1a2b3c4d", 1005).unwrap();
    ledger.remote_session_transition(&run.id, "disconnected", Some("ao-1a2b3c4d"), None, 1010).unwrap();
    run.id
}

fn workbench_with_ledger(context: &egui::Context, rows: Vec<serde_json::Value>, ui_dir: &std::path::Path) -> desktop::Workbench {
    let mut app = desktop::Workbench::new_with_provisioner(ServiceOptions {
        mode: Mode::Real, state_dir: ui_dir.to_path_buf(), worker_exe: "unused.exe".into(),
        gateway_key: None, gateway_model_token: None, remote_sessions: None,
    }, context, Box::new(MissingHelperProvisioner)).unwrap();
    if app.onboarding_form_open_for_test() {
        for _ in 0..3 { frame(&mut app, context, vec![]); }
        click_label(&mut app, context, "关闭设置");
        for _ in 0..3 { frame(&mut app, context, vec![]); }
    }
    app
}

#[test]
fn reconnect_refills_password_from_configured_worker() {
    let context = egui::Context::default();
    let root = tempfile::tempdir().unwrap();
    let ui_dir = root.path().join("ui");
    let run_id = ledger_seed(&ui_dir);
    let mut app = workbench_with_ledger(&context, vec![], &ui_dir);
    app.set_configured_workers_for_test(["worker-1", "", "", ""], "pw");
    app.set_snapshot_for_test(snapshot_with(vec![
        row(&run_id, "sess-d1", "断线会话", "disconnected", "running", "interactive", None, None),
    ]));
    open_sessions(&mut app, &context);
    assert!(rendered(&mut app, &context).contains("重连"));
    click_label(&mut app, &context, "重连");
    let spec = app.remote_sessions_for_test().entry_spec("sess-d1")
        .expect("constructor restore seeded the reattachable entry");
    assert_eq!(spec.password, "pw",
        "clicking reconnect refills the restored entry's password from the configured worker");
}

#[test]
fn query_without_worker_password_stays_local() {
    let context = egui::Context::default();
    let root = tempfile::tempdir().unwrap();
    let ui_dir = root.path().join("ui");
    let run_id = ledger_seed(&ui_dir);
    let mut app = workbench_with_ledger(&context, vec![], &ui_dir);
    app.set_configured_workers_for_test(["worker-1", "", "", ""], "");
    app.set_snapshot_for_test(snapshot_with(vec![
        row(&run_id, "sess-d1", "断线会话", "unknown", "unknown", "interactive", None, None),
    ]));
    open_sessions(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("查询远端"));
    click_label(&mut app, &context, "查询远端");
    let text = rendered(&mut app, &context);
    assert!(text.contains("该 Worker 的密码"), "the operator is told to fill the password first: {text}");
    let spec = app.remote_sessions_for_test().entry_spec("sess-d1").unwrap();
    assert_eq!(spec.password, "", "no refill without a configured password");
}

// ---------------------------------------------------------------------------
// 修复轮：unknown / disconnected 行提供“放弃”（spec §5.3：unknown → 人工查询
// / 放弃）。放弃是终态且不可自动重投，第一次点击只武装，第二次点击确认提交；
// 切换选中行时解除武装。
// ---------------------------------------------------------------------------

#[test]
fn unknown_and_disconnected_rows_offer_abandon() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
        row("run-d1", "sess-d1", "断线会话", "disconnected", "running", "interactive", None, None),
    ]);
    open_sessions(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("放弃"), "unknown row must offer abandon: {text}");
    // 第一次点击只武装为确认，不提交。
    click_label(&mut app, &context, "放弃");
    let text = rendered(&mut app, &context);
    assert!(text.contains("确认放弃"), "abandon requires a second confirming click: {text}");
    // 确认后武装解除（按钮回到“放弃”）。
    click_label(&mut app, &context, "确认放弃");
    let text = rendered(&mut app, &context);
    assert!(!text.contains("确认放弃"), "the confirm re-arms away after submitting: {text}");
    // 切到 disconnected 行：放弃可用，武装状态不跨行残留。
    click_label(&mut app, &context, "断线会话\nworker-1 · 已断开");
    let text = rendered(&mut app, &context);
    assert!(text.contains("放弃"), "disconnected row must offer abandon: {text}");
    assert!(!text.contains("确认放弃"), "switching rows must disarm a stale confirm: {text}");
}
