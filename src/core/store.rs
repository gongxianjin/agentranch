use anyhow::{Context, Result, ensure};
use crate::{config::{Actor, NodeSpec}, core::protocol::{Envelope, ExecutionIdentity, PROTOCOL, ENVELOPE_TTL_SECS, RUN_DEADLINE_SECS}};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Serialize,Deserialize};
use serde_json::{Value,json};
use sha2::{Digest,Sha256};
use std::{collections::BTreeSet, path::Path, time::Duration};
use uuid::Uuid;
use super::{protocol::canonical, worker_owner::{
    self, ExpectedOwnerBinding, OwnerEvidenceBundle, OwnerEvidenceReference,
    OwnerReportPayload, OwnerVerification,
}};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Run {
    pub id:String, pub owner:Actor, pub template:String, pub status:String,
    pub attempt:u32, pub epoch:String, pub session:Option<String>,
    pub spawn_intent:bool, pub deadline:u64, pub detail:Value,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Assignment { pub run_id:String, pub attempt:u32, pub node_id:String, pub address:String, pub released:bool }
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExitProof {
    pub run_id: String,
    pub attempt: u32,
    pub epoch: String,
    pub session: Option<String>,
    pub empty: bool,
    pub observer_alive: bool,
    pub not_started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_evidence: Option<OwnerEvidenceReference>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NodeReadiness {pub id:String,pub address:String,pub used:u32,pub slots:u32,pub admitted:bool,pub healthy:bool,pub draining:bool,pub verified:bool,pub observed_at:u64}

/// The statuses a run never leaves on its own: it finished, failed, was
/// cancelled, or a human abandoned it. Whether it still holds a slot is a
/// separate fact (`assignments.released`): `failed`/`cancelled` without exit
/// proof are terminal and may still hold one. The gates that decide from a
/// status alone (ledger idle, refused replacement, submit gate, project page)
/// ask here instead of repeating the list.
pub fn is_terminal_status(status:&str)->bool{matches!(status,"done"|"failed"|"cancelled"|"abandoned")}

/// Templates whose execution never touches the AO worker ledger: interactive
/// PTY sessions and one-shot simple tasks. Their facts live in
/// `remote_sessions`/`remote_session_output` and their `Run.session` stays
/// NULL forever (design §5.1: two identity planes, never mixed).
pub const REMOTE_SESSION_TEMPLATES:[&str;2]=["remote-session-v1","simple-task-v1"];
pub fn is_remote_template(template:&str)->bool{REMOTE_SESSION_TEMPLATES.contains(&template)}

/// Bound for one run's persisted output tail (design §5.1: 有界尾部).
pub const REMOTE_OUTPUT_TAIL_BYTES: usize = 512 * 1024;

/// What the GUI/reporter hands the store when admitting a remote run. The
/// struct has no password field by construction: credentials never cross into
/// the ledger API surface.
#[derive(Clone, Debug)]
pub struct RemoteRunAdmission{pub mode:String,pub host:String,pub port:u16,pub username:String,pub command:String,pub queued:bool,pub session_id:String,pub label:String}

/// One persisted remote-session row, projected for reconciliation and UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSessionRow{pub run_id:String,pub session_id:String,pub attempt:u32,pub epoch:String,pub mode:String,pub worker_host:String,pub worker_port:u16,pub worker_username:String,pub remote_session_id:Option<String>,pub command_digest:String,pub status:String,pub last_output_seq:u64,pub reconnect_count:u64,pub last_contact_at:u64,pub detail:Value}

/// The result of a successful replay: the run's post-admission status and whether
/// its slot is now released.
#[derive(Clone, Debug)]
pub struct ReplayOutcome { pub status:String, pub released:bool }

/// What a worker read-back reported for one `(run, attempt)`. The store never
/// invents these; a `TakeoverQuery` is built from a real worker answer. `Terminal`
/// carries the recovered frames to replay.
#[derive(Clone, Debug)]
pub struct TakeoverQuery {
    pub outcome: TakeoverOutcome,
    pub session: Option<String>,
    pub query_message_id: String,
    pub query_started_at: u64,
}
impl TakeoverQuery {
    pub fn outcome_kind(&self)->&'static str {
        match self.outcome {
            TakeoverOutcome::Terminal{..}=>"Terminal",
            TakeoverOutcome::Running=>"Running",
            TakeoverOutcome::WaitingApproval=>"WaitingApproval",
            TakeoverOutcome::CancelPending=>"CancelPending",
            TakeoverOutcome::FinishedNoTerminal=>"FinishedNoTerminal",
            TakeoverOutcome::UnknownOnWorker=>"UnknownOnWorker",
            TakeoverOutcome::NotFound=>"NotFound",
            TakeoverOutcome::EpochMismatch=>"EpochMismatch",
            TakeoverOutcome::Unsupported=>"Unsupported",
            TakeoverOutcome::Unreachable=>"Unreachable",
            TakeoverOutcome::Invalid=>"Invalid",
        }
    }
}

#[derive(Clone, Debug)]
pub enum TakeoverOutcome {
    Terminal { frames: Vec<Envelope> },
    Running,
    WaitingApproval,
    CancelPending,
    FinishedNoTerminal,
    UnknownOnWorker,
    NotFound,
    EpochMismatch,
    Unsupported,
    Unreachable,
    Invalid,
}

/// Map the internal replay error text back to a stable, named code the caller
/// (and the audit row) reports. Everything else is `replay_terminal_rejected`
/// per §4.5's atomicity rule.
fn replay_error_code(error:&anyhow::Error)->&'static str {
    let text=error.to_string();
    for code in ["replay_mac","replay_time","replay_identity","replay_kind","replay_payload",
                 "replay_wire_mismatch","replay_frame_too_large","replay_launch_not_admitted",
                 "replay_launch_rejected","message_id_collision","replay_no_frames","replay_no_terminal"] {
        if text.contains(code) { return match code {
            "replay_mac"=>"replay_mac","replay_time"=>"replay_time","replay_identity"=>"replay_identity",
            "replay_launch_not_admitted"=>"replay_launch_not_admitted","replay_launch_rejected"=>"replay_launch_rejected",
            "message_id_collision"=>"message_id_collision",
            _=>"replay_terminal_rejected",
        }; }
    }
    "replay_terminal_rejected"
}

#[derive(Debug)]
pub(crate) struct ObsoleteReady;
impl std::fmt::Display for ObsoleteReady {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{f.write_str("readiness response does not match current probe")}
}
impl std::error::Error for ObsoleteReady {}
pub struct Store {pub(crate) db:Connection,pub(crate) deployment:String,pub(crate) nodes:Vec<NodeSpec>,readiness_required:bool}
fn read_run(db:&Connection,id:&str)->Result<Run>{
    let raw:Option<String>=db.query_row("SELECT body FROM runs WHERE id=?1",[id],|r|r.get(0)).optional()?;
    serde_json::from_str(&raw.context("unknown run")?).context("invalid persisted run")
}
fn save_run(db:&Connection,run:&Run)->Result<()>{
    db.execute("UPDATE runs SET body=?1,status=?2,attempt=?3 WHERE id=?4",params![serde_json::to_string(run)?,run.status,run.attempt,run.id])?;Ok(())
}
fn read_assignment(db:&Connection,id:&str,attempt:u32)->Result<Option<Assignment>>{
    Ok(db.query_row("SELECT node,address,released FROM assignments WHERE run=?1 AND attempt=?2",params![id,attempt],|row|Ok(Assignment{run_id:id.into(),attempt,node_id:row.get(0)?,address:row.get(1)?,released:row.get(2)?})).optional()?)
}
fn enqueue(db:&Connection,deployment:&str,node:&NodeSpec,run:&Run,kind:&str,payload:Value,now:u64)->Result<()> {
    let mut envelope=Envelope{schema:PROTOCOL.into(),message_id:Uuid::new_v4().to_string(),deployment:deployment.into(),from:"A".into(),to:node.id.clone(),run_id:run.id.clone(),attempt:run.attempt,epoch:run.epoch.clone(),kind:kind.into(),sent_at:now,expires_at:now.saturating_add(ENVELOPE_TTL_SECS),payload,mac:String::new()};
    envelope.sign(&hex::decode(&node.key_hex)?)?;envelope.verify(&hex::decode(&node.key_hex)?,deployment,&node.id,now)?;
    db.execute("INSERT INTO outbox(id,destination,body,sent) VALUES(?1,?2,?3,0)",params![envelope.message_id,node.address,serde_json::to_string(&envelope)?])?;Ok(())
}
fn owned(db:&Connection,actor:&Actor,id:&str)->Result<Run>{let r=read_run(db,id)?;ensure!(&r.owner==actor,"owner mismatch");Ok(r)}
fn read_owner_binding(db: &Connection, run_id: &str, attempt: u32) -> Result<Option<ExpectedOwnerBinding>> {
    let raw: Option<String> = db.query_row(
        "SELECT expected_json FROM owner_bindings WHERE run=?1 AND attempt=?2",
        params![run_id, attempt],
        |row| row.get(0),
    ).optional()?;
    raw.map(|value| serde_json::from_str(&value).context("invalid persisted owner binding"))
        .transpose()
}

fn owner_evidence_row(db: &Connection, run_id: &str, attempt: u32) -> Result<Option<(String, String, String, String, String, String, String)>> {
    db.query_row(
        "SELECT epoch,session,binding_sha256,bundle_sha256,record_sha256,report_sha256,bundle_json FROM owner_evidence WHERE run=?1 AND attempt=?2",
        params![run_id, attempt],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
    ).optional().map_err(Into::into)
}

fn release_tx(db: &Connection, deployment: &str, proof: &ExitProof) -> Result<bool> {
    let mut run = read_run(db, &proof.run_id)?;
    if run.attempt != proof.attempt || run.epoch != proof.epoch || run.session != proof.session
        || !proof.empty || !proof.observer_alive { return Ok(false); }
    if !matches!(run.status.as_str(), "cancel_pending" | "failed" | "done" | "cancelled") { return Ok(false); }
    let assignment = read_assignment(db, &run.id, run.attempt)?;
    let Some(assignment) = assignment else { return Ok(false); };
    if assignment.released { return Ok(false); }

    if proof.not_started {
        if !matches!(run.status.as_str(), "cancel_pending" | "failed" | "cancelled") { return Ok(false); }
        if proof.session.is_some() || run.session.is_some() || run.spawn_intent
            || proof.owner_evidence.is_some()
            || read_owner_binding(db, &run.id, run.attempt)?.is_some()
            || owner_evidence_row(db, &run.id, run.attempt)?.is_some() { return Ok(false); }
    } else {
        let Some(reference) = proof.owner_evidence.as_ref() else { return Ok(false); };
        worker_owner::validate_owner_evidence_reference(reference)?;
        let Some(expected) = read_owner_binding(db, &run.id, run.attempt)? else { return Ok(false); };
        let Some((epoch, session, binding_sha, bundle_sha, record_sha, report_sha, bundle_json)) = owner_evidence_row(db, &run.id, run.attempt)? else { return Ok(false); };
        let pinned_address: String = db.query_row("SELECT address FROM owner_bindings WHERE run=?1 AND attempt=?2", params![run.id, run.attempt], |row| row.get(0))?;
        if expected.execution != run.execution_identity(deployment)?
            || expected.execution.session.is_none() || run.session.is_none()
            || expected.owner.node_id != assignment.node_id || pinned_address != assignment.address
            || epoch != run.epoch || session != proof.session.clone().unwrap_or_default()
            || binding_sha != reference.binding_sha256 || bundle_sha != reference.bundle_sha256
            || record_sha != reference.record_sha256 || report_sha != reference.report_sha256 { return Ok(false); }
        if worker_owner::owner_binding_sha256(&expected)? != reference.binding_sha256 { return Ok(false); }
        let bundle: OwnerEvidenceBundle = serde_json::from_str(&bundle_json)?;
        let record = worker_owner::validate_bundle(bundle_json.as_bytes(), Some(&expected))?;
        let (report_json, verification_json): (String, String) = db.query_row("SELECT report_json,verification_json FROM owner_evidence WHERE run=?1 AND attempt=?2", params![run.id, run.attempt], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let report: Value = serde_json::from_str(&report_json)?;
        let verification: OwnerVerification = serde_json::from_str(&verification_json)?;
        if worker_owner::owner_bundle_sha256(&bundle)? != reference.bundle_sha256
            || record_sha != bundle.record_sha256
            || worker_owner::owner_report_sha256(&expected.execution, &report, &verification)? != reference.report_sha256
            || run.detail.get("report") != Some(&report)
            || run.detail.get("verification") != Some(&serde_json::to_value(&verification)?) { return Ok(false); }
        if record.direct_wait.exit_code != Some(0) && (run.status == "done" || verification.passed) { return Ok(false); }
    }
    let changed = db.execute("UPDATE assignments SET released=1 WHERE run=?1 AND attempt=?2 AND released=0", params![run.id, run.attempt])?;
    if changed != 1 { return Ok(false); }
    if run.status == "cancel_pending" { run.status = if run.detail.get("failure").is_some() { "failed" } else { "cancelled" }.into(); }
    run.detail["retry_safe"] = json!(true);
    run.detail["exit_proof"] = serde_json::to_value(proof)?;
    save_run(db, &run)?;
    Ok(true)
}

impl Run {
    pub fn execution_identity(&self, deployment: &str) -> Result<ExecutionIdentity> {
        ExecutionIdentity::from_detail(
            deployment,
            &self.id,
            self.attempt,
            &self.epoch,
            self.session.as_deref(),
            &self.detail,
        )
    }
}

fn owner_terminal_payload(payload: &Value) -> Result<Option<OwnerReportPayload>> {
    if payload.get("phase").is_none() { return Ok(None); }
    let typed: OwnerReportPayload = serde_json::from_value(payload.clone())?;
    ensure!(match &typed {
        OwnerReportPayload::Launch { schema, .. } => schema == "owner-evidence-launch/1",
        OwnerReportPayload::Terminal { schema, .. } => schema == "owner-evidence-report/1",
    }, "unsupported owner report schema");
    Ok(Some(typed))
}

fn admit_owner_launch_tx(
    tx: &rusqlite::Transaction<'_>,
    deployment: &str,
    message: &Envelope,
    received_at: u64,
) -> Result<bool> {
    let run = read_run(tx, &message.run_id)?;
    let assignment = read_assignment(tx, &run.id, message.attempt)?.context("owner launch has no assignment")?;
    ensure!(message.attempt == run.attempt && message.epoch == run.epoch, "stale owner launch");
    let OwnerReportPayload::Launch { schema, session, binding } = owner_terminal_payload(&message.payload)?.context("owner launch payload missing")? else {
        anyhow::bail!("owner launch payload required");
    };
    ensure!(schema == "owner-evidence-launch/1", "unsupported owner launch schema");
    ensure!(run.session.as_deref() == Some(session.as_str()), "owner launch session mismatch");
    worker_owner::validate_expected_binding(&binding)?;
    ensure!(binding.execution == run.execution_identity(deployment)?, "owner launch execution mismatch");
    ensure!(binding.owner.node_id == assignment.node_id, "owner launch node mismatch");
    let start_payload_raw: String = tx.query_row(
        "SELECT json_extract(body,'$.payload') FROM outbox WHERE json_extract(body,'$.run_id')=?1 AND json_extract(body,'$.attempt')=?2 AND json_extract(body,'$.epoch')=?3 AND json_extract(body,'$.kind')='start' ORDER BY rowid LIMIT 1",
        params![run.id, run.attempt, run.epoch], |row| row.get(0),
    ).optional()?.context("owner launch start request missing")?;
    let start_payload: Value = serde_json::from_str(&start_payload_raw).context("invalid persisted start payload")?;
    ensure!(binding.request_sha256 == hex::encode(Sha256::digest(canonical(&start_payload)?)),
        "owner launch request digest mismatch");
    let binding_sha = worker_owner::owner_binding_sha256(&binding)?;
    let existing: Option<(String, String, String, String)> = tx.query_row(
        "SELECT epoch,binding_sha256,expected_json,address FROM owner_bindings WHERE run=?1 AND attempt=?2",
        params![run.id, run.attempt],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?;
    if let Some((epoch, prior_sha, prior_json, address)) = existing {
        ensure!(epoch == run.epoch && prior_sha == binding_sha && prior_json == serde_json::to_string(&binding)?
            && address == assignment.address, "owner launch binding replacement conflict");
    } else {
        tx.execute("INSERT INTO owner_bindings(run,attempt,epoch,binding_sha256,expected_json,source_message_id,registered_at,node,address) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![run.id, run.attempt, run.epoch, binding_sha, serde_json::to_string(&binding)?, message.message_id, received_at as i64, assignment.node_id, assignment.address])?;
    }
    let mut updated=run;
    updated.detail["owner_launch"]=message.payload.clone();
    save_run(tx,&updated)?;
    tx.execute("INSERT INTO inbox(id,body,handled,received_at) VALUES(?1,?2,1,?3) ON CONFLICT(id) DO UPDATE SET body=excluded.body,handled=1,received_at=excluded.received_at",
        params![message.message_id, serde_json::to_string(message)?, received_at as i64])?;
    Ok(true)
}

fn admit_owner_terminal_tx(
    tx: &rusqlite::Transaction<'_>,
    deployment: &str,
    message: &Envelope,
    received_at: u64,
) -> Result<bool> {
    let run = read_run(tx, &message.run_id)?;
    let assignment = read_assignment(tx, &run.id, message.attempt)?.context("owner message has no assignment")?;
    ensure!(message.attempt == run.attempt && message.epoch == run.epoch, "stale owner execution");
    let payload = owner_terminal_payload(&message.payload)?.context("owner terminal payload missing")?;
    let OwnerReportPayload::Terminal { session, report, verification, owner_evidence, exit_proof, .. } = &payload else {
        anyhow::bail!("owner terminal payload required");
    };
    ensure!(exit_proof.run_id == run.id && exit_proof.attempt == run.attempt && exit_proof.epoch == run.epoch,
        "owner proof execution mismatch");
    ensure!(exit_proof.session.as_deref() == Some(session.as_str()) && run.session.as_deref() == Some(session.as_str()),
        "owner proof session mismatch");
    ensure!(exit_proof.empty && exit_proof.observer_alive && !exit_proof.not_started, "owner proof is not terminal process evidence");
    let Some(reference) = exit_proof.owner_evidence.as_ref() else { anyhow::bail!("owner evidence reference missing"); };
    ensure!(reference == &owner_evidence.reference, "owner evidence reference mismatch");
    worker_owner::validate_owner_evidence_reference(reference)?;
    worker_owner::validate_owner_verification(&verification)?;
    ensure!(report.is_object(), "owner report must be an object");
    // Same bound as worker_owner::owner_report_sha256 (run bc1cf37d raise):
    // the enriched project report carries the artifact package as content_hex.
    ensure!(canonical(report)?.len() <= 73_728, "owner report exceeds 73728 canonical bytes");
    // Same bound the worker itself enforces in `owner_bundle_sha256`; T9 raised
    // the retained prefixes to 16 KiB so a legitimate big run (e.g. 16 KiB on
    // both stdout and stderr, hex-encoded) can reach ~64 KiB and must still be
    // admitted. The old flat 36864 rejected what the worker had produced.
    ensure!(owner_evidence.bundle_json.len() <= worker_owner::MAX_BUNDLE_BYTES,
        "owner bundle exceeds the worker's canonical bound");

    let expected = read_owner_binding(tx, &run.id, run.attempt)?
        .context("independently registered local owner binding required")?;
    worker_owner::validate_expected_binding(&expected)?;
    ensure!(expected.execution == run.execution_identity(deployment)?, "owner binding execution mismatch");
    ensure!(expected.owner.node_id == assignment.node_id, "owner binding node mismatch");
    let binding_sha = worker_owner::owner_binding_sha256(&expected)?;
    ensure!(binding_sha == reference.binding_sha256, "owner binding digest mismatch");
    let bundle: OwnerEvidenceBundle = serde_json::from_slice(owner_evidence.bundle_json.as_bytes())?;
    let record = worker_owner::validate_bundle(owner_evidence.bundle_json.as_bytes(), Some(&expected))?;
    let bundle_sha = worker_owner::owner_bundle_sha256(&bundle)?;
    ensure!(bundle_sha == reference.bundle_sha256 && bundle.record_sha256 == reference.record_sha256,
        "owner bundle digest mismatch");
    ensure!(worker_owner::owner_report_sha256(&expected.execution, report, &verification)? == reference.report_sha256,
        "owner report digest mismatch");
    if record.direct_wait.exit_code != Some(0) || record.direct_wait.termination_signal.is_some() {
        ensure!(!verification.passed, "nonzero or signal terminal cannot verify success");
    }
    let existing: Option<(String,String,String,String,String,String)> = tx.query_row(
        "SELECT epoch,session,binding_sha256,bundle_sha256,record_sha256,report_sha256 FROM owner_evidence WHERE run=?1 AND attempt=?2",
        params![run.id, run.attempt], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?))).optional()?;
    if let Some(existing) = existing {
        ensure!(existing == (run.epoch.clone(), session.clone(), reference.binding_sha256.clone(), reference.bundle_sha256.clone(), reference.record_sha256.clone(), reference.report_sha256.clone()), "owner evidence replacement conflict");
    } else {
        tx.execute("INSERT INTO owner_evidence(run,attempt,epoch,session,binding_sha256,bundle_sha256,record_sha256,report_sha256,bundle_json,report_json,verification_json,source_message_id,admitted_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)", params![run.id,run.attempt,run.epoch,session,reference.binding_sha256,reference.bundle_sha256,reference.record_sha256,reference.report_sha256,owner_evidence.bundle_json,serde_json::to_string(report)?,serde_json::to_string(&verification)?,message.message_id,received_at as i64])?;
    }
    let mut updated = run;
    if !matches!(updated.status.as_str(), "cancel_pending"|"cancelled"|"failed"|"done") {
        updated.status = if verification.passed { "done" } else { "failed" }.into();
    }
    if updated.template == "project-work-v1" && !verification.passed {
        let (code, detail) = super::child_failure::parse_envelope(report).context("missing typed project failure")?;
        let stdout = hex::decode(&bundle.stdout_prefix_hex)?;
        ensure!(record.direct_wait.exit_code == Some(2) && record.direct_wait.termination_signal.is_none()
            && super::child_failure::CODES.contains(&code)
            && *report == super::child_failure::envelope(code, detail, &updated.template)
            && record.stdout.total_read_bytes == stdout.len() as u64
            && serde_json::from_slice::<Value>(&stdout)? == *report, "project failure exit or stdout mismatch");
        updated.detail["reason"] = json!(format!("native owner failed: code={code} detail={detail}"));
    }
    updated.detail["report"] = report.clone();
    updated.detail["verification"] = serde_json::to_value(&verification)?;
    updated.detail["owner_admission"] = json!("admitted");
    save_run(tx, &updated)?;
    if !assignment.released {
        ensure!(release_tx(tx, deployment, exit_proof)?, "owner admission did not pass release gate");
    }
    tx.execute("INSERT INTO inbox(id,body,handled,received_at) VALUES(?1,?2,1,?3) ON CONFLICT(id) DO UPDATE SET body=excluded.body,handled=1,received_at=excluded.received_at", params![message.message_id,serde_json::to_string(message)?,received_at as i64])?;
    Ok(true)
}

/// Write one `reattach.takeover_rejected` audit row, commit, then return the
/// named error. A helper (not `ensure!`) so the row is never rolled back.
fn reject_takeover(tx:rusqlite::Transaction<'_>, actor:&Actor, run:&Run, query:&TakeoverQuery, now:u64, error:&str)->Result<Run>{
    Store::audit_tx(&tx,json!({"at":now,"actor":actor,"action":"reattach.takeover_rejected",
        "run_id":run.id,"attempt":run.attempt,"outcome":query.outcome_kind(),
        "query_message_id":query.query_message_id,"error":error}))?;
    tx.commit()?;
    anyhow::bail!(error.to_string())
}

/// Write one `reattach.takeover` audit row for an adopted/annotated run.
fn audit_takeover(tx:&Connection, actor:&Actor, run:&Run, query:&TakeoverQuery, now:u64, generation:u64, previous_status:&str)->Result<()>{
    Store::audit_tx(tx,json!({"at":now,"actor":actor,"action":"reattach.takeover",
        "run_id":run.id,"attempt":run.attempt,"epoch":run.epoch,"outcome":query.outcome_kind(),
        "query_message_id":query.query_message_id,"generation":generation,
        "previous_status":previous_status,"new_status":run.status}))
}

fn replay_tx(tx:&rusqlite::Transaction<'_>, deployment:&str, nodes:&[NodeSpec], frames:&[Envelope], query_started_at:u64, now:u64)->Result<ReplayOutcome>{
        ensure!(!frames.is_empty(),"replay_no_frames");
        let run_id=&frames[0].run_id;
        let mut run=read_run(tx,run_id)?;
        let assignment=read_assignment(tx,run_id,frames[0].attempt)?.context("replay_identity")?;
        let node=nodes.iter().find(|n|n.id==assignment.node_id&&n.address==assignment.address).context("replay_identity")?;
        let key=hex::decode(&node.key_hex)?;
        let assigned_at=run.detail.get("assigned_at").and_then(Value::as_u64).context("replay_time")?;
        // Order is launch (if any) then terminal, as the worker wrote them.
        let has_binding=read_owner_binding(tx,run_id,run.attempt)?.is_some();
        let mut launch_seen=false;
        let mut terminal_seen=false;
        let mut audit_frame_kind="";
        for frame in frames {
            ensure!(frame.run_id==run.id && frame.attempt==run.attempt && frame.epoch==run.epoch,"replay_identity");
            ensure!(frame.from==assignment.node_id,"replay_identity");
            frame.verify_replay(&key,deployment,"A",assigned_at,query_started_at)?;
            let body=serde_json::to_string(frame)?;
            let prior:Option<String>=tx.query_row("SELECT body FROM inbox WHERE id=?1",[&frame.message_id],|r|r.get(0)).optional()?;
            if let Some(prior)=prior {
                // Already received: the same body in the inbox means this frame
                // was admitted before, so a repeated takeover is an idempotent
                // no-op rather than a rejection. A different body under the same
                // id is a collision.
                ensure!(prior==body,"message_id_collision");
                if matches!(owner_terminal_payload(&frame.payload)?,Some(OwnerReportPayload::Terminal{..})) {
                    terminal_seen=true;audit_frame_kind="terminal";
                }
                continue;
            }
            let payload=owner_terminal_payload(&frame.payload)?.context("replay_payload")?;
            match payload {
                OwnerReportPayload::Launch{..}=>{
                    ensure!(!has_binding && !launch_seen,"replay_launch_rejected");
                    admit_owner_launch_tx(tx,deployment,frame,now)?;
                    launch_seen=true;audit_frame_kind="launch";
                }
                OwnerReportPayload::Terminal{..}=>{
                    if !has_binding && !launch_seen { anyhow::bail!("replay_launch_not_admitted"); }
                    admit_owner_terminal_tx(tx,deployment,frame,now)?;
                    terminal_seen=true;audit_frame_kind="terminal";
                }
            }
            run=read_run(tx,run_id)?;
        }
        ensure!(terminal_seen,"replay_no_terminal");
        Store::audit_tx(tx,json!({"at":now,"action":"reattach.replay","result":"admitted",
            "run_id":run.id,"attempt":run.attempt,"message_id":frames.last().map(|f|f.message_id.clone()),
            "frame_kind":audit_frame_kind}))?;
        Ok(ReplayOutcome{status:run.status,released:read_assignment(tx,run_id,run.attempt)?.is_some_and(|a|a.released)})
    }

impl Store {
    /// Append one audit row inside a caller-owned transaction. The audit row and
    /// the state write it records commit or roll back together. Rejected
    /// actions call this before committing and then return the error — never
    /// via `ensure!`, whose early return would drop the uncommitted row.
    pub(crate) fn audit_tx(tx:&Connection,body:Value)->Result<()>{
        tx.execute("INSERT INTO audit(body) VALUES(?1)",params![serde_json::to_string(&body)?])?;Ok(())
    }

    /// The last worker state this store observed for a run, as reattach reports
    /// it. Used by `abandon` to decide `worker_still_running` and to record
    /// `worker_state_unproven`. Derived from the persisted run, never live.
    fn observed_worker_state(run:&Run)->&'static str {
        match run.status.as_str() {
            "running" => "Running",
            "waiting_approval" => "WaitingApproval",
            "cancel_pending" => "CancelPending",
            _ => "UnknownOnWorker",
        }
    }

    /// The human decision not to recover a run. It is *not* an exit proof: it
    /// releases the slot without `retry_safe`, without `exit_proof`, and records
    /// that the worker state is unproven. One `Immediate` transaction; a rejected
    /// attempt writes exactly one `run.abandon_rejected` audit row and leaves the
    /// run untouched.
    pub fn abandon(&mut self, actor:&Actor, id:&str, reason:&str, force:bool, query_message_id:Option<&str>, now:u64)->Result<Run>{
        self.abandon_inner(actor,id,reason,force,query_message_id,now,false)
    }
    pub(super) fn abandon_interrupted(&mut self,run:&Run,reason:&str,force:bool,query_message_id:Option<&str>,now:u64)->Result<Run>{
        self.abandon_inner(&run.owner,&run.id,reason,force,query_message_id,now,true)
    }
    fn abandon_inner(&mut self,actor:&Actor,id:&str,reason:&str,force:bool,query_message_id:Option<&str>,now:u64,interrupted:bool)->Result<Run>{
        use rusqlite::Transaction;
        let reason=reason.trim();
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run0=owned(&tx,actor,id)?;
        // Write the rejection audit row, commit it, then return the error. This
        // is deliberately not `ensure!`: that would drop the uncommitted row.
        fn reject(tx:Transaction<'_>, actor:&Actor, run:&Run, now:u64, error:&str)->Result<Run>{
            Store::audit_tx(&tx,json!({"at":now,"actor":actor,"action":"run.abandon_rejected",
                "run_id":run.id,"attempt":run.attempt,"error":error}))?;
            tx.commit()?;
            anyhow::bail!(error.to_string())
        }
        if reason.is_empty() || reason.len()>512 { return reject(tx,actor,&run0,now,"invalid abandon reason"); }

        // Preconditions. `unknown` and `cancel_pending` are always abandonable;
        // a `failed`/`cancelled` run is abandonable only when it lacks retry_safe
        // and its slot is still held (the documented exception).
        let retry_safe=run0.detail.get("retry_safe")==Some(&json!(true));
        let assignable=matches!(run0.status.as_str(),"unknown"|"cancel_pending")
            || (interrupted && force && !is_terminal_status(&run0.status) && owner_evidence_row(&tx,id,run0.attempt)?.is_none())
            || (matches!(run0.status.as_str(),"failed"|"cancelled") && !retry_safe);
        if !assignable { return reject(tx,actor,&run0,now,"execution_not_abandonable"); }
        let assignment=read_assignment(&tx,&run0.id,run0.attempt)?;
        if assignment.as_ref().is_none_or(|a|a.released) { return reject(tx,actor,&run0,now,"already_released"); }
        let worker_state=Store::observed_worker_state(&run0);
        let still_running=matches!(worker_state,"Running"|"WaitingApproval"|"CancelPending");
        if still_running && !force { return reject(tx,actor,&run0,now,"worker_still_running"); }

        // Move the run and its assignment; `tx` must stay a Transaction here so
        // save_run/audit_tx/commit all act on it.
        let mut run=run0;
        let previous_status=run.status.clone();
        run.status="abandoned".into();
        run.detail["abandon"]=json!({"reason":reason,"actor":actor,
            "query_message_id":query_message_id,
            "worker_state_unproven":true,"forced":force&&still_running,"released_at":now});
        save_run(&tx,&run)?;
        let changed=tx.execute("UPDATE assignments SET released=1 WHERE run=?1 AND attempt=?2 AND released=0",params![run.id,run.attempt])?;
        anyhow::ensure!(changed==1,"assignment release raced or already released");
        Store::audit_tx(&tx,json!({"at":now,"actor":actor,"action":"run.abandon",
            "run_id":run.id,"attempt":run.attempt,"epoch":run.epoch,"reason":reason,
            "query_message_id":query_message_id,"worker_state_unproven":true,
            "forced":force&&still_running,"previous_status":previous_status}))?;
        tx.commit()?;Ok(run)
    }

    /// Recover a worker frame that already expired, without the live `receive`
    /// path's freshness check. Every step `receive` performs around the frame is
    /// reproduced here (design §4.5). The whole thing runs in ONE transaction:
    /// a rejected terminal rolls back any launch replayed in the same call.
    pub fn replay(&mut self, frames:&[Envelope], query_started_at:u64, now:u64)->Result<ReplayOutcome>{
        let deployment=self.deployment.clone();
        let nodes=self.nodes.clone();
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result=replay_tx(&tx,&deployment,&nodes,frames,query_started_at,now);
        match result {
            Ok(outcome)=>{tx.commit()?;Ok(outcome)}
            Err(error)=>{
                // Roll back the partial replay (launch may already be written),
                // then record the rejection in a fresh audit-only transaction.
                drop(tx);
                let reason=replay_error_code(&error);
                let run_id=frames.first().map(|f|f.run_id.clone()).unwrap_or_default();
                let message_id=frames.last().map(|f|f.message_id.clone()).unwrap_or_default();
                let frame_kind=if frames.len()>1{"replay".to_string()}else{frames.first().map(|f|f.kind.clone()).unwrap_or_default()};
                let audit=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                Store::audit_tx(&audit,json!({"at":now,"action":"reattach.replay","result":"rejected",
                    "run_id":run_id,"message_id":message_id,"error":reason,"frame_kind":frame_kind,
                    "error_detail":error.to_string().chars().take(512).collect::<String>()}))?;
                audit.commit()?;
                anyhow::bail!(reason.to_string())
            }
        }
    }

    /// Adopt what the worker already proved, without re-executing anything.
    /// It never sends `start`; it either replays a recovered terminal (through
    /// `replay`, the same admission as the live path) or adopts the worker's
    /// running state and extends the lease (bounded by `generation`). A rejected
    /// call writes one `reattach.takeover_rejected` audit row and changes nothing.
    pub fn takeover(&mut self, actor:&Actor, id:&str, query:&TakeoverQuery, now:u64)->Result<Run>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run0=owned(&tx,actor,id)?;
        // Design §5.1: the AO reattach machinery (TakeoverQuery/query/fetch) never
        // applies to remote-template runs; their recovery is the remote session
        // state machine. Reject before the precondition table can adopt them.
        if is_remote_template(&run0.template) {
            return reject_takeover(tx,actor,&run0,query,now,"remote_run_not_ao_reattachable");
        }
        let generation=run0.detail.pointer("/reattach/generation").and_then(Value::as_u64).unwrap_or(0);

        // Precondition table (§5.1). `unknown` may take any outcome; a
        // `cancel_pending` run or a generation>=1 running run may take only a
        // Terminal (replay); everything else is not reattachable.
        let status_allows=match run0.status.as_str() {
            "unknown"|"cancel_pending"=>true,
            "running"|"waiting_approval" => generation>=1,
            _=>false,
        };
        if !status_allows {
            return reject_takeover(tx,actor,&run0,query,now,"run_not_reattachable");
        }
        let only_terminal = run0.status.as_str()=="cancel_pending"||generation>=1;
        let prev_status=run0.status.clone();

        // Adopt running state (only for a plain `unknown` run; a generation>=1 or
        // cancel_pending run may take only Terminal).
        if !only_terminal && matches!(query.outcome,TakeoverOutcome::Running|TakeoverOutcome::WaitingApproval|TakeoverOutcome::CancelPending) {
            let Some(adoptable_session)=query.session.clone() else {
                return reject_takeover(tx,actor,&run0,query,now,"reattach_adopted_without_session");
            };
            let mut run=run0;
            if matches!(query.outcome,TakeoverOutcome::CancelPending) {
                // Adopt the dead end without extending the lease; the way out is abandon.
                run.status="cancel_pending".into();
                run.session=Some(adoptable_session);
                run.detail["reattach"]=json!({"generation":generation.max(1),"at":now});
                save_run(&tx,&run)?;
                audit_takeover(&tx,actor,&run,query,now,generation.max(1),&prev_status)?;
                tx.commit()?;return Ok(run);
            }
            // Running/WaitingApproval: adopt, and if the lease already lapsed,
            // extend it once and bump the generation (capped at 3).
            if now>=run.deadline && generation>=3 {
                return reject_takeover(tx,actor,&run,query,now,"reattach_generation_exhausted");
            }
            run.status=if matches!(query.outcome,TakeoverOutcome::Running){"running"}else{"waiting_approval"}.into();
            run.session=Some(adoptable_session);
            let next_generation=if now>=run.deadline { generation+1 } else { generation.max(1) };
            if now>=run.deadline { run.deadline=now.saturating_add(RUN_DEADLINE_SECS); }
            run.detail["reattach"]=json!({"generation":next_generation,"at":now});
            save_run(&tx,&run)?;
            audit_takeover(&tx,actor,&run,query,now,next_generation,&prev_status)?;
            tx.commit()?;return Ok(run);
        }

        match &query.outcome {
            TakeoverOutcome::Terminal{frames}=>{
                // replay runs its own transaction; drop ours first so we do not
                // hold a second Immediate lock. replay audits its own outcome.
                drop(tx);
                self.replay(frames,query.query_started_at,now)?;
                self.run(id)
            }
            TakeoverOutcome::FinishedNoTerminal=>{
                if only_terminal { return reject_takeover(tx,actor,&run0,query,now,"already_reattached"); }
                let mut run=run0;
                run.detail["reattach"]=json!({"generation":generation.max(1),"at":now,"note":"finished_without_terminal"});
                save_run(&tx,&run)?;
                audit_takeover(&tx,actor,&run,query,now,generation.max(1),&prev_status)?;
                tx.commit()?;Ok(run)
            }
            TakeoverOutcome::UnknownOnWorker=> reject_takeover(tx,actor,&run0,query,now,"worker_state_unknown"),
            TakeoverOutcome::NotFound=> reject_takeover(tx,actor,&run0,query,now,"worker_ledger_absent"),
            TakeoverOutcome::EpochMismatch=> reject_takeover(tx,actor,&run0,query,now,"reattach_epoch_mismatch"),
            TakeoverOutcome::Unsupported=> reject_takeover(tx,actor,&run0,query,now,"reattach_unsupported"),
            TakeoverOutcome::Unreachable=> reject_takeover(tx,actor,&run0,query,now,"reattach_unreachable"),
            TakeoverOutcome::Invalid=> reject_takeover(tx,actor,&run0,query,now,"reattach_invalid"),
            TakeoverOutcome::Running|TakeoverOutcome::WaitingApproval|TakeoverOutcome::CancelPending=>{
                let code=if only_terminal&&generation>=1 {"already_reattached"}else{"run_not_reattachable"};
                reject_takeover(tx,actor,&run0,query,now,code)
            }
        }
    }

    pub fn open(path:&Path,deployment:&str,nodes:&[NodeSpec])->Result<Self>{
        ensure!(crate::config::valid_id(deployment),"invalid deployment");
        let(mut ids,mut addresses,mut keys)=(BTreeSet::new(),BTreeSet::new(),BTreeSet::new());
        for n in nodes {n.validate()?;ensure!(ids.insert(&n.id)&&addresses.insert(&n.address)&&keys.insert(n.key_hex.to_lowercase()),"duplicate node identity/address/key");}
        if let Some(parent)=path.parent(){std::fs::create_dir_all(parent)?;}
        let mut db=Connection::open(path)?;db.busy_timeout(Duration::from_secs(3))?;
        let version:u32=db.pragma_query_value(None,"user_version",|r|r.get(0))?;
        ensure!(version<=3,"unsupported future native schema");
        if version==0 {let count:i64=db.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'",[],|r|r.get(0))?;ensure!(count==0,"refusing non-native/legacy database");}
        db.pragma_update(None,"journal_mode","WAL")?;db.pragma_update(None,"synchronous","FULL")?;db.pragma_update(None,"foreign_keys",true)?;
        let tx=db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("CREATE TABLE IF NOT EXISTS metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS nodes(id TEXT PRIMARY KEY,address TEXT NOT NULL,fingerprint TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS runs(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT NOT NULL UNIQUE,body TEXT NOT NULL,status TEXT NOT NULL,attempt INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS assignments(run TEXT NOT NULL,attempt INTEGER NOT NULL,node TEXT NOT NULL,address TEXT NOT NULL,released INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(run,attempt));
            CREATE TABLE IF NOT EXISTS attempts(run TEXT NOT NULL,attempt INTEGER NOT NULL,body TEXT NOT NULL,PRIMARY KEY(run,attempt));
            CREATE TABLE IF NOT EXISTS outbox(id TEXT PRIMARY KEY,destination TEXT NOT NULL,body TEXT NOT NULL,sent INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS inbox(id TEXT PRIMARY KEY,body TEXT NOT NULL,handled INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS approvals(run TEXT NOT NULL,attempt INTEGER NOT NULL,session TEXT NOT NULL,request TEXT NOT NULL,body TEXT NOT NULL,decided INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(run,attempt,session,request));
            CREATE TABLE IF NOT EXISTS resolve_intents(run TEXT NOT NULL,attempt INTEGER NOT NULL,session TEXT NOT NULL,request TEXT NOT NULL,decision TEXT NOT NULL,PRIMARY KEY(run,attempt,session,request));
            CREATE TABLE IF NOT EXISTS audit(seq INTEGER PRIMARY KEY AUTOINCREMENT,body TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS owner_bindings(
                run TEXT NOT NULL, attempt INTEGER NOT NULL, epoch TEXT NOT NULL,
                binding_sha256 TEXT NOT NULL UNIQUE, expected_json TEXT NOT NULL,
                source_message_id TEXT NOT NULL, registered_at INTEGER NOT NULL,
                node TEXT NOT NULL, address TEXT NOT NULL,
                PRIMARY KEY(run,attempt));
            CREATE TABLE IF NOT EXISTS owner_evidence(
                run TEXT NOT NULL, attempt INTEGER NOT NULL, epoch TEXT NOT NULL,
                session TEXT NOT NULL, binding_sha256 TEXT NOT NULL,
                bundle_sha256 TEXT NOT NULL UNIQUE, record_sha256 TEXT NOT NULL UNIQUE,
                report_sha256 TEXT NOT NULL, bundle_json TEXT NOT NULL,
                report_json TEXT NOT NULL, verification_json TEXT NOT NULL,
                source_message_id TEXT NOT NULL, admitted_at INTEGER NOT NULL,
                PRIMARY KEY(run,attempt));
            CREATE TABLE IF NOT EXISTS remote_sessions(
                run_id TEXT PRIMARY KEY, session_id TEXT NOT NULL UNIQUE, attempt INTEGER NOT NULL, epoch TEXT NOT NULL,
                mode TEXT NOT NULL, worker_host TEXT NOT NULL, worker_port INTEGER NOT NULL, worker_username TEXT NOT NULL,
                remote_session_id TEXT, command_digest TEXT NOT NULL, status TEXT NOT NULL,
                last_output_seq INTEGER NOT NULL DEFAULT 0, reconnect_count INTEGER NOT NULL DEFAULT 0,
                last_contact_at INTEGER NOT NULL, detail_json TEXT NOT NULL DEFAULT '{}');
            CREATE TABLE IF NOT EXISTS remote_session_output(
                run_id TEXT NOT NULL, attempt INTEGER NOT NULL, seq INTEGER NOT NULL, stream TEXT NOT NULL,
                chunk TEXT NOT NULL, byte_len INTEGER NOT NULL, sha256 TEXT NOT NULL, received_at INTEGER NOT NULL,
                PRIMARY KEY(run_id,attempt,seq));")?;
        let existing:Option<String>=tx.query_row("SELECT value FROM metadata WHERE key='deployment'",[],|r|r.get(0)).optional()?;
        if let Some(value)=existing {ensure!(value==deployment,"deployment identity changed");}
        else{tx.execute("INSERT INTO metadata(key,value) VALUES('deployment',?1)",[deployment])?;}
        let stored:i64=tx.query_row("SELECT count(*) FROM nodes",[],|r|r.get(0))?;
        if version>0 {ensure!(stored==nodes.len() as i64,"static node set changed");}
        for n in nodes {
            let fingerprint=hex::encode(Sha256::digest(hex::decode(&n.key_hex)?));
            let prior:Option<(String,String)>=tx.query_row("SELECT address,fingerprint FROM nodes WHERE id=?1",[&n.id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((address,key))=prior {ensure!(address==n.address && key==fingerprint,"node address/key identity changed");}
            else {ensure!(version==0,"node identity changed");tx.execute("INSERT INTO nodes VALUES(?1,?2,?3)",params![n.id,n.address,fingerprint])?;}
        }
        if version<2 { tx.execute_batch("ALTER TABLE inbox ADD COLUMN received_at INTEGER;")?; }
        tx.pragma_update(None,"user_version",3)?;tx.commit()?;
        let readiness_required=nodes.iter().any(|node|!node.healthy);
        Ok(Self{db,deployment:deployment.into(),nodes:nodes.to_vec(),readiness_required})
    }
    /// Trusted local fixture seam. The complete expected binding must be supplied
    /// independently before terminal admission; no wire/provider input enrolls it.
    pub fn register_local_owner_binding(
        &mut self,
        run_id: &str,
        attempt: u32,
        expected: &ExpectedOwnerBinding,
        now: u64,
    ) -> Result<()> {
        worker_owner::validate_expected_binding(expected)?;
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let run = read_run(&tx, run_id)?;
        ensure!(run.attempt == attempt && expected.execution == run.execution_identity(&self.deployment)?, "owner binding execution fence mismatch");
        let assignment = read_assignment(&tx, run_id, attempt)?.context("owner binding assignment missing")?;
        ensure!(!assignment.released && assignment.node_id == expected.owner.node_id, "owner binding assignment/node mismatch");
        ensure!(self.nodes.iter().any(|node| node.id == assignment.node_id && node.address == assignment.address), "owner binding pinned node/address missing");
        let binding_sha = worker_owner::owner_binding_sha256(expected)?;
        let prior: Option<(String,String,String,String,String)> = tx.query_row(
            "SELECT epoch,binding_sha256,expected_json,node,address FROM owner_bindings WHERE run=?1 AND attempt=?2",
            params![run_id, attempt], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).optional()?;
        if let Some((epoch, prior_sha, prior_json, node, address)) = prior {
            ensure!(epoch == run.epoch && prior_sha == binding_sha && prior_json == serde_json::to_string(expected)?
                && node == assignment.node_id && address == assignment.address, "owner binding is immutable");
        } else {
            tx.execute("INSERT INTO owner_bindings(run,attempt,epoch,binding_sha256,expected_json,source_message_id,registered_at,node,address) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![run_id,attempt,run.epoch,binding_sha,serde_json::to_string(expected)?,"local-owner-binding",now as i64,assignment.node_id,assignment.address])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn receive(&mut self, message:&Envelope, now:u64)->Result<bool>{
        if message.kind=="ready"{return self.receive_ready(message,now)}
        // The run-reattach exchange kinds never belong on the live controller
        // path: `query`/`fetch` are controller->worker and `query-result`/
        // `fetch-result` are worker->controller, but all four are produced and
        // consumed by the dedicated query entry, never by `receive`. A distinct
        // text (not the `:invalid controller event kind` fallback) makes it
        // possible to prove the gate, not the fallback, rejected the frame.
        ensure!(!matches!(message.kind.as_str(),"query"|"fetch"|"query-result"|"fetch-result"),
            "unsupported controller event kind");
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut run=read_run(&tx,&message.run_id)?;
        let a=read_assignment(&tx,&run.id,message.attempt)?.context("message has no assignment")?;
        let node=self.nodes.iter().find(|n|n.id==a.node_id && n.address==a.address).context("pinned node missing")?;
        message.verify(&hex::decode(&node.key_hex)?,&self.deployment,"A",now)?;
        ensure!(message.from==a.node_id && run.attempt==message.attempt && run.epoch==message.epoch,"stale/foreign execution");
        let prior:Option<String>=tx.query_row("SELECT body FROM inbox WHERE id=?1",[&message.message_id],|r|r.get(0)).optional()?;
        let body=serde_json::to_string(message)?;
        if let Some(prior)=prior {ensure!(prior==body,"message id collision");return Ok(false)}
        // A run that reattach put back into a running state (generation >= 1) no
        // longer takes live `status`/`approval`/`error` or a non-owner `report`:
        // accepting them could flip a settled state back to running or into the
        // cancel_pending dead end. Owner reports (launch/terminal) still admit
        // through the branch below — its exit proof is the only terminal that may
        // move such a run, via `admit_owner_*` / replay.
        let generation=run.detail.pointer("/reattach/generation").and_then(Value::as_u64).unwrap_or(0);
        let owner_report=message.kind=="report" && message.payload.get("phase").is_some();
        if generation>=1 && !owner_report
            && matches!(message.kind.as_str(),"status"|"approval"|"error"|"report") {
            anyhow::bail!("stale runner status after reattach");
        }
        if owner_report {
            if message.payload["phase"] == "launch" {
                admit_owner_launch_tx(&tx, &self.deployment, message, now)?;
            } else {
                admit_owner_terminal_tx(&tx, &self.deployment, message, now)?;
            }
            tx.commit()?;
            return Ok(true);
        }
        let p=&message.payload;
        let protected=matches!(run.status.as_str(),"cancel_pending"|"cancelled"|"failed"|"done");
        match message.kind.as_str(){
            "status"=>{
                if p.get("spawn_intent")==Some(&json!(true)){run.spawn_intent=true;}
                if let Some(session)=p.get("session").and_then(Value::as_str){
                    ensure!(crate::config::valid_id(session) && run.session.as_deref().is_none_or(|s|s==session),"session identity changed");run.session=Some(session.into());
                }
                let state=p.get("state").and_then(Value::as_str).context("status missing state")?;
                ensure!(matches!(state,"running"|"waiting_approval"|"unknown"|"failed"|"cancel_pending"|"cancelled"),"invalid runner status");
                if !protected {run.status=state.into();}
                if let Some(reason)=p.get("reason"){run.detail["reason"]=reason.clone();}
                if let Some(failure)=p.get("failure"){run.detail["failure"]=failure.clone();}
            },
            "approval"=>{
                let session=p.get("session").and_then(Value::as_str).context("approval session missing")?;
                ensure!(run.session.as_deref()==Some(session),"approval session mismatch");
                let request=p.get("request_id").and_then(Value::as_str).context("approval request missing")?;
                ensure!(crate::config::valid_id(request),"invalid request id");
                ensure!(p.get("generation").and_then(Value::as_u64).is_some_and(|v|v>0),"invalid generation");
                ensure!(p.get("scope_hash").and_then(Value::as_str).is_some_and(|s|!s.is_empty()&&s.len()<=128),"invalid scope hash");
                ensure!(p.get("expires_at").and_then(Value::as_u64).is_some_and(|v|v>now&&v<=run.deadline),"approval expired");
                let offered=p.get("offered").and_then(Value::as_array).context("offered decisions missing")?;
                ensure!(!offered.is_empty() && offered.len()<=2 && offered.iter().all(|v|matches!(v.as_str(),Some("allow_once"|"reject_once"))),"unsupported decision");
                if !protected {
                    let previous:Option<String>=tx.query_row("SELECT body FROM approvals WHERE run=?1 AND attempt=?2 AND session=?3 AND request=?4",params![run.id,run.attempt,session,request],|r|r.get(0)).optional()?;
                    if let Some(previous)=previous {ensure!(serde_json::from_str::<Value>(&previous)?==*p,"approval identity/scope changed");}
                    else{tx.execute("INSERT INTO approvals(run,attempt,session,request,body) VALUES(?1,?2,?3,?4,?5)",params![run.id,run.attempt,session,request,serde_json::to_string(p)?])?;}
                    run.status="waiting_approval".into();
                }
            },
            "report"=>{
                ensure!(p.get("session").and_then(Value::as_str)==run.session.as_deref()&&run.session.is_some(),"report session mismatch");
                ensure!(p.get("report").is_some_and(Value::is_object)&&p.get("verification").is_some_and(Value::is_object),"report/verifier missing");
                if owner_evidence_row(&tx, &run.id, run.attempt)?.is_none() {
                    run.detail["report"]=p["report"].clone();run.detail["verification"]=p["verification"].clone();
                    if !protected {run.status="unknown".into();}
                }
            },
            "error"=>{run.detail["reason"]=p.clone();if !protected{run.status="unknown".into();}},
            _=>anyhow::bail!("invalid controller event kind"),
        }
        run.detail["contact_at"]=json!(now);run.detail["contact_source"]=json!("authenticated runner envelope");
        if p.get("progress")==Some(&json!(true)){run.detail["progress_at"]=json!(now);run.detail["progress_source"]=json!("runner event");}
        save_run(&tx,&run)?;
        if let Some(proof)=p.get("exit_proof").filter(|v|!v.is_null()) {
            let parsed: ExitProof = serde_json::from_value(proof.clone())?;
            if parsed.not_started && parsed.owner_evidence.is_none() { release_tx(&tx, &self.deployment, &parsed)?; }
        }
        tx.execute("INSERT INTO inbox(id,body,handled) VALUES(?1,?2,1)",params![message.message_id,body])?;
        tx.commit()?;Ok(true)
    }
    fn probe_node(&mut self,node:&NodeSpec,now:u64)->Result<()> {
        let expires_at=now.checked_add(60).context("probe expiry overflow")?;
        let run=Run{id:Uuid::new_v4().to_string(),owner:Actor::Local("native-readiness".into()),template:String::new(),status:"probe".into(),attempt:1,epoch:Uuid::new_v4().to_string(),session:None,spawn_intent:false,deadline:expires_at,detail:json!({})};
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Superseded unsent readiness probes must not solicit obsolete ready replies.
        // Execution/cancel/decision messages and all reservations are untouched.
        tx.execute("DELETE FROM outbox WHERE sent=0 AND destination=?1 AND json_extract(body,'$.kind')='probe'",[&node.address])?;
        tx.execute("INSERT INTO metadata(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",params![format!("probe:{}",node.id),json!({"run_id":run.id,"epoch":run.epoch,"expires_at":expires_at,"ready":false}).to_string()])?;
        enqueue(&tx,&self.deployment,node,&run,"probe",json!({"templates":node.templates}),now)?;
        tx.commit()?;Ok(())
    }
    pub fn probe_nodes(&mut self,now:u64)->Result<()> {
        for node in self.nodes.clone(){if node.admitted&&!node.draining{self.probe_node(&node,now)?;}}
        Ok(())
    }
    pub(crate) fn refresh_probes(&mut self,now:u64)->Result<()> {
        for node in self.nodes.clone(){
            if !node.admitted||node.draining{continue}
            let raw:Option<String>=self.db.query_row("SELECT value FROM metadata WHERE key=?1",[format!("probe:{}",node.id)],|row|row.get(0)).optional()?;
            let current=raw.map(|raw|serde_json::from_str::<Value>(&raw)).transpose()?;
            // Both a verified ready and an unanswered, unexpired probe keep identity.
            let pending=current.is_some_and(|value|value["invalidated"]!=true&&value["expires_at"].as_u64().is_some_and(|expires|now<expires));
            if !pending{self.probe_node(&node,now)?;}
        }
        Ok(())
    }
    fn receive_ready(&mut self,m:&Envelope,now:u64)->Result<bool>{let node=self.nodes.iter().find(|n|n.id==m.from).context("unconfigured readiness node")?.clone();m.verify(&hex::decode(&node.key_hex)?,&self.deployment,"A",now)?;let key=format!("probe:{}",node.id);let raw:String=self.db.query_row("SELECT value FROM metadata WHERE key=?1",[&key],|r|r.get(0))?;let p:Value=serde_json::from_str(&raw)?;let probe_expires=p["expires_at"].as_u64().context("probe expiry missing")?;if p["invalidated"]==true||p["run_id"]!=m.run_id||p["epoch"]!=m.epoch||now>=probe_expires{return Err(ObsoleteReady.into())}ensure!(m.attempt==1&&m.expires_at<=probe_expires,"readiness response does not match current probe");ensure!(m.payload["address"]==node.address&&m.payload["ao_project_ready"]==true,"runner AO project not ready");let templates=m.payload["templates"].as_array().context("ready templates missing")?;ensure!(node.templates.iter().all(|t|templates.contains(&json!(t))),"runner template capability mismatch");let body=serde_json::to_string(m)?;let inserted=self.db.execute("INSERT OR IGNORE INTO inbox(id,body,handled) VALUES(?1,?2,1)",params![m.message_id,body])?;if inserted==1{let mut current=p;current["ready"]=json!(true);current["address"]=json!(node.address);current["templates"]=Value::Array(templates.clone());self.db.execute("UPDATE metadata SET value=?1 WHERE key=?2",params![current.to_string(),key])?;self.nodes.iter_mut().find(|n|n.id==node.id).context("node disappeared")?.healthy=true;}Ok(inserted==1)}
    pub fn invalidate_readiness(&mut self)->Result<()> {
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let keys:Vec<String>={let mut stmt=tx.prepare("SELECT key FROM metadata WHERE key LIKE 'probe:%'")?;stmt.query_map([],|row|row.get(0))?.collect::<std::result::Result<_,_>>()?};
        for key in keys {let raw:String=tx.query_row("SELECT value FROM metadata WHERE key=?1",[&key],|row|row.get(0))?;let mut value:Value=serde_json::from_str(&raw)?;value["ready"]=json!(false);value["invalidated"]=json!(true);tx.execute("UPDATE metadata SET value=?1 WHERE key=?2",params![value.to_string(),key])?;}
        tx.commit()?;for node in &mut self.nodes {node.healthy=false;}Ok(())
    }
    pub fn readiness(&self,now:u64)->Result<Vec<NodeReadiness>> {
        self.nodes.iter().map(|node| {
            let used:i64=self.db.query_row("SELECT count(*) FROM assignments WHERE node=?1 AND released=0",[&node.id],|row|row.get(0))?;
            let raw:Option<String>=self.db.query_row("SELECT value FROM metadata WHERE key=?1",[format!("probe:{}",node.id)],|row|row.get(0)).optional()?;
            let verified=match raw.and_then(|raw|serde_json::from_str::<Value>(&raw).ok()) {Some(value)=>value["ready"]==true&&value["expires_at"].as_u64().is_some_and(|expires|now<expires),None=>node.healthy};
            Ok(NodeReadiness{id:node.id.clone(),address:node.address.clone(),used:u32::try_from(used)?,slots:node.slots,admitted:node.admitted,healthy:node.healthy&&verified,draining:node.draining,verified,observed_at:now})
        }).collect()
    }
    pub fn approvals(&self,actor:&Actor,id:&str,now:u64)->Result<Vec<Value>>{
        let run=owned(&self.db,actor,id)?;
        if !matches!(run.status.as_str(),"running"|"waiting_approval"){return Ok(Vec::new())}
        let mut stmt=self.db.prepare("SELECT body FROM approvals WHERE run=?1 AND attempt=?2 AND session=?3 AND decided=0 ORDER BY request")?;
        let rows=stmt.query_map(params![id,run.attempt,run.session],|r|r.get::<_,String>(0))?;
        let mut result=Vec::new();for row in rows {let p:Value=serde_json::from_str(&row?)?;if p["expires_at"].as_u64().is_some_and(|v|v>now){result.push(p);}}
        Ok(result)
    }
    pub fn decide(&mut self,actor:&Actor,d:&super::controller::Decision,now:u64)->Result<()> {
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;let r=owned(&tx,actor,&d.run_id)?;
        ensure!(matches!(r.status.as_str(),"running"|"waiting_approval")&&now<r.deadline,"execution not accepting decisions");
        let session=r.session.as_ref().context("session unknown")?;
        let raw:Option<String>=tx.query_row("SELECT body FROM approvals WHERE run=?1 AND attempt=?2 AND session=?3 AND request=?4 AND decided=0",params![r.id,r.attempt,session,d.request_id],|r|r.get(0)).optional()?;
        let p:Value=serde_json::from_str(&raw.context("approval absent/already decided")?)?;
        ensure!(p["generation"].as_u64()==Some(d.generation)&&p["scope_hash"].as_str()==Some(&d.scope_hash)&&p["expires_at"].as_u64().is_some_and(|v|v>now),"approval scope/generation/expiry mismatch");
        ensure!(matches!(d.decision_id.as_str(),"allow_once"|"reject_once")&&p["offered"].as_array().is_some_and(|v|v.contains(&json!(d.decision_id))),"decision was not offered");
        tx.execute("INSERT INTO resolve_intents VALUES(?1,?2,?3,?4,?5)",params![r.id,r.attempt,session,d.request_id,d.decision_id])?;
        tx.execute("UPDATE approvals SET decided=1 WHERE run=?1 AND attempt=?2 AND session=?3 AND request=?4",params![r.id,r.attempt,session,d.request_id])?;
        let a=read_assignment(&tx,&r.id,r.attempt)?.context("assignment missing")?;let node=self.nodes.iter().find(|n|n.id==a.node_id&&n.address==a.address).context("pinned node missing")?;
        enqueue(&tx,&self.deployment,node,&r,"decision",json!({"session":session,"request_id":d.request_id,"generation":d.generation,"scope_hash":d.scope_hash,"decision_id":d.decision_id}),now)?;
        tx.commit()?;Ok(())
    }
    pub fn pending_outbox_raw(&self,limit:usize)->Result<Vec<(String,String,Vec<u8>)>>{
        let mut stmt=self.db.prepare("SELECT id,destination,body FROM outbox WHERE sent=0 ORDER BY rowid LIMIT ?1")?;
        let rows=stmt.query_map([limit.min(100) as i64],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?.into_bytes())))?;
        rows.collect::<std::result::Result<Vec<_>,_>>().map_err(Into::into)
    }
    pub fn pending_outbox(&self,limit:usize)->Result<Vec<(String,Envelope)>>{
        self.pending_outbox_raw(limit)?.into_iter().map(|(_id,destination,body)|Ok((destination,serde_json::from_slice(&body)?))).collect()
    }
    pub fn acknowledge_outbox(&mut self,id:&str)->Result<()> {ensure!(self.db.execute("UPDATE outbox SET sent=1 WHERE id=?1",[id])?==1,"outbox id missing");Ok(())}
    pub fn list_runs(&self,limit:usize)->Result<Vec<Run>>{let mut stmt=self.db.prepare("SELECT body FROM runs ORDER BY seq DESC LIMIT ?1")?;let rows=stmt.query_map([limit.min(200) as i64],|r|r.get::<_,String>(0))?;rows.map(|r|Ok(serde_json::from_str(&r?)?)).collect()}
    pub fn expire(&mut self,now:u64)->Result<usize>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids:Vec<String>={let mut stmt=tx.prepare("SELECT id FROM runs WHERE status NOT IN ('done','failed','cancelled','abandoned')")?;stmt.query_map([],|r|r.get(0))?.collect::<std::result::Result<_,_>>()?};
        let mut count=0;for id in ids {let mut r=read_run(&tx,&id)?;
            // Remote runs are driven by the session state machine; their deadline
            // is a display bound only and never triggers AO expiry (§5.1).
            if is_remote_template(&r.template){continue}
            if now<r.deadline{continue}count+=1;
            // A run this design put back into a running state and then saw expire
            // returns to `unknown` and stays there: it must never be pushed into
            // the `cancel_pending` dead end (H9), and matching `unknown` too keeps
            // the fallback idempotent across the 100 ms controller tick.
            let reattached = r.detail.pointer("/reattach/generation").and_then(Value::as_u64).is_some_and(|g|g>=1);
            if reattached && matches!(r.status.as_str(),"running"|"waiting_approval"|"unknown") {
                r.status="unknown".into();
                save_run(&tx,&r)?;
                continue;
            }
            r.detail["failure"]=json!("deadline expired");
            if read_assignment(&tx,&id,r.attempt)?.is_none()&&!r.spawn_intent&&r.session.is_none(){r.status="failed".into();r.detail["retry_safe"]=json!(true);r.detail["not_started"]=json!(true);}
            else if r.status!="cancel_pending" {r.status="cancel_pending".into();if let Some(a)=read_assignment(&tx,&id,r.attempt)?{let n=self.nodes.iter().find(|n|n.id==a.node_id).context("node missing")?;enqueue(&tx,&self.deployment,n,&r,"cancel",json!({"reason":"deadline expired"}),now)?;}}
            save_run(&tx,&r)?;
        }tx.commit()?;Ok(count)
    }
    /// Count this node's unreleased assignments (gateway ledger projection of
    /// the fleet slot; same SQL as the local-pipeline `used_slots` at :860).
    pub fn used_slots_of(&self,node:&str)->Result<u32>{
        let count:i64=self.db.query_row("SELECT count(*) FROM assignments WHERE node=?1 AND released=0",[node],|row|row.get(0))?;
        Ok(u32::try_from(count)?)
    }
    /// Startup reconciliation for the gateway ledger: every non-terminal run
    /// left behind by a previous service process becomes `unknown` with its
    /// slot held (`released=0` untouched), so the user must explicitly abandon
    /// or retry it. Remote-session templates are driven by their own state
    /// machine and are skipped, matching `expire` at :898.
    pub fn mark_interrupted_unknown(&mut self,reason:&str)->Result<usize>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids:Vec<String>={let mut stmt=tx.prepare("SELECT id FROM runs WHERE status NOT IN ('done','failed','cancelled','abandoned','unknown')")?;stmt.query_map([],|r|r.get(0))?.collect::<std::result::Result<_,_>>()?};
        let mut count=0;for id in ids {let mut r=read_run(&tx,&id)?;
            if is_remote_template(&r.template){continue}
            r.status="unknown".into();
            r.detail["failure"]=json!(reason);
            save_run(&tx,&r)?;
            count+=1;
        }tx.commit()?;Ok(count)
    }
    pub fn dispatch(&mut self,actor:&Actor,template:&str,now:u64)->Result<Run>{
        let actor_id=match actor{Actor::Local(s)|Actor::AoSession(s)=>s};ensure!(crate::config::valid_id(actor_id),"invalid actor");
        ensure!(matches!(template,"sum-native-v1"|"control-native-v1"|"sum-v1"|"control-v1"),"unknown fixed template");
        let r=Run{id:Uuid::new_v4().to_string(),owner:actor.clone(),template:template.into(),status:"queued".into(),attempt:1,epoch:Uuid::new_v4().to_string(),session:None,spawn_intent:false,deadline:now.checked_add(900).context("deadline overflow")?,detail:json!({"created_at":now,"progress_at":now})};
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO runs(id,body,status,attempt) VALUES(?1,?2,?3,?4)",params![r.id,serde_json::to_string(&r)?,r.status,r.attempt])?;tx.commit()?;Ok(r)
    }

    /// Admit a remote-template run (interactive PTY session or simple task).
    /// No node assignment, no outbox start envelope, no worker ledger: the
    /// remote sessions state machine owns this run's lifecycle (§5.2).
    pub fn admit_remote_run(&mut self,actor:&Actor,template:&str,admission:&RemoteRunAdmission,now:u64)->Result<Run>{
        let actor_id=match actor{Actor::Local(s)|Actor::AoSession(s)=>s};ensure!(crate::config::valid_id(actor_id),"invalid actor");
        ensure!(REMOTE_SESSION_TEMPLATES.contains(&template),"unknown fixed template");
        ensure!(matches!(admission.mode.as_str(),"interactive"|"simple_task"),"invalid remote session mode");
        ensure!(crate::config::valid_id(&admission.session_id),"invalid remote session id");
        let digest=hex::encode(Sha256::digest(admission.command.as_bytes()));
        let status=if admission.queued {"queued"}else{"running"};
        let run=Run{id:Uuid::new_v4().to_string(),owner:actor.clone(),template:template.into(),status:status.into(),attempt:1,epoch:Uuid::new_v4().to_string(),session:None,spawn_intent:false,deadline:now.checked_add(6*3600).context("deadline overflow")?,detail:json!({"created_at":now,"progress_at":now,"remote":{"mode":admission.mode,"host":admission.host,"port":admission.port,"username":admission.username,"label":admission.label,"command_digest":digest,"command_bytes":admission.command.len()}})};
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO runs(id,body,status,attempt) VALUES(?1,?2,?3,?4)",params![run.id,serde_json::to_string(&run)?,run.status,run.attempt])?;
        tx.execute("INSERT INTO remote_sessions(run_id,session_id,attempt,epoch,mode,worker_host,worker_port,worker_username,remote_session_id,command_digest,status,last_output_seq,reconnect_count,last_contact_at,detail_json) VALUES(?1,?2,1,?3,?4,?5,?6,?7,NULL,?8,?9,0,0,?10,'{}')",
            params![run.id,admission.session_id,run.epoch,admission.mode,admission.host,admission.port as i64,admission.username,digest,status,now as i64])?;
        Store::audit_tx(&tx,json!({"at":now,"actor":actor,"action":"remote.run_admitted","run_id":run.id,"template":template,"mode":admission.mode,"host":admission.host,"queued":admission.queued}))?;
        tx.commit()?;Ok(run)
    }

    /// Persist the reconcile-side byte watermark (`detail_json.output_bytes`)
    /// for one remote session, advancing `last_contact_at`. Refuses unknown
    /// runs so a stale caller cannot write into nothing.
    pub fn set_remote_output_watermark(&mut self,run_id:&str,total_bytes:u64,now:u64)->Result<()>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed=tx.execute("UPDATE remote_sessions SET detail_json=json_set(detail_json,'$.output_bytes',?1),last_contact_at=?2 WHERE run_id=?3",
            params![total_bytes as i64,now as i64,run_id])?;
        ensure!(changed==1,"remote session row missing for run");
        tx.commit()?;Ok(())
    }

    /// Write one observed remote-session state and mirror it onto the Run row
    /// (§5.3 mapping). The session status vocabulary is the PTY state machine's;
    /// the Run status is the unified ledger's. One transaction, one audit row.
    /// A run already at a terminal status is returned untouched: the reconnect
    /// driver races the user's decisions, and the ledger never lets a late
    /// probe overwrite a done/failed/cancelled/abandoned run.
    pub fn remote_session_transition(&mut self,run_id:&str,session_status:&str,remote_session_id:Option<&str>,exit_code:Option<i32>,now:u64)->Result<Run>{
        let mapped=match (session_status,exit_code) {
            ("queued",_)=>"queued",
            ("starting",_)=>"running",
            ("running",_)=>"running",
            ("disconnected",_)=>"unknown",
            ("exited",Some(0))=>"done",
            ("exited",Some(_))=>"failed",
            ("exited",None)=>"failed",
            ("failed",_)=>"failed",
            ("stopped",_)=>"cancelled",
            ("unknown",_)=>"unknown",
            _=>anyhow::bail!("invalid remote session status"),
        };
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut run=read_run(&tx,run_id)?;
        ensure!(is_remote_template(&run.template),"remote_session_transition requires a remote template");
        if is_terminal_status(&run.status) { return Ok(run); }
        let changed=tx.execute("UPDATE remote_sessions SET status=?1,remote_session_id=COALESCE(?2,remote_session_id),last_contact_at=?3,detail_json=json_set(detail_json,'$.exit_code',?4) WHERE run_id=?5",
            params![session_status,remote_session_id,now as i64,exit_code.map(|code|code as i64),run_id])?;
        ensure!(changed==1,"remote session row missing for run");
        run.status=mapped.into();
        run.detail["progress_at"]=json!(now);
        save_run(&tx,&run)?;
        let action=if mapped=="unknown" { "remote_session.unknown".to_owned() } else { format!("remote_session.{session_status}") };
        Store::audit_tx(&tx,json!({"at":now,"action":action,"run_id":run_id,"session_status":session_status,"exit_code":exit_code}))?;
        tx.commit()?;Ok(run)
    }

    /// Read one persisted remote-session row by run id.
    pub fn remote_session_row(&self,run_id:&str)->Result<RemoteSessionRow>{
        self.list_remote_sessions(500)?.into_iter().find(|row|row.run_id==run_id).context("unknown remote session run")
    }

    /// Backfill the runtime-generated session identity (`ao-` + 8 hex) the
    /// first time a live helper reports it. First write wins; later reconciles
    /// with a different key are left alone (the row keeps the identity the
    /// ledger first saw).
    pub fn set_remote_session_identity(&mut self,run_id:&str,remote_session_id:&str,now:u64)->Result<()>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE remote_sessions SET remote_session_id=?1,last_contact_at=?2 WHERE run_id=?3 AND remote_session_id IS NULL",
            params![remote_session_id,now as i64,run_id])?;
        tx.commit()?;Ok(())
    }

    /// Record one completed reconnect: bump `reconnect_count`, stamp
    /// `reconnected_at`, and clear any pending retry backoff.
    pub fn remote_session_reconnected(&mut self,run_id:&str,now:u64)->Result<()>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed=tx.execute("UPDATE remote_sessions SET reconnect_count=reconnect_count+1,last_contact_at=?1,detail_json=json_remove(detail_json,'$.next_retry_at') WHERE run_id=?2",
            params![now as i64,run_id])?;
        ensure!(changed==1,"remote session row missing for run");
        tx.commit()?;Ok(())
    }

    /// Schedule the next reconnect attempt: `next_retry_at = now + backoff`.
    /// `count` is the number of attempts already made.
    pub fn set_remote_retry_state(&mut self,run_id:&str,count:u64,next_retry_at:u64,now:u64)->Result<()>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed=tx.execute("UPDATE remote_sessions SET reconnect_count=?1,last_contact_at=?2,detail_json=json_set(detail_json,'$.next_retry_at',?3) WHERE run_id=?4",
            params![count as i64,now as i64,next_retry_at as i64,run_id])?;
        ensure!(changed==1,"remote session row missing for run");
        tx.commit()?;Ok(())
    }

    /// Latch that a session cannot be reattached (helper reported `unknown`
    /// capability, or the worker has no tmux). Sticky for the run's lifetime.
    pub fn set_remote_non_reattachable(&mut self,run_id:&str,now:u64)->Result<()>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed=tx.execute("UPDATE remote_sessions SET last_contact_at=?1,detail_json=json_set(detail_json,'$.non_reattachable',json('true')) WHERE run_id=?2",
            params![now as i64,run_id])?;
        ensure!(changed==1,"remote session row missing for run");
        tx.commit()?;Ok(())
    }

    /// Full combined-stream output text for one `(run, attempt)`, oldest seq
    /// first. Old rows past the tail bound were trimmed at append time; the
    /// exit marker and diff region always live at the end and survive.
    pub fn read_remote_output(&self,run_id:&str,attempt:u32)->Result<String>{
        let mut text=String::new();
        let mut stmt=self.db.prepare("SELECT chunk FROM remote_session_output WHERE run_id=?1 AND attempt=?2 AND stream='combined' ORDER BY seq")?;
        let rows=stmt.query_map(params![run_id,attempt],|r|Ok(r.get::<_,String>(0)))?;
        for row in rows {
            text.push_str(&row??);
        }
        Ok(text)
    }

    /// Record the simple-task diff digest (`detail_json.diff_sha256`) once the
    /// completion gate extracted the diff region. Idempotent: a digest already
    /// present stays untouched.
    pub fn set_remote_diff_digest(&mut self,run_id:&str,sha256:&str,now:u64)->Result<()>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed=tx.execute("UPDATE remote_sessions SET last_contact_at=?1,detail_json=json_set(detail_json,'$.diff_sha256',?2) WHERE run_id=?3 AND json_extract(detail_json,'$.diff_sha256') IS NULL",
            params![now as i64,sha256,run_id])?;
        if changed==0 {
            // Either the digest is already recorded (idempotent replay) or the
            // row is missing — only the former may pass.
            let existing:Option<String>=tx.query_row("SELECT json_extract(detail_json,'$.diff_sha256') FROM remote_sessions WHERE run_id=?1",params![run_id],|r|r.get(0)).optional()?;
            ensure!(existing.is_some(),"remote session row missing for run");
        }
        tx.commit()?;Ok(())
    }

    /// Abandon a remote-session run without a node assignment: the operator
    /// declares the session beyond recovery. Validates the reason, refuses
    /// terminal runs, writes `detail.abandon` and the `run.abandon` audit.
    pub fn abandon_remote_run(&mut self,actor:&Actor,run_id:&str,reason:&str,now:u64)->Result<Run>{
        let reason=reason.trim();
        ensure!(!reason.is_empty() && reason.len()<=512,"abandon reason is required (1..512 chars)");
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut run=read_run(&tx,run_id)?;
        ensure!(is_remote_template(&run.template),"abandon_remote_run requires a remote template");
        ensure!(!is_terminal_status(&run.status),"run is already terminal");
        run.status="abandoned".into();
        run.detail["progress_at"]=json!(now);
        run.detail["abandon"]=json!({"reason":reason,"at":now,"actor":actor});
        save_run(&tx,&run)?;
        // The session row lands on the same terminal status as the run: a row
        // left on `unknown` keeps the sessions page rendering the abandoned
        // session as recoverable (query/reconnect would be refused as already
        // terminal).
        tx.execute("UPDATE remote_sessions SET status='abandoned', last_contact_at=?1 WHERE run_id=?2",params![now as i64,run_id])?;
        Store::audit_tx(&tx,json!({"at":now,"actor":actor,"action":"run.abandon","run_id":run_id,"reason":reason}))?;
        tx.commit()?;Ok(run)
    }

    /// Read persisted remote-session rows (newest contact first).
    pub fn list_remote_sessions(&self,limit:usize)->Result<Vec<RemoteSessionRow>>{
        let mut stmt=self.db.prepare("SELECT run_id,session_id,attempt,epoch,mode,worker_host,worker_port,worker_username,remote_session_id,command_digest,status,last_output_seq,reconnect_count,last_contact_at,detail_json FROM remote_sessions ORDER BY last_contact_at DESC LIMIT ?1")?;
        let rows=stmt.query_map([limit.min(500) as i64],|r|Ok(RemoteSessionRow{
            run_id:r.get(0)?,session_id:r.get(1)?,attempt:r.get::<_,i64>(2)? as u32,epoch:r.get(3)?,
            mode:r.get(4)?,worker_host:r.get(5)?,worker_port:r.get::<_,i64>(6)? as u16,worker_username:r.get(7)?,
            remote_session_id:r.get(8)?,command_digest:r.get(9)?,status:r.get(10)?,
            last_output_seq:r.get::<_,i64>(11)? as u64,reconnect_count:r.get::<_,i64>(12)? as u64,
            last_contact_at:r.get::<_,i64>(13)? as u64,
            detail:serde_json::from_str(&r.get::<_,String>(14)?).map_err(|e|rusqlite::Error::FromSqlConversionFailure(14,rusqlite::types::Type::Text,Box::new(e)))?,
        }))?;
        rows.map(|row|row.map_err(Into::into)).collect()
    }

    /// Persist one ordered output chunk for a remote run. Sequence numbers are
    /// assigned by the store; a chunk identical to the row at
    /// `last_output_seq+1` is treated as a crash-window replay and returns the
    /// existing seq without writing (the watermark had not advanced). Older
    /// rows are trimmed once the tail exceeds `REMOTE_OUTPUT_TAIL_BYTES`, and
    /// `output_truncated` is latched in the session detail.
    pub fn append_remote_output(&mut self,run_id:&str,attempt:u32,stream:&str,chunk:&[u8],now:u64)->Result<u64>{
        ensure!(matches!(stream,"combined"|"diff"),"invalid remote output stream");
        ensure!(chunk.len()<=64*1024,"remote output chunk is oversized");
        let text=String::from_utf8_lossy(chunk).into_owned();
        let digest=hex::encode(Sha256::digest(chunk));
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let last_output_seq:Option<i64>=tx.query_row("SELECT last_output_seq FROM remote_sessions WHERE run_id=?1",[run_id],|r|r.get(0)).optional()?;
        if let Some(next)=last_output_seq.map(|value|value+1) {
            let replayed:Option<i64>=tx.query_row(
                "SELECT seq FROM remote_session_output WHERE run_id=?1 AND attempt=?2 AND seq=?3 AND sha256=?4",
                params![run_id,attempt,next,digest],|r|r.get(0)).optional()?;
            if let Some(seq)=replayed { return Ok(seq as u64); }
        }
        let seq:i64=tx.query_row("SELECT COALESCE(MAX(seq),0)+1 FROM remote_session_output WHERE run_id=?1 AND attempt=?2",params![run_id,attempt],|r|r.get(0))?;
        tx.execute("INSERT OR REPLACE INTO remote_session_output(run_id,attempt,seq,stream,chunk,byte_len,sha256,received_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![run_id,attempt,seq,stream,text,chunk.len() as i64,digest,now as i64])?;
        tx.execute("UPDATE remote_sessions SET last_output_seq=?1,last_contact_at=?2 WHERE run_id=?3",params![seq,now as i64,run_id])?;
        let total:i64=tx.query_row("SELECT COALESCE(sum(byte_len),0) FROM remote_session_output WHERE run_id=?1 AND attempt=?2",params![run_id,attempt],|r|r.get(0))?;
        if total as usize > REMOTE_OUTPUT_TAIL_BYTES {
            // Keep the newest rows whose cumulative size fits the tail bound.
            tx.execute(
                "DELETE FROM remote_session_output WHERE run_id=?1 AND attempt=?2 AND seq NOT IN (
                    SELECT seq FROM (
                        SELECT seq, SUM(byte_len) OVER (ORDER BY seq DESC) AS running
                        FROM remote_session_output WHERE run_id=?1 AND attempt=?2
                    ) WHERE running <= ?3)",
                params![run_id,attempt,REMOTE_OUTPUT_TAIL_BYTES as i64])?;
            tx.execute("UPDATE remote_sessions SET detail_json=json_set(detail_json,'$.output_truncated',json('true')) WHERE run_id=?1",[run_id])?;
        }
        tx.commit()?;Ok(seq as u64)
    }
    pub fn dispatch_project(&mut self,actor:&Actor,work:&super::project_work::ProjectWork,now:u64)->Result<Run>{
        self.dispatch_project_with_skills(actor,work,&[],now)
    }
    /// Queue project work together with the enabled skill instructions. The
    /// skills ride the same signed start payload the worker already reads
    /// (work.json), so no second transport exists and the frame limit still
    /// fails closed before anything is queued.
    pub fn dispatch_project_with_skills(&mut self,actor:&Actor,work:&super::project_work::ProjectWork,skills:&[super::skill_prompt::SkillPromptEntry],now:u64)->Result<Run>{
        self.dispatch_project_pinned(actor,work,skills,now,None)
    }
    /// Queue project work, optionally recording the node it must run on. The pin
    /// only restricts *which* node may take the run; the normal readiness probe
    /// still gates assignment, so a role-bound node that is not ready stays
    /// queued instead of being forced into an unverified dispatch.
    pub fn dispatch_project_pinned(&mut self,actor:&Actor,work:&super::project_work::ProjectWork,skills:&[super::skill_prompt::SkillPromptEntry],now:u64,pinned_node:Option<&str>)->Result<Run>{
        work.validate()?;super::skill_prompt::validate(skills)?;let actor_id=match actor{Actor::Local(s)|Actor::AoSession(s)=>s};ensure!(crate::config::valid_id(actor_id),"invalid trusted actor");
        let mut detail=json!({"created_at":now,"progress_at":now,"project_work":work});
        if !skills.is_empty(){detail["skills"]=json!(skills);}
        if let Some(node)=pinned_node {
            ensure!(self.nodes.iter().any(|n|n.id==node),"pinned node is not configured");
            detail["pinned_node"]=json!(node);
        }
        let run=Run{id:Uuid::new_v4().to_string(),owner:actor.clone(),template:"project-work-v1".into(),status:"queued".into(),attempt:1,epoch:Uuid::new_v4().to_string(),session:None,spawn_intent:false,deadline:now.checked_add(900).context("deadline overflow")?,detail};
        // Check the actual signed JSON frame for every trusted possible route before queue insertion.
        let capable:Vec<_>=self.nodes.iter().filter(|n|n.templates.iter().any(|t|t=="project-work-v1")).collect();ensure!(!capable.is_empty(),"no project-work capable node configured");
        // The pre-check must bound the frame assignment will actually build:
        // assign adds `worker_id` and, for the native worker, a 64-hex
        // `worker_artifact_sha256`. A placeholder of the same shape keeps the
        // estimate on the conservative side instead of leaving a ~110-byte gap
        // in which a run is queued and then can never be framed.
        for node in capable{let mut payload=json!({"template":run.template,"deadline":run.deadline,"worker_id":node.id,"worker_artifact_sha256":"0".repeat(64),"project_work":work});if !skills.is_empty(){payload["skills"]=json!(skills);}let mut m=Envelope{schema:PROTOCOL.into(),message_id:Uuid::new_v4().to_string(),deployment:self.deployment.clone(),from:"A".into(),to:node.id.clone(),run_id:run.id.clone(),attempt:run.attempt,epoch:run.epoch.clone(),kind:"start".into(),sent_at:now,expires_at:now.saturating_add(ENVELOPE_TTL_SECS),payload,mac:String::new()};m.sign(&hex::decode(&node.key_hex)?)?;m.verify(&hex::decode(&node.key_hex)?,&self.deployment,&node.id,now).context("document execution exceeds native signed frame limit; import is retained but no task is queued")?;}
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;tx.execute("INSERT INTO runs(id,body,status,attempt) VALUES(?1,?2,?3,?4)",params![run.id,serde_json::to_string(&run)?,run.status,run.attempt])?;tx.commit()?;Ok(run)
    }
    /// Remove a freshly queued run that could not be assigned. No assignment or
    /// execution evidence exists at this point, so retaining it would create a
    /// queued run that the real-mode service cannot recover or pump.
    pub fn discard_unassigned_queued_run(&mut self,id:&str)->Result<()> {
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted=tx.execute("DELETE FROM runs WHERE id=?1 AND status='queued' AND NOT EXISTS (SELECT 1 FROM assignments WHERE run=?1)",[id])?;
        ensure!(deleted==1,"queued run was assigned or is no longer present");
        tx.commit()?;
        Ok(())
    }
    pub(super) fn action_run(&self, action:&str) -> Result<Option<Run>> {
        let id:Option<String>=self.db.query_row("SELECT id FROM runs WHERE json_extract(body,'$.detail.project_work.action_id')=?1 ORDER BY seq DESC LIMIT 1",[action],|r|r.get(0)).optional()?;
        id.map(|id|self.run(&id)).transpose()
    }

    /// Open only the already selected controller DB. No node keys, SSH, schema
    /// creation, readiness changes or authority to start work. Writes are only
    /// requested by an explicit local abandonment under the controller lock.
    pub(super) fn history(ledger:&super::provision_ledger::ProvisionLedger, write:bool) -> Result<Self> {
        use super::provision::ensure_no_reparse_ancestors;
        let gateway=ledger.gateway_path.as_deref().context("missing historical gateway")?;
        let config=super::ssh_gateway::SshGatewayConfig::load(gateway)?;
        let dir=ledger.output_dir.as_deref().context("missing attempt")?.join("controller-state");
        for suffix in ["","-wal","-shm","-journal"] {
            ensure_no_reparse_ancestors(&dir.join(format!("controller.sqlite{suffix}")))?;
        }
        let path=dir.join("controller.sqlite");
        ensure!(path.is_file(),"historical controller database missing");
        let flags=if write {rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE} else {rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY};
        let db=Connection::open_with_flags(path,flags)?;
        db.pragma_update(None,"trusted_schema",false)?;
        let version:u32=db.pragma_query_value(None,"user_version",|r|r.get(0))?;
        let deployment:String=db.query_row("SELECT value FROM metadata WHERE key='deployment'",[],|r|r.get(0))?;
        let address:String=db.query_row("SELECT address FROM nodes WHERE id=?1",[&config.worker_id],|r|r.get(0))?;
        ensure!((2..=3).contains(&version) && deployment==config.deployment && address==format!("{}:22",config.host),"historical controller identity mismatch");
        Ok(Self{db,deployment,nodes:vec![],readiness_required:true})
    }
    pub(super) fn held_runs(&self) -> Result<Vec<Run>> {
        let mut s=self.db.prepare("SELECT run,attempt,node,address FROM assignments WHERE released=0")?;
        let mut rows=s.query([])?;
        let mut runs=vec![];
        while let Some(row)=rows.next()? {
            let run=self.run(&row.get::<_,String>(0)?)?;
            let node:String=row.get(2)?;
            let address:String=self.db.query_row("SELECT address FROM nodes WHERE id=?1",[&node],|r|r.get(0))?;
            ensure!(run.attempt==row.get::<_,u32>(1)? && run.detail["worker_id"]==node && address==row.get::<_,String>(3)?,"historical assignment mismatch");
            runs.push(run);
        }
        Ok(runs)
    }
    pub fn run(&self,id:&str)->Result<Run>{read_run(&self.db,id)}
    /// Annotate a run's detail with a manager-local observation (e.g. the
    /// materialized artifact directory). Detail-only: status, attempt and
    /// identity are immutable through this path.
    pub fn annotate_run(&mut self,id:&str,key:&str,value:Value)->Result<()>{
        let mut run=self.run(id)?;
        ensure!(!matches!(key,"status"|"attempt"|"epoch"|"identity"),"protected detail key");
        run.detail[key]=value;save_run(&self.db,&run)?;Ok(())
    }
    pub fn owned(&self,actor:&Actor,id:&str)->Result<Run>{owned(&self.db,actor,id)}
    pub fn assign_next(&mut self,now:u64)->Result<Option<Assignment>>{ self.assign_pinned(now,None,"",None) }
    pub fn assign_next_with_worker_artifact(&mut self,now:u64,worker_id:&str,artifact:impl Into<Option<String>>)->Result<Option<Assignment>>{ self.assign_pinned(now,None,worker_id,artifact.into()) }
    pub fn assign_run_with_worker_artifact(&mut self,now:u64,run_id:&str,worker_id:&str,artifact:String)->Result<Option<Assignment>>{ self.assign_pinned(now,Some(run_id),worker_id,Some(artifact)) }
    fn assign_pinned(&mut self,now:u64,run_id:Option<&str>,worker_id:&str,artifact:Option<String>)->Result<Option<Assignment>>{
        if let Some(value)=&artifact { ensure!(!worker_id.is_empty()&&value.len()==64&&value.bytes().all(|b|b.is_ascii_hexdigit()),"invalid pinned worker artifact SHA256"); }
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id:Option<String>=tx.query_row("SELECT id FROM runs WHERE status='queued' AND (?1 IS NULL OR id=?1) ORDER BY seq LIMIT 1",[run_id],|r|r.get(0)).optional()?;
        let Some(id)=id else{return Ok(None)};
        let mut run=read_run(&tx,&id)?;
        let prior:Option<String>=tx.query_row("SELECT node FROM assignments WHERE run=?1 ORDER BY attempt DESC LIMIT 1",[&id],|r|r.get(0)).optional()?;
        // A role-bound run may only be taken by its pinned node. The readiness
        // probe still applies, so an unready pin keeps the run queued.
        let pinned_run_node:Option<String>=run.detail.get("pinned_node").and_then(|value|value.as_str()).map(str::to_owned);
        let mut choices=Vec::new();
        for n in &self.nodes {
            let ready:Option<String>=tx.query_row("SELECT value FROM metadata WHERE key=?1",[format!("probe:{}",n.id)],|row|row.get(0)).optional()?;
            let verified=match ready.and_then(|raw|serde_json::from_str::<Value>(&raw).ok()) {Some(value)=>value["ready"]==true&&value["expires_at"].as_u64().is_some_and(|expires|now<expires),None=>n.healthy};
            let direct_pinned=artifact.is_some()&&n.id==worker_id&&matches!(run.template.as_str(),"sum-v1"|"project-work-v1");
            if !n.admitted||(!direct_pinned&&(!n.healthy||(self.readiness_required&&!verified)))||n.draining||!n.templates.contains(&run.template)||prior.as_ref().is_some_and(|p|p!=&n.id)||(!worker_id.is_empty()&&n.id!=worker_id)||pinned_run_node.as_ref().is_some_and(|pin|pin!=&n.id){continue;}
            let used:i64=tx.query_row("SELECT count(*) FROM assignments WHERE node=?1 AND released=0",[&n.id],|r|r.get(0))?;
            if used<i64::from(n.slots){choices.push((n,used));}
        }
        choices.sort_by(|(a,ua),(b,ub)|{((*ua as u128)*u128::from(b.slots)).cmp(&((*ub as u128)*u128::from(a.slots))).then_with(||a.id.cmp(&b.id))});
        let Some((node,_))=choices.first() else{return Ok(None)};
        tx.execute("INSERT INTO assignments(run,attempt,node,address,released) VALUES(?1,?2,?3,?4,0)",params![run.id,run.attempt,node.id,node.address])?;
        run.status="accepted".into();run.detail["assigned_at"]=json!(now);run.detail["worker_id"]=json!(node.id);
        if let Some(value)=artifact {run.detail["worker_artifact_sha256"]=json!(value);}
        save_run(&tx,&run)?;
        let mut payload=json!({"template":run.template,"deadline":run.deadline,"worker_id":node.id});
        if let Some(value)=run.detail.get("worker_artifact_sha256"){payload["worker_artifact_sha256"]=value.clone();}
        if let Some(work)=run.detail.get("project_work"){payload["project_work"]=work.clone();}
        // Skill instructions were bound at dispatch time; the frame is built
        // here, so they must travel now or not at all.
        if let Some(skills)=run.detail.get("skills"){payload["skills"]=skills.clone();}
        enqueue(&tx,&self.deployment,node,&run,"start",payload,now)?;
        let a=read_assignment(&tx,&run.id,run.attempt)?;tx.commit()?;Ok(a)
    }
    pub fn assignment(&self,id:&str,attempt:u32)->Result<Option<Assignment>>{read_assignment(&self.db,id,attempt)}
    pub fn outbox_count(&self)->Result<u64>{let count:i64=self.db.query_row("SELECT count(*) FROM outbox WHERE sent=0",[],|r|r.get(0))?;Ok(u64::try_from(count)?)}
    pub fn claim(&mut self,id:&str,attempt:u32,epoch:&str)->Result<bool>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;let mut r=read_run(&tx,id)?;
        if r.attempt!=attempt||r.epoch!=epoch||r.spawn_intent||r.session.is_some()||!matches!(r.status.as_str(),"accepted"|"running"){return Ok(false)}
        r.spawn_intent=true;save_run(&tx,&r)?;tx.commit()?;Ok(true)
    }
    pub fn bind(&mut self,id:&str,attempt:u32,epoch:&str,session:&str)->Result<()>{
        ensure!(crate::config::valid_id(session),"invalid session");
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;let mut r=read_run(&tx,id)?;
        ensure!(r.attempt==attempt&&r.epoch==epoch&&r.spawn_intent&&r.session.as_ref().is_none_or(|s|s==session),"create response does not match claimed execution");
        r.session=Some(session.into());if matches!(r.status.as_str(),"accepted"|"running"){r.status="running".into();}save_run(&tx,&r)?;tx.commit()?;Ok(())
    }
    /// Authenticate a gateway request against the exact persisted signed start.
    pub fn validate_gateway_start(&self, message:&Envelope, now:u64)->Result<()> {
        let assignment=read_assignment(&self.db,&message.run_id,message.attempt)?.context("gateway assignment missing")?;
        let node=self.nodes.iter().find(|node|node.id==assignment.node_id&&node.address==assignment.address).context("gateway pinned node missing")?;
        message.verify(&hex::decode(&node.key_hex)?,&self.deployment,&node.id,now)?;
        ensure!(message.from=="A"&&message.kind=="start","gateway requires signed start");
        let persisted:String=self.db.query_row("SELECT body FROM outbox WHERE id=?1",[&message.message_id],|row|row.get(0))?;
        ensure!(serde_json::from_str::<Envelope>(&persisted)?==*message,"gateway start differs from durable outbox");
        Ok(())
    }
    /// Local transport uncertainty is never process-exit authority.
    pub fn mark_gateway_unknown(&mut self, expected:&ExecutionIdentity, reason:&str, now:u64)->Result<()> {
        ensure!(expected.deployment==self.deployment,"gateway uncertainty deployment mismatch");
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut run=read_run(&tx,&expected.run_id)?;
        ensure!(run.execution_identity(&self.deployment)?==*expected,"gateway uncertainty identity mismatch");
        if owner_evidence_row(&tx,&run.id,run.attempt)?.is_none() {
            run.status="unknown".into();
            run.detail["reason"]=json!(reason.chars().take(2048).collect::<String>());
            run.detail["transport_unknown_at"]=json!(now);
            save_run(&tx,&run)?;
        }
        tx.commit()?;Ok(())
    }
    pub fn cancel(&mut self,actor:&Actor,id:&str)->Result<Run>{
        let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
        self.cancel_at(actor,id,now)
    }
    pub fn cancel_at(&mut self,actor:&Actor,id:&str,now:u64)->Result<Run>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;let mut r=owned(&tx,actor,id)?;
        // `abandoned` is a terminal this design introduces: a cancel on it must
        // change nothing, not even enqueue a cancel frame.
        if matches!(r.status.as_str(),"cancelled"|"failed"|"done"|"cancel_pending"|"abandoned"){return Ok(r)}
        r.detail["cancel_requested"]=json!(true);
        if read_assignment(&tx,id,r.attempt)?.is_none()&&!r.spawn_intent&&r.session.is_none(){r.status="cancelled".into();r.detail["retry_safe"]=json!(true);r.detail["not_started"]=json!(true);}
        else {
            r.status="cancel_pending".into();
            if let Some(a)=read_assignment(&tx,id,r.attempt)?{let node=self.nodes.iter().find(|n|n.id==a.node_id).context("pinned node unavailable")?;
                enqueue(&tx,&self.deployment,node,&r,"cancel",json!({}),now)?;}
        }
        save_run(&tx,&r)?;tx.commit()?;Ok(r)
    }
    pub fn release(&mut self, proof: &ExitProof) -> Result<bool> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let released = release_tx(&tx, &self.deployment, proof)?;
        tx.commit()?;
        Ok(released)
    }
    /// User-initiated stop for a run whose transport was just torn down.
    ///
    /// This is deliberately not an exit proof: it stops the Manager exchange,
    /// releases the slot, and records that the worker state is unproven. It is
    /// only reachable from the live dispatch path (the transport polled the
    /// cancel flag), never as an automatic replay of an UNKNOWN run.
    pub fn user_cancel(&mut self,actor:&Actor,id:&str,reason:&str,now:u64)->Result<Run>{
        let reason=reason.trim();
        ensure!(!reason.is_empty()&&reason.len()<=512,"invalid cancel reason");
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut run=owned(&tx,actor,id)?;
        ensure!(!matches!(run.status.as_str(),"done"|"failed"|"cancelled"|"abandoned"),"execution is already terminal");
        if let Some(assignment)=read_assignment(&tx,id,run.attempt)? {
            if !assignment.released {
                tx.execute("UPDATE assignments SET released=1 WHERE run=?1 AND attempt=?2 AND released=0",params![run.id,run.attempt])?;
            }
        }
        let previous_status=run.status.clone();
        run.status="cancelled".into();
        run.detail["cancel"]=json!({"reason":reason,"actor":actor,"at":now,
            "transport_stopped":true,"worker_state_unproven":true,"previous_status":previous_status});
        save_run(&tx,&run)?;
        Store::audit_tx(&tx,json!({"at":now,"actor":actor,"action":"run.user_cancel",
            "run_id":run.id,"attempt":run.attempt,"epoch":run.epoch,"reason":reason,
            "previous_status":previous_status}))?;
        tx.commit()?;Ok(run)
    }
    pub fn retry(&mut self,actor:&Actor,id:&str,attempt:u32)->Result<Run>{
        let tx=self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;let mut r=owned(&tx,actor,id)?;
        ensure!(r.attempt==attempt&&matches!(r.status.as_str(),"failed"|"cancelled")&&r.detail.get("retry_safe")==Some(&json!(true)),"execution is not safely retryable");
        if let Some(a)=read_assignment(&tx,id,attempt)?{ensure!(a.released,"previous assignment still reserved");}
        tx.execute("INSERT INTO attempts VALUES(?1,?2,?3)",params![id,attempt,serde_json::to_string(&r)?])?;
        let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
        // Preserve only the inputs a project run needs to be re-executed;
        // previous reports/artifacts/owner evidence must never leak into the
        // new attempt. UNKNOWN stays non-retryable via `retry_safe`.
        let mut detail=json!({"created_at":now,"progress_at":now,
            "retry_of":{"run_id":id,"attempt":attempt}});
        for key in ["project_work","pinned_node","skills"] {
            if let Some(value)=r.detail.get(key){ detail[key]=value.clone(); }
        }
        r.attempt=r.attempt.checked_add(1).context("attempt overflow")?;r.epoch=Uuid::new_v4().to_string();r.status="queued".into();r.session=None;r.spawn_intent=false;
        r.deadline=now+900;r.detail=detail;save_run(&tx,&r)?;tx.commit()?;Ok(r)
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use crate::config::NodeSpec;

    fn nodes() -> Vec<NodeSpec> {
        vec![NodeSpec {
            id: "B".into(),
            address: "owned-B/runner".into(),
            key_hex: "07".repeat(32),
            slots: 1,
            admitted: true,
            healthy: true,
            draining: false,
            templates: vec!["sum-native-v1".into()],
        }]
    }

    fn audit_count(db: &Connection) -> i64 {
        db.query_row("SELECT count(*) FROM audit", [], |r| r.get(0)).unwrap()
    }

    /// The audit row is bound to the caller's transaction: a rollback removes it,
    /// a commit keeps it. Rejected actions depend on both halves.
    #[test]
    fn audit_tx_commits_and_rolls_back_with_the_caller() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c.sqlite"), "audit-fixture", &nodes()).unwrap();
        assert_eq!(audit_count(&store.db), 0);

        let tx = store.db.unchecked_transaction().unwrap();
        Store::audit_tx(&tx, json!({"action": "reattach.takeover", "generation": 1})).unwrap();
        tx.rollback().unwrap();
        assert_eq!(audit_count(&store.db), 0, "a rolled-back audit row leaves nothing");

        let tx = store.db.unchecked_transaction().unwrap();
        Store::audit_tx(&tx, json!({"action": "run.abandon", "run_id": "r"})).unwrap();
        tx.commit().unwrap();
        assert_eq!(audit_count(&store.db), 1);
        let body: String = store.db.query_row("SELECT body FROM audit", [], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["action"], "run.abandon");
    }
}
