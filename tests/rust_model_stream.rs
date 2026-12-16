use agentranch::core::{live_output::LiveOutput, model_stream::read_chat_stream};
use std::io::{self, Read};

// Fails if the implementation buffers to EOF, loses UTF-8 at read boundaries,
// or treats an unfinished/length-limited response as a complete artifact.
struct BytesOneAtATime { bytes: Vec<u8>, at: usize }
impl Read for BytesOneAtATime {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at == self.bytes.len() { return Ok(0); }
        out[0] = self.bytes[self.at]; self.at += 1; Ok(1)
    }
}
#[test]
fn split_unicode_crlf_multiline_data_and_role_only_events_preserve_actual_text() {
    let raw = concat!(": comment\r\n\r\n", "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\r\n\r\n", "data: {\"choices\":[\n", "data: {\"delta\":{\"content\":\"成都\\n<html>\"}}]}\n\n", "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n", "data: [DONE]\n\n");
    let mut events = vec![];
    let result = read_chat_stream(BytesOneAtATime { bytes: raw.as_bytes().to_vec(), at: 0 }, &mut |event| events.push(event)).unwrap();
    assert_eq!(result.content, "成都\n<html>");
    assert_eq!(events, vec![LiveOutput::Connected, LiveOutput::Delta("成都\n<html>".into()), LiveOutput::ModelFinished]);
}
#[test]
fn delta_is_emitted_before_the_reader_can_supply_the_next_event() {
    struct Gated { reads: usize, seen: std::sync::Arc<std::sync::atomic::AtomicBool> }
    impl Read for Gated {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let data = match self.reads {
                0 => b"data: {\"choices\":[{\"delta\":{\"content\":\"first\"}}]}\n\n".as_slice(),
                1 => { assert!(self.seen.load(std::sync::atomic::Ordering::SeqCst), "first delta was buffered"); b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n" },
                _ => return Ok(0),
            };
            self.reads += 1; out[..data.len()].copy_from_slice(data); Ok(data.len())
        }
    }
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let result = read_chat_stream(Gated { reads: 0, seen: seen.clone() }, &mut |e| if e == LiveOutput::Delta("first".into()) { seen.store(true, std::sync::atomic::Ordering::SeqCst); }).unwrap();
    assert_eq!(result.content, "first");
}
#[test]
fn incomplete_error_and_nonstop_streams_fail_without_model_finished() {
    for raw in ["data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n", "data: {\"error\":{\"message\":\"offline\"}}\n\n", "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n", "data: [DONE]\n\n"] {
        let mut events = vec![];
        assert!(read_chat_stream(raw.as_bytes(), &mut |e| events.push(e)).is_err());
        assert!(!events.contains(&LiveOutput::ModelFinished));
    }
}

// Round 3 (dist/live-real-20261120-112004): a reasoning model streams large
// reasoning frames before any content. The raw SSE byte bound must not kill
// the stream, and reasoning deltas must surface as live output while the
// final content stays content-only.
/// Run 02 d6f25077 ended UNKNOWN without saying whether the model was
/// truncated (finish_reason=length) or the artifact was unparseable. P2 gives
/// a length stop its own `model_length` code; every other non-stop reason
/// stays a generic `model_stream` failure.
#[test]
fn finish_reason_length_is_a_distinct_model_length_failure() {
    use agentranch::core::child_failure::{classify, envelope, FAILURE_SCHEMA};
    let raw = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
    let error = read_chat_stream(raw.as_bytes(), &mut |_| {}).err().expect("a length stop must fail");
    let (code, detail) = classify(&error);
    assert_eq!(code, "model_length", "finish_reason=length must not stay unclassified: {detail}");
    assert!(detail.contains("finish_reason=length"), "the reason must ride in the detail: {detail}");
    assert!(detail.contains("（stream progress: "), "the progress note must survive: {detail}");
    // The child failure contract must carry the new code end to end.
    let value = envelope(code, &detail, "project-work-v1");
    assert_eq!(value["schema"], FAILURE_SCHEMA);
    assert_eq!(value["code"], "model_length", "the envelope must not collapse it to internal: {value}");
}

#[test]
fn nonstop_finish_reasons_other_than_length_stay_model_stream() {
    use agentranch::core::child_failure::{classify, stage};
    for reason in ["content_filter", "tool_calls"] {
        let raw = format!("data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]}}\n\ndata: [DONE]\n\n");
        let Err(error) = read_chat_stream(raw.as_bytes(), &mut |_| {}) else {
            panic!("a non-stop finish reason must fail");
        };
        let text = format!("{error:#}");
        assert!(text.contains(&format!("finish_reason={reason}")), "finish reason must be named: {text}");
        let typed = stage("model_stream", Err::<(), _>(anyhow::anyhow!("{error:#}"))).unwrap_err();
        assert_eq!(classify(&typed).0, "model_stream");
    }
}

/// §6.2/§6.7: every chat request names the single-step completion ceiling.
#[test]
fn the_chat_request_carries_the_single_step_token_ceiling() {
    use agentranch::core::model_stream::{MAX_COMPLETION_TOKENS, chat_request_body};
    let body = chat_request_body("glm-5.4", "synthetic prompt");
    assert_eq!(body["model"], "glm-5.4");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_completion_tokens"], MAX_COMPLETION_TOKENS);
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"], "synthetic prompt");
}

/// P4: pin the tuned defaults so a later edit cannot silently revert the
/// G1-driven 64k/220KB decision or break the measured bytes-per-token ratio.
#[test]
fn p4_defaults_pin_the_tuned_token_and_byte_budgets() {
    use agentranch::core::model_stream::{COMPLETION_BYTE_BUDGET, MAX_COMPLETION_TOKENS};
    assert_eq!(MAX_COMPLETION_TOKENS, 64_000);
    assert_eq!(COMPLETION_BYTE_BUDGET, 220_000);
    let per_token = COMPLETION_BYTE_BUDGET as f64 / MAX_COMPLETION_TOKENS as f64;
    assert!((3.0..=3.6).contains(&per_token), "byte budget must track the measured 3.08–3.32 B/token: {per_token}");
}

/// The decoder records the per-request observation fields P3 will move to
/// step metadata: first reasoning/content, byte counts, deltas, usage tokens
/// and the finish reason.
#[test]
fn a_finished_stream_carries_its_observation_fields() {
    let raw = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"completion_tokens\":42}}\n\n",
        "data: [DONE]\n\n",
    );
    let stream = read_chat_stream(raw.as_bytes(), &mut |_| {}).unwrap();
    assert_eq!(stream.content, "hello");
    let observation = stream.observation;
    assert!(observation.first_reasoning_ms.is_some(), "reasoning started: {observation:?}");
    assert!(observation.first_content_ms.is_some(), "content started: {observation:?}");
    assert_eq!(observation.reasoning_bytes, 6);
    assert_eq!(observation.content_bytes, 5);
    assert_eq!(observation.deltas, 2);
    assert_eq!(observation.completion_tokens, Some(42));
    assert_eq!(observation.finish_reason.as_deref(), Some("stop"));
    assert!(observation.elapsed_ms < 5_000, "elapsed is measured: {observation:?}");
}

/// The gateway may ignore `max_completion_tokens`. The byte estimate is the
/// client-side stop: once reasoning+content cross it, the stream ends with
/// the explicit `model_length` failure instead of hanging to the wall clock.
#[test]
fn the_completion_byte_budget_ends_the_stream_as_model_length() {
    use agentranch::core::child_failure::classify;
    use agentranch::core::model_stream::COMPLETION_BYTE_BUDGET;
    let chunk = "x".repeat(4096);
    let mut raw = String::new();
    let frames = COMPLETION_BYTE_BUDGET / chunk.len() + 2;
    for _ in 0..frames {
        raw.push_str(&format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{chunk}\"}}}}]}}\n\n"));
    }
    let error = read_chat_stream(raw.as_bytes(), &mut |_| {}).err().expect("over-budget completion must stop");
    let (code, detail) = classify(&error);
    assert_eq!(code, "model_length", "{detail}");
    assert!(detail.contains("estimated budget"), "{detail}");
    assert!(detail.contains(&COMPLETION_BYTE_BUDGET.to_string()), "{detail}");
}

#[test]
fn reasoning_deltas_are_forwarded_as_live_output_but_never_join_content() {
    let raw = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking hard \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning\":{\"text\":\"about design\"}}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"<html>final</html>\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let mut events = vec![];
    let result = read_chat_stream(raw.as_bytes(), &mut |event| events.push(event)).unwrap();
    assert_eq!(result.content, "<html>final</html>");
    assert_eq!(events, vec![
        LiveOutput::Connected,
        LiveOutput::Delta("thinking hard ".into()),
        LiveOutput::Delta("about design".into()),
        LiveOutput::Delta("<html>final</html>".into()),
        LiveOutput::ModelFinished,
    ]);
}
#[test]
fn raw_stream_bound_is_sixteen_mib_not_one() {
    // The raw-byte counter must allow more than 1 MiB of SSE. P2's completion
    // budget counts reasoning text, not framing, so keep each frame's reasoning
    // payload tiny: the point here is the transport bound, not the model budget.
    let frame = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"x\"}}]}\n\n";
    let frames_per_mib = (1 << 20) / frame.len() + 2;
    let mut raw = String::with_capacity(frames_per_mib * frame.len());
    for _ in 0..frames_per_mib { raw.push_str(frame); }
    raw.push_str("data: {\"choices\":[{\"delta\":{\"content\":\"end\"}}]}\n\n");
    raw.push_str("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n");
    raw.push_str("data: [DONE]\n\n");
    assert!(raw.len() > (1 << 20), "framing alone must exceed 1 MiB: {}", raw.len());
    let mut reasoning_seen = false;
    let result = read_chat_stream(raw.as_bytes(), &mut |event| {
        if let LiveOutput::Delta(text) = event { if text.ends_with("end") { reasoning_seen = true; } }
    }).unwrap();
    assert_eq!(result.content, "end");
    assert!(reasoning_seen, "content delta must arrive after >1MiB of raw SSE frames");
}

// 2026-12-14: four runs on one Worker ended `unknown` with the same reason,
// `model SSE read failed: … operation timed out` about 242 s after HTTP 200,
// and nothing recorded whether the model had written nothing, had stopped
// midway, or was still writing when the budget ran out. A failed stream must
// carry what the decoder had received at that moment.
/// Yields `raw`, then stays silent for `stall` and fails every later read.
struct FailsAfter<'a> { raw: &'a [u8], message: &'static str, stall: Option<std::time::Duration> }
impl Read for FailsAfter<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.raw.is_empty() {
            if let Some(stall) = self.stall.take() { std::thread::sleep(stall); }
            return Err(io::Error::new(io::ErrorKind::TimedOut, self.message));
        }
        let count = out.len().min(self.raw.len());
        out[..count].copy_from_slice(&self.raw[..count]);
        self.raw = &self.raw[count..];
        Ok(count)
    }
}
/// The `key=value` pairs inside a failure's `（stream progress: …）` note.
fn progress(text: &str) -> std::collections::BTreeMap<String, String> {
    let marker = "（stream progress: ";
    let start = text.find(marker).unwrap_or_else(|| panic!("a failed stream must report its progress: {text}")) + marker.len();
    let end = start + text[start..].find("）").expect("the progress note must close");
    text[start..end].split_whitespace()
        .map(|pair| { let (key, value) = pair.split_once('=').expect("key=value"); (key.to_owned(), value.to_owned()) })
        .collect()
}

#[test]
fn a_budget_timeout_reports_whether_the_model_was_still_writing() {
    const RAW: &[u8] = b": keep-alive\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"<html>\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n";
    let error = read_chat_stream(FailsAfter { raw: RAW, message: "operation timed out", stall: None }, &mut |_| {})
        .err().expect("a timed-out stream must fail");
    let text = format!("{error:#}");
    assert!(text.starts_with("model SSE read failed: operation timed out（stream progress: "), "{text}");
    let progress = progress(&text);
    assert_eq!(progress["bytes"], RAW.len().to_string(), "framing included: {text}");
    assert_eq!(progress["deltas"], "2");
    assert_eq!(progress["content_bytes"], "6", "only `<html>` is written content: {text}");
    assert_eq!(progress["reasoning_bytes"], "8", "reasoning never joins the content: {text}");
    assert_eq!(progress["stop_seen"], "false");
    for key in ["elapsed_ms", "idle_ms", "delta_idle_ms"] {
        assert!(progress[key].parse::<u64>().unwrap() < 5_000, "{key} must be measured when the read failed: {text}");
    }
}

#[test]
fn the_idle_times_measure_the_silence_before_the_failure() {
    const RAW: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n";
    let error = read_chat_stream(
        FailsAfter { raw: RAW, message: "model stream idle timeout", stall: Some(std::time::Duration::from_millis(80)) },
        &mut |_| {},
    ).err().expect("a silent stream must fail");
    let progress = progress(&format!("{error:#}"));
    for key in ["idle_ms", "delta_idle_ms"] {
        assert!(progress[key].parse::<u64>().unwrap() >= 70, "{key} must cover the silence: {progress:?}");
    }
}

#[test]
fn a_stream_that_never_delivered_a_delta_says_so() {
    const RAW: &[u8] = b": keep-alive\n\n: keep-alive\n\n";
    let error = read_chat_stream(FailsAfter { raw: RAW, message: "operation timed out", stall: None }, &mut |_| {})
        .err().expect("a timed-out stream must fail");
    let progress = progress(&format!("{error:#}"));
    assert_eq!(progress["bytes"], RAW.len().to_string(), "keep-alive bytes did arrive: {progress:?}");
    for key in ["deltas", "content_bytes", "reasoning_bytes"] {
        assert_eq!(progress[key], "0", "{key}: {progress:?}");
    }
}

#[test]
fn a_reasoning_only_stream_is_told_apart_from_written_content() {
    const RAW: &[u8] = b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking hard \"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"reasoning_content\":\"about design\"}}]}\n\n";
    let error = read_chat_stream(FailsAfter { raw: RAW, message: "operation timed out", stall: None }, &mut |_| {})
        .err().expect("a timed-out stream must fail");
    let progress = progress(&format!("{error:#}"));
    assert_eq!(progress["deltas"], "2");
    assert_eq!(progress["content_bytes"], "0");
    assert_eq!(progress["reasoning_bytes"], "26");
}

#[test]
fn a_stop_frame_whose_stream_never_closes_is_recorded() {
    const RAW: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"<html></html>\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
    for (message, expected) in [("operation timed out", "model SSE read failed: operation timed out"), ("", "model SSE ended before DONE")] {
        let reader = FailsAfter { raw: RAW, message, stall: None };
        let error = if message.is_empty() {
            read_chat_stream(reader.take(RAW.len() as u64), &mut |_| {}).err().expect("a stream closed before DONE must fail")
        } else {
            read_chat_stream(reader, &mut |_| {}).err().expect("a timed-out stream must fail")
        };
        let text = format!("{error:#}");
        assert!(text.starts_with(expected), "{text}");
        assert_eq!(progress(&text)["stop_seen"], "true", "{text}");
    }
}

#[test]
fn an_idle_gate_failure_keeps_its_own_text_and_gains_the_progress() {
    const RAW: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n";
    let error = read_chat_stream(FailsAfter { raw: RAW, message: "model stream idle timeout after 60s", stall: None }, &mut |_| {})
        .err().expect("a silent stream must fail");
    let text = format!("{error:#}");
    assert!(text.starts_with("model SSE read failed: model stream idle timeout after 60s（stream progress: "), "{text}");
    assert_eq!(progress(&text)["deltas"], "1");
}

#[test]
fn a_nested_transport_cause_survives_in_full() {
    #[derive(Debug)]
    struct Level(&'static str, Option<Box<Level>>);
    impl std::fmt::Display for Level {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.0) }
    }
    impl std::error::Error for Level {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> { self.1.as_deref().map(|inner| inner as &(dyn std::error::Error + 'static)) }
    }
    impl Clone for Level {
        fn clone(&self) -> Self { Level(self.0, self.1.as_deref().map(|inner| Box::new(inner.clone()))) }
    }
    /// A reader whose every read fails with the same cause chain.
    #[derive(Clone)]
    struct AlwaysFails(io::ErrorKind, Option<Box<Level>>);
    impl Read for AlwaysFails {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(self.0, self.1.as_deref().expect("a cause is required").clone()))
        }
    }
    let text = format!("{:#}", read_chat_stream(AlwaysFails(io::ErrorKind::TimedOut, Some(Box::new(Level("request or response body error", Some(Box::new(Level("operation timed out", None))))))), &mut |_| {})
        .err().expect("a timed-out stream must fail"));
    assert!(text.starts_with("model SSE read failed: request or response body error: operation timed out（stream progress: bytes=0 deltas=0 "), "{text}");
}

#[test]
fn the_progress_note_survives_the_bounded_failure_envelope() {
    use agentranch::core::child_failure::{classify, stage, MAX_DETAIL_BYTES};
    const RAW: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"<html></html>\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}\n\n";
    let error = read_chat_stream(FailsAfter { raw: RAW, message: "operation timed out", stall: None }, &mut |_| {})
        .err().expect("a timed-out stream must fail");
    // The owner child re-wraps the decoder's text into one message.
    let typed = stage("model_stream", Err::<(), _>(anyhow::anyhow!("{error:#}"))).unwrap_err();
    let (code, detail) = classify(&typed);
    assert_eq!(code, "model_stream");
    assert!(detail.ends_with("stop_seen=false）"), "the 512-byte envelope must keep the whole note: {detail}");
    assert!(detail.len() <= MAX_DETAIL_BYTES);
}
