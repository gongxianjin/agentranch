//! Production manager config/Store with an offline transport seam; no SSH or GUI process.
use agentranch::{config::Actor, core::{ssh_gateway::{TransportOutput,WorkerTransport}, ssh_manager::SshManager}};
use serde_json::json;

struct NoRemote { calls:usize }
impl WorkerTransport for NoRemote {
    fn exchange(&mut self,request:&[u8],_:u64)->anyhow::Result<TransportOutput> {
        self.calls+=1;
        let value:serde_json::Value=serde_json::from_slice(request)?;
        assert_eq!(value["payload"]["worker_id"],"B");
        assert_eq!(value["payload"]["worker_artifact_sha256"],"ab".repeat(32));
        Ok(TransportOutput{stdout:vec![],stderr:b"offline-disconnect".to_vec(),exit_code:Some(255),failure:Some("offline disconnect".into())})
    }
}
fn fixture()->(tempfile::TempDir,std::path::PathBuf) {
    let root=tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("test.key"),"07".repeat(32)).unwrap();
    let controller=json!({"schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":"manager-test","state_dir":"state",
        "nodes":[{"id":"B","address":"B","key_file":"test.key","slots":1,"templates":["sum-v1"],"admitted":true}]});
    std::fs::write(root.path().join("controller.json"),serde_json::to_vec(&controller).unwrap()).unwrap();
    let config=json!({"schema":"native-ssh-gateway/1","deployment":"manager-test","worker_id":"B","host":"b.example","port":22,"user":"worker",
        "known_hosts":"known_hosts","identity_file":"id_ed25519","key_file":"test.key","controller_config":"controller.json","state_dir":"state",
        "remote_worker":"/home/worker/aw-cli","remote_config":"/home/worker/worker.json","artifact_sha256":"ab".repeat(32),"artifact_bytes":123,"timeout_secs":1});
    let path=root.path().join("gateway.json");
    std::fs::write(&path,serde_json::to_vec(&config).unwrap()).unwrap();
    (root,path)
}
#[test]
fn config_to_gateway_uses_real_ledger_and_retains_unknown_reservation() {
    let(root,path)=fixture();
    let mut manager=SshManager::open(&path).unwrap();
    let mut wire=NoRemote{calls:0};
    let result=manager.dispatch_with_transport(&Actor::Local("manager".into()),&mut wire,100).unwrap();
    assert_eq!(wire.calls,1);
    assert_eq!(result.status,"unknown");
    assert!(result.slot_reserved);
    let runs=manager.runs().unwrap();
    assert_eq!(runs.len(),1);
    assert_eq!(runs[0].status,"unknown");
    assert_eq!(runs[0].execution_identity("manager-test").unwrap().artifact_sha256,Some("ab".repeat(32)));
    assert!(root.path().join("state/controller.sqlite").is_file());
    assert!(SshManager::open(&path).is_err(),"second controller must not open same ledger");
}

#[test]
fn read_ledger_opens_a_lock_free_copy_of_the_worker_ledger() {
    let (root, path) = fixture();
    let mut manager=SshManager::open(&path).unwrap();
    let (config,ledger)=SshManager::read_ledger(&path).unwrap();
    assert_eq!(config.worker_id,manager.config().worker_id.clone());
    assert_eq!(config.host,manager.config().host.clone());
    let mut wire=NoRemote{calls:0};
    let result=manager.dispatch_with_transport(&Actor::Local("manager".into()),&mut wire,100).unwrap();
    let run=ledger.run(&result.run_id).unwrap();
    assert_eq!(run.status,"unknown","the copy reads the same WAL ledger the manager writes");
    assert_eq!(ledger.used_slots_of(&config.worker_id).unwrap(),1,"unreleased assignment visible through the copy");
    let _=root;
}
#[test]
fn existing_queued_run_is_not_assigned_in_place_of_current_dispatch() {
    use agentranch::{config::{Config,NodeSpec},core::store::Store};
    let(root,path)=fixture();
    let controller:Config=serde_json::from_slice(&std::fs::read(root.path().join("controller.json")).unwrap()).unwrap();
    let state=controller.prepare_state(root.path()).unwrap();
    let nodes:Vec<NodeSpec>=controller.load_nodes(root.path()).unwrap();
    let mut store=Store::open(&state.join("controller.sqlite"),"manager-test",&nodes).unwrap();
    let old=store.dispatch(&Actor::Local("old-owner".into()),"sum-v1",90).unwrap();
    drop(store);
    let mut manager=SshManager::open(&path).unwrap();
    let mut wire=NoRemote{calls:0};
    let result=manager.dispatch_with_transport(&Actor::Local("new-owner".into()),&mut wire,100);
    assert!(result.is_ok(),"current dispatch must not assign the old queue: {result:?}");
    assert_eq!(wire.calls,1);
    assert_eq!(manager.runs().unwrap().into_iter().find(|run|run.id==old.id).unwrap().status,"queued");
}
#[test]
fn background_service_loads_pinned_worker_without_starting_transport() {
    use agentranch::{config::Mode,core::service::{ServiceHandle,ServiceOptions,UiCommand}};
    use std::{sync::Arc,time::{Duration,Instant}};
    let(root,path)=fixture();
    let mut service=ServiceHandle::spawn(ServiceOptions{mode:Mode::Real,state_dir:root.path().join("ui"),worker_exe:"unused.exe".into(),gateway_key:None,gateway_model_token:None,remote_sessions:None},Arc::new(||{})).unwrap();
    let request=service.try_submit(UiCommand::GatewayConfigure{config_path:path}).unwrap();
    let until=Instant::now()+Duration::from_secs(3);
    loop {
        if let Some(reply)=service.drain_results().into_iter().find(|reply|reply.request_id==request) {
            let result=reply.result.unwrap();
            assert_eq!(result["worker_id"],"B");
            assert_eq!(result["remote_verified"],false);
            break;
        }
        assert!(Instant::now()<until,"configure did not return");
        std::thread::sleep(Duration::from_millis(10));
    }
    let snapshot=service.snapshot();
    let gateway=snapshot.gateways.iter().find(|g| g.worker_id=="B").expect("configured worker must reach UI snapshot");
    assert_eq!(gateway.worker_id,"B");
    assert!(!gateway.remote_verified);
    assert!(snapshot.runs.is_empty(),"configuration alone must not dispatch");
    service.stop();
}

// ---- B4: multi-worker provisioning (per-worker registry, credentials, snapshot) ----
use agentranch::{config::Mode, core::{provision::{ProvisionFailure, Provisioner, ProvisioningContext, ProvisionResult},
    service::{AppSnapshot, CommandResult, GatewayTransportFactory, ProvisionRequest, ServiceHandle, ServiceOptions, UiCommand},
    session_credentials::CredentialLease, ssh_gateway::SshGatewayConfig, worker_registry::{self, WorkerRegistration}}};
use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering}}, time::{Duration, Instant}};

fn bundle(root: &std::path::Path) -> PathBuf {
    use sha2::{Digest, Sha256};
    let sha = |raw: &[u8]| hex::encode(Sha256::digest(raw));
    let b = root.join("bundle"); std::fs::create_dir(&b).unwrap();
    for (name, raw) in [("aw-cli", &b"worker"[..]), ("libsqlite3.so.0", &b"loader"[..]),
        ("known_hosts", &b"synthetic-host-key\n"[..]),
        ("model.pem", &b"-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n"[..])] {
        std::fs::write(b.join(name), raw).unwrap();
    }
    let write = |name: &str, value: serde_json::Value| std::fs::write(b.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    write("assets.json", serde_json::json!({"schema":"worker-provision-assets/1","version":env!("CARGO_PKG_VERSION"),
        "worker":{"path":"aw-cli","bytes":6,"sha256":sha(b"worker")},"loader":{"path":"libsqlite3.so.0","bytes":6,"sha256":sha(b"loader")}}));
    write("provisioning-prerequisites.json", serde_json::json!({"schema":"worker-provision-prerequisites/1","asset_manifest":"assets.json",
        "asset_version":env!("CARGO_PKG_VERSION"),"known_hosts":"known_hosts","tls_certificate":"model.pem"}));
    b
}

/// Generates one validated worker per distinct request host, so a second
/// provision produces a second machine instead of overwriting the first.
struct MultiWorkerProvisioner { bundle: PathBuf, calls: Arc<AtomicUsize> }
impl Provisioner for MultiWorkerProvisioner {
    fn provision(&self, _: &ProvisionRequest) -> Result<ProvisionResult, ProvisionFailure> { panic!("Manager context required") }
    fn prerequisites_root(&self) -> Result<PathBuf, ProvisionFailure> { Ok(self.bundle.clone()) }
    fn provision_with_context(&self, request: &ProvisionRequest, context: &ProvisioningContext) -> Result<ProvisionResult, ProvisionFailure> {
        use sha2::{Digest, Sha256};
        let sha = |raw: &[u8]| hex::encode(Sha256::digest(raw));
        self.calls.fetch_add(1, Ordering::SeqCst);
        let worker_id = match request.host.as_str() {
            "192.0.2.10" => "worker-a".to_string(),
            "192.0.2.20" => "worker-b".to_string(),
            other => format!("worker-{}", other.replace('.', "-")),
        };
        let output = context.output_dir();
        std::fs::create_dir_all(output).unwrap();
        std::fs::write(output.join("protocol.key"), format!("{}\n", "70".repeat(32))).unwrap();
        let controller = serde_json::json!({"schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":"worker-test",
            "state_dir":output.join("controller-state"),"nodes":[{"id":worker_id,"address":format!("{}:22", request.host),"key_file":output.join("protocol.key"),
            "slots":1,"templates":["sum-v1","control-v1","project-work-v1"],"admitted":true,"healthy":false,"draining":false}]});
        let gateway = serde_json::json!({"schema":"native-ssh-gateway/1","deployment":"worker-test","worker_id":worker_id,"host":request.host,
            "port":22,"user":"operator","known_hosts":self.bundle.join("known_hosts"),"identity_file":output.join("ordinary-user-rsa"),
            "controller_config":output.join("controller.json"),"key_file":output.join("protocol.key"),"state_dir":output.join("gateway-state"),
            "remote_worker":"/home/operator/cross-runtime-test/aw-cli","remote_config":"/home/operator/cross-runtime-test/worker.json",
            "artifact_sha256":sha(b"worker"),"artifact_bytes":6,"timeout_secs":720,"launch_mode":"delegated-user-service",
            "expected_worker_timeout_secs":690,"remote_library_path":"/home/operator/cross-runtime-test/lib",
            "remote_library_sha256":sha(b"loader"),"remote_library_bytes":6});
        let worker = serde_json::json!({"schema":"native-worker-config/1","deployment":"worker-test","worker_id":worker_id,"key_file":"protocol.key",
            "cgroup_root":"/sys/fs/cgroup/user.slice/user-1007.slice/user@1007.service","cgroup_root_mode":"current-unit",
            "artifact_sha256":sha(b"worker"),"timeout_secs":690});
        let endpoint = serde_json::json!({"schema":"model-endpoint/1","base_url":"https://model.example","model":"test-model",
            "certificate_pem":"-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n","timeout_secs":660});
        for (name, value) in [("controller.json", controller), ("gateway.json", gateway), ("worker.json", worker), ("model-endpoint.json", endpoint)] {
            std::fs::write(output.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
        }
        let result = serde_json::json!({"schema":"worker-provision/1","status":"PASS_WORKER_PROVISION","preflight":true,
            "gateway_path":output.join("gateway.json"),"host":request.host,"worker_id":worker_id,
            "artifact_sha256":sha(b"worker"),"artifact_bytes":6,"attempt_id":context.attempt_id()});
        let raw = serde_json::to_vec(&result).unwrap();
        let key = &b"synthetic-private-key"[..];
        let mut frame = b"AW-WORKER-PROVISION-RESULT/1\n".to_vec();
        frame.extend_from_slice(&(raw.len() as u32).to_be_bytes()); frame.extend_from_slice(&raw);
        frame.extend_from_slice(&(key.len() as u32).to_be_bytes()); frame.extend_from_slice(key);
        agentranch::core::provision::decode_result_frame_in_dir_with_attempt(&frame, &request.root_password, &request.model_token, context)
            .map_err(|_| ProvisionFailure::new("fixture_invalid"))
    }
}

/// Offline dispatch seam: every exchange fails with exit proof, so the run
/// lands in `unknown` with its slot retained — busy without blocking the loop.
struct FailingTransport;
impl WorkerTransport for FailingTransport {
    fn exchange(&mut self, _: &[u8], _: u64) -> anyhow::Result<TransportOutput> {
        Ok(TransportOutput { stdout: vec![], stderr: b"offline-disconnect".to_vec(), exit_code: Some(255), failure: Some("offline disconnect".into()) })
    }
}
struct FailingFactory;
impl GatewayTransportFactory for FailingFactory {
    fn sum_transport(&self, _: SshGatewayConfig, _: CredentialLease, _: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> { Ok(Box::new(FailingTransport)) }
    fn project_transport(&self, _: SshGatewayConfig, _: CredentialLease, _: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> { Ok(Box::new(FailingTransport)) }
}

fn provision_request(host: &str) -> ProvisionRequest {
    ProvisionRequest { host: host.into(), root_user: "root".into(), root_password: b"root-secret".to_vec(),
        model_base_url: "https://model.example".into(), model_token: b"api-secret".to_vec(), model: "test-model".into() }
}

fn reply(service: &mut ServiceHandle, id: u64) -> CommandResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(r) = service.drain_results().into_iter().find(|r| r.request_id == id) { return r; }
        assert!(Instant::now() < deadline, "receipt timeout");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_snapshot(service: &mut ServiceHandle, check: impl Fn(&AppSnapshot) -> bool, what: &str) -> Arc<AppSnapshot> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let snap = service.snapshot();
        if check(&snap) { return snap; }
        assert!(Instant::now() < deadline, "snapshot condition not reached: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn settable_clock() -> (Arc<AtomicU64>, Arc<dyn Fn() -> u64 + Send + Sync>) {
    let now = Arc::new(AtomicU64::new(1_000));
    let clock = { let now = now.clone(); Arc::new(move || now.load(Ordering::SeqCst)) };
    (now, clock)
}

/// A hand-written valid gateway configuration for startup-recovery tests.
fn standalone_gateway(root: &std::path::Path, worker_id: &str, host: &str) -> PathBuf {
    let dir = root.join(format!("prep-{worker_id}"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("test.key"), "07".repeat(32)).unwrap();
    let controller = json!({"schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":"recovery-test",
        "state_dir":"controller-state",
        "nodes":[{"id":worker_id,"address":host,"key_file":"test.key","slots":1,"templates":["sum-v1","project-work-v1"],"admitted":true}]});
    std::fs::write(dir.join("controller.json"), serde_json::to_vec(&controller).unwrap()).unwrap();
    let config = json!({"schema":"native-ssh-gateway/1","deployment":"recovery-test","worker_id":worker_id,"host":host,"port":22,"user":"worker",
        "known_hosts":"known_hosts","identity_file":"id_ed25519","key_file":"test.key","controller_config":"controller.json","state_dir":"gateway-state",
        "remote_worker":"/home/worker/aw-cli","remote_config":"/home/worker/worker.json","artifact_sha256":"ab".repeat(32),"artifact_bytes":123,"timeout_secs":1});
    let path = dir.join("gateway.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    path
}

#[test]
fn second_worker_provision_does_not_touch_first_worker_slots_or_ledger() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let calls = Arc::new(AtomicUsize::new(0));
    let provisioner = MultiWorkerProvisioner { bundle: bundle(root.path()), calls: calls.clone() };
    let (_now, clock) = settable_clock();
    let mut service = ServiceHandle::spawn_with_clock_provisioner_and_factory(
        ServiceOptions { mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), clock, Box::new(provisioner), Arc::new(FailingFactory),
    ).unwrap();

    let first = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.10") }).unwrap();
    let first_reply = reply(&mut service, first).result;
    assert!(first_reply.is_ok(), "worker-a provision must succeed: {:?}", first_reply.as_ref().err());
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // worker-a takes a slot: an offline dispatch leaves an unknown run holding it.
    let doc = root.path().join("design.md");
    std::fs::write(&doc, "# 设计\n成都遛娃多机测试静态页。\n").unwrap();
    let dispatch = service.try_submit(UiCommand::GatewayDispatchProject { worker_id: "worker-a".into(), doc_path: doc }).unwrap();
    let dispatched = reply(&mut service, dispatch).result.unwrap();
    assert_eq!(dispatched["status"], "unknown");
    assert_eq!(dispatched["slot_reserved"], true);
    let run_id = dispatched["run_id"].as_str().unwrap().to_owned();

    // A DIFFERENT machine must be preparable while worker-a holds its slot.
    let second = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.20") }).unwrap();
    assert!(reply(&mut service, second).result.is_ok(),
        "provisioning a second machine must succeed while the first holds a slot");

    let snapshot = wait_snapshot(&mut service, |s|
        s.gateways.iter().any(|g| g.worker_id == "worker-b" && g.used_slots == 0)
            && s.gateways.iter().any(|g| g.worker_id == "worker-a"), "both workers projected");
    let a = snapshot.gateways.iter().find(|g| g.worker_id == "worker-a").expect("worker-a stays projected");
    assert_eq!(a.used_slots, 1, "worker-a's held slot must survive provisioning another machine");
    assert!(snapshot.gateways.iter().any(|g| g.worker_id == "worker-b" && g.used_slots == 0));
    assert!(snapshot.runs.iter().any(|view| view.run.id == run_id && view.run.status == "unknown"),
        "worker-a's run must stay visible in the merged ledger view");
    assert_eq!(worker_registry::count(&state), 2, "both machines are durably registered");
    assert_eq!(snapshot.provision_ledger.as_ref().and_then(|l| l.worker_id.clone()), Some("worker-b".into()),
        "the attempt ledger reflects the newest provisioning");
    service.stop();
}

#[test]
fn snapshot_projects_all_gateways_and_alias_is_least_loaded_ready() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let calls = Arc::new(AtomicUsize::new(0));
    let provisioner = MultiWorkerProvisioner { bundle: bundle(root.path()), calls: calls.clone() };
    let (_now, clock) = settable_clock();
    let mut service = ServiceHandle::spawn_with_clock_provisioner_and_factory(
        ServiceOptions { mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), clock, Box::new(provisioner), Arc::new(FailingFactory),
    ).unwrap();

    let first = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.10") }).unwrap();
    assert!(reply(&mut service, first).result.is_ok());
    let doc = root.path().join("design.md");
    std::fs::write(&doc, "# 设计\n别名切换测试静态页。\n").unwrap();
    let dispatch = service.try_submit(UiCommand::GatewayDispatchProject { worker_id: "worker-a".into(), doc_path: doc }).unwrap();
    let dispatched = reply(&mut service, dispatch).result.unwrap();
    let run_id = dispatched["run_id"].as_str().unwrap().to_owned();
    let second = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.20") }).unwrap();
    assert!(reply(&mut service, second).result.is_ok());

    let snapshot = wait_snapshot(&mut service, |s| s.gateways.len() == 2, "both workers projected");
    assert!(snapshot.gateways.iter().all(|g| g.preflight_passed), "freshly provisioned machines pass the preflight gate");
    let alias = snapshot.gateways.iter().min_by_key(|g| (g.used_slots, g.worker_id.clone())).expect("a machine is projected while machines exist");
    assert_eq!(alias.worker_id, "worker-b", "the least loaded (0 used slots) machine wins the UI selection");
    assert_eq!(alias.used_slots, 0);

    // Free worker-a: abandoning the unknown run releases its slot, and the
    // (0, 0) tie must break by worker_id — back to worker-a.
    let abandon = service.try_submit(UiCommand::RunAbandon { run_id: run_id.clone(), reason: "别名切换测试".into(), force: false, query_message_id: None }).unwrap();
    assert!(reply(&mut service, abandon).result.is_ok());
    let snapshot = wait_snapshot(&mut service, |s|
        s.gateways.iter().any(|g| g.worker_id == "worker-a" && g.used_slots == 0),
        "the least loaded machine must move to worker-a after the abandon");
    assert_eq!(snapshot.gateways.len(), 2, "both machines stay projected after the abandon");
    assert!(snapshot.gateways.iter().any(|g| g.worker_id == "worker-b"), "worker-b untouched by worker-a's abandon");
    service.stop();
}

#[test]
fn startup_recovers_registered_workers_and_skips_broken_one_with_diag() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let gateway_path = standalone_gateway(root.path(), "worker-a", "192.0.2.10");
    worker_registry::register(&state, "worker-a", &WorkerRegistration {
        gateway_config_path: gateway_path.clone(), artifact_sha256: "ab".repeat(32),
        host: "192.0.2.10".into(), registered_at: 100,
    }).unwrap();
    std::fs::create_dir_all(state.join("workers")).unwrap();
    std::fs::write(state.join("workers").join("worker-b.json"), b"{not valid json").unwrap();

    let mut service = ServiceHandle::spawn(ServiceOptions {
        mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(),
        gateway_key: None, gateway_model_token: None, remote_sessions: None,
    }, Arc::new(|| {})).unwrap();

    let snapshot = wait_snapshot(&mut service, |s| !s.gateways.is_empty(), "registered worker recovered");
    let recovered = snapshot.gateways.iter().find(|g| g.worker_id == "worker-a").expect("registered machine must be recovered");
    assert!(!recovered.credentials_available, "recovery restores configuration authority, never credentials");
    assert!(!recovered.preflight_passed, "recovered machines start this session without the preflight gate");
    assert_eq!(recovered.used_slots, 0);
    assert!(!snapshot.gateways.iter().any(|g| g.worker_id == "worker-b"), "a broken registration is skipped, not fatal");
    assert!(snapshot.errors.iter().any(|e| e.code == "worker_recovery" && e.message.contains("worker-b")),
        "the broken entry must be reported: {:?}", snapshot.errors);
    let alias = snapshot.gateways.iter().find(|g| g.worker_id == "worker-a").expect("a recovered machine is still projected");
    assert_eq!(alias.worker_id, "worker-a");
    assert!(!alias.preflight_passed, "the alias must not claim a dispatch-ready machine after recovery");
    assert!(service.snapshot().running, "recovery must leave the service fully usable");
    service.stop();
}

#[test]
fn fifth_worker_provision_is_rejected_with_clear_message() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let calls = Arc::new(AtomicUsize::new(0));
    let provisioner = MultiWorkerProvisioner { bundle: bundle(root.path()), calls: calls.clone() };
    let (_now, clock) = settable_clock();
    let mut service = ServiceHandle::spawn_with_clock_provisioner_and_factory(
        ServiceOptions { mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), clock, Box::new(provisioner), Arc::new(FailingFactory),
    ).unwrap();
    for i in 0..4 {
        worker_registry::register(&state, &format!("worker-{i}"), &WorkerRegistration {
            gateway_config_path: state.join("missing.json"), artifact_sha256: "ab".repeat(32),
            host: format!("192.0.2.1{i}"), registered_at: 100 + i as u64,
        }).unwrap();
    }

    let fifth = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.50") }).unwrap();
    let error = reply(&mut service, fifth).result.unwrap_err();
    assert!(error.message.contains("上限") && error.message.contains("4"),
        "fleet-limit rejection must be explicit: {:?}", error.message);
    assert_eq!(calls.load(Ordering::SeqCst), 0, "capacity refusal must not start provisioning");
    assert_eq!(worker_registry::count(&state), 4, "no fifth registration may appear");
    assert!(service.snapshot().provision_ledger.is_none(), "capacity refusal must not write an attempt ledger");
    service.stop();
}

#[test]
fn reprovision_worker_a_keeps_worker_b_ledger_intact() {
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("ui");
    let calls = Arc::new(AtomicUsize::new(0));
    let provisioner = MultiWorkerProvisioner { bundle: bundle(root.path()), calls: calls.clone() };
    let (now, clock) = settable_clock();
    let mut service = ServiceHandle::spawn_with_clock_provisioner_and_factory(
        ServiceOptions { mode: Mode::Real, state_dir: state.clone(), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
        Arc::new(|| {}), clock, Box::new(provisioner), Arc::new(FailingFactory),
    ).unwrap();

    let first = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.10") }).unwrap();
    assert!(reply(&mut service, first).result.is_ok(), "worker-a provision (t=1000, expires 2800)");
    now.store(1_100, Ordering::SeqCst);
    let second = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.20") }).unwrap();
    assert!(reply(&mut service, second).result.is_ok(), "worker-b provision (t=1100, expires 2900)");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // worker-b takes a slot: an offline dispatch leaves an unknown run holding it.
    let doc = root.path().join("design-b.md");
    std::fs::write(&doc, "# 设计\nworker-b 上的占位任务。\n").unwrap();
    let dispatch = service.try_submit(UiCommand::GatewayDispatchProject { worker_id: "worker-b".into(), doc_path: doc }).unwrap();
    let dispatched = reply(&mut service, dispatch).result.unwrap();
    assert_eq!(dispatched["status"], "unknown");
    let run_id = dispatched["run_id"].as_str().unwrap().to_owned();

    let b_registry_before = std::fs::read(state.join("workers").join("worker-b.json")).unwrap();
    let a_registry_before = std::fs::read(state.join("workers").join("worker-a.json")).unwrap();

    // worker-a's session expires at 2800 while worker-b's (1100+1800=2900) is alive.
    now.store(2_800, Ordering::SeqCst);
    let reprovision = service.try_submit(UiCommand::ProvisionWorker { request: provision_request("192.0.2.10") }).unwrap();
    let reprovision_reply = reply(&mut service, reprovision).result;
    assert!(reprovision_reply.is_ok(),
        "re-provisioning an idle expired machine must succeed even while worker-b holds a slot: {:?}", reprovision_reply.as_ref().err());
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let snapshot = wait_snapshot(&mut service, |s|
        s.gateways.iter().any(|g| g.worker_id == "worker-a" && g.used_slots == 0)
            && s.gateways.iter().any(|g| g.worker_id == "worker-b" && g.used_slots == 1),
        "both workers projected after re-provision");
    assert_eq!(snapshot.gateways.len(), 2, "re-provisioning worker-a must not remove worker-b");
    let b = snapshot.gateways.iter().find(|g| g.worker_id == "worker-b").unwrap();
    assert_eq!(b.used_slots, 1, "worker-b keeps its held slot");
    assert_eq!(b.host, "192.0.2.20");
    assert!(snapshot.runs.iter().any(|view| view.run.id == run_id && view.run.status == "unknown"),
        "worker-b's run ledger stays intact");
    let b_registry_after = std::fs::read(state.join("workers").join("worker-b.json")).unwrap();
    assert_eq!(b_registry_before, b_registry_after, "worker-b's durable registration is untouched");
    let a_registry_after = std::fs::read(state.join("workers").join("worker-a.json")).unwrap();
    assert_ne!(a_registry_before, a_registry_after, "worker-a's registration must point at the new attempt");
    service.stop();
}
