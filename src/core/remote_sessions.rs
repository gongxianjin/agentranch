//! Remote interactive AI coding sessions (P0).
//!
//! The local GUI only renders state; each session is a bundled Python helper
//! (tools/paramiko_session.py) that opens an SSH PTY to a worker and relays
//! bytes between the helper's stdin/stdout and the remote shell. The password
//! travels in a length-framed stdin field and is never placed on argv/env.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const SESSION_MAGIC: &[u8] = b"AO-PARAMIKO-SESSION/1\n";
const MAX_METADATA: usize = 64 * 1024;
const MAX_PASSWORD: usize = 16 * 1024;
const MAX_OUTPUT_BYTES: usize = 512 * 1024;
const MAX_DETAIL_BYTES: usize = 8 * 1024;
const PARAMIKO_SESSION_HELPER: &str = "tools/paramiko_session.py";
const PARAMIKO_RUNTIME: &str = "runtime/python/python.exe";

#[derive(Clone, PartialEq, Eq)]
pub struct SessionSpec {
    pub label: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub known_hosts: String,
    pub command: String,
    pub cols: u16,
    pub rows: u16,
    /// interactive | simple_task
    pub mode: String,
}
impl std::fmt::Debug for SessionSpec {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SessionSpec")
            .field("label", &self.label)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("known_hosts", &self.known_hosts)
            .field("command", &self.command)
            .field("cols", &self.cols)
            .field("rows", &self.rows)
            .field("mode", &self.mode)
            .finish()
    }
}
impl Drop for SessionSpec {
    fn drop(&mut self) { self.password.clear(); }
}
impl SessionSpec {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.host.trim().is_empty() && self.host.len() <= 255, "host is required");
        ensure!(
            !self.host.starts_with('-')
                && self.host.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b)),
            "host contains unsupported characters"
        );
        ensure!(self.port > 0, "port must be 1..65535");
        ensure!(
            !self.username.is_empty()
                && self.username.len() <= 256
                && !self.username.starts_with('-')
                && self.username.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
            "username contains unsupported characters"
        );
        ensure!(!self.password.is_empty() && self.password.len() <= MAX_PASSWORD, "worker password is required");
        ensure!(!self.command.trim().is_empty() && self.command.len() <= 8192, "remote command is required");
        ensure!(!self.command.contains('\0') && !self.command.contains('\n'), "remote command is single-line");
        ensure!(self.label.len() <= 256, "label is too long");
        ensure!(self.mode == "interactive" || self.mode == "simple_task", "session mode must be interactive or simple_task");
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionView {
    pub id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub command: String,
    /// interactive | simple_task
    pub mode: String,
    /// starting | running | exited | failed | stopped
    pub status: String,
    pub exit_code: Option<i32>,
    pub output: String,
    pub truncated: bool,
    pub detail: String,
}

/// In-process log for one session: a bounded output ring plus the monotonic
/// byte watermark (`total_bytes`) that drives incremental tail reads.
#[derive(Default)]
pub struct SessionLog {
    output: Vec<u8>,
    truncated: bool,
    detail: Vec<u8>,
    status: String,
    exit_code: Option<i32>,
    total_bytes: u64,
}
impl SessionLog {
    pub fn append_output(&mut self, bytes: &[u8]) {
        self.total_bytes += bytes.len() as u64;
        self.output.extend_from_slice(bytes);
        if self.output.len() > MAX_OUTPUT_BYTES {
            let excess = self.output.len() - MAX_OUTPUT_BYTES;
            self.output.drain(..excess);
            self.truncated = true;
        }
    }
    fn append_detail(&mut self, bytes: &[u8]) {
        self.detail.extend_from_slice(bytes);
        if self.detail.len() > MAX_DETAIL_BYTES {
            let excess = self.detail.len() - MAX_DETAIL_BYTES;
            self.detail.drain(..excess);
        }
    }
    /// Bytes written after `offset` plus the new watermark. `None` when the
    /// id/watermark has no growth. An offset inside the truncated region is
    /// answered from the retained start; the watermark still advances to the
    /// true total.
    pub fn tail_since(&self, offset: u64) -> Option<(u64, Vec<u8>)> {
        if offset >= self.total_bytes { return None; }
        let retained_start = self.total_bytes - self.output.len() as u64;
        let from = offset.max(retained_start);
        let start = (from - retained_start) as usize;
        Some((self.total_bytes, self.output[start..].to_vec()))
    }
}

struct SessionRuntime {
    child: Mutex<Option<Child>>,
    stdin: Mutex<Option<ChildStdin>>,
    stop: AtomicBool,
}

struct Entry {
    spec: SessionSpec,
    id: String,
    log: Arc<Mutex<SessionLog>>,
    runtime: Option<Arc<SessionRuntime>>,
}

/// Default concurrent sessions per worker host; overridable from the UI.
pub const DEFAULT_WORKER_CAPACITY: usize = 3;

pub struct RemoteSessions {
    interpreter: PathBuf,
    helper: PathBuf,
    entries: Mutex<Vec<Entry>>,
    capacities: Mutex<std::collections::HashMap<String, usize>>,
}

impl RemoteSessions {
    /// Default bundled paths beside the running executable.
    pub fn bundled() -> Result<Self> {
        let executable = std::env::current_exe().context("current executable path unavailable")?;
        let parent = executable.parent().context("current executable directory unavailable")?;
        Ok(Self { interpreter: parent.join(PARAMIKO_RUNTIME), helper: parent.join(PARAMIKO_SESSION_HELPER), entries: Mutex::new(Vec::new()), capacities: Mutex::new(std::collections::HashMap::new()) })
    }
    /// Explicit interpreter/helper paths (tests and packages).
    pub fn with_paths(interpreter: PathBuf, helper: PathBuf) -> Self {
        Self { interpreter, helper, entries: Mutex::new(Vec::new()), capacities: Mutex::new(std::collections::HashMap::new()) }
    }

    pub fn capacity(&self, host: &str) -> usize {
        self.capacities.lock().ok().and_then(|map| map.get(host).copied()).unwrap_or(DEFAULT_WORKER_CAPACITY)
    }

    pub fn set_capacity(&self, host: &str, limit: usize) {
        if let Ok(mut map) = self.capacities.lock() { map.insert(host.to_owned(), limit.max(1)); }
    }

    fn active_count(&self, entries: &[Entry], host: &str) -> usize {
        entries.iter().filter(|entry| entry.spec.host == host && entry.log.lock().map(|state| state.status == "running" || state.status == "starting").unwrap_or(false)).count()
    }

    pub fn start(&self, spec: SessionSpec) -> Result<String> {
        spec.validate()?;
        let id = uuid::Uuid::new_v4().to_string();
        let queued = {
            let entries = self.entries.lock().map_err(|_| anyhow::anyhow!("session registry unavailable"))?;
            self.active_count(&entries, &spec.host) >= self.capacity(&spec.host)
        };
        if queued {
            let log = Arc::new(Mutex::new(SessionLog { status: "queued".into(), ..Default::default() }));
            self.entries.lock().map_err(|_| anyhow::anyhow!("session registry unavailable"))?.push(Entry { spec, id: id.clone(), log, runtime: None });
            return Ok(id);
        }
        let log = Arc::new(Mutex::new(SessionLog { status: "starting".into(), ..Default::default() }));
        self.entries.lock().map_err(|_| anyhow::anyhow!("session registry unavailable"))?.push(Entry { spec: spec.clone(), id: id.clone(), log: Arc::clone(&log), runtime: None });
        match self.spawn_entry(&id, &spec, Arc::clone(&log)) {
            Ok(runtime) => {
                if let Ok(mut state) = log.lock() { state.status = "running".into(); }
                if let Ok(mut entries) = self.entries.lock() {
                    if let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) { entry.runtime = Some(runtime); }
                }
                Ok(id)
            }
            Err(error) => {
                if let Ok(mut entries) = self.entries.lock() { entries.retain(|entry| entry.id != id); }
                Err(error)
            }
        }
    }

    /// Promote queued sessions whose worker has free capacity.
    pub fn pump(&self) {
        loop {
            let next = {
                let Ok(entries) = self.entries.lock() else { return; };
                let mut chosen = None;
                for (index, entry) in entries.iter().enumerate() {
                    let is_queued = entry.log.lock().map(|state| state.status == "queued").unwrap_or(false);
                    if !is_queued || entry.runtime.is_some() { continue; }
                    if self.active_count(&entries, &entry.spec.host) >= self.capacity(&entry.spec.host) { continue; }
                    if let Ok(mut state) = entry.log.lock() { state.status = "starting".into(); }
                    chosen = Some((index, entry.id.clone(), entry.spec.clone(), Arc::clone(&entry.log)));
                    break;
                }
                chosen
            };
            let Some((index, id, spec, log)) = next else { return; };
            match self.spawn_entry(&id, &spec, Arc::clone(&log)) {
                Ok(runtime) => {
                    if let Ok(mut state) = log.lock() { state.status = "running".into(); }
                    if let Ok(mut entries) = self.entries.lock() {
                        if let Some(entry) = entries.get_mut(index) { entry.runtime = Some(runtime); }
                    }
                }
                Err(error) => {
                    if let Ok(mut state) = log.lock() {
                        state.status = "failed".into();
                        state.append_detail(format!("{error:#}").as_bytes());
                    }
                }
            }
        }
    }

    fn spawn_entry(&self, id: &str, spec: &SessionSpec, log: Arc<Mutex<SessionLog>>) -> Result<Arc<SessionRuntime>> {
        spec.validate()?;
        ensure!(self.interpreter.is_file(), "bundled Python runtime is missing: {}", self.interpreter.display());
        ensure!(self.helper.is_file(), "Paramiko session helper is missing: {}", self.helper.display());
        let frame = build_frame(spec)?;
        let mut command = Command::new(&self.interpreter);
        command.args(["-I", "-B", self.helper.to_string_lossy().as_ref()]);
        command.env_clear();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
            let system_root = std::env::var("SystemRoot")
                .context("Windows SystemRoot environment is required for bundled Python runtime")?;
            command.env("SystemRoot", system_root);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().context("spawn remote session helper")?;
        let mut stdin = child.stdin.take().context("session helper stdin unavailable")?;
        let mut stdout = child.stdout.take().context("session helper stdout unavailable")?;
        let mut stderr = child.stderr.take().context("session helper stderr unavailable")?;
        stdin.write_all(&frame).context("write session frame")?;
        stdin.flush().ok();
        // Clear the password copy in the frame as soon as it is written.
        let mut frame = frame;
        frame.fill(0);

        let runtime = Arc::new(SessionRuntime { child: Mutex::new(Some(child)), stdin: Mutex::new(Some(stdin)), stop: AtomicBool::new(false) });

        let out_log = Arc::clone(&log);
        std::thread::Builder::new().name(format!("session-out-{}", short(&id))).spawn(move || {
            let mut buffer = [0_u8; 8192];
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        if let Ok(mut state) = out_log.lock() { state.append_output(&buffer[..count]); }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
        let err_log = Arc::clone(&log);
        std::thread::Builder::new().name(format!("session-err-{}", short(&id))).spawn(move || {
            let mut buffer = [0_u8; 4096];
            loop {
                match stderr.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => {
                        if let Ok(mut state) = err_log.lock() {
                            state.append_detail(&buffer[..count]);
                            state.append_output(&buffer[..count]);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })?;
        let wait_log = Arc::clone(&log);
        let wait_runtime = Arc::clone(&runtime);
        std::thread::Builder::new().name(format!("session-wait-{}", short(&id))).spawn(move || {
            loop {
                if wait_runtime.stop.load(Ordering::Acquire) {
                    if let Ok(mut guard) = wait_runtime.child.lock() {
                        if let Some(child) = guard.as_mut() { let _ = child.kill(); }
                        if let Some(child) = guard.as_mut() { let _ = child.wait(); }
                        *guard = None;
                    }
                    if let Ok(mut state) = wait_log.lock() { state.status = "stopped".into(); }
                    return;
                }
                let outcome = match wait_runtime.child.lock() {
                    Ok(mut guard) => match guard.as_mut() {
                        Some(child) => match child.try_wait() {
                            Ok(Some(status)) => Some(Ok(status.code())),
                            Ok(None) => None,
                            Err(error) => Some(Err(error.to_string())),
                        },
                        None => Some(Ok(None)),
                    },
                    Err(_) => Some(Err("session process unavailable".into())),
                };
                if let Some(outcome) = outcome {
                    if let Ok(mut guard) = wait_runtime.child.lock() { *guard = None; }
                    if let Ok(mut stdin) = wait_runtime.stdin.lock() { *stdin = None; }
                    if let Ok(mut state) = wait_log.lock() {
                        match outcome {
                            Ok(Some(0)) => { state.status = "exited".into(); state.exit_code = Some(0); }
                            Ok(Some(code)) => { state.status = "failed".into(); state.exit_code = Some(code); }
                            Ok(None) => { state.status = "failed".into(); }
                            Err(error) => { state.status = "failed".into(); state.append_detail(format!("wait failed: {error}").as_bytes()); }
                        }
                    }
                    return;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
        })?;

        Ok(runtime)
    }

    pub fn send_input(&self, id: &str, bytes: &[u8]) -> Result<()> {
        ensure!(bytes.len() <= 64 * 1024, "session input exceeds 64KiB");
        let entries = self.entries.lock().map_err(|_| anyhow::anyhow!("session registry unavailable"))?;
        let entry = entries.iter().find(|entry| entry.id == id).context("unknown session")?;
        if !entry.log.lock().map(|state| state.status == "running").unwrap_or(false) {
            anyhow::bail!("session is not running");
        }
        let runtime = entry.runtime.as_ref().context("session runtime is unavailable")?;
        let mut stdin = runtime.stdin.lock().map_err(|_| anyhow::anyhow!("session stdin unavailable"))?;
        let stdin = stdin.as_mut().context("session stdin is closed")?;
        stdin.write_all(bytes)?;
        stdin.flush()?;
        Ok(())
    }

    /// Send Ctrl-C to the remote PTY line discipline.
    pub fn interrupt(&self, id: &str) -> Result<()> { self.send_input(id, b"\x03") }

    pub fn stop(&self, id: &str) -> Result<()> {
        let entries = self.entries.lock().map_err(|_| anyhow::anyhow!("session registry unavailable"))?;
        let entry = entries.iter().find(|entry| entry.id == id).context("unknown session")?;
        match &entry.runtime {
            Some(runtime) => runtime.stop.store(true, Ordering::Release),
            None => {
                if let Ok(mut state) = entry.log.lock() { state.status = "stopped".into(); }
            }
        }
        Ok(())
    }

    /// Incremental output tail for one session: `(new_watermark, bytes)`
    /// written after `offset`, or `None` for an unknown id / no growth.
    pub fn tail_since(&self, id: &str, offset: u64) -> Option<(u64, Vec<u8>)> {
        let entries = self.entries.lock().ok()?;
        let entry = entries.iter().find(|entry| entry.id == id)?;
        let state = entry.log.lock().ok()?;
        state.tail_since(offset)
    }

    pub fn views(&self) -> Vec<SessionView> {
        let Ok(entries) = self.entries.lock() else { return Vec::new(); };
        entries.iter().map(|entry| {
            let log = entry.log.lock().ok();
            SessionView {
                id: entry.id.clone(),
                label: entry.spec.label.clone(),
                host: entry.spec.host.clone(),
                port: entry.spec.port,
                username: entry.spec.username.clone(),
                command: entry.spec.command.clone(),
                mode: entry.spec.mode.clone(),
                status: log.as_ref().map(|state| state.status.clone()).unwrap_or_else(|| "unknown".into()),
                exit_code: log.as_ref().and_then(|state| state.exit_code),
                output: log.as_ref().map(|state| String::from_utf8_lossy(&state.output).into_owned()).unwrap_or_default(),
                truncated: log.as_ref().is_some_and(|state| state.truncated),
                detail: log.as_ref().map(|state| String::from_utf8_lossy(&state.detail).trim().to_owned()).unwrap_or_default(),
            }
        }).collect()
    }
}

impl Drop for RemoteSessions {
    fn drop(&mut self) {
        if let Ok(entries) = self.entries.lock() {
            for entry in entries.iter() {
                if let Some(runtime) = &entry.runtime { runtime.stop.store(true, Ordering::Release); }
            }
        }
    }
}

fn short(id: &str) -> &str { id.get(..8).unwrap_or(id) }

/// Metadata schema for the protocol-v2 helper; the frame MAGIC is a framing
/// constant only and stays at `/1`.
const SESSION_SCHEMA: &str = "ao-paramiko-session/2";

/// Manager-generated session identity: `ao-` + 8 hex digits.
fn is_valid_session_id(id: &str) -> bool {
    id.len() == 11 && id.starts_with("ao-") && id[3..].bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Frame: MAGIC + u32be(meta_len) + meta JSON + u32be(password_len) + password.
/// Generates a fresh session identity and `resume: new`.
pub fn build_frame(spec: &SessionSpec) -> Result<Vec<u8>> {
    let session_id = format!("ao-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
    build_frame_with(spec, &session_id, "new")
}

/// Frame with explicit session identity and resume mode (`new` | `attach` |
/// `query`) — protocol v2. `attach`/`query` readdress a live session by its
/// `session_id` instead of running the original command again.
pub fn build_frame_with(spec: &SessionSpec, session_id: &str, resume: &str) -> Result<Vec<u8>> {
    spec.validate()?;
    ensure!(is_valid_session_id(session_id), "session id must be `ao-` + 8 hex digits");
    ensure!(
        matches!(resume, "new" | "attach" | "query"),
        "resume must be new, attach or query"
    );
    let metadata = serde_json::json!({
        "schema": SESSION_SCHEMA,
        "session_id": session_id,
        "resume": resume,
        "host": spec.host.trim(),
        "port": spec.port,
        "user": spec.username,
        "known_hosts": spec.known_hosts,
        "command": spec.command,
        "cols": spec.cols.max(1),
        "rows": spec.rows.max(1),
        "mode": spec.mode,
    });
    let metadata = serde_json::to_vec(&metadata)?;
    let password = spec.password.as_bytes();
    ensure!(metadata.len() <= MAX_METADATA, "session metadata is oversized");
    ensure!(!password.is_empty() && password.len() <= MAX_PASSWORD, "session password is oversized");
    let mut frame = Vec::with_capacity(SESSION_MAGIC.len() + 4 + metadata.len() + 4 + password.len());
    frame.extend_from_slice(SESSION_MAGIC);
    frame.extend_from_slice(&(metadata.len() as u32).to_be_bytes());
    frame.extend_from_slice(&metadata);
    frame.extend_from_slice(&(password.len() as u32).to_be_bytes());
    frame.extend_from_slice(password);
    Ok(frame)
}

/// Parsed `AO-HELLO {...}` prefix line a protocol-v2 helper writes before any
/// PTY bytes: which reattach capability the worker has (`tmux` | `none`) and
/// the session identity in use. Any malformed prefix — or a v1 helper's plain
/// PTY bytes — is `None`, never a hang.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHello {
    pub protocol: u32,
    pub session_id: String,
    pub reattach: String,
}

pub fn parse_hello(stdout_prefix: &[u8]) -> Option<SessionHello> {
    let text = std::str::from_utf8(stdout_prefix).ok()?;
    let line = text.strip_prefix("AO-HELLO ")?.lines().next()?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("schema")?.as_str()? != "ao-session-hello/1" { return None; }
    let protocol = value.get("protocol")?.as_u64()?;
    if protocol != 2 { return None; }
    let session_id = value.get("session_id")?.as_str()?;
    if session_id.is_empty() { return None; }
    let reattach = value.get("reattach")?.as_str()?;
    if reattach != "tmux" && reattach != "none" { return None; }
    Some(SessionHello {
        protocol: protocol as u32,
        session_id: session_id.to_owned(),
        reattach: reattach.to_owned(),
    })
}

/// One-shot liveness report from a `resume: query` helper run:
/// `running` (still attached), `exited` (marker + exit code seen),
/// `not_found` (no such tmux session), or `unknown` (no capability).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueryReport {
    pub state: String,
    pub exit_code: Option<i32>,
    pub tail: String,
}

pub fn parse_query_report(line: &str) -> Result<QueryReport> {
    let value: serde_json::Value = serde_json::from_str(line).context("query report is not valid JSON")?;
    ensure!(
        value.get("schema").and_then(|schema| schema.as_str()) == Some("ao-session-query/1"),
        "unsupported query report schema"
    );
    let state = value.get("state").and_then(|state| state.as_str()).context("query report state is missing")?.to_owned();
    let exit_code = value
        .get("exit_code")
        .and_then(|code| code.as_i64())
        .and_then(|code| i32::try_from(code).ok());
    let tail = value.get("tail").and_then(|tail| tail.as_str()).unwrap_or_default().to_owned();
    Ok(QueryReport { state, exit_code, tail })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> SessionSpec {
        SessionSpec { label: "demo".into(), host: "10.0.0.5".into(), port: 22, username: "dev".into(), password: "secret".into(), known_hosts: String::new(), command: "cd /repo && claude".into(), cols: 120, rows: 36, mode: "interactive".into() }
    }

    #[cfg(test)]
    impl RemoteSessions {
        /// Seed a registry entry without spawning the Python helper.
        fn seed_entry(&self, spec: SessionSpec, status: &str, output: &[u8]) -> String {
            let id = uuid::Uuid::new_v4().to_string();
            let log = Arc::new(Mutex::new(SessionLog { status: status.into(), ..Default::default() }));
            log.lock().unwrap().append_output(output);
            self.entries.lock().unwrap().push(Entry { spec, id: id.clone(), log, runtime: None });
            id
        }
    }

    #[test]
    fn views_contain_mode() {
        let sessions = RemoteSessions::with_paths(PathBuf::new(), PathBuf::new());
        sessions.seed_entry(spec_with_mode("simple_task"), "queued", b"");
        let views = sessions.views();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].mode, "simple_task");
        assert_eq!(views[0].status, "queued");
    }

    #[test]
    fn tail_since_forwards_by_id_and_unknown_id_is_none() {
        let sessions = RemoteSessions::with_paths(PathBuf::new(), PathBuf::new());
        let id = sessions.seed_entry(spec_with_mode("interactive"), "running", b"hello");
        let (watermark, bytes) = sessions.tail_since(&id, 0).unwrap();
        assert_eq!(watermark, 5);
        assert_eq!(bytes, b"hello");
        assert!(sessions.tail_since(&id, 5).is_none());
        assert!(sessions.tail_since("nope", 0).is_none());
    }

    fn spec_with_mode(mode: &str) -> SessionSpec {
        let mut base = spec();
        base.mode = mode.into();
        base
    }

    #[test]
    fn frame_carries_schema_metadata_and_separate_password() {
        let frame = build_frame(&spec()).unwrap();
        assert!(frame.starts_with(SESSION_MAGIC));
        let offset = SESSION_MAGIC.len();
        let len = u32::from_be_bytes(frame[offset..offset + 4].try_into().unwrap()) as usize;
        let meta: serde_json::Value = serde_json::from_slice(&frame[offset + 4..offset + 4 + len]).unwrap();
        assert_eq!(meta["schema"], "ao-paramiko-session/2");
        assert_eq!(meta["host"], "10.0.0.5");
        assert_eq!(meta["command"], "cd /repo && claude");
        assert!(!frame[offset + 4..offset + 4 + len].windows(6).any(|w| w == b"secret"));
        let pass_offset = offset + 4 + len;
        let pass_len = u32::from_be_bytes(frame[pass_offset..pass_offset + 4].try_into().unwrap()) as usize;
        assert_eq!(&frame[pass_offset + 4..pass_offset + 4 + pass_len], b"secret");
    }

    #[test]
    fn spec_validation_rejects_injection_and_empty_password() {
        let mut bad = spec(); bad.command = "a\nb".into();
        assert!(bad.validate().is_err());
        let mut bad = spec(); bad.password.clear();
        assert!(bad.validate().is_err());
        let mut bad = spec(); bad.username = "dev;rm".into();
        assert!(bad.validate().is_err());
    }

    #[test]
    fn worker_capacity_defaults_and_clamps() {
        let sessions = RemoteSessions::with_paths(PathBuf::new(), PathBuf::new());
        assert_eq!(sessions.capacity("10.0.0.5"), DEFAULT_WORKER_CAPACITY);
        sessions.set_capacity("10.0.0.5", 0);
        assert_eq!(sessions.capacity("10.0.0.5"), 1);
        sessions.set_capacity("10.0.0.5", 5);
        assert_eq!(sessions.capacity("10.0.0.5"), 5);
        assert_eq!(sessions.capacity("10.0.0.6"), DEFAULT_WORKER_CAPACITY);
    }

    #[test]
    fn missing_helper_fails_without_leaving_a_registry_entry() {
        let sessions = RemoteSessions::with_paths(PathBuf::from("missing-python"), PathBuf::from("missing-helper"));
        assert!(sessions.start(spec()).is_err());
        assert!(sessions.views().is_empty());
    }

    #[test]
    fn output_tail_is_bounded_and_marks_truncation() {
        let mut log = SessionLog::default();
        log.append_output(&vec![b'x'; MAX_OUTPUT_BYTES + 100]);
        assert_eq!(log.output.len(), MAX_OUTPUT_BYTES);
        assert!(log.truncated);
        log.append_output(b"tail");
        assert_eq!(log.output.len(), MAX_OUTPUT_BYTES);
        assert!(log.output.ends_with(b"tail"));
    }
}
