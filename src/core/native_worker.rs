//! One signed start frame over stdio. No caller report, shell, AO or Reason.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{io::{BufRead, Read, Write}, path::{Path, PathBuf}};
use sha2::{Digest, Sha256};
use super::protocol::{Envelope, ENVELOPE_TTL_SECS};
#[cfg(target_os = "linux")]
use super::runner::Runner;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CgroupRootMode {
    #[default]
    Explicit,
    CurrentUnit,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NativeWorkerConfig {
    pub schema: String,
    pub deployment: String,
    pub worker_id: String,
    pub key_file: PathBuf,
    pub cgroup_root: PathBuf,
    #[serde(default)]
    pub cgroup_root_mode: CgroupRootMode,
    pub artifact_sha256: String,
    pub timeout_secs: u64,
}

pub fn digest_file(path: &Path) -> Result<String> {
    let mut input = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = [0_u8; 65536];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
    }
    Ok(hex::encode(hash.finalize()))
}

pub fn load(path: &Path) -> Result<NativeWorkerConfig> {
    let mut raw = Vec::new();
    std::fs::File::open(path)?.take(65537).read_to_end(&mut raw)?;
    ensure!(raw.len() <= 65536, "worker config exceeds 64KiB");
    let cfg: NativeWorkerConfig = serde_json::from_slice(&raw)?;
    cfg.validate()?;
    Ok(cfg)
}

impl NativeWorkerConfig {
    pub fn validate_owner_marker(&self, marker: Option<&std::ffi::OsStr>) -> Result<()> {
        match (self.cgroup_root_mode, marker) {
            (CgroupRootMode::Explicit, None) => Ok(()),
            (CgroupRootMode::Explicit, Some(_)) => anyhow::bail!("owner timeout marker forbidden with explicit mode"),
            (CgroupRootMode::CurrentUnit, Some(value)) => {
                let raw=value.to_str().context("invalid owner timeout marker")?;
                ensure!(raw == self.timeout_secs.to_string(), "owner timeout marker mismatch");
                Ok(())
            }
            (CgroupRootMode::CurrentUnit, None) => anyhow::bail!("owner timeout marker required with current-unit"),
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema == "native-worker-config/1", "unsupported worker config schema");
        ensure!(crate::config::valid_id(&self.deployment) && crate::config::valid_id(&self.worker_id), "invalid worker identity");
        ensure!(self.artifact_sha256.len() == 64 && self.artifact_sha256.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "invalid worker artifact SHA256");
        ensure!((1..=crate::core::protocol::WORKER_TIMEOUT_SECS).contains(&self.timeout_secs), "worker timeout must be 1..690 seconds");
        ensure!(!self.key_file.as_os_str().is_empty() && self.cgroup_root.is_absolute(), "explicit key file and absolute cgroup root required");
        Ok(())
    }
}

/// Project-work child path, classified end to end. The work directory is
/// validated as a path, never as a session id; the session inside work.json is
/// checked by the project child. Work binding and model call are Linux-worker-
/// only: on other platforms the fixed template is recognized but refuses to
/// run without the Linux owner-exec environment.
fn project_child(dir_arg: &str) -> Result<()> {
    use super::child_failure::{failure, stage};
    let work_dir = std::path::Path::new(dir_arg);
    if !work_dir.is_absolute() {
        return Err(failure("binding", "work directory must be absolute"));
    }
    let mut gate = [0_u8; 1];
    stage("environment", std::io::stdin().read_exact(&mut gate).map_err(anyhow::Error::from))?;
    if gate != [b'G'] {
        return Err(failure("environment", "owner gate rejected"));
    }
    #[cfg(target_os = "linux")]
    {
        super::owner_project_child::run_in(work_dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = work_dir;
        Err(failure("environment", "project-work-v1 work.json binding requires the Linux worker environment"))
    }
}

/// The model token lives in this process's environment during a project run,
/// so a panic payload or the default panic hook could print it. Both paths
/// scrub the exact token before writing anywhere.
fn scrubbed(text: String) -> String {
    match std::env::var("AO_MODEL_TOKEN") {
        Ok(token) if !token.is_empty() => super::child_failure::redact(&token, &text),
        _ => text,
    }
}

fn panic_error(payload: &(dyn std::any::Any + Send)) -> anyhow::Error {
    super::child_failure::failure("internal", scrubbed(super::child_failure::panic_detail(payload)))
}

/// Replaces the default hook so an unwinding panic still reports its location
/// but never prints an unredacted payload to stderr (which becomes part of
/// the retained evidence prefix).
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map(|place| format!("{}:{}", place.file(), place.line())).unwrap_or_default();
        let detail = scrubbed(super::child_failure::panic_detail(info.payload()));
        eprintln!("owner-child panic at {location}: {}", super::child_failure::bound(&detail));
    }));
}

pub fn fixed_child(args: &[String]) -> Result<()> {
    // Fixed owner argv, matching the launcher contract in owner_exec:
    // sum-v1            => [template, SESSION]
    // project-work-v1   => [template, ABSOLUTE_WORK_DIR] (directory holds work.json)
    ensure!(args.len() == 2 && matches!(args[0].as_str(), "sum-v1" | "project-work-v1"), "owner-child requires a fixed template and session");
    if args[0] == "project-work-v1" {
        // A panic must not leave stdout empty: unwinding still runs this
        // catch and the envelope still classifies the run. SIGKILL/timeout
        // kills remain uncoverable by design (no stdout is emitted at all).
        install_panic_hook();
        let outcome = std::panic::catch_unwind(|| project_child(&args[1]))
            .unwrap_or_else(|payload| Err(panic_error(&*payload)));
        if let Err(error) = &outcome {
            // One bounded, token-free envelope on stdout so the manager can
            // classify the failure instead of persisting "owner stdout is not
            // a JSON report"; the human line still goes to stderr.
            super::child_failure::emit(error, "project-work-v1");
        }
        return outcome;
    }
    let session = &args[1];
    ensure!(crate::config::valid_id(session), "invalid owner session");
    let mut gate = [0_u8; 1];
    std::io::stdin().read_exact(&mut gate)?;
    ensure!(gate == [b'G'], "owner gate rejected");
    let inputs = [1_i64, 2, 3];
    let sum: i64 = inputs.into_iter().sum();
    let report = json!({"schema":"native-sum/1","session":session,"inputs":inputs,"sum":sum});
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, &report)?;
    out.write_all(b"\n")?;
    out.flush()?;
    eprintln!("owner-child template=sum-v1 session={session}");
    Ok(())
}

pub fn run(config_path: &Path) -> Result<()> {
    let cfg = load(config_path)?;
    cfg.validate_owner_marker(std::env::var_os("AW_EXPECTED_OWNER_TIMEOUT_SECS").as_deref())?;
    #[cfg(not(target_os = "linux"))]
    { let _ = cfg; anyhow::bail!("owner-exec requires Linux; no M0 is inferred on this platform") }
    #[cfg(target_os = "linux")]
    { run_linux(config_path, cfg) }
}

pub fn read_frame(input: &mut impl BufRead) -> Result<Envelope> {
    let mut raw = Vec::new();
    input.take(65538).read_until(b'\n', &mut raw)?;
    ensure!(raw.last() == Some(&b'\n') && raw.len() <= 65537, "worker start frame is incomplete or exceeds 64KiB");
    serde_json::from_slice(&raw).context("invalid worker envelope")
}

pub const MAX_MODEL_TOKEN_BYTES: usize = 16 * 1024;

/// Read the length-framed model token that follows the signed start frame on
/// the SSH channel stdin. The token never touches argv, files, or the signed
/// envelope; it is returned to be set as the owner-child environment.
pub fn read_model_token(input: &mut impl Read) -> Result<Vec<u8>> {
    let mut length = [0_u8; 4];
    input.read_exact(&mut length).context("model token length prefix missing")?;
    let size = u32::from_be_bytes(length) as usize;
    ensure!(size > 0 && size <= MAX_MODEL_TOKEN_BYTES, "model token size out of bounds");
    let mut token = vec![0_u8; size];
    input.read_exact(&mut token).context("model token bytes missing")?;
    Ok(token)
}

#[cfg(test)]
mod token_tests {
    use super::{MAX_MODEL_TOKEN_BYTES, read_model_token};
    use std::io::Cursor;

    fn frame(token: &[u8]) -> Cursor<Vec<u8>> {
        let mut raw = (token.len() as u32).to_be_bytes().to_vec();
        raw.extend_from_slice(token);
        Cursor::new(raw)
    }

    #[test]
    fn pending_frames_are_filtered_by_run_identity() {
        let frame = serde_json::to_vec(&serde_json::json!({
            "schema":"ao-reason-native/1","message_id":"m","deployment":"d","from":"worker","to":"A",
            "run_id":"run-a","attempt":1,"epoch":"epoch-a","kind":"status","sent_at":1,"expires_at":2,
            "payload":{},"mac":""
        })).unwrap();
        assert!(super::pending_frame_matches(&frame, "run-a", 1, "epoch-a"));
        assert!(!super::pending_frame_matches(&frame, "run-b", 1, "epoch-a"));
        assert!(!super::pending_frame_matches(&frame, "run-a", 2, "epoch-a"));
        assert!(!super::pending_frame_matches(&frame, "run-a", 1, "epoch-b"));
        assert!(!super::pending_frame_matches(b"not-json", "run-a", 1, "epoch-a"));
    }

    #[test]
    fn model_token_round_trips_after_start_frame() {
        let token = b"sk-secret-69-chars".to_vec();
        let mut input = frame(&token);
        let read = read_model_token(&mut input).unwrap();
        assert_eq!(read, token);
    }

    #[test]
    fn empty_model_token_is_rejected() {
        assert!(read_model_token(&mut frame(b"")).unwrap_err().to_string().contains("out of bounds"));
    }

    #[test]
    fn oversized_model_token_is_rejected() {
        assert!(read_model_token(&mut frame(&vec![b't'; MAX_MODEL_TOKEN_BYTES + 1])).unwrap_err().to_string().contains("out of bounds"));
    }

    #[test]
    fn truncated_model_token_is_rejected() {
        let raw = (8_u32).to_be_bytes().to_vec();
        let mut input = Cursor::new(raw);
        assert!(read_model_token(&mut input).is_err());
    }
}

#[cfg(target_os = "linux")]
fn output_pending(runner: &mut Runner, run_id: &str, attempt: u32, epoch: &str) -> Result<()> {
    for (id, frame) in runner.pending_outbox_raw(100)? {
        // Raised with ARTIFACT_TOTAL_BUDGET (run bc1cf37d): the terminal
        // project report envelope carries the artifact package as content_hex
        // (report bound 73728 + bundle + evidence ≈ up to ~192KiB line).
        ensure!(frame.len() <= 196608, "worker output frame exceeds 192KiB");
        // P1 §6.6: an earlier run's terminal frame can survive here when the
        // Manager disconnected first. Keep it queued; never mix it into the
        // next run's stream (the Manager rejects the whole exchange on an
        // identity mismatch and would mark the new run unknown).
        if !pending_frame_matches(&frame, run_id, attempt, epoch) { continue; }
        let mut out = std::io::stdout().lock();
        out.write_all(&frame)?;
        out.write_all(b"\n")?;
        out.flush()?;
        runner.acknowledge_outbox(&id)?;
    }
    Ok(())
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pending_frame_matches(frame: &[u8], run_id: &str, attempt: u32, epoch: &str) -> bool {
    serde_json::from_slice::<Envelope>(frame)
        .is_ok_and(|envelope| envelope.run_id == run_id && envelope.attempt == attempt && envelope.epoch == epoch)
}

#[cfg(target_os = "linux")]
fn run_linux(config_path: &Path, cfg: NativeWorkerConfig) -> Result<()> {
    use super::owner_producer::{OwnedProcessPort, OwnerLaunchPlan, complete_binding, finish_owner_evidence};
    use crate::adapters::owner_exec::LinuxOwnedProcessPort;
    let exe = std::env::current_exe()?;
    ensure!(digest_file(&exe)? == cfg.artifact_sha256, "worker artifact SHA mismatch");
    let base = config_path.parent().context("worker config parent missing")?;
    let mut raw_key = String::new();
    std::fs::File::open(base.join(&cfg.key_file))?.take(67).read_to_string(&mut raw_key)?;
    let key = raw_key.trim().to_owned();
    ensure!(raw_key.len() <= 66 && hex::decode(&key)?.len() == 32, "worker key must contain 32 bytes");
    let m = read_frame(&mut std::io::stdin().lock())?;
    let now = clock();
    m.verify(&hex::decode(&key)?, &cfg.deployment, &cfg.worker_id, now)?;
    // Run-reattach (T5): a read-only query/fetch exchange is answered here, before
    // the `start` kind assertion and before the runner lock is taken — the running
    // process holds that lock, and the query must never contend with it. This path
    // opens the ledger read-only, writes nothing, and reads no credential.
    if matches!(m.kind.as_str(), "query" | "fetch") {
        ensure!(m.from == "A", "query must come from the controller");
        let state = base.join("worker-state");
        let reply = answer_read_only_query(&m, &state, &cfg, &key, now)?;
        let mut out = serde_json::to_vec(&reply)?;
        out.push(b'\n');
        use std::io::Write;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&out)?;
        stdout.flush()?;
        return Ok(());
    }
    ensure!(m.from == "A" && m.kind == "start" && matches!(m.payload["template"].as_str(), Some("sum-v1") | Some("project-work-v1")), "only signed sum-v1 or project-work-v1 starts are supported");
    if m.payload["template"] == "project-work-v1" {
        // The in-memory bearer token follows the signed start frame on the
        // same stdin: read it now, hold it only in this process's
        // environment, and pass it to the owner-child. Never logged, never
        // persisted, never inside the signed envelope.
        let token = read_model_token(&mut std::io::stdin().lock())?;
        ensure!(std::env::var_os("AO_MODEL_TOKEN").is_none(), "AO_MODEL_TOKEN already set; refusing to overwrite");
        // Safety: single-threaded worker startup before any thread spawn; the
        // token stays in this process's environment only.
        unsafe {
            std::env::set_var("AO_MODEL_TOKEN", {
                use std::os::unix::ffi::OsStringExt;
                std::ffi::OsString::from_vec(token)
            });
        }
    }
    ensure!(m.payload["worker_id"] == cfg.worker_id && m.payload["worker_artifact_sha256"] == cfg.artifact_sha256, "worker route/artifact mismatch");
    let state = base.join("worker-state");
    std::fs::create_dir_all(&state)?;
    let _lock = crate::config::ServiceLock::acquire(&state, "runner")?;
    let template = m.payload["template"].as_str().context("template missing")?.to_owned();
    let node = crate::config::NodeSpec { id:cfg.worker_id.clone(), address:cfg.worker_id.clone(), key_hex:key, slots:1, admitted:true, healthy:false, draining:false, templates:vec![template.clone()] };
    let mut runner = Runner::open(&state.join("runner.sqlite"), &cfg.deployment, node)?;
    runner.accept(&m, now)?;
    let Some(identity) = runner.claim_native(&m, now)? else {
        output_pending(&mut runner, &m.run_id, m.attempt, &m.epoch)?;
        anyhow::bail!("duplicate start retained; no second child was launched");
    };
    let plan = OwnerLaunchPlan { execution:identity.clone(), node_id:cfg.worker_id,
        instance_id:uuid::Uuid::new_v4().to_string(), boot_id:std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?.trim().into(),
        request_bytes:super::protocol::canonical(&m.payload)? };
    let outcome = (|| -> Result<()> {
        let mut child_args = vec!["owner-child".into(), template.clone()];
        let mut files_workspace = None;
        if template == "project-work-v1" {
            // The confirmed work binding is staged as work.json in a managed
            // per-run directory; the child receives the directory as argv,
            // never a payload blob, and writes artifacts under files/.
            let work_dir = state.join("runs").join(identity.run_id.as_str()).join(identity.attempt.to_string());
            std::fs::create_dir_all(&work_dir)?;
            let work = runner.project_work(&identity)?;
            // Enabled skill instructions travel beside the work; the child
            // injects only their SKILL.md text and records digests in the
            // terminal report. An empty set keeps the binding shape as-is.
            let skills = runner.project_skills(&identity)?;
            let binding = if skills.is_empty() {
                json!({"session":identity.session,"work":work})
            } else {
                json!({"session":identity.session,"work":work,"skills":skills})
            };
            std::fs::write(work_dir.join("work.json"), serde_json::to_vec(&binding)?)?;
            child_args.push(work_dir.to_string_lossy().into_owned());
            files_workspace = Some(work_dir.join("files"));
        } else {
            child_args.push(identity.session.clone().context("session missing")?);
        }
        let mut port = LinuxOwnedProcessPort::with_mode(exe.clone(), child_args, cfg.cgroup_root, cfg.timeout_secs, cfg.cgroup_root_mode)?;
        let owner = port.owner_identity()?;
        let facts = port.launch(&plan)?;
        let binding = complete_binding(&plan, &owner, &facts)?;
        runner.native_launch(&binding, clock())?;
        output_pending(&mut runner, &identity.run_id, identity.attempt, &identity.epoch)?;
        let production = finish_owner_evidence(&mut port, &plan, &owner, &facts)?;
        runner.native_terminal_for(&production, files_workspace.as_deref(), clock())?;
        output_pending(&mut runner, &identity.run_id, identity.attempt, &identity.epoch)
    })();
    if let Err(error) = outcome {
        runner.native_unknown(&identity, &format!("native owner UNKNOWN: {error:#}"), clock())?;
        output_pending(&mut runner, &identity.run_id, identity.attempt, &identity.epoch)?;
        return Err(error);
    }
    Ok(())
}

/// Answer a read-only `query`/`fetch` from the controller without touching the
/// live execution: open the worker ledger read-only (never via `Runner::open`,
/// which would write), verify the identity pin, and read the requested facts.
/// A missing ledger is `absent`; any open/read failure is `unreadable` and never
/// returns a partial ledger. The reply is signed with the node key and carries
/// `expires_at = now + ENVELOPE_TTL_SECS`, exactly like a worker-written frame.
#[cfg(target_os = "linux")]
fn answer_read_only_query(m:&Envelope, state:&std::path::Path, cfg:&NativeWorkerConfig, key_hex:&str, now:u64) -> Result<Envelope> {
    use rusqlite::OptionalExtension;
    let ledger_path = state.join("runner.sqlite");
    // Build a signed reply shell shared by both kinds.
    let sign=|mut reply:Envelope, key:&[u8]|->Result<Envelope>{ reply.sign(key)?; Ok(reply) };
    let key = hex::decode(key_hex)?;
    let base_reply = || Envelope {
        schema: crate::core::protocol::PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(),
        deployment: cfg.deployment.clone(), from: cfg.worker_id.clone(), to: "A".into(),
        run_id: m.run_id.clone(), attempt: m.attempt, epoch: m.epoch.clone(),
        kind: String::new(), sent_at: now, expires_at: now.saturating_add(ENVELOPE_TTL_SECS),
        payload: serde_json::Value::Null, mac: String::new(),
    };
    if m.kind == "fetch" {
        let mut reply = base_reply();
        reply.kind = "fetch-result".into();
        let message_id = m.payload.get("message_id").and_then(|v|v.as_str()).unwrap_or("");
        let offset = m.payload.get("offset").and_then(|v|v.as_u64()).unwrap_or(0) as usize;
        let max_bytes = m.payload.get("max_bytes").and_then(|v|v.as_u64()).unwrap_or(32768).clamp(1, 65536) as usize;
        let ledger = match open_read_only(&ledger_path) {
            Ok(db) => db,
            Err(_) => {
                reply.payload = serde_json::json!({"schema":"run-frame-fetch-result/1","missing":true});
                return sign(reply, &key);
            }
        };
        let body: Option<String> = ledger.query_row("SELECT body FROM outbox WHERE id=?1", [message_id], |r| r.get(0)).optional()?;
        let Some(body) = body else {
            reply.payload = serde_json::json!({"schema":"run-frame-fetch-result/1","missing":true});
            return sign(reply, &key);
        };
        let raw = body.into_bytes();
        let total = raw.len();
        let start = offset.min(total);
        let end = (start + max_bytes).min(total);
        let chunk = &raw[start..end];
        reply.payload = serde_json::json!({"schema":"run-frame-fetch-result/1",
            "message_id": message_id, "frame_sha256": hex::encode(Sha256::digest(&raw)),
            "offset": start, "total_bytes": total, "chunk_hex": hex::encode(chunk)});
        return sign(reply, &key);
    }
    // query
    let mut reply = base_reply();
    reply.kind = "query-result".into();
    let attempt = m.payload.get("attempt").and_then(|v|v.as_u64()).unwrap_or(m.attempt as u64) as u32;
    let ledger = match open_read_only(&ledger_path) {
        Ok(db) => db,
        Err(error) => {
            let absent = !ledger_path.exists();
            reply.payload = serde_json::json!({"schema":"run-query-result/1",
                "worker_artifact_sha256": cfg.artifact_sha256,
                "ledger": if absent { serde_json::json!({"absent":true}) }
                          else { serde_json::json!({"error":"unreadable"}) },
                "outbox": {"truncated": false, "entries": []}});
            let _ = error;
            return sign(reply, &key);
        }
    };
    // Identity pin: the ledger was written by a specific deployment/node/key. A
    // mismatch is reported, never papered over.
    let pin: Option<String> = ledger.query_row("SELECT pin FROM identity", [], |r| r.get(0)).optional()?;
    let expected_pin = serde_json::json!({"schema":"native-runner/1","deployment":cfg.deployment,"node":cfg.worker_id,
        "address": cfg.worker_id, "key_fingerprint": hex::encode(Sha256::digest(&key))}).to_string();
    // `address` in the pin is the node address, which equals worker_id for the native worker.
    if pin.as_deref() != Some(expected_pin.as_str()) {
        reply.payload = serde_json::json!({"schema":"run-query-result/1",
            "worker_artifact_sha256": cfg.artifact_sha256,
            "ledger": {"error":"identity_pin_mismatch"},
            "outbox": {"truncated": false, "entries": []}});
        return sign(reply, &key);
    }
    let body: Option<String> = ledger.query_row("SELECT body FROM executions WHERE run=?1 AND attempt=?2",
        rusqlite::params![m.run_id, attempt], |r| r.get(0)).optional()?;
    let Some(body) = body else {
        reply.payload = serde_json::json!({"schema":"run-query-result/1",
            "worker_artifact_sha256": cfg.artifact_sha256,
            "ledger": {"absent":true},
            "outbox": {"truncated": false, "entries": []}});
        return sign(reply, &key);
    };
    let execution: serde_json::Value = serde_json::from_str(&body)?;
    let mut entries = Vec::new();
    let mut stmt = ledger.prepare("SELECT id, body FROM outbox ORDER BY rowid")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?)))?;
    for row in rows {
        let (id, body) = row?;
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(&body) else { continue };
        if frame.get("run_id").and_then(|v|v.as_str()) != Some(m.run_id.as_str()) { continue; }
        if frame.get("attempt").and_then(|v|v.as_u64()) != Some(attempt as u64) { continue; }
        let kind = frame.get("kind").and_then(|v|v.as_str()).unwrap_or("");
        if kind != "report" { continue; }
        let phase = frame.pointer("/payload/phase").and_then(|v|v.as_str()).unwrap_or("");
        entries.push(serde_json::json!({"id": id, "kind": kind, "phase": phase, "sent": 1, "bytes": body.len()}));
    }
    reply.payload = serde_json::json!({"schema":"run-query-result/1",
        "worker_artifact_sha256": cfg.artifact_sha256,
        "ledger": {"state": execution.get("state").and_then(|v|v.as_str()).unwrap_or("unknown"),
                   "claimed": execution.get("claimed").and_then(|v|v.as_bool()).unwrap_or(false),
                   "finished": execution.get("finished").and_then(|v|v.as_bool()).unwrap_or(false),
                   "session": execution.get("session").cloned().unwrap_or(serde_json::Value::Null),
                   "epoch": execution.get("epoch").cloned().unwrap_or(serde_json::Value::Null)},
        "outbox": {"truncated": false, "entries": entries}});
    sign(reply, &key)
}

/// Open the runner ledger strictly read-only: no journal pragma, no schema work,
/// no identity write — none of what `Runner::open` does. A busy timeout keeps a
/// momentarily-locked WAL database from being misreported as unreadable.
/// Open the runner ledger strictly read-only: no journal pragma, no schema work,
/// no identity write — none of what `Runner::open` does. A busy timeout keeps a
/// momentarily-locked database from being misreported.
///
/// U1 (verified on the real Linux worker): a plain `SQLITE_OPEN_READ_ONLY` open
/// of a WAL database still CREATES `-shm` and `-wal` sidecars as a side effect,
/// which AC20 forbids ("three-file mtime/size unchanged"). Opening through a URI
/// with `immutable=1` reads the file without ever creating a sidecar. `immutable`
/// promises the file is not being written concurrently, which is exactly the
/// query contract: it runs after the writer's last connection has exited. If a
/// live writer does hold the ledger, the open fails and the query reports
/// `unreadable` — the correct answer for "still running".
#[cfg(any(target_os = "linux", test))]
pub(crate) fn open_read_only(path:&std::path::Path) -> Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;
    let uri = format!("file:{}?immutable=1", path.to_string_lossy());
    let db = rusqlite::Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(2))?;
    Ok(db)
}

pub fn clock() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |v| v.as_secs())
}

#[cfg(test)]
mod read_only_tests {
    use super::*;
    use rusqlite::Connection;

    /// The query path opens the ledger read-only and writes nothing: the WAL and
    /// -shm mtimes/sizes are unchanged and a write through that handle is refused.
    /// This is the Windows-runnable half of AC20/U1 (the real-worker WAL case is
    /// still to be verified on Linux, see the plan U1).
    #[test]
    fn open_read_only_cannot_write_and_leaves_files_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runner.sqlite");
        {
            let db = Connection::open(&path).unwrap();
            db.pragma_update(None, "journal_mode", "WAL").unwrap();
            db.execute_batch("CREATE TABLE executions(run TEXT, attempt INTEGER, body TEXT);
INSERT INTO executions VALUES('r',1,'{}');").unwrap();
            db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        }
        let meta = |suffix: &str| {
            let p = if suffix.is_empty() { path.clone() } else { dir.path().join(format!("runner.sqlite{suffix}")) };
            p.metadata().ok().map(|m| (m.len(), m.modified().ok()))
        };
        let before = (meta(""), meta("-wal"), meta("-shm"));

        let db = open_read_only(&path).unwrap();
        let body: String = db.query_row("SELECT body FROM executions WHERE run='r' AND attempt=1", [], |r| r.get(0)).unwrap();
        assert_eq!(body, "{}");
        // A write through the read-only handle is refused.
        assert!(db.execute("DELETE FROM executions", []).is_err(), "a read-only handle must not write");
        drop(db);

        let after = (meta(""), meta("-wal"), meta("-shm"));
        assert_eq!(before.0.map(|(l, _)| l), after.0.map(|(l, _)| l), "main db size unchanged");
        // U1 (verified on the real Linux worker): a plain SQLITE_OPEN_READ_ONLY
        // open of a WAL database CREATES -shm and -wal as side effects. AC20
        // forbids that. The query path must open immutable so no sidecar is ever
        // created; assert the absence on every platform.
        assert!(after.1.is_none(), "read-only open must not create -wal");
        assert!(after.2.is_none(), "read-only open must not create -shm");
    }

    /// A missing ledger is reported as an open error, never a panic.
    #[test]
    fn open_read_only_missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(open_read_only(&dir.path().join("absent.sqlite")).is_err());
    }
}
