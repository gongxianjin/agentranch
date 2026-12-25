//! Plan B Task B3: per-worker gateway threads with pooled outcomes and cancel flags.
//!
//! Each worker machine gets one dedicated thread owning its SshManager; the
//! GUI thread never blocks on a transport exchange and a cancel flag reaches
//! the in-flight transport of the named worker only.

use agentranch::config::{Actor, NodeSpec};
use agentranch::core::gateway_pool::{GatewayCmd, GatewayOutcome, GatewayPayload, GatewayPool};
use agentranch::core::live_output::{LiveOutput, StageEvent};
use agentranch::core::project_work::{ConfirmedDocument, ProjectStage, ProjectWork, WorkTask};
use agentranch::core::provision::SecretBytes;
use agentranch::core::service::GatewayTransportFactory;
use agentranch::core::session_credentials::{CredentialLease, SessionCredentials};
use agentranch::core::ssh_gateway::{SshGatewayConfig, TransportOutput, WorkerTransport};
use agentranch::core::ssh_manager::SshManager;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ---------- fixtures ----------

fn actor() -> Actor {
    Actor::Local("owner".into())
}

fn node(worker_id: &str) -> NodeSpec {
    NodeSpec { id: worker_id.into(), address: worker_id.into(), key_hex: "07".repeat(32), slots: 1,
        admitted: true, healthy: true, draining: false, templates: vec!["sum-v1".into(), "project-work-v1".into()] }
}

fn manager_in(base: &std::path::Path, worker_id: &str) -> SshManager {
    let dir = base.join(worker_id);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("known_hosts"), "").unwrap();
    std::fs::write(dir.join("worker.key"), "07".repeat(32)).unwrap();
    serde_json::to_writer_pretty(std::fs::File::create(dir.join("controller.json")).unwrap(), &json!({
        "schema": "ao-reason-config/1", "mode": "real", "deployment": "dispatch-test", "role": "controller",
        "state_dir": "state", "nodes": [{"id": worker_id, "address": worker_id, "key_file": "worker.key",
        "slots": 1, "admitted": true, "healthy": true, "templates": ["sum-v1", "project-work-v1"]}]})).unwrap();
    std::fs::write(dir.join("gateway.json"), serde_json::to_string(&json!({
        "schema": "native-ssh-gateway/1", "deployment": "dispatch-test", "worker_id": worker_id,
        "host": "b.example", "port": 22, "user": "worker", "known_hosts": "known_hosts",
        "identity_file": "id_ed25519", "key_file": "worker.key", "controller_config": "controller.json",
        "state_dir": "gateway-state", "remote_worker": "/opt/aw/aw-cli", "remote_config": "/etc/aw/worker.json",
        "artifact_sha256": "ab".repeat(32), "artifact_bytes": 123, "timeout_secs": 5})).unwrap()).unwrap();
    SshManager::open(&dir.join("gateway.json")).unwrap()
}

fn work(project_id: &str, action_id: &str) -> ProjectWork {
    let text = format!("# 设计\n{project_id} 静态页（示例数据）。");
    let document = ConfirmedDocument { version: 1, sha256: hex::encode(Sha256::digest(text.as_bytes())), text };
    let tasks = vec![WorkTask { id: "t1".into(), title: "实现静态页".into(), description: "生成静态文件".into(),
        acceptance: "稳定选择器齐全".into(), depends_on: vec![], review: "approved".into(), reason: None }];
    ProjectWork { schema: "project-work/1".into(), project_id: project_id.into(), action_id: action_id.into(),
        stage: ProjectStage::Develop, document, tasks, target_task: Some("t1".into()), repair_reason: None,
        repair_round: 0, test_spec: None, artifact: None, target_path: None, target_bytes: None, completed_files: vec![] }
}

fn lease() -> CredentialLease {
    let mut credentials = SessionCredentials::default();
    credentials.set_worker_key(SecretBytes::copy_from(b"test-worker-key"));
    credentials.set_model_token(b"test-model-token");
    credentials.take_for_dispatch().expect("fresh credentials always dispatch")
}

// ---------- scripted transports ----------

/// Fake transport: emits `emits` stage events, then blocks until `delay_ms`
/// elapses, the release flag is set, or the cancel flag is set (cancel wins).
struct FakeTransport { delay_ms: u64, release: Option<Arc<AtomicBool>>, cancel: Arc<AtomicBool>, emits: usize }

impl WorkerTransport for FakeTransport {
    fn exchange(&mut self, _request: &[u8], _timeout_secs: u64) -> anyhow::Result<TransportOutput> {
        Ok(TransportOutput { stdout: Vec::new(), stderr: Vec::new(), exit_code: Some(0), failure: None })
    }
    fn exchange_stream(&mut self, _request: &[u8], _timeout_secs: u64, emit: &mut dyn FnMut(LiveOutput)) -> anyhow::Result<TransportOutput> {
        for i in 0..self.emits {
            emit(LiveOutput::Stage(StageEvent { stage: format!("stage-{i}"), elapsed_ms: 0, detail: format!("emitted {i}") }));
        }
        let deadline = Instant::now() + Duration::from_millis(self.delay_ms);
        while Instant::now() < deadline {
            if self.cancel.load(Ordering::Acquire) { anyhow::bail!("transport cancelled by user"); }
            if self.release.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) { break; }
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.cancel.load(Ordering::Acquire) { anyhow::bail!("transport cancelled by user"); }
        Ok(TransportOutput { stdout: Vec::new(), stderr: Vec::new(), exit_code: Some(0), failure: None })
    }
}

struct ScriptedFactory { delay_ms: u64, release: Option<Arc<AtomicBool>>, fail: bool, emits: usize }

impl GatewayTransportFactory for ScriptedFactory {
    fn sum_transport(&self, _config: SshGatewayConfig, _lease: CredentialLease, _cancel: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> {
        anyhow::bail!("sum transport not used in pool tests")
    }
    fn project_transport(&self, _config: SshGatewayConfig, _lease: CredentialLease, cancel: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> {
        if self.fail { anyhow::bail!("factory refuses project transport"); }
        Ok(Box::new(FakeTransport { delay_ms: self.delay_ms, release: self.release.clone(), cancel, emits: self.emits }))
    }
}

struct RefusingFactory;
impl GatewayTransportFactory for RefusingFactory {
    fn sum_transport(&self, _config: SshGatewayConfig, _lease: CredentialLease, _cancel: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> {
        anyhow::bail!("refuse")
    }
    fn project_transport(&self, _config: SshGatewayConfig, _lease: CredentialLease, _cancel: Arc<AtomicBool>) -> anyhow::Result<Box<dyn WorkerTransport>> {
        anyhow::bail!("refuse project transport")
    }
}

// ---------- pool harness ----------

fn repaint_counter() -> (Arc<AtomicUsize>, Arc<dyn Fn() + Send + Sync>) {
    let counter = Arc::new(AtomicUsize::new(0));
    let repaint: Arc<dyn Fn() + Send + Sync> = { let count = counter.clone(); Arc::new(move || { count.fetch_add(1, Ordering::SeqCst); }) };
    (counter, repaint)
}

fn wait_outcome(pool: &mut GatewayPool, timeout_ms: u64, context: &str) -> GatewayOutcome {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(outcome) = pool.try_recv() { return outcome; }
        if Instant::now() >= deadline { panic!("no gateway outcome within {timeout_ms}ms: {context}"); }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn expect_exec_done(outcome: GatewayOutcome, context: &str) -> (Option<agentranch::core::store::Run>, Result<(), String>, Vec<LiveOutput>) {
    match outcome.payload {
        GatewayPayload::ExecDone { run, result, outputs, cancelled: _ } => (run, result, outputs),
        other => panic!("expected ExecDone {context}, got {other:?}"),
    }
}

// ---------- tests ----------

#[test]
fn dispatch_runs_on_worker_thread_and_outcome_returns_exec_done() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (_repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    let handle = pool.spawn("B", manager_in(root.path(), "B"), tx,
        live, repaint, Arc::new(ScriptedFactory { delay_ms: 0, release: None, fail: false, emits: 0 }));
    handle.send(GatewayCmd::DispatchProject { actor: actor(), work: work("cdlw-demo", "a1"), lease: lease(), now: 100 })
        .expect("idle worker thread accepts the dispatch");
    let outcome = wait_outcome(&mut pool, 5000, "single dispatch");
    assert_eq!(outcome.worker_id, "B");
    let (run, result, _outputs) = expect_exec_done(outcome, "single dispatch");
    assert_eq!(result, Ok(()), "EOF transport leaves the dispatch itself successful");
    let run = run.expect("a completed dispatch always leaves its run row");
    assert_eq!(run.status, "unknown", "empty stdout with exit 0 is exactly today's unknown status");
    assert_eq!(run.detail["project_work"]["project_id"], json!("cdlw-demo"));
}

#[test]
fn two_managers_execute_concurrently() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (_repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    pool.spawn("W1", manager_in(root.path(), "W1"), tx.clone(), live.clone(), repaint.clone(),
        Arc::new(ScriptedFactory { delay_ms: 500, release: None, fail: false, emits: 0 }));
    pool.spawn("W2", manager_in(root.path(), "W2"), tx, live, repaint,
        Arc::new(ScriptedFactory { delay_ms: 500, release: None, fail: false, emits: 0 }));
    for worker in ["W1", "W2"] {
        pool.handle(worker).unwrap().send(GatewayCmd::DispatchProject {
            actor: actor(), work: work("cdlw-demo", &format!("a-{worker}")), lease: lease(), now: 100 }).unwrap();
    }
    let started = Instant::now();
    let mut done = Vec::new();
    for _ in 0..2 { done.push(wait_outcome(&mut pool, 5000, "two concurrent dispatches").worker_id); }
    done.sort();
    assert_eq!(done, vec!["W1", "W2"]);
    // Serial execution would need >=1000ms; true concurrency finishes near 500ms.
    assert!(started.elapsed() < Duration::from_millis(950),
        "two worker threads must not block each other (elapsed {:?})", started.elapsed());
}

#[test]
fn second_project_submits_while_first_executes() {
    let root = tempfile::tempdir().unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (_repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    pool.spawn("W1", manager_in(root.path(), "W1"), tx.clone(), live.clone(), repaint.clone(),
        Arc::new(ScriptedFactory { delay_ms: 10000, release: Some(release.clone()), fail: false, emits: 0 }));
    pool.spawn("W2", manager_in(root.path(), "W2"), tx, live, repaint,
        Arc::new(ScriptedFactory { delay_ms: 0, release: None, fail: false, emits: 0 }));
    pool.handle("W1").unwrap().send(GatewayCmd::DispatchProject { actor: actor(), work: work("proj-a", "a1"), lease: lease(), now: 100 }).unwrap();
    pool.handle("W2").unwrap().send(GatewayCmd::DispatchProject { actor: actor(), work: work("proj-b", "b1"), lease: lease(), now: 100 }).unwrap();
    // W1 is still blocked on its exchange; W2's outcome must arrive first.
    let first = wait_outcome(&mut pool, 5000, "W2 while W1 executes");
    assert_eq!(first.worker_id, "W2", "a blocked worker must not stop other workers");
    release.store(true, Ordering::Release);
    let second = wait_outcome(&mut pool, 5000, "W1 after release");
    assert_eq!(second.worker_id, "W1");
}

#[test]
fn cancel_reaches_worker_thread_while_other_worker_executes() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (_repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    pool.spawn("W1", manager_in(root.path(), "W1"), tx.clone(), live.clone(), repaint.clone(),
        Arc::new(ScriptedFactory { delay_ms: 10000, release: None, fail: false, emits: 0 }));
    pool.spawn("W2", manager_in(root.path(), "W2"), tx, live, repaint,
        Arc::new(ScriptedFactory { delay_ms: 2000, release: None, fail: false, emits: 0 }));
    pool.handle("W1").unwrap().send(GatewayCmd::DispatchProject { actor: actor(), work: work("proj-a", "a1"), lease: lease(), now: 100 }).unwrap();
    pool.handle("W2").unwrap().send(GatewayCmd::DispatchProject { actor: actor(), work: work("proj-b", "b1"), lease: lease(), now: 100 }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(pool.request_cancel("W1"), "cancel must land on the worker currently in flight");
    let mut cancelled = None;
    let mut finished = None;
    for _ in 0..2 {
        let outcome = wait_outcome(&mut pool, 8000, "cancel scenario");
        if outcome.worker_id == "W1" { cancelled = Some(outcome); } else { finished = Some(outcome); }
    }
    let (run, result, _) = expect_exec_done(cancelled.unwrap(), "cancelled W1");
    assert_eq!(result, Ok(()), "a cancelled transport is an unknown outcome, not a manager error");
    let run = run.expect("the run row exists for reconciliation");
    assert_eq!(run.status, "unknown", "cancel exits through the transport checkpoint into the unknown row");
    assert!(run.detail["reason"].as_str().unwrap_or("").contains("cancelled"),
        "the row reason must carry the cancellation: {}", run.detail["reason"]);
    let (_, result, _) = expect_exec_done(finished.unwrap(), "unrelated W2");
    assert_eq!(result, Ok(()), "cancelling W1 must not disturb W2");
    assert!(!pool.request_cancel("W1"), "no dispatch is in flight after the outcome");
}

#[test]
fn live_output_forwarded_via_shared_buffer_and_repaint() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    let handle = pool.spawn("B", manager_in(root.path(), "B"), tx, live.clone(), repaint,
        Arc::new(ScriptedFactory { delay_ms: 0, release: None, fail: false, emits: 2 }));
    handle.send(GatewayCmd::DispatchProject { actor: actor(), work: work("cdlw-demo", "a1"), lease: lease(), now: 100 }).unwrap();
    let outcome = wait_outcome(&mut pool, 5000, "live output forwarding");
    let (_run, _result, outputs) = expect_exec_done(outcome, "live output forwarding");
    for stage in ["stage-0", "stage-1"] {
        assert!(outputs.iter().any(|o| matches!(o, LiveOutput::Stage(event) if event.stage == stage)),
            "ExecDone.outputs must carry transport stage {stage}");
        assert!(live.lock().unwrap().iter().any(|o| matches!(o, LiveOutput::Stage(event) if event.stage == stage)),
            "shared live buffer must carry transport stage {stage}");
    }
    assert!(repaint_count.load(Ordering::SeqCst) >= 2, "every forwarded output requests a repaint");
}

#[test]
fn shutdown_stops_the_worker_thread() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (_repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    let handle = pool.spawn("B", manager_in(root.path(), "B"), tx, live, repaint,
        Arc::new(ScriptedFactory { delay_ms: 0, release: None, fail: false, emits: 0 }));
    pool.shutdown();
    let cmd = GatewayCmd::DispatchProject { actor: actor(), work: work("cdlw-demo", "a1"), lease: lease(), now: 100 };
    assert!(handle.send(cmd).is_err(), "after shutdown the thread is gone, so the command channel is closed");
    assert!(pool.try_recv().is_none());
}

#[test]
fn dispatch_failure_without_run_row_reports_failed() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let mut pool = GatewayPool::new(rx);
    let (_repaint_count, repaint) = repaint_counter();
    let live: Arc<Mutex<Vec<LiveOutput>>> = Arc::new(Mutex::new(Vec::new()));
    let handle = pool.spawn("W", manager_in(root.path(), "W"), tx, live, repaint, Arc::new(RefusingFactory));
    handle.send(GatewayCmd::DispatchProject { actor: actor(), work: work("cdlw-demo", "a1"), lease: lease(), now: 100 }).unwrap();
    let outcome = wait_outcome(&mut pool, 5000, "factory refusal");
    assert_eq!(outcome.worker_id, "W");
    match outcome.payload {
        GatewayPayload::Failed { message,.. } => assert!(message.contains("refuse"), "factory error surfaces: {message}"),
        other => panic!("expected Failed, got {other:?}"),
    }
    // The refusal happened before the run row was written: the ledger stays empty.
    let runs_db = rusqlite::Connection::open_with_flags(
        root.path().join("W/state/controller.sqlite"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let count: i64 = runs_db.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0)).unwrap();
    assert_eq!(count, 0, "a failed dispatch must not reserve a run row");
}
