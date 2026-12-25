//! Plan B Task B3: one dedicated thread per worker machine.
//!
//! Each spawned thread owns its [`SshManager`] exclusively (ledger connection
//! and lock directory included), so a long transport exchange on one machine
//! can never block dispatches to another. Outcomes funnel through one pooled
//! channel the GUI drains between frames; a cancel flag reaches only the
//! named worker's in-flight transport, exiting at the same checkpoints the
//! production `SshWorkerTransport` already honours.
//!
//! Interface rulings over the original plan sketch (recorded in the ledger):
//! 1. `DispatchProject`/`RetryProject` carry `lease: CredentialLease` — the
//!    pool thread cannot reach the service's credential store, and the
//!    production path takes a fresh lease per dispatch.
//! 2. `GatewayPool::spawn` takes `&mut self` so handles aggregate in the pool
//!    (`handle`/`worker_ids`/`shutdown` need them).
//! 3. No `Dispatched` payload: `dispatch_project_stream` lands the run row and
//!    runs the exchange in one call, so the thread reports once at completion.
//! 4. `Abandon`/`UserCancel` answer through `ExecDone` too — the returned run
//!    carries the `abandoned`/`cancelled` status for reconciliation.
//! 5. `GatewayHandle::cmd_tx` is private; callers use `send`.
//! 6. A worker thread exits when the outcome receiver is dropped, so a
//!    forgotten pool cannot leak threads.

use crate::config::Actor;
use crate::core::live_output::LiveOutput;
use crate::core::project_work::ProjectWork;
use crate::core::service::GatewayTransportFactory;
use crate::core::session_credentials::CredentialLease;
use crate::core::ssh_manager::SshManager;
use crate::core::store::Run;
use anyhow::Result;
use serde_json::json;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

/// Commands accepted by one worker thread. Credential leases ride the command
/// (memory-only channel); they never touch disk or the outcome channel.
#[derive(Debug)]
pub enum GatewayCmd {
    DispatchProject { actor: Actor, work: ProjectWork, lease: CredentialLease, now: u64 },
    RetryProject { actor: Actor, run_id: String, attempt: u32, lease: CredentialLease, now: u64 },
    Abandon { actor: Actor, run_id: String, reason: String, force: bool, query_message_id: Option<String>, now: u64 },
    UserCancel { actor: Actor, run_id: String, reason: String, now: u64 },
    Annotate { run_id: String, key: String, value: serde_json::Value },
    /// Read-only run query (B5): a short new exchange with the worker
    /// credential; never writes the run row or enqueues anything.
    Query { run_id: String, lease: CredentialLease, now: u64 },
    /// Query + adopt (B5): fetches the worker's own frames and replays them
    /// through the live admission path. Never constructs a `start`.
    Takeover { run_id: String, query_message_id: String, lease: CredentialLease, now: u64 },
    /// Legacy sum-v1 dispatch (B5): the direct-SSH demo path, run on the
    /// worker thread like every other exchange.
    SumDispatch { lease: CredentialLease, now: u64 },
    /// Startup reconciliation (B5): every non-terminal run left by a previous
    /// service process becomes `unknown`, slot held, until abandoned/retried.
    StartupReconcile { reason: String },
    Shutdown,
}

/// What one worker thread reports back. For dispatch outcomes the run row is
/// the source of truth: a failed or cancelled exchange surfaces as
/// `result: Ok(())` with `run.status == "unknown"` (the row reason carries the
/// cause) — exactly today's `GatewayResult::unknown` semantics. `result: Err`
/// is reserved for manager-level exceptions (queue/ledger failures) where the
/// exchange may never have started. `ExecDone.run` is `None` only when no run
/// row exists to reconcile.
#[derive(Debug)]
pub enum GatewayPayload {
    ExecDone { run: Option<Run>, result: Result<(), String>, outputs: Vec<LiveOutput>, cancelled: bool },
    /// `origin` names the command that failed ("dispatch" = a project exchange
    /// that never produced a run row; otherwise query/takeover/sum_dispatch/
    /// reconcile). The service routes dispatch failures to project cleanup;
    /// every other origin is diagnostic-only.
    Failed { message: String, origin: &'static str },
    /// A value reply for read-only/one-shot commands (Query, SumDispatch):
    /// the exact JSON the service hands back as its command receipt.
    Queried { report: serde_json::Value },
}

#[derive(Debug)]
pub struct GatewayOutcome { pub worker_id: String, pub payload: GatewayPayload }

#[derive(Clone)]
pub struct GatewayHandle { pub worker_id: String, cmd_tx: Sender<GatewayCmd> }

impl GatewayHandle {
    /// Send a command; `Err` returns the command back once the worker thread
    /// is gone (after `GatewayPool::shutdown`).
    pub fn send(&self, cmd: GatewayCmd) -> Result<(), GatewayCmd> { self.cmd_tx.send(cmd).map_err(|error| error.0) }
}

pub struct GatewayPool {
    rx: Receiver<GatewayOutcome>,
    handles: Vec<GatewayHandle>,
    threads: Vec<(String, std::thread::JoinHandle<()>)>,
    /// worker_id -> cancel flag of the dispatch currently in flight.
    cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

impl GatewayPool {
    pub fn new(rx: Receiver<GatewayOutcome>) -> Self {
        Self::with_cancels(rx, Arc::new(Mutex::new(HashMap::new())))
    }

    /// Pool whose cancel registry is shared with the service: cancel requests
    /// arrive from other threads (GUI/API) that cannot reach the pool handle,
    /// so both sides hold the same map (`request_cancel` semantics unchanged).
    pub fn with_cancels(rx: Receiver<GatewayOutcome>,
                        cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>) -> Self {
        Self { rx, handles: Vec::new(), threads: Vec::new(), cancels }
    }

    /// Spawn the dedicated thread for one worker machine. The thread takes
    /// exclusive ownership of `manager`; the pool keeps only the command
    /// handle and the joined thread handle.
    pub fn spawn(&mut self, worker_id: &str, manager: SshManager, outcomes: Sender<GatewayOutcome>,
                 live: Arc<Mutex<Vec<LiveOutput>>>, repaint: Arc<dyn Fn() + Send + Sync>,
                 factory: Arc<dyn GatewayTransportFactory>) -> GatewayHandle {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<GatewayCmd>();
        let worker = worker_id.to_owned();
        let cancels = self.cancels.clone();
        let thread = std::thread::Builder::new().name(format!("gw-{worker_id}"))
            .spawn(move || worker_loop(worker, cmd_rx, outcomes, manager, live, repaint, factory, cancels))
            .expect("gateway worker thread spawn");
        let handle = GatewayHandle { worker_id: worker_id.to_owned(), cmd_tx };
        self.handles.push(handle.clone());
        self.threads.push((worker_id.to_owned(), thread));
        handle
    }

    /// Drain one pooled outcome, if any (GUI calls this between frames).
    pub fn try_recv(&mut self) -> Option<GatewayOutcome> { self.rx.try_recv().ok() }

    pub fn handle(&self, worker_id: &str) -> Option<&GatewayHandle> {
        self.handles.iter().find(|handle| handle.worker_id == worker_id)
    }

    pub fn worker_ids(&self) -> Vec<String> { self.handles.iter().map(|handle| handle.worker_id.clone()).collect() }

    /// Set the cancel flag of the named worker's in-flight dispatch; the
    /// transport exits at its existing checkpoints (same semantics as the
    /// previous in-service flag, only hosted here). Returns whether a
    /// dispatch was actually in flight.
    pub fn request_cancel(&self, worker_id: &str) -> bool {
        let cancels = self.cancels.lock().expect("gateway cancel registry");
        match cancels.get(worker_id) {
            Some(flag) => { flag.store(true, Ordering::Release); true }
            None => false,
        }
    }

    /// Remove one worker thread: queue `Shutdown`, then join it so the worker's
    /// ServiceLock is released before any replacement manager is opened.
    /// Returns whether a thread existed for this worker.
    pub fn remove(&mut self, worker_id: &str) -> bool {
        let Some(index) = self.threads.iter().position(|(id, _)| id == worker_id) else { return false };
        let _ = self.handle(worker_id).map(|handle| handle.cmd_tx.send(GatewayCmd::Shutdown));
        let (_, thread) = self.threads.remove(index);
        let _ = thread.join();
        self.handles.retain(|handle| handle.worker_id != worker_id);
        true
    }

    /// Stop every worker thread: queue `Shutdown`, then join so a later
    /// `handle.send` deterministically fails after this returns.
    pub fn shutdown(&mut self) {
        for handle in &self.handles { let _ = handle.cmd_tx.send(GatewayCmd::Shutdown); }
        for (_, thread) in self.threads.drain(..) { let _ = thread.join(); }
        self.handles.clear();
    }
}

impl Drop for GatewayPool {
    fn drop(&mut self) { self.shutdown(); }
}

fn worker_loop(worker_id: String, cmd_rx: Receiver<GatewayCmd>, outcomes: Sender<GatewayOutcome>,
               mut manager: SshManager, live: Arc<Mutex<Vec<LiveOutput>>>, repaint: Arc<dyn Fn() + Send + Sync>,
               factory: Arc<dyn GatewayTransportFactory>, cancels: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>) {
    while let Ok(cmd) = cmd_rx.recv() {
        let outcome = match cmd {
            GatewayCmd::Shutdown => break,
            GatewayCmd::DispatchProject { actor, work, lease, now } => Some(run_dispatch(
                &worker_id, &mut manager, factory.as_ref(), actor, &work, None, lease, now, &live, &repaint, &cancels)),
            GatewayCmd::RetryProject { actor, run_id, attempt, lease, now } => Some(run_dispatch(
                &worker_id, &mut manager, factory.as_ref(), actor, &retry_placeholder_work(&run_id), Some((&run_id, attempt)), lease, now, &live, &repaint, &cancels)),
            GatewayCmd::Abandon { run_id, reason, force, query_message_id, now, .. } => Some(GatewayOutcome {
                worker_id: worker_id.clone(),
                payload: match manager.abandon(&run_id, &reason, force, query_message_id.as_deref(), now) {
                    Ok(run) => GatewayPayload::ExecDone { run: Some(run), result: Ok(()), outputs: Vec::new(), cancelled: false },
                    Err(error) => GatewayPayload::ExecDone { run: None, result: Err(format!("{error:#}")), outputs: Vec::new(), cancelled: false },
                },
            }),
            GatewayCmd::UserCancel { run_id, reason, now, .. } => Some(GatewayOutcome {
                worker_id: worker_id.clone(),
                payload: match manager.user_cancel(&run_id, &reason, now) {
                    Ok(run) => GatewayPayload::ExecDone { run: Some(run), result: Ok(()), outputs: Vec::new(), cancelled: false },
                    Err(error) => GatewayPayload::ExecDone { run: None, result: Err(format!("{error:#}")), outputs: Vec::new(), cancelled: false },
                },
            }),
            GatewayCmd::Annotate { run_id, key, value } => {
                let _ = manager.annotate_run(&run_id, &key, value);
                None
            }
            GatewayCmd::Query { run_id, lease, now } => Some(GatewayOutcome {
                worker_id: worker_id.clone(),
                payload: match factory.sum_transport(manager.config().clone(), lease, Arc::new(AtomicBool::new(false)))
                    .and_then(|mut transport| manager.query_run_with_transport(&run_id, &mut transport, now)) {
                    Ok(outcome) => GatewayPayload::Queried { report: json!({"run_id": run_id, "query": {
                        "outcome": format!("{:?}", outcome.outcome), "session": outcome.session,
                        "epoch": outcome.epoch, "artifact_sha256": outcome.artifact_sha256,
                        "outbox": outcome.outbox, "truncated": outcome.truncated }}) },
                    Err(error) => GatewayPayload::Failed { message: format!("{error:#}"), origin: "query" },
                },
            }),
            GatewayCmd::Takeover { run_id, query_message_id, lease, now } => Some(GatewayOutcome {
                worker_id: worker_id.clone(),
                payload: match factory.sum_transport(manager.config().clone(), lease, Arc::new(AtomicBool::new(false)))
                    .and_then(|mut transport| manager.reattach_query_with_transport(&run_id, &query_message_id, &mut transport, now))
                    .and_then(|query| manager.takeover(&run_id, &query, now)) {
                    Ok(run) => GatewayPayload::ExecDone { run: Some(run), result: Ok(()), outputs: Vec::new(), cancelled: false },
                    Err(error) => GatewayPayload::Failed { message: format!("{error:#}"), origin: "takeover" },
                },
            }),
            GatewayCmd::SumDispatch { lease, now } => Some(GatewayOutcome {
                worker_id: worker_id.clone(),
                payload: match factory.sum_transport(manager.config().clone(), lease, Arc::new(AtomicBool::new(false)))
                    .and_then(|mut transport| manager.dispatch_with_transport(&Actor::Local("direct-ssh-manager".into()), &mut transport, now)) {
                    Ok(result) => GatewayPayload::Queried { report: serde_json::to_value(result).unwrap_or_default() },
                    Err(error) => GatewayPayload::Failed { message: format!("{error:#}"), origin: "sum_dispatch" },
                },
            }),
            GatewayCmd::StartupReconcile { reason } => Some(GatewayOutcome {
                worker_id: worker_id.clone(),
                payload: match manager.mark_interrupted(&reason) {
                    Ok(_) => GatewayPayload::ExecDone { run: None, result: Ok(()), outputs: Vec::new(), cancelled: false },
                    Err(error) => GatewayPayload::Failed { message: format!("{error:#}"), origin: "reconcile" },
                },
            }),
        };
        // Rule 6: the receiver is gone — stop instead of leaking the thread.
        if let Some(outcome) = outcome {
            if outcomes.send(outcome).is_err() { break; }
        }
    }
}

/// A retry reuses the recorded run, so no fresh work document is available
/// here; the action lookup on failure resolves by the run id instead.
fn retry_placeholder_work(run_id: &str) -> ProjectWork {
    ProjectWork { schema: "project-work/1".into(), project_id: String::new(), action_id: run_id.to_owned(),
        stage: crate::core::project_work::ProjectStage::Develop,
        document: crate::core::project_work::ConfirmedDocument { version: 0, sha256: String::new(), text: String::new() },
        tasks: Vec::new(), target_task: None, repair_reason: None, repair_round: 0, test_spec: None,
        artifact: None, target_path: None, target_bytes: None, completed_files: Vec::new() }
}

#[allow(clippy::too_many_arguments)]
fn run_dispatch(worker_id: &str, manager: &mut SshManager, factory: &dyn GatewayTransportFactory,
                actor: Actor, work: &ProjectWork, retry: Option<(&str, u32)>, lease: CredentialLease, now: u64,
                live: &Arc<Mutex<Vec<LiveOutput>>>, repaint: &Arc<dyn Fn() + Send + Sync>,
                cancels: &Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>) -> GatewayOutcome {
    let cancel = Arc::new(AtomicBool::new(false));
    cancels.lock().expect("gateway cancel registry").insert(worker_id.to_owned(), cancel.clone());
    let mut outputs: Vec<LiveOutput> = Vec::new();
    let payload = 'dispatch: {
        let mut transport = match factory.project_transport(manager.config().clone(), lease, cancel.clone()) {
            Ok(transport) => transport,
            Err(error) => break 'dispatch GatewayPayload::Failed {
                message: format!("project transport unavailable: {error:#}"),
                origin: "dispatch",
            },
        };
        let mut emit = |event: LiveOutput| {
            outputs.push(event.clone());
            if let Ok(mut buffer) = live.lock() { buffer.push(event); }
            repaint();
        };
        let dispatched = match retry {
            Some((run_id, attempt)) => manager.retry_project_stream(&actor, run_id, attempt, &mut transport, now, &mut emit),
            None => manager.dispatch_project_stream(&actor, work, &mut transport, now, &mut emit),
        };
        match dispatched {
            Ok(result) => break 'dispatch GatewayPayload::ExecDone { run: find_run(manager, &result.run_id), result: Ok(()), outputs, cancelled: cancel.load(Ordering::Acquire) },
            Err(error) => {
                // The run row may exist even when the exchange failed (it was
                // queued before the transport ran); find it for reconciliation.
                let run = match retry {
                    Some((run_id, _)) => find_run(manager, run_id),
                    None => manager.action_run(&work.action_id).ok().flatten(),
                };
                break 'dispatch GatewayPayload::ExecDone { run, result: Err(format!("{error:#}")), outputs, cancelled: cancel.load(Ordering::Acquire) }
            }
        }
    };
    cancels.lock().expect("gateway cancel registry").remove(worker_id);
    GatewayOutcome { worker_id: worker_id.to_owned(), payload }
}

fn find_run(manager: &SshManager, run_id: &str) -> Option<Run> {
    manager.runs().ok()?.into_iter().find(|run| run.id == run_id)
}
