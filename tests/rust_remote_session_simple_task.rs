//! Task 7: simple-task completion gate (G3). Pure orchestration: a real
//! `Store` holds the ledger, synthetic `SessionView`s play the PTY runtime,
//! and the `tails` closure delivers the remote output bytes — no SSH, no
//! helper. The gate must never report `done` without exit-marker and diff
//! evidence.
#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::{
    config::Actor,
    core::remote_ledger::{extract_diff, reconcile_views},
    core::remote_sessions::{QueryReport, SessionView},
    core::store::{RemoteRunAdmission, Store},
};
use rusqlite::Connection;
use std::cell::Cell;
use std::path::Path;

const DEPLOYMENT: &str = "remote-session-simple-task";

fn open(path: &Path) -> Store {
    Store::open(path, DEPLOYMENT, &[]).unwrap()
}

fn view(id: &str, mode: &str, status: &str, exit_code: Option<i32>) -> SessionView {
    SessionView {
        id: id.into(),
        label: "简单任务".into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude -p '修复'".into(),
        mode: mode.into(),
        status: status.into(),
        exit_code,
        output: String::new(),
        truncated: false,
        detail: String::new(),
    }
}

fn admission(id: &str, mode: &str) -> RemoteRunAdmission {
    RemoteRunAdmission {
        mode: mode.into(),
        host: "10.0.0.5".into(),
        port: 2202,
        username: "dev".into(),
        command: "cd /repo && claude -p '修复'".into(),
        queued: false,
        session_id: id.into(),
        label: "简单任务".into(),
    }
}

fn query_running(_id: &str) -> Result<QueryReport, anyhow::Error> {
    Ok(QueryReport { state: "running".into(), exit_code: None, tail: String::new() })
}

fn attach_noop(_id: &str) -> Result<(), anyhow::Error> {
    Ok(())
}

fn no_tails(_id: &str, _offset: u64) -> Option<(u64, Vec<u8>)> {
    None
}

fn find_row(store: &mut Store, session_id: &str) -> agentranch::core::store::RemoteSessionRow {
    store
        .list_remote_sessions(500)
        .unwrap()
        .into_iter()
        .find(|entry| entry.session_id == session_id)
        .unwrap()
}

fn audits(path: &Path) -> Vec<String> {
    let db = Connection::open(path).unwrap();
    let bodies: Vec<String> = db
        .prepare("SELECT body FROM audit ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    bodies
}

// ---------------------------------------------------------------------------
// 1) the generated command carries the diff markers and still propagates the
//    template's exit code
// ---------------------------------------------------------------------------

#[test]
fn simple_task_command_wraps_diff_with_markers() {
    let command = desktop::sessions::simple_task_command("/home/dev/repo", "claude -p {prompt}", "修复 bug; rm -rf /").unwrap();
    assert!(command.starts_with("cd '/home/dev/repo' && claude -p '修复 bug; rm -rf /'"));
    assert!(command.contains(r#"printf "\n__AO_DIFF_START__\n""#));
    assert!(command.contains("git -C '/home/dev/repo' --no-pager diff"));
    assert!(command.contains(r#"printf "\n__AO_DIFF_END__%s__" "$c""#));
    // The template's own exit code must survive the diff section: the marker
    // printed by the tmux wrap reads `$?` of this whole script.
    assert!(command.ends_with("; exit $agentranch_rc"));
    assert!(desktop::sessions::simple_task_command("/repo", "claude", "x").is_err());
    assert!(desktop::sessions::simple_task_command("/repo", "claude -p {prompt}", "a\nb").is_err());
    assert!(desktop::sessions::simple_task_command("", "claude -p {prompt}", "x").is_err());
}

// ---------------------------------------------------------------------------
// 2) extract_diff parses the region and git's exit code
// ---------------------------------------------------------------------------

#[test]
fn extract_diff_parses_region_and_exit() {
    let text = "task log\n__AO_EXIT__0__\n\n__AO_DIFF_START__\ndiff --git a/x b/x\n+line\n\n__AO_DIFF_END__0__";
    let (diff, code) = extract_diff(text).unwrap();
    assert_eq!(code, 0);
    assert_eq!(diff, "diff --git a/x b/x\n+line\n");
    // An empty diff is a valid region (START directly followed by END).
    let (diff, code) = extract_diff("__AO_DIFF_START__\n\n__AO_DIFF_END__1__").unwrap();
    assert_eq!(diff, "");
    assert_eq!(code, 1);
    // A truncated region (worker died mid-diff) is not evidence.
    assert!(extract_diff("__AO_DIFF_START__\ndiff --git a/x b/x\n").is_none());
    assert!(extract_diff("no markers at all").is_none());
}

// ---------------------------------------------------------------------------
// 3) done requires exit marker 0 AND a diff digest; otherwise never done
// ---------------------------------------------------------------------------

fn reconcile_with_output(store: &mut Store, session: &str, mode: &str, output: &str, exit_code: Option<i32>) {
    let delivered = Cell::new(false);
    let bytes = output.as_bytes().to_vec();
    let total = bytes.len() as u64;
    let tails = move |_id: &str, offset: u64| -> Option<(u64, Vec<u8>)> {
        if offset == 0 && !delivered.replace(true) { Some((total, bytes.clone())) } else { None }
    };
    let views = vec![view(session, mode, "exited", exit_code)];
    reconcile_views(&views, &tails, &query_running, &attach_noop, store, 1000).unwrap();
}

#[test]
fn simple_task_done_requires_exit_marker_and_diff() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission("ao-ok", "simple_task"), 1000)
        .unwrap();
    reconcile_with_output(
        &mut store,
        "ao-ok",
        "simple_task",
        "work\n__AO_EXIT__0__\n\n__AO_DIFF_START__\ndiff --git a/x b/x\n+line\n\n__AO_DIFF_END__0__",
        Some(0),
    );
    let session_row = find_row(&mut store, "ao-ok");
    let run = store.run(&session_row.run_id).unwrap();
    assert_eq!(run.status, "done", "marker 0 + diff digest is the only done path");
    assert!(session_row.detail["diff_sha256"].as_str().is_some(), "the diff digest is recorded");

    // Non-zero exit is failed regardless of evidence.
    let mut store = open(&root.path().join("state/failed.sqlite"));
    store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission("ao-bad", "simple_task"), 1000)
        .unwrap();
    reconcile_with_output(&mut store, "ao-bad", "simple_task", "boom\n__AO_EXIT__2__", Some(2));
    let session_row = find_row(&mut store, "ao-bad");
    assert_eq!(store.run(&session_row.run_id).unwrap().status, "failed");

    // Exit marker present but no diff region: never done.
    let mut store = open(&root.path().join("state/nodiff.sqlite"));
    store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission("ao-nodiff", "simple_task"), 1000)
        .unwrap();
    reconcile_with_output(&mut store, "ao-nodiff", "simple_task", "work\n__AO_EXIT__0__", Some(0));
    let session_row = find_row(&mut store, "ao-nodiff");
    assert_eq!(store.run(&session_row.run_id).unwrap().status, "unknown", "missing diff evidence is not success");
    assert!(audits(&root.path().join("state/nodiff.sqlite")).iter().any(|body| body.contains("remote_session.unknown")));
}

// ---------------------------------------------------------------------------
// 4) the extracted diff lands as its own stream with matching digest
// ---------------------------------------------------------------------------

#[test]
fn diff_stream_rows_recorded() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission("ao-diff", "simple_task"), 1000)
        .unwrap();
    reconcile_with_output(
        &mut store,
        "ao-diff",
        "simple_task",
        "work\n__AO_EXIT__0__\n\n__AO_DIFF_START__\ndiff --git a/x b/x\n+line\n\n__AO_DIFF_END__0__",
        Some(0),
    );
    let session_row = find_row(&mut store, "ao-diff");
    let digest = session_row.detail["diff_sha256"].as_str().unwrap().to_owned();
    let db = Connection::open(&path).unwrap();
    let (stream, chunk, sha): (String, String, String) = db
        .prepare("SELECT stream, chunk, sha256 FROM remote_session_output WHERE run_id=?1 AND stream='diff'")
        .unwrap()
        .query_row([&session_row.run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap();
    assert_eq!(stream, "diff");
    assert_eq!(chunk, "diff --git a/x b/x\n+line\n");
    assert_eq!(sha, digest, "the diff row and the detail digest hash the same text");
}

// ---------------------------------------------------------------------------
// 5) interactive sessions are never gated on diff evidence
// ---------------------------------------------------------------------------

#[test]
fn interactive_exit_ignores_diff_gate() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "remote-session-v1", &admission("ao-live", "interactive"), 1000)
        .unwrap();
    reconcile_with_output(&mut store, "ao-live", "interactive", "plain conversation, no markers", Some(0));
    let session_row = find_row(&mut store, "ao-live");
    assert_eq!(store.run(&session_row.run_id).unwrap().status, "done");
}

// ---------------------------------------------------------------------------
// 修复轮：超 64KiB 的 diff 必须分块写入（append_remote_output 的单块上限会
// 整笔拒绝并让门槛报错），digest 仍按全量 diff 文本计算；门槛停 unknown 的
// 行每 tick 重入时不得把 diff 流重复滚进尾部。
// ---------------------------------------------------------------------------

fn diff_row_count(path: &Path, run_id: &str) -> i64 {
    let db = Connection::open(path).unwrap();
    db.query_row(
        "SELECT COUNT(*) FROM remote_session_output WHERE run_id=?1 AND stream='diff'",
        [run_id],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn gate_chunks_oversized_diff_instead_of_failing() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission("ao-big", "simple_task"), 1000)
        .unwrap();
    // 100KiB 的 diff 正文：单块写入会被 64KiB 上限整笔拒绝。
    // extract_diff 会剥掉 END 前的协议分隔换行，所以正文本身不带尾换行。
    let body = "x".repeat(100 * 1024);
    let output = format!("work\n__AO_EXIT__0__\n\n__AO_DIFF_START__\n{body}\n__AO_DIFF_END__0__");
    reconcile_with_output(&mut store, "ao-big", "simple_task", &output, Some(0));

    let session_row = find_row(&mut store, "ao-big");
    assert_eq!(store.run(&session_row.run_id).unwrap().status, "done",
        "an oversized diff is chunked and the gate still completes");
    assert!(session_row.detail["diff_sha256"].as_str().is_some(), "the digest is recorded");
    use sha2::Digest as _;
    let expected = hex::encode(sha2::Sha256::digest(body.as_bytes()));
    assert_eq!(session_row.detail["diff_sha256"], serde_json::json!(expected),
        "the digest hashes the full diff text, not a chunk");
}

#[test]
fn gate_does_not_reappend_diff_while_parked_unknown() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state/controller.sqlite");
    let mut store = open(&path);
    store
        .admit_remote_run(&Actor::Local("gui".into()), "simple-task-v1", &admission("ao-stay", "simple_task"), 1000)
        .unwrap();
    // 缺 __AO_EXIT__ 标记：diff 已记录但门槛只能停 unknown。
    let output = "work\n\n__AO_DIFF_START__\ndiff --git a/x b/x\n+line\n\n__AO_DIFF_END__0__";
    reconcile_with_output(&mut store, "ao-stay", "simple_task", output, Some(0));
    let run_id = find_row(&mut store, "ao-stay").run_id;
    assert_eq!(store.run(&run_id).unwrap().status, "unknown");
    let count_after_first = diff_row_count(&path, &run_id);
    assert!(count_after_first >= 1, "the diff is recorded once");

    // 第二个 tick：没有新输出，门槛重入——diff 流不得重复追加。
    let views = vec![view("ao-stay", "simple_task", "exited", Some(0))];
    reconcile_views(&views, &no_tails, &query_running, &attach_noop, &mut store, 1100).unwrap();
    assert_eq!(diff_row_count(&path, &run_id), count_after_first,
        "a parked unknown row must not re-append the diff stream each tick");
}
