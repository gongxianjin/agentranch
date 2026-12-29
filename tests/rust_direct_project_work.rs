#[cfg(feature = "gui")]
#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::{
    config::Mode,
    core::{
        owner_producer::{CleanupFacts, LaunchFacts, OwnedProcessPort, OwnerLaunchPlan, StreamReadOutcome, TerminalFacts, produce_owner_evidence},
        project_work::ConfirmedDocument,
        projects::Projects,
        protocol::{Envelope, PROTOCOL, canonical},
        service::{GatewayTransportFactory, ProvisionRequest, ServiceHandle, ServiceOptions, UiCommand},
        ssh_gateway::{SshGatewayConfig, TransportOutput, WorkerTransport},
        store::ExitProof,
        worker_owner::{OwnerEvidenceReference, OwnerVerification, owner_binding_sha256, owner_bundle_sha256, owner_report_sha256},
    },
};
use anyhow::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::{Path, PathBuf}, sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering}}, time::{Duration, Instant}};

// Draining the results channel is destructive, so replies are pooled on the
// test thread: one request's wait must never swallow another request's receipt
// (B5 placement receipts `dispatched`/`queued` precede the terminal result on
// the same request id, and other requests' receipts interleave).
thread_local! {
    static RECEIPTS: std::cell::RefCell<Vec<agentranch::core::service::CommandResult>> = std::cell::RefCell::new(Vec::new());
}
fn pool_receipts(service: &mut ServiceHandle) {
    RECEIPTS.with(|cell| cell.borrow_mut().extend(service.drain_results()));
}
fn take_receipt(request: u64, terminal_only: bool) -> Option<agentranch::core::service::CommandResult> {
    RECEIPTS.with(|cell| {
        let mut receipts = cell.borrow_mut();
        let position = receipts.iter().position(|reply| reply.request_id == request && {
            reply.result.as_ref().map_or(true, |value| {
                !terminal_only || !matches!(value["status"].as_str().unwrap_or(""), "dispatched" | "queued")
            })
        })?;
        Some(receipts.remove(position))
    })
}

/// Terminal reply for the request: skips past the B5 placement receipts
/// (`dispatched`/`queued`) until the terminal result or an immediate error.
fn wait_for(service: &mut ServiceHandle, request: u64) -> agentranch::core::service::CommandResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pool_receipts(service);
        if let Some(result) = take_receipt(request, true) {
            return result;
        }
        assert!(Instant::now() < deadline, "service request timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The placement receipt itself (`dispatched` or `queued`), before any terminal
/// result — the B5 two-phase submission contract.
fn wait_for_placement(service: &mut ServiceHandle, request: u64) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pool_receipts(service);
        if let Some(result) = take_receipt(request, false) {
            return result.result.expect("placement receipt must succeed");
        }
        assert!(Instant::now() < deadline, "placement receipt timed out for request {request}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_snapshot_run(service: &mut ServiceHandle, run_id: &str) -> Arc<agentranch::core::service::AppSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = service.snapshot();
        if snapshot.runs.iter().any(|view| view.run.id == run_id) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "service snapshot did not publish run {run_id}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_run_status(service: &mut ServiceHandle, run_id: &str, status: &str) -> Arc<agentranch::core::service::AppSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = service.snapshot();
        if snapshot.runs.iter().any(|view| view.run.id == run_id && view.run.status == status) { return snapshot; }
        assert!(Instant::now() < deadline, "service snapshot did not publish run {run_id} as {status}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A snapshot in which the project-work run has reached terminal `status` AND
/// has been linked to its project (`detail.project_work.project_id` set): the
/// dispatch publishes the row before the annotate pass fills status and the
/// project linkage, and every paint that matches runs to projects needs both,
/// not just the row.
fn wait_for_scoped_run(service: &mut ServiceHandle, run_id: &str, status: &str) -> Arc<agentranch::core::service::AppSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pool_receipts(service);
        let snapshot = service.snapshot();
        if snapshot.runs.iter().any(|view| view.run.id == run_id && view.run.status == status && view.run.detail["project_work"]["project_id"].is_string()) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "service snapshot did not publish run {run_id} as {status} linked to a project");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A snapshot whose run row has reached terminal `status` AND carries the
/// post-run annotations (`artifact_dir`/`artifact_files`) published by the
/// asynchronous annotate pass one loop tail after the completion receipt.
/// Tests that paint from the snapshot must wait for both, not just the receipt.
fn wait_for_admitted_snapshot(service: &mut ServiceHandle, run_id: &str, status: &str, want_artifacts: bool) -> Arc<agentranch::core::service::AppSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        pool_receipts(service);
        let snapshot = service.snapshot();
        if let Some(view) = snapshot.runs.iter().find(|view| view.run.id == run_id && view.run.status == status) {
            let annotated = !want_artifacts || (
                view.run.detail["artifact_dir"].is_string()
                && view.run.detail["artifact_files"].as_array().is_some_and(|files| !files.is_empty())
            );
            if annotated { return snapshot; }
        }
        assert!(Instant::now() < deadline, "service snapshot did not publish annotated run {run_id} as {status}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Submits the project and waits until the ledger has published the run as
/// `unknown`, i.e. the state in which a novice is told to release the slot.
fn submit_until_unknown(mut service: &mut ServiceHandle, project_id: &str) -> String {
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: project_id.into() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    assert_eq!(result["status"], "unknown");
    let run_id = result["run_id"].as_str().unwrap().to_string();
    wait_for_run_status(service, &run_id, "unknown");
    run_id
}

/// Sends the abandon the project page sends and returns the receipt. The
/// workbench reopens that project's submit barrier from
/// `detail.project_work.project_id` in this receipt, so the contract is pinned
/// here rather than assumed.
fn abandon_unknown_run(mut service: &mut ServiceHandle, run_id: &str) -> serde_json::Value {
    let request = service.try_submit(UiCommand::RunAbandon {
        run_id: run_id.into(), reason: "用户在项目页放弃占用名额的任务".into(), force: true, query_message_id: None,
    }).unwrap();
    let run = wait_for(&mut service, request).result.unwrap();
    assert_eq!(run["status"], "abandoned");
    assert!(run["detail"]["project_work"]["project_id"].is_string(), "an abandon receipt must name the project it releases: {run}");
    run
}

fn create_project(projects: &mut Projects) -> String {
    projects.command(UiCommand::ProjectCreate { name: "direct project work".into() })
        .unwrap()["id"].as_str().unwrap().into()
}

fn import_and_confirm(projects: &mut Projects, id: &str, text: &str) -> ConfirmedDocument {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("design.md");
    std::fs::write(&path, text).unwrap();
    projects.command(UiCommand::ProjectImport { project_id: id.into(), path }).unwrap();
    let document = projects.snapshots().into_iter().find(|project| project.id == id).unwrap().document.unwrap();
    projects.command(UiCommand::ProjectConfirm { project_id: id.into(), version: document.version, sha256: document.sha256.clone() }).unwrap();
    projects.confirmed_document(id).unwrap()
}

#[test]
fn confirmed_document_accessor_returns_immutable_verified_identity() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(root.path()).unwrap();
    let id = create_project(&mut projects);
    let text = "# Confirmed\nStored document only.\n";
    let document = import_and_confirm(&mut projects, &id, text);
    assert_eq!(document.version, 1);
    assert_eq!(document.text, text);
    assert_eq!(document.sha256, hex::encode(Sha256::digest(text.as_bytes())));

}

#[test]
fn file_plan_is_generated_validated_and_editable_before_submit() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(root.path()).unwrap();
    let id = create_project(&mut projects);
    // The document table names a file plus extra words in one cell: §6.1 keeps
    // the raw cell so the page can mark it and the user must correct it.
    import_and_confirm(&mut projects, &id,
        "# 站点\n\n| 文件 | 职责 |\n| --- | --- |\n| js/app.js three.js | 逻辑 |\n");
    let plan = projects.snapshots().into_iter().find(|project| project.id == id).unwrap().plan;
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].path, "js/app.js three.js");
    assert!(agentranch::core::direct_work::validate_plan(&plan).is_err());

    projects.command(UiCommand::ProjectPlanSet {
        project_id: id.clone(),
        paths: vec!["index.html".into(), "js/app.js".into()],
    }).unwrap();
    let plan = projects.snapshots().into_iter().find(|project| project.id == id).unwrap().plan;
    assert_eq!(plan.iter().map(|step| step.path.as_str()).collect::<Vec<_>>(), ["index.html", "js/app.js"]);
    assert!(agentranch::core::direct_work::validate_plan(&plan).is_ok());

    let duplicate = projects.command(UiCommand::ProjectPlanSet {
        project_id: id.clone(), paths: vec!["index.html".into(), "INDEX.HTML".into()],
    });
    assert!(duplicate.is_err(), "duplicate paths must be rejected: {duplicate:?}");
    let unsafe_path = projects.command(UiCommand::ProjectPlanSet {
        project_id: id, paths: vec!["../evil.js".into()],
    });
    assert!(unsafe_path.is_err(), "unsafe paths must be rejected: {unsafe_path:?}");
}

#[test]
fn project_work_submit_without_current_activation_is_blocked_before_store_admission() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let _ = import_and_confirm(&mut projects, &id, "# Confirmed\nNo activation yet.\n");
    drop(projects);

    let mut service = ServiceHandle::spawn(ServiceOptions {
        mode: Mode::Real,
        state_dir: state,
        worker_exe: "unused.exe".into(),
        gateway_key: None,
        gateway_model_token: None, remote_sessions: None,
    }, Arc::new(|| {})).unwrap();
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap_err();
    assert_eq!(result.code, "project_work_blocked");
    assert!(result.next_step.contains("Worker") || result.message.contains("Worker"));
    assert!(service.snapshot().runs.is_empty(), "blocked novice submit must not create a Store run");
    service.stop();
}

#[test]
fn config_only_gateway_cannot_grant_the_direct_submit_gate() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let _ = import_and_confirm(&mut projects, &id, "# Confirmed\nConfig-only is insufficient.\n");
    drop(projects);

    let mut service = ServiceHandle::spawn(ServiceOptions {
        mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: Some(b"x".to_vec()), gateway_model_token: Some(b"token".to_vec()), remote_sessions: None,
    }, Arc::new(|| {})).unwrap();
    let configure = service.try_submit(UiCommand::GatewayConfigure { config_path: gateway_config(root.path()) }).unwrap();
    assert!(wait_for(&mut service, configure).result.is_ok());
    assert!(service.snapshot().gateways.iter().all(|gateway| !gateway.preflight_passed), "config-only must not project Task3 activation");
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap_err();
    assert_eq!(result.code, "project_work_blocked");
    assert!(result.message.contains("自动准备"));
    assert!(service.snapshot().runs.is_empty(), "config-only submit must create no Store run or assignment");
    service.stop();
}

#[test]
fn project_work_payload_type_has_no_novice_worker_or_path_arguments() {
    let command = UiCommand::ProjectWorkSubmit { project_id: "project-id".into() };
    let debug = format!("{command:?}");
    assert!(debug.contains("ProjectWorkSubmit"));
    assert!(!debug.contains("worker_id"));
    assert!(!debug.contains("doc_path"));
    assert!(!debug.contains("gateway_path"));
}

#[test]
fn unconfirmed_document_is_blocked_before_store_admission() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let path = root.path().join("draft.md");
    std::fs::write(&path, "# Draft\nConfirmation required.\n").unwrap();
    projects.command(UiCommand::ProjectImport { project_id: id.clone(), path }).unwrap();
    drop(projects);

    let captured = Arc::new(Mutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured, calls: calls.clone(), outcome: FixtureOutcome::Done });
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: bundle(root.path()) }), factory, Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap_err();
    assert_eq!(result.code, "project_work_blocked");
    assert!(result.message.contains("confirmed document required"), "unconfirmed document must be explicit: {result:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "unconfirmed document must not reach transport");
    assert!(service.snapshot().runs.is_empty(), "unconfirmed document must create no Store run or assignment");
    service.stop();
}

fn request() -> ProvisionRequest {
    ProvisionRequest { host: "192.0.2.10".into(), root_user: "root".into(), root_password: b"root-secret".to_vec(), model_base_url: "https://model.example".into(), model_token: b"model-token".to_vec(), model: "fixture-model".into() }
}

fn gateway_config(root: &Path) -> PathBuf {
    let key = root.join("config-only.key");
    std::fs::write(&key, "07".repeat(32)).unwrap();
    let controller = root.join("config-only-controller.json");
    write_json(&controller, &json!({
        "schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":"config-only-fixture","state_dir":root.join("config-only-state"),
        "nodes":[{"id":"worker-c","address":"192.0.2.11:22","key_file":key,"slots":1,"templates":["sum-v1","project-work-v1"],"admitted":true,"healthy":false,"draining":false}]
    }));
    let gateway = root.join("config-only-gateway.json");
    write_json(&gateway, &json!({
        "schema":"native-ssh-gateway/1","deployment":"config-only-fixture","worker_id":"worker-c","host":"192.0.2.11","port":22,"user":"operator","known_hosts":root.join("known_hosts"),"identity_file":root.join("ordinary-user-rsa"),"controller_config":controller,"key_file":key,"state_dir":root.join("config-only-gateway-state"),"remote_worker":"/opt/aw/aw-cli","remote_config":"/etc/aw/worker.json","artifact_sha256":sha(b"worker"),"artifact_bytes":6,"timeout_secs":30
    }));
    std::fs::write(root.join("known_hosts"), b"fixture-host-key\n").unwrap();
    gateway
}

fn sha(bytes: &[u8]) -> String { hex::encode(Sha256::digest(bytes)) }

fn write_json(path: &Path, value: &Value) { std::fs::write(path, serde_json::to_vec(value).unwrap()).unwrap(); }

struct FixtureProvisioner { bundle: PathBuf }
impl agentranch::core::provision::Provisioner for FixtureProvisioner {
    fn provision(&self, _: &ProvisionRequest) -> Result<agentranch::core::provision::ProvisionResult, agentranch::core::provision::ProvisionFailure> { panic!("context required") }
    fn prerequisites_root(&self) -> Result<PathBuf, agentranch::core::provision::ProvisionFailure> { Ok(self.bundle.clone()) }
    fn provision_with_context(&self, request: &ProvisionRequest, context: &agentranch::core::provision::ProvisioningContext) -> Result<agentranch::core::provision::ProvisionResult, agentranch::core::provision::ProvisionFailure> {
        let output = context.output_dir();
        std::fs::create_dir_all(output).unwrap();
        std::fs::write(output.join("protocol.key"), format!("{}\n", "07".repeat(32))).unwrap();
        write_json(&output.join("controller.json"), &json!({
            "schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":"direct-project-fixture",
            "state_dir":output.join("controller-state"),"nodes":[{"id":"worker-b","address":"192.0.2.10:22","key_file":output.join("protocol.key"),"slots":1,"templates":["sum-v1","control-v1","project-work-v1"],"admitted":true,"healthy":false,"draining":false}]
        }));
        write_json(&output.join("gateway.json"), &json!({
            "schema":"native-ssh-gateway/1","deployment":"direct-project-fixture","worker_id":"worker-b","host":"192.0.2.10","port":22,"user":"operator","known_hosts":self.bundle.join("known_hosts"),"identity_file":output.join("ordinary-user-rsa"),"controller_config":output.join("controller.json"),"key_file":output.join("protocol.key"),"state_dir":output.join("gateway-state"),"remote_worker":"/home/operator/cross-runtime-direct-project/aw-cli","remote_config":"/home/operator/cross-runtime-direct-project/worker.json","artifact_sha256":sha(b"worker"),"artifact_bytes":6,"timeout_secs":720,"launch_mode":"delegated-user-service","expected_worker_timeout_secs":690,"remote_library_path":"/home/operator/cross-runtime-direct-project/lib","remote_library_sha256":sha(b"loader"),"remote_library_bytes":6
        }));
        write_json(&output.join("worker.json"), &json!({"schema":"native-worker-config/1","deployment":"direct-project-fixture","worker_id":"worker-b","key_file":"protocol.key","cgroup_root":"/sys/fs/cgroup/user.slice/user-1007.slice/user@1007.service","cgroup_root_mode":"current-unit","artifact_sha256":sha(b"worker"),"timeout_secs":690}));
        write_json(&output.join("model-endpoint.json"), &json!({"schema":"model-endpoint/1","base_url":"https://model.example","model":"fixture-model","certificate_pem":"-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n","timeout_secs":660}));
        let value = json!({"schema":"worker-provision/1","status":"PASS_WORKER_PROVISION","preflight":true,"gateway_path":output.join("gateway.json"),"host":request.host,"worker_id":"worker-b","artifact_sha256":sha(b"worker"),"artifact_bytes":6,"attempt_id":context.attempt_id()});
        let raw = serde_json::to_vec(&value).unwrap();
        let key = b"synthetic-private-key";
        let mut frame = b"AW-WORKER-PROVISION-RESULT/1\n".to_vec();
        frame.extend_from_slice(&(raw.len() as u32).to_be_bytes()); frame.extend_from_slice(&raw);
        frame.extend_from_slice(&(key.len() as u32).to_be_bytes()); frame.extend_from_slice(key);
        agentranch::core::provision::decode_result_frame_in_dir_with_attempt(&frame, &request.root_password, &request.model_token, context).map_err(|_| agentranch::core::provision::ProvisionFailure::new("fixture_invalid"))
    }
}

fn bundle(root: &Path) -> PathBuf {
    let bundle = root.join("bundle"); std::fs::create_dir(&bundle).unwrap();
    for (name, content) in [("aw-cli", b"worker".as_slice()), ("libsqlite3.so.0", b"loader".as_slice()), ("known_hosts", b"fixture-host-key\n".as_slice()), ("model.pem", b"-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n".as_slice())] { std::fs::write(bundle.join(name), content).unwrap(); }
    write_json(&bundle.join("assets.json"), &json!({"schema":"worker-provision-assets/1","version":env!("CARGO_PKG_VERSION"),"worker":{"path":"aw-cli","bytes":6,"sha256":sha(b"worker")},"loader":{"path":"libsqlite3.so.0","bytes":6,"sha256":sha(b"loader")}}));
    write_json(&bundle.join("provisioning-prerequisites.json"), &json!({"schema":"worker-provision-prerequisites/1","asset_manifest":"assets.json","asset_version":env!("CARGO_PKG_VERSION"),"known_hosts":"known_hosts","tls_certificate":"model.pem"}));
    bundle
}

struct Port(Option<Value>);
impl OwnedProcessPort for Port {
    fn owner_identity(&self) -> Result<agentranch::core::worker_owner::OwnerProcessIdentity> { Ok(agentranch::core::worker_owner::OwnerProcessIdentity { pid: 100, start_ticks: 1000 }) }
    fn launch(&mut self, _: &OwnerLaunchPlan) -> Result<LaunchFacts> { Ok(LaunchFacts { child_pid: 200, child_start_ticks: 2000, pgid: 200 }) }
    fn wait_terminal(&mut self) -> Result<TerminalFacts> { let stream = StreamReadOutcome { prefix: vec![], total_read_bytes: 0, eof: true, error: None }; Ok(TerminalFacts { wait_completed: true, wait_method: "child_wait".into(), raw_wait_status: if self.0.is_some() { 2 << 8 } else { 0 }, stdout: if let Some(error) = &self.0 {
        let prefix = serde_json::to_vec(error)?;
        StreamReadOutcome { total_read_bytes: prefix.len() as u64, prefix, eof: true, error: None }
    } else { stream.clone() }, stderr: stream, cleanup: CleanupFacts { proc_scan_complete: true, process_group_scan_complete: true, cgroup_scan_complete: true, process_group_members: 0, cgroup_members: 0, error: None } }) }
}

#[derive(Clone, Copy)]
enum FixtureOutcome { Done, Eof, FailOnce, FailTwice, FailHttp, FailLengthTwice, DisconnectSecond }

struct TerminalTransport { captured: Arc<Mutex<Option<Value>>>, calls: Arc<AtomicUsize>, outcome: FixtureOutcome }
impl WorkerTransport for TerminalTransport {
    fn exchange(&mut self, request: &[u8], _: u64) -> Result<TransportOutput> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let start: Envelope = serde_json::from_slice(request.strip_suffix(b"\n").unwrap()).unwrap();
        let work = start.payload["project_work"].clone();
        *self.captured.lock().unwrap() = Some(work.clone());
        if matches!(self.outcome, FixtureOutcome::Eof) || (matches!(self.outcome, FixtureOutcome::DisconnectSecond) && call == 1) {
            return Ok(TransportOutput { stdout: vec![], stderr: vec![], exit_code: Some(0), failure: None });
        }
        let identity = start.execution_identity().unwrap();
        let session = format!("native-{}", start.message_id);
        let mut expected_identity = identity.clone(); expected_identity.session = Some(session.clone());
        let plan = OwnerLaunchPlan { execution: expected_identity.clone(), node_id: "worker-b".into(), instance_id: "123e4567-e89b-42d3-a456-426614174000".into(), boot_id: "123e4567-e89b-12d3-a456-426614174001".into(), request_bytes: canonical(&start.payload).unwrap() };
        let failure = match self.outcome {
            FixtureOutcome::FailOnce if call == 0 => Some(json!({"schema":"native-project-failure/1","template":"project-work-v1","code":"model_stream","detail":"model stream idle timeout after 120s"})),
            FixtureOutcome::FailTwice if call < 2 => Some(json!({"schema":"native-project-failure/1","template":"project-work-v1","code":"model_stream","detail":"model stream idle timeout after 120s"})),
            FixtureOutcome::FailHttp => Some(json!({"schema":"native-project-failure/1","template":"project-work-v1","code":"model_http","detail":"model HTTP status 401"})),
            FixtureOutcome::FailLengthTwice if call < 2 => Some(json!({"schema":"native-project-failure/1","template":"project-work-v1","code":"model_length","detail":"model SSE did not finish normally (finish_reason=length)"})),
            _ => None,
        };
        let production = produce_owner_evidence(&mut Port(failure.clone()), &plan).unwrap();
        let artifact = b"fixture artifact";
        // P3 single-file steps: the fixture must answer with the step's planned
        // target path, exactly one file, or admission fails by design.
        let path = work["target_path"].as_str().map(str::to_owned).unwrap_or_else(|| "index.html".into());
        let report = json!({"project_result":{"schema":"project-result/1","project_id":work["project_id"],"action_id":work["action_id"],"stage":"develop","document_version":work["document"]["version"],"document_sha256":work["document"]["sha256"]},"artifact":{"schema":"project-artifact-package/1","project_id":work["project_id"],"action_id":work["action_id"],"document_version":work["document"]["version"],"document_sha256":work["document"]["sha256"],"files":[{"path":path,"size":artifact.len(),"sha256":sha(artifact),"content_hex":hex::encode(artifact)}]}});
        let passed = failure.is_none();
        let report = failure.unwrap_or(report);
        let verification = OwnerVerification { passed, state: if passed { "verified" } else { "failed" }.into(), details: json!({"meaning":"LOCAL synthetic fixture only; not real SSH/model"}) };
        let reference = OwnerEvidenceReference { schema: "owner-evidence-reference/1".into(), binding_sha256: owner_binding_sha256(&production.binding).unwrap(), bundle_sha256: owner_bundle_sha256(&production.bundle).unwrap(), record_sha256: production.bundle.record_sha256.clone(), report_sha256: owner_report_sha256(&expected_identity, &report, &verification).unwrap() };
        let launch = signed_event(&start, json!({"schema":"owner-evidence-launch/1","phase":"launch","session":session,"binding":production.binding}));
        let proof = ExitProof { run_id: start.run_id.clone(), attempt: start.attempt, epoch: start.epoch.clone(), session: Some(session.clone()), empty: true, observer_alive: true, not_started: false, owner_evidence: Some(reference.clone()) };
        let terminal = signed_event(&start, json!({"schema":"owner-evidence-report/1","phase":"terminal","session":session,"report":report,"verification":verification,"owner_evidence":{"reference":reference,"bundle_json":String::from_utf8(production.bundle_bytes().to_vec()).unwrap()},"exit_proof":proof}));
        let mut stdout = serde_json::to_vec(&launch).unwrap(); stdout.push(b'\n'); stdout.extend(serde_json::to_vec(&terminal).unwrap()); stdout.push(b'\n');
        Ok(TransportOutput { stdout, stderr: vec![], exit_code: Some(0), failure: None })
    }
}

fn signed_event(start: &Envelope, payload: Value) -> Envelope {
    let mut event = Envelope { schema: PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(), deployment: start.deployment.clone(), from: "worker-b".into(), to: "A".into(), run_id: start.run_id.clone(), attempt: start.attempt, epoch: start.epoch.clone(), kind: "report".into(), sent_at: start.expires_at, expires_at: start.expires_at.saturating_add(300), payload, mac: String::new() };
    event.sign(&[7; 32]).unwrap(); event
}

// Only the external transport is synthetic; Manager, Store, Service and UI stay real.
struct StreamingFactory { release: Arc<AtomicBool>, finish_release: Option<Arc<AtomicBool>>, fail: bool }
struct StreamingTransport { release: Arc<AtomicBool>, finish_release: Option<Arc<AtomicBool>>, fail: bool }
impl WorkerTransport for StreamingTransport {
    fn exchange(&mut self, _: &[u8], _: u64) -> Result<TransportOutput> { anyhow::bail!("streaming path required") }
    fn exchange_stream(&mut self, request: &[u8], timeout: u64, emit: &mut dyn FnMut(agentranch::core::live_output::LiveOutput)) -> Result<TransportOutput> {
        use agentranch::core::live_output::LiveOutput;
        emit(LiveOutput::Connected);
        emit(LiveOutput::Delta("首段 <html>".into()));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !self.release.load(Ordering::Acquire) {
            anyhow::ensure!(Instant::now() < deadline, "fixture release timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
        if self.fail { anyhow::bail!("synthetic stream disconnect"); }
        emit(LiveOutput::Delta("第二段</html>".into()));
        emit(LiveOutput::ModelFinished);
        if let Some(release) = &self.finish_release {
            while !release.load(Ordering::Acquire) {
                anyhow::ensure!(Instant::now() < deadline, "fixture final release timed out");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        TerminalTransport { captured: Arc::new(Mutex::new(None)), calls: Arc::new(AtomicUsize::new(0)), outcome: FixtureOutcome::Done }.exchange(request, timeout)
    }
}
impl GatewayTransportFactory for StreamingFactory {
    fn sum_transport(&self, _: SshGatewayConfig, _: agentranch::core::session_credentials::CredentialLease, _: Arc<AtomicBool>) -> Result<Box<dyn WorkerTransport>> { anyhow::bail!("sum transport not used") }
    fn project_transport(&self, _: SshGatewayConfig, _: agentranch::core::session_credentials::CredentialLease, _: Arc<AtomicBool>) -> Result<Box<dyn WorkerTransport>> {
        Ok(Box::new(StreamingTransport { release: self.release.clone(), finish_release: self.finish_release.clone(), fail: self.fail }))
    }
}
fn streaming_service(root: &Path, release: Arc<AtomicBool>, fail: bool) -> (ServiceHandle, String) {
    streaming_service_with_final_barrier(root, release, None, fail)
}
fn streaming_service_with_final_barrier(root: &Path, release: Arc<AtomicBool>, finish_release: Option<Arc<AtomicBool>>, fail: bool) -> (ServiceHandle, String) {
    let state = root.join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Design\nSynthetic local stream only.\n");
    drop(projects);
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: bundle(root) }), Arc::new(StreamingFactory { release, finish_release, fail }), Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    let activated = wait_for(&mut service, activate).result;
    assert!(activated.is_ok(), "provision activation failed: {activated:?}");
    // Provision receipt precedes loop-tail project projection; wait for the
    // actual view instead of assuming the receipt publishes project cards.
    let deadline=Instant::now()+Duration::from_secs(3);
    while !service.snapshot().projects.iter().any(|project| project.id==id) {
        assert!(Instant::now()<deadline,"fixture project projection not published");
        std::thread::yield_now();
    }
    (service, id)
}
#[test]
fn service_live_text_arrives_while_transport_is_blocked_without_final_result_or_admission() {
    use agentranch::core::live_output::LiveOutput;
    for fail in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let (mut service, id) = streaming_service(root.path(), release.clone(), fail);
        let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut events = Vec::new();
        while !events.iter().any(|event: &agentranch::core::service::LiveOutputEvent| matches!(event.output, LiveOutput::Delta(_))) {
            events.extend(service.drain_live_output());
            assert!(Instant::now() < deadline, "first delta must precede transport return");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(events.iter().all(|event| event.request_id == request && event.project_id == id));
        assert!(events.iter().any(|event| event.output == LiveOutput::Delta("首段 <html>".into())));
        // The B5 placement receipt (`dispatched`) is a queue confirmation, not a
        // final result; no terminal receipt may arrive before the release.
        assert!(!service.drain_results().iter().any(|r| matches!(&r.result, Ok(value) if value["status"]!="dispatched" && value["status"]!="queued")), "no final receipt before release");
        assert!(!service.snapshot().runs.iter().any(|view| view.run.status == "done"));
        release.store(true, Ordering::Release);
        let result = wait_for(&mut service, request).result.unwrap();
        let remaining = service.drain_live_output();
        if fail {
            assert_eq!(result["status"], "unknown");
            assert_eq!(result["slot_reserved"], true);
            assert!(remaining.iter().any(|event| matches!(event.output, LiveOutput::Error(_))));
        } else {
            assert_eq!(result["status"], "done");
            assert_eq!(result["slot_reserved"], false);
            assert!(remaining.iter().any(|event| event.output == LiveOutput::ModelFinished));
            assert_eq!(std::fs::read(Path::new(result["artifact_dir"].as_str().unwrap()).join("index.html")).unwrap(), b"fixture artifact");
        }
        service.stop();
    }
}

#[test]
fn collected_receipt_includes_all_preceding_live_text_in_one_ui_poll() {
    let root=tempfile::tempdir().unwrap();
    let (mut service,id)=streaming_service(root.path(),Arc::new(AtomicBool::new(true)),false);
    let request=service.try_submit(UiCommand::ProjectWorkSubmit {project_id:id}).unwrap();
    let deadline=Instant::now()+Duration::from_secs(3);
    let mut body=String::new();
    loop {
        let (events,results)=service.drain_updates();
        for event in events {if let agentranch::core::live_output::LiveOutput::Delta(text)=event.output {body.push_str(&text);}}
        // B5: the placement receipt (`dispatched`) lands long before the body;
        // the loop must keep draining until the terminal result for the request.
        if results.iter().any(|r| r.request_id==request && !matches!(&r.result, Ok(value) if value["status"]=="dispatched"||value["status"]=="queued")) {break;}
        assert!(Instant::now()<deadline); std::thread::yield_now();
    }
    assert_eq!(body,"首段 <html>第二段</html>","finalization must not discard text emitted between the live and receipt channel drains");
    service.stop();
}
#[cfg(feature = "gui")]
fn paint_text(app: &mut desktop::Workbench, ctx: &eframe::egui::Context) -> String {
    use eframe::egui;
    // 6000 而不是 2600：折叠展开后 SSE 卡片位置靠下，页面矮了下半段
    // （正文滚动区、错误行）会被 ScrollArea 剔除而不产生文本。
    let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 6000.))), ..Default::default() }, |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    fn collect(shape: &egui::epaint::Shape, text: &mut String) {
        match shape {
            egui::epaint::Shape::Text(shape) => {text.push_str(&shape.galley.job.text);text.push('\n');},
            egui::epaint::Shape::Vec(shapes) => for shape in shapes {collect(shape,text)},
            _ => {},
        }
    }
    let mut text = String::new();
    for shape in output.shapes {collect(&shape.shape, &mut text);}
    text
}
/// 模拟用户点击整页（Workbench）里的文字标签；折叠 IA 下输出区收进
/// 「运行详情」，终态后默认收起，需点击展开才能读到 SSE 卡片。
#[cfg(feature = "gui")]
fn click_text(app: &mut desktop::Workbench, ctx: &eframe::egui::Context, label: &str) {
    use eframe::egui;
    // animation_time = 0：测试帧 input.time 不前进，折叠展开动画停在
    // openness 0 会把折叠体整段剔除；置 0 直接呈现动画结束后的状态。
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let raw = |events: Vec<egui::Event>| egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 6000.))), events, ..Default::default() };
    let mut output = ctx.run_ui(raw(vec![]), |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    if shapes_contain(&output, "模型实时输出（SSE）") { return; } // 已展开，避免点回收起
    let position = output.shapes.iter().find_map(|shape| label_center(&shape.shape, label))
        .unwrap_or_else(|| panic!("label did not render: {label}"));
    for pressed in [true, false] {
        let mut output = ctx.run_ui(raw(vec![
            egui::Event::PointerMoved(position),
            egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            },
        ]), |ui| {
            egui::CentralPanel::default().show(ui, |ui| app.show(ui));
        });
        output.textures_delta.clear();
    }
}
/// 点击翻页向导底部导航条里的页签（不带 click_text 的「SSE 已展开」守卫——
/// 页签点击不能因 SSE 可见而跳过）。
#[cfg(feature = "gui")]
fn click_wizard_tab(app: &mut desktop::Workbench, ctx: &eframe::egui::Context, label: &str) {
    use eframe::egui;
    let raw = |events: Vec<egui::Event>| egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 6000.))), events, ..Default::default() };
    let mut output = ctx.run_ui(raw(vec![]), |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    let position = output.shapes.iter().find_map(|shape| label_center(&shape.shape, label))
        .unwrap_or_else(|| panic!("wizard tab did not render: {label}"));
    // 单帧指针热身（防御性；点击失效的主因是连接设置弹窗遮挡层，见
    // dismiss_first_launch_settings——2026-12-29 探针实证 hit_layer 命中该层）。
    let mut output = ctx.run_ui(raw(vec![egui::Event::PointerMoved(position)]), |ui| {
        egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    output.textures_delta.clear();
    for pressed in [true, false] {
        let mut output = ctx.run_ui(raw(vec![
            egui::Event::PointerMoved(position),
            egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            },
        ]), |ui| {
            egui::CentralPanel::default().show(ui, |ui| app.show(ui));
        });
        output.textures_delta.clear();
    }
}
/// 真实模式 + 空 model base_url 时启动自动打开连接设置弹窗；其遮挡层
/// （Foreground "connection-settings"）会吞掉后续所有指针点击（2026-12-29
/// 探针实证：layer_id_at 命中该层、页签 hovered=false）。点击类测试前必须
/// 先关掉——workbench 套件同款前置处理。
#[cfg(feature = "gui")]
fn dismiss_first_launch_settings(app: &mut desktop::Workbench, ctx: &eframe::egui::Context) {
    use eframe::egui;
    if !app.onboarding_form_open_for_test() { return; }
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    let raw = |events: Vec<egui::Event>| egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 6000.))), events, ..Default::default() };
    let mut render = |app: &mut desktop::Workbench, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(raw(events), |ui| { egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
        output
    };
    for _ in 0..3 { render(app, vec![]); } // Modal 首帧只注册不绘制，先暖帧再点
    let output = render(app, vec![]);
    let position = output.shapes.iter().find_map(|shape| label_center(&shape.shape, "关闭设置"))
        .unwrap_or_else(|| panic!("settings modal close button did not render"));
    render(app, vec![egui::Event::PointerMoved(position)]);
    render(app, vec![egui::Event::PointerButton { pos: position, button: egui::PointerButton::Primary, pressed: true, modifiers: Default::default() }]);
    render(app, vec![egui::Event::PointerButton { pos: position, button: egui::PointerButton::Primary, pressed: false, modifiers: Default::default() }]);
    for _ in 0..3 { render(app, vec![]); }
    assert!(!app.onboarding_form_open_for_test(), "settings modal refused to close");
}
/// Workbench 整帧文本 + hover 指定列表行（列表行单行化后，任务状态摘要在
/// hover tooltip；两帧定位 + 悬停，关掉 tooltip 两道时间门）。
#[cfg(feature = "gui")]
fn paint_text_hovering_row(app: &mut desktop::Workbench, ctx: &eframe::egui::Context, row_text: &str) -> String {
    use eframe::egui;
    ctx.all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    let paint = |app: &mut desktop::Workbench, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., 6000.))),
            events, ..Default::default()
        }, |ui| {
            egui::CentralPanel::default().show(ui, |ui| app.show(ui));
        });
        output.textures_delta.clear();
        output
    };
    let first = paint(app, vec![]);
    let row = first.shapes.iter().find_map(|c| find_row_shape(&c.shape, row_text))
        .unwrap_or_else(|| panic!("list row to hover did not render: {row_text}"));
    paint(app, vec![egui::Event::PointerMoved(row.pos + egui::vec2(20., 8.))]);
    // 探针实证（2026-12-29）：hover 事件帧本身不出 tooltip，随后的无事件帧才渲染
    // （pointer 已就位、time_since_movement > 0）。返回第三帧。
    let settled = paint(app, vec![]);
    output_text(&settled)
}
#[cfg(feature = "gui")]
#[test]
fn workbench_paints_actual_text_before_final_receipt_and_keeps_it_after_completion_or_disconnect() {
    for fail in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let (service, id) = streaming_service(root.path(), release.clone(), fail);
        let ctx = eframe::egui::Context::default();
        let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
        app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情在项目页
        app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit {project_id:id});
        let deadline = Instant::now() + Duration::from_secs(3);
        let first = loop {
            let text = paint_text(&mut app, &ctx);
            if text.contains("首段 <html>") {break text;}
            assert!(Instant::now() < deadline, "first output not painted while transport blocked: {text}");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(app.receipt_count(), 0);
        assert_eq!(app.pending_count(), 1);
        assert!(first.contains("模型输出"));
        assert!(!first.contains("已收到并准入远端结果"));
        release.store(true, Ordering::Release);
        while app.pending_count() > 0 {
            app.poll();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(2));
        }
        let after = paint_text(&mut app, &ctx);
        assert!(after.contains("首段 <html>"), "final receipt erased partial text: {after}");
        if fail {assert!(after.contains("保留已有输出"));}
        else {
            assert!(after.contains("第二段</html>"));
            assert!(after.contains("输出通道：已结束"));
            assert!(after.contains("最终任务结果：完成"));
            assert!(!after.contains("任务结果仍以终态证据与产物准入为准"));
        }
    }
}

// Catches a command/materialization error being presented as a failed remote
// task after the real Store has already admitted terminal done evidence.
#[cfg(feature = "gui")]
#[test]
fn live_result_materialization_error_does_not_replace_published_task_completion() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let (service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&state).unwrap().unwrap();
    let db = rusqlite::Connection::open_with_flags(
        ledger.output_dir.unwrap().join("controller-state/controller.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).unwrap();
    // An exclusive test-owned regular file blocks create_dir_all below it.
    // No real artifacts, permissions, network or credentials are involved.
    std::fs::write(state.join("artifacts"), b"local materialization fault fixture").unwrap();
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, state.display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情在项目页
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
    let deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        app.poll();
        let snapshot = app.snapshot();
        if app.pending_count() == 0 && snapshot.runs.iter().any(|view| view.run.detail["project_work"]["project_id"] == id && view.run.status == "done") { break snapshot; }
        assert!(Instant::now() < deadline, "fault fixture did not publish terminal Store evidence");
        std::thread::sleep(Duration::from_millis(2));
    };
    let run = snapshot.runs.iter().find(|view| view.run.detail["project_work"]["project_id"] == id).unwrap();
    assert_eq!(run.run.status, "done");
    assert_eq!(run.run.detail["owner_admission"], "admitted");
    assert!(run.run.detail["artifact_dir"].is_null());
    let (done, reserved): (i64, i64) = (
        db.query_row("SELECT count(*) FROM runs WHERE status='done'", [], |row| row.get(0)).unwrap(),
        db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap(),
    );
    assert_eq!((done, reserved), (1, 0), "display repair must not change Store completion/release");
    assert_eq!(app.receipt_count(), 1);
    // 连接设置弹窗遮挡层会吞掉点击（2026-12-29 探针实证），先关掉再点折叠头。
    dismiss_first_launch_settings(&mut app, &ctx);
    // 折叠 IA：终态后「运行详情」默认收起，用户点击一次即可展开读 SSE 卡片。
    click_text(&mut app, &ctx, "运行详情");
    let text = paint_text(&mut app, &ctx);
    assert!(text.contains("project_work_blocked"), "actual Service command error was not retained: {text}");
    assert!(text.contains("首段 <html>第二段</html>"), "operation error lost received body: {text}");
    // 列表行单行化（2026-12-29）：任务状态摘要（任务：已完成）在 hover tooltip。
    assert!(paint_text_hovering_row(&mut app, &ctx, "● direct project work").contains("任务：已完成"));
    assert!(text.contains("产物目录：尚未物化"));
    assert!(text.contains("已返回完成状态但证据不完整"));
    // 翻页向导（2026-12-29）：提交按钮固定在「3 提交项目」页；点页签过去再读。
    click_wizard_tab(&mut app, &ctx, "3 提交项目");
    let _ = paint_text(&mut app, &ctx);
    let button = ctx.read_response(eframe::egui::Id::unique(egui_id(&format!("project:{id}:work-submit")).value().wrapping_add(1))).unwrap();
    assert!(!button.enabled(), "a local materialization failure must not enable repeat submission");
    println!("local fault facts: Store done={done}, reserved={reserved}, artifact_dir absent, Service error retained, body retained, submit disabled");
    assert!(!text.lines().any(|line| line == "最终任务结果：失败"), "SSE contradicts admitted Store completion after local operation error: {text}");
    assert_eq!(text.lines().filter(|line| *line == "最终任务结果：完成").count(), 2, "SSE and result summary must agree: {text}");
}

#[cfg(feature = "gui")]
#[test]
fn model_finished_keeps_submit_disabled_and_store_assignment_reserved_until_final_evidence() {
    let root = tempfile::tempdir().unwrap();
    let release = Arc::new(AtomicBool::new(true));
    let final_release = Arc::new(AtomicBool::new(false));
    let (service, id) = streaming_service_with_final_barrier(root.path(), release, Some(final_release.clone()), false);
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&root.path().join("ui")).unwrap().unwrap();
    let db = rusqlite::Connection::open_with_flags(ledger.output_dir.unwrap().join("controller-state/controller.sqlite"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情（SSE/提交按钮/任务恢复）在项目页，终端页是默认页
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit {project_id:id.clone()});
    let deadline = Instant::now() + Duration::from_secs(3);
    let text = loop {
        let text = paint_text(&mut app, &ctx);
        if text.contains("模型输出已结束") {break text;}
        assert!(Instant::now() < deadline, "model completion not painted: {text}");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(text.contains("首段 <html>第二段</html>"));
    assert!(!text.contains("任务终态已返回"));
    assert!(!text.contains("已收到并准入远端结果"));
    assert_eq!(app.receipt_count(), 0);
    assert_eq!(app.pending_count(), 1);
    let scope = egui_id(&format!("project:{id}:work-submit"));
    // 连接设置弹窗遮挡层会吞掉页签点击（2026-12-29 探针实证），先关掉。
    dismiss_first_launch_settings(&mut app, &ctx);
    // 翻页向导（2026-12-29）：提交按钮固定在「3 提交项目」页；点页签过去再读。
    click_wizard_tab(&mut app, &ctx, "3 提交项目");
    let _ = paint_text(&mut app, &ctx);
    let button = ctx.read_response(eframe::egui::Id::unique(scope.value().wrapping_add(1))).expect("real submit button");
    assert!(!button.enabled(), "model completion must not enable resubmission");
    let reserved: i64 = db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap();
    let done: i64 = db.query_row("SELECT count(*) FROM runs WHERE status='done'", [], |row| row.get(0)).unwrap();
    assert_eq!(reserved, 1);
    assert_eq!(done, 0);
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit {project_id:id});
    assert_eq!(app.pending_count(), 1, "duplicate send remains blocked");
    final_release.store(true, Ordering::Release);
    while app.pending_count() > 0 {
        app.poll();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    // 上一步把向导切到了「3 提交项目」页读按钮；「任务终态已返回」在「4 结果」页。
    click_wizard_tab(&mut app, &ctx, "4 结果");
    assert!(paint_text(&mut app, &ctx).contains("任务终态已返回"));
    let reserved: i64 = db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap();
    assert_eq!(reserved, 0);
}
#[cfg(feature = "gui")]
#[test]
fn connected_output_is_distinct_from_waiting_for_model_response_without_inventing_text() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let snapshot = service.snapshot();
    let ctx = eframe::egui::Context::default();
    let mut projects = desktop::projects::Projects::default();
    projects.begin_live(71, id.clone());
    let paint = |projects: &mut desktop::projects::Projects| {
        let mut output = ctx.run_ui(eframe::egui::RawInput {screen_rect:Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200.,1800.))),..Default::default()}, |ui| {
            projects.show(ui, &snapshot, &desktop::pending::Pending::default(), &[], false);
        });
        output.textures_delta.clear();
        output.shapes.iter().filter_map(|shape| match &shape.shape {eframe::egui::epaint::Shape::Text(text) => Some(text.galley.job.text.clone()), _ => None}).collect::<Vec<_>>().join("\n")
    };
    let waiting = paint(&mut projects);
    assert!(!waiting.contains("模型已连接"));
    projects.apply_live(agentranch::core::service::LiveOutputEvent {request_id:71, project_id:id, output:agentranch::core::live_output::LiveOutput::Connected, received_at:Instant::now(), received_bytes:0, truncated:false});
    let connected = paint(&mut projects);
    assert!(connected.contains("模型已连接，等待输出"), "HTTP connection feedback missing: {connected}");
    assert!(!connected.contains("正在接收模型实际输出"));
    assert!(!connected.contains("任务终态已返回"));
}
#[cfg(feature = "gui")]
#[test]
fn active_work_in_one_project_disables_submission_in_another_project() {
    let root = tempfile::tempdir().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let (mut service, first_id) = streaming_service(root.path(), release.clone(), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: first_id.clone() }).unwrap();
    let snapshot = service.snapshot();
    let mut second = snapshot.projects.iter().find(|project| project.id == first_id).cloned().expect("first project snapshot");
    second.id = "second-project".into();
    second.name = "第二项目".into();
    let mut snapshot = (*snapshot).clone();
    snapshot.projects.push(second);
    let mut pending = desktop::pending::Pending::default();
    pending.accept(format!("work-submit:{first_id}"), request);
    let ctx = eframe::egui::Context::default();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some("second-project".into());
    projects.force_wizard_page_for_test(2); // 提交按钮在「3 提交项目」页
    let mut output = ctx.run_ui(eframe::egui::RawInput {screen_rect:Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200.,1800.))),..Default::default()}, |ui| {
        projects.show(ui, &snapshot, &pending, &[], false);
    });
    output.textures_delta.clear();
    let button = ctx.read_response(eframe::egui::Id::unique(egui_id("project:second-project:work-submit").value().wrapping_add(1))).expect("second project submit button");
    assert!(!button.enabled(), "one active project must block another submission");
    release.store(true, Ordering::Release);
    let _ = wait_for(&mut service, request);
    service.stop();
}
#[cfg(feature = "gui")]
#[test]
fn activity_is_visible_before_document_controls_in_ordinary_project_page() {
    let root=tempfile::tempdir().unwrap();
    let (mut service,id)=streaming_service(root.path(),Arc::new(AtomicBool::new(false)),false);
    let mut snapshot=(*service.snapshot()).clone();
    snapshot.projects[0].document.as_mut().unwrap().text="Long confirmed design\n".repeat(200);
    let ctx=eframe::egui::Context::default();
    let mut projects=desktop::projects::Projects::default(); projects.begin_live(71,id);
    // 翻页向导（2026-12-29）：「现在做」是每页固定头部，位置断言在「1 定稿设计」页；
    // SSE 实时正文在「4 结果」页的运行详情折叠内（begin_live 活跃 → 默认展开）。
    let paint=|projects:&mut desktop::projects::Projects,page:usize| {
        projects.force_wizard_page_for_test(page);
        let mut out=ctx.run_ui(eframe::egui::RawInput {screen_rect:Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO,eframe::egui::vec2(1200.,900.))),..Default::default()},|ui| {projects.show(ui,&snapshot,&desktop::pending::Pending::default(),&[],false);});
        out.textures_delta.clear(); out
    };
    let page1=paint(&mut projects,0);
    let at=|label:&str,output:&eframe::egui::FullOutput|output.shapes.iter().find_map(|s|match &s.shape {eframe::egui::epaint::Shape::Text(t) if t.galley.job.text==label=>Some(t.pos.y),_=>None}).expect(label);
    // 单列流后的活动不变量：「现在做」执行线在导入/预览控件之上且首屏可见。
    assert!(at("现在做",&page1)<at("定稿设计文档",&page1),"activity cannot hide beneath import/preview controls");
    assert!(at("现在做",&page1)<900.,"live status must sit above the fold");
    let page4=paint(&mut projects,3);
    at("模型实时输出（SSE）",&page4); // 折叠已展开：正文可读；位置随规格让位于单列流
    service.stop();
}
#[cfg(feature = "gui")]
#[test]
fn project_switch_keeps_running_badge_and_returns_to_actual_body() {
    let root=tempfile::tempdir().unwrap();
    let (mut service,id)=streaming_service(root.path(),Arc::new(AtomicBool::new(false)),false);
    let mut snapshot=(*service.snapshot()).clone();
    let mut second=snapshot.projects[0].clone(); second.id="second".into(); second.name="另一个项目".into(); snapshot.projects.push(second);
    let mut projects=desktop::projects::Projects::default(); projects.selected=Some("second".into());
    projects.begin_live(71,id.clone());
    projects.selected=Some("second".into()); // user switches after the accepted submit selects its project
    let ctx=eframe::egui::Context::default();
    // 翻页向导（2026-12-29）：列表「执行：…」状态在 hover tooltip（真实 hover
    // 渲染），提交文案在「3 提交项目」页，SSE 正文在「4 结果」页的运行详情
    // 折叠内（活跃任务默认展开）。
    let paint=|projects:&mut desktop::projects::Projects,page:usize| {
        output_text(&hover_frame_projects(projects, &snapshot, &ctx, "● direct project work", Some(page)))
    };
    let waiting=paint(&mut projects,2);
    assert!(waiting.contains("执行：已提交，等待模型响应"),"list must expose accepted request before first delta: {waiting}");
    assert!(waiting.contains("任务执行中或结果未知"),"another project must explain disabled submit honestly: {waiting}");
    projects.apply_live(agentranch::core::service::LiveOutputEvent {request_id:71,project_id:id.clone(),output:agentranch::core::live_output::LiveOutput::Delta("actual project body".into()),received_at:Instant::now(),received_bytes:19,truncated:false});
    let other=paint(&mut projects,2);
    assert!(other.contains("执行：正在接收模型实际输出"));
    assert!(!other.contains("actual project body"),"body must stay in its project");
    projects.selected=Some(id.clone());
    assert!(paint(&mut projects,3).contains("actual project body"));
    projects.finish_live(71,&Ok(json!({"status":"unexpected"})));
    let _=paint(&mut projects,2);
    let unknown_button=ctx.read_response(eframe::egui::Id::unique(egui_id(&format!("project:{id}:work-submit")).value().wrapping_add(1))).expect("real submit button after unrecognized status");
    assert!(!unknown_button.enabled(),"unrecognized final status cannot enable duplicate submission");
    projects.finish_live(71,&Ok(json!({"status":"unknown"})));
    let unknown=paint(&mut projects,2);
    assert!(unknown.contains("执行：最终任务结果：结果未知"));
    assert!(!unknown.contains("现在做：完成 Worker 准备后再提交项目"));
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn activity_guidance_survives_project_switch() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, first_id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let mut snapshot = (*service.snapshot()).clone();
    let mut second = snapshot.projects[0].clone();
    second.id = "second-guidance-project".into();
    second.name = "第二项目".into();
    snapshot.projects.push(second);

    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some("second-guidance-project".into());
    projects.begin_live(71, first_id.clone());
    projects.selected = Some("second-guidance-project".into()); // explicit navigation after submission
    projects.apply_live(agentranch::core::service::LiveOutputEvent {
        request_id: 71,
        project_id: first_id.clone(),
        output: agentranch::core::live_output::LiveOutput::Connected,
        received_at: Instant::now(),
        received_bytes: 0,
        truncated: false,
    });
    projects.apply_live(agentranch::core::service::LiveOutputEvent {
        request_id: 71,
        project_id: first_id.clone(),
        output: agentranch::core::live_output::LiveOutput::Delta("first project body".into()),
        received_at: Instant::now(),
        received_bytes: 18,
        truncated: false,
    });
    projects.apply_live(agentranch::core::service::LiveOutputEvent {
        request_id: 71,
        project_id: first_id.clone(),
        output: agentranch::core::live_output::LiveOutput::Error("transport interrupted".into()),
        received_at: Instant::now(),
        received_bytes: 18,
        truncated: false,
    });

    let ctx = eframe::egui::Context::default();
    // 翻页向导（2026-12-29）：列表「执行：…」状态在 hover tooltip（真实 hover
    // 渲染）；通道/结果指引与 SSE 正文都在「4 结果」页。
    let paint = |projects: &mut desktop::projects::Projects, page: usize| {
        output_text(&hover_frame_projects(projects, &snapshot, &ctx, "● direct project work", Some(page)))
    };

    let second_view = paint(&mut projects, 3);
    assert!(second_view.contains("执行：输出已中断；保留已有输出。等待最终任务结果。"));
    assert!(!second_view.contains("first project body"));

    projects.selected = Some(first_id.clone());
    let first_view = paint(&mut projects, 3);
    assert!(first_view.contains("输出通道：中断"), "missing channel guidance: {first_view}");
    assert!(!first_view.contains("输出通道：输出通道"));
    assert!(first_view.contains("最终任务结果：尚未返回"), "missing pending result guidance: {first_view}");
    assert!(first_view.contains("等待最终任务回执；不要手动释放或自动重跑"), "missing safe next step: {first_view}");
    assert!(first_view.contains("first project body"));
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn final_done_guidance_does_not_change_barrier_authority() {
    let root = tempfile::tempdir().unwrap();
    let release = Arc::new(AtomicBool::new(true));
    let final_release = Arc::new(AtomicBool::new(false));
    let (service, id) = streaming_service_with_final_barrier(root.path(), release, Some(final_release.clone()), false);
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&root.path().join("ui")).unwrap().unwrap();
    let db = rusqlite::Connection::open_with_flags(
        ledger.output_dir.unwrap().join("controller-state/controller.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).unwrap();
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情（SSE/提交按钮/任务恢复）在项目页，终端页是默认页
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let text = paint_text(&mut app, &ctx);
        if text.contains("输出通道：模型输出已结束") { break; }
        assert!(Instant::now() < deadline, "model completion not painted: {text}");
        std::thread::sleep(Duration::from_millis(2));
    }
    let before_final = paint_text(&mut app, &ctx);
    assert!(before_final.contains("最终任务结果：尚未返回"));
    assert!(before_final.contains("等待最终证据与产物准入"));
    assert_eq!(app.receipt_count(), 0);
    assert_eq!(app.pending_count(), 1);
    let reserved: i64 = db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap();
    let done: i64 = db.query_row("SELECT count(*) FROM runs WHERE status='done'", [], |row| row.get(0)).unwrap();
    assert_eq!(reserved, 1);
    assert_eq!(done, 0);

    final_release.store(true, Ordering::Release);
    while app.pending_count() > 0 {
        app.poll();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    let after_final = paint_text(&mut app, &ctx);
    assert!(after_final.contains("最终任务结果：完成"));
    assert!(after_final.contains("核对产物目录和操作回执"));
    let reserved: i64 = db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap();
    let done: i64 = db.query_row("SELECT count(*) FROM runs WHERE status='done'", [], |row| row.get(0)).unwrap();
    assert_eq!(reserved, 0);
    assert_eq!(done, 1);
}

#[cfg(feature = "gui")]
#[test]
fn error_then_unknown_guidance_is_not_failed() {
    let root = tempfile::tempdir().unwrap();
    let release = Arc::new(AtomicBool::new(true));
    let (service, id) = streaming_service(root.path(), release, true);
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情（SSE/提交按钮/任务恢复）在项目页，终端页是默认页
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id });
    let deadline = Instant::now() + Duration::from_secs(3);
    while app.pending_count() > 0 {
        app.poll();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    let text = paint_text(&mut app, &ctx);
    assert!(text.contains("输出通道：已结束"), "unknown receipt must close the channel: {text}");
    assert!(text.contains("最终任务结果：结果未知"), "unknown receipt must remain unknown: {text}");
    assert!(text.contains("名额保留；不要手动释放或自动重跑"), "unknown receipt must not invite release or rerun: {text}");
    assert!(!text.contains("最终任务结果：失败"));
}

#[cfg(feature = "gui")]
fn paint_projects_text(projects: &mut desktop::projects::Projects, snapshot: &agentranch::core::service::AppSnapshot) -> String {
    // 摘要类断言的内容（结果核对/产物/运行详情）固定在「4 结果」页（翻页向导
    // 2026-12-29）。不带提交按钮读取（按钮在「3 提交项目」页）。
    projects.force_wizard_page_for_test(3);
    let ctx = eframe::egui::Context::default();
    let mut output = ctx.run_ui(
        eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 1800.))),
            ..Default::default()
        },
        |ui| {
            projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
        },
    );
    output.textures_delta.clear();
    output_text(&output)
}

/// 折叠 IA 的测试展开：「运行详情」在产品里只对活跃任务默认展开；
/// 这些测试需要在任意已发布终态下读到投影。模拟用户点击折叠头展开
/// （egui 折叠 Id 与父 Ui 作用域绑定，无法在测试里按 id_salt 直接预置状态）。
/// 已展开时不点击（如运行中默认展开，再点会把折叠收回去）。
/// 另外两件事让单帧测试看到展开后的真实内容：
/// 1. `animation_time = 0`：测试帧的 input.time 不前进，折叠展开动画会
///    永远停在 openness 0，折叠体整段被剔除；置 0 后 egui 直接返回终值
///    （即动画结束后的最终状态）。
/// 2. 画面高 6000：折叠展开后 SSE 卡片位置靠下，画面矮了会被 ScrollArea
///    剔除下半段文本。
#[cfg(feature = "gui")]
fn click_run_details(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
    ctx: &eframe::egui::Context,
) {
    ctx.all_styles_mut(|style| style.animation_time = 0.0);
    // 翻页向导（2026-12-29）：「运行详情」折叠固定在「4 结果」页。
    projects.force_wizard_page_for_test(3);
    let raw = |events: Vec<eframe::egui::Event>| eframe::egui::RawInput {
        screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 6000.))),
        events, ..Default::default()
    };
    let mut output = ctx.run_ui(raw(vec![]), |ui| {
        projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
    });
    output.textures_delta.clear();
    if shapes_contain(&output, "模型实时输出（SSE）") { return; } // 已展开
    let position = output.shapes.iter().find_map(|shape| label_center(&shape.shape, "运行详情"))
        .expect("运行详情 fold header did not render");
    for pressed in [true, false] {
        let mut output = ctx.run_ui(raw(vec![
            eframe::egui::Event::PointerMoved(position),
            eframe::egui::Event::PointerButton {
                pos: position,
                button: eframe::egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            },
        ]), |ui| {
            projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
        });
        output.textures_delta.clear();
    }
}

/// `paint_projects_frame` 每次新建 ctx（默认收起语义被其他测试依赖）；
/// 这里复制其绘制与按钮读取，但先模拟点击展开「运行详情」。
#[cfg(feature = "gui")]
fn paint_projects_expanded(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
) -> (String, bool) {
    let ctx = eframe::egui::Context::default();
    // 翻页向导（2026-12-29）：提交按钮固定在「3 提交项目」页——先在该页读
    // 按钮状态，再切到「4 结果」页展开「运行详情」读 SSE 正文。
    projects.force_wizard_page_for_test(2);
    let mut output = ctx.run_ui(
        eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 1800.))),
            ..Default::default()
        },
        |ui| {
            projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
        },
    );
    output.textures_delta.clear();
    let selected = projects.selected.clone().expect("selected project");
    let button_id = eframe::egui::Id::unique(egui_id(&format!("project:{selected}:work-submit")).value().wrapping_add(1));
    let enabled = ctx.read_response(button_id).map(|response| response.enabled()).expect("project submit button");
    click_run_details(projects, snapshot, &ctx); // 内部已 force 到「4 结果」页
    let mut output = ctx.run_ui(
        eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 6000.))),
            ..Default::default()
        },
        |ui| {
            projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
        },
    );
    output.textures_delta.clear();
    fn collect(shape: &eframe::egui::epaint::Shape, text: &mut Vec<String>) {
        match shape {
            eframe::egui::epaint::Shape::Text(shape) => text.push(shape.galley.job.text.clone()),
            eframe::egui::epaint::Shape::Vec(shapes) => for shape in shapes { collect(shape, text); }
            _ => {}
        }
    }
    let mut painted_text = Vec::new();
    for shape in output.shapes { collect(&shape.shape, &mut painted_text); }
    (painted_text.join("\n"), enabled)
}

/// 整帧文本里是否出现某段文字（嵌套 Shape 递归收集）。
#[cfg(feature = "gui")]
fn shapes_contain(output: &eframe::egui::FullOutput, needle: &str) -> bool {
    fn collect(shape: &eframe::egui::epaint::Shape, found: &mut bool, needle: &str) {
        match shape {
            eframe::egui::epaint::Shape::Text(value) if value.galley.job.text.contains(needle) => *found = true,
            eframe::egui::epaint::Shape::Vec(values) => for value in values { collect(value, found, needle); }
            _ => {}
        }
    }
    let mut found = false;
    for shape in &output.shapes { collect(&shape.shape, &mut found, needle); }
    found
}

#[cfg(feature = "gui")]
fn paint_projects(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
) -> (String, bool) {
    // 翻页向导（2026-12-29）：提交按钮与提交文案固定在「3 提交项目」页。
    projects.force_wizard_page_for_test(2);
    let (text, enabled, _) = paint_projects_frame(projects, snapshot);
    (text, enabled)
}

/// 找到行文本（全等）所在的 TextShape（嵌套 Shape 递归）。
#[cfg(feature = "gui")]
fn find_row_shape(shape: &eframe::egui::epaint::Shape, row_text: &str) -> Option<eframe::egui::epaint::TextShape> {
    match shape {
        eframe::egui::epaint::Shape::Text(t) if t.galley.job.text == row_text => Some(t.clone()),
        eframe::egui::epaint::Shape::Vec(v) => v.iter().find_map(|s| find_row_shape(s, row_text)),
        _ => None,
    }
}

/// Projects 两帧渲染并 hover 指定列表行，返回 hover 帧的完整输出。
/// 列表行单行化（2026-12-29 用户反馈②）后，阶段/进度/任务状态摘要在
/// hover tooltip 里。tooltip 有两道默认时间门（tooltip_delay=0.5s、
/// show_tooltips_only_when_still），帧间 input.time 不前进永不达标，
/// 这里关掉；不开 everything_is_visible——它让所有 tooltip 无条件渲染，
/// 多项目时无法区分是哪一行的摘要。page 传 Some 时先固定翻页向导页码。
#[cfg(feature = "gui")]
fn hover_frame_projects(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
    ctx: &eframe::egui::Context,
    row_text: &str,
    page: Option<usize>,
) -> eframe::egui::FullOutput {
    ctx.all_styles_mut(|style| {
        style.interaction.tooltip_delay = 0.0;
        style.interaction.show_tooltips_only_when_still = false;
    });
    let paint = |projects: &mut desktop::projects::Projects, events: Vec<eframe::egui::Event>| {
        if let Some(page) = page {
            projects.force_wizard_page_for_test(page);
        }
        let mut output = ctx.run_ui(
            eframe::egui::RawInput {
                screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 1800.))),
                events,
                ..Default::default()
            },
            |ui| {
                projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
            },
        );
        output.textures_delta.clear();
        output
    };
    let first = paint(projects, vec![]);
    let row = first.shapes.iter().find_map(|c| find_row_shape(&c.shape, row_text))
        .unwrap_or_else(|| panic!("painted project list row {row_text}"));
    paint(projects, vec![eframe::egui::Event::PointerMoved(row.pos + eframe::egui::vec2(20., 8.))]);
    // 探针实证（2026-12-29）：hover 事件帧本身不出 tooltip，随后的无事件帧才渲染。
    paint(projects, vec![])
}

/// hover 帧输出 → 全帧文本（嵌套 Shape 递归收集，逐行拼接）。
#[cfg(feature = "gui")]
fn output_text(output: &eframe::egui::FullOutput) -> String {
    fn collect(shape: &eframe::egui::epaint::Shape, text: &mut Vec<String>) {
        match shape {
            eframe::egui::epaint::Shape::Text(t) => text.push(t.galley.job.text.clone()),
            eframe::egui::epaint::Shape::Vec(v) => for s in v { collect(s, text); },
            _ => {}
        }
    }
    let mut parts = Vec::new();
    for clipped in &output.shapes { collect(&clipped.shape, &mut parts); }
    parts.join("\n")
}

#[cfg(feature = "gui")]
fn paint_project_list_item(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
    project_id: &str,
) -> String {
    let project = snapshot.projects.iter().find(|project| project.id == project_id).expect("fixture project");
    // 行文本「● {名称}」+ 该行 hover tooltip（阶段/进度/任务状态摘要），
    // 保持「列表行暴露该项目状态」的断言语义不变。
    let row_text = format!("● {}", project.name);
    let ctx = eframe::egui::Context::default();
    let output = hover_frame_projects(projects, snapshot, &ctx, &row_text, None);
    let row = output.shapes.iter().find_map(|c| find_row_shape(&c.shape, &row_text)).expect("painted project list item (hover frame)");
    let mut parts = vec![row.galley.job.text.clone()];
    fn walk_tip(shape: &eframe::egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            eframe::egui::epaint::Shape::Text(t)
                if ["等待导入设计文档", "文档待确认", "文档已确认"].iter().any(|prefix| t.galley.job.text.starts_with(prefix))
                    && t.galley.job.text.contains("已完成") =>
            {
                out.push(t.galley.job.text.clone())
            }
            eframe::egui::epaint::Shape::Vec(v) => v.iter().for_each(|s| walk_tip(s, out)),
            _ => {}
        }
    }
    for clipped in &output.shapes {
        walk_tip(&clipped.shape, &mut parts);
    }
    parts.join("\n")
}

#[cfg(feature = "gui")]
fn paint_projects_frame(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
) -> (String, bool, Vec<String>) {
    let ctx = eframe::egui::Context::default();
    let mut output = ctx.run_ui(
        eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 1800.))),
            ..Default::default()
        },
        |ui| {
            projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false);
        },
    );
    output.textures_delta.clear();
    fn collect(shape: &eframe::egui::epaint::Shape, text: &mut Vec<String>) {
        match shape {
            eframe::egui::epaint::Shape::Text(shape) => text.push(shape.galley.job.text.clone()),
            eframe::egui::epaint::Shape::Vec(shapes) => for shape in shapes { collect(shape, text); }
            _ => {}
        }
    }
    let mut painted_text = Vec::new();
    for shape in output.shapes { collect(&shape.shape, &mut painted_text); }
    let project_id = projects.selected.as_deref().expect("selected project");
    let button_id = eframe::egui::Id::unique(egui_id(&format!("project:{project_id}:work-submit")).value().wrapping_add(1));
    let enabled = ctx.read_response(button_id).map(|response| response.enabled()).expect("project submit button");
    (painted_text.join("\n"), enabled, painted_text)
}

#[cfg(feature = "gui")]
fn label_center(shape: &eframe::egui::epaint::Shape, label: &str) -> Option<eframe::egui::Pos2> {
    match shape {
        eframe::egui::epaint::Shape::Text(value) if value.galley.job.text == label => Some(value.pos + value.galley.size() / 2.),
        eframe::egui::epaint::Shape::Vec(values) => values.iter().find_map(|value| label_center(value, label)),
        _ => None,
    }
}

/// Paints the whole workbench once and reports whether this project's
/// "提交项目" action was enabled for the user in that frame.
#[cfg(feature = "gui")]
fn workbench_submit_enabled(app: &mut desktop::Workbench, ctx: &eframe::egui::Context, project_id: &str) -> bool {
    workbench_submit_state(app, ctx, project_id).expect("project submit button")
}

/// Like `workbench_submit_enabled`, but `None` when this project's page was
/// not the one on screen in that frame.
#[cfg(feature = "gui")]
fn workbench_submit_state(app: &mut desktop::Workbench, ctx: &eframe::egui::Context, project_id: &str) -> Option<bool> {
    let _ = paint_text(app, ctx);
    let button_id = eframe::egui::Id::unique(egui_id(&format!("project:{project_id}:work-submit")).value().wrapping_add(1));
    if let Some(enabled) = ctx.read_response(button_id).map(|response| response.enabled()) {
        return Some(enabled);
    }
    // 翻页向导（2026-12-29）：提交按钮固定在「3 提交项目」页。按钮不在当前帧时
    // 点该页签再读一次；页签本身不存在（非项目页）时按钮 response 仍为 None，
    // 「该项目页面不在屏」的语义保持不变。
    let viewport = eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 6000.));
    let output = ctx.run_ui(eframe::egui::RawInput { screen_rect: Some(viewport), ..Default::default() }, |ui| {
        eframe::egui::CentralPanel::default().show(ui, |ui| app.show(ui));
    });
    if let Some(pos) = output.shapes.iter().find_map(|shape| label_center(&shape.shape, "3 提交项目")) {
        // 指针热身帧（2026-12-29 探针实证）：冷指针时按压帧点击不注册。
        let mut output = ctx.run_ui(eframe::egui::RawInput {
            screen_rect: Some(viewport),
            events: vec![eframe::egui::Event::PointerMoved(pos)],
            ..Default::default()
        }, |ui| { eframe::egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
        output.textures_delta.clear();
        for pressed in [true, false] {
            let mut output = ctx.run_ui(eframe::egui::RawInput {
                screen_rect: Some(viewport),
                events: vec![eframe::egui::Event::PointerMoved(pos), eframe::egui::Event::PointerButton {
                    pos, button: eframe::egui::PointerButton::Primary, pressed, modifiers: Default::default(),
                }],
                ..Default::default()
            }, |ui| { eframe::egui::CentralPanel::default().show(ui, |ui| app.show(ui)); });
            output.textures_delta.clear();
        }
        let _ = paint_text(app, ctx);
    }
    ctx.read_response(button_id).map(|response| response.enabled())
}

/// Like `streaming_service`, with another confirmed project created before the
/// one that is submitted, so the first project is what an unknown selection
/// falls back to.
#[cfg(feature = "gui")]
fn streaming_service_with_an_earlier_project(root: &Path, release: Arc<AtomicBool>) -> (ServiceHandle, String, String) {
    let state = root.join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let earlier = create_project(&mut projects);
    import_and_confirm(&mut projects, &earlier, "# Design\nAn earlier project; a receipt about another project must not select it.\n");
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Design\nSynthetic local stream only.\n");
    drop(projects);
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: bundle(root) }), Arc::new(StreamingFactory { release, finish_release: None, fail: true }), Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());
    (service, earlier, id)
}

#[cfg(feature = "gui")]
fn poll_until_settled(app: &mut desktop::Workbench) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.pending_count() > 0 {
        app.poll();
        assert!(Instant::now() < deadline, "workbench request did not settle");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[cfg(feature = "gui")]
fn poll_until_run_status(app: &mut desktop::Workbench, project_id: &str, status: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let published = app.snapshot().runs.iter()
            .find(|view| view.run.template == "project-work-v1" && view.run.detail["project_work"]["project_id"] == project_id)
            .filter(|view| view.run.status == status)
            .map(|view| view.run.id.clone());
        if let Some(run_id) = published { return run_id; }
        app.poll();
        assert!(Instant::now() < deadline, "status {status} was not published for project {project_id}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

// Observed 2026-12-14: after "放弃任务并释放名额" the task still read
// "执行中" on its own page, and the page gave no next step.
#[cfg(feature = "gui")]
#[test]
fn project_page_reports_an_abandoned_task_and_names_the_next_step() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), true);
    let run_id = submit_until_unknown(&mut service, &id);
    abandon_unknown_run(&mut service, &run_id);
    let snapshot = wait_for_run_status(&mut service, &run_id, "abandoned");
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    // 翻页向导（2026-12-29）：任务状态摘要在列表行 hover tooltip；提交指引在
    // 「3 提交项目」页；最终结果/回执提示在「4 结果」页。合并三个视图断言。
    let (text, enabled) = paint_projects(&mut projects, &snapshot);
    let detail = paint_projects_text(&mut projects, &snapshot);
    let item = paint_project_list_item(&mut projects, &snapshot, &id);
    let merged = format!("{text}\n{detail}\n{item}");
    assert!(merged.contains("任务：已放弃，名额已释放"), "the list must not call an abandoned task running: {merged}");
    assert!(merged.contains("最终任务结果：已放弃"), "missing abandoned result: {merged}");
    assert!(merged.contains("回执提示：名额已释放；可直接提交继续未完成步骤（需等旧任务结束）"), "missing abandoned receipt guidance: {merged}");
    assert!(merged.contains("现在做：点“提交项目”从未完成步骤继续（旧任务未结束时最多等 750 秒）"), "the page must name the recovery step: {merged}");
    assert!(merged.contains("该任务已放弃或取消，Worker 名额已释放；提交从未完成步骤继续（旧任务未结束时最多等 750 秒）。"), "missing abandoned submit guidance: {merged}");
    for stale in ["执行中", "结果未知", "名额保留", "放弃任务并释放名额", "请新建项目"] {
        assert!(!merged.contains(stale), "an abandoned page must not say {stale:?}: {merged}");
    }
    assert!(enabled, "an abandoned run may resume without re-preparing the Worker");
    assert_eq!(snapshot.runs.len(), 1, "control: the fixture ledger holds exactly the abandoned run");
    service.stop();
}

// The recovery a novice is told to follow ("放弃任务并释放名额", then
// re-prepare the Worker) must work inside one session. Before the fix the
// abandoned task still read as "执行中", the session-local submit barrier
// stayed closed and re-preparing was refused, so only restarting helped.
#[cfg(feature = "gui")]
#[test]
fn abandoned_project_task_stops_blocking_and_resubmits_after_the_worker_is_reprepared() {
    let root = tempfile::tempdir().unwrap();
    let (service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), true);
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情（SSE/提交按钮/任务恢复）在项目页，终端页是默认页

    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
    let run_id = poll_until_run_status(&mut app, &id, "unknown");
    poll_until_settled(&mut app);
    let unknown = paint_text(&mut app, &ctx);
    assert!(unknown.contains("结果未知"), "control: the task must be unknown before abandon: {unknown}");
    assert!(unknown.contains("名额保留；不要手动释放或自动重跑"), "control: an unknown task keeps its slot: {unknown}");
    dismiss_first_launch_settings(&mut app, &ctx); // 遮挡层吞点击，先关掉再读按钮
    assert!(!workbench_submit_enabled(&mut app, &ctx, &id), "control: an unknown task blocks submission");

    app.send(format!("abandon:{run_id}"), UiCommand::RunAbandon {
        run_id: run_id.clone(), reason: "用户在项目页放弃占用名额的任务".into(), force: true, query_message_id: None,
    });
    poll_until_settled(&mut app);
    poll_until_run_status(&mut app, &id, "abandoned");
    let abandoned = paint_text(&mut app, &ctx);
    assert!(abandoned.contains("已放弃"), "an abandoned task must say so instead of 执行中: {abandoned}");
    assert!(abandoned.contains("继续未完成步骤"), "the page must name the resume step: {abandoned}");
    assert!(!abandoned.contains("执行中"), "an abandoned task is not running: {abandoned}");
    assert!(!abandoned.contains("结果未知"), "an abandoned task is no longer unknown: {abandoned}");
    assert!(!abandoned.contains("名额保留"), "an abandoned task no longer holds a slot: {abandoned}");
    assert!(!abandoned.contains("放弃任务并释放名额"), "an abandoned task has nothing left to abandon: {abandoned}");
    assert!(workbench_submit_enabled(&mut app, &ctx, &id), "an abandoned run may resume without re-preparing the Worker");

    app.send("worker-provision".into(), UiCommand::ProvisionWorker { request: request() });
    poll_until_settled(&mut app);
    assert!(app.snapshot().gateways.iter().any(|gateway| gateway.preflight_passed), "re-preparing after abandon must succeed in the same session");
    let reprepared = paint_text(&mut app, &ctx);
    assert!(reprepared.contains("Worker 已连接，可提交项目"), "re-preparing must reopen submission for the project: {reprepared}");
    assert!(workbench_submit_enabled(&mut app, &ctx, &id), "the abandoned session-local output must not block the resubmission");

    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
    let rerun = poll_until_run_status(&mut app, &id, "unknown");
    assert_ne!(rerun, run_id, "the project must dispatch as a new run after re-preparing");
    assert_eq!(app.snapshot().runs.len(), 1, "the re-prepared Worker starts a fresh isolated ledger");
}

// The abandon receipt is a run, and a run id is no project: the page used to
// fall back to the first project right after "放弃任务并释放名额". With two
// or more projects the novice is then told to submit "this project" again
// while looking at another project's page, whose "提交项目" is enabled.
#[cfg(feature = "gui")]
#[test]
fn abandoning_keeps_the_page_on_the_project_whose_task_was_abandoned() {
    let root = tempfile::tempdir().unwrap();
    let (service, earlier, id) = streaming_service_with_an_earlier_project(root.path(), Arc::new(AtomicBool::new(true)));
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情（SSE/提交按钮/任务恢复）在项目页，终端页是默认页
    {
        let snapshot = app.snapshot();
        assert_eq!(snapshot.projects.len(), 2, "control: the fixture holds two projects");
        assert_eq!(snapshot.projects[0].id, earlier, "control: the earlier project is first in the list");
    }
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
    let run_id = poll_until_run_status(&mut app, &id, "unknown");
    poll_until_settled(&mut app);
    dismiss_first_launch_settings(&mut app, &ctx); // 遮挡层吞点击；否则 None 是被弹窗吞出来的假通过
    assert_eq!(workbench_submit_state(&mut app, &ctx, &earlier), None, "control: only the submitted project's page is on screen");

    app.send(format!("abandon:{run_id}"), UiCommand::RunAbandon {
        run_id: run_id.clone(), reason: "用户在项目页放弃占用名额的任务".into(), force: true, query_message_id: None,
    });
    poll_until_settled(&mut app);
    poll_until_run_status(&mut app, &id, "abandoned");

    let jumped_to = workbench_submit_state(&mut app, &ctx, &earlier);
    assert!(jumped_to.is_none(), "the abandon receipt moved the page to project {earlier}; its 提交项目 would be enabled: {jumped_to:?}");
    assert_eq!(workbench_submit_state(&mut app, &ctx, &id), Some(true), "the abandoned project's page must stay on screen and offer resume");
    let text = paint_text(&mut app, &ctx);
    assert!(text.contains("该任务已放弃或取消，Worker 名额已释放"), "the page must stay on the abandoned task's project: {text}");

    // The next step the page names must work for that same project.
    app.send("worker-provision".into(), UiCommand::ProvisionWorker { request: request() });
    poll_until_settled(&mut app);
    assert_eq!(workbench_submit_state(&mut app, &ctx, &earlier), None, "re-preparing must not move the page either");
    assert!(workbench_submit_enabled(&mut app, &ctx, &id), "the abandoned project must be the one that can be submitted again");
}

// The recovery button itself: one click emits exactly the abandon command for
// the run that holds the slot, and only while the run still holds it.
#[cfg(feature = "gui")]
#[test]
fn project_page_abandon_button_releases_only_a_slot_holding_task() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), true);
    let run_id = submit_until_unknown(&mut service, &id);
    let ctx = eframe::egui::Context::default();
    let click_abandon = |snapshot: &agentranch::core::service::AppSnapshot| {
        let mut projects = desktop::projects::Projects::default();
        projects.selected = Some(id.clone());
        let paint = |projects: &mut desktop::projects::Projects, events: Vec<eframe::egui::Event>| {
            // 翻页向导（2026-12-29）：恢复按钮（放弃任务并释放名额）固定在「3 提交项目」页。
            projects.force_wizard_page_for_test(2);
            let mut commands = vec![];
            let mut output = ctx.run_ui(eframe::egui::RawInput {
                screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 1800.))),
                events, ..Default::default()
            }, |ui| { commands = projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], false); });
            output.textures_delta.clear();
            (output, commands)
        };
        for _ in 0..3 { assert!(paint(&mut projects, vec![]).1.is_empty()); }
        let (output, commands) = paint(&mut projects, vec![]);
        assert!(commands.is_empty(), "idle frames must not emit: {commands:?}");
        let mut clicked = vec![];
        if let Some(position) = output.shapes.iter().find_map(|shape| label_center(&shape.shape, "放弃任务并释放名额")) {
            for pressed in [true, false] {
                clicked.extend(paint(&mut projects, vec![
                    eframe::egui::Event::PointerMoved(position),
                    eframe::egui::Event::PointerButton { pos: position, button: eframe::egui::PointerButton::Primary, pressed, modifiers: Default::default() },
                ]).1);
            }
        }
        clicked
    };
    let unknown = (*wait_for_run_status(&mut service, &run_id, "unknown")).clone();
    let clicked = click_abandon(&unknown);
    assert_eq!(clicked.len(), 1, "the recovery button must emit one command: {clicked:?}");
    assert!(matches!(&clicked[0].1, UiCommand::RunAbandon { run_id: clicked_run, force: true, .. } if *clicked_run == run_id), "unexpected command: {:?}", clicked[0].1);
    assert_eq!(clicked[0].0, format!("abandon:{run_id}"));

    abandon_unknown_run(&mut service, &run_id);
    let abandoned = (*wait_for_run_status(&mut service, &run_id, "abandoned")).clone();
    assert!(click_abandon(&abandoned).is_empty(), "an abandoned task must not offer the abandon button again");
    service.stop();
}

// Catches overriding the SSE with a different project's/template's terminal
// result, or accepting a nonterminal published value as a final result.
#[cfg(feature = "gui")]
#[test]
fn live_result_projection_uses_only_matching_published_terminal_status() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let base = (*wait_for_snapshot_run(&mut service, run_id)).clone();
    service.stop();
    for (status, project_match, template_match, expected) in [
        ("done", true, true, "完成"),
        ("failed", true, true, "失败"),
        ("cancelled", true, true, "已取消"),
        ("unknown", true, true, "结果未知"),
        ("running", true, true, "失败"),
        ("unexpected", true, true, "失败"),
        ("done", false, true, "失败"),
        ("done", true, false, "失败"),
    ] {
        let mut snapshot = base.clone();
        let run = snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap();
        run.run.status = status.into();
        if !project_match { run.run.detail["project_work"]["project_id"] = json!("other-project"); }
        if !template_match { run.run.template = "sum-v1".into(); }
        let mut projects = desktop::projects::Projects::default();
        projects.begin_live(71, id.clone());
        projects.apply_live(agentranch::core::service::LiveOutputEvent { request_id:71, project_id:id.clone(), output:agentranch::core::live_output::LiveOutput::Delta("preserved synthetic body".into()), received_at:Instant::now(), received_bytes:24, truncated:false });
        projects.finish_live(71, &Err(agentranch::core::service::ServiceError { code:"synthetic-operation-error".into(), message:"local fault".into(), next_step:"check receipt".into() }));
        let (text, enabled) = paint_projects_expanded(&mut projects, &snapshot);
        // 折叠 IA：按整行切块——SSE 卡片区域 = 「模型实时输出（SSE）」标题行
        // 到下一个整行区块标题「产物」之间。
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.iter().position(|line| *line == "模型实时输出（SSE）").expect("SSE section");
        let end = lines[start+1..].iter().position(|line| *line == "产物").map(|offset| start+1+offset).unwrap_or(lines.len());
        let sse = lines[start+1..end].join("\n");
        assert!(sse.contains(&format!("最终任务结果：{expected}\n")), "status={status}, project_match={project_match}, template_match={template_match}: {sse}");
        assert!(sse.contains("preserved synthetic body"));
        assert!(sse.contains("本次操作失败"));
        // 折叠 IA：提交按钮门控不再在此断言。c5514f8 后已发布 done 且步骤
        // 未完时「继续开发」会启用按钮，而本 fixture 的 direct 进度状态依赖
        // 完成时序（base 快照可能捕到不同进度），断言会抖动；重复提交门控
        // 由 model_finished / unknown-status / materialization 用例在真实
        // Workbench+Pending 流水线上确定性覆盖。
        let _ = enabled;
        if status == "unknown" {
            assert!(sse.contains("名额保留；不要手动释放或自动重跑"));
            assert!(!sse.contains("最终任务结果：失败"));
        }
    }
}

// Catches accidental reuse of the advanced phase rail in ordinary mode and
// duplicate shared document content. Only the external fixture transport is fake;
// these assertions inspect the actual Projects renderer and registered controls.
#[cfg(feature = "gui")]
fn paint_guidance(
    snapshot: &agentranch::core::service::AppSnapshot,
    diagnostics: bool,
) -> (Vec<String>, eframe::egui::Context) {
    let ctx = eframe::egui::Context::default();
    let mut projects = desktop::projects::Projects::default();
    let mut output = ctx.run_ui(
        eframe::egui::RawInput {
            screen_rect: Some(eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, eframe::egui::vec2(1200., 2400.))),
            ..Default::default()
        },
        |ui| { projects.show(ui, snapshot, &desktop::pending::Pending::default(), &[], diagnostics); },
    );
    output.textures_delta.clear();
    fn collect(shape: &eframe::egui::epaint::Shape, text: &mut Vec<String>) {
        match shape {
            eframe::egui::epaint::Shape::Text(shape) => text.push(shape.galley.job.text.clone()),
            eframe::egui::epaint::Shape::Vec(shapes) => for shape in shapes { collect(shape, text); },
            _ => {}
        }
    }
    let mut text = Vec::new();
    for shape in output.shapes { collect(&shape.shape, &mut text); }
    (text, ctx)
}

#[cfg(feature = "gui")]
#[test]
fn guidance_document_card_is_single_without_losing_confirmation_control() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let mut snapshot = (*service.snapshot()).clone();
    service.stop();
    snapshot.projects[0].phase = "document_review".into();
    snapshot.projects[0].document.as_mut().unwrap().confirmed = false;
    snapshot.projects[0].can_confirm = true;
    let (text, ctx) = paint_guidance(&snapshot, false);
    assert_eq!(text.iter().filter(|text| *text == "定稿设计文档").count(), 1, "duplicated card: {text:?}");
    assert_eq!(text.iter().filter(|text| text.starts_with(".md / .txt ≤ 256 KiB")).count(), 1);
    for (selector, enabled) in [(format!("project:{id}:import"), false), (format!("project:{id}:confirm:1"), true)] {
        let button = ctx.read_response(eframe::egui::Id::unique(egui_id(&selector).value().wrapping_add(1))).expect("real document action remains registered");
        assert_eq!(button.enabled(), enabled, "gate changed for {selector}");
    }
}

// 「文件清单」页的多行输入是主输入：空清单也要有约 5 行的舒适高度与全宽，
// 不是一行窄条（2026-12-29 用户反馈③ 输入美观）。
#[cfg(feature = "gui")]
#[test]
fn wizard_plan_editor_is_a_roomy_full_width_multiline_box() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let snapshot = (*service.snapshot()).clone();
    service.stop();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let ctx = eframe::egui::Context::default();
    let output = hover_frame_projects(&mut projects, &snapshot, &ctx, "● direct project work", Some(1));
    let _ = output_text(&output);
    let rect = ctx.read_response(eframe::egui::Id::new("plan-input")).expect("plan editor must render on the 文件清单 page").rect;
    eprintln!("DEBUG plan rect {rect:?}");
    assert!(rect.width() >= 400., "plan editor must span the pane: {rect:?}");
    assert!(rect.height() >= 90., "empty plan must still show ~5 comfortable rows (measured 5 rows + margins ≈ 99px; a one-line strip is ~40px), not a one-line strip: {rect:?}");
}

#[cfg(feature = "gui")]
#[test]
fn guidance_novice_list_uses_document_facts_without_promising_worker_readiness() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let base = (*service.snapshot()).clone();
    service.stop();
    for (document, expected, count) in [
        (None, "等待导入设计文档", "已完成 1/3 步"),
        (Some(false), "文档待确认", "已完成 1/3 步"),
        (Some(true), "文档已确认", "已完成 2/3 步"),
    ] {
        let mut snapshot = base.clone();
        // Disconnected under the B4 per-worker registry means clearing the
        // authoritative `gateways` list; the legacy alias is gone (B7).
        snapshot.gateways = vec![];
        // Intentionally retain the confirmed phase: ordinary progress must use
        // the same actual document facts as ordinary detail, not legacy phase.
        match document {
            None => snapshot.projects[0].document = None,
            Some(confirmed) => snapshot.projects[0].document.as_mut().unwrap().confirmed = confirmed,
        }
        let mut projects = desktop::projects::Projects::default();
        projects.selected = Some(id.clone());
        let item = paint_project_list_item(&mut projects, &snapshot, &id);
        assert!(item.contains(count), "document={document:?}: {item}");
        assert!(item.contains(expected), "document={document:?}: {item}");
        for misleading in ["拆分任务", "手动开始开发", "/6 步", "可提交", "Worker 已连接"] {
            assert!(!item.contains(misleading), "list invents next action/readiness: {item}");
        }
        let (text, enabled) = paint_projects(&mut projects, &snapshot);
        assert!(!enabled, "disconnected document={document:?} must not enable submit");
        assert!(!text.contains("尚未导入文档，不能拆分或开始开发。"), "ordinary empty-state must not require advanced workflow");
    }
}

#[cfg(feature = "gui")]
#[test]
fn guidance_novice_third_step_requires_published_done_result() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let base = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    service.stop();
    for (status, count) in [("done", "已完成 3/3 步"), ("failed", "已完成 2/3 步"), ("cancelled", "已完成 2/3 步"), ("unknown", "已完成 2/3 步"), ("running", "已完成 2/3 步")] {
        let mut snapshot = base.clone();
        snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap().run.status = status.into();
        let mut projects = desktop::projects::Projects::default();
        projects.selected = Some(id.clone());
        let item = paint_project_list_item(&mut projects, &snapshot, &id);
        assert!(item.contains(count), "status={status}: {item}");
        assert!(!item.contains("拆分任务"), "result must not invite legacy split: {item}");
    }
}

#[cfg(feature = "gui")]
#[test]
fn guidance_diagnostics_retains_advanced_split_and_six_step_rail() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, _) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let snapshot = (*service.snapshot()).clone();
    service.stop();
    let (text, _) = paint_guidance(&snapshot, true);
    let item = text.iter().find(|text| text.starts_with("direct project work\n")).expect("advanced list item");
    assert!(item.contains("可以拆分任务"));
    assert!(item.contains("已完成 2/6 步"));
    assert!(text.iter().any(|text| text == "现在做：点“按已确认上传版拆分任务”"));
}

#[cfg(feature = "gui")]
#[test]
fn project_list_prefers_terminal_run_result_without_local_activity() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let base = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();

    for (status, expected) in [
        ("done", "任务：已完成"),
        ("failed", "任务：失败"),
        ("cancelled", "任务：已取消"),
        ("unknown", "任务：结果未知，名额保留"),
    ] {
        for local_activity in [false, true] {
            let mut snapshot = base.clone();
            let run = snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap();
            run.run.status = status.into();
            let mut projects = desktop::projects::Projects::default();
            projects.selected = Some(id.clone());
            if local_activity { projects.begin_live(71, id.clone()); }
            let text = paint_project_list_item(&mut projects, &snapshot, &id);
            assert!(text.contains(expected), "missing {expected} for {status}, activity={local_activity}: {text}");
            assert!(!text.contains("执行："), "terminal result must override local activity: {text}");
        }
    }
    service.stop();
}

// The progress note ends the reason, and the list shortens the reason before
// showing it. The next step must still be read from the whole text.
#[cfg(feature = "gui")]
#[test]
fn a_long_failure_reason_keeps_the_next_step_from_its_progress_note() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let mut snapshot = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    service.stop();
    let note = "（stream progress: bytes=900000 deltas=300 content_bytes=150000 reasoning_bytes=0 elapsed_ms=242013 idle_ms=1200 delta_idle_ms=1200 stop_seen=false）";
    let reason = format!(
        "native owner UNKNOWN: native owner failed: code=model_stream detail=model SSE read failed: {}operation timed out{note}",
        "request or response body error: ".repeat(16)
    );
    // Control: the note is not within the part the list can show.
    assert!(!reason.chars().take(400).collect::<String>().contains("stream progress"));
    let run = snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap();
    run.run.status = "unknown".into();
    run.run.detail["reason"] = json!(reason);
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let text = paint_project_list_item(&mut projects, &snapshot, &id);
    assert!(text.contains("拆小设计文档"), "the note past the shown 400 characters must still decide the next step: {text}");
    assert!(!text.contains("没有记录输出进度"), "{text}");
}

#[cfg(feature = "gui")]
#[test]
fn project_list_prefers_local_activity_while_run_is_active() {
    use agentranch::core::live_output::LiveOutput;

    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let mut snapshot = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap().run.status = "running".into();
    service.stop();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    projects.begin_live(request, id.clone());
    projects.apply_live(agentranch::core::service::LiveOutputEvent {
        request_id: request,
        project_id: id.clone(),
        output: LiveOutput::Connected,
        received_at: Instant::now(),
        received_bytes: 0,
        truncated: false,
    });
    let text = paint_project_list_item(&mut projects, &snapshot, &id);
    assert!(text.contains("执行：模型已连接，等待输出……"), "local activity must win: {text}");
    assert!(!text.contains("任务：执行中"), "generic running label must not override activity: {text}");
    assert!(!text.contains("任务：已完成"));
    assert!(!text.contains("任务：失败"));
    assert!(!text.contains("任务：结果未知"));
}

#[cfg(feature = "gui")]
#[test]
fn project_list_shows_running_without_activity_without_claiming_liveness() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let mut snapshot = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap().run.status = "running".into();
    service.stop();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let text = paint_project_list_item(&mut projects, &snapshot, &id);
    assert!(text.contains("任务：执行中"), "active run needs a stable list summary: {text}");
    assert!(!text.contains("执行："), "missing activity must not invent a channel status: {text}");
    assert!(!text.contains("Worker 在线"), "list must not claim Worker liveness: {text}");
    assert!(!text.contains("远端运行中"), "list must not claim remote liveness: {text}");
}

#[cfg(feature = "gui")]
#[test]
fn project_list_without_run_or_activity_has_no_fake_task_status() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let snapshot = (*service.snapshot()).clone();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let text = paint_project_list_item(&mut projects, &snapshot, &id);
    assert!(!text.contains("任务："), "empty project must not invent a task status: {text}");
    assert!(!text.contains("执行："), "empty project must not invent an activity status: {text}");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn project_list_keeps_results_and_activity_scoped_to_project_and_template() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let mut snapshot = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    service.stop();
    let mut second = snapshot.projects.iter().find(|project| project.id == id).unwrap().clone();
    second.id = "second-list-project".into();
    second.name = "另一个列表项目".into();
    let second_id = second.id.clone();
    snapshot.projects.push(second);
    let mut unrelated = snapshot.runs.iter().find(|view| view.run.id == run_id).unwrap().clone();
    unrelated.run.id = "unrelated-list-template".into();
    unrelated.run.template = "sum-v1".into();
    unrelated.run.status = "failed".into();
    unrelated.run.detail["project_work"]["project_id"] = second_id.clone().into();
    snapshot.runs.insert(0, unrelated);

    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(second_id.clone());
    projects.begin_live(71, second_id.clone());
    let first = paint_project_list_item(&mut projects, &snapshot, &id);
    let second = paint_project_list_item(&mut projects, &snapshot, &second_id);
    assert!(first.contains("任务：已完成"), "first project's final result must remain visible: {first}");
    assert!(!first.contains("执行："), "second project's activity must not leak: {first}");
    assert!(second.contains("执行：已提交，等待模型响应……"), "activity without a matching work run must remain visible: {second}");
    assert!(!second.contains("任务："), "other project or template must not supply a task result: {second}");

    let mut without_activity = desktop::projects::Projects::default();
    without_activity.selected = Some(second_id.clone());
    let second = paint_project_list_item(&mut without_activity, &snapshot, &second_id);
    assert!(!second.contains("任务："), "unrelated run must not invent a task state: {second}");
    assert!(!second.contains("执行："), "missing activity must not invent channel status: {second}");
}

#[cfg(feature = "gui")]
#[test]
fn terminal_project_run_disables_duplicate_submission() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let base = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    for status in ["done", "failed"] {
        let mut snapshot = base.clone();
        let run = snapshot.runs.iter_mut().find(|run| run.run.id == run_id).unwrap();
        run.run.status = status.into();
        let mut projects = desktop::projects::Projects::default();
        projects.selected = Some(id.clone());
        let (text, enabled) = paint_projects(&mut projects, &snapshot);
        assert!(text.contains("该文档版本已有结果；已完成步骤不会重复派工。"), "missing terminal boundary for {status}: {text}");
        assert!(!text.contains("Worker 已连接，可提交项目"), "terminal {status} must not invite duplicate submission: {text}");
        assert!(!text.contains("完成 Worker 准备后再提交项目"), "terminal {status} must not suggest resubmission: {text}");
        assert!(!enabled, "terminal {status} must disable duplicate submission");
    }
    // P1 §6.6: a cancelled run is resumable after the wait; it must invite a new
    // run instead of pretending the document version is finished.
    let mut snapshot = base.clone();
    snapshot.runs.iter_mut().find(|run| run.run.id == run_id).unwrap().run.status = "cancelled".into();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let (text, enabled) = paint_projects(&mut projects, &snapshot);
    assert!(text.contains("该任务已放弃或取消"), "cancelled must offer resume: {text}");
    assert!(enabled, "a cancelled run may resume without re-preparing the Worker");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn unknown_project_run_keeps_duplicate_submission_disabled() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), true);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    assert_eq!(result["status"], "unknown");
    let run_id = result["run_id"].as_str().unwrap();
    let snapshot = (*wait_for_scoped_run(&mut service, run_id, "unknown")).clone();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id);
    // 翻页向导（2026-12-29）：unknown 安全指引在「4 结果」页的结果核对里，
    // 提交按钮状态在「3 提交项目」页。
    let (_text, enabled) = paint_projects(&mut projects, &snapshot);
    let detail = paint_projects_text(&mut projects, &snapshot);
    assert!(detail.contains("名额保留；不要手动释放或自动重跑"), "unknown safety guidance missing: {detail}");
    assert!(!enabled, "unknown result must disable duplicate submission");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn no_project_run_keeps_submit_enabled() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let snapshot = (*service.snapshot()).clone();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id);
    let (text, enabled) = paint_projects(&mut projects, &snapshot);
    assert!(text.contains("Worker 已连接，可提交项目"), "first-submit guidance missing: {text}");
    // 文字精简（2026-12-29 用户反馈③）：长句收成短句+悬停提示，页面不再整段铺开。
    assert!(!text.contains("使用已确认的上传版本提交到当前 Worker"), "long submit copy must move to hover: {text}");
    assert!(!text.contains("所有电脑名额已占用；提交项目会进入等待队列"), "occupied-slot long copy must be trimmed: {text}");
    assert!(!text.contains("提交会从第一个未完成步骤继续；若旧任务仍在 Worker 上运行"), "resumable long copy must be trimmed: {text}");
    assert!(enabled, "first submission must remain enabled when no project run exists");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn done_result_summary_separates_admission_from_task_status() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    assert_eq!(result["status"], "done");
    let artifact_dir = result["artifact_dir"].as_str().unwrap().to_string();
    let run_id = result["run_id"].as_str().unwrap();
    let snapshot = (*wait_for_admitted_snapshot(&mut service, run_id, "done", true)).clone();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id);
    let text = paint_projects_text(&mut projects, &snapshot);
    assert!(text.contains("结果核对"), "missing result summary: {text}");
    assert!(text.contains("最终任务结果：完成"), "missing final task result: {text}");
    assert!(text.contains("准入状态：已准入"), "missing admission state: {text}");
    assert!(text.contains(&format!("产物目录：{artifact_dir}")), "missing artifact path: {text}");
    assert!(text.contains("回执提示：核对产物目录和操作回执"), "missing receipt guidance: {text}");
    assert!(!text.contains("完成 Worker 准备并确认上传版本后，才能提交项目。"), "terminal result must not retain pre-submit guidance: {text}");
    assert!(!text.contains("已有项目任务执行中或结果未知；请查看执行活动，当前不能再次提交。"), "terminal result must not retain active-task guidance: {text}");
    assert!(text.contains("打开产物目录"), "admitted result must offer the artifact folder: {text}");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn done_without_admission_is_not_reported_as_admitted() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let artifact_dir = result["artifact_dir"].as_str().unwrap().to_string();
    let run_id = result["run_id"].as_str().unwrap();
    let mut snapshot = (*wait_for_admitted_snapshot(&mut service, run_id, "done", true)).clone();
    let run = snapshot.runs.iter_mut().find(|run| run.run.detail["project_work"]["project_id"] == id).unwrap();
    run.run.status = "done".into();
    run.run.detail["owner_admission"] = serde_json::Value::String("not-admitted".into());
    run.run.detail["exit_proof"] = serde_json::Value::Null;
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id);
    let text = paint_projects_text(&mut projects, &snapshot);
    assert!(text.contains("最终任务结果：完成"), "missing done result: {text}");
    assert!(text.contains("准入状态：未准入"), "missing incomplete admission state: {text}");
    assert!(!text.contains("准入状态：已准入"), "incomplete evidence must not be admitted: {text}");
    assert!(text.contains(&format!("产物目录：{artifact_dir}")), "existing artifact path should remain visible: {text}");
    assert!(text.contains("证据不完整"), "missing incomplete-evidence guidance: {text}");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn unknown_result_summary_keeps_slot_and_points_to_receipt() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), true);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    assert_eq!(result["status"], "unknown");
    let run_id = result["run_id"].as_str().unwrap();
    let snapshot = (*wait_for_scoped_run(&mut service, run_id, "unknown")).clone();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id);
    let text = paint_projects_text(&mut projects, &snapshot);
    assert!(text.contains("最终任务结果：结果未知"), "missing unknown result: {text}");
    assert!(text.contains("准入状态：未准入"), "unknown must not be admitted: {text}");
    assert!(text.contains("产物目录：尚未物化"), "unknown must not claim an artifact: {text}");
    assert!(text.contains("名额保留；不要手动释放或自动重跑"), "missing unknown safety guidance: {text}");
    assert!(!text.contains("准入状态：已准入"));
    assert!(!text.contains("打开产物目录"), "unknown result must not offer an artifact folder: {text}");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn failed_cancelled_and_running_summaries_do_not_claim_admission() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let base = (*wait_for_scoped_run(&mut service, run_id, "done")).clone();
    for (status, result_label, guidance) in [
        ("failed", "最终任务结果：失败", "查看操作回执；不会自动重跑"),
        ("cancelled", "最终任务结果：已取消", "以最终取消回执为准"),
        ("running", "最终任务结果：尚未返回", "等待最终任务回执"),
    ] {
        let mut snapshot = base.clone();
        let run = snapshot.runs.iter_mut().find(|run| run.run.detail["project_work"]["project_id"] == id).unwrap();
        run.run.status = status.into();
        run.run.detail["artifact_dir"] = serde_json::Value::Null;
        let mut projects = desktop::projects::Projects::default();
        projects.selected = Some(id.clone());
        let text = paint_projects_text(&mut projects, &snapshot);
        assert!(text.contains(result_label), "missing {status} result: {text}");
        assert!(text.contains(guidance), "missing {status} guidance: {text}");
        assert!(!text.contains("准入状态：已准入"), "{status} must not be admitted: {text}");
        assert!(!text.contains("产物目录：/"), "{status} must not invent an artifact path: {text}");
        if status == "running" {
            assert!(text.contains("准入状态：尚未形成终态"), "running must remain pre-terminal: {text}");
            assert!(!text.contains("Worker 存活"));
        }
    }
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn result_summary_remains_project_scoped_after_switch() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, first_id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: first_id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let artifact_dir = result["artifact_dir"].as_str().unwrap().to_string();
    let run_id = result["run_id"].as_str().unwrap();
    let mut snapshot = (*wait_for_admitted_snapshot(&mut service, run_id, "done", true)).clone();
    let mut second = snapshot.projects[0].clone();
    second.id = "summary-second-project".into();
    second.name = "第二摘要项目".into();
    snapshot.projects.push(second);
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some("summary-second-project".into());
    let second_text = paint_projects_text(&mut projects, &snapshot);
    assert!(second_text.contains("结果核对"), "second project should still expose its own empty summary: {second_text}");
    assert!(second_text.contains("最终任务结果：尚未返回"), "second project must not inherit first result: {second_text}");
    assert!(!second_text.contains(&artifact_dir), "second project leaked first artifact path: {second_text}");
    projects.selected = Some(first_id.clone());
    assert!(snapshot.projects.iter().any(|project| project.id == first_id), "first project missing from snapshot: {:?}", snapshot.projects.iter().map(|project| &project.id).collect::<Vec<_>>());
    assert!(snapshot.runs.iter().any(|run| run.run.detail["project_work"]["project_id"] == first_id), "first run missing from snapshot: {:?}", snapshot.runs.iter().map(|run| (&run.run.status, &run.run.detail["project_work"]["project_id"])).collect::<Vec<_>>());
    let first_text = paint_projects_text(&mut projects, &snapshot);
    assert!(first_text.contains("最终任务结果：完成"), "first project lost completed summary: {first_text}");
    assert!(first_text.contains(&format!("产物目录：{artifact_dir}")), "first project lost its artifact path: {first_text}");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn admitted_result_lists_committed_artifact_files_and_survives_missing_directory() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    assert_eq!(result["status"], "done");
    let run_id = result["run_id"].as_str().unwrap().to_owned();
    let artifact_dir = result["artifact_dir"].as_str().unwrap().to_owned();
    let written: Vec<String> = result["artifact_files"].as_array().unwrap()
        .iter().map(|file| file.as_str().unwrap().to_owned()).collect();
    assert!(!written.is_empty(), "fixture must materialize at least one file");
    let snapshot = (*wait_for_admitted_snapshot(&mut service, &run_id, "done", true)).clone();
    // The snapshot must carry the same committed write log the receipt exposed.
    let view = snapshot.runs.iter().find(|view| view.run.id == run_id).unwrap();
    let listed: Vec<String> = view.run.detail["artifact_files"].as_array().unwrap()
        .iter().map(|file| file.as_str().unwrap().to_owned()).collect();
    assert_eq!(listed, written, "snapshot artifact_files must match the committed write log");
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let text = paint_projects_text(&mut projects, &snapshot);
    assert!(text.contains(&format!("已物化文件（{} 个）", written.len())), "missing artifact file header: {text}");
    for relative in &written {
        assert!(text.contains(relative.as_str()), "missing listed artifact file {relative}: {text}");
    }
    assert!(text.contains("打开产物目录"), "materialized directory must be openable: {text}");
    // A recorded path whose directory is gone must not offer an action that
    // would fail; the summary keeps the path as an honest record only.
    std::fs::remove_dir_all(&artifact_dir).unwrap();
    let missing = paint_projects_text(&mut projects, &snapshot);
    assert!(missing.contains(&format!("产物目录：{artifact_dir}")), "recorded path must stay visible: {missing}");
    assert!(!missing.contains("打开产物目录"), "missing directory must not offer an open action: {missing}");
    service.stop();
}

#[cfg(feature = "gui")]
#[test]
fn final_done_summary_does_not_change_barrier_authority() {
    let root = tempfile::tempdir().unwrap();
    let release = Arc::new(AtomicBool::new(true));
    let final_release = Arc::new(AtomicBool::new(false));
    let (service, id) = streaming_service_with_final_barrier(root.path(), release, Some(final_release.clone()), false);
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&root.path().join("ui")).unwrap().unwrap();
    let db = rusqlite::Connection::open_with_flags(
        ledger.output_dir.unwrap().join("controller-state/controller.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ).unwrap();
    let ctx = eframe::egui::Context::default();
    let mut app = desktop::Workbench::from_service(service, &ctx, root.path().join("ui").display().to_string());
    app.set_page_for_test(desktop::Page::Projects); // 四页 IA：项目详情（SSE/提交按钮/任务恢复）在项目页，终端页是默认页
    app.send(format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let text = paint_text(&mut app, &ctx);
        if text.contains("输出通道：模型输出已结束") { break; }
        assert!(Instant::now() < deadline, "model completion not painted: {text}");
        std::thread::sleep(Duration::from_millis(2));
    }
    let before_final = paint_text(&mut app, &ctx);
    assert!(before_final.contains("最终任务结果：尚未返回"), "premature final result: {before_final}");
    assert!(before_final.contains("准入状态：尚未形成终态"), "premature admission: {before_final}");
    assert!(before_final.contains("产物目录：尚未物化"), "premature artifact: {before_final}");
    assert_eq!(app.receipt_count(), 0);
    assert_eq!(app.pending_count(), 1);
    let reserved: i64 = db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap();
    let done: i64 = db.query_row("SELECT count(*) FROM runs WHERE status='done'", [], |row| row.get(0)).unwrap();
    assert_eq!(reserved, 1);
    assert_eq!(done, 0);

    final_release.store(true, Ordering::Release);
    while app.pending_count() > 0 {
        app.poll();
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    // The completion receipt lands before the async annotate pass updates the
    // snapshot's run row (status and artifact annotations publish one loop
    // tail later); keep polling and painting until the summary reflects the
    // final state instead of asserting on the first frame after the receipt.
    let after_final = loop {
        app.poll();
        let text = paint_text(&mut app, &ctx);
        if text.contains("最终任务结果：完成")
            && text.contains("准入状态：已准入")
            && text.contains("产物目录：")
            && text.contains("回执提示：核对产物目录和操作回执") { break text; }
        assert!(Instant::now() < deadline, "missing final result: {text}");
        std::thread::sleep(Duration::from_millis(2));
    };
    assert!(after_final.contains("最终任务结果：完成"), "missing final result: {after_final}");
    assert!(after_final.contains("准入状态：已准入"), "missing final admission: {after_final}");
    assert!(after_final.contains("产物目录："), "missing final artifact path: {after_final}");
    assert!(after_final.contains("回执提示：核对产物目录和操作回执"), "missing final receipt guidance: {after_final}");
    let reserved: i64 = db.query_row("SELECT count(*) FROM assignments WHERE released=0", [], |row| row.get(0)).unwrap();
    let done: i64 = db.query_row("SELECT count(*) FROM runs WHERE status='done'", [], |row| row.get(0)).unwrap();
    assert_eq!(reserved, 0);
    assert_eq!(done, 1);
}

#[cfg(feature = "gui")]
#[test]
fn summary_does_not_turn_error_or_model_finished_into_terminal_result() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let snapshot = (*service.snapshot()).clone();
    let ctx = eframe::egui::Context::default();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    projects.begin_live(71, id.clone());
    projects.apply_live(agentranch::core::service::LiveOutputEvent {
        request_id: 71,
        project_id: id.clone(),
        output: agentranch::core::live_output::LiveOutput::Error("transport interrupted".into()),
        received_at: Instant::now(),
        received_bytes: 0,
        truncated: false,
    });
    let error_text = paint_projects_text(&mut projects, &snapshot);
    assert!(error_text.contains("最终任务结果：尚未返回"), "transport error must not finalize summary: {error_text}");
    assert!(!error_text.contains("最终任务结果：失败"));
    projects.apply_live(agentranch::core::service::LiveOutputEvent {
        request_id: 71,
        project_id: id.clone(),
        output: agentranch::core::live_output::LiveOutput::ModelFinished,
        received_at: Instant::now(),
        received_bytes: 0,
        truncated: false,
    });
    let model_finished_text = paint_projects_text(&mut projects, &snapshot);
    assert!(model_finished_text.contains("最终任务结果：尚未返回"), "model finish must not finalize summary: {model_finished_text}");
    assert!(model_finished_text.contains("准入状态：尚未形成终态"));
    assert!(!model_finished_text.contains("准入状态：已准入"));
    drop(ctx);
    service.stop();
}

#[cfg(feature = "gui")]
fn output_frame(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
    ctx: &eframe::egui::Context,
    events: Vec<eframe::egui::Event>,
    receipts: &[(String, String)],
) -> String {
    output_frame_at(projects, snapshot, ctx, events, receipts, 750.)
}

/// `output_frame` 的高画面变体：展开「运行详情」后 SSE 卡片占位文案位置靠下，
/// 750 高会被 ScrollArea 剔除（只绘制裁剪矩形内控件），读不到占位文案。
#[cfg(feature = "gui")]
fn output_frame_at(
    projects: &mut desktop::projects::Projects,
    snapshot: &agentranch::core::service::AppSnapshot,
    ctx: &eframe::egui::Context,
    events: Vec<eframe::egui::Event>,
    receipts: &[(String, String)],
    height: f32,
) -> String {
    use eframe::egui;
    let mut out = ctx.run_ui(egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200., height))),
        events, ..Default::default()
    }, |ui| { projects.show(ui, snapshot, &desktop::pending::Pending::default(), receipts, false); });
    out.textures_delta.clear();
    out.shapes.iter().filter_map(|shape| match &shape.shape {
        egui::epaint::Shape::Text(text)
            if shape.clip_rect.intersects(egui::Rect::from_min_size(text.pos, text.galley.size())) => Some(text.galley.job.text.clone()),
        _ => None,
    }).collect::<Vec<_>>().join("\n")
}

#[cfg(feature = "gui")]
#[test]
fn output_area_is_visible_before_project_creation_and_submission() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let mut snapshot = (*service.snapshot()).clone();
    service.stop();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    projects.force_wizard_page_for_test(3); // 运行详情折叠固定在「4 结果」页（翻页向导 2026-12-29）
    let ctx = eframe::egui::Context::default();
    // 折叠 IA：未提交时输出区收进「运行详情」（一次点击可达、位置固定）；
    // 先断言折叠头在场且输出区收起，再模拟点击展开后读占位文案。
    let folded = output_frame_at(&mut projects, &snapshot, &ctx, vec![], &[], 3000.);
    assert!(folded.contains("运行详情"), "missing run-details fold: {folded}");
    assert!(!folded.contains("模型实时输出（SSE）"), "fold must hide output area: {folded}");
    click_run_details(&mut projects, &snapshot, &ctx);
    let idle = output_frame_at(&mut projects, &snapshot, &ctx, vec![], &[], 3000.);
    assert!(idle.contains("运行详情"), "missing run-details fold: {idle}");
    assert!(idle.contains("模型实时输出（SSE）"), "missing permanent output area: {idle}");
    assert!(idle.contains("尚未提交项目"), "must explain why no body exists: {idle}");
    assert!(!idle.contains("输出通道：已连接"));
    assert!(!idle.contains("正在接收模型实际输出"));
    snapshot.projects.clear();
    let welcome = output_frame_at(&mut projects, &snapshot, &ctx, vec![], &[], 3000.);
    assert!(welcome.contains("模型实时输出（SSE）"), "welcome must expose the output location: {welcome}");
    assert!(welcome.contains("新建项目并确认设计文档后"));
}

#[cfg(feature = "gui")]
#[test]
fn output_area_explains_missing_session_body_without_inviting_resubmission() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(true)), false);
    let request = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request).result.unwrap();
    let run_id = result["run_id"].as_str().unwrap();
    let base = (*wait_for_snapshot_run(&mut service, run_id)).clone();
    service.stop();
    for status in ["running", "done", "failed", "cancelled", "unknown"] {
        let mut snapshot = base.clone();
        snapshot.runs.iter_mut().find(|view| view.run.id == run_id).unwrap().run.status = status.into();
        let mut projects = desktop::projects::Projects::default();
        projects.selected = Some(id.clone()); // 无回放文案在项目详情的输出区里
        let text = paint_projects_expanded(&mut projects, &snapshot).0;
        assert!(text.contains("模型实时输出（SSE）"), "missing output area for {status}: {text}");
        assert!(text.contains("本次会话没有该任务的实时正文；不会回放历史输出"), "missing non-replay boundary for {status}: {text}");
        assert!(!text.contains("尚未提交项目"), "existing run must not invite resubmission: {text}");
        assert!(!text.contains("正在接收模型实际输出"));
    }
    let mut unrelated = base;
    unrelated.runs[0].run.template = "sum-v1".into();
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some(id.clone());
    let text = paint_projects_expanded(&mut projects, &unrelated).0;
    assert!(text.contains("尚未提交项目"), "unrelated template must not provide session history: {text}");
    assert!(!text.contains("本次会话没有该任务的实时正文"));
}

#[cfg(feature = "gui")]
#[test]
fn accepted_submit_selects_project_and_reveals_output_only_once() {
    use eframe::egui;
    let root = tempfile::tempdir().unwrap();
    let (mut service, id) = streaming_service(root.path(), Arc::new(AtomicBool::new(false)), false);
    let mut snapshot = (*service.snapshot()).clone();
    service.stop();
    let mut second = snapshot.projects[0].clone();
    second.id = "second-output-project".into();
    snapshot.projects.push(second);
    let mut projects = desktop::projects::Projects::default();
    projects.selected = Some("second-output-project".into());
    let ctx = egui::Context::default();
    let receipts = vec![("fixture receipt".into(), "long receipt line\n".repeat(150))];
    let wheel = |delta| vec![egui::Event::PointerMoved(egui::pos2(950., 650.)), egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point, delta: egui::vec2(0., delta), phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Wheel, modifiers: Default::default(),
    }];
    for _ in 0..4 { output_frame(&mut projects, &snapshot, &ctx, vec![], &receipts); }
    output_frame(&mut projects, &snapshot, &ctx, wheel(-700.), &receipts);
    let mut scrolled = String::new();
    for _ in 0..20 { scrolled = output_frame(&mut projects, &snapshot, &ctx, vec![], &receipts); }
    // The compact detail page fits one screen (secondary sections collapse), so
    // the previous scroll-away check no longer applies; the page must simply
    // stay stable across frames instead of snapping back to the top.
    assert!(scrolled.contains("模型实时输出（SSE）") || scrolled.contains("‹ 工作台"), "detail page must stay stable: {scrolled}");
    projects.begin_live(71, id.clone());
    assert_eq!(projects.selected.as_deref(), Some(id.as_str()), "accepted request must select its own project");
    let mut revealed = String::new();
    for _ in 0..4 { revealed = output_frame(&mut projects, &snapshot, &ctx, vec![], &receipts); }
    assert!(revealed.contains("模型实时输出（SSE）"), "accepted submit must reveal output: {revealed}");
    output_frame(&mut projects, &snapshot, &ctx, wheel(-700.), &receipts);
    for _ in 0..20 { scrolled = output_frame(&mut projects, &snapshot, &ctx, vec![], &receipts); }
    assert!(scrolled.contains("模型实时输出（SSE）"), "revealed output must remain visible without scroll resets: {scrolled}");
}

#[cfg(feature = "gui")]
fn egui_id(selector: &str) -> eframe::egui::Id {
    eframe::egui::Id::unique(("agentranch", "project-action", selector))
}

struct FixtureFactory { captured: Arc<Mutex<Option<Value>>>, calls: Arc<AtomicUsize>, outcome: FixtureOutcome }
impl GatewayTransportFactory for FixtureFactory {
    fn sum_transport(&self, _: SshGatewayConfig, _: agentranch::core::session_credentials::CredentialLease, _: Arc<AtomicBool>) -> Result<Box<dyn WorkerTransport>> { anyhow::bail!("sum transport not used") }
    fn project_transport(&self, _: SshGatewayConfig, _: agentranch::core::session_credentials::CredentialLease, _: Arc<AtomicBool>) -> Result<Box<dyn WorkerTransport>> {
        Ok(Box::new(TerminalTransport { captured: self.captured.clone(), calls: self.calls.clone(), outcome: self.outcome }))
    }
}

fn direct_service(root: &Path, factory: Arc<FixtureFactory>) -> ServiceHandle {
    ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: root.join("ui"), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: if root.join("bundle").exists() { root.join("bundle") } else { bundle(root) } }), factory, Arc::new(|| {}),
    ).unwrap()
}

fn activate_direct(service: &mut ServiceHandle) {
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    wait_for(service, activate).result.unwrap();
}

#[test]
fn offline_recovery_rebuilds_only_the_admitted_files_and_rejects_a_changed_package() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Files");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::Done });
    let mut service = direct_service(root.path(), factory.clone());
    activate_direct(&mut service);
    let submit = || UiCommand::ProjectWorkSubmit { project_id: id.clone() };
    let fault = state.join("artifacts");
    std::fs::write(&fault, b"fault").unwrap();
    let req = service.try_submit(submit()).unwrap();
    let error = wait_for(&mut service, req).result.unwrap_err();
    assert!(error.message.contains("物化"));
    // The blocked direct-progress projection (`pending_save`) publishes on a
    // loop tail after the Err receipt; wait for it instead of snapshotting once.
    let progress_deadline = Instant::now() + Duration::from_secs(5);
    let snapshot = loop {
        let snapshot = service.snapshot();
        let progress = snapshot.projects.iter().find(|project| project.id == id).and_then(|project| project.direct.as_ref());
        if progress.is_some_and(|progress| progress.pending_save.is_some() && progress.completed.is_empty()) { break snapshot; }
        assert!(Instant::now() < progress_deadline, "blocked submission did not record pending progress");
        std::thread::sleep(Duration::from_millis(5));
    };
    let progress = snapshot.projects.iter().find(|project| project.id == id).and_then(|project| project.direct.as_ref()).unwrap();
    assert!(progress.pending_save.is_some() && progress.completed.is_empty());
    assert_eq!(snapshot.gateways.iter().map(|gateway| gateway.used_slots).sum::<u32>(), 0);
    service.stop();
    drop(service);
    std::fs::rename(&fault, state.join("fault-fixture")).unwrap();
    let mut service = direct_service(root.path(), factory);
    let req = service.try_submit(submit()).unwrap();
    let first = wait_for(&mut service, req).result.unwrap();
    assert!(service.snapshot().gateways.iter().all(|view| !view.preflight_passed), "restart must not restore a submit-ready gateway");
    let dir = Path::new(first["artifact_dir"].as_str().unwrap());
    assert_eq!(std::fs::read(dir.join("index.html")).unwrap(), b"fixture artifact");
    std::fs::write(dir.join("index.html"), b"user edit").unwrap();
    std::fs::write(dir.join("extra.txt"), b"not admitted").unwrap();
    let req = service.try_submit(submit()).unwrap();
    let second = wait_for(&mut service, req).result.unwrap();
    let clean = Path::new(second["artifact_dir"].as_str().unwrap());
    assert!(!clean.join("extra.txt").exists());
    assert_eq!(std::fs::read(clean.join("index.html")).unwrap(), b"fixture artifact");
    assert_eq!(std::fs::read(dir.join("index.html")).unwrap(), b"user edit");
    let db = rusqlite::Connection::open(state.join("project-workflow/controller.sqlite")).unwrap();
    assert_eq!(db.execute("UPDATE direct_packages SET package=json_set(package,'$.files[0].path','other.txt')", []).unwrap(), 1);
    let req = service.try_submit(submit()).unwrap();
    assert!(wait_for(&mut service, req).result.is_err(), "file hashes alone cannot bind the admitted paths");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    service.stop();
}

#[test]
fn resume_remaining_steps_after_disconnect_restart_and_explicit_abandonment() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(&root.path().join("ui")).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id,
        "# Library\n\n| 文件 | 职责 |\n| --- | --- |\n| index.html | 页面 |\n| css/style.css | 样式 |\n| js/app.js | 逻辑 |\n");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let captured = Arc::new(Mutex::new(None));
    let factory = Arc::new(FixtureFactory { captured: captured.clone(), calls: calls.clone(), outcome: FixtureOutcome::DisconnectSecond });
    let submit = || UiCommand::ProjectWorkSubmit { project_id: id.clone() };
    let mut service = direct_service(root.path(), factory.clone());
    activate_direct(&mut service);
    let request_id = service.try_submit(submit()).unwrap();
    let interrupted = wait_for(&mut service, request_id).result.unwrap();
    assert_eq!(interrupted["status"], "unknown");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let run_id = interrupted["run_id"].as_str().unwrap();
    // The second exchange is the second planned file; the first step's file is
    // carried in full as untrusted data, not truncated into the description.
    let second = captured.lock().unwrap().clone().unwrap();
    assert_eq!(second["target_task"], second["tasks"][1]["id"]);
    assert_eq!(second["target_path"], "css/style.css");
    assert_eq!(second["completed_files"][0]["path"], "index.html");
    assert_eq!(second["completed_files"][0]["content"], "fixture artifact");
    assert!(!second["tasks"][1]["description"].as_str().unwrap().contains("fixture artifact"));
    service.stop();
    drop(service);
    let mut service = direct_service(root.path(), factory);
    let prepare = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, prepare).result.is_err(), "restart must not bypass a held slot");
    assert!(service.snapshot().gateways.iter().all(|view| !view.preflight_passed), "restart must not restore a submit-ready gateway");
    wait_for_run_status(&mut service, run_id, "unknown");
    abandon_unknown_run(&mut service, run_id);
    activate_direct(&mut service);
    let request_id = service.try_submit(submit()).unwrap();
    let result = wait_for(&mut service, request_id).result.unwrap();
    assert_eq!(result["status"], "done");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    let dir = Path::new(result["artifact_dir"].as_str().unwrap());
    for name in ["index.html", "css/style.css", "js/app.js"] {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"fixture artifact");
    }
    assert_eq!(result["steps_completed"], 3);
    assert_eq!(result["steps_total"], 3);
    let duplicate = service.try_submit(submit()).unwrap();
    let _ = wait_for(&mut service, duplicate);
    assert_eq!(calls.load(Ordering::SeqCst), 4, "admitted steps must not be rerun");
    service.stop();
}

#[test]
fn proven_retryable_failure_retries_automatically_once_and_completes() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(&root.path().join("ui")).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Build a library");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut service = direct_service(root.path(), Arc::new(FixtureFactory {
        captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::FailOnce,
    }));
    activate_direct(&mut service);
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap();
    assert_eq!(result["status"], "done", "a proven retryable failure is retried without a click");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let new_run_id = result["run_id"].as_str().unwrap().to_owned();
    assert!(Path::new(result["artifact_dir"].as_str().unwrap()).join("index.html").is_file());
    let snapshot = wait_for_run_status(&mut service, &new_run_id, "done");
    assert_eq!(snapshot.runs.len(), 2, "the failed run is kept as evidence");
    let failed = snapshot.runs.iter().find(|view| view.run.status == "failed").expect("failed run evidence");
    assert_eq!(failed.run.detail["retry_safe"], true);
    assert!(failed.run.detail["exit_proof"]["owner_evidence"].is_object());
    assert!(failed.run.detail["reason"].as_str().unwrap_or_default().contains("code=model_stream"));
    let progress = snapshot.projects.iter().find(|project| project.id == id).and_then(|project| project.direct.clone()).unwrap();
    assert_eq!(progress.completed.len(), 1);
    assert!(progress.failed.is_none());
    assert_eq!(progress.step_attempts.get("step-1"), Some(&2));
    assert_eq!(progress.project_requests, 2);
    // The superseded failed run no longer accepts a manual retry.
    let retry = service.try_submit(UiCommand::Retry { run_id: failed.run.id.clone(), attempt: 1 }).unwrap();
    assert!(wait_for(&mut service, retry).result.is_err(), "a retried run cannot be retried again as the current step");
    service.stop();
}

#[test]
fn retryable_failure_stops_after_one_automatic_retry() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(&root.path().join("ui")).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Build a library");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut service = direct_service(root.path(), Arc::new(FixtureFactory {
        captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::FailTwice,
    }));
    activate_direct(&mut service);
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "exactly the first attempt plus one automatic retry");
    let run_id = result["run_id"].as_str().unwrap().to_owned();
    let snapshot = wait_for_run_status(&mut service, &run_id, "failed");
    let progress = snapshot.projects.iter().find(|project| project.id == id).and_then(|project| project.direct.clone()).unwrap();
    assert_eq!(progress.failed.as_ref().and_then(|failure| failure.code.as_deref()), Some("model_stream"));
    assert_eq!(progress.step_attempts.get("step-1"), Some(&2));
    assert_eq!(progress.project_requests, 2);
    let again = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let blocked = wait_for(&mut service, again).result.unwrap_err();
    assert!(blocked.message.contains("本步已有失败记录"), "an exhausted step waits for an explicit retry: {blocked:?}");
    service.stop();
}

#[test]
fn non_retryable_failure_is_not_retried_automatically() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(&root.path().join("ui")).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Build a library");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut service = direct_service(root.path(), Arc::new(FixtureFactory {
        captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::FailHttp,
    }));
    activate_direct(&mut service);
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "401/403/404 must not send a second request");
    let run_id = result["run_id"].as_str().unwrap().to_owned();
    let snapshot = wait_for_run_status(&mut service, &run_id, "failed");
    let progress = snapshot.projects.iter().find(|project| project.id == id).and_then(|project| project.direct.clone()).unwrap();
    assert_eq!(progress.failed.as_ref().and_then(|failure| failure.code.as_deref()), Some("model_http"));
    service.stop();
}

#[test]
fn consecutive_length_failures_stop_after_one_retry() {
    let root = tempfile::tempdir().unwrap();
    let mut projects = Projects::open(&root.path().join("ui")).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id, "# Build a library");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let mut service = direct_service(root.path(), Arc::new(FixtureFactory {
        captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::FailLengthTwice,
    }));
    activate_direct(&mut service);
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let run_id = result["run_id"].as_str().unwrap().to_owned();
    let snapshot = wait_for_run_status(&mut service, &run_id, "failed");
    let progress = snapshot.projects.iter().find(|project| project.id == id).and_then(|project| project.direct.clone()).unwrap();
    assert_eq!(progress.failed.as_ref().and_then(|failure| failure.code.as_deref()), Some("model_length"));
    assert_eq!(progress.previous_failure_code.as_deref(), Some("model_length"));
    let retry = service.try_submit(UiCommand::Retry { run_id, attempt: 1 }).unwrap();
    let blocked = wait_for(&mut service, retry).result.unwrap_err();
    assert!(blocked.message.contains("连续两次因 token 上限"), "two consecutive length stops must not be retried: {blocked:?}");
    service.stop();
}

#[test]
fn activated_direct_submit_captures_stored_identity_and_materializes_admitted_fixture_artifact() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let text = "# Confirmed direct work\nThe stored text must reach project-work-v1.\n";
    let document = import_and_confirm(&mut projects, &id, text);
    drop(projects);
    let captured = Arc::new(Mutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured: captured.clone(), calls: calls.clone(), outcome: FixtureOutcome::Done });
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}),
        Box::new(FixtureProvisioner { bundle: bundle(root.path()) }),
        factory,
        Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap();
    assert_eq!(result["status"], "done", "fixture result: {result}");
    assert_eq!(result["project_id"], id);
    assert_eq!(result["document_version"], document.version);
    assert_eq!(result["document_sha256"], document.sha256);
    let captured = captured.lock().unwrap().clone().expect("transport must receive signed project work");
    assert_eq!(captured["schema"], "project-work/1");
    assert_eq!(captured["project_id"], id);
    assert_eq!(captured["document"]["version"], document.version);
    assert_eq!(captured["document"]["sha256"], document.sha256);
    assert_eq!(captured["document"]["text"], text);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let artifact_dir = result["artifact_dir"].as_str().expect("admitted fixture must materialize artifact");
    assert_eq!(std::fs::read(Path::new(artifact_dir).join("index.html")).unwrap(), b"fixture artifact");
    let snapshot = wait_for_admitted_snapshot(&mut service, result["run_id"].as_str().expect("run id"), "done", true);
    let run = snapshot.runs.iter().find(|run| run.run.id == result["run_id"]).unwrap();
    assert_eq!(run.run.status, "done");
    assert_eq!(run.run.detail["owner_admission"], "admitted");
    assert!(run.run.detail["exit_proof"].is_object());
    assert_eq!(run.run.detail["artifact_dir"], result["artifact_dir"]);
    assert!(!result["slot_reserved"].as_bool().unwrap());
    let diag = std::fs::read_to_string(state.join("manager-diag.log")).unwrap();
    assert!(diag.lines().any(|line| line.contains("\tartifact_materialized\t") && line.contains(&format!("run_id={}", result["run_id"].as_str().unwrap()))), "direct project-work must record artifact materialization: {diag}");
    service.stop();
}

#[test]
fn activated_submit_with_eof_remains_unknown_and_retains_assignment() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let _ = import_and_confirm(&mut projects, &id, "# Confirmed\nEOF must not become success.\n");
    drop(projects);
    let captured = Arc::new(Mutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured, calls: calls.clone(), outcome: FixtureOutcome::Eof });
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: bundle(root.path()) }), factory, Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());
    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap();
    assert_eq!(result["status"], "unknown");
    assert!(result["slot_reserved"].as_bool().unwrap());
    assert!(result.get("artifact_dir").is_none(), "EOF cannot materialize an unadmitted artifact");
    let snapshot = wait_for_run_status(&mut service, result["run_id"].as_str().unwrap(), "unknown");
    let run = snapshot.runs.iter().find(|run| run.run.id == result["run_id"]).unwrap();
    assert_eq!(run.run.status, "unknown");
    assert_ne!(run.run.detail["owner_admission"], "admitted");
    assert_eq!(snapshot.gateways.iter().map(|gateway| gateway.used_slots).sum::<u32>(), 1, "unknown run retains its assignment");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    service.stop();
}

#[test]
fn project_work_submit_clears_expired_credentials_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let _ = import_and_confirm(&mut projects, &id, "# Confirmed\nExpired credentials must block dispatch.\n");
    drop(projects);

    let now = Arc::new(AtomicU64::new(1_000));
    let factory = Arc::new(FixtureFactory { captured: Arc::new(Mutex::new(None)), calls: Arc::new(AtomicUsize::new(0)), outcome: FixtureOutcome::Done });
    let clock = {
        let now = now.clone();
        Arc::new(move || now.load(Ordering::SeqCst))
    };
    let before_work_registration = {
        let now = now.clone();
        Arc::new(move || now.store(2_801, Ordering::SeqCst))
    };
    let mut service = ServiceHandle::spawn_with_clock_provisioner_factory_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), clock, Box::new(FixtureProvisioner { bundle: bundle(root.path()) }), factory, before_work_registration,
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());
    now.store(2_801, Ordering::SeqCst);

    let submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let result = wait_for(&mut service, submit).result.unwrap_err();
    assert_eq!(result.code, "project_work_blocked");
    assert!(result.message.contains("凭据") || result.message.contains("Worker"), "expired credentials must be explained: {result:?}");
    assert!(service.snapshot().runs.is_empty(), "expired credentials must block before Store dispatch");
    assert!(service.snapshot().gateways.iter().all(|gateway| !gateway.credentials_available), "expired credentials must be cleared synchronously");
    service.stop();
}

#[test]
fn project_work_submit_with_no_available_slot_does_not_leave_queued_orphan_run() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let first = create_project(&mut projects);
    let second = create_project(&mut projects);
    let _ = import_and_confirm(&mut projects, &first, "# First\nThis run retains its slot after EOF.\n");
    let _ = import_and_confirm(&mut projects, &second, "# Second\nThis submit must be rejected while the slot is retained.\n");
    drop(projects);

    let captured = Arc::new(Mutex::new(None));
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured, calls: calls.clone(), outcome: FixtureOutcome::Eof });
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: bundle(root.path()) }), factory, Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());

    let first_submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: first.clone() }).unwrap();
    let first_result = wait_for(&mut service, first_submit).result.unwrap();
    assert_eq!(first_result["status"], "unknown");
    assert!(first_result["slot_reserved"].as_bool().unwrap());

    // B5 queueing semantics: a full slot no longer fast-fails the second
    // project; the placement receipt acknowledges the queued start, and the
    // start itself cannot fire while the EOF run keeps holding its slot.
    let second_submit = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: second.clone() }).unwrap();
    let placement = wait_for_placement(&mut service, second_submit);
    assert_eq!(placement["status"], "queued", "slot exhaustion must queue, not fast-fail: {placement}");

    let snapshot = wait_for_run_status(&mut service, first_result["run_id"].as_str().expect("run id"), "unknown");
    assert_eq!(snapshot.runs.len(), 1, "a queued submission must not leave a queued Store run");
    assert_eq!(snapshot.runs[0].run.status, "unknown");
    assert_eq!(snapshot.runs[0].run.detail["project_work"]["project_id"], first);
    // A grace window: nothing may dispatch the queued start while the slot is
    // still held, and no terminal receipt may appear for the queued project.
    std::thread::sleep(Duration::from_millis(300));
    pool_receipts(&mut service);
    assert!(take_receipt(second_submit, true).is_none(), "a queued submission behind a held slot must not produce a terminal receipt");
    assert_eq!(service.snapshot().runs.len(), 1, "the queue must not dispatch while the slot is held");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the queued project must not reach transport");
    // B6: the queued project must be projected on the snapshot so the project
    // page can show the queue hint instead of a bare disabled button.
    assert!(service.snapshot().queued_projects.contains(&second), "the queued project must appear in snapshot.queued_projects: {:?}", service.snapshot().queued_projects);
    service.stop();
}

/// A real-mode service whose Worker transport returns no terminal evidence, so
/// every submitted project ends `unknown` and keeps its slot.
fn unknown_holding_service(root: &Path) -> (ServiceHandle, String, Arc<AtomicUsize>) {
    let state = root.join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    let _ = import_and_confirm(&mut projects, &id, "# Confirmed\nAbandon must free the Worker for re-preparation.\n");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::Eof });
    let mut service = ServiceHandle::spawn_with_test_work_registration_hook(
        ServiceOptions { mode: Mode::Real, state_dir: state, worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), Box::new(FixtureProvisioner { bundle: bundle(root) }), factory, Arc::new(|| {}),
    ).unwrap();
    let activate = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    assert!(wait_for(&mut service, activate).result.is_ok());
    (service, id, calls)
}

// `unfinished` feeds the Worker replacement gate and the close confirmation.
// An abandoned run stays in the ledger as a record but is finished work.
#[test]
fn abandoned_run_is_finished_work_in_its_own_ledger() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id, _) = unknown_holding_service(root.path());
    let run_id = submit_until_unknown(&mut service, &id);
    let held = wait_for_run_status(&mut service, &run_id, "unknown");
    assert_eq!(held.unfinished, 1, "control: an unknown run is unfinished work");
    assert_eq!(held.gateways.iter().map(|gateway| gateway.used_slots).sum::<u32>(), 1, "control: an unknown run holds its slot");
    assert!(held.runs[0].can_abandon, "control: an unknown run offers the abandon recovery");

    abandon_unknown_run(&mut service, &run_id);
    let abandoned = wait_for_run_status(&mut service, &run_id, "abandoned");
    assert_eq!(abandoned.runs.len(), 1, "the ledger must keep the abandoned run as a record");
    assert!(!abandoned.runs[0].can_abandon, "an abandoned run cannot be abandoned twice");
    assert_eq!(abandoned.gateways.iter().map(|gateway| gateway.used_slots).sum::<u32>(), 0, "an abandoned run holds no slot");
    assert_eq!(abandoned.unfinished, 0, "an abandoned run is finished work, not unfinished: {:?}", abandoned.runs[0].run.status);
    service.stop();
}

#[test]
fn abandoned_run_waits_gateway_timeout_plus_30_before_a_new_run() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id, _) = unknown_holding_service(root.path());
    let run_id = submit_until_unknown(&mut service, &id);
    abandon_unknown_run(&mut service, &run_id);
    wait_for_run_status(&mut service, &run_id, "abandoned");

    let blocked = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let blocked = wait_for(&mut service, blocked).result.unwrap_err();
    assert!(blocked.message.contains("等待 Worker 上的旧任务结束"), "immediate resubmit must wait for the old child: {blocked:?}");

    let state = root.path().join("ui");
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&state).unwrap().unwrap();
    let db = rusqlite::Connection::open(
        ledger.output_dir.unwrap().join("controller-state/controller.sqlite"),
    ).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    let body: String = db.query_row("SELECT body FROM runs WHERE id=?1", [&run_id], |row| row.get(0)).unwrap();
    let mut value: Value = serde_json::from_str(&body).unwrap();
    value["detail"]["assigned_at"] = json!(0);
    db.execute("UPDATE runs SET body=?1 WHERE id=?2", rusqlite::params![serde_json::to_string(&value).unwrap(), run_id]).unwrap();
    drop(db);

    let again = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id }).unwrap();
    let result = wait_for(&mut service, again).result.unwrap();
    assert_ne!(result["run_id"].as_str(), Some(run_id.as_str()), "after the wait the project must dispatch a new run");
    service.stop();
}

// §6.4 派发前落盘 five reconciliation cases, case 5: the checkpoint marks the
// step running but the ledger has no assignment record for that dispatch, so
// no start frame can ever have left this controller. The submit gate must
// redispatch instead of erroring on the missing record forever.
#[test]
fn a_dispatch_with_no_assignment_record_is_reconciled_as_redispatchable() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id,
        "# Library\n\n| 文件 | 职责 |\n| --- | --- |\n| index.html | 页面 |\n| css/style.css | 样式 |\n| js/app.js | 逻辑 |\n");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::DisconnectSecond });
    let mut service = direct_service(root.path(), factory);
    activate_direct(&mut service);
    let request_id = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let interrupted = wait_for(&mut service, request_id).result.unwrap();
    assert_eq!(interrupted["status"], "unknown");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let run_id = interrupted["run_id"].as_str().unwrap().to_owned();
    // Fault injection (precedent: the direct_packages tamper test below): drop
    // the dispatch's assignment record while the checkpoint still says running.
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&state).unwrap().unwrap();
    let db = rusqlite::Connection::open(ledger.output_dir.unwrap().join("controller-state/controller.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(db.execute("DELETE FROM assignments WHERE run=?1", [&run_id]).unwrap(), 1);
    drop(db);
    let request_id = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request_id).result.unwrap();
    assert_eq!(result["status"], "done");
    assert_eq!(calls.load(Ordering::SeqCst), 4, "only the two remaining steps may reach transport");
    let dir = Path::new(result["artifact_dir"].as_str().unwrap());
    for name in ["index.html", "css/style.css", "js/app.js"] {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"fixture artifact");
    }
    service.stop();
}

// §6.4 文档中途被改: the project continues on the document version it was
// submitted with; a newer confirmed version only affects a new submission and
// the project page says so. §6.6: after the hanging run is abandoned, the new
// run stays on the same document version and finishes the remaining steps.
#[test]
fn a_newer_confirmed_document_is_reported_and_never_hijacks_the_running_submission() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let mut projects = Projects::open(&state).unwrap();
    let id = create_project(&mut projects);
    import_and_confirm(&mut projects, &id,
        "# Library\n\n| 文件 | 职责 |\n| --- | --- |\n| index.html | 页面 |\n| css/style.css | 样式 |\n| js/app.js | 逻辑 |\n");
    drop(projects);
    let calls = Arc::new(AtomicUsize::new(0));
    let factory = Arc::new(FixtureFactory { captured: Arc::new(Mutex::new(None)), calls: calls.clone(), outcome: FixtureOutcome::DisconnectSecond });
    let mut service = direct_service(root.path(), factory);
    activate_direct(&mut service);
    let request_id = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let interrupted = wait_for(&mut service, request_id).result.unwrap();
    assert_eq!(interrupted["status"], "unknown");
    let run_id = interrupted["run_id"].as_str().unwrap().to_owned();
    abandon_unknown_run(&mut service, &run_id);
    // ProjectImport refuses to replace a document while a step is active, so
    // the mid-flight change lands here: the submission is paused at a step
    // boundary with two steps still owed, exactly the §6.4 case.
    let v2 = root.path().join("design-v2.md");
    std::fs::write(&v2, "# Library v2\n\n| 文件 | 职责 |\n| --- | --- |\n| other.md | 其他 |\n").unwrap();
    let imported = service.try_submit(UiCommand::ProjectImport { project_id: id.clone(), path: v2 }).unwrap();
    wait_for(&mut service, imported).result.unwrap();
    let document_deadline = Instant::now() + Duration::from_secs(5);
    let document = loop {
        let snapshot = service.snapshot();
        if let Some(document) = snapshot
            .projects
            .iter()
            .find(|p| p.id == id)
            .and_then(|p| p.document.clone())
            .filter(|document| document.version == 2)
        {
            break document;
        }
        assert!(Instant::now() < document_deadline, "the published project snapshot must expose imported document version 2");
        std::thread::sleep(Duration::from_millis(5));
    };
    let confirmed = service.try_submit(UiCommand::ProjectConfirm { project_id: id.clone(), version: document.version, sha256: document.sha256 }).unwrap();
    wait_for(&mut service, confirmed).result.unwrap();
    // The published snapshot refreshes at the loop tail, after the receipt;
    // poll like every other cross-thread assertion in this file.
    let hint_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = service.snapshot();
        if snapshot.projects.iter().find(|p| p.id == id).is_some_and(|p| p.newer_document) { break; }
        assert!(Instant::now() < hint_deadline, "the project page must report the newer confirmed version");
        std::thread::sleep(Duration::from_millis(5));
    }
    // §6.6: the old run's child may still hold the Worker lock; rewind its
    // assignment time so the wait has elapsed (precedent: the §6.6 wait test).
    let ledger = agentranch::core::provision_ledger::ProvisionLedger::load(&state).unwrap().unwrap();
    let db = rusqlite::Connection::open(ledger.output_dir.unwrap().join("controller-state/controller.sqlite")).unwrap();
    db.busy_timeout(Duration::from_secs(2)).unwrap();
    let body: String = db.query_row("SELECT body FROM runs WHERE id=?1", [&run_id], |row| row.get(0)).unwrap();
    let mut value: Value = serde_json::from_str(&body).unwrap();
    value["detail"]["assigned_at"] = json!(0);
    db.execute("UPDATE runs SET body=?1 WHERE id=?2", rusqlite::params![serde_json::to_string(&value).unwrap(), run_id]).unwrap();
    drop(db);
    let request_id = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let result = wait_for(&mut service, request_id).result.unwrap();
    assert_eq!(result["status"], "done");
    assert_eq!(result["document_version"], interrupted["document_version"], "the submission stays on its pinned document version");
    assert_eq!(calls.load(Ordering::SeqCst), 4, "only the two remaining v1 steps may reach transport");
    let dir = Path::new(result["artifact_dir"].as_str().unwrap());
    for name in ["index.html", "css/style.css", "js/app.js"] {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"fixture artifact");
    }
    assert!(!dir.join("other.md").exists(), "the pinned submission must not produce the newer version's files");
    service.stop();
}

// Observed 2026-12-14 12:11: a run was abandoned (slot released) and every
// later "准备 Worker" in that session was still refused with
// "当前 Worker 仍占用任务名额" until the workbench was restarted.
#[test]
fn abandoning_the_unknown_run_lets_the_worker_be_reprepared_in_the_same_session() {
    let root = tempfile::tempdir().unwrap();
    let (mut service, id, calls) = unknown_holding_service(root.path());
    let state = root.path().join("ui");
    let run_id = submit_until_unknown(&mut service, &id);

    // Negative control: while the unknown run still holds its slot, the
    // connection must not be replaced.
    let refused = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    let refused = wait_for(&mut service, refused).result.unwrap_err();
    assert_eq!(refused.code, "provision_error");
    assert!(refused.message.contains("仍占用任务名额"), "slot must still be held before abandon: {refused:?}");

    abandon_unknown_run(&mut service, &run_id);

    let reprepare = service.try_submit(UiCommand::ProvisionWorker { request: request() }).unwrap();
    let reprepared = wait_for(&mut service, reprepare).result;
    assert!(reprepared.is_ok(), "an abandoned run must not block re-preparing the Worker: {reprepared:?}");
    // A refused replacement is Manager-local and used to leave no trace at all;
    // the log must now tell the two attempts apart.
    let diag = std::fs::read_to_string(state.join("manager-diag.log")).unwrap();
    let refused: Vec<&str> = diag.lines().filter(|line| line.contains("\tprovision_refused\t")).collect();
    assert_eq!(refused.len(), 1, "only the pre-abandon attempt may be refused: {diag}");
    assert!(refused[0].contains("unfinished=1"), "the refusal must say what still held the slot: {refused:?}");
    let replaced: Vec<&str> = diag.lines().filter(|line| line.contains("\tgateway_replaced\t")).collect();
    assert_eq!(replaced.len(), 1, "exactly the post-abandon attempt may replace the connection: {diag}");
    assert!(replaced[0].contains("ledger_idle=true") && replaced[0].contains("session_expired=false"), "the replacement after abandon must be recorded as ledger-idle: {replaced:?}");
    let snapshot = service.snapshot();
    assert!(snapshot.runs.is_empty(), "the re-prepared Worker starts a fresh isolated ledger: {:?}", snapshot.runs.iter().map(|view| &view.run.status).collect::<Vec<_>>());
    assert_eq!(snapshot.gateways.iter().map(|gateway| gateway.used_slots).sum::<u32>(), 0, "an abandoned run holds no slot");
    assert_eq!(snapshot.unfinished, 0, "an abandoned run is finished work");
    assert!(snapshot.gateways.iter().any(|gateway| gateway.preflight_passed));

    let again = service.try_submit(UiCommand::ProjectWorkSubmit { project_id: id.clone() }).unwrap();
    let again = wait_for(&mut service, again).result.unwrap();
    assert_eq!(again["status"], "unknown", "control: the unchanged fixture still yields no terminal evidence");
    assert_ne!(again["run_id"], run_id, "the project must dispatch as a new run");
    assert_eq!(calls.load(Ordering::SeqCst), 2, "the project must reach transport again");
    service.stop();
}


