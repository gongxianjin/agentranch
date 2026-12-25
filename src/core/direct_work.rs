//! A direct submission is a sequence of independently admitted single-file steps.
//! The project DB keeps the file plan, the cursor and immutable input packages,
//! not SSH authority. Each step writes exactly one planned file; completed file
//! text is carried to the next step as untrusted data, never as instructions.
use super::project_work::{CompletedFile, ConfirmedDocument, ProjectStage, ProjectWork, WorkTask};
use super::projects::{Projects, ProjectSnapshot, artifact_parts, owned_directory, verify_package};
use super::store::{ExitProof, Run};
use anyhow::{Context, Result, ensure};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::{fs, io::Write, path::Path};
use uuid::Uuid;

/// §6.1: at most 8 single-file steps; a larger plan must be split by the user.
pub const MAX_STEPS: usize = 8;
/// One file, and the accumulated project, never exceed the artifact budget.
pub const ARTIFACT_TOTAL_BUDGET: usize = super::owner_project::ARTIFACT_TOTAL_BUDGET;
/// A step gets its first attempt plus one non-human retry (§6.3-B3).
pub const MAX_STEP_ATTEMPTS: u32 = 2;
/// Project-level hard limit is request count, including manual retries (§6.7).
pub const MAX_PROJECT_REQUESTS: u32 = 16;
/// The prompt/step contract version participates in the checkpoint identity.
pub const CONTRACT_VERSION: u32 = 1;
/// §6.1 pre-submit envelope probe: a completed-file block this large covers the
/// largest real project (32 KiB), so if the probe fits, every step fits.
const ENVELOPE_PLACEHOLDER_BYTES: usize = 40960;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanStep {
    pub path: String,
    pub responsibility: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepFailure {
    pub action_id: String,
    pub run_id: String,
    pub attempt: u32,
    pub reason: String,
    pub retry_safe: bool,
    /// Classified failure code (`model_stream`, `model_http`, `artifact`, …),
    /// used to decide automatic retry and consecutive `length` stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_path: Option<String>,
}

/// Bounded model/parse evidence captured with each admitted step (§6.2/§6.3).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub repaired: bool,
    #[serde(default)]
    pub escapes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Progress {
    pub version: u32,
    pub sha256: String,
    /// The file plan this checkpoint belongs to; a changed plan invalidates it.
    /// `default` keeps pre-P3 progress JSON readable (it becomes unstarted).
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    pub completed: Vec<Step>,
    pub active: Option<String>, // action_id, durable before a signed start can leave Manager
    pub pending_save: Option<Step>,
    pub artifact_dir: Option<String>,
    pub artifact_files: Vec<String>,
    /// The current step's terminal failure, if any. `step_failed` is derived from
    /// this plus the run ledger; a new dispatch clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<StepFailure>,
    /// Non-human attempts per step id, so an auto retry stays bounded.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_attempts: BTreeMap<String, u32>,
    /// The code of the failure that the previous dispatch retried, when any;
    /// two consecutive `model_length` stops are detected from this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_failure_code: Option<String>,
    /// Total dispatched requests for this project (manual retries included).
    #[serde(default)]
    pub project_requests: u32,
    #[serde(default)]
    pub contract_version: u32,
    /// §6.4 文档中途被改: the document this submission runs on, pinned at the
    /// first dispatch so a newer confirmed version cannot hijack an unfinished
    /// submission. `None` on legacy checkpoints written before the pin.
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub document: Option<super::project_work::ConfirmedDocument>,
    /// 项目→worker 钉定（B2）：与 active 同批次落盘（先于 start 帧离开 Manager）。
    /// `None` 于旧检查点与未钉定进度；不 bump CONTRACT_VERSION——旧 JSON 经
    /// serde default 读成 None。
    #[serde(default, skip_serializing_if="Option::is_none")]
    pub pinned_worker: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Step {
    pub action_id: String,
    pub run_id: String,
    pub attempt: u32,
    pub epoch: String,
    pub report_sha256: String,
    pub package_sha256: String,
    /// Hash of the one admitted file, so the merged publication can name the
    /// exact bytes each step contributed.
    #[serde(default)]
    pub file_sha256: String,
    /// Literal local references in this file that no planned/known file
    /// satisfies. Reported only; never blocks admission (§6.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub static_references: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<StepEvidence>,
}

fn clip(value: &str, max: usize) -> String {
    let value = value.trim();
    if value.len() <= max {
        return value.to_owned();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// A file-list path must pass the same managed-path rules as every artifact.
pub fn validate_plan_path(path: &str) -> Result<()> {
    artifact_parts(path).map(|_| ()).map_err(|_| anyhow::anyhow!("文件清单路径不合法：{path}"))
}

/// §6.1: 1–8 steps, every path legal, no duplicate path (case-insensitive).
pub fn validate_plan(plan: &[PlanStep]) -> Result<()> {
    ensure!(!plan.is_empty(), "文件清单为空；请先确认文档并在项目页生成文件清单");
    ensure!(plan.len() <= MAX_STEPS, "文件清单有 {} 个文件，超过上限 {MAX_STEPS}；请先拆分设计文档", plan.len());
    let mut seen = BTreeSet::new();
    for step in plan {
        validate_plan_path(&step.path)?;
        ensure!(step.responsibility.len() <= 512, "文件职责超过 512 字节");
        ensure!(seen.insert(step.path.to_ascii_lowercase()), "文件清单路径重复：{}", step.path);
    }
    Ok(())
}

fn looks_like_file(value: &str) -> bool {
    if value.contains(char::is_whitespace) {
        // A multi-token cell that names a file is kept whole so the invalid
        // path is surfaced for the user to fix instead of silently dropped.
        return value.split_whitespace().any(looks_like_file);
    }
    let name = value.rsplit('/').next().unwrap_or(value);
    let extension = name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    value.contains('/') || matches!(
        extension.as_str(),
        "html" | "htm" | "css" | "js" | "mjs" | "json" | "svg" | "png" | "jpg" | "jpeg"
            | "webp" | "md" | "txt" | "py" | "rs" | "go" | "java"
    )
}

fn is_path_header(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "path" | "file" | "files" | "文件" | "路径" | "文件名")
}

/// §6.1 file plan in source order: the document's file table first, then file
/// names named in prose/backticks, then a fixed template. The model is never
/// called to propose a plan (any request may take minutes).
pub fn propose_plan(text: &str) -> Vec<PlanStep> {
    let mut plan = Vec::new();
    let mut seen = BTreeSet::new();
    let mut fence: Option<&str> = None;
    for line in text.lines().map(str::trim) {
        if let Some(mark) = ["```", "~~~"].into_iter().find(|mark| line.starts_with(mark)) {
            if fence == Some(mark) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(mark);
            }
            continue;
        }
        if fence.is_some() || !line.starts_with('|') {
            continue;
        }
        let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
        if cells.len() < 2 || cells.iter().all(|cell| cell.chars().all(|ch| matches!(ch, '-' | ':' | ' '))) {
            continue;
        }
        let Some((index, path)) = cells.iter().enumerate().find_map(|(index, cell)| {
            let value = cell.trim_matches(['`', '*', ' ']).trim();
            (!value.is_empty() && !is_path_header(value) && looks_like_file(value)).then_some((index, value))
        }) else {
            continue;
        };
        let responsibility = cells
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, cell)| cell.trim_matches(['`', '*', ' ']).trim())
            .find(|cell| !cell.is_empty())
            .map(|cell| clip(cell, 512))
            .unwrap_or_default();
        if seen.insert(path.to_ascii_lowercase()) {
            plan.push(PlanStep { path: path.into(), responsibility });
        }
    }
    if plan.is_empty() {
        let mut rest = text;
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            let Some(end) = after.find('`') else { break };
            let token = after[..end].trim();
            if !token.is_empty()
                && !token.contains(char::is_whitespace)
                && looks_like_file(token)
                && (token.contains('/') || {
                    let extension = token.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
                    matches!(extension.as_str(), "html" | "htm" | "css" | "js" | "mjs" | "svg")
                })
                && seen.insert(token.to_ascii_lowercase())
            {
                plan.push(PlanStep { path: token.into(), responsibility: String::new() });
            }
            rest = &after[end + 1..];
        }
    }
    if plan.is_empty() {
        plan = if text.len() >= 2048 {
            vec![
                PlanStep { path: "index.html".into(), responsibility: "页面结构、语义标记与交互入口".into() },
                PlanStep { path: "css/style.css".into(), responsibility: "布局、配色与响应式样式".into() },
                PlanStep { path: "js/data.js".into(), responsibility: "数据与配置常量".into() },
                PlanStep { path: "js/app.js".into(), responsibility: "交互逻辑、渲染与事件绑定".into() },
            ]
        } else {
            vec![PlanStep { path: "index.html".into(), responsibility: "实现设计文档要求的完整页面".into() }]
        };
    }
    plan
}

/// Resolve a literal relative reference against the file that made it. Values
/// outside the project are returned unchanged so they are reported, not hidden.
fn resolve_reference(file: &str, reference: &str) -> String {
    if let Some(absolute) = reference.strip_prefix('/') {
        return absolute.to_owned();
    }
    let mut parts: Vec<&str> = file.split('/').collect();
    parts.pop();
    for segment in reference.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

fn collect_values<'a>(content: &'a str, marker: &str, closer: char, out: &mut Vec<&'a str>) {
    let mut rest = content;
    while let Some(index) = rest.find(marker) {
        let after = &rest[index + marker.len()..];
        let Some(end) = after.find(closer) else { break };
        out.push(after[..end].trim_matches(['\'', '"']));
        rest = &after[end + closer.len_utf8()..];
    }
}

/// §6.1 static reference check: literal local relative references
/// (`src=`, `href=`, `import … from`, `url()`) that no planned file satisfies.
/// Anchors, data:, and absolute URLs are ignored. Reported, never a rejection.
pub fn static_references(content: &str, path: &str, plan: &[PlanStep]) -> Vec<String> {
    let known: BTreeSet<String> = plan.iter().map(|step| step.path.to_ascii_lowercase()).collect();
    let mut values = Vec::new();
    collect_values(content, "src=\"", '"', &mut values);
    collect_values(content, "href=\"", '"', &mut values);
    collect_values(content, "src='", '\'', &mut values);
    collect_values(content, "href='", '\'', &mut values);
    collect_values(content, "from \"", '"', &mut values);
    collect_values(content, "from '", '\'', &mut values);
    collect_values(content, "url(", ')', &mut values);
    let mut out = BTreeSet::new();
    for value in values {
        let value = value.trim().trim_matches(['\'', '"', '`']);
        if value.is_empty()
            || value.starts_with('#')
            || value.starts_with("data:")
            || value.starts_with("http://")
            || value.starts_with("https://")
            || value.starts_with("//")
            || value.starts_with("mailto:")
            || value.starts_with("javascript:")
        {
            continue;
        }
        let clean = value.split(['?', '#']).next().unwrap_or("").trim();
        if clean.is_empty() {
            continue;
        }
        let resolved = resolve_reference(path, clean);
        if !known.contains(&resolved.to_ascii_lowercase()) {
            out.insert(resolved);
            if out.len() >= 20 {
                break;
            }
        }
    }
    out.into_iter().collect()
}

type Files = BTreeMap<String, Vec<u8>>;

/// The classified code the owner-child printed for a proven failure:
/// `native owner failed: code=<code> detail=<detail>`.
fn failure_code(run: &Run) -> Option<String> {
    let reason = run.detail["reason"].as_str()?;
    let code = reason.split("code=").nth(1)?.split_whitespace().next()?.trim();
    (!code.is_empty()).then(|| code.to_owned())
}

fn evidence_of(model: &Value) -> StepEvidence {
    StepEvidence {
        model: model["model"].as_str().map(str::to_owned),
        elapsed_ms: model["elapsed_ms"].as_u64(),
        completion_tokens: model["completion_tokens"].as_u64(),
        finish_reason: model["finish_reason"].as_str().map(str::to_owned),
        repaired: model["parse"]["repaired"].as_bool().unwrap_or(false),
        escapes: model["parse"]["escapes"].as_u64().unwrap_or(0),
    }
}

impl Progress {
    pub fn finished(&self) -> bool {
        self.completed.len() == self.plan.len()
    }

    fn fresh(document: &ConfirmedDocument, plan: Vec<PlanStep>) -> Self {
        Self {
            version: document.version,
            sha256: document.sha256.clone(),
            plan,
            completed: vec![],
            active: None,
            pending_save: None,
            artifact_dir: None,
            artifact_files: vec![],
            failed: None,
            step_attempts: BTreeMap::new(),
            previous_failure_code: None,
            project_requests: 0,
            contract_version: CONTRACT_VERSION,
            document: Some(document.clone()),
            pinned_worker: None,
        }
    }

    /// §6.4 文档中途被改: a submission that still owes work — a step in
    /// flight, an admitted step unmaterialized, a failure awaiting its retry,
    /// or remaining steps to dispatch — stays pinned to its document version.
    pub fn unfinished_submission(&self) -> bool {
        self.active.is_some() || self.pending_save.is_some() || self.failed.is_some()
            || (!self.completed.is_empty() && !self.finished())
    }

    pub(super) fn load(projects: &Projects, id: &str, doc: &ConfirmedDocument) -> Result<Self> {
        let p = projects.direct_project(id)?;
        let plan = if p.plan.is_empty() { propose_plan(&doc.text) } else { p.plan.clone() };
        validate_plan(&plan)?;
        if let Some(progress) = &p.direct {
            if progress.version == doc.version && progress.sha256 == doc.sha256 {
                // §6.4 文档中途被改: for an unfinished submission the
                // checkpoint's own plan is the authority. A re-import replaces
                // the project row's plan with the newer version's proposal
                // without touching the pinned submission; an explicit plan edit
                // is impossible while a submission is unfinished (projects.rs).
                let authoritative = if progress.unfinished_submission() && progress.contract_version == CONTRACT_VERSION {
                    progress.plan.clone()
                } else {
                    plan.clone()
                };
                if progress.contract_version != CONTRACT_VERSION || progress.plan != authoritative {
                    // §8: an old checkpoint shape, a changed plan, or a new step
                    // contract invalidates prior steps instead of mixing products.
                    // Never discard a step that may still be in flight.
                    ensure!(progress.active.is_none() && progress.pending_save.is_none(),
                        "文件清单或步骤契约已变化；先核实执行中的任务，再导入并确认新的文档版本");
                    return Ok(Self::fresh(doc, plan));
                }
                ensure!(progress.completed.len() <= progress.plan.len(), "开发进度损坏，停止派工");
                return Ok(progress.clone());
            }
            // §6.4 文档中途被改: an unfinished submission keeps running on the
            // document version it was submitted with (§6.6: the new run after
            // abandoning also continues on the same document version); the
            // newer confirmed version only affects a new submission. A finished
            // or empty checkpoint starts afresh on the new version, without
            // mixing old artifacts (§6.4 检查点失效).
            if !progress.unfinished_submission() {
                return Ok(Self::fresh(doc, plan));
            }
            // Legacy checkpoints carry no pinned document text, so the old
            // version cannot be rebuilt; keep the explicit stop.
            ensure!(progress.document.is_some(), "开发进度与文档版本不匹配，停止派工");
            validate_plan(&progress.plan)?;
            return Ok(progress.clone());
        }
        Ok(Self::fresh(doc, plan))
    }

    // Never read generated code back from the user's mutable output directory.
    fn files(&self, projects: &Projects, p: &ProjectSnapshot) -> Result<Files> {
        let mut files = Files::new();
        let mut names = BTreeMap::new();
        for (i, step) in self.completed.iter().chain(&self.pending_save).enumerate() {
            let raw: String = projects.direct_db().query_row(
                "SELECT package FROM direct_packages WHERE project=? AND version=? AND sha=? AND position=? AND evidence=?",
                params![p.id, self.version, self.sha256, i as i64, serde_json::to_string(step)?], |row| row.get(0))?;
            ensure!(hex::encode(Sha256::digest(raw.as_bytes())) == step.package_sha256,
                "已准入产物包发生变化，停止恢复");
            let verified = verify_package(&serde_json::from_str(&raw)?, &p.id, &step.action_id, self.version, &self.sha256)?;
            let expected = self.plan.get(i).map(|plan| plan.path.as_str())
                .context("已完成步骤超出文件清单")?;
            ensure!(verified.len() == 1 && verified[0].0 == expected,
                "已准入产物与文件清单不一致，停止恢复");
            let (name, bytes) = verified.into_iter().next().expect("exactly one verified file");
            ensure!(names.insert(name.to_ascii_lowercase(), name.clone()).is_none_or(|old| old == name),
                "文件路径大小写冲突：{name}");
            ensure!(files.insert(name.clone(), bytes).is_none(), "文件路径重复：{name}");
        }
        let total: usize = files.values().map(Vec::len).sum();
        ensure!(total <= ARTIFACT_TOTAL_BUDGET, "已完成文件合计超过项目 {ARTIFACT_TOTAL_BUDGET} 字节预算");
        Ok(files)
    }

    fn build(&self, document: &ConfirmedDocument, index: usize, budget: u32,
        completed_files: Vec<CompletedFile>, repair_reason: Option<String>) -> ProjectWork {
        let tasks: Vec<_> = self.plan.iter().enumerate().map(|(i, step)| WorkTask {
            id: format!("step-{}", i + 1),
            title: if step.responsibility.trim().is_empty() { clip(&format!("实现 {}", step.path), 512) } else { step.responsibility.clone() },
            description: format!("只实现本步目标文件 {}，遵守已确认文档和前序接口；不要修改其它文件。", step.path),
            acceptance: format!("交付完整且可核对的 {}，保留已完成的功能与接口。", step.path),
            depends_on: if i == 0 { vec![] } else { vec![format!("step-{i}")] },
            review: "approved".into(),
            reason: None,
        }).collect();
        ProjectWork {
            schema: "project-work/1".into(),
            project_id: String::new(), // filled by the caller after ProjectWork construction
            action_id: Uuid::new_v4().to_string(),
            stage: ProjectStage::Develop,
            document: document.clone(),
            tasks,
            target_task: Some(format!("step-{}", index + 1)),
            repair_reason,
            repair_round: 0,
            test_spec: None,
            artifact: None,
            target_path: Some(self.plan[index].path.clone()),
            target_bytes: Some(budget),
            completed_files,
        }
    }

    pub(super) fn work(&self, projects: &Projects, id: &str, document: ConfirmedDocument) -> Result<ProjectWork> {
        ensure!(self.active.is_none() && self.pending_save.is_none() && !self.finished(),
            "本步尚未处理或当前版本已完成");
        validate_plan(&self.plan)?;
        let index = self.completed.len();
        let target = self.plan.get(index).context("文件清单缺少当前步骤")?;
        let files = self.files(projects, projects.direct_project(id)?)?;
        let completed_bytes: usize = files.values().map(Vec::len).sum();
        ensure!(completed_bytes <= ARTIFACT_TOTAL_BUDGET, "已完成文件超过项目预算");
        let remaining_steps = self.plan.len() - index;
        let remaining = ARTIFACT_TOTAL_BUDGET - completed_bytes;
        ensure!(remaining >= remaining_steps,
            "项目 {ARTIFACT_TOTAL_BUDGET} 字节预算已用尽，剩余步骤无法继续；请缩小任务或新建项目");
        let budget = u32::try_from(remaining / remaining_steps).context("step budget overflow")?.max(1);
        let completed_files: Vec<CompletedFile> = self.plan.iter().take(index).map(|step| {
            let bytes = files.get(&step.path).with_context(|| format!("已完成文件缺失：{}", step.path))?;
            Ok(CompletedFile {
                path: step.path.clone(),
                content: String::from_utf8(bytes.clone()).with_context(|| format!("已准入文件不是 UTF-8：{}", step.path))?,
            })
        }).collect::<Result<_>>()?;
        ensure!(completed_files.len() == index, "已完成文件与文件清单不一致");
        ensure!(completed_files.iter().map(|file| file.content.len()).sum::<usize>() == completed_bytes,
            "已完成文件与产物包不一致");
        let repair_reason = self.failed.as_ref().map(|failure| clip(&failure.reason, 4096));
        let mut work = self.build(&document, index, budget, completed_files, repair_reason);
        work.project_id = id.into();
        work.validate()?;
        ensure!(work.target_path.as_deref() == Some(target.path.as_str()), "目标文件与文件清单不一致");
        let oversized = |work: &ProjectWork| {
            serde_json::to_vec(work).map(|bytes| bytes.len() >= 65536).unwrap_or(true)
        };
        // §6.1: a retry reason must never turn into a refusal; shrink it first.
        if oversized(&work) && let Some(reason) = work.repair_reason.clone() {
            for cap in [1024usize, 256, 0] {
                work.repair_reason = if cap == 0 { None } else { Some(clip(&reason, cap)) };
                if !oversized(&work) {
                    break;
                }
            }
        }
        ensure!(!oversized(&work),
            "任务、文档和已完成文件超过 64 KiB 签名请求限制，请精简文档；未派工");
        Ok(work)
    }

    /// §6.1: prove before the first step that a full completed-file block still
    /// fits the signed start envelope, instead of failing at step k.
    pub(super) fn preflight(&self, projects: &Projects, id: &str, document: &ConfirmedDocument) -> Result<()> {
        let index = self.completed.len().min(self.plan.len().saturating_sub(1));
        let mut completed: Vec<CompletedFile> = self.files(projects, projects.direct_project(id)?)?
            .into_iter()
            .map(|(path, bytes)| {
                let content = String::from_utf8(bytes).with_context(|| format!("已准入文件不是 UTF-8：{path}"))?;
                Ok(CompletedFile { path, content })
            })
            .collect::<Result<_>>()?;
        completed.push(CompletedFile {
            path: self.plan.get(index).map(|step| step.path.clone()).unwrap_or_else(|| "index.html".into()),
            content: "x".repeat(ENVELOPE_PLACEHOLDER_BYTES),
        });
        let mut probe = self.build(document, index, ARTIFACT_TOTAL_BUDGET as u32, completed, None);
        probe.project_id = id.into();
        let bytes = serde_json::to_vec(&probe)?;
        ensure!(bytes.len() + 1024 < 65536,
            "文档、任务和已完成文件预留后超过 64 KiB 签名请求限制；请拆分设计文档后再提交");
        Ok(())
    }

    /// Count one dispatched request. The first attempt of a step is bounded by
    /// `MAX_STEP_ATTEMPTS`; manual retries do not consume that per-step count
    /// but do consume the project-wide request budget (§6.7).
    pub(super) fn begin_step(&mut self, retry: bool) -> Result<()> {
        let index = self.completed.len();
        ensure!(index < self.plan.len(), "没有剩余步骤");
        self.project_requests = self.project_requests.saturating_add(1);
        ensure!(self.project_requests <= MAX_PROJECT_REQUESTS,
            "项目总请求次数已达上限 {MAX_PROJECT_REQUESTS} 次；停止自动执行，请检查后新建项目");
        if !retry {
            let attempts = self.step_attempts.entry(format!("step-{}", index + 1)).or_insert(0);
            *attempts += 1;
            ensure!(*attempts <= MAX_STEP_ATTEMPTS,
                "本步已尝试 {MAX_STEP_ATTEMPTS} 次；可手动重试，或缩小任务");
        }
        self.previous_failure_code = self.failed.as_ref().and_then(|failure| failure.code.clone());
        self.failed = None;
        Ok(())
    }

    /// Persist the proven failure as `step_failed` (§6.4): the slot is released,
    /// the step is retryable only through its explicit retry entry.
    pub(super) fn fail(&mut self, projects: &mut Projects, run: &Run) -> Result<()> {
        let work = &run.detail["project_work"];
        let Some(action) = work["action_id"].as_str() else { return Ok(()) };
        if self.active.as_deref() != Some(action) {
            return Ok(());
        }
        let Some(id) = work["project_id"].as_str() else { return Ok(()) };
        let reason = run.detail["reason"].as_str()
            .or_else(|| run.detail["failure"].as_str())
            .unwrap_or("本步执行失败");
        self.failed = Some(StepFailure {
            action_id: action.into(),
            run_id: run.id.clone(),
            attempt: run.attempt,
            reason: clip(reason, 4096),
            retry_safe: run.detail["retry_safe"] == true,
            code: failure_code(run),
            target_path: work["target_path"].as_str().map(str::to_owned),
        });
        self.active = None;
        let id = id.to_owned();
        projects.save_direct(&id, self.clone())
    }

    /// Persist the admitted package *before* attempting any local file operation.
    /// A crash between the insert and cursor update is recoverable by replaying this same run.
    pub(super) fn admit(&mut self, projects: &mut Projects, run: &Run) -> Result<()> {
        let work: ProjectWork = serde_json::from_value(run.detail["project_work"].clone())?;
        work.validate()?;
        let p = projects.direct_project(&work.project_id)?;
        ensure!(self.pending_save.is_none(), "上一步产物尚未物化，不能准入新步骤");
        let i = self.completed.len();
        let target = self.plan.get(i).context("文件清单缺少当前步骤")?.clone();
        let expected_titles: Vec<String> = self.plan.iter().map(|plan| {
            if plan.responsibility.trim().is_empty() { format!("实现 {}", plan.path) } else { plan.responsibility.clone() }
        }).collect();
        // §6.4 文档中途被改: the admitted run carries the pinned submission
        // document, not necessarily the currently confirmed one.
        let submission_document = self.document.clone().unwrap_or(projects.confirmed_document(&p.id)?);
        ensure!(self.active.as_ref() == Some(&work.action_id) && work.stage == ProjectStage::Develop
            && work.document == submission_document
            && work.target_task == Some(format!("step-{}", i + 1))
            && work.target_path.as_deref() == Some(target.path.as_str())
            && work.tasks.iter().map(|t| t.title.as_str()).eq(expected_titles.iter().map(String::as_str)),
            "当前步骤与准入结果不匹配");
        let proof: ExitProof = serde_json::from_value(run.detail["exit_proof"].clone())?;
        ensure!(run.status == "done" && run.detail["owner_admission"] == "admitted" && run.detail["retry_safe"] == true
            && run.detail["verification"]["passed"] == true && proof.run_id == run.id && proof.attempt == run.attempt
            && proof.epoch == run.epoch && proof.session == run.session && proof.empty && proof.observer_alive && !proof.not_started,
            "缺少与本次执行匹配的准入或退出证据");
        let package = &run.detail["report"]["artifact"];
        let verified = verify_package(package, &p.id, &work.action_id, self.version, &self.sha256)?;
        ensure!(verified.len() == 1 && verified[0].0 == target.path,
            "单文件步骤必须恰好交付清单中的目标文件");
        let completed_bytes: usize = self.files(projects, projects.direct_project(&work.project_id)?)?
            .values().map(Vec::len).sum();
        ensure!(completed_bytes + verified[0].1.len() <= ARTIFACT_TOTAL_BUDGET,
            "已完成文件合计超过项目 {ARTIFACT_TOTAL_BUDGET} 字节预算");
        if let Some(budget) = work.target_bytes {
            ensure!(verified[0].1.len() <= budget as usize, "本文件超过本步字节预算");
        }
        let content = std::str::from_utf8(&verified[0].1).context("准入文件不是 UTF-8")?;
        let references = static_references(content, &target.path, &self.plan);
        let model = &run.detail["report"]["model"];
        let evidence = evidence_of(model);
        let raw = serde_json::to_string(package)?;
        let step = Step {
            package_sha256: hex::encode(Sha256::digest(raw.as_bytes())),
            action_id: work.action_id,
            run_id: run.id.clone(),
            attempt: run.attempt,
            epoch: run.epoch.clone(),
            report_sha256: proof.owner_evidence.context("missing admitted owner evidence")?.report_sha256,
            file_sha256: hex::encode(Sha256::digest(&verified[0].1)),
            static_references: references,
            evidence: Some(evidence),
        };
        let evidence = serde_json::to_string(&step)?;
        let db = projects.direct_db();
        db.execute("INSERT OR IGNORE INTO direct_packages(project,version,sha,position,evidence,package) VALUES(?,?,?,?,?,?)",
            params![p.id, self.version, self.sha256, i as i64, evidence, raw])?;
        let same: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM direct_packages WHERE project=? AND version=? AND sha=? AND position=? AND evidence=? AND package=?)",
            params![p.id, self.version, self.sha256, i as i64, evidence, raw], |r| r.get(0))?;
        ensure!(same, "步骤已有另一份准入记录，停止以保护原结果");
        self.pending_save = Some(step);
        self.active = None;
        self.failed = None;
        self.previous_failure_code = None;
        let id = work.project_id.clone();
        projects.save_direct(&id, self.clone())
    }

    pub(super) fn materialize(&mut self, projects: &mut Projects, state: &Path, id: &str) -> Result<Value> {
        let files = self.files(projects, projects.direct_project(id)?)?;
        let step = self.pending_save.as_ref().or(self.completed.last()).context("没有可恢复的已准入步骤")?;
        let root = owned_directory(&state.join("artifacts"), &state.canonicalize()?)?;
        // Always publish a fresh snapshot; never merge into or overwrite an old directory.
        let nonce = Uuid::new_v4();
        let staging = root.join(format!(".{nonce}.staging"));
        let target = root.join(nonce.to_string());
        fs::create_dir(&staging)?;
        let result = (|| -> Result<()> {
            for (path, bytes) in &files {
                let parts = artifact_parts(path)?;
                let mut dir = staging.clone();
                for part in &parts[..parts.len() - 1] {
                    dir = owned_directory(&dir.join(part), &staging)?;
                }
                let mut f = fs::OpenOptions::new().write(true).create_new(true)
                    .open(dir.join(parts[parts.len() - 1]))?;
                f.write_all(bytes)?;
                f.sync_all()?;
            }
            fs::rename(&staging, &target)?;
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_dir_all(&staging);
            return Err(e);
        }
        self.artifact_dir = Some(state.join("artifacts").join(nonce.to_string()).display().to_string());
        self.artifact_files = files.into_keys().collect();
        let references = step.static_references.clone();
        let mut file_sources = Vec::new();
        for (index, item) in self.completed.iter().chain(&self.pending_save).enumerate() {
            if let Some(plan) = self.plan.get(index) {
                file_sources.push(json!({"path": plan.path, "step_id": format!("step-{}", index + 1),
                    "run_id": item.run_id, "sha256": item.file_sha256}));
            }
        }
        let receipt = json!({"run_id":step.run_id,"status":"done","slot_reserved":false,"project_id":id,
            "document_version":self.version,"document_sha256":self.sha256,
            "steps_completed":self.completed.len() + usize::from(self.pending_save.is_some()),
            "steps_total":self.plan.len(),"static_references":references,"file_sources":file_sources,
            "artifact_dir":self.artifact_dir,"artifact_files":self.artifact_files});
        if let Some(step) = self.pending_save.take() {
            self.completed.push(step);
        }
        projects.save_direct(id, self.clone())?;
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_comes_from_the_document_file_table_in_order() {
        let text = "# 站点\n\n| 文件 | 职责 |\n| --- | --- |\n| `index.html` | 页面 |\n| css/style.css | 样式 |\n| js/data.js | 数据 |\n| js/app.js | 逻辑 |\n";
        let plan = propose_plan(text);
        let paths: Vec<&str> = plan.iter().map(|step| step.path.as_str()).collect();
        assert_eq!(paths, ["index.html", "css/style.css", "js/data.js", "js/app.js"]);
        assert_eq!(plan[0].responsibility, "页面");
    }

    #[test]
    fn a_malformed_table_cell_is_kept_so_submit_can_reject_it() {
        let text = "| 文件 | 职责 |\n| --- | --- |\n| js/app.js three.js | 逻辑 |\n";
        let plan = propose_plan(text);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].path, "js/app.js three.js");
        assert!(validate_plan(&plan).is_err(), "the invalid raw cell must fail validation");
    }

    #[test]
    fn plan_falls_back_to_backticked_file_names_then_a_fixed_template() {
        let plan = propose_plan("实现 `site/index.html` 与 `site/app.js`。");
        let paths: Vec<&str> = plan.iter().map(|step| step.path.as_str()).collect();
        assert_eq!(paths, ["site/index.html", "site/app.js"]);
        let long = "说明".repeat(2000);
        let plan = propose_plan(&long);
        assert_eq!(plan.len(), 4);
        assert_eq!(plan[3].path, "js/app.js");
        let plan = propose_plan("短文档");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].path, "index.html");
    }

    #[test]
    fn plan_validation_rejects_duplicates_and_too_many_steps() {
        let duplicate = vec![
            PlanStep { path: "index.html".into(), responsibility: String::new() },
            PlanStep { path: "INDEX.HTML".into(), responsibility: String::new() },
        ];
        assert!(validate_plan(&duplicate).is_err());
        let many: Vec<_> = (0..9).map(|i| PlanStep { path: format!("f{i}.txt"), responsibility: String::new() }).collect();
        assert!(validate_plan(&many).is_err());
    }

    #[test]
    fn static_references_report_only_literal_local_files_outside_the_plan() {
        let plan = vec![
            PlanStep { path: "index.html".into(), responsibility: String::new() },
            PlanStep { path: "css/style.css".into(), responsibility: String::new() },
            PlanStep { path: "js/app.js".into(), responsibility: String::new() },
        ];
        let html = r##"<link href="css/style.css"><script src="js/app.js"></script><a href="#top"></a><img src="https://x/y.png"><img src="img/missing.png">"##;
        assert_eq!(static_references(html, "index.html", &plan), vec!["img/missing.png"]);
        let css = "body{background:url('../img/bg.png')}";
        assert_eq!(static_references(css, "css/style.css", &plan), vec!["img/bg.png"]);
        let js = "import { x } from './data.js';";
        assert_eq!(static_references(js, "js/app.js", &plan), vec!["js/data.js"]);
    }

    #[test]
    fn a_pre_p3_checkpoint_without_a_plan_restarts_from_the_new_plan() {
        use super::super::projects::Projects;
        use crate::core::service::UiCommand;
        let root = tempfile::tempdir().unwrap();
        let mut projects = Projects::open(root.path()).unwrap();
        let id = projects.command(UiCommand::ProjectCreate { name: "checkpoint".into() }).unwrap()["id"]
            .as_str().unwrap().to_owned();
        let path = root.path().join("design.md");
        std::fs::write(&path, "# checkpoint\n\n| 文件 | 职责 |\n| --- | --- |\n| index.html | 页面 |\n").unwrap();
        projects.command(UiCommand::ProjectImport { project_id: id.clone(), path }).unwrap();
        let document = projects.snapshots().into_iter().find(|project| project.id == id).unwrap().document.unwrap();
        projects.command(UiCommand::ProjectConfirm {
            project_id: id.clone(), version: document.version, sha256: document.sha256.clone(),
        }).unwrap();
        let confirmed = projects.confirmed_document(&id).unwrap();
        // Old shape: a completed step but no plan/contract version (pre-P3).
        let old = Progress {
            version: confirmed.version, sha256: confirmed.sha256.clone(), plan: vec![],
            completed: vec![Step {
                action_id: "a-old".into(), run_id: "r-old".into(), attempt: 1, epoch: "e".into(),
                report_sha256: "00".repeat(32), package_sha256: "11".repeat(32), file_sha256: String::new(),
                static_references: vec![], evidence: None,
            }],
            active: None, pending_save: None, artifact_dir: None, artifact_files: vec![],
            failed: None, step_attempts: BTreeMap::new(), previous_failure_code: None,
            project_requests: 0, contract_version: 0, document: None, pinned_worker: None,
        };
        projects.save_direct(&id, old).unwrap();
        let loaded = Progress::load(&projects, &id, &confirmed).unwrap();
        assert_eq!(loaded.plan.len(), 1);
        assert_eq!(loaded.plan[0].path, "index.html");
        assert!(loaded.completed.is_empty(), "an old checkpoint shape is never mixed with the new plan");
        assert_eq!(loaded.contract_version, CONTRACT_VERSION);
    }

    #[test]
    fn per_step_and_project_request_budgets_stop_unbounded_dispatch() {
        let document = ConfirmedDocument { version: 1, sha256: "00".repeat(32), text: "# x".into() };
        let mut progress = Progress::fresh(&document, vec![PlanStep { path: "index.html".into(), responsibility: String::new() }]);
        progress.begin_step(false).unwrap();
        progress.begin_step(false).unwrap();
        assert!(progress.begin_step(false).is_err(), "the third non-human attempt of one step is refused");
        let mut retrying = Progress::fresh(&document, vec![PlanStep { path: "index.html".into(), responsibility: String::new() }]);
        for _ in 0..MAX_PROJECT_REQUESTS {
            retrying.begin_step(true).unwrap();
        }
        assert!(retrying.begin_step(true).is_err(), "manual retries still consume the project request budget");
    }

    // B2: 项目→worker 钉定走 Progress 自身的持久化批次；save_direct/load 是
    // pub(super) 缝，这里就是它们的既有 fixture 所在地。
    fn confirmed_project(root: &std::path::Path) -> (Projects, String, ConfirmedDocument) {
        use super::super::projects::Projects;
        use crate::core::service::UiCommand;
        let mut projects = Projects::open(root).unwrap();
        let id = projects.command(UiCommand::ProjectCreate { name: "pin".into() }).unwrap()["id"]
            .as_str().unwrap().to_owned();
        let path = root.join("design.md");
        std::fs::write(&path, "# pin\n\n| 文件 | 职责 |\n| --- | --- |\n| index.html | 页面 |\n").unwrap();
        projects.command(UiCommand::ProjectImport { project_id: id.clone(), path }).unwrap();
        let document = projects.snapshots().into_iter().find(|project| project.id == id).unwrap().document.unwrap();
        projects.command(UiCommand::ProjectConfirm {
            project_id: id.clone(), version: document.version, sha256: document.sha256.clone(),
        }).unwrap();
        let confirmed = projects.confirmed_document(&id).unwrap();
        (projects, id, confirmed)
    }

    #[test]
    fn pinned_worker_round_trips_through_save_and_load() {
        let root = tempfile::tempdir().unwrap();
        let (mut projects, id, confirmed) = confirmed_project(root.path());
        let mut progress = Progress::fresh(&confirmed, propose_plan(&confirmed.text));
        progress.pinned_worker = Some("worker-a".into());
        projects.save_direct(&id, progress).unwrap();
        let loaded = Progress::load(&projects, &id, &confirmed).unwrap();
        assert_eq!(loaded.pinned_worker.as_deref(), Some("worker-a"), "the pin rides the same persisted checkpoint");
    }

    #[test]
    fn legacy_progress_json_without_pin_still_loads() {
        let root = tempfile::tempdir().unwrap();
        let (mut projects, id, confirmed) = confirmed_project(root.path());
        // 旧检查点 JSON 没有 pinned_worker 键：serde default 必须把它读成 None。
        let legacy = serde_json::json!({
            "version": confirmed.version, "sha256": confirmed.sha256,
            "plan": [{"path": "index.html", "responsibility": "页面"}],
            "completed": [], "active": null, "pending_save": null,
            "artifact_dir": null, "artifact_files": [],
            "project_requests": 0, "contract_version": CONTRACT_VERSION,
        });
        let parsed: Progress = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed.pinned_worker, None);
        // 落盘路径同理：未钉定的进度写出的 JSON 不含该键（skip_serializing_if），load 照常成功。
        let unmarked = Progress::fresh(&confirmed, propose_plan(&confirmed.text));
        projects.save_direct(&id, unmarked).unwrap();
        let loaded = Progress::load(&projects, &id, &confirmed).unwrap();
        assert_eq!(loaded.pinned_worker, None);
        // 加固：直接读落盘 body 断言真不含该键——{"pinned_worker":null} 也能读成 None，不算兼容旧形状。
        let db = rusqlite::Connection::open_with_flags(
            root.path().join("project-workflow/controller.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let body: String = db
            .query_row("SELECT body FROM projects WHERE id=?1", [&id], |row| row.get(0))
            .unwrap();
        assert!(!body.contains("pinned_worker"), "an unpinned checkpoint omits the pin key entirely");
    }

    #[test]
    fn pin_persisted_before_active_dispatch_can_leave() {
        let root = tempfile::tempdir().unwrap();
        let (mut projects, id, confirmed) = confirmed_project(root.path());
        let mut progress = Progress::fresh(&confirmed, propose_plan(&confirmed.text));
        // 钉定与 active 同批次落盘：先于 start 帧离开 Manager 的持久化不变量。
        // 服务层的提交批次即 begin_step → active=Some → save_direct（service.rs:1549-1550）。
        // 范围说明：本测试只固定 save/load 对手工备好状态的持久化（fixture 级）；
        // 生产链路里服务层真的写出该批次，由计划B Task B5 的端到端测试把关。
        progress.pinned_worker = Some("worker-a".into());
        progress.begin_step(false).unwrap();
        progress.active = Some("step-1".into());
        assert!(progress.active.is_some());
        projects.save_direct(&id, progress).unwrap();
        let loaded = Progress::load(&projects, &id, &confirmed).unwrap();
        assert_eq!(loaded.pinned_worker.as_deref(), Some("worker-a"));
        assert!(loaded.active.is_some(), "pin and active land in the same persisted batch");
    }
}
