//! T5 (run reattach) — the controller query entry (§4.2, AC30) and reply
//! classification.
//!
//! The transport is a recording stub that signs its answer against the exact
//! frame the entry just built, so classification is exercised end to end without
//! guessing message ids. No SSH, no worker, no model.
use agentranch::{
    config::Actor,
    core::{
        protocol::{Envelope, PROTOCOL},
        ssh_gateway::{TransportOutput, WorkerTransport},
        ssh_manager::{QueryResult, SshManager},
    },
};
use serde_json::json;

const DEPLOYMENT: &str = "reattach-query";
const KEY_HEX: &str = "07";

/// Signs a `query-result` answering whatever `query` frame it receives.
struct SigningTransport {
    calls: Vec<Vec<u8>>,
    /// `None` -> the ledger state to report; `Some(kind)` -> a non-answer reply.
    session: String,
    epoch: String,
    state: String,
    /// When set, sign with this key instead of the real one (forgery test).
    forge_key: Option<String>,
    /// When true, answer with a non-`query-result` kind (corruption test).
    wrong_kind: bool,
}
impl SigningTransport {
    fn new(session: &str, epoch: &str, state: &str) -> Self {
        Self { calls: Vec::new(), session: session.into(), epoch: epoch.into(), state: state.into(),
            forge_key: None, wrong_kind: false }
    }
}
impl WorkerTransport for SigningTransport {
    fn exchange(&mut self, request: &[u8], _timeout: u64) -> anyhow::Result<TransportOutput> {
        self.calls.push(request.to_vec());
        let query: Envelope = serde_json::from_str(String::from_utf8_lossy(request).trim_end())?;
        let mut reply = Envelope {
            schema: PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(),
            deployment: DEPLOYMENT.into(), from: query.to.clone(), to: "A".into(),
            run_id: query.run_id.clone(), attempt: query.attempt, epoch: query.epoch.clone(),
            kind: if self.wrong_kind { "status".into() } else { "query-result".into() },
            sent_at: query.sent_at, expires_at: query.sent_at + 300,
            payload: json!({
                "schema": "run-query-result/1",
                "worker_artifact_sha256": "ab".repeat(32),
                "ledger": {"state": self.state, "claimed": true, "finished": false,
                           "session": self.session, "epoch": self.epoch},
                "outbox": {"truncated": false, "entries": [
                    {"id":"m1","kind":"report","phase":"terminal","sent":1,"bytes":170000}
                ]}
            }),
            mac: String::new(),
        };
        let key = self.forge_key.as_deref().unwrap_or(KEY_HEX).repeat(32);
        reply.sign(&hex::decode(&key).unwrap())?;
        let mut out = serde_json::to_vec(&reply)?; out.push(b'\n');
        Ok(TransportOutput { stdout: out, stderr: vec![], exit_code: Some(0), failure: None })
    }
}

fn fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("test.key"), "07".repeat(32)).unwrap();
    let controller = json!({"schema":"ao-reason-config/1","mode":"real","role":"controller","deployment":DEPLOYMENT,
        "state_dir":"state",
        "nodes":[{"id":"B","address":"B","key_file":"test.key","slots":1,"templates":["sum-v1"],"admitted":true}]});
    std::fs::write(root.path().join("controller.json"), serde_json::to_vec(&controller).unwrap()).unwrap();
    let config = json!({"schema":"native-ssh-gateway/1","deployment":DEPLOYMENT,"worker_id":"B","host":"b.example","port":22,"user":"worker",
        "known_hosts":"known_hosts","identity_file":"id_ed25519","key_file":"test.key","controller_config":"controller.json","state_dir":"state",
        "remote_worker":"/home/worker/aw-cli","remote_config":"/home/worker/worker.json","artifact_sha256":"ab".repeat(32),"artifact_bytes":123,"timeout_secs":5});
    let path = root.path().join("gateway.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    (root, path)
}

/// Dispatch one run over an offline transport so it lands in `unknown` with a
/// live session, then return the manager plus that run's id/session/epoch.
fn manager_with_unknown_run(path: &std::path::Path) -> (SshManager, String, String, String) {
    let mut manager = SshManager::open(path).unwrap();
    struct Offline;
    impl WorkerTransport for Offline {
        fn exchange(&mut self, _r: &[u8], _t: u64) -> anyhow::Result<TransportOutput> {
            Ok(TransportOutput { stdout: vec![], stderr: b"offline".to_vec(), exit_code: Some(255), failure: Some("offline".into()) })
        }
    }
    manager.dispatch_with_transport(&Actor::Local("query-actor".into()), &mut Offline, 100).unwrap();
    let run = manager.runs().unwrap().into_iter().next().unwrap();
    assert_eq!(run.status, "unknown");
    let session = run.session.clone().expect("dispatch gives the run a session");
    let (id, epoch) = (run.id, run.epoch);
    (manager, id, session, epoch)
}

/// AC30: the entry signs exactly one `query` line, its payload keys are exactly
/// `{schema, attempt}`, the destination is the pinned node, it never builds a
/// `start`, and it writes nothing to the run row or the outbox.
#[test]
fn query_signs_one_frame_and_never_a_start() {
    let (root, path) = fixture();
    let (manager, run_id, session, epoch) = manager_with_unknown_run(&path);

    let db = rusqlite::Connection::open(root.path().join("state/controller.sqlite")).unwrap();
    let body_before: String = db.query_row("SELECT body FROM runs WHERE id=?1", [&run_id], |r| r.get(0)).unwrap();
    let outbox_before: i64 = db.query_row("SELECT count(*) FROM outbox", [], |r| r.get(0)).unwrap();

    let mut wire = SigningTransport::new(&session, &epoch, "running");
    let outcome = manager.query_run_with_transport(&run_id, &mut wire, 200).unwrap();
    assert_eq!(wire.calls.len(), 1, "exactly one exchange");

    let request = &wire.calls[0];
    assert!(request.ends_with(b"\n"), "one newline-terminated line");
    let text = String::from_utf8_lossy(request);
    assert_eq!(text.lines().count(), 1, "exactly one line");
    let frame: Envelope = serde_json::from_str(text.trim_end()).unwrap();
    assert_eq!(frame.kind, "query", "the only frame is a query, never a start");
    assert_eq!(frame.to, "B");
    let keys: std::collections::BTreeSet<&str> = frame.payload.as_object().unwrap().keys().map(|k| k.as_str()).collect();
    assert_eq!(keys, ["schema", "attempt"].into_iter().collect());
    assert_eq!(frame.payload["attempt"], json!(1));

    // The answer is classified from the ledger, carrying the run's own session.
    assert_eq!(outcome.outcome, QueryResult::Running);
    assert_eq!(outcome.session.as_deref(), Some(session.as_str()));
    assert_eq!(outcome.epoch.as_deref(), Some(epoch.as_str()));
    assert_eq!(outcome.artifact_sha256.as_deref(), Some("ab".repeat(32).as_str()));
    assert_eq!(outcome.outbox.len(), 1, "the directory lists the terminal frame");
    assert!(!outcome.truncated);

    // No run bytes and no outbox rows changed.
    let body_after: String = db.query_row("SELECT body FROM runs WHERE id=?1", [&run_id], |r| r.get(0)).unwrap();
    let outbox_after: i64 = db.query_row("SELECT count(*) FROM outbox", [], |r| r.get(0)).unwrap();
    assert_eq!(body_before, body_after, "query writes no run bytes");
    assert_eq!(outbox_before, outbox_after, "query enqueues nothing");
}

/// A forged reply (signed with the wrong key) is `Invalid`, never classified as
/// a real answer.
#[test]
fn a_forged_reply_is_invalid() {
    let (_root, path) = fixture();
    let (manager, run_id, session, epoch) = manager_with_unknown_run(&path);
    let mut wire = SigningTransport::new(&session, &epoch, "running");
    wire.forge_key = Some("08".into());
    let outcome = manager.query_run_with_transport(&run_id, &mut wire, 200).unwrap();
    assert_eq!(outcome.outcome, QueryResult::Invalid);
    assert!(outcome.session.is_none(), "a forged reply yields no ledger data");
}

/// A reply of the wrong kind is `Invalid`, and an offline transport is
/// `Unreachable` — neither is ever mistaken for a real state.
#[test]
fn wrong_kind_and_offline_are_not_adopted() {
    let (_root, path) = fixture();
    let (manager, run_id, session, epoch) = manager_with_unknown_run(&path);

    let mut wrong = SigningTransport::new(&session, &epoch, "running");
    wrong.wrong_kind = true;
    assert_eq!(manager.query_run_with_transport(&run_id, &mut wrong, 200).unwrap().outcome, QueryResult::Invalid);

    struct Offline;
    impl WorkerTransport for Offline {
        fn exchange(&mut self, _r: &[u8], _t: u64) -> anyhow::Result<TransportOutput> {
            Ok(TransportOutput { stdout: vec![], stderr: b"x".to_vec(), exit_code: Some(255), failure: Some("offline".into()) })
        }
    }
    let mut offline = Offline;
    assert_eq!(manager.query_run_with_transport(&run_id, &mut offline, 200).unwrap().outcome, QueryResult::Unreachable);
}

/// A terminal run cannot be queried (the entry refuses before any exchange).
#[test]
fn a_terminal_run_is_not_queryable() {
    let (_root, path) = fixture();
    let (manager, run_id, _session, _epoch) = manager_with_unknown_run(&path);
    // Force the run to a terminal state directly in the ledger.
    let db = rusqlite::Connection::open(_root.path().join("state/controller.sqlite")).unwrap();
    db.execute("UPDATE runs SET status='abandoned', body=json_set(json_set(body,'$.status','abandoned')) WHERE id=?1", [&run_id]).unwrap();
    let mut wire = SigningTransport::new("s", "e", "running");
    let err = manager.query_run_with_transport(&run_id, &mut wire, 200).unwrap_err();
    assert!(err.to_string().contains("run_already_terminal"), "{err}");
    assert!(wire.calls.is_empty(), "a terminal run triggers no exchange");
}

/// The manager exposes abandon and takeover over its durable store; abandon
/// releases the slot without exit proof and records the human reason.
#[test]
fn manager_abandon_releases_the_slot_without_proof() {
    let (root, path) = fixture();
    let (mut manager, run_id, _session, _epoch) = manager_with_unknown_run(&path);
    let run = manager.run(&run_id).unwrap();
    let abandoned = manager.abandon(&run.id, "human gave up", false, Some("q-1"), 300).unwrap();
    assert_eq!(abandoned.status, "abandoned");
    assert_eq!(abandoned.detail["abandon"]["reason"], "human gave up");
    assert_eq!(abandoned.detail["abandon"]["worker_state_unproven"], true);
    assert!(abandoned.detail.get("exit_proof").is_none());
    // Slot released, observable from the ledger.
    let db = rusqlite::Connection::open(root.path().join("state/controller.sqlite")).unwrap();
    let released: i64 = db.query_row("SELECT released FROM assignments WHERE run=?1 AND attempt=1", [&run_id], |r| r.get(0)).unwrap();
    assert_eq!(released, 1);
    // A second abandon is refused (the run is terminal) and leaves it abandoned.
    assert!(manager.abandon(&run_id, "again", false, None, 400).is_err());
    assert_eq!(manager.run(&run_id).unwrap().status, "abandoned");
}

/// The reattach read must turn a worker "done but frames still in outbox" answer
/// into a `Terminal{frames}` outcome by fetching the listed frame -- otherwise
/// the chain stops at `FinishedNoTerminal` and never replays to done. This pins
/// the wiring that was missing from the product path.
#[test]
fn reattach_fetches_the_terminal_frame_into_a_terminal_outcome() {
    use agentranch::core::store::TakeoverOutcome;
    let (_root, path) = fixture();
    let (manager, run_id, session, epoch) = manager_with_unknown_run(&path);

    // The frame the worker would have written; carried back hex-encoded by the
    // fetch exchange. Only its envelope shape matters at this layer.
    let mut frame = Envelope {
        schema: PROTOCOL.into(), message_id: "frame-1".into(), deployment: DEPLOYMENT.into(),
        from: "B".into(), to: "A".into(), run_id: run_id.clone(), attempt: 1, epoch: epoch.clone(),
        kind: "report".into(), sent_at: 100, expires_at: 400,
        payload: json!({"phase": "terminal", "schema": "owner-evidence-report/1"}), mac: String::new(),
    };
    frame.sign(&hex::decode(KEY_HEX.repeat(32)).unwrap()).unwrap();
    let frame_bytes = serde_json::to_vec(&frame).unwrap();
    use sha2::Digest;
    let frame_sha = hex::encode(sha2::Sha256::digest(&frame_bytes));

    struct DoneWithFrame { calls: Vec<String>, session: String, epoch: String, frame: Vec<u8>, frame_sha: String }
    impl WorkerTransport for DoneWithFrame {
        fn exchange(&mut self, request: &[u8], _t: u64) -> anyhow::Result<TransportOutput> {
            let req: Envelope = serde_json::from_str(String::from_utf8_lossy(request).trim_end())?;
            self.calls.push(req.kind.clone());
            let mut reply = Envelope {
                schema: PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(),
                deployment: DEPLOYMENT.into(), from: req.to.clone(), to: "A".into(),
                run_id: req.run_id.clone(), attempt: req.attempt, epoch: req.epoch.clone(),
                kind: String::new(), sent_at: req.sent_at, expires_at: req.sent_at + 300,
                payload: json!(null), mac: String::new(),
            };
            if req.kind == "query" {
                reply.kind = "query-result".into();
                reply.payload = json!({
                    "schema": "run-query-result/1", "worker_artifact_sha256": "ab".repeat(32),
                    "ledger": {"state": "done", "claimed": true, "finished": true,
                               "session": self.session, "epoch": self.epoch},
                    "outbox": {"truncated": false, "entries": [
                        {"id": "frame-1", "kind": "report", "phase": "terminal", "sent": 1, "bytes": self.frame.len()}
                    ]}
                });
            } else {
                reply.kind = "fetch-result".into();
                reply.payload = json!({
                    "schema": "run-frame-fetch-result/1", "message_id": "frame-1",
                    "frame_sha256": self.frame_sha, "offset": 0,
                    "total_bytes": self.frame.len(), "chunk_hex": hex::encode(&self.frame),
                });
            }
            reply.sign(&hex::decode(KEY_HEX.repeat(32)).unwrap())?;
            let mut out = serde_json::to_vec(&reply)?; out.push(b'\n');
            Ok(TransportOutput { stdout: out, stderr: vec![], exit_code: Some(0), failure: None })
        }
    }
    let mut wire = DoneWithFrame { calls: Vec::new(), session: session.clone(), epoch: epoch.clone(),
        frame: frame_bytes, frame_sha };

    let query = manager.reattach_query_with_transport(&run_id, "q-1", &mut wire, 200).unwrap();
    assert_eq!(wire.calls, ["query", "fetch"], "one query then one fetch");
    match query.outcome {
        TakeoverOutcome::Terminal { frames } => {
            assert_eq!(frames.len(), 1);
            assert_eq!(frames[0].message_id, "frame-1");
        }
        other => panic!("expected Terminal outcome, got {other:?}"),
    }
    assert_eq!(query.query_message_id, "q-1");
    assert_eq!(query.session.as_deref(), Some(session.as_str()));
}
