//! U2 (design §10) — the real-worker `unknown → query → fetch → replay → done`
//! chain, end to end over the real SSH transport.
//!
//! This is the field check the fixture tests cannot make: a genuine Linux worker
//! runs one `sum-v1` owner execution, the controller loses the live terminal
//! (→ `unknown`), and recovery then goes `query` (worker read-only ledger) →
//! `fetch` (recover the worker's own launch+terminal frames) → `replay`
//! (admit them through the same owner admission the live path uses) → `done`.
//!
//! It needs a live worker and is skipped unless `AGENTRANCH_U2_MANIFEST` points
//! at a JSON manifest written by the operator runbook. The manifest names local
//! paths only; no secret is read into this process (the ordinary-user SSH key
//! is read at run time by the bundled paramiko helper from `identity_file`).
use agentranch::{
    config::Actor,
    core::{
        native_worker::clock,
        ssh_gateway::{SshGatewayConfig, SshWorkerTransport, TransportOutput, WorkerTransport},
        ssh_manager::SshManager,
        store::TakeoverOutcome,
    },
};
use serde_json::Value;

/// A transport that performs the real dispatch exchange but then throws the
/// worker's reply away — "the controller never saw the terminal". The run stops
/// at `unknown` on our side while the worker still completed and wrote its
/// launch+terminal frames to its own outbox: the recoverable state U2 targets.
struct DiscardLiveReply<'a> { inner: &'a mut SshWorkerTransport }
impl WorkerTransport for DiscardLiveReply<'_> {
    fn exchange(&mut self, request: &[u8], timeout: u64) -> anyhow::Result<TransportOutput> {
        let _real = self.inner.exchange(request, timeout)?;
        Ok(TransportOutput { stdout: Vec::new(), stderr: b"controller dropped the live reply".to_vec(),
            exit_code: Some(255), failure: Some("live reply dropped".into()) })
    }
}

fn manifest() -> Option<Value> {
    let path = std::env::var_os("AGENTRANCH_U2_MANIFEST")?;
    let raw = std::fs::read(path).expect("U2 manifest readable");
    Some(serde_json::from_slice(&raw).expect("U2 manifest is JSON"))
}

fn transport_for(m: &Value, config: &SshGatewayConfig) -> SshWorkerTransport {
    let helper = std::path::PathBuf::from(m["helper"].as_str().expect("helper"));
    let interpreter = std::path::PathBuf::from(m["interpreter"].as_str().expect("interpreter"));
    let private_key = std::fs::read(m["identity_file"].as_str().expect("identity_file")).expect("read ssh key");
    SshWorkerTransport::with_paramiko_runtime(config.clone(), helper, interpreter, private_key).expect("real transport")
}

#[test]
#[ignore = "needs a live Linux worker; set AGENTRANCH_U2_MANIFEST to the operator manifest"]
fn real_worker_unknown_query_fetch_replay_reaches_done() {
    let Some(m) = manifest() else { eprintln!("AGENTRANCH_U2_MANIFEST unset; skipping"); return; };

    let gateway_config = serde_json::json!({
        "schema": "native-ssh-gateway/1", "deployment": m["deployment"],
        "worker_id": m["worker_id"], "host": m["host"], "port": m["port"], "user": m["user"],
        "known_hosts": m["known_hosts"], "identity_file": m["identity_file"],
        "key_file": m["key_file"], "controller_config": m["controller_config"], "state_dir": m["state_dir"],
        "remote_worker": m["remote_worker"], "remote_config": m["remote_config"],
        "artifact_sha256": m["artifact_sha256"], "artifact_bytes": m["artifact_bytes"],
        "timeout_secs": m["timeout_secs"],
        "launch_mode": m["launch_mode"], "expected_worker_timeout_secs": m["expected_worker_timeout_secs"],
        "remote_library_path": m["remote_library_path"], "remote_library_sha256": m["remote_library_sha256"],
        "remote_library_bytes": m["remote_library_bytes"],
    });
    let state_dir = std::path::Path::new(m["state_dir"].as_str().expect("state_dir"));
    std::fs::create_dir_all(state_dir).unwrap();
    let gateway_path = state_dir.join("gateway-u2.json");
    std::fs::write(&gateway_path, serde_json::to_vec(&gateway_config).unwrap()).unwrap();
    let config: SshGatewayConfig = serde_json::from_value(gateway_config).unwrap();

    let mut manager = SshManager::open(&gateway_path).expect("open real gateway manager");

    // 1) Real dispatch, but DROP the live reply: the worker runs and writes its
    //    frames; our run falls to `unknown` with the slot retained.
    let result = {
        let mut transport = transport_for(&m, &config);
        let mut discard = DiscardLiveReply { inner: &mut transport };
        manager.dispatch_with_transport(&Actor::Local("u2-direct-ssh-manager".into()), &mut discard, clock())
            .expect("real dispatch")
    };
    assert_eq!(result.status, "unknown", "dropping the live reply leaves the run unknown");
    assert!(result.slot_reserved, "the slot stays reserved on the controller");
    let run_id = result.run_id.clone();
    let before = manager.run(&run_id).expect("run exists");
    assert_ne!(before.status, "done");

    // 2) Recover. The delegated deployment waits for the worker to finish before
    //    the channel closes, so by now it has written its launch+terminal frames.
    //    Poll the read-only query until the worker's ledger is terminal, fetch
    //    the frames, and replay them through `takeover`.
    let mut recovered = None;
    for attempt in 0..60 {
        let mut q = transport_for(&m, &config);
        let query = manager.reattach_query_with_transport(&run_id, "u2-query-1", &mut q, clock())
            .expect("read-only reattach query");
        if let TakeoverOutcome::Terminal { frames } = &query.outcome {
            let frame_count = frames.len();
            let run = manager.takeover(&run_id, &query, clock()).expect("takeover replays the worker's terminal");
            recovered = Some((frame_count, run));
            break;
        }
        eprintln!("attempt {attempt}: worker ledger not terminal yet");
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let (frame_count, run) = recovered.expect("the worker's terminal was retrieved and replayed");

    // 3) The chain completed: done, released, owner-admitted with the worker's
    //    own evidence — no second dispatch.
    assert_eq!(run.status, "done", "the replayed terminal admits to done");
    assert_eq!(run.detail["owner_admission"], "admitted");
    assert!(run.detail.get("exit_proof").is_some(), "admission records the exit proof");
    assert!(run.detail.get("report").is_some(), "admission records the worker report");
    assert!(frame_count >= 1, "at least the terminal frame is recovered");
    eprintln!("U2 PASS: run {run_id} unknown -> query -> fetch ({frame_count} frame(s)) -> replay -> done");
}

/// T6 — the resume invariants on the same real-worker recovery path that
/// `aw-cli recover-run` wraps. It pins exactly what T6 must not violate:
///   (a) the interrupted run lands `unknown`, recovery brings it to `done`;
///   (b) recovery never re-dispatches — the controller `outbox` still holds
///       exactly the one original `start`;
///   (c) an opened ledger shows the run was admitted with the worker's own
///       exit proof (no second execution).
///
/// The operator handoff this models is "Manager exited after dispatch; operator
/// re-authenticates and runs `recover-run` on the recorded run". The private key
/// is present here (the recovery step's precondition); the real crash case where
/// the key is gone is documented separately as a design gap, not asserted here.
#[test]
#[ignore = "needs a live Linux worker; set AGENTRANCH_U2_MANIFEST"]
fn t6_resume_recovers_unknown_without_a_second_dispatch() {
    let Some(m) = manifest() else { eprintln!("AGENTRANCH_U2_MANIFEST unset; skipping"); return; };
    let gateway_config = serde_json::json!({
        "schema": "native-ssh-gateway/1", "deployment": m["deployment"],
        "worker_id": m["worker_id"], "host": m["host"], "port": m["port"], "user": m["user"],
        "known_hosts": m["known_hosts"], "identity_file": m["identity_file"],
        "key_file": m["key_file"], "controller_config": m["controller_config"], "state_dir": m["state_dir"],
        "remote_worker": m["remote_worker"], "remote_config": m["remote_config"],
        "artifact_sha256": m["artifact_sha256"], "artifact_bytes": m["artifact_bytes"],
        "timeout_secs": m["timeout_secs"],
        "launch_mode": m["launch_mode"], "expected_worker_timeout_secs": m["expected_worker_timeout_secs"],
        "remote_library_path": m["remote_library_path"], "remote_library_sha256": m["remote_library_sha256"],
        "remote_library_bytes": m["remote_library_bytes"],
    });
    let state_dir = std::path::Path::new(m["state_dir"].as_str().expect("state_dir"));
    std::fs::create_dir_all(state_dir).unwrap();
    let gateway_path = state_dir.join("gateway-t6.json");
    std::fs::write(&gateway_path, serde_json::to_vec(&gateway_config).unwrap()).unwrap();
    let config: SshGatewayConfig = serde_json::from_value(gateway_config).unwrap();
    let mut manager = SshManager::open(&gateway_path).expect("open real gateway manager");

    let result = {
        let mut transport = transport_for(&m, &config);
        let mut discard = DiscardLiveReply { inner: &mut transport };
        manager.dispatch_with_transport(&Actor::Local("t6-recover-manager".into()), &mut discard, clock()).expect("real dispatch")
    };
    assert_eq!(result.status, "unknown", "(a) interrupted run is unknown");
    let run_id = result.run_id.clone();
    let starts_before = manager.start_frames().expect("outbox count");
    assert_eq!(starts_before, 1, "(b) exactly one start was dispatched");

    // Recovery = the exact sequence `aw-cli recover-run` runs.
    let mut recovered = None;
    for _ in 0..60 {
        let mut q = transport_for(&m, &config);
        let query = manager.reattach_query_with_transport(&run_id, "t6-resume-query", &mut q, clock()).expect("reattach query");
        if let TakeoverOutcome::Terminal { frames } = &query.outcome {
            let n = frames.len();
            let run = manager.takeover(&run_id, &query, clock()).expect("takeover");
            recovered = Some((n, run));
            break;
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let (frame_count, run) = recovered.expect("worker terminal retrieved and replayed");

    assert_eq!(run.status, "done", "(a) recovery reaches done");
    assert_eq!(run.detail["owner_admission"], "admitted", "(c) admitted with worker evidence");
    assert!(run.detail.get("exit_proof").is_some(), "(c) exit proof present");
    assert!(frame_count >= 1);
    assert_eq!(manager.start_frames().expect("outbox count"), starts_before,
        "(b) recovery did not enqueue a second start");
    eprintln!("T6 PASS: run {run_id} unknown -> recover ({frame_count} frame(s)) -> done, outbox start stayed {starts_before}");
}

/// T6 via the actual `aw-cli recover-run` command (not the library directly):
/// dispatch a real run, drop the live reply so it stays `unknown`, then shell out
/// to the compiled CLI which performs the T5 query->fetch->replay. This proves the
/// wired command works end to end against a live worker.
#[test]
#[ignore = "needs a live Linux worker; set AGENTRANCH_U2_MANIFEST"]
fn t6_recover_run_cli_recovers_a_live_unknown_run() {
    let Some(m) = manifest() else { eprintln!("AGENTRANCH_U2_MANIFEST unset; skipping"); return; };
    let gateway_config = serde_json::json!({
        "schema": "native-ssh-gateway/1", "deployment": m["deployment"],
        "worker_id": m["worker_id"], "host": m["host"], "port": m["port"], "user": m["user"],
        "known_hosts": m["known_hosts"], "identity_file": m["identity_file"],
        "key_file": m["key_file"], "controller_config": m["controller_config"], "state_dir": m["state_dir"],
        "remote_worker": m["remote_worker"], "remote_config": m["remote_config"],
        "artifact_sha256": m["artifact_sha256"], "artifact_bytes": m["artifact_bytes"],
        "timeout_secs": m["timeout_secs"],
        "launch_mode": m["launch_mode"], "expected_worker_timeout_secs": m["expected_worker_timeout_secs"],
        "remote_library_path": m["remote_library_path"], "remote_library_sha256": m["remote_library_sha256"],
        "remote_library_bytes": m["remote_library_bytes"],
    });
    let base = std::path::Path::new(m["state_dir"].as_str().expect("state_dir")).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&base).unwrap();
    let gateway_path = base.join("gateway-t6-cli.json");
    std::fs::write(&gateway_path, serde_json::to_vec(&gateway_config).unwrap()).unwrap();
    let config: SshGatewayConfig = serde_json::from_value(gateway_config).unwrap();

    // Dispatch with a dropped reply -> unknown.
    let run_id = {
        let mut manager = SshManager::open(&gateway_path).expect("open manager");
        let result = {
            let mut transport = transport_for(&m, &config);
            let mut discard = DiscardLiveReply { inner: &mut transport };
            manager.dispatch_with_transport(&Actor::Local("t6-cli-manager".into()), &mut discard, clock()).expect("dispatch")
        };
        assert_eq!(result.status, "unknown");
        result.run_id
    };

    // The delegated worker finishes before the channel closes; wait until its
    // ledger is terminal, then let the real CLI do the recovery.
    let helper = m["helper"].as_str().expect("helper");
    let interpreter = m["interpreter"].as_str().expect("interpreter");
    let mut last = String::new();
    for _ in 0..40 {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_aw-cli"))
            .args(["recover-run", "--config", gateway_path.to_str().unwrap(),
                   "--run-id", &run_id, "--identity-file", m["identity_file"].as_str().unwrap(),
                   "--helper", helper, "--python", interpreter])
            .output().expect("run aw-cli recover-run");
        last = format!("rc={} out={} err={}", output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim());
        if output.status.success() && String::from_utf8_lossy(&output.stdout).contains("\"status\":\"done\"") {
            let manager = SshManager::open(&gateway_path).ok();
            if let Some(manager) = manager {
                let run = manager.run(&run_id).expect("run");
                assert_eq!(run.status, "done");
                assert_eq!(run.detail["owner_admission"], "admitted");
                assert_eq!(manager.start_frames().expect("starts"), 1, "no second dispatch");
                eprintln!("T6-CLI PASS: run {run_id} recovered to done via aw-cli recover-run");
                return;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    panic!("aw-cli recover-run did not reach done: {last}");
}
