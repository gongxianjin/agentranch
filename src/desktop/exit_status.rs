//! T3: close/exit observability. The manager writes one small record into its
//! `--state-dir` every time its close path changes state, so a harness that
//! only sees a disappearing window or a timed-out wait can read *why* instead
//! of guessing. The OS wait stays the authoritative exit code; this record
//! states only what the manager itself decided, and best-effort failures are
//! left to be read as `UNRECORDED` rather than retried with invented values.
use std::path::Path;

pub const FILE: &str = "manager-exit-status.json";
pub const SCHEMA: &str = "manager-exit-status/1";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitState {
    /// Window open; no close requested.
    Open,
    /// Close requested with unfinished work; the confirmation modal is visible.
    CloseConfirmPending,
    /// Closing confirmed; the service drains and receipts are being collected.
    Closing,
    /// Close emitted to the viewport; the process is expected to exit next.
    Closed,
}

impl ExitState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "OPEN",
            Self::CloseConfirmPending => "CLOSE_CONFIRM_PENDING",
            Self::Closing => "CLOSING",
            Self::Closed => "CLOSED",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// Nothing was unfinished when close was requested.
    Normal,
    /// The user confirmed closing with unfinished work or pending receipts.
    Confirmed,
}

impl CloseReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "NORMAL",
            Self::Confirmed => "CONFIRMED",
        }
    }
}

/// Best-effort atomic replace. A failed write is not fatal: a reader then sees
/// a missing or truncated record and reports `UNRECORDED`, which claims
/// nothing this process did not observe.
pub fn record(state_dir: &Path, state: ExitState, reason: Option<CloseReason>, unfinished: usize, pending: usize) {
    let updated_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let value = serde_json::json!({
        "schema": SCHEMA,
        "state": state.as_str(),
        "reason": reason.map(CloseReason::as_str),
        // The manager cannot observe its own exit code, so it records the one
        // it is about to exit with, and only at the final close.
        "exit_code": (state == ExitState::Closed).then_some(0),
        "unfinished": unfinished,
        "pending": pending,
        "pid": std::process::id(),
        "updated_at": updated_at,
    });
    // Never create the state directory: real mode must not produce local
    // state as a side effect of being unable to start. A missing directory is
    // read by the harness as "no record", which claims nothing.
    let target = state_dir.join(FILE);
    let temp = state_dir.join(format!("{FILE}.tmp"));
    if std::fs::write(&temp, value.to_string()).is_ok() {
        let _ = std::fs::rename(&temp, target);
    }
}
