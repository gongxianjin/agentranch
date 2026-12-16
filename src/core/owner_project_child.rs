//! Linux-only project-work-v1 owner-child body. Runs inside the cgroup-owned
//! child: reads the work.json binding from stdin (after the owner gate),
//! calls the pinned model endpoint exactly once with the in-memory bearer
//! token, validates the untrusted response, writes static files into the run
//! workspace, and prints the native-project/1 manifest report.
//!
//! The bearer token arrives via the environment variable AO_MODEL_TOKEN and
//! is never written to disk, stdout, stderr, or any report.
#![cfg(target_os = "linux")]
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;
use super::live_output::{LiveOutput, StageTracker, emit_live};
use super::model_stream::{ChatStream, chat_request_body, read_chat_stream};
use super::owner_project::{ARTIFACT_TOTAL_BUDGET, ModelEvidence, ModelFiles, ensure_single_target, evidence_digest, model_prompt_with_skills, project_report_with_skills, repair_single_file_answer, strip_outer_fence};
use super::project_work::ProjectWork;
use super::skill_prompt::SkillPromptEntry;

/// Where the manager stages the endpoint identity (certificate pin, model
/// name, timeout). No credential lives here.
const ENDPOINT_CONFIG: &str = "model-endpoint.json";

struct WorkBinding {
    session: String,
    work: ProjectWork,
    /// Enabled skill instructions the manager resolved for this project. The
    /// manager already enforced the prompt budget; the child re-checks it so a
    /// tampered work.json fails here instead of reaching the model.
    skills: Vec<SkillPromptEntry>,
    work_dir: PathBuf,
}

fn read_binding_in(work_dir: &Path) -> Result<WorkBinding> {
    // The owner passes the managed work directory; work.json inside it
    // carries the session and confirmed document work.
    let mut raw = Vec::new();
    let binding_path = work_dir.join("work.json");
    std::fs::File::open(&binding_path)
        .with_context(|| format!("work.json binding {} is missing or unreadable", binding_path.display()))?
        .take(65537).read_to_end(&mut raw)
        .with_context(|| format!("work.json binding {} could not be read", binding_path.display()))?;
    ensure!(raw.len() <= 65536, "work binding exceeds 64KiB");
    let binding: Value = serde_json::from_slice(&raw)
        .with_context(|| format!("work.json binding {} is not valid JSON", binding_path.display()))?;
    let session = binding["session"].as_str().context("work binding session missing")?.to_owned();
    ensure!(crate::config::valid_id(&session), "invalid work binding session");
    let work: ProjectWork = serde_json::from_value(binding["work"].clone()).context("invalid work binding document work")?;
    work.validate()?;
    let skills: Vec<SkillPromptEntry> = match binding.get("skills") {
        Some(Value::Null) => anyhow::bail!("work binding skills must be an array, not null"),
        Some(value) => serde_json::from_value(value.clone()).context("invalid work binding skills")?,
        None => Vec::new(),
    };
    super::skill_prompt::validate(&skills).context("invalid work binding skills")?;
    Ok(WorkBinding { session, work, skills, work_dir: work_dir.to_owned() })
}

fn load_endpoint() -> Result<crate::adapters::model_endpoint::ModelEndpoint> {
    // The endpoint config sits beside the worker config (staged by the
    // manager with the pinned certificate).
    let exe = std::env::current_exe()?;
    let base = exe.parent().context("worker executable directory missing")?;
    let path = base.join(ENDPOINT_CONFIG);
    crate::adapters::model_endpoint::ModelEndpoint::load(&path)
        .with_context(|| format!("model endpoint config {} missing or invalid", path.display()))
}

fn bearer_token() -> Result<String> {
    let token = std::env::var("AO_MODEL_TOKEN").context("AO_MODEL_TOKEN missing; model call requires the in-memory token")?;
    ensure!(!token.trim().is_empty() && token.len() <= 16384, "invalid model token shape");
    Ok(token)
}

fn call_model(endpoint: &crate::adapters::model_endpoint::ModelEndpoint, token: &str, prompt: &str, stages: &StageTracker) -> Result<(String, Value)> {
    use super::child_failure::{failure, stage, stage_secret, stage_secret_preserving};
    stages.stage("model_connecting", endpoint.base_url.clone());
    let client = stage("endpoint", endpoint.pinned_client())?;
    // The ceiling is advisory: the gateway may ignore it, so the decoder also
    // stops on the byte estimate derived from the same number (§6.2/§6.7).
    let body = chat_request_body(&endpoint.model, prompt);
    let request_bytes = stage("internal", serde_json::to_vec(&body).map_err(anyhow::Error::from))?;
    let started = Instant::now();
    // One total budget covering connect, headers and the whole stream. The
    // pinned client's own timeout only bounds individual blocking reads, so a
    // drip-feeding endpoint could otherwise hold the owner child open past
    // the gateway exchange window and turn a slow call into an unknown run.
    let timeout = std::time::Duration::from_secs(endpoint.timeout_secs);
    stages.stage("model_request_sent", format!("timeout={}s", endpoint.timeout_secs));
    let response = stage_secret("model_http", super::model_request::send_chat_request(
        &client,
        &format!("{}/v1/chat/completions", endpoint.base_url.trim_end_matches('/')),
        token,
        &body,
        timeout,
    ), token)?;
    let status = response.status();
    stages.stage("model_http_connected", format!("HTTP {status}"));
    if status != 200 {
        return Err(failure("model_http", format!("model HTTP status {status}")));
    }
    let mut first_delta = true;
    let mut live = |event: LiveOutput| {
        match &event {
            LiveOutput::Delta(text) if first_delta && !text.is_empty() => {
                first_delta = false;
                stages.stage("model_first_byte", "");
            }
            LiveOutput::ModelFinished => stages.stage("model_done", ""),
            _ => {}
        }
        let _ = emit_live(&mut std::io::stderr().lock(), &event);
    };
    let stream_started = Instant::now();
    // Preserve an inner classification: the decoder marks a token-limit stop
    // as `model_length`, and wrapping it as the generic `model_stream` here
    // would erase that reason before it reaches the manager.
    let stream = stage_secret_preserving("model_stream", read_chat_stream(response, &mut live), token)?;
    let elapsed = started.elapsed().as_millis() as u64;
    let request_prefix_ms = stream_started.saturating_duration_since(started).as_millis() as u64;
    let ChatStream { content, response_sha256, observation } = stream;
    // The decoder measures firsts from its own start; add the HTTP/pre-stream
    // offset so the evidence is request-relative.
    let first = |ms: Option<u64>| ms.map(|ms| ms + request_prefix_ms);
    let evidence = serde_json::to_value(ModelEvidence {
        model: endpoint.model.clone(),
        request_sha256: evidence_digest(&request_bytes),
        response_sha256,
        elapsed_ms: elapsed,
        status,
        first_reasoning_ms: first(observation.first_reasoning_ms),
        first_content_ms: first(observation.first_content_ms),
        reasoning_bytes: observation.reasoning_bytes,
        content_bytes: observation.content_bytes,
        deltas: observation.deltas,
        completion_tokens: observation.completion_tokens,
        finish_reason: observation.finish_reason,
    }).context("model evidence serialization failed")?;
    Ok((content, evidence))
}

pub fn run_in(work_dir: &Path) -> Result<()> {
    // Every fallible step is classified at the boundary that knows the stage,
    // so a failure reaches the manager as a code instead of an empty stdout
    // (run 02 d6f25077). Only a signed terminal with verified owner exit
    // evidence may convert a classified error into a retryable failure.
    use super::child_failure::stage;
    let stages = StageTracker::new();
    let _heartbeat = stages.heartbeat();
    stages.stage("starting", "");
    let binding = stage("binding", read_binding_in(work_dir))?;
    stages.stage("binding_loaded", format!("session={}", binding.session));
    let endpoint = stage("endpoint", load_endpoint())?;
    stages.stage("endpoint_loaded", endpoint.base_url.clone());
    let token = stage("credential", bearer_token())?;
    let prompt = stage("internal", model_prompt_with_skills(&binding.work, &binding.skills))?;
    stages.stage("prompt_ready", format!("{} bytes", prompt.len()));
    let (content, mut evidence) = call_model(&endpoint, &token, &prompt, &stages)?;
    stages.stage("model_content_received", format!("{} bytes", content.len()));
    let cleaned = stage("artifact", strip_outer_fence(&content))?;
    let budget = binding.work.target_bytes.map_or(ARTIFACT_TOTAL_BUDGET, |bytes| bytes as usize);
    let mut parse_evidence = json!({"repaired": false, "escapes": 0});
    let files = match ModelFiles::parse(cleaned, budget) {
        Ok(files) => files,
        Err(error) => {
            // §6.3-B2: only a single-file answer can be repaired by escaping its
            // raw content; the original answer stays in evidence and a repaired
            // result is reported as such. Anything ambiguous fails closed.
            let target = binding.work.target_path.as_deref()
                .with_context(|| format!("model response failed validation: {error:#}"))?;
            let repair = stage("artifact", repair_single_file_answer(&content, target)
                .with_context(|| format!("model response failed validation: {error:#}")))?;
            parse_evidence = json!({"repaired": repair.repaired, "escapes": repair.escapes});
            repair.files
        }
    };
    if let Some(target) = &binding.work.target_path {
        stage("artifact", ensure_single_target(&files, target, budget))?;
    }
    evidence["parse"] = parse_evidence;
    stages.stage("artifact_writing", format!("{} files", files.files.len()));
    let workspace = binding.work_dir.join("files");
    stage("io", std::fs::create_dir_all(&workspace).map_err(anyhow::Error::from))?;
    let written = stage("io", files.write_within(&workspace))?;
    stages.stage("artifact_written", format!("{} files", written.len()));
    // Manifest entries carry the exact shape the worker-side packaging
    // cross-checks; sizes/hashes come from the parsed model content and are
    // re-verified against disk before any admission.
    let manifest: Vec<Value> = files.files.iter().map(|file| {
        let bytes = file.content.as_bytes();
        json!({"path": file.path, "size": bytes.len(), "sha256": crate::core::owner_project::evidence_digest(bytes)})
    }).collect();
    let report = stage("report", project_report_with_skills(&binding.session, &binding.work, &evidence, &manifest, &binding.skills))?;
    let mut out = std::io::stdout().lock();
    stage("io", serde_json::to_writer(&mut out, &report).map_err(anyhow::Error::from))?;
    stage("io", out.write_all(b"\n").map_err(anyhow::Error::from))?;
    stage("io", out.flush().map_err(anyhow::Error::from))?;
    stages.stage("report_emitted", format!("{} files", written.len()));
    eprintln!("owner-child template=project-work-v1 session={} files={}", binding.session, written.len());
    Ok(())
}

#[allow(unused)]
fn _unused_reads() { let _ = (Path::new(".").read_dir(), std::io::stdin().lock().fill_buf()); }
