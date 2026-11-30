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
use super::live_output::{LiveOutput, write_live};
use super::model_stream::read_chat_stream;
use super::owner_project::{ARTIFACT_TOTAL_BUDGET, ModelFiles, evidence_digest, model_prompt_with_skills, project_report_with_skills, strip_outer_fence};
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

fn call_model(endpoint: &crate::adapters::model_endpoint::ModelEndpoint, token: &str, prompt: &str) -> Result<(String, Value)> {
    use super::child_failure::{failure, stage, stage_secret};
    let client = stage("endpoint", endpoint.pinned_client())?;
    let body = json!({
        "model": endpoint.model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": true,
    });
    let request_bytes = stage("internal", serde_json::to_vec(&body).map_err(anyhow::Error::from))?;
    let started = Instant::now();
    // One total budget covering connect, headers and the whole stream. The
    // pinned client's own timeout only bounds individual blocking reads, so a
    // drip-feeding endpoint could otherwise hold the owner child open past
    // the gateway exchange window and turn a slow call into an unknown run.
    let timeout = std::time::Duration::from_secs(endpoint.timeout_secs);
    let response = stage_secret("model_http", super::model_request::send_chat_request(
        &client,
        &format!("{}/v1/chat/completions", endpoint.base_url.trim_end_matches('/')),
        token,
        &body,
        timeout,
    ), token)?;
    let status = response.status();
    if status != 200 {
        return Err(failure("model_http", format!("model HTTP status {status}")));
    }
    let mut live = |event: LiveOutput| {
        let mut stderr = std::io::stderr().lock();
        let _ = write_live(&mut stderr, &event);
    };
    let stream = stage_secret("model_stream", read_chat_stream(response, &mut live), token)?;
    let elapsed = started.elapsed().as_millis() as u64;
    let evidence = json!({
        "model": endpoint.model,
        "request_sha256": evidence_digest(&request_bytes),
        "response_sha256": stream.response_sha256,
        "elapsed_ms": elapsed,
        "status": status,
    });
    Ok((stream.content, evidence))
}

pub fn run_in(work_dir: &Path) -> Result<()> {
    // Every fallible step is classified at the boundary that knows the stage,
    // so a failure reaches the manager as a code instead of an empty stdout
    // (run 02 d6f25077). The run state stays `unknown` by design: turning
    // child failures into a `failed` state would change slot/retry/admission
    // semantics and needs the run-lifecycle design first.
    use super::child_failure::stage;
    let binding = stage("binding", read_binding_in(work_dir))?;
    let endpoint = stage("endpoint", load_endpoint())?;
    let token = stage("credential", bearer_token())?;
    let prompt = stage("internal", model_prompt_with_skills(&binding.work, &binding.skills))?;
    let (content, evidence) = call_model(&endpoint, &token, &prompt)?;
    let cleaned = stage("artifact", strip_outer_fence(&content))?;
    let files = stage("artifact", ModelFiles::parse(cleaned, ARTIFACT_TOTAL_BUDGET))?;
    let workspace = binding.work_dir.join("files");
    stage("io", std::fs::create_dir_all(&workspace).map_err(anyhow::Error::from))?;
    let written = stage("io", files.write_within(&workspace))?;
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
    eprintln!("owner-child template=project-work-v1 session={} files={}", binding.session, written.len());
    Ok(())
}

#[allow(unused)]
fn _unused_reads() { let _ = (Path::new(".").read_dir(), std::io::stdin().lock().fill_buf()); }
