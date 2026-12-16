//! Failure-code guidance must point at the stage that actually failed, and
//! say only what the reason text supports.
use agentranch::core::service::{StreamFailure, classify_stream_failure, unknown_next_step};

/// The reason of a budget timeout exactly as the Worker wrote it on
/// 2026-12-14 (four runs, all `unknown`).
const BUDGET_CHAIN: &str = "native owner failed: code=model_stream detail=model SSE read failed: request or response body error: request or response body error: operation timed out";
/// The counters the SSE decoder appends to every failure since that day.
fn with_progress(chain: &str, deltas: u64, content_bytes: u64, reasoning_bytes: u64, delta_idle_ms: u64, stop_seen: bool) -> String {
    format!(
        "native owner UNKNOWN: {chain}（stream progress: bytes=48213 deltas={deltas} content_bytes={content_bytes} \
         reasoning_bytes={reasoning_bytes} elapsed_ms=242013 idle_ms=13 delta_idle_ms={delta_idle_ms} \
         stop_seen={stop_seen}）; transport exited exit code: 2: owner-child failure code=model_stream"
    )
}

#[test]
fn first_byte_gate_points_at_the_gateway_acl() {
    let cause = "native owner failed: code=model_http detail=model first byte timeout after 45s（TLS 可能已建立，但模型网关未返回任何 HTTP 响应；检查 Worker→网关的 L7/ACL）";
    let hint = unknown_next_step(cause).expect("first-byte failures must carry a next step");
    assert!(hint.contains("L7/ACL"), "guidance must name the ACL layer: {hint}");
}

// A stream failure is reached only after HTTP 200, so "HTTP 无响应" and the
// ACL were never the right direction for it.
#[test]
fn a_stream_timeout_without_progress_no_longer_blames_the_network_or_acl() {
    let cause = "native owner failed: code=model_stream detail=model SSE read failed: operation timed out";
    assert_eq!(classify_stream_failure(cause), Some(StreamFailure::Unrecorded));
    let hint = unknown_next_step(cause).expect("stream timeouts must carry a next step");
    assert!(hint.contains("HTTP 200"), "a stream failure follows an accepted response: {hint}");
    assert!(hint.contains("没有记录输出进度"), "an old worker's reason cannot be classified further: {hint}");
    for wrong in ["无响应", "ACL", "网络", "连通性", "凭据", "拆小"] {
        assert!(!hint.contains(wrong), "guidance must not claim {wrong:?}: {hint}");
    }
}

#[test]
fn the_budget_timeouts_get_the_next_step_their_counters_support() {
    let cases: [(u64, u64, u64, u64, bool, StreamFailure, &str); 4] = [
        // Nothing was ever delivered.
        (0, 0, 0, 242_013, false, StreamFailure::NoOutput, "没有输出任何内容"),
        // Thinking for the whole budget; the answer never began.
        (37, 0, 48_120, 1_200, false, StreamFailure::ReasoningOnly, "推理"),
        // Still writing when the budget ran out.
        (300, 150_000, 0, 1_200, false, StreamFailure::OverBudget, "拆小设计文档"),
        // Writing, then silent for the last minute of the budget.
        (300, 150_000, 0, 150_000, false, StreamFailure::Stalled, "最后 60 秒以上没有新内容"),
    ];
    for (deltas, content_bytes, reasoning_bytes, delta_idle_ms, stop_seen, expected, words) in cases.iter().map(|case| (case.0, case.1, case.2, case.3, case.4, &case.5, case.6)) {
        let cause = with_progress(BUDGET_CHAIN, deltas, content_bytes, reasoning_bytes, delta_idle_ms, stop_seen);
        assert_eq!(classify_stream_failure(&cause).as_ref(), Some(expected), "{cause}");
        let hint = unknown_next_step(&cause).expect("a stream timeout must carry a next step");
        assert!(hint.contains(words), "{expected:?}: {hint}");
        assert!(hint.contains("HTTP 200"), "{expected:?}: {hint}");
        assert!(!hint.contains("没有记录输出进度"), "{expected:?}: the run did record progress: {hint}");
    }
    // Only the "still writing" case says that a plain retry will time out again.
    let over_budget = unknown_next_step(&with_progress(BUDGET_CHAIN, 300, 150_000, 0, 1_200, false)).unwrap();
    assert!(over_budget.contains("再次超时"), "{over_budget}");
    // The counters show only that no stop frame came before the deadline. That
    // the answer itself was cut short is likely, not something this run recorded.
    assert!(over_budget.contains("多半没写完"), "{over_budget}");
    assert!(!over_budget.contains("正文没写完"), "guidance must not state it as fact: {over_budget}");
    let stalled =unknown_next_step(&with_progress(BUDGET_CHAIN, 300, 150_000, 0, 150_000, false)).unwrap();
    assert!(!stalled.contains("再次超时") && !stalled.contains("拆小"), "{stalled}");
}

#[test]
fn an_idle_gate_failure_is_told_apart_from_the_total_budget() {
    let idle = |deltas: u64| {
        format!("native owner failed: code=model_stream detail=model SSE read failed: model stream idle timeout after 60s（stream progress: bytes=812 deltas={deltas} content_bytes=0 reasoning_bytes=800 elapsed_ms=60210 idle_ms=60003 delta_idle_ms=60003 stop_seen=false）")
    };
    assert_eq!(classify_stream_failure(&idle(0)), Some(StreamFailure::Idle { output_started: false }));
    assert_eq!(classify_stream_failure(&idle(5)), Some(StreamFailure::Idle { output_started: true }));
    let never = unknown_next_step(&idle(0)).unwrap();
    let midway = unknown_next_step(&idle(5)).unwrap();
    assert_ne!(never, midway, "silent from the start and stopped midway are different situations");
    assert!(never.contains("没有送来任何输出") && !never.contains("中途停止"), "{never}");
    assert!(midway.contains("中途停止") && !midway.contains("没有送来任何输出"), "{midway}");
    for hint in [never, midway] {
        assert!(hint.contains("空闲上限") && !hint.contains("超时预算"), "{hint}");
        assert!(hint.contains("放弃任务并释放名额") && hint.contains("重新准备 Worker"), "the next step must be a control the project page has: {hint}");
    }
}

#[test]
fn a_stop_frame_whose_stream_never_closes_is_named() {
    let timed_out = with_progress(BUDGET_CHAIN, 12, 3_000, 0, 240_000, true);
    let closed = "native owner failed: code=model_stream detail=model SSE ended before DONE（stream progress: bytes=9321 deltas=12 content_bytes=3000 reasoning_bytes=0 elapsed_ms=31000 idle_ms=4 delta_idle_ms=18 stop_seen=true）";
    for cause in [&timed_out, closed] {
        assert_eq!(classify_stream_failure(cause), Some(StreamFailure::FinishedWithoutDone), "{cause}");
        let hint = unknown_next_step(cause).unwrap();
        assert!(hint.contains("结束标记"), "{hint}");
        assert!(!hint.contains("拆小设计文档") && !hint.contains("中途停止"), "{hint}");
    }
}

#[test]
fn counters_decide_not_the_shape_of_the_sentence() {
    // The model stopped on its own limit: that is neither a timeout nor a stall.
    let length = "native owner failed: code=model_stream detail=model SSE did not finish normally (finish_reason=length)（stream progress: bytes=900 deltas=40 content_bytes=800 reasoning_bytes=0 elapsed_ms=9000 idle_ms=1 delta_idle_ms=1 stop_seen=false）";
    assert_eq!(classify_stream_failure(length), Some(StreamFailure::Malformed));
    // Closed by the gateway before the answer was complete.
    let closed_early = "native owner failed: code=model_stream detail=model SSE ended before DONE（stream progress: bytes=9321 deltas=12 content_bytes=3000 reasoning_bytes=0 elapsed_ms=31000 idle_ms=4 delta_idle_ms=18 stop_seen=false）";
    assert_eq!(classify_stream_failure(closed_early), Some(StreamFailure::Malformed));
    for cause in [length, closed_early] {
        let hint = unknown_next_step(cause).unwrap();
        assert!(hint.contains("没有正常结束") && hint.contains("HTTP 200"), "{hint}");
        assert!(!hint.contains("超时") && !hint.contains("拆小设计文档") && !hint.contains("没有记录输出进度"), "{hint}");
    }
    // `content_bytes=0` is not `deltas=0`: the keys are read as whole tokens.
    let reasoning = with_progress(BUDGET_CHAIN, 9, 0, 900, 30_000, false);
    assert_eq!(classify_stream_failure(&reasoning), Some(StreamFailure::ReasoningOnly));
}

#[test]
fn unrelated_failures_get_no_invented_guidance() {
    for cause in [
        "native owner failed: code=artifact detail=write failed",
        "native owner failed: code=model_http detail=model HTTP status 401",
    ] {
        assert_eq!(classify_stream_failure(cause), None, "{cause}");
        assert!(unknown_next_step(cause).is_none(), "{cause}");
    }
}
