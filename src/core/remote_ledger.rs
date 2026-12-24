//! Reconcile the GUI-process PTY runtime ([`RemoteSessions`]) into the unified
//! ledger ([`Store`]) and project the ledger back for the snapshot. Pure
//! orchestration: no process operations, no SSH — the runtime owns sessions
//! and the store owns every ledger rule (design §5.2). The password never
//! crosses this boundary: views carry hosts and commands only, and admission
//! keeps the command out of the ledger entirely (digest only).

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::collections::HashMap;

use super::remote_sessions::{QueryReport, RemoteSessions, SessionView};
use super::store::{RemoteRunAdmission, RemoteSessionRow, Store};
use crate::config::Actor;

/// The manager-local actor owning remote session runs, same convention as the
/// `native-readiness` probe runs.
pub const REMOTE_SESSIONS_ACTOR: &str = "native-sessions";

/// Reconnect attempts per disconnect before the session is parked as
/// `unknown` (backoff 1s / 3s / 10s).
pub const RECONNECT_MAX_ATTEMPTS: u64 = 3;

/// One ledger-backed remote session row for the snapshot / session page.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSessionView {
    pub run_id: String,
    pub session_id: String,
    pub label: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub mode: String,
    /// The PTY state machine's own status (queued/starting/running/…).
    pub session_status: String,
    /// The unified ledger's mapped run status (queued/running/done/…).
    pub run_status: String,
    pub exit_code: Option<i32>,
    pub remote_session_id: Option<String>,
    pub reconnect_count: u64,
    pub last_output_seq: u64,
    pub diff_sha256: Option<String>,
    /// Remote templates are never AO reattachable (store guard §5.1).
    pub non_reattachable: bool,
    pub updated_at: u64,
}

/// Incremental output source: `(session_id, byte watermark)` →
/// `(new watermark, bytes after the watermark)`, or `None` when unknown/no
/// growth.
pub type TailFn<'a> = &'a dyn Fn(&str, u64) -> Option<(u64, Vec<u8>)>;

fn template_for(mode: &str) -> Result<&'static str> {
    match mode {
        "interactive" => Ok("remote-session-v1"),
        "simple_task" => Ok("simple-task-v1"),
        other => Err(anyhow!("unknown session mode: {other}")),
    }
}

/// Admit unknown sessions, stream new output, and mirror status changes into
/// the unified ledger. A `disconnected` view drives the bounded reconnect
/// state machine: probe the remote session once (`query`), attach a live one,
/// record a real exit code, or schedule the next attempt (1s/3s/10s backoff,
/// at most [`RECONNECT_MAX_ATTEMPTS`] probes per disconnect). Idempotent per
/// tick: known sessions with no change and no growth write nothing.
pub fn reconcile_views(
    views: &[SessionView],
    tails: TailFn,
    query: &dyn Fn(&str) -> Result<QueryReport>,
    attach: &dyn Fn(&str) -> Result<()>,
    store: &mut Store,
    now: u64,
) -> Result<()> {
    if views.is_empty() { return Ok(()); }
    let existing: HashMap<String, RemoteSessionRow> = store
        .list_remote_sessions(500)?
        .into_iter()
        .map(|row| (row.session_id.clone(), row))
        .collect();
    let actor = Actor::Local(REMOTE_SESSIONS_ACTOR.into());
    for view in views {
        let row = match existing.get(&view.id) {
            Some(row) => row.clone(),
            None => {
                let template = template_for(&view.mode)?;
                let admission = RemoteRunAdmission {
                    mode: view.mode.clone(),
                    host: view.host.clone(),
                    port: view.port,
                    username: view.username.clone(),
                    command: view.command.clone(),
                    queued: view.status == "queued",
                    session_id: view.id.clone(),
                    label: view.label.clone(),
                };
                let run = store.admit_remote_run(&actor, template, &admission, now)?;
                RemoteSessionRow {
                    run_id: run.id,
                    session_id: view.id.clone(),
                    attempt: run.attempt,
                    epoch: run.epoch,
                    mode: admission.mode,
                    worker_host: admission.host,
                    worker_port: admission.port,
                    worker_username: admission.username,
                    remote_session_id: None,
                    command_digest: run.detail["remote"]["command_digest"].as_str().unwrap_or_default().to_owned(),
                    status: if admission.queued { "queued".into() } else { "running".into() },
                    last_output_seq: 0,
                    reconnect_count: 0,
                    last_contact_at: now,
                    detail: serde_json::json!({}),
                }
            }
        };
        let offset = row.detail["output_bytes"].as_u64().unwrap_or(0);
        if let Some((total, bytes)) = tails(&view.id, offset) {
            for chunk in bytes.chunks(64 * 1024) {
                store.append_remote_output(&row.run_id, row.attempt, "combined", chunk, now)?;
            }
            store.set_remote_output_watermark(&row.run_id, total, now)?;
        }
        if view.status == "disconnected" {
            drive_reconnect(&row, &view, query, attach, store, now)?;
            continue;
        }
        if view.status == "exited" && view.mode == "simple_task" {
            apply_simple_task_gate(&row, &view, query, store, now)?;
            continue;
        }
        if row.status != view.status {
            store.remote_session_transition(&row.run_id, &view.status, row.remote_session_id.as_deref(), view.exit_code, now)?;
        }
    }
    Ok(())
}

/// Parse the structured diff region a simple task appends to its output:
/// `__AO_DIFF_START__` … `\n__AO_DIFF_END__<git exit>__`. Returns the diff
/// text between the markers and git's exit code. A truncated region (worker
/// died mid-diff) or a missing marker is `None` — never partial evidence.
pub fn extract_diff(text: &str) -> Option<(String, i32)> {
    const START: &str = "__AO_DIFF_START__";
    const END: &str = "__AO_DIFF_END__";
    let start = text.find(START)?;
    let body_from = start + START.len();
    let body = &text[body_from..];
    let body = body.strip_prefix('\n').unwrap_or(body);
    let end = body.find(END)?;
    // The END printf prepends one newline that separates it from the diff
    // output; that separator belongs to the protocol, not to the diff text.
    let region = &body[..end];
    let diff = region.strip_suffix('\n').unwrap_or(region);
    let after_end = &body[end + END.len()..];
    let after_end = after_end.strip_prefix('\n').unwrap_or(after_end);
    let digits_end = after_end.find("__")?;
    let code: i32 = after_end[..digits_end].parse().ok()?;
    Some((diff.to_owned(), code))
}

/// Exit marker a session's wrap prints after the task command finishes:
/// the last `__AO_EXIT__<code>__` in the output. This is the authoritative
/// task exit for both tmux and direct-exec modes.
fn exit_marker_code(text: &str) -> Option<i32> {
    const MARK: &str = "__AO_EXIT__";
    let start = text.rfind(MARK)?;
    let after = &text[start + MARK.len()..];
    let digits_end = after.find("__")?;
    after[..digits_end].parse().ok()
}

/// Simple-task completion gate (design §5.4): `exited` maps to `done` only
/// with both an `__AO_EXIT__0__` marker and a recorded diff digest (an empty
/// diff is fine); a non-zero exit maps to `failed`; missing evidence parks
/// the run as `unknown` — never `done` without proof. Interactive sessions
/// are not gated. Idempotent per tick: once the run is terminal nothing is
/// written, an already-parked `unknown` row is not re-transitioned, and the
/// diff stream is recorded exactly once — an oversized diff is appended in
/// 64KiB chunks while the digest still hashes the full extracted text.
///
/// Before parking `unknown` the gate probes the worker-side pane tail once
/// (one `query` per run, never per tick): tmux can discard the pane's final
/// PTY bytes as the process exits — real-Worker test 2026-12-24 lost the
/// diff tail and exit marker in 1 of 10 concurrent runs — while the pane
/// content itself (`remain-on-exit`) still holds the complete evidence. Only
/// complete tail evidence resolves the run; anything less parks `unknown`.
fn apply_simple_task_gate(
    row: &RemoteSessionRow,
    view: &SessionView,
    query: &dyn Fn(&str) -> Result<QueryReport>,
    store: &mut Store,
    now: u64,
) -> Result<()> {
    if crate::core::store::is_terminal_status(&store.run(&row.run_id)?.status) { return Ok(()); }
    let text = store.read_remote_output(&row.run_id, row.attempt)?;
    let marker = exit_marker_code(&text);
    let non_zero = match view.exit_code {
        Some(code) if code != 0 => Some(code),
        _ => marker.filter(|code| *code != 0),
    };
    if let Some(code) = non_zero {
        store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), Some(code), now)?;
        return Ok(());
    }
    let digest_recorded = store
        .remote_session_row(&row.run_id)?
        .detail["diff_sha256"]
        .as_str()
        .is_some();
    if !digest_recorded {
        if let Some((diff, _git_code)) = extract_diff(&text) {
            let digest = hex::encode(sha2::Sha256::digest(diff.as_bytes()));
            for chunk in diff.as_bytes().chunks(64 * 1024) {
                store.append_remote_output(&row.run_id, row.attempt, "diff", chunk, now)?;
            }
            store.set_remote_diff_digest(&row.run_id, &digest, now)?;
        }
    }
    let digest_recorded = store
        .remote_session_row(&row.run_id)?
        .detail["diff_sha256"]
        .as_str()
        .is_some();
    if marker == Some(0) && digest_recorded {
        store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), Some(0), now)?;
    } else if row.status != "unknown" {
        // The run is about to park: the pane tail gets one probe (only here,
        // on the would-park tick — an already-unknown row never re-probes).
        let resolved = probe_pane_evidence(&view.id, query, row, store, now)?;
        if resolved.is_none() {
            store.remote_session_transition(&row.run_id, "unknown", row.remote_session_id.as_deref(), None, now)?;
        }
    }
    Ok(())
}

/// Resolve an exited simple task from pane-tail text (the worker-side pane
/// content under `remain-on-exit` holds the task's final bytes). A proven
/// non-zero marker maps to `failed`, a proven zero marker plus a complete
/// diff region records the digest and maps to `done`; anything else returns
/// `None` and the caller parks `unknown` (spec §5.4: never done without
/// proof). Shared by the gate's one-shot probe and the reconnect driver's
/// query-exited resolution.
pub(crate) fn resolve_tail_evidence(row: &RemoteSessionRow, tail: &str, store: &mut Store, now: u64) -> Result<Option<i32>> {
    let Some(code) = exit_marker_code(tail) else { return Ok(None) };
    if code != 0 {
        store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), Some(code), now)?;
        return Ok(Some(code));
    }
    let Some((diff, _git_code)) = extract_diff(tail) else { return Ok(None) };
    let digest = hex::encode(sha2::Sha256::digest(diff.as_bytes()));
    for chunk in diff.as_bytes().chunks(64 * 1024) {
        store.append_remote_output(&row.run_id, row.attempt, "diff", chunk, now)?;
    }
    store.set_remote_diff_digest(&row.run_id, &digest, now)?;
    store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), Some(0), now)?;
    Ok(Some(0))
}

/// One tail probe for an exited simple task whose stream lost its evidence.
/// A broken link parks too (`Err` → `None`).
fn probe_pane_evidence(
    session_id: &str,
    query: &dyn Fn(&str) -> Result<QueryReport>,
    row: &RemoteSessionRow,
    store: &mut Store,
    now: u64,
) -> Result<Option<i32>> {
    match query(session_id) {
        Ok(report) => resolve_tail_evidence(row, &report.tail, store, now),
        Err(_) => Ok(None),
    }
}

/// One reconnect decision for a disconnected session. Writes
/// `disconnected`/`unknown` once, then probes: a live session is reattached
/// (never re-executed), a finished one reports its real exit code, a missing
/// one burns a retry (until the attempt budget is spent and the run parks as
/// `unknown`), and a worker without tmux is latched non-reattachable.
fn drive_reconnect(
    row: &RemoteSessionRow,
    view: &SessionView,
    query: &dyn Fn(&str) -> Result<QueryReport>,
    attach: &dyn Fn(&str) -> Result<()>,
    store: &mut Store,
    now: u64,
) -> Result<()> {
    // A resolved run is finished: the runtime view of a restored entry stays
    // `disconnected` forever (its helper died with the crash and nothing
    // re-attaches), so without this guard every tick would flip the row back
    // to disconnected and re-probe the worker — SSH chatter per repaint.
    if crate::core::store::is_terminal_status(&store.run(&row.run_id)?.status) { return Ok(()); }
    if row.status != "disconnected" && row.status != "unknown" {
        store.remote_session_transition(&row.run_id, "disconnected", row.remote_session_id.as_deref(), view.exit_code, now)?;
    }
    if row.detail["non_reattachable"].as_bool().unwrap_or(false) { return Ok(()); }
    let count = row.reconnect_count;
    if count >= RECONNECT_MAX_ATTEMPTS { return Ok(()); }
    let next_retry = row.detail["next_retry_at"].as_u64().unwrap_or(0);
    if now < next_retry { return Ok(()); }
    match query(&view.id) {
        Ok(report) if report.state == "running" => {
            if attach(&view.id).is_ok() {
                store.remote_session_transition(&row.run_id, "running", row.remote_session_id.as_deref(), None, now)?;
                store.remote_session_reconnected(&row.run_id, now)?;
            } else {
                schedule_reconnect_retry(store, row, count, now)?;
            }
        }
        Ok(report) if report.state == "exited" => {
            // The pane is dead (stable content). For a simple task the bare
            // transition would map exited(0) straight to done — without the
            // diff evidence §5.4 demands. The pane tail is the recovered
            // evidence: resolve through the same ruling as the gate. The
            // report's own exit_code is the wrap's `sleep` status, not the
            // task's — the tail marker is authoritative. Without proof the
            // run parks once (the pane content cannot change) and the row is
            // latched to stop the probing.
            if row.mode == "simple_task" {
                match resolve_tail_evidence(row, &report.tail, store, now)? {
                    Some(_) => {}
                    None => {
                        store.set_remote_non_reattachable(&row.run_id, now)?;
                        store.remote_session_transition(&row.run_id, "unknown", row.remote_session_id.as_deref(), None, now)?;
                    }
                }
            } else {
                store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), report.exit_code, now)?;
            }
        }
        Ok(report) if report.state == "not_found" => {
            store.remote_session_transition(&row.run_id, "unknown", row.remote_session_id.as_deref(), None, now)?;
            schedule_reconnect_retry(store, row, count, now)?;
        }
        Ok(report) if report.state == "unknown" => {
            store.set_remote_non_reattachable(&row.run_id, now)?;
            // The probe cannot prove remote state (a worker without tmux, a
            // broken link), but the session wrap's `__AO_EXIT__` marker in the
            // stored output is authoritative exit evidence for both tmux and
            // direct-exec modes. A proven non-zero exit resolves as failed and
            // a proven clean exit finishes an interactive run; the simple-task
            // gate still demands its diff digest, so a clean exit without one
            // stays unknown (spec §5.4).
            let marker = store
                .read_remote_output(&row.run_id, row.attempt)
                .ok()
                .as_deref()
                .and_then(exit_marker_code);
            match marker {
                Some(code) if code != 0 => store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), Some(code), now)?,
                Some(0) if row.mode != "simple_task" => store.remote_session_transition(&row.run_id, "exited", row.remote_session_id.as_deref(), Some(0), now)?,
                _ => store.remote_session_transition(&row.run_id, "unknown", row.remote_session_id.as_deref(), None, now)?,
            };
        }
        Ok(_) => {}
        Err(_) => schedule_reconnect_retry(store, row, count, now)?,
    }
    Ok(())
}

/// Book one failed probe: backoff 1s/3s/10s until [`RECONNECT_MAX_ATTEMPTS`]
/// is reached, then park the run as `unknown` and stop probing.
fn schedule_reconnect_retry(store: &mut Store, row: &RemoteSessionRow, count: u64, now: u64) -> Result<()> {
    let next = count + 1;
    if next >= RECONNECT_MAX_ATTEMPTS {
        store.set_remote_retry_state(&row.run_id, RECONNECT_MAX_ATTEMPTS, now.saturating_add(10), now)?;
        store.remote_session_transition(&row.run_id, "unknown", row.remote_session_id.as_deref(), None, now)?;
    } else {
        let backoff = [1_u64, 3, 10][(next - 1).min(2) as usize];
        store.set_remote_retry_state(&row.run_id, next, now.saturating_add(backoff), now)?;
    }
    Ok(())
}

/// Runtime wrapper: backfill the ledger identity the first time a live helper
/// reports it, then reconcile what the PTY registry currently shows.
pub fn reconcile(sessions: &RemoteSessions, store: &mut Store, now: u64) -> Result<()> {
    for row in store.list_remote_sessions(500)? {
        if row.remote_session_id.is_none() {
            if let Some(key) = sessions.session_key(&row.session_id) {
                store.set_remote_session_identity(&row.run_id, &key, now)?;
            }
        }
    }
    let views = sessions.views();
    reconcile_views(
        &views,
        &|id: &str, offset: u64| sessions.tail_since(id, offset),
        &|id: &str| sessions.query_remote(id),
        &|id: &str| sessions.attach(id),
        store,
        now,
    )
}

/// Project ledger rows (+ run statuses) for the snapshot. A row whose run has
/// vanished reports `run_status: "unknown"` instead of failing the snapshot.
pub fn project_remote_sessions(store: &Store) -> Result<Vec<RemoteSessionView>> {
    let mut out = Vec::new();
    for row in store.list_remote_sessions(200)? {
        let run = match store.run(&row.run_id) {
            Ok(run) => run,
            Err(_) => {
                out.push(RemoteSessionView {
                    run_id: row.run_id,
                    session_id: row.session_id,
                    label: row.worker_host.clone(),
                    host: row.worker_host.clone(),
                    port: row.worker_port,
                    username: row.worker_username,
                    mode: row.mode,
                    session_status: row.status.clone(),
                    run_status: "unknown".into(),
                    exit_code: None,
                    remote_session_id: row.remote_session_id,
                    reconnect_count: row.reconnect_count,
                    last_output_seq: row.last_output_seq,
                    diff_sha256: row.detail["diff_sha256"].as_str().map(str::to_owned),
                    non_reattachable: true,
                    updated_at: row.last_contact_at,
                });
                continue;
            }
        };
        out.push(RemoteSessionView {
            label: run.detail["remote"]["label"].as_str().unwrap_or(&row.worker_host).to_owned(),
            host: row.worker_host,
            port: row.worker_port,
            username: row.worker_username,
            mode: row.mode,
            session_status: row.status,
            run_status: run.status,
            exit_code: row.detail["exit_code"].as_i64().map(|value| value as i32),
            remote_session_id: row.remote_session_id,
            reconnect_count: row.reconnect_count,
            last_output_seq: row.last_output_seq,
            diff_sha256: row.detail["diff_sha256"].as_str().map(str::to_owned),
            non_reattachable: true,
            run_id: run.id,
            session_id: row.session_id,
            updated_at: row.last_contact_at,
        });
    }
    Ok(out)
}
