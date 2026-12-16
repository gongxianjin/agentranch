//! Shared model HTTP request path.
//!
//! The call site hands in the blocking client (production keeps its pinned-TLS
//! client) so this module owns the wire format and the first-byte, idle and
//! total deadlines.
//!
//! Why the budget needs more than a timeout setting: in the pinned reqwest
//! (0.13.5) a **client-level** timeout never bounds a streaming body — its
//! blocking reads recompute `Instant::now() + duration` per call, so a server
//! that keeps dribbling bytes stays inside every individual bound and the
//! whole stream can run past the budget (measured: 812 ms against a 300 ms
//! client-level timeout). The request-level timeout is applied by reqwest as
//! one `Sleep` over the body, and the reader below adds a version-independent
//! wall-clock gate with its own error text.
use anyhow::{Context, Result, anyhow};
use std::io::{self, Read};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How long the worker waits for headers and the first HTTP body byte.
/// TLS can succeed while an L7/WAF silently drops the HTTP request;
/// without this gate the run waits for the full 240 s model budget and ends
/// as an opaque UNKNOWN. The effective bound is `min(this, total budget)`.
pub const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(45);

/// Inactivity after the first body byte. Only upstream bytes count, never
/// local heartbeat events. Slow but active streams retain the total budget.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

fn total_timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "model response timed out: total deadline exceeded")
}

/// One reusable buffer, one outstanding read. The request thread never
/// speculatively reads past a completed SSE stream or queues unbounded data.
struct BodyReader {
    request: mpsc::SyncSender<Vec<u8>>,
    result: mpsc::Receiver<io::Result<Vec<u8>>>,
}

pub struct ChatResponse {
    status: u16,
    chunk: io::Cursor<Vec<u8>>,
    reader: Option<BodyReader>,
    idle: Duration,
    deadline: Instant,
}
impl ChatResponse {
    pub fn status(&self) -> u16 { self.status }
}
impl Read for ChatResponse {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let count = self.chunk.read(out)?;
        if count != 0 || out.is_empty() { return Ok(count); }
        // Taking the reader closes it permanently on EOF, failure or timeout.
        let Some(reader) = self.reader.take() else { return Ok(0); };
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return Err(total_timeout()); }
        let stopped = || io::Error::other("model response reader stopped");
        reader.request.send(std::mem::take(self.chunk.get_mut())).map_err(|_| stopped())?;
        let chunk = match reader.result.recv_timeout(self.idle.min(remaining)) {
            Ok(Ok(chunk)) if Instant::now() < self.deadline => chunk,
            Ok(Ok(_)) => return Err(total_timeout()),
            Ok(Err(error)) => {
                // reqwest wraps its request-level timeout as ErrorKind::Other.
                if error.get_ref().and_then(|e| e.downcast_ref::<reqwest::Error>())
                    .is_some_and(reqwest::Error::is_timeout) {
                    return Err(total_timeout());
                }
                return Err(error);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(stopped()),
            Err(mpsc::RecvTimeoutError::Timeout) if remaining <= self.idle => return Err(total_timeout()),
            Err(mpsc::RecvTimeoutError::Timeout) => return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("model stream idle timeout after {}s without response bytes", self.idle.as_secs_f32()),
            )),
        };
        if chunk.is_empty() { return Ok(0); }
        self.reader = Some(reader);
        self.chunk = io::Cursor::new(chunk);
        self.chunk.read(out)
    }
}

/// Reader bound to an absolute instant: once the budget is spent, reads fail
/// closed instead of exposing more body bytes.
pub struct DeadlineStream<R> {
    inner: R,
    deadline: Instant,
}

impl<R> DeadlineStream<R> {
    pub fn new(inner: R, deadline: Instant) -> Self {
        Self { inner, deadline }
    }
}

impl DeadlineStream<ChatResponse> {
    pub fn status(&self) -> u16 {
        self.inner.status()
    }
}

impl<R: Read> Read for DeadlineStream<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if Instant::now() >= self.deadline {
            return Err(total_timeout());
        }
        self.inner.read(out)
    }
}

/// Sends one chat-completions POST and returns the response as a
/// deadline-bound reader for the caller's SSE decoder. The budget covers
/// connect, headers and body.
pub fn send_chat_request(
    client: &reqwest::blocking::Client,
    url: &str,
    token: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> Result<DeadlineStream<ChatResponse>> {
    send_chat_request_with_first_byte(client, url, token, body, timeout, FIRST_BYTE_TIMEOUT)
}

/// Same as [`send_chat_request`] with an explicit first-byte bound. Tests use
/// this to exercise the gate in milliseconds; production uses the 45 s default.
pub fn send_chat_request_with_first_byte(
    client: &reqwest::blocking::Client,
    url: &str,
    token: &str,
    body: &serde_json::Value,
    timeout: Duration,
    first_byte: Duration,
) -> Result<DeadlineStream<ChatResponse>> {
    send_chat_request_with_timeouts(client, url, token, body, timeout, first_byte, STREAM_IDLE_TIMEOUT)
}

/// Independent bounds for the whole POST, first body byte and subsequent reads.
pub fn send_chat_request_with_timeouts(
    client: &reqwest::blocking::Client,
    url: &str,
    token: &str,
    body: &serde_json::Value,
    timeout: Duration,
    first_byte: Duration,
    idle: Duration,
) -> Result<DeadlineStream<ChatResponse>> {
    let started = Instant::now();
    let deadline = started.checked_add(timeout).context("model request budget overflows the system clock")?;
    let first_byte_budget = first_byte.min(timeout);
    let request = client.post(url).bearer_auth(token).timeout(timeout).json(body);
    let (sender, receiver) = mpsc::sync_channel(1);
    // Keep the original request thread for all blocking reads. Dropping the
    // reader closes its channels. A read already in reqwest can outlive the
    // caller only until the request timeout or the owner-child process exits.
    std::thread::spawn(move || {
        let mut response = match request.send().context("model HTTP request failed") {
            Ok(response) => response,
            Err(error) => { let _ = sender.send(Err(error)); return; }
        };
        let mut first = vec![0; 8192];
        match response.read(&mut first) {
            Ok(count) => first.truncate(count),
            Err(error) => {
                let _ = sender.send(Err(anyhow!("model HTTP response body read failed: {error}")));
                return;
            }
        }
        let (request, reads) = mpsc::sync_channel(1);
        let (chunks, result) = mpsc::sync_channel(1);
        let reader = (!first.is_empty()).then_some(BodyReader { request, result });
        let chat = ChatResponse { status: response.status().as_u16(), chunk: io::Cursor::new(first), reader, idle, deadline };
        if sender.send(Ok(chat)).is_err() { return; }
        while let Ok(mut buffer) = reads.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            buffer.resize(8192, 0);
            let chunk = response.read(&mut buffer).map(|count| { buffer.truncate(count); buffer });
            let done = !chunk.as_ref().is_ok_and(|bytes| !bytes.is_empty());
            if chunks.send(chunk).is_err() || done { break; }
        }
    });
    match receiver.recv_timeout(first_byte_budget.saturating_sub(started.elapsed())) {
        Ok(Ok(response)) => Ok(DeadlineStream::new(response, deadline)),
        Ok(Err(error)) => Err(error),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(anyhow!(
            "model first byte timeout after {}s（未收到 HTTP 响应正文首字节；检查模型网关响应和 Worker→网关的 L7/ACL）",
            first_byte_budget.as_secs_f32()
        )),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err(anyhow!("model request thread stopped before reporting a response"))
        }
    }
}
