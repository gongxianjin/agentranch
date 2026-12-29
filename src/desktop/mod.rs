pub mod action;
pub mod approval;
pub mod connection_settings;
pub mod exit_status;
pub mod launch;
pub mod pending;
pub mod projects;
pub mod project_activity;
pub mod sessions;
pub mod terminal_page;
pub mod todo_page;
pub mod skills;
pub mod worker_settings;
pub mod settings_wizard;
mod worker_submit;
pub mod theme;
pub mod components;
use worker_submit::WorkerSubmitGate;
#[cfg(test)]
#[path = "../../tests/support/settings_vault.rs"]
mod settings_vault;
use std::{collections::VecDeque, sync::Arc, time::{Duration, SystemTime, UNIX_EPOCH}};
use agentranch::{api::backend::Backend, config::Mode, core::{provision_ledger::LedgerState, service::{validate_provision_input, AppSnapshot, ProvisionRequest, ServiceError, ServiceHandle, ServiceOptions, UiCommand, SubmitError, Readiness, RunView}}};
use serde_json::Value;
use eframe::egui::{self, RichText};

/// 四页 IA：终端（日常主入口）、项目（工作流）、待办（收件箱）、技能。
/// 诊断模式叠加在当前页之上，退出诊断回到原页。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Page {
    #[default]
    Terminal,
    Projects,
    Todo,
    Skills,
}

/// 顶栏页签：顺序固定，文案即按钮文案（GUI 与测试共用）。
pub const PAGE_LABELS: [(&str, Page); 4] = [
    ("终端", Page::Terminal),
    ("项目", Page::Projects),
    ("待办", Page::Todo),
    ("技能", Page::Skills),
];

/// Page label of the settings wizard, used by the "第 N / M 页" line so the
/// current page is named even when its fields are empty.
fn settings_page_title(
    page: settings_wizard::Page,
    workers: &[connection_settings::ConfiguredWorker],
) -> String {
    match page {
        settings_wizard::Page::Model => "模型配置".to_owned(),
        settings_wizard::Page::Worker(index) => match workers.get(index) {
            Some(worker) => format!("Worker 配置机：{}", worker.role.label()),
            None => "Worker 配置机".to_owned(),
        },
        settings_wizard::Page::Summary => "确认与保存".to_owned(),
    }
}

/// Convert only the validator's stable, non-secret categories into actionable
/// novice-facing copy. Unknown diagnostics stay generic so arbitrary helper or
/// transport text cannot be echoed into the onboarding form.
pub fn onboarding_input_error_copy(error: &anyhow::Error) -> String {
    let message = error.to_string();
    if message.contains("model_base_url") {
        return "第三方服务地址无效，请填写不带路径、查询参数或用户信息的 HTTPS origin".into();
    }
    if message.contains("host must be a valid IP address")
        || message.contains("host must be an IPv4 address")
        || message.contains("host is required")
    {
        return "Worker IP 无效，请填写 IPv4 地址，例如 192.168.1.20".into();
    }
    if message.contains("root_user") {
        return "Worker 账号无效，请填写不含空格或控制字符的账号名".into();
    }
    if message.contains("root_password") {
        return "请填写 Worker 密码；保存在本机明文配置文件，不写入回执或日志".into();
    }
    if message.contains("model_token") {
        return "请填写 API key；保存在本机明文配置文件，不写入日志或回执".into();
    }
    if message.contains("model") {
        return "请填写默认模型，例如 gpt-6.1-sol".into();
    }
    "输入未通过校验，请检查模型配置与 Worker 列表后重试".into()
}

#[derive(Clone)]
pub(crate) struct Receipt { pub id: u64, pub action: String, pub detail: String, pub diagnostic_detail: String, pub failed: bool }

fn safe_receipt_detail(value: &Value) -> String {
    if value.get("state").and_then(Value::as_str) == Some("worker_preflight") {
        return "Worker 准备完成。\n状态：Worker 已连接，可提交项目。".into();
    }
    let mut safe = value.clone();
    if let Some(object) = safe.as_object_mut() {
        object.remove("gateway_path");
    }
    serde_json::to_string_pretty(&safe).unwrap_or_else(|_| "Worker 准备完成。".into())
}
/// UI selection, receipts and pending interactions only. Domain state is always core's Arc snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OnboardingUiState {
    NotStarted,
    InputCorrection(String),
    Preparing,
    Failed { code: String, next_step: String },
    WaitingRemote,
    SessionExpired,
    Connected,
    History,
    Executing,
    Submitting,
    Unknown,
    Occupied,
    Admitted,
}

pub fn assign_unique_gateway_worker(selected: &mut String, snapshot: &AppSnapshot) {
    // Same pick the legacy alias projected: the least-loaded worker
    // (used_slots, then worker_id); with no fleet there is nothing to select.
    if let Some(gateway) = snapshot.gateways.iter().min_by_key(|view| (view.used_slots, view.worker_id.clone())) {
        *selected = gateway.worker_id.clone();
    }
}

pub fn onboarding_ui_state(
    snapshot: &AppSnapshot,
    pending: &pending::Pending,
    input_error: Option<&str>,
    failure: Option<&(String, String)>,
) -> OnboardingUiState {
    let gate = WorkerSubmitGate::from_snapshot(snapshot, pending);
    match gate {
        WorkerSubmitGate::Preparing => return OnboardingUiState::Preparing,
        WorkerSubmitGate::Unknown => return OnboardingUiState::Unknown,
        WorkerSubmitGate::Submitting => return OnboardingUiState::Submitting,
        WorkerSubmitGate::Executing => return OnboardingUiState::Executing,
        WorkerSubmitGate::Occupied => return OnboardingUiState::Occupied,
        WorkerSubmitGate::SessionExpired => return OnboardingUiState::SessionExpired,
        WorkerSubmitGate::WaitingRemote => return OnboardingUiState::WaitingRemote,
        WorkerSubmitGate::Ready | WorkerSubmitGate::NotConnected => {},
    }
    // Admission is a current Store-backed result, not readiness for new work.
    // Consider it only after ALL task/Worker blockers, independent of run order.
    if snapshot.runs.iter().any(|view| view.run.template == "project-work-v1"
        && view.run.status == "done"
        && view.run.detail["owner_admission"] == "admitted"
        && view.run.detail["exit_proof"].is_object()
        && view.run.detail["artifact_dir"].as_str().is_some_and(|path| !path.is_empty())) {
        return OnboardingUiState::Admitted;
    }
    if gate == WorkerSubmitGate::Ready { return OnboardingUiState::Connected; }
    if let Some(error) = input_error { return OnboardingUiState::InputCorrection(error.into()); }
    if let Some((code, next_step)) = failure { return OnboardingUiState::Failed { code: code.clone(), next_step: next_step.clone() }; }
    if let Some(ledger) = snapshot.provision_ledger.as_ref() {
        if ledger.state == LedgerState::Failed {
            if let (Some(code), Some(next)) = (&ledger.failure_code, &ledger.failure_next_step) {
                return OnboardingUiState::Failed { code: code.clone(), next_step: next.clone() };
            }
        }
        return OnboardingUiState::History;
    }
    OnboardingUiState::NotStarted
}

pub fn provisioning_status_copy(snapshot: &AppSnapshot, pending: &pending::Pending, input_error: Option<&str>, failure: Option<&(String, String)>) -> &'static str {
    match onboarding_ui_state(snapshot, pending, input_error, failure) {
        OnboardingUiState::NotStarted => "未开始",
        OnboardingUiState::InputCorrection(_) => "输入待修正",
        OnboardingUiState::Preparing => "正在准备",
        OnboardingUiState::Failed { .. } => "准备失败",
        OnboardingUiState::WaitingRemote => "Worker 已连接，等待远端就绪",
        OnboardingUiState::SessionExpired => "会话凭据已超时，需要重新准备 Worker",
        OnboardingUiState::Connected => "Worker 已连接，可提交项目",
        OnboardingUiState::History => "历史准备记录 · 需要重新认证",
        OnboardingUiState::Executing => "远端任务执行中",
        OnboardingUiState::Submitting => "项目已提交，等待回执",
        OnboardingUiState::Unknown => "任务结果未知，名额保留",
        OnboardingUiState::Occupied => "Worker 名额已占用，当前不能提交",
        OnboardingUiState::Admitted => "项目结果已准入",
    }
}

pub struct Workbench {
    service: Box<dyn Backend>,
    /// Whether the close flow waits for a stopped snapshot (in-process) or may
    /// close immediately (HTTP client whose daemon outlives the window).
    wait_for_stop_on_close: bool,
    pending: pending::Pending,
    receipts: VecDeque<Receipt>,
    selected: Option<String>,
    template: String,
    onboarding_model_base_url: String,
    onboarding_model_token: String,
    onboarding_model: String,
    configured_workers: Vec<connection_settings::ConfiguredWorker>,
    connection_settings_store: connection_settings::ConnectionSettingsStore,
    gateway_worker: String,
    onboarding_form_open: bool,
    /// Which page of the settings wizard is open. The model section and each
    /// worker live on their own page so their saves cannot be confused.
    settings_step: settings_wizard::Wizard,
    onboarding_input_error: Option<String>,
    onboarding_failure: Option<(String, String)>,
    onboarding_reprepare_requested: bool,
    settings_store: worker_settings::SettingsStore,
    settings_notice: Option<String>,
    token_origin: String,
    state_dir: String,
    notice: Option<String>,
    confirm_close: bool,
    closing: bool,
    close_requested: bool,
    close_reason: Option<exit_status::CloseReason>,
    projects: projects::Projects,
    /// Remote interactive AI coding sessions run on configured SSH workers.
    remote_sessions: Arc<agentranch::core::remote_sessions::RemoteSessions>,
    /// 四页 IA 的当前页；诊断模式叠加其上，退出诊断回到该页。
    page: Page,
    /// 沉浸模式（用户需求 2026-12-28）：一键隐藏顶栏 + 底部状态条 + 终端
    /// rail，只留终端内容；仅终端页可进入，恢复按钮鼠标可达。
    chrome_hidden: bool,
    /// 终端页（terminal_page 模块）：本地 shell 与远程 Worker 会话的真终端。
    terminal_page: terminal_page::TerminalPage,
    /// 待办页（todo_page 模块）：确认/被阻塞/排队/会话事件四分组的收件箱。
    todo_page: todo_page::TodoPage,
    /// "技能" area: import/list/preview/bind. Display state only; the store is
    /// the core's.
    skills: skills::SkillsPanel,
    diagnostics: bool,
    project_diagnostics: bool,
    /// Per-run abandon form state (reason text and force checkbox), keyed by run
    /// id. Abandon requires a human reason, so it is a small inline form rather
    /// than a one-click button.
    abandon_reason: String,
    abandon_force: bool,
    abandon_for: Option<String>,
    #[cfg(test)]
    snapshot_override: Option<AppSnapshot>,
}
impl Workbench {
    pub fn new(options: ServiceOptions, ctx: &egui::Context) -> anyhow::Result<Self> {
        Self::new_inner(options, ctx, None, None)
    }

    /// M2 backend selection: when `api` is `Some(url)` or a `--real` launch finds
    /// a live `api-endpoint.json` under the state dir, attach an HTTP `Backend`
    /// to the daemon instead of holding the engine in-process. `AGENTRANCH_BACKEND=inproc`
    /// forces the in-process path (rollback, design §8.3). Provisioner/factory
    /// seams are unavailable in HTTP mode — the daemon owns provisioning.
    pub fn new_with_backend(
        options: ServiceOptions,
        api: Option<String>,
        ctx: &egui::Context,
    ) -> anyhow::Result<Self> {
        let force_inproc = std::env::var("AGENTRANCH_BACKEND").map(|v| v.eq_ignore_ascii_case("inproc")).unwrap_or(false);
        Self::new_with_backend_choice(options, api, force_inproc, ctx)
    }

    /// Backend-selection decision with injectable `force_inproc` so it can be
    /// tested without mutating the process environment (which is process-global
    /// and racy under parallel test execution).
    fn new_with_backend_choice(
        options: ServiceOptions,
        api: Option<String>,
        force_inproc: bool,
        ctx: &egui::Context,
    ) -> anyhow::Result<Self> {
        let state_dir = options.state_dir.clone();
        let resolved = if force_inproc { None } else { api.clone() };
        let try_discover = resolved.is_none() && !force_inproc;
        // An explicit --api always wins (even over a missing endpoint file it will
        // error clearly); otherwise try discovering the endpoint under the state dir.
        if let Some(url) = resolved {
            let backend = agentranch::api::client::HttpBackend::connect(&url, Some(state_dir.clone()))?;
            return Ok(Self::from_backend(Box::new(backend), ctx, state_dir.display().to_string()));
        }
        if try_discover {
            if let Ok(backend) = agentranch::api::client::HttpBackend::discover(&state_dir) {
                return Ok(Self::from_backend(Box::new(backend), ctx, state_dir.display().to_string()));
            }
            // No live daemon and no --api: fall back to the in-process engine so a
            // double-click still works (design §8.3 rollback; M2 keeps both).
        }
        Self::new_inner(options, ctx, None, None)
    }

    /// Test-only: the selection decision without touching the process env.
    #[cfg(test)]
    pub fn new_with_backend_for_test(
        options: ServiceOptions,
        api: Option<String>,
        force_inproc: bool,
        ctx: &egui::Context,
    ) -> anyhow::Result<Self> {
        Self::new_with_backend_choice(options, api, force_inproc, ctx)
    }

    #[cfg(test)]
    pub fn new_with_provisioner(
        options: ServiceOptions,
        ctx: &egui::Context,
        provisioner: Box<dyn agentranch::core::provision::Provisioner>,
    ) -> anyhow::Result<Self> {
        Self::new_inner(options, ctx, Some(provisioner), None)
    }

    /// Test seam for the unattended GUI regression: a real provisioner and a real
    /// transport factory pinned at a packaged `tools/`+`runtime/`, so a headless
    /// `Workbench` can run the genuine provisioning + model path. Not used by the
    /// shipping window (which relies on the bundled defaults).
    #[cfg(test)]
    pub fn new_with_provisioner_and_factory(
        options: ServiceOptions,
        ctx: &egui::Context,
        provisioner: Box<dyn agentranch::core::provision::Provisioner>,
        factory: Arc<dyn agentranch::core::service::GatewayTransportFactory>,
    ) -> anyhow::Result<Self> {
        Self::new_inner(options, ctx, Some(provisioner), Some(factory))
    }

    fn new_inner(
        mut options: ServiceOptions,
        ctx: &egui::Context,
        provisioner: Option<Box<dyn agentranch::core::provision::Provisioner>>,
        factory: Option<Arc<dyn agentranch::core::service::GatewayTransportFactory>>,
    ) -> anyhow::Result<Self> {
        let repaint = ctx.clone();
        let state_dir = options.state_dir.display().to_string();
        let repaint = Arc::new(move || repaint.request_repaint());
        // The PTY runtime must exist before the service spawns so the worker
        // thread can reconcile sessions into the unified ledger every tick.
        let remote_sessions = Arc::new(Self::open_remote_sessions());
        options.remote_sessions = Some(Arc::clone(&remote_sessions));
        let service = match (provisioner, factory) {
            (Some(provisioner), Some(factory)) => ServiceHandle::spawn_with_clock_provisioner_and_factory(
                options, repaint, Arc::new(agentranch::core::native_worker::clock), provisioner, factory)?,
            (Some(provisioner), None) => ServiceHandle::spawn_with_provisioner(options, repaint, provisioner)?,
            (None, _) => ServiceHandle::spawn(options, repaint)?,
        };
        Ok(Self::from_backend_with_sessions(Box::new(service), ctx, state_dir, remote_sessions))
    }

    fn open_remote_sessions() -> agentranch::core::remote_sessions::RemoteSessions {
        agentranch::core::remote_sessions::RemoteSessions::bundled()
            .unwrap_or_else(|_| agentranch::core::remote_sessions::RemoteSessions::with_paths(std::path::PathBuf::new(), std::path::PathBuf::new()))
    }

    /// Attach the ordinary UI to an existing core service; no native window is required.
    pub fn from_service(service: ServiceHandle, ctx: &egui::Context, state_dir: String) -> Self {
        Self::from_backend(Box::new(service), ctx, state_dir)
    }

    /// Test seam: build a workbench around an arbitrary `Backend` (e.g. a stub
    /// whose `waits_for_stop_on_close` is false, modelling the HTTP client).
    #[cfg(test)]
    pub fn from_backend_for_test(service: Box<dyn Backend>, ctx: &egui::Context, state_dir: String) -> Self {
        Self::from_backend(service, ctx, state_dir)
    }

    fn from_backend(mut service: Box<dyn Backend>, ctx: &egui::Context, state_dir: String) -> Self {
        Self::from_backend_with_sessions(service, ctx, state_dir, Arc::new(Self::open_remote_sessions()))
    }

    fn from_backend_with_sessions(mut service: Box<dyn Backend>, ctx: &egui::Context, state_dir: String, remote_sessions: Arc<agentranch::core::remote_sessions::RemoteSessions>) -> Self {
        let template = if service.snapshot().mode == Mode::Local { "sum-native-v1" } else { "sum-v1" }.into();
        let wait_for_stop_on_close = service.waits_for_stop_on_close();
        theme::apply(ctx);
        #[cfg(not(test))]
        let settings_store = worker_settings::SettingsStore::new(std::path::Path::new(&state_dir));
        #[cfg(test)]
        let settings_store = worker_settings::SettingsStore::with_vault(std::path::Path::new(&state_dir), Box::new(settings_vault::TestVault));
        let connection_settings_store = connection_settings::ConnectionSettingsStore::new(std::path::Path::new(&state_dir));
        let mut app = Self { service, wait_for_stop_on_close, pending: Default::default(), receipts: VecDeque::new(), selected: None, template, onboarding_model_base_url: String::new(), onboarding_model_token: String::new(), onboarding_model: String::new(), configured_workers: Vec::new(), connection_settings_store, gateway_worker: String::new(), onboarding_form_open: false, settings_step: settings_wizard::Wizard::new(), onboarding_input_error: None, onboarding_failure: None, onboarding_reprepare_requested: false, settings_store, settings_notice: None, token_origin: String::new(), state_dir, notice: None, confirm_close: false, closing: false, close_requested: false, close_reason: None, projects: Default::default(), remote_sessions, page: Default::default(), chrome_hidden: false, terminal_page: Default::default(), todo_page: Default::default(), skills: Default::default(), diagnostics: false, project_diagnostics: false, abandon_reason: String::new(), abandon_force: false, abandon_for: None, #[cfg(test)] snapshot_override: None };
        app.restore_connection_settings();
        // Re-arm non-terminal remote sessions from the ledger after a manager
        // restart. Lazy: only when the ledger file already exists — a first
        // launch must not create the ledger. Restored entries carry no password
        // or command text (the ledger stores a digest only), so reconnecting
        // them waits for the UI to refill the worker password.
        {
            let ledger = std::path::Path::new(&app.state_dir).join("project-workflow").join("controller.sqlite");
            if ledger.is_file() {
                if let Ok(mut projects) = agentranch::core::projects::Projects::open(std::path::Path::new(&app.state_dir)) {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    let _ = agentranch::core::remote_sessions::restore(&app.remote_sessions, projects.ledger(), now);
                }
            }
        }
        // 方案 A：产品启动落在“工作台”首页；直接构造 `Projects` 的测试不受影响。
        app.projects.open_home();
        // At least one worker must always be configurable; a role's fields are
        // only ever added here, never inferred from a previous single-worker form.
        if app.configured_workers.is_empty() {
            app.configured_workers.push(connection_settings::ConfiguredWorker {
                id: format!("worker-{}", connection_settings::WorkerRole::Split.as_str()),
                role: connection_settings::WorkerRole::Split,
                host: String::new(), username: "root".into(), password: String::new(),
            });
        }
        // First launch shows the settings once so the model/worker fields are
        // discoverable. It is a configuration affordance only: nothing is saved,
        // prepared or executed until the user clicks a button.
        if app.service.snapshot().mode == Mode::Real && app.onboarding_model_base_url.is_empty() {
            app.onboarding_form_open = true;
            app.onboarding_reprepare_requested = true;
        }
        // T3: from this point a harness can tell "open", "waiting for a close
        // confirmation", and "shutting down" apart instead of inferring from a
        // timeout alone.
        app.record_exit(exit_status::ExitState::Open, None, 0);
        app
    }

    fn restore_connection_settings(&mut self) {
        match self.connection_settings_store.load() {
            Ok(Some(saved)) => {
                self.configured_workers = saved.workers;
                self.onboarding_model_base_url = saved.model.base_url;
                self.onboarding_model_token = saved.model.api_key;
                self.onboarding_model = saved.model.model;
                self.token_origin = self.onboarding_model_base_url.clone();
                self.settings_notice = Some("已恢复模型配置和 Worker 列表；保存不代表 Worker 已连接。".into());
                return;
            }
            Ok(None) => {}
            Err(error) => {
                self.settings_notice = Some(error.to_string());
                return;
            }
        }
        // Legacy v1 settings remain readable for an upgrade path. They are not
        // rewritten into the plaintext file until the user explicitly saves.
        match self.settings_store.load() {
            Ok(Some(saved)) => {
                self.onboarding_model_base_url = saved.settings.model_base_url;
                self.onboarding_model = saved.settings.model;
                self.configured_workers = vec![connection_settings::ConfiguredWorker {
                    id: "worker-develop".into(), role: connection_settings::WorkerRole::Develop,
                    host: saved.settings.host, username: saved.settings.root_user, password: String::new(),
                }];
                match saved.token {
                    Ok(token) => {
                        self.token_origin = self.onboarding_model_base_url.clone();
                        self.onboarding_model_token = token;
                        self.settings_notice = Some("已恢复旧版配置；请重新填写 Worker 密码后保存为新版明文配置。".into());
                    }
                    Err(error) => {
                        self.onboarding_model_token.clear();
                        self.token_origin.clear();
                        self.settings_notice = Some(format!("旧版普通配置已恢复；API key 未恢复，请重新输入并保存。\n{error}"));
                    }
                }
            }
            Ok(None) => {}
            Err(error) => self.settings_notice = Some(error.to_string()),
        }
    }

    /// The model section exactly as it would be saved, shared by the settings
    /// wizard pages and the save path so the two cannot drift apart.
    fn draft_model_settings(&self) -> connection_settings::ModelSettings {
        connection_settings::ModelSettings {
            base_url: self.onboarding_model_base_url.trim().into(),
            api_key: self.onboarding_model_token.clone(),
            model: self.onboarding_model.trim().into(),
        }
    }
    fn save_connection_settings(&mut self) -> bool {
        let settings = connection_settings::ConnectionSettings {
            schema: connection_settings::CURRENT_SCHEMA,
            model: self.draft_model_settings(),
            workers: self.configured_workers.clone(),
        };
        match self.connection_settings_store.save(&settings) {
            Ok(()) => {
                self.token_origin = settings.model.base_url;
                self.settings_notice = Some("配置已保存到本机 SQLite；保存不代表 Worker 已连接。".into());
                true
            }
            Err(error) => { self.settings_notice = Some(error.to_string()); false }
        }
    }
    fn record_result(&mut self, request_id: u64, action: String, result: Result<Value, ServiceError>) {
        let is_provision = action == "worker-provision";
        // Skill receipts feed the panel's own state (list, preview, binding) and
        // may ask for one follow-up read (a list after import/delete, a binding
        // after a save). The request's pending key is already released.
        let skill_follow = if action.starts_with("skills:") || action.starts_with("project-skills:") {
            self.skills.apply_result(&action, &result)
        } else {
            Vec::new()
        };
        let (detail, diagnostic_detail, failed) = match result {
            Ok(value) => {
                if is_provision {
                    self.onboarding_failure = None;
                    self.onboarding_form_open = false;
                    self.onboarding_reprepare_requested = false;
                    // 凭据恢复（用户实测 bug 2026-12-29）：提交时内存密码按防泄漏
                    // 约定立即清空，但保存配置已把明文写入本机 SQLite；成功回执
                    // 落地时从配置库重载 Worker 列表，远程终端才能零表单直连。
                    // 失败路径不清库、照旧要求重填（见 Err 分支）。
                    if let Ok(Some(saved)) = self.connection_settings_store.load() {
                        self.configured_workers = saved.workers;
                    }
                }
                if let Some(id) = value.get("id").and_then(|v| v.as_str()) { self.selected = Some(id.into()); self.projects.selected = Some(id.into()); }
                let safe_detail = if is_provision {
                    safe_receipt_detail(&value)
                } else {
                    serde_json::to_string_pretty(&value).unwrap_or_default()
                };
                let diagnostic_detail = serde_json::to_string_pretty(&value).unwrap_or_default();
                (safe_detail, diagnostic_detail, false)
            }
            Err(mut e) => {
                if is_provision {
                    // Only recognize this core-owned local category; never echo
                    // arbitrary Helper diagnostics into the settings modal.
                    if e.code == "provision_error" && e.message.starts_with("Worker 自动准备受阻（helper_unavailable）：") {
                        e.next_step = "本地 Worker 准备组件不可用，尚未连接 Linux。请解压并运行完整程序包，保留 tools/paramiko_provision.py 和 runtime/python/python.exe；不要只复制 exe，也不要因此反复修改密码或 API key。".into();
                    }
                    // Keep the core message, not just the code: the fixed guard
                    // and helper failures both carry different next actions.
                    let cause: String = e.message.chars().take(400).collect();
                    self.onboarding_failure = Some((format!("{}：{}", e.code, cause), e.next_step.clone()));
                    self.onboarding_reprepare_requested = false;
                    for worker in &mut self.configured_workers { worker.password.clear(); }
                    self.onboarding_model_token.clear();
                    self.onboarding_form_open = true;
                }
                let detail = format!("{}: {}\n下一步：{}", e.code, e.message, e.next_step);
                (detail.clone(), detail, true)
            }
        };
        self.receipts.push_front(Receipt { id: request_id, action, detail, diagnostic_detail, failed });
        self.receipts.truncate(20);
        for (key, command) in skill_follow { self.send(key, command); }
    }

    pub fn poll(&mut self) {
        let (live, results) = self.service.drain_updates();
        for event in live { self.projects.apply_live(event); }
        for result in results {
            // B5 two-phase: gateway project-work placement acknowledgements
            // (`status` dispatched/queued, always carrying `project_id`) are
            // not task results. They must not close the pending wait, close
            // the live stream, or enter the operation-receipt list; the
            // completion receipt (same request id) does all three. A local
            // fixture dispatch returns the fresh Run JSON itself, whose
            // `status` is also `"queued"` — it carries no `project_id` and
            // must pass through so the pending wait closes (regression
            // fixed 2026-12-25; red: real_service_ui_actions_retain_unknown_sum_until_owner_admission).
            if matches!(&result.result, Ok(value) if value["project_id"].is_string()
                && (value["status"]=="dispatched"||value["status"]=="queued")) { continue; }
            self.projects.finish_live(result.request_id, &result.result);
            // An accepted abandon is the ledger's word that the slot is free. It
            // also reopens that project's session-local submit barrier, which
            // only the `unknown` receipt of the same run had closed.
            let abandoned_project = match &result.result {
                Ok(value) if value["status"] == "abandoned" => value["detail"]["project_work"]["project_id"].as_str().map(str::to_owned),
                _ => None,
            };
            if let Some(project_id) = &abandoned_project { self.projects.release_live(project_id); }
            let action = self.pending.complete(result.request_id).unwrap_or_else(|| "未关联请求".into());
            self.record_result(result.request_id, action, result.result);
            // That receipt is a run and selects its run id, which is no
            // project: the page would fall back to the first project right when
            // the user is told to re-prepare and submit this one again.
            if let Some(project_id) = abandoned_project { self.projects.selected = Some(project_id); }
        }
    }
    /// Stop the live project dispatch without waiting for the blocked command
    /// loop. The backend flips the transport cancel flag directly.
    fn apply_project_cancel_request(&mut self) {
        let Some(project_id) = self.projects.take_cancel_request() else { return; };
        if self.service.request_cancel(&project_id) {
            self.notice = Some("已请求取消当前运行：停止 Manager 侧传输并释放名额；未取得远端退出证据时不标记成功。".into());
        } else {
            self.notice = Some("当前没有正在执行的运行可取消；请以最新状态为准。".into());
        }
    }

    #[cfg(test)]
    pub fn inject_receipt_for_test(&mut self, value: Value) {
        self.record_result(1, "worker-provision".into(), Ok(value));
    }
    pub fn snapshot(&mut self) -> Arc<AppSnapshot> {
        #[cfg(test)]
        if let Some(snapshot) = self.snapshot_override.clone() { return Arc::new(snapshot); }
        self.service.snapshot()
    }

    #[cfg(test)]
    pub fn set_snapshot_for_test(&mut self, snapshot: AppSnapshot) {
        self.snapshot_override = Some(snapshot);
        // 注入快照的 GUI 用例模拟“已在某项目详情页”：显式离开首页，
        // 使这些断言仍覆盖详情视图，而不用逐个改测试。
        self.projects.show_detail_for_test();
    }

    #[cfg(test)]
    pub fn set_onboarding_fields_for_test(&mut self, host: &str, root_user: &str, password: &str, base_url: &str, token: &str, model: &str) {
        let worker = connection_settings::ConfiguredWorker {
            id: "worker-split".into(), role: connection_settings::WorkerRole::Split,
            host: host.into(), username: root_user.into(), password: password.into(),
        };
        self.configured_workers = vec![worker];
        self.onboarding_model_base_url = base_url.into();
        self.onboarding_model_token = token.into();
        self.onboarding_model = model.into();
    }

    #[cfg(test)]
    pub fn onboarding_secrets_empty_for_test(&self) -> bool {
        self.configured_workers.iter().all(|worker| worker.password.is_empty()) && self.onboarding_model_token.is_empty()
    }

    #[cfg(test)]
    pub fn configured_workers_for_test(&self) -> Vec<(connection_settings::WorkerRole, String, String, String)> {
        self.configured_workers.iter().map(|worker| (worker.role, worker.host.clone(), worker.username.clone(), worker.password.clone())).collect()
    }

    /// Replace the whole worker list with one entry per role, in pipeline order.
    #[cfg(test)]
    pub fn set_configured_workers_for_test(&mut self, hosts: [&str; 4], password: &str) {
        self.configured_workers = connection_settings::WorkerRole::ALL.iter().zip(hosts).map(|(role, host)| connection_settings::ConfiguredWorker {
            id: format!("worker-{}", role.as_str()), role: *role,
            host: host.into(), username: "root".into(), password: password.into(),
        }).collect();
    }

    /// 集成测试 seam：各远程 tab 终端的屏幕文本（终端字形走 Mesh，
    /// rendered_text 收集不到；见 TerminalPage::remote_screen_texts_for_test）。
    #[cfg(test)]
    pub fn remote_screen_texts_for_test(&mut self) -> Vec<String> {
        self.terminal_page.remote_screen_texts_for_test()
    }

    /// Roles the add control would still offer, in pipeline order.
    #[cfg(test)]
    pub fn addable_roles_for_test(&self) -> Vec<connection_settings::WorkerRole> {
        connection_settings::WorkerRole::ALL.iter().copied()
            .filter(|role| !self.configured_workers.iter().any(|worker| worker.role == *role))
            .collect()
    }

    #[cfg(test)]
    pub fn snapshot_json_for_test(&mut self) -> String {
        serde_json::to_string(&*self.snapshot()).expect("AppSnapshot must serialize")
    }

    #[cfg(test)]
    pub fn remote_sessions_for_test(&self) -> &agentranch::core::remote_sessions::RemoteSessions { &self.remote_sessions }

    #[cfg(test)]
    pub fn set_diagnostics_for_test(&mut self, diagnostics: bool) { self.diagnostics = diagnostics; }

    #[cfg(test)]
    pub fn set_page_for_test(&mut self, page: Page) { self.page = page; }

    #[cfg(test)]
    pub fn set_project_diagnostics_for_test(&mut self, project_diagnostics: bool) { self.project_diagnostics = project_diagnostics; }

    pub fn send(&mut self, key: String, command: UiCommand) {
        if self.closing || self.pending.contains(&key) { return; }
        let creates_project = matches!(&command, UiCommand::ProjectCreate { .. });
        let project_id = match &command {
            UiCommand::ProjectWorkSubmit { project_id } => Some(project_id.clone()),
            // A retry belongs to the currently selected project's work run; its
            // live stage stream is a new request id and needs a fresh activity.
            UiCommand::Retry { .. } => self.projects.selected.clone(),
            _ => None,
        };
        match self.service.try_submit(command) {
            Ok(id) => {
                // 方案 A → 方案 B：创建被核心受理后直接进入项目详情。
                if creates_project { self.projects.show_detail(); }
                if let Some(project_id) = project_id {self.projects.begin_live(id, project_id);}
                self.pending.accept(key, id); self.notice = None;
            }
            Err(SubmitError::Busy) => self.notice = Some("后台忙：此操作尚未接受，请稍后再试。".into()),
            Err(SubmitError::Stopped) => self.notice = Some("后台已停止：此操作未执行。重新打开工作台。".into()),
            Err(SubmitError::AcceptanceUnknown) => self.notice = Some("无法确认此操作是否被受理：不要自动重试，请先刷新并核对实际状态。".into()),
        }
    }
    pub fn pending_count(&self) -> usize { self.pending.len() }
    #[cfg(test)]
    pub fn receipt_count(&self) -> usize { self.receipts.len() }

    #[cfg(test)]
    pub fn set_pending_provision_for_test(&mut self) { self.pending.accept("worker-provision".into(), 1); }

    #[cfg(test)]
    pub fn set_onboarding_failure_for_test(&mut self, code: &str, next_step: &str) {
        self.onboarding_failure = Some((code.into(), next_step.into()));
        self.onboarding_form_open = true;
    }

    fn reopen_onboarding_form(&mut self) {
        if self.onboarding_model_token.is_empty() {
            match self.connection_settings_store.load() {
                Ok(Some(saved)) if saved.model.base_url == self.onboarding_model_base_url.trim() => {
                    self.configured_workers = saved.workers;
                    self.onboarding_model_token = saved.model.api_key;
                    self.token_origin = saved.model.base_url;
                    self.settings_notice = Some("已恢复本机明文配置；仍需当前会话认证，不代表 Worker 已连接。".into());
                }
                Err(error) => self.settings_notice = Some(error.to_string()),
                _ => {},
            }
        }
        self.onboarding_form_open = true;
        self.onboarding_reprepare_requested = true;
        // 方案 A（2026-12-28）：失败详情只在弹窗里展示，重开不再清空
        // onboarding_failure（否则关掉弹窗再打开，失败原因会无痕消失）。
        // 清空发生在新一次准备提交时（submit 路径）与 Connected 覆盖（mapper）。
        self.onboarding_input_error = None;
    }

    #[cfg(test)]
    pub fn reprepare_for_test(&mut self) { self.reopen_onboarding_form(); }

    #[cfg(test)]
    pub fn onboarding_form_open_for_test(&self) -> bool { self.onboarding_form_open && self.onboarding_reprepare_requested }

    #[cfg(test)]
    pub fn onboarding_reprepare_visible_for_test(&self, snapshot: &AppSnapshot) -> bool {
        !snapshot.gateways.is_empty() && self.onboarding_reprepare_requested
    }

    fn button(&mut self, ui: &mut egui::Ui, label: &str, enabled: bool, key: String, command: UiCommand) {
        let pending = self.pending.contains(&key);
        let label = if pending { format!("{label}（等待回执）") } else { label.into() };
        if ui.add_enabled(enabled && !pending, egui::Button::new(label)).clicked() { self.send(key, command); }
    }
    pub fn show(&mut self, ui: &mut egui::Ui) {
        self.poll();
        let snapshot = self.snapshot();
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(250));
        if ctx.input(|i| i.viewport().close_requested()) && !self.close_requested {
            // eframe exits at the end of this frame unless closure is cancelled.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.closing {
                if snapshot.unfinished > 0 || self.pending_count() > 0 { self.request_close_confirmation(snapshot.unfinished); }
                else { self.begin_close(exit_status::CloseReason::Normal, snapshot.unfinished); }
            }
        }
        if self.closing {
            // An HTTP client does not own the daemon, so its snapshot stays
            // `running`; waiting for a stopped snapshot would hang the window.
            // It may close as soon as its own pending receipts are drained.
            let ready_to_close = if self.wait_for_stop_on_close {
                !snapshot.running && self.pending_count() == 0
            } else {
                self.pending_count() == 0
            };
            if ready_to_close {
                if !self.close_requested {
                    self.record_exit(exit_status::ExitState::Closed, self.close_reason, snapshot.unfinished);
                    self.close_requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            } else {
                ui.heading("正在关闭工作台");
                ui.label(format!("等待后台停止并收齐操作回执（剩余 {} 项）。关闭不代表远端任务已取消。", self.pending_count()));
                ctx.request_repaint_after(Duration::from_millis(20));
            }
            return;
        }
        // 沉浸模式：顶栏/底部状态条/终端 rail 全部隐藏，只留终端内容。仅
        // 非诊断模式、终端页可进入；恢复走中央区的「显示界面」按钮。
        let hide_chrome = self.chrome_hidden && !self.diagnostics && matches!(self.page, Page::Terminal);
        if !hide_chrome {
        egui::Panel::top("mode-toolbar").frame(egui::Frame::new().fill(theme::CARD_BG).stroke(egui::Stroke::new(1., theme::CARD_STROKE)).inner_margin(egui::Margin::symmetric(12, 6))).show(ui, |ui| {
            // 紧凑单行顶栏（用户反馈 2026-12-29：原两行大标题字太多，全部精简）：
            // 品牌 + 页面导航 + 状态点（悬停看全称），右侧动作只剩「设置」「沉浸」✕。
            ui.horizontal(|ui| {
                egui::Frame::new().fill(theme::BRAND).corner_radius(egui::CornerRadius::same(6)).inner_margin(egui::Margin::symmetric(6, 3)).show(ui, |ui| {
                    ui.label(RichText::new("A").color(egui::Color32::WHITE).size(13.).strong());
                });
                ui.label(RichText::new("agentranch").color(theme::TEXT).size(13.).strong());
                ui.add_space(6.);
                for (label, page) in PAGE_LABELS.iter() {
                    let selected = std::mem::discriminant(&self.page) == std::mem::discriminant(page);
                    if ui.selectable_label(selected, RichText::new(*label).color(if selected { theme::TEXT } else { theme::MUTED }).strong()).clicked() {
                        self.page = *page; self.diagnostics = false; self.project_diagnostics = false;
                    }
                }
                ui.add_space(6.);
                theme::pill(ui, if snapshot.mode == Mode::Local { "● 本地" } else { "● 真实" }, if snapshot.mode == Mode::Local { theme::WARN } else { theme::OK_GREEN });
                if self.diagnostics {
                    theme::pill(ui, &format!("服务：{}", readiness(&snapshot.readiness)), if snapshot.running { theme::OK_GREEN } else { theme::MUTED });
                } else {
                    let (dot, tone, state) = if snapshot.running { ("●", theme::OK_GREEN, "后台运行") } else { ("○", theme::MUTED, "已停止") };
                    ui.label(RichText::new(dot).color(tone)).on_hover_text(format!("服务：{state}"));
                }
                let pending = self.pending_count();
                if pending > 0 {
                    theme::pill(ui, &format!("回执 {pending}"), theme::WARN).on_hover_text(format!("等待回执：{pending}"));
                }
                // 方案 A（2026-12-28 用户裁定）：Worker 状态收成顶栏一个短状态点；
                // 完整状态、机群行与指导文案都在连接设置弹窗里（render_worker_status_section）。
                if !self.diagnostics && snapshot.mode == Mode::Real {
                    let (chip_copy, chip_tone) = self.worker_chip(&snapshot);
                    theme::pill(ui, chip_copy, chip_tone);
                    if ui.small_button("设置").clicked() { self.reopen_onboarding_form(); }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // 沉浸入口（用户需求 2026-12-28）：一键藏起顶栏 + 底部状态条
                    // + 终端 rail。只在终端页显示，避免其他页面隐藏后失去导航。
                    if !self.diagnostics && matches!(self.page, Page::Terminal) && ui.small_button("沉浸").clicked() {
                        self.chrome_hidden = true;
                    }
                    if ui.small_button("×").on_hover_text("关闭工作台").clicked() {
                        if snapshot.unfinished > 0 || self.pending_count() > 0 { self.request_close_confirmation(snapshot.unfinished); }
                        else { self.begin_close(exit_status::CloseReason::Normal, snapshot.unfinished); }
                    }
                    if self.diagnostics && snapshot.mode == Mode::Local {
                        self.button(ui, "启动本地体验", matches!(snapshot.readiness, Readiness::NotStarted | Readiness::NotReady), "start".into(), UiCommand::StartLocal);
                    }
                });
            });
            if self.diagnostics { ui.small(format!("状态目录：{}", self.state_dir)); }
            if let Some(notice) = &self.notice { ui.strong(RichText::new(notice).color(theme::WARN)); }
        });
        } // end !hide_chrome (顶栏)
        // 用户裁定 2026-12-29：底部「节点与依赖」状态条从所有普通页面移除
        //（终端/项目/待办都不再显示一行依赖摘要）；完整面板只在诊断模式。
        // 依赖状态仍可从顶栏状态点与连接设置弹窗进入查看。
        if !hide_chrome && self.diagnostics {
        egui::Panel::bottom("dependencies").resizable(true).default_size(155.).show(ui, |ui| {
            egui::ScrollArea::vertical().id_salt("dependency-scroll").max_height(220.).show(ui, |ui| {
                ui.strong("节点与依赖");
                for n in &snapshot.nodes {
                    ui.label(format!("{}  名额 {}/{}  准入={} 健康={} 排空={}  {}", n.id, n.used, n.slots, n.admitted, n.healthy, n.draining, n.address));
                    ui.small(format!("来源：{}；观测：{}", n.source, stamp(n.observed_at)));
                }
                for d in &snapshot.dependencies {
                    ui.label(format!("{}：{} · {}", d.id, d.state, d.detail));
                    ui.small(format!("来源：{}；观测：{}", d.source, stamp(d.observed_at)));
                }
                ui.small(format!("快照生成：{}；不是远端进度证明。关闭窗口不等于取消任务。", stamp(snapshot.observed_at)));
            });
        });
        } // end !hide_chrome (底部状态条)
        if !self.diagnostics {
            if snapshot.mode == Mode::Real {
                // 方案 A（2026-12-28）：原 worker-onboarding 顶板整行取消——状态并入
                // 顶栏状态点与连接设置弹窗；这里只保留每帧的机群唯一选择副作用。
                assign_unique_gateway_worker(&mut self.gateway_worker, &snapshot);
            }
            self.projects.set_skills_open(self.skills.open);
            match self.page {
                Page::Terminal => {
                    let mut session_commands = Vec::new();
                    let back = self.terminal_page.show(ui, &self.remote_sessions, &snapshot, &self.configured_workers, &self.state_dir, &mut session_commands, hide_chrome);
                    for (key, command) in session_commands { self.send(key, command); }
                    if back { self.page = Page::Projects; }
                    if self.terminal_page.take_restore_request() { self.chrome_hidden = false; }
                }
                Page::Projects => {
                    let receipts: Vec<_> = self.receipts.iter().map(|r| (format!("#{} {} · {}", r.id, r.action, if r.failed { "失败" } else { "核心已返回" }), r.detail.clone())).collect();
                    if self.projects.take_todo_toggle() { self.page = Page::Todo; }
                    if self.projects.take_sessions_toggle() { self.page = Page::Terminal; }
                    if let Some(focus) = self.projects.take_sessions_focus() {
                        self.page = Page::Terminal;
                        if let Some(row) = snapshot.remote_sessions.iter().find(|row| row.run_id == focus) {
                            self.terminal_page.focus_session(&row.session_id);
                        }
                    }
                    if self.skills.open {
                        self.skills.set_projects(&snapshot.projects);
                        let mut skill_commands = Vec::new();
                        egui::Panel::top("skills-panel").resizable(true).default_size(320.).show(ui, |ui| {
                            skill_commands = self.skills.show(ui);
                        });
                        for (key, command) in skill_commands { self.send(key, command); }
                    }
                    for (key, command) in self.projects.show(ui, &snapshot, &self.pending, &receipts, self.diagnostics) { self.send(key, command); }
                    self.apply_project_cancel_request();
                }
                Page::Todo => {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let receipts: Vec<Receipt> = self.receipts.iter().cloned().collect();
                        let mut todo_commands = Vec::new();
                        let navs = self.todo_page.show(ui, &snapshot, &receipts, &self.remote_sessions, &mut todo_commands);
                        for (key, command) in todo_commands {
                            self.send(key, command);
                        }
                        for nav in navs {
                            match nav {
                                todo_page::TodoNav::OpenProject(id) => {
                                    self.page = Page::Projects;
                                    self.projects.open_project(&id);
                                }
                                todo_page::TodoNav::OpenTerminalSession(run_id) => {
                                    self.page = Page::Terminal;
                                    if let Some(row) = snapshot.remote_sessions.iter().find(|row| row.run_id == run_id) {
                                        self.terminal_page.focus_session(&row.session_id);
                                    }
                                }
                                todo_page::TodoNav::OpenDiagnostics => {
                                    self.diagnostics = true;
                                    self.project_diagnostics = false;
                                }
                            }
                        }
                    });
                }
                Page::Skills => {
                    self.skills.set_projects(&snapshot.projects);
                    let mut skill_commands = Vec::new();
                    egui::Panel::top("skills-panel").resizable(true).default_size(320.).show(ui, |ui| {
                        skill_commands = self.skills.show(ui);
                    });
                    for (key, command) in skill_commands { self.send(key, command); }
                    egui::CentralPanel::default().show(ui, |ui| {
                        ui.label("技能导入、列表与绑定。项目页左栏入口保留；顶栏“技能”直达此页。");
                    });
                }
            }
        } else if self.project_diagnostics {
            egui::Panel::top("advanced-kind").show(ui, |ui| {
                ui.horizontal(|ui| {
                    if ui.selectable_label(!self.project_diagnostics, "任务诊断").clicked() { self.project_diagnostics = false; }
                    let _ = ui.selectable_label(true, "项目诊断");
                });
            });
            let receipts: Vec<_> = self.receipts.iter().map(|r| (format!("#{} {} · {}", r.id, r.action, if r.failed { "失败" } else { "核心已返回" }), r.diagnostic_detail.clone())).collect();
            for (key, command) in self.projects.show(ui, &snapshot, &self.pending, &receipts, true) { self.send(key, command); }
            self.apply_project_cancel_request();
        } else {
            egui::Panel::top("advanced-kind").show(ui, |ui| {
                ui.horizontal(|ui| {
                    let _ = ui.selectable_label(true, "任务诊断");
                    if ui.selectable_label(false, "项目诊断").clicked() { self.project_diagnostics = true; }
                });
            });
            egui::Panel::left("tasks").resizable(true).default_size(335.).min_size(235.).show(ui, |ui| {
                ui.strong("任务");
                let templates = if snapshot.mode == Mode::Local { ["sum-native-v1", "control-native-v1"] } else { ["sum-v1", "control-v1"] };
                egui::ComboBox::from_id_salt("template").selected_text(&self.template).show_ui(ui, |ui| {
                    for template in templates { ui.selectable_value(&mut self.template, template.into(), template); }
                });
                ui.small(if self.template.starts_with("sum") { "计算 1 + 2 + 3，并独立核验产物。" } else { "请求一次审批，然后可取消受管进程。" });
                self.button(ui, "创建任务", snapshot.readiness == Readiness::Ready, format!("dispatch:{}", self.template), UiCommand::Dispatch { template: self.template.clone() });
                ui.separator();
                egui::ScrollArea::vertical().id_salt("run-scroll").show(ui, |ui| {
                    if snapshot.runs.is_empty() { ui.label("还没有任务。启动本地体验后创建一个任务。"); }
                    for view in &snapshot.runs {
                        let run = &view.run;
                        if ui.selectable_label(self.selected.as_deref() == Some(run.id.as_str()), format!("{}\n{}  第 {} 次\n{}", run.template, run.status, run.attempt, run.id)).clicked() { self.selected = Some(run.id.clone()); }
                        ui.separator();
                    }
                });
            });
            egui::CentralPanel::default().show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("detail-scroll").show(ui, |ui| {
                    if let Some(view) = snapshot.runs.iter().find(|r| self.selected.as_deref() == Some(r.run.id.as_str())) {
                        self.run_detail(ui, view);
                        for approval in snapshot.approvals.iter().filter(|p| p.run_id == view.run.id) {
                            ui.separator();
                            ui.strong(if approval.simulated { "待审批（模拟）" } else { "待审批" });
                            ui.label(&approval.summary);
                            ui.small(format!("请求 {}；第 {} 次；generation {}；过期 {}", approval.request_id, approval.attempt, approval.generation, stamp(approval.expires_at)));
                            ui.horizontal_wrapped(|ui| {
                                for offered in &approval.offered {
                                    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
                                    let command = approval::decision_command(approval, &offered.id, now);
                                    let key = format!("decide:{}:{}:{}", approval.run_id, approval.request_id, approval.generation);
                                    if ui.add_enabled(view.can_decide && command.is_some() && !self.pending.contains(&key), egui::Button::new(&offered.label)).clicked() {
                                        if let Some(command) = command { self.send(key, command); }
                                    }
                                }
                            });
                        }
                    } else {
                        ui.heading("选择任务查看执行证据");
                        ui.label("任务状态、审批、结果来自真实本地核心和 SQLite。AO、Reason 与模型在本地体验中是模拟依赖。");
                    }
                    for e in &snapshot.errors { ui.separator(); ui.strong(format!("{}：{}", e.code, e.message)); ui.label(format!("下一步：{}", e.next_step)); }
                    ui.separator();
                    ui.strong("操作回执（最近 20 条）");
                    ui.small("接受请求或 state=queued 仅表示已记录意图，不表示远端执行或审批已完成。");
                    for receipt in &self.receipts {
                        egui::CollapsingHeader::new(format!("#{} {} · {}", receipt.id, receipt.action, if receipt.failed { "失败" } else { "核心已返回" })).default_open(true).id_salt(("receipt", receipt.id)).show(ui, |ui| {
                            ui.add(egui::Label::new(RichText::new(&receipt.diagnostic_detail).monospace()).wrap());
                        });
                    }
                });
            });
        }
        // 左栏“技能”导航：点击后由 Workbench 切换面板并发起列表请求。
        if self.projects.take_skills_toggle() {
            self.skills.open = !self.skills.open;
            if self.skills.open {
                self.skills.set_projects(&snapshot.projects);
                self.send("skills:list".into(), UiCommand::SkillsList);
            }
        }
        if !self.diagnostics && snapshot.mode == Mode::Real && self.onboarding_form_open && !self.confirm_close {
            self.render_connection_settings(&ctx, &snapshot);
        }
        if self.confirm_close {
            egui::Modal::new(egui::Id::unique("confirm-close")).show(&ctx, |ui| {
                ui.heading("仍有未完成工作");
                ui.label(format!("{} 个未完成任务，{} 个请求等待回执。", snapshot.unfinished, self.pending_count()));
                ui.label("关闭只停止本地工作台，不证明远端已取消。未确认的任务可能继续，重开后可能显示 UNKNOWN。");
                ui.horizontal(|ui| {
                    if ui.button("继续查看").clicked() {
                        self.confirm_close = false;
                        self.record_exit(exit_status::ExitState::Open, None, snapshot.unfinished);
                    }
                    if ui.button("仍然关闭").clicked() { self.begin_close(exit_status::CloseReason::Confirmed, snapshot.unfinished); }
                });
            });
        }
    }
    /// 当前帧的 onboarding 状态（含“弹窗开着且输入有错 → 输入待修正”覆盖）。
    fn onboarding_state_now(&self, snapshot: &AppSnapshot) -> OnboardingUiState {
        if self.onboarding_form_open {
            if let Some(error) = self.onboarding_input_error.as_deref() {
                return OnboardingUiState::InputCorrection(error.into());
            }
        }
        onboarding_ui_state(snapshot, &self.pending, None, self.onboarding_failure.as_ref())
    }

    /// 顶栏 Worker 状态点（方案 A，2026-12-28）：短词 + 颜色；详情在连接设置弹窗。
    fn worker_chip(&self, snapshot: &AppSnapshot) -> (&'static str, egui::Color32) {
        match self.onboarding_state_now(snapshot) {
            OnboardingUiState::NotStarted => ("未连接", theme::WARN),
            OnboardingUiState::InputCorrection(_) => ("待修正", theme::WARN),
            OnboardingUiState::Preparing => ("准备中", theme::WARN),
            OnboardingUiState::Failed { .. } => ("准备失败", theme::WARN),
            OnboardingUiState::WaitingRemote => ("等待就绪", theme::WARN),
            OnboardingUiState::SessionExpired | OnboardingUiState::History => ("需重新认证", theme::WARN),
            OnboardingUiState::Connected | OnboardingUiState::Admitted => ("已连接", theme::OK_GREEN),
            OnboardingUiState::Executing => ("执行中", theme::OK_GREEN),
            OnboardingUiState::Submitting => ("已提交", theme::OK_GREEN),
            OnboardingUiState::Unknown => ("结果未知", theme::WARN),
            OnboardingUiState::Occupied => ("名额占用", theme::OK_GREEN),
        }
    }

    /// 连接设置弹窗顶部的 Worker 状态区（方案 A，2026-12-28 用户裁定）：完整状态、
    /// 重新准备入口、机群行与指导文案都在这里；主界面只剩顶栏状态点。
    fn render_worker_status_section(&mut self, ui: &mut egui::Ui, snapshot: &AppSnapshot) {
        assign_unique_gateway_worker(&mut self.gateway_worker, snapshot);
        let state = self.onboarding_state_now(snapshot);
        let status_copy = if matches!(state, OnboardingUiState::InputCorrection(_)) {
            "输入待修正"
        } else {
            provisioning_status_copy(snapshot, &self.pending, None, self.onboarding_failure.as_ref())
        };
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Worker：{status_copy}"));
            if matches!(state, OnboardingUiState::Connected) && ui.button("重新准备 Worker").clicked() { self.reopen_onboarding_form(); }
            // B6 机群行：每台已准备 Worker 一行——名额占用与当前项目归属。只读投影：
            // 数据来自 snapshot.gateways 与项目卡的持久钉定字段，不派发任何命令。
            // 当前项目取该机钉定项目里正在执行的；没有执行中的就显示队首钉定项目。
            let fleet = worker_submit::fleet_gateways(snapshot);
            if !fleet.is_empty() {
                ui.vertical(|ui| {
                    for gateway in fleet {
                        let pinned: Vec<&agentranch::core::projects::ProjectSnapshot> = snapshot.projects.iter()
                            .filter(|project| project.direct.as_ref().and_then(|progress| progress.pinned_worker.as_deref()) == Some(gateway.worker_id.as_str()))
                            .collect();
                        let running = pinned.iter().copied().find(|project| snapshot.runs.iter().any(|view|
                            view.run.template == "project-work-v1"
                                && view.run.detail["project_work"]["project_id"] == project.id
                                && !agentranch::core::store::is_terminal_status(&view.run.status)));
                        let current = running.or_else(|| pinned.first().copied());
                        let attribution = current.map(|project| format!("当前项目：{}", project.name)).unwrap_or_else(|| "当前项目：—".into());
                        let usage = if gateway.used_slots > 0 { format!("占用中（{} 个名额）", gateway.used_slots) } else { "空闲".to_string() };
                        ui.small(format!("{} · {} · {} · {}", gateway.worker_id, gateway.host, usage, attribution));
                    }
                });
            }
        });
        match &state {
            OnboardingUiState::NotStarted => {
                ui.small("尚未连接 Worker；打开“设置”填写信息，准备完成后才能提交项目。");
            }
            OnboardingUiState::InputCorrection(_) => {
                // 输入错误已由弹窗上方的红色提示展示（render_connection_settings）。
            }
            OnboardingUiState::Preparing => {
                ui.small("正在验证 root / 安装 Worker / 生成配置 / 校验连接");
            }
            OnboardingUiState::Failed { code, next_step } => {
                ui.small(format!("错误码：{code}"));
                ui.small(format!("下一步：{next_step}"));
            }
            OnboardingUiState::WaitingRemote => {
                ui.small("本地连接信息已准备好；等待远端产生可执行证据。");
            }
            OnboardingUiState::SessionExpired => {
                ui.small("当前会话凭据已清理；打开连接设置补充本次 root 密码并重新准备，不会删除旧远端残留。");
            }
            OnboardingUiState::Connected => {
                // Same single line the legacy alias produced: the least-loaded
                // worker. Per-worker rows live in the fleet rows above.
                if let Some(gateway) = snapshot.gateways.iter().min_by_key(|view| (view.used_slots, view.worker_id.clone())) {
                    let artifact = gateway.artifact_sha256.get(..8).unwrap_or(&gateway.artifact_sha256);
                    ui.small(format!("{} · Worker {} · artifact {}", gateway.host, gateway.worker_id, artifact));
                }
                ui.small("下一步：新建项目或导入 design.md。");
            }
            OnboardingUiState::History => {
                if let Some(ledger) = snapshot.provision_ledger.as_ref() {
                    if let (Some(worker), Some(host)) = (&ledger.worker_id, &ledger.host) {
                        ui.small(format!("历史记录：Worker {} · {}", worker, host));
                    }
                }
                ui.small("这是本机保存的非秘密记录；请重新认证后才能建立当前连接。");
            }
            OnboardingUiState::Executing | OnboardingUiState::Submitting
            | OnboardingUiState::Unknown | OnboardingUiState::Occupied => {
                ui.small(WorkerSubmitGate::from_snapshot(snapshot, &self.pending).blocking_guidance());
            }
            OnboardingUiState::Admitted => {}
        }
    }

    fn dismiss_connection_settings(&mut self) {
        self.onboarding_form_open = false;
        self.onboarding_reprepare_requested = false;
        for worker in &mut self.configured_workers { worker.password.clear(); }
        self.onboarding_model_token.clear();
        // Reopening always starts on the model page again.
        self.settings_step = settings_wizard::Wizard::new();
        self.onboarding_input_error = None;
    }

    fn render_connection_settings(&mut self, ctx: &egui::Context, snapshot: &AppSnapshot) {
        let response = egui::Modal::new(egui::Id::unique("connection-settings")).show(ctx, |ui| {
            let viewport = ctx.content_rect().size();
            ui.set_width((viewport.x - 64.).clamp(280., 720.));
            ui.heading("连接 Linux Worker");
            let body_height = (viewport.y - 250.).clamp(120., 640.);
            // Page geometry is needed by the body and by the footer below it.
            let mut worker_count = self.configured_workers.len();
            self.settings_step.clamp(worker_count);
            let mut total = settings_wizard::Wizard::pages(worker_count).len();
            egui::ScrollArea::vertical().id_salt("connection-settings-body")
                .max_height(body_height).show(ui, |ui| {
            // 方案 A（2026-12-28）：原主界面第二行的状态/机群/指导整体迁入弹窗顶部。
            self.render_worker_status_section(ui, snapshot);
            ui.separator();
            if let Some(notice) = &self.settings_notice { ui.label(notice); }
            if let Some(error) = &self.onboarding_input_error { ui.colored_label(theme::WARN, error); }
            if let Some((code, next)) = &self.onboarding_failure { ui.label(format!("准备失败：{code}；下一步：{next}")); }
            if snapshot.gateways.iter().any(|gateway| gateway.credentials_available) { ui.small("重新准备会替换当前连接并创建新的隔离输出；若仍有任务占用名额，需先在项目页取消或放弃，无需重启工作台。"); }
            if snapshot.gateways.iter().any(|gateway| !gateway.credentials_available) { ui.small("会话已超时；本次重新准备会创建新的隔离输出，不会删除旧远端残留。"); }
            ui.small("支持 Ctrl+C/Ctrl+V：可从记事本复制内容后粘贴到任意输入框。");
            ui.small("当前版本只连接并执行列表中的第一台 Worker；其余角色仅保存配置，尚不参与调度。");
            ui.small("Windows 只负责控制和显示；任务负载、模型调用和资源门禁在 Linux Worker 上执行。");

            ui.separator();
            // One page per section: the model's three fields, then one page per
            // configured worker, then a review page. A page never shows another
            // page's fields, so saving one section cannot be confused with
            // another; the save itself still writes one settings file.
            let page = self.settings_step.page(worker_count);
            ui.small(format!(
                "第 {} / {} 页 · {}",
                self.settings_step.step() + 1,
                total,
                settings_page_title(page, &self.configured_workers),
            ));
            match page {
                settings_wizard::Page::Model => {
                    ui.heading("模型配置");
                    ui.small("三项：模型服务地址、API key、默认模型。全部明文保存在本机 SQLite。");
                    ui.horizontal(|ui| {
                        ui.label("模型服务地址");
                        if ui.add(egui::TextEdit::singleline(&mut self.onboarding_model_base_url).id(egui::Id::new("onboard-model-url")).margin(egui::Margin::symmetric(12, 12))).changed() && !self.token_origin.is_empty() {
                            self.onboarding_model_token.clear();
                            self.token_origin.clear();
                            self.settings_notice = Some("服务地址已改变，请重新输入 API key；旧保存配置尚未改变。".into());
                        }
                        ui.small("例如 https://model.example；必须是 HTTPS origin");
                    });
                    ui.horizontal(|ui| {
                        ui.label("API key");
                        ui.add(egui::TextEdit::singleline(&mut self.onboarding_model_token).id(egui::Id::new("onboard-model-token")).margin(egui::Margin::symmetric(12, 12)));
                        ui.small("明文输入并保存在本机 SQLite，不写入日志或回执");
                    });
                    ui.horizontal(|ui| {
                        ui.label("默认模型");
                        ui.add(egui::TextEdit::singleline(&mut self.onboarding_model).id(egui::Id::new("onboard-model-name")).margin(egui::Margin::symmetric(12, 12)));
                        ui.small("例如 gpt-6.1-sol");
                    });
                }
                settings_wizard::Page::Worker(index) => {
                    ui.heading(match self.configured_workers.get(index) {
                        Some(worker) => format!("Worker 配置机：{}", worker.role.label()),
                        None => "Worker 配置机".to_owned(),
                    });
                    ui.small("四台固定角色，各一台：拆分 → 开发 → 测试 → 审查。每页含 IP、账号、密码。");
                    let mut remove = false;
                    match self.configured_workers.get_mut(index) {
                        Some(worker) => {
                            ui.horizontal(|ui| {
                                ui.label("IP");
                                ui.add(egui::TextEdit::singleline(&mut worker.host).id(egui::Id::new("worker-host").with(index)).margin(egui::Margin::symmetric(12, 12)));
                                ui.small("例如 192.168.1.20");
                            });
                            ui.horizontal(|ui| {
                                ui.label("账号");
                                ui.add(egui::TextEdit::singleline(&mut worker.username).id(egui::Id::new("worker-username").with(index)).margin(egui::Margin::symmetric(12, 12)));
                                ui.small("通常为 root");
                            });
                            ui.horizontal(|ui| {
                                ui.label("密码");
                                ui.add(egui::TextEdit::singleline(&mut worker.password).id(egui::Id::new("worker-password").with(index)).margin(egui::Margin::symmetric(12, 12)));
                                ui.small("明文输入并保存到本机 SQLite，不写入日志或回执");
                            });
                            remove = ui.small_button("移除这台 Worker").clicked();
                        }
                        None => {
                            ui.colored_label(theme::WARN, "这台 Worker 已不存在；请返回上一页。");
                        }
                    }
                    if remove {
                        self.configured_workers.remove(index);
                        self.onboarding_input_error = None;
                        self.settings_step.clamp(self.configured_workers.len());
                    }
                }
                settings_wizard::Page::Summary => {
                    let model = self.draft_model_settings();
                    let base_url = if model.base_url.is_empty() { "（未填写服务地址）" } else { model.base_url.as_str() };
                    let model_name = if model.model.is_empty() { "（未填写默认模型）" } else { model.model.as_str() };
                    ui.heading("确认与保存");
                    ui.small("模型与每台 Worker 分页填写；保存只更新本机配置数据库，不改变当前连接状态。");
                    ui.label(format!(
                        "{} 模型配置：{base_url} · {model_name}",
                        if model.validate_shape() { "✓" } else { "✗" },
                    ));
                    for (index, worker) in self.configured_workers.iter().enumerate() {
                        let host = if worker.host.trim().is_empty() { "（未填写 IP）" } else { worker.host.trim() };
                        ui.label(format!(
                            "{} {}：{host} · {}",
                            if worker.validate_shape() { "✓" } else { "✗" },
                            format!("Worker 配置机 {}/{}（{}）", index + 1, worker_count, worker.role.label()),
                            worker.username.trim(),
                        ));
                    }
                    let addable: Vec<_> = connection_settings::WorkerRole::ALL.iter()
                        .copied().filter(|role| !self.configured_workers.iter().any(|worker| worker.role == *role)).collect();
                    if addable.is_empty() {
                        ui.small("四个角色已全部配置；如需更换，请先移除对应角色。");
                    } else {
                        ui.horizontal(|ui| {
                            if ui.button("＋ 添加 Worker").clicked() {
                                self.configured_workers.push(connection_settings::ConfiguredWorker {
                                    id: format!("worker-{}", addable[0].as_str()), role: addable[0],
                                    host: String::new(), username: "root".into(), password: String::new(),
                                });
                                // The new worker has its own page just before this
                                // one: land on it so its fields can be filled now.
                                self.settings_step.clamp(self.configured_workers.len());
                            }
                            ui.small(format!("下一个可添加角色：{}", addable[0].label()));
                        });
                    }
                }
            }
            // Section-scoped status: a page comments only on its own fields, so
            // a half-filled worker page cannot look like a broken model section.
            // Kept neutral (small text, not the warning colour) because a fresh
            // page is empty by definition and has nothing to apologise for.
            if let Err(copy) = settings_wizard::validate_page(page, &self.draft_model_settings(), &self.configured_workers) {
                ui.small(copy);
            }
            });
            // A page may have added or removed a worker above; the footer must
            // act on the page list as it is now, not as it was before the body.
            worker_count = self.configured_workers.len();
            total = settings_wizard::Wizard::pages(worker_count).len();
            self.settings_step.clamp(worker_count);
            ui.separator();
            ui.horizontal(|ui| {
                if ui.add_enabled(self.settings_step.step() > 0, egui::Button::new("上一步")).clicked() {
                    self.onboarding_input_error = None;
                    self.settings_step.back();
                }
                if ui.add_enabled(self.settings_step.step() + 1 < total, egui::Button::new("下一步")).clicked() {
                    self.onboarding_input_error = None;
                    self.settings_step.next(worker_count);
                }
                if ui.button("关闭设置").clicked() { self.dismiss_connection_settings(); }
            });
            let ready = !self.pending.contains("worker-provision");
            ui.horizontal(|ui| {
                if ui.add_enabled(ready, egui::Button::new("保存配置")).clicked() { self.save_connection_settings(); }
                if ui.add_enabled(ready, egui::Button::new(if self.pending.contains("worker-provision") { "正在准备 Worker（等待回执）" } else { "自动准备并连接 Worker" })).clicked() {
                    let Some(worker) = self.configured_workers.first() else {
                        self.onboarding_input_error = Some("至少配置一台 Worker".into());
                        return;
                    };
                    let request = ProvisionRequest {
                        host: worker.host.trim().into(),
                        root_user: worker.username.trim().into(),
                        root_password: worker.password.as_bytes().to_vec(),
                        model_base_url: self.onboarding_model_base_url.trim().into(),
                        model_token: self.onboarding_model_token.as_bytes().to_vec(),
                        model: self.onboarding_model.trim().into(),
                    };
                    match validate_provision_input(&request) {
                        Ok(()) => {
                            if !self.save_connection_settings() { return; }
                            self.onboarding_input_error = None;
                            self.onboarding_failure = None;
                            self.onboarding_reprepare_requested = false;
                            self.send("worker-provision".into(), UiCommand::ProvisionWorker { request });
                            for worker in &mut self.configured_workers { worker.password.clear(); }
                            self.onboarding_model_token.clear();
                        }
                        Err(error) => self.onboarding_input_error = Some(onboarding_input_error_copy(&error)),
                    }
                }
            });
        });
        if response.should_close() { self.dismiss_connection_settings(); }
    }
    /// Record one close-path state in `--state-dir`. Best effort by design: a
    /// failed write leaves the previous record in place and the harness reads
    /// the situation as unrecorded rather than as whatever it might have been.
    fn record_exit(&self, state: exit_status::ExitState, reason: Option<exit_status::CloseReason>, unfinished: usize) {
        exit_status::record(std::path::Path::new(&self.state_dir), state, reason, unfinished, self.pending_count());
    }
    fn request_close_confirmation(&mut self, unfinished: usize) {
        if !self.confirm_close {
            self.confirm_close = true;
            self.record_exit(exit_status::ExitState::CloseConfirmPending, None, unfinished);
        }
    }
    fn begin_close(&mut self, reason: exit_status::CloseReason, unfinished: usize) {
        self.confirm_close = false;
        self.close_reason = Some(reason);
        self.closing = true;
        self.record_exit(exit_status::ExitState::Closing, Some(reason), unfinished);
        self.service.disconnect();
    }
    fn run_detail(&mut self, ui: &mut egui::Ui, view: &RunView) {
        let r = &view.run;
        ui.heading(&r.template);
        ui.label(format!("状态：{}；第 {} 次；{}", r.status, r.attempt, if view.read_only { "只读" } else { "本地入口所属" }));
        ui.monospace(&r.id);
        if let Some(reason) = &view.disabled_reason { ui.label(reason); }
        ui.horizontal_wrapped(|ui| {
            self.button(ui, "查看状态", view.can_status, format!("status:{}", r.id), UiCommand::Status { run_id: r.id.clone() });
            self.button(ui, "刷新审批", view.can_approvals, format!("approvals:{}", r.id), UiCommand::Approvals { run_id: r.id.clone() });
            self.button(ui, "查看报告", view.can_report, format!("report:{}", r.id), UiCommand::Report { run_id: r.id.clone() });
            self.button(ui, "重试", view.can_retry, format!("retry:{}", r.id), UiCommand::Retry { run_id: r.id.clone(), attempt: r.attempt });
            self.button(ui, "取消任务", view.can_cancel, format!("cancel:{}", r.id), UiCommand::Cancel { run_id: r.id.clone() });
        });
        // Run reattach (T5): query the worker's ledger, take over what it proves,
        // or abandon with a human reason. Query and takeover are one-click; abandon
        // collects a reason (and an optional force flag) first, because it releases
        // the slot without exit proof.
        if view.can_query || view.can_takeover || view.can_abandon {
            ui.horizontal_wrapped(|ui| {
                self.button(ui, "查询 Worker 账本", view.can_query, format!("run_query:{}", r.id), UiCommand::RunQuery { run_id: r.id.clone() });
                self.button(ui, "接管已证明的结果", view.can_takeover, format!("run_takeover:{}", r.id), UiCommand::RunTakeover { run_id: r.id.clone(), query_message_id: format!("gui-takeover:{}", r.id) });
                if view.can_abandon {
                    let open = self.abandon_for.as_deref() == Some(r.id.as_str());
                    if ui.add_enabled(!open, egui::Button::new("放弃任务…")).clicked() {
                        self.abandon_for = Some(r.id.clone());
                        self.abandon_reason.clear();
                        self.abandon_force = false;
                    }
                }
            });
            if self.abandon_for.as_deref() == Some(r.id.as_str()) {
                ui.horizontal_wrapped(|ui| {
                    ui.label("放弃原因（必填）：");
                    // .id()：显式 Id 原样生效，测试可 read_response 读回；全宽 + 12px
                    // 内边距与其它输入同构（2026-12-29 次要表面收尾）。
                    ui.add(egui::TextEdit::singleline(&mut self.abandon_reason).id(egui::Id::new("abandon-reason-input")).desired_width(f32::INFINITY).margin(egui::Margin::symmetric(12, 12)));
                });
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.abandon_force, "强制（worker 账本仍显示执行中）");
                    let reason = self.abandon_reason.trim().to_owned();
                    let can_submit = !reason.is_empty() && !self.pending.contains(&format!("run_abandon:{}", r.id));
                    if ui.add_enabled(can_submit, egui::Button::new("确认放弃")).clicked() {
                        self.send(format!("run_abandon:{}", r.id), UiCommand::RunAbandon {
                            run_id: r.id.clone(), reason, force: self.abandon_force,
                            query_message_id: Some(format!("gui-abandon:{}", r.id)),
                        });
                        self.abandon_for = None;
                        self.abandon_reason.clear();
                        self.abandon_force = false;
                    }
                    if ui.button("取消").clicked() { self.abandon_for = None; }
                });
            }
        }
        for (label, field) in [("创建", "created_at"), ("实际进度", "progress_at"), ("实际联系", "contact_at")] {
            ui.small(format!("{label}：{}", r.detail.get(field).and_then(|v| v.as_u64()).map(stamp).unwrap_or_else(|| "未观测".into())));
        }
        for field in ["contact_source", "progress_source", "reason", "failure", "artifact_dir"] {
            if let Some(value) = r.detail.get(field) { ui.label(format!("{field}：{value}")); }
        }
        ui.monospace(format!("epoch={} session={:?}",r.epoch,r.session));
        for (label, field) in [("进程 Launch 证据", "owner_launch"), ("结果报告", "report"), ("独立核验", "verification"), ("退出证据", "exit_proof")] {
            if let Some(value) = r.detail.get(field) {
                ui.separator(); ui.strong(label);
                ui.add(egui::Label::new(RichText::new(serde_json::to_string_pretty(value).unwrap_or_default()).monospace()).wrap());
            }
        }
    }
}
fn readiness(value: &Readiness) -> &'static str { match value { Readiness::NotStarted => "未启动", Readiness::Starting => "启动中", Readiness::Ready => "已就绪", Readiness::NotReady => "未就绪", Readiness::Stopped => "已停止" } }
fn stamp(value: u64) -> String { if value == 0 { "未观测".into() } else { format!("{value}（Unix 秒）") } }

#[cfg(test)]
mod page_nav_tests {
    use super::{Page, PAGE_LABELS};

    /// 四页 IA：默认落在终端（日常主入口），页签文案固定，供 toolbar 渲染。
    #[test]
    fn default_page_is_terminal_and_labels_are_fixed() {
        assert_eq!(Page::default(), Page::Terminal);
        assert_eq!(PAGE_LABELS.len(), 4);
        assert_eq!(PAGE_LABELS[0], ("终端", Page::Terminal));
        assert_eq!(PAGE_LABELS[1], ("项目", Page::Projects));
        assert_eq!(PAGE_LABELS[2], ("待办", Page::Todo));
        assert_eq!(PAGE_LABELS[3], ("技能", Page::Skills));
    }
}
