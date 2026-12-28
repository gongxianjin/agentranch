#![cfg(feature = "gui")]
//! W2 GUI selector regression draft.
//!
//! These tests drive actual egui pointer events through Workbench::show and the
//! real CoreService/Projects/Store boundary. The AO/Reason endpoint is an
//! intentionally absent fixture endpoint: no external service, native worker,
//! model, or product acceptance is started. Synthetic persisted project rows,
//! signed-run ledgers, and fixture artifacts are not native execution proof.
//!
//! Install only after the Worker W1 compiler window is released:
//!   copy this file to tests/rust_gui_project_actions.rs
//! Then run in the single Cargo lane with the default gui feature:
//!   cargo test --test rust_gui_project_actions -- --test-threads=1

#[path = "../src/desktop/mod.rs"]
mod desktop;
#[path = "support/lifecycle_reason.rs"]
mod lifecycle_reason;

use agentranch::{
    config::Mode,
    core::{
        projects::Projects,
        service::{ServiceOptions, UiCommand},
    },
};
use eframe::egui;
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{path::{Path, PathBuf}, time::{Duration, Instant}};

const NODE_KEY: &str = "07";
const DOCUMENT: &str = "# 已定稿设计\n库存扣减、退款补偿与审计记录。\n";
const REASON_ENDPOINT: &str = r"\\.\pipe\absent-gui-actions-w2";

fn sha(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn config_fixture(root: &Path, endpoint: &str, deployment: &str) -> PathBuf {
    std::fs::write(root.join("node.key"), NODE_KEY.repeat(32)).unwrap();
    let config = json!({
        "schema": "ao-reason-config/1",
        "mode": "real",
        "role": "controller",
        "deployment": deployment,
        "state_dir": root.join("host"),
        "nodes": [{
            "id": "B",
            "address": "owned-B/runner",
            "key_file": "node.key",
            "slots": 1,
            "templates": ["project-work-v1"],
            "admitted": true,
            "healthy": true
        }],
        "ao": {"base_url": "http://127.0.0.1:1", "project_id": "fixture", "model": "fixture-only"},
        "reason_endpoint": endpoint,
        "endpoint": "owned-A/controller"
    });
    let path = root.join("controller.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    path
}

fn project_row(state: &Path, id: &str) -> Value {
    let db = Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    let body: String = db.query_row("SELECT body FROM projects WHERE id=?1", [id], |row| row.get(0)).unwrap();
    serde_json::from_str(&body).unwrap()
}

fn put_setting(state: &Path, key: &str, value: Value) {
    let db = Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    db.execute(
        "INSERT INTO project_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        rusqlite::params![key, value.to_string()],
    ).unwrap();
}

fn put_raw_setting(state: &Path, key: &str, value: &str) {
    let db = Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    db.execute(
        "INSERT INTO project_settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        rusqlite::params![key, value],
    ).unwrap();
}

fn put_project(state: &Path, mut row: Value, config: &Path, settings: &[(&str, Value)]) -> String {
    let id = row["id"].as_str().unwrap().to_owned();
    let db = Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    row["phase"] = row["phase"].clone();
    db.execute("UPDATE projects SET body=?1 WHERE id=?2", rusqlite::params![row.to_string(), id]).unwrap();
    put_raw_setting(state, "config", &config.to_string_lossy());
    for (key, value) in settings { put_setting(state, key, value.clone()); }
    id
}

fn action(id: &str, kind: &str, state: &str, detail: &str) -> Value {
    json!({"id": id, "kind": kind, "state": state, "session": null, "detail": detail})
}

fn base_row(state: &Path, name: &str) -> (String, Value) {
    let mut projects = Projects::open(state).unwrap();
    let id = projects.command(UiCommand::ProjectCreate { name: name.into() }).unwrap()["id"].as_str().unwrap().to_owned();
    drop(projects);
    let row = project_row(state, &id);
    (id, row)
}

fn confirmed_document() -> Value {
    json!({"version": 1, "filename": "design.md", "sha256": sha(DOCUMENT), "text": DOCUMENT, "confirmed": true})
}

fn task_inputs() -> Value {
    json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","depends_on":[]},
        {"id":"refund","title":"退款补偿","description":"退款仅恢复一次库存","acceptance":"重复退款幂等","depends_on":["inventory"]}
    ])
}

fn developed_fixture_with_endpoint(root: &Path, endpoint: &str, deployment: &str) -> (PathBuf, String) {
    let state = root.join("workflow");
    let (_id, mut row) = base_row(&state, "GUI Test fixture");
    let config = config_fixture(root, endpoint, deployment);
    let product = PathBuf::from(row["product_path"].as_str().unwrap());
    std::fs::write(product.join("inventory.json"), br#"{"items":[]}"#).unwrap();
    row["phase"] = json!("developed");
    row["document"] = confirmed_document();
    row["tasks"] = json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","review":"approved","reason":null},
        {"id":"refund","title":"退款补偿","description":"退款仅恢复一次库存","acceptance":"重复退款幂等","review":"approved","reason":null}
    ]);
    row["actions"] = json!([
        action("develop-action", "develop", "succeeded", "synthetic fixture artifact"),
    ]);
    row["blockers"] = json!([]);
    let id = put_project(&state, row, &config, &[]);
    put_setting(&state, &format!("tasks:{id}"), task_inputs());
    (state, id)
}

fn developed_fixture(root: &Path) -> (PathBuf, String) {
    developed_fixture_with_endpoint(root, REASON_ENDPOINT, "gui-actions-w2")
}

fn test_failed_fixture_with_endpoint(root: &Path, endpoint: &str, deployment: &str) -> (PathBuf, String) {
    let state = root.join("workflow");
    let (id, mut row) = base_row(&state, "GUI Repair fixture");
    let config = config_fixture(root, endpoint, deployment);
    row["phase"] = json!("test_failed");
    row["document"] = confirmed_document();
    row["tasks"] = json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","review":"approved","reason":null},
        {"id":"refund","title":"退款补偿","description":"退款仅恢复一次库存","acceptance":"重复退款幂等","review":"approved","reason":null}
    ]);
    row["actions"] = json!([
        action("develop-action", "develop", "succeeded", "synthetic fixture artifact"),
        action("test-action", "test", "succeeded", "synthetic failed test report"),
    ]);
    row["blockers"] = json!(["synthetic test failure"]);
    let spec = "# Project checks\n- inventory: Inventory remains nonnegative\n- refund: Duplicate refunds are idempotent\n";
    let artifact = r#"{"schema":"project-artifact-manifest/1","files":[{"path":"inventory.json","size":12,"sha256":"fixture"}]}"#;
    let settings = [
        ("test-spec", json!({"document_version":1,"document_sha256":sha(DOCUMENT),"input":{"sha256":sha(spec),"text":spec}})),
        ("test-artifact", json!({"document_version":1,"document_sha256":sha(DOCUMENT),"input":{"sha256":sha(artifact),"text":artifact}})),
    ];
    let keys: Vec<(String, Value)> = settings.into_iter().map(|(key, value)| (format!("{key}:{id}"), value)).collect();
    let refs: Vec<(&str, Value)> = keys.iter().map(|(key, value)| (key.as_str(), value.clone())).collect();
    let id = put_project(&state, row, &config, &refs);
    put_setting(&state, &format!("tasks:{id}"), task_inputs());
    (state, id)
}

fn acceptance_fixture(root: &Path) -> (PathBuf, String) {
    let state = root.join("workflow");
    let (id, mut row) = base_row(&state, "GUI Accept fixture");
    let config = config_fixture(root, REASON_ENDPOINT, "gui-actions-w2");
    row["phase"] = json!("awaiting_acceptance");
    row["document"] = confirmed_document();
    row["tasks"] = json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","review":"approved","reason":null},
        {"id":"refund","title":"退款补偿","description":"退款仅恢复一次库存","acceptance":"重复退款幂等","review":"approved","reason":null}
    ]);
    row["actions"] = json!([
        action("develop-action", "develop", "succeeded", "synthetic fixture artifact"),
        action("test-action", "test", "succeeded", "synthetic passing test report"),
    ]);
    row["blockers"] = json!([]);
    let spec = "# Project checks\n- inventory: Inventory remains nonnegative\n- refund: Duplicate refunds are idempotent\n";
    let artifact = "{\"schema\":\"project-artifact-manifest/1\",\"files\":[]}";
    let settings = [
        (format!("test-spec:{id}"), json!({"document_version":1,"document_sha256":sha(DOCUMENT),"input":{"sha256":sha(spec),"text":spec}})),
        (format!("test-artifact:{id}"), json!({"document_version":1,"document_sha256":sha(DOCUMENT),"input":{"sha256":sha(artifact),"text":artifact}})),
    ];
    let refs: Vec<(&str, Value)> = settings.iter().map(|(key, value)| (key.as_str(), value.clone())).collect();
    let id = put_project(&state, row, &config, &refs);
    (state, id)
}

fn redo_fixture(root: &Path) -> (PathBuf, String) {
    let state = root.join("workflow");
    let (_id, mut row) = base_row(&state, "GUI Redo fixture");
    let config = config_fixture(root, REASON_ENDPOINT, "gui-actions-w2");
    row["phase"] = json!("task_review");
    row["document"] = confirmed_document();
    row["tasks"] = json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","review":"rejected","reason":"库存扣减不安全"},
        {"id":"refund","title":"退款补偿","description":"订单退款恢复库存","acceptance":"重复退款幂等","review":"approved","reason":null},
        {"id":"audit","title":"审计记录","description":"记录审计事件","acceptance":"审计记录只追加","review":"approved","reason":null}
    ]);
    row["actions"] = json!([
        action("split-action", "split", "succeeded", "synthetic split fixture"),
    ]);
    row["blockers"] = json!([]);
    let tasks = json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","depends_on":[]},
        {"id":"refund","title":"退款补偿","description":"订单退款恢复库存","acceptance":"重复退款幂等","depends_on":["inventory"]},
        {"id":"audit","title":"审计记录","description":"记录审计事件","acceptance":"审计记录只追加","depends_on":[]}
    ]);
    let id = put_project(&state, row, &config, &[("tasks", tasks.clone())]);
    // The command looks up the project-scoped task input, not a global key.
    put_setting(&state, &format!("tasks:{id}"), tasks);
    (state, id)
}

fn click_text(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) {
    for _ in 0..2 { frame(app, ctx, vec![]); }
    let output = frame(app, ctx, vec![]);
    let rect = texts(&output).into_iter()
        .find(|(text, _)| text == label)
        .map(|(_, rect)| rect)
        .unwrap_or_else(|| panic!("navigation label not rendered: {label}"));
    click(app, ctx, rect.center());
    frame(app, ctx, vec![]);
}

/// 四页 IA：诊断入口暂存项目页顶；进入诊断前先切到“项目”页（测试缝隙，
/// 点击语义见 SDD 台账 2026-12-28 裁定）。
fn go_to_projects(app: &mut desktop::Workbench, ctx: &egui::Context) {
    app.set_page_for_test(desktop::Page::Projects);
    for _ in 0..2 { frame(app, ctx, vec![]); }
}

fn app(state: &Path) -> (desktop::Workbench, egui::Context) {
    let ctx = egui::Context::default();
    let mut app = desktop::Workbench::new(
        ServiceOptions { mode: Mode::Real, state_dir: state.into(), worker_exe: env!("CARGO_BIN_EXE_aw-cli").into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        &ctx,
    ).unwrap();
    ctx.style_mut_of(egui::Theme::Light, |style| style.animation_time = 0.0);
    // First real-mode launch opens the settings modal by design; dismiss it so
    // the workflow navigation underneath is reachable.
    if app.onboarding_form_open_for_test() {
        click_text(&mut app, &ctx, "关闭设置");
    }
    // These tests exercise the legacy six-step project wizard. Reach it through
    // the same visible advanced navigation a user must use; do not toggle the
    // private diagnostics flag as a test-only shortcut.
    go_to_projects(&mut app, &ctx);
    click_text(&mut app, &ctx, "高级 · 本地诊断");
    click_text(&mut app, &ctx, "项目诊断");
    (app, ctx)
}

fn wait(app: &mut desktop::Workbench, predicate: impl Fn(&agentranch::core::service::AppSnapshot) -> bool) {
    let until = Instant::now() + Duration::from_secs(8);
    while Instant::now() < until {
        app.poll();
        if predicate(&app.snapshot()) && app.pending_count() == 0 { return; }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("GUI fixture did not converge: {:?}", app.snapshot());
}

fn frame(app: &mut desktop::Workbench, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1100., 1200.))),
        events,
        ..Default::default()
    }, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
    output.textures_delta.clear();
    output
}

fn texts(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
    fn gather(shape: &egui::epaint::Shape, clip: egui::Rect, found: &mut Vec<(String, egui::Rect)>) {
        match shape {
            egui::epaint::Shape::Text(s) => {
                let rect = egui::Rect::from_min_size(s.pos, s.galley.size());
                if clip.contains(rect.center()) { found.push((s.galley.job.text.clone(), rect)); }
            }
            egui::epaint::Shape::Vec(shapes) => for shape in shapes { gather(shape, clip, found); },
            _ => {}
        }
    }
    let mut found = Vec::new();
    for shape in &output.shapes { gather(&shape.shape, shape.clip_rect, &mut found); }
    found
}

fn scroll(app: &mut desktop::Workbench, ctx: &egui::Context, delta: f32) {
    // The real-mode onboarding panel occupies the top 450px; keep wheel input
    // inside the project-detail scroll area so selectors below the fold remain reachable.
    frame(app, ctx, vec![
        egui::Event::PointerMoved(egui::pos2(1040., 900.)),
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0., delta),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: Default::default(),
        },
    ]);
    for _ in 0..12 { frame(app, ctx, vec![]); }
}

fn seek(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> egui::Rect {
    scroll(app, ctx, 10000.);
    for _ in 0..90 {
        let output = frame(app, ctx, vec![]);
        if let Some((_, rect)) = texts(&output).into_iter().find(|(text, _)| text == label) { return rect; }
        scroll(app, ctx, -80.);
    }
    panic!("GUI selector not reachable: {label}");
}

fn click(app: &mut desktop::Workbench, ctx: &egui::Context, pos: egui::Pos2) {
    for pressed in [true, false] {
        frame(app, ctx, vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() },
        ]);
    }
}

fn project_action_scope_id(selector: &str) -> egui::Id {
    egui::Id::unique(("agentranch", "project-action", selector))
}

fn project_action_widget_id(selector: &str) -> egui::Id {
    let scope_id = project_action_scope_id(selector);
    egui::Id::unique(scope_id.value().wrapping_add(1))
}

fn project_action_response(ctx: &egui::Context, selector: &str) -> egui::Response {
    ctx.read_response(project_action_widget_id(selector))
        .unwrap_or_else(|| panic!("GUI action selector not registered: {selector}"))
}

fn selector_center(ctx: &egui::Context, selector: &str) -> egui::Pos2 {
    project_action_response(ctx, selector).rect.center()
}

fn host_project_runs(state: &Path, stage: &str) -> Vec<Value> {
    // The fixture config owns the host ledger beside the workflow state.
    let host = state.parent().unwrap().join("host/controller.sqlite");
    if !host.is_file() { return Vec::new(); }
    let db = Connection::open(host).unwrap();
    let mut statement = db.prepare("SELECT body FROM runs").unwrap();
    statement.query_map([], |row| row.get::<_, String>(0)).unwrap()
        .map(|result| serde_json::from_str::<Value>(&result.unwrap()).unwrap())
        .filter(|run| run["detail"]["project_work"]["stage"] == stage)
        .collect()
}

#[test]
fn project_action_selectors_are_stable_and_review_decisions_are_distinct() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = redo_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "task_review"));
    let _approve_label = seek(&mut app, &ctx, "审核通过");
    let project_selector = format!("project:{id}:task:inventory:approve");
    let reject_selector = format!("project:{id}:task:inventory:reject");
    let approve = project_action_response(&ctx, &project_selector);
    let reject = project_action_response(&ctx, &reject_selector);
    assert_ne!(approve.id, reject.id, "approve and reject must have distinct widget identities");
    assert_eq!(approve.id, project_action_response(&ctx, &project_selector).id);
    assert_eq!(reject.id, project_action_response(&ctx, &reject_selector).id);
}

#[test]
fn project_action_selector_preserves_disabled_gate_without_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = developed_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "developed"));
    let _label = seek(&mut app, &ctx, "人工验收通过");
    let selector = format!("project:{id}:accept");
    let response = project_action_response(&ctx, &selector);
    assert!(!response.enabled(), "the selector must expose the real disabled widget, not bypass the project gate");

    click(&mut app, &ctx, response.rect.center());
    for _ in 0..5 { frame(&mut app, &ctx, vec![]); }
    assert_eq!(app.pending_count(), 0);
    assert!(host_project_runs(&state, "accept").is_empty(), "disabled pointer action must not dispatch");
    assert_eq!(app.snapshot().projects[0].phase, "developed");
}

#[test]
fn project_action_selector_resolves_the_real_accept_button_widget() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = acceptance_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "awaiting_acceptance"));

    let label_rect = seek(&mut app, &ctx, "人工验收通过");
    let selector = format!("project:{id}:accept");
    let response = project_action_response(&ctx, &selector);
    assert!(response.rect.contains(label_rect.center()), "stable selector must identify the rendered accept widget: {:?} vs {:?}", response.rect, label_rect);
    assert_eq!(response.id, project_action_widget_id(&selector));
    let stable_id = response.id;

    click(&mut app, &ctx, response.rect.center());
    assert!(app.pending_count() <= 1, "one click must not duplicate the pending request");
    frame(&mut app, &ctx, vec![]);
    assert_eq!(project_action_response(&ctx, &selector).id, stable_id, "pending-label/layout changes must not change widget identity");
}

#[test]
fn clicking_test_runs_real_project_command_and_does_not_auto_accept() {
    let temp = tempfile::tempdir().unwrap();
    let reason = lifecycle_reason::LocalReason::new(temp.path(), true);
    let (state, id) = developed_fixture_with_endpoint(temp.path(), &reason.endpoint, "lifecycle-test");
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.readiness == agentranch::core::service::Readiness::Ready && snapshot.projects.iter().any(|project| project.id == id && project.phase == "developed"));
    let before = app.snapshot();
    assert_eq!(before.projects[0].actions.len(), 1);
    assert_eq!(before.projects[0].can_test, true);
    assert_eq!(before.projects[0].can_accept, false);
    assert!(host_project_runs(&state, "test").is_empty(), "click must be the dispatch boundary");

    let _button = seek(&mut app, &ctx, "运行独立测试");
    let selector = format!("project:{id}:test");
    click(&mut app, &ctx, selector_center(&ctx, &selector));
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "testing"));

    let after = app.snapshot().projects.iter().find(|project| project.id == id).cloned().unwrap();
    assert_eq!(after.actions.len(), 2);
    assert_eq!(after.actions[1].kind, "test");
    assert!(matches!(after.actions[1].state.as_str(), "requested" | "running"), "Test click must create a live requested/running action: {:?}", after.actions[1]);
    assert_eq!(after.can_accept, false, "Test click must not auto-accept");
    let runs = host_project_runs(&state, "test");
    assert_eq!(runs.len(), 1, "exactly one test work item must be dispatched");
    assert_eq!(runs[0]["detail"]["project_work"]["stage"], "test");
}

#[test]
fn repair_requires_reason_and_click_dispatches_only_after_reason_entry() {
    let temp = tempfile::tempdir().unwrap();
    let reason = lifecycle_reason::LocalReason::new(temp.path(), true);
    let (state, id) = test_failed_fixture_with_endpoint(temp.path(), &reason.endpoint, "lifecycle-test");
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.readiness == agentranch::core::service::Readiness::Ready && snapshot.projects.iter().any(|project| project.id == id && project.phase == "test_failed"));
    assert_eq!(app.snapshot().projects[0].can_repair, true);
    assert!(host_project_runs(&state, "repair").is_empty());

    // Empty repair reason keeps the real rendered button disabled and submits no request.
    let _disabled = seek(&mut app, &ctx, "提交返修");
    let selector = format!("project:{id}:repair");
    click(&mut app, &ctx, selector_center(&ctx, &selector));
    for _ in 0..5 { frame(&mut app, &ctx, vec![]); }
    assert_eq!(app.pending_count(), 0);
    assert!(host_project_runs(&state, "repair").is_empty());
    assert_eq!(app.snapshot().projects[0].phase, "test_failed");

    seek(&mut app, &ctx, "返修原因（测试未通过时必须显式发起返修，之后再复测）");
    // seek() parks the label at the scroll viewport's bottom edge, where the
    // fixed +20 click offset can fall into the status panel below the detail
    // scroll. Scroll the reason editor fully into view first, then re-locate
    // the label in the settled frame before clicking.
    scroll(&mut app, &ctx, -160.);
    let output = frame(&mut app, &ctx, vec![]);
    let reason_label = texts(&output).into_iter()
        .find(|(text, _)| text == "返修原因（测试未通过时必须显式发起返修，之后再复测）")
        .map(|(_, rect)| rect)
        .expect("reason label must stay visible after the settling scroll");
    click(&mut app, &ctx, egui::pos2(reason_label.center().x, reason_label.bottom() + 20.));
    frame(&mut app, &ctx, vec![egui::Event::Text("补齐库存扣减失败修复".into())]);
    let _submit = seek(&mut app, &ctx, "提交返修");
    let selector = format!("project:{id}:repair");
    assert!(project_action_response(&ctx, &selector).enabled(), "entered repair reason must enable the real repair selector");
    click(&mut app, &ctx, selector_center(&ctx, &selector));
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "repairing"));

    let after = app.snapshot().projects.iter().find(|project| project.id == id).cloned().unwrap();
    assert_eq!(after.actions.iter().filter(|action| action.kind == "repair").count(), 1);
    let repair = after.actions.iter().find(|action| action.kind == "repair").unwrap();
    assert!(matches!(repair.state.as_str(), "requested" | "running"), "Repair click must create a live requested/running action: {:?}", repair);
    assert_eq!(host_project_runs(&state, "repair").len(), 1);
    assert_eq!(host_project_runs(&state, "repair")[0]["detail"]["project_work"]["repair_reason"], "补齐库存扣减失败修复");
}

#[test]
fn clicking_manual_accept_persists_acceptance_and_reopens_as_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = acceptance_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "awaiting_acceptance"));
    let before = app.snapshot();
    assert_eq!(before.projects[0].can_accept, true);
    assert!(before.projects[0].actions.iter().all(|action| action.kind != "accept"));

    let _button = seek(&mut app, &ctx, "人工验收通过");
    let selector = format!("project:{id}:accept");
    click(&mut app, &ctx, selector_center(&ctx, &selector));
    click(&mut app, &ctx, selector_center(&ctx, &selector));
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "accepted"));
    let accepted = app.snapshot().projects.iter().find(|project| project.id == id).cloned().unwrap();
    assert_eq!(accepted.actions.iter().filter(|action| action.kind == "accept").count(), 1);
    assert_eq!(accepted.can_accept, false);
    assert!(host_project_runs(&state, "accept").is_empty(), "manual accept records acceptance; it does not dispatch a worker run");
    drop(app);

    let reopened = Projects::open(&state).unwrap();
    let reopened = reopened.snapshots().into_iter().find(|project| project.id == id).unwrap();
    assert_eq!(reopened.phase, "accepted");
    assert_eq!(reopened.actions.iter().filter(|action| action.kind == "accept").count(), 1);
    let db = Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    let evidence: String = db.query_row("SELECT value FROM project_settings WHERE key=?1", [format!("acceptance:{id}")], |row| row.get(0)).unwrap();
    let evidence: Value = serde_json::from_str(&evidence).unwrap();
    assert_eq!(evidence["accepted"], true);
    assert_eq!(evidence["project_id"], id);
}

#[test]
fn clicking_redo_dispatches_exact_affected_closure_without_auto_start() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = redo_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "task_review"));
    let before = app.snapshot().projects.iter().find(|project| project.id == id).cloned().unwrap();
    assert_eq!(before.can_start, false);
    assert_eq!(before.tasks.iter().find(|task| task.id == "inventory").unwrap().review, "rejected");
    assert_eq!(before.tasks.iter().find(|task| task.id == "refund").unwrap().review, "approved");
    assert!(host_project_runs(&state, "redo").is_empty());

    let _button = seek(&mut app, &ctx, "仅重做此项");
    let selector = format!("project:{id}:task:inventory:redo");
    click(&mut app, &ctx, selector_center(&ctx, &selector));
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "redoing"));

    let after = app.snapshot().projects.iter().find(|project| project.id == id).cloned().unwrap();
    assert_eq!(after.can_start, false, "Redo click must not auto-start development");
    assert_eq!(after.actions.iter().filter(|action| action.kind == "redo").count(), 1);
    let redo = host_project_runs(&state, "redo");
    assert_eq!(redo.len(), 1);
    let work = &redo[0]["detail"]["project_work"];
    assert_eq!(work["stage"], "redo");
    assert_eq!(work["target_task"], "inventory");
    let ids: Vec<&str> = work["tasks"].as_array().unwrap().iter().map(|task| task["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["inventory", "refund"]);
    assert!(!ids.contains(&"audit"), "Redo must dispatch target plus downstream closure, not unrelated approved work");
}

#[test]
fn not_ready_disables_test_selector_without_dispatch() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = developed_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "developed"));
    assert_eq!(app.snapshot().readiness, agentranch::core::service::Readiness::NotReady);

    let _button = seek(&mut app, &ctx, "运行独立测试");
    let selector = format!("project:{id}:test");
    let response = project_action_response(&ctx, &selector);
    assert!(!response.enabled(), "NotReady must disable the real test selector");

    click(&mut app, &ctx, response.rect.center());
    for _ in 0..5 { frame(&mut app, &ctx, vec![]); }
    assert_eq!(app.pending_count(), 0);
    assert!(host_project_runs(&state, "test").is_empty(), "disabled selector must not dispatch a project test");
}

// The wizard progress rail is the productization P1 contract: six fixed steps,
// per-phase done/current/todo markers rendered from the persisted phase, and a
// "现在做" action line that always names the next physical control. The rail is
// display-only — it must not gate or duplicate any real action.
fn rail_marker(app: &mut desktop::Workbench, ctx: &egui::Context, step: &str) -> (bool, bool, bool) {
    let output = frame(app, ctx, vec![]);
    let all = texts(&output).into_iter().map(|(text, _)| text).collect::<Vec<_>>();
    let _head = all.iter().position(|text| text == "进度").expect("rail heading must render");
    // Rail rows sit right below the heading; collect the marker+step rows in order.
    let mut seen = std::collections::BTreeMap::new();
    for text in &all {
        if let Some((marker, name)) = text.split_once(' ') {
            if ["✓", "▶", "○"].contains(&marker) { seen.insert(name.to_string(), marker.to_string()); }
        }
    }
    let marker = seen.get(step).map(String::as_str).unwrap_or_else(|| panic!("rail step must render: {step} in {seen:?}"));
    (marker == "✓", marker == "▶", marker == "○")
}

#[test]
fn wizard_rail_marks_progress_from_persisted_phase() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = redo_fixture(temp.path());
    let (mut app, ctx) = app(&state);
    wait(&mut app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "task_review"));

    // task_review: steps 1-2 done, step 3 current, later steps todo.
    assert_eq!(rail_marker(&mut app, &ctx, "①新建"), (true, false, false));
    assert_eq!(rail_marker(&mut app, &ctx, "②定稿设计"), (true, false, false));
    assert_eq!(rail_marker(&mut app, &ctx, "③任务审核"), (false, true, false));
    assert_eq!(rail_marker(&mut app, &ctx, "④开发"), (false, false, true));
    assert_eq!(rail_marker(&mut app, &ctx, "⑤测试与返修"), (false, false, true));
    assert_eq!(rail_marker(&mut app, &ctx, "⑥人工验收"), (false, false, true));

    let output = frame(&mut app, &ctx, vec![]);
    let all = texts(&output).into_iter().map(|(text, _)| text).collect::<Vec<_>>();
    assert!(all.iter().any(|text| text.starts_with("现在做：")), "current-step action line must render: {all:?}");
}

#[test]
fn wizard_rail_reflects_test_failed_and_accepted_phases() {
    let temp = tempfile::tempdir().unwrap();
    let (state, id) = test_failed_fixture_with_endpoint(temp.path(), REASON_ENDPOINT, "gui-actions-w2");
    let (mut failed_app, ctx) = app(&state);
    wait(&mut failed_app, |snapshot| snapshot.projects.iter().any(|project| project.id == id && project.phase == "test_failed"));
    assert_eq!(rail_marker(&mut failed_app, &ctx, "④开发"), (true, false, false));
    assert_eq!(rail_marker(&mut failed_app, &ctx, "⑤测试与返修"), (false, true, false));
    assert_eq!(rail_marker(&mut failed_app, &ctx, "⑥人工验收"), (false, false, true));
    drop(failed_app);

    let temp2 = tempfile::tempdir().unwrap();
    let (state2, id2) = acceptance_then_accepted_state(temp2.path());
    let (mut rail_app, rail_ctx) = app(&state2);
    wait(&mut rail_app, |snapshot| snapshot.projects.iter().any(|project| project.id == id2 && project.phase == "accepted"));
    assert_eq!(rail_marker(&mut rail_app, &rail_ctx, "⑥人工验收"), (true, false, false));
}

/// Drive a real acceptance click through the GUI to land the persisted accepted phase.
fn acceptance_then_accepted_state(root: &Path) -> (PathBuf, String) {
    let state = root.join("workflow");
    let (_id, mut row) = base_row(&state, "GUI Rail accepted fixture");
    let config = config_fixture(root, REASON_ENDPOINT, "gui-actions-w2");
    row["phase"] = json!("accepted");
    row["document"] = confirmed_document();
    row["tasks"] = json!([
        {"id":"inventory","title":"库存扣减","description":"订单原子扣减库存","acceptance":"库存不为负","review":"approved","reason":null},
        {"id":"refund","title":"退款补偿","description":"退款仅恢复一次库存","acceptance":"重复退款幂等","review":"approved","reason":null}
    ]);
    row["actions"] = json!([
        action("develop-action", "develop", "succeeded", "synthetic fixture artifact"),
        action("test-action", "test", "succeeded", "synthetic passing test report"),
        action("accept-action", "accept", "succeeded", "manual acceptance"),
    ]);
    row["blockers"] = json!([]);
    let id = put_project(&state, row, &config, &[]);
    put_setting(&state, &format!("tasks:{id}"), task_inputs());
    (state, id)
}

// ---- B6: 提交门的机群语义（直接驱动 Projects::show，观察真实按钮是否派发命令） ----
fn gate_snapshot(used_a: u32, used_b: u32) -> agentranch::core::service::AppSnapshot {
    let gateway = |worker_id: &str, used: u32| agentranch::core::service::GatewayView {
        worker_id: worker_id.into(),
        host: "192.0.2.10".into(),
        remote_verified: false,
        preflight_passed: true,
        credentials_available: true,
        used_slots: used,
        artifact_sha256: "c".repeat(64),
    };
    // Build the snapshot card directly; the store-row fixtures in this file
    // cannot express a prepared gateway fleet.
    let mut state = agentranch::core::service::AppSnapshot {
        mode: Mode::Real,
        role: "test".into(),
        readiness: agentranch::core::service::Readiness::NotReady,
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
        gateways: vec![gateway("worker-a", used_a), gateway("worker-b", used_b)],
        provision_ledger: None,
        remote_sessions: vec![],
        queued_projects: vec![],
    };
    state.projects.push(snapshot_card("fresh-project"));
    state
}

fn snapshot_card(id: &str) -> agentranch::core::projects::ProjectSnapshot {
    agentranch::core::projects::ProjectSnapshot {
        direct: None,
        plan: vec![agentranch::core::direct_work::PlanStep { path: "index.html".into(), responsibility: "页面".into() }],
        id: id.into(),
        name: "排队项目".into(),
        phase: "confirmed".into(),
        project_path: "C:\\internal\\project".into(),
        product_path: "C:\\internal\\product".into(),
        document: Some(agentranch::core::projects::DocumentSnapshot {
            version: 3,
            filename: "design.md".into(),
            sha256: "b".repeat(64),
            text: "# 结算设计\n".into(),
            confirmed: true,
        }),
        tasks: vec![],
        actions: vec![],
        blockers: vec![],
        can_confirm: false,
        can_split: true,
        can_start: false,
        can_test: false,
        can_repair: false,
        can_accept: false,
        newer_document: false,
    }
}

fn gate_paint(projects: &mut desktop::projects::Projects, ctx: &egui::Context, snapshot: &agentranch::core::service::AppSnapshot, events: Vec<egui::Event>) -> (egui::FullOutput, Vec<(String, UiCommand)>) {
    let mut commands = vec![];
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 1800.))),
        events,
        ..Default::default()
    }, |ui| { commands = projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false); });
    output.textures_delta.clear();
    (output, commands)
}

#[test]
fn submit_gate_allows_submission_while_any_worker_free_and_queues_when_full() {
    let ctx = egui::Context::default();

    // Case A: 一台机器空闲（worker-a 忙、worker-b 空）→ 提交可用并派发真实命令。
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some("fresh-project".into());
    let free_state = gate_snapshot(1, 0);
    for _ in 0..3 { assert!(gate_paint(&mut projects, &ctx, &free_state, vec![]).1.is_empty()); }
    let (output, commands) = gate_paint(&mut projects, &ctx, &free_state, vec![]);
    assert!(commands.is_empty());
    let button = project_action_response(&ctx, "project:fresh-project:work-submit");
    let position = button.rect.center();
    assert!(button.rect.intersects(
        texts(&output).into_iter().find(|(text, _)| text == "提交项目").map(|(_, rect)| rect).expect("submit label")
    ), "submit button must be visible");
    let (_, clicked) = gate_paint(&mut projects, &ctx, &free_state, vec![
        egui::Event::PointerMoved(position),
        egui::Event::PointerButton { pos: position, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
        egui::Event::PointerButton { pos: position, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
    ]);
    assert_eq!(clicked.len(), 1, "a free machine must admit the submit command: {clicked:?}");
    assert!(matches!(&clicked[0].1, UiCommand::ProjectWorkSubmit { project_id } if project_id == "fresh-project"));

    // Case B: 全满 → 提交仍可加入等待队列；文案必须明说排队。
    let mut queued_projects = desktop::projects::Projects::default();
    queued_projects.selected = Some("fresh-project".into());
    let full_state = gate_snapshot(1, 1);
    for _ in 0..3 { assert!(gate_paint(&mut queued_projects, &ctx, &full_state, vec![]).1.is_empty()); }
    let (full_output, _) = gate_paint(&mut queued_projects, &ctx, &full_state, vec![]);
    let full_text: String = texts(&full_output).into_iter().map(|(text, _)| text).collect::<Vec<_>>().join("\n");
    assert!(full_text.contains("Worker 名额已占用"), "full fleet must keep the occupied guidance: {full_text}");
    assert!(full_text.contains("已排队"), "full fleet must say the project queues: {full_text}");
    let full_button = project_action_response(&ctx, "project:fresh-project:work-submit");
    assert!(full_button.enabled(), "a full fleet must still accept the submission into the queue");
    let full_position = full_button.rect.center();
    let (_, full_clicked) = gate_paint(&mut queued_projects, &ctx, &full_state, vec![
        egui::Event::PointerMoved(full_position),
        egui::Event::PointerButton { pos: full_position, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() },
        egui::Event::PointerButton { pos: full_position, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() },
    ]);
    assert_eq!(full_clicked.len(), 1, "a queued submission must emit the same submit command: {full_clicked:?}");
}
