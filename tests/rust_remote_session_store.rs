//! Distributed sessions closure — Store-layer ledger (G1, Task 1).
//!
//! Real `Store` against a real SQLite file, following the established
//! pattern of `rust_reattach_store.rs`: table assertions go through an
//! independent read-only connection so they read what was persisted.
//! No SSH, no helper, no worker.
use agentranch::{
    config::Actor,
    core::store::{
        is_remote_template, RemoteRunAdmission, RemoteSessionRow, Store,
        TakeoverOutcome, TakeoverQuery, REMOTE_SESSION_TEMPLATES,
    },
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

const DEPLOYMENT: &str = "remote-session-store";

fn actor() -> Actor {
    Actor::Local("gui".into())
}

fn open(path: &Path) -> Store {
    Store::open(path, DEPLOYMENT, &[]).unwrap()
}

/// Independent connection to the same file, for byte-level table checks.
fn readback(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(3)).unwrap();
    db
}

fn admission() -> RemoteRunAdmission {
    RemoteRunAdmission {
        mode: "interactive".into(),
        host: "10.0.0.5".into(),
        port: 22,
        username: "dev".into(),
        command: "cd /repo && claude --with a-very-secret-prompt".into(),
        queued: false,
        session_id: "ao-1234abcd".into(),
        label: "demo".into(),
    }
}

fn audit_bodies(db: &Connection) -> Vec<String> {
    let mut stmt = db.prepare("SELECT body FROM audit ORDER BY seq").unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

fn run_body(db: &Connection, id: &str) -> Value {
    let raw: String = db
        .query_row("SELECT body FROM runs WHERE id=?1", [id], |r| r.get(0))
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}

// ---------------------------------------------------------------------------
// 1) admission creates run + session rows, nothing else
// ---------------------------------------------------------------------------

#[test]
fn admit_remote_run_creates_run_and_session_rows_without_assignment_or_outbox() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path().join("state/controller.sqlite").as_path());
    let run = store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), 1000)
        .unwrap();
    assert_eq!(run.status, "running");
    assert!(run.session.is_none(), "Run.session stays NULL for remote templates");
    assert_eq!(run.attempt, 1);
    let digest = run.detail["remote"]["command_digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64, "command_digest is a sha256 hex digest");
    assert_eq!(run.detail["remote"]["mode"], json!("interactive"));
    assert_eq!(run.detail["remote"]["command_bytes"], json!(admission().command.len()));

    let db = readback(&root.path().join("state/controller.sqlite"));
    let assignments: i64 = db.query_row("SELECT count(*) FROM assignments", [], |r| r.get(0)).unwrap();
    assert_eq!(assignments, 0, "remote runs never hold an AO node slot");
    let outbox: i64 = db.query_row("SELECT count(*) FROM outbox", [], |r| r.get(0)).unwrap();
    assert_eq!(outbox, 0, "remote runs never enqueue a signed start");

    let rows = store.list_remote_sessions(10).unwrap();
    assert_eq!(rows.len(), 1);
    let row: &RemoteSessionRow = &rows[0];
    assert_eq!(row.run_id, run.id);
    assert_eq!(row.session_id, "ao-1234abcd");
    assert_eq!(row.status, "running");
    assert_eq!(row.mode, "interactive");
    assert_eq!(row.worker_host, "10.0.0.5");
    assert_eq!(row.worker_port, 22);
    assert_eq!(row.worker_username, "dev");
    assert!(row.remote_session_id.is_none(), "helper has not reported an attach identity yet");
    assert_eq!(row.last_output_seq, 0);
    assert_eq!(row.reconnect_count, 0);
}

#[test]
fn admit_queued_lands_as_queued() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path().join("state/controller.sqlite").as_path());
    let mut a = admission();
    a.queued = true;
    let run = store.admit_remote_run(&actor(), "remote-session-v1", &a, 1000).unwrap();
    assert_eq!(run.status, "queued");
    let rows = store.list_remote_sessions(10).unwrap();
    assert_eq!(rows[0].status, "queued");
}

// ---------------------------------------------------------------------------
// 2) template/mode validation
// ---------------------------------------------------------------------------

#[test]
fn admit_rejects_unknown_template_and_bad_mode() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path().join("state/controller.sqlite").as_path());
    let err = store
        .admit_remote_run(&actor(), "sum-v1", &admission(), 1000)
        .unwrap_err();
    assert!(err.to_string().contains("unknown fixed template"), "{err}");
    let mut bad = admission();
    bad.mode = "other".into();
    let err = store
        .admit_remote_run(&actor(), "remote-session-v1", &bad, 1000)
        .unwrap_err();
    assert!(err.to_string().contains("invalid remote session mode"), "{err}");
    assert!(is_remote_template("remote-session-v1"));
    assert!(is_remote_template("simple-task-v1"));
    assert!(!is_remote_template("sum-v1"));
    assert_eq!(REMOTE_SESSION_TEMPLATES.len(), 2);
    let rows = store.list_remote_sessions(10).unwrap();
    assert!(rows.is_empty(), "rejected admissions leave nothing behind");
}

// ---------------------------------------------------------------------------
// 3) takeover guard
// ---------------------------------------------------------------------------

fn remote_run_in_unknown(root: &Path, store: &mut Store, now: u64) -> String {
    let run = store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), now)
        .unwrap();
    let db = readback(&root.join("state/controller.sqlite"));
    db.execute(
        "UPDATE runs SET status='unknown', body=json_set(body,'$.status','unknown') WHERE id=?1",
        [&run.id],
    )
    .unwrap();
    drop(db);
    run.id
}

#[test]
fn takeover_rejects_remote_template_runs() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run_id = remote_run_in_unknown(root.path(), &mut store, 1000);
    let body_before = run_body(&readback(&path), &run_id).to_string();

    let query = TakeoverQuery {
        outcome: TakeoverOutcome::Running,
        session: None,
        query_message_id: "q-1".into(),
        query_started_at: 1100,
    };
    let err = store
        .takeover(&actor(), &run_id, &query, 1100)
        .unwrap_err();
    assert!(err.to_string().contains("remote_run_not_ao_reattachable"), "{err}");
    let audits = audit_bodies(&readback(&path));
    assert!(
        audits.iter().any(|a| a.contains("remote_run_not_ao_reattachable")),
        "rejection is audited: {audits:?}"
    );
    assert_eq!(run_body(&readback(&path), &run_id).to_string(), body_before, "run unchanged");
}

// ---------------------------------------------------------------------------
// 4) expire guard
// ---------------------------------------------------------------------------

#[test]
fn expire_skips_remote_template_runs() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), 1000)
        .unwrap();
    let db = readback(&path);
    db.execute(
        "UPDATE runs SET body=json_set(body,'$.deadline',500) WHERE id=?1",
        [&run.id],
    )
    .unwrap();
    drop(db);
    let expired = store.expire(900).unwrap();
    assert_eq!(expired, 0, "remote runs are never deadline-expired");
    assert_eq!(store.run(&run.id).unwrap().status, "running");
    let outbox: i64 = readback(&path)
        .query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))
        .unwrap();
    assert_eq!(outbox, 0, "no cancel envelope was enqueued");
}

// ---------------------------------------------------------------------------
// 5) transition mapping + audit
// ---------------------------------------------------------------------------

fn transition_case(now_offset: u64, session_status: &str, exit_code: Option<i32>, expected: &str) {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), 1000)
        .unwrap();
    let updated = store
        .remote_session_transition(&run.id, session_status, Some("ao-attach-1"), exit_code, 1000 + now_offset)
        .unwrap();
    assert_eq!(updated.status, expected, "{session_status} maps to {expected}");
    let rows = store.list_remote_sessions(10).unwrap();
    assert_eq!(rows[0].status, session_status);
    if session_status == "exited" {
        assert_eq!(rows[0].remote_session_id.as_deref(), Some("ao-attach-1"));
    }
    let audits = audit_bodies(&readback(&path));
    // 审计 action 跟随映射后的 Run 状态：disconnected→unknown 时记录
    // `remote_session.unknown`（Task 5 引入，reconnect/simple_task 测试均钉住），
    // 其余状态仍记录 helper 上报的 session_status。
    let expected_action = if matches!(session_status, "disconnected" | "unknown") {
        "remote_session.unknown".to_owned()
    } else {
        format!("remote_session.{session_status}")
    };
    assert!(
        audits.iter().any(|a| a.contains(&expected_action)),
        "transition audited: {audits:?}"
    );
}

#[test]
fn remote_session_transition_maps_and_audits() {
    transition_case(1, "running", None, "running");
    transition_case(2, "disconnected", None, "unknown");
    transition_case(3, "exited", Some(0), "done");
    transition_case(4, "exited", Some(2), "failed");
    transition_case(5, "exited", None, "failed");
    transition_case(6, "stopped", None, "cancelled");
    transition_case(7, "failed", None, "failed");
    transition_case(8, "unknown", None, "unknown");
}

#[test]
fn remote_session_transition_rejects_unknown_status_and_missing_run() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path().join("state/controller.sqlite").as_path());
    let run = store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), 1000)
        .unwrap();
    let err = store
        .remote_session_transition(&run.id, "exploded", None, None, 1100)
        .unwrap_err();
    assert!(err.to_string().contains("invalid remote session status"), "{err}");
    let err = store
        .remote_session_transition("missing-run", "running", None, None, 1100)
        .unwrap_err();
    assert!(err.to_string().contains("unknown run"), "{err}");
}

// ---------------------------------------------------------------------------
// 6) AO takeover path unaffected by the guard
// ---------------------------------------------------------------------------

#[test]
fn ao_template_takeover_still_works() {
    use agentranch::config::NodeSpec;
    let root = tempfile::tempdir().unwrap();
    let node = NodeSpec {
        id: "B".into(),
        address: "owned-B/runner".into(),
        key_hex: "07".repeat(32),
        slots: 1,
        admitted: true,
        healthy: true,
        draining: false,
        templates: vec!["sum-native-v1".into()],
    };
    let mut store = Store::open(root.path().join("state/controller2.sqlite").as_path(), "ao-guard-check", &[node]).unwrap();
    let run = store
        .dispatch(&Actor::Local("me".into()), "sum-native-v1", 1000)
        .unwrap();
    let db = readback(&root.path().join("state/controller2.sqlite"));
    db.execute(
        "UPDATE runs SET status='unknown', body=json_set(body,'$.status','unknown') WHERE id=?1",
        [&run.id],
    )
    .unwrap();
    drop(db);
    let query = TakeoverQuery {
        outcome: TakeoverOutcome::Running,
        session: None,
        query_message_id: "q-2".into(),
        query_started_at: 1100,
    };
    // An AO run in `unknown` still reaches the ordinary precondition table;
    // Running with no worker session is refused by the ordinary adoption check
    // (reattach_adopted_without_session), never by the remote-template guard.
    let err = store
        .takeover(&Actor::Local("me".into()), &run.id, &query, 1100)
        .unwrap_err();
    assert!(err.to_string().contains("reattach_adopted_without_session"), "{err}");
    assert!(!err.to_string().contains("remote_run_not_ao_reattachable"), "{err}");
}

// ---------------------------------------------------------------------------
// 7) no credentials or raw command text in the ledger file
// ---------------------------------------------------------------------------

#[test]
fn no_credentials_in_ledger_dump() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let _run = store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), 1000)
        .unwrap();
    drop(store);
    let bytes = std::fs::read(&path).unwrap();
    let dump = String::from_utf8_lossy(&bytes).to_string();
    assert!(
        !dump.contains("a-very-secret-prompt"),
        "raw command text must never reach the ledger file"
    );
    let db = readback(&path);
    let audits = audit_bodies(&db);
    for audit in &audits {
        assert!(!audit.contains("a-very-secret-prompt"), "audit leaks command: {audit}");
    }
    let row_json: String = db
        .query_row("SELECT detail_json FROM remote_sessions LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert!(!row_json.contains("a-very-secret-prompt"), "session detail leaks command");
    let run = run_body(&db, &_run.id);
    assert!(run["remote"].get("command").is_none(), "run detail must keep only the digest");
}

// ---------------------------------------------------------------------------
// Task 2 — output capture: bounded, idempotent
// ---------------------------------------------------------------------------

use agentranch::core::store::REMOTE_OUTPUT_TAIL_BYTES;

fn admitted_run(store: &mut Store) -> String {
    store
        .admit_remote_run(&actor(), "remote-session-v1", &admission(), 1000)
        .unwrap()
        .id
}

#[test]
fn append_remote_output_assigns_sequential_seqs() {
    let root = tempfile::tempdir().unwrap();
    let mut store = open(root.path().join("state/controller.sqlite").as_path());
    let run_id = admitted_run(&mut store);
    assert_eq!(store.append_remote_output(&run_id, 1, "combined", b"one", 1010).unwrap(), 1);
    assert_eq!(store.append_remote_output(&run_id, 1, "combined", b"two", 1020).unwrap(), 2);
    assert_eq!(store.append_remote_output(&run_id, 1, "diff", b"-old", 1030).unwrap(), 3);
    let err = store
        .append_remote_output(&run_id, 1, "stdout", b"x", 1040)
        .unwrap_err();
    assert!(err.to_string().contains("invalid remote output stream"), "{err}");
}

#[test]
fn append_remote_output_is_idempotent_on_replayed_seq() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run_id = admitted_run(&mut store);
    let seq1 = store.append_remote_output(&run_id, 1, "combined", b"chunk-a", 1010).unwrap();
    let seq2 = store.append_remote_output(&run_id, 1, "combined", b"chunk-b", 1020).unwrap();
    assert_eq!((seq1, seq2), (1, 2));
    // Crash window: the writer persisted seq=3 but the store's watermark never
    // advanced past 2. Re-sending chunk-c must return the existing seq 3 and
    // never create a duplicate row.
    let chunk_c_digest = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(b"chunk-c"))
    };
    {
        let db = readback(&path);
        db.execute(
            "INSERT INTO remote_session_output(run_id,attempt,seq,stream,chunk,byte_len,sha256,received_at) VALUES(?1,1,3,'combined','chunk-c',7,?2,1025)",
            rusqlite::params![run_id, chunk_c_digest],
        )
        .unwrap();
    }
    let replayed = store
        .append_remote_output(&run_id, 1, "combined", b"chunk-c", 1030)
        .unwrap();
    assert_eq!(replayed, 3, "replay of the unacknowledged write returns seq 3");
    // A completed write re-sent by a buggy caller is NOT a replay: repeated
    // identical terminal output must never be silently dropped.
    let seq4 = store
        .append_remote_output(&run_id, 1, "combined", b"chunk-b", 1040)
        .unwrap();
    assert_eq!(seq4, 4, "re-sending an already-acknowledged chunk lands as seq 4");
    let count: i64 = readback(&path)
        .query_row("SELECT count(*) FROM remote_session_output WHERE run_id=?1", [&run_id], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 4, "exactly one row per seq");
}

#[test]
fn output_tail_is_bounded_with_truncation_flag() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run_id = admitted_run(&mut store);
    let block = vec![b'x'; 64 * 1024];
    for i in 0..12u32 {
        let now = 1010 + i as u64;
        store
            .append_remote_output(&run_id, 1, "combined", &block, now)
            .unwrap();
    }
    let rows = store.list_remote_sessions(10).unwrap();
    assert_eq!(rows[0].detail["output_truncated"], json!(true), "truncation flag is set");
    let total: i64 = readback(&path)
        .query_row("SELECT COALESCE(sum(byte_len),0) FROM remote_session_output WHERE run_id=?1", [&run_id], |r| r.get(0))
        .unwrap();
    assert!(
        (total as usize) <= REMOTE_OUTPUT_TAIL_BYTES + 64 * 1024,
        "bounded tail: {total}"
    );
    // Tail content is the newest bytes, genuinely read back (not faked).
    let last: String = readback(&path)
        .query_row(
            "SELECT chunk FROM remote_session_output WHERE run_id=?1 ORDER BY seq DESC LIMIT 1",
            [&run_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(last, "x".repeat(64 * 1024), "newest block survives trimming");
}
