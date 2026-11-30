//! T5 (run reattach) — Store-layer semantics, first slice.
//!
//! These tests exercise the real `Store` against a real SQLite file. No Runner,
//! transport, worker or model is started: every signed frame below is a local
//! fixture. Table assertions open their own read-only connection to the same
//! file (the established pattern in `rust_boundaries`/`rust_direct_project_work`)
//! so the checks read what was persisted, not a method's return value.
//!
//! Covers: expiry of a reattached run (AC19), `abandoned` as a true terminal for
//! `expire`/`cancel_at` (AC23a/f). The `audit_tx` writer is exercised by a unit
//! test inside `src/core/store.rs` because it is crate-private.
use agentranch::{
    config::{Actor, NodeSpec},
    core::{
        protocol::{Envelope, PROTOCOL},
        store::{Run, Store},
    },
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::Path;

fn node() -> NodeSpec {
    NodeSpec {
        id: "B".into(),
        address: "owned-B/runner".into(),
        key_hex: "07".repeat(32),
        slots: 1,
        admitted: true,
        healthy: true,
        draining: false,
        templates: vec!["sum-native-v1".into()],
    }
}

fn deployment() -> &'static str {
    "reattach-fixture"
}

fn actor() -> Actor {
    Actor::Local("me".into())
}

fn open(path: &Path) -> Store {
    Store::open(path, deployment(), &[node()]).unwrap()
}

/// Independent connection to the same file, for byte-level table checks.
fn readback(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(3)).unwrap();
    db
}

fn run_row(db: &Connection, id: &str) -> (String, String, i64) {
    db.query_row(
        "SELECT body,status,attempt FROM runs WHERE id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

fn outbox_len(db: &Connection) -> i64 {
    db.query_row("SELECT count(*) FROM outbox", [], |r| r.get(0)).unwrap()
}

fn sign(run: &Run, kind: &str, payload: Value, sent_at: u64) -> Envelope {
    let mut message = Envelope {
        schema: PROTOCOL.into(),
        message_id: uuid::Uuid::new_v4().to_string(),
        deployment: deployment().into(),
        from: "B".into(),
        to: "A".into(),
        run_id: run.id.clone(),
        attempt: run.attempt,
        epoch: run.epoch.clone(),
        kind: kind.into(),
        sent_at,
        expires_at: sent_at + 300,
        payload,
        mac: String::new(),
    };
    message.sign(&hex::decode(node().key_hex).unwrap()).unwrap();
    message
}

/// Dispatch one run, assign it, and give it a live session, so it has an
/// assignment + session — the shape `expire` and reattach act on.
fn assigned_running(store: &mut Store, now: u64) -> Run {
    let run = store.dispatch(&actor(), "sum-native-v1", now).unwrap();
    assert_eq!(store.assign_next(now).unwrap().unwrap().run_id, run.id);
    let session = format!("fixture-session-{}", uuid::Uuid::new_v4());
    let frame = sign(
        &run,
        "status",
        json!({ "state": "running", "spawn_intent": true, "session": session }),
        now,
    );
    store.receive(&frame, now).unwrap();
    store.run(&run.id).unwrap()
}


/// Drive a freshly assigned+running run to `unknown`, the state a broken
/// exchange leaves it in — the main abandon/reattach precondition.
fn to_unknown(store: &mut Store, run: &Run, now: u64) {
    let frame = sign(run, "status", json!({
        "state": "unknown", "session": run.session.clone().unwrap()
    }), now);
    store.receive(&frame, now).unwrap();
    assert_eq!(store.run(&run.id).unwrap().status, "unknown");
}

/// Write `detail.reattach.generation` directly, exactly as the takeover action
/// will, so this expiry slice can be tested before the entry point exists.
fn mark_reattached(db: &Connection, run: &Run, generation: u64) {
    let (body, _, _) = run_row(db, &run.id);
    let mut value: Value = serde_json::from_str(&body).unwrap();
    value["detail"]["reattach"]["generation"] = json!(generation);
    db.execute(
        "UPDATE runs SET body=?1 WHERE id=?2",
        params![serde_json::to_string(&value).unwrap(), run.id],
    )
    .unwrap();
}

fn set_deadline(db: &Connection, id: &str, deadline: u64) {
    db.execute(
        "UPDATE runs SET body=json_set(body,'$.deadline',?1) WHERE id=?2",
        params![deadline as i64, id],
    )
    .unwrap();
}

// ---------------------------------------------------------------------------
// AC19 — a reattached run's expiry returns to unknown and stays there (H9)
// ---------------------------------------------------------------------------

#[test]
fn reattached_run_expiry_returns_to_unknown_without_a_cancel_frame() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    let db = readback(&path);
    mark_reattached(&db, &run, 1);
    set_deadline(&db, &run.id, 1200);
    let outbox_before = outbox_len(&db);

    let count = store.expire(1300).unwrap();
    assert!(count >= 1, "the due run must be counted");

    let after = store.run(&run.id).unwrap();
    assert_eq!(after.status, "unknown", "a reattached run returns to unknown");
    assert!(after.detail.get("failure").is_none(), "no failure is written on the reattach fallback");
    assert_eq!(
        after.detail.pointer("/reattach/generation").and_then(Value::as_u64),
        Some(1),
        "generation is not cleared by the fallback"
    );
    assert_eq!(outbox_len(&db), outbox_before, "no cancel frame is enqueued");

    // A second expire changes nothing (idempotent across the 100 ms tick).
    let bytes_after_first = run_row(&db, &run.id);
    let count2 = store.expire(1400).unwrap();
    assert!(count2 >= 1, "an already-unknown, still-due run keeps being counted");
    assert_eq!(run_row(&db, &run.id), bytes_after_first, "second expire changes no byte");
    assert_eq!(outbox_len(&db), outbox_before);
}

#[test]
fn a_reattached_cancel_pending_run_is_not_pulled_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    let db = readback(&path);
    mark_reattached(&db, &run, 1);
    set_deadline(&db, &run.id, 1200);
    let cancelled = store.cancel(&actor(), &run.id).unwrap();
    assert_eq!(cancelled.status, "cancel_pending");
    let outbox_after_cancel = outbox_len(&db);

    store.expire(1300).unwrap();
    let after = store.run(&run.id).unwrap();
    assert_eq!(after.status, "cancel_pending", "expire must not undo the user's cancel");
    assert_eq!(outbox_len(&db), outbox_after_cancel, "the cancel frame is neither resent nor revoked");
    assert_eq!(after.detail.pointer("/reattach/generation").and_then(Value::as_u64), Some(1));
    assert_eq!(after.detail.get("cancel_requested"), Some(&json!(true)));
    assert_eq!(after.detail.get("failure"), Some(&json!("deadline expired")));
}

/// Control: a run with no generation still takes the existing slow path.
#[test]
fn an_ordinary_expired_run_still_enters_cancel_pending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    let db = readback(&path);
    set_deadline(&db, &run.id, 1200);
    let before = outbox_len(&db);

    store.expire(1300).unwrap();
    let after = store.run(&run.id).unwrap();
    assert_eq!(after.status, "cancel_pending");
    assert_eq!(after.detail.get("failure"), Some(&json!("deadline expired")));
    assert_eq!(outbox_len(&db), before + 1, "the cancel frame is enqueued");
    assert!(after.detail.pointer("/reattach/generation").is_none());
}

// ---------------------------------------------------------------------------
// AC23(a) — abandoned is a true terminal for expire
// ---------------------------------------------------------------------------

#[test]
fn abandoned_run_is_skipped_by_expire() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    let db = readback(&path);
    db.execute(
        "UPDATE runs SET status='abandoned', body=json_set(json_set(body,'$.status','abandoned'),'$.deadline',?1) WHERE id=?2",
        params![1200_i64, run.id],
    ).unwrap();
    let bytes = run_row(&db, &run.id);

    // A positive control that must be processed in the same batch.
    let due = store.dispatch(&actor(), "sum-native-v1", 1000).unwrap();
    set_deadline(&db, &due.id, 1200);

    let count = store.expire(1300).unwrap();
    assert!(count >= 1, "the due control run is counted");
    assert_eq!(run_row(&db, &run.id), bytes, "the abandoned run is untouched");
    assert_eq!(store.run(&due.id).unwrap().status, "failed", "control run took the not-started fast path");
}

// ---------------------------------------------------------------------------
// AC23(f) — cancel_at on abandoned is a no-op
// ---------------------------------------------------------------------------

#[test]
fn cancel_on_abandoned_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    let db = readback(&path);
    db.execute(
        "UPDATE runs SET status='abandoned', body=json_set(body,'$.status','abandoned') WHERE id=?1",
        [&run.id],
    ).unwrap();
    let before = run_row(&db, &run.id);
    let outbox_before = outbox_len(&db);

    let returned = store.cancel(&actor(), &run.id).unwrap();
    assert_eq!(returned.status, "abandoned");
    assert_eq!(run_row(&db, &run.id), before, "cancel changes no byte on an abandoned run");
    assert_eq!(outbox_len(&db), outbox_before, "no cancel frame is enqueued");
}

// ---------------------------------------------------------------------------
// AC9/AC10/AC11/AC12/AC26 — abandon
// ---------------------------------------------------------------------------

fn audit_actions(db: &Connection) -> Vec<String> {
    let mut stmt = db.prepare("SELECT body FROM audit ORDER BY seq").unwrap();
    let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap()
        .collect::<Result<Vec<_>, _>>().unwrap();
    rows.into_iter().map(|raw| -> String {
        serde_json::from_str::<Value>(&raw).unwrap()["action"].as_str().unwrap().to_owned()
    }).collect()
}

fn assignment_released(db: &Connection, id: &str) -> bool {
    db.query_row("SELECT released FROM assignments WHERE run=?1 AND attempt=1", [id], |r| r.get::<_, i64>(0))
        .unwrap() == 1
}

#[test]
fn abandon_unknown_releases_once_and_records_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    to_unknown(&mut store, &run, 1050);
    let reason = format!("human abandoned {}", uuid::Uuid::new_v4());

    let abandoned = store.abandon(&actor(), &run.id, &reason, false, Some("q-1"), 1100).unwrap();
    assert_eq!(abandoned.status, "abandoned");
    assert_eq!(abandoned.detail["abandon"]["reason"], reason.as_str());
    assert_eq!(abandoned.detail["abandon"]["worker_state_unproven"], true);
    assert_eq!(abandoned.detail["abandon"]["forced"], false);
    assert!(abandoned.detail.get("retry_safe").is_none(), "abandon is not an exit proof");
    assert!(abandoned.detail.get("exit_proof").is_none());

    let db = readback(&path);
    assert!(assignment_released(&db, &run.id), "the slot is released");
    assert_eq!(audit_actions(&db), vec!["run.abandon"], "one run.abandon audit row");

    // A second abandon is rejected: the run is already `abandoned` (terminal),
    // which is not in the abandonable set. No second release, no second
    // run.abandon; exactly one run.abandon_rejected audit row.
    let before = run_row(&db, &run.id);
    let err = store.abandon(&actor(), &run.id, &reason, false, Some("q-1"), 1200).unwrap_err();
    assert!(err.to_string().contains("execution_not_abandonable"), "{err}");
    assert_eq!(run_row(&db, &run.id), before, "the rejected abandon changed no byte");
    assert_eq!(audit_actions(&db), vec!["run.abandon", "run.abandon_rejected"]);
}

#[test]
fn abandoned_run_cannot_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    to_unknown(&mut store, &run, 1050);
    store.abandon(&actor(), &run.id, "give up", false, None, 1100).unwrap();
    let err = store.retry(&actor(), &run.id, 1).unwrap_err();
    assert!(err.to_string().contains("not safely retryable"), "{err}");
    assert_eq!(store.run(&run.id).unwrap().attempt, 1, "attempt is unchanged");
}

#[test]
fn abandon_refuses_a_running_run_even_with_force() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);

    // A running run cannot be abandoned at all — not even with force. `running`
    // is in the "其余" illegal set, distinct from a `cancel_pending` run whose
    // last observed worker state is still running.
    let running = assigned_running(&mut store, 1000);
    for force in [false, true] {
        let err = store.abandon(&actor(), &running.id, "why", force, None, 1100).unwrap_err();
        assert!(err.to_string().contains("execution_not_abandonable"), "force={force}: {err}");
    }
}

/// Forced abandon of a `cancel_pending` run (worker last seen running) succeeds,
/// preserves existing evidence, and marks forced + unproven (AC12/AC26).
#[test]
fn forced_abandon_of_cancel_pending_preserves_evidence_and_marks_forced() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    store.cancel(&actor(), &run.id).unwrap();
    // cancel_pending, assignment still held.
    let before = store.run(&run.id).unwrap();
    assert_eq!(before.status, "cancel_pending");
    assert_eq!(before.detail.get("cancel_requested"), Some(&json!(true)));

    let abandoned = store.abandon(&actor(), &run.id, "force give up", true, None, 1100).unwrap();
    assert_eq!(abandoned.status, "abandoned");
    assert_eq!(abandoned.detail["abandon"]["forced"], true);
    assert_eq!(abandoned.detail["abandon"]["worker_state_unproven"], true);
    assert_eq!(abandoned.detail.get("cancel_requested"), Some(&json!(true)),
        "existing evidence is not erased");
}

#[test]
fn abandon_of_a_failed_run_without_retry_safe_is_allowed_but_with_retry_safe_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);

    // A failed run without retry_safe (simulated by a direct status frame path is
    // hard to reach safely; construct via ledger like the doc's exception case).
    let failed = assigned_running(&mut store, 1000);
    let db = readback(&path);
    db.execute(
        "UPDATE runs SET status='failed', body=json_set(json_set(body,'$.status','failed'),'$.detail.failure','x') WHERE id=?1",
        [&failed.id],
    ).unwrap();
    let abandoned = store.abandon(&actor(), &failed.id, "failed no proof", true, None, 1100).unwrap();
    assert_eq!(abandoned.status, "abandoned");

    // A failed run WITH retry_safe is not abandonable — use retry instead.
    let retryable = assigned_running(&mut store, 1000);
    db.execute(
        "UPDATE runs SET status='failed', body=json_set(json_set(json_set(body,'$.status','failed'),'$.detail.retry_safe',json('true')),'$.detail.exit_proof',json('{}')) WHERE id=?1",
        [&retryable.id],
    ).unwrap();
    let err = store.abandon(&actor(), &retryable.id, "should use retry", false, None, 1100).unwrap_err();
    assert!(err.to_string().contains("execution_not_abandonable"), "{err}");
}

#[test]
fn abandon_rejects_empty_reason_and_audits_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);

    let err = store.abandon(&actor(), &run.id, "   ", false, None, 1100).unwrap_err();
    assert!(err.to_string().contains("invalid abandon reason"), "{err}");
    let db = readback(&path);
    assert_eq!(audit_actions(&db), vec!["run.abandon_rejected"]);
    assert_eq!(store.run(&run.id).unwrap().status, "running", "no state change");
}

/// An `unknown` run — the main abandon scenario — is abandonable without force
/// and is recorded unproven, not forced (it is the whole point of the action).
#[test]
fn abandon_unknown_needs_no_force() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("controller.sqlite"));
    let run = assigned_running(&mut store, 1000);
    to_unknown(&mut store, &run, 1050);
    let abandoned = store.abandon(&actor(), &run.id, "give up", false, None, 1100).unwrap();
    assert_eq!(abandoned.status, "abandoned");
    assert_eq!(abandoned.detail["abandon"]["forced"], false);
    assert_eq!(abandoned.detail["abandon"]["worker_state_unproven"], true);
}

/// A `cancel_pending` run whose last worker state is `CancelPending` is
/// "still running": abandoning it needs force, and the forced flag is recorded.
#[test]
fn abandon_cancel_pending_requires_force() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = open(&dir.path().join("controller.sqlite"));
    let run = assigned_running(&mut store, 1000);
    store.cancel(&actor(), &run.id).unwrap();
    let err = store.abandon(&actor(), &run.id, "stop it", false, None, 1100).unwrap_err();
    assert!(err.to_string().contains("worker_still_running"), "{err}");
    let forced = store.abandon(&actor(), &run.id, "stop it", true, None, 1100).unwrap();
    assert_eq!(forced.status, "abandoned");
    assert_eq!(forced.detail["abandon"]["forced"], true);
}

// ---------------------------------------------------------------------------
// AC21 / AC27 — `receive` gate: exchange kinds never land; a reattached run
// ignores late live status/approval/error frames.
// ---------------------------------------------------------------------------

fn inbox_len(db: &Connection) -> i64 {
    db.query_row("SELECT count(*) FROM inbox", [], |r| r.get(0)).unwrap()
}

/// A positive control first (a legal `status` frame is stored), then the four
/// exchange kinds are refused by name and never reach the inbox.
#[test]
fn receive_refuses_exchange_kinds_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);
    let run = assigned_running(&mut store, 1000);
    let db = readback(&path);
    let inbox_before = inbox_len(&db);

    // Positive control: a legal status frame is accepted.
    let ok = sign(&run, "status", json!({"state":"running","session":run.session.clone().unwrap()}), 1010);
    assert!(store.receive(&ok, 1010).unwrap());
    let inbox_after_ok = inbox_len(&db);
    assert_eq!(inbox_after_ok, inbox_before + 1, "a legal status frame is stored");

    // Each exchange kind is refused with the gate's fixed text, not the fallback.
    for kind in ["query", "fetch", "query-result", "fetch-result"] {
        let frame = sign(&run, kind, json!({}), 1020);
        let err = store.receive(&frame, 1020).unwrap_err();
        assert!(err.to_string().contains("unsupported controller event kind"),
            "{kind} must be gated, got: {err}");
        assert!(!err.to_string().contains("invalid controller event kind"),
            "{kind} must hit the gate, not the fallback");
    }
    assert_eq!(inbox_len(&db), inbox_after_ok, "no exchange kind reached the inbox");
}

/// A run reattached to a running state (generation >= 1) refuses late live
/// frames; a plain run still accepts a legal status frame (positive control).
#[test]
fn a_reattached_run_ignores_late_live_frames() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("controller.sqlite");
    let mut store = open(&path);

    // Positive control: a plain unknown run accepts a running status frame.
    let control = assigned_running(&mut store, 1000);
    to_unknown(&mut store, &control, 1050);
    let ok = sign(&control, "status", json!({
        "state": "running", "session": control.session.clone().unwrap()
    }), 1060);
    assert!(store.receive(&ok, 1060).unwrap(), "a plain run accepts the frame");
    assert_eq!(store.run(&control.id).unwrap().status, "running");

    // A reattached run (generation 1, running) refuses status/error frames.
    // Separate store: the control run above still holds the single slot.
    let dir2 = tempfile::tempdir().unwrap();
    let path2 = dir2.path().join("controller.sqlite");
    let mut store = open(&path2);
    let reattached = assigned_running(&mut store, 1000);
    let db = readback(&path2);
    mark_reattached(&db, &reattached, 1);
    let inbox_before = inbox_len(&db);
    let run = store.run(&reattached.id).unwrap();
    assert_eq!(run.status, "running");
    for (kind, payload) in [
        ("status", json!({"state":"running","session":run.session.clone().unwrap()})),
        ("status", json!({"state":"cancel_pending","session":run.session.clone().unwrap()})),
        ("error", json!({"reason":"late"})),
    ] {
        let frame = sign(&run, kind, payload, 1100);
        let err = store.receive(&frame, 1100).unwrap_err();
        assert!(err.to_string().contains("stale runner status after reattach"),
            "{kind} on a reattached run must be refused, got: {err}");
    }
    assert_eq!(inbox_len(&db), inbox_before, "no late frame reached the inbox");
    assert_eq!(store.run(&reattached.id).unwrap().status, "running", "state unchanged");
}
