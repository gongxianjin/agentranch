//! Stage markers share the `AO-LIVE` stderr channel with model text. These
//! tests pin the wire shape and the parser boundary: a stage line must survive
//! round-trip exactly, and a stage line may not exceed the line bound.
use agentranch::core::live_output::{LiveLines, LiveOutput, StageEvent, write_live};

fn stage() -> LiveOutput {
    LiveOutput::Stage(StageEvent {
        stage: "model_first_byte".into(),
        elapsed_ms: 1234,
        detail: "bytes=1".into(),
    })
}

#[test]
fn stage_line_round_trips_through_the_live_parser() {
    let mut wire = Vec::new();
    write_live(&mut wire, &stage()).unwrap();
    let mut events = Vec::new();
    LiveLines::default()
        .push(&wire, &mut |event| events.push(event), &mut |_| {})
        .unwrap();
    assert_eq!(events, vec![stage()]);
}

#[test]
fn stage_line_is_rejected_past_the_line_bound() {
    let mut wire = Vec::new();
    write_live(&mut wire, &stage()).unwrap();
    wire.pop(); // drop the newline so the parser keeps accumulating one line
    wire.extend(std::iter::repeat(b'A').take(64 * 1024 + 1));
    let mut events = Vec::new();
    let error = LiveLines::default()
        .push(&wire, &mut |event| events.push(event), &mut |_| {})
        .unwrap_err();
    assert!(error.to_string().contains("64KiB") || error.to_string().contains("live output"));
}

#[test]
fn heartbeat_stage_is_distinct_from_real_stages() {
    let heartbeat = LiveOutput::Stage(StageEvent {
        stage: "heartbeat".into(),
        elapsed_ms: 3000,
        detail: "model_request_sent".into(),
    });
    let mut wire = Vec::new();
    write_live(&mut wire, &heartbeat).unwrap();
    let mut events = Vec::new();
    LiveLines::default()
        .push(&wire, &mut |event| events.push(event), &mut |_| {})
        .unwrap();
    assert_eq!(events, vec![heartbeat]);
}
