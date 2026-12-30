use std::{collections::BTreeMap, path::PathBuf, time::{Instant, SystemTime, UNIX_EPOCH}};

use agentranch::core::service::{AppSnapshot, LiveOutputEvent, ProjectSnapshot, RunView, ServiceError, UiCommand};
use super::project_activity::ProjectActivity;
use eframe::egui::{self, RichText};
use super::{action::{action, action_step}, components, pending::Pending, theme, worker_submit::WorkerSubmitGate};

// Step indexes: the current step's main control renders as the primary
// (brand-filled) button; the same control on non-current steps stays an
// ordinary button so its gate stays visible and testable.

/// Human-readable phase names. Internal phase strings are the persisted
/// state-machine contract and never change; this map is display-only.
fn phase_label(phase: &str) -> &str {
    match phase {
        "needs_document" => "① 新建项目——等待导入设计文档",
        "document_review" => "② 文档待确认——请核对内容后点“确认此上传版本”",
        "confirmed" => "③ 文档已确认——可以拆分任务",
        "splitting" => "④ 正在拆分任务……",
        "task_review" => "⑤ 任务待审核——逐项“审核通过”或填写原因“驳回”",
        "ready" => "⑥ 任务全部通过——可“手动开始开发”",
        "developing" => "⑦ 开发进行中……",
        "developed" => "⑧ 开发完成——可“运行独立测试”",
        "testing" => "⑨ 独立测试进行中……",
        "test_failed" => "⑩ 测试未通过——填写返修原因后“提交返修”",
        "repairing" => "⑪ 返修进行中……",
        "redoing" => "⑪ 重做进行中……",
        "awaiting_acceptance" => "⑫ 待人工验收——检查结果后点“人工验收通过”",
        "accepted" => "✓ 已验收——项目完成",
        _ => phase,
    }
}
fn action_kind_label(kind: &str) -> &str {
    match kind {
        "split" => "拆分任务", "redo" => "重做任务", "develop" => "开发",
        "test" => "独立测试", "repair" => "返修", "accept" => "人工验收",
        _ => kind,
    }
}
fn action_state_label(state: &str) -> &str {
    match state {
        "requested" => "已受理，排队中", "running" => "执行中",
        "report_pending_exit" => "结果已回传，等退出确认",
        "succeeded" => "成功", "failed" => "失败",
        "blocked" => "被阻塞（见说明）", "unknown" => "结果未知，需人工判断",
        _ => state,
    }
}

/// Display-only step state derived from the persisted progress checkpoint and
/// the current step's run status (unknown must not read as "running").
fn plan_step_status(progress: Option<&agentranch::core::direct_work::Progress>, index: usize, run_status: Option<&str>) -> &'static str {
    let Some(progress) = progress else { return "待提交"; };
    if index < progress.completed.len() { return "已完成"; }
    if index != progress.completed.len() { return "待执行"; }
    if progress.failed.is_some() { return "失败，可重试"; }
    if progress.active.is_some() {
        return match run_status {
            Some("unknown") => "结果未知，需核实",
            Some("cancel_pending") => "取消未决",
            _ => "执行中",
        };
    }
    match run_status {
        Some("abandoned") | Some("cancelled") => "已放弃，可继续",
        _ => "待执行",
    }
}
/// §6.1: 1–8 legal, unique paths. Mirrors the core gate for display only.
fn plan_valid(plan: &[agentranch::core::direct_work::PlanStep]) -> bool {
    if plan.is_empty() || plan.len() > agentranch::core::direct_work::MAX_STEPS { return false; }
    let mut seen = std::collections::BTreeSet::new();
    plan.iter().all(|step| {
        agentranch::core::direct_work::validate_plan_path(&step.path).is_ok()
            && seen.insert(step.path.to_ascii_lowercase())
    })
}


/// Wizard rail steps in fixed order. Markers are derived from the persisted
/// phase only — the rail is display-only and never gates.
const RAIL_STEPS: [&str; 6] = ["①新建", "②定稿设计", "③任务审核", "④开发", "⑤测试与返修", "⑥人工验收"];
/// Map each persisted phase to its rail index (0-based) and completion state.
/// Semantics: ② is current while the document is unconfirmed and done once
/// confirmed (split cannot happen otherwise), ③ is done when all tasks are
/// approved, ④ when development finishes (developed moves the current step on
/// to ⑤, matching rail_now's “运行独立测试”), ⑤ when tests pass without
/// repair, ⑥ on manual acceptance.
fn phase_rail(phase: &str) -> (usize, [bool; 6]) {
    let (current, done_count) = match phase {
        "needs_document" | "document_review" => (1, 1),
        "confirmed" | "splitting" | "task_review" => (2, 2),
        "ready" | "developing" => (3, 3),
        "developed" => (4, 4),
        // Redo reopens task review (fires from task_review|ready): step 3 is
        // current again, not done. Repair loops inside step 5 after a failed test.
        "redoing" => (2, 2),
        "testing" | "test_failed" | "repairing" => (4, 4),
        "awaiting_acceptance" => (5, 5),
        "accepted" => (5, 6),
        _ => (1, 1),
    };
    let mut done = [false; 6];
    for slot in done.iter_mut().take(done_count) { *slot = true; }
    (current, done)
}
/// One-line guidance naming the physical control for the current step.
fn rail_now(phase: &str) -> &'static str {
    match phase {
        "needs_document" => "现在做：在“定稿设计文档”区选择并导入 .md/.txt，再点“导入设计文档”",
        "document_review" => "现在做：核对预览与 SHA-256 后点“确认此上传版本”",
        "confirmed" | "splitting" => "现在做：点“按已确认上传版拆分任务”",
        "task_review" => "现在做：逐项“审核通过”，或填原因“驳回此项”",
        "ready" => "现在做：全部通过后点“手动开始开发”",
        "developing" => "现在做：等待开发执行记录回传（不自动进入下一步）",
        "developed" => "现在做：点“运行独立测试”",
        "testing" => "现在做：等待独立测试结果",
        "test_failed" => "现在做：填“返修原因”后点“提交返修”，返修后复测",
        "repairing" | "redoing" => "现在做：等待返修/重做执行记录",
        "awaiting_acceptance" => "现在做：检查结果后点“人工验收通过”",
        "accepted" => "项目已完成验收；如需变更请新建项目",
        _ => "现在做：查看下方阶段说明",
    }
}
/// Plain-language one-line explanation of what each wizard step means, shown on
/// the step cards. Distinct from rail_now (which names the physical control).
fn step_intro(step: usize) -> &'static str {
    match step {
        0 => "给项目起个名字并创建，作为这次工作的容器。",
        1 => "上传你已经定稿的设计文档（.md/.txt），核对内容后确认这一版本。",
        2 => "系统把设计拆成一项项任务；你逐条检查，通过或写明原因驳回。",
        3 => "确认无误后手动开始，系统在 Linux 上真实执行开发。",
        4 => "开发结果由系统独立测试；未通过可写明原因让系统返修后复测。",
        _ => "你亲自检查最终结果，满意后点击通过，项目完成。",
    }
}
/// Short rail step name without the leading marker glyph.
fn rail_step_name(step: usize) -> &'static str {
    ["新建项目", "定稿设计", "任务审核", "开发", "测试与返修", "人工验收"][step]
}

/// List-only projection: a published result wins over session-local activity.
fn project_list_status(work_run: Option<&RunView>, activity: Option<&ProjectActivity>) -> Option<String> {
    match work_run.map(|view| view.run.status.as_str()) {
        Some("done") => Some("任务：已完成".into()),
        Some("failed") => Some("任务：失败".into()),
        Some("cancelled") => Some("任务：已取消".into()),
        Some("abandoned") => Some("任务：已放弃，名额已释放".into()),
        Some("unknown") => {
            // The progress note ends the reason and a reason can be long, so
            // the next step is read from the whole text; only the shown part
            // is shortened.
            let reason = work_run
                .and_then(|view| view.run.detail.get("reason"))
                .and_then(|value| value.as_str())
                .unwrap_or_default();
            let cause: String = reason.chars().take(400).collect();
            Some(if cause.is_empty() {
                "任务：结果未知，名额保留".into()
            } else if let Some(hint) = agentranch::core::service::unknown_next_step(reason) {
                format!("任务：结果未知，名额保留；原因：{cause}。下一步：{hint}")
            } else {
                format!("任务：结果未知，名额保留；原因：{cause}")
            })
        }
        _ => activity.map(|output| format!("执行：{}", output.status_label()))
            .or_else(|| work_run.map(|_| "任务：执行中".into())),
    }
}

/// 远程会话收件箱条目显示名：优先账本标签，回退 run_id 前缀。
pub(crate) fn remote_inbox_label(row: &agentranch::core::remote_ledger::RemoteSessionView) -> String {
    if row.label.trim().is_empty() { format!("会话 {}", row.run_id.chars().take(8).collect::<String>()) } else { row.label.trim().to_owned() }
}

/// 首页一行：项目 + 现状 + 一个只做导航的按钮（不派发命令）。
pub(crate) struct HomeRow {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) detail: String,
    pub(crate) cta: &'static str,
}

pub(crate) fn latest_work_run<'a>(snapshot: &'a AppSnapshot, project_id: &str) -> Option<&'a RunView> {
    snapshot.runs.iter().filter(|view| {
        view.run.template == "project-work-v1"
            && view.run.detail["project_work"]["project_id"] == project_id
    }).max_by_key(|view| view.run.detail["created_at"].as_u64().unwrap_or(0))
}

/// direct/legacy 判别：有任务，或阶段只存在于旧向导，就按 legacy 处理。
fn legacy_project(project: &ProjectSnapshot) -> bool {
    !project.tasks.is_empty() || matches!(project.phase.as_str(),
        "splitting" | "task_review" | "ready" | "developed" | "testing"
            | "test_failed" | "repairing" | "redoing" | "awaiting_acceptance" | "accepted")
}

fn run_activity_at(view: &RunView) -> Option<u64> {
    view.run.detail["progress_at"].as_u64()
        .or_else(|| view.run.detail["created_at"].as_u64())
        .filter(|timestamp| *timestamp > 0)
}

fn ago(now: u64, timestamp: u64) -> String {
    let delta = now.saturating_sub(timestamp);
    match delta {
        0..=59 => format!("{delta} 秒前"),
        60..=3599 => format!("{} 分钟前", delta / 60),
        3600..=86399 => format!("{} 小时前", delta / 3600),
        _ => format!("{} 天前", delta / 86400),
    }
}

fn short_phase(project: &ProjectSnapshot) -> String {
    if legacy_project(project) {
        let (current, _) = phase_rail(&project.phase);
        return rail_step_name(current).to_owned();
    }
    match &project.document {
        None => "待导入".into(),
        Some(document) if !document.confirmed => "待确认".into(),
        Some(_) if project.direct.as_ref().is_some_and(|progress| progress.finished()) => "已完成".into(),
        Some(_) => "已确认".into(),
    }
}

/// 需要您处理：文档、失败步骤、未知结果、legacy 待审核/待验收/测试失败。
/// 全程只读快照，不推断核心未暴露的状态。
pub(crate) fn home_action_row(project: &ProjectSnapshot, run: Option<&RunView>) -> Option<HomeRow> {
    if legacy_project(project) {
        let (label, detail) = match project.phase.as_str() {
            "task_review" => ("任务待审核", "逐项审核通过，或填写原因驳回（在诊断页操作）"),
            "awaiting_acceptance" => ("结果待审核", "检查结果后人工验收（在诊断页操作）"),
            "test_failed" => ("测试未通过", "填写返修原因并提交返修（在诊断页操作）"),
            _ => return None,
        };
        return Some(HomeRow {
            id: project.id.clone(),
            title: format!("{} · {}", project.name, label),
            detail: detail.into(),
            cta: "打开诊断",
        });
    }
    match &project.document {
        None => Some(HomeRow {
            id: project.id.clone(),
            title: format!("{} · 待导入设计文档", project.name),
            detail: "尚未导入定稿设计（.md / .txt）".into(),
            cta: "打开",
        }),
        Some(document) if !document.confirmed => Some(HomeRow {
            id: project.id.clone(),
            title: format!("{} · 文档待确认", project.name),
            detail: "设计文档已导入，请核对内容后确认".into(),
            cta: "打开",
        }),
        Some(_) => {
            if project.direct.as_ref().is_some_and(|progress| progress.failed.is_some()) {
                Some(HomeRow {
                    id: project.id.clone(),
                    title: format!("{} · 本步失败，可重试", project.name),
                    detail: "查看“项目提交 / 任务恢复”；系统不会自动重跑".into(),
                    cta: "打开",
                })
            } else if run.is_some_and(|view| matches!(view.run.status.as_str(), "unknown" | "cancel_pending")) {
                Some(HomeRow {
                    id: project.id.clone(),
                    title: format!("{} · 结果未知，名额保留", project.name),
                    detail: "系统不会自动重跑；确认后可在“任务恢复”释放名额".into(),
                    cta: "打开",
                })
            } else {
                None
            }
        }
    }
}

fn home_running_row(project: &ProjectSnapshot, run: Option<&RunView>, snapshot: &AppSnapshot) -> Option<HomeRow> {
    let active_run = run.is_some_and(|view| matches!(view.run.status.as_str(),
        "queued" | "accepted" | "running" | "waiting_approval" | "report_pending_exit"));
    let active_phase = matches!(project.phase.as_str(), "splitting" | "developing" | "testing" | "repairing" | "redoing");
    if !(active_run || active_phase) {
        return None;
    }
    let step = match project.direct.as_ref() {
        Some(progress) if !progress.plan.is_empty() => {
            let done = progress.completed.len().min(progress.plan.len());
            format!("第 {}/{} 步", (done + 1).min(progress.plan.len()), progress.plan.len())
        }
        _ => {
            let (current, _) = phase_rail(&project.phase);
            rail_step_name(current).to_owned()
        }
    };
    let updated = match run.and_then(run_activity_at) {
        Some(timestamp) => format!("最近更新 {}", ago(snapshot.observed_at, timestamp)),
        None => "尚无执行记录".into(),
    };
    Some(HomeRow {
        id: project.id.clone(),
        title: format!("{} · {}", project.name, step),
        detail: updated,
        cta: "查看",
    })
}

/// 六步进度轨（新建→定稿→提交→开发→测试→验收）：novice 详情与诊断视图共用；
/// 标记只由持久化 phase 推导，从不 gate 任何东西。
fn rail_block(ui: &mut egui::Ui, phase: &str) {
    ui.group(|ui| {
        ui.set_min_width(ui.available_width());
        ui.strong("进度");
        let (current, done) = phase_rail(phase);
        ui.horizontal_wrapped(|ui| {
            for (index, step) in RAIL_STEPS.iter().enumerate() {
                if index > 0 { ui.label(RichText::new("→").weak()); }
                let marker = if done[index] { "✓" } else if index == current { "▶" } else { "○" };
                let color = if done[index] { theme::OK_GREEN } else if index == current { theme::BRAND } else { ui.visuals().weak_text_color() };
                ui.label(RichText::new(format!("{marker} {step}")).color(color));
            }
        });
        ui.label(RichText::new(rail_now(phase)).color(theme::BRAND));
    });
}

/// novice 详情的进度轨：与六步轨同构但用 novice 词汇（遗留向导词——任务审核、
/// 人工验收通过等——按 onboarding 不变式不进 novice 页，见
/// novice_project_card_exposes_wizard_gates_and_hides_internal_controls）；
/// 省去 rail_now 行：紧随其后的“现在做”执行线就是它。
const NOVICE_RAIL_STEPS: [&str; 5] = ["新建项目", "定稿设计", "提交项目", "开发", "结果"];

/// 翻页向导的页名（2026-12-29 用户反馈③：右侧改步骤翻页，一页一个焦点，
/// 页签 + 上一步/下一步导航固定在滚动区外底部）。
const NOVICE_WIZARD_PAGES: [&str; 4] = ["定稿设计", "文件清单", "提交项目", "结果"];
fn novice_rail_block(ui: &mut egui::Ui, phase: &str) {
    ui.group(|ui| {
        ui.set_min_width(ui.available_width());
        ui.strong("进度");
        let (current, done) = novice_rail(phase);
        ui.horizontal_wrapped(|ui| {
            for (index, step) in NOVICE_RAIL_STEPS.iter().enumerate() {
                if index > 0 { ui.label(RichText::new("→").weak()); }
                let marker = if done[index] { "✓" } else if index == current { "▶" } else { "○" };
                let color = if done[index] { theme::OK_GREEN } else if index == current { theme::BRAND } else { ui.visuals().weak_text_color() };
                ui.label(RichText::new(format!("{marker} {step}")).color(color));
            }
        });
    });
}
/// phase → novice 五步轨（新建/定稿/提交/开发/结果）：遗留向导的拆分/审核/
/// 独立测试/验收步在 novice 视角折叠进“提交项目”与“结果”两步。
fn novice_rail(phase: &str) -> (usize, [bool; 5]) {
    let (current, done_count) = match phase {
        "needs_document" | "document_review" => (1, 1),
        "confirmed" | "splitting" | "task_review" | "redoing" => (2, 2),
        "ready" | "developing" => (3, 3),
        "developed" | "testing" | "test_failed" | "repairing" | "awaiting_acceptance" => (4, 4),
        "accepted" => (4, 5),
        _ => (1, 1),
    };
    let mut done = [false; 5];
    for slot in done.iter_mut().take(done_count) { *slot = true; }
    (current, done)
}

fn recent_projects(snapshot: &AppSnapshot) -> Vec<&ProjectSnapshot> {
    let mut ranked: Vec<(u64, usize, &ProjectSnapshot)> = snapshot.projects.iter().enumerate()
        .map(|(index, project)| {
            (latest_work_run(snapshot, &project.id).and_then(run_activity_at).unwrap_or(0), index, project)
        })
        .collect();
    ranked.sort_by(|left, right| right.0.cmp(&left.0).then(left.1.cmp(&right.1)));
    ranked.into_iter().take(6).map(|(_, _, project)| project).collect()
}

fn home_row(ui: &mut egui::Ui, row: &HomeRow, open: &mut Option<String>) {
    components::exec_line(ui, |ui| {
        ui.vertical(|ui| {
            ui.label(RichText::new(&row.title).color(theme::TEXT).size(15.).strong());
            ui.label(RichText::new(&row.detail).color(theme::MUTED).size(13.));
        });
        // egui 的水平布局在 cross_align=Center 时会把 frame 撑满剩余可用高度
        // （layout.rs next_frame_ignore_wrap），在 ScrollArea 里这意味着吞掉
        // 其后所有分区的高度。显式给 CTA 一个单行高的子 Ui，保持行紧凑。
        let height = ui.spacing().interact_size.y;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), height),
            egui::Layout::right_to_left(egui::Align::Center),
            |ui| {
                if ui.button(row.cta).clicked() {
                    *open = Some(row.id.clone());
                }
            },
        );
    });
    ui.add_space(6.);
}

/// Editable input and selection only. All document/review/execution facts come from core.
pub struct Projects {
    pub selected: Option<String>,
    /// 方案 A：工作台（收件箱首页）与项目详情的切换。`true` = 首页。
    /// `Default` 保持 `false`，直接构造 `Projects` 的测试仍落在详情视图；
    /// 产品入口（`Workbench`）启动时显式打开首页。
    home: bool,
    /// 左栏“技能”与顶部技能面板的同步状态（只影响按钮文案）。
    skills_open: bool,
    /// 左栏点击“技能”时置位，由 Workbench 取走并切换面板。
    skills_toggle: bool,
    /// 左栏点击“会话”时置位，由 Workbench 取走并切到远程会话页。
    sessions_toggle: bool,
    /// 首页状态条“去待办”按钮 → 待办页（Workbench 消费）。
    todo_toggle: bool,
    /// 首页收件箱点击远程会话条目时置位（run_id），由 Workbench 取走并
    /// 打开会话页且选中该账本行。
    sessions_focus: Option<String>,
    name: String,
    path: String,
    config_path: String,
    review_reasons: BTreeMap<String, String>,
    repair_reason: String,
    /// Unsaved file-plan edit per project id; absent means "show the stored plan".
    plan_edits: BTreeMap<String, String>,
    receipts_view: Vec<(String, String)>,
    output: Option<ProjectActivity>,
    reveal_output: bool,
    /// 待确认删除的项目 id（打开删除确认弹窗）。
    confirm_delete: Option<String>,
    /// 翻页向导当前页（0-3）：详情右侧从长滚动改为四页翻页（2026-12-29 用户反馈③）。
    wizard_page: usize,
    /// 上次推导向导初始页的项目 id；selected 变化时重推一次（open_project 无 snapshot）。
    wizard_seed: Option<String>,
    #[cfg(windows)]
    picker: Option<std::sync::mpsc::Receiver<(String, Option<PathBuf>)>>,
}
impl Default for Projects {
    fn default() -> Self {
        Self { selected: None, home: false, skills_open: false, skills_toggle: false, sessions_toggle: false, todo_toggle: false, sessions_focus: None, name: "新项目".into(), path: String::new(), config_path: String::new(), review_reasons: BTreeMap::new(), repair_reason: String::new(), plan_edits: BTreeMap::new(), receipts_view: Vec::new(), output: None, reveal_output: false, confirm_delete: None, wizard_page: 0, wizard_seed: None, #[cfg(windows)] picker: None }
    }
}

impl Projects {
    /// 打开工作台首页（收件箱）。左栏“工作台”导航与详情页返回按钮共用。
    pub fn open_home(&mut self) {
        self.home = true;
    }
    /// 打开某个项目的详情（方案 B）。
    pub fn open_project(&mut self, project_id: &str) {
        self.selected = Some(project_id.to_owned());
        self.home = false;
        self.path.clear();
        self.repair_reason.clear();
    }
    /// 翻页向导初始页：未确认文档 → 定稿设计；已有任务或执行活动 → 结果；
    /// 其余 → 提交项目。selected 变化时由 show() 调一次（open_project 无 snapshot）。
    fn wizard_initial_page(&self, project: &ProjectSnapshot, snapshot: &AppSnapshot) -> usize {
        let document_ready = project.document.as_ref().is_some_and(|document| document.confirmed);
        if !document_ready { return 0; }
        let has_run = snapshot.runs.iter().any(|view| {
            view.run.template == "project-work-v1" && view.run.detail["project_work"]["project_id"] == project.id
        });
        let live_here = self.output.as_ref().is_some_and(|output| output.project_id == project.id);
        if has_run || live_here { 3 } else { 2 }
    }
    /// 翻页向导导航条：固定在详情滚动区外底部（不随内容滚动）。
    /// 苹果分页栏（2026-12-30 用户反馈「不对称」）：整行水平居中于面板。
    /// egui 流式横排不吃 main_align——用内建 Aligned 容器（上一帧测量尺寸，
    /// 首帧隐形 + discard 重画）做未知尺寸内容的居中。
    fn wizard_nav(&mut self, ui: &mut egui::Ui) {
        self.wizard_page = self.wizard_page.min(NOVICE_WIZARD_PAGES.len() - 1);
        ui.separator();
        egui::Aligned::new(egui::Align2::CENTER_CENTER).show(ui, |ui| {
        ui.horizontal(|ui| {
            if ui.add_enabled(self.wizard_page > 0, egui::Button::new("‹ 上一步")).clicked() {
                self.wizard_page -= 1;
            }
            for (index, label) in NOVICE_WIZARD_PAGES.iter().enumerate() {
                if ui.selectable_label(self.wizard_page == index, format!("{} {label}", index + 1)).clicked() {
                    self.wizard_page = index;
                }
            }
            if ui.add_enabled(self.wizard_page < NOVICE_WIZARD_PAGES.len() - 1, egui::Button::new("下一步 ›")).clicked() {
                self.wizard_page += 1;
            }
            });
        });
    }
    /// Workbench 每帧同步技能面板状态，确保左栏按钮文案与实际面板一致。
    pub fn set_skills_open(&mut self, open: bool) {
        self.skills_open = open;
    }
    /// 左栏“技能”点击：由 Workbench 取走后切换面板。
    pub fn take_skills_toggle(&mut self) -> bool {
        std::mem::take(&mut self.skills_toggle)
    }
    /// 左栏“会话”点击：由 Workbench 取走后切到远程会话页。
    pub fn take_sessions_toggle(&mut self) -> bool {
        std::mem::take(&mut self.sessions_toggle)
    }
    /// 首页状态条“去待办”点击：由 Workbench 取走后切到待办页。
    pub fn take_todo_toggle(&mut self) -> bool {
        std::mem::take(&mut self.todo_toggle)
    }
    /// 首页收件箱远程会话条目的导航目标（run_id）：由 Workbench 取走后
    /// 打开会话页并选中该账本行。
    pub fn take_sessions_focus(&mut self) -> Option<String> {
        std::mem::take(&mut self.sessions_focus)
    }
    /// 离开首页，回到项目详情（有选中项目时）。创建项目与“继续”落点共用。
    pub fn show_detail(&mut self) {
        self.home = false;
    }
    /// 测试接缝：让依赖“打开即详情”的 GUI 用例显式落到项目页。
    #[cfg(test)]
    pub fn show_detail_for_test(&mut self) {
        self.home = false;
    }
    /// 测试接缝：翻页向导的页跳转。paint 类测试直接构造 Projects 快照，
    /// show() 的 seed 推导只认「selected 变化」；这里先吃掉 seed 再设页，
    /// 后续帧不会被重推覆盖。
    #[cfg(test)]
    pub fn force_wizard_page_for_test(&mut self, page: usize) {
        self.wizard_seed = self.selected.clone();
        self.wizard_page = page;
    }
    pub fn begin_live(&mut self, request_id: u64, project_id: String) {
        self.home = false;
        self.selected = Some(project_id.clone());
        self.reveal_output = true;
        self.output = Some(ProjectActivity::new(request_id, project_id, Instant::now(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()));
    }
    pub fn apply_live(&mut self, event: LiveOutputEvent) {
        if let Some(output) = &mut self.output { output.apply(event); }
    }
    /// Hand the "取消运行" click to the workbench so it can flip the live
    /// transport's cancel flag directly (the service loop is blocked).
    pub fn take_cancel_request(&mut self) -> Option<String> {
        self.output.as_mut().and_then(|output| output.take_cancel_request())
    }
    pub fn finish_live(&mut self, request_id: u64, result: &Result<serde_json::Value, ServiceError>) {
        if let Some(output) = &mut self.output { output.finish(request_id, result, Instant::now()); }
    }
    /// The ledger accepted abandoning this project's task, so the slot it held
    /// is released. Only that receipt reopens the session-local submit barrier
    /// an `unknown` receipt closed; a repaint or a re-prepared Worker does not.
    pub fn release_live(&mut self, project_id: &str) {
        if let Some(output) = self.output.as_mut().filter(|output| output.project_id == project_id) { output.mark_abandoned(); }
    }
    fn render_live(&mut self, ui: &mut egui::Ui, project_id: &str, work_run: Option<&RunView>) {
        if self.output.as_ref().is_none_or(|output| output.project_id != project_id) && work_run.is_some() {
            Self::render_output_empty(ui, Some(true));
            return;
        }
        if let Some(output) = self.output.as_mut().filter(|output| output.project_id == project_id) {
            if let Some(view) = work_run {
                output.render_with_published_status(ui, Instant::now(), Some(view.run.status.as_str()));
            } else {
                output.render(ui, Instant::now());
            }
        } else {
            Self::render_output_empty(ui, Some(work_run.is_some()));
        }
    }
    fn render_output_empty(ui: &mut egui::Ui, has_work_run: Option<bool>) {
        components::quiet_section(ui, "模型实时输出（SSE）", |ui| {
            match has_work_run {
                None => { ui.label("新建项目并确认设计文档后，点击“提交项目”；模型正文会在这里逐段显示。"); }
                Some(false) => { ui.label("尚未提交项目。确认设计文档后点击“提交项目”，模型正文会在这里逐段显示。"); }
                Some(true) => {
                    ui.label("本次会话没有该任务的实时正文；不会回放历史输出。");
                    ui.label("请查看下方“结果核对”和“操作回执”；不要重复提交当前任务。");
                }
            }
        });
    }
    /// Materialized artifact files as recorded by the core after admission.
    /// Display-only: the list is the core's committed write log, never a
    /// directory scan of our own.
    fn artifact_files(run: &RunView) -> Vec<String> {
        let mut files: Vec<String> = run.run.detail["artifact_files"].as_array()
            .map(|files| files.iter().filter_map(|file| file.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        files.sort();
        files
    }
    /// The "open the product" affordance. The path is only offered when the
    /// core recorded it and the directory is actually on disk; opening is a
    /// user convenience and never an execution authority.
    fn render_artifact_access(ui: &mut egui::Ui, artifact_dir: Option<&str>, run: &RunView) {
        let Some(path) = artifact_dir else { return; };
        let directory = std::path::Path::new(path);
        if !directory.is_dir() { return; }
        let files = Self::artifact_files(run);
        if !files.is_empty() {
            ui.small(format!("已物化文件（{} 个）：", files.len()));
            for relative in &files {
                let size = std::fs::metadata(directory.join(relative)).ok().map(|meta| meta.len());
                match size {
                    Some(bytes) => ui.label(RichText::new(format!("· {relative}（{bytes} B）")).monospace().small()),
                    None => ui.label(RichText::new(format!("· {relative}")).monospace().small()),
                };
            }
        }
        if ui.button("打开产物目录").clicked() { open_directory(directory); }
    }
    fn render_result_summary(ui: &mut egui::Ui, work_run: Option<&RunView>) {
        ui.strong("结果核对");
        let Some(run) = work_run else {
            ui.label("最终任务结果：尚未返回");
            ui.label("准入状态：尚未形成终态");
            ui.label("产物目录：尚未物化");
            ui.label("回执提示：等待最终任务回执");
            return;
        };
        let status = run.run.status.as_str();
        let artifact_dir = run.run.detail["artifact_dir"].as_str().filter(|path| !path.is_empty());
        match status {
            "done" => {
                ui.label("最终任务结果：完成");
                let admitted = run.run.detail["owner_admission"] == "admitted"
                    && run.run.detail["exit_proof"].is_object()
                    && artifact_dir.is_some();
                if admitted {
                    ui.label("准入状态：已准入");
                    ui.label(format!("产物目录：{}", artifact_dir.expect("checked above")));
                    ui.label("回执提示：核对产物目录和操作回执");
                    Self::render_artifact_access(ui, artifact_dir, run);
                } else {
                    ui.label("准入状态：未准入");
                    ui.label(format!("产物目录：{}", artifact_dir.unwrap_or("尚未物化")));
                    ui.label("回执提示：已返回完成状态但证据不完整，请查看操作回执");
                }
            }
            "failed" => {
                ui.label("最终任务结果：失败");
                ui.label("准入状态：未准入");
                ui.label(format!("产物目录：{}", artifact_dir.unwrap_or("尚未物化")));
                ui.label("回执提示：查看操作回执；不会自动重跑");
            }
            "cancelled" => {
                ui.label("最终任务结果：已取消");
                ui.label("准入状态：未准入");
                ui.label(format!("产物目录：{}", artifact_dir.unwrap_or("尚未物化")));
                ui.label("回执提示：以最终取消回执为准；可直接提交继续未完成步骤（需等旧任务结束）");
            }
            "abandoned" => {
                ui.label("最终任务结果：已放弃");
                ui.label("准入状态：未准入");
                ui.label("产物目录：尚未物化");
                ui.label("回执提示：名额已释放；可直接提交继续未完成步骤（需等旧任务结束）");
            }
            "unknown" => {
                ui.label("最终任务结果：结果未知");
                ui.label("准入状态：未准入");
                ui.label("产物目录：尚未物化");
                ui.label("回执提示：名额保留；不要手动释放或自动重跑");
            }
            _ => {
                ui.label("最终任务结果：尚未返回");
                ui.label("准入状态：尚未形成终态");
                ui.label("产物目录：尚未物化");
                ui.label("回执提示：等待最终任务回执");
            }
        }
    }
    pub fn show(&mut self, ui: &mut egui::Ui, snapshot: &AppSnapshot, pending: &Pending, receipts: &[(String, String)], diagnostics: bool) -> Vec<(String, UiCommand)> {
        let mut commands = Vec::new();
        self.receipts_view = receipts.to_vec();
        #[cfg(windows)]
        if let Some(receiver) = &self.picker {
            match receiver.try_recv() {
                Ok((project_id, path)) => {
                    if self.selected.as_deref() == Some(project_id.as_str()) { if let Some(path) = path { self.path = path.display().to_string(); } }
                    self.picker = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.picker = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.selected.as_ref().is_none_or(|id| !snapshot.projects.iter().any(|p| &p.id == id)) {
            self.selected = snapshot.projects.first().map(|p| p.id.clone());
        }
        // 项目被删除后，清掉指向它的会话内活动与待确认弹窗。
        if self.output.as_ref().is_some_and(|output| !snapshot.projects.iter().any(|p| p.id == output.project_id)) {
            self.output = None;
        }
        if self.confirm_delete.as_ref().is_some_and(|id| !snapshot.projects.iter().any(|p| &p.id == id)) {
            self.confirm_delete = None;
        }
        // 翻页向导：切换选中项目时按项目状态重推初始页（文档未确认→定稿设计，
        // 已有任务/执行活动→结果，其余→提交项目）。
        if self.selected != self.wizard_seed {
            if let Some(project) = snapshot.projects.iter().find(|p| self.selected.as_deref() == Some(&p.id)) {
                self.wizard_page = self.wizard_initial_page(project, snapshot);
            }
            self.wizard_seed = self.selected.clone();
        }
        // File drops are path-only input. Route them to the selected project's
        // editable import field before layout/culling decides which step body
        // is painted; never inspect bytes or dispatch an import implicitly.
        if let Some(path) = ui.ctx().input(|input| input.raw.dropped_files.first().map(|file| file.path().to_path_buf())) {
            if self.selected.is_some() { self.path = path.display().to_string(); }
        }
        // 项目左栏第三轮简化（2026-12-29 用户反馈）：顶栏已直达技能/终端，
        // 左栏不再重复「技能/会话」按钮（take_skills_toggle/take_sessions_toggle
        // 机制保留，终端页的会话列表自足）；导航与新项目入口图标化；
        // 项目行单行化（阶段/进度摘要移到 hover tooltip）。
        egui::Panel::left("project-list").resizable(true).default_size(255.).min_size(200.).show(ui, |ui| {
            ui.add_space(2.);
            ui.horizontal(|ui| {
                if ui.selectable_label(self.home, "⌂ 工作台").clicked() {
                    self.open_home();
                }
                if ui.selectable_label(!self.home, "▦ 项目").clicked() {
                    self.home = false;
                }
            });
            components::hairline(ui);
            ui.add_space(6.);
            // 名称输入 + 两个 painter 图标同排（2026-12-29 用户反馈①②）：
            // ＋ 新建（名字非空可用）、垃圾桶删除（选中详情可用，点击弹确认框）。
            // egui 默认字体缺 ✚ 字形，真机渲染空白——图标一律画笔绘制。
            ui.horizontal(|ui| {
                // 76 = 26×2 图标 + 2×12 item_spacing（2026-12-30 苹果间距 10→12 同步调）：
                // 预留不足会让行溢出，egui 0.37 面板每帧把扩大的 outer_rect 存回
                // 状态 → 左栏每帧膨胀（曾 14px/帧、本次 4px/帧），点击坐标随之漂移。
                let field_width = (ui.available_width() - 76.).max(60.);
                ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("项目名称").desired_width(field_width)
                    .id(egui::Id::new("project-name-input")).margin(egui::Margin::symmetric(12, 12)));
                let waiting = pending.contains("project-create");
                let create_enabled = !self.name.trim().is_empty() && !waiting;
                let create = components::icon_button(ui, "project-create-icon", components::IconKind::Plus, create_enabled,
                    if waiting { "新建中：等待回执" } else { "新建项目" });
                let delete_enabled = !self.home
                    && self.selected.as_deref().is_some_and(|id| snapshot.projects.iter().any(|p| &p.id == id));
                let delete = components::icon_button(ui, "project-delete-icon", components::IconKind::Trash, delete_enabled, "删除项目");
                if create.clicked() && create_enabled {
                    commands.push(("project-create".into(), UiCommand::ProjectCreate { name: self.name.trim().into() }));
                    // 创建成功后直接进入该项目的详情（方案 A 空态指引的落点）。
                    self.home = false;
                }
                if delete.clicked() && delete_enabled {
                    if let Some(id) = self.selected.clone() { self.confirm_delete = Some(id); }
                }
            });
            ui.separator();
            egui::ScrollArea::vertical().id_salt("project-list-scroll").show(ui, |ui| {
                for project in &snapshot.projects {
                    let work_run = snapshot.runs.iter().filter(|view| {
                        view.run.template == "project-work-v1"
                            && view.run.detail["project_work"]["project_id"] == project.id
                    }).max_by_key(|view| view.run.detail["created_at"].as_u64().unwrap_or(0));
                    let activity = self.output.as_ref().filter(|output| output.project_id == project.id);
                    let status = project_list_status(work_run, activity)
                        .map(|status| format!("\n{status}")).unwrap_or_default();
                    let (phase, done_count, total) = if diagnostics {
                        let (_, done) = phase_rail(&project.phase);
                        (phase_label(&project.phase), done.iter().filter(|d| **d).count(), 6)
                    } else {
                        let confirmed = project.document.as_ref().is_some_and(|document| document.confirmed);
                        let phase = match project.document.as_ref() {
                            None => "等待导入设计文档",
                            Some(document) if !document.confirmed => "文档待确认",
                            Some(_) => "文档已确认",
                        };
                        let done_count = 1 + usize::from(confirmed)
                            + usize::from(work_run.is_some_and(|view| view.run.status == "done"));
                        (phase, done_count, 3)
                    };
                    let pinned = project.direct.as_ref().and_then(|progress| progress.pinned_worker.as_deref())
                        .map(|worker| format!("\n钉定 {worker}")).unwrap_or_default();
                    if diagnostics {
                        // 诊断模式保留旧多行行文本（完整信息视图不简化）。
                        if ui.selectable_label(self.selected.as_deref() == Some(&project.id) && !self.home, format!("{}\n{phase}\n已完成 {done_count}/{total} 步{status}{pinned}", project.name)).clicked() {
                            self.open_project(&project.id);
                        }
                        continue;
                    }
                    // 单行「● 名称」：色点编码状态（灰=未开始、橙=需注意、蓝=推进中、绿=完成），
                    // 阶段/进度/钉定摘要放 hover tooltip；窄栏下截断不换行。
                    let dot = if work_run.is_some_and(|view| view.run.status == "done") {
                        theme::OK_GREEN
                    } else if work_run.is_some_and(|view| matches!(view.run.status.as_str(), "failed" | "unknown" | "abandoned")) {
                        theme::WARN
                    } else if activity.is_some() || work_run.is_some() || phase == "文档已确认" {
                        theme::BRAND
                    } else {
                        theme::MUTED
                    };
                    let mut row_text = egui::text::LayoutJob::default();
                    row_text.append("● ", 0., egui::text::TextFormat { font_id: egui::FontId::proportional(13.), color: dot, ..Default::default() });
                    row_text.append(&project.name, 0., egui::text::TextFormat { font_id: egui::FontId::proportional(13.), color: theme::TEXT, ..Default::default() });
                    let row = egui::Button::selectable(self.selected.as_deref() == Some(&project.id) && !self.home, row_text)
                        .wrap_mode(egui::TextWrapMode::Truncate);
                    if ui.add(row).on_hover_text(format!("{phase}\n已完成 {done_count}/{total} 步{status}{pinned}")).clicked() {
                        self.open_project(&project.id);
                    }
                }
                if snapshot.projects.is_empty() { ui.label("先新建项目，再导入已定稿设计。"); }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| {
            let mut detail_scroll = egui::ScrollArea::vertical().id_salt("project-detail-scroll");
            if std::mem::take(&mut self.reveal_output) {
                detail_scroll = detail_scroll.vertical_scroll_offset(0.);
            }
            let show_home = !diagnostics && self.home && !snapshot.projects.is_empty();
            let wizard_open = !diagnostics && !show_home
                && snapshot.projects.iter().any(|p| self.selected.as_deref() == Some(&p.id));
            detail_scroll.show(ui, |ui| {
                if show_home {
                    self.home_page(ui, snapshot);
                } else if let Some(project) = snapshot.projects.iter().find(|p| self.selected.as_deref() == Some(&p.id)) {
                    self.detail(ui, project, snapshot, pending, &mut commands, diagnostics);
                } else {
                    self.welcome(ui);
                    self.render_receipts(ui);
                }
                for error in &snapshot.errors {
                    ui.separator();
                    ui.strong(format!("{}：{}", error.code, error.message));
                    ui.label(format!("下一步：{}", error.next_step));
                }
            });
            // 翻页向导导航条在滚动区外固定底部（2026-12-29 用户反馈③）：
            // 内容换页，导航不滚走。
            if wizard_open {
                self.wizard_nav(ui);
            }
        });
        if let Some(target) = self.confirm_delete.clone() {
            let name = snapshot.projects.iter().find(|p| p.id == target).map(|p| p.name.clone()).unwrap_or_default();
            let mut decision: Option<Option<bool>> = None;
            egui::Modal::new(egui::Id::unique("confirm-delete-project")).show(ui.ctx(), |ui| {
                ui.heading("删除项目");
                ui.label(format!("删除“{name}”：设计文档、文件清单与产物目录一并清除，不可恢复。"));
                ui.label("未结束的任务会挡住删除；强制清空则直接删除并释放名额。")
                    .on_hover_text("暂停并删除：先取消/放弃仍在执行或结果未知的任务；强制清空：不再等待，直接删除。");
                ui.add_space(6.);
                ui.horizontal(|ui| {
                    if ui.button("暂停并删除").clicked() { decision = Some(Some(false)); }
                    if ui.button("强制清空删除").clicked() { decision = Some(Some(true)); }
                    if ui.button("取消删除").clicked() { decision = Some(None); }
                });
            });
            match decision {
                Some(Some(force)) => {
                    self.confirm_delete = None;
                    let key = format!("delete:{target}");
                    if !pending.contains(&key) {
                        commands.push((key, UiCommand::ProjectDelete { project_id: target, force }));
                    }
                }
                Some(None) => { self.confirm_delete = None; }
                None => {}
            }
        }
        // Receipts stay in the project page as a collapsed engineering log so
        // the step column keeps only actionable content.
        commands
    }
    /// Empty state: the novice's first screen names the one thing to do now.
    /// The create form itself lives only in the left rail (single widget id);
    /// this card duplicates no control, it orients and points there.
    fn welcome(&mut self, ui: &mut egui::Ui) {
        components::page_header(ui, "欢迎使用 agentranch", "从定稿设计文档开始：系统拆分并真实执行，你负责审核与验收。");
        components::section(ui, "第 1 步 · 新建项目", |ui| {
            ui.label(step_intro(0));
            ui.label(RichText::new("现在做：在左侧填项目名称，点 + 图标新建项目").color(theme::BRAND));
        });
        Self::render_output_empty(ui, None);
    }
    /// 方案 A：工作台首页。四个只读分区全部由快照派生，行内按钮只做导航
    /// （打开项目），不派发任何 `UiCommand`。
    fn home_page(&mut self, ui: &mut egui::Ui, snapshot: &AppSnapshot) {
        components::page_header(ui, "工作台", "先处理需要您的事项；排队与会话明细在待办页。");
        let mut action_rows = Vec::new();
        let mut running_rows = Vec::new();
        for project in &snapshot.projects {
            let run = latest_work_run(snapshot, &project.id);
            if let Some(row) = home_action_row(project, run) {
                action_rows.push(row);
            } else if let Some(row) = home_running_row(project, run, snapshot) {
                running_rows.push(row);
            }
        }
        // 三 tile 压缩为一行状态条；执行中/排队/会话事件的明细归待办页（跳转按钮），
        // 会话本体归终端页——首页不再投影远程会话。
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("待确认 {} · 执行中 {} · 排队 {}",
                action_rows.len(), running_rows.len(), snapshot.queued_projects.len()))
                .color(theme::TEXT).size(13.));
            if ui.button("去待办").clicked() {
                self.todo_toggle = true;
            }
        });
        let mut open: Option<String> = None;
        components::quiet_section(ui, "需要您处理", |ui| {
            if action_rows.is_empty() {
                ui.label(RichText::new("当前没有需要您处理的事项。").color(theme::MUTED));
            }
            for row in &action_rows {
                home_row(ui, row, &mut open);
            }
        });
        components::quiet_section(ui, "最近项目", |ui| {
            ui.horizontal_wrapped(|ui| {
                for project in recent_projects(snapshot) {
                    let label = format!("{} · {}", project.name, short_phase(project));
                    if ui.button(label).clicked() {
                        open = Some(project.id.clone());
                    }
                }
            });
        });
        if let Some(project_id) = open {
            self.open_project(&project_id);
        }
    }
    fn render_receipts(&self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("操作回执")
            .default_open(false)
            .id_salt("project-receipts")
            .show(ui, |ui| {
                for (title, detail) in &self.receipts_view {
                    egui::CollapsingHeader::new(title).default_open(true).show(ui, |ui| { ui.add(egui::Label::new(RichText::new(detail).monospace()).wrap()); });
                }
            });
    }

    fn detail_novice(&mut self, ui: &mut egui::Ui, project: &ProjectSnapshot, snapshot: &AppSnapshot, pending: &Pending, commands: &mut Vec<(String, UiCommand)>) {
        // Apple 式窄内容列（2026-12-30 用户反馈「整个页面看起来不对称」）：
        // 标题、状态行、五步轨、向导四页与回执全部收进居中的 ~760px 列。
        theme::centered(ui, 760., |ui| self.detail_novice_body(ui, project, snapshot, pending, commands));
    }
    fn detail_novice_body(&mut self, ui: &mut egui::Ui, project: &ProjectSnapshot, snapshot: &AppSnapshot, pending: &Pending, commands: &mut Vec<(String, UiCommand)>) {
        let id = &project.id;
        let document_ready = project.document.as_ref().is_some_and(|document| document.confirmed);
        ui.horizontal_wrapped(|ui| {
            // 返回改画笔图标（2026-12-30 苹果式图标化：次要导航纯图标+悬停）。
            if components::icon_button(ui, "back-to-home-icon", components::IconKind::Back, true, "返回工作台").clicked() {
                self.open_home();
            }
            ui.label(RichText::new(&project.name).color(theme::TEXT).size(22.).strong());
            theme::pill(ui, &short_phase(project), if document_ready { theme::OK_GREEN } else { theme::WARN });
            // 删除入口已移到左栏垃圾桶图标（2026-12-29 用户反馈②）；头部不再放第二个入口。
        });
        let work_run = snapshot.runs.iter().filter(|run| {
            run.run.template == "project-work-v1"
                && run.run.detail["project_work"]["project_id"] == project.id
                && project.document.as_ref().is_some_and(|document| {
                    let run_document = &run.run.detail["project_work"]["document"];
                    document.confirmed && (run_document.is_null()
                        || (run_document["version"] == document.version
                            && run_document["sha256"] == document.sha256))
                })
        }).max_by_key(|run| run.run.detail["created_at"].as_u64().unwrap_or(0));
        let progress = project.direct.as_ref();
        let has_unfinished_progress = progress.is_some_and(|progress| {
            progress.active.is_some() || progress.pending_save.is_some() || !progress.finished()
        });
        let active_work = work_run.is_some_and(|run| !agentranch::core::store::is_terminal_status(&run.run.status));
        // B6: the gate is project-scoped — another project's active run only
        // occupies its machine; this project may submit to a free one or queue.
        let worker_gate = WorkerSubmitGate::for_project(snapshot, pending, Some(id));
        let pinned_worker = progress.and_then(|progress| progress.pinned_worker.clone());
        let queued_here = snapshot.queued_projects.iter().any(|queued| queued == id);
        let any_live_task = self.output.as_ref().is_some_and(|output| {
            output.task_status.as_deref().is_none_or(|status| status == "unknown")
        });
        let resumable = work_run.is_some_and(|run| matches!(run.run.status.as_str(), "abandoned" | "cancelled"));
        // §6.1: old projects confirmed before the file plan existed get the same
        // deterministic proposal the core would generate at submit time.
        let display_plan = if project.plan.is_empty() {
            project.document.as_ref().filter(|document| document.confirmed)
                .map(|document| agentranch::core::direct_work::propose_plan(&document.text))
                .unwrap_or_default()
        } else {
            project.plan.clone()
        };
        let plan_ok = plan_valid(&display_plan);
        let can_submit = matches!(worker_gate, WorkerSubmitGate::Ready | WorkerSubmitGate::Occupied)
            && document_ready
            && plan_ok
            && !any_live_task
            && !queued_here
            && progress.is_none_or(|progress| progress.pending_save.is_none())
            && (work_run.is_none() || resumable || (has_unfinished_progress && work_run.is_some_and(|run| run.run.status == "done")));
        let can_restore = document_ready && progress.is_some_and(|progress| progress.pending_save.is_some())
            && !any_live_task && (work_run.is_none() || resumable || work_run.is_some_and(|run| run.run.status == "done"));

        // One compact status line instead of three stat cards: keeps the
        // current action above the fold.
        let (worker_value, worker_tone) = match worker_gate {
            WorkerSubmitGate::Ready => ("已连接", theme::OK_GREEN),
            WorkerSubmitGate::Preparing | WorkerSubmitGate::Submitting => ("准备中", theme::WARN),
            WorkerSubmitGate::Unknown | WorkerSubmitGate::Occupied => ("名额占用", theme::WARN),
            WorkerSubmitGate::SessionExpired => ("会话超时", theme::WARN),
            _ => ("未就绪", theme::MUTED),
        };
        // B6 归属：钉定是持久事实（进度检查点落盘），显示机名而不是笼统的连接态。
        let worker_label = match &pinned_worker {
            Some(worker) => format!("{worker}（钉定）"),
            None => worker_value.to_string(),
        };
        let (task_value, task_tone) = match work_run.map(|run| run.run.status.as_str()) {
            None => ("未提交", theme::MUTED),
            Some("done") => ("已完成", theme::OK_GREEN),
            Some("failed") => ("失败", theme::WARN),
            Some("cancelled") => ("已取消", theme::MUTED),
            Some("abandoned") => ("已放弃", theme::MUTED),
            Some("unknown") => ("结果未知", theme::WARN),
            Some(_) => ("执行中", theme::BRAND),
        };
        ui.horizontal_wrapped(|ui| {
            let doc_label = if document_ready { "已确认" } else if project.document.is_some() { "待确认" } else { "待导入" };
            ui.label(RichText::new(format!("设计文档：{doc_label}")).color(if document_ready { theme::OK_GREEN } else { theme::WARN }).size(13.));
            ui.label(RichText::new("·").color(theme::MUTED));
            ui.label(RichText::new(format!("Worker：{worker_label}")).color(worker_tone).size(13.));
            ui.label(RichText::new("·").color(theme::MUTED));
            ui.label(RichText::new(format!("当前任务：{task_value}")).color(task_tone).size(13.));
        });
        ui.add_space(6.);
        // 单列流第一条：novice 五步进度轨（遗留向导词不进 novice 页；
        // 六步轨保留在诊断视图）。
        novice_rail_block(ui, &project.phase);
        ui.add_space(6.);

        // 方案 B：唯一焦点 = 现在该做什么。文案与原“进度”区完全一致，
        // 只是提到进度条上方的执行线里，动作按钮仍留在各自步骤区（唯一主色）。
        let now_text = if !document_ready {
            "现在做：导入设计文档，核对内容后确认上传版本"
        } else if !plan_ok {
            "现在做：修正文件清单路径（每行一个文件，1–8 个）"
        } else if any_live_task || active_work {
            "现在做：任务执行中或结果未知；查看运行详情，不会自动重跑"
        } else if resumable {
            "现在做：点“提交项目”从未完成步骤继续（旧任务未结束时最多等 750 秒）"
        } else if has_unfinished_progress {
            "现在做：继续开发剩余步骤（已完成的不重跑）"
        } else if work_run.is_some() {
            "现在做：查看结果与操作回执（完成版本不自动重跑）"
        } else if worker_gate != WorkerSubmitGate::Ready {
            worker_gate.blocking_guidance()
        } else {
            "现在做：确认 Worker 状态后点“提交项目”"
        };
        components::exec_line(ui, |ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("现在做").color(theme::MUTED).size(12.).strong());
                ui.label(RichText::new(now_text).color(theme::BRAND).size(16.));
            });
        });
        ui.add_space(6.);

        // 翻页向导（2026-12-29 用户反馈③）：一页一个焦点，导航条在滚动区外底部。
        // 全局头部（标题/状态行/五步轨/现在做）每页都在；非当前页的 section 不渲染。
        match self.wizard_page.min(NOVICE_WIZARD_PAGES.len() - 1) {
            0 => {
                // The current step's controls come right under “现在做” so the main
                // action stays above the fold.
                components::quiet_section(ui, "定稿设计", |ui| {
                    self.step_body(ui, 1, project, pending, commands);
                });
            }
            1 => {
                // §6.1: the file plan is the step list. Each step writes exactly one
                // planned file; paths are fixed before execution starts.
                components::quiet_section(ui, "文件清单（每步只写一个文件）", |ui| {
                    if !document_ready {
                        ui.label(RichText::new("先确认设计文档，再来填写文件清单。").color(theme::MUTED));
                        return;
                    }
                    let progress = project.direct.as_ref();
                if display_plan.is_empty() {
                    ui.label(RichText::new("每行填一个文件路径：").color(theme::MUTED));
                }
                ui.horizontal_wrapped(|ui| {
                    for (index, step) in display_plan.iter().enumerate() {
                        let invalid = agentranch::core::direct_work::validate_plan_path(&step.path).is_err();
                        if index > 0 { ui.label(RichText::new("·").color(theme::MUTED)); }
                        ui.label(RichText::new(format!("{}. {}", index + 1, step.path))
                            .color(if invalid { theme::WARN } else { theme::TEXT }));
                        ui.small(RichText::new(plan_step_status(progress, index,
                            work_run.map(|run| run.run.status.as_str()))).color(theme::MUTED));
                    }
                });
                for (index, step) in display_plan.iter().enumerate() {
                    if let Some(step) = progress.and_then(|progress| progress.completed.get(index)) {
                        if step.evidence.as_ref().is_some_and(|evidence| evidence.repaired) {
                            ui.small(RichText::new("已修复 JSON 转义").color(theme::WARN));
                        }
                        if !step.static_references.is_empty() {
                            ui.label(RichText::new(format!("静态引用未解析：{}", step.static_references.join("、")))
                                .color(theme::WARN));
                        }
                    }
                }
                let can_edit = progress.is_none_or(|progress| {
                    progress.completed.is_empty() && progress.active.is_none()
                        && progress.pending_save.is_none() && progress.failed.is_none()
                });
                if can_edit {
                    let mut buffer = self.plan_edits.get(id).cloned().unwrap_or_else(|| {
                        display_plan.iter().map(|step| step.path.clone()).collect::<Vec<_>>().join("\n")
                    });
                    ui.add_space(4.);
                    // .id()（而非 id_salt）：显式 Id 原样生效，测试可 ctx.read_response 读回；
                    // id_salt 会被 make_persistent_id 与父 Ui id 混合，测试猜不到。
                    let response = ui.add(egui::TextEdit::multiline(&mut buffer).id(egui::Id::new("plan-input"))
                        .hint_text("每行一个路径，例如：\nreadme.md\nsrc/main.py")
                        .desired_rows(display_plan.len().max(5)).desired_width(f32::INFINITY)
                        .margin(egui::Margin::symmetric(12, 12)));
                    if response.changed() {
                        self.plan_edits.insert(id.clone(), buffer.clone());
                    }
                    let paths: Vec<String> = buffer.lines().map(str::trim)
                        .filter(|line| !line.is_empty()).map(str::to_owned).collect();
                    let paths_valid = (1..=agentranch::core::direct_work::MAX_STEPS).contains(&paths.len()) && {
                        let mut seen = std::collections::BTreeSet::new();
                        paths.iter().all(|path| agentranch::core::direct_work::validate_plan_path(path).is_ok()
                            && seen.insert(path.to_ascii_lowercase()))
                    };
                    if !paths_valid {
                        ui.label(RichText::new("路径不合法：悬停查看规则。").color(theme::WARN))
                            .on_hover_text("需要 1–8 个合法且不重复的路径：字母数字和 . _ -，可用 / 分目录，不能以 / 开头。");
                    }
                    action(ui, pending, commands, "保存文件清单", paths_valid,
                        &format!("project:{id}:plan"), format!("plan-save:{id}"),
                        UiCommand::ProjectPlanSet { project_id: id.clone(), paths });
                }
            });
            }
            2 => {
                components::quiet_section(ui, "项目提交", |ui| {
            // §6.4 文档中途被改: the submission stays on its pinned version.
            if project.newer_document {
                ui.label(RichText::new("文档有新版本：本次仍用提交时版本。").color(theme::WARN))
                    .on_hover_text("新版本只用于新的提交。");
            }
            if queued_here {
                ui.label(RichText::new("已排队：等待空闲名额自动开始。").color(theme::WARN))
                    .on_hover_text("钉定的电脑不会换机。");
            }
            if work_run.is_none() && can_submit {
                if worker_gate == WorkerSubmitGate::Occupied {
                    ui.label("名额已占用：提交后自动排队，有空位即开始。");
                } else {
                    ui.label("Worker 已连接，可提交项目。")
                        .on_hover_text("使用已确认的上传版本提交到当前 Worker。");
                }
            } else if active_work || any_live_task {
                ui.label("任务执行中或结果未知，暂不能再次提交。");
            } else if resumable {
                ui.label("该任务已放弃或取消，Worker 名额已释放；提交从未完成步骤继续（旧任务未结束时最多等 750 秒）。");
            } else if has_unfinished_progress {
                ui.label("继续开发：不会重跑已完成步骤。");
            } else if work_run.is_some() {
                if work_run.is_some_and(|run| run.can_retry) {
                    ui.label("本项目已有可安全重试的失败步骤；只重试当前步骤，不会自动重跑未知任务。");
                } else {
                    ui.label("该文档版本已有结果；已完成步骤不会重复派工。");
                }
            } else if worker_gate != WorkerSubmitGate::Ready {
                ui.label(worker_gate.blocking_guidance());
            } else {
                ui.label("完成 Worker 准备并确认上传版本后，才能提交项目。");
            }
            action_step(ui, pending, commands, if resumable { "继续未完成步骤" } else if has_unfinished_progress { "继续开发" } else { "提交项目" }, can_submit, true, &format!("project:{id}:work-submit"), format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
            if can_restore && ui.button("恢复本机已准入产物").clicked() {
                commands.push((format!("restore-artifacts:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() }));
            }
            });
            // Recovery path for a slot that the ledger still holds. Without this a
            // novice can be stuck: submission is disabled and re-preparing the
            // Worker is refused until the slot is released.
            if let Some(run) = work_run {
            let status = run.run.status.as_str();
            let retry_safe = run.run.detail.get("retry_safe").and_then(|value| value.as_bool()).unwrap_or(false);
            if run.can_retry {
                components::quiet_section(ui, "任务恢复", |ui| {
                    // 图标化+悬停（2026-12-30 苹果式图标化）："已有精确退出证据" 的
                    // 解释常驻句收进图标悬停。
                    if components::icon_button(ui, "retry-project-icon", components::IconKind::Retry, true, "重试项目：新建 attempt，不重放旧结果").clicked() {
                        commands.push((format!("retry:{}", run.run.id), UiCommand::Retry { run_id: run.run.id.clone(), attempt: run.run.attempt }));
                    }
                });
            } else if run.can_abandon && (matches!(status, "unknown" | "cancel_pending")
                || (matches!(status, "failed" | "cancelled") && !retry_safe))
            {
                components::quiet_section(ui, "任务恢复", |ui| {
                    ui.label(if status == "unknown" {
                        "任务结果未知，名额仍占用。"
                    } else {
                        "任务已终止，名额尚未释放。"
                    });
                    // 文案精简（2026-12-30）：按钮留破坏性主确认词，细节收悬停。
                    if ui.button("放弃任务")
                        .on_hover_text("确认不再需要结果后释放名额；系统不会自动重跑未知任务，未结束任务会挡住删除。")
                        .clicked() {
                        commands.push((format!("abandon:{}", run.run.id), UiCommand::RunAbandon {
                            run_id: run.run.id.clone(),
                            reason: "用户在项目页放弃占用名额的任务".into(),
                            force: true,
                            query_message_id: None,
                        }));
                    }
                });
            }
        }
            if project.project_path.is_empty() || project.product_path.is_empty() {
                components::quiet_section(ui, "项目目录", |ui| {
                    // 图标化+悬停（2026-12-30）："旧项目缺受管目录" 解释句收进悬停；
                    // pending 语义与左栏 ＋ 图标同构（灰显 + 悬停变等待文案）。
                    let waiting = pending.contains(&format!("refresh:{id}"));
                    let refresh = components::icon_button(ui, "refresh-project-icon", components::IconKind::Refresh, !waiting,
                        if waiting { "刷新中：等待回执" } else { "刷新项目：准备并校验本机受管目录，不启动开发" });
                    if refresh.clicked() && !waiting {
                        commands.push((format!("refresh:{id}"), UiCommand::ProjectRefresh { project_id: id.clone() }));
                    }
                });
            }
            }
            _ => {
                // 运行详情折叠层：SSE 实时输出收进折叠；默认展开仅当有活跃任务或结果未知。
                egui::CollapsingHeader::new("运行详情")
                    .id_salt(("project-run-details", id))
                    .default_open(any_live_task || active_work)
                    .show(ui, |ui| self.render_live(ui, id, work_run));
                // 产物与结果核对自成一区（结果摘要自“项目提交”移出）。
                components::quiet_section(ui, "产物", |ui| {
                    Self::render_result_summary(ui, work_run);
                });
            }
        }
        self.render_receipts(ui);
    }

    /// The six wizard step cards: completed steps collapse into one-line
    /// summaries, the current step expands into the primary card with its main
    /// button highlighted, later steps stay visible but dimmed with their
    /// (gated) controls still registered every frame. This is retained for
    /// 高级 · 本地诊断 only.
    fn detail(&mut self, ui: &mut egui::Ui, project: &ProjectSnapshot, snapshot: &AppSnapshot, pending: &Pending, commands: &mut Vec<(String, UiCommand)>, diagnostics: bool) {
        if !diagnostics {
            self.detail_novice(ui, project, snapshot, pending, commands);
            return;
        }
        let id = &project.id;
        ui.heading(&project.name);
        ui.label(RichText::new(format!("当前阶段：{}", phase_label(&project.phase))).color(theme::BRAND));
        let (current, done) = phase_rail(&project.phase);
        // Compact progress rail for glanceability; markers derive from the
        // persisted phase only and never gate anything.
        ui.add_space(2.);
        rail_block(ui, &project.phase);
        // Blockers sit directly under the rail: they explain why the current
        // step cannot proceed right now, before any step detail.
        for reason in &project.blockers {
            ui.add_space(3.);
            egui::Frame::group(ui.style())
                .fill(egui::Color32::from_rgb(253, 246, 233))
                .stroke(egui::Stroke::new(1., theme::WARN))
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width() * 0.9);
                    ui.strong(RichText::new("⚠ 需要处理").color(theme::WARN));
                    ui.add(egui::Label::new(reason).wrap());
                });
        }
        // Advanced disclosures sit directly under the rail (above the step
        // column): engineering detail the novice never needs, always reachable
        // without scrolling regardless of the current step's card height.
        if diagnostics || project.project_path.is_empty() || project.product_path.is_empty() {
            if diagnostics && (project.project_path.is_empty() || project.product_path.is_empty()) {
                ui.horizontal_wrapped(|ui| {
                    ui.label("旧项目目录尚未准备：");
                    if ui.button("刷新项目").clicked() {
                        commands.push((format!("refresh:{id}"), UiCommand::ProjectRefresh { project_id: id.clone() }));
                    }
                });
            }
            egui::CollapsingHeader::new("项目与产物目录")
                .id_salt(("project-directories", id))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(format!("项目目录：{}", if project.project_path.is_empty() { "尚未准备目录" } else { &project.project_path })).wrap());
                    ui.add(egui::Label::new(format!("产物目录：{}", if project.product_path.is_empty() { "尚未准备目录" } else { &project.product_path })).wrap());
                    ui.small("目录存在不代表已生成产物或开发完成。");
                    ui.small("刷新项目会由后台准备或校验受管目录；旧项目首次刷新可能创建目录，不启动开发。");
                    action(ui, pending, commands, "刷新项目", true, &format!("project:{id}:refresh"), format!("refresh:{id}"), UiCommand::ProjectRefresh { project_id: id.clone() });
                });
            egui::CollapsingHeader::new("执行依赖配置")
                .id_salt("project-config")
                .show(ui, |ui| {
                    ui.label("配置文件路径（由后台读取，不自动启动任务）");
                    // .id()：显式 Id 原样生效，测试可 read_response 读回；全宽 + 12px
                    // 内边距与其它输入同构（2026-12-29 次要表面收尾）。
                    ui.add(egui::TextEdit::singleline(&mut self.config_path).id(egui::Id::new("config-path-input")).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(12, 12)));
                    action(ui, pending, commands, "加载执行配置", !self.config_path.trim().is_empty(), "project-configure", "project-configure".into(), UiCommand::ProjectConfigure { config_path: PathBuf::from(self.config_path.trim()) });
                });
        }
        if !diagnostics {
            let work_run = snapshot.runs.iter().filter(|run| {
                run.run.template == "project-work-v1"
                    && run.run.detail["project_work"]["project_id"] == project.id
            }).max_by_key(|run| run.run.detail["created_at"].as_u64().unwrap_or(0));
            let active_work = work_run.is_some_and(|run| !matches!(run.run.status.as_str(), "done" | "failed" | "cancelled" | "abandoned"));
            let can_submit = snapshot.gateways.iter().any(|gateway| gateway.preflight_passed)
                && project.document.as_ref().is_some_and(|document| document.confirmed)
                && project.direct.as_ref().is_none_or(|progress| progress.pending_save.is_none())
                && !active_work;
            ui.add_space(6.);
            theme::card(ui, |ui| {
                ui.strong(RichText::new("项目提交").color(theme::BRAND).size(19.));
                if let Some(run) = work_run {
                    match run.run.status.as_str() {
                        "done"
                            if run.run.detail["owner_admission"] == "admitted"
                                && run.run.detail["exit_proof"].is_object()
                                && run.run.detail["artifact_dir"].as_str().is_some_and(|path| !path.is_empty()) => {
                            ui.label("已收到并准入远端结果。");
                            if let Some(path) = run.run.detail["artifact_dir"].as_str() {
                                ui.label("已物化项目产物，可在本机目录查看。");
                                ui.small(format!("产物目录：{path}"));
                            }
                        }
                        "unknown" => { ui.label("远端任务结果未知；尚无可准入终态，系统保留名额且不会自动重跑。"); }
                        _ => { ui.label("远端任务执行中；尚未收到可准入的终态证据。"); }
                    }
                } else if can_submit {
                    ui.label("Worker 已连接，可提交项目。")
                        .on_hover_text("使用已确认的上传版本提交到当前 Worker。");
                } else {
                    ui.label("完成 Worker 准备并确认上传版本后，才能提交项目。");
                }
                action_step(ui, pending, commands, "提交项目", can_submit, true, &format!("project:{id}:work-submit"), format!("work-submit:{id}"), UiCommand::ProjectWorkSubmit { project_id: id.clone() });
                ui.small("提交使用系统保存的确认文档；不会要求 Worker、Gateway 或原文件路径。");
            });
        }
        self.render_receipts(ui);
        // Step cards.
        ui.add_space(4.);
        for step in 0..6 {
            if step != current && done[step] {
                // Completed step: one-line summary, expandable for its record.
                ui.add_space(3.);
                egui::CollapsingHeader::new(format!("✓ {} · 已完成", rail_step_name(step)))
                    .id_salt(("step-done", id, step))
                    .default_open(false)
                    .show(ui, |ui| self.step_body(ui, step, project, pending, commands));
            } else if step == current {
                // The primary card: what the user should act on right now.
                ui.add_space(6.);
                theme::card(ui, |ui| {
                    ui.set_min_width(ui.available_width() * 0.95);
                    ui.strong(RichText::new(format!("第 {} 步 · {}", step + 1, rail_step_name(step))).color(theme::BRAND).size(19.));
                    ui.label(step_intro(step));
                    ui.add_space(2.);
                    self.step_body(ui, step, project, pending, commands);
                    ui.add_space(2.);
                    ui.label(RichText::new(rail_now(&project.phase)).color(theme::BRAND));
                });
            } else {
                // Later step: compact dimmed row — intro plus the gated controls
                // (still registered every frame so disabled gates stay observable).
                ui.add_space(3.);
                theme::card(ui, |ui| {
                    ui.set_min_width(ui.available_width() * 0.95);
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(RichText::new(format!("○ 第 {} 步 · {}", step + 1, rail_step_name(step))).weak().size(16.));
                        ui.label(RichText::new(step_intro(step)).weak().small());
                    });
                    self.step_controls(ui, step, project, pending, commands);
                });
            }
        }
    }
    /// Controls for one wizard step. Every gate comes from the core snapshot;
    /// this layer only lays out and registers the (possibly disabled) buttons.
    fn step_body(&mut self, ui: &mut egui::Ui, step: usize, project: &ProjectSnapshot, pending: &Pending, commands: &mut Vec<(String, UiCommand)>) {
        let id = &project.id;
        let primary = step == phase_rail(&project.phase).0;
        match step {
            0 => {} // Creation lives in the left rail and the welcome card.
            1 => {
                // Document import + confirmation of the uploaded version.
                ui.strong("定稿设计文档");
                if let Some(document) = project.document.as_ref().filter(|document| document.confirmed) {
                    ui.label(format!("U{} · {} · 已确认", document.version, document.filename));
                    return;
                }
                ui.small(RichText::new(".md / .txt ≤ 256 KiB；也可以直接把文件拖进窗口").color(theme::MUTED))
                    .on_hover_text("UTF-8 编码；超过 256 KiB 的文件会被拒绝。");
                // .id()：显式 Id 原样生效，测试可 ctx.read_response 读回（id_salt 会被持久化混合）。
                ui.add(egui::TextEdit::singleline(&mut self.path).id(egui::Id::new("doc-path-input"))
                    .hint_text("设计文档路径（或把文件拖进窗口）").desired_width(f32::INFINITY)
                    .margin(egui::Margin::symmetric(12, 12)));
                ui.horizontal_wrapped(|ui| {
                    #[cfg(windows)]
                    {
                        // 图标化（2026-12-30 苹果式：文件选择是工具动作，纯图标+悬停）。
                        let picking = self.picker.is_some();
                        let pick = components::icon_button(ui, "pick-document-icon", components::IconKind::Folder, !picking,
                            if picking { "正在等待文件选择…" } else { "选择设计文件…" });
                        if pick.clicked() && !picking {
                            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                            self.picker = Some(receiver);
                            let project_id = id.clone();
                            let ctx = ui.ctx().clone();
                            std::thread::spawn(move || { let path = pick_document(); let _ = sender.send((project_id, path)); ctx.request_repaint(); });
                        }
                    }
                    action_step(ui, pending, commands, "导入设计文档", !self.path.trim().is_empty(), primary, &format!("project:{id}:import"), format!("import:{id}"), UiCommand::ProjectImport { project_id: id.clone(), path: PathBuf::from(self.path.trim()) });
                });
                if let Some(document) = &project.document {
                    ui.label(format!("上传版本 U{} · {} · 待确认", document.version, document.filename));
                    ui.small(format!("SHA-256：{}", document.sha256));
                    egui::ScrollArea::vertical().id_salt(("document-preview", id, document.version)).max_height(110.).show(ui, |ui| {
                        ui.add(egui::Label::new(&document.text).wrap());
                    });
                    action_step(ui, pending, commands, "确认此上传版本", project.can_confirm, primary, &format!("project:{id}:confirm:{}", document.version), format!("confirm:{id}:{}", document.version), UiCommand::ProjectConfirm { project_id: id.clone(), version: document.version, sha256: document.sha256.clone() });
                } else { ui.label("尚未导入文档。"); }
            }
            2 => {
                ui.strong("逐项审核任务");
                action_step(ui, pending, commands, "按已确认上传版拆分任务", project.can_split, primary, &format!("project:{id}:split"), format!("split:{id}"), UiCommand::ProjectSplit { project_id: id.clone() });
                if project.tasks.is_empty() { ui.label("暂无拆分任务。未执行拆分，或执行依赖尚未就绪；不会用固定样例代替。"); }
                for task in &project.tasks {
                    ui.add_space(2.);
                    theme::card(ui, |ui| {
                        ui.strong(format!("{} · {}", task.title, task.review));
                        ui.label(&task.description);
                        ui.label(format!("验收标准：{}", task.acceptance));
                        if let Some(reason) = &task.reason { ui.label(format!("已提交原因：{reason}")); }
                        let reason = self.review_reasons.entry(format!("{id}:{}", task.id)).or_default();
                        ui.label("驳回原因");
                        ui.text_edit_multiline(reason);
                        ui.horizontal_wrapped(|ui| {
                            action(ui, pending, commands, "审核通过", task.review != "approved", &format!("project:{id}:task:{}:approve", task.id), format!("review:{id}:{}", task.id), UiCommand::TaskReview { project_id: id.clone(), task_id: task.id.clone(), approve: true, reason: String::new() });
                            action(ui, pending, commands, "驳回此项", !reason.trim().is_empty(), &format!("project:{id}:task:{}:reject", task.id), format!("review:{id}:{}", task.id), UiCommand::TaskReview { project_id: id.clone(), task_id: task.id.clone(), approve: false, reason: reason.trim().into() });
                            action(ui, pending, commands, "仅重做此项", task.review == "rejected", &format!("project:{id}:task:{}:redo", task.id), format!("redo:{id}:{}", task.id), UiCommand::TaskRedo { project_id: id.clone(), task_id: task.id.clone() });
                        });
                    });
                }
                ui.label("全部任务审核通过后，只解锁手动开始；不会自动进入开发。");
                Self::action_list(ui, project);
            }
            3 => {
                ui.strong("开发");
                action_step(ui, pending, commands, "手动开始开发", project.can_start, primary, &format!("project:{id}:start"), format!("start-project:{id}"), UiCommand::ProjectStart { project_id: id.clone() });
                ui.label("等待执行记录回传（不自动进入下一步）。");
                Self::action_list(ui, project);
            }
            4 => {
                ui.strong("独立测试与返修");
                action_step(ui, pending, commands, "运行独立测试", project.can_test, primary, &format!("project:{id}:test"), format!("test:{id}"), UiCommand::ProjectTest { project_id: id.clone() });
                ui.label("返修原因（测试未通过时必须显式发起返修，之后再复测）");
                ui.text_edit_multiline(&mut self.repair_reason);
                action_step(ui, pending, commands, "提交返修", project.can_repair && !self.repair_reason.trim().is_empty(), primary, &format!("project:{id}:repair"), format!("repair:{id}"), UiCommand::ProjectRepair { project_id: id.clone(), reason: self.repair_reason.trim().into() });
                Self::action_list(ui, project);
            }
            _ => {
                ui.strong("人工验收");
                action_step(ui, pending, commands, "人工验收通过", project.can_accept, primary, &format!("project:{id}:accept"), format!("accept:{id}"), UiCommand::ProjectAccept { project_id: id.clone() });
                Self::action_list(ui, project);
            }
        }
    }
    /// Compact controls-only row for later (not-yet-current) steps: registers
    /// the same gated buttons so their disabled state stays observable without
    /// the full step body's height.
    fn step_controls(&mut self, ui: &mut egui::Ui, step: usize, project: &ProjectSnapshot, pending: &Pending, commands: &mut Vec<(String, UiCommand)>) {
        let id = &project.id;
        let primary = false; // never the primary control outside the current step
        ui.horizontal_wrapped(|ui| {
            match step {
                1 => {
                    action_step(ui, pending, commands, "导入设计文档", !self.path.trim().is_empty(), primary, &format!("project:{id}:import"), format!("import:{id}"), UiCommand::ProjectImport { project_id: id.clone(), path: PathBuf::from(self.path.trim()) });
                    if let Some(document) = &project.document {
                        action_step(ui, pending, commands, "确认此上传版本", project.can_confirm, primary, &format!("project:{id}:confirm:{}", document.version), format!("confirm:{id}:{}", document.version), UiCommand::ProjectConfirm { project_id: id.clone(), version: document.version, sha256: document.sha256.clone() });
                    }
                }
                2 => {
                    action_step(ui, pending, commands, "按已确认上传版拆分任务", project.can_split, primary, &format!("project:{id}:split"), format!("split:{id}"), UiCommand::ProjectSplit { project_id: id.clone() });
                }
                3 => {
                    action_step(ui, pending, commands, "手动开始开发", project.can_start, primary, &format!("project:{id}:start"), format!("start-project:{id}"), UiCommand::ProjectStart { project_id: id.clone() });
                }
                4 => {
                    action_step(ui, pending, commands, "运行独立测试", project.can_test, primary, &format!("project:{id}:test"), format!("test:{id}"), UiCommand::ProjectTest { project_id: id.clone() });
                }
                _ => {
                    action_step(ui, pending, commands, "人工验收通过", project.can_accept, primary, &format!("project:{id}:accept"), format!("accept:{id}"), UiCommand::ProjectAccept { project_id: id.clone() });
                }
            }
        });
    }
    fn action_list(ui: &mut egui::Ui, project: &ProjectSnapshot) {
        if project.actions.is_empty() { ui.label("还没有执行记录。未执行不等于完成。"); }
        for a in &project.actions {
            ui.add_space(2.);
            egui::Frame::group(ui.style()).inner_margin(8).show(ui, |ui| {
                ui.strong(format!("{} · {}", action_kind_label(&a.kind), action_state_label(&a.state)));
                if let Some(session) = &a.session { ui.small(format!("会话：{session}")); }
                ui.add(egui::Label::new(&a.detail).wrap());
            });
        }
    }
}
// Receipts are rendered from Workbench's passed-in view; see show().
/// Reveal a materialized artifact directory in the OS file manager. The path
/// always comes from the core's recorded artifact_dir; this only opens the
/// user's own local folder and never launches, imports or executes anything.
fn open_directory(directory: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let verb: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
        let target: Vec<u16> = directory.as_os_str().encode_wide().chain(Some(0)).collect();
        // Both buffers are live, NUL-terminated; ShellExecuteW returns
        // immediately and the shell owns the folder window afterwards.
        unsafe { ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(), target.as_ptr(), std::ptr::null(), std::ptr::null(), SW_SHOWNORMAL); }
    }
    #[cfg(not(windows))]
    {
        let _ = directory;
    }
}

#[cfg(windows)]
fn pick_document() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OPENFILENAMEW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OFN_NOCHANGEDIR, OFN_DONTADDTORECENT};
    let mut file = vec![0u16; 32768];
    let filter: Vec<u16> = "定稿设计文档 (*.md;*.txt)\0*.md;*.txt\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择已定稿设计文档（选择后仍需点击导入）\0".encode_utf16().collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_DONTADDTORECENT,
        ..Default::default()
    };
    // Buffers outlive the synchronous native call, made only on this background thread.
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 { return None; }
    let length = file.iter().position(|v| *v == 0)?;
    Some(std::ffi::OsString::from_wide(&file[..length]).into())
}
