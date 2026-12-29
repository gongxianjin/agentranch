//! Unattended GUI regression through the real desktop `Workbench`.
//!
//! Drives the *same* `Workbench::show` render code a real window runs, but
//! headlessly in an `egui::Context`: every click is a real egui pointer event on
//! the rendered widget rect and text is entered as real `Event::Text`, no
//! `*_for_test` shortcut fabricates state. It then goes through real provisioning
//! (worker deploy + remote preflight), the real project workflow
//! (create → import → confirm → submit) and the real model call, and finally
//! checks the controller's own ledger.
//!
//! Needs a live Linux worker + real model credentials, so it is skipped unless
//! `AGENTRANCH_GUI_AUTO_MANIFEST` points at an operator manifest (a JSON file
//! naming local paths + secrets; see the runbook). Secrets only flow into the
//! GUI's own fields / the plaintext connection-settings file the GUI writes —
//! never into argv or the environment.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use agentranch::{
    config::Mode,
    core::{
        provision::{ProvisionBridge, ProvisionFailure, ProvisionResult, Provisioner, ProvisioningContext},
        service::{GatewayTransportFactory, ServiceOptions},
        session_credentials::CredentialLease,
        ssh_gateway::{SshGatewayConfig, SshWorkerTransport, WorkerTransport},
    },
};
use eframe::egui;

#[path = "../src/desktop/mod.rs"]
mod desktop;

const VIEWPORT: egui::Vec2 = egui::vec2(1100., 2400.);

/// Bundled provisioner pinned at the fresh package: `prerequisites_root` is the
/// package `tools/` dir so activation validates the real deployed assets.
struct PinnedProvisioner { helper: PathBuf, interpreter: PathBuf, install_root: PathBuf }
impl Provisioner for PinnedProvisioner {
    fn provision(&self, request: &agentranch::core::service::ProvisionRequest) -> Result<ProvisionResult, ProvisionFailure> {
        ProvisionBridge::with_runtime(self.helper.clone(), self.interpreter.clone())
            .map_err(|_| ProvisionFailure::new("helper_unavailable"))?.provision(request)
    }
    fn provision_with_context(&self, request: &agentranch::core::service::ProvisionRequest, context: &ProvisioningContext) -> Result<ProvisionResult, ProvisionFailure> {
        ProvisionBridge::with_runtime_in_dir(self.helper.clone(), self.interpreter.clone(), context.clone())
            .map_err(|_| ProvisionFailure::new("helper_unavailable"))?.provision(request)
    }
    fn prerequisites_root(&self) -> Result<PathBuf, ProvisionFailure> { Ok(self.install_root.clone()) }
}

/// Real paramiko transport bound to the package's helper + bundled python.
/// `with_credential_lease_for_test` is the explicit-interpreter constructor:
/// `with_credential_lease_cancellable` would derive the interpreter from
/// `current_exe` (the test binary dir), which has no `runtime/`.
struct PinnedTransportFactory { helper: PathBuf, interpreter: PathBuf }
impl GatewayTransportFactory for PinnedTransportFactory {
    fn sum_transport(&self, config: SshGatewayConfig, lease: CredentialLease, _cancel: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> {
        Ok(Box::new(SshWorkerTransport::with_credential_lease_for_test(config, self.helper.clone(), self.interpreter.clone(), lease, false)?))
    }
    fn project_transport(&self, config: SshGatewayConfig, lease: CredentialLease, _cancel: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> {
        Ok(Box::new(SshWorkerTransport::with_credential_lease_for_test(config, self.helper.clone(), self.interpreter.clone(), lease, true)?))
    }
}

fn frame(app: &mut desktop::Workbench, ctx: &egui::Context, events: Vec<egui::Event>) -> egui::FullOutput {
    let mut output = ctx.run_ui(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT)),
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

fn rendered(app: &mut desktop::Workbench, ctx: &egui::Context) -> String {
    for _ in 0..3 { frame(app, ctx, vec![]); }
    texts(&frame(app, ctx, vec![])).into_iter().map(|(t, _)| t).collect::<Vec<_>>().join("\n")
}

fn click_pos(app: &mut desktop::Workbench, ctx: &egui::Context, pos: egui::Pos2) {
    for pressed in [true, false] {
        frame(app, ctx, vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default() },
        ]);
    }
}

/// Click a control labelled exactly `label`. When a label also renders as a
/// step heading, prefer the occurrence that sits inside a clickable widget.
fn click_label(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str) -> bool {
    for _ in 0..2 { frame(app, ctx, vec![]); }
    let output = frame(app, ctx, vec![]);
    let interactive = ctx.interactive_rects_last_pass();
    let candidates: Vec<egui::Rect> = texts(&output).into_iter()
        .filter(|(text, _)| text == label).map(|(_, rect)| rect).collect();
    let chosen = candidates.iter().copied().find(|label_rect| {
        interactive.iter().any(|r| r.contains(label_rect.center()) && r.width() >= label_rect.width())
    }).or_else(|| candidates.first().copied());
    match chosen { Some(rect) => { click_pos(app, ctx, rect.center()); true } None => false }
}

/// Click the text field beside `label` on the same row, then type `value`.
fn focus_field_and_type(app: &mut desktop::Workbench, ctx: &egui::Context, label: &str, value: &str) {
    let output = frame(app, ctx, vec![]);
    let label_rect = texts(&output).into_iter().find(|(t, _)| t == label).map(|(_, r)| r)
        .unwrap_or_else(|| panic!("field label not rendered: {label}"));
    let row = egui::Rect::from_min_max(egui::pos2(0., label_rect.min.y - 18.), egui::pos2(VIEWPORT.x, label_rect.max.y + 18.));
    let field = ctx.interactive_rects_last_pass().into_iter()
        .filter(|r| row.contains(r.center()) && r.width() >= label_rect.width() * 2.)
        .max_by(|a, b| a.width().total_cmp(&b.width()))
        .unwrap_or_else(|| panic!("no text field on the row of {label}"));
    click_pos(app, ctx, field.center());
    frame(app, ctx, vec![egui::Event::Key { key: egui::Key::A, physical_key: None, pressed: true, repeat: false, modifiers: egui::Modifiers::CTRL }]);
    frame(app, ctx, vec![egui::Event::Text(value.to_string())]);
    frame(app, ctx, vec![]);
}

fn wait_snapshot(app: &mut desktop::Workbench, ctx: &egui::Context, secs: u64, predicate: impl Fn(&agentranch::core::service::AppSnapshot) -> bool) -> bool {
    let until = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < until {
        frame(app, ctx, vec![]);
        app.poll();
        if predicate(&app.snapshot()) && app.pending_count() == 0 { return true; }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// A minimal native `DroppedFile` so the import path can be set through the
/// product's own drop handler (path-only input), without typing a path.
#[derive(Debug)]
struct DropPath(PathBuf);
impl egui::DroppedFile for DropPath {
    fn path(&self) -> &Path { &self.0 }
    fn bytes(&self) -> Result<Vec<u8>, String> { std::fs::read(&self.0).map_err(|e| e.to_string()) }
}

fn manifest() -> Option<serde_json::Value> {
    let path = std::env::var_os("AGENTRANCH_GUI_AUTO_MANIFEST")?;
    Some(serde_json::from_slice(&std::fs::read(path).expect("manifest readable")).expect("manifest JSON"))
}

fn provision_through_wizard(app: &mut desktop::Workbench, ctx: &egui::Context) -> bool {
    for _ in 0..10 {
        if rendered(app, ctx).contains("确认与保存") { break; }
        if !click_label(app, ctx, "下一步") { return false; }
    }
    rendered(app, ctx).contains("确认与保存") && click_label(app, ctx, "自动准备并连接 Worker")
}

#[test]
#[ignore = "needs a live Linux worker + model; set AGENTRANCH_GUI_AUTO_MANIFEST"]
fn unattended_gui_reaches_admitted_deliverable() {
    let Some(m) = manifest() else { eprintln!("AGENTRANCH_GUI_AUTO_MANIFEST unset; skipping"); return; };
    let state_dir = PathBuf::from(m["state_dir"].as_str().expect("state_dir"));
    let package = PathBuf::from(m["package"].as_str().expect("package"));
    let evidence = PathBuf::from(m["evidence_dir"].as_str().expect("evidence_dir"));
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&evidence).unwrap();

    // The GUI persists plaintext connection settings and restores them on open;
    // writing that exact product file makes the wizard open already filled, the
    // same bytes the GUI's own save button would produce.
    let connection = serde_json::json!({
        "schema": 2,
        "model": {"base_url": m["model_base_url"], "api_key": m["model_token"], "model": m["model"]},
        "workers": [{"id":"worker-split","role":"split","host":m["host"],"username":m["root_user"],"password":m["root_password"]}],
    });
    std::fs::write(state_dir.join("connection-settings.json"), serde_json::to_vec_pretty(&connection).unwrap()).unwrap();

    let ctx = egui::Context::default();
    let mut app = desktop::Workbench::new_with_provisioner_and_factory(
        ServiceOptions { mode: Mode::Real, state_dir: state_dir.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        &ctx,
        Box::new(PinnedProvisioner {
            helper: package.join("tools/paramiko_provision.py"),
            interpreter: package.join("runtime/python/python.exe"),
            install_root: package.join("tools"),
        }),
        Arc::new(PinnedTransportFactory { helper: package.join("tools/paramiko_gateway.py"), interpreter: package.join("runtime/python/python.exe") }),
    ).unwrap();
    ctx.style_mut_of(egui::Theme::Light, |s| s.animation_time = 0.0);

    // With settings restored, the first-launch auto-open is suppressed (by
    // design); open the wizard the way a user does.
    let initial = rendered(&mut app, &ctx);
    assert!(!initial.contains("连接 Linux Worker"), "restored settings do not auto-open the modal");
    if !initial.contains("设置") {
        panic!("status bar must offer 设置 when not yet connected: {initial}");
    }
    assert!(click_label(&mut app, &ctx, "设置"), "open settings button reachable");
    let modal = rendered(&mut app, &ctx);
    assert!(modal.contains("连接 Linux Worker"), "settings modal opens");
    assert!(modal.contains("模型配置"), "opens on the model page");
    assert!(modal.contains(m["model"].as_str().unwrap()), "restored model name shows on the model page");

    // 1) Provision through the real wizard (worker deploy + remote preflight).
    assert!(provision_through_wizard(&mut app, &ctx), "provisioning button reachable");
    assert!(wait_snapshot(&mut app, &ctx, 900, |s| s.gateways.iter().any(|g| g.preflight_passed)),
        "real provisioning must pass preflight: {:?}", app.snapshot().gateways);

    // 2) Create the project: type the name into the project-name field, click the
    //    rail plus icon (painter-drawn, no text shape; read back by fixed id).
    focus_field_and_type(&mut app, &ctx, "项目名称", "GUI 自动回归");
    let plus = ctx.read_response(egui::Id::new("project-create-icon"))
        .unwrap_or_else(|| panic!("new-project icon must render"))
        .rect.center();
    click_pos(&mut app, &ctx, plus);
    assert!(wait_snapshot(&mut app, &ctx, 30, |s| !s.projects.is_empty()), "project created from the GUI");
    let project_id = app.snapshot().projects[0].id.clone();

    // 3) Import the design document via the product's own drop handler. The
    //    import path field only exists on the project's document page; re-assert
    //    the drop a few frames until the field holds the path, then import.
    let document = PathBuf::from(m["document"].as_str().expect("document"));
    for _ in 0..8 {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, VIEWPORT)),
            ..Default::default()
        };
        raw.dropped_files.push(Arc::new(DropPath(document.clone())));
        let mut out = ctx.run_ui(raw, |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        out.textures_delta.clear();
        if click_label(&mut app, &ctx, "导入设计文档") {
            // The button only enables once the path field is non-empty; a click
            // that lands while disabled is a no-op, so keep re-dropping.
        }
        if wait_snapshot(&mut app, &ctx, 2, |s| {
            s.projects.iter().find(|p| p.id == project_id).and_then(|p| p.document.as_ref()).is_some()
        }) {
            break;
        }
    }
    assert!(wait_snapshot(&mut app, &ctx, 20, |s| {
        s.projects.iter().find(|p| p.id == project_id).and_then(|p| p.document.as_ref()).is_some()
    }), "document imported");

    // 4) Confirm the uploaded version.
    assert!(click_label(&mut app, &ctx, "确认此上传版本"), "confirm button present");
    assert!(wait_snapshot(&mut app, &ctx, 30, |s| {
        s.projects.iter().find(|p| p.id == project_id).and_then(|p| p.document.as_ref()).is_some_and(|d| d.confirmed)
    }), "document confirmed");

    // 5) Submit the project: real model call + worker execution + admission.
    assert!(click_label(&mut app, &ctx, "提交项目"), "submit button present after confirm + preflight");
    assert!(wait_snapshot(&mut app, &ctx, 420, |s| {
        s.runs.iter().any(|v| v.run.template == "project-work-v1"
            && matches!(v.run.status.as_str(), "done" | "failed" | "unknown" | "cancelled"))
    }), "project-work run reaches a terminal state");

    // 6) Verify from the controller's own snapshot/ledger, not the screen.
    let snapshot = app.snapshot();
    let run = snapshot.runs.iter()
        .find(|v| v.run.template == "project-work-v1" && v.run.detail["project_work"]["project_id"] == project_id.as_str())
        .expect("the submitted project has its run");
    let report = serde_json::json!({
        "schema": "gui-unattended-regression/1",
        "package_source_sha256": m["package_source_sha256"],
        "project_id": project_id, "run_id": run.run.id, "status": run.run.status,
        "owner_admission": run.run.detail["owner_admission"],
        "has_exit_proof": run.run.detail["exit_proof"].is_object(),
        "artifact_dir": run.run.detail["artifact_dir"], "model": m["model"],
    });
    std::fs::write(evidence.join("gui-run.json"), serde_json::to_vec_pretty(&report).unwrap()).unwrap();

    assert_eq!(run.run.status, "done", "GUI submission reaches admitted done: {report}");
    assert_eq!(run.run.detail["owner_admission"], "admitted", "owner evidence admitted: {report}");
    assert!(run.run.detail["exit_proof"].is_object(), "exit proof present: {report}");
    let artifact_dir = run.run.detail["artifact_dir"].as_str().expect("artifact materialized to disk");
    assert!(Path::new(artifact_dir).join("index.html").is_file(), "deliverable index.html exists on disk");
    // The workbench owns the service; dropping it at end of scope stops it.
    drop(app);
}
