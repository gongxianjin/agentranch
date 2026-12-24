//! Task 3: session mode field and incremental output tail.
//!
//! `views_contain_mode` and the `RemoteSessions::tail_since` forwarding test
//! live in the module's own `#[cfg(test)]` block (the entry registry has no
//! public way to seed an entry without spawning the Python helper); this file
//! covers the public surface: `SessionSpec::validate`, `build_frame`, and
//! `SessionLog::tail_since` watermark semantics.

use agentranch::core::remote_sessions::{build_frame, SessionLog, SessionSpec};

const MAGIC: &[u8] = b"AO-PARAMIKO-SESSION/1\n";

fn spec(mode: &str) -> SessionSpec {
    SessionSpec {
        label: "demo".into(),
        host: "10.0.0.5".into(),
        port: 22,
        username: "dev".into(),
        password: "secret".into(),
        known_hosts: String::new(),
        command: "cd /repo && claude".into(),
        cols: 120,
        rows: 36,
        mode: mode.into(),
    }
}

fn frame_meta(frame: &[u8]) -> serde_json::Value {
    assert!(frame.starts_with(MAGIC));
    let offset = MAGIC.len();
    let len = u32::from_be_bytes(frame[offset..offset + 4].try_into().unwrap()) as usize;
    serde_json::from_slice(&frame[offset + 4..offset + 4 + len]).unwrap()
}

#[test]
fn spec_mode_validated() {
    assert!(spec("interactive").validate().is_ok());
    assert!(spec("simple_task").validate().is_ok());
    assert!(spec("other").validate().is_err());
    assert!(spec("").validate().is_err());
}

#[test]
fn build_frame_carries_mode() {
    let frame = build_frame(&spec("interactive")).unwrap();
    let meta = frame_meta(&frame);
    assert_eq!(meta["mode"], "interactive");
    let frame = build_frame(&spec("simple_task")).unwrap();
    assert_eq!(frame_meta(&frame)["mode"], "simple_task");
}

#[test]
fn tail_since_returns_only_new_bytes() {
    let mut log = SessionLog::default();
    assert!(log.tail_since(0).is_none());
    log.append_output(&vec![b'a'; 100]);
    let (watermark, bytes) = log.tail_since(0).unwrap();
    assert_eq!(watermark, 100);
    assert_eq!(bytes.len(), 100);
    let (watermark, bytes) = log.tail_since(60).unwrap();
    assert_eq!(watermark, 100);
    assert_eq!(bytes.len(), 40);
    assert!(bytes.iter().all(|&byte| byte == b'a'));
    assert!(log.tail_since(100).is_none());
    assert!(log.tail_since(200).is_none());
}

#[test]
fn tail_since_after_truncation_returns_from_retained_region() {
    let max = 512 * 1024;
    let mut log = SessionLog::default();
    log.append_output(&vec![b'x'; max + 100]);
    // Offset 0 falls inside the truncated region: answer from the retained
    // start and still advance the watermark to the true total.
    let (watermark, bytes) = log.tail_since(0).unwrap();
    assert_eq!(watermark, max as u64 + 100);
    assert_eq!(bytes.len(), max);
    log.append_output(&[b'y'; 50]);
    let (watermark, bytes) = log.tail_since(max as u64 + 100).unwrap();
    assert_eq!(watermark, max as u64 + 150);
    assert_eq!(bytes.len(), 50);
    assert!(bytes.iter().all(|&byte| byte == b'y'));
}
