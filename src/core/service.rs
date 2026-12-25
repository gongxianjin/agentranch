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
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)] pub struct AppSnapshot{pub mode:Mode,pub role:String,pub readiness:Readiness,pub actor:Option<Actor>,pub observed_at:u64,pub running:bool,pub dependencies:Vec<DependencyView>,pub runs:Vec<RunView>,pub nodes:Vec<NodeView>,pub approvals:Vec<ApprovalView>,pub errors:Vec<ServiceError>,pub unfinished:usize,pub projects:Vec<ProjectSnapshot>,#[serde(default)] pub gateways:Vec<GatewayView>,pub gateway:Option<GatewayView>,pub provision_ledger:Option<ProvisionLedger>,#[serde(default)] pub remote_sessions:Vec<super::remote_ledger::RemoteSessionView>}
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
struct Shared {live:Mutex<LiveMailbox>,gate:Mutex<Gate>,credits:AtomicUsize,stop:Arc<AtomicBool>,snapshot:Mutex<Arc<AppSnapshot>>,credentials:Mutex<SessionCredentials>,cleanup:(Mutex<Cleanup>,Condvar),before_work_registration:Arc<dyn Fn()+Send+Sync>,before_publication:Arc<dyn Fn()+Send+Sync>,dispatch_cancel:Mutex<Option<(String,u64,Arc<AtomicBool>)>>,remote_sessions:Option<Arc<super::remote_sessions::RemoteSessions>>}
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
 AppSnapshot{mode,role:"controller + local fixture runner".into(),readiness:if real{Readiness::NotReady}else{Readiness::NotStarted},actor:None,observed_at:clock(),running:true,dependencies:vec![DependencyView{id:if real{"real-ports"}else{"local-fixture"}.into(),state:if real{"not_ready"}else{"not_started"}.into(),detail:if real{"真实 AO/Reason/模型尚未接通；不自动回退本地"}else{"本地体验未启动；无真实 AO/Reason/模型"}.into(),source:"explicit configured mode; no external probe".into(),observed_at:0}],runs:vec![],nodes:vec![],approvals:vec![],errors:vec![],unfinished:0,projects:vec![],gateways:vec![],gateway:None,provision_ledger:None,remote_sessions:vec![]}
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
  let shared=Arc::new(Shared{live:Mutex::new(LiveMailbox::default()),gate:Mutex::new(Gate{next:1,closed:false}),credits:AtomicUsize::new(0),stop:Arc::new(AtomicBool::new(false)),snapshot:Mutex::new(cached.clone()),credentials:Mutex::new(SessionCredentials::default()),cleanup:(Mutex::new(Cleanup{in_flight:0,closing:false}),Condvar::new()),before_work_registration,before_publication,dispatch_cancel:Mutex::new(None),remote_sessions});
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
  let target=self.shared.dispatch_cancel.lock().ok().and_then(|slot|slot.as_ref()
      .filter(|(id,_,_)|id==project_id)
      .map(|(_,request_id,flag)|(*request_id,Arc::clone(flag))));
  let Some((request_id,flag))=target else { return false; };
  flag.store(true,Ordering::Release);
  if let Ok(mut live)=self.shared.live.lock() {
   live.push(LiveOutputEvent{request_id,project_id:project_id.to_owned(),
    output:super::live_output::LiveOutput::Stage(super::live_output::StageEvent{
     stage:"cancel_requested".into(),elapsed_ms:0,detail:"用户请求取消；正在停止本次运行".into()}),
    received_at:std::time::Instant::now(),received_bytes:0,truncated:false});
  }
  true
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
   dispatch_cancel:Mutex::new(None),remote_sessions:None,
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

/// One prepared worker's live runtime: its manager plus this session's
/// preflight verdict. Replaces the single-gateway slot; B5 routes pinned
/// projects through these entries.
struct WorkerGateway{manager:super::ssh_manager::SshManager,preflight_passed:bool}
impl WorkerGateway {
 /// Conservative busy test: a store read failure counts as busy so a broken
 /// manager is never silently replaced while tasks may still hold slots.
 fn busy(&self)->bool {
  self.manager.used_slots().map_or(true,|used|used>0)
   || self.manager.runs().map_or(true,|runs|runs.iter().any(|run|!super::store::is_terminal_status(&run.status)))
 }
}
/// The worker whose store already holds this run id, across every prepared
/// worker; first match wins (run ids are UUIDs, collisions are not a thing).
fn manager_for_run<'a>(gateways:&'a mut std::collections::BTreeMap<String,WorkerGateway>,run_id:&str)->Result<(&'a str,&'a mut WorkerGateway)> {
 gateways.iter_mut().find(|(_,entry)|entry.manager.run(run_id).is_ok())
  .map(|(worker_id,entry)|(worker_id.as_str(),entry)).context("上次会话没有相符的任务")
}
/// Pick the worker a project submission routes to: the durable pin when one
/// exists, otherwise the least-loaded preflight-passed worker (same rule the
/// snapshot alias uses, so the UI shows the machine a submit will hit).
fn route_worker<'a>(gateways:&'a mut std::collections::BTreeMap<String,WorkerGateway>,pinned:Option<&str>)->Result<(&'a str,&'a mut WorkerGateway)> {
 if let Some(worker_id)=pinned {
  // Return the map's own key so the result never keeps the caller's borrow
  // of the pin source (e.g. a project progress) alive.
  return gateways.iter_mut().find(|(key,_)|key.as_str()==worker_id)
   .map(|(key,entry)|(key.as_str(),entry))
   .with_context(||format!("钉定的 Worker {worker_id} 未在本会话准备；请重新准备该 Worker"));
 }
 gateways.iter_mut().filter(|(_,entry)|entry.preflight_passed)
  .min_by_key(|(worker_id,entry)|(entry.manager.used_slots().unwrap_or(u32::MAX),worker_id.as_str()))
  .map(|(worker_id,entry)|(worker_id.as_str(),entry))
  .context("当前没有活动 Worker；先完成 Worker 自动准备")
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
   let opened=(||->Result<super::ssh_manager::SshManager>{
    let registration=super::worker_registry::load(&options.state_dir,&registered)?;
    super::ssh_manager::SshManager::open(&registration.gateway_config_path)
   })();
   match opened {
    Ok(manager)=>{let worker_id=manager.config().worker_id.clone();gateways.insert(worker_id,WorkerGateway{manager,preflight_passed:false});},
    Err(e)=>push_error(&mut snapshot,error("worker_recovery",&format!("{registered}: {e:#}"),"该已注册 Worker 未恢复；重新准备它即可重建连接，不影响其他 Worker")),
   }
  }
 }
 loop {
  if shared.stop.load(Ordering::Acquire){
   // Serialize closure with try_submit, so no accepted command can arrive after this drain.
   if let Ok(mut gate)=shared.gate.lock(){gate.closed=true;}
   for request in rx.try_iter(){let _=tx.try_send(CommandResult{request_id:request.id,result:Err(stopped())});}
   if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear();}drop(gateways);drop(runtime.take());snapshot.running=false;snapshot.readiness=Readiness::Stopped;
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
      let pinned_unfinished=known_worker.as_ref().is_some_and(|worker_id|
       projects.as_ref().is_some_and(|p|p.snapshots().iter().any(|card|card.direct.as_ref().is_some_and(|d|d.pinned_worker.as_deref()==Some(worker_id.as_str())&&d.unfinished_submission()))));
      let credentials_available_for=|worker_id:&str|shared.credentials.lock().is_ok_and(|mut credentials|{credentials.clear_if_expired(clock()); credentials.is_available_for(worker_id)});
      // Per-worker replacement: an idle registered worker whose credentials
      // expired or whose ledger already carries run history is re-prepared in
      // place; a fresh, ready worker with no history stays protected (its
      // credentials are still valid and it holds nothing to clean up).
      let mut session_expired=false;
      if let Some(worker_id)=known_worker.as_ref() {
       let expired=!credentials_available_for(worker_id);
       let busy=gateways.get(worker_id).is_some_and(|entry|entry.busy()) || pinned_unfinished;
       let has_history=gateways.get(worker_id).is_some_and(|entry|entry.manager.runs().map(|runs|!runs.is_empty()).unwrap_or(false));
       if project_idle && !busy && (expired || has_history) {
        if let Ok(mut credentials)=shared.credentials.lock(){credentials.clear_worker(worker_id);}
        if let Some(entry)=gateways.remove(worker_id){drop(entry.manager);}
        snapshot.gateway=None;
        let _=append_diag(&options.state_dir,"gateway_replaced",&format!("worker={worker_id} session_expired={expired} ledger_idle=true"));
       }
       session_expired=expired;
      }
      let used_total=gateways.values().map(|entry|entry.manager.used_slots().unwrap_or(0)).sum::<u32>();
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
           super::worker_registry::register(&options.state_dir,&config.worker_id,&super::worker_registry::WorkerRegistration{gateway_config_path:path.clone(),artifact_sha256:config.artifact_sha256.clone(),host:config.host.clone(),registered_at:clock()})
            .map_err(|error|anyhow::anyhow!("worker registry write failed: {error}"))?;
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
           gateways.insert(config.worker_id.clone(),WorkerGateway{manager,preflight_passed:true});
           let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
           let mut projected=snapshot.clone();project_gateways(&gateways,&mut projected,&available)?;
           let receipt=json!({"state":"worker_preflight","remote_verified":false,"preflight":true,
            "worker_id":config.worker_id,"gateway_path":path});
           snapshot=projected.clone();snapshot.provision_ledger=ledger;
           publish_snapshot(&shared,&projected);drop(publication);Ok(receipt)
          })();
          if outcome.is_err() {
           // A failed activation must never leave a half-activated worker in
           // the pool or its credentials in the session map.
           if let Some(worker_id)=activated_worker {
            gateways.remove(&worker_id);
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
     let configured=gateway_command(&mut options,&shared,&mut gateways,&mut snapshot,request.command,&*factory).and_then(|mut value|{
      if takeover && let Some(p)=projects.as_mut() {
       let run_id=value["id"].as_str().context("missing recovered run")?.to_owned();
       let m=&mut manager_for_run(&mut gateways,&run_id)?.1.manager;
       let run=m.run(&run_id)?;
       reconcile_direct(p,&run,!m.slot_held(&run)?)?;
       if run.status=="done" && let Some(id)=run.detail["project_work"]["project_id"].as_str()
        && let Some(mut progress)=p.snapshots().into_iter().find(|p|p.id==id).and_then(|p|p.direct)
        && progress.pending_save.as_ref().is_some_and(|step|step.run_id==run.id){
        publish_files(&options.state_dir,p,id,&mut progress,Some(m))?;
        value=serde_json::to_value(m.run(&run.id)?)?;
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
      let run=if let Ok((_,entry))=manager_for_run(&mut gateways,&run_id){
       entry.manager.abandon(&run_id,&reason,force,query_message_id.as_deref(),clock())?
      }else{
       let run=abandon_history(&options.state_dir,&snapshot,&run_id,&reason,force,query_message_id.as_deref(),clock())?;
       if let Some(view)=snapshot.runs.iter_mut().find(|view|view.run.id==run.id){view.run=redacted_run(run.clone());view.can_abandon=false;}
       snapshot.unfinished=snapshot.runs.iter().filter(|view|view.can_abandon).count();
       run
      };
      if let Some(p)=projects.as_mut(){reconcile_direct(p,&run,true)?;}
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
        let run=manager_for_run(&mut gateways,&run_id).map_err(|_|anyhow::anyhow!("重新准备 Worker 后在原项目继续开发"))?.1.manager.run(&run_id)?;
        let id=run.detail["project_work"]["project_id"].as_str().context("not a direct project")?.to_owned();
        (id,Some((run_id,attempt)))
       },_=>unreachable!()
      };
      if projects.is_none(){projects=Some(super::projects::Projects::open(&options.state_dir)?);}
      let projects=projects.as_mut().context("project state unavailable")?;
      if let Ok(mut live)=shared.live.lock(){*live=LiveMailbox::default();}
      let stage_state_dir=options.state_dir.clone();
      let mut emit=|output| {
       if let super::live_output::LiveOutput::Stage(stage)=&output {
        if stage.stage!="heartbeat" {
         let _=append_diag(&stage_state_dir,"project_stage",&format!("project={} stage={} elapsed_ms={} detail={}",project_id,stage.stage,stage.elapsed_ms,stage.detail));
        }
       }
       if let Ok(mut live)=shared.live.lock(){live.push(LiveOutputEvent{request_id:request.id,project_id:project_id.clone(),output,received_at:std::time::Instant::now(),received_bytes:0,truncated:false});}
       repaint_safely(&repaint);
      };
      let result=submit_confirmed_project_work(&mut options,&shared,&mut gateways,&mut snapshot,projects,&project_id,request.id,&*factory,&mut emit,&*clock,retry);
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
       let unresolved:Vec<(String,bool,bool)>=snapshot.runs.iter().filter(|view| view.run.template=="project-work-v1"
        && view.run.detail["project_work"]["project_id"]==project_id.as_str()
        && (!super::store::is_terminal_status(&view.run.status)||view.can_abandon))
        .map(|view|(view.run.id.clone(),view.can_abandon,super::store::is_terminal_status(&view.run.status))).collect();
       for (run_id,can_abandon,terminal) in unresolved {
        let paused=if let Ok((_,entry))=manager_for_run(&mut gateways,&run_id){
         let manager=&mut entry.manager;
         if terminal { manager.abandon(&run_id,"删除项目前暂停任务",false,None,now) }
         else { manager.user_cancel(&run_id,"删除项目前暂停任务",now) }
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
  if !gateways.is_empty() {
   let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
   if let Err(e)=project_gateways(&gateways,&mut snapshot,&available) {push_error(&mut snapshot,error("gateway_snapshot_failed",&e.to_string(),"保留账本并检查实际执行证据"));}
  }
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

fn gateway_command(options:&mut ServiceOptions,shared:&Shared,gateways:&mut std::collections::BTreeMap<String,WorkerGateway>,snapshot:&mut AppSnapshot,command:UiCommand,factory:&dyn GatewayTransportFactory)->Result<Value> {
 ensure!(options.mode==Mode::Real,"direct SSH requires explicit real mode");
 match command {
  UiCommand::GatewayConfigure{config_path}=>{
   ensure!(!snapshot.runs.iter().any(|v|v.can_abandon),"上次会话仍有占位任务");
   ensure!(gateways.is_empty(),"gateway already configured; restart before changing pinned configuration");
   let manager=super::ssh_manager::SshManager::open(&config_path)?;
   let config=manager.config().clone();
   let worker_id=config.worker_id.clone();
   (shared.before_publication)();
   let publication=PublicationGuard::try_new(shared)?;
   gateways.insert(worker_id.clone(),WorkerGateway{manager,preflight_passed:false});
   let available=|worker_id:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker_id)).unwrap_or(false);
   let mut projected=snapshot.clone();
   project_gateways(gateways,&mut projected,&available)?;
   let result=json!({"worker_id":worker_id,"remote_verified":false,"state":"config_only"});
   let _=append_diag(&options.state_dir,"gateway_configured",&format!("worker={} artifact={}",worker_id,&config.artifact_sha256[..8]));
   *snapshot=projected.clone();publish_snapshot(shared,&projected);drop(publication);Ok(result)
  }
  UiCommand::GatewayDispatch{worker_id}=>{
   let entry=gateways.get_mut(&worker_id).context("explicit SSH worker configuration required")?;
   let manager=&mut entry.manager;
   (shared.before_work_registration)();
   let _in_flight=InFlightGuard::try_new(shared)?;
   let lease=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?.take_for_dispatch_for(&worker_id).context("gateway credential unavailable; launch with --gateway-key-stdin")?;
   let mut transport=factory.sum_transport(manager.config().clone(),lease,shared.stop.clone())?;
   let result=manager.dispatch_with_transport(&Actor::Local("direct-ssh-manager".into()),&mut transport,clock())?;
   let _=append_diag(&options.state_dir,"dispatch_result",&format!("run_id={} status={}",result.run_id,result.status));
   Ok(serde_json::to_value(result)?)
  }
  UiCommand::RunQuery{run_id}=>{
   // Read-only: never writes the run or enqueues anything. Uses the same worker
   // credential the dispatch used; a query is a short new exchange.
   let (worker_id,entry)=manager_for_run(gateways,&run_id).map_err(|_|anyhow::anyhow!("explicit SSH worker configuration required"))?;
   let manager=&mut entry.manager;
   let lease=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?.take_for_dispatch_for(worker_id).context("gateway credential unavailable; launch with --gateway-key-stdin")?;
   let mut transport=factory.sum_transport(manager.config().clone(),lease,shared.stop.clone())?;
   let outcome=manager.query_run_with_transport(&run_id,&mut transport,clock())?;
   let _=append_diag(&options.state_dir,"run_query",&format!("run_id={} outcome={:?}",run_id,outcome.outcome));
   Ok(json!({"run_id":run_id,"query":{"outcome":format!("{:?}",outcome.outcome),
      "session":outcome.session,"epoch":outcome.epoch,"artifact_sha256":outcome.artifact_sha256,
      "outbox":outcome.outbox,"truncated":outcome.truncated}}))
  }
  UiCommand::RunTakeover{run_id,query_message_id}=>{
   // Query, then -- when the worker's ledger is terminal but its frames are
   // still its own words -- fetch those frames and replay them through the same
   // admission the live path uses. A running state is adopted with a bounded
   // lease. Never constructs a `start`.
   let (worker_id,entry)=manager_for_run(gateways,&run_id).map_err(|_|anyhow::anyhow!("explicit SSH worker configuration required"))?;
   let manager=&mut entry.manager;
   let lease=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?.take_for_dispatch_for(worker_id).context("gateway credential unavailable; launch with --gateway-key-stdin")?;
   let mut transport=factory.sum_transport(manager.config().clone(),lease,shared.stop.clone())?;
   let query=manager.reattach_query_with_transport(&run_id,&query_message_id,&mut transport,clock())?;
   let run=manager.takeover(&run_id,&query,clock())?;
   let _=append_diag(&options.state_dir,"run_takeover",&format!("run_id={} status={}",run_id,run.status));
   Ok(serde_json::to_value(&run)?)
  }
  UiCommand::RunAbandon{..}=>anyhow::bail!("run_abandon is not a gateway transport command"),
  UiCommand::GatewayDispatchProject{worker_id,doc_path}=>{
   let entry=gateways.get_mut(&worker_id).context("explicit SSH worker configuration required")?;
   let manager=&mut entry.manager;
   // Read the confirmed design document from an explicit operator path only.
   let raw=std::fs::read(&doc_path).with_context(||format!("文档读取失败: {}",doc_path.display()))?;
   ensure!(!raw.is_empty(),"文档为空；project-work 派工需要已确认的设计文档");
   ensure!(raw.len()<=65536,"文档超过 64KiB 上限；过大文档请拆分后重新派工");
   let text=String::from_utf8(raw).context("文档必须为 UTF-8 文本")?;
   (shared.before_work_registration)();
   let _in_flight=InFlightGuard::try_new(shared)?;
   let lease=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?.take_for_dispatch_for(&worker_id).context("gateway credential unavailable; launch with --gateway-key-stdin")?;
   ensure!(lease.has_model_token(),"model token unavailable; launch with framed --gateway-key-stdin (key + token)");
   let document=super::project_work::ConfirmedDocument{version:1,sha256:encode_sha256(text.as_bytes()),text};
   let tasks=vec![super::project_work::WorkTask{id:"impl-page".into(),title:"实现设计静态页".into(),description:"按设计文档生成静态文件（index.html、css/style.css、js/data.js、js/app.js）".into(),acceptance:"产物包含设计文档要求的稳定选择器与交互；总大小 ≤16KB".into(),depends_on:vec![],review:"approved".into(),reason:None}];
   let work=super::project_work::ProjectWork{schema:"project-work/1".into(),project_id:"doc-project".into(),action_id:"a1".into(),stage:super::project_work::ProjectStage::Develop,document,tasks,target_task:Some("impl-page".into()),repair_reason:None,repair_round:0,test_spec:None,artifact:None,target_path:None,target_bytes:None,completed_files:vec![]};
   let mut transport=factory.project_transport(manager.config().clone(),lease,shared.stop.clone())?;
   let result=manager.dispatch_project_with_transport(&Actor::Local("direct-ssh-manager".into()),&work,&mut transport,clock())?;
   let _=append_diag(&options.state_dir,"dispatch_result",&format!("run_id={} status={} project=doc-project",result.run_id,result.status));
   // Materialize the admitted artifact package (if any) into the local state
   // directory so the GUI can point at real files on disk.
   let mut value=serde_json::to_value(result)?;
   if value["status"]=="done" {
    let run_id=value["run_id"].as_str().context("gateway result run id missing")?.to_owned();
    let run=manager.run(&run_id)?;
    if let Some(package)=run.detail.get("report").and_then(|report|report.get("artifact")) {
     let target=options.state_dir.join("artifacts").join(&run_id);
     match super::owner_project::materialize_artifact_package(package,&target) {
      Ok(written)=>{manager.annotate_run(&run_id,"artifact_dir",json!(target.display().to_string()))?;value["artifact_dir"]=json!(target.display().to_string());value["artifact_files"]=json!(written);let _=append_diag(&options.state_dir,"artifact_materialized",&format!("run_id={} files={}",run_id,written.len()));}
      Err(error)=>{let _=append_diag(&options.state_dir,"artifact_error",&format!("run_id={} error={}",run_id,error.root_cause()));value["artifact_error"]=json!(format!("{error:#}"));}
     }
    }
   }
   Ok(value)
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

struct DispatchRegistration<'a>(&'a Shared);
impl Drop for DispatchRegistration<'_> {
 fn drop(&mut self){ if let Ok(mut slot)=self.0.dispatch_cancel.lock(){*slot=None;} }
}

fn publish_files(state:&Path, projects:&mut super::projects::Projects, project_id:&str,
 progress:&mut super::direct_work::Progress, manager:Option<&mut super::ssh_manager::SshManager>) -> Result<Value> {
 let saved=progress.materialize(projects,state,project_id).inspect_err(|e|{
  let _=append_diag(state,"artifact_error",&format!("project={project_id} error={}",e.root_cause()));
 }).context("已准入，产物尚未物化；可从本机恢复")?;
 let run_id=saved["run_id"].as_str().context("missing completed run")?;
 if let Some(manager)=manager.filter(|m|m.run(run_id).is_ok()) {
  for key in ["artifact_files","artifact_dir"] {manager.annotate_run(run_id,key,saved[key].clone())?;}
 }
 let _=append_diag(state,"artifact_materialized",&format!("run_id={run_id} files={}",progress.artifact_files.len()));
 Ok(saved)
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

fn submit_confirmed_project_work(
 options:&mut ServiceOptions,
 shared:&Shared,
 gateways:&mut std::collections::BTreeMap<String,WorkerGateway>,
 snapshot:&mut AppSnapshot,
 projects:&mut super::projects::Projects,
 project_id:&str,
 request_id:u64,
 factory:&dyn GatewayTransportFactory,
 emit:&mut dyn FnMut(super::live_output::LiveOutput),
 now:&dyn Fn()->u64,
 retry:Option<(String,u32)>,
)->Result<Value> {
 use super::live_output::{LiveOutput,StageEvent};
 ensure!(options.mode==Mode::Real,"真实模式才支持直接提交项目");
 let confirmed=projects.confirmed_document(project_id)?;
 let mut progress=super::direct_work::Progress::load(projects,project_id,&confirmed)?;
 // §6.4 文档中途被改: an unfinished submission dispatches, waits and reports
 // on its pinned document version, not the currently confirmed one.
 let document=progress.document.clone().unwrap_or(confirmed);
 let state=&options.state_dir;
 if retry.is_none() && (progress.pending_save.is_some() || progress.finished()) {
  let manager=route_worker(gateways,progress.pinned_worker.as_deref()).ok().map(|(_,entry)|&mut entry.manager);
  return publish_files(state,projects,project_id,&mut progress,manager);
 }
 let (routed,entry)=route_worker(gateways,progress.pinned_worker.as_deref()).map_err(|_|anyhow::anyhow!("当前没有活动 Worker；先完成 Worker 自动准备"))?;
 let worker_id=routed.to_owned();
 ensure!(entry.preflight_passed,"当前会话尚未完成 Worker 自动准备；配置 Worker 不等于可提交");
 let manager=&mut entry.manager;
 ensure!(manager.used_slots()?==0,"configured worker has no available slot；请先查询或处理占位任务");
 if let Some(action)=progress.active.as_deref() {
  match manager.action_run(action)? {
   // §6.4 case 5: the ledger holds no record of this dispatch at all (crash
   // between saving `active` and inserting the run row) → redispatch.
   None=>{
    progress.active=None;
    projects.save_direct(project_id,progress.clone())?;
   },
   Some(run)=>if manager.assignment_record(&run)?.is_none() {
    // §6.4 case 5: the run row exists but its assignment record is missing;
    // a start requires the assignment, so no start ever left this controller.
    // Clear the cursor and redispatch instead of blocking on the debris.
    progress.active=None;
    projects.save_direct(project_id,progress.clone())?;
   } else {
    reconcile_direct(projects,&run,!manager.slot_held(&run)?)?;
    progress=super::direct_work::Progress::load(projects,project_id,&document)?;
    if progress.pending_save.is_some(){return publish_files(state,projects,project_id,&mut progress,Some(manager));}
   }
  }
 }
 ensure!(!progress.finished() && progress.pending_save.is_none() && progress.active.is_none(),"请先核实上一任务，未重新派工");
 // §6.1: prove the signed envelope can still carry the largest completed-file
 // block before the first step, instead of failing at step k on dispatch.
 progress.preflight(projects,project_id,&document)?;
 let mut latest:Option<Run>=None;
 for run in manager.runs()? {
  let w=&run.detail["project_work"];
  if w["project_id"]!=project_id || w["document"]["version"]!=document.version || w["document"]["sha256"]!=document.sha256 {continue;}
  // §6.4 case 5: a run without its assignment record never reached the
  // worker; it holds no slot and must not block redispatch.
  if manager.assignment_record(&run)?.is_none() {continue;}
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
   && run.detail["retry_safe"]==true && run.status=="failed" && !manager.slot_held(run)?,"仅可重试当前版本中有退出证明的失败步骤");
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
    ensure!(!manager.slot_held(&run)?,"旧任务名额尚未释放；先查询或放弃");
    // §6.6: abandoning is only a local decision; the Worker child may still
    // hold the runner lock. Wait gateway timeout + 30s from the old run's
    // assigned_at (gateway timeout + 30s; 750s with the P3-L 660s window)
    // before dispatching a new run.
    let wait=manager.config().timeout_secs.saturating_add(30);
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
 let cancel=Arc::new(AtomicBool::new(false));
 *shared.dispatch_cancel.lock().map_err(|_|anyhow::anyhow!("取消通道不可用"))?=Some((project_id.to_owned(),request_id,Arc::clone(&cancel)));
 let _registration=DispatchRegistration(shared);
 let actor=Actor::Local("direct-ssh-manager".into());
 loop {
  ensure!(!shared.stop.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire),"队列已停止，已保存此前成果");
  // Re-route every step to the chosen worker; the pin (or the worker picked
  // above) keeps the whole submission on one machine.
  let entry=route_worker(gateways,Some(&worker_id))?.1;
  let manager=&mut entry.manager;
  let lease={
   let mut credentials=shared.credentials.lock().map_err(|_|anyhow::anyhow!("session credentials unavailable"))?;
   credentials.clear_if_expired(now());
   credentials.take_for_dispatch_for(&worker_id).context("当前 Worker 凭据不可用；请重新准备 Worker 后继续")?
  };
  ensure!(lease.has_model_token(),"当前 Worker 的模型凭据不可用；请重新准备 Worker");
  // §6.3/§6.9: a retry is a new run (new run_id, attempt 1, new action_id).
  // The Worker's Retry primitive requires the previous attempt to be finished
  // in its ledger, which a failed execution never is.
  let work=progress.work(projects,project_id,document.clone())?;
  let mut transport=factory.project_transport(manager.config().clone(),lease,Arc::clone(&cancel))?;
  ensure!(!shared.stop.load(Ordering::Acquire) && !cancel.load(Ordering::Acquire),"队列已停止，未派工");
  progress.begin_step(retry.is_some() || fresh_failure)?;
  progress.active=Some(work.action_id.clone());
  projects.save_direct(project_id,progress.clone())?;
  snapshot.projects=projects.snapshots();
  publish_snapshot(shared,snapshot);
  let index=progress.completed.len();
  emit(LiveOutput::Stage(StageEvent{stage:"step_started".into(),elapsed_ms:0,detail:format!("{}/{} {}",index+1,progress.plan.len(),progress.plan[index].path)}));
  let outcome=manager.dispatch_project_stream(&actor,&work,&mut transport,now(),emit);
  let result=match outcome {
   Ok(result)=>result,
   Err(e)=>{
    match manager.action_run(&work.action_id)? {
     Some(run) if run.status=="failed" && run.detail["retry_safe"]==true => reconcile_direct(projects,&run,true)?,
     Some(run) if run.status!="queued" => {},
     _=>{
      progress.active=None;
      projects.save_direct(project_id,progress)?;
     }
    }
    return Err(e);
   }
  };
  let stopped=cancel.load(Ordering::Acquire);
  let mut value=serde_json::to_value(&result)?;
  let run=if stopped && result.status=="unknown" {
   let run=manager.user_cancel(&result.run_id,"用户请求取消：Manager 已停止本次传输；远端退出证据未取得",now())?;
   value["cancel"]=json!(true);value["slot_reserved"]=json!(false);value["status"]=json!(run.status);
   emit(LiveOutput::Stage(StageEvent{stage:"cancelled".into(),elapsed_ms:0,detail:"已取消传输；未取得远端退出证据".into()}));
   run
  } else {manager.run(&result.run_id)?};
  value["project_id"]=json!(project_id);value["document_version"]=json!(document.version);value["document_sha256"]=json!(document.sha256);
  let _=append_diag(state,if retry.is_some(){"retry_result"}else{"dispatch_result"},&format!("run_id={} status={} project={project_id}",run.id,run.status));
  reconcile_direct(projects,&run,!manager.slot_held(&run)?)?;
  if run.status!="done" {
   // §6.3-A: one non-human retry for proven, retryable failures. A new run
   // carries a new action_id; the step's attempt counter bounds the chain.
   if run.status=="failed" && run.detail["retry_safe"]==true && retry.is_none() {
    let failed=super::direct_work::Progress::load(projects,project_id,&document)?;
    if auto_retry_allowed(&failed,&run) {
     let step=failed.completed.len()+1;
     let code=failed.failed.as_ref().and_then(|failure|failure.code.as_deref()).unwrap_or("internal");
     emit(LiveOutput::Stage(StageEvent{stage:"step_retry".into(),elapsed_ms:0,
      detail:format!("第 {step} 步失败（{code}），自动重试一次")}));
     progress=failed;
     continue;
    }
   }
   return Ok(value);
  }
  progress=super::direct_work::Progress::load(projects,project_id,&document)?;
  ensure!(progress.pending_save.as_ref().is_some_and(|s|s.run_id==run.id),"未取得相符的步骤产物");
  let saved=publish_files(state,projects,project_id,&mut progress,Some(manager))?;
  value["artifact_dir"]=saved["artifact_dir"].clone();value["artifact_files"]=saved["artifact_files"].clone();
  value["steps_completed"]=json!(progress.completed.len());value["steps_total"]=json!(progress.plan.len());
  emit(LiveOutput::Stage(StageEvent{stage:"step_saved".into(),elapsed_ms:0,detail:format!("{}/{}",progress.completed.len(),progress.plan.len())}));
  if progress.finished() || stopped || shared.stop.load(Ordering::Acquire) || retry.is_some(){return Ok(value);}
  let available=|worker:&str|shared.credentials.lock().map(|credentials|credentials.is_available_for(worker)).unwrap_or(false);
  project_gateways(gateways,snapshot,&available)?;
 }
}

/// Project every prepared worker into the snapshot. `snapshot.gateways` is the
/// authoritative per-worker list; the legacy single `snapshot.gateway` alias
/// stays the least-loaded ready worker (used_slots, then worker_id) so the
/// existing UI and tests keep reading one view. Runs are merged across
/// managers, each flagged by its own worker's availability.
fn project_gateways(gateways:&std::collections::BTreeMap<String,WorkerGateway>,snapshot:&mut AppSnapshot,available:&dyn Fn(&str)->bool)->Result<()> {
 let mut runs:Vec<RunView>=Vec::new();
 let mut used_total:u32=0;
 snapshot.gateways=Vec::new();
 for (worker_id,entry) in gateways.iter() {
  let config=entry.manager.config();
  let used=entry.manager.used_slots()?;
  used_total+=used;
  snapshot.gateways.push(GatewayView{worker_id:config.worker_id.clone(),host:config.host.clone(),remote_verified:false,preflight_passed:entry.preflight_passed,credentials_available:available(worker_id),used_slots:used,artifact_sha256:config.artifact_sha256.clone()});
  let credentials_available=available(worker_id);
  runs.extend(entry.manager.runs()?.into_iter().map(|run|{
   let terminal=super::store::is_terminal_status(&run.status);
   let retry_safe=run.detail.get("retry_safe")==Some(&json!(true));
   let can_query=credentials_available&&!terminal&&!matches!(run.status.as_str(),"queued"|"accepted");
   let can_takeover=can_query && (matches!(run.status.as_str(),"unknown"|"cancel_pending") || run.detail["reattach"]["generation"].as_u64().unwrap_or(0)>0);
   let can_abandon=matches!(run.status.as_str(),"unknown"|"cancel_pending")||(matches!(run.status.as_str(),"failed"|"cancelled")&&!retry_safe&&entry.manager.slot_held(&run).unwrap_or(false));
   let can_retry=credentials_available&&matches!(run.status.as_str(),"failed")&&retry_safe&&run.detail.get("project_work").is_some();
   RunView{run:redacted_run(run),read_only:true,can_status:false,can_approvals:false,can_decide:false,can_report:false,can_retry,can_cancel:false,
     can_query,can_takeover,can_abandon,
     disabled_reason:Some("SSH执行证据来自同一账本；未确认终态保留名额，不自动重跑".into())}
  }));
 }
 snapshot.gateway=snapshot.gateways.iter().min_by_key(|view|(view.used_slots,view.worker_id.clone())).cloned();
 snapshot.role="direct SSH Manager; config-only, remote not verified".into();
 snapshot.runs=runs;
 snapshot.unfinished=snapshot.runs.iter().filter(|view|!super::store::is_terminal_status(&view.run.status)).count().max(used_total as usize);
 Ok(())
}
