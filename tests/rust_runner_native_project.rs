//! Runner native-claim contract for project-work-v1: the Linux worker's
//! runner.sqlite must accept and claim a signed project-work start the same
//! way it does sum-v1, keeping the artifact and session binding.
use agentranch::{
    config::NodeSpec,
    core::{protocol::{Envelope, PROTOCOL}, project_work::{ConfirmedDocument, ProjectStage, ProjectWork, WorkTask}, runner::Runner},
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};

fn node() -> NodeSpec {
    NodeSpec {
        id: "B".into(),
        address: "native-B/runner".into(),
        key_hex: "07".repeat(32),
        slots: 1,
        admitted: true,
        healthy: false,
        draining: false,
        templates: vec!["sum-v1".into(), "project-work-v1".into()],
    }
}

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() }

fn work() -> ProjectWork {
    let text = "# 设计\n稳定选择器 #app .card\n".to_owned();
    ProjectWork {
        schema: "project-work/1".into(), project_id: "doc-project".into(), action_id: "a1".into(),
        stage: ProjectStage::Develop,
        document: ConfirmedDocument { version: 1, sha256: hex::encode(Sha256::digest(text.as_bytes())), text },
        tasks: vec![WorkTask {
            id: "impl-page".into(), title: "实现设计静态页".into(), description: "按设计文档生成静态文件".into(),
            acceptance: "产物包含稳定选择器；总大小 ≤16KB".into(), depends_on: vec![], review: "approved".into(), reason: None,
        }],
        target_task: Some("impl-page".into()), repair_reason: None, repair_round: 0, test_spec: None, artifact: None,
        target_path: None, target_bytes: None, completed_files: vec![],
    }
}

fn signed_start(template: &str, artifact: &str, work: Option<ProjectWork>) -> Envelope {
    let mut payload = json!({"template": template, "session": "session-1", "deadline": now() + 900,
        "worker_id": "B", "worker_artifact_sha256": artifact});
    if let Some(work) = work {
        payload["project_work"] = serde_json::to_value(&work).unwrap();
    }
    let mut message = Envelope {
        schema: PROTOCOL.into(), message_id: uuid::Uuid::new_v4().to_string(),
        deployment: "runner-native-project".into(), from: "A".into(), to: "B".into(),
        run_id: format!("run-{}", uuid::Uuid::new_v4()), attempt: 1, epoch: "epoch-1".into(),
        kind: "start".into(), sent_at: now(), expires_at: now() + 300, payload, mac: String::new(),
    };
    message.sign(&[0x07; 32]).unwrap();
    message
}

/// Drive one scripted project child through claim → launch → terminal
/// admission. `stdout` is what the child wrote and `files` are the managed
/// workspace files the run should have produced.
fn drive_terminal(stdout: Vec<u8>, raw_status: u32, files: &[(&str, &str)]) -> anyhow::Result<Envelope> {
    use agentranch::core::owner_producer::{
        CleanupFacts, LaunchFacts, OwnedProcessPort, OwnerLaunchPlan, StreamReadOutcome,
        TerminalFacts, finish_owner_evidence,
    };
    use agentranch::core::protocol::canonical;

    struct ScriptedChildPort {
        stdout: Vec<u8>,
        raw_status: u32,
    }
    impl OwnedProcessPort for ScriptedChildPort {
        fn owner_identity(&self) -> anyhow::Result<agentranch::core::worker_owner::OwnerProcessIdentity> {
            Ok(agentranch::core::worker_owner::OwnerProcessIdentity { pid: 100, start_ticks: 1000 })
        }
        fn launch(&mut self, _: &OwnerLaunchPlan) -> anyhow::Result<LaunchFacts> {
            Ok(LaunchFacts { child_pid: 200, child_start_ticks: 2000, pgid: 200 })
        }
        fn wait_terminal(&mut self) -> anyhow::Result<TerminalFacts> {
            let total = self.stdout.len();
            Ok(TerminalFacts {
                wait_completed: true,
                wait_method: "child_wait".into(),
                raw_wait_status: self.raw_status as i32,
                stdout: StreamReadOutcome { prefix: self.stdout.clone(), total_read_bytes: total as u64, eof: true, error: None },
                stderr: StreamReadOutcome { prefix: Vec::new(), total_read_bytes: 0, eof: true, error: None },
                cleanup: CleanupFacts {
                    proc_scan_complete: true, process_group_scan_complete: true, cgroup_scan_complete: true,
                    process_group_members: 0, cgroup_members: 0, error: None,
                },
            })
        }
    }

    let root = tempfile::tempdir().unwrap();
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", node()).unwrap();
    let artifact = "ab".repeat(32);
    let start = signed_start("project-work-v1", &artifact, Some(work()));
    runner.accept(&start, now()).unwrap();
    let identity = runner.claim_native(&start, now()).unwrap().expect("claimable");
    let plan = OwnerLaunchPlan {
        execution: identity.clone(),
        node_id: "B".into(),
        instance_id: "123e4567-e89b-42d3-a456-426614174000".into(),
        boot_id: "123e4567-e89b-12d3-a456-426614174001".into(),
        request_bytes: canonical(&start.payload).unwrap(),
    };
    let mut port = ScriptedChildPort { stdout, raw_status };
    let owner = port.owner_identity().unwrap();
    let facts = port.launch(&plan).unwrap();
    let binding = agentranch::core::owner_producer::complete_binding(&plan, &owner, &facts).unwrap();
    runner.native_launch(&binding, now()).unwrap();
    let production = finish_owner_evidence(&mut port, &plan, &owner, &facts).unwrap();

    let workspace = root.path().join("files-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    for (path, content) in files {
        let target = workspace.join(path);
        if let Some(parent) = target.parent() { std::fs::create_dir_all(parent).unwrap(); }
        std::fs::write(target, content).unwrap();
    }
    runner.native_terminal_for(&production, Some(&workspace), now())?;
    let terminal = runner.pending_outbox(4)?.pop().unwrap();
    terminal.verify(&[7; 32], "runner-native-project", "A", now())?;
    Ok(terminal)
}

#[test]
fn proven_model_failure_emits_a_signed_negative_terminal_not_an_unknown_hint() {
    // aw-cli exits 2 for a typed child error. Neither an arbitrary exit nor
    // a plausible line on stderr is sufficient.
    let terminal = drive_terminal(failure_envelope(), 2 << 8, &[]).unwrap();
    assert_eq!(terminal.payload["phase"], "terminal");
    assert_eq!(terminal.payload["verification"]["passed"], false);
    assert_eq!(terminal.payload["report"]["code"], "model_stream");
    assert!(terminal.payload["exit_proof"]["owner_evidence"].is_object());
    assert!(terminal.payload["report"].get("artifact").is_none());
    assert!(drive_terminal(failure_envelope(), 9, &[]).is_err());
    assert!(drive_terminal(b"model timeout".to_vec(), 2 << 8, &[]).is_err());
}

fn failure_envelope() -> Vec<u8> {
    json!({
        "schema": "native-project-failure/1",
        "template": "project-work-v1",
        "code": "model_stream",
        "detail": "model SSE did not finish normally",
    }).to_string().into_bytes()
}

/// A child that prints the typed failure envelope must surface its code and
/// detail as the run's UNKNOWN reason instead of "owner stdout is not a JSON
/// report" (run 02 d6f25077: the manager could not tell a truncated model
/// stream from an artifact-parse failure). The envelope is parsed before the
/// exit-code gate because a failed child always exits non-zero by design.
fn failed_child_message(raw_status: u32) -> String {
    format!("{:#}", drive_terminal(failure_envelope(), raw_status, &[]).unwrap_err())
}

#[test]
fn terminal_failure_envelope_becomes_typed_reason() {
    // Exit 1 is the normal failed-child case. Exit 0 is included because the
    // envelope is parsed before the exit-code gate: only the early check can
    // catch an envelope on an otherwise "successful" exit, so this case pins
    // the ordering rather than the happy-path gate.
    for raw_status in [256_u32, 0] {
        let message = failed_child_message(raw_status);
        assert!(message.contains("code=model_stream"), "failure code must be typed (raw_status={raw_status}), got: {message}");
        assert!(message.contains("detail=model SSE did not finish normally"), "detail must ride along (raw_status={raw_status}), got: {message}");
        assert!(!message.contains("is not a JSON report"), "typed failures must not fall back to the generic reason (raw_status={raw_status}): {message}");
    }
}

/// The early envelope gate must never swallow a legitimate report: the
/// success path still verifies the manifest against disk and yields Ok.
#[test]
fn valid_project_report_is_not_treated_as_a_failure() {
    use agentranch::core::owner_project::{evidence_digest, project_report};
    let files = [
        ("index.html", "<html id=\"app\"><div class=\"card\"></div></html>"),
        ("css/style.css", "body{margin:0}"),
    ];
    let manifest: Vec<serde_json::Value> = files.iter().map(|(path, content)| {
        json!({"path": path, "size": content.len(), "sha256": evidence_digest(content.as_bytes())})
    }).collect();
    let report = project_report(
        "session-1",
        &work(),
        &json!({"model":"stub","request_sha256":"00".repeat(32),"response_sha256":"11".repeat(32),"elapsed_ms":1,"status":200}),
        &manifest,
    ).unwrap();
    let stdout = serde_json::to_vec(&report).unwrap();
    assert!(stdout.len() < 4096, "the success report must fit the retained stdout prefix");
    drive_terminal(stdout, 0, &files).expect("a valid report must be admitted");
    // And the same report with a non-zero exit is not admitted.
    let failure = drive_terminal(serde_json::to_vec(&report).unwrap(), 256, &files).unwrap_err();
    assert!(format!("{failure:#}").contains("exit is not successful"), "{failure:#}");
}

#[test]
fn runner_accepts_and_claims_signed_project_work_start() {
    let root = tempfile::tempdir().unwrap();
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", node()).unwrap();
    let artifact = "ab".repeat(32);
    let start = signed_start("project-work-v1", &artifact, Some(work()));
    runner.accept(&start, now()).unwrap();
    let identity = runner.claim_native(&start, now()).unwrap().expect("project start must be claimable");
    assert_eq!(identity.session.as_deref(), Some("session-1"));
    assert_eq!(identity.artifact_sha256.as_deref(), Some(artifact.as_ref()));
    // The controller reconstructs the run identity from the start payload
    // (from_detail) with source_sha256 = project_work.document.sha256; the
    // worker's claimed identity must carry the same field or the owner
    // launch binding is rejected ("owner launch execution mismatch" —
    // linux221 run b2029560). Six fields, all equal.
    assert_eq!(identity.source_sha256.as_deref(), Some(work().document.sha256.as_ref()),
        "claimed identity must bind the confirmed document digest");
}

#[test]
fn runner_claimed_identity_matches_controller_from_detail_reconstruction() {
    // Field-by-field equivalence with ExecutionIdentity::from_detail over the
    // same start payload — the exact check store.rs admission performs.
    let root = tempfile::tempdir().unwrap();
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", node()).unwrap();
    let artifact = "ab".repeat(32);
    let start = signed_start("project-work-v1", &artifact, Some(work()));
    runner.accept(&start, now()).unwrap();
    let identity = runner.claim_native(&start, now()).unwrap().unwrap();
    // Mirror the controller's real run detail shape: the start payload's
    // project_work rides in detail.project_work and the assigned worker
    // artifact sha in detail.worker_artifact_sha256 (verified against the
    // linux221-25f12a654904 controller DB for run b2029560).
    let detail = json!({
        "project_work": serde_json::to_value(work()).unwrap(),
        "worker_artifact_sha256": artifact,
    });
    let rebuilt = agentranch::core::protocol::ExecutionIdentity::from_detail(
        "runner-native-project", &start.run_id, start.attempt, &start.epoch,
        Some("session-1"), &detail,
    ).unwrap();
    assert_eq!(identity, rebuilt);
}

#[test]
fn runner_claims_sum_start_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", node()).unwrap();
    let artifact = "cd".repeat(32);
    let start = signed_start("sum-v1", &artifact, None);
    runner.accept(&start, now()).unwrap();
    let identity = runner.claim_native(&start, now()).unwrap().expect("sum start still claimable");
    assert_eq!(identity.session.as_deref(), Some("session-1"));
}

#[test]
fn runner_rejects_project_work_on_sum_only_node() {
    let root = tempfile::tempdir().unwrap();
    let mut sum_node = node();
    sum_node.templates = vec!["sum-v1".into()];
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", sum_node).unwrap();
    let start = signed_start("project-work-v1", &"ab".repeat(32), Some(work()));
    let accepted = runner.accept(&start, now());
    assert!(accepted.is_err(), "template not offered by node must fail: {accepted:?}");
}

#[test]
fn runner_rejects_project_start_without_document_payload() {
    let root = tempfile::tempdir().unwrap();
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", node()).unwrap();
    let start = signed_start("project-work-v1", &"ab".repeat(32), None);
    let accepted = runner.accept(&start, now());
    assert!(accepted.is_err(), "project template without project_work payload must fail: {accepted:?}");
}

#[test]
fn terminal_parse_failure_surfaces_child_stderr_prefix() {
    // linux221 run 1152214d: the owner-child died before printing its JSON
    // report (TLS NotValidForName) and the only diagnostic — the child's
    // stderr — was discarded on the parse-failure path, forcing remote
    // forensics. The parse error must carry the retained stderr prefix so
    // native_unknown persists the real cause.
    use agentranch::core::owner_producer::{
        CleanupFacts, LaunchFacts, OwnedProcessPort, OwnerLaunchPlan, StreamReadOutcome,
        TerminalFacts, finish_owner_evidence,
    };
    use agentranch::core::protocol::canonical;

    struct DeadChildPort;
    impl OwnedProcessPort for DeadChildPort {
        fn owner_identity(&self) -> anyhow::Result<agentranch::core::worker_owner::OwnerProcessIdentity> {
            Ok(agentranch::core::worker_owner::OwnerProcessIdentity { pid: 100, start_ticks: 1000 })
        }
        fn launch(&mut self, _: &OwnerLaunchPlan) -> anyhow::Result<LaunchFacts> {
            Ok(LaunchFacts { child_pid: 200, child_start_ticks: 2000, pgid: 200 })
        }
        fn wait_terminal(&mut self) -> anyhow::Result<TerminalFacts> {
            Ok(TerminalFacts {
                wait_completed: true,
                wait_method: "child_wait".into(),
                raw_wait_status: 512, // exit code 2, the observed shape
                stdout: StreamReadOutcome { prefix: vec![], total_read_bytes: 0, eof: true, error: None },
                stderr: StreamReadOutcome {
                    prefix: b"Error: model HTTP request failed: invalid certificate: NotValidForName\n".to_vec(),
                    total_read_bytes: 71, eof: true, error: None,
                },
                cleanup: CleanupFacts {
                    proc_scan_complete: true, process_group_scan_complete: true, cgroup_scan_complete: true,
                    process_group_members: 0, cgroup_members: 0, error: None,
                },
            })
        }
    }

    let root = tempfile::tempdir().unwrap();
    let mut runner = Runner::open(&root.path().join("runner.sqlite"), "runner-native-project", node()).unwrap();
    let artifact = "ab".repeat(32);
    let start = signed_start("project-work-v1", &artifact, Some(work()));
    runner.accept(&start, now()).unwrap();
    let identity = runner.claim_native(&start, now()).unwrap().expect("claimable");
    let plan = OwnerLaunchPlan {
        execution: identity.clone(),
        node_id: "B".into(),
        instance_id: "123e4567-e89b-42d3-a456-426614174000".into(),
        boot_id: "123e4567-e89b-12d3-a456-426614174001".into(),
        request_bytes: canonical(&start.payload).unwrap(),
    };
    let mut port = DeadChildPort;
    let owner = port.owner_identity().unwrap();
    let facts = port.launch(&plan).unwrap();
    let binding = agentranch::core::owner_producer::complete_binding(&plan, &owner, &facts).unwrap();
    runner.native_launch(&binding, now()).unwrap();
    let production = finish_owner_evidence(&mut port, &plan, &owner, &facts).unwrap();

    let workspace = root.path().join("files-workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let failure = runner.native_terminal_for(&production, Some(&workspace), now()).unwrap_err();
    let message = format!("{failure:#}");
    assert!(
        message.contains("NotValidForName"),
        "the child stderr prefix must ride the parse failure so native_unknown persists the real cause, got: {message}"
    );
}
