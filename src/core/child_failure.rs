//! Typed owner-child failure envelope.
//!
//! A child that dies before printing its `native-project/1` report leaves an
//! empty stdout. The manager could then only say "owner stdout is not a JSON
//! report" and the real cause was lost: only the first 4096 bytes of stderr
//! are retained (`owner_producer::MAX_PREFIX_BYTES`) and the live `AO-LIVE`
//! deltas fill that window (run 02 d6f25077 ended UNKNOWN exactly this way).
//!
//! The child now prints one bounded, token-free envelope on stdout before it
//! exits non-zero, so the manager classifies the failure by `code` and keeps
//! the `detail` as the run's UNKNOWN reason. Choosing stdout is deliberate:
//! the envelope is then always inside the retained prefix, and the evidence
//! bundle schema (`deny_unknown_fields`) does not change.
use anyhow::Result;

pub const FAILURE_SCHEMA: &str = "native-project-failure/1";
pub const MAX_DETAIL_BYTES: usize = 512;

/// Every stage code a child may report. `internal` is the fallback for
/// unclassified errors and panics, so it is deliberately not listed here;
/// any other unknown code collapses to `internal` at the manager.
/// `model_length` is the explicit `finish_reason=length` / completion-budget
/// failure (§6.2/§6.7); it stays distinct from an unclassified `model_stream`
/// so retry policy and guidance can tell a token-limit stop apart.
pub const CODES: [&str; 10] = [
    "environment",
    "binding",
    "endpoint",
    "credential",
    "model_http",
    "model_stream",
    "model_length",
    "artifact",
    "io",
    "report",
];

/// A classified child failure. Attached to the error chain so the CLI entry
/// can recover the code after later `.context()` calls.
#[derive(Debug)]
pub struct ChildFailure {
    pub code: &'static str,
    pub detail: String,
}

impl std::fmt::Display for ChildFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for ChildFailure {}

/// Classify one stage's error. Must be called at the boundary that knows the
/// stage, because the underlying `anyhow` error carries no stage identity.
pub fn stage<T>(code: &'static str, result: Result<T>) -> Result<T> {
    // `{:#}` keeps the whole cause chain: `to_string()` would print only the
    // outermost context, so a transport failure would lose the TLS/DNS/connect
    // cause — the exact observability gap this module exists to close.
    result.map_err(|error| anyhow::Error::new(ChildFailure { code, detail: format!("{error:#}") }))
}

/// Same as [`stage`], but scrubs a known secret (the model token) from the
/// detail before it can reach stdout, the manager, or persisted evidence.
pub fn stage_secret<T>(code: &'static str, result: Result<T>, secret: &str) -> Result<T> {
    result.map_err(|error| {
        anyhow::Error::new(ChildFailure { code, detail: redact(secret, &format!("{error:#}")) })
    })
}

/// Same as [`stage_secret`], but keeps a code an inner layer already assigned
/// (for example the stream decoder's `model_length`). Relabelling it as the
/// outer stage would erase the distinction P2 exists to record.
pub fn stage_secret_preserving<T>(code: &'static str, result: Result<T>, secret: &str) -> Result<T> {
    result.map_err(|error| {
        let detail = redact(secret, &format!("{error:#}"));
        let code = error.downcast_ref::<ChildFailure>().map_or(code, |inner| inner.code);
        anyhow::Error::new(ChildFailure { code, detail })
    })
}

/// Replace occurrences of a secret.
///
/// Values of 8 bytes or more are replaced everywhere; real bearer tokens are
/// far longer, so they cannot survive in any form. Shorter values (a
/// misconfigured token) are only replaced as whole tokens — not adjacent to
/// an alphanumeric character — so a one-letter secret does not mangle every
/// word in the detail. The trade-off is explicit: a short secret embedded in
/// a longer alphanumeric run is left alone, which is why the token shape is
/// validated at startup rather than here.
pub fn redact(secret: &str, text: &str) -> String {
    if secret.is_empty() {
        return text.to_owned();
    }
    if secret.len() >= 8 {
        return text.replace(secret, "[redacted]");
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(secret) {
        let before_ok = index == 0 || !rest.as_bytes()[index - 1].is_ascii_alphanumeric();
        let after = index + secret.len();
        let after_ok = after == rest.len() || !rest.as_bytes()[after].is_ascii_alphanumeric();
        out.push_str(&rest[..index]);
        if before_ok && after_ok {
            out.push_str("[redacted]");
        } else {
            out.push_str(secret);
        }
        rest = &rest[after..];
    }
    out.push_str(rest);
    out
}

/// Truncate to [`MAX_DETAIL_BYTES`] on a character boundary.
pub fn bound(text: &str) -> String {
    if text.len() <= MAX_DETAIL_BYTES {
        return text.to_owned();
    }
    let mut out = String::with_capacity(MAX_DETAIL_BYTES);
    for ch in text.chars() {
        if out.len() + ch.len_utf8() > MAX_DETAIL_BYTES {
            break;
        }
        out.push(ch);
    }
    out
}

/// Construct a classified error without an underlying `anyhow` error.
pub fn failure(code: &'static str, detail: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ChildFailure { code, detail: bound(&detail.into()) })
}

/// Best-effort text of a caught panic payload (`&str`, `String`, or opaque).
pub fn panic_detail(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "panic".to_owned()
    }
}

/// Recover `(code, detail)` from an error chain that may carry a
/// [`ChildFailure`] under later context layers.
pub fn classify(error: &anyhow::Error) -> (&'static str, String) {
    match error.downcast_ref::<ChildFailure>() {
        Some(failure) => (failure.code, bound(&failure.detail)),
        None => ("internal", bound(&format!("{error:#}"))),
    }
}

/// How a failed run should be treated by a retry policy (§6.3-A).
///
/// P2 only exposes the decision; nothing dispatches a retry automatically yet.
/// The automatic-vs-manual choice and the “two attempts per step” budget stay
/// with the owner (appendix B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryClass {
    /// A fresh request may succeed: timeout/cut stream/gateway error,
    /// 429/5xx/connection failure, invalid artifact, unclassified internal.
    Retryable,
    /// Deterministic failure: a second request cannot help.
    NotRetryable,
    /// `model_length` directly follows another `model_length`: the same token
    /// ceiling would truncate the retry, so stop instead (§6.7).
    ConsecutiveLength,
}

/// Classify one failure for a future retry policy. `previous_code` is the
/// immediately preceding failure of the same step, if any; it exists so two
/// consecutive `length` failures can be told apart from a single one.
pub fn classify_retry(code: &str, detail: &str, previous_code: Option<&str>) -> RetryClass {
    match code {
        "model_length" if previous_code == Some("model_length") => RetryClass::ConsecutiveLength,
        "model_length" | "model_stream" | "artifact" | "internal" => RetryClass::Retryable,
        "model_http" => match http_status(detail) {
            // Only 429 and 5xx are worth a second request; connection
            // failure carries no status (the request never got a response).
            Some(status) if status == 429 || (500..=599).contains(&status) => RetryClass::Retryable,
            Some(_) => RetryClass::NotRetryable,
            None => RetryClass::Retryable,
        },
        "binding" | "endpoint" | "credential" | "environment" | "report" | "io" => RetryClass::NotRetryable,
        // Unknown codes collapse to `internal` in the envelope; keep that
        // fallback semantics instead of inventing a deterministic failure.
        _ => RetryClass::Retryable,
    }
}

/// Extract N from the owner child's `model HTTP status N` detail. Returns
/// `None` for a connection failure, whose detail carries no status.
pub fn http_status(detail: &str) -> Option<u16> {
    let lower = detail.to_ascii_lowercase();
    let rest = lower.split_once("model http status ")?.1;
    let digits: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Build the envelope value. Unknown codes collapse to `internal`.
pub fn envelope(code: &str, detail: &str, template: &str) -> serde_json::Value {
    let code = if CODES.contains(&code) { code } else { "internal" };
    serde_json::json!({
        "schema": FAILURE_SCHEMA,
        "template": template,
        "code": code,
        "detail": bound(detail),
    })
}

/// Print the envelope on stdout and a human-readable line on stderr.
///
/// `emit` never panics: a failure to report the failure must not mask the
/// original error, which the caller still propagates.
pub fn emit(error: &anyhow::Error, template: &str) {
    use std::io::Write;
    let (code, detail) = classify(error);
    let value = envelope(code, &detail, template);
    let mut out = std::io::stdout().lock();
    if serde_json::to_writer(&mut out, &value).is_ok() {
        let _ = out.write_all(b"\n");
    }
    let _ = out.flush();
    eprintln!("owner-child failure code={code} template={template} detail={detail}");
}

/// Parse the manager side of the contract: `Some((code, detail))` when the
/// retained stdout prefix is a well-formed failure envelope. A missing
/// `detail` is tolerated (empty) so a future or foreign child still surfaces
/// its code instead of falling back to the generic parse error.
pub fn parse_envelope(value: &serde_json::Value) -> Option<(&str, &str)> {
    if value["schema"] != FAILURE_SCHEMA {
        return None;
    }
    let code = value["code"].as_str()?;
    let detail = value["detail"].as_str().unwrap_or("");
    Some((code, detail))
}
