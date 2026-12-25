//! Typed, bounded, nonblocking GUI bridge; domain truth stays in the worker's core.
use std::{fmt,path::PathBuf,sync::Arc};
use crate::config::{Mode,Actor};
use super::store::Run;
pub use super::projects::{ProjectSnapshot,DocumentSnapshot,TaskSnapshot,ProjectActionSnapshot};

/// User-facing real-mode provisioning input. Secret fields are kept as bytes so
/// the service can clear them when the command is dropped.
#[derive(Clone)]
pub struct ProvisionRequest {
    pub host: String,
    pub root_user: String,
    pub root_password: Vec<u8>,
    pub model_base_url: String,
    pub model_token: Vec<u8>,
    pub model: String,
}
impl fmt::Debug for ProvisionRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("ProvisionRequest")
            .field("host", &self.host)
            .field("root_user", &self.root_user)
            .field("root_password_len", &self.root_password.len())
            .field("model_base_url", &self.model_base_url)
            .field("model_token_len", &self.model_token.len())
            .field("model", &self.model)
            .finish()
    }
}
impl Drop for ProvisionRequest {
    fn drop(&mut self) {
        self.root_password.fill(0);
        self.model_token.fill(0);
    }
}

pub fn validate_provision_input(request: &ProvisionRequest) -> anyhow::Result<()> {
    use std::net::IpAddr;
    let host = request.host.trim();
    anyhow::ensure!(!host.is_empty() && host.len() <= 255, "host is required and must be at most 255 bytes");
    let address: IpAddr = host.parse().map_err(|_| anyhow::anyhow!("host must be a valid IP address"))?;
    anyhow::ensure!(address.is_ipv4(), "host must be an IPv4 address");
    let root_user = request.root_user.trim();
    anyhow::ensure!(!root_user.is_empty() && root_user.len() <= 128, "root_user is required");
    anyhow::ensure!(root_user.chars().all(|c| !c.is_control() && !c.is_whitespace()), "root_user contains invalid whitespace or control characters");
    anyhow::ensure!(!request.root_password.is_empty() && request.root_password.len() <= 16 * 1024, "root_password is required and must be at most 16 KiB");
    let endpoint = request.model_base_url.trim();
    anyhow::ensure!(endpoint.starts_with("https://"), "model_base_url must use HTTPS");
    let authority = &endpoint["https://".len()..];
    anyhow::ensure!(!authority.is_empty() && !authority.contains(['/', '?', '#', '@']), "model_base_url must be a bare HTTPS origin without path, query, fragment, or userinfo");
    anyhow::ensure!(authority.chars().all(|c| !c.is_control() && !c.is_whitespace()), "model_base_url contains invalid whitespace or control characters");
    let host_part = authority.split(':').next().unwrap_or_default();
    anyhow::ensure!(!host_part.is_empty(), "model_base_url host is required");
    anyhow::ensure!(!request.model_token.is_empty() && request.model_token.len() <= 16 * 1024, "model_token is required and must be at most 16 KiB");
    anyhow::ensure!(!request.model.trim().is_empty() && request.model.len() <= 128, "model is required and must be at most 128 bytes");
    Ok(())
}

/// Windows resource pressure is a test-environment notice, not a remote
/// Worker readiness failure. Linux readiness/cgroup/OOM evidence owns that gate.
pub fn classify_windows_resource_notice(_reason: &str) -> &'static str {
    "TEST_ENV_RESOURCE_LIMIT"
}

/// Turn a raw owner/model failure into one actionable next step. Keep the raw
/// cause visible; this only adds guidance for the cases we have evidence for.
pub fn unknown_next_step(cause: &str) -> Option<&'static str> {
    let lower = cause.to_ascii_lowercase();
    if lower.contains("model_http") && (lower.contains("first byte") || lower.contains("no response byte")) {
        Some("模型网关在首字节超时内没有任何 HTTP 响应：检查 Worker 到网关的 L7/ACL（TLS 可通但 HTTP 被丢弃）")
    } else {
        // A stream failure follows an accepted HTTP 200, so the gateway has
        // already let the request past the network, the ACL and the credential.
        classify_stream_failure(&lower).map(stream_failure_hint)
    }
}

/// One next step per [`StreamFailure`]. Every step names controls the project
/// page really has: “放弃任务并释放名额”, then “重新准备 Worker”.
fn stream_failure_hint(failure: StreamFailure) -> &'static str {
    match failure {
        StreamFailure::Idle { output_started: false } => "模型连接已建立（HTTP 200），但网关在空闲上限内没有送来任何输出：多为网关上游排队、限流或该模型不可用，不是 ACL 问题；可点“放弃任务并释放名额”，重新准备 Worker 后再提交，反复出现请更换模型或网关",
        StreamFailure::Idle { output_started: true } => "模型已开始输出，但中途停止，在空闲上限内没有新内容：多为网关上游断流；可点“放弃任务并释放名额”，重新准备 Worker 后再提交，反复出现请更换模型或网关",
        StreamFailure::NoOutput => "模型连接已建立（HTTP 200），但直到超时都没有输出任何内容：多为网关上游排队、限流或该模型不可用，不是 ACL 问题；可点“放弃任务并释放名额”，重新准备 Worker 后再提交，反复出现请更换模型或网关",
        StreamFailure::ReasoningOnly => "模型连接已建立（HTTP 200），到超时为止只收到推理内容，正文一个字都没开始写：这次输入对所选模型可能太重；可点“放弃任务并释放名额”并重新准备 Worker，提交前请缩小设计文档或换推理更快的模型",
        StreamFailure::Stalled => "模型连接已建立（HTTP 200）并已写出部分正文，但最后 60 秒以上没有新内容直到超时：可能中途停止；可点“放弃任务并释放名额”，重新准备 Worker 后再提交，反复出现请更换模型或网关",
        StreamFailure::OverBudget => "模型连接已建立（HTTP 200），到超时前不久还在输出，但这次生成超出了超时预算、正文多半没写完：原样重试很可能再次超时；请先拆小设计文档或缩小任务范围，再点“放弃任务并释放名额”并重新准备 Worker 后提交",
        StreamFailure::FinishedWithoutDone => "模型已发出结束标记，但网关没有正常收尾（未收到结束帧）：多为网关兼容问题；可点“放弃任务并释放名额”，重新准备 Worker 后再提交，并把原因反馈给网关方",
        StreamFailure::Unrecorded => "模型连接已建立（HTTP 200），但响应流没能在超时预算内读完；这次运行没有记录输出进度，无法判断是模型没有输出、中途停止还是没有写完；可点“放弃任务并释放名额”，重新准备 Worker 后再提交",
        StreamFailure::Malformed => "模型连接已建立（HTTP 200），但响应流没有正常结束，具体原因见上（finish_reason=length 表示达到模型单次输出上限）；可点“放弃任务并释放名额”，重新准备 Worker 后再提交",
    }
}

/// Why a `model_stream` failure ended the stream, as far as its reason can
/// tell. The Worker reaches the decoder only after the gateway answered
/// HTTP 200 (`owner_project_child.rs`), so the first-byte/ACL direction never
/// applies here. On 2026-12-14 four runs shared one reason, "operation timed
/// out", and the guidance sent the user to look at the network.
#[derive(Debug, PartialEq, Eq)]
pub enum StreamFailure {
    /// The body went silent past the idle bound. `output_started` separates a
    /// gateway that never delivered a delta from one that stopped midway.
    Idle { output_started: bool },
    /// The budget ran out before the first delta.
    NoOutput,
    /// The budget ran out while only reasoning had arrived.
    ReasoningOnly,
    /// Output had started, then nothing new for the last minute of the budget.
    Stalled,
    /// Output was still arriving shortly before the budget ran out.
    OverBudget,
    /// The stop frame arrived but the stream never closed with `[DONE]`.
    FinishedWithoutDone,
    /// A budget timeout whose reason carries no stream progress: the Worker
    /// predates the decoder's progress note.
    Unrecorded,
    /// Anything else: a bad frame, another `finish_reason`, a bound, an early close.
    Malformed,
}

/// No delta for at least this long right before the budget ran out. The bar
/// is a judgement, not a measurement of this gateway. The one slow start the
/// repo records (`live_output.rs`, run b242a25d) is not silence: a reasoning
/// model's frames kept arriving for 58 s with no content extracted yet. Such
/// a run keeps this timer fresh and is read from its counters
/// (`ReasoningOnly`); only a stream that stops delivering is a stall.
const STALLED_AFTER_MS: u64 = 60_000;

/// Classify a run reason that carries `code=model_stream`; `None` for any
/// other failure. The counters come from the note `model_stream` appends to
/// every failure (`（stream progress: deltas=… content_bytes=… ）`).
pub fn classify_stream_failure(cause: &str) -> Option<StreamFailure> {
    let lower = cause.to_ascii_lowercase();
    if !lower.contains("model_stream") {
        return None;
    }
    let note = lower.split_once("（stream progress: ").map(|(_, rest)| rest.split('）').next().unwrap_or("").to_owned());
    let field = |key: &str| note.as_deref().and_then(|note| note.split_whitespace().find_map(|pair| pair.strip_prefix(key)?.strip_prefix('=').map(str::trim)));
    let number = |key: &str| field(key).and_then(|value| value.parse::<u64>().ok());
    let deltas = number("deltas");
    let content_bytes = number("content_bytes");
    let delta_idle_ms = number("delta_idle_ms");
    let stop_seen = field("stop_seen") == Some("true");
    if lower.contains("model stream idle timeout") {
        return Some(StreamFailure::Idle { output_started: deltas.is_some_and(|deltas| deltas > 0) });
    }
    let timed_out = lower.contains("timed out") || lower.contains("total deadline");
    // Only a seen stop frame makes an unclosed stream a finished answer; a
    // close before it cut the answer short.
    if stop_seen && (lower.contains("ended before done") || timed_out) {
        return Some(StreamFailure::FinishedWithoutDone);
    }
    if !timed_out {
        return Some(StreamFailure::Malformed);
    }
    Some(match deltas {
        None => StreamFailure::Unrecorded,
        Some(0) => StreamFailure::NoOutput,
        Some(_) if content_bytes == Some(0) => StreamFailure::ReasoningOnly,
        Some(_) if delta_idle_ms.is_some_and(|ms| ms >= STALLED_AFTER_MS) => StreamFailure::Stalled,
        Some(_) => StreamFailure::OverBudget,
    })
}

pub struct ServiceOptions {pub mode:Mode,pub state_dir:PathBuf,pub worker_exe:PathBuf,pub gateway_key:Option<Vec<u8>>,pub gateway_model_token:Option<Vec<u8>>,pub remote_sessions:Option<Arc<super::remote_sessions::RemoteSessions>>}
impl fmt::Debug for ServiceOptions {
 fn fmt(&self, formatter:&mut fmt::Formatter<'_>)->fmt::Result {
  formatter.debug_struct("ServiceOptions")
   .field("mode",&self.mode)
   .field("state_dir",&self.state_dir)
   .field("worker_exe",&self.worker_exe)
   .field("gateway_key",&self.gateway_key.as_ref().map(|_| "[REDACTED]"))
   .field("gateway_model_token",&self.gateway_model_token.as_ref().map(|_| "[REDACTED]"))
   .field("remote_sessions",&self.remote_sessions.as_ref().map(|_| "[PRESENT]"))
   .finish()
 }
}
impl Drop for ServiceOptions { fn drop(&mut self) { if let Some(key)=self.gateway_key.as_mut() { key.fill(0); } if let Some(token)=self.gateway_model_token.as_mut() { token.fill(0); } } }
#[derive(Clone, Debug)]
pub enum UiCommand {
 GatewayConfigure{config_path:PathBuf},GatewayDispatch{worker_id:String},GatewayDispatchProject{worker_id:String,doc_path:PathBuf},ProjectWorkSubmit{project_id:String},
 ProvisionWorker{request:ProvisionRequest},
 StartLocal,Dispatch{template:String},Status{run_id:String},Approvals{run_id:String},
 Decide{run_id:String,attempt:u32,session:String,request_id:String,generation:u64,scope_hash:String,decision_id:String},
 Report{run_id:String},Retry{run_id:String,attempt:u32},Cancel{run_id:String},
 // Run reattach (T5). `RunQuery` is read-only and never writes `runs`; it backs
 // the GUI's "query worker" and the takeover preview. `RunTakeover`/`RunAbandon`
 // are the two explicit human actions; both carry the `query_message_id` that
 // makes takeover idempotent, and `RunAbandon` carries the human's reason.
 RunQuery{run_id:String},RunTakeover{run_id:String,query_message_id:String},RunAbandon{run_id:String,reason:String,force:bool,query_message_id:Option<String>},
 ProjectCreate{name:String},ProjectImport{project_id:String,path:PathBuf},ProjectConfirm{project_id:String,version:u32,sha256:String},ProjectPlanSet{project_id:String,paths:Vec<String>},ProjectSplit{project_id:String},TaskReview{project_id:String,task_id:String,approve:bool,reason:String},TaskRedo{project_id:String,task_id:String},ProjectStart{project_id:String},ProjectTest{project_id:String},ProjectRepair{project_id:String,reason:String},ProjectAccept{project_id:String},ProjectRefresh{project_id:String},ProjectDelete{project_id:String,force:bool},ProjectConfigure{config_path:PathBuf},
 // Manager-local only: skill input is an upload-only HTTP surface and these
 // never cross the daemon bridge (see `api::contract::encode_command`).
 SkillsList,SkillDetail{id:String},SkillImport{path:PathBuf},SkillDelete{id:String},ProjectSkills{project_id:String},ProjectSkillsBind{project_id:String,skills:Vec<(String,bool)>},
 // Manager-local only (P2): manual remote-session operations. They talk to the
 // in-process PTY runtime and the local ledger; the HTTP command channel
 // refuses to encode them, exactly like the skill commands above.
 RemoteSessionQuery{run_id:String},RemoteSessionReconnect{run_id:String},RemoteSessionAbandon{run_id:String,reason:String},
}
/// True for the manager-local skill commands. They read a local ZIP path or
/// the local project store, so they must not be reachable from the HTTP
/// command channel.
pub fn is_skill_command(command:&UiCommand)->bool{matches!(command,UiCommand::SkillsList|UiCommand::SkillDetail{..}|UiCommand::SkillImport{..}|UiCommand::SkillDelete{..}|UiCommand::ProjectSkills{..}|UiCommand::ProjectSkillsBind{..})}
/// True for the manager-local remote-session commands (query / reconnect /
/// abandon). Deliberately not part of `is_skill_command`: the HTTP client's
/// skill router would `unreachable!()` on them — the two predicates route to
/// different handlers and stay separate.
pub fn is_remote_session_command(command:&UiCommand)->bool{matches!(command,UiCommand::RemoteSessionQuery{..}|UiCommand::RemoteSessionReconnect{..}|UiCommand::RemoteSessionAbandon{..})}
/// Why a submit produced no request id. `Busy` = known non-acceptance (queue
/// full / refused by policy / malformed): safe to retry later, the backend is
/// fine. `Stopped` = the backend really is shutting down. `AcceptanceUnknown` =
/// the daemon could not confirm whether the command was accepted; it MUST NOT
/// be retried automatically, because it may already be running (used by the M2
/// HTTP client when the daemon answers `acceptance_unknown`).
#[derive(Clone, Debug, PartialEq, Eq)] pub enum SubmitError{Busy,Stopped,AcceptanceUnknown}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)] pub struct ServiceError{pub code:String,pub message:String,pub next_step:String}
#[derive(Clone, Debug)] pub struct CommandResult{pub request_id:u64,pub result:Result<serde_json::Value,ServiceError>}
/// Process-local display metadata; never serialized or admitted to Store.
#[derive(Clone, Debug)]
pub struct LiveOutputEvent {
 pub request_id:u64, pub project_id:String, pub output:super::live_output::LiveOutput,
 pub received_at:std::time::Instant, pub received_bytes:usize, pub truncated:bool,
}
/// One current request, at most one pending event per kind. Draining does not reset budgets.
#[derive(Default)]
struct LiveMailbox {events:Vec<LiveOutputEvent>,text_bytes:usize,received_bytes:usize,truncated:bool}
impl LiveMailbox {
 fn push(&mut self,mut event:LiveOutputEvent) {
  use super::live_output::{LiveOutput,MAX_TEXT_BYTES};
  if let LiveOutput::Delta(text)=&mut event.output {
   if text.is_empty(){return;}
   self.received_bytes=self.received_bytes.saturating_add(text.len());
   let mut keep=if self.truncated {0} else {text.len().min(MAX_TEXT_BYTES-self.text_bytes)};
   while !text.is_char_boundary(keep){keep-=1;}
   self.truncated|=keep<text.len();
   text.truncate(keep);
   self.text_bytes+=keep;
  }
  event.received_bytes=self.received_bytes;
  event.truncated=self.truncated;
  // Stage markers are a timeline, not a coalescible state: keep every one so
  // the UI can show where a run stopped. Heartbeats are bounded by the same
  // cap and are filtered for display.
  if matches!(event.output, LiveOutput::Stage(_)) {
   self.events.push(event);
   const MAX_STAGE_EVENTS: usize = 512;
   let stages = self.events.iter().filter(|item|matches!(item.output, LiveOutput::Stage(_))).count();
   if stages > MAX_STAGE_EVENTS {
    if let Some(index)=self.events.iter().position(|item|matches!(item.output, LiveOutput::Stage(_))) {
     self.events.remove(index);
    }
   }
   return;
  }
  if let Some(previous)=self.events.iter_mut().find(|previous|previous.request_id==event.request_id&&previous.project_id==event.project_id&&std::mem::discriminant(&previous.output)==std::mem::discriminant(&event.output)) {
   if let (LiveOutput::Delta(old),LiveOutput::Delta(text))=(&mut previous.output,&event.output){old.push_str(text);}
   else {previous.output=event.output;}
   previous.received_at=event.received_at;
   previous.received_bytes=event.received_bytes;
   previous.truncated=event.truncated;
  } else {self.events.push(event);}
 }
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)] #[serde(rename_all = "snake_case")] pub enum Readiness{NotStarted,Starting,Ready,NotReady,Stopped}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct DependencyView{pub id:String,pub state:String,pub detail:String,pub source:String,pub observed_at:u64}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct RunView{pub run:Run,pub read_only:bool,pub can_status:bool,pub can_approvals:bool,pub can_decide:bool,pub can_report:bool,pub can_retry:bool,pub can_cancel:bool,
 /// Run reattach: a query is allowed whenever the run is not terminal and was
 /// dispatched; takeover/abandon are the two explicit human actions that a query
 /// makes available. Both are false until a query has been made, so a client
 /// cannot act without first reading the worker's own ledger.
 #[serde(default)] pub can_query:bool,
 #[serde(default)] pub can_takeover:bool,
 #[serde(default)] pub can_abandon:bool,
 pub disabled_reason:Option<String>}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct NodeView{pub id:String,pub address:String,pub used:u32,pub slots:u32,pub admitted:bool,pub healthy:bool,pub draining:bool,pub source:String,pub observed_at:u64}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)] pub enum DecisionKind{AllowOnce,RejectOnce}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct OfferedDecision{pub id:String,pub kind:DecisionKind,pub label:String}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct ApprovalView{pub run_id:String,pub attempt:u32,pub session:String,pub request_id:String,pub generation:u64,pub scope_hash:String,pub expires_at:u64,pub offered:Vec<OfferedDecision>,pub summary:String,pub simulated:bool,pub can_decide:bool}
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct GatewayView { pub worker_id:String,pub host:String,pub remote_verified:bool,pub preflight_passed:bool,pub credentials_available:bool,pub used_slots:u32,pub artifact_sha256:String }
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct AppSnapshot{pub mode:Mode,pub role:String,pub readiness:Readiness,pub actor:Option<Actor>,pub observed_at:u64,pub running:bool,pub dependencies:Vec<DependencyView>,pub runs:Vec<RunView>,pub nodes:Vec<NodeView>,pub approvals:Vec<ApprovalView>,pub errors:Vec<ServiceError>,pub unfinished:usize,pub projects:Vec<ProjectSnapshot>,#[serde(default)] pub gateways:Vec<GatewayView>,pub provision_ledger:Option<ProvisionLedger>,#[serde(default)] pub remote_sessions:Vec<super::remote_ledger::RemoteSessionView>,#[serde(default)] pub queued_projects:Vec<String>}
/// Snapshot/SSE boundary. Skill instruction bodies are needed only to build
/// the worker's signed frame, which the store reads directly; what leaves this
/// process is the identity of each injected skill, never the private text of
/// the bundle. The store row keeps the full entry so assignment can still
/// frame it.
fn redacted_run(mut run: Run) -> Run {
 if let Some(value)=run.detail.get_mut("skills") {
  if let Some(entries)=value.as_array() {
   *value=Value::Array(entries.iter().filter_map(|entry|Some(json!({"name":entry.get("name")?.clone(),"sha256":entry.get("sha256")?.clone()}))).collect());
  }
 }
 run
}
use std::{sync::{Condvar,Mutex,atomic::{AtomicBool,AtomicUsize,Ordering},mpsc::{self,SyncSender,Receiver,TrySendError}},time::{Duration,SystemTime,UNIX_EPOCH},io::{Read,Write},path::Path};
use anyhow::{Result,Context,ensure};
use serde_json::{Value,json};
use crate::{config::{Config,NodeSpec,ServiceLock,valid_id},adapters::local::{LocalAo,pump_local}};
use super::{controller::ControlService,provision_ledger::{LedgerState, ProgressFact, ProvisionLedger, ProvisionLedgerFacts, RemoteFileFact},runner::Runner,session_credentials::SessionCredentials,store::Store};
#[cfg(test)]
mod activity_mailbox_tests {
 use super::*;
 use super::super::live_output::{LiveOutput, StageEvent, MAX_TEXT_BYTES};
 fn event(output:LiveOutput)->LiveOutputEvent { LiveOutputEvent{request_id:1,project_id:"p".into(),output,received_at:std::time::Instant::now(),received_bytes:0,truncated:false} }
 #[test]
 fn stage_events_form_a_timeline_instead_of_a_single_state() {
  let mut mailbox=LiveMailbox::default();
  for stage in ["binding_loaded","model_connecting","model_first_byte"] {
   mailbox.push(event(LiveOutput::Stage(StageEvent{stage:stage.into(),elapsed_ms:0,detail:String::new()})));
  }
  let stages:Vec<&str>=mailbox.events.iter().filter_map(|event|match &event.output {LiveOutput::Stage(stage)=>Some(stage.stage.as_str()),_=>None}).collect();
  assert_eq!(stages,["binding_loaded","model_connecting","model_first_byte"]);
 }
 #[test]
 fn activity_mailbox_preserves_utf8_prefix_when_limit_crosses_delta() {
  let mut mailbox=LiveMailbox::default();
  mailbox.push(event(LiveOutput::Delta("a".repeat(MAX_TEXT_BYTES-2))));
  mailbox.push(event(LiveOutput::Delta("中tail".into())));
  mailbox.push(event(LiveOutput::Delta("z".into())));
  let text:String=mailbox.events.iter().filter_map(|e|match &e.output {LiveOutput::Delta(s)=>Some(s.as_str()),_=>None}).collect();
  assert_eq!(text.len(),MAX_TEXT_BYTES-2,"overflow must retain a prefix, not append a later suffix");
  assert!(!text.ends_with('z'));
 }
 #[test]
 fn activity_mailbox_exact_limit_and_drains_preserve_cumulative_metadata() {
  let mut mailbox=LiveMailbox::default();
  mailbox.push(event(LiveOutput::Delta("x".repeat(MAX_TEXT_BYTES))));
  let first=std::mem::take(&mut mailbox.events);
  assert_eq!(first[0].received_bytes,1_048_576);
  assert!(!first[0].truncated);
  mailbox.push(event(LiveOutput::Delta("中".into())));
  assert_eq!(mailbox.events[0].output,LiveOutput::Delta(String::new()));
  assert_eq!(mailbox.events[0].received_bytes,1_048_579);
  assert!(mailbox.events[0].truncated);
  mailbox.push(event(LiveOutput::ModelFinished));
  assert!(mailbox.events.iter().all(|e|e.received_bytes==1_048_579&&e.truncated));
 }
 #[test]
 fn activity_mailbox_partial_unicode_fits_then_preserves_controls_and_latest_receive_time() {
  let mut mailbox=LiveMailbox::default();
  let t=std::time::Instant::now();
  mailbox.push(event(LiveOutput::Delta("x".repeat(MAX_TEXT_BYTES-4))));
  let mut unicode=event(LiveOutput::Delta("中ab".into())); unicode.received_at=t+Duration::from_secs(2); mailbox.push(unicode);
  for _ in 0..100 {
   mailbox.push(event(LiveOutput::Connected));
   mailbox.push(event(LiveOutput::ModelFinished));
   mailbox.push(event(LiveOutput::Error("older error".into())));
   let mut tail=event(LiveOutput::Delta("discarded".into())); tail.received_at=t+Duration::from_secs(3); mailbox.push(tail);
  }
  mailbox.push(event(LiveOutput::Error("latest error".into())));
  let text=mailbox.events.iter().find(|e|matches!(e.output,LiveOutput::Delta(_))).unwrap();
  let LiveOutput::Delta(body)=&text.output else {unreachable!()};
  assert_eq!(body.len(),1_048_576);
  assert!(body.ends_with("中a")); assert!(text.truncated);
  assert_eq!(text.received_at,t+Duration::from_secs(3));
  assert!(mailbox.events.iter().any(|e|e.output==LiveOutput::Error("latest error".into())));
  assert_eq!(mailbox.events.len(),4);
 }
 #[test]
 fn activity_mailbox_control_flood_cannot_hide_terminal_or_error() {
  let mut mailbox=LiveMailbox::default();
  for _ in 0..100 {mailbox.push(event(LiveOutput::Connected));}
  mailbox.push(event(LiveOutput::ModelFinished));
  mailbox.push(event(LiveOutput::Error("disconnected".into())));
  assert!(mailbox.events.iter().any(|e|e.output==LiveOutput::ModelFinished));
  assert!(mailbox.events.iter().any(|e|matches!(e.output,LiveOutput::Error(_))));
  assert!(mailbox.events.len()<=4,"one coalesced slot per live kind");
 }
}
const BOUND:usize=32;
struct Accepted {id:u64,command:UiCommand}
struct Gate {next:u64,closed:bool}
struct Cleanup { in_flight:usize, closing:bool }
struct Shared {live:Mutex<LiveMailbox>,gate:Mutex<Gate>,credits:AtomicUsize,stop:Arc<AtomicBool>,snapshot:Mutex<Arc<AppSnapshot>>,credentials:Mutex<SessionCredentials>,cleanup:(Mutex<Cleanup>,Condvar),before_work_registration:Arc<dyn Fn()+Send+Sync>,before_publication:Arc<dyn Fn()+Send+Sync>,gateway_cancels:Arc<Mutex<std::collections::HashMap<String,Arc<AtomicBool>>>>,in_flight:Arc<Mutex<std::collections::HashMap<String,String>>>,live_route:Arc<Mutex<std::collections::HashMap<String,(u64,String)>>>,remote_sessions:Option<Arc<super::remote_sessions::RemoteSessions>>}
struct InFlightGuard<'a> { shared:&'a Shared }
struct PublicationGuard<'a> { shared:&'a Shared, _cleanup:std::sync::MutexGuard<'a, Cleanup> }
impl<'a> InFlightGuard<'a> {
 fn try_new(shared:&'a Shared)->Result<Self> {
  let mut cleanup=shared.cleanup.0.lock().map_err(|_|anyhow::anyhow!("service lifecycle unavailable"))?;
  ensure!(!cleanup.closing&&!shared.stop.load(Ordering::Acquire),"service is closing");
  cleanup.in_flight+=1;
  Ok(Self{shared})
 }
}
impl<'a> PublicationGuard<'a> {
 fn try_new(shared:&'a Shared)->Result<Self> {
  let cleanup=shared.cleanup.0.lock().map_err(|_|anyhow::anyhow!("service lifecycle unavailable"))?;
  ensure!(!cleanup.closing&&!shared.stop.load(Ordering::Acquire),"service is closing");
  Ok(Self{shared,_cleanup:cleanup})
 }
}
impl Drop for InFlightGuard<'_> { fn drop(&mut self) { if let Ok(mut cleanup)=self.shared.cleanup.0.lock(){cleanup.in_flight=cleanup.in_flight.saturating_sub(1);self.shared.cleanup.1.notify_all();} } }
impl Drop for PublicationGuard<'_> { fn drop(&mut self) { self.shared.cleanup.1.notify_all(); } }
pub trait GatewayTransportFactory: Send+Sync {
 fn sum_transport(&self,config:super::ssh_gateway::SshGatewayConfig,lease:super::session_credentials::CredentialLease,cancel:Arc<AtomicBool>)->Result<Box<dyn super::ssh_gateway::WorkerTransport>>;
 fn project_transport(&self,config:super::ssh_gateway::SshGatewayConfig,lease:super::session_credentials::CredentialLease,cancel:Arc<AtomicBool>)->Result<Box<dyn super::ssh_gateway::WorkerTransport>>;
}
struct ParamikoTransportFactory;
impl GatewayTransportFactory for ParamikoTransportFactory {
 fn sum_transport(&self,config:super::ssh_gateway::SshGatewayConfig,lease:super::session_credentials::CredentialLease,cancel:Arc<AtomicBool>)->Result<Box<dyn super::ssh_gateway::WorkerTransport>> { let helper=std::env::current_exe()?.parent().map(|path|path.join("tools/paramiko_gateway.py")).context("gateway helper path unavailable")?;Ok(Box::new(super::ssh_gateway::SshWorkerTransport::with_credential_lease_cancellable(config,helper,lease,false,cancel)?)) }
 fn project_transport(&self,config:super::ssh_gateway::SshGatewayConfig,lease:super::session_credentials::CredentialLease,cancel:Arc<AtomicBool>)->Result<Box<dyn super::ssh_gateway::WorkerTransport>> { let helper=std::env::current_exe()?.parent().map(|path|path.join("tools/paramiko_gateway.py")).context("gateway helper path unavailable")?;Ok(Box::new(super::ssh_gateway::SshWorkerTransport::with_credential_lease_cancellable(config,helper,lease,true,cancel)?)) }
}
pub struct ServiceHandle {commands:SyncSender<Accepted>,results:Receiver<CommandResult>,shared:Arc<Shared>,cached:Arc<AppSnapshot>}
fn clock()->u64 {SystemTime::now().duration_since(UNIX_EPOCH).map_or(0,|d|d.as_secs())}
fn error(code:&str,message:&str,next:&str)->ServiceError {ServiceError{code:code.into(),message:message.into(),next_step:next.into()}}
fn stopped()->ServiceError {error("stopped","后台服务已停止；此请求未执行","重新打开服务；关闭窗口不代表取消任务")}
fn initial(mode:Mode)->AppSnapshot {
 let real=mode==Mode::Real;
 AppSnapshot{mode,role:"controller + local fixture runner".into(),readiness:if real{Readiness::NotReady}else{Readiness::NotStarted},actor:None,observed_at:clock(),running:true,dependencies:vec![DependencyView{id:if real{"real-ports"}else{"local-fixture"}.into(),state:if real{"not_ready"}else{"not_started"}.into(),detail:if real{"真实 AO/Reason/模型尚未接通；不自动回退本地"}else{"本地体验未启动；无真实 AO/Reason/模型"}.into(),source:"explicit configured mode; no external probe".into(),observed_at:0}],runs:vec![],nodes:vec![],approvals:vec![],errors:vec![],unfinished:0,projects:vec![],gateways:vec![],provision_ledger:None,remote_sessions:vec![],queued_projects:vec![]}
}
impl ServiceHandle {
 pub fn spawn(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>)->Result<Self> { Self::spawn_with_provisioner(options,repaint,Box::new(super::provision::BundledProvisioner)) }
 /// Inject only the provisioning process boundary; routing and durable state stay real.
 pub fn spawn_with_provisioner(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>)->Result<Self> { Self::spawn_inner(options,repaint,provisioner,Arc::new(clock),Arc::new(ParamikoTransportFactory),Arc::new(||{}),Arc::new(||{})) }
 pub fn spawn_with_clock(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,clock:Arc<dyn Fn()->u64+Send+Sync>)->Result<Self> { Self::spawn_inner(options,repaint,Box::new(super::provision::BundledProvisioner),clock,Arc::new(ParamikoTransportFactory),Arc::new(||{}),Arc::new(||{})) }
 #[doc(hidden)]
 pub fn spawn_with_clock_and_provisioner(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,clock:Arc<dyn Fn()->u64+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>)->Result<Self> { Self::spawn_inner(options,repaint,provisioner,clock,Arc::new(ParamikoTransportFactory),Arc::new(||{}),Arc::new(||{})) }
 pub fn spawn_with_clock_and_transport_factory(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,clock:Arc<dyn Fn()->u64+Send+Sync>,factory:Arc<dyn GatewayTransportFactory>)->Result<Self> { Self::spawn_inner(options,repaint,Box::new(super::provision::BundledProvisioner),clock,factory,Arc::new(||{}),Arc::new(||{})) }
 #[doc(hidden)]
 pub fn spawn_with_clock_provisioner_and_factory(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,clock:Arc<dyn Fn()->u64+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>,factory:Arc<dyn GatewayTransportFactory>)->Result<Self> { Self::spawn_inner(options,repaint,provisioner,clock,factory,Arc::new(||{}),Arc::new(||{})) }
 #[doc(hidden)]
 pub fn spawn_with_clock_provisioner_factory_hook(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,clock:Arc<dyn Fn()->u64+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>,factory:Arc<dyn GatewayTransportFactory>,before_work_registration:Arc<dyn Fn()+Send+Sync>)->Result<Self> { Self::spawn_inner(options,repaint,provisioner,clock,factory,before_work_registration,Arc::new(||{})) }
 #[doc(hidden)]
 pub fn spawn_with_test_work_registration_hook(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>,factory:Arc<dyn GatewayTransportFactory>,before_work_registration:Arc<dyn Fn()+Send+Sync>)->Result<Self> { Self::spawn_inner(options,repaint,provisioner,Arc::new(clock),factory,before_work_registration,Arc::new(||{})) }
 #[doc(hidden)]
 pub fn spawn_with_test_publication_hook(options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>,factory:Arc<dyn GatewayTransportFactory>,before_publication:Arc<dyn Fn()+Send+Sync>)->Result<Self> { Self::spawn_inner(options,repaint,provisioner,Arc::new(clock),factory,Arc::new(||{}),before_publication) }
 fn spawn_inner(mut options:ServiceOptions,repaint:Arc<dyn Fn()+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>,clock:Arc<dyn Fn()->u64+Send+Sync>,factory:Arc<dyn GatewayTransportFactory>,before_work_registration:Arc<dyn Fn()+Send+Sync>,before_publication:Arc<dyn Fn()+Send+Sync>)->Result<Self> {
  let cached=Arc::new(initial(options.mode.clone()));
  let remote_sessions=options.remote_sessions.take();
  let shared=Arc::new(Shared{live:Mutex::new(LiveMailbox::default()),gate:Mutex::new(Gate{next:1,closed:false}),credits:AtomicUsize::new(0),stop:Arc::new(AtomicBool::new(false)),snapshot:Mutex::new(cached.clone()),credentials:Mutex::new(SessionCredentials::default()),cleanup:(Mutex::new(Cleanup{in_flight:0,closing:false}),Condvar::new()),before_work_registration,before_publication,gateway_cancels:Arc::new(Mutex::new(std::collections::HashMap::new())),in_flight:Arc::new(Mutex::new(std::collections::HashMap::new())),live_route:Arc::new(Mutex::new(std::collections::HashMap::new())),remote_sessions});
  let(commands,rx)=mpsc::sync_channel(BOUND);let(tx,results)=mpsc::sync_channel(BOUND);
  let state=shared.clone();std::thread::Builder::new().name("native-core-service".into()).spawn(move||worker(options,state,rx,tx,repaint,provisioner,clock,factory))?;
  Ok(Self{commands,results,shared,cached})
 }
 pub fn try_submit(&self,command:UiCommand)->std::result::Result<u64,SubmitError>{
  if self.shared.stop.load(Ordering::Acquire){return Err(SubmitError::Stopped)}
  let mut gate=self.shared.gate.try_lock().map_err(|_|SubmitError::Busy)?;
  if gate.closed||self.shared.stop.load(Ordering::Acquire){return Err(SubmitError::Stopped)}
  if self.shared.credits.try_update(Ordering::AcqRel,Ordering::Acquire,|n|(n<BOUND).then_some(n+1)).is_err(){return Err(SubmitError::Busy)}
  let id=gate.next;
  let Some(next)=id.checked_add(1) else{self.shared.credits.fetch_sub(1,Ordering::AcqRel);return Err(SubmitError::Stopped)};
  match self.commands.try_send(Accepted{id,command}) {
   Ok(())=>{gate.next=next;Ok(id)},
   Err(e)=>{self.shared.credits.fetch_sub(1,Ordering::AcqRel);Err(match e{TrySendError::Full(_)=>SubmitError::Busy,TrySendError::Disconnected(_)=>SubmitError::Stopped})}
  }
 }
 pub fn drain_live_output(&mut self)->Vec<LiveOutputEvent>{self.shared.live.lock().map(|mut live|std::mem::take(&mut live.events)).unwrap_or_default()}
 pub fn drain_results(&mut self)->Vec<CommandResult>{let results:Vec<_>=self.results.try_iter().collect();self.shared.credits.fetch_sub(results.len(),Ordering::AcqRel);results}
 /// Receipt publication follows all its live emissions. Collect receipts before
 /// live so a single UI poll cannot finalize while preceding text is still queued.
 pub fn drain_updates(&mut self)->(Vec<LiveOutputEvent>,Vec<CommandResult>){let results=self.drain_results();let live=self.drain_live_output();(live,results)}
 /// Wait for an in-progress publication; lock contention must not hide state
 /// already published before a command receipt. Keep the cache only on poison.
 pub fn snapshot(&mut self)->Arc<AppSnapshot>{
  let latest=self.shared.snapshot.lock().ok().map(|slot|Arc::clone(&slot));
  if let Some(snapshot)=latest{self.cached=snapshot;}
  self.cached.clone()
 }
 pub fn disconnect(&self){
  self.stop();
  if let Ok(mut credentials)=self.shared.credentials.lock(){credentials.clear();}
  let (lock,ready)=&self.shared.cleanup;
  if let Ok(cleanup)=lock.lock(){let _=ready.wait_timeout_while(cleanup,Duration::from_secs(5),|state|state.in_flight>0);}
 }
 pub fn stop(&self){
  self.shared.stop.store(true,Ordering::Release);
  if let Ok(mut cleanup)=self.shared.cleanup.0.lock(){cleanup.closing=true;}
 }
 /// Stop the live project dispatch by project id. This does NOT go through the
 /// command loop, which is blocked inside the SSH exchange: it flips the
 /// transport's cancel flag directly. The transport loop polls it every 10 ms,
 /// kills the local helper, and the dispatch path records a user cancel without
 /// claiming an exit proof.
 pub fn request_cancel(&self,project_id:&str)->bool {
  // B5: the dispatch runs on the worker's own thread; the shared cancel map
  // (held jointly with its GatewayPool) reaches the in-flight transport from
  // this thread without going through the blocked command loop.
  let route=self.shared.live_route.lock().ok().and_then(|route|route.get(project_id).cloned());
  let Some((request_id,worker_id))=route else { return false; };
  let flag=self.shared.gateway_cancels.lock().ok().and_then(|cancels|cancels.get(&worker_id).cloned());
  if let Some(flag)=&flag { flag.store(true,Ordering::Release); }
  if let Ok(mut live)=self.shared.live.lock() {
   live.push(LiveOutputEvent{request_id,project_id:project_id.to_owned(),
    output:super::live_output::LiveOutput::Stage(super::live_output::StageEvent{
     stage:"cancel_requested".into(),elapsed_ms:0,detail:"用户请求取消；正在停止本次运行".into()}),
    received_at:std::time::Instant::now(),received_bytes:0,truncated:false});
  }
  flag.is_some()
 }
}
impl Drop for ServiceHandle {fn drop(&mut self){self.disconnect();}}

#[cfg(test)]
mod snapshot_tests {
 use super::*;

 #[test]
 fn snapshot_reads_published_state_even_if_the_publisher_holds_the_lock() {
  let cached=Arc::new(initial(Mode::Real));
  let shared=Arc::new(Shared {
   live:Mutex::new(LiveMailbox::default()),gate:Mutex::new(Gate{next:1,closed:false}),
   credits:AtomicUsize::new(0),stop:Arc::new(AtomicBool::new(false)),snapshot:Mutex::new(cached.clone()),
   credentials:Mutex::new(SessionCredentials::default()),cleanup:(Mutex::new(Cleanup{in_flight:0,closing:false}),Condvar::new()),
   before_work_registration:Arc::new(||{}),before_publication:Arc::new(||{}),
   gateway_cancels:Arc::new(Mutex::new(std::collections::HashMap::new())),in_flight:Arc::new(Mutex::new(std::collections::HashMap::new())),live_route:Arc::new(Mutex::new(std::collections::HashMap::new())),remote_sessions:None,
  });
  let (commands,_)=mpsc::sync_channel(BOUND);
  let (_,results)=mpsc::sync_channel(BOUND);
  let mut handle=ServiceHandle{commands,results,shared:shared.clone(),cached:cached.clone()};

  // The publisher has put the new state in the slot but has not released its lock.
  let mut slot=shared.snapshot.lock().unwrap();
  *slot=Arc::new(AppSnapshot{readiness:Readiness::Ready,..(*cached).clone()});
  let (started,reading)=mpsc::sync_channel(0);
  let (finished,observed)=mpsc::channel();
  let reader=std::thread::spawn(move||{
   started.send(()).unwrap();
   finished.send(handle.snapshot().readiness.clone()).unwrap();
  });
  reading.recv().unwrap();
  let result=observed.recv_timeout(Duration::from_secs(1));
  drop(slot);
  let readiness=match result {
   Ok(value)=>value,
   Err(mpsc::RecvTimeoutError::Timeout)=>observed.recv_timeout(Duration::from_secs(5)).expect("snapshot did not finish after unlock"),
   Err(error)=>panic!("snapshot reader disconnected: {error}"),
  };
  reader.join().unwrap();
  assert_eq!(readiness,Readiness::Ready,"lock contention must not return the pre-publication snapshot");
 }
}

struct LocalRuntime {control:ControlService,runner:Runner,ao:LocalAo,_locks:Vec<ServiceLock>,observed_at:u64}
fn bounded_file(path:&Path,max:usize)->Result<Vec<u8>> {let mut raw=Vec::new();std::fs::File::open(path)?.take((max+1) as u64).read_to_end(&mut raw)?;ensure!(raw.len()<=max,"local identity size bound");Ok(raw)}
fn create_file(path:&Path,bytes:&[u8])->Result<()> {let mut file=std::fs::OpenOptions::new().write(true).create_new(true).open(path)?;file.write_all(bytes)?;file.sync_all()?;Ok(())}
impl LocalRuntime {
 fn open(options:&ServiceOptions)->Result<Self>{
  ensure!(options.mode==Mode::Local,"explicit local mode required");
  ensure!(options.worker_exe.is_file(),"bundled Rust fixture missing");
  let config=Config{schema:"ao-reason-config/1".into(),mode:Mode::Local,role:"controller".into(),deployment:"native-local".into(),state_dir:options.state_dir.clone(),nodes:vec![],ao:None,reason_endpoint:None,endpoint:None,runner_node:None,controller_address:None,workspace_root:None,auto_handoff:false};
  let state=config.prepare_state(Path::new("."))?;
  let controller=ServiceLock::acquire(&state,"controller")?;let runner=ServiceLock::acquire(&state,"runner")?;
  let _identity=ServiceLock::acquire(&state,"identity")?;
  let host_path=state.join("local-host.json");
  let actor=if host_path.exists(){
   let host:Value=serde_json::from_slice(&bounded_file(&host_path,1024)?)?;
   ensure!(host["schema"]=="native-local-host/1"&&host.as_object().is_some_and(|o|o.len()==2),"invalid local host identity");
   let id=host["actor"].as_str().context("missing local actor")?;ensure!(valid_id(id),"invalid local actor");Actor::Local(id.into())
  }else{let id=uuid::Uuid::new_v4().to_string();create_file(&host_path,&serde_json::to_vec(&json!({"schema":"native-local-host/1","actor":id}))?)?;Actor::Local(id)};
  let key_path=state.join("local-node.key");
  if !key_path.exists(){let key=format!("{}{}",uuid::Uuid::new_v4().simple(),uuid::Uuid::new_v4().simple());create_file(&key_path,key.as_bytes())?;}
  let key_hex=String::from_utf8(bounded_file(&key_path,64)?)?;
  let node=NodeSpec{id:"local-B".into(),address:"local://fixture-B".into(),key_hex,slots:1,admitted:true,healthy:true,draining:false,templates:vec!["sum-native-v1".into(),"control-native-v1".into()]};node.validate()?;
  let store=Store::open(&state.join("controller.sqlite"),"native-local",std::slice::from_ref(&node))?;
  let runner_db=Runner::open(&state.join("runner.sqlite"),"native-local",node)?;
  let ao=LocalAo::new(&options.worker_exe,&state.join("fixtures"))?;
  Ok(Self{control:ControlService::new(store,actor),runner:runner_db,ao,_locks:vec![controller,runner],observed_at:clock()})
 }
 fn command(&mut self,command:UiCommand,now:u64)->Result<Value>{
  let(tool,args)=match command {
   UiCommand::StartLocal=>return Ok(json!({"state":"ready","simulated":true})),
   UiCommand::Dispatch{template}=>{ensure!(matches!(template.as_str(),"sum-native-v1"|"control-native-v1"),"real template unavailable in local mode");("dispatch",json!({"template":template}))},
   UiCommand::Status{run_id}=>("status",json!({"run_id":run_id})),
   UiCommand::Approvals{run_id}=>("approvals",json!({"run_id":run_id})),
   UiCommand::Report{run_id}=>("report",json!({"run_id":run_id})),
   UiCommand::Retry{run_id,attempt}=>("retry",json!({"run_id":run_id,"attempt":attempt})),
   UiCommand::Cancel{run_id}=>("cancel",json!({"run_id":run_id})),
   UiCommand::RunQuery{..}|UiCommand::RunTakeover{..}|UiCommand::RunAbandon{..}=>anyhow::bail!("run reattach requires a real SSH worker; local fixture has no worker ledger to query"),
   UiCommand::Decide{run_id,attempt,session,request_id,generation,scope_hash,decision_id}=>{
    let actor=self.control.actor().clone();
    let decision=super::controller::Decision{run_id,request_id,generation,scope_hash,decision_id};
    return super::controller::decide_with_binding(&mut self.control.store,&actor,&decision,Some((attempt,&session)),now)
   }
   _=>anyhow::bail!("project command belongs to project workflow"),
  };self.control.call(tool,args,now)
 }
 fn project(&self,snapshot:&mut AppSnapshot,now:u64)->Result<()> {
  let store=&self.control.store;let actor=self.control.actor();let mut runs=Vec::new();let mut approvals=Vec::new();
  for run in store.list_runs(200)? {
   let owned=run.owner==*actor;let terminal=matches!(run.status.as_str(),"done"|"failed"|"cancelled");
   let assignment=store.assignment(&run.id,run.attempt)?;
   let can_retry=owned&&matches!(run.status.as_str(),"failed"|"cancelled")&&run.detail["retry_safe"]==true&&assignment.as_ref().is_none_or(|a|a.released);
   let pending=if owned {store.approvals(actor,&run.id,now)?} else {Vec::new()};let mut can_decide=false;
   for p in pending.into_iter().take(400_usize.saturating_sub(approvals.len())) {
    let offered=p["offered"].as_array().context("approval decisions missing")?.iter().map(|v|{let id=v.as_str().context("invalid offered decision")?;let(kind,label)=match id{"allow_once"=>(DecisionKind::AllowOnce,"仅允许本次"),"reject_once"=>(DecisionKind::RejectOnce,"仅拒绝本次"),_=>anyhow::bail!("unsupported decision")};Ok(OfferedDecision{id:id.into(),kind,label:label.into()})}).collect::<Result<Vec<_>>>()?;
    can_decide=true;
    approvals.push(ApprovalView{run_id:run.id.clone(),attempt:run.attempt,session:run.session.clone().context("approval session missing")?,request_id:p["request_id"].as_str().context("request missing")?.into(),generation:p["generation"].as_u64().context("generation missing")?,scope_hash:p["scope_hash"].as_str().context("scope missing")?.into(),expires_at:p["expires_at"].as_u64().context("expiry missing")?,offered,summary:p["summary"].as_str().unwrap_or("模拟审批").chars().take(1024).collect(),simulated:true,can_decide:owned&&now<run.deadline});
   }
   let reason=if !owned{Some("任务属于其他可信入口，只读".into())}else if terminal{Some("已终止；重试仍需精确退出证据".into())}else if run.status=="unknown"{
    let cause:String=run.detail.get("reason").and_then(|value|value.as_str()).map(|text|text.chars().take(400).collect()).unwrap_or_default();
    let base="执行结果未知；保留名额，不能自动重跑";
    match (cause.is_empty(),unknown_next_step(&cause)) {
     (true,_)=>Some(base.into()),
     (false,Some(hint))=>Some(format!("{base}。原因：{cause}。下一步：{hint}")),
     (false,None)=>Some(format!("{base}。原因：{cause}")),
    }
   }else{None};
   // Per design §5.1/§5.2: a query is allowed for any not-yet-terminal run that
   // was actually dispatched; takeover is offered for `unknown`/`cancel_pending`
   // (and, with a prior generation, an adopted running state); abandon for
   // `unknown`/`cancel_pending` and the two no-proof terminal exception states.
   let retry_safe=run.detail.get("retry_safe")==Some(&json!(true));
   let can_query=owned&&!terminal&&run.status!="abandoned"&&!matches!(run.status.as_str(),"queued"|"accepted");
   let can_takeover=owned&&matches!(run.status.as_str(),"unknown"|"cancel_pending");
   let can_abandon=owned&&(matches!(run.status.as_str(),"unknown"|"cancel_pending")
       ||(matches!(run.status.as_str(),"failed"|"cancelled")&&!retry_safe));
   runs.push(RunView{read_only:!owned,can_status:owned,can_approvals:owned&&can_decide,can_decide:owned&&can_decide&&now<run.deadline,can_report:owned&&(terminal||run.detail.get("report").is_some()||run.detail.get("failure").is_some()),can_retry,can_cancel:owned&&!terminal&&run.status!="cancel_pending",
    can_query,can_takeover,can_abandon,disabled_reason:reason,run:redacted_run(run)});
  }
  let nodes=store.nodes.iter().map(|n|{let used:i64=store.db.query_row("SELECT count(*) FROM assignments WHERE node=?1 AND released=0",[&n.id],|r|r.get(0))?;Ok(NodeView{id:n.id.clone(),address:n.address.clone(),used:u32::try_from(used)?,slots:n.slots,admitted:n.admitted,healthy:n.healthy,draining:n.draining,source:"explicit local fixture configuration; not real readiness".into(),observed_at:self.observed_at})}).collect::<Result<Vec<_>>>()?;
  let unfinished:i64=store.db.query_row("SELECT count(*) FROM runs WHERE status NOT IN ('done','failed','cancelled') OR EXISTS(SELECT 1 FROM assignments a WHERE a.run=runs.id AND a.released=0)",[],|r|r.get(0))?;
  snapshot.actor=Some(actor.clone());snapshot.runs=runs;snapshot.approvals=approvals;snapshot.nodes=nodes;snapshot.unfinished=usize::try_from(unfinished)?;Ok(())
 }
}
fn push_error(snapshot:&mut AppSnapshot,e:ServiceError){if snapshot.errors.last().is_none_or(|old|old.code!=e.code||old.message!=e.message){snapshot.errors.push(e);if snapshot.errors.len()>20{snapshot.errors.remove(0);}}}
fn repaint_safely(repaint:&Arc<dyn Fn()+Send+Sync>){let _=std::panic::catch_unwind(std::panic::AssertUnwindSafe(||repaint()));}
fn publish_snapshot(shared:&Shared,snapshot:&AppSnapshot){
 let mut value=snapshot.clone();
 value.observed_at=clock();
 if let Ok(mut slot)=shared.snapshot.lock(){*slot=Arc::new(value);}
}
fn publish(shared:&Shared,snapshot:&AppSnapshot,repaint:&Arc<dyn Fn()+Send+Sync>,last:&mut String){
 let mut compared=snapshot.clone();compared.observed_at=0;let fingerprint=format!("{compared:?}");
 if *last!=fingerprint{*last=fingerprint;publish_snapshot(shared,snapshot);repaint_safely(repaint);}
}
// Restart may recover local evidence, never credentials or transport authority.
fn restore_direct_history(snapshot:&mut AppSnapshot, projects:Option<&mut super::projects::Projects>)->Result<()> {
 let Some(ledger)=snapshot.provision_ledger.as_ref().filter(|l|l.gateway_path.is_some()) else {
  ensure!(!snapshot.projects.iter().any(|p|p.direct.as_ref().is_some_and(|d|d.active.is_some())),"未找到上次执行的 Worker 账本，无法确认名额");
  return Ok(());
 };
 let store=Store::history(ledger,false)?;
 let held=store.held_runs()?;
 snapshot.unfinished+=held.len();
 snapshot.runs=held.into_iter().map(|mut run|{
  if !matches!(run.status.as_str(),"unknown"|"cancel_pending"|"failed"|"cancelled") {
   run.detail["interrupted_status"]=json!(run.status);
   run.status="unknown".into();
   run.detail["reason"]=json!("工作台上次执行中断，远端状态未确认；名额保留");
  }
  RunView{run:redacted_run(run),read_only:true,can_status:false,can_approvals:false,can_decide:false,can_report:false,
   can_retry:false,can_cancel:false,can_query:false,can_takeover:false,can_abandon:true,
   disabled_reason:Some("上次会话已关闭；没有旧连接的授权。放弃只释放本机名额，不会停止远端任务。".into())}
 }).collect();
 if let Some(projects)=projects {
  for p in projects.snapshots() {
   let Some(mut progress)=p.direct else{continue};
   let Some(action)=progress.active.as_deref() else{continue};
   if let Some(run)=store.action_run(action)? {
    if let Some(assignment)=store.assignment(&run.id,run.attempt)? {
     reconcile_direct(projects,&run,assignment.released)?;
     continue;
    }
    ensure!(run.status=="queued", "上次任务缺失分配记录");
   }
   // No assignment means no start could have left this controller. Do not
   // clear a reservation while another Manager may still be creating it.
   let dir=ledger.output_dir.as_ref().context("missing output")?.join("controller-state");
   let lock=std::fs::File::open(dir.join("controller.lock"))?;
   lock.try_lock()?;
   ensure!(store.action_run(action)?.is_none_or(|r|r.status=="queued"),"上次执行状态已改变，请刷新");
   progress.active=None;
   projects.save_direct(&p.id,progress)?;
  }
  snapshot.projects=projects.snapshots();
 }
 Ok(())
}

fn abandon_history(state:&Path,snapshot:&AppSnapshot,id:&str,reason:&str,force:bool,message:Option<&str>,now:u64)->Result<Run>{
 let view=snapshot.runs.iter().find(|r|r.run.id==id && r.can_abandon).context("上次会话没有相符的占位任务")?;
 let ledger=ProvisionLedger::load(state)?.context("历史账本不可用")?;
 ensure!(Some(&ledger)==snapshot.provision_ledger.as_ref(),"准备记录已改变，未释放任务");
 let dir=ledger.output_dir.as_ref().context("missing historical attempt")?.join("controller-state");
 super::provision::ensure_no_reparse_ancestors(&dir.join("controller.lock"))?;
 let _lock=ServiceLock::acquire(&dir,"controller")?;
 let mut store=Store::history(&ledger,true)?;
 let run=store.run(id)?;
 ensure!(run.attempt==view.run.attempt && run.epoch==view.run.epoch && run.session==view.run.session,"历史任务身份已改变");
 store.abandon_interrupted(&run,reason,force,message,now)
}

/// One prepared worker's live runtime (B5): its pool-thread command handle,
/// the service-side read-only ledger copy (the manager itself lives in the
/// worker's own thread), the config superset and this session's preflight
/// verdict. Every exchange is sent through `handle`; this side only reads.
struct WorkerGateway{
 handle:super::gateway_pool::GatewayHandle,
 ledger:super::store::Store,
 config:super::ssh_gateway::SshGatewayConfig,
 preflight_passed:bool,
}
impl WorkerGateway {
 /// Conservative busy test: a ledger read failure counts as busy so a broken
 /// worker is never silently replaced while tasks may still hold slots.
 fn busy(&self)->bool {
  self.used_slots().map_or(true,|used|used>0)
   || self.runs().map_or(true,|runs|runs.iter().any(|run|!super::store::is_terminal_status(&run.status)))
 }
 fn used_slots(&self)->Result<u32>{self.ledger.used_slots_of(&self.config.worker_id)}
 fn slot_held(&self,run:&super::store::Run)->Result<bool>{
  Ok(!self.ledger.assignment(&run.id,run.attempt)?.context("missing direct assignment")?.released)
 }
 fn runs(&self)->Result<Vec<super::store::Run>>{self.ledger.list_runs(200)}
 fn action_run(&self,action:&str)->Result<Option<super::store::Run>>{self.ledger.action_run(action)}
}
/// The worker whose ledger already holds this run id, across every prepared
/// worker; first match wins (run ids are UUIDs, collisions are not a thing).
fn gateway_for_run<'a>(gateways:&'a std::collections::BTreeMap<String,WorkerGateway>,run_id:&str)->Result<(&'a str,&'a WorkerGateway)> {
 gateways.iter().find(|(_,entry)|entry.ledger.run(run_id).is_ok())
  .map(|(worker_id,entry)|(worker_id.as_str(),entry)).context("上次会话没有相符的任务")
}
fn worker(mut options:ServiceOptions,shared:Arc<Shared>,rx:Receiver<Accepted>,tx:SyncSender<CommandResult>,repaint:Arc<dyn Fn()+Send+Sync>,provisioner:Box<dyn super::provision::Provisioner>,clock:Arc<dyn Fn()->u64+Send+Sync>,factory:Arc<dyn GatewayTransportFactory>){
 if let Ok(cleanup)=shared.cleanup.0.lock(){
  if !cleanup.closing&&!shared.stop.load(Ordering::Acquire) {
   if let Ok(mut credentials)=shared.credentials.lock(){
    if let Some(key)=options.gateway_key.take(){credentials.set_worker_key_at(super::provision::SecretBytes::from_vec(key),clock());}
    if let Some(mut token)=options.gateway_model_token.take(){credentials.set_model_token_at(&token,clock());token.fill(0);}
   }
  }
 }
 let mut snapshot=initial(options.mode.clone());
 let recovery = match ProvisionLedger::load(&options.state_dir) {
  Ok(Some(ledger)) => { snapshot.provision_ledger = Some(ledger); None }
  Ok(None) => None,
  Err(error) => Some(error),
 };
 let mut recovery_blocked=recovery.is_some();
 if let Some(ledger_error) = recovery { push_error(&mut snapshot, error("ledger_recovery", &ledger_error.to_string(), "修复或移除无效的本地 provisioning 账本后重新认证；未恢复 Gateway")); }
 let mut runtime:Option<LocalRuntime>=None;let mut gateways:std::collections::BTreeMap<String,WorkerGateway>=std::collections::BTreeMap::new();let mut projects:Option<super::projects::Projects>=None;let mut last=String::new();
 // B5 机群状态：一台机器一个线程；放置与队列是纯内存态（重启后由持久钉定恢复）。
 let mut fleet=super::fleet::FleetState::new();
 let mut pending_starts:std::collections::HashMap<String,u64>=std::collections::HashMap::new();
 let mut dispatch_kind:std::collections::HashMap<String,DispatchKind>=std::collections::HashMap::new();
 let mut cancel_sent:std::collections::HashSet<String>=std::collections::HashSet::new();
 let (outcome_tx,outcome_rx)=std::sync::mpsc::channel::<super::gateway_pool::GatewayOutcome>();
 let mut pool=super::gateway_pool::GatewayPool::with_cancels(outcome_rx,shared.gateway_cancels.clone());
 let mut live_buffers:std::collections::HashMap<String,Arc<Mutex<Vec<super::live_output::LiveOutput>>>>=std::collections::HashMap::new();
 let mut deferred_outcomes:Vec<super::gateway_pool::GatewayOutcome>=Vec::new();
 if options.state_dir.join("project-workflow/controller.sqlite").is_file(){match super::projects::Projects::open(&options.state_dir){Ok(p)=>{snapshot.projects=p.snapshots();snapshot.unfinished=p.unfinished();projects=Some(p)},Err(_)=>push_error(&mut snapshot,error("project_state_unavailable","已有项目账本读取失败；未创建新项目或覆盖旧状态","保留状态目录并检查访问权限及数据库版本"))}}
 if options.mode==Mode::Real && !recovery_blocked {
  if let Err(e)=restore_direct_history(&mut snapshot,projects.as_mut()) {
   recovery_blocked=true;
   push_error(&mut snapshot,error("ledger_recovery",&format!("{e:#}"),"保留上一次运行账本，检查本机文件及是否已打开另一工作台；未恢复连接"));
  }
 }
 // Startup recovery: every registered worker gets one open attempt; a broken
 // one records a diagnostic and never blocks the others. Recovered workers
 // carry preflight_passed=false (config-only until re-provisioned) and hold
 // no session credentials.
 if options.mode==Mode::Real && !recovery_blocked && options.state_dir.join("workers").is_dir() {
  for registered in super::worker_registry::ids(&options.state_dir) {
   let opened=(||->Result<WorkerGateway>{
    let registration=super::worker_registry::load(&options.state_dir,&registered)?;
    let manager=super::ssh_manager::SshManager::open(&registration.gateway_config_path)?;
    let (config,ledger)=super::ssh_manager::SshManager::read_ledger(&registration.gateway_config_path)?;
    let worker_id=config.worker_id.clone();
    let live=Arc::new(Mutex::new(Vec::new()));
    let handle=pool.spawn(&worker_id,manager,outcome_tx.clone(),live.clone(),repaint.clone(),factory.clone());
    live_buffers.insert(worker_id.clone(),live);
    Ok(WorkerGateway{handle,ledger,config,preflight_passed:false})
   })();
   match opened {
    Ok(entry)=>{
     let worker_id=entry.config.worker_id.clone();
     let _=entry.handle.send(super::gateway_pool::GatewayCmd::StartupReconcile{reason:"服务重启；上次任务结果未知".into()});
     fleet.register(&worker_id);
     gateways.insert(worker_id,entry);
    },
    Err(e)=>push_error(&mut snapshot,error("worker_recovery",&format!("{registered}: {e:#}"),"该已注册 Worker 未恢复；重新准备它即可重建连接，不影响其他 Worker")),
   }
  }
 }
 loop {
  if shared.stop.load(Ordering::Acquire){
   // Serialize closure with try_submit, so no accepted command can arrive after this drain.
   if let Ok(mut gate)=shared.gate.lock(){gate.closed=true;}
   for request in rx.try_iter(){let _=tx.try_send(CommandResult{request_id:request.id,result:Err(stopped())});}
   // Kill every in-flight exchange at the transport checkpoints, then join the
   // worker threads (drop(pool) → shutdown) so a later reopen cannot race a
   // still-held ServiceLock.
   if let Ok(cancels)=shared.gateway_cancels.lock(){for flag in cancels.values(){flag.store(true,Ordering::Release);}}
   if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear();}
   drop(pool);drop(gateways);drop(runtime.take());snapshot.running=false;snapshot.readiness=Readiness::Stopped;
   for r in &mut snapshot.runs {r.can_status=false;r.can_approvals=false;r.can_decide=false;r.can_report=false;r.can_retry=false;r.can_cancel=false;r.can_query=false;r.can_takeover=false;r.can_abandon=false;r.disabled_reason=Some("服务已停止；关闭不等于任务已取消".into());}
   for a in &mut snapshot.approvals{a.can_decide=false;}
   publish(&shared,&snapshot,&repaint,&mut last);repaint_safely(&repaint);return
  }
  match rx.recv_timeout(Duration::from_millis(20)) {
   Ok(request)=>{
    // Hoisted for the pre-receipt publish gate below: only GatewayConfigure's
    // effects are fully projected inside the request branch.
    let project_receipt=options.mode==Mode::Real && matches!(request.command,UiCommand::ProjectWorkSubmit{..}|UiCommand::Retry{..}|UiCommand::RunAbandon{..}|UiCommand::RunTakeover{..}|UiCommand::RunQuery{..});
    let is_configure=matches!(request.command,UiCommand::GatewayConfigure{..}|UiCommand::ProvisionWorker{..});
    let result=if shared.stop.load(Ordering::Acquire){Err(stopped())}else if let UiCommand::ProvisionWorker{request}=&request.command {
     // Provisioning is not dispatch. Reject replacement before any remote side effect.
     if options.mode!=Mode::Real {Err(error("blocked","Worker 自动准备只适用于真实模式；未启动 Helper","切换真实模式后重新提交六项输入"))}
     else {
      let project_idle=projects.as_ref().is_none_or(|p|p.unfinished()==0 && !p.snapshots().iter().any(|p|p.direct.as_ref().is_some_and(|d|d.active.is_some())));
      let known_worker=super::worker_registry::ids(&options.state_dir).into_iter().find(|registered|
       super::worker_registry::load(&options.state_dir,registered).is_ok_and(|registration|registration.host==request.host));
      // The pin blocks re-provisioning only while this session still owes the
      // machine a queued start. An in-flight step is already covered by
      // `busy()` (ledger) and `!project_idle` (active cursor). A submission
      // whose steps merely remain — an explicit abandon released the slot, or
      // the restart recovered a config-only Worker — must not wedge
      // re-preparation: re-preparing the SAME worker keeps the pin's machine,
      // which is exactly the abandon-then-resubmit resume path. The broader
      // `unfinished_submission()` would strand every restart-with-remaining-
      // steps project behind a refusal (re-provision refused, submit needs
      // preflight).
      let pinned_unfinished=known_worker.as_ref().is_some_and(|worker_id|
       projects.as_ref().is_some_and(|p|p.snapshots().iter().any(|card|card.direct.as_ref().is_some_and(|d|d.pinned_worker.as_deref()==Some(worker_id.as_str())&&pending_starts.contains_key(&card.id)))));
      let credentials_available_for=|worker_id:&str|shared.credentials.lock().is_ok_and(|mut credentials|{credentials.clear_if_expired(clock()); credentials.is_available_for(worker_id)});
      // Per-worker replacement: an idle registered worker whose credentials
      // expired or whose ledger already carries run history is re-prepared in
      // place; a fresh, ready worker with no history stays protected (its
      // credentials are still valid and it holds nothing to clean up).
      let mut session_expired=false;
      if let Some(worker_id)=known_worker.as_ref() {
       let expired=!credentials_available_for(worker_id);
       let busy=gateways.get(worker_id).is_some_and(|entry|entry.busy()) || pinned_unfinished;
       let has_history=gateways.get(worker_id).is_some_and(|entry|entry.runs().map(|runs|!runs.is_empty()).unwrap_or(false));
       if project_idle && !busy && (expired || has_history) {
        if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear_worker(worker_id);}
        if gateways.remove(worker_id).is_some(){pool.remove(worker_id);live_buffers.remove(worker_id);fleet.remove(worker_id);}
        let _=append_diag(&options.state_dir,"gateway_replaced",&format!("worker={worker_id} session_expired={expired} ledger_idle=true"));
       }
       session_expired=expired;
      }
      let used_total=gateways.values().map(|entry|entry.used_slots().unwrap_or(0)).sum::<u32>();
      let busy_refusal=|snapshot:&AppSnapshot|->ServiceError {
       // A refused replacement is Manager-local and used to leave no trace, so
       // the log could not tell "refused, a slot is held" from "never asked".
       let held:Vec<String>=snapshot.runs.iter().filter(|view|!super::store::is_terminal_status(&view.run.status))
        .map(|view|format!("{}:{}",view.run.id.chars().take(8).collect::<String>(),view.run.status)).collect();
       let ledger_idle=project_idle && snapshot.runs.iter().all(|view|super::store::is_terminal_status(&view.run.status) && !view.can_abandon) && used_total==0;
       let _=append_diag(&options.state_dir,"provision_refused",&format!("unfinished={} used_slots={} held={} session_expired={session_expired} ledger_idle={ledger_idle}",snapshot.unfinished,used_total,held.join(",")));
       error("provision_error","当前 Worker 仍占用任务名额；未替换现有连接","先在项目页取消或放弃占用名额的任务，再重新准备 Worker；无需重启工作台")
      };
      if recovery_blocked {
       Err(error("provision_error","上次 Worker 账本未能完整读取；未替换现有连接","保留原账本，检查本地文件和其他工作台后重新打开"))
      } else if known_worker.is_none() && super::worker_registry::count(&options.state_dir)>=super::worker_registry::MAX_WORKERS {
       Err(error("provision_error",&format!("机群最多准备 {} 台 Worker；已达上限，未开始准备新机",super::worker_registry::MAX_WORKERS),"在已有 Worker 上完成或释放项目，或清理不再使用的状态目录注册后再准备新机"))
      } else if let Some(worker_id)=known_worker.as_ref().filter(|id|gateways.contains_key(*id)) {
       if !project_idle || gateways.get(worker_id).is_some_and(|entry|entry.busy()) || pinned_unfinished {
        Err(busy_refusal(&snapshot))
       } else if gateways.get(worker_id).is_some_and(|entry|entry.preflight_passed) {
        Err(error("provision_error","当前 Worker 已准备，可直接提交项目","在项目页继续，无需重复准备"))
       } else {
        Err(error("provision_error","已有显式 Worker 配置；未替换当前连接","请关闭显式配置会话，再使用自动准备"))
       }
      } else if !project_idle {
       Err(busy_refusal(&snapshot))
      }
      else if validate_provision_input(request).is_err(){
       if options.state_dir.is_dir() { let _ = ProvisionLedger::write_new(&options.state_dir, ProvisionLedgerFacts::failure("input_invalid", clock(), clock(), None)); }
       Err(error("provision_error","六项准备输入无效；未启动 Helper","核对 IP、root 用户、HTTPS 地址、模型与两项秘密后重试"))
      }
      else {
      match InFlightGuard::try_new(&shared) {
       Ok(_in_flight)=>match super::provision::ProvisioningContext::from_state_dir(&options.state_dir) {
       Ok(context)=>{
        let reuse=super::provision_ledger::reuse_candidates(&options.state_dir,context.attempt_id());
        let fallback=context.clone();
        let context=context.with_reuse(reuse.resume_roots,reuse.cleanup_roots).unwrap_or(fallback);
        if options.state_dir.is_dir() { let _ = ProvisionLedger::write_new(&options.state_dir, ProvisionLedgerFacts { state: LedgerState::Pending, output_dir: Some(context.output_dir().to_path_buf()), gateway_path: None, worker_id: None, host: None, artifact_sha256: None, artifact_bytes: None, created_at: clock(), updated_at: clock(), failure_code: None, failure_next_step: None, attempt_id: Some(context.attempt_id().to_owned()), remote_root: None, remote_side_effects: None, files: None, progress: None }); }
        match provisioner.provision_with_context(request, &context) {
        Ok(result) if result.metadata["status"]=="PASS_WORKER_PROVISION"=>{
         let activated=(||->Result<Value>{
          let mut activated_worker:Option<String>=None;
          let outcome=(||->Result<Value>{
           let install_root=provisioner.prerequisites_root().map_err(|_|anyhow::anyhow!("installed prerequisites unavailable"))?;
           let path=super::provision_activation::validate_generated(&result,request,&context,&install_root)?;
           let manager=super::ssh_manager::SshManager::open(&path)?;
           let config=manager.config().clone();
           activated_worker=Some(config.worker_id.clone());
           let mut facts=ProvisionLedgerFacts::preflight_with_attempt(path.parent().context("gateway output parent missing")?.to_path_buf(),path.clone(),config.worker_id.clone(),config.host.clone(),config.artifact_sha256.clone(),config.artifact_bytes,clock(),Some(context.attempt_id().to_owned()));
           if let Some(progress)=super::provision::read_progress(context.output_dir()) {
            facts.remote_root=progress.remote_root.clone();
            if facts.remote_root.is_some(){facts.remote_side_effects=Some("present".into());}
            facts.progress=Some(ProgressFact{
             stage:progress.stage,file:progress.file,bytes:progress.bytes,total:progress.total,
             elapsed_ms:progress.elapsed_ms,remote_root:progress.remote_root,
            });
           }
           facts.files=Some(provisioning_file_facts(context.output_dir(),&config));
           (shared.before_publication)();
           let publication=PublicationGuard::try_new(&shared)?;
           ProvisionLedger::write_new(&options.state_dir,facts).map_err(|error|anyhow::anyhow!("ledger write failed: {error}"))?;
           let ledger=ProvisionLedger::load(&options.state_dir).map_err(|error|anyhow::anyhow!("ledger reload failed: {error}"))?;
           append_diag(&options.state_dir,"gateway_configured",&format!("worker={} artifact={} source=provision",config.worker_id,&config.artifact_sha256[..8]))
            .map_err(|error| anyhow::anyhow!("activation diagnostic write failed: {error}"))?;
           let key=result.take_private_key();
           {
            // Scope the guard: project_gateways' availability probe locks the
            // same mutex again; a held guard here would deadlock the worker.
            let mut credentials=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?;
            credentials.clear_worker(&config.worker_id);
            credentials.set_worker_key_for_at(&config.worker_id,key,clock());
            credentials.set_model_token_for_at(&config.worker_id,&request.model_token,clock());
           }
           gateways.insert(config.worker_id.clone(),{
            let (ledger_config,ledger)=super::ssh_manager::SshManager::read_ledger(&path)?;
            let worker_id=ledger_config.worker_id.clone();
            let live=Arc::new(Mutex::new(Vec::new()));
            let handle=pool.spawn(&worker_id,manager,outcome_tx.clone(),live.clone(),repaint.clone(),factory.clone());
            live_buffers.insert(worker_id.clone(),live);
            WorkerGateway{handle,ledger,config:ledger_config,preflight_passed:true}
           });
           fleet.register(&config.worker_id);
           let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
           let mut projected=snapshot.clone();project_gateways(&gateways,&mut projected,&available)?;
           // Register only after the activation is proven: the registry is the
           // restart-recovery source of truth, and a re-provision that fails
           // later in this closure must leave the previous registration intact.
           super::worker_registry::register(&options.state_dir,&config.worker_id,&super::worker_registry::WorkerRegistration{gateway_config_path:path.clone(),artifact_sha256:config.artifact_sha256.clone(),host:config.host.clone(),registered_at:clock()})
            .map_err(|error|anyhow::anyhow!("worker registry write failed: {error}"))?;
           let receipt=json!({"state":"worker_preflight","remote_verified":false,"preflight":true,
            "worker_id":config.worker_id,"gateway_path":path});
           snapshot=projected.clone();snapshot.provision_ledger=ledger;
           publish_snapshot(&shared,&projected);drop(publication);Ok(receipt)
          })();
          if outcome.is_err() {
           // The fixed user-facing message hides which step failed; record the
           // real cause so a blind retry can be replaced by an informed one.
           // Activation errors carry paths and config faults, never secrets.
           // A closed service must leave no trace, so skip the write after stop.
           if !shared.stop.load(Ordering::Acquire) {
            let cause=outcome.as_ref().err().map(|error|error.to_string().replace(['\t','\n','\r']," ")).unwrap_or_default();
            let _=append_diag(&options.state_dir,"activation_failed",&format!("worker={} cause={}",activated_worker.as_deref().unwrap_or("unidentified"),cause));
           }
           // A failed activation must never leave a half-activated worker in
           // the pool or its credentials in the session map.
           if let Some(worker_id)=activated_worker {
            gateways.remove(&worker_id);
            pool.remove(&worker_id);
            live_buffers.remove(&worker_id);
            fleet.remove(&worker_id);
            if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear_worker(&worker_id);}
           }
          }
          outcome
         })();
         match activated {
          Ok(receipt) => Ok(receipt),
          Err(_) => {
           if options.state_dir.is_dir() {
            let _ = ProvisionLedger::write_new(
             &options.state_dir,
             ProvisionLedgerFacts::failure_with_attempt(
              "activation_blocked",
              clock(),
              clock(),
              Some(context.output_dir().to_path_buf()),
              Some(context.attempt_id().to_owned()),
             ),
            );
           }
           Err(error("provision_error","Worker 准备结果未通过本地可信校验或新账本激活；未替换连接或释放名额","保留 staging，核对包内资产、可信材料和生成配置后重试"))
          }
         }
        },
        Ok(result)=>{
         let progress=super::provision::read_progress(context.output_dir());
         if options.state_dir.is_dir() {
          let code=result.metadata["reason_code"].as_str()
           .or_else(||result.metadata["error_type"].as_str())
           .unwrap_or("provision_error");
          let remote_root=result.metadata["remote_root"].as_str().map(str::to_owned);
          let remote_side_effects=result.metadata["remote_side_effects"].as_str().map(str::to_owned);
          let mut facts=ProvisionLedgerFacts::failure_with_remote(
           code,clock(),clock(),Some(context.output_dir().to_path_buf()),
           result.metadata["attempt_id"].as_str().map(str::to_owned),
           remote_root,remote_side_effects,
          );
          if let Some(progress)=&progress {
           if facts.remote_root.is_none(){facts.remote_root=progress.remote_root.clone();}
           if facts.remote_root.is_some(){facts.remote_side_effects=Some("present".into());}
           facts.progress=Some(ProgressFact{
            stage:progress.stage.clone(),file:progress.file.clone(),bytes:progress.bytes,total:progress.total,
            elapsed_ms:progress.elapsed_ms,remote_root:progress.remote_root.clone(),
           });
           let _=append_diag(&options.state_dir,"provision_failed",&format!(
            "code={} stage={} file={} bytes={}/{} elapsed_ms={} remote_root={}",
            code,progress.stage,progress.file.as_deref().unwrap_or("-"),
            progress.bytes.map_or_else(|| "-".to_string(),|value|value.to_string()),
            progress.total.map_or_else(|| "-".to_string(),|value|value.to_string()),
            progress.elapsed_ms.map_or_else(|| "-".to_string(),|value|value.to_string()),
            progress.remote_root.as_deref().unwrap_or("-"),
           ));
          }
          let _=ProvisionLedger::write_new(&options.state_dir,facts);
         }
         Err({
          let mut service_error=super::provision::service_error_from_result(&result.metadata);
          if let Some(progress)=&progress {
           service_error.message.push_str(&format!("；{}",super::provision::progress_detail(progress)));
          }
          service_error
         })
        },
        Err(failure)=>{
         let progress=failure.progress().cloned();
         let code=failure.kind();
         if options.state_dir.is_dir() {
          let mut facts=ProvisionLedgerFacts::failure_with_attempt(code, clock(), clock(), Some(context.output_dir().to_path_buf()), Some(context.attempt_id().to_owned()));
          if let Some(progress)=&progress {
           facts.remote_root=progress.remote_root.clone();
           if facts.remote_root.is_some(){facts.remote_side_effects=Some("present".into());}
           facts.progress=Some(ProgressFact{
            stage:progress.stage.clone(),file:progress.file.clone(),bytes:progress.bytes,
            total:progress.total,elapsed_ms:progress.elapsed_ms,remote_root:progress.remote_root.clone(),
           });
          }
          let _=ProvisionLedger::write_new(&options.state_dir,facts);
          if let Some(progress)=&progress {
           let _=append_diag(&options.state_dir,"provision_failed",&format!(
            "code={} stage={} file={} bytes={}/{} elapsed_ms={} remote_root={}",
            code,progress.stage,progress.file.as_deref().unwrap_or("-"),
            progress.bytes.map_or_else(|| "-".to_string(),|value|value.to_string()),
            progress.total.map_or_else(|| "-".to_string(),|value|value.to_string()),
            progress.elapsed_ms.map_or_else(|| "-".to_string(),|value|value.to_string()),
            progress.remote_root.as_deref().unwrap_or("-"),
           ));
          } else {
           let _=append_diag(&options.state_dir,"provision_failed",&format!("code={code} stage=unknown"));
          }
         }
         Err(failure.service_error())
        },
       }
       },
       Err(provisioning_error)=>{ if options.state_dir.is_dir() { let _ = ProvisionLedger::write_new(&options.state_dir, ProvisionLedgerFacts::failure("provision_error", clock(), clock(), None)); } Err(error("provision_error", &provisioning_error.to_string(), "检查受控 provisioning 目录、六项输入及前置条件后重试；未更改 Gateway 或释放任务名额")) },
      },
       Err(_)=>Err(stopped()),
      }
      }
     }
    }else if is_remote_session_command(&request.command) {
     // Manager-local remote-session commands: they drive the in-process PTY
     // runtime and the local ledger; the HTTP command channel refuses to
     // encode them (encode_command Err), exactly like the skill commands.
     let action=(||->Result<Value>{
      let sessions=shared.remote_sessions.as_ref().context("remote sessions runtime is unavailable in this process")?;
      if projects.is_none(){projects=Some(super::projects::Projects::open(&options.state_dir)?);}
      remote_session_command(projects.as_mut().context("project state unavailable")?.ledger(),sessions,request.command,clock())
     })();
     action.map_err(|e|error("remote_session_rejected",&format!("{e:#}"),"确认会话存在且未到终态；终态会话不再接受查询/重连/放弃操作"))
    }else if is_skill_command(&request.command) {
     // Manager-local skill commands: they read a local ZIP or the local store,
     // so the HTTP command channel refuses to encode them and the manager
     // submits them in-process only.
     let action=(||->Result<Value>{skill_command(&options.state_dir,&mut projects,request.command,clock())})();
     action.map_err(|e|error("skill_action_rejected",&format!("{e:#}"),"核对所选 ZIP 内容、技能标识与项目绑定；被拒绝的操作没有写入技能库或绑定"))
    }else if matches!(&request.command,UiCommand::GatewayConfigure{..}|UiCommand::GatewayDispatch{..}|UiCommand::GatewayDispatchProject{..}|UiCommand::RunQuery{..}|UiCommand::RunTakeover{..}) {
     if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear_if_expired(clock());}
     let takeover=matches!(request.command,UiCommand::RunTakeover{..});
     let configured=gateway_command(&mut options,&shared,&mut gateways,&mut pool,&outcome_tx,&mut live_buffers,&mut snapshot,request.command,&factory,&repaint,&mut deferred_outcomes).and_then(|mut value|{
      if takeover && let Some(p)=projects.as_mut() {
       let run_id=value["id"].as_str().context("missing recovered run")?.to_owned();
       let (_worker_id,entry)=gateway_for_run(&gateways,&run_id)?;
       let run=entry.ledger.run(&run_id)?;
       reconcile_direct(p,&run,!entry.slot_held(&run)?)?;
       if run.status=="done" && let Some(id)=run.detail["project_work"]["project_id"].as_str()
        && let Some(mut progress)=p.snapshots().into_iter().find(|p|p.id==id).and_then(|p|p.direct)
        && progress.pending_save.as_ref().is_some_and(|step|step.run_id==run.id){
        publish_files(&options.state_dir,p,id,&mut progress)?;
        value=serde_json::to_value(entry.ledger.run(&run.id)?)?;
       }
      }
      Ok(value)
     });
     // A configure success must be visible in the snapshot before its receipt
     // is delivered: the UI polls the snapshot right after draining the
     // result, and the loop-tail projection can lag by up to one iteration.
     if configured.is_ok()&&is_configure {
      let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
      if let Err(e)=project_gateways(&gateways,&mut snapshot,&available){push_error(&mut snapshot,error("gateway_snapshot_failed",&e.to_string(),"保留账本并检查实际执行证据"));}
     }
     configured.map_err(|e|error("ssh_gateway_rejected",&format!("{e:#}"),"核对显式Worker配置及保留名额；UNKNOWN不自动重跑，配置成功不表示远端验证"))
    }else if matches!(&request.command,UiCommand::RunAbandon{..}) {
     // A purely local decision: record the human's abandonment, release the slot
     // without exit proof, keep every piece of evidence. No transport.
     let action=(||->Result<Value>{
      let UiCommand::RunAbandon{run_id,reason,force,query_message_id}=request.command else {unreachable!()};
      let owner=if let Ok((worker_id,_entry))=gateway_for_run(&gateways,&run_id){
       let worker_id=worker_id.to_owned();
       // The worker thread is strictly serial: an Abandon queued behind an
       // in-flight exchange would hold the whole command loop. Stopping the
       // running exchange belongs to the cancel path (request_cancel flips the
       // transport flag without the command loop); abandon stays a ledger
       // decision for runs whose exchange has ended.
       if let Ok(cancels)=shared.gateway_cancels.lock() && cancels.contains_key(&worker_id) {
        anyhow::bail!("该 Worker 正在执行任务；请先在项目页取消当前运行，待任务结束（运行行落账）后再放弃");
       }
       Some(match wait_outcome(&mut pool,&worker_id,&live_buffers,&shared,&options.state_dir,&mut deferred_outcomes,
        super::gateway_pool::GatewayCmd::Abandon{actor:Actor::Local("direct-ssh-manager".into()),run_id:run_id.clone(),reason:reason.clone(),force,query_message_id:query_message_id.clone(),now:clock()})? {
        super::gateway_pool::GatewayPayload::ExecDone{run:Some(run),result:Ok(()),..}=>Ok((worker_id,run)),
        super::gateway_pool::GatewayPayload::ExecDone{result:Err(e),..}=>Err(anyhow::anyhow!("{e}")),
        super::gateway_pool::GatewayPayload::Failed{message,..}=>Err(anyhow::anyhow!("{message}")),
        _=>Err(anyhow::anyhow!("unexpected abandon outcome")),
       })
      }else{None};
      let (owner_worker,run)=match owner {
       Some(Ok(pair))=>(Some(pair.0),pair.1),
       Some(Err(e))=>anyhow::bail!("{e}"),
       None=>{
        let run=abandon_history(&options.state_dir,&snapshot,&run_id,&reason,force,query_message_id.as_deref(),clock())?;
        if let Some(view)=snapshot.runs.iter_mut().find(|view|view.run.id==run.id){view.run=redacted_run(run.clone());view.can_abandon=false;}
        snapshot.unfinished=snapshot.runs.iter().filter(|view|view.can_abandon).count();
        (None,run)
       },
      };
      if let Some(p)=projects.as_mut(){reconcile_direct(p,&run,true)?;}
      // B5: an abandoned project run completes the waiting submission on this
      // receipt and frees the pinned worker's slot (queue advance included).
      if run.template=="project-work-v1" && let Some(project)=run.detail["project_work"]["project_id"].as_str().map(str::to_owned) {
       let request_id=shared.live_route.lock().ok().and_then(|route|route.get(&project).map(|(request_id,_)|*request_id))
        .or_else(||pending_starts.get(&project).copied());
       if let Some(request_id)=request_id {
        let value=json!({"run_id":run.id,"status":run.status,"reason":run.detail["reason"],"slot_reserved":false,"project_id":project,
         "document_version":run.detail["project_work"]["document"]["version"],"document_sha256":run.detail["project_work"]["document"]["sha256"]});
        send_result(&tx,request_id,Ok(value),&shared);
       }
       retire_submission(&project,&shared,&mut dispatch_kind,&mut pending_starts);
       if let Some(worker_id)=&owner_worker {
        cancel_sent.remove(worker_id);
        let starts=fleet.slot_released(worker_id);
        if let Some(p)=projects.as_mut() {
         run_queue_starts(&shared,&gateways,&mut fleet,p,&mut dispatch_kind,&mut pending_starts,&tx,starts,&*clock);
        }
       }
      }
      let _=append_diag(&options.state_dir,"run_abandon",&format!("run_id={} status={}",run_id,run.status));
      Ok(serde_json::to_value(&run)?)
     })();
     action.map_err(|e|error("run_abandon_rejected",&format!("{e:#}"),"只有结果未知或取消未决、或无可证明的重试安全的终态任务可以放弃；执行中任务需先取消"))
    }else if matches!(&request.command,UiCommand::ProjectWorkSubmit{..}|UiCommand::Retry{..}) && options.mode==Mode::Real {
     let retrying=matches!(request.command,UiCommand::Retry{..});
     if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear_if_expired(clock());}
     let action=(||->Result<Value>{
      let (project_id,retry)=match request.command {
       UiCommand::ProjectWorkSubmit{project_id}=>(project_id,None),
       UiCommand::Retry{run_id,attempt}=>{
        let run=gateway_for_run(&gateways,&run_id).map_err(|_|anyhow::anyhow!("重新准备 Worker 后在原项目继续开发"))?.1.ledger.run(&run_id)?;
        let id=run.detail["project_work"]["project_id"].as_str().context("not a direct project")?.to_owned();
        (id,Some((run_id,attempt)))
       },_=>unreachable!()
      };
      if projects.is_none(){projects=Some(super::projects::Projects::open(&options.state_dir)?);}
      let projects=projects.as_mut().context("project state unavailable")?;
      if let Ok(mut live)=shared.live.lock(){*live=LiveMailbox::default();}
      let stage_state_dir=options.state_dir.clone();
      let emit=|output| {
       if let super::live_output::LiveOutput::Stage(stage)=&output {
        if stage.stage!="heartbeat" {
         let _=append_diag(&stage_state_dir,"project_stage",&format!("project={} stage={} elapsed_ms={} detail={}",project_id,stage.stage,stage.elapsed_ms,stage.detail));
        }
       }
       if let Ok(mut live)=shared.live.lock(){live.push(LiveOutputEvent{request_id:request.id,project_id:project_id.clone(),output,received_at:std::time::Instant::now(),received_bytes:0,truncated:false});}
       repaint_safely(&repaint);
      };
      let result=submit_confirmed_project_work(&mut options,&shared,&gateways,&mut fleet,&mut pending_starts,&mut dispatch_kind,&mut snapshot,projects,&project_id,request.id,retry,&tx,&*clock);
      match &result {
       Ok(value) if value["status"]=="failed"=>emit(super::live_output::LiveOutput::Error(format!("已确认本步失败，名额已释放；可重试本步。{}",value["reason"].as_str().unwrap_or_default()))),
       Ok(value) if value["status"]=="unknown"=>emit(super::live_output::LiveOutput::Error("任务尚无可准入的终态；保留已有输出，不会自动重跑。".into())),
       Err(e) if e.to_string().contains("物化")=>emit(super::live_output::LiveOutput::Error(format!("{}：{e:#}。检查磁盘后恢复本机产物，无需重新生成。", if retrying { "retry_rejected" } else { "project_work_blocked" }))),
       Err(_)=>emit(super::live_output::LiveOutput::Error("项目提交或输出连接失败；保留已有输出，请查看操作回执。".into())),
       _=>{},
      }
      result
     })();
     action.map_err(|e|error(if retrying{"retry_rejected"}else{"project_work_blocked"},&format!("{e:#}"),
      if e.to_string().contains("物化"){"检查本机产物目录和磁盘空间，恢复产物即可，无需重跑模型"}
      else if retrying{"仅可重试有退出证明且已释放名额的当前步骤；UNKNOWN 不自动重跑"}
      else {"核对 Worker 会话和文档版本；结果未知时先查询或明确放弃，不会自动重跑"}))
    }else if super::projects::is_project_command(&request.command){
     let action=(||->Result<Value>{
      if projects.is_none(){projects=Some(super::projects::Projects::open(&options.state_dir)?);}
      if let UiCommand::ProjectDelete{project_id,force}=&request.command {
       // 删除前暂停：把该项目仍未结束或仍占名额的 project-work run 取消/放弃并释放名额。
       // 非强制模式下暂停失败就中止删除；强制模式忽略暂停失败，仍清空项目与产物。
       let now=clock();
       // 排队中的项目没有可暂停的 run 行，但它的队位与等待中的提交必须随项目
       // 一起退休——否则队列稍后会去启动（或失败）一个已删除的项目。
       if pending_starts.contains_key(project_id) {
        if let Some(request_id)=pending_starts.remove(project_id) {
         send_result(&tx,request_id,Err(error("project_deleted",&format!("项目 {project_id} 已删除；排队中的提交已取消"),"重新创建项目后再次提交")),&shared);
        }
        retire_submission(project_id,&shared,&mut dispatch_kind,&mut pending_starts);
        if let Some(projects)=projects.as_mut() {
         let starts=fleet.retire(project_id);
         run_queue_starts(&shared,&gateways,&mut fleet,projects,&mut dispatch_kind,&mut pending_starts,&tx,starts,&*clock);
        }
       }
       let unresolved:Vec<(String,bool,bool)>=snapshot.runs.iter().filter(|view| view.run.template=="project-work-v1"
        && view.run.detail["project_work"]["project_id"]==project_id.as_str()
        && (!super::store::is_terminal_status(&view.run.status)||view.can_abandon))
        .map(|view|(view.run.id.clone(),view.can_abandon,super::store::is_terminal_status(&view.run.status))).collect();
       for (run_id,can_abandon,terminal) in unresolved {
        let paused=if let Ok((worker_id,_entry))=gateway_for_run(&gateways,&run_id){
         let worker_id=worker_id.to_owned();
         let cmd=if terminal {
          super::gateway_pool::GatewayCmd::Abandon{actor:Actor::Local("direct-ssh-manager".into()),run_id:run_id.clone(),reason:"删除项目前暂停任务".into(),force:false,query_message_id:None,now}
         }else{
          super::gateway_pool::GatewayCmd::UserCancel{actor:Actor::Local("direct-ssh-manager".into()),run_id:run_id.clone(),reason:"删除项目前暂停任务".into(),now}
         };
         match wait_outcome(&mut pool,&worker_id,&live_buffers,&shared,&options.state_dir,&mut deferred_outcomes,cmd) {
          Ok(super::gateway_pool::GatewayPayload::ExecDone{run:Some(run),result:Ok(()),..})=>Ok(run),
          Ok(super::gateway_pool::GatewayPayload::ExecDone{result:Err(e),..})=>Err(anyhow::anyhow!("{e}")),
          Ok(super::gateway_pool::GatewayPayload::Failed{message,..})=>Err(anyhow::anyhow!("{message}")),
          Ok(_)=>Err(anyhow::anyhow!("unexpected pause outcome")),
          Err(e)=>Err(e),
         }
        }else if can_abandon {
         abandon_history(&options.state_dir,&snapshot,&run_id,"删除项目前暂停任务",true,None,now)
        }else{
         Err(anyhow::anyhow!("任务 {run_id} 无法自动暂停"))
        };
        match paused {
         Ok(run)=>{ if let Some(p)=projects.as_mut(){ let _=reconcile_direct(p,&run,true); } }
         Err(e)=>{
          if *force { continue; }
          anyhow::bail!("暂停任务失败（{e:#}）；请先手动取消/放弃，或选择强制清空删除");
         }
        }
       }
       if !*force {
        if let Some(p)=projects.as_mut(){ p.pause_unresolved_actions(project_id)?; }
       }
      }
      projects.as_mut().context("project state unavailable")?.command(request.command)
     })();
     action.map_err(|e|error("project_action_rejected",&e.to_string(),"核对上传版本/审核门槛与项目阻塞原因；未执行的阶段不会标为成功"))
    }else if matches!(&request.command,UiCommand::Decide{run_id,..} if options.mode==Mode::Real||projects.as_ref().is_some_and(|p|p.has_run_link(run_id).unwrap_or(true))){
     // Resolve the project route before LocalRuntime. Real mode never falls
     // back to a fixture, even when the host or exact binding is unavailable.
     if let Some(p)=projects.as_mut().filter(|p|p.host_configured()) {
      if let UiCommand::Decide{run_id,attempt,session,request_id,generation,scope_hash,decision_id}=request.command {
       let decision=super::controller::Decision{run_id,request_id,generation,scope_hash,decision_id};
       p.decide(&decision,attempt,&session,clock()).map_err(|e|error("project_decision_rejected",&e.to_string(),"刷新项目审批并核对 owner、action、attempt、session 及当前授权范围；未排队的决定不会生效"))
      }else{unreachable!()}
     }else{Err(error("project_host_unavailable","项目执行主机不可用；未路由到本地替代","配置并打开对应项目主机后刷新审批；不要启动 fixture 代替真实项目"))}
    }else if matches!(request.command,UiCommand::StartLocal)&&runtime.is_none(){
     if options.mode==Mode::Real {Err(error("real_not_ready","真实 AO/Reason/模型尚未接通；不会启动本地替代","完成真实依赖配置和独立验收后再使用真实模式"))}
     else {
      snapshot.readiness=Readiness::Starting;publish(&shared,&snapshot,&repaint,&mut last);
      match LocalRuntime::open(&options){Ok(local)=>{snapshot.dependencies=vec![DependencyView{id:"native-local-fixture".into(),state:"ready".into(),detail:"本地 Rust 子进程 + 独立 verifier；无真实 AO/Reason/模型".into(),source:"worker opened native ledgers and bundled fixture; not a live probe".into(),observed_at:local.observed_at}];runtime=Some(local);snapshot.readiness=Readiness::Ready;Ok(json!({"state":"ready","simulated":true}))},Err(_)=>{snapshot.readiness=Readiness::NotReady;Err(error("state_unavailable","本地原生状态或固定执行器不可用；未报告启动成功","检查目录权限、模式、同目录单实例锁及同版 aw-cli；不要删除账本绕过错误"))}}
     }
    }else if let Some(local)=runtime.as_mut(){local.command(request.command,clock()).map_err(|_|error("action_rejected","核心拒绝此操作；未报告成功","刷新实际状态并核对所属任务、attempt、session、审批范围及退出证据"))}
    else{Err(error("not_started","尚未启动本地体验，或真实模式尚未就绪","显式启动本地体验；真实模式不会自动回退"))};
    if let Err(e)=&result{push_error(&mut snapshot,e.clone());}
    // GatewayConfigure is the one command whose effects are fully projected into
    // the worker snapshot inside the request branch (project_gateway above), so
    // its receipt must imply that projection is published: publish BEFORE the
    // receipt, or a drain-then-snapshot reader races the loop-tail publish
    // (proven by the flaky rust_gateway_manager background_service failure).
    // Other commands deliberately do NOT publish here: StartLocal sets readiness
    // early but the actor/runs projection happens at loop tail, so an early
    // publish would expose Ready without the actor (proven by the rust_service
    // reopen failure); project commands rely on receipt-carried contracts with a
    // deliberately stale published snapshot (rust_projects negative control).
    if project_receipt {
        if let Some(p)=projects.as_ref(){snapshot.projects=p.snapshots();}
        if !gateways.is_empty(){
            let available=|worker_id:&str|shared.credentials.lock().map(|c|c.is_available_for(worker_id)).unwrap_or(false);
            if let Err(e)=project_gateways(&gateways,&mut snapshot,&available){push_error(&mut snapshot,error("gateway_snapshot_failed",&e.to_string(),"请核对本地账本"));}
        }
        publish(&shared,&snapshot,&repaint,&mut last);
    } else if is_configure && result.is_ok() {
        publish(&shared,&snapshot,&repaint,&mut last);
    }
    // A result credit was reserved before acceptance. At most BOUND results can be outstanding.
    if tx.try_send(CommandResult{request_id:request.id,result}).is_err(){shared.stop.store(true,Ordering::Release);}
    repaint_safely(&repaint);
   },
   Err(mpsc::RecvTimeoutError::Disconnected)=>{shared.stop.store(true,Ordering::Release);},
   Err(mpsc::RecvTimeoutError::Timeout)=>{if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear_if_expired(clock());}},
  }
  // B5 runner: live buffers first (live_route still maps in-flight projects),
  // then deferred outcomes received while a gateway command was blocking,
  // then fresh pooled outcomes.
  drain_worker_live(&shared,&options.state_dir,&mut live_buffers);
  for outcome in std::mem::take(&mut deferred_outcomes) {
   handle_outcome(&options,&shared,&*clock,&mut gateways,&mut fleet,&mut dispatch_kind,&mut pending_starts,&mut cancel_sent,&tx,&mut snapshot,&mut projects,outcome);
  }
  while let Some(outcome)=pool.try_recv() {
   handle_outcome(&options,&shared,&*clock,&mut gateways,&mut fleet,&mut dispatch_kind,&mut pending_starts,&mut cancel_sent,&tx,&mut snapshot,&mut projects,outcome);
  }
  if !shared.stop.load(Ordering::Acquire){if let Some(local)=runtime.as_mut(){
   if pump_local(&mut local.control.store,&mut local.runner,&mut local.ao,clock()).is_err(){snapshot.readiness=Readiness::NotReady;push_error(&mut snapshot,error("lifecycle_error","本地执行或持久化失败；未推断退出或释放名额","查看保留的任务状态并人工核对；不要自动重跑 UNKNOWN 任务"));}
   if local.project(&mut snapshot,clock()).is_err(){snapshot.readiness=Readiness::NotReady;push_error(&mut snapshot,error("snapshot_error","核心状态读取失败；保留上次快照","停止操作并检查状态目录；上次快照不代表当前进度"));}
  }}
  // Replace durable project cards on every refresh; stale scope must not stay
  // actionable after an error, expiry, decision, or revoked workflow binding.
  snapshot.approvals.retain(|approval|approval.simulated&&runtime.is_some());
  if let Some(p)=projects.as_mut(){
   if p.host_configured(){
    match p.node_readiness(clock()) {
     Ok(nodes)=>{snapshot.nodes=nodes.into_iter().map(|node|NodeView{id:node.id,address:node.address,used:node.used,slots:node.slots,admitted:node.admitted,healthy:node.healthy,draining:node.draining,source:if node.verified{"signed readiness probe/ready matched current node, deployment, address, epoch and capability".into()}else{"configured real node; readiness not verified or expired".into()},observed_at:node.observed_at}).collect();snapshot.readiness=if !snapshot.nodes.is_empty()&&snapshot.nodes.iter().all(|node|node.healthy){Readiness::Ready}else{Readiness::NotReady};for project in &mut snapshot.projects{if snapshot.readiness!=Readiness::Ready&&!project.blockers.iter().any(|blocker|blocker.contains("readiness")){project.blockers.push("真实节点未通过当前签名 readiness probe/ready；配置有效不等于可派工".into());project.can_split=false;project.can_start=false;project.can_test=false;project.can_repair=false;}}}
     Err(_)=>{snapshot.readiness=Readiness::NotReady;push_error(&mut snapshot,error("readiness_unavailable","真实节点 readiness 尚未验证或状态读取失败；未允许新派工","检查当前 probe/ready、部署、地址、attempt/epoch、有效期和模板能力；不释放既有名额"));}
    }
   }
   if p.host_configured()&&p.tick().is_err(){snapshot.readiness=Readiness::NotReady;for node in &mut snapshot.nodes{node.healthy=false;node.source="project transport unavailable; readiness invalidated".into();}push_error(&mut snapshot,error("project_execution_pending","项目执行端口或结果暂不可用；账本保留，未推断完成或释放名额","刷新核对项目阻塞原因；不要自动重派 UNKNOWN 动作"));}
   match p.approvals(clock()) {
    Ok(approvals)=>snapshot.approvals.extend(approvals),
    Err(_)=>push_error(&mut snapshot,error("project_approvals_unavailable","项目审批读取失败；已移除上次项目审批卡片","保留账本并刷新对应主机；未读取到审批不代表任务完成"))
   }
   snapshot.projects=p.snapshots();if snapshot.readiness!=Readiness::Ready{for project in &mut snapshot.projects{let blocker="真实节点未通过当前签名 readiness probe/ready；配置有效不等于可派工";if !project.blockers.iter().any(|existing|existing==blocker){project.blockers.push(blocker.into());}project.can_split=false;project.can_start=false;project.can_test=false;project.can_repair=false;}}snapshot.unfinished=runtime.as_ref().map_or_else(||snapshot.runs.iter().filter(|r|r.can_abandon).count(),|_|snapshot.unfinished)+p.unfinished();
  }
  // Re-project when the fleet has workers OR when the last published list
  // still carries entries the map no longer has (a replacement removed the
  // last worker): the empty fleet must be published, not left stale. The old
  // in-handler alias clearing masked this; B7 removed the alias.
  if !gateways.is_empty() || !snapshot.gateways.is_empty() {
   let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
   if let Err(e)=project_gateways(&gateways,&mut snapshot,&available) {push_error(&mut snapshot,error("gateway_snapshot_failed",&e.to_string(),"保留账本并检查实际执行证据"));}
  }
  // B6 UI projection: the FIFO queue's waiting projects, refreshed every tick
  // so a queue pop (slot freed) clears the hint on the same cadence.
  snapshot.queued_projects=pending_starts.keys().cloned().collect();
  // Remote sessions live in the GUI process; their ledger rows live in the
  // unified store. Reconcile both directions every tick: admit/stream/mirror
  // on the way in, project rows on the way out. Reconcile writes nothing when
  // no session is live; a ledger is only opened for real sessions.
  if let Some(sessions)=shared.remote_sessions.as_ref(){
   if !sessions.views().is_empty()&&projects.is_none(){
    match super::projects::Projects::open(&options.state_dir){Ok(p)=>projects=Some(p),Err(e)=>push_error(&mut snapshot,error("remote_ledger_unavailable",&format!("{e:#}"),"保留状态目录并检查权限；远端会话未写入统一账本"))}
   }
   if let Some(p)=projects.as_mut(){
    if let Err(e)=super::remote_ledger::reconcile(sessions,p.ledger(),clock()){push_error(&mut snapshot,error("remote_reconcile_failed",&format!("{e:#}"),"保留账本与本地会话；未推断会话退出"))}
   }
  }
  snapshot.remote_sessions=match projects.as_mut().map(|p|super::remote_ledger::project_remote_sessions(p.ledger())).unwrap_or_else(||Ok(Vec::new())){
   Ok(views)=>views,
   Err(e)=>{push_error(&mut snapshot,error("remote_sessions_unavailable",&format!("{e:#}"),"保留账本并检查状态目录；会话页保持上次快照"));Vec::new()}
  };
  publish(&shared,&snapshot,&repaint,&mut last);
 }
}

/// Append one manager-local diagnostic line to `<state_dir>/manager-diag.log`.
/// Shape: `<unix_ts>\t<event>\t<detail>` — ids, statuses and paths only, never
/// secrets. Tabs/newlines in event or detail are rejected so a field value can
/// never forge extra lines or extra columns.
pub fn append_diag(state_dir:&Path,event:&str,detail:&str)->Result<()> {
 ensure!(!event.is_empty()&&event.chars().all(|c|c.is_ascii_alphanumeric()||c=='_'||c=='-'),"diag event must be a plain token");
 ensure!(!event.contains('\t')&&!detail.contains('\t')&&!event.contains('\n')&&!detail.contains('\n')&&!detail.contains('\r'),"diag fields must not contain tabs or newlines");
 // Real-mode managers never create --state-dir at startup (Projects::open is
 // read-only; only materialize_artifact_package builds it after a done run),
 // so the first diag lines of a session are written before the dir exists.
 // Create it here: diagnostics must survive, not drop silently via `let _ =`.
 std::fs::create_dir_all(state_dir)?;
 let now=clock();
 let line=format!("{now}\t{event}\t{detail}\n");
 let mut file=std::fs::OpenOptions::new().create(true).append(true).open(state_dir.join("manager-diag.log"))?;
 file.write_all(line.as_bytes())?;Ok(())
}

fn skill_failure(error:super::skills::SkillError)->anyhow::Error{anyhow::anyhow!("{}: {}",error.code,error.detail)}
/// A project binding must name a project the manager already holds; the store
/// root is the shared state dir, so an unknown id would otherwise create an
/// orphan `<state>/projects/<id>/skills.json` injection never reads.
fn known_project(projects:&mut Option<super::projects::Projects>,state:&Path,project_id:&str)->Result<String>{
 let id=uuid::Uuid::parse_str(project_id).context("项目标识必须是 UUID")?.to_string();
 if !state.join("project-workflow/controller.sqlite").is_file(){anyhow::bail!("项目不存在");}
 if projects.is_none(){*projects=Some(super::projects::Projects::open(state)?);}
 ensure!(projects.as_ref().is_some_and(|projects|projects.snapshots().iter().any(|project|project.id==id)),"项目不存在");
 Ok(id)
}
/// The manager-local skill commands (T7e). Import parses one bounded ZIP from
/// a local path; the store, not this function, owns every bundle rule. Detail
/// and preview read through the verified reader, so a tampered file is refused
/// instead of displayed. Deletion is refused while a project binds the version.
/// Execute one manual remote-session command against the local ledger and the
/// in-process PTY runtime. Terminal runs are rejected before any runtime call;
/// a manual query on a live session is read-only, and the terminal outcomes it
/// observes (exited / not_found / unknown) are written straight into the
/// ledger. A manual reconnect is one synchronous attach — the command text is
/// never executed again.
pub fn remote_session_command(store:&mut Store,sessions:&super::remote_sessions::RemoteSessions,command:UiCommand,now:u64)->Result<Value>{
 remote_session_command_with(store,sessions,command,now,&|id|sessions.query_remote(id))
}
/// Injectable-query variant of [`remote_session_command`]: production passes
/// the real runtime query, tests pass a synthetic report. The Query exited
/// ruling matches the reconnect driver (`resolve_tail_evidence`): a simple
/// task's verdict comes from the pane tail — the report's own exit code is
/// the wrap's `sleep` status, not the task's, and a done verdict demands the
/// diff digest (spec §5.4). Interactive sessions keep the bare transition.
pub fn remote_session_command_with(store:&mut Store,sessions:&super::remote_sessions::RemoteSessions,command:UiCommand,now:u64,query:&dyn Fn(&str)->Result<super::remote_sessions::QueryReport>)->Result<Value>{
 let run_id=match &command{
  UiCommand::RemoteSessionQuery{run_id}|UiCommand::RemoteSessionReconnect{run_id}|UiCommand::RemoteSessionAbandon{run_id,..}=>run_id.clone(),
  _=>anyhow::bail!("not a remote session command"),
 };
 let row=store.remote_session_row(&run_id)?;
 let run=store.run(&row.run_id)?;
 ensure!(!super::store::is_terminal_status(&run.status),"remote session run is already terminal ({})",run.status);
 match command{
  UiCommand::RemoteSessionQuery{..}=>{
   let report=query(&row.session_id)?;
   let status=match report.state.as_str(){
    "exited"=>if row.mode=="simple_task"{
     match super::remote_ledger::resolve_tail_evidence(&row,&report.tail,store,now)?{
      Some(_)=>store.run(&row.run_id)?.status,
      None=>{
       // The dead pane's content cannot change: latch and park once,
       // exactly like the reconnect driver's evidence-less branch.
       store.set_remote_non_reattachable(&row.run_id,now)?;
       store.remote_session_transition(&row.run_id,"unknown",row.remote_session_id.as_deref(),None,now)?.status
      }
     }
    }else{
     store.remote_session_transition(&row.run_id,"exited",row.remote_session_id.as_deref(),report.exit_code,now)?.status
    },
    "not_found"=>store.remote_session_transition(&row.run_id,"unknown",row.remote_session_id.as_deref(),None,now)?.status,
    "unknown"=>{store.set_remote_non_reattachable(&row.run_id,now)?;store.remote_session_transition(&row.run_id,"unknown",row.remote_session_id.as_deref(),None,now)?.status}
    _=>run.status.clone(),
   };
   Ok(json!({"run_id":row.run_id,"state":report.state,"exit_code":report.exit_code,"tail":report.tail,"run_status":status}))
  }
  UiCommand::RemoteSessionReconnect{..}=>{
   sessions.attach(&row.session_id)?;
   let run=store.remote_session_transition(&row.run_id,"running",row.remote_session_id.as_deref(),None,now)?;
   store.remote_session_reconnected(&row.run_id,now)?;
   Ok(json!({"run_id":row.run_id,"state":"running","run_status":run.status}))
  }
  UiCommand::RemoteSessionAbandon{reason,..}=>{
   let run=store.abandon_remote_run(&Actor::Local(super::remote_ledger::REMOTE_SESSIONS_ACTOR.into()),&row.run_id,&reason,now)?;
   // The session runtime may not hold this entry (restored rows, restart);
   // the ledger is already terminal so a failed stop is harmless.
   let _=sessions.stop(&row.session_id);
   Ok(serde_json::to_value(&run)?)
  }
  _=>unreachable!("remote session command dispatch"),
 }
}

fn skill_command(state:&Path,projects:&mut Option<super::projects::Projects>,command:UiCommand,now:u64)->Result<Value>{
 use super::skills;
 let root=state;
 match command {
  UiCommand::SkillsList=>Ok(json!({"skills":skills::list(root).map_err(skill_failure)?.iter().map(skills::SkillRecord::view).collect::<Vec<_>>()})),
  UiCommand::SkillDetail{id}=>{
   let record=skills::get(root,&id).map_err(skill_failure)?.with_context(||format!("{id} 不在技能库中"))?;
   let mut view=record.view();
   view["skill_md"]=Value::String(skills::preview_text(skills::skill_md(root,&record).map_err(skill_failure)?.as_bytes()));
   Ok(json!({"skill":view}))
  }
  UiCommand::SkillImport{path}=>{
   let mut raw=Vec::new();
   std::fs::File::open(&path)?.take(skills::SKILL_UPLOAD_LIMIT as u64+1).read_to_end(&mut raw)?;
   ensure!(!raw.is_empty(),"ZIP 为空");
   ensure!(raw.len()<=skills::SKILL_UPLOAD_LIMIT,"ZIP 超过 8 MiB");
   let bundle=super::skill_package::parse_zip(&raw).map_err(skill_failure)?;
   let source=path.file_name().and_then(|name|name.to_str()).unwrap_or("zip-upload").to_owned();
   let record=skills::import(root,&bundle,&source,now).map_err(skill_failure)?;
   Ok(json!({"skill":record.view()}))
  }
  UiCommand::SkillDelete{id}=>{
   // The in-use check lives inside `skills::delete`, so no bind can slip between
   // a separate check here and the removal.
   let deleted=skills::delete(root,&id).map_err(skill_failure)?;
   ensure!(deleted,"{id} 不在技能库中");
   Ok(json!({"deleted":true}))
  }
  UiCommand::ProjectSkills{project_id}=>{
   let id=known_project(projects,root,&project_id)?;
   let binding=skills::load_binding(&root.join("projects").join(&id).join("skills.json")).map_err(skill_failure)?;
   Ok(json!({"skills":binding}))
  }
  UiCommand::ProjectSkillsBind{project_id,skills:requested}=>{
   let id=known_project(projects,root,&project_id)?;
   let requested:Vec<skills::ProjectSkillRef>=requested.into_iter().map(|(id,confirm_private)|skills::ProjectSkillRef{id,confirm_private}).collect();
   let bound=skills::bind_project(root,&root.join("projects").join(&id).join("skills.json"),&requested).map_err(skill_failure)?;
   Ok(json!({"skills":bound}))
  }
  _=>anyhow::bail!("not a skill command"),
 }
}

/// Send one command to a worker thread and wait for its matching outcome.
/// Unrelated outcomes that arrive meanwhile are parked in `deferred`; the
/// runner consumes them after the command returns (the command loop is the
/// only runner while it is blocked here, so nothing is lost). Live buffers
/// keep draining on the loop tail, so the UI keeps moving while this blocks.
fn wait_outcome(pool:&mut super::gateway_pool::GatewayPool,worker_id:&str,
 live_buffers:&std::collections::HashMap<String,Arc<Mutex<Vec<super::live_output::LiveOutput>>>>,
 shared:&Shared,state_dir:&Path,deferred:&mut Vec<super::gateway_pool::GatewayOutcome>,
 cmd:super::gateway_pool::GatewayCmd)->Result<super::gateway_pool::GatewayPayload> {
 let Some(handle)=pool.handle(worker_id) else {anyhow::bail!("Worker {worker_id} 的线程不存在；请重新准备该 Worker")};
 handle.send(cmd).map_err(|_|anyhow::anyhow!("Worker {worker_id} 的线程已停止"))?;
 loop {
  drain_worker_live(shared,state_dir,live_buffers);
  if shared.stop.load(Ordering::Acquire) {
   // A stop must not abandon the exchange mid-air: the stop branch has
   // already flipped this worker's transport cancel flag, and real
   // transports poll it every 10 ms, so the exchange unwinds on its own and
   // the run reaches its ledger row. Dropping the wait here would leave the
   // in-flight run recorded nowhere (its row is written by the worker
   // thread, not the service), so keep draining until the outcome lands.
   let _=pool.request_cancel(worker_id);
  }
  match pool.try_recv() {
   Some(outcome) if outcome.worker_id==worker_id => {
    // StartupReconcile's `run:None + Ok(())` carries no command identity. If
    // it lands between a command frame and its response it would be mistaken
    // for that answer (e.g. an abandon of a run that is actually still
    // in-flight). It is the only None+Ok producer; skip it and keep waiting.
    if matches!(&outcome.payload, super::gateway_pool::GatewayPayload::ExecDone{run:None,result:Ok(()),..}) { continue; }
    return Ok(outcome.payload);
   }
   Some(other)=>deferred.push(other),
   None=>std::thread::sleep(Duration::from_millis(5)),
  }
 }
}

/// Take one dispatch lease for `worker_id` (expiry checked first).
/// No expiry sweep here on purpose: every command branch already sweeps with
/// the service's injected clock before reaching a dispatch, and this function
/// only sees the real-time `clock()`, which would wrongly expire buckets
/// written under a test clock (a lease the branch just proved available).
fn lease_for(shared:&Shared,worker_id:&str)->Result<super::session_credentials::CredentialLease> {
 let credentials=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?;
 credentials.take_for_dispatch_for(worker_id).context("gateway credential unavailable; launch with --gateway-key-stdin")
}

#[allow(clippy::too_many_arguments)]
fn gateway_command(options:&mut ServiceOptions,shared:&Shared,
 gateways:&mut std::collections::BTreeMap<String,WorkerGateway>,
 pool:&mut super::gateway_pool::GatewayPool,
 outcome_tx:&std::sync::mpsc::Sender<super::gateway_pool::GatewayOutcome>,
 live_buffers:&mut std::collections::HashMap<String,Arc<Mutex<Vec<super::live_output::LiveOutput>>>>,
 snapshot:&mut AppSnapshot,command:UiCommand,factory:&Arc<dyn GatewayTransportFactory>,
 repaint:&Arc<dyn Fn()+Send+Sync>,
 deferred:&mut Vec<super::gateway_pool::GatewayOutcome>)->Result<Value> {
 ensure!(options.mode==Mode::Real,"direct SSH requires explicit real mode");
 let spawn_thread=|pool:&mut super::gateway_pool::GatewayPool,live_buffers:&mut std::collections::HashMap<String,Arc<Mutex<Vec<super::live_output::LiveOutput>>>>,path:&Path,preflight:bool|->Result<WorkerGateway> {
  let manager=super::ssh_manager::SshManager::open(path)?;
  let (config,ledger)=super::ssh_manager::SshManager::read_ledger(path)?;
  let worker_id=config.worker_id.clone();
  let live=Arc::new(Mutex::new(Vec::new()));
  let handle=pool.spawn(&worker_id,manager,outcome_tx.clone(),live.clone(),Arc::clone(repaint),Arc::clone(factory));
  live_buffers.insert(worker_id.clone(),live);
  Ok(WorkerGateway{handle,ledger,config,preflight_passed:preflight})
 };
 match command {
  UiCommand::GatewayConfigure{config_path}=>{
   ensure!(!snapshot.runs.iter().any(|v|v.can_abandon),"上次会话仍有占位任务");
   ensure!(gateways.is_empty(),"gateway already configured; restart before changing pinned configuration");
   (shared.before_publication)();
   let publication=PublicationGuard::try_new(shared)?;
   let entry=spawn_thread(pool,live_buffers,&config_path,false)?;
   let worker_id=entry.config.worker_id.clone();
   let config=entry.config.clone();
   gateways.insert(worker_id.clone(),entry);
   let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
   let mut projected=snapshot.clone();
   project_gateways(gateways,&mut projected,&available)?;
   let result=json!({"worker_id":worker_id,"remote_verified":false,"state":"config_only"});
   let _=append_diag(&options.state_dir,"gateway_configured",&format!("worker={} artifact={}",worker_id,&config.artifact_sha256[..8]));
   *snapshot=projected.clone();publish_snapshot(shared,&projected);drop(publication);Ok(result)
  }
  UiCommand::GatewayDispatch{worker_id}=>{
   let _=gateways.get(&worker_id).context("explicit SSH worker configuration required")?;
   (shared.before_work_registration)();
   let _in_flight=InFlightGuard::try_new(shared)?;
   let lease=lease_for(shared,&worker_id)?;
   match wait_outcome(pool,&worker_id,live_buffers,shared,&options.state_dir,deferred,super::gateway_pool::GatewayCmd::SumDispatch{lease,now:clock()})? {
    super::gateway_pool::GatewayPayload::Queried{report}=>{
     let _=append_diag(&options.state_dir,"dispatch_result",&format!("run_id={} status={}",report["run_id"].as_str().unwrap_or("?"),report["status"].as_str().unwrap_or("?")));
     Ok(report)
    }
    super::gateway_pool::GatewayPayload::Failed{message,..}=>anyhow::bail!("{message}"),
    _=>anyhow::bail!("unexpected sum dispatch outcome"),
   }
  }
  UiCommand::RunQuery{run_id}=>{
   // Read-only: never writes the run or enqueues anything. Uses the same worker
   // credential the dispatch used; a query is a short new exchange.
   let (worker_id,_entry)=gateway_for_run(gateways,&run_id).map_err(|_|anyhow::anyhow!("explicit SSH worker configuration required"))?;
   let worker_id=worker_id.to_owned();
   // The worker thread is strictly serial: a Query queued behind an in-flight
   // exchange would hold the whole command loop for the exchange's duration.
   // The cancel-flag map has an entry exactly while an exchange runs, so it
   // answers immediately with the live panel as the mid-flight source of truth.
   if let Ok(cancels)=shared.gateway_cancels.lock() && cancels.contains_key(&worker_id) {
    anyhow::bail!("该 Worker 正在执行任务；任务期间的查询不可用，实时输出面板可见当前进度；任务结束（运行行落账）后再查询");
   }
   let lease=lease_for(shared,&worker_id)?;
   match wait_outcome(pool,&worker_id,live_buffers,shared,&options.state_dir,deferred,super::gateway_pool::GatewayCmd::Query{run_id:run_id.clone(),lease,now:clock()})? {
    super::gateway_pool::GatewayPayload::Queried{report}=>{
     let _=append_diag(&options.state_dir,"run_query",&format!("run_id={} outcome={}",run_id,report["query"]["outcome"].as_str().unwrap_or("?")));
     Ok(report)
    }
    super::gateway_pool::GatewayPayload::Failed{message,..}=>anyhow::bail!("{message}"),
    _=>anyhow::bail!("unexpected query outcome"),
   }
  }
  UiCommand::RunTakeover{run_id,query_message_id}=>{
   // Query, then -- when the worker's ledger is terminal but its frames are
   // still its own words -- fetch those frames and replay them through the same
   // admission the live path uses. A running state is adopted with a bounded
   // lease. Never constructs a `start`.
   let (worker_id,_entry)=gateway_for_run(gateways,&run_id).map_err(|_|anyhow::anyhow!("explicit SSH worker configuration required"))?;
   let worker_id=worker_id.to_owned();
   // Same serial-thread rule as RunQuery: takeover waits for the worker's
   // exchange to finish instead of freezing the command loop behind it.
   if let Ok(cancels)=shared.gateway_cancels.lock() && cancels.contains_key(&worker_id) {
    anyhow::bail!("该 Worker 正在执行任务；任务期间的接管不可用；任务结束（运行行落账）后再接管");
   }
   let lease=lease_for(shared,&worker_id)?;
   let run=match wait_outcome(pool,&worker_id,live_buffers,shared,&options.state_dir,deferred,super::gateway_pool::GatewayCmd::Takeover{run_id:run_id.clone(),query_message_id,lease,now:clock()})? {
    super::gateway_pool::GatewayPayload::ExecDone{run:Some(run),..}=>run,
    super::gateway_pool::GatewayPayload::Failed{message,..}=>anyhow::bail!("{message}"),
    _=>anyhow::bail!("unexpected takeover outcome"),
   };
   let _=append_diag(&options.state_dir,"run_takeover",&format!("run_id={} status={}",run_id,run.status));
   Ok(serde_json::to_value(&run)?)
  }
  UiCommand::RunAbandon{..}=>anyhow::bail!("run_abandon is not a gateway transport command"),
  UiCommand::GatewayDispatchProject{worker_id,doc_path}=>{
   let _=gateways.get(&worker_id).context("explicit SSH worker configuration required")?;
   // Read the confirmed design document from an explicit operator path only.
   let raw=std::fs::read(&doc_path).with_context(||format!("文档读取失败: {}",doc_path.display()))?;
   ensure!(!raw.is_empty(),"文档为空；project-work 派工需要已确认的设计文档");
   ensure!(raw.len()<=65536,"文档超过 64KiB 上限；过大文档请拆分后重新派工");
   let text=String::from_utf8(raw).context("文档必须为 UTF-8 文本")?;
   (shared.before_work_registration)();
   let _in_flight=InFlightGuard::try_new(shared)?;
   let lease=lease_for(shared,&worker_id).map_err(|error|{
    let pools=shared.credentials.lock().map(|credentials|format!("{credentials:?}")).unwrap_or_else(|_|"poisoned".into());
    let _=append_diag(&options.state_dir,"dispatch_lease_failed",&format!("worker={worker_id} pools={pools}"));
    error
   })?;
   ensure!(lease.has_model_token(),"model token unavailable; launch with framed --gateway-key-stdin (key + token)");
   let document=super::project_work::ConfirmedDocument{version:1,sha256:encode_sha256(text.as_bytes()),text};
   let tasks=vec![super::project_work::WorkTask{id:"impl-page".into(),title:"实现设计静态页".into(),description:"按设计文档生成静态文件（index.html、css/style.css、js/data.js、js/app.js）".into(),acceptance:"产物包含设计文档要求的稳定选择器与交互；总大小 ≤16KB".into(),depends_on:vec![],review:"approved".into(),reason:None}];
   let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:"doc-project".into(),action_id:"a1".into(),stage:super::project_work::ProjectStage::Develop,document,tasks,target_task:Some("impl-page".into()),repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]};
   let action_id=work.action_id.clone();
   match wait_outcome(pool,&worker_id,live_buffers,shared,&options.state_dir,deferred,super::gateway_pool::GatewayCmd::DispatchProject{actor:Actor::Local("direct-ssh-manager".into()),work,lease,now:clock()})? {
    super::gateway_pool::GatewayPayload::ExecDone{run:Some(run),result:Ok(()),..}=>{
     let entry=gateways.get(&worker_id).context("explicit SSH worker configuration required")?;
     let released=entry.slot_held(&run).unwrap_or(true);
     let mut value=json!({"run_id":run.id,"status":run.status,"reason":run.detail["reason"],"slot_reserved":released});
     let _=append_diag(&options.state_dir,"dispatch_result",&format!("run_id={} status={} project=doc-project",run.id,run.status));
     if value["status"]=="done" {
      if let Some(package)=run.detail.get("report").and_then(|report|report.get("artifact")) {
       let target=options.state_dir.join("artifacts").join(&run.id);
       match super::owner_project::materialize_artifact_package(package,&target) {
        Ok(written)=>{annotate_via_handle(entry,&run.id,["artifact_files","artifact_dir"],&json!({"artifact_dir":target.display().to_string(),"artifact_files":written}));value["artifact_dir"]=json!(target.display().to_string());value["artifact_files"]=json!(written);let _=append_diag(&options.state_dir,"artifact_materialized",&format!("run_id={} files={}",run.id,written.len()));}
        Err(error)=>{let _=append_diag(&options.state_dir,"artifact_error",&format!("run_id={} error={}",run.id,error.root_cause()));value["artifact_error"]=json!(format!("{error:#}"));}
       }
      }
     }
     let _=action_id;
     Ok(value)
    }
    super::gateway_pool::GatewayPayload::ExecDone{result:Err(error),..}=>anyhow::bail!("{error}"),
    super::gateway_pool::GatewayPayload::Failed{message,..}=>anyhow::bail!("{message}"),
    _=>anyhow::bail!("unexpected project dispatch outcome"),
   }
  }
  _=>anyhow::bail!("not a gateway command"),
 }
}

fn encode_sha256(bytes:&[u8])->String { use sha2::Digest; hex::encode(sha2::Sha256::digest(bytes)) }

fn provisioning_file_facts(output_dir:&std::path::Path,config:&super::ssh_gateway::SshGatewayConfig)->Vec<RemoteFileFact> {
 let mut files=vec![RemoteFileFact{name:"aw-cli".into(),bytes:config.artifact_bytes,sha256:config.artifact_sha256.clone()}];
 if let (Some(sha256),Some(bytes))=(config.remote_library_sha256.clone(),config.remote_library_bytes) {
  files.push(RemoteFileFact{name:"libsqlite3.so.0".into(),bytes,sha256});
 }
 for name in ["worker.json","model-endpoint.json","protocol.key"] {
  if let Ok(bytes)=std::fs::read(output_dir.join(name)) {
   files.push(RemoteFileFact{name:name.into(),bytes:bytes.len() as u64,sha256:encode_sha256(&bytes)});
  }
 }
 files
}

fn publish_files(state:&Path, projects:&mut super::projects::Projects, project_id:&str,
 progress:&mut super::direct_work::Progress) -> Result<Value> {
 let saved=progress.materialize(projects,state,project_id).inspect_err(|e|{
  let _=append_diag(state,"artifact_error",&format!("project={project_id} error={}",e.root_cause()));
 }).context("已准入，产物尚未物化；可从本机恢复")?;
 let _=saved["run_id"].as_str().context("missing completed run")?;
 let _=append_diag(state,"artifact_materialized",&format!("run_id={} files={}",saved["run_id"].as_str().unwrap_or("?"),progress.artifact_files.len()));
 Ok(saved)
}

/// Fire-and-forget ledger annotation on the worker thread that owns the
/// manager (B5): the service side never writes the worker ledger directly.
fn annotate_via_handle(entry:&WorkerGateway,run_id:&str,keys:[&str;2],saved:&serde_json::Value) {
 for key in keys { let _=entry.handle.send(super::gateway_pool::GatewayCmd::Annotate{run_id:run_id.to_owned(),key:key.into(),value:saved[key].clone()}); }
}

fn reconcile_direct(projects:&mut super::projects::Projects,run:&Run,released:bool)->Result<()> {
 let work=&run.detail["project_work"];
 let Some(id)=work["project_id"].as_str() else{return Ok(())};
 let Some(mut progress)=projects.snapshots().into_iter().find(|p|p.id==id).and_then(|p|p.direct) else{return Ok(())};
 if !progress.active.as_ref().is_some_and(|a|work["action_id"]==*a) {return Ok(());}
 // §8: a pre-P3 checkpoint cannot be reconciled against the single-file plan.
 // Release the local cursor only; the next submit starts the new plan afresh.
 if progress.contract_version!=super::direct_work::CONTRACT_VERSION {
  if released {
   progress.active=None;
   projects.save_direct(id,progress)?;
  }
  return Ok(());
 }
 if released {
  match run.status.as_str(){
   "done"=>progress.admit(projects,run)?,
   "abandoned"|"cancelled"=>{
    progress.active=None;
    if progress.failed.as_ref().is_some_and(|failure|failure.run_id==run.id){
     progress.failed=None;
    }
    projects.save_direct(id,progress)?;
   },
   "failed"=>{
    // §6.4/§6.9: a failure with exit proof is a finished step (step_failed),
    // not an unknown slot holder. `owner_admission` only exists on admitted
    // artifact reports, so requiring it here stranded every failed model call.
    ensure!(run.detail["retry_safe"]==true,"失败缺少退出证明；只能放弃任务");
    progress.fail(projects,run)?;
   },
   _=>anyhow::bail!("任务状态与名额释放记录不一致"),
  }
 }
 Ok(())
}

/// §6.3-A automatic retry: only a proven, classified-retryable failure of the
/// current step, and only while that step still has a non-human attempt left.
fn auto_retry_allowed(progress:&super::direct_work::Progress,run:&Run)->bool{
 let Some(failure)=&progress.failed else{return false};
 let step=progress.completed.len()+1;
 let attempts=progress.step_attempts.get(&format!("step-{step}")).copied().unwrap_or(0);
 if attempts>=super::direct_work::MAX_STEP_ATTEMPTS
  || progress.project_requests>=super::direct_work::MAX_PROJECT_REQUESTS {return false}
 let code=failure.code.as_deref().unwrap_or("internal");
 let detail=run.detail["reason"].as_str().unwrap_or_default();
 matches!(super::child_failure::classify_retry(code,detail,progress.previous_failure_code.as_deref()),
  super::child_failure::RetryClass::Retryable)
}

/// B5: how the current dispatch came about. Fresh submissions and queue starts
/// allow the one automatic §6.3-A retry; explicit Retry commands and the
/// automatic retry itself do not — a retry chain must stay bounded.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
enum DispatchKind { Fresh, Explicit, Chained }

/// Push every buffered worker output into the shared live mailbox, routed by
/// live_route (project → (request_id, worker)). The runner and wait_outcome
/// both call this, so a buffer never holds more than one poll of events.
fn drain_worker_live(shared:&Shared,state_dir:&Path,live_buffers:&std::collections::HashMap<String,Arc<Mutex<Vec<super::live_output::LiveOutput>>>>) {
 let routes=shared.live_route.lock().ok().map(|route|route.iter().map(|(project,(request_id,worker))|(project.clone(),*request_id,worker.clone())).collect::<Vec<_>>()).unwrap_or_default();
 for (worker_id,buffer) in live_buffers.iter() {
  let drained:Vec<super::live_output::LiveOutput>=buffer.lock().map(|mut buffer|std::mem::take(&mut *buffer)).unwrap_or_default();
  if drained.is_empty(){continue;}
  let route=routes.iter().find(|(_,_,worker)|worker==worker_id);
  let request_id=route.map(|(_,id,_)|*id).unwrap_or(0);
  let project=route.map(|(project,_,_)|project.clone()).unwrap_or_default();
  if let Ok(mut live)=shared.live.lock(){
   for output in drained {
    if let super::live_output::LiveOutput::Stage(stage)=&output {
     if stage.stage!="heartbeat" {
      let _=append_diag(state_dir,"project_stage",&format!("worker={worker_id} stage={} elapsed_ms={} detail={}",stage.stage,stage.elapsed_ms,stage.detail));
     }
    }
    live.push(LiveOutputEvent{request_id,project_id:project.clone(),output,received_at:std::time::Instant::now(),received_bytes:0,truncated:false});
   }
  }
 }
}

/// Deliver one asynchronous completion receipt. The receipt takes one extra
/// credit so the BOUND outstanding-result invariant holds; a failed send
/// releases it and stops the loop (the receiver is gone).
fn send_result(tx:&SyncSender<CommandResult>,request_id:u64,value:Result<Value,ServiceError>,shared:&Shared) {
 shared.credits.fetch_add(1,Ordering::AcqRel);
 if tx.try_send(CommandResult{request_id,result:value}).is_err(){
  shared.credits.fetch_sub(1,Ordering::AcqRel);
  shared.stop.store(true,Ordering::Release);
 }
}

/// Drop the routing state of a finished submission: future submits for the
/// same project become possible, cancel routing stops, the queue entry (if
/// any) is forgotten.
fn retire_submission(project_id:&str,shared:&Shared,
 dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 pending_starts:&mut std::collections::HashMap<String,u64>) {
 dispatch_kind.remove(project_id);
 pending_starts.remove(project_id);
 if let Ok(mut map)=shared.in_flight.lock(){map.remove(project_id);}
 if let Ok(mut route)=shared.live_route.lock(){route.remove(project_id);}
}

/// Send one step dispatch to the worker thread (fire-and-forget) and register
/// the routing state the runner needs for the completion receipt. The worker
/// thread owns the whole exchange from here on; this function returns once the
/// command is queued, not when the step finishes. The pin is persisted here so
/// a service restart routes the project back to the same machine.
#[allow(clippy::too_many_arguments)]
fn launch_step(shared:&Shared,entry:&WorkerGateway,
 projects:&mut super::projects::Projects,project_id:&str,
 document:&super::project_work::ConfirmedDocument,
 mut progress:super::direct_work::Progress,request_id:u64,counts_as_retry:bool,
 kind:DispatchKind,dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 now:&dyn Fn()->u64,
)->Result<super::direct_work::Progress> {
 let worker_id=entry.config.worker_id.clone();
 let work=progress.work(projects,project_id,document.clone())?;
 progress.begin_step(counts_as_retry)?;
 progress.active=Some(work.action_id.clone());
 progress.pinned_worker=Some(worker_id.clone());
 // Old submit contract: a dispatch-lease failure names the remedy in the
 // user's language (re-prepare the Worker), not the CLI stdin hint.
 let lease=lease_for(shared,&worker_id).context("当前 Worker 凭据不可用；请重新准备 Worker 后继续")?;
 ensure!(lease.has_model_token(),"当前 Worker 的模型凭据不可用；请重新准备 Worker");
 projects.save_direct(project_id,progress.clone())?;
 entry.handle.send(super::gateway_pool::GatewayCmd::DispatchProject{actor:Actor::Local("direct-ssh-manager".into()),work:work.clone(),lease,now:now()})
  .map_err(|_|anyhow::anyhow!("Worker 线程已停止；请重新准备 Worker 后继续"))?;
 if let Ok(mut route)=shared.live_route.lock(){route.insert(project_id.to_owned(),(request_id,worker_id));}
 dispatch_kind.insert(project_id.to_owned(),kind);
 if let Ok(mut live)=shared.live.lock(){
  let index=progress.completed.len();
  live.push(LiveOutputEvent{request_id,project_id:project_id.to_owned(),
   output:super::live_output::LiveOutput::Stage(super::live_output::StageEvent{stage:"step_started".into(),elapsed_ms:0,
    detail:format!("{}/{} {}",index+1,progress.plan.len(),progress.plan.get(index).map(|step|step.path.clone()).unwrap_or_default())}),
   received_at:std::time::Instant::now(),received_bytes:0,truncated:false});
 }
 Ok(progress)
}

/// A queued project reached the head of the fleet queue on its pinned machine:
/// start its first dispatch and keep the pin. One machine runs one project's
/// steps serially; a queued project never jumps machines.
#[allow(clippy::too_many_arguments)]
fn start_queued_project(shared:&Shared,entry:&WorkerGateway,
 fleet:&mut super::fleet::FleetState,projects:&mut super::projects::Projects,
 project_id:&str,dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 pending_starts:&mut std::collections::HashMap<String,u64>,now:&dyn Fn()->u64,
)->Result<()> {
 // Peek, don't remove: the request id must survive until the start succeeds,
 // so a failed start answers its own waiting request (a remove-then-fail
 // loses the id and the failure receipt goes to request 0, nobody).
 let Some(request_id)=pending_starts.get(project_id).copied() else {anyhow::bail!("排队项目 {project_id} 没有等待中的请求")};
 ensure!(entry.preflight_passed,"当前会话尚未完成 Worker 自动准备；配置 Worker 不等于可提交");
 let confirmed=projects.confirmed_document(project_id)?;
 let progress=super::direct_work::Progress::load(projects,project_id,&confirmed)?;
 let document=progress.document.clone().unwrap_or(confirmed);
 launch_step(shared,entry,projects,project_id,&document,progress,request_id,false,DispatchKind::Fresh,dispatch_kind,now)?;
 fleet.claim_pinned(project_id,&entry.config.worker_id);
 if let Ok(mut map)=shared.in_flight.lock(){map.insert(project_id.to_owned(),entry.config.worker_id.clone());}
 pending_starts.remove(project_id);
 Ok(())
}

/// Launch every start the fleet granted. A failed start fails the waiting
/// request deterministically, frees the slot and lets the queue move on; the
/// loop bounds pathological cascades.
#[allow(clippy::too_many_arguments)]
fn run_queue_starts(shared:&Shared,
 gateways:&std::collections::BTreeMap<String,WorkerGateway>,
 fleet:&mut super::fleet::FleetState,projects:&mut super::projects::Projects,
 dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 pending_starts:&mut std::collections::HashMap<String,u64>,
 tx:&SyncSender<CommandResult>,starts:Vec<super::fleet::Start>,now:&dyn Fn()->u64) {
 let mut granted=starts;
 let mut guard=0;
 while !granted.is_empty() && guard<16 {
  guard+=1;
  for start in std::mem::take(&mut granted) {
   let Some(entry)=gateways.get(&start.worker_id) else {
    // The worker vanished between the fleet decision and now: fail the
    // waiting request; the next submit re-places it.
    if let Some(request_id)=pending_starts.remove(&start.project_id) {
     send_result(tx,request_id,Err(error("queued_start_failed",&format!("排队启动失败：Worker {} 不存在；重新准备后再提交",start.worker_id),"重新准备该 Worker 后重新提交项目")),shared);
     retire_submission(&start.project_id,shared,dispatch_kind,pending_starts);
    }
    continue;
   };
   match start_queued_project(shared,entry,fleet,projects,&start.project_id,dispatch_kind,pending_starts,now) {
    Ok(())=>{},
    Err(e)=>{
     send_result(tx,pending_starts.remove(&start.project_id).unwrap_or(0),Err(error("queued_start_failed",&format!("排队启动失败：{e:#}"),"核对 Worker 与项目状态后重新提交")),shared);
     retire_submission(&start.project_id,shared,dispatch_kind,pending_starts);
     granted.extend(fleet.slot_released(&start.worker_id));
    },
   }
  }
 }
}

/// The runner's per-outcome state machine: reconcile the run into project
/// progress, publish materializations, continue the chain (next step or the
/// one automatic retry for fresh dispatches), release fleet slots, and deliver
/// the completion receipt on the submitting request id.
#[allow(clippy::too_many_arguments)]
/// One dispatch failed before any run row existed (transport factory refusal,
/// or an exchange error with no ledger row): fail the waiting receipt
/// deterministically, clear the project's active cursor, drop the routing
/// state, release the machine's slot (pin kept — a resubmit returns to the
/// same machine) and advance the queue. Centralized because both
/// `Failed{origin:"dispatch"}` and `ExecDone{run:None,result:Err}` land here;
/// without the release the slot leaks for the rest of the session.
#[allow(clippy::too_many_arguments)]
fn finish_pre_row_dispatch_failure(shared:&Shared,tx:&std::sync::mpsc::SyncSender<CommandResult>,
 projects:&mut Option<super::projects::Projects>,project:&str,request_id:u64,worker_id:&str,detail:&str,
 fleet:&mut super::fleet::FleetState,gateways:&std::collections::BTreeMap<String,WorkerGateway>,
 dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 pending_starts:&mut std::collections::HashMap<String,u64>,
 cancel_sent:&mut std::collections::HashSet<String>,now:&dyn Fn()->u64) {
 if let Some(projects)=projects.as_mut() {
  if let Ok(confirmed)=projects.confirmed_document(project) {
   if let Ok(mut progress)=super::direct_work::Progress::load(projects,project,&confirmed){
    progress.active=None;
    let _=projects.save_direct(project,progress);
   }
  }
  send_result(tx,request_id,Err(error("worker_exchange_failed",&format!("Worker 执行异常：{detail}"),"核对 Worker 状态与诊断日志；exchange 未写入运行行，可重新提交")),shared);
  retire_submission(project,shared,dispatch_kind,pending_starts);
  cancel_sent.remove(worker_id);
  let starts=fleet.slot_released(worker_id);
  run_queue_starts(shared,gateways,fleet,projects,dispatch_kind,pending_starts,tx,starts,now);
 }else{
  send_result(tx,request_id,Err(error("worker_exchange_failed",&format!("Worker 执行异常：{detail}"),"核对 Worker 状态与诊断日志；exchange 未写入运行行，可重新提交")),shared);
  retire_submission(project,shared,dispatch_kind,pending_starts);
  cancel_sent.remove(worker_id);
 }
}

fn handle_outcome(options:&ServiceOptions,shared:&Shared,now:&dyn Fn()->u64,
 gateways:&mut std::collections::BTreeMap<String,WorkerGateway>,
 fleet:&mut super::fleet::FleetState,
 dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 pending_starts:&mut std::collections::HashMap<String,u64>,
 cancel_sent:&mut std::collections::HashSet<String>,
 tx:&SyncSender<CommandResult>,snapshot:&mut AppSnapshot,
 projects:&mut Option<super::projects::Projects>,
 outcome:super::gateway_pool::GatewayOutcome) {
 let state_dir=&options.state_dir;
 let worker_id=outcome.worker_id.clone();
 let (run,cancelled,exchange_error)=match outcome.payload {
  super::gateway_pool::GatewayPayload::ExecDone{run,result,cancelled,..}=>match run {
   Some(run)=>{let exchange_error=match result { Err(e)=>Some(e), Ok(())=>None }; (run,cancelled,exchange_error)},
   None=>{
    // StartupReconcile answers with run:None + Ok; a dispatch that failed
    // before any run row existed answers with run:None + Err. At most one
    // dispatch is outstanding per worker thread, so the live route
    // identifies the waiting project deterministically; dispatch_kind proves
    // the route is a project dispatch (a deferred abandon/cancel failure
    // must not kill an unrelated in-flight project on the same worker).
    if let Err(e)=result {
     let target=shared.live_route.lock().ok().and_then(|route|route.iter().find(|entry|entry.1.1==worker_id).map(|(project,(request_id,_))|(project.clone(),*request_id)));
     match target {
      Some((project,request_id)) if dispatch_kind.contains_key(&project)=>{
       finish_pre_row_dispatch_failure(shared,tx,projects,&project,request_id,&worker_id,&format!("{e:#}"),fleet,gateways,dispatch_kind,pending_starts,cancel_sent,now);
      },
      _=>{let _=append_diag(state_dir,"worker_outcome_error",&format!("worker={worker_id} error={e:#}"));},
     }
    }
    return;
   },
  },
  super::gateway_pool::GatewayPayload::Failed{message,origin}=>{
   // A dispatch whose transport never came up fails before any run row
   // exists: the same pre-row cleanup must land or the project stays
   // in-flight forever with its slot held (there is no run to abandon).
   // Every other origin (query/takeover/sum_dispatch/reconcile) has no
   // project waiting behind it and stays diagnostic-only.
   if origin=="dispatch" {
    let target=shared.live_route.lock().ok().and_then(|route|route.iter().find(|entry|entry.1.1==worker_id).map(|(project,(request_id,_))|(project.clone(),*request_id)));
    match target {
     Some((project,request_id)) if dispatch_kind.contains_key(&project)=>{
      finish_pre_row_dispatch_failure(shared,tx,projects,&project,request_id,&worker_id,&message,fleet,gateways,dispatch_kind,pending_starts,cancel_sent,now);
     },
     _=>{let _=append_diag(state_dir,"worker_outcome_failed",&format!("worker={worker_id} error={message}"));},
    }
   }else{
    let _=append_diag(state_dir,"worker_outcome_failed",&format!("worker={worker_id} origin={origin} error={message}"));
   }
   return;
   },
  _=>{return;},
 };
 let Some(project)=run.detail["project_work"]["project_id"].as_str().map(str::to_owned) else {
  let _=append_diag(state_dir,"worker_outcome_unrouted",&format!("worker={worker_id} run_id={} status={}",run.id,run.status));return;
 };
 let request_id=shared.live_route.lock().ok().and_then(|route|route.get(&project).map(|(request_id,_)|*request_id));
 let request_id=request_id.or_else(||pending_starts.get(&project).copied());
 let kind=dispatch_kind.get(&project).copied();
 let Some(entry)=gateways.get(&worker_id) else {
  let _=append_diag(state_dir,"worker_outcome_unrouted",&format!("worker={worker_id} run_id={} status={}",run.id,run.status));return;
 };
 let held=entry.slot_held(&run).unwrap_or(true);
 let released=!held;
 if let Some(projects)=projects.as_mut(){
  if reconcile_direct(projects,&run,released).is_err(){
   let _=append_diag(state_dir,"reconcile_failed",&format!("worker={worker_id} run_id={} status={}",run.id,run.status));
  }
 }
 // A cancelled exchange with no exit evidence: send the user cancel (a new
 // exchange) once, and keep the routing until its cancelled run arrives.
 if run.status=="unknown" && cancelled {
  if cancel_sent.insert(worker_id.clone()) {
   let _=entry.handle.send(super::gateway_pool::GatewayCmd::UserCancel{actor:Actor::Local("direct-ssh-manager".into()),run_id:run.id.clone(),reason:"用户请求取消：远端退出证据未取得".into(),now:now()});
  }
  return;
 }
 let Some(mut projects)=projects.as_mut() else {return;};
 let Some(request_id)=request_id else {
  let _=append_diag(state_dir,"worker_outcome_unrouted",&format!("worker={worker_id} project={project} run_id={} status={}",run.id,run.status));return;
 };
 // A mid-exchange transport failure leaves the ledger run `unknown` with the
 // slot retained; the resume path is abandon-then-resubmit. Old submit
 // contract: the receipt is an Err carrying the exchange failure, so the
 // workbench closes the wait as a failed operation and keeps the received
 // body ("本次操作失败；保留已有输出…") instead of a silent unknown. The
 // cancel flow keeps its own routing: its Err is expected and answered by
 // the eventual cancelled receipt.
 if !cancelled && let Some(e)=&exchange_error {
  send_result(tx,request_id,Err(error("worker_exchange_failed",&format!("Worker 执行异常：{e}"),"核对 Worker 状态与诊断日志；名额保留，可在项目页放弃该任务后重新提交")),shared);
  retire_submission(&project,shared,dispatch_kind,pending_starts);
  cancel_sent.remove(&worker_id);
  return;
 }
 let mut value=json!({"run_id":run.id,"status":run.status,"reason":run.detail["reason"],
  "slot_reserved":held,"project_id":project,
  "document_version":run.detail["project_work"]["document"]["version"],
  "document_sha256":run.detail["project_work"]["document"]["sha256"]});
 if run.status=="done" {
  if let Some(mut progress)=projects.snapshots().into_iter().find(|p|p.id==project).and_then(|p|p.direct)
   && progress.pending_save.as_ref().is_some_and(|step|step.run_id==run.id) {
   match publish_files(state_dir,projects,&project,&mut progress) {
    Ok(saved)=>{value=saved;
     annotate_via_handle(entry,&run.id,["artifact_files","artifact_dir"],&value);}
    Err(e)=>{
     // Old submit contract: a publish failure after the machine reported done
     // is a terminal `project_work_blocked` receipt — the ledger stays `done`
     // with the slot released, nothing auto-retries, and the user re-submits
     // to publish from the local admission. Chaining onward would silently
     // paper over evidence the user must reconcile first.
     let _=append_diag(state_dir,"artifact_error",&format!("project={project} error={}",e.root_cause()));
     // Old submit contract: the live channel closes with the blocked code as
     // an Error line (the operation-receipts panel stays collapsed by
     // default, so this line is what the user actually sees) before the Err
     // receipt lands.
     if let Ok(mut live)=shared.live.lock(){live.push(LiveOutputEvent{request_id,project_id:project.clone(),output:super::live_output::LiveOutput::Error(format!("project_work_blocked：{e:#}。检查磁盘后恢复本机产物，无需重新生成。")),received_at:std::time::Instant::now(),received_bytes:0,truncated:false});}
     send_result(tx,request_id,Err(error("project_work_blocked",&format!("{e:#}"),"检查本机产物目录和磁盘空间，恢复产物即可，无需重跑模型")),shared);
     retire_submission(&project,shared,dispatch_kind,pending_starts);
     cancel_sent.remove(&worker_id);
     if released {
      let starts=fleet.slot_released(&worker_id);
      run_queue_starts(shared,gateways,fleet,&mut projects,dispatch_kind,pending_starts,tx,starts,now);
     }
     return;
    }
   }
  }
  let finished=projects.snapshots().into_iter().find(|p|p.id==project).and_then(|p|p.direct).is_some_and(|p|p.finished());
  if !finished {
   // Chain: dispatch the next step on the same machine; the fleet slot stays
   // claimed until the project itself finishes.
   let chained=if let Ok(confirmed)=projects.confirmed_document(&project)
    && let Ok(progress)=super::direct_work::Progress::load(projects,&project,&confirmed){
    let document=progress.document.clone().unwrap_or(confirmed);
    launch_step(shared,entry,projects,&project,&document,progress,request_id,false,DispatchKind::Chained,dispatch_kind,now).is_ok()
   }else{false};
   if chained {snapshot.projects=projects.snapshots();publish_snapshot(shared,snapshot);return;}
   value["status"]=json!("failed");
   value["reason"]=json!("下一步派工失败；保留已完成步骤，重新提交本版即可继续");
  }
  send_result(tx,request_id,Ok(value),shared);
  retire_submission(&project,shared,dispatch_kind,pending_starts);
  cancel_sent.remove(&worker_id);
  let starts=fleet.retire(&project);
  run_queue_starts(shared,gateways,fleet,&mut projects,dispatch_kind,pending_starts,tx,starts,now);
  return;
 }
 // failed: the one automatic §6.3-A retry, for fresh dispatches only, on a
 // proven retryable failure that still has an attempt budget.
 if run.status=="failed" && released && kind==Some(DispatchKind::Fresh) && run.detail["retry_safe"]==true {
  let retryable=projects.snapshots().into_iter().find(|p|p.id==project).and_then(|p|p.direct)
   .is_some_and(|progress|auto_retry_allowed(&progress,&run));
  if retryable && let Ok(confirmed)=projects.confirmed_document(&project)
   && let Ok(progress)=super::direct_work::Progress::load(projects,&project,&confirmed) {
   let document=progress.document.clone().unwrap_or(confirmed);
   let step=progress.completed.len()+1;
   let code=progress.failed.as_ref().and_then(|failure|failure.code.clone()).unwrap_or_else(||"internal".into());
   if launch_step(shared,entry,projects,&project,&document,progress,request_id,false,DispatchKind::Chained,dispatch_kind,now).is_ok(){
    if let Ok(mut live)=shared.live.lock(){live.push(LiveOutputEvent{request_id,project_id:project.clone(),
     output:super::live_output::LiveOutput::Stage(super::live_output::StageEvent{stage:"step_retry".into(),elapsed_ms:0,
      detail:format!("第 {step} 步失败（{code}），自动重试一次")}),
     received_at:std::time::Instant::now(),received_bytes:0,truncated:false});}
    snapshot.projects=projects.snapshots();publish_snapshot(shared,snapshot);
    return;
   }
  }
 }
 // Old submit contract: the live channel closes with the terminal verdict as
 // an Error line, so the activity keeps the received body visible ("保留已有
 // 输出") and its channel label reports the interruption instead of a silent
 // unknown. The completion receipt stays the authoritative record; the cancel
 // flow never reaches this tail (its exchange is answered by the cancelled
 // receipt path above).
 match run.status.as_str() {
  "unknown"=>if let Ok(mut live)=shared.live.lock(){live.push(LiveOutputEvent{request_id,project_id:project.clone(),output:super::live_output::LiveOutput::Error("任务尚无可准入的终态；保留已有输出，不会自动重跑。".into()),received_at:std::time::Instant::now(),received_bytes:0,truncated:false});},
  "failed"=>if let Ok(mut live)=shared.live.lock(){live.push(LiveOutputEvent{request_id,project_id:project.clone(),output:super::live_output::LiveOutput::Error(format!("已确认本步失败，名额已释放；可重试本步。{}",value["reason"].as_str().unwrap_or_default())),received_at:std::time::Instant::now(),received_bytes:0,truncated:false});},
  _=>{},
 }
 send_result(tx,request_id,Ok(value),shared);
 retire_submission(&project,shared,dispatch_kind,pending_starts);
 cancel_sent.remove(&worker_id);
 if released {
  let starts=fleet.slot_released(&worker_id);
  run_queue_starts(shared,gateways,fleet,&mut projects,dispatch_kind,pending_starts,tx,starts,now);
 }
}

/// B5 two-phase submission: at most one dispatch or one queue position per
/// project, answered immediately with a placement receipt (`dispatched` or
/// `queued`). The runner delivers the completion receipt later on the same
/// request id, when the project reaches a terminal step outcome. All ledger
/// guards read the service-side ledger copy; every write routes through the
/// worker thread.
#[allow(clippy::too_many_arguments)]
fn submit_confirmed_project_work(
 options:&mut ServiceOptions,
 shared:&Shared,
 gateways:&std::collections::BTreeMap<String,WorkerGateway>,
 fleet:&mut super::fleet::FleetState,
 pending_starts:&mut std::collections::HashMap<String,u64>,
 dispatch_kind:&mut std::collections::HashMap<String,DispatchKind>,
 snapshot:&mut AppSnapshot,
 projects:&mut super::projects::Projects,
 project_id:&str,
 request_id:u64,
 retry:Option<(String,u32)>,
 tx:&SyncSender<CommandResult>,
 now:&dyn Fn()->u64,
)->Result<Value> {
 ensure!(options.mode==Mode::Real,"真实模式才支持直接提交项目");
 if let Ok(map)=shared.in_flight.lock(){ensure!(!map.contains_key(project_id),"本项目已有提交在执行或排队；等它的完成回执");}
 // The fleet claim is a service-side mirror of the machine's ledger slot; the
 // ledger is the ground truth. A claim whose machine holds no unreleased
 // assignment is stale debris (§6.4 case 5: the run has no assignment record,
 // so no start frame ever left this controller; or a dispatch that failed
 // before any run row existed). Release it so the project redispatches
 // instead of queueing behind its own dead claim forever.
 // The fleet claim is a service-side mirror of the machine's ledger slot; the
 // ledger is the ground truth. THIS project's own claim whose machine holds no
 // unreleased assignment is stale debris (§6.4 case 5: the run has no
 // assignment record, so no start frame ever left this controller; or a
 // dispatch that failed before any run row existed). Release it so the project
 // redispatches instead of queueing behind its own dead claim forever. Never
 // touch another project's claim: its ledger write may still be in flight
 // (the dispatch is asynchronous), and releasing it would double-place the
 // machine.
 if let Some(claim_holder)=fleet.pin_of(project_id).map(str::to_owned)
  && fleet.used_of(&claim_holder)>0
  && gateways.get(&claim_holder).is_some_and(|entry|entry.used_slots().map(|used|used==0).unwrap_or(false)) {
  let starts=fleet.slot_released(&claim_holder);
  run_queue_starts(shared,gateways,fleet,projects,dispatch_kind,pending_starts,tx,starts,now);
 }
 let confirmed=projects.confirmed_document(project_id)?;
 let mut progress=super::direct_work::Progress::load(projects,project_id,&confirmed)?;
 // §6.4 文档中途被改: an unfinished submission dispatches, waits and reports
 // on its pinned document version, not the currently confirmed one.
 let document=progress.document.clone().unwrap_or(confirmed);
 let state=&options.state_dir;
 // Resume/publish: an unfinished dispatch resumes via its checkpoint; a
 // finished one publishes files. Neither dispatches again.
 // An explicit Retry is answered by the retry validation below, never by the
 // publish/resume shortcut: a finished or pending-publish project has no
 // retryable step, and swallowing the command here would ack a rejected retry.
 if retry.is_none() && (progress.pending_save.is_some() || progress.finished()) {
  return publish_files(state,projects,project_id,&mut progress);
 }
 // Durable pin first: a persisted pin names the exact worker and never falls
 // back to another machine.
 let pinned=progress.pinned_worker.clone().or_else(||fleet.pin_of(project_id).map(str::to_owned));
 let (worker_id,entry)=match pinned {
  Some(worker_id)=>match gateways.get(&worker_id) {
   Some(entry)=>{
    if fleet.used_of(&worker_id)>0 {
     // The pinned machine claims another project (or this one restarted):
     // queue behind it — a pinned project never jumps machines.
     fleet.enqueue_pinned(project_id,&worker_id);
     pending_starts.insert(project_id.to_owned(),request_id);
     if let Ok(mut map)=shared.in_flight.lock(){map.insert(project_id.to_owned(),worker_id.clone());}
     // The placement decision is durable: even a queued project keeps its
     // machine across a restart (a queued project never jumps machines).
     progress.pinned_worker=Some(worker_id.clone());
     projects.save_direct(project_id,progress)?;
     let _=append_diag(state,"project_queued",&format!("project={project_id} worker={worker_id} pinned=1 request={request_id}"));
     return Ok(json!({"status":"queued","project_id":project_id,"worker_id":worker_id}));
    }
    (worker_id,entry)
   },
   None=>anyhow::bail!("项目已钉定在 Worker {worker_id}，但该 Worker 当前不存在；重新准备同一 Worker 后继续，不会换机执行"),
  },
  None=>{
   match fleet.place(project_id) {
    super::fleet::PlaceDecision::Assigned(w)|super::fleet::PlaceDecision::Pinned(w)=>match gateways.get(&w) {
     Some(entry)=>(w.clone(),entry),
     None=>{let _=fleet.retire(project_id);anyhow::bail!("机群选中的 Worker 不存在；重新准备后再提交")},
    },
    super::fleet::PlaceDecision::NoWorker=>anyhow::bail!("机群没有已准备 Worker；先完成 Worker 自动准备再提交项目"),
    super::fleet::PlaceDecision::Queued=>{
     pending_starts.insert(project_id.to_owned(),request_id);
     if let Ok(mut map)=shared.in_flight.lock(){map.insert(project_id.to_owned(),String::new());}
     let _=append_diag(state,"project_queued",&format!("project={project_id} request={request_id}"));
     return Ok(json!({"status":"queued","project_id":project_id}));
    },
   }
  },
 };
 ensure!(entry.preflight_passed,"当前会话尚未完成 Worker 自动准备；配置 Worker 不等于可提交");
 // Ledger guards: the service reads the worker's ledger copy (§6.4 case 5
 // debris, failed steps, §6.6 wait) exactly as before.
 if let Some(action)=progress.active.as_deref() {
  match entry.action_run(action)? {
   // §6.4 case 5: the ledger holds no record of this dispatch at all (crash
   // between saving `active` and inserting the run row) → redispatch.
   None=>{
    progress.active=None;
    projects.save_direct(project_id,progress.clone())?;
   },
   Some(run)=>if entry.ledger.assignment(&run.id,run.attempt)?.is_none() {
    // §6.4 case 5: the run row exists but its assignment record is missing;
    // a start requires the assignment, so no start ever left this controller.
    // Clear the cursor and redispatch instead of blocking on the debris.
    progress.active=None;
    projects.save_direct(project_id,progress.clone())?;
   } else {
    reconcile_direct(projects,&run,!entry.slot_held(&run)?)?;
    progress=super::direct_work::Progress::load(projects,project_id,&document)?;
    if progress.pending_save.is_some(){return publish_files(state,projects,project_id,&mut progress);}
   },
  }
 }
 ensure!(!progress.finished() && progress.pending_save.is_none() && progress.active.is_none(),"请先核实上一任务，未重新派工");
 // §6.1: prove the signed envelope can still carry the largest completed-file
 // block before the first step, instead of failing at step k on dispatch.
 progress.preflight(projects,project_id,&document)?;
 let mut latest:Option<Run>=None;
 for run in entry.runs()? {
  let w=&run.detail["project_work"];
  if w["project_id"]!=project_id || w["document"]["version"]!=document.version || w["document"]["sha256"]!=document.sha256 {continue;}
  // §6.4 case 5: a run without its assignment record never reached the
  // worker; it holds no slot and must not block redispatch.
  if entry.ledger.assignment(&run.id,run.attempt)?.is_none() {continue;}
  // `runs()` is newest-first by ledger sequence; on equal second-resolution
  // timestamps (two attempts in one second) keep the newest dispatch.
  let key=|run:&Run| run.detail["assigned_at"].as_u64().or_else(||run.detail["created_at"].as_u64()).unwrap_or(0);
  if latest.as_ref().is_none_or(|best|key(&run)>key(best)){latest=Some(run);}
 }
 let latest=latest;
 // A failed step in the current ledger needs its explicit retry entry. After a
 // re-provision the old run is not in the new ledger, so resuming from the
 // checkpoint is the only path and the proven failure is retried directly.
 if retry.is_none() && progress.failed.is_some() && latest.is_some() {
  anyhow::bail!("本步已有失败记录；请点击重试本步，不会自动重跑");
 }
 let fresh_failure = retry.is_none() && progress.failed.is_some() && latest.is_none();
 if let Some((run_id,attempt))=&retry {
  let run=latest.as_ref().context("不是本版当前任务")?;
  ensure!(run.id==*run_id && run.attempt==*attempt && run.detail["project_work"]["target_task"]==format!("step-{}",progress.completed.len()+1)
   && run.detail["retry_safe"]==true && run.status=="failed" && !entry.slot_held(run)?,"仅可重试当前版本中有退出证明的失败步骤");
  let action=run.detail["project_work"]["action_id"].as_str();
  if let Some(failure)=&progress.failed {
   ensure!(failure.run_id==*run_id && Some(failure.action_id.as_str())==action,
    "失败记录与当前步骤不符；刷新项目状态后再重试");
   ensure!(!(failure.code.as_deref()==Some("model_length")
     && progress.previous_failure_code.as_deref()==Some("model_length")),
    "连续两次因 token 上限停止；请缩小任务，不再重试");
  }
 } else if let Some(run)=latest {
  match run.status.as_str() {
   "failed"=>anyhow::bail!("请点击重试本步，不会自动重跑失败任务"),
   "abandoned"|"cancelled"=>{
    ensure!(!entry.slot_held(&run)?,"旧任务名额尚未释放；先查询或放弃");
    // §6.6: abandoning is only a local decision; the Worker child may still
    // hold the runner lock. Wait gateway timeout + 30s from the old run's
    // assigned_at (750s with the P3-L 660s window) before dispatching anew.
    let wait=entry.config.timeout_secs.saturating_add(30);
    if let Some(assigned)=run.detail["assigned_at"].as_u64() {
     let elapsed=now().saturating_sub(assigned);
     ensure!(elapsed>=wait,"等待 Worker 上的旧任务结束（最多 {} 秒）",wait.saturating_sub(elapsed));
    }
   },
   "done"=>ensure!(progress.completed.last().is_some_and(|s|s.run_id==run.id),"请重新准备 Worker 后继续本项目，旧账本不会重复派工"),
   "unknown"=>anyhow::bail!("任务结果未知；先查询/接管或放弃，不能直接重派"),
   _=>anyhow::bail!("任务仍在执行；等待终态后再继续"),
  }
 }
 (shared.before_work_registration)();
 let _in_flight=InFlightGuard::try_new(shared)?;
 // Claim: in_flight + durable pin + fleet slot. From here the runner owns the
 // dispatch; this function only reports the placement.
 if let Ok(mut map)=shared.in_flight.lock(){map.insert(project_id.to_owned(),worker_id.clone());}
 let counts_as_retry=retry.is_some() || fresh_failure;
 let kind=if retry.is_some(){DispatchKind::Explicit}else{DispatchKind::Fresh};
 progress=launch_step(shared,entry,projects,project_id,&document,progress,request_id,counts_as_retry,kind,dispatch_kind,now)?;
 fleet.claim_pinned(project_id,&worker_id);
 snapshot.projects=projects.snapshots();
 publish_snapshot(shared,snapshot);
 let index=progress.completed.len();
 Ok(json!({"status":"dispatched","project_id":project_id,"worker_id":worker_id,
  "action_id":progress.active.clone().unwrap_or_default(),"step":index+1,"steps_total":progress.plan.len()}))
}

/// Project every prepared worker into the snapshot. `snapshot.gateways` is the
/// authoritative per-worker list. Runs are merged across managers, each
/// flagged by its own worker's availability.
fn project_gateways(gateways:&std::collections::BTreeMap<String,WorkerGateway>,snapshot:&mut AppSnapshot,available:&dyn Fn(&str)->bool)->Result<()> {
 let mut runs:Vec<RunView>=Vec::new();
 let mut used_total:u32=0;
 snapshot.gateways=Vec::new();
 for (worker_id,entry) in gateways.iter() {
  let config=&entry.config;
  let used=entry.used_slots()?;
  used_total+=used;
  snapshot.gateways.push(GatewayView{worker_id:config.worker_id.clone(),host:config.host.clone(),remote_verified:false,preflight_passed:entry.preflight_passed,credentials_available:available(worker_id),used_slots:used,artifact_sha256:config.artifact_sha256.clone()});
  let credentials_available=available(worker_id);
  runs.extend(entry.runs()?.into_iter().map(|run|{
   let terminal=super::store::is_terminal_status(&run.status);
   let retry_safe=run.detail.get("retry_safe")==Some(&json!(true));
   let can_query=credentials_available&&!terminal&&!matches!(run.status.as_str(),"queued"|"accepted");
   let can_takeover=can_query && (matches!(run.status.as_str(),"unknown"|"cancel_pending") || run.detail["reattach"]["generation"].as_u64().unwrap_or(0)>0);
   let can_abandon=matches!(run.status.as_str(),"unknown"|"cancel_pending")||(matches!(run.status.as_str(),"failed"|"cancelled")&&!retry_safe&&entry.slot_held(&run).unwrap_or(false));
   let can_retry=credentials_available&&matches!(run.status.as_str(),"failed")&&retry_safe&&run.detail.get("project_work").is_some();
   RunView{run:redacted_run(run),read_only:true,can_status:false,can_approvals:false,can_decide:false,can_report:false,can_retry,can_cancel:false,
     can_query,can_takeover,can_abandon,
     disabled_reason:Some("SSH执行证据来自同一账本；未确认终态保留名额，不自动重跑".into())}
  }));
 }
 snapshot.role="direct SSH Manager; config-only, remote not verified".into();
 snapshot.runs=runs;
 snapshot.unfinished=snapshot.runs.iter().filter(|view|!super::store::is_terminal_status(&view.run.status)).count().max(used_total as usize);
 Ok(())
}
