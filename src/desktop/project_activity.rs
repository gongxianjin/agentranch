//! One session-local display, never a lifecycle authority or a persisted history.
use std::time::Instant;
use agentranch::core::{live_output::LiveOutput, service::{LiveOutputEvent, ServiceError}};
use eframe::egui::{self, RichText};
use super::theme;

pub struct ProjectActivity {
    pub request_id: u64,
    pub project_id: String,
    text: String,
    connected: bool,
    model_finished: bool,
    pub task_status: Option<String>,
    error: Option<String>,
    submitted: Instant,
    submitted_unix_secs: u64,
    returned: Option<Instant>,
    last_output: Option<Instant>,
    received_bytes: usize,
    truncated: bool,
    following: bool,
    seen_bytes: usize,
    export_notice: Option<String>,
    export_picker: Option<std::sync::mpsc::Receiver<Option<(std::path::PathBuf, String)>>>,
    diag_picker: Option<std::sync::mpsc::Receiver<Option<(std::path::PathBuf, String)>>>,
    stages: Vec<StageMark>,
    current_stage: Option<String>,
    last_heartbeat_at: Option<Instant>,
    cancel_clicked: bool,
}
#[derive(Clone)]
struct StageMark { stage: String, detail: String, elapsed_ms: u64, at: Instant }
impl ProjectActivity {
    pub fn new(request_id: u64, project_id: String, now: Instant, submitted_unix_secs: u64) -> Self {
        Self { request_id, project_id, text: String::new(), connected: false, model_finished: false,
            task_status: None, error: None, submitted: now, submitted_unix_secs, returned: None,
            last_output: None, received_bytes: 0, truncated: false, following: true, seen_bytes: 0,
            export_notice: None, export_picker: None, diag_picker: None, stages: Vec::new(), current_stage: None,
            last_heartbeat_at: None, cancel_clicked: false }
    }
    pub fn apply(&mut self, event: LiveOutputEvent) {
        if self.request_id != event.request_id || self.project_id != event.project_id || self.returned.is_some() { return; }
        let new_body = event.received_bytes > self.received_bytes;
        self.received_bytes = self.received_bytes.max(event.received_bytes);
        self.truncated |= event.truncated;
        match event.output {
            LiveOutput::Connected => self.connected = true,
            LiveOutput::Delta(text) => {
                // Mailbox may coalesce controls ahead of this delta carrying
                // the same cumulative count. An empty truncated delta still
                // means real bytes arrived (empty upstream deltas are omitted).
                if !text.is_empty() || new_body || event.truncated {
                    self.last_output = Some(self.last_output.map_or(event.received_at, |previous| previous.max(event.received_at)));
                }
                self.text.push_str(&text);
            }
            LiveOutput::ModelFinished => self.model_finished = true,
            LiveOutput::Error(error) => self.error = Some(error),
            LiveOutput::Stage(stage) => {
                // Heartbeats prove liveness without inventing a new stage; the
                // detail names the stage the worker is still waiting in.
                if stage.stage == "heartbeat" {
                    self.last_heartbeat_at = Some(event.received_at);
                    if !stage.detail.is_empty() { self.current_stage = Some(stage.detail); }
                } else {
                    self.current_stage = Some(stage.stage.clone());
                    self.last_heartbeat_at = Some(event.received_at);
                    if self.stages.len() < 256 {
                        self.stages.push(StageMark { stage: stage.stage, detail: stage.detail, elapsed_ms: stage.elapsed_ms, at: event.received_at });
                    }
                }
            }
        }
    }
    pub fn finish(&mut self, request_id: u64, result: &Result<serde_json::Value, ServiceError>, now: Instant) {
        if self.request_id != request_id || self.returned.is_some() { return; }
        self.returned = Some(now);
        match result {
            Ok(value) => {
                let status = match value["status"].as_str() {
                    Some(status @ ("done" | "failed" | "cancelled")) => status,
                    _ => "unknown",
                };
                self.task_status = Some(status.into());
            },
            Err(_) => {
                self.task_status = Some("failed".into());
                self.error.get_or_insert_with(|| "本次操作失败；保留已有输出，任务结果以已发布记录为准，请查看操作回执。".into());
            }
        }
    }
    /// The run this activity followed was abandoned by a human and its slot is
    /// released. Only an activity that ended `unknown` can get here; the text
    /// received so far is kept as it is.
    pub fn mark_abandoned(&mut self) {
        if self.task_status.as_deref() == Some("unknown") { self.task_status = Some("abandoned".into()); }
    }
    pub fn status_label(&self) -> String {
        let base = match self.task_status.as_deref() {
            Some("done") => "最终任务结果：完成".into(),
            Some("failed") => "最终任务结果：失败".into(),
            Some("cancelled") => "最终任务结果：已取消".into(),
            Some("abandoned") => "最终任务结果：已放弃".into(),
            Some(_) => "最终任务结果：结果未知".into(),
            None if self.error.is_some() => "输出已中断；保留已有输出。等待最终任务结果。".into(),
            None if self.model_finished => "模型输出已结束；等待最终证据与产物准入。".into(),
            None if !self.text.is_empty() || self.received_bytes > 0 => "正在接收模型实际输出……".into(),
            None if self.connected => "模型已连接，等待输出……".into(),
            None => "已提交，等待模型响应……".into(),
        };
        if self.task_status.is_none() && self.error.is_none() && !self.model_finished {
            if let Some(stage) = &self.current_stage {
                let elapsed = self.submitted.elapsed().as_secs();
                let mut label = format!("{}（已 {} 秒）", stage_label(stage), elapsed);
                if let Some(heartbeat) = self.last_heartbeat_at {
                    let age = heartbeat.elapsed().as_secs();
                    if age > 10 { label.push_str(&format!("；心跳 {} 秒未更新", age)); }
                }
                return label;
            }
        }
        base
    }
    fn channel_status_label(&self, status: Option<&str>) -> &'static str {
        if status.is_some() {
            "已结束"
        } else if self.error.is_some() {
            "中断"
        } else if self.model_finished {
            "模型输出已结束"
        } else if !self.text.is_empty() || self.received_bytes > 0 {
            "已连接并收到正文"
        } else if self.connected {
            "已连接，等待正文"
        } else {
            "已提交，等待连接"
        }
    }
    fn task_status_label(status: Option<&str>) -> &'static str {
        match status {
            Some("done") => "完成",
            Some("failed") => "失败",
            Some("cancelled") => "已取消",
            Some("abandoned") => "已放弃",
            Some(_) => "结果未知",
            None => "尚未返回",
        }
    }
    fn next_step_label(&self, status: Option<&str>) -> &'static str {
        match status {
            Some("done") => "核对产物目录和操作回执",
            Some("failed") => "查看操作回执；不会自动重跑",
            Some("cancelled") => "以最终取消回执为准",
            Some("abandoned") => "名额已释放；可直接提交继续未完成步骤（需等旧任务结束）",
            Some(_) => "名额保留；不要手动释放或自动重跑",
            None if self.error.is_some() => "等待最终任务回执；不要手动释放或自动重跑",
            None if self.model_finished => "等待最终证据与产物准入",
            None if !self.text.is_empty() || self.received_bytes > 0 => "继续查看实际输出；最终结果以回执为准",
            None => "等待模型输出或最终任务回执",
        }
    }
    pub fn truncation_note(&self) -> Option<&'static str> {
        self.truncated.then_some("展示已截断；完整正文：通过最终产物核对；当前面板仅保留前 1 MiB，未展示正文不会自动回放。")
    }
    /// One-shot handoff: the UI clicked "取消运行" for the live project.
    pub fn take_cancel_request(&mut self) -> Option<String> {
        std::mem::take(&mut self.cancel_clicked).then(|| self.project_id.clone())
    }
    /// Default file name offered by the export dialog: identifies the project
    /// and the request, never invents content.
    pub fn export_file_name(&self) -> String {
        let project: String = self.project_id.chars().take(8).collect();
        format!("agentranch-{project}-{}.txt", self.request_id)
    }
    /// Exact bytes the export writes: the body this session received, verbatim.
    pub fn export_payload(&self) -> Option<&str> {
        (!self.text.is_empty()).then_some(self.text.as_str())
    }
    fn export_text(&mut self) {
        let Some(payload) = self.export_payload().map(str::to_owned) else { return; };
        // A native modal must not run inside the paint: the window would stop
        // repainting while it is open. Spawn the picker the same way the
        // document importer does and collect the chosen path on a later frame.
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let name = self.export_file_name();
        std::thread::spawn(move || {
            let path = save_text_dialog(&name);
            let _ = sender.send(path.map(|path| (path, payload)));
        });
        self.export_picker = Some(receiver);
    }
    /// Diagnostics export: stage timeline plus the body this session actually
    /// received. Kept separate from the plain-text export so the text file
    /// stays byte-exact.
    fn export_diagnostics(&mut self) {
        let stages: Vec<serde_json::Value> = self.stages.iter().map(|mark| serde_json::json!({
            "stage": mark.stage,
            "elapsed_ms": mark.elapsed_ms,
            "detail": mark.detail,
            "at_offset_secs": mark.at.saturating_duration_since(self.submitted).as_secs(),
        })).collect();
        let payload = serde_json::json!({
            "schema": "agentranch-activity-diagnostics/1",
            "request_id": self.request_id,
            "project_id": self.project_id,
            "submitted_unix_secs": self.submitted_unix_secs,
            "task_status": self.task_status,
            "current_stage": self.current_stage,
            "received_bytes": self.received_bytes,
            "truncated": self.truncated,
            "stages": stages,
            "text": self.text,
        });
        let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let project: String = self.project_id.chars().take(8).collect();
        let name = format!("agentranch-{project}-{}-diagnostics.json", self.request_id);
        std::thread::spawn(move || {
            let path = save_json_dialog(&name);
            let _ = sender.send(path.map(|path| (path, text)));
        });
        self.diag_picker = Some(receiver);
    }
    fn collect_export_result(&mut self) {
        if let Some(receiver) = &self.diag_picker {
            match receiver.try_recv() {
                Ok(None) => self.diag_picker = None,
                Ok(Some((path, payload))) => {
                    self.diag_picker = None;
                    self.export_notice = Some(match std::fs::write(&path, payload) {
                        Ok(()) => format!("诊断已导出到 {}", path.display()),
                        Err(error) => format!("诊断导出失败：{error}"),
                    });
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.diag_picker = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let Some(receiver) = &self.export_picker else { return; };
        match receiver.try_recv() {
            Ok(None) => self.export_picker = None,
            Ok(Some((path, payload))) => {
                self.export_picker = None;
                // Writing is a user-requested local file save; a failure is
                // reported, never silently dropped, and never alters the
                // live display.
                self.export_notice = Some(match std::fs::write(&path, payload) {
                    Ok(()) => format!("已导出到 {}", path.display()),
                    Err(error) => format!("导出失败：{error}"),
                });
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.export_picker = None,
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
    fn render_stage_timeline(&self, ui: &mut egui::Ui, now: Instant) {
        if self.stages.is_empty() && self.current_stage.is_none() { return; }
        ui.add_space(6.);
        let title = match &self.current_stage {
            Some(stage) => format!("执行阶段 · {}", stage_label(stage)),
            None => "执行阶段".into(),
        };
        egui::CollapsingHeader::new(RichText::new(title).strong()).default_open(true).show(ui, |ui| {
            for mark in self.stages.iter().rev().take(12).rev() {
                ui.horizontal(|ui| {
                    ui.colored_label(theme::OK_GREEN, "●");
                    ui.strong(stage_label(&mark.stage));
                    if !mark.detail.is_empty() { ui.small(&mark.detail); }
                    ui.small(format!("+{} ms · {} 秒前", mark.elapsed_ms, now.saturating_duration_since(mark.at).as_secs()));
                });
            }
            if let Some(heartbeat) = self.last_heartbeat_at {
                let age = now.saturating_duration_since(heartbeat).as_secs();
                if age > 10 {
                    ui.colored_label(theme::WARN, format!("Worker 心跳 {age} 秒未更新；可能卡在当前阶段"));
                } else {
                    ui.colored_label(theme::MUTED, format!("Worker 心跳：{age} 秒前"));
                }
            }
        });
    }
    fn render_diagnostics(&self, ui: &mut egui::Ui, now: Instant) {
        if self.stages.is_empty() { return; }
        egui::CollapsingHeader::new("运行诊断（阶段轨迹）").default_open(false).show(ui, |ui| {
            ui.small("阶段与心跳来自 Worker 实时上报，每 3 秒一条心跳；用于区分“慢”与“卡死”。");
            egui::ScrollArea::vertical().id_salt(("stage-trace", self.request_id)).max_height(160.).show(ui, |ui| {
                for mark in &self.stages {
                    ui.monospace(format!("{:>7} ms  {:<22} {}", mark.elapsed_ms, mark.stage, mark.detail));
                }
            });
            ui.small(format!("共 {} 个阶段；最近心跳：{}", self.stages.len(),
                self.last_heartbeat_at.map(|value| format!("{} 秒前", now.saturating_duration_since(value).as_secs())).unwrap_or_else(|| "无".into())));
        });
    }
    pub fn render(&mut self, ui: &mut egui::Ui, now: Instant) {
        self.render_with_published_status(ui, now, None);
    }
    pub fn render_with_published_status(&mut self, ui: &mut egui::Ui, now: Instant, published_status: Option<&str>) {
        self.collect_export_result();
        // Snapshot authority affects this paint only, never the local status
        // used by submission barriers or the operation receipt/error.
        let status = published_status.filter(|status| matches!(*status, "done" | "failed" | "cancelled" | "unknown" | "abandoned"))
            .or(self.task_status.as_deref()).map(str::to_owned);
        theme::card(ui, |ui| {
            ui.strong(RichText::new("模型实时输出（SSE）").color(theme::BRAND).size(19.));
            ui.small("执行活动 · 仅显示实际收到的模型正文；关闭工作台后不会恢复该正文。");
            ui.horizontal_wrapped(|ui| {
                if let Some(stage) = &self.current_stage {
                    theme::pill(ui, &stage_label(stage), theme::BRAND);
                }
                match status.as_deref() {
                    Some("done") => theme::pill(ui, "完成", theme::OK_GREEN),
                    Some("failed") => theme::pill(ui, "失败", theme::WARN),
                    Some("cancelled") => theme::pill(ui, "已取消", theme::MUTED),
                    Some("abandoned") => theme::pill(ui, "已放弃", theme::MUTED),
                    Some(_) => theme::pill(ui, "结果未知", theme::WARN),
                    None => theme::pill(ui, "运行中", theme::MUTED),
                }
            });
            if status.is_none() && self.error.is_none() {
                ui.horizontal_wrapped(|ui| {
                    if ui.add_enabled(!self.cancel_clicked, egui::Button::new("取消运行").small()).clicked() {
                        self.cancel_clicked = true;
                    }
                    ui.small(if self.cancel_clicked {
                        "已请求取消；正在停止 Manager 侧传输并释放名额"
                    } else {
                        "取消会停止本次传输并释放名额；远端退出证据未取得时不会标记成功"
                    });
                });
            }
            if status.is_none() { ui.label(self.status_label()); }
            ui.label(format!("输出通道：{}", self.channel_status_label(status.as_deref())));
            ui.label(format!("最终任务结果：{}", Self::task_status_label(status.as_deref())));
            ui.label(format!("下一步：{}", self.next_step_label(status.as_deref())));
            let utc = self.submitted_unix_secs % 86_400;
            ui.horizontal_wrapped(|ui| {
                ui.small(format!("提交时刻：{:02}:{:02}:{:02} UTC", utc / 3600, utc / 60 % 60, utc % 60));
                ui.small(format!("本次请求耗时：{} 秒", self.returned.unwrap_or(now).saturating_duration_since(self.submitted).as_secs()));
                ui.small(format!("已接收正文：{} bytes（{:.1} KiB）", self.received_bytes, self.received_bytes as f64 / 1024.));
            });
            ui.small(match self.last_output {
                Some(last) => format!("最近正文：{} 秒前（Manager 本机接收）", now.saturating_duration_since(last).as_secs()),
                None => "尚未收到正文；等待不代表任务失败。".into(),
            });
            self.render_stage_timeline(ui, now);
            let mut jump = false;
            let mut copy_all = false;
            let mut export = false;
            let mut export_diag = false;
            ui.horizontal_wrapped(|ui| {
                ui.strong("模型输出（纯文本）");
                ui.label(if self.following { "跟随最新" } else { "正在查看前文" });
                if !self.following && self.received_bytes > self.seen_bytes {
                    ui.label(format!("有新内容 · {} bytes", self.received_bytes - self.seen_bytes));
                }
                jump = ui.small_button("回到最新").clicked();
                let has_body = !self.text.is_empty();
                copy_all = ui.add_enabled(has_body, egui::Button::new("复制全部").small()).clicked();
                export = ui.add_enabled(has_body, egui::Button::new("导出为 .txt").small()).clicked();
                export_diag = ui.add_enabled(has_body || !self.stages.is_empty(), egui::Button::new("导出诊断 (.json)").small()).clicked();
            });
            // Copy/export carry only the body this session actually received;
            // they never synthesize text and never re-read a persisted history.
            if copy_all { ui.ctx().copy_text(self.text.clone()); }
            if export { self.export_text(); }
            if export_diag { self.export_diagnostics(); }
            let view = egui::ScrollArea::vertical().id_salt(("model-output", self.request_id))
                .max_height(320.).auto_shrink([false, true]).stick_to_bottom(true)
                .animated(false).show(ui, |ui| {
                    if self.text.is_empty() {
                        ui.label(if status.is_some() || self.model_finished {
                            "本次未收到模型正文，请查看最终任务结果与操作回执。"
                        } else if self.error.is_some() {
                            "尚未收到模型正文，输出通道已中断；等待最终任务回执。"
                        } else {
                            "等待首段正文；收到后将在这里逐段显示。"
                        });
                    } else {
                        ui.add(egui::Label::new(RichText::new(&self.text).monospace()).wrap().selectable(true));
                    }
                    if jump { ui.scroll_to_cursor(Some(egui::Align::BOTTOM)); }
                });
            self.following = view.state.clamped_offset().y + view.inner_rect.height() >= view.content_size.y - 1.;
            if self.following { self.seen_bytes = self.received_bytes; }
            if let Some(note) = self.truncation_note() { ui.colored_label(theme::WARN, note); }
            if let Some(error) = &self.error { ui.colored_label(theme::WARN, error); }
            if let Some(notice) = &self.export_notice { ui.small(notice); }
            if self.model_finished && status.is_none() { ui.small("模型输出已结束；任务结果仍以终态证据与产物准入为准。"); }
            self.render_diagnostics(ui, now);
            if let Some(status) = &status {
                ui.small(match status.as_str() {
                    "done" => "任务终态已返回；请核对产物目录。",
                    "unknown" => "任务结果未知；名额保留，不会自动重跑。",
                    "failed" => "任务或提交失败；请查看操作回执。不会自动重跑。",
                    "cancelled" => "任务已取消；以最终回执为准。",
                    "abandoned" => "任务已放弃，Worker 名额已释放；不会自动重跑。",
                    _ => "任务结果未识别；按未知处理，不会自动重跑。",
                });
            }
        });
    }
}

/// Display-only translation of worker stage codes. Unknown codes stay visible
/// verbatim so a future worker stage is never silently mislabeled.
fn stage_label(stage: &str) -> String {
    match stage {
        "step_started" => "开始开发步骤".into(),
        "step_saved" => "本步产物已保存".into(),
        "step_retry" => "本步失败，自动重试一次".into(),
        "starting" => "正在启动".into(),
        "binding_loaded" => "已读取任务绑定".into(),
        "endpoint_loaded" => "已加载模型端点配置".into(),
        "prompt_ready" => "已生成模型提示词".into(),
        "model_connecting" => "正在连接模型网关".into(),
        "model_request_sent" => "已发送模型请求，等待响应".into(),
        "model_http_connected" => "模型网关已响应，等待首字节".into(),
        "model_first_byte" => "已收到首字节，正在流式输出".into(),
        "model_done" => "模型输出已结束".into(),
        "artifact_writing" => "正在写入产物文件".into(),
        "artifact_written" => "产物已写入，正在生成报告".into(),
        "report_emitted" => "报告已生成，等待最终回执".into(),
        "cancel_requested" => "正在取消（已请求停止）".into(),
        "cancelled" => "已取消运行".into(),
        other => format!("执行中（{other}）"),
    }
}

/// Native save dialog shared by the text and diagnostics exports. Returns the
/// chosen path or None when the user cancels; the default name is adopted
/// verbatim when the user types none.
#[cfg(windows)]
fn save_file_dialog(default_name: &str, filter_text: &str, title_text: &str) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{GetSaveFileNameW, OPENFILENAMEW, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OFN_NOCHANGEDIR};
    let mut file = vec![0u16; 32768];
    for (slot, unit) in file.iter_mut().zip(default_name.encode_utf16()) { *slot = unit; }
    let filter: Vec<u16> = filter_text.encode_utf16().collect();
    let title: Vec<u16> = title_text.encode_utf16().collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // Buffers outlive the synchronous native call; the dialog runs on the UI
    // thread the same way the import picker does.
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 { return None; }
    let length = file.iter().position(|value| *value == 0)?;
    Some(std::ffi::OsString::from_wide(&file[..length]).into())
}
#[cfg(windows)]
fn save_text_dialog(default_name: &str) -> Option<std::path::PathBuf> {
    save_file_dialog(default_name, "纯文本 (*.txt)\0*.txt\0\0", "导出模型实际输出\0")
}
#[cfg(windows)]
fn save_json_dialog(default_name: &str) -> Option<std::path::PathBuf> {
    save_file_dialog(default_name, "诊断 JSON (*.json)\0*.json\0\0", "导出运行诊断\0")
}
#[cfg(not(windows))]
fn save_text_dialog(_: &str) -> Option<std::path::PathBuf> { None }
#[cfg(not(windows))]
fn save_json_dialog(_: &str) -> Option<std::path::PathBuf> { None }
