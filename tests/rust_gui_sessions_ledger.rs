#![cfg(feature="gui")]
//! P4 UI 收口（Task 4 移植版）：旧会话页删除后，账本行的 UI 合同整体搬到
//! 终端页（三支柱 IA）。快照数据为唯一来源，合成 AppSnapshot 驱动 egui
//! 渲染，断言文案与按钮只提交明确 UiCommand。
//!
//! 与旧套件的差异：
//! - 导航用 `set_page_for_test(Page::Terminal)`（Ruling 2026-12-28：跨
//!   workbench 共享 egui Context 时页签点击语义不可靠）。
//! - 退出码/查看 diff 文案随旧页删除；终态行改为 diff 摘要 + 只读留存说明。
//! - 放弃（abandon）不在本套件：随待办页（Task 5）落地并在那里覆盖。
//! - 已知缺口（记入终审）：QueryOnly 形态目前只有映射层单测可达——终端页
//!   对所有断线行传 reattachable=true，Worker tmux 能力检测尚未接线。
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
    // 图标化 rail（2026-12-29）的行身份断言：egui 悬停提示有真实时间门槛
    // （静止 delay/点击后 0.1s 抑制/同层「第一个赢」要等旧的自己关），headless
    // 连帧全部过不了。用 egui 的调试开关让所有悬停提示无条件渲染（生产不变）。
    context.memory_mut(|mem| mem.set_everything_is_visible(true));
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

/// 账本行 JSON 构造。默认 `non_reattachable: false`（Worker 有 tmux，
/// 断线可重连）；无 tmux 的行用 [`unreattachable`] 翻转（△ 只能查询）。
fn row(run_id: &str, session_id: &str, label: &str, session_status: &str, run_status: &str, mode: &str, exit_code: Option<i32>, diff: Option<&str>) -> serde_json::Value {
    json!({
        "run_id": run_id, "session_id": session_id, "label": label,
        "host": "worker-1", "port": 22, "username": "root", "mode": mode,
        "session_status": session_status, "run_status": run_status,
        "exit_code": exit_code, "remote_session_id": null,
        "reconnect_count": 0, "last_output_seq": 0, "diff_sha256": diff,
        "non_reattachable": false, "updated_at": 1
    })
}

/// 把一行翻成「该 Worker 无 tmux 能力」：断线后不可重连，只能查询。
fn unreattachable(mut row: serde_json::Value) -> serde_json::Value {
    row["non_reattachable"] = serde_json::json!(true);
    row
}

fn snapshot_with(rows: Vec<serde_json::Value>) -> AppSnapshot {
    serde_json::from_value(json!({
        "mode": "real", "role": "controller", "readiness": "ready", "actor": null,
        "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
        "approvals": [], "errors": [], "unfinished": 0, "projects": [],
        "gateway": null, "provision_ledger": null, "remote_sessions": rows
    })).unwrap()
}

/// 终审 Important 1：账本的 tmux 能力位必须接线。无 tmux 的断线行是
/// △ 查询态——不给重连（接管必失败），只给查询远端。
#[test]
fn tmux_less_disconnected_row_is_query_only() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        unreattachable(row("run-d2", "sess-d2", "断线会话", "disconnected", "running", "interactive", None, None)),
    ]);
    go_to_terminal(&mut app, &context);
    // rail 行的 chip 必须是 △（QueryOnly），不是 ▲（Reconnect）——chip 落在
    // 悬停提示里、行颜色灰而非琥珀；断言查询操作条即可。
    click_label(&mut app, &context, "● worker-1");
    let text = rendered(&mut app, &context);
    assert!(text.contains("查询远端"), "query-only bar offers remote query: {text}");
    assert!(!text.contains("重连"), "tmux-less disconnected row must not offer reconnect: {text}");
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

/// 三支柱 IA：测试用 set_page_for_test 直接落终端页（Ruling 2026-12-28：
/// 跨 workbench 共享 egui Context 时页签点击语义不可靠）。
fn go_to_terminal(app: &mut desktop::Workbench, context: &egui::Context) {
    app.set_page_for_test(desktop::Page::Terminal);
    for _ in 0..3 { frame(app, context, vec![]); }
}

/// 首页收件箱：注入快照自动选中项目详情；左栏点“⌂ 工作台”回首页
/// （2026-12-29 导航图标化后标签带图标前缀）。
fn open_inbox(app: &mut desktop::Workbench, context: &egui::Context) {
    click_label(app, context, "⌂ 工作台");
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
    go_to_terminal(&mut app, &context);
    let text = rendered(&mut app, &context);
    // 账本行身份活在悬停提示里；同主机两行以 ·2 序号去重保证点击目标唯一。
    assert!(text.contains("worker-1 · ○running 实时会话"), "running ledger row identity surfaces in the hover hint: {text}");
    assert!(text.contains("worker-1 · ○unknown 恢复会话"), "unknown ledger row identity surfaces in the hover hint: {text}");
    // 启动时不自动选中行：中央给空态引导。
    assert!(text.contains("把鼠标放到图标上可查看说明"), "no row is auto-selected on entry: {text}");
    // 点第二行（worker-1 ·2 = 同主机第二个会话）→ 中央给“未知/需恢复”操作条。
    click_label(&mut app, &context, "● worker-1 ·2");
    let text = rendered(&mut app, &context);
    assert!(text.contains("未知/需恢复") && text.contains("查询远端"),
        "unknown row body must offer the query affordance: {text}");
}

#[test]
fn unknown_session_disables_input_and_shows_recover() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
    ]);
    go_to_terminal(&mut app, &context);
    click_label(&mut app, &context, "● worker-1");
    let text = rendered(&mut app, &context);
    assert!(text.contains("查询远端"), "unknown row must offer the query button: {text}");
    assert!(text.contains("未知/需恢复"), "unknown row must show the unknown/recover copy: {text}");
    assert!(!text.contains("发送"), "unknown row must not offer a send button: {text}");
    assert!(!text.contains("接管已证明"), "AO takeover claims must never show for unknown rows: {text}");
}

#[test]
fn disconnected_shows_reconnect_button() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-d1", "sess-d1", "断线会话", "disconnected", "running", "interactive", None, None),
    ]);
    go_to_terminal(&mut app, &context);
    click_label(&mut app, &context, "● worker-1");
    let text = rendered(&mut app, &context);
    assert!(text.contains("重连"), "disconnected row must offer reconnect: {text}");
    assert!(text.contains("不重新执行命令"), "reconnect takes over the existing tmux session: {text}");
    assert!(!text.contains("发送"), "disconnected row must not offer a send button: {text}");
}

#[test]
fn simple_task_result_shows_diff_hash() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-t1", "sess-t1", "简单任务", "exited", "done", "simple_task", Some(0),
            Some("abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890")),
    ]);
    go_to_terminal(&mut app, &context);
    click_label(&mut app, &context, "● worker-1");
    let text = rendered(&mut app, &context);
    assert!(text.contains("diff 摘要") && text.contains("abcdef123456"),
        "terminal simple_task row must show the 12-hex diff digest prefix: {text}");
    assert!(text.contains("会话已结束"),
        "terminal row must present itself as read-only finished output: {text}");
    // 合成快照没有实时视图：不得谎报“排队/等待接管”（tab_status 修订的
    // 端到端回归点）。
    assert!(!text.contains("排队/等待接管中"),
        "a finished ledger row must never show the queued placeholder: {text}");
}

#[test]
fn home_slims_to_status_line_and_jumps_to_todo() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![]);
    // 首页瘦身：一行状态条 + 需要您处理 + 最近项目；会话明细归待办页与终端页。
    app.set_snapshot_for_test(serde_json::from_value(json!({
        "mode": "real", "role": "controller", "readiness": "ready", "actor": null,
        "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
        "approvals": [], "errors": [], "unfinished": 0,
        "projects": [one_project()],
        "queued_projects": ["p-home"],
        "gateway": null, "provision_ledger": null,
        "remote_sessions": [row("run-r1", "sess-r1", "实时会话", "running", "running", "interactive", None, None)]
    })).unwrap());
    app.set_page_for_test(desktop::Page::Projects);
    for _ in 0..3 { frame(&mut app, &context, vec![]); }
    open_inbox(&mut app, &context);
    let text = rendered(&mut app, &context);
    // 与待办页重复的区块移除。
    assert!(!text.contains("远程会话"), "the home inbox moved to the todo page: {text}");
    assert!(!text.contains("继续上次工作"), "the continue section moved to the todo page: {text}");
    // 远程会话不再投影到首页（单一所有权：终端页/待办页）。
    assert!(!text.contains("实时会话"), "home must not project remote sessions: {text}");
    // 三 tile 压缩为一行状态条（待确认 N · 执行中 M · 排队 K）。
    assert!(text.contains("待确认 1"), "status line counts pending confirmations: {text}");
    assert!(text.contains("执行中 0"), "status line counts running projects: {text}");
    assert!(text.contains("排队 1"), "status line counts queued projects: {text}");
    // 跳转待办页。
    click_label(&mut app, &context, "去待办");
    let text = rendered(&mut app, &context);
    assert!(text.contains("需要您确认"), "the jump must land on the todo page: {text}");
}

// ---------------------------------------------------------------------------
// 修复轮：恢复条目的密码回填。Workbench 构造器在账本文件已存在时走真实
// restore 路径；预建一条已回填身份的 disconnected 行，验证终端页点击
// “重连”时从连接设置的明文密码回填条目（只落内存，不写账本）。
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
    go_to_terminal(&mut app, &context);
    // 终端页不自动选中行：先点 rail 行，中央操作条（重连）才渲染。
    click_label(&mut app, &context, "● worker-1");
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
    go_to_terminal(&mut app, &context);
    // 终端页不自动选中行：先点 rail 行，中央操作条（查询远端）才渲染。
    click_label(&mut app, &context, "● worker-1");
    let text = rendered(&mut app, &context);
    assert!(text.contains("查询远端"));
    click_label(&mut app, &context, "查询远端");
    let text = rendered(&mut app, &context);
    assert!(text.contains("该 Worker 的密码"), "the operator is told to fill the password first: {text}");
    let spec = app.remote_sessions_for_test().entry_spec("sess-d1").unwrap();
    assert_eq!(spec.password, "", "no refill without a configured password");
}

// ---------------------------------------------------------------------------
// Task 5：待办页承接 会话事件/两步放弃/收件箱跳转/诊断入口 合同（旧会话页
// 删除时移交到待办页）。条目存在性用 click_label 的精确文本匹配证明
// （按钮不在就会 panic），不用 contains 断言——条目详情文案可能包含
// “放弃”等子串，contains 会虚过。
// ---------------------------------------------------------------------------

fn snapshot_with_projects_and(projects: serde_json::Value, rows: Vec<serde_json::Value>) -> AppSnapshot {
    serde_json::from_value(json!({
        "mode": "real", "role": "controller", "readiness": "ready", "actor": null,
        "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
        "approvals": [], "errors": [], "unfinished": 0,
        "projects": projects,
        "gateway": null, "provision_ledger": null, "remote_sessions": rows
    })).unwrap()
}

fn go_to_todo(app: &mut desktop::Workbench, context: &egui::Context) {
    app.set_page_for_test(desktop::Page::Todo);
    for _ in 0..3 { frame(app, context, vec![]); }
}

fn confirm_project() -> serde_json::Value {
    json!({"id": "p-review", "name": "审核中项目", "phase": "task_review", "project_path": "",
        "product_path": "", "document": null, "tasks": [], "actions": [], "blockers": [],
        "can_confirm": false, "can_split": false, "can_start": false,
        "can_test": false, "can_repair": false, "can_accept": false})
}

#[test]
fn todo_page_groups_and_navigates() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![]);
    app.set_snapshot_for_test(snapshot_with_projects_and(json!([confirm_project()]), vec![
        row("run-d1", "sess-d1", "断线会话", "disconnected", "running", "interactive", None, None),
    ]));
    go_to_todo(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("需要您确认") && text.contains("任务待审核"),
        "confirm group lists the pending-review project: {text}");
    assert!(text.contains("会话事件") && text.contains("断线会话 · 已断开"),
        "session events group lists the disconnected row: {text}");
    assert!(text.contains("排队中"), "queued group section renders: {text}");
    // 去项目 → 项目页详情。
    click_label(&mut app, &context, "去项目");
    let text = rendered(&mut app, &context);
    assert!(text.contains("审核中项目"), "project nav opens the project detail: {text}");
    // 回待办 → 去终端 → 终端页聚焦该断线行。
    go_to_todo(&mut app, &context);
    click_label(&mut app, &context, "去终端");
    let text = rendered(&mut app, &context);
    assert!(text.contains("会话已断开"), "session nav lands on the terminal page: {text}");
    assert!(text.contains("重连"), "focused disconnected row shows the reconnect bar: {text}");
}

#[test]
fn todo_page_offers_two_click_abandon_for_unresolved_sessions() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![
        row("run-u1", "sess-u1", "恢复会话", "unknown", "unknown", "interactive", None, None),
        row("run-d1", "sess-d1", "断线会话", "disconnected", "running", "interactive", None, None),
    ]);
    go_to_todo(&mut app, &context);
    // 第一次点击只武装（精确文本匹配：按钮不在会 panic）。
    click_label(&mut app, &context, "放弃");
    let text = rendered(&mut app, &context);
    assert!(text.contains("确认放弃"), "abandon requires a second confirming click: {text}");
    // 确认后武装解除（另一条目的“放弃”不受影响）。
    click_label(&mut app, &context, "确认放弃");
    let text = rendered(&mut app, &context);
    assert!(!text.contains("确认放弃"), "the confirm re-arms away after submitting: {text}");
}

#[test]
fn todo_page_receipts_tail_and_diagnostics_entry() {
    let context = egui::Context::default();
    let (mut app, _root) = workbench(&context, vec![]);
    app.inject_receipt_for_test(json!({"accepted": true}));
    go_to_todo(&mut app, &context);
    let text = rendered(&mut app, &context);
    assert!(text.contains("操作回执"), "recent receipts render at the events tail: {text}");
    assert!(text.contains("#1 worker-provision · 核心已返回"), "receipt lines keep the shared format: {text}");
    // 诊断入口归位待办页底：项目页不再有。
    app.set_page_for_test(desktop::Page::Projects);
    for _ in 0..3 { frame(&mut app, &context, vec![]); }
    let text = rendered(&mut app, &context);
    assert!(!text.contains("高级 · 本地诊断"), "the diagnostics entry moved to the todo page: {text}");
    go_to_todo(&mut app, &context);
    click_label(&mut app, &context, "高级 · 本地诊断");
    let text = rendered(&mut app, &context);
    assert!(text.contains("任务诊断"), "the bottom entry opens the diagnostics view: {text}");
}
