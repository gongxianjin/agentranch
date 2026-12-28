//! "会话" page: local view of remote AI coding sessions (P0).
//!
//! The manager only renders buffers and forwards input; sessions run on the
//! configured SSH workers. Credentials come from the in-memory worker settings.

use std::path::{Path, PathBuf};

use agentranch::core::remote_sessions::{RemoteSessions, SessionSpec, SessionView};
use agentranch::core::service::{AppSnapshot, UiCommand};
use eframe::egui::{self, RichText};

use super::connection_settings::ConfiguredWorker;
use super::components;
use super::theme;

pub struct SessionsUi {
    pub open: bool,
    selected: Option<String>,
    worker_index: usize,
    label: String,
    directory: String,
    command: String,
    /// P2 简单模式：一句话任务 → 非交互命令 → 附带 git diff。
    simple_task: bool,
    task_prompt: String,
    template: String,
    input: String,
    error: Option<String>,
    /// Keep the default command aligned with the last focused worker index.
    initialized: bool,
    /// Terminal simple-task rows: whether the diff tail display is open.
    reveal_diff: bool,
    /// The abandon confirm is armed by the first click and submitted by the
    /// second; switching rows disarms it. Abandon is terminal and never
    /// re-dispatched automatically, so a mis-click must not be one click.
    abandon_armed: bool,
}

impl Default for SessionsUi {
    fn default() -> Self {
        Self {
            open: false,
            selected: None,
            worker_index: 0,
            label: String::new(),
            directory: String::new(),
            command: "claude".into(),
            simple_task: false,
            task_prompt: String::new(),
            template: "claude -p {prompt}".into(),
            input: String::new(),
            error: None,
            initialized: false,
            reveal_diff: false,
            abandon_armed: false,
        }
    }
}

/// One sidebar/central row, keyed by the unified ledger. Snapshot rows are the
/// source of truth (they survive restarts); a running session overlays its
/// live PTY view for real-time output. Live-only entries cover the window
/// between `sessions.start()` and the next ledger reconcile.
struct LedgerRow<'a> {
    run_id: &'a str,
    session_id: &'a str,
    title: String,
    host: &'a str,
    username: &'a str,
    mode: &'a str,
    session_status: &'a str,
    /// Unified-ledger run status; empty for live-only rows before reconcile.
    run_status: &'a str,
    exit_code: Option<i32>,
    diff_sha256: Option<&'a str>,
    view: Option<&'a SessionView>,
}

impl SessionsUi {
    pub fn open(&mut self) { self.open = true; }
    pub fn close(&mut self) { self.open = false; }

    /// Home-inbox navigation: select the ledger row the user clicked.
    pub fn focus_row(&mut self, run_id: &str) { self.selected = Some(run_id.to_owned()); }

    /// Draw the session page. Returns true when the user asked to go back to
    /// the project workbench. Explicit UiCommands (query/reconnect) are pushed
    /// onto `commands` for the caller to submit; nothing is inferred success.
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        sessions: &RemoteSessions,
        snapshot: &AppSnapshot,
        workers: &[ConfiguredWorker],
        state_dir: &str,
        commands: &mut Vec<(String, UiCommand)>,
    ) -> bool {
        let mut back = false;
        let active: Vec<&ConfiguredWorker> = workers.iter().filter(|worker| !worker.host.trim().is_empty()).collect();
        sessions.pump();
        let views = sessions.views();
        // 账本行是唯一来源（含重启恢复的非终态行）；尚未入账的实时会话
        // 临时并入列表，等待下一次 reconcile 落账。
        let mut rows: Vec<LedgerRow> = snapshot.remote_sessions.iter().map(|row| {
            let view = views.iter().find(|view| view.id == row.session_id);
            LedgerRow {
                run_id: &row.run_id,
                session_id: &row.session_id,
                title: if row.label.trim().is_empty() { format!("会话 {}", row.run_id.chars().take(8).collect::<String>()) } else { row.label.clone() },
                host: &row.host,
                username: &row.username,
                mode: &row.mode,
                session_status: &row.session_status,
                run_status: &row.run_status,
                exit_code: row.exit_code,
                diff_sha256: row.diff_sha256.as_deref(),
                view,
            }
        }).collect();
        for view in views.iter().filter(|view| !snapshot.remote_sessions.iter().any(|row| row.session_id == view.id)) {
            rows.push(LedgerRow {
                run_id: &view.id,
                session_id: &view.id,
                title: self.title_for(view),
                host: &view.host,
                username: &view.username,
                mode: &view.mode,
                session_status: &view.status,
                run_status: "",
                exit_code: view.exit_code,
                diff_sha256: None,
                view: Some(view),
            });
        }
        let known = |key: &str| rows.iter().any(|row| row.run_id == key || row.session_id == key);
        if self.selected.as_ref().is_none_or(|key| !known(key)) {
            self.selected = rows.first().map(|row| row.run_id.to_owned());
        }
        if !self.initialized {
            self.initialized = true;
        }
        egui::Panel::left("session-list").resizable(true).default_size(270.).min_size(220.).show(ui, |ui| {
            ui.add_space(2.);
            ui.horizontal_wrapped(|ui| {
                if ui.selectable_label(false, "工作台 / 项目").clicked() { back = true; }
                let _ = ui.selectable_label(true, "会话");
            });
            components::hairline(ui);
            ui.add_space(6.);
            ui.label(RichText::new("新建远程会话").strong());
            ui.small("会话跑在远端 Worker，本地只接收输出，不占本机 CPU/内存。");
            ui.add_space(4.);
            if active.is_empty() {
                ui.label(RichText::new("请先在连接设置里填写 Worker（主机 / 账号 / 密码）。").color(theme::WARN));
            } else {
                if self.worker_index >= active.len() { self.worker_index = 0; }
                let current = active[self.worker_index];
                egui::ComboBox::from_id_salt("session-worker")
                    .selected_text(format!("{} · {}@{}", current.role.label(), current.username, current.host))
                    .show_ui(ui, |ui| {
                        for (index, worker) in active.iter().enumerate() {
                            ui.selectable_value(
                                &mut self.worker_index,
                                index,
                                format!("{} · {}@{}", worker.role.label(), worker.username, worker.host),
                            );
                        }
                    });
            }
            ui.label("标签（可选）");
            ui.text_edit_singleline(&mut self.label);
            ui.label("远端仓库目录");
            ui.add(egui::TextEdit::singleline(&mut self.directory).hint_text("/home/user/project"));
            ui.checkbox(&mut self.simple_task, "简单任务模式（非交互，一句话 → 改动 + git diff）");
            if self.simple_task {
                ui.label("任务描述");
                ui.add(egui::TextEdit::singleline(&mut self.task_prompt).hint_text("修复登录页在窄屏下的换行错位"));
                ui.label("命令模板（{prompt} 会替换为安全转义后的任务描述）");
                ui.add(egui::TextEdit::singleline(&mut self.template).hint_text("claude -p {prompt}"));
            } else {
                ui.label("远端命令");
                ui.add(egui::TextEdit::singleline(&mut self.command).hint_text("claude"));
            }
            if let Some(worker) = active.get(self.worker_index) {
                let host = worker.host.trim();
                let capacity = sessions.capacity(host);
                let running = views.iter().filter(|view| view.host == host && matches!(view.status.as_str(), "running" | "starting")).count();
                ui.horizontal(|ui| {
                    ui.label("并发上限");
                    if ui.small_button("−").clicked() && capacity > 1 { sessions.set_capacity(host, capacity - 1); }
                    ui.label(format!("{capacity}"));
                    if ui.small_button("＋").clicked() && capacity < 64 { sessions.set_capacity(host, capacity + 1); }
                    ui.small(format!("已用 {running}，超出自动排队"));
                });
            }
            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::WARN));
            }
            if ui.add_enabled(!active.is_empty(), egui::Button::new("新建会话")).clicked() {
                match self.start_session(sessions, &active, snapshot, state_dir) {
                    Ok(id) => {
                        self.selected = Some(id);
                        self.error = None;
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            ui.separator();
            egui::ScrollArea::vertical().id_salt("session-scroll").show(ui, |ui| {
                if rows.is_empty() {
                    ui.label(RichText::new("还没有会话。").color(theme::MUTED));
                }
                for row in &rows {
                    let label = format!("{}\n{} · {}", row.title, row.host, status_label(display_status(row)));
                    if ui.selectable_label(self.selected.as_deref() == Some(row.run_id), label).clicked() {
                        self.selected = Some(row.run_id.to_owned());
                        self.abandon_armed = false;
                    }
                }
            });
        });
        egui::CentralPanel::default().show(ui, |ui| {
            let Some(row) = self.selected.as_deref().and_then(|key| rows.iter().find(|row| row.run_id == key || row.session_id == key)) else {
                components::page_header(ui, "远程会话", "左侧选择 Worker、填写远端目录与命令，点“新建会话”。多个会话可同时并行，互不占本地资源。");
                return;
            };
            self.ledger_row_body(ui, row, sessions, workers, commands);
        });
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
        back
    }

    /// Refill the restored entry's worker password from the configured worker
    /// before a manual query/reconnect. Restored specs carry no password (the
    /// ledger stores a digest only); the saved plaintext connection settings
    /// are the source — matched by host and username, landing in memory only.
    /// Returns false when the action cannot proceed: no matching password (or
    /// no entry) — the operator sees why and nothing is submitted.
    fn refill_password(&mut self, sessions: &RemoteSessions, workers: &[ConfiguredWorker], row: &LedgerRow) -> bool {
        let worker = workers.iter().find(|worker| {
            worker.host.trim() == row.host && worker.username.trim() == row.username && !worker.password.is_empty()
        });
        match worker {
            Some(worker) => match sessions.set_password(row.session_id, worker.password.trim()) {
                Ok(()) => { self.error = None; true }
                Err(error) => { self.error = Some(error.to_string()); false }
            },
            None => {
                self.error = Some("连接设置里没有该 Worker 的密码；请先在连接设置填写并保存，再查询/重连。".into());
                false
            }
        }
    }

    /// The two-click abandon control (spec §5.3: an unresolvable session is
    /// abandoned by the operator). The first click arms, the second submits
    /// `RemoteSessionAbandon` with the fixed operator reason; the audit keeps
    /// run identity and actor, the reason names the surface.
    fn abandon_button(&mut self, ui: &mut egui::Ui, row: &LedgerRow, commands: &mut Vec<(String, UiCommand)>) {
        let label = if self.abandon_armed { "确认放弃" } else { "放弃" };
        if ui.button(label).clicked() {
            if self.abandon_armed {
                self.abandon_armed = false;
                commands.push((
                    format!("remote-abandon:{}", row.run_id),
                    UiCommand::RemoteSessionAbandon { run_id: row.run_id.to_owned(), reason: "操作员从会话页放弃".into() },
                ));
            } else {
                self.abandon_armed = true;
            }
        }
    }

    /// Central-panel body for one ledger row. Status decides the affordances:
    /// unknown → query only (input disabled, no send, no AO takeover claims);
    /// disconnected → reconnect; terminal → exit code, diff digest and tail
    /// view for simple tasks; otherwise the live terminal with input/^C/stop.
    fn ledger_row_body(&mut self, ui: &mut egui::Ui, row: &LedgerRow, sessions: &RemoteSessions, workers: &[ConfiguredWorker], commands: &mut Vec<(String, UiCommand)>) {
        ui.horizontal_wrapped(|ui| {
            ui.heading(RichText::new(&row.title).strong());
            ui.label(RichText::new(format!("{}@{}", row.username, row.host)).color(theme::MUTED));
            let unknown = !terminal_run(row.run_status) && (row.session_status == "unknown" || row.run_status == "unknown");
            let status_text = if terminal_run(row.run_status) {
                status_label(display_status(row)).to_string()
            } else if row.run_status.is_empty() || row.run_status == row.session_status {
                status_label(row.session_status).to_string()
            } else {
                format!("{}（账本：{}）", status_label(row.session_status), status_label(row.run_status))
            };
            let color = if unknown { theme::WARN } else if row.session_status == "running" { theme::OK_GREEN } else { theme::MUTED };
            ui.label(RichText::new(status_text).color(color));
            if let Some(code) = row.exit_code {
                ui.label(RichText::new(format!("退出码 {code}")).color(theme::MUTED));
            }
        });
        if let Some(view) = row.view {
            ui.small(format!("命令：{}", view.command));
            if !view.detail.is_empty() {
                ui.label(RichText::new(format!("连接/错误：{}", view.detail.chars().take(400).collect::<String>())).color(theme::WARN));
            }
        }
        ui.separator();
        let unknown = !terminal_run(row.run_status) && (row.session_status == "unknown" || row.run_status == "unknown");
        if unknown {
            ui.label(RichText::new("未知/需恢复：会话状态未知，远端可能已中断或重启。").color(theme::WARN));
            ui.small("先“查询远端”确认真实状态，再决定重连或放弃；在确认前不要继续输入。");
            ui.add_enabled(false, egui::TextEdit::singleline(&mut self.input).hint_text("状态未知，查询恢复后再输入"));
            ui.horizontal(|ui| {
                if ui.button("查询远端").clicked() {
                    if self.refill_password(sessions, workers, row) {
                        commands.push((format!("remote-query:{}", row.run_id), UiCommand::RemoteSessionQuery { run_id: row.run_id.to_owned() }));
                    }
                }
                self.abandon_button(ui, row, commands);
            });
            if let Some(error) = &self.error { ui.label(RichText::new(error).color(theme::WARN)); }
            return;
        }
        if row.session_status == "disconnected" {
            ui.label("会话已断开：远端 tmux 会话可能仍在运行。重连会接管现有会话，不重新执行命令。");
            ui.add_enabled(false, egui::TextEdit::singleline(&mut self.input).hint_text("重连后再输入"));
            ui.horizontal(|ui| {
                if ui.button("重连").clicked() {
                    if self.refill_password(sessions, workers, row) {
                        commands.push((format!("remote-reconnect:{}", row.run_id), UiCommand::RemoteSessionReconnect { run_id: row.run_id.to_owned() }));
                    }
                }
                self.abandon_button(ui, row, commands);
            });
            if let Some(error) = &self.error { ui.label(RichText::new(error).color(theme::WARN)); }
            return;
        }
        if let Some(view) = row.view {
            if matches!(view.status.as_str(), "running" | "starting" | "queued") {
                self.terminal_body(ui, view, sessions);
                return;
            }
        }
        if terminal_session(row.session_status) || terminal_run(row.run_status) {
            if row.mode == "simple_task" {
                if let Some(hash) = row.diff_sha256 {
                    let prefix: String = hash.chars().take(12).collect();
                    ui.label(format!("diff 摘要 sha256:{prefix}…"));
                }
                if ui.button("查看 diff").clicked() { self.reveal_diff = !self.reveal_diff; }
                if self.reveal_diff {
                    egui::ScrollArea::vertical().id_salt(("session-diff", row.run_id)).max_height(320.).show(ui, |ui| {
                        match row.view {
                            Some(view) if !view.output.is_empty() => {
                                ui.add(egui::Label::new(RichText::new(strip_ansi(&view.output)).monospace()).wrap());
                            }
                            _ => {
                                ui.label(RichText::new("输出尾部不在本机：重启后账本只保留 diff 摘要；完整 diff 请在远端仓库查看。").color(theme::MUTED));
                            }
                        }
                    });
                }
            }
            return;
        }
        ui.label(RichText::new("运行中：本机运行时暂未接管该会话（刚重启时会出现）；等待自动恢复，或查询远端确认。").color(theme::MUTED));
    }

    /// The live PTY terminal: real-time output plus input/^C/stop. Shared by
    /// ledger rows whose session is still running and legacy live-only rows.
    fn terminal_body(&mut self, ui: &mut egui::Ui, view: &SessionView, sessions: &RemoteSessions) {
        egui::ScrollArea::vertical()
            .id_salt(("session-terminal", view.id.as_str()))
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .max_height(ui.available_height() - 74.)
            .show(ui, |ui| {
                if view.truncated { ui.small("（较早输出已截断，只保留末尾 512KB）"); }
                let text = strip_ansi(&view.output);
                ui.add(egui::Label::new(RichText::new(text).monospace()).wrap().selectable(true));
            });
        ui.separator();
        ui.horizontal(|ui| {
            let running = view.status == "running";
            let response = ui.add_enabled(running, egui::TextEdit::singleline(&mut self.input).hint_text("输入内容后回车发送；支持多行由终端程序自己处理"));
            let enter = response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let send = ui.add_enabled(running && !self.input.is_empty(), egui::Button::new("发送")).clicked() || (enter && !self.input.is_empty());
            if send {
                let mut line = std::mem::take(&mut self.input);
                line.push('\n');
                if let Err(error) = sessions.send_input(&view.id, line.as_bytes()) {
                    self.error = Some(error.to_string());
                }
                response.request_focus();
            }
            if ui.add_enabled(running, egui::Button::new("中断 ^C")).clicked() {
                let _ = sessions.interrupt(&view.id);
            }
            if ui.add_enabled(running || view.status == "queued", egui::Button::new("停止会话")).clicked() {
                let _ = sessions.stop(&view.id);
            }
        });
        if let Some(error) = &self.error { ui.label(RichText::new(error).color(theme::WARN)); }
    }

    fn title_for(&self, view: &SessionView) -> String {
        if view.label.trim().is_empty() { format!("会话 {}", view.id.chars().take(8).collect::<String>()) } else { view.label.clone() }
    }

    fn start_session(
        &self,
        sessions: &RemoteSessions,
        workers: &[&ConfiguredWorker],
        snapshot: &AppSnapshot,
        state_dir: &str,
    ) -> Result<String, String> {
        let worker = workers.get(self.worker_index).copied().ok_or_else(|| "没有可用的 Worker 配置".to_owned())?;
        if worker.password.is_empty() { return Err("Worker 密码为空；请先在连接设置里重新填写并保存。".into()); }
        let directory = self.directory.trim();
        if !directory.is_empty() {
            if !directory.starts_with('/') || directory.split('/').any(|part| part == "..") {
                return Err("远端仓库目录必须是绝对路径且不含 ..".into());
            }
            if !directory.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-~".contains(&b)) {
                return Err("远端仓库目录包含不支持的字符".into());
            }
        }
        let command = if self.simple_task {
            simple_task_command(directory, self.template.trim(), self.task_prompt.trim())?
        } else {
            if self.command.trim().is_empty() { return Err("请填写远端命令，例如 claude".into()); }
            let base = self.command.trim();
            if directory.is_empty() { base.to_owned() } else { format!("cd '{directory}' && exec {base}") }
        };
        let label = if !self.label.trim().is_empty() {
            self.label.trim().to_owned()
        } else if self.simple_task && !self.task_prompt.trim().is_empty() {
            self.task_prompt.trim().chars().take(60).collect()
        } else {
            worker.host.clone()
        };
        let spec = SessionSpec {
            label,
            host: worker.host.trim().into(),
            port: 22,
            username: worker.username.trim().into(),
            password: worker.password.clone(),
            known_hosts: known_hosts_for(snapshot, state_dir),
            command,
            cols: 140,
            rows: 40,
            mode: if self.simple_task { "simple_task".into() } else { "interactive".into() },
        };
        sessions.start(spec).map_err(|error| format!("{error:#}"))
    }
}

/// POSIX single-quote escaping for one prompt token.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Build a non-interactive simple-task command: run the template with the
/// quoted prompt inside the repo, then print a structured `git diff` region.
/// The template's exit code is captured into `agentranch_rc` and re-emitted
/// at the end so the wrap's `__AO_EXIT__` marker (and the helper's own exit)
/// carry the task's real exit; the completion gate reads the markers from
/// the output tail.
pub fn simple_task_command(directory: &str, template: &str, prompt: &str) -> Result<String, String> {
    if prompt.is_empty() { return Err("请填写任务描述".into()); }
    if prompt.len() > 8000 { return Err("任务描述过长（最多 8000 字节）".into()); }
    if prompt.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err("任务描述不能包含换行或控制字符".into());
    }
    if !template.contains("{prompt}") { return Err("命令模板必须包含 {prompt} 占位符".into()); }
    if directory.is_empty() { return Err("简单任务模式必须填写远端仓库目录".into()); }
    let command = template.replace("{prompt}", &shell_quote(prompt));
    Ok(format!(
        "cd '{directory}' && {command} ; agentranch_rc=$?; printf \"\\n__AO_DIFF_START__\\n\"; git -C '{directory}' --no-pager diff; c=$?; printf \"\\n__AO_DIFF_END__%s__\" \"$c\"; exit $agentranch_rc"
    ))
}

fn status_label(status: &str) -> &'static str {
    match status {
        "running" => "运行中",
        "exited" => "已结束",
        "failed" => "失败",
        "stopped" => "已停止",
        "starting" => "启动中",
        "queued" => "排队中",
        "disconnected" => "已断开",
        "abandoned" => "已放弃",
        "done" => "已完成",
        _ => "未知",
    }
}

/// PTY 状态机的终态；非终态（含 disconnected/unknown）都可继续恢复。
fn terminal_session(status: &str) -> bool { matches!(status, "exited" | "failed" | "stopped" | "abandoned") }

/// 统一账本 Run 的终态；"unknown" 不是终态（需要先查询恢复）。
fn terminal_run(status: &str) -> bool { matches!(status, "done" | "failed" | "exited" | "stopped" | "abandoned") }

/// UI 展示的生效状态：统一账本的 run 一旦终态就是权威记录——运行时镜像行
/// 若停在 unknown（例如旧版本放弃时只落了 run），不得让该行继续显示为可恢
/// 复；run 非终态时以运行时会话状态为准。
fn display_status<'a>(row: &'a LedgerRow<'a>) -> &'a str {
    if terminal_run(row.run_status) { row.run_status } else { row.session_status }
}

/// Prefer the provisioned gateway known_hosts; fall back to a local state file.
pub(crate) fn known_hosts_for(snapshot: &AppSnapshot, state_dir: &str) -> String {
    if let Some(gateway_path) = snapshot.provision_ledger.as_ref().and_then(|ledger| ledger.gateway_path.as_ref()) {
        if let Ok(raw) = std::fs::read_to_string(gateway_path) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(known) = value.get("known_hosts").and_then(|value| value.as_str()) {
                    if Path::new(known).is_file() { return known.to_owned(); }
                }
            }
        }
    }
    let candidate = PathBuf::from(state_dir).join("known_hosts");
    candidate.is_file().then(|| candidate.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Strip ANSI/VT escape sequences so terminal output is readable in egui.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            index += 1;
            if index >= bytes.len() { break; }
            match bytes[index] {
                b'[' => {
                    index += 1;
                    while index < bytes.len() && !(0x40..=0x7e).contains(&bytes[index]) { index += 1; }
                    if index < bytes.len() { index += 1; }
                }
                b']' => {
                    index += 1;
                    while index < bytes.len() {
                        if bytes[index] == 0x07 { index += 1; break; }
                        if bytes[index] == 0x1b && index + 1 < bytes.len() && bytes[index + 1] == b'\\' { index += 2; break; }
                        index += 1;
                    }
                }
                _ => { index += 1; }
            }
            continue;
        }
        if bytes[index] == b'\r' { index += 1; continue; }
        match input[index..].chars().next() {
            Some(ch) => { out.push(ch); index += ch.len_utf8(); }
            None => break,
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{shell_quote, simple_task_command, strip_ansi};

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("it's ok"), "'it'\\''s ok'");
    }

    #[test]
    fn simple_task_command_quotes_prompt_and_appends_git_diff() {
        let command = simple_task_command("/home/dev/repo", "claude -p {prompt}", "修复 bug; rm -rf /").unwrap();
        assert!(command.starts_with("cd '/home/dev/repo' && claude -p '修复 bug; rm -rf /'"));
        assert!(command.contains("git -C '/home/dev/repo' --no-pager diff"));
        // Structured diff region markers (Task 7 completion gate reads these).
        assert!(command.contains("__AO_DIFF_START__"));
        assert!(command.contains("__AO_DIFF_END__%s__"));
        // The template's exit code is re-emitted at the end so the wrap's
        // __AO_EXIT__ marker carries the task's real exit.
        assert!(command.ends_with("; exit $agentranch_rc"));
        assert!(simple_task_command("/repo", "claude", "x").is_err());
        assert!(simple_task_command("/repo", "claude -p {prompt}", "a\nb").is_err());
        assert!(simple_task_command("", "claude -p {prompt}", "x").is_err());
    }

    #[test]
    fn strip_ansi_removes_csi_and_osc_sequences() {
        let raw = "\u{1b}[32mhello\u{1b}[0m\r\n\u{1b}]0;title\u{7}world";
        assert_eq!(strip_ansi(raw), "hello\nworld");
    }
}
