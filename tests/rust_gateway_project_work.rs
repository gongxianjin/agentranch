use agentranch::{config::{Actor, NodeSpec}, core::{project_work::{ConfirmedDocument, ProjectWork, ProjectStage, WorkTask}, ssh_gateway::{GatewayRequest, SshGatewayConfig, TransportOutput, WorkerTransport, run_once}, store::Store}};
use serde_json::json;
use sha2::{Digest, Sha256};

struct NoopTransport;
impl WorkerTransport for NoopTransport {
    fn exchange(&mut self,_request:&[u8],_timeout_secs:u64)->anyhow::Result<TransportOutput>{
        Ok(TransportOutput{stdout:Vec::new(),stderr:Vec::new(),exit_code:Some(0),failure:None})
    }
}

fn node() -> NodeSpec {
    NodeSpec { id:"B".into(), address:"B".into(), key_hex:"07".repeat(32), slots:1,
        admitted:true, healthy:true, draining:false, templates:vec!["sum-v1".into(),"project-work-v1".into()] }
}
fn unprobed_node() -> NodeSpec {
    // healthy=false: the ONLY route to assignment is the direct_pinned
    // artifact path — exactly the seam that gates on template=="sum-v1".
    NodeSpec { healthy:false, ..node() }
}
fn config() -> SshGatewayConfig {
    serde_json::from_value(json!({"schema":"native-ssh-gateway/1","deployment":"dispatch-test",
        "worker_id":"B","host":"b.example","port":22,"user":"worker",
        "known_hosts":"known_hosts","identity_file":"id_ed25519","key_file":"worker.key",
        "controller_config":"controller.json","state_dir":"state","remote_worker":"/opt/aw/aw-cli",
        "remote_config":"/etc/aw/worker.json","artifact_sha256":"ab".repeat(32),"artifact_bytes":123,"timeout_secs":5})).unwrap()
}
fn work() -> ProjectWork {
    let text="# 设计\n成都遛娃静态页（示例数据）。".to_string();
    let document=ConfirmedDocument{version:1,sha256:hex::encode(Sha256::digest(text.as_bytes())),text};
    let tasks=vec![WorkTask{id:"t1".into(),title:"实现静态页".into(),description:"按设计文档生成 index.html/css/style.css/js/data.js/js/app.js".into(),acceptance:"包含设计 §5 稳定选择器；总大小 ≤16KB".into(),depends_on:vec![],review:"approved".into(),reason:None}];
    ProjectWork{schema:"project-work/1".into(),project_id:"cdlw-demo".into(),action_id:"a1".into(),stage:ProjectStage::Develop,document,tasks,target_task:Some("t1".into()),repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]}
}
#[test]
fn gateway_request_supports_project_work_template() {
    let root=tempfile::tempdir().unwrap();
    let mut store=Store::open(&root.path().join("controller.sqlite"),"dispatch-test",&[node()]).unwrap();
    let w=work();
    let expected_doc_sha=w.document.sha256.clone();
    let run=store.dispatch_project(&Actor::Local("owner".into()),&w,100).unwrap();
    store.assign_run_with_worker_artifact(100,&run.id,"B","ab".repeat(32)).unwrap().unwrap();
    let request=GatewayRequest::from_store(&store,&config(),&run.id).unwrap();
    assert_eq!(request.start.payload["template"],"project-work-v1");
    assert_eq!(request.start.payload["project_work"]["project_id"],"cdlw-demo");
    assert_eq!(request.start.payload["project_work"]["document"]["sha256"],json!(expected_doc_sha));
    assert!(serde_json::to_vec(&request.start).unwrap().len()<=60000,"signed start frame must stay under the 64KiB envelope bound");
}
#[test]
fn run_once_accepts_project_work_start_beyond_sum_gate() {
    let root=tempfile::tempdir().unwrap();
    let mut store=Store::open(&root.path().join("controller.sqlite"),"dispatch-test",&[node()]).unwrap();
    let run=store.dispatch_project(&Actor::Local("owner".into()),&work(),100).unwrap();
    store.assign_run_with_worker_artifact(100,&run.id,"B","ab".repeat(32)).unwrap().unwrap();
    let request=GatewayRequest::from_store(&store,&config(),&run.id).unwrap();
    // A transport that returns EOF must NOT fail with "only pinned sum-v1 start
    // supported": the template gate must accept project-work-v1 before transport.
    let result=run_once(&config(),&request,&mut store,&mut NoopTransport,200).unwrap();
    assert_ne!(result.reason.as_deref(),Some("only pinned sum-v1 start supported"));
}
#[test]
fn project_work_start_assigns_to_pinned_worker_with_artifact() {
    // assign_run_with_worker_artifact must route project-work-v1 to the pinned
    // worker exactly like sum-v1 (direct_pinned gate currently keys on sum-v1).
    // healthy=false makes the pinned path the ONLY possible assignment route.
    let root=tempfile::tempdir().unwrap();
    let mut store=Store::open(&root.path().join("controller.sqlite"),"dispatch-test",&[unprobed_node()]).unwrap();
    let run=store.dispatch_project(&Actor::Local("owner".into()),&work(),100).unwrap();
    let assigned=store.assign_run_with_worker_artifact(100,&run.id,"B","ab".repeat(32)).unwrap();
    assert!(assigned.is_some(),"project-work-v1 run must be assignable to the pinned artifact worker");
    let request=GatewayRequest::from_store(&store,&config(),&run.id).unwrap();
    assert_eq!(request.start.payload["worker_artifact_sha256"],"ab".repeat(32));
}
#[test]
fn ssh_manager_open_accepts_project_work_capable_worker() {
    // SshManager::open pins "sum-v1 capability" check; a worker advertising
    // sum-v1 + project-work-v1 must still open (no regression), and a
    // project-work dispatch must reach the transport with the template.
    let root=tempfile::tempdir().unwrap();
    let base=root.path();
    std::fs::write(base.join("known_hosts"),"").unwrap();
    std::fs::write(base.join("worker.key"),"07".repeat(32)).unwrap();
    let text="# 设计\n成都遛娃静态页。".to_string();
    let document=ConfirmedDocument{version:1,sha256:hex::encode(Sha256::digest(text.as_bytes())),text};
    let tasks=vec![WorkTask{id:"t1".into(),title:"实现静态页".into(),description:"生成静态文件".into(),acceptance:"稳定选择器齐全".into(),depends_on:vec![],review:"approved".into(),reason:None}];
    let work=ProjectWork{schema:"project-work/1".into(),project_id:"cdlw-demo".into(),action_id:"a1".into(),stage:ProjectStage::Develop,document,tasks,target_task:Some("t1".into()),repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]};
    serde_json::to_writer_pretty(std::fs::File::create(base.join("controller.json")).unwrap(),&json!({
        "schema":"ao-reason-config/1","mode":"real","deployment":"dispatch-test","role":"controller",
        "state_dir":"state","nodes":[{"id":"B","address":"B","key_file":"worker.key","slots":1,
        "admitted":true,"healthy":true,"templates":["sum-v1","project-work-v1"]}]})).unwrap();
    std::fs::write(base.join("gateway.json"),serde_json::to_string(&json!({
        "schema":"native-ssh-gateway/1","deployment":"dispatch-test","worker_id":"B",
        "host":"b.example","port":22,"user":"worker","known_hosts":"known_hosts",
        "identity_file":"id_ed25519","key_file":"worker.key","controller_config":"controller.json",
        "state_dir":"gateway-state","remote_worker":"/opt/aw/aw-cli","remote_config":"/etc/aw/worker.json",
        "artifact_sha256":"ab".repeat(32),"artifact_bytes":123,"timeout_secs":5})).unwrap()).unwrap();
    let mut manager=agentranch::core::ssh_manager::SshManager::open(&base.join("gateway.json")).unwrap();
    let mut capture=CaptureTransport{start_frame:Vec::new()};
    let result=manager.dispatch_project_with_transport(&Actor::Local("owner".into()),&work,&mut capture,100).unwrap();
    assert_eq!(result.status.as_str(),"unknown","EOF transport leaves run unknown, slot retained");
    let parsed:serde_json::Value=serde_json::from_slice(&capture.start_frame).unwrap();
    assert_eq!(parsed["payload"]["template"],"project-work-v1");
    assert_eq!(parsed["payload"]["project_work"]["project_id"],"cdlw-demo");
}
struct CaptureTransport{start_frame:Vec<u8>}
impl WorkerTransport for CaptureTransport {
    fn exchange(&mut self,request:&[u8],_timeout_secs:u64)->anyhow::Result<TransportOutput>{
        self.start_frame=request.to_vec();
        Ok(TransportOutput{stdout:Vec::new(),stderr:Vec::new(),exit_code:Some(0),failure:None})
    }
}

// ===== B5: outcome-driven project runner — service level, two fake workers =====
// Only the external transport is synthetic. Manager, Store, Service, FleetState
// and the provisioning activation chain stay real: worker-a/worker-b come from
// the same ProvisionWorker path the GUI drives, so placement, pinning, restart
// recovery and queue advancement run against genuinely registered workers.
// (Self-contained module: the tests above this line are Store/gateway level.)
mod b5_fleet_runner {
    use agentranch::config::Mode;
    use agentranch::core::{
        owner_producer::{CleanupFacts, LaunchFacts, OwnedProcessPort, OwnerLaunchPlan, StreamReadOutcome, TerminalFacts, produce_owner_evidence},
        projects::Projects,
        protocol::{Envelope, PROTOCOL, canonical},
        service::{CommandResult, GatewayTransportFactory, ProvisionRequest, ServiceHandle, ServiceOptions, UiCommand},
        ssh_gateway::{SshGatewayConfig, TransportOutput, WorkerTransport},
        store::ExitProof,
        worker_owner::{OwnerEvidenceReference, OwnerVerification, owner_binding_sha256, owner_bundle_sha256, owner_report_sha256},
    };
    use anyhow::Result;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}},
        time::{Duration, Instant},
    };

    fn sha(bytes: &[u8]) -> String { hex::encode(Sha256::digest(bytes)) }

    // ---------- fixtures ----------

    fn fleet_bundle(root: &Path) -> PathBuf {
        let bundle = root.join("fleet-bundle");
        std::fs::create_dir_all(&bundle).unwrap();
        for (name, content) in [
            ("aw-cli", b"worker".as_slice()),
            ("libsqlite3.so.0", b"loader".as_slice()),
            ("known_hosts", b"synthetic-host-key\n".as_slice()),
            ("model.pem", b"-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n".as_slice()),
        ] {
            std::fs::write(bundle.join(name), content).unwrap();
        }
        let write = |name: &str, value: Value| std::fs::write(bundle.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
        write("assets.json", json!({"schema":"worker-provision-assets/1","version":env!("CARGO_PKG_VERSION"),
            "worker":{"path":"aw-cli","bytes":6,"sha256":sha(b"worker")},"loader":{"path":"libsqlite3.so.0","bytes":6,"sha256":sha(b"loader")}}));
        write("provisioning-prerequisites.json", json!({"schema":"worker-provision-prerequisites/1","asset_manifest":"assets.json",
            "asset_version":env!("CARGO_PKG_VERSION"),"known_hosts":"known_hosts","tls_certificate":"model.pem"}));
        bundle
    }

    /// One validated worker per distinct request host: worker-a / worker-b.
    struct FleetProvisioner { bundle: PathBuf }
    impl agentranch::core::provision::Provisioner for FleetProvisioner {
        fn provision(&self, _: &ProvisionRequest) -> std::result::Result<agentranch::core::provision::ProvisionResult, agentranch::core::provision::ProvisionFailure> { panic!("Manager context required") }
        fn prerequisites_root(&self) -> std::result::Result<PathBuf, agentranch::core::provision::ProvisionFailure> { Ok(self.bundle.clone()) }
        fn provision_with_context(&self, request: &ProvisionRequest, context: &agentranch::core::provision::ProvisioningContext) -> std::result::Result<agentranch::core::provision::ProvisionResult, agentranch::core::provision::ProvisionFailure> {
            let worker_id = match request.host.as_str() {
                "192.0.2.10" => "worker-a".to_string(),
                "192.0.2.20" => "worker-b".to_string(),
                other => format!("worker-{}", other.replace('.', "-")),
            };
            let output = context.output_dir();
            std::fs::create_dir_all(&output).unwrap();
            // The protocol key must match the frame signer below ([7u8;32]).
            std::fs::write(output.join("protocol.key"), format!("{}\n", "07".repeat(32))).unwrap();
            let controller = json!({"schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":"fleet-runner-fixture",
                "state_dir":output.join("controller-state"),"nodes":[{"id":worker_id,"address":format!("{}:22", request.host),"key_file":output.join("protocol.key"),
                "slots":1,"templates":["sum-v1","control-v1","project-work-v1"],"admitted":true,"healthy":false,"draining":false}]});
            let gateway = json!({"schema":"native-ssh-gateway/1","deployment":"fleet-runner-fixture","worker_id":worker_id,"host":request.host,
                "port":22,"user":"operator","known_hosts":self.bundle.join("known_hosts"),"identity_file":output.join("ordinary-user-rsa"),
                "controller_config":output.join("controller.json"),"key_file":output.join("protocol.key"),"state_dir":output.join("gateway-state"),
                "remote_worker":"/home/operator/cross-runtime-fleet/aw-cli","remote_config":"/home/operator/cross-runtime-fleet/worker.json",
                "artifact_sha256":sha(b"worker"),"artifact_bytes":6,"timeout_secs":720,"launch_mode":"delegated-user-service",
                "expected_worker_timeout_secs":690,"remote_library_path":"/home/operator/cross-runtime-fleet/lib",
                "remote_library_sha256":sha(b"loader"),"remote_library_bytes":6});
            let worker = json!({"schema":"native-worker-config/1","deployment":"fleet-runner-fixture","worker_id":worker_id,"key_file":"protocol.key",
                "cgroup_root":"/sys/fs/cgroup/user.slice/user-1007.slice/user@1007.service","cgroup_root_mode":"current-unit",
                "artifact_sha256":sha(b"worker"),"timeout_secs":690});
            let endpoint = json!({"schema":"model-endpoint/1","base_url":"https://model.example","model":"fixture-model",
                "certificate_pem":"-----BEGIN CERTIFICATE-----\nsynthetic\n-----END CERTIFICATE-----\n","timeout_secs":660});
            for (name, value) in [("controller.json", controller), ("gateway.json", gateway), ("worker.json", worker), ("model-endpoint.json", endpoint)] {
                std::fs::write(output.join(name), serde_json::to_vec(&value).unwrap()).unwrap();
            }
            let result = json!({"schema":"worker-provision/1","status":"PASS_WORKER_PROVISION","preflight":true,
                "gateway_path":output.join("gateway.json"),"host":request.host,"worker_id":worker_id,
                "artifact_sha256":sha(b"worker"),"artifact_bytes":6,"attempt_id":context.attempt_id()});
            let raw = serde_json::to_vec(&result).unwrap();
            let key = b"synthetic-private-key";
            let mut frame = b"AW-WORKER-PROVISION-RESULT/1\n".to_vec();
            frame.extend_from_slice(&(raw.len() as u32).to_be_bytes());
            frame.extend_from_slice(&raw);
            frame.extend_from_slice(&(key.len() as u32).to_be_bytes());
            frame.extend_from_slice(key);
            agentranch::core::provision::decode_result_frame_in_dir_with_attempt(&frame, &request.root_password, &request.model_token, context)
                .map_err(|_| agentranch::core::provision::ProvisionFailure::new("fixture_invalid"))
        }
    }

    /// Per-worker transport behavior, selected by the gateway config's worker_id.
    #[derive(Clone)]
    enum Behavior {
        /// Completes every step with valid owner-evidence frames.
        Done,
        /// Empty stdout: the exchange leaves the run unknown.
        Eof,
        /// First transport call on the worker fails retryably, later calls complete.
        FailOnce,
        /// Blocks every exchange until the shared flag flips, then completes.
        Blocked(Arc<AtomicBool>),
        /// The transport factory itself refuses: run_dispatch answers Failed
        /// before any run row exists (the pre-row failure path).
        NoTransport,
    }

    fn signed_event(start: &Envelope, payload: Value) -> Envelope {
        let mut event = Envelope {
            schema: PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(),
            deployment: start.deployment.clone(), from: start.to.clone(), to: "A".into(),
            run_id: start.run_id.clone(), attempt: start.attempt, epoch: start.epoch.clone(),
            kind: "report".into(), sent_at: start.expires_at,
            expires_at: start.expires_at.saturating_add(300), payload, mac: String::new(),
        };
        event.sign(&[7; 32]).unwrap();
        event
    }

    struct Port(Option<Value>);
    impl OwnedProcessPort for Port {
        fn owner_identity(&self) -> Result<agentranch::core::worker_owner::OwnerProcessIdentity> {
            Ok(agentranch::core::worker_owner::OwnerProcessIdentity { pid: 100, start_ticks: 1000 })
        }
        fn launch(&mut self, _: &OwnerLaunchPlan) -> Result<LaunchFacts> { Ok(LaunchFacts { child_pid: 200, child_start_ticks: 2000, pgid: 200 }) }
        fn wait_terminal(&mut self) -> Result<TerminalFacts> {
            let stream = StreamReadOutcome { prefix: vec![], total_read_bytes: 0, eof: true, error: None };
            Ok(TerminalFacts {
                wait_completed: true, wait_method: "child_wait".into(),
                raw_wait_status: if self.0.is_some() { 2 << 8 } else { 0 },
                stdout: if let Some(error) = &self.0 {
                    let prefix = serde_json::to_vec(error)?;
                    StreamReadOutcome { total_read_bytes: prefix.len() as u64, prefix, eof: true, error: None }
                } else { stream.clone() },
                stderr: stream,
                cleanup: CleanupFacts { proc_scan_complete: true, process_group_scan_complete: true, cgroup_scan_complete: true, process_group_members: 0, cgroup_members: 0, error: None },
            })
        }
    }

    struct FleetTransport { behavior: Behavior, calls: Arc<AtomicUsize> }
    impl WorkerTransport for FleetTransport {
        fn exchange(&mut self, request: &[u8], _: u64) -> Result<TransportOutput> { self.drive(request) }
        fn exchange_stream(&mut self, request: &[u8], _: u64, emit: &mut dyn FnMut(agentranch::core::live_output::LiveOutput)) -> Result<TransportOutput> {
            use agentranch::core::live_output::LiveOutput;
            emit(LiveOutput::Connected);
            self.drive(request)
        }
    }
    impl FleetTransport {
        fn drive(&mut self, request: &[u8]) -> Result<TransportOutput> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let start: Envelope = serde_json::from_slice(request.strip_suffix(b"\n").unwrap()).unwrap();
            let work = start.payload["project_work"].clone();
            if let Behavior::Blocked(release) = &self.behavior {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !release.load(Ordering::Acquire) {
                    assert!(Instant::now() < deadline, "fixture release timed out");
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            if matches!(self.behavior, Behavior::Eof) {
                return Ok(TransportOutput { stdout: vec![], stderr: vec![], exit_code: Some(0), failure: None });
            }
            let identity = start.execution_identity().unwrap();
            let session = format!("native-{}", start.message_id);
            let mut expected_identity = identity.clone();
            expected_identity.session = Some(session.clone());
            let plan = OwnerLaunchPlan {
                execution: expected_identity.clone(), node_id: start.to.clone(),
                instance_id: "123e4567-e89b-42d3-a456-426614174000".into(),
                boot_id: "123e4567-e89b-12d3-a456-426614174001".into(),
                request_bytes: canonical(&start.payload).unwrap(),
            };
            let failure = if matches!(self.behavior, Behavior::FailOnce) && call == 0 {
                Some(json!({"schema":"native-project-failure/1","template":"project-work-v1","code":"model_stream","detail":"model stream idle timeout after 120s"}))
            } else { None };
            let production = produce_owner_evidence(&mut Port(failure.clone()), &plan).unwrap();
            let artifact = b"fixture artifact";
            // Single-file steps: answer with the step's planned target path.
            let path = work["target_path"].as_str().map(str::to_owned).unwrap_or_else(|| "index.html".into());
            let report = json!({"project_result":{"schema":"project-result/1","project_id":work["project_id"],"action_id":work["action_id"],"stage":"develop","document_version":work["document"]["version"],"document_sha256":work["document"]["sha256"]},"artifact":{"schema":"project-artifact-package/1","project_id":work["project_id"],"action_id":work["action_id"],"document_version":work["document"]["version"],"document_sha256":work["document"]["sha256"],"files":[{"path":path,"size":artifact.len(),"sha256":sha(artifact),"content_hex":hex::encode(artifact)}]}});
            let passed = failure.is_none();
            let report = failure.unwrap_or(report);
            let verification = OwnerVerification { passed, state: if passed { "verified" } else { "failed" }.into(), details: json!({"meaning":"LOCAL synthetic fixture only; not real SSH/model"}) };
            let reference = OwnerEvidenceReference {
                schema: "owner-evidence-reference/1".into(),
                binding_sha256: owner_binding_sha256(&production.binding).unwrap(),
                bundle_sha256: owner_bundle_sha256(&production.bundle).unwrap(),
                record_sha256: production.bundle.record_sha256.clone(),
                report_sha256: owner_report_sha256(&expected_identity, &report, &verification).unwrap(),
            };
            let launch = signed_event(&start, json!({"schema":"owner-evidence-launch/1","phase":"launch","session":session,"binding":production.binding}));
            let proof = ExitProof {
                run_id: start.run_id.clone(), attempt: start.attempt, epoch: start.epoch.clone(),
                session: Some(session.clone()), empty: true, observer_alive: true, not_started: false,
                owner_evidence: Some(reference.clone()),
            };
            let terminal = signed_event(&start, json!({"schema":"owner-evidence-report/1","phase":"terminal","session":session,"report":report,"verification":verification,"owner_evidence":{"reference":reference,"bundle_json":String::from_utf8(production.bundle_bytes().to_vec()).unwrap()},"exit_proof":proof}));
            let mut stdout = serde_json::to_vec(&launch).unwrap();
            stdout.push(b'\n');
            stdout.extend(serde_json::to_vec(&terminal).unwrap());
            stdout.push(b'\n');
            Ok(TransportOutput { stdout, stderr: vec![], exit_code: Some(0), failure: None })
        }
    }

    /// Routes each worker's transports by its own behavior; the per-worker call
    /// counter is shared across all transports ever created for that worker.
    struct FleetFactory {
        behaviors: Arc<Mutex<BTreeMap<String, Behavior>>>,
        calls: Arc<Mutex<BTreeMap<String, Arc<AtomicUsize>>>>,
    }
    impl FleetFactory {
        fn counter(&self, worker_id: &str) -> Arc<AtomicUsize> {
            self.calls.lock().unwrap().entry(worker_id.to_owned()).or_default().clone()
        }
    }
    impl GatewayTransportFactory for FleetFactory {
        fn sum_transport(&self, _: SshGatewayConfig, _: agentranch::core::session_credentials::CredentialLease, _: Arc<AtomicBool>) -> Result<Box<dyn WorkerTransport>> { anyhow::bail!("sum transport not used") }
        fn project_transport(&self, config: SshGatewayConfig, _: agentranch::core::session_credentials::CredentialLease, _: Arc<AtomicBool>) -> Result<Box<dyn WorkerTransport>> {
            let behavior = self.behaviors.lock().unwrap().get(&config.worker_id).cloned().unwrap_or(Behavior::Done);
            if matches!(behavior, Behavior::NoTransport) {
                anyhow::bail!("fixture refusal");
            }
            Ok(Box::new(FleetTransport { behavior, calls: self.counter(&config.worker_id) }))
        }
    }

    // ---------- harness ----------

    /// Three-step design: index.html → css/style.css → js/app.js.
    fn three_step_design() -> &'static str {
        "# Library\n\n| 文件 | 职责 |\n| --- | --- |\n| index.html | 页面 |\n| css/style.css | 样式 |\n| js/app.js | 逻辑 |\n"
    }

    fn provision_request(host: &str) -> ProvisionRequest {
        ProvisionRequest {
            host: host.into(), root_user: "root".into(), root_password: b"root-secret".to_vec(),
            model_base_url: "https://model.example".into(), model_token: b"model-token".to_vec(), model: "fixture-model".into(),
        }
    }

    // Draining the results channel is destructive, so replies are pooled on the
    // test thread: one request's wait must never swallow another request's
    // placement receipt (a queued project's `queued` receipt arrives while the
    // test is still waiting on a different request's terminal result).
    thread_local! {
        static RECEIPTS: std::cell::RefCell<Vec<CommandResult>> = std::cell::RefCell::new(Vec::new());
    }
    fn pool(service: &mut ServiceHandle) {
        RECEIPTS.with(|cell| cell.borrow_mut().extend(service.drain_results()));
    }
    fn take_matching(request: u64, terminal_only: bool) -> Option<CommandResult> {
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

    /// First reply for the request: the placement receipt (or an immediate error).
    fn wait_receipt(service: &mut ServiceHandle, request: u64) -> CommandResult {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            pool(service);
            if let Some(reply) = take_matching(request, false) { return reply; }
            assert!(Instant::now() < deadline, "receipt timed out for request {request}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Terminal reply for the request: keeps polling past the placement receipt
    /// until the terminal result (any status other than the receipt
    /// placeholders, or an immediate error) arrives.
    fn wait_terminal(service: &mut ServiceHandle, request: u64) -> CommandResult {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            pool(service);
            if let Some(reply) = take_matching(request, true) { return reply; }
            assert!(Instant::now() < deadline, "terminal result timed out for request {request}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Two workers provisioned through the real activation chain; per-worker
    /// transport behaviors are controlled through the shared behavior map.
    fn fleet_service(root: &Path, behaviors: BTreeMap<String, Behavior>) -> (ServiceHandle, Arc<FleetFactory>) {
        let bundle = fleet_bundle(root);
        let factory = Arc::new(FleetFactory {
            behaviors: Arc::new(Mutex::new(behaviors)),
            calls: Arc::new(Mutex::new(BTreeMap::new())),
        });
        let service = ServiceHandle::spawn_with_test_work_registration_hook(
            ServiceOptions { mode: Mode::Real, state_dir: root.join("fleet-ui"), worker_exe: "unused.exe".into(), gateway_key: None, gateway_model_token: None, remote_sessions: None },
            Arc::new(|| {}),
            Box::new(FleetProvisioner { bundle }),
            factory.clone(),
            Arc::new(|| {}),
        ).unwrap();
        (service, factory)
    }

    fn fleet_provision(service: &mut ServiceHandle, host: &str) {
        let request = service.try_submit(UiCommand::ProvisionWorker { request: provision_request(host) }).unwrap();
        let reply = wait_receipt(service, request);
        assert!(reply.result.is_ok(), "provision {host} failed: {:?}", reply.result.as_ref().err());
    }

    /// Creates, imports and confirms a project in the service's state dir.
    /// Call before spawning the service (the ledger must hold it at startup).
    fn fleet_project(state: &Path, name: &str, text: &str) -> String {
        let mut projects = Projects::open(state).unwrap();
        let id = projects.command(UiCommand::ProjectCreate { name: name.into() }).unwrap()["id"].as_str().unwrap().to_owned();
        let doc = std::env::temp_dir().join(format!("b5-{}-{name}.md", std::process::id()));
        std::fs::write(&doc, text).unwrap();
        projects.command(UiCommand::ProjectImport { project_id: id.clone(), path: doc }).unwrap();
        let document = projects.snapshots().into_iter().find(|project| project.id == id).unwrap().document.unwrap();
        projects.command(UiCommand::ProjectConfirm { project_id: id.clone(), version: document.version, sha256: document.sha256.clone() }).unwrap();
        id
    }

    fn fleet_submit(service: &mut ServiceHandle, project_id: &str) -> u64 {
        service.try_submit(UiCommand::ProjectWorkSubmit { project_id: project_id.into() }).unwrap()
    }

    /// Abandons a run the way the project page does after the run surfaced as
    /// unknown (the only abondonable state) and asserts the receipt names the
    /// project it releases.
    fn abandon_run(service: &mut ServiceHandle, run_id: &str) {
        let request = service.try_submit(UiCommand::RunAbandon {
            run_id: run_id.into(), reason: "b5 fixture abandon".into(), force: true, query_message_id: None,
        }).unwrap();
        let reply = wait_terminal(service, request);
        let run = reply.result.unwrap();
        assert_eq!(run["status"], "abandoned");
        assert!(run["detail"]["project_work"]["project_id"].is_string(), "an abandon receipt must name the project it releases: {run}");
    }

    /// After a restart, the killed in-flight run must surface as unknown —
    /// the state from which a novice is told to release the slot.
    fn wait_stale_unknown(service: &mut ServiceHandle) -> String {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = service.snapshot();
            if let Some(view) = snapshot.runs.iter().find(|view| view.run.status == "unknown") {
                return view.run.id.clone();
            }
            assert!(Instant::now() < deadline, "stale run did not surface as unknown after restart");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // ---------- tests ----------

    #[test]
    fn submit_places_project_on_free_worker_and_returns_immediately() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let release = Arc::new(AtomicBool::new(false));
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Blocked(release.clone()));
        let blocking = fleet_project(&state, "blocking", three_step_design());
        let second = fleet_project(&state, "second", "# Build a library");
        let (mut service, _factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let request = fleet_submit(&mut service, &blocking);
        // The receipt returns while the transport is still blocked: the command
        // loop is free, and a second submit gets its own receipt right away.
        let receipt = wait_receipt(&mut service, request).result.unwrap();
        assert_eq!(receipt["status"], "dispatched");
        assert_eq!(receipt["project_id"], blocking.as_str());
        assert_eq!(receipt["worker_id"], "worker-a");
        assert_eq!(receipt["steps_total"], 3);
        let second_request = fleet_submit(&mut service, &second);
        let second_receipt = wait_receipt(&mut service, second_request).result.unwrap();
        assert_eq!(second_receipt["status"], "queued", "one busy worker must queue the second project");
        release.store(true, Ordering::Release);
        let done = wait_terminal(&mut service, request).result.unwrap();
        assert_eq!(done["status"], "done", "completion reply carries the old blocking value shape");
        assert_eq!(done["slot_reserved"], false);
        let dir = PathBuf::from(done["artifact_dir"].as_str().unwrap());
        for name in ["index.html", "css/style.css", "js/app.js"] {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"fixture artifact");
        }
        let second_done = wait_terminal(&mut service, second_request).result.unwrap();
        assert_eq!(second_done["status"], "done", "queued project auto-starts after the slot releases");
        service.stop();
    }

    #[test]
    fn two_projects_run_simultaneously_on_two_workers() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let alpha = fleet_project(&state, "alpha", three_step_design());
        let beta = fleet_project(&state, "beta", three_step_design());
        let (mut service, factory) = fleet_service(root.path(), BTreeMap::new());
        fleet_provision(&mut service, "192.0.2.10");
        fleet_provision(&mut service, "192.0.2.20");
        let alpha_request = fleet_submit(&mut service, &alpha);
        let beta_request = fleet_submit(&mut service, &beta);
        let alpha_receipt = wait_receipt(&mut service, alpha_request).result.unwrap();
        let beta_receipt = wait_receipt(&mut service, beta_request).result.unwrap();
        assert_eq!(alpha_receipt["status"], "dispatched");
        assert_eq!(beta_receipt["status"], "dispatched");
        assert_ne!(alpha_receipt["worker_id"], beta_receipt["worker_id"], "two free workers must take one project each");
        let workers = [alpha_receipt["worker_id"].as_str().unwrap(), beta_receipt["worker_id"].as_str().unwrap()];
        let alpha_done = wait_terminal(&mut service, alpha_request).result.unwrap();
        let beta_done = wait_terminal(&mut service, beta_request).result.unwrap();
        assert_eq!(alpha_done["status"], "done");
        assert_eq!(beta_done["status"], "done");
        assert_eq!(alpha_done["steps_completed"], 3);
        assert_eq!(beta_done["steps_completed"], 3);
        for worker in workers {
            assert_eq!(factory.counter(worker).load(Ordering::SeqCst), 3, "every step of a project runs on its own pinned worker {worker}");
        }
        service.stop();
    }

    #[test]
    fn full_fleet_queues_third_project_and_auto_starts_on_release() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let one = fleet_project(&state, "one", "# Build a library");
        let two = fleet_project(&state, "two", "# Build a library");
        let three = fleet_project(&state, "three", "# Build a library");
        let (mut service, _factory) = fleet_service(root.path(), BTreeMap::new());
        fleet_provision(&mut service, "192.0.2.10");
        fleet_provision(&mut service, "192.0.2.20");
        let one_request = fleet_submit(&mut service, &one);
        let two_request = fleet_submit(&mut service, &two);
        let three_request = fleet_submit(&mut service, &three);
        assert_eq!(wait_receipt(&mut service, one_request).result.unwrap()["status"], "dispatched");
        assert_eq!(wait_receipt(&mut service, two_request).result.unwrap()["status"], "dispatched");
        let third_receipt = wait_receipt(&mut service, three_request).result.unwrap();
        assert_eq!(third_receipt["status"], "queued");
        assert_eq!(third_receipt["project_id"], three.as_str());
        let one_done = wait_terminal(&mut service, one_request).result.unwrap();
        assert_eq!(one_done["status"], "done");
        let three_done = wait_terminal(&mut service, three_request).result.unwrap();
        assert_eq!(three_done["status"], "done", "the queued head project starts when any slot releases");
        let two_done = wait_terminal(&mut service, two_request).result.unwrap();
        assert_eq!(two_done["status"], "done");
        service.stop();
    }

    #[test]
    fn pin_survives_service_restart_and_refuses_missing_worker() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        // Block 1: worker-a (lexicographically first free worker) takes the
        // occupier; its EOF exchange leaves the run unknown with the slot
        // retained — the recoverable state a restart resumes from. Both
        // machines stay registered for the restart.
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Eof);
        let occupier = fleet_project(&state, "occupier", "# Build a library");
        let pinned = fleet_project(&state, "pinned", three_step_design());
        {
            let (mut service, _factory) = fleet_service(root.path(), behaviors);
            fleet_provision(&mut service, "192.0.2.10");
            fleet_provision(&mut service, "192.0.2.20");
            let request = fleet_submit(&mut service, &occupier);
            let receipt = wait_receipt(&mut service, request).result.unwrap();
            assert_eq!(receipt["status"], "dispatched");
            assert_eq!(receipt["worker_id"], "worker-a");
            service.stop();
        }
        // Block 2: restart. The stale run surfaces as unknown; abandoning it
        // releases the slot. A recovered worker is config-only until
        // re-provisioned (no preflight, no session credentials), so worker-a is
        // re-prepared in place. The un-pinned project takes the free machine;
        // the occupier rides its PERSISTED pin — its queued receipt names
        // worker-a, proving the pin survived the restart and the project never
        // re-routes to another machine.
        {
            let mut behaviors = BTreeMap::new();
            behaviors.insert("worker-a".into(), Behavior::Eof);
            let (mut service, _factory) = fleet_service(root.path(), behaviors);
            let stale = wait_stale_unknown(&mut service);
            abandon_run(&mut service, &stale);
            fleet_provision(&mut service, "192.0.2.10");
            let pinned_request = fleet_submit(&mut service, &pinned);
            let pinned_receipt = wait_receipt(&mut service, pinned_request).result.unwrap();
            assert_eq!(pinned_receipt["status"], "dispatched", "the un-pinned project takes the free machine");
            assert_eq!(pinned_receipt["worker_id"], "worker-a");
            let request = fleet_submit(&mut service, &occupier);
            let receipt = wait_receipt(&mut service, request).result.unwrap();
            assert_eq!(receipt["status"], "queued", "a pinned project waits for its own worker");
            assert_eq!(receipt["worker_id"], "worker-a", "the queued receipt names the persisted pin, never another machine");
            service.stop();
        }
        // Block 3: registry entry for the pinned worker removed. The project
        // that carries the durable pin from its own dispatch must refuse by
        // naming worker-a — never fall back to the still-registered worker-b
        // with the generic no-worker message.
        std::fs::remove_file(state.join("workers").join("worker-a.json")).unwrap();
        {
            let (mut service, _factory) = fleet_service(root.path(), BTreeMap::new());
            let request = fleet_submit(&mut service, &pinned);
            let error = wait_receipt(&mut service, request).result.unwrap_err();
            assert!(error.message.contains("worker-a"), "a missing pinned worker must be named: {:?}", error.message);
            assert!(!error.message.contains("先完成 Worker 自动准备"), "a missing pin is not a no-worker case: {:?}", error.message);
            service.stop();
        }
    }

    #[test]
    fn worker_disconnect_marks_only_its_project_unknown() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Eof);
        let broken = fleet_project(&state, "broken", three_step_design());
        let healthy = fleet_project(&state, "healthy", three_step_design());
        let (mut service, _factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        fleet_provision(&mut service, "192.0.2.20");
        let broken_request = fleet_submit(&mut service, &broken);
        let healthy_request = fleet_submit(&mut service, &healthy);
        // Placement receipts precede the runs' outcomes: both projects are on
        // machines immediately, before either exchange settles.
        assert_eq!(wait_receipt(&mut service, broken_request).result.unwrap()["status"], "dispatched");
        assert_eq!(wait_receipt(&mut service, healthy_request).result.unwrap()["status"], "dispatched");
        let broken_done = wait_terminal(&mut service, broken_request).result.unwrap();
        assert_eq!(broken_done["status"], "unknown", "EOF transport leaves the run unknown");
        assert_eq!(broken_done["slot_reserved"], true);
        let healthy_done = wait_terminal(&mut service, healthy_request).result.unwrap();
        assert_eq!(healthy_done["status"], "done", "the other machine is unaffected");
        assert_eq!(healthy_done["steps_completed"], 3);
        service.stop();
    }

    #[test]
    fn step_failure_auto_retries_on_pinned_worker_within_bounded_attempts() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::FailOnce);
        let id = fleet_project(&state, "retrying", three_step_design());
        let (mut service, factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let request = fleet_submit(&mut service, &id);
        let receipt = wait_receipt(&mut service, request).result.unwrap();
        assert_eq!(receipt["worker_id"], "worker-a");
        let done = wait_terminal(&mut service, request).result.unwrap();
        assert_eq!(done["status"], "done", "a proven retryable failure retries on the same pinned worker");
        assert_eq!(done["steps_completed"], 3);
        assert_eq!(factory.counter("worker-a").load(Ordering::SeqCst), 4, "one retry on step 1, then three clean steps");
        service.stop();
    }

    #[test]
    fn final_step_admission_auto_publishes_and_releases_slot_to_queue() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let long = fleet_project(&state, "long", three_step_design());
        let waiting = fleet_project(&state, "waiting", "# Build a library");
        let (mut service, _factory) = fleet_service(root.path(), BTreeMap::new());
        fleet_provision(&mut service, "192.0.2.10");
        let long_request = fleet_submit(&mut service, &long);
        let waiting_request = fleet_submit(&mut service, &waiting);
        assert_eq!(wait_receipt(&mut service, long_request).result.unwrap()["status"], "dispatched");
        assert_eq!(wait_receipt(&mut service, waiting_request).result.unwrap()["status"], "queued");
        let long_done = wait_terminal(&mut service, long_request).result.unwrap();
        assert_eq!(long_done["status"], "done");
        let dir = PathBuf::from(long_done["artifact_dir"].as_str().unwrap());
        for name in ["index.html", "css/style.css", "js/app.js"] {
            assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"fixture artifact");
        }
        let waiting_done = wait_terminal(&mut service, waiting_request).result.unwrap();
        assert_eq!(waiting_done["status"], "done", "final admission releases the slot to the queue");
        service.stop();
    }

    #[test]
    fn abandon_uses_pinned_worker_and_advances_queue() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Eof);
        let stuck = fleet_project(&state, "stuck", three_step_design());
        let waiting = fleet_project(&state, "waiting", "# Build a library");
        let (mut service, factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let stuck_request = fleet_submit(&mut service, &stuck);
        let stuck_receipt = wait_receipt(&mut service, stuck_request).result.unwrap();
        assert_eq!(stuck_receipt["worker_id"], "worker-a");
        let stuck_done = wait_terminal(&mut service, stuck_request).result.unwrap();
        assert_eq!(stuck_done["status"], "unknown");
        let waiting_request = fleet_submit(&mut service, &waiting);
        assert_eq!(wait_receipt(&mut service, waiting_request).result.unwrap()["status"], "queued");
        let run_id = stuck_done["run_id"].as_str().unwrap().to_owned();
        // Release the pinned worker's behavior before the abandon: the runner
        // starts the queued project inside the abandon handling, before the
        // abandon receipt is even delivered — its transports must already be
        // set to complete.
        factory.behaviors.lock().unwrap().insert("worker-a".into(), Behavior::Done);
        abandon_run(&mut service, &run_id);
        let waiting_done = wait_terminal(&mut service, waiting_request).result.unwrap();
        assert_eq!(waiting_done["status"], "done", "abandon releases the pinned worker's slot to the queue");
        service.stop();
    }

    #[test]
    fn transport_factory_failure_answers_receipt_and_releases_the_slot() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::NoTransport);
        let failed = fleet_project(&state, "failed", "# Build a library");
        let second = fleet_project(&state, "second", "# Build a library");
        let (mut service, factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let request = fleet_submit(&mut service, &failed);
        let receipt = wait_receipt(&mut service, request).result.unwrap();
        assert_eq!(receipt["status"], "dispatched");
        // The pre-row transport failure must fail the waiting receipt
        // deterministically — no run row exists, so there is nothing to
        // abandon and nothing to wait for.
        let terminal = wait_terminal(&mut service, request);
        let error = terminal.result.unwrap_err();
        assert_eq!(error.code, "worker_exchange_failed", "pre-row failure names the exchange failure: {error:?}");
        assert!(error.message.contains("project transport unavailable"), "the factory refusal reaches the receipt: {:?}", error.message);
        // …clear the routing state and release the machine's slot: the next
        // project is placed on the same worker immediately, never queued.
        factory.behaviors.lock().unwrap().insert("worker-a".into(), Behavior::Done);
        let second_request = fleet_submit(&mut service, &second);
        let second_receipt = wait_receipt(&mut service, second_request).result.unwrap();
        assert_eq!(second_receipt["status"], "dispatched", "the slot freed by the pre-row failure places the next project immediately");
        assert_eq!(second_receipt["worker_id"], "worker-a");
        let done = wait_terminal(&mut service, second_request).result.unwrap();
        assert_eq!(done["status"], "done");
        service.stop();
    }

    #[test]
    fn queued_start_failure_answers_the_waiting_request() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let release = Arc::new(AtomicBool::new(false));
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Blocked(release.clone()));
        let running = fleet_project(&state, "run-t2", "# Build a library");
        let queued = fleet_project(&state, "queued-t2", "# Build a library");
        let third = fleet_project(&state, "third-t2", "# Build a library");
        let (mut service, _factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let running_request = fleet_submit(&mut service, &running);
        assert_eq!(wait_receipt(&mut service, running_request).result.unwrap()["status"], "dispatched");
        let queued_request = fleet_submit(&mut service, &queued);
        assert_eq!(wait_receipt(&mut service, queued_request).result.unwrap()["status"], "queued");
        // Re-import the queued project without re-confirming: its confirmed
        // document disappears, so the queued start must fail deterministically.
        let doc = std::env::temp_dir().join(format!("b5-queued-reimport-{}.md", std::process::id()));
        std::fs::write(&doc, "# Build a library (second import)").unwrap();
        let import_request = service.try_submit(UiCommand::ProjectImport { project_id: queued.clone(), path: doc }).unwrap();
        assert!(wait_receipt(&mut service, import_request).result.is_ok(), "the re-import itself must succeed");
        release.store(true, Ordering::Release);
        let running_done = wait_terminal(&mut service, running_request).result.unwrap();
        assert_eq!(running_done["status"], "done");
        // The failed queued start must answer the waiting request itself —
        // never a detached request id 0 the UI cannot match.
        let terminal = wait_terminal(&mut service, queued_request);
        let error = terminal.result.unwrap_err();
        assert_eq!(error.code, "queued_start_failed", "the queued start failure reaches its own request: {error:?}");
        // The slot the failed start would have taken is released: a fresh
        // project dispatches immediately instead of queueing behind a ghost.
        let third_request = fleet_submit(&mut service, &third);
        let third_receipt = wait_receipt(&mut service, third_request).result.unwrap();
        assert_eq!(third_receipt["status"], "dispatched", "the failed start releases the slot for the next project");
        let _done = wait_terminal(&mut service, third_request).result.unwrap();
        service.stop();
    }

    #[test]
    fn deleting_a_queued_project_cancels_its_waiting_submission() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("fleet-ui");
        let release = Arc::new(AtomicBool::new(false));
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Blocked(release.clone()));
        let running = fleet_project(&state, "run-t3", "# Build a library");
        let doomed = fleet_project(&state, "doomed-t3", "# Build a library");
        let (mut service, _factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let running_request = fleet_submit(&mut service, &running);
        assert_eq!(wait_receipt(&mut service, running_request).result.unwrap()["status"], "dispatched");
        let doomed_request = fleet_submit(&mut service, &doomed);
        assert_eq!(wait_receipt(&mut service, doomed_request).result.unwrap()["status"], "queued");
        // Deleting the queued project must retire its queue entry and answer
        // its waiting submission — a ghost entry would start a deleted
        // project later (or fail it to nobody).
        let delete_request = service.try_submit(UiCommand::ProjectDelete { project_id: doomed.clone(), force: false }).unwrap();
        assert!(wait_receipt(&mut service, delete_request).result.is_ok(), "the deletion itself succeeds");
        // The queue hint is a projection rebuilt every tick; the delete has
        // already retired the entry when its receipt lands, so poll for the
        // projection to catch up instead of asserting same-instant consistency.
        let deadline = Instant::now() + Duration::from_secs(5);
        while service.snapshot().queued_projects.contains(&doomed) {
            assert!(Instant::now() < deadline, "the deleted project leaves the queue hint: {:?}", service.snapshot().queued_projects);
            std::thread::sleep(Duration::from_millis(5));
        }
        release.store(true, Ordering::Release);
        let running_done = wait_terminal(&mut service, running_request).result.unwrap();
        assert_eq!(running_done["status"], "done");
        let terminal = wait_terminal(&mut service, doomed_request);
        let error = terminal.result.unwrap_err();
        assert_eq!(error.code, "project_deleted", "the deleted project's waiting submission is answered: {error:?}");
        service.stop();
    }

    /// One completed project (its run id anchors query/abandon), then a second
    /// project whose exchange blocks until released. Query/abandon against the
    /// busy worker must answer immediately instead of queueing behind the
    /// exchange for its whole duration.
    fn busy_worker_setup(root: &tempfile::TempDir, release: Arc<AtomicBool>) -> (ServiceHandle, Arc<FleetFactory>, String, u64) {
        let state = root.path().join("fleet-ui");
        let mut behaviors = BTreeMap::new();
        behaviors.insert("worker-a".into(), Behavior::Done);
        let settled = fleet_project(&state, "settled", "# Build a library");
        let blocked = fleet_project(&state, "blocked", "# Build a library");
        let (mut service, factory) = fleet_service(root.path(), behaviors);
        fleet_provision(&mut service, "192.0.2.10");
        let settled_request = fleet_submit(&mut service, &settled);
        let settled_done = wait_terminal(&mut service, settled_request).result.unwrap();
        assert_eq!(settled_done["status"], "done");
        let run_id = settled_done["run_id"].as_str().unwrap().to_owned();
        factory.behaviors.lock().unwrap().insert("worker-a".into(), Behavior::Blocked(release.clone()));
        let blocked_request = fleet_submit(&mut service, &blocked);
        assert_eq!(wait_receipt(&mut service, blocked_request).result.unwrap()["status"], "dispatched");
        (service, factory, run_id, blocked_request)
    }

    #[test]
    fn query_during_in_flight_exchange_answers_immediately() {
        let root = tempfile::tempdir().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let (mut service, _factory, run_id, blocked_request) = busy_worker_setup(&root, release.clone());
        let query_request = service.try_submit(UiCommand::RunQuery { run_id }).unwrap();
        let reply = wait_receipt(&mut service, query_request);
        let error = reply.result.unwrap_err();
        assert!(error.message.contains("正在执行任务"), "the busy query names the condition: {error:?}");
        release.store(true, Ordering::Release);
        let blocked_done = wait_terminal(&mut service, blocked_request).result.unwrap();
        assert_eq!(blocked_done["status"], "done", "the in-flight exchange continues unaffected");
        service.stop();
    }

    #[test]
    fn abandon_during_in_flight_exchange_answers_immediately() {
        let root = tempfile::tempdir().unwrap();
        let release = Arc::new(AtomicBool::new(false));
        let (mut service, _factory, run_id, blocked_request) = busy_worker_setup(&root, release.clone());
        let abandon_request = service.try_submit(UiCommand::RunAbandon { run_id, reason: "busy abandon".into(), force: false, query_message_id: None }).unwrap();
        let reply = wait_receipt(&mut service, abandon_request);
        let error = reply.result.unwrap_err();
        assert!(error.message.contains("正在执行任务"), "the busy abandon names the condition: {error:?}");
        release.store(true, Ordering::Release);
        let blocked_done = wait_terminal(&mut service, blocked_request).result.unwrap();
        assert_eq!(blocked_done["status"], "done", "the in-flight exchange continues unaffected");
        service.stop();
    }
}
