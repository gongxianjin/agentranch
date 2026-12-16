//! Ephemeral model text, independent of Store admission and final stdout.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, Instant};
use super::owner_producer::StreamReadOutcome;

pub const MAX_TEXT_BYTES: usize = 1_048_576;
/// Raw SSE byte ceiling. Run b242a25d (2026-11-20): a reasoning model's
/// JSON-wrapped frames exceeded the old 1MiB raw bound at 58 s with zero
/// content extracted, killing an otherwise healthy stream. Content keeps
/// its own MAX_TEXT_BYTES cap; this only bounds transport memory.
pub const MAX_STREAM_BYTES: usize = 16 * MAX_TEXT_BYTES;
const PREFIX: &[u8] = b"AO-LIVE ";
const MAX_LINE: usize = 64 * 1024;
/// Heartbeat cadence while a worker-side stage is waiting on I/O.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);

/// One worker-side stage marker. The manager assigns wall-clock receipt time
/// and sequence; `elapsed_ms` is relative to the worker's own start, so a
/// stuck stage is visible even before any heartbeat.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageEvent {
    pub stage: String,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case", deny_unknown_fields)]
pub enum LiveOutput {
    Connected,
    Delta(String),
    ModelFinished,
    Error(String),
    /// Transported in the same `AO-LIVE` line channel as model text, so the
    /// existing tee parser needs no new socket or protocol negotiation.
    Stage(StageEvent),
}

/// Serialize heartbeat and stage writes against model deltas: every live line
/// must stay byte-atomic even when a heartbeat thread and the SSE reader write
/// concurrently.
static LIVE_WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Write one live event to the worker's stderr under the shared line lock.
pub fn emit_live(output: &mut impl Write, event: &LiveOutput) -> Result<()> {
    let _guard = LIVE_WRITE_LOCK.lock().map_err(|_| anyhow::anyhow!("live output lock poisoned"))?;
    write_live(output, event)
}

/// Worker-side stage state: records the current stage and emits periodic
/// heartbeats so the manager can distinguish "slow" from "silently stuck".
pub struct StageTracker {
    started: Instant,
    current: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
}
impl StageTracker {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            current: Arc::new(Mutex::new("starting".into())),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn stage(&self, stage: &str, detail: impl Into<String>) {
        if let Ok(mut current) = self.current.lock() { *current = stage.to_owned(); }
        let event = StageEvent {
            stage: stage.to_owned(),
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            detail: detail.into(),
        };
        let _ = emit_live(&mut std::io::stderr().lock(), &LiveOutput::Stage(event));
    }
    /// Spawn the heartbeat thread; dropping the handle stops it.
    pub fn heartbeat(&self) -> Heartbeat {
        let stop = Arc::clone(&self.stop);
        let current = Arc::clone(&self.current);
        let started = self.started;
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(HEARTBEAT_INTERVAL);
                if stop.load(Ordering::Relaxed) { break; }
                let stage = current.lock().map(|value| value.clone()).unwrap_or_default();
                let event = StageEvent {
                    stage: "heartbeat".into(),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: stage,
                };
                let _ = emit_live(&mut std::io::stderr().lock(), &LiveOutput::Stage(event));
            }
        });
        Heartbeat { stop: Arc::clone(&self.stop) }
    }
}
pub struct Heartbeat { stop: Arc<AtomicBool> }
impl Drop for Heartbeat {
    fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); }
}

/// A complete line is the only boundary interpreted as model output.
#[derive(Default)]
pub struct LiveLines { pending: Vec<u8>, text_bytes: usize, ordinary: bool }
impl LiveLines {
    pub fn push(&mut self, bytes: &[u8], emit: &mut dyn FnMut(LiveOutput), diagnostic: &mut dyn FnMut(&[u8])) -> Result<()> {
        for (index, &byte) in bytes.iter().enumerate() {
            if self.ordinary {
                diagnostic(&[byte]);
                if byte == b'\n' {self.ordinary = false;}
                continue;
            }
            self.pending.push(byte);
            if !PREFIX.starts_with(&self.pending) && !self.pending.starts_with(PREFIX) {
                diagnostic(&std::mem::take(&mut self.pending));
                self.ordinary = byte != b'\n';
                continue;
            }
            if self.pending.len() > MAX_LINE {
                diagnostic(&std::mem::take(&mut self.pending));
                diagnostic(&bytes[index + 1..]);
                bail!("live output line exceeds 64KiB");
            }
            if byte == b'\n' {
                let line = std::mem::take(&mut self.pending);
                if let Some(json) = line.strip_prefix(PREFIX) {
                    let event: LiveOutput = match serde_json::from_slice(json).context("invalid live output line") {
                        Ok(event) => event,
                        Err(error) => {
                            diagnostic(&line);
                            diagnostic(&bytes[index + 1..]);
                            return Err(error);
                        }
                    };
                    if let LiveOutput::Delta(text) = &event {
                        if self.text_bytes.saturating_add(text.len()) > MAX_TEXT_BYTES {
                            diagnostic(&line);
                            diagnostic(&bytes[index + 1..]);
                            bail!("live output exceeds 1MiB");
                        }
                        self.text_bytes += text.len();
                    }
                    emit(event);
                } else { diagnostic(&line); }
            }
        }
        Ok(())
    }
    pub fn finish(&mut self, diagnostic: &mut dyn FnMut(&[u8])) -> Result<()> {
        if self.pending.starts_with(PREFIX) {
            diagnostic(&std::mem::take(&mut self.pending));
            bail!("incomplete live output line");
        }
        diagnostic(&std::mem::take(&mut self.pending));
        Ok(())
    }
}

/// Keep each line small even when a provider sends a large single delta.
pub fn write_live(output: &mut impl Write, event: &LiveOutput) -> Result<()> {
    if let LiveOutput::Delta(text) = event {
        let mut rest = text.as_str();
        while !rest.is_empty() {
            let mut end = rest.len().min(4096);
            while !rest.is_char_boundary(end) { end -= 1; }
            write_line(output, &LiveOutput::Delta(rest[..end].into()))?;
            rest = &rest[end..];
        }
        return Ok(());
    }
    write_line(output, event)
}
fn write_line(output: &mut impl Write, event: &LiveOutput) -> Result<()> {
    output.write_all(PREFIX)?;
    serde_json::to_writer(&mut *output, event)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

/// Tee, not filter: final evidence retains the exact original stderr prefix.
/// Shared by the Linux adapter and platform-independent pipe tests.
///
/// The retained prefix must equal what evidence validation accepts: it has to
/// match `worker_owner::MAX_PREFIX_BYTES` / `owner_producer::MAX_PREFIX_BYTES` /
/// `owner_exec::PREFIX` (all 16384 since T9). Capping here at the old 4096 made a
/// stderr stream > 4 KiB fail its own `stream read count/prefix mismatch` check.
pub const LIVE_PREFIX_BYTES: usize = 16_384;

pub fn capture_with_live(mut input: impl Read, forward: &mut dyn FnMut(&[u8])) -> StreamReadOutcome {
    let mut result = StreamReadOutcome { prefix: vec![], total_read_bytes: 0, eof: false, error: None };
    let mut lines = LiveLines::default();
    let mut live_ok = true;
    let mut buffer = [0; 8192];
    loop {
        match input.read(&mut buffer) {
            Ok(0) => { result.eof = true; break; }
            Ok(count) => {
                result.total_read_bytes += count as u64;
                let keep = (LIVE_PREFIX_BYTES - result.prefix.len()).min(count);
                result.prefix.extend_from_slice(&buffer[..keep]);
                if live_ok {
                    let mut emit = |event| { let mut wire = vec![]; if write_live(&mut wire, &event).is_ok() { forward(&wire); } };
                    live_ok = lines.push(&buffer[..count], &mut emit, &mut |_| {}).is_ok();
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => { result.error = Some(e.to_string()); break; }
        }
    }
    if live_ok { live_ok = lines.finish(&mut |_| {}).is_ok(); }
    if !live_ok {
        let mut wire = vec![];
        let _ = write_live(&mut wire, &LiveOutput::Error("Worker 输出通道中断".into()));
        forward(&wire);
    }
    result
}
