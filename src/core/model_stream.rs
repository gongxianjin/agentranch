//! Blocking OpenAI-compatible chat SSE decoder. No provider retry or invented text.
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::io::{BufReader, Read};
use std::time::Instant;
use sha2::{Digest, Sha256};
use super::child_failure::{self, ChildFailure};
use super::live_output::{LiveOutput, MAX_STREAM_BYTES, MAX_TEXT_BYTES};

/// Single-step completion-token ceiling sent to the gateway (§6.2/§6.7, P2;
/// raised to 64k by the P3-L owner decision after G1 showed `js/app.js` hit the
/// gateway's 32k default in reasoning). The gateway may ignore it, so the
/// decoder also stops on the byte estimate below instead of hanging.
pub const MAX_COMPLETION_TOKENS: u32 = 64_000;

/// Client-side completion-byte ceiling derived from [`MAX_COMPLETION_TOKENS`].
/// Measured completions run 3.08–3.32 bytes/token (appendix A); the owner's
/// P3-L decision rounds a 64k-token step to 220,000 bytes as the safety stop.
/// Reasoning and content bytes both count: capping content alone would still
/// let one request reach roughly 140k tokens.
pub const COMPLETION_BYTE_BUDGET: usize = 220_000;

pub struct ChatStream {
    pub content: String,
    pub response_sha256: String,
    pub observation: StreamObservation,
}

/// The one-shot chat request body for project work. Kept here (host compiled)
/// so the P2 ceiling, stream flag and single user message are testable on the
/// host, where the Linux owner child is compiled out.
pub fn chat_request_body(model: &str, prompt: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": true,
        "max_completion_tokens": MAX_COMPLETION_TOKENS,
    })
}

/// Per-request observation fields carried into the model evidence (§6.2/§7).
/// `first_*` are measured from the decoder's first read; the owner child adds
/// the request-to-stream offset so the evidence times are request-relative.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StreamObservation {
    pub first_reasoning_ms: Option<u64>,
    pub first_content_ms: Option<u64>,
    pub reasoning_bytes: usize,
    pub content_bytes: usize,
    pub deltas: usize,
    /// `usage.completion_tokens` when the gateway returns it.
    pub completion_tokens: Option<u64>,
    pub finish_reason: Option<String>,
    pub elapsed_ms: u64,
}

/// What the decoder had received the moment a stream failed.
///
/// On 2026-12-14 four runs on one Worker ended `unknown` with one reason,
/// `model SSE read failed: … operation timed out`, about 242 s after HTTP 200.
/// That text fits a model that never wrote a delta, one that stopped midway,
/// and one that was still writing when the budget ran out, and the three call
/// for different next steps. Every failure now ends with these counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamProgress {
    /// Body bytes handed to the decoder, SSE framing and keep-alive comments included.
    pub bytes: usize,
    /// Content or reasoning deltas received.
    pub deltas: usize,
    pub content_bytes: usize,
    pub reasoning_bytes: usize,
    /// A `finish_reason: "stop"` frame arrived.
    pub stop_seen: bool,
    pub elapsed_ms: u64,
    /// Since the last body byte; since the start when none arrived.
    pub idle_ms: u64,
    /// Since the last delta; since the start when none arrived.
    pub delta_idle_ms: u64,
}
impl std::fmt::Display for StreamProgress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { bytes, deltas, content_bytes, reasoning_bytes, stop_seen, elapsed_ms, idle_ms, delta_idle_ms } = *self;
        write!(f, "（stream progress: bytes={bytes} deltas={deltas} content_bytes={content_bytes} reasoning_bytes={reasoning_bytes} elapsed_ms={elapsed_ms} idle_ms={idle_ms} delta_idle_ms={delta_idle_ms} stop_seen={stop_seen}）")
    }
}

#[derive(Default)]
struct Seen {
    deltas: usize,
    content_bytes: usize,
    reasoning_bytes: usize,
    stop_seen: bool,
    first_content: Option<Instant>,
    first_reasoning: Option<Instant>,
    completion_tokens: Option<u64>,
    finish_reason: Option<String>,
    last_byte: Option<Instant>,
    last_delta: Option<Instant>,
}

struct Measured<R> { input: R, hash: Sha256, bytes: usize }
impl<R: Read> Read for Measured<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let count = self.input.read(out)?;
        self.bytes += count;
        if self.bytes > MAX_STREAM_BYTES {
            return Err(std::io::Error::other("model response exceeds 16MiB bound"));
        }
        self.hash.update(&out[..count]);
        Ok(count)
    }
}

/// The caller enters here only after accepting the model HTTP response.
pub fn read_chat_stream(input: impl Read, emit: &mut dyn FnMut(LiveOutput)) -> Result<ChatStream> {
    emit(LiveOutput::Connected);
    let started = Instant::now();
    let mut input = BufReader::new(Measured { input, hash: Sha256::new(), bytes: 0 });
    let mut seen = Seen::default();
    let content = decode(&mut input, emit, &mut seen).map_err(|error| {
        // The cause chain is kept verbatim and the counters follow it, so a
        // reason stays one line that `child_failure::bound` (512 bytes) keeps whole.
        let since = |at: Option<Instant>| at.map_or(started, |at| at).elapsed().as_millis() as u64;
        let note = StreamProgress {
            bytes: input.get_ref().bytes,
            deltas: seen.deltas,
            content_bytes: seen.content_bytes,
            reasoning_bytes: seen.reasoning_bytes,
            stop_seen: seen.stop_seen,
            elapsed_ms: started.elapsed().as_millis() as u64,
            idle_ms: since(seen.last_byte),
            delta_idle_ms: since(seen.last_delta),
        };
        let detail = format!("{error:#}{note}");
        // A classified failure (`model_length`) keeps its code; anything else
        // stays an unclassified stream error for the owner child to stage.
        match error.downcast_ref::<ChildFailure>() {
            Some(inner) => anyhow::Error::new(ChildFailure { code: inner.code, detail: child_failure::bound(&detail) }),
            None => anyhow!("{detail}"),
        }
    })?;
    let offset = |at: Option<Instant>| at.map(|at| at.duration_since(started).as_millis() as u64);
    let observation = StreamObservation {
        first_reasoning_ms: offset(seen.first_reasoning),
        first_content_ms: offset(seen.first_content),
        reasoning_bytes: seen.reasoning_bytes,
        content_bytes: seen.content_bytes,
        deltas: seen.deltas,
        completion_tokens: seen.completion_tokens,
        finish_reason: seen.finish_reason,
        elapsed_ms: started.elapsed().as_millis() as u64,
    };
    Ok(ChatStream {
        content,
        response_sha256: hex::encode(std::mem::take(&mut input.get_mut().hash).finalize()),
        observation,
    })
}

/// Stop when reasoning plus content bytes cross the byte estimate for the
/// completion-token ceiling. The gateway may ignore `max_completion_tokens`;
/// this is the client-side bound that keeps a run from hanging until the wall
/// clock instead of ending with an explicit `model_length` failure.
fn ensure_completion_budget(seen: &Seen) -> Result<()> {
    let total = seen.content_bytes.saturating_add(seen.reasoning_bytes);
    if total > COMPLETION_BYTE_BUDGET {
        return Err(child_failure::failure(
            "model_length",
            format!(
                "model completion exceeded the estimated budget (max_completion_tokens={MAX_COMPLETION_TOKENS}, estimated bytes={COMPLETION_BYTE_BUDGET}, reasoning+content={total})"
            ),
        ));
    }
    Ok(())
}

fn decode<R: Read>(input: &mut BufReader<Measured<R>>, emit: &mut dyn FnMut(LiveOutput), seen: &mut Seen) -> Result<String> {
    let mut content = String::new();
    let mut data = String::new();
    let mut line = Vec::new();
    let mut stopped = false;
    let mut after_cr = false;
    let mut first = true;
    let mut byte = [0];
    loop {
        ensure!(input.read(&mut byte).context("model SSE read failed")? != 0, "model SSE ended before DONE");
        seen.last_byte = Some(Instant::now());
        let ch = byte[0];
        if after_cr && ch == b'\n' { after_cr = false; continue; }
        after_cr = ch == b'\r';
        if ch != b'\r' && ch != b'\n' { line.push(ch); continue; }
        let raw = std::mem::take(&mut line);
        let mut text = std::str::from_utf8(&raw).context("model SSE is not UTF-8")?;
        if first { text = text.trim_start_matches('\u{feff}'); first = false; }
        if !text.is_empty() {
            let (field, value) = text.split_once(':').unwrap_or((text, ""));
            if field == "data" {
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
                data.push('\n');
            }
            continue;
        }
        if data.is_empty() { continue; }
        data.pop();
        if data == "[DONE]" {
            ensure!(stopped && !content.is_empty(), "model SSE missing successful content/stop");
            emit(LiveOutput::ModelFinished);
            return Ok(content);
        }
        let event: serde_json::Value = serde_json::from_str(&data).context("invalid model SSE JSON")?;
        data.clear();
        ensure!(event.get("error").is_none(), "model SSE reported an error");
        // Usage may ride on the final chunk (with choices) or on a trailing
        // usage-only event that carries an empty choices array.
        if let Some(tokens) = event["usage"]["completion_tokens"].as_u64() {
            seen.completion_tokens = Some(tokens);
        }
        let Some(choice) = event["choices"].as_array().and_then(|choices| choices.first()) else {
            // Usage-only trailing events carry no choices.
            ensure!(event["choices"].as_array().is_some_and(|c| c.is_empty()), "model SSE choices missing");
            continue;
        };
        if let Some(text) = choice["delta"]["content"].as_str() {
            ensure!(!stopped || text.is_empty(), "model SSE content after stop");
            ensure!(content.len() + text.len() <= MAX_TEXT_BYTES, "model chat content exceeds bound");
            if !text.is_empty() {
                content.push_str(text);
                seen.deltas += 1;
                seen.content_bytes += text.len();
                let now = Instant::now();
                seen.last_delta = Some(now);
                if seen.first_content.is_none() { seen.first_content = Some(now); }
                emit(LiveOutput::Delta(text.to_owned()));
                ensure_completion_budget(seen)?;
            }
        } else if let Some(text) = choice["delta"]["reasoning_content"].as_str().or_else(|| choice["delta"]["reasoning"]["text"].as_str()) {
            // Reasoning frames never join the artifact content; they only
            // keep the live panel honest while the model thinks (run
            // b242a25d: 58 s of silence read as a dead chain).
            if !text.is_empty() {
                seen.deltas += 1;
                seen.reasoning_bytes += text.len();
                let now = Instant::now();
                seen.last_delta = Some(now);
                if seen.first_reasoning.is_none() { seen.first_reasoning = Some(now); }
                emit(LiveOutput::Delta(text.to_owned()));
                ensure_completion_budget(seen)?;
            }
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            // The reason is evidence, not noise: run 02 (d6f25077) could not
            // tell a length-truncated stream from an unparseable artifact.
            seen.finish_reason = Some(reason.to_owned());
            if reason == "length" {
                // A token-limit stop is a known failure with its own code, not
                // an unclassified "stream did not end normally".
                return Err(child_failure::failure(
                    "model_length",
                    "model SSE did not finish normally (finish_reason=length)",
                ));
            }
            if reason != "stop" { bail!("model SSE did not finish normally (finish_reason={reason})"); }
            stopped = true;
            seen.stop_seen = true;
        }
    }
}
