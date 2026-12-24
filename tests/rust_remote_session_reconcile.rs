//! Task 4: reconcile PTY runtime views into the unified ledger and project
//! them back for the snapshot. Pure orchestration: a fake `tails` closure
//! feeds bytes, a real `Store` in a temp dir holds the ledger. No SSH, no
//! helper, no worker process.
use agentranch::{
    config::{Actor, NodeSpec},
    core::remote_ledger::{project_remote_sessions, reconcile_views},
    core::remote_sessions::SessionView,
    core::store::{RemoteRunAdmission, Store},
};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::Path;

const DEPLOYMENT: &str = "remote-session-reconcile";

fn open(path: &Path) -> Store {
    Store::open(path, DEPLOYMENT, &[]).unwrap()
}

fn readback(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(3)).unwrap();
    db
}

fn view(id: &str, mode: &str, status: &str, exit_code: Option<i32>) -> SessionView {
    SessionView {
        id: id.into(),
        label: "demo 会话".into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude".into(),
        mode: mode.into(),
        status: status.into(),
        exit_code,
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

/// Task 6 fixtures: the driver's one-shot query probe and attach step, stubbed
/// for the Task 4 tests (probe fails closed, attach never runs).
fn query_not_found(_id: &str) -> Result<agentranch::core::remote_sessions::QueryReport, anyhow::Error> {
    Ok(agentranch::core::remote_sessions::QueryReport { state: "not_found".into(), exit_code: None, tail: String::new() })
}

fn attach_noop(_id: &str) -> Result<(), anyhow::Error> {
    Ok(())
}

fn rows_by_session(store: &mut Store) -> HashMap<String, (String, String, u64)> {
    store
        .list_remote_sessions(500)
        .unwrap()
        .into_iter()
        .map(|row| (row.session_id, (row.run_id, row.status, row.last_output_seq)))
        .collect()
}

// ---------------------------------------------------------------------------
// 1) unknown session ids are admitted once; mode picks the template
// ---------------------------------------------------------------------------

#[test]
fn reconcile_admits_unknown_session() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let views = vec![
        view("ao-1", "interactive", "running", None),
        view("ao-2", "simple_task", "queued", None),
    ];
    reconcile_views(&views, &no_tails, &query_not_found, &attach_noop, &mut store, 1000).unwrap();

    let rows = rows_by_session(&mut store);
    assert_eq!(rows.len(), 2);
    let (run_1, status_1, _) = rows.get("ao-1").unwrap().clone();
    let (run_2, status_2, _) = rows.get("ao-2").unwrap().clone();
    assert_eq!(status_1, "running", "interactive view lands running");
    assert_eq!(status_2, "queued", "queued view lands queued");

    let db = readback(&path);
    let mut templates: Vec<String> = db
        .prepare("SELECT body FROM runs ORDER BY body")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| {
            let body: serde_json::Value = serde_json::from_str(&r.unwrap()).unwrap();
            body["template"].as_str().unwrap().to_owned()
        })
        .collect();
    templates.sort();
    assert_eq!(templates, vec!["remote-session-v1", "simple-task-v1"]);
    let body_1 = store.run(&run_1).unwrap();
    assert_eq!(body_1.detail["remote"]["label"], "demo 会话");
    assert_eq!(body_1.detail["remote"]["port"], 2202);
    assert_eq!(body_1.detail["remote"]["host"], "10.0.0.5");
    drop(db);

    // The same session ids reconcile again without creating more runs.
    reconcile_views(&views, &no_tails, &query_not_found, &attach_noop, &mut store, 1100).unwrap();
    let db = readback(&path);
    let count: i64 = db
        .query_row("SELECT count(*) FROM runs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 2, "second reconcile must not duplicate runs");
}

// ---------------------------------------------------------------------------
// 2) output tails stream into the ledger behind a persisted byte watermark
// ---------------------------------------------------------------------------

#[test]
fn reconcile_streams_output_and_advances_watermark() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-1"), 1000)
        .unwrap();

    let seen = std::cell::RefCell::new(Vec::new());
    let tails = |_id: &str, offset: u64| -> Option<(u64, Vec<u8>)> {
        seen.borrow_mut().push(offset);
        if offset == 0 {
            Some((100, b"hello world".to_vec()))
        } else {
            None
        }
    };
    let views = vec![view("ao-1", "interactive", "running", None)];
    reconcile_views(&views, &tails, &query_not_found, &attach_noop, &mut store, 1000).unwrap();

    let db = readback(&path);
    let (rows, seq): (i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM remote_session_output),(SELECT last_output_seq FROM remote_sessions LIMIT 1)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(rows, 1, "one combined chunk persisted");
    assert_eq!(seq, 1);
    let chunk: String = db
        .query_row("SELECT chunk FROM remote_session_output WHERE seq=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(chunk.as_bytes(), b"hello world");
    let stream: String = db
        .query_row("SELECT stream FROM remote_session_output WHERE seq=1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stream, "combined");
    drop(db);
    assert_eq!(seen.borrow().clone(), vec![0], "first read starts at byte 0");

    reconcile_views(&views, &tails, &query_not_found, &attach_noop, &mut store, 1100).unwrap();
    assert_eq!(seen.borrow().clone(), vec![0, 100], "second read resumes at the persisted watermark");
    let db = readback(&path);
    let rows: i64 = db
        .query_row("SELECT count(*) FROM remote_session_output", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 1, "no growth must not append rows");
    let bytes: i64 = db
        .query_row("SELECT json_extract(detail_json,'$.output_bytes') FROM remote_sessions LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(bytes, 100, "byte watermark is persisted for the next tick");
}

// ---------------------------------------------------------------------------
// 3) session status changes map onto run statuses with audit rows
// ---------------------------------------------------------------------------

#[test]
fn reconcile_maps_terminal_statuses() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    for id in ["ao-exit", "ao-stop", "ao-fail"] {
        store
            .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission(id), 1000)
            .unwrap();
    }
    let views = vec![
        view("ao-exit", "interactive", "exited", Some(0)),
        view("ao-stop", "interactive", "stopped", None),
        view("ao-fail", "interactive", "failed", Some(1)),
    ];
    reconcile_views(&views, &no_tails, &query_not_found, &attach_noop, &mut store, 1100).unwrap();

    let rows = rows_by_session(&mut store);
    for (id, expected) in [("ao-exit", "done"), ("ao-stop", "cancelled"), ("ao-fail", "failed")] {
        let (run_id, _, _) = rows.get(id).unwrap().clone();
        let run = store.run(&run_id).unwrap();
        assert_eq!(run.status, expected, "{id} maps to {expected}");
    }
    let db = readback(&path);
    let audits: Vec<String> = db
        .prepare("SELECT body FROM audit ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    for action in ["remote_session.exited", "remote_session.stopped", "remote_session.failed"] {
        assert!(audits.iter().any(|body| body.contains(action)), "missing audit {action}");
    }
}

// ---------------------------------------------------------------------------
// 4) AO runs are never touched by the remote reconcile
// ---------------------------------------------------------------------------

#[test]
fn reconcile_does_not_touch_ao_runs() {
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
    let path = root.path().join("state/controller.sqlite");
    let mut store = Store::open(&path, "ao-untouched-check", &[node]).unwrap();
    let ao = store
        .dispatch(&Actor::Local("me".into()), "sum-native-v1", 1000)
        .unwrap();
    let before = store.run(&ao.id).unwrap();

    let views = vec![view("ao-1", "interactive", "running", None)];
    reconcile_views(&views, &no_tails, &query_not_found, &attach_noop, &mut store, 1100).unwrap();

    let after = store.run(&ao.id).unwrap();
    assert_eq!(
        serde_json::to_string(&before).unwrap(),
        serde_json::to_string(&after).unwrap(),
        "AO run body must be identical after reconcile"
    );
    assert_eq!(after.status, "queued", "dispatch produces queued; reconcile must not advance it");
}

// ---------------------------------------------------------------------------
// 5) the ledger projects back into RemoteSessionView rows for the snapshot
// ---------------------------------------------------------------------------

#[test]
fn snapshot_projection_lists_remote_sessions() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-1"), 1000)
        .unwrap();
    store
        .remote_session_transition(&run.id, "exited", Some("pty-9"), Some(0), 1100)
        .unwrap();

    let views = project_remote_sessions(&store).unwrap();
    assert_eq!(views.len(), 1);
    let v = &views[0];
    assert_eq!(v.run_id, run.id);
    assert_eq!(v.session_id, "ao-1");
    assert_eq!(v.label, "demo 会话");
    assert_eq!(v.host, "10.0.0.5");
    assert_eq!(v.port, 2202);
    assert_eq!(v.username, "dev");
    assert_eq!(v.mode, "interactive");
    assert_eq!(v.session_status, "exited");
    assert_eq!(v.run_status, "done");
    assert_eq!(v.exit_code, Some(0));
    assert_eq!(v.remote_session_id.as_deref(), Some("pty-9"));
    assert_eq!(v.last_output_seq, 0);
    assert_eq!(v.reconnect_count, 0);
    assert_eq!(v.updated_at, 1100);
    assert!(v.non_reattachable, "remote templates are never AO reattachable");
    assert!(v.diff_sha256.is_none());
}

// ---------------------------------------------------------------------------
// 修复轮：探测返回 unknown（worker 无法证明远端状态，典型如没有 tmux）时，
// 输出尾部的 __AO_EXIT__ 标记是已在手的权威退出证据（Task 7 裁定：tmux 与
// direct-exec 两种模式都真实携带任务退出码）。已证明的非零退出必须落
// failed，而不是停在 unknown 等人工放弃；已证明的干净退出对 interactive 落
// done，simple_task 的门槛仍要求 diff 摘要、无摘要保持 unknown（spec §5.4）。
// ---------------------------------------------------------------------------

fn query_unknown(_id: &str) -> Result<agentranch::core::remote_sessions::QueryReport, anyhow::Error> {
    Ok(agentranch::core::remote_sessions::QueryReport { state: "unknown".into(), exit_code: None, tail: String::new() })
}

fn disconnected_run(store: &mut Store, session_id: &str, mode: &str, template: &str, output: &[u8]) -> String {
    let admission = RemoteRunAdmission {
        mode: mode.into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude".into(),
        queued: false,
        session_id: session_id.into(),
        label: "demo 会话".into(),
    };
    let run = store
        .admit_remote_run(&Actor::Local("gui".into()), template, &admission, 1000)
        .unwrap();
    store.set_remote_session_identity(&run.id, "ao-1a2b3c4d", 1005).unwrap();
    store.append_remote_output(&run.id, 1, "combined", output, 1010).unwrap();
    store.remote_session_transition(&run.id, "disconnected", Some("ao-1a2b3c4d"), None, 1020).unwrap();
    run.id
}

#[test]
fn unknown_probe_with_nonzero_exit_marker_maps_failed() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-9", "simple_task", "simple-task-v1", b"task output\n__AO_EXIT__3__");

    let views = vec![view("ao-9", "simple_task", "disconnected", Some(3))];
    reconcile_views(&views, &no_tails, &query_unknown, &attach_noop, &mut store, 2000).unwrap();

    let row = store.remote_session_row(&run).unwrap();
    assert_eq!(row.status, "exited", "the proven non-zero exit resolves the session");
    let run_body = store.run(&run).unwrap();
    assert_eq!(run_body.status, "failed", "a proven failure is not parked as unknown");
    assert_eq!(run_body.detail["progress_at"], serde_json::json!(2000));
}

#[test]
fn unknown_probe_with_clean_exit_marker_done_for_interactive() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-8", "interactive", "remote-session-v1", b"work done\n__AO_EXIT__0__");

    let views = vec![view("ao-8", "interactive", "disconnected", None)];
    reconcile_views(&views, &no_tails, &query_unknown, &attach_noop, &mut store, 2000).unwrap();

    assert_eq!(store.remote_session_row(&run).unwrap().status, "exited");
    assert_eq!(store.run(&run).unwrap().status, "done", "a proven clean exit finishes an interactive run");
}

#[test]
fn unknown_probe_clean_exit_stays_unknown_until_diff_digest() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-7", "simple_task", "simple-task-v1", b"__AO_EXIT__0__");

    let views = vec![view("ao-7", "simple_task", "disconnected", Some(0))];
    reconcile_views(&views, &no_tails, &query_unknown, &attach_noop, &mut store, 2000).unwrap();

    assert_eq!(store.remote_session_row(&run).unwrap().status, "unknown",
        "the simple-task gate still demands a diff digest before done");
    assert_eq!(store.run(&run).unwrap().status, "unknown");
}

// ---------------------------------------------------------------------------
// 真实 Worker 修复轮（2026-12-24，Phase B2 实测暴露）：崩溃恢复后 view 恒为
// disconnected、永远不会经 runtime 变 exited——drive_reconnect 的 query
// exited 分支裸 transition 会把 simple_task 直接映射 done（无 diff 证据，违
// §5.4），且 run 终态后每 tick 仍重复探测（SSH 噪声）。query 的 pane 尾部
// 就是恢复的证据，必须走与门槛一致的裁定：非零→failed、零+完整 diff→记
// digest→done、无证据→unknown 且不再探测。
// ---------------------------------------------------------------------------

fn query_exited(
    tail: &'static str,
    counter: std::rc::Rc<std::cell::Cell<u32>>,
) -> impl Fn(&str) -> Result<agentranch::core::remote_sessions::QueryReport, anyhow::Error> {
    move |_id| {
        counter.set(counter.get() + 1);
        Ok(agentranch::core::remote_sessions::QueryReport {
            state: "exited".into(),
            exit_code: Some(0),
            tail: tail.into(),
        })
    }
}

#[test]
fn reconnect_exited_resolves_simple_task_from_query_tail() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-3", "simple_task", "simple-task-v1", b"work\n");

    let tail = "work\n__AO_EXIT__0__\n\n__AO_DIFF_START__\ndiff --git a/x b/x\n+line\n\n__AO_DIFF_END__0__";
    let queries = std::rc::Rc::new(std::cell::Cell::new(0_u32));
    let views = vec![view("ao-3", "simple_task", "disconnected", None)];
    reconcile_views(&views, &no_tails, &query_exited(tail, queries.clone()), &attach_noop, &mut store, 2000).unwrap();

    assert_eq!(store.remote_session_row(&run).unwrap().status, "exited");
    assert_eq!(store.run(&run).unwrap().status, "done",
        "the query tail's complete evidence resolves the recovered run");
    let row = store.remote_session_row(&run).unwrap();
    assert!(row.detail["diff_sha256"].as_str().is_some(), "the digest is recorded from the tail");
    let db = readback(&path);
    let count: i64 = db
        .query_row("SELECT COUNT(*) FROM remote_session_output WHERE run_id=?1 AND stream='diff'", [&run], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 1, "the tail diff is recorded exactly once");
}

#[test]
fn reconnect_exited_resolves_failed_from_query_tail() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-4", "simple_task", "simple-task-v1", b"boom\n");

    // pane_dead_status 是 wrap 里 sleep 的 0，不是任务退出码——尾部标记才是
    // 权威。旧实现裸 transition(exited(Some(0))) 会把失败映射成 done。
    let tail = "boom\n__AO_EXIT__2__";
    let queries = std::rc::Rc::new(std::cell::Cell::new(0_u32));
    let views = vec![view("ao-4", "simple_task", "disconnected", None)];
    reconcile_views(&views, &no_tails, &query_exited(tail, queries.clone()), &attach_noop, &mut store, 2000).unwrap();

    assert_eq!(store.remote_session_row(&run).unwrap().status, "exited");
    assert_eq!(store.run(&run).unwrap().status, "failed",
        "the tail's non-zero marker maps to failed, not done");
    assert!(store.remote_session_row(&run).unwrap().detail["diff_sha256"].as_str().is_none());
}

#[test]
fn reconnect_exited_without_tail_proof_parks_unknown_once() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-5", "simple_task", "simple-task-v1", b"work\n");

    // 尾部没有任何标记：证明不了任何事。pane 已死、内容稳定——探测一次即
    // 可定性，后续 tick 不得继续探测（每次探测都是一次 SSH exec）。
    let queries = std::rc::Rc::new(std::cell::Cell::new(0_u32));
    let views = vec![view("ao-5", "simple_task", "disconnected", None)];
    reconcile_views(&views, &no_tails, &query_exited("work\n", queries.clone()), &attach_noop, &mut store, 2000).unwrap();
    assert_eq!(store.run(&run).unwrap().status, "unknown", "no proof parks the run as unknown");

    reconcile_views(&views, &no_tails, &query_exited("work\n", queries.clone()), &attach_noop, &mut store, 2100).unwrap();
    reconcile_views(&views, &no_tails, &query_exited("work\n", queries.clone()), &attach_noop, &mut store, 2200).unwrap();
    assert_eq!(queries.get(), 1, "the exited probe fires once for a stable dead pane");
}

#[test]
fn resolved_run_stops_the_disconnected_drive() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    let run = disconnected_run(&mut store, "ao-6", "interactive", "remote-session-v1", b"done\n__AO_EXIT__0__");

    // 第一 tick：query exited + 干净标记 → interactive 直接 done。
    let queries = std::rc::Rc::new(std::cell::Cell::new(0_u32));
    let views = vec![view("ao-6", "interactive", "disconnected", None)];
    reconcile_views(&views, &no_tails, &query_exited("done\n__AO_EXIT__0__", queries.clone()), &attach_noop, &mut store, 2000).unwrap();
    assert_eq!(store.run(&run).unwrap().status, "done");
    assert_eq!(queries.get(), 1);

    // 第二 tick：run 已终态——不得翻转 row、不得再探测。
    reconcile_views(&views, &no_tails, &query_exited("done\n__AO_EXIT__0__", queries.clone()), &attach_noop, &mut store, 2100).unwrap();
    assert_eq!(queries.get(), 1, "a resolved run is never re-probed");
    assert_eq!(store.remote_session_row(&run).unwrap().status, "exited", "the row is not flipped back to disconnected");
}
