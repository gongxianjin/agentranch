//! Task 3: session mode field and incremental output tail.
//!
//! `views_contain_mode` and the `RemoteSessions::tail_since` forwarding test
//! live in the module's own `#[cfg(test)]` block (the entry registry has no
//! public way to seed an entry without spawning the Python helper); this file
//! covers the public surface: `SessionSpec::validate`, `build_frame`, and
//! `SessionLog::tail_since` watermark semantics.

use agentranch::core::remote_sessions::{
    build_frame, build_frame_with, parse_hello, parse_query_report, SessionLog, SessionSpec,
};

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

// ---------------------------------------------------------------------------
// Task 5 — helper protocol v2: session identity, resume mode, hello/query
// ---------------------------------------------------------------------------

#[test]
fn build_frame_v2_carries_session_id_and_resume() {
    let frame = build_frame_with(&spec("interactive"), "ao-1234abcd", "query").unwrap();
    let meta = frame_meta(&frame);
    assert_eq!(meta["schema"], "ao-paramiko-session/2");
    assert_eq!(meta["session_id"], "ao-1234abcd");
    assert_eq!(meta["resume"], "query");

    let frame = build_frame(&spec("interactive")).unwrap();
    let meta = frame_meta(&frame);
    assert_eq!(meta["schema"], "ao-paramiko-session/2");
    assert_eq!(meta["resume"], "new");
    let session_id = meta["session_id"].as_str().unwrap();
    assert_eq!(session_id.len(), 11, "session id is `ao-` + 8 hex");
    assert!(session_id.starts_with("ao-"));
    assert!(session_id[3..].bytes().all(|byte| byte.is_ascii_hexdigit()));

    assert!(build_frame_with(&spec("interactive"), "bad-id", "new").is_err());
    assert!(build_frame_with(&spec("interactive"), "ao-1234abcd", "resume").is_err());
}

#[test]
fn parse_hello_accepts_v2_and_ignores_v1() {
    let hello = b"AO-HELLO {\"schema\":\"ao-session-hello/1\",\"protocol\":2,\"session_id\":\"ao-1234abcd\",\"reattach\":\"tmux\"}\npty bytes follow";
    let parsed = parse_hello(hello).unwrap();
    assert_eq!(parsed.protocol, 2);
    assert_eq!(parsed.session_id, "ao-1234abcd");
    assert_eq!(parsed.reattach, "tmux");

    let none = b"AO-HELLO {\"schema\":\"ao-session-hello/1\",\"protocol\":2,\"session_id\":\"ao-1234abcd\",\"reattach\":\"none\"}\n";
    let parsed = parse_hello(none).unwrap();
    assert_eq!(parsed.reattach, "none");

    // v1 helpers and plain PTY bytes have no hello prefix: None, never a hang.
    assert!(parse_hello(b"\x1b[2Jwelcome to the shell").is_none());
    assert!(parse_hello(b"AO-HELLO {\"schema\":\"ao-session-hello/1\"").is_none(), "truncated JSON");
    assert!(parse_hello(b"AO-HELLO not json\n").is_none(), "bad JSON");
    assert!(
        parse_hello(b"AO-HELLO {\"schema\":\"ao-session-hello/1\",\"protocol\":1,\"session_id\":\"ao-1234abcd\",\"reattach\":\"tmux\"}\n")
            .is_none(),
        "wrong protocol version"
    );
    assert!(
        parse_hello(b"AO-HELLO {\"schema\":\"ao-session-hello/1\",\"protocol\":2,\"session_id\":\"ao-1234abcd\",\"reatattach\":\"tmux\"}\n")
            .is_none(),
        "missing/unknown reattach value"
    );
}

#[test]
fn parse_query_report_parses_states() {
    let report = parse_query_report(
        "{\"schema\":\"ao-session-query/1\",\"state\":\"running\",\"exit_code\":null,\"tail\":\"work in progress\"}",
    )
    .unwrap();
    assert_eq!(report.state, "running");
    assert_eq!(report.exit_code, None);
    assert_eq!(report.tail, "work in progress");

    let report = parse_query_report(
        "{\"schema\":\"ao-session-query/1\",\"state\":\"exited\",\"exit_code\":3,\"tail\":\"__AO_EXIT__3__\"}",
    )
    .unwrap();
    assert_eq!(report.state, "exited");
    assert_eq!(report.exit_code, Some(3));

    let report = parse_query_report(
        "{\"schema\":\"ao-session-query/1\",\"state\":\"not_found\",\"exit_code\":null,\"tail\":\"\"}",
    )
    .unwrap();
    assert_eq!(report.state, "not_found");

    let report = parse_query_report(
        "{\"schema\":\"ao-session-query/1\",\"state\":\"unknown\",\"reason\":\"no reattach capability\",\"exit_code\":null,\"tail\":\"\"}",
    )
    .unwrap();
    assert_eq!(report.state, "unknown");

    assert!(parse_query_report("not json").is_err());
    assert!(parse_query_report("{\"schema\":\"other/1\",\"state\":\"running\"}").is_err());
}
