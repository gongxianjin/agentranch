#![cfg(feature = "daemon")]
//! M2 HTTP `Backend` against a real `agentranchd` process.
//!
//! Proves the GUI/CLI client path: `HttpBackend::discover` reads the daemon's
//! `api-endpoint.json`, `snapshot()` returns the published snapshot, and
//! `try_submit` + `drain_updates` round-trip a command result over the SSE
//! stream — all without the client ever touching the backend's SQLite.
use agentranch::api::{
    backend::Backend,
    client::HttpBackend,
};
use agentranch::core::service::UiCommand;
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

#[path = "support/daemon_temp.rs"]
mod daemon_temp;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

fn spawn_daemon(state_dir: &Path) -> ChildGuard {
    ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_agentranchd"))
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--port")
            .arg("0")
            .arg("--real")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn agentranchd"),
    )
}

fn wait_endpoint(state_dir: &Path) -> std::path::PathBuf {
    let path = state_dir.join("api-endpoint.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.is_file() {
        assert!(Instant::now() < deadline, "daemon did not publish api-endpoint.json");
        std::thread::sleep(Duration::from_millis(20));
    }
    path
}

#[test]
fn http_backend_discovers_snapshot_and_round_trips_a_command() {
    let root = daemon_temp::temp_root();
    let state_dir = root.path().join("state");
    let _child = spawn_daemon(&state_dir);
    wait_endpoint(&state_dir);

    let mut backend = HttpBackend::discover(&state_dir).expect("discover running daemon");
    assert!(backend.base_url().starts_with("http://127.0.0.1:"));

    // snapshot(): the published view from the daemon, over HTTP only.
    let snapshot = backend.snapshot();
    assert_eq!(format!("{:?}", snapshot.mode).to_lowercase(), "real");

    // try_submit + drain_updates: a project_create round-trips to a result.
    let request_id = backend.try_submit(UiCommand::ProjectCreate { name: "http backend 项目".into() })
        .expect("submit project_create");
    assert!(request_id >= 1);

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut got = None;
    while Instant::now() < deadline {
        let (_live, results) = backend.drain_updates();
        if let Some(result) = results.into_iter().find(|r| r.request_id == request_id) {
            got = Some(result);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let result = got.expect("command_result arrives on the stream");
    let value = result.result.expect("project_create succeeds");
    let project_id = value["id"].as_str().expect("project id");

    // The same id is visible in the next snapshot the client refreshes.
    backend.disconnect();
    drop(backend);

    let mut again = HttpBackend::discover(&state_dir).expect("reconnect");
    let snapshot = again.snapshot();
    assert!(snapshot.projects.iter().any(|p| p.id == project_id), "snapshot lists the created project");
}

#[test]
fn a_policy_rejected_command_is_busy_not_stopped() {
    // Real mode refuses `dispatch` without a readiness probe (403 command_disabled).
    // The HTTP backend must surface that as "not accepted" (Busy), not "backend
    // stopped" (Stopped), so the GUI does not tell the user to reopen the app.
    use agentranch::core::service::SubmitError;
    let root = daemon_temp::temp_root();
    let state_dir = root.path().join("state");
    let _child = spawn_daemon(&state_dir);
    wait_endpoint(&state_dir);
    let backend = HttpBackend::discover(&state_dir).expect("discover running daemon");
    let error = backend.try_submit(UiCommand::Dispatch { template: "sum-v1".into() }).expect_err("dispatch is disabled in real mode");
    assert_eq!(error, SubmitError::Busy, "a refused command must read as Busy, not Stopped");
}
