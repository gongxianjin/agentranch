//! Controller-side direct SSH manager seam. It owns the controller lock and durable Store.
use anyhow::{Context, Result, ensure};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{io::Read, path::Path};
use uuid::Uuid;
use crate::{config::{Actor, Config, ServiceLock}, core::{project_work::ProjectWork, protocol::{Envelope, PROTOCOL, ENVELOPE_TTL_SECS}, ssh_gateway::{GatewayRequest, GatewayResult, SshGatewayConfig, SshWorkerTransport, WorkerTransport, run_once}, store::{Run, Store}}};

/// What a worker read-back reported. State is the ledger's own value; the store
/// never invents it. The controller classifies into `TakeoverOutcome` later.
#[derive(Clone, Debug)]
pub struct QueryOutcome {
    pub outcome: QueryResult,
    pub session: Option<String>,
    pub epoch: Option<String>,
    pub artifact_sha256: Option<String>,
    pub ledger: Option<serde_json::Value>,
    pub outbox: Vec<serde_json::Value>,
    pub truncated: bool,
}
impl QueryOutcome {
    pub fn not_found() -> Self { Self{outcome:QueryResult::NotFound,session:None,epoch:None,artifact_sha256:None,ledger:None,outbox:Vec::new(),truncated:false} }
    pub fn invalid() -> Self { Self{outcome:QueryResult::Invalid,session:None,epoch:None,artifact_sha256:None,ledger:None,outbox:Vec::new(),truncated:false} }
    pub fn unreachable() -> Self { Self{outcome:QueryResult::Unreachable,session:None,epoch:None,artifact_sha256:None,ledger:None,outbox:Vec::new(),truncated:false} }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryResult { Running, WaitingApproval, CancelPending, FinishedNoTerminal, UnknownOnWorker, NotFound, EpochMismatch, Unsupported, Unreachable, Invalid }

/// Classify a verified `query-result` payload (§4.3). The ledger state is taken
/// verbatim; a missing ledger or `absent=true` is `NotFound`; an explicit
/// `error` maps to the matching `Invalid`/`EpochMismatch`.
fn classify_query_result(payload: &serde_json::Value) -> QueryOutcome {
    let artifact=payload.get("worker_artifact_sha256").and_then(|v|v.as_str()).map(str::to_owned);
    let ledger=payload.get("ledger").cloned();
    let outbox=payload.get("outbox").and_then(|o|o.get("entries")).and_then(|e|e.as_array()).cloned().unwrap_or_default();
    let truncated=payload.get("outbox").and_then(|o|o.get("truncated")).and_then(|v|v.as_bool()).unwrap_or(false);
    let Some(ledger)=ledger else {
        return QueryOutcome{outcome:QueryResult::Invalid,session:None,epoch:None,artifact_sha256:artifact,ledger:None,outbox,truncated};
    };
    if let Some(error)=ledger.get("error").and_then(|v|v.as_str()) {
        let outcome=match error { "identity_pin_mismatch"=>QueryResult::EpochMismatch, _=>QueryResult::Invalid };
        return QueryOutcome{outcome,session:None,epoch:None,artifact_sha256:artifact,ledger:Some(ledger),outbox,truncated};
    }
    if ledger.get("absent")==Some(&json!(true)) {
        return QueryOutcome{outcome:QueryResult::NotFound,session:None,epoch:None,artifact_sha256:artifact,ledger:Some(ledger),outbox,truncated};
    }
    let session=ledger.get("session").and_then(|v|v.as_str()).map(str::to_owned);
    let epoch=ledger.get("epoch").and_then(|v|v.as_str()).map(str::to_owned);
    let state=ledger.get("state").and_then(|v|v.as_str()).unwrap_or("");
    let finished=ledger.get("finished").and_then(|v|v.as_bool()).unwrap_or(false);
    let has_terminal=outbox.iter().any(|e|e.get("phase").and_then(|p|p.as_str())==Some("terminal"));
    let outcome=match state {
        "running"=>QueryResult::Running,
        "waiting_approval"=>QueryResult::WaitingApproval,
        "cancel_pending"=>QueryResult::CancelPending,
        "done"=>QueryResult::FinishedNoTerminal, // terminal frame recovered separately
        "unknown"=>QueryResult::UnknownOnWorker,
        _=> if finished { QueryResult::FinishedNoTerminal } else { QueryResult::UnknownOnWorker },
    };
    // A `done` ledger with a terminal frame in the outbox is the recoverable case;
    // `FinishedNoTerminal` names precisely "ledger terminal, frame still to fetch".
    let _=has_terminal;
    QueryOutcome{outcome,session,epoch,artifact_sha256:artifact,ledger:Some(ledger),outbox,truncated}
}

pub struct SshManager {
    config: SshGatewayConfig,
    store: Store,
    _controller_lock: ServiceLock,
    _identity_lock: ServiceLock,
}

fn load_config(path: &Path) -> Result<Config> {
    let mut raw=Vec::new();
    std::fs::File::open(path)?.take(65537).read_to_end(&mut raw)?;
    ensure!(raw.len()<=65536,"controller config exceeds 64KiB");
    let config:Config=serde_json::from_slice(&raw)?;
    config.validate()?;
    Ok(config)
}

impl SshManager {
    pub fn open(gateway_path: &Path) -> Result<Self> {
        let config=SshGatewayConfig::load(gateway_path)?;
        let gateway_base=gateway_path.parent().context("gateway config parent missing")?;
        let controller_path=if config.controller_config.is_absolute() {config.controller_config.clone()} else {gateway_base.join(&config.controller_config)};
        let controller=load_config(&controller_path)?;
        ensure!(controller.role=="controller"&&controller.deployment==config.deployment,"controller/gateway identity mismatch");
        let controller_base=controller_path.parent().context("controller config parent missing")?;
        let nodes=controller.load_nodes(controller_base)?;
        let worker=nodes.iter().find(|node|node.id==config.worker_id).context("configured worker is not pinned")?;
        ensure!(worker.templates.iter().any(|template|template=="sum-v1"),"configured worker lacks sum-v1 capability");
        let state=controller.prepare_state(controller_base)?;
        let identity_lock=ServiceLock::acquire(&state,"identity")?;
        let controller_lock=ServiceLock::acquire(&state,"controller")?;
        let mut store=Store::open(&state.join("controller.sqlite"),&config.deployment,&nodes)?;
        store.invalidate_readiness()?;
        Ok(Self{config,store,_controller_lock:controller_lock,_identity_lock:identity_lock})
    }

    /// A lock-free, read-mostly ledger copy for the service side (B5): same
    /// open recipe as [`Self::open`] minus the two `ServiceLock`s and the
    /// readiness invalidation, which stay exclusive to the manager-owned store
    /// inside its worker thread. `Store::open` is idempotent WAL, so a second
    /// connection on the same file is safe while the manager holds the locks.
    pub fn read_ledger(gateway_path: &Path) -> Result<(SshGatewayConfig, Store)> {
        let config=SshGatewayConfig::load(gateway_path)?;
        let gateway_base=gateway_path.parent().context("gateway config parent missing")?;
        let controller_path=if config.controller_config.is_absolute() {config.controller_config.clone()} else {gateway_base.join(&config.controller_config)};
        let controller=load_config(&controller_path)?;
        ensure!(controller.role=="controller"&&controller.deployment==config.deployment,"controller/gateway identity mismatch");
        let controller_base=controller_path.parent().context("controller config parent missing")?;
        let nodes=controller.load_nodes(controller_base)?;
        let worker=nodes.iter().find(|node|node.id==config.worker_id).context("configured worker is not pinned")?;
        ensure!(worker.templates.iter().any(|template|template=="sum-v1"),"configured worker lacks sum-v1 capability");
        // prepare_state acquires the identity lock the manager already holds,
        // so the copy verifies the existing state dir and its identity pin
        // read-only instead of re-preparing.
        let state=controller_base.join(&controller.state_dir);
        ensure!(state.is_dir(),"gateway state missing; open the worker once before reading its ledger");
        let pin=state.join("native-identity.json");
        let expected=serde_json::json!({"schema":"ao-reason-state/1","mode":controller.mode,"deployment":controller.deployment});
        let actual:serde_json::Value=serde_json::from_slice(&std::fs::read(&pin).context("state identity pin missing")?)?;
        anyhow::ensure!(actual==expected,"state mode/deployment changed; do not reuse another ledger");
        let store=Store::open(&state.join("controller.sqlite"),&config.deployment,&nodes)?;
        Ok((config,store))
    }

    /// Startup reconciliation on the worker thread (B5): every non-terminal run
    /// left by a previous service process becomes `unknown`, slot held.
    pub fn mark_interrupted(&mut self, reason: &str) -> Result<usize> {
        self.store.mark_interrupted_unknown(reason)
    }

    pub fn dispatch_with_transport<T:WorkerTransport>(&mut self,actor:&Actor,transport:&mut T,now:u64)->Result<GatewayResult> {
        let run=self.store.dispatch(actor,"sum-v1",now)?;
        self.store.assign_run_with_worker_artifact(now,&run.id,&self.config.worker_id,self.config.artifact_sha256.clone())?.context("configured worker has no available slot")?;
        let request=GatewayRequest::from_store(&self.store,&self.config,&run.id)?;
        run_once(&self.config,&request,&mut self.store,transport,now)
    }
    /// Dispatch a project-work-v1 run (confirmed document + approved tasks) to
    /// the pinned worker: same assignment, signature and exchange flow as
    /// sum-v1, but the start payload carries the project_work JSON.
    pub fn dispatch_project_with_transport<T:WorkerTransport>(&mut self,actor:&Actor,work:&ProjectWork,transport:&mut T,now:u64)->Result<GatewayResult> {
        self.dispatch_project_stream(actor,work,transport,now,&mut |_| {})
    }
    pub fn dispatch_project_stream<T:WorkerTransport>(&mut self,actor:&Actor,work:&ProjectWork,transport:&mut T,now:u64,emit:&mut dyn FnMut(super::live_output::LiveOutput))->Result<GatewayResult> {
        let run=self.store.dispatch_project(actor,work,now)?;
        let assignment=self.store.assign_run_with_worker_artifact(now,&run.id,&self.config.worker_id,self.config.artifact_sha256.clone())?;
        let Some(_) = assignment else {
            self.store.discard_unassigned_queued_run(&run.id)?;
            anyhow::bail!("configured worker has no available slot");
        };
        let request=GatewayRequest::from_store(&self.store,&self.config,&run.id)?;
        super::ssh_gateway::run_once_stream(&self.config,&request,&mut self.store,transport,now,emit)
    }
    /// Retry a project run after an explicit, evidence-backed failure. The run
    /// id is reused with a new attempt/epoch, the project binding is preserved,
    /// and stale reports/artifacts are dropped by `Store::retry`.
    pub fn retry_project_stream<T:WorkerTransport>(&mut self,actor:&Actor,run_id:&str,attempt:u32,transport:&mut T,now:u64,emit:&mut dyn FnMut(super::live_output::LiveOutput))->Result<GatewayResult> {
        ensure!(self.used_slots()? == 0,"configured worker has no available slot");
        let run=self.store.retry(actor,run_id,attempt)?;
        let assignment=self.store.assign_run_with_worker_artifact(now,&run.id,&self.config.worker_id,self.config.artifact_sha256.clone())?;
        if assignment.is_none() {
            self.store.discard_unassigned_queued_run(&run.id)?;
            anyhow::bail!("configured worker has no available slot");
        }
        let request=GatewayRequest::from_store(&self.store,&self.config,&run.id)?;
        super::ssh_gateway::run_once_stream(&self.config,&request,&mut self.store,transport,now,emit)
    }

    pub fn dispatch(&mut self,actor:&Actor,now:u64)->Result<GatewayResult> {
        let mut transport=SshWorkerTransport::new(self.config.clone())?;
        self.dispatch_with_transport(actor,&mut transport,now)
    }
    pub fn execute_request(&mut self,request:&GatewayRequest,now:u64)->Result<GatewayResult> {
        let mut transport=SshWorkerTransport::new(self.config.clone())?;
        run_once(&self.config,request,&mut self.store,&mut transport,now)
    }
    pub fn execute_request_with_transport<T:WorkerTransport>(&mut self,request:&GatewayRequest,transport:&mut T,now:u64)->Result<GatewayResult> {
        run_once(&self.config,request,&mut self.store,transport,now)
    }
    pub fn config(&self)->&SshGatewayConfig { &self.config }
    pub fn used_slots(&self)->Result<u32> {
        let count:i64=self.store.db.query_row("SELECT count(*) FROM assignments WHERE node=?1 AND released=0",[&self.config.worker_id],|row|row.get(0))?;
        Ok(u32::try_from(count)?)
    }
    pub(super) fn slot_held(&self, run: &Run) -> Result<bool> {
        Ok(!self.store.assignment(&run.id,run.attempt)?.context("missing direct assignment")?.released)
    }
    /// §6.4 派发前落盘, case 5: `Some(released)` when the dispatch has an
    /// assignment record, `None` when the ledger has none (crash between the
    /// run-row insert and the assignment insert). A start frame requires the
    /// assignment, so `None` proves no start ever left this controller.
    pub(super) fn assignment_record(&self, run: &Run) -> Result<Option<bool>> {
        Ok(self.store.assignment(&run.id,run.attempt)?.map(|assignment| assignment.released))
    }
    pub(super) fn action_run(&self, action:&str) -> Result<Option<Run>> {
        self.store.action_run(action)
    }
    pub fn runs(&self)->Result<Vec<Run>> { self.store.list_runs(200) }
    /// Count every `start` frame ever enqueued on this controller, sent or not.
    /// A recovery/takeover must never add one, so this is the T6 no-re-dispatch
    /// invariant used by the real-worker test.
    pub fn start_frames(&self)->Result<u64> {
        let count:i64=self.store.db.query_row("SELECT count(*) FROM outbox WHERE json_extract(body,'$.kind')='start'",[],|row|row.get(0))?;
        Ok(u64::try_from(count)?)
    }
    pub fn run(&self,run_id:&str)->Result<Run> { self.store.run(run_id) }
    pub fn annotate_run(&mut self,run_id:&str,key:&str,value:serde_json::Value)->Result<()> { self.store.annotate_run(run_id,key,value) }
    pub fn request_for(&self,run_id:&str)->Result<GatewayRequest> { GatewayRequest::from_store(&self.store,&self.config,run_id) }

    /// Apply a takeover to the manager's durable store. The takeover takes its
    /// own transaction; no transport is involved here (the query already ran).
    /// The actor is the run's own owner: the manager may act on any run in its
    /// ledger, and ownership is the run's, not a fixed manager identity.
    pub fn takeover(&mut self,run_id:&str,query:&crate::core::store::TakeoverQuery,now:u64)->Result<Run> {
        let owner=self.store.run(run_id)?.owner;
        self.store.takeover(&owner,run_id,query,now)
    }
    /// Release a run whose transport was stopped by an explicit human cancel.
    /// No exit proof is claimed; the detail records the unproven worker state.
    pub fn user_cancel(&mut self,run_id:&str,reason:&str,now:u64)->Result<Run> {
        let owner=self.store.run(run_id)?.owner;
        self.store.user_cancel(&owner,run_id,reason,now)
    }
    /// Apply an abandon to the manager's durable store. No transport; the slot is
    /// released without exit proof and that fact is recorded.
    pub fn abandon(&mut self,run_id:&str,reason:&str,force:bool,query_message_id:Option<&str>,now:u64)->Result<Run> {
        let owner=self.store.run(run_id)?.owner;
        self.store.abandon(&owner,run_id,reason,force,query_message_id,now)
    }

    /// Read back what the worker's own ledger says about `(run, attempt)`.
    ///
    /// A new, short, read-only exchange (design §4.2). It does NOT go through
    /// `GatewayRequest`/`from_store`/`validate_gateway_start`, never calls
    /// `claim`/`bind`, never builds a `start` frame, does not enqueue into the
    /// controller outbox, and never writes the `runs` table. It signs exactly one
    /// `query` frame, sends it, and classifies the signed reply. State changes (if
    /// any) happen later, in a takeover/abandon.
    ///
    /// `arrival = now + min(timeout_secs, QUERY_TIMEOUT_SECS)` so a legitimate
    /// answer is not mis-rejected for round-trip latency, matching
    /// `run_once_stream`.
    pub fn query_run_with_transport<T:WorkerTransport>(&self,run_id:&str,transport:&mut T,now:u64)->Result<QueryOutcome> {
        const QUERY_TIMEOUT_SECS:u64=30;
        let run=self.store.run(run_id)?;
        if matches!(run.status.as_str(),"done"|"failed"|"cancelled"|"abandoned") {
            anyhow::bail!("run_already_terminal");
        }
        if matches!(run.status.as_str(),"queued"|"accepted") {
            anyhow::bail!("run_not_dispatched");
        }
        let assignment=self.store.assignment(&run.id,run.attempt)?.context("run has no assignment to query")?;
        let node=self.store.nodes.iter().find(|n|n.id==assignment.node_id&&n.address==assignment.address).context("pinned node missing")?;
        let key=hex::decode(&node.key_hex)?;
        let exchange_timeout=self.config.timeout_secs.min(QUERY_TIMEOUT_SECS);
        let arrival=now.saturating_add(exchange_timeout);

        let mut query=Envelope{schema:PROTOCOL.into(),message_id:Uuid::new_v4().to_string(),
            deployment:self.store.deployment.clone(),from:"A".into(),to:node.id.clone(),
            run_id:run.id.clone(),attempt:run.attempt,epoch:run.epoch.clone(),kind:"query".into(),
            sent_at:now,expires_at:now.saturating_add(ENVELOPE_TTL_SECS),
            payload:json!({"schema":"run-query/1","attempt":run.attempt}),mac:String::new()};
        query.sign(&key)?;
        let mut line=serde_json::to_vec(&query)?;line.push(b'\n');
        let output=transport.exchange(&line,exchange_timeout)?;
        if output.exit_code.is_some_and(|c|c!=0) || output.failure.is_some() {
            return Ok(QueryOutcome::unreachable());
        }
        let text=String::from_utf8_lossy(&output.stdout);
        let Some(first)=text.lines().find(|l|!l.trim().is_empty()) else {
            return Ok(QueryOutcome::not_found());
        };
        let reply:Envelope=match serde_json::from_str(first) { Ok(v)=>v, Err(_)=>return Ok(QueryOutcome::invalid()) };
        if reply.kind!="query-result" { return Ok(QueryOutcome::invalid()); }
        if reply.verify(&key,&self.store.deployment,"A",arrival).is_err() { return Ok(QueryOutcome::invalid()); }
        Ok(classify_query_result(&reply.payload))
    }

    /// Fetch one recovered frame chunk from the worker, split across exchanges so
    /// the whole frame can exceed the 64 KiB envelope bound. Returns the raw frame
    /// bytes once `frame_sha256` matches and the byte count equals `total_bytes`.
    pub fn fetch_frame_with_transport<T:WorkerTransport>(&self,run_id:&str,message_id:&str,transport:&mut T,now:u64)->Result<Vec<u8>> {
        const QUERY_TIMEOUT_SECS:u64=30;
        const CHUNK:usize=16384;
        let run=self.store.run(run_id)?;
        let assignment=self.store.assignment(&run.id,run.attempt)?.context("run has no assignment to fetch")?;
        let node=self.store.nodes.iter().find(|n|n.id==assignment.node_id&&n.address==assignment.address).context("pinned node missing")?;
        let key=hex::decode(&node.key_hex)?;
        let exchange_timeout=self.config.timeout_secs.min(QUERY_TIMEOUT_SECS);
        let arrival=now.saturating_add(exchange_timeout);
        let mut collected=Vec::new();
        let mut expected_total:Option<usize>=None;
        let mut expected_sha:Option<String>=None;
        let mut offset=0usize;
        loop {
            let mut fetch=Envelope{schema:PROTOCOL.into(),message_id:Uuid::new_v4().to_string(),
                deployment:self.store.deployment.clone(),from:"A".into(),to:node.id.clone(),
                run_id:run.id.clone(),attempt:run.attempt,epoch:run.epoch.clone(),kind:"fetch".into(),
                sent_at:now,expires_at:now.saturating_add(ENVELOPE_TTL_SECS),
                payload:json!({"schema":"run-frame-fetch/1","message_id":message_id,"offset":offset,"max_bytes":CHUNK}),mac:String::new()};
            fetch.sign(&key)?;
            let mut line=serde_json::to_vec(&fetch)?;line.push(b'\n');
            let output=transport.exchange(&line,exchange_timeout)?;
            ensure!(output.exit_code.is_none_or(|c|c==0)&&output.failure.is_none(),"replay_unreachable");
            let text=String::from_utf8_lossy(&output.stdout);
            let first=text.lines().find(|l|!l.trim().is_empty()).context("replay_frame_missing")?;
            let reply:Envelope=serde_json::from_str(first).context("frame_corrupt")?;
            reply.verify(&key,&self.store.deployment,"A",arrival)?;
            ensure!(reply.kind=="fetch-result","frame_corrupt");
            ensure!(reply.payload.get("missing")!=Some(&json!(true)),"frame_missing");
            // Frames travel hex-encoded: the frame bytes are already binary JSON,
            // and hex keeps the wire ASCII with no extra dependency (base64 is only
            // an indirect crate here). Chunk size 32768 bytes -> 64 KiB hex text,
            // within the 64 KiB envelope bound.
            let chunk=reply.payload.get("chunk_hex").and_then(|v|v.as_str()).context("frame_corrupt")?;
            collected.extend_from_slice(&hex::decode(chunk).context("frame_corrupt")?);
            let total=reply.payload.get("total_bytes").and_then(|v|v.as_u64()).context("frame_corrupt")? as usize;
            expected_total.get_or_insert(total);
            expected_sha.get_or_insert(reply.payload.get("frame_sha256").and_then(|v|v.as_str()).context("frame_corrupt")?.to_string());
            offset=collected.len();
            if collected.len()>=total { break; }
        }
        ensure!(expected_total==Some(collected.len()),"frame_corrupt");
        let sha=hex::encode(Sha256::digest(&collected));
        ensure!(expected_sha.as_deref()==Some(sha.as_str()),"frame_corrupt");
        Ok(collected)
    }

    /// The full read-only reattach read: query the worker's ledger, and when it
    /// reports a terminal state whose frames are still in the worker's outbox,
    /// fetch those frames so `takeover` can replay them. Without this step a
    /// real worker only ever yields `FinishedNoTerminal` and the `query→fetch→
    /// replay→done` chain never runs. Fetching never enqueues a `start`; the
    /// frames are handed to `Store::replay` unchanged.
    ///
    /// Ordering follows the worker's outbox (launch then terminal). A frame the
    /// controller already admitted is an inbox no-op inside `replay`, so a
    /// recovered launch does not conflict with one admitted on the live path.
    pub fn reattach_query_with_transport<T:WorkerTransport>(&self,run_id:&str,query_message_id:&str,transport:&mut T,now:u64)->Result<crate::core::store::TakeoverQuery> {
        use crate::core::store::{TakeoverOutcome,TakeoverQuery};
        let observed=self.query_run_with_transport(run_id,transport,now)?;
        let session=observed.session.clone();
        let outcome=match observed.outcome {
            QueryResult::Running=>TakeoverOutcome::Running,
            QueryResult::WaitingApproval=>TakeoverOutcome::WaitingApproval,
            QueryResult::CancelPending=>TakeoverOutcome::CancelPending,
            QueryResult::FinishedNoTerminal=>{
                let mut frames=Vec::new();
                for entry in &observed.outbox {
                    let Some(id)=entry.get("id").and_then(|v|v.as_str()) else { continue };
                    let raw=self.fetch_frame_with_transport(run_id,id,transport,now)?;
                    let frame:Envelope=serde_json::from_slice(&raw).context("recovered frame is not an envelope")?;
                    frames.push(frame);
                }
                if frames.is_empty() { TakeoverOutcome::FinishedNoTerminal } else { TakeoverOutcome::Terminal{frames} }
            }
            QueryResult::UnknownOnWorker=>TakeoverOutcome::UnknownOnWorker,
            QueryResult::NotFound=>TakeoverOutcome::NotFound,
            QueryResult::EpochMismatch=>TakeoverOutcome::EpochMismatch,
            QueryResult::Unsupported=>TakeoverOutcome::Unsupported,
            QueryResult::Unreachable=>TakeoverOutcome::Unreachable,
            QueryResult::Invalid=>TakeoverOutcome::Invalid,
        };
        Ok(TakeoverQuery{outcome,session,query_message_id:query_message_id.to_owned(),query_started_at:now})
    }
}
