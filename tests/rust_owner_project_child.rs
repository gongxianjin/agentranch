//! project-work-v1 owner-child contract. These tests never execute Linux,
//! SSH, or a real model: they pin the child-side template routing, the
//! work.json binding, and the model-response file manifest validation that
//! turns untrusted model output into managed static files.
use agentranch::core::project_work::{ConfirmedDocument, ProjectStage, ProjectWork, WorkTask};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::process::Command;

fn work() -> ProjectWork {
    let text = "# 成都遛娃静态页\n## §5 稳定选择器\n#venue-list .venue-card\n".to_owned();
    ProjectWork {
        schema: "project-work/1".into(), project_id: "doc-project".into(), action_id: "a1".into(),
        stage: ProjectStage::Develop,
        document: ConfirmedDocument { version: 1, sha256: hex::encode(Sha256::digest(text.as_bytes())), text },
        tasks: vec![WorkTask {
            id: "impl-page".into(), title: "实现设计静态页".into(),
            description: "按设计文档生成静态文件".into(),
            acceptance: "产物包含稳定选择器；总大小 ≤16KB".into(),
            depends_on: vec![], review: "approved".into(), reason: None,
        }],
        target_task: Some("impl-page".into()), repair_reason: None, repair_round: 0,
        test_spec: None, artifact: None,
        target_path: None, target_bytes: None, completed_files: vec![],
    }
}

/// The child must reject an unknown template argv before reading any gate or
/// stdin: only sum-v1 and project-work-v1 are fixed entry points.
#[test]
fn owner_child_rejects_unknown_template_argv() {
    for argv in [["owner-child", "poem-v1", "session-1"].as_slice(), ["owner-child", "project-work-v1"].as_slice()] {
        let output = Command::new(env!("CARGO_BIN_EXE_aw-cli"))
            .args(argv).output().unwrap();
        assert!(!output.status.success(), "argv {argv:?} must be rejected");
    }
}

/// The project child requires the work.json binding (session + project_work)
/// from its managed work directory after the owner gate; a missing or
/// mismatched binding fails closed before any model interaction.
/// Platform-independent CLI boundary test, runs on the host too.
#[test]
fn owner_child_project_mode_requires_work_binding() {
    use std::io::Write;
    use std::process::Stdio;
    let root = tempfile::tempdir().unwrap();
    // Absolute directory without work.json: fails closed on the missing
    // binding, never on the directory path shape.
    let empty_dir = root.path().to_string_lossy().into_owned();
    let mut child = Command::new(env!("CARGO_BIN_EXE_aw-cli"))
        .args(["owner-child", "project-work-v1", empty_dir.as_str()])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"G").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "work binding is required");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("work.json") || error.contains("work binding")
        || error.contains("binding requires the Linux worker environment"), "{error}");
}

/// The owner launcher (`owner_exec` argv contract) sends the project template
/// as [owner-child, project-work-v1, ABSOLUTE_WORK_DIR] where the directory
/// holds work.json; only sum-v1 carries a session string in that slot. The
/// child must accept the directory form past its argv validation and fail on
/// the *missing work.json binding* instead — an absolute directory path must
/// never be rejected as an "invalid owner session". Regression for the
/// linux221 run a8fc6059 which died with empty stdout ("invalid owner
/// session") before ever reading work.json.
#[test]
fn owner_child_project_mode_accepts_absolute_work_directory() {
    use std::io::Write;
    use std::process::Stdio;
    let root = tempfile::tempdir().unwrap();
    // Deliberately a real absolute directory (with path separators) that does
    // NOT contain work.json: the child must get past argv/session validation
    // and fail on the missing binding, not on the path shape.
    let empty_dir = root.path().join("nested").join("work");
    std::fs::create_dir_all(&empty_dir).unwrap();
    let dir_arg = empty_dir.to_string_lossy().into_owned();
    let mut child = Command::new(env!("CARGO_BIN_EXE_aw-cli"))
        .args(["owner-child", "project-work-v1", dir_arg.as_str()])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"G").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "missing work.json must fail closed");
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!error.to_string().contains("invalid owner session"),
        "absolute directory must pass argv validation: {error}");
    // On non-Linux hosts the refusal is the platform guard; on Linux it is the
    // missing work.json binding. Both mention the binding/environment, never
    // the session validator.
    assert!(error.contains("work.json") || error.contains("work binding")
        || error.contains("binding requires the Linux worker environment"), "{error}");
}

/// A child that dies before printing its report must still say why, on
/// stdout, in a typed envelope. Run 02 (d6f25077) ended UNKNOWN with
/// "owner stdout is not a JSON report … EOF at column 0": the child's real
/// error sat past the retained 4096-byte stderr prefix and was lost. This
/// test pins the envelope shape on the host too (non-Linux refusal is still
/// a classified failure, not an empty stdout).
#[test]
fn owner_child_failure_prints_typed_envelope_on_stdout() {
    use std::io::Write;
    use std::process::Stdio;
    let root = tempfile::tempdir().unwrap();
    let work_dir = root.path().join("work");
    std::fs::create_dir_all(&work_dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_aw-cli"))
        .args(["owner-child", "project-work-v1", work_dir.to_str().unwrap()])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"G").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success(), "a failed child must exit non-zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let envelope: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("stdout must carry the failure envelope, got {stdout:?}: {error}"));
    assert_eq!(envelope["schema"], "native-project-failure/1");
    assert_eq!(envelope["template"], "project-work-v1");
    let code = envelope["code"].as_str().expect("code is a string");
    assert!(["environment", "binding"].contains(&code), "unexpected failure code {code}");
    let detail = envelope["detail"].as_str().expect("detail is a string");
    assert!(!detail.is_empty() && detail.len() <= 512, "detail must be bounded: {detail:?}");
    assert!(!stdout.to_lowercase().contains("bearer"), "no credential in the envelope: {stdout}");
}

/// The envelope carries only classified, bounded detail: an accidental secret
/// in an error message is redacted before it can reach the manager's
/// persisted UNKNOWN reason.
#[test]
fn child_failure_detail_is_redacted_and_bounded() {
    use agentranch::core::child_failure::{bound, redact};
    let secret = "sk-live-0123456789abcdef";
    assert_eq!(redact(secret, &format!("call failed for {secret} (401)")), "call failed for [redacted] (401)");
    // A short value is scrubbed as a whole token but never inside a word.
    assert_eq!(redact("ab", "value=ab;"), "value=[redacted];");
    assert_eq!(redact("ab", "crab"), "crab", "short values never rewrite ordinary words");
    assert_eq!(redact("", "untouched"), "untouched");
    let long = "x".repeat(4096);
    assert_eq!(bound(&long).len(), 512);
    // Truncation must not split a multi-byte character.
    let cjk = "失".repeat(600);
    let bounded = bound(&cjk);
    assert!(bounded.len() <= 512 && bounded.chars().all(|ch| ch == '失'));
}

/// The typed failure must keep the whole cause chain and scrub the token from
/// it. `to_string()` would keep only the outermost context — exactly the
/// observability gap run 02 exposed — so `stage` formats with `{:#}`; and a
/// transport error that echoes the Authorization header must never carry the
/// live token into the persisted UNKNOWN reason.
#[test]
fn stage_keeps_cause_chain_and_redacts_secret() {
    use agentranch::core::child_failure::{classify, stage, stage_secret};
    let secret = "sk-live-0123456789abcdef";

    let root_cause = std::io::Error::new(std::io::ErrorKind::TimedOut, "connect timed out");
    let error = anyhow::Error::new(root_cause).context("model call");
    let staged = stage("model_http", Err::<(), _>(error)).unwrap_err();
    let (code, detail) = classify(&staged);
    assert_eq!(code, "model_http");
    assert!(detail.contains("model call"), "outer context kept: {detail}");
    assert!(detail.contains("connect timed out"), "root cause kept: {detail}");

    // A later `.context()` layer must not hide the classification.
    let layered = staged.context("owner child failed");
    assert_eq!(classify(&layered).0, "model_http");

    let leaky = anyhow::anyhow!("request Authorization: Bearer {secret} rejected");
    let scrubbed = stage_secret("model_http", Err::<(), _>(leaky), secret).unwrap_err();
    let (code, detail) = classify(&scrubbed);
    assert_eq!(code, "model_http");
    assert!(!detail.contains(secret), "token must be redacted: {detail}");
    assert!(detail.contains("[redacted]"), "redaction is visible: {detail}");

    // stage_secret keeps the cause chain too, and a later context layer does
    // not hide either the cause or the classification.
    let chained = anyhow::Error::new(std::io::Error::other("stream reset")).context("model stream");
    let scrubbed = stage_secret("model_stream", Err::<(), _>(chained), secret).unwrap_err();
    let layered = scrubbed.context("owner child failed");
    let (code, detail) = classify(&layered);
    assert_eq!(code, "model_stream");
    assert!(detail.contains("model stream") && detail.contains("stream reset"), "{detail}");
}

/// The manager-side contract: a missing `detail` still classifies by code,
/// unknown codes collapse to `internal`, details stay bounded, and panic
/// payloads become `internal` rather than an empty stdout.
#[test]
fn envelope_contract_tolerates_missing_detail_and_classifies_panics() {
    use agentranch::core::child_failure::{FAILURE_SCHEMA, envelope, panic_detail, parse_envelope};
    let value = json!({"schema": FAILURE_SCHEMA, "template": "project-work-v1", "code": "io"});
    assert_eq!(parse_envelope(&value), Some(("io", "")));
    assert_eq!(parse_envelope(&json!({"schema": "native-project/1"})), None, "a success report is never an envelope");
    let value = envelope("surprise", &"x".repeat(4096), "project-work-v1");
    assert_eq!(value["code"], "internal", "unknown codes collapse to internal");
    assert_eq!(value["detail"].as_str().unwrap().len(), 512);
    let text: Box<dyn std::any::Any + Send> = Box::new("boom");
    assert_eq!(panic_detail(&*text), "boom");
    let owned: Box<dyn std::any::Any + Send> = Box::new(String::from("owned boom"));
    assert_eq!(panic_detail(&*owned), "owned boom");
    let opaque: Box<dyn std::any::Any + Send> = Box::new(42_u8);
    assert_eq!(panic_detail(&*opaque), "panic");
}

/// File-manifest validation is pure logic shared by the child: model output
/// is untrusted input and every file entry must pass the managed-path rules
/// and size budget before anything is written.
#[test]
fn model_response_files_manifest_is_validated() {
    use agentranch::core::owner_project::ModelFiles;
    let index_html = b"<html><body id=\"top\"></body></html>";
    let valid = json!({"files": [
        {"path": "index.html", "content": String::from_utf8_lossy(index_html)},
        {"path": "css/style.css", "content": "body{margin:0}"},
        {"path": "js/data.js", "content": "window.DATA=[];"},
        {"path": "js/app.js", "content": "console.log(1);"}
    ]});
    let files = ModelFiles::parse(&valid.to_string(), 16384).unwrap();
    assert_eq!(files.files.len(), 4);
    assert_eq!(files.files[0].path, "index.html");

    // escape attempts
    for bad in [
        json!({"files":[{"path":"../escape.js","content":"x"}]}),
        json!({"files":[{"path":"/abs.js","content":"x"}]}),
        json!({"files":[{"path":"a/../../escape.js","content":"x"}]}),
        json!({"files":[{"path":"C:\\\\win.js","content":"x"}]}),
        json!({"files":[{"path":"","content":"x"}]}),
        json!({"files":[{"path":"index.html","content":"x"},{"path":"INDEX.HTML","content":"y"}]}),
        json!({"files":[]}),
        json!({"files":[{"path":"ok.js","content":"x"}],"extra":"smuggled"}),
        json!({}),
    ] {
        assert!(ModelFiles::parse(&bad.to_string(), 16384).is_err(), "must reject: {bad}");
    }

    // size budget: total across files
    let big = json!({"files":[{"path":"a.js","content":"x".repeat(9000)},{"path":"b.js","content":"y".repeat(9000)}]});
    assert!(ModelFiles::parse(&big.to_string(), 16384).is_err(), "total budget enforced");

    // non-UTF8 content rejected via JSON type error (content must be a string)
    let not_string = json!({"files":[{"path":"a.js","content":123}]});
    assert!(ModelFiles::parse(&not_string.to_string(), 16384).is_err());
}

/// The terminal report the project child prints must bind the run identity
/// and carry the model-call evidence without ever containing the token.
#[test]
fn project_report_shape_has_model_evidence_and_no_token() {
    use agentranch::core::owner_project::project_report;
    use agentranch::core::owner_project::evidence_digest;
    let report = project_report(
        "session-1",
        &work(),
        &json!({"model":"gpt-6.1-sol","request_sha256":"00".repeat(32),"response_sha256":"11".repeat(32),"elapsed_ms":1234,"status":200}),
        &[json!({"path":"index.html","size":13,"sha256":evidence_digest(b"<html></html>")})],
    ).unwrap();
    assert_eq!(report["schema"], "native-project/1");
    assert_eq!(report["session"], "session-1");
    assert_eq!(report["project_id"], "doc-project");
    assert_eq!(report["document_sha256"], work().document.sha256);
    assert_eq!(report["files"][0]["path"], "index.html");
    assert!(report["model"]["model"].as_str().unwrap().contains("gpt"));
    let text = report.to_string();
    assert!(!text.contains("Bearer"), "no credential in report");
    assert!(!text.to_lowercase().contains("token"), "no token in report: {text}");
}

/// fixed_child routes the project template instead of computing the sum.
/// Covered by the CLI boundary test above (owner_child_project_mode_requires_
/// work_binding): the child accepts the argv, consumes the gate, then fails
/// closed demanding the Linux worker environment with a work.json binding.

/// The prompt sent to the model is exactly ProjectWork::prompt() plus the
/// strict output contract; the document text rides inside as data.
#[test]
fn project_prompt_binds_document_and_output_contract() {
    let prompt = agentranch::core::owner_project::model_prompt(&work()).unwrap();
    assert!(prompt.contains("PROJECT_WORK_JSON"));
    assert!(prompt.contains(&work().document.sha256));
    assert!(prompt.contains("files"));
    assert!(!prompt.contains("expected file set: index.html"));
    assert!(prompt.contains("only target_task"));
    assert!(!prompt.to_lowercase().contains("bearer"), "no credential in prompt");
    let serialized = serde_json::to_string(&work()).unwrap();
    assert!(prompt.contains(&serialized), "full work JSON travels as data");
}

/// Model output often arrives wrapped in markdown fences despite the
/// contract; stripping exactly one outer fence is allowed, anything else
/// (multiple fences, mixed content) must fail closed.
#[test]
fn model_output_fence_stripping_is_bounded() {
    use agentranch::core::owner_project::strip_outer_fence;
    let inner = r#"{"files":[{"path":"index.html","content":"x"}]}"#;
    assert_eq!(strip_outer_fence(inner).unwrap(), inner);
    assert_eq!(strip_outer_fence(&format!("```json\n{inner}\n```")).unwrap(), inner);
    assert_eq!(strip_outer_fence(&format!("```\n{inner}\n```")).unwrap(), inner);
    assert!(strip_outer_fence(&format!("```json\n{inner}\n```text\nmore")).is_err());
    assert!(strip_outer_fence("before ```json\n{}\n```").is_err(), "{:?}", "leading text");
    assert!(strip_outer_fence(&format!("{inner}\n```")).is_err());
}

/// The runner packages the actual managed files from the run workspace and
/// cross-checks them against the child's stdout manifest: sizes, hashes and
/// the exact path set must agree; the child's claims are never trusted.
#[test]
fn workspace_packaging_cross_checks_child_manifest() {
    use agentranch::core::owner_project::package_workspace_files;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path();
    std::fs::write(workspace.join("index.html"), b"<html></html>").unwrap();
    std::fs::create_dir(workspace.join("css")).unwrap();
    std::fs::write(workspace.join("css/style.css"), b"body{}").unwrap();
    let manifest = json!([
        {"path":"index.html","size":13,"sha256":hex::encode(Sha256::digest(b"<html></html>"))},
        {"path":"css/style.css","size":6,"sha256":hex::encode(Sha256::digest(b"body{}"))}
    ]);
    let package = package_workspace_files(&manifest, workspace, &work()).unwrap();
    assert_eq!(package["schema"], "project-artifact-package/1");
    assert_eq!(package["document_sha256"], work().document.sha256);
    assert_eq!(package["files"].as_array().unwrap().len(), 2);
    // files are sorted by path: css/style.css before index.html
    assert_eq!(package["files"][0]["path"], "css/style.css");
    assert_eq!(package["files"][0]["content_hex"], hex::encode("body{}".as_bytes()));
    assert_eq!(package["files"][1]["path"], "index.html");
    assert_eq!(package["files"][1]["content_hex"], hex::encode("<html></html>".as_bytes()));

    // tampered manifest: wrong hash
    let mut bad = manifest.clone();
    bad[0]["sha256"] = json!("00".repeat(32));
    assert!(package_workspace_files(&bad, workspace, &work()).is_err());

    // missing file on disk
    let mut missing = manifest.clone();
    missing[0]["path"] = json!("gone.html");
    assert!(package_workspace_files(&missing, workspace, &work()).is_err());

    // extra file on disk not in manifest is refused
    std::fs::write(workspace.join("extra.js"), b"y").unwrap();
    assert!(package_workspace_files(&manifest, workspace, &work()).is_err());
}

/// P3 §6.1: a direct step's model answer must be exactly one file at the
/// planned target path and within the step's byte budget.
#[test]
fn single_file_target_contract_rejects_extra_wrong_or_oversized_files() {
    use agentranch::core::owner_project::{ensure_single_target, ModelFiles};
    let one = ModelFiles::parse(r#"{"files":[{"path":"index.html","content":"<html></html>"}]}"#, 32768).unwrap();
    assert!(ensure_single_target(&one, "index.html", 32768).is_ok());
    assert!(ensure_single_target(&one, "other.html", 32768).is_err(), "wrong target path");
    assert!(ensure_single_target(&one, "index.html", 4).is_err(), "step byte budget");
    let two = ModelFiles::parse(
        r#"{"files":[{"path":"index.html","content":"a"},{"path":"js/app.js","content":"b"}]}"#,
        32768,
    ).unwrap();
    assert!(ensure_single_target(&two, "index.html", 32768).is_err(), "exactly one file");
}

/// The prompt names the single target path and budget, and keeps the previous
/// files as untrusted project data rather than host rules.
#[test]
fn single_file_prompt_states_target_path_and_budget() {
    use agentranch::core::owner_project::model_prompt;
    let mut work = work();
    work.target_path = Some("css/style.css".into());
    work.target_bytes = Some(4096);
    work.completed_files = vec![
        agentranch::core::project_work::CompletedFile { path: "index.html".into(), content: "<html></html>".into() },
    ];
    let prompt = model_prompt(&work).unwrap();
    assert!(prompt.contains("write exactly this one file at path \"css/style.css\""), "{prompt}");
    assert!(prompt.contains("the file must not exceed 4096 bytes"), "{prompt}");
    assert!(prompt.contains("completed_files"), "{prompt}");
    assert!(prompt.contains("<html></html>"), "completed file text travels as data");
}

/// The manager materializes the admitted artifact package (content_hex from
/// the signed terminal report) into state_dir/artifacts/<run_id>/ and
/// re-verifies every file hash against the package before writing.
#[test]
fn manager_materializes_admitted_artifact_package() {
    use agentranch::core::owner_project::materialize_artifact_package;
    let root = tempfile::tempdir().unwrap();
    let html = "<html id=\"top\"></html>".as_bytes().to_vec();
    let css = "body{margin:0}".as_bytes().to_vec();
    let package = json!({"schema":"project-artifact-package/1","project_id":"doc-project","action_id":"a1",
        "document_version":1,"document_sha256":work().document.sha256,
        "files":[
            {"path":"css/style.css","size":css.len(),"sha256":hex::encode(Sha256::digest(&css)),"content_hex":hex::encode(&css)},
            {"path":"index.html","size":html.len(),"sha256":hex::encode(Sha256::digest(&html)),"content_hex":hex::encode(&html)}
        ]});
    let target = root.path().join("artifacts").join("run-1");
    let written = materialize_artifact_package(&package, &target).unwrap();
    assert_eq!(written.len(), 2);
    assert_eq!(std::fs::read(target.join("index.html")).unwrap(), html);
    assert_eq!(std::fs::read(target.join("css/style.css")).unwrap(), css);

    // tampered content_hex fails the hash check and writes nothing further
    let mut bad = package.clone();
    bad["files"][1]["content_hex"] = json!(hex::encode(b"tampered".to_vec()));
    let target2 = root.path().join("artifacts").join("run-2");
    assert!(materialize_artifact_package(&bad, &target2).is_err());
    assert!(!target2.exists(), "failed package must not leave partial artifacts");

    // escape attempt inside the package
    let mut escape = package.clone();
    escape["files"][0]["path"] = json!("../../escape.css");
    let target3 = root.path().join("artifacts").join("run-3");
    assert!(materialize_artifact_package(&escape, &target3).is_err());
    assert!(!target3.exists());
}

/// P2 §6.3-B: the delimiter repair is a pure function, tested offline only.
/// A single-file answer whose content carries unescaped quotes and real
/// newlines must be escaped, re-parsed, and reported as repaired.
#[test]
fn delimiter_repair_escapes_raw_single_file_text() {
    use agentranch::core::owner_project::repair_single_file_answer;
    let raw = concat!(
        "{\"files\":[{\"path\":\"index.html\",\"content\":\"<!DOCTYPE html>\n",
        "<body class=\"hero\">Tom & Jerry</body>\n",
        "</html>\"}]}",
    );
    let repair = repair_single_file_answer(raw, "index.html").expect("an unambiguous bad answer is repairable");
    assert!(repair.repaired, "unescaped bytes were rewritten");
    assert_eq!(repair.escapes, 4, "two newlines and two quotes: {}", repair.answer);
    let expected = concat!("<!DOCTYPE html>\n", "<body class=\"hero\">Tom & Jerry</body>\n", "</html>");
    assert_eq!(repair.files.files.len(), 1);
    assert_eq!(repair.files.files[0].path, "index.html");
    assert_eq!(repair.files.files[0].content, expected, "only escaping changed");
    // The repaired answer must itself pass the strict parser.
    use agentranch::core::owner_project::ModelFiles;
    assert_eq!(ModelFiles::parse(&repair.answer, 32768).unwrap().files[0].content, expected);
}

/// Valid input must round-trip unchanged: valid escapes stay as they are and
/// nothing is counted as repaired.
#[test]
fn delimiter_repair_round_trips_a_valid_answer_unchanged() {
    use agentranch::core::owner_project::repair_single_file_answer;
    let content = "const s = \"hi\";\nlet p = \"C:\\\\tmp\";\t\u{e9}";
    // Build the contract's exact key order; serde_json's map iteration would
    // sort `content` before `path` and the single-file head would not match.
    let encoded = serde_json::to_string(content).unwrap();
    let answer = format!("{{\"files\":[{{\"path\":\"app.js\",\"content\":{encoded}}}]}}");
    let repair = repair_single_file_answer(&answer, "app.js").unwrap();
    assert_eq!(repair.answer, answer, "a valid answer is not rewritten");
    assert_eq!(repair.escapes, 0);
    assert!(!repair.repaired);
    assert_eq!(repair.files.files[0].content, content);
}

/// Every ambiguous shape must be rejected rather than guessed at.
#[test]
fn delimiter_repair_rejects_ambiguous_answers() {
    use agentranch::core::owner_project::repair_single_file_answer;
    let head = "{\"files\":[{\"path\":\"index.html\",\"content\":\"";
    let cases: [(&str, String); 6] = [
        ("start marker missing", "{\"files\": [{\"path\":\"index.html\",\"content\":\"x\"}]}".to_owned()),
        ("path does not match target_path", "{\"files\":[{\"path\":\"other.html\",\"content\":\"x\"}]}".to_owned()),
        ("truncated answer", format!("{head}abc")),
        ("end marker missing", format!("{head}abc\"}}]")),
        ("extra text after the answer", format!("{head}abc\"}}]}} trailing")),
        ("second file object inside", "{\"files\":[{\"path\":\"index.html\",\"content\":\"a\"},{\"path\":\"other.html\",\"content\":\"b\"}]}".to_owned()),
    ];
    for (name, raw) in cases {
        assert!(repair_single_file_answer(&raw, "index.html").is_err(), "must reject: {name}");
    }
}

/// The model evidence promoted observation fields from P4 to P2, and old
/// admitted evidence (without them) must still deserialize.
#[test]
fn model_evidence_carries_observation_fields_and_reads_old_records() {
    use agentranch::core::owner_project::ModelEvidence;
    let full = ModelEvidence {
        model: "gpt-6.1-sol".into(),
        request_sha256: "0".repeat(64),
        response_sha256: "1".repeat(64),
        elapsed_ms: 1234,
        status: 200,
        first_reasoning_ms: Some(10),
        first_content_ms: Some(20),
        reasoning_bytes: 30,
        content_bytes: 40,
        deltas: 5,
        completion_tokens: Some(42),
        finish_reason: Some("stop".into()),
    };
    let value = serde_json::to_value(&full).unwrap();
    assert_eq!(value["first_reasoning_ms"], 10);
    assert_eq!(value["first_content_ms"], 20);
    assert_eq!(value["reasoning_bytes"], 30);
    assert_eq!(value["content_bytes"], 40);
    assert_eq!(value["deltas"], 5);
    assert_eq!(value["completion_tokens"], 42);
    assert_eq!(value["finish_reason"], "stop");
    assert!(value["request_sha256"].as_str().is_some() && value["response_sha256"].as_str().is_some());
    // An old record (pre-P2) still reads; absent observations default.
    let old: ModelEvidence = serde_json::from_value(json!({
        "model":"gpt-6.1-sol","request_sha256":"00","response_sha256":"11","elapsed_ms":9,"status":200
    })).unwrap();
    assert_eq!(old.content_bytes, 0);
    assert!(old.finish_reason.is_none());
    let value = serde_json::to_value(&old).unwrap();
    assert!(value.get("first_content_ms").is_none(), "absent optional fields are omitted");
    assert_eq!(value["content_bytes"], 0);
}

/// P2 §6.3-A: retry classification is a pure function; nothing dispatches it.
#[test]
fn retry_classification_matches_the_design_classes() {
    use agentranch::core::child_failure::{RetryClass, classify_retry, http_status};
    for code in ["model_stream", "artifact", "internal"] {
        assert_eq!(classify_retry(code, "", None), RetryClass::Retryable, "{code}");
    }
    for status in [429, 500, 502, 503] {
        assert_eq!(classify_retry("model_http", &format!("model HTTP status {status}"), None), RetryClass::Retryable, "{status}");
    }
    assert_eq!(
        classify_retry("model_http", "model HTTP request failed: connection reset", None),
        RetryClass::Retryable,
        "a connection failure has no status and is retryable"
    );
    for status in [400, 401, 403, 404, 422] {
        assert_eq!(classify_retry("model_http", &format!("model HTTP status {status}"), None), RetryClass::NotRetryable, "{status}");
    }
    for code in ["binding", "endpoint", "credential", "environment", "report", "io"] {
        assert_eq!(classify_retry(code, "", None), RetryClass::NotRetryable, "{code}");
    }
    assert_eq!(classify_retry("model_length", "finish_reason=length", None), RetryClass::Retryable);
    assert_eq!(
        classify_retry("model_length", "finish_reason=length", Some("model_length")),
        RetryClass::ConsecutiveLength,
        "two consecutive length failures must not be retried"
    );
    assert_eq!(classify_retry("model_length", "", Some("model_stream")), RetryClass::Retryable);
    assert_eq!(http_status("model HTTP status 503"), Some(503));
    assert_eq!(http_status("MODEL HTTP STATUS 401 (x)"), Some(401));
    assert_eq!(http_status("model HTTP request failed"), None);
}

/// The model stream stage must not relabel a classified `model_length`
/// failure as the generic `model_stream`; secret scrubbing still applies.
#[test]
fn a_classified_model_length_failure_survives_the_stream_stage() {
    use agentranch::core::child_failure::{classify, failure, stage_secret, stage_secret_preserving};
    let preserved = stage_secret_preserving(
        "model_stream",
        Err::<(), _>(failure("model_length", "model SSE did not finish normally (finish_reason=length)")),
        "sk-live-0123456789abcdef",
    ).unwrap_err();
    let (code, detail) = classify(&preserved);
    assert_eq!(code, "model_length");
    assert!(detail.contains("finish_reason=length"), "{detail}");
    // The old helper would relabel it; this test pins why P2 adds the new one.
    let relabelled = stage_secret(
        "model_stream",
        Err::<(), _>(failure("model_length", "x")),
        "sk-live-0123456789abcdef",
    ).unwrap_err();
    assert_eq!(classify(&relabelled).0, "model_stream");
    // A secret in the chain is still scrubbed on the preserving path.
    let leaky = anyhow::anyhow!("request with sk-live-0123456789abcdef rejected");
    let preserved = stage_secret_preserving("model_stream", Err::<(), _>(leaky), "sk-live-0123456789abcdef").unwrap_err();
    let (code, detail) = classify(&preserved);
    assert_eq!(code, "model_stream");
    assert!(!detail.contains("sk-live-0123456789abcdef") && detail.contains("[redacted]"), "{detail}");
}
