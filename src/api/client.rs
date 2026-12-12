//! M2 HTTP `Backend`: the GUI/CLI speak the daemon's HTTP/JSON + SSE contract
//! instead of holding the engine in-process. The workbench no longer opens the
//! backend's SQLite or config files directly; it submits `/v1/commands`, reads
//! `/v1/snapshot` for the first view, and follows `/v1/events` (SSE) for the
//! live snapshot, model output, and command results.
//!
//! One background thread owns a long-lived SSE subscription and decodes frames
//! into shared state. For `/v1/commands`, `try_submit` returns the daemon's
//! request_id (acceptance, not completion), and the `CommandResult` arrives on
//! the stream. Skill operations use their dedicated REST routes instead;
//! their responses are queued as client-local `CommandResult`s for the GUI.

use super::backend::Backend;
use super::contract;
use crate::core::live_output::LiveOutput;
use crate::core::service::{
    AppSnapshot, CommandResult, LiveOutputEvent, ServiceError, SubmitError, UiCommand,
};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(30);
const INITIAL_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(15);

fn offline_snapshot() -> Arc<AppSnapshot> {
    // A minimal "backend not reachable yet" view; replaced by the first
    // snapshot frame from the daemon. mode=Real is a safe default; the daemon's
    // own snapshot carries the real mode shortly after.
    let value = serde_json::json!({
        "mode": "real", "role": "", "readiness": "not_ready", "actor": null,
        "observed_at": 0, "running": false, "dependencies": [], "runs": [],
        "nodes": [], "approvals": [], "errors": [], "unfinished": 0,
        "projects": [], "gateway": null, "provision_ledger": null
    });
    Arc::new(serde_json::from_value(value).expect("offline snapshot default"))
}

/// All mutable client state, written by the SSE reader thread and drained by the
/// UI. One `Mutex` keeps `snapshot`/`live`/`results` mutually consistent.
#[derive(Default)]
struct State {
    snapshot: Option<Arc<AppSnapshot>>,
    live: Vec<LiveOutputEvent>,
    results: Vec<CommandResult>,
    last_error: Option<String>,
    connected: bool,
}

struct Shared {
    state: Mutex<State>,
    stopped: AtomicBool,
}

impl Shared {
    fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(State::default()), stopped: AtomicBool::new(false) })
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    fn current_snapshot(&self) -> Arc<AppSnapshot> {
        self.lock().snapshot.clone().unwrap_or_else(offline_snapshot)
    }
}

/// A GUI/CLI-side `Backend` over a running `agentranchd` at `base` (e.g.
/// `http://127.0.0.1:PORT`). The base URL comes from
/// `<state-dir>/api-endpoint.json` (`HttpBackend::discover`) or is supplied.
pub struct HttpBackend {
    base: String,
    state_dir: Option<PathBuf>,
    client: reqwest::blocking::Client,
    shared: Arc<Shared>,
    reader: Option<DisconnectHandle>,
    instance: Arc<Mutex<Option<String>>>,
    next_skill_receipt: AtomicU64,
}

struct DisconnectHandle {
    alive: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DisconnectHandle {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl HttpBackend {
    /// Discover the live endpoint under a state directory (`api-endpoint.json`).
    pub fn discover(state_dir: &Path) -> anyhow::Result<Self> {
        let base = read_endpoint_base(state_dir)?;
        Self::connect(&base, Some(state_dir.to_path_buf()))
    }

    /// Connect directly to a known base URL (`http://127.0.0.1:PORT`).
    pub fn connect(base: &str, state_dir: Option<PathBuf>) -> anyhow::Result<Self> {
        let base = base.trim_end_matches('/').to_owned();
        anyhow::ensure!(
            base.starts_with("http://") || base.starts_with("https://"),
            "backend base must be an http origin"
        );
        let client = reqwest::blocking::Client::builder()
            .timeout(SUBSCRIBE_TIMEOUT)
            .build()
            .map_err(|e| anyhow::anyhow!("build http client: {e}"))?;
        let shared = Shared::new();
        // Seed the initial snapshot over a short GET so the UI shows something
        // before the SSE reader's first frame lands.
        if let Ok(snapshot) = fetch_snapshot(&client, &base) {
            shared.lock().snapshot = Some(Arc::new(snapshot));
        }
        let instance = Arc::new(Mutex::new(None));
        let mut backend = Self {
            base, state_dir, client, shared, reader: None, instance,
            // REST operations have no daemon request ID. Keep their locally
            // delivered receipts out of the daemon's ascending ID sequence.
            next_skill_receipt: AtomicU64::new(u64::MAX),
        };
        backend.spawn_reader()?;
        Ok(backend)
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    pub fn state_dir(&self) -> Option<&Path> {
        self.state_dir.as_deref()
    }

    fn spawn_reader(&mut self) -> anyhow::Result<()> {
        let base = self.base.clone();
        let shared = self.shared.clone();
        let instance = self.instance.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let alive_thread = alive.clone();
        let join = std::thread::Builder::new()
            .name("http-backend-sse".into())
            .spawn(move || run_reader(base, shared, instance, alive_thread))
            .map_err(|e| anyhow::anyhow!("spawn sse reader: {e}"))?;
        self.reader = Some(DisconnectHandle { alive, join: Some(join) });
        Ok(())
    }
}

fn read_endpoint_base(state_dir: &Path) -> anyhow::Result<String> {
    let path = state_dir.join("api-endpoint.json");
    let raw = std::fs::read(&path).map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
    let value: serde_json::Value =
        serde_json::from_slice(&raw).map_err(|_| anyhow::anyhow!("decode api-endpoint.json"))?;
    anyhow::ensure!(value["schema"] == "api-endpoint/1", "unexpected api-endpoint schema");
    let url = value["url"].as_str().ok_or_else(|| anyhow::anyhow!("api-endpoint url missing"))?;
    anyhow::ensure!(
        url.starts_with("http://") || url.starts_with("https://"),
        "api-endpoint url is not an http origin"
    );
    Ok(url.trim_end_matches('/').to_owned())
}

fn fetch_snapshot(client: &reqwest::blocking::Client, base: &str) -> anyhow::Result<AppSnapshot> {
    let reply = client
        .get(format!("{base}/v1/snapshot"))
        .timeout(INITIAL_SNAPSHOT_TIMEOUT)
        .send()
        .map_err(|e| anyhow::anyhow!("GET /v1/snapshot: {e}"))?;
    let reply = reply.error_for_status().map_err(|e| anyhow::anyhow!("/v1/snapshot status: {e}"))?;
    let bytes = reply.bytes().map_err(|e| anyhow::anyhow!("read snapshot: {e}"))?;
    serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("decode snapshot: {e}"))
}

/// Background SSE reader. Reconnects with the last seen id (Last-Event-ID) so a
/// transient drop resumes without a gap; records errors rather than fabricating
/// state, and stops when the backend is told to disconnect or the server exits.
fn run_reader(base: String, shared: Arc<Shared>, instance: Arc<Mutex<Option<String>>>, alive: Arc<AtomicBool>) {
    let mut last_event_id: Option<String> = None;
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3600))
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            record_error(&shared, format!("build sse client: {error}"));
            return;
        }
    };
    while alive.load(Ordering::Acquire) && !shared.stopped.load(Ordering::Acquire) {
        let mut request = client.get(format!("{base}/v1/events")).header("accept", "text/event-stream");
        if let Some(id) = &last_event_id {
            request = request.header("last-event-id", id.clone());
        }
        if let Some(value) = instance.lock().ok().and_then(|guard| guard.clone()) {
            request = request.header("x-agentranch-instance", value);
        }
        let response = match request.send() {
            Ok(response) => match response.error_for_status() {
                Ok(response) => response,
                Err(error) => {
                    record_error(&shared, format!("/v1/events status: {error}"));
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            },
            Err(error) => {
                record_error(&shared, format!("GET /v1/events: {error}"));
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        if let Some(value) = response.headers().get("x-agentranch-instance").and_then(|v| v.to_str().ok()) {
            if let Ok(mut guard) = instance.lock() {
                *guard = Some(value.to_owned());
            }
        }
        let reader = BufReader::new(response);
        read_stream(reader, &shared, &mut last_event_id, &alive);
        if alive.load(Ordering::Acquire) && !shared.stopped.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}

fn read_stream(
    reader: BufReader<reqwest::blocking::Response>,
    shared: &Arc<Shared>,
    last_event_id: &mut Option<String>,
    alive: &Arc<AtomicBool>,
) {
    let mut event_name = String::new();
    let mut data = String::new();
    for line in reader.lines() {
        if !alive.load(Ordering::Acquire) || shared.stopped.load(Ordering::Acquire) {
            return;
        }
        let Ok(line) = line else { return };
        if line.is_empty() {
            dispatch_frame(shared, &event_name, &data);
            event_name.clear();
            data.clear();
            continue;
        }
        if let Some(rest) = line.strip_prefix("id:") {
            let id = rest.trim();
            if !id.is_empty() {
                *last_event_id = Some(id.to_owned());
            }
        } else if let Some(rest) = line.strip_prefix("event:") {
            event_name = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
}

fn dispatch_frame(shared: &Arc<Shared>, event: &str, data: &str) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else { return };
    match event {
        "snapshot" => {
            if let Ok(snapshot) = serde_json::from_value::<AppSnapshot>(value) {
                let mut state = shared.lock();
                state.snapshot = Some(Arc::new(snapshot));
                state.connected = true;
                state.last_error = None;
            }
        }
        "live_output" => {
            if let Ok(event) = decode_live_output(&value) {
                shared.lock().live.push(event);
            }
        }
        "command_result" => {
            if let Ok(result) = decode_command_result(&value) {
                shared.lock().results.push(result);
            }
        }
        // event_unavailable: the ring dropped older frames; the next snapshot is
        // authoritative, so nothing to queue.
        _ => {}
    }
}

fn decode_live_output(value: &serde_json::Value) -> Result<LiveOutputEvent, serde_json::Error> {
    #[derive(serde::Deserialize)]
    struct WireLive {
        request_id: u64,
        project_id: String,
        output: LiveOutput,
        received_bytes: usize,
        truncated: bool,
    }
    let wire: WireLive = serde_json::from_value(value.clone())?;
    Ok(LiveOutputEvent {
        request_id: wire.request_id,
        project_id: wire.project_id,
        output: wire.output,
        // received_at is process-local Instant and omitted on the wire.
        received_at: Instant::now(),
        received_bytes: wire.received_bytes,
        truncated: wire.truncated,
    })
}

fn decode_command_result(value: &serde_json::Value) -> anyhow::Result<CommandResult> {
    // Wire shape is the contract `CommandResponse`: {request_id,result} or
    // {request_id,error}, delivered as the SSE `data` object.
    let request_id = value
        .get("request_id")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| anyhow::anyhow!("command_result missing request_id"))?;
    if let Some(error) = value.get("error") {
        let error: ServiceError =
            serde_json::from_value(error.clone()).map_err(|_| anyhow::anyhow!("command_result error malformed"))?;
        return Ok(CommandResult { request_id, result: Err(error) });
    }
    let result = value.get("result").cloned().unwrap_or(serde_json::Value::Null);
    Ok(CommandResult { request_id, result: Ok(result) })
}

fn record_error(shared: &Arc<Shared>, error: String) {
    shared.lock().last_error = Some(error);
}

/// Map a daemon `POST /v1/commands` 503 error code onto a [`SubmitError`]. The
/// daemon uses 503 for several distinct meanings; only `unavailable` (ingress
/// closed / core stopped) means the backend is really going away. `busy` and the
/// deferred routes are known non-acceptance (retry later); `acceptance_unknown`
/// may already be running and must never be retried automatically.
fn submit_error_for_503(code: Option<&str>) -> SubmitError {
    match code {
        Some("busy") | Some("import_deferred") | Some("route_deferred") => SubmitError::Busy,
        Some("acceptance_unknown") => SubmitError::AcceptanceUnknown,
        // `unavailable` and any unreadable 503: the safe reading is that the
        // backend is not there to take the command.
        _ => SubmitError::Stopped,
    }
}

impl HttpBackend {
    fn skill_request(&self, command: UiCommand) -> Result<serde_json::Value, ServiceError> {
        use crate::core::skills::{ProjectSkillRef, SKILL_UPLOAD_LIMIT, parse_id};
        use reqwest::Method;
        use serde_json::json;

        let error = |code: &str, message: &str, next_step: &str| ServiceError {
            code: code.into(), message: message.into(), next_step: next_step.into(),
        };
        let item = |id: &str| {
            parse_id(id).map(|_| format!("{}/v1/skills/{id}", self.base))
                .map_err(|_| error("bad_id", "无效的技能版本", "刷新技能列表后重新选择"))
        };
        let binding = |id: &str| {
            uuid::Uuid::parse_str(id).map(|id| format!("{}/v1/projects/{id}/skills", self.base))
                .map_err(|_| error("bad_id", "无效的项目标识", "刷新项目列表后重新选择"))
        };
        let collection = || format!("{}/v1/skills", self.base);
        let request = match command {
            UiCommand::SkillsList => self.client.get(collection()),
            UiCommand::SkillDetail { id } => self.client.get(item(&id)?),
            UiCommand::SkillDelete { id } => self.client.request(Method::DELETE, item(&id)?),
            UiCommand::ProjectSkills { project_id } => self.client.get(binding(&project_id)?),
            UiCommand::ProjectSkillsBind { project_id, skills } => {
                let skills: Vec<_> = skills.into_iter().map(|(id, confirm_private)| ProjectSkillRef { id, confirm_private }).collect();
                self.client.put(binding(&project_id)?).json(&json!({"skills": skills}))
            }
            UiCommand::SkillImport { path } => {
                // This path belongs to the GUI host. Send only the bounded ZIP bytes.
                let mut bytes = Vec::new();
                std::fs::File::open(path).and_then(|file| file.take(SKILL_UPLOAD_LIMIT as u64 + 1).read_to_end(&mut bytes))
                    .map_err(|_| error("skill_zip_unreadable", "无法读取选中的 ZIP", "核对文件路径后重新选择"))?;
                if bytes.len() > SKILL_UPLOAD_LIMIT {
                    return Err(error("payload_too_large", "技能 ZIP 超过 8 MiB", "选择较小的技能 ZIP"));
                }
                self.client.post(collection()).header("content-type", "application/zip").body(bytes)
            }
            _ => unreachable!("only skill commands use the skill routes"),
        };
        let reply = request.send().map_err(|_| error("skill_http", "未收到技能操作结果", "先刷新列表或绑定，核对状态后再操作"))?;
        let status = reply.status();
        let value: serde_json::Value = reply.json().map_err(|_| {
            error("skill_http", "技能接口的响应无法读取", "先刷新列表或绑定，核对后台状态")
        })?;
        if status.is_success() {
            Ok(value)
        } else {
            Err(serde_json::from_value(value["error"].clone()).unwrap_or_else(|_| {
                error("skill_http", "后台拒绝了技能操作", "刷新技能列表后检查操作是否可用")
            }))
        }
    }
}

impl Backend for HttpBackend {
    fn try_submit(&self, command: UiCommand) -> Result<u64, SubmitError> {
        if crate::core::service::is_skill_command(&command) {
            if self.shared.stopped.load(Ordering::Acquire) {
                return Err(SubmitError::Stopped);
            }
            let request_id = self.next_skill_receipt.fetch_sub(1, Ordering::Relaxed);
            let result = self.skill_request(command);
            self.shared.lock().results.push(CommandResult { request_id, result });
            return Ok(request_id);
        }
        let body = contract::encode_command(&command).map_err(|_| SubmitError::Stopped)?;
        let reply = self
            .client
            .post(format!("{}/v1/commands", self.base))
            .header("content-type", "application/json")
            .body(body)
            .send();
        let reply = match reply {
            Ok(reply) => reply,
            Err(_) => return Err(SubmitError::Stopped),
        };
        let status = reply.status();
        if status.as_u16() == 503 {
            // The 503 family carries several distinct meanings; only `unavailable`
            // (ingress closed / core stopped) is genuinely "backend stopped". Map
            // by the error envelope's code so the GUI does not tell the user to
            // reopen the workbench for a transient `busy`, and a command whose
            // acceptance is `acceptance_unknown` is never treated as retryable.
            let code = reply.json::<serde_json::Value>().ok()
                .and_then(|value| value.get("error").and_then(|error| error.get("code"))
                    .and_then(|code| code.as_str()).map(str::to_owned));
            return Err(submit_error_for_503(code.as_deref()));
        }
        if status.as_u16() == 409 || status.as_u16() == 403 || status.as_u16() == 422 {
            // The daemon understood the command and refused it (busy, disabled by
            // policy, or malformed). That is "not accepted", not "backend stopped";
            // mapping it to Stopped would tell the user to reopen the workbench.
            return Err(SubmitError::Busy);
        }
        if !status.is_success() {
            return Err(SubmitError::Stopped);
        }
        let value: serde_json::Value = match reply.json() {
            Ok(value) => value,
            Err(_) => return Err(SubmitError::Stopped),
        };
        value.get("request_id").and_then(|v| v.as_u64()).ok_or(SubmitError::Stopped)
    }

    fn drain_updates(&mut self) -> (Vec<LiveOutputEvent>, Vec<CommandResult>) {
        let mut state = self.shared.lock();
        let live = std::mem::take(&mut state.live);
        let results = std::mem::take(&mut state.results);
        (live, results)
    }

    fn snapshot(&mut self) -> Arc<AppSnapshot> {
        self.shared.current_snapshot()
    }

    fn request_stop(&self) {
        // The daemon is a separate process with manual lifecycle (design §8):
        // closing the GUI client must NOT stop it. There is no `stop` command
        // in the contract; we simply stop following the stream. The daemon
        // keeps running and its snapshot stays available to the next client.
        self.shared.stopped.store(true, Ordering::Release);
    }

    fn disconnect(&self) {
        self.shared.stopped.store(true, Ordering::Release);
    }

    fn waits_for_stop_on_close(&self) -> bool {
        // The daemon is a separate process; closing this GUI client must not (and
        // cannot) stop it, so the close flow must not wait for a stopped snapshot.
        false
    }
}

#[cfg(test)]
mod tests {
    use super::{submit_error_for_503, SubmitError};

    #[test]
    fn a_full_queue_is_busy_not_stopped() {
        // `busy` means the command was not accepted; the backend is fine.
        assert_eq!(submit_error_for_503(Some("busy")), SubmitError::Busy);
    }

    #[test]
    fn deferred_routes_are_busy() {
        assert_eq!(submit_error_for_503(Some("import_deferred")), SubmitError::Busy);
        assert_eq!(submit_error_for_503(Some("route_deferred")), SubmitError::Busy);
    }

    #[test]
    fn acceptance_unknown_is_never_retryable() {
        assert_eq!(submit_error_for_503(Some("acceptance_unknown")), SubmitError::AcceptanceUnknown);
    }

    #[test]
    fn unavailable_and_unreadable_503_are_stopped() {
        assert_eq!(submit_error_for_503(Some("unavailable")), SubmitError::Stopped);
        assert_eq!(submit_error_for_503(None), SubmitError::Stopped);
        assert_eq!(submit_error_for_503(Some("something_else")), SubmitError::Stopped);
    }
}
