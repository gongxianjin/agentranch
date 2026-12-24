//! Real remote-worker acceptance (spec §7 manual gate): 8–10 concurrent
//! simple tasks against a real SSH worker — success rate, latency, and
//! crash-recovery. This drives the production wiring in-process: the packaged
//! helper (`tools/paramiko_session.py` + bundled python) opens real SSH/tmux
//! sessions, and `remote_ledger::reconcile` runs the unified-ledger loop the
//! GUI drives every repaint. It is the same library the release package ships.
//!
//! Skips unless all three env vars are set, so the ordinary suite never
//! touches the network:
//! - `AGENTRANCH_REAL_CREDENTIALS` — path to a credentials JSON (worker
//!   host/username/password); kept outside the repository on purpose.
//! - `AGENTRANCH_REAL_PACKAGE` — extracted release-package directory
//!   (`runtime/python/python.exe` + `tools/paramiko_session.py`).
//! - `AGENTRANCH_REAL_STATE` — base directory for acceptance state.
//!
//! No credential is embedded in this file and nothing it prints is secret.
//! Run the phases one at a time (`cargo test --test rust_real_worker_acceptance <name>`):
//! phase 1 exits the process abruptly on purpose (crash simulation), which
//! would kill any other test running in the same harness process.

#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::core::projects::Projects;
use agentranch::core::remote_ledger;
use agentranch::core::remote_sessions::{restore, RemoteSessions, SessionSpec};
use agentranch::core::store::is_terminal_status;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HOST_DIR: &str = "/root/agentranch-acceptance";

struct Rig {
    host: String,
    username: String,
    password: String,
    python: PathBuf,
    helper: PathBuf,
    state: PathBuf,
}

impl Rig {
    fn from_env() -> Option<Rig> {
        let cred = std::env::var("AGENTRANCH_REAL_CREDENTIALS").ok()?;
        let pkg = std::env::var("AGENTRANCH_REAL_PACKAGE").ok()?;
        let state = std::env::var("AGENTRANCH_REAL_STATE").ok()?;
        let value: Value = match std::fs::read_to_string(&cred) {
            Ok(text) => serde_json::from_str(&text).ok()?,
            Err(_) => return None,
        };
        let worker = &value["worker"];
        let python = PathBuf::from(&pkg).join("runtime").join("python").join("python.exe");
        let helper = PathBuf::from(&pkg).join("tools").join("paramiko_session.py");
        if !python.is_file() || !helper.is_file() {
            eprintln!("real-worker: package incomplete (python.exe or paramiko_session.py missing)");
            return None;
        }
        Some(Rig {
            host: worker["host"].as_str()?.to_owned(),
            username: worker["username"].as_str()?.to_owned(),
            password: worker["password"].as_str()?.to_owned(),
            python,
            helper,
            state: PathBuf::from(state),
        })
    }

    fn sessions(&self) -> RemoteSessions {
        RemoteSessions::with_paths(self.python.clone(), self.helper.clone())
    }

    fn spec(&self, label: &str, directory: &str, template: &str, prompt: &str) -> SessionSpec {
        let command = desktop::sessions::simple_task_command(directory, template, prompt).unwrap();
        SessionSpec {
            label: label.to_owned(),
            host: self.host.clone(),
            port: 22,
            username: self.username.clone(),
            password: self.password.clone(),
            known_hosts: String::new(),
            command,
            cols: 120,
            rows: 36,
            mode: "simple_task".into(),
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

struct Outcome {
    status: String,
    latency_ms: u64,
    exit_marker_seen: bool,
    output_tail: String,
}

/// Tick pump+reconcile until every tracked session id has a terminal run, or
/// the deadline passes. Returns one outcome per session id (missing = timed
/// out non-terminal).
fn drive_until_terminal(
    sessions: &RemoteSessions,
    projects: &mut Projects,
    ids: &[String],
    started: &HashMap<String, Instant>,
    timeout: Duration,
) -> HashMap<String, Outcome> {
    let deadline = Instant::now() + timeout;
    let mut outcomes: HashMap<String, Outcome> = HashMap::new();
    while outcomes.len() < ids.len() && Instant::now() < deadline {
        sessions.pump();
        remote_ledger::reconcile(sessions, projects.ledger(), unix_now()).unwrap();
        let ledger = projects.ledger();
        let rows = ledger.list_remote_sessions(500).unwrap();
        for row in &rows {
            if outcomes.contains_key(&row.session_id) || !ids.contains(&row.session_id) {
                continue;
            }
            let Ok(run) = ledger.run(&row.run_id) else { continue };
            if !is_terminal_status(&run.status) {
                continue;
            }
            let exit_marker_seen = sessions
                .views()
                .iter()
                .any(|view| view.id == row.session_id && view.output.contains("__AO_EXIT__"));
            let output_tail = sessions
                .views()
                .iter()
                .find(|view| view.id == row.session_id)
                .map(|view| {
                    let text = view.output.as_str();
                    let start = text.len().saturating_sub(400);
                    text[start..].to_owned()
                })
                .unwrap_or_default();
            outcomes.insert(
                row.session_id.clone(),
                Outcome {
                    status: run.status.clone(),
                    latency_ms: started
                        .get(&row.session_id)
                        .map(|t| t.elapsed().as_millis() as u64)
                        .unwrap_or(0),
                    exit_marker_seen,
                    output_tail,
                },
            );
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    outcomes
}

fn report(tag: &str, ids: &[String], outcomes: &HashMap<String, Outcome>) {
    let mut latencies: Vec<u64> = ids.iter().filter_map(|id| outcomes.get(id).map(|o| o.latency_ms)).collect();
    latencies.sort_unstable();
    let done = outcomes.values().filter(|o| o.status == "done").count();
    let unknown = outcomes.values().filter(|o| o.status == "unknown").count();
    let failed = outcomes.values().filter(|o| o.status == "failed").count();
    let stats = |p: usize| -> u64 { latencies.get(p.min(latencies.len().saturating_sub(1))).copied().unwrap_or(0) };
    println!(
        "{tag}: total={} done={} failed={} unknown={} nonterminal={} | latency_ms min={} p50={} max={} | success_rate={:.0}%",
        ids.len(),
        done,
        failed,
        unknown,
        ids.len() - outcomes.len(),
        stats(0),
        stats(latencies.len() / 2),
        stats(latencies.len().saturating_sub(1)),
        100.0 * done as f64 / ids.len() as f64,
    );
    for id in ids {
        match outcomes.get(id) {
            Some(o) => println!("  {} {} {}ms marker={}", &id[..8.min(id.len())], o.status, o.latency_ms, o.exit_marker_seen),
            None => println!("  {} NONTERMINAL", &id[..8.min(id.len())]),
        }
    }
}

// ---------------------------------------------------------------------------
// Phase A: 10 concurrent simple tasks — success rate, latency, evidence.
// ---------------------------------------------------------------------------

#[test]
fn real_worker_ten_concurrent_simple_tasks() {
    let Some(rig) = Rig::from_env() else { eprintln!("real-worker: skipped (env not set)"); return };
    let mut projects = Projects::open(&rig.state.join("state-a4")).unwrap();
    let sessions = rig.sessions();
    sessions.set_capacity(&rig.host, 10);

    let mut started: HashMap<String, Instant> = HashMap::new();
    let mut ids: Vec<String> = Vec::new();
    for i in 1..=10u32 {
        let directory = format!("{HOST_DIR}/repo-{i:02}");
        let spec = rig.spec(
            &format!("并发-{i:02}"),
            &directory,
            "echo change-{prompt} >> note.txt && sleep 4",
            "n",
        );
        let id = sessions.start(spec).unwrap();
        started.insert(id.clone(), Instant::now());
        ids.push(id);
    }

    let outcomes = drive_until_terminal(&sessions, &mut projects, &ids, &started, Duration::from_secs(300));
    report("phase-A", &ids, &outcomes);

    for (index, id) in ids.iter().enumerate() {
        let outcome = outcomes.get(id).unwrap_or_else(|| panic!("session {index} never reached a terminal state"));
        assert_eq!(outcome.status, "done", "session {index} ended {}", outcome.status);
        assert!(outcome.exit_marker_seen, "session {index} finished without an exit marker");
    }
}

// ---------------------------------------------------------------------------
// Phase B1/B2: crash mid-run, then restore + password refill + reconnect.
// The task outlives the process (`sleep 45`), so phase 2 must attach to the
// surviving tmux sessions, not re-run anything.
// ---------------------------------------------------------------------------

#[test]
fn real_worker_crash_recovery_phase1() {
    let Some(rig) = Rig::from_env() else { eprintln!("real-worker: skipped (env not set)"); return };
    let mut projects = Projects::open(&rig.state.join("state-b2")).unwrap();
    let sessions = rig.sessions();
    sessions.set_capacity(&rig.host, 4);

    let mut started: HashMap<String, Instant> = HashMap::new();
    let mut ids: Vec<String> = Vec::new();
    for tag in ["r1", "r2"] {
        let directory = format!("{HOST_DIR}/repo-{tag}");
        let spec = rig.spec(
            &format!("断线恢复-{tag}"),
            &directory,
            "echo change-{prompt} >> note.txt && sleep 45",
            "n",
        );
        let id = sessions.start(spec).unwrap();
        started.insert(id.clone(), Instant::now());
        ids.push(id);
    }

    // Tick until both runs are admitted, carry a remote identity, AND the
    // wrap actually started on the worker, then die the way a power cut
    // would. The helper reports HELLO (identity) before it creates the tmux
    // session — crashing on identity alone kills the helper first and the
    // worker keeps nothing (2026-12-24 real-Worker finding). The attach
    // screen's first PTY byte (an ESC) arrives only after
    // `tmux new-session` succeeded, so it is the crash evidence.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        sessions.pump();
        remote_ledger::reconcile(&sessions, projects.ledger(), unix_now()).unwrap();
        let rows = projects.ledger().list_remote_sessions(500).unwrap();
        let tracked: Vec<_> = rows.iter().filter(|row| ids.contains(&row.session_id)).collect();
        let identified = tracked.len() == 2 && tracked.iter().all(|row| row.remote_session_id.is_some());
        let wrap_started = identified
            && tracked.iter().all(|row| {
                projects
                    .ledger()
                    .read_remote_output(&row.run_id, row.attempt)
                    .map(|text| text.contains('\u{1b}'))
                    .unwrap_or(false)
            });
        if wrap_started {
            for row in &tracked {
                println!("PHASE1_READY run={} session={} remote={:?}", row.run_id, &row.session_id[..8], row.remote_session_id.as_deref().map(|s| &s[..8]));
            }
            break;
        }
        assert!(Instant::now() < deadline, "phase1: identity not recorded in time");
        std::thread::sleep(Duration::from_millis(300));
    }
    eprintln!("PHASE1_EXITING_ABRUPTLY (crash simulation, exit 9)");
    std::process::exit(9);
}

#[test]
fn real_worker_crash_recovery_phase2() {
    let Some(rig) = Rig::from_env() else { eprintln!("real-worker: skipped (env not set)"); return };
    let mut projects = Projects::open(&rig.state.join("state-b2")).unwrap();
    let sessions = rig.sessions();

    // Restart path: restore seeds entries from the ledger with empty
    // passwords; the operator (here: the driver) refills them from connection
    // settings before any reconnect can be attempted (Fix B).
    restore(&sessions, projects.ledger(), unix_now()).unwrap();
    let rows = projects.ledger().list_remote_sessions(500).unwrap();
    let mut ids: Vec<String> = Vec::new();
    let mut started: HashMap<String, Instant> = HashMap::new();
    for row in &rows {
        let run = projects.ledger().run(&row.run_id).unwrap();
        if is_terminal_status(&run.status) {
            continue;
        }
        sessions.set_password(&row.session_id, &rig.password).unwrap();
        started.insert(row.session_id.clone(), Instant::now());
        ids.push(row.session_id.clone());
    }
    assert_eq!(ids.len(), 2, "phase2: expected two restorable runs, got {ids:?}");

    let outcomes = drive_until_terminal(&sessions, &mut projects, &ids, &started, Duration::from_secs(300));
    report("phase-B", &ids, &outcomes);

    for id in &ids {
        let outcome = outcomes.get(id).unwrap_or_else(|| panic!("restored session never reached a terminal state"));
        assert_eq!(outcome.status, "done", "restored session ended {}", outcome.status);
    }
}

// ---------------------------------------------------------------------------
// Phase C: one real model task through the same path (gateway/model are
// configured on the worker out-of-band; the template carries no secrets).
// ---------------------------------------------------------------------------

#[test]
fn real_worker_model_task_end_to_end() {
    let Some(rig) = Rig::from_env() else { eprintln!("real-worker: skipped (env not set)"); return };
    let mut projects = Projects::open(&rig.state.join("state-c")).unwrap();
    let sessions = rig.sessions();

    let directory = format!("{HOST_DIR}/repo-model");
    let spec = rig.spec(
        "模型任务",
        &directory,
        // The acceptance worker's SSH user is root; claude refuses
        // --dangerously-skip-permissions under root unless IS_SANDBOX=1 is set
        // (claude's documented opt-in for sandboxed environments). Verified
        // live: without it the CLI exits 1 with the root/sudo refusal message.
        "IS_SANDBOX=1 /root/.local/bin/claude --model glm-5.3-flash --dangerously-skip-permissions -p {prompt}",
        "把 note.txt 的最后一行改成 hello-from-real-worker，不要做其他修改",
    );
    let id = sessions.start(spec).unwrap();
    let mut started = HashMap::new();
    started.insert(id.clone(), Instant::now());

    let outcomes = drive_until_terminal(&sessions, &mut projects, &[id.clone()], &started, Duration::from_secs(900));
    report("phase-C", &[id.clone()], &outcomes);

    let outcome = outcomes.get(&id).unwrap_or_else(|| panic!("model task never reached a terminal state"));
    assert_eq!(outcome.status, "done", "model task ended {} — tail: {}", outcome.status, outcome.output_tail);
    assert!(outcome.exit_marker_seen, "model task finished without an exit marker");
}
