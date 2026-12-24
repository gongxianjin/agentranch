//! Task 6: reconnect state machine and restart recovery. Pure orchestration
//! tests: a real `Store` in a temp dir holds the ledger, synthetic
//! `SessionView`s play the PTY runtime, and the `query`/`attach` closures are
//! programmable — no SSH, no helper process. The manual `RemoteSession*`
//! commands run against the real service handler with a runtime whose helper
//! paths do not exist (rejections happen before any process spawn).
use agentranch::{
    config::Actor,
    core::remote_ledger::reconcile_views,
    core::remote_sessions::{restore, QueryReport, RemoteSessions, SessionView},
    core::service::{remote_session_command, remote_session_command_with, UiCommand},
    core::store::{RemoteRunAdmission, Store},
};
use std::cell::Cell;
use std::path::Path;

const DEPLOYMENT: &str = "remote-session-reconnect";

fn open(path: &Path) -> Store {
    Store::open(path, DEPLOYMENT, &[]).unwrap()
}

fn view(id: &str, status: &str) -> SessionView {
    SessionView {
        id: id.into(),
        label: "demo 会话".into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude".into(),
        mode: "interactive".into(),
        status: status.into(),
        exit_code: None,
        output: String::new(),
        truncated: false,
        detail: String::new(),
    }
}

fn admission(id: &str) -> RemoteRunAdmission {
    RemoteRunAdmission {
        mode: "interactive".into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude".into(),
        queued: false,
        session_id: id.into(),
        label: "demo 会话".into(),
    }
}

fn no_tails(_id: &str, _offset: u64) -> Option<(u64, Vec<u8>)> {
    None
}

fn report(state: &str, exit_code: Option<i32>) -> QueryReport {
    QueryReport { state: state.into(), exit_code, tail: String::new() }
}

fn audits(path: &Path) -> Vec<String> {
    let db = rusqlite::Connection::open(path).unwrap();
    let bodies: Vec<String> = db
        .prepare("SELECT body FROM audit ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    bodies
}

fn row(store: &mut Store, session_id: &str) -> agentranch::core::store::RemoteSessionRow {
    store
        .list_remote_sessions(500)
        .unwrap()
        .into_iter()
        .find(|row| row.session_id == session_id)
        .unwrap()
}

// ---------------------------------------------------------------------------
// 1) an unexpected helper exit writes disconnected + run unknown once
// ---------------------------------------------------------------------------

#[test]
fn unexpected_exit_enters_disconnected_and_run_unknown() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-1"), 1000)
        .unwrap();

    let query = |_id: &str| -> Result<QueryReport, anyhow::Error> { Err(anyhow::anyhow!("ssh unreachable")) };
    let attach = |_id: &str| -> Result<(), anyhow::Error> { panic!("no attach is expected while the probe fails") };
    let views = vec![view("ao-1", "disconnected")];
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1000).unwrap();

    let row = row(&mut store, "ao-1");
    assert_eq!(row.status, "disconnected", "the session row records the disconnect");
    assert_eq!(row.reconnect_count, 1, "the failed probe counted as attempt 1");
    assert_eq!(row.detail["next_retry_at"], 1001, "next retry backs off 1s");
    let run = store.run(&row.run_id).unwrap();
    assert_eq!(run.status, "unknown", "an unexplained exit leaves the run unknown");
    assert!(audits(&path).iter().any(|body| body.contains("remote_session.unknown")), "audit names the unknown event");
}

// ---------------------------------------------------------------------------
// 2) a live remote session is reattached without re-executing the command
// ---------------------------------------------------------------------------

#[test]
fn auto_reconnect_attaches_without_reexecuting() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-1"), 1000)
        .unwrap();
    let digest_before = row(&mut store, "ao-1").command_digest;

    let attach_calls = Cell::new(0_u32);
    let query = |_id: &str| -> Result<QueryReport, anyhow::Error> { Ok(report("running", None)) };
    let attach = |_id: &str| -> Result<(), anyhow::Error> {
        attach_calls.set(attach_calls.get() + 1);
        Ok(())
    };
    let views = vec![view("ao-1", "disconnected")];
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1000).unwrap();

    assert_eq!(attach_calls.get(), 1, "exactly one attach attempt");
    let row = row(&mut store, "ao-1");
    assert_eq!(row.status, "running", "the session row returns to running");
    assert_eq!(row.reconnect_count, 1, "one successful reconnect");
    assert_eq!(row.command_digest, digest_before, "the command was never re-admitted");
    assert!(row.detail["next_retry_at"].is_null(), "no pending retry after a successful attach");
    let run = store.run(&row.run_id).unwrap();
    assert_eq!(run.status, "running", "the run returns to running");
}

// ---------------------------------------------------------------------------
// 3) a finished remote task reports the real exit code into the ledger
// ---------------------------------------------------------------------------

#[test]
fn query_exited_writes_terminal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    for id in ["ao-ok", "ao-bad"] {
        store
            .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission(id), 1000)
            .unwrap();
    }
    let query = |id: &str| -> Result<QueryReport, anyhow::Error> {
        Ok(report("exited", Some(if id == "ao-ok" { 0 } else { 2 })))
    };
    let attach = |_id: &str| -> Result<(), anyhow::Error> { panic!("a finished task is never reattached") };
    let views = vec![view("ao-ok", "disconnected"), view("ao-bad", "disconnected")];
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1000).unwrap();

    for (id, expected) in [("ao-ok", "done"), ("ao-bad", "failed")] {
        let row = row(&mut store, id);
        assert_eq!(row.status, "exited");
        let run = store.run(&row.run_id).unwrap();
        assert_eq!(run.status, expected, "{id} maps the reported exit code to {expected}");
    }
}

// ---------------------------------------------------------------------------
// 4) not_found burns the retry budget, never fakes success
// ---------------------------------------------------------------------------

#[test]
fn query_not_found_is_unknown_never_success() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-1"), 1000)
        .unwrap();

    let calls = Cell::new(0_u32);
    let query = |_id: &str| -> Result<QueryReport, anyhow::Error> {
        calls.set(calls.get() + 1);
        Ok(report("not_found", None))
    };
    let attach = |_id: &str| -> Result<(), anyhow::Error> { panic!("a missing session is never reattached") };
    let views = vec![view("ao-1", "disconnected")];
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1000).unwrap();
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1001).unwrap();
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1004).unwrap();
    reconcile_views(&views, &no_tails, &query, &attach, &mut store, 1010).unwrap();

    assert_eq!(calls.get(), 3, "three probes total; the fourth reconcile must not probe");
    let row = row(&mut store, "ao-1");
    assert_eq!(row.reconnect_count, 3);
    assert_eq!(row.status, "unknown");
    let run = store.run(&row.run_id).unwrap();
    assert_eq!(run.status, "unknown", "a vanished session is never reported as success");
    assert!(audits(&path).iter().any(|body| body.contains("remote_session.unknown")));
}

// ---------------------------------------------------------------------------
// 5) manual query/reconnect/abandon respect the run's state
// ---------------------------------------------------------------------------

#[test]
fn manual_commands_respect_state() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let sessions = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    let now = 1000_u64;

    let run = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-done"), 1000)
        .unwrap();
    store.remote_session_transition(&run.id, "exited", None, Some(0), 1000).unwrap();
    assert!(remote_session_command(&mut store, &sessions, UiCommand::RemoteSessionQuery { run_id: run.id.clone() }, now).is_err());
    assert!(remote_session_command(&mut store, &sessions, UiCommand::RemoteSessionReconnect { run_id: run.id.clone() }, now).is_err());
    assert!(remote_session_command(
        &mut store,
        &sessions,
        UiCommand::RemoteSessionAbandon { run_id: run.id.clone(), reason: "反正也结束了".into() },
        now
    )
    .is_err(), "terminal runs are never abandoned again");

    let unknown = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-unknown"), 1000)
        .unwrap();
    store.remote_session_transition(&unknown.id, "disconnected", None, None, 1000).unwrap();
    assert!(remote_session_command(
        &mut store,
        &sessions,
        UiCommand::RemoteSessionAbandon { run_id: unknown.id.clone(), reason: "   ".into() },
        now
    )
    .is_err(), "a reason is required");
    assert!(remote_session_command(
        &mut store,
        &sessions,
        UiCommand::RemoteSessionAbandon { run_id: unknown.id.clone(), reason: "x".repeat(513) },
        now
    )
    .is_err(), "the reason is bounded at 512");
    let abandoned = remote_session_command(
        &mut store,
        &sessions,
        UiCommand::RemoteSessionAbandon { run_id: unknown.id.clone(), reason: "会话已无接管价值".into() },
        now,
    )
    .unwrap();
    assert_eq!(abandoned["status"], "abandoned");
    assert_eq!(store.run(&unknown.id).unwrap().status, "abandoned");
    assert!(audits(&path).iter().any(|body| body.contains("run.abandon")));
}

// ---------------------------------------------------------------------------
// 修复轮（2026-12-24，打包 GUI 崩溃恢复实机验收暴露）：手工“查询远端”对
// exited 的 simple_task 曾用 report.exit_code 裸 transition —— 那是 wrap 的
// sleep 状态码，不是任务的 __AO_EXIT__ 标记，且 done 不记 diff 摘要（违
// spec §5.4，与 drive_reconnect 的裁定不一致）。手工查询必须走同一条
// resolve_tail_evidence 裁定：marker 权威、diff 是 done 的必要证据、无证据
// park unknown 并 latch。
// ---------------------------------------------------------------------------

fn simple_task_admission(id: &str) -> RemoteRunAdmission {
    RemoteRunAdmission {
        mode: "simple_task".into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude -p x".into(),
        queued: false,
        session_id: id.into(),
        label: "demo 会话".into(),
    }
}

fn disconnected_simple_task(store: &mut Store, session_id: &str) -> String {
    let run = store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &simple_task_admission(session_id), 1000)
        .unwrap();
    store.set_remote_session_identity(&run.id, session_id, 1005).unwrap();
    store.append_remote_output(&run.id, 1, "combined", b"work\n", 1010).unwrap();
    store.remote_session_transition(&run.id, "disconnected", Some(session_id), None, 1020).unwrap();
    run.id
}

fn manual_query(
    store: &mut Store,
    report: QueryReport,
    run_id: &str,
) -> serde_json::Value {
    let sessions = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    remote_session_command_with(
        store,
        &sessions,
        UiCommand::RemoteSessionQuery { run_id: run_id.into() },
        2000,
        &|_id| Ok(report.clone()),
    )
    .unwrap()
}

#[test]
fn manual_query_resolves_simple_task_from_tail_evidence() {
    use sha2::Digest as _;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_simple_task(&mut store, "ao-tail");

    let tail = "work\n__AO_EXIT__0__\n\n__AO_DIFF_START__\ndiff --git a/x b/x\n+line\n\n__AO_DIFF_END__0__";
    let result = manual_query(&mut store, QueryReport { state: "exited".into(), exit_code: Some(0), tail: tail.into() }, &run);

    assert_eq!(result["run_status"], "done", "the command reports the resolved status");
    assert_eq!(store.run(&run).unwrap().status, "done");
    let row = store.remote_session_row(&run).unwrap();
    let diff = agentranch::core::remote_ledger::extract_diff(tail).unwrap().0;
    let expected = hex::encode(sha2::Sha256::digest(diff.as_bytes()));
    assert_eq!(row.detail["diff_sha256"], serde_json::json!(expected),
        "the digest comes from the tail's diff, not the wrap exit code");
    let db = rusqlite::Connection::open(&path).unwrap();
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM remote_session_output WHERE run_id=?1 AND stream='diff'", [&run], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1, "the tail diff is recorded exactly once");
}

#[test]
fn manual_query_tail_marker_beats_report_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_simple_task(&mut store, "ao-wrap0");

    // The wrap's `sleep` status is 0, but the pane tail proves the task
    // failed: the marker is authoritative (reconnect driver comment).
    let result = manual_query(
        &mut store,
        QueryReport { state: "exited".into(), exit_code: Some(0), tail: "boom\n__AO_EXIT__2__".into() },
        &run,
    );

    assert_eq!(result["run_status"], "failed");
    assert_eq!(store.run(&run).unwrap().status, "failed",
        "the tail marker rules the verdict, never the wrap exit code");
}

#[test]
fn manual_query_without_evidence_parks_unknown() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_simple_task(&mut store, "ao-noev");

    // An exited report with a clean wrap code but no tail evidence must not
    // map to done (spec §5.4: never done without proof).
    let result = manual_query(
        &mut store,
        QueryReport { state: "exited".into(), exit_code: Some(0), tail: String::new() },
        &run,
    );

    assert_eq!(result["run_status"], "unknown");
    assert_eq!(store.run(&run).unwrap().status, "unknown");
    let row = store.remote_session_row(&run).unwrap();
    assert_eq!(row.detail["non_reattachable"], serde_json::json!(true),
        "the dead pane cannot change content — latch to stop re-probing");
}

// ---------------------------------------------------------------------------
// 修复轮（2026-12-24，GUI 实机验收暴露）：放弃只把 run 标 abandoned，会话行
// 停在 unknown —— 会话页继续把已放弃的会话渲染成“未知/需恢复”，还提供一
// 个必然被拒（already terminal）的“查询远端”按钮。放弃是终态：会话行必须
// 同步落终态，UI 才能显示“已放弃”并停用恢复操作。
// ---------------------------------------------------------------------------

#[test]
fn abandon_marks_the_session_row_terminal() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &simple_task_admission("ao-giveup"), 1000)
        .unwrap();
    store.set_remote_session_identity(&run.id, "ao-giveup", 1005).unwrap();
    store.remote_session_transition(&run.id, "unknown", Some("ao-giveup"), None, 1010).unwrap();

    let sessions = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    remote_session_command(
        &mut store,
        &sessions,
        UiCommand::RemoteSessionAbandon { run_id: run.id.clone(), reason: "远端状态无法证明".into() },
        2000,
    )
    .unwrap();

    assert_eq!(store.run(&run.id).unwrap().status, "abandoned");
    let session_row = store.remote_session_row(&run.id).unwrap();
    assert_eq!(session_row.status, "abandoned",
        "the session row must land on the same terminal status as the run");
}

// ---------------------------------------------------------------------------
// 6) a manager restart re-arms non-terminal sessions without spawning anything
// ---------------------------------------------------------------------------

#[test]
fn restore_loads_nonterminal_rows_without_spawning() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let running = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-live"), 1000)
        .unwrap();
    // A reattachable live row has its helper identity backfilled by the first
    // reconcile tick; a row without one is latched non-reattachable instead.
    store.set_remote_session_identity(&running.id, "ao-key-live", 1005).unwrap();
    let unknown = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-gone"), 1000)
        .unwrap();
    store.remote_session_transition(&unknown.id, "unknown", Some("ao-key-gone"), None, 1000).unwrap();

    let sessions = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    restore(&sessions, &mut store, 1500).unwrap();

    let views = sessions.views();
    assert_eq!(views.len(), 2, "both non-terminal rows return as entries");
    let live = views.iter().find(|v| v.id == "ao-live").unwrap();
    assert_eq!(live.status, "disconnected", "a running row restarts as disconnected");
    assert_eq!(live.host, "10.0.0.5");
    assert_eq!(live.mode, "interactive");
    let gone = views.iter().find(|v| v.id == "ao-gone").unwrap();
    assert_eq!(gone.status, "unknown");
    assert!(sessions.tail_since("ao-live", 0).is_none(), "restored logs start empty");
    let _ = running;
    // Terminal rows must not return.
    store.remote_session_transition(&running.id, "exited", None, Some(0), 1100).unwrap();
    let other = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    restore(&other, &mut store, 1600).unwrap();
    let views = other.views();
    assert_eq!(views.len(), 1, "terminal runs are not restored");
    assert_eq!(views[0].id, "ao-gone");
}

// ---------------------------------------------------------------------------
// 7) attach/query frames accept command-less specs (restored rows carry no
//    command text — the ledger stores a digest only)
// ---------------------------------------------------------------------------

#[test]
fn attach_and_query_frames_accept_command_less_specs() {
    use agentranch::core::remote_sessions::{SessionSpec, build_frame, build_frame_with};
    let spec = SessionSpec {
        label: "demo 会话".into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        password: "secret".into(),
        known_hosts: String::new(),
        command: String::new(),
        cols: 120,
        rows: 36,
        mode: "interactive".into(),
    };
    assert!(build_frame(&spec).is_err(), "starting a session still requires a command");
    assert!(build_frame_with(&spec, "ao-1234abcd", "attach").is_ok());
    assert!(build_frame_with(&spec, "ao-1234abcd", "query").is_ok());
    assert!(build_frame_with(&spec, "ao-1234abcd", "new").is_err());
}

// ---------------------------------------------------------------------------
// 8) a row the helper never identified is latched non-reattachable instead of
//    gaining an invented session identity (spec §5.1: never fabricate a
//    remote_session_id — mark the row unrecoverable)
// ---------------------------------------------------------------------------

#[test]
fn restore_marks_unidentified_rows_non_reattachable() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let unmarked = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-noid"), 1000)
        .unwrap();
    store.remote_session_transition(&unmarked.id, "disconnected", None, None, 1000).unwrap();

    let sessions = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    restore(&sessions, &mut store, 2000).unwrap();

    let views = sessions.views();
    assert!(views.iter().all(|view| view.id != "ao-noid"),
        "an unidentified row has nothing to reattach — no entry is seeded: {views:?}");
    let restored = row(&mut store, "ao-noid");
    assert_eq!(restored.remote_session_id, None, "the ledger must not gain an invented identity");
    assert_eq!(restored.detail["non_reattachable"], serde_json::json!(true),
        "the row is latched non-reattachable");
}

// ---------------------------------------------------------------------------
// 9) a restored entry's empty password is refilled in memory before attach:
//    restored specs carry no password, the frame builder rejects one, and the
//    UI refill unblocks query/reconnect without anything touching the ledger
// ---------------------------------------------------------------------------

#[test]
fn restored_entry_accepts_password_refill() {
    use agentranch::core::remote_sessions::build_frame_with;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-live"), 1000)
        .unwrap();
    store.set_remote_session_identity(&run.id, "ao-1a2b3c4d", 1005).unwrap();
    store.remote_session_transition(&run.id, "disconnected", Some("ao-1a2b3c4d"), None, 1010).unwrap();

    let sessions = RemoteSessions::with_paths(Path::new("missing-python").into(), Path::new("missing-helper").into());
    restore(&sessions, &mut store, 2000).unwrap();
    let spec = sessions.entry_spec("ao-live").expect("the reattachable row returns as an entry");
    assert_eq!(spec.password, "", "restored specs carry no password");
    assert!(build_frame_with(&spec, "ao-1a2b3c4d", "attach").is_err(),
        "an empty password cannot build an attach frame");

    sessions.set_password("ao-live", "secret").unwrap();
    let spec = sessions.entry_spec("ao-live").unwrap();
    assert_eq!(spec.password, "secret", "the refill lands on the entry spec only");
    assert!(build_frame_with(&spec, "ao-1a2b3c4d", "attach").is_ok(),
        "the refilled spec builds the reconnect frame");
}
