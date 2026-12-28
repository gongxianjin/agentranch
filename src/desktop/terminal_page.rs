//! 三支柱之终端页：本地 shell + 远程 Worker 真终端，多 tab。用户裁定
//! （2026-12-28 下午）：像 Windows Terminal——点「＋ 新建终端」直接开本地
//! ConPTY shell，零表单；「＋ 远程终端」零表单直连 Worker 的登录 shell
//! （claude/bobot 等工具本身在远程跑，tmux/断线重连机制保留）。
//! 上午的 remote-only 裁定仍约束项目/作业编排：任务执行在远程 Worker 上。
//!
//! 设计见 docs/superpowers/specs/2026-12-28-three-pillars-ia-design.md；
//! 远程底座复用分布式排队执行（RemoteSessions + 统一账本），不另起执行通道：
//! 远程 tab 的字节来自 `RemoteSessions::tail_since` 增量水位，键盘字节经
//! `send_input` 回写；超出 per-host 容量自动排队。
//! 两类 tab 渲染都用 egui_xterm（真终端模拟器，ANSI/颜色/光标/选区完整）。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use agentranch::core::remote_sessions::{RemoteSessions, SessionSpec, SessionView};
use agentranch::core::service::{AppSnapshot, UiCommand};
use eframe::egui::{self, RichText};
use egui_xterm::{ScaleMode, TerminalConfig, TerminalInput, TerminalIoError, TerminalRuntime};
use egui_xterm_pty::{PtyBackend, PtyConfig};

use super::connection_settings::ConfiguredWorker;
use super::sessions::known_hosts_for;
use super::theme;

/// 远程 tab 的可交互形态（由账本状态 + 实时视图 + tmux 能力投影）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabAffordance {
    /// 有实时视图且会话在跑：完整终端交互。
    Interactive,
    /// 已结束但有留存输出：只读查看。
    ReadOnly,
    /// 断线但可重连（worker 有 tmux）：重连续接管既有会话。
    Reconnect,
    /// 断线且无 tmux：只能查询远端，不能接管。
    QueryOnly,
    /// 排队/未知/无输出：占位说明。
    Placeholder,
}

/// 单调推进输出游标：乱序/陈旧水位不得回退。
pub fn advance_cursor(cursor: u64, watermark: u64) -> u64 {
    cursor.max(watermark)
}

/// 远程字节增量缓冲：把 `RemoteSessions::tail_since` 的结果转为投喂字节，
/// 同时把游标推进到返回水位（截断环绕后从保留起点作答，照常推进）。
#[derive(Default)]
pub struct SshRelayState {
    pub cursor: u64,
}

impl SshRelayState {
    pub fn take_chunk(&mut self, chunk: Option<(u64, Vec<u8>)>) -> Vec<u8> {
        match chunk {
            None => Vec::new(),
            Some((watermark, bytes)) => {
                self.cursor = advance_cursor(self.cursor, watermark);
                bytes
            }
        }
    }
}

/// UTF-8 增量缓冲：跨块截断的多字节字符留在缓冲，直到字节齐全；
/// 坏字节（`error_len` 有值）按 std 语义丢弃该字节序列。
/// 终端网格由 egui_xterm_core 的 VT 解析器直接消化原始字节，本缓冲仅供
/// 需要按字符串投喂的场景使用。
#[derive(Default)]
pub struct FeedBuffer {
    pending: Vec<u8>,
}

impl FeedBuffer {
    pub fn feed(&mut self, chunk: &[u8]) -> String {
        self.pending.extend_from_slice(chunk);
        match std::str::from_utf8(&self.pending) {
            Ok(text) => {
                let out = text.to_owned();
                self.pending.clear();
                out
            }
            Err(error) => {
                let valid = error.valid_up_to();
                let text = String::from_utf8_lossy(&self.pending[..valid]).into_owned();
                let consumed = valid + error.error_len().unwrap_or(0);
                self.pending.drain(..consumed);
                text
            }
        }
    }
}

/// 账本状态 + 实时视图 + tmux 能力 → tab 可交互形态。
/// 规则沿旧会话页口径并按 2026-12-28 修订：running/starting 有视图才可交互；
/// disconnected 看重连能力；终态一律只读（账本行本身就证明已结束，
/// 无实时视图时由操作条给 diff 摘要、下方给留存说明）；queued/unknown 一律
/// 占位（先查询/等待）。
pub fn remote_tab_status(
    session_status: &str,
    run_status: &str,
    has_view: bool,
    reattachable: bool,
) -> TabAffordance {
    let _ = (run_status, has_view);
    match session_status {
        "starting" | "running" if has_view => TabAffordance::Interactive,
        "exited" | "failed" | "stopped" | "abandoned" | "done" => TabAffordance::ReadOnly,
        "disconnected" if reattachable => TabAffordance::Reconnect,
        "disconnected" => TabAffordance::QueryOnly,
        _ => TabAffordance::Placeholder,
    }
}

/// SSH/tmux 字节桥：widget 侧经 `TerminalInput` 消费 inbox、把键盘字节
/// 写进 outbox；页面每帧从 `tail_since` 灌 inbox、把 outbox 经
/// `send_input` 回写远端。单线程 egui，`Rc<RefCell>` 足够。
#[derive(Default)]
struct RelayBridge {
    inbox: VecDeque<Vec<u8>>,
    outbox: VecDeque<Vec<u8>>,
    closed: bool,
}

struct SshRelayInput {
    bridge: Rc<RefCell<RelayBridge>>,
}

impl SshRelayInput {
    fn new(bridge: Rc<RefCell<RelayBridge>>) -> Self {
        Self { bridge }
    }
}

impl TerminalInput for SshRelayInput {
    fn poll_read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalIoError> {
        let mut bridge = self.bridge.borrow_mut();
        let mut filled = 0usize;
        while filled < buf.len() {
            let Some(chunk) = bridge.inbox.front_mut() else { break };
            if chunk.is_empty() {
                bridge.inbox.pop_front();
                continue;
            }
            let take = chunk.len().min(buf.len() - filled);
            buf[filled..filled + take].copy_from_slice(&chunk[..take]);
            chunk.drain(..take);
            filled += take;
        }
        if filled == 0 && bridge.closed && bridge.inbox.is_empty() {
            return Err(TerminalIoError::Closed);
        }
        Ok(filled)
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), TerminalIoError> {
        self.bridge.borrow_mut().outbox.push_back(bytes.to_vec());
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.bridge.borrow().closed
    }
}

/// 远程会话渲染配置：PTY 固定 140×40（沿 SessionSpec），锁定逻辑网格、
/// 字号自适应容器，避免 reflow 与 PTY 实际宽度的换行错位。
fn remote_config() -> TerminalConfig {
    TerminalConfig { scale_mode: ScaleMode::AutoScaleToFit { cols: 140, rows: 40 }, ..TerminalConfig::default() }
}

/// 本地 Windows 终端 tab（ConPTY 直驱）。
struct LocalTab {
    id: usize,
    title: String,
    runtime: TerminalRuntime<PtyBackend>,
}

/// 远程会话 tab（SSH/tmux 字节经 SshRelayInput 接入同一渲染器）。
struct RemoteTab {
    session_id: String,
    runtime: TerminalRuntime<SshRelayInput>,
    bridge: Rc<RefCell<RelayBridge>>,
    state: SshRelayState,
}

#[derive(Clone)]
enum Active {
    Local(usize),
    Remote(String),
}

/// 终端页本体：左 rail（本地 tab + 账本远程会话）+ 中央真终端。
pub struct TerminalPage {
    locals: Vec<LocalTab>,
    next_local_id: usize,
    remotes: Vec<RemoteTab>,
    active: Option<Active>,
    error: Option<String>,
}

impl Default for TerminalPage {
    fn default() -> Self {
        Self {
            locals: Vec::new(),
            next_local_id: 0,
            remotes: Vec::new(),
            active: None,
            error: None,
        }
    }
}

/// 远程 tab 操作条所需的账本行标量（避免直接依赖账本行类型名）。
struct RemoteBarInfo<'a> {
    session_id: &'a str,
    run_id: &'a str,
    host: &'a str,
    username: &'a str,
    mode: &'a str,
    diff_sha256: Option<&'a str>,
    session_status: &'a str,
}

/// 零表单远程会话的 SessionSpec：打开该 Worker 的登录 shell
/// （`bash -l`，claude 等工具在登录 PATH 里），interactive 模式 140×40，
/// label 可读（远程 {host}）。密码为空时失败并把原因写给操作者。
pub fn remote_shell_spec(worker: &ConfiguredWorker, known_hosts: String) -> Result<SessionSpec, String> {
    if worker.password.is_empty() {
        return Err("Worker 密码为空；请先在连接设置里重新填写并保存。".into());
    }
    Ok(SessionSpec {
        label: format!("远程 {}", worker.host.trim()),
        host: worker.host.trim().into(),
        port: 22,
        username: worker.username.trim().into(),
        password: worker.password.clone(),
        known_hosts,
        command: "bash -l".into(),
        cols: 140,
        rows: 40,
        mode: "interactive".into(),
    })
}

impl TerminalPage {
    pub fn new() -> Self {
        Self::default()
    }

    /// 待办页/项目页跳转：定位到指定会话（运行时按帧懒创建）。
    pub fn focus_session(&mut self, session_id: &str) {
        self.active = Some(Active::Remote(session_id.to_owned()));
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        sessions: &RemoteSessions,
        snapshot: &AppSnapshot,
        workers: &[ConfiguredWorker],
        state_dir: &str,
        commands: &mut Vec<(String, UiCommand)>,
    ) -> bool {
        sessions.pump();
        let views = sessions.views();
        self.pump_remote(sessions, &views);
        let active_workers: Vec<&ConfiguredWorker> =
            workers.iter().filter(|worker| !worker.host.trim().is_empty()).collect();
        let ctx = ui.ctx().clone();

        egui::Panel::left("terminal-tabs").resizable(true).default_size(280.).min_size(220.).show(ui, |ui| {
            ui.label(RichText::new("终端").size(16.).strong());
            ui.small("本地 shell 与远程 Worker 终端共用同一渲染器。");
            // 页级错误（新建/重连/查询失败的原因）放在 rail 顶部：无论当前
            // 激活哪个 tab、中央给什么空态，操作者都能看到失败原因。
            if let Some(error) = &self.error { ui.label(RichText::new(error).color(theme::WARN)); }
            ui.add_space(4.);
            if ui.button("＋ 新建终端").clicked() {
                if let Err(error) = Self::spawn_local(&mut self.locals, &mut self.next_local_id, &ctx) {
                    self.error = Some(error);
                } else {
                    self.active = Some(Active::Local(self.next_local_id - 1));
                }
            }
            // 本地 tab 行：标题 + ✕ 关闭（丢弃 runtime 即关闭 ConPTY）。
            let mut open_local: Option<usize> = None;
            let mut close_local: Option<usize> = None;
            for local in &self.locals {
                let selected = matches!(&self.active, Some(Active::Local(id)) if *id == local.id);
                ui.horizontal(|ui| {
                    if ui.selectable_label(selected, format!("⌘ {}", local.title)).clicked() {
                        open_local = Some(local.id);
                    }
                    if ui.small_button("✕").clicked() {
                        close_local = Some(local.id);
                    }
                });
            }
            if let Some(id) = open_local {
                self.active = Some(Active::Local(id));
            }
            if let Some(id) = close_local {
                self.locals.retain(|local| local.id != id);
                if matches!(&self.active, Some(Active::Local(active)) if *active == id) {
                    self.active = self.locals.first().map(|local| Active::Local(local.id));
                }
            }
            ui.separator();
            // 零表单远程终端：直连第一个已配置 Worker 的登录 shell。
            if ui.button("＋ 远程终端").clicked() {
                match self.start_remote_shell(sessions, snapshot, state_dir, &active_workers) {
                    Ok(session_id) => {
                        self.error = None;
                        self.focus_session(&session_id);
                    }
                    Err(error) => self.error = Some(error),
                }
            }
            ui.small("在 Worker 上打开 bash（claude 等工具在远程执行）；超出容量自动排队。");
            ui.add_space(2.);
            ui.label(RichText::new("远程会话").strong());
            // 账本行是唯一来源；尚未入账的实时会话临时并入（沿旧页口径）。
            let mut open_remote: Option<String> = None;
            for row in snapshot.remote_sessions.iter() {
                let has_view = views.iter().any(|view| view.id == row.session_id);
                let affordance = remote_tab_status(&row.session_status, &row.run_status, has_view, true);
                let selected = matches!(&self.active, Some(Active::Remote(id)) if *id == row.session_id);
                let title = if row.label.trim().is_empty() {
                    format!("会话 {}", row.run_id.chars().take(8).collect::<String>())
                } else {
                    row.label.clone()
                };
                let chip = status_chip(&row.session_status, affordance);
                if ui.selectable_label(selected, format!("{chip} {title}")).clicked() {
                    open_remote = Some(row.session_id.clone());
                }
            }
            for view in views.iter().filter(|view| !snapshot.remote_sessions.iter().any(|row| row.session_id == view.id)) {
                let selected = matches!(&self.active, Some(Active::Remote(id)) if *id == view.id);
                let chip = status_chip(&view.status, TabAffordance::Interactive);
                if ui.selectable_label(selected, format!("{chip} {}", view_label(view))).clicked() {
                    open_remote = Some(view.id.clone());
                }
            }
            if let Some(id) = open_remote {
                self.focus_session(&id);
            }
        });

        egui::CentralPanel::default().show(ui, |ui| {
            self.central(ui, sessions, snapshot, &active_workers, commands);
        });
        false
    }

    /// 每帧远程维护：懒创建有实时视图却还没有运行时的 tab（重启恢复、
    /// 从项目页发起的会话），灌账本增量，回写键盘字节，落终态标记。
    fn pump_remote(&mut self, sessions: &RemoteSessions, views: &[SessionView]) {
        for view in views {
            let exists = self.remotes.iter().any(|tab| tab.session_id == view.id);
            if !exists {
                let bridge = Rc::new(RefCell::new(RelayBridge::default()));
                let runtime = TerminalRuntime::with_config(SshRelayInput::new(bridge.clone()), remote_config());
                self.remotes.push(RemoteTab {
                    session_id: view.id.clone(),
                    runtime,
                    bridge,
                    state: SshRelayState::default(),
                });
            }
        }
        let terminal = |status: &str| matches!(status, "exited" | "failed" | "stopped" | "abandoned" | "done");
        for view in views {
            if terminal(&view.status) {
                if let Some(tab) = self.remotes.iter().find(|tab| tab.session_id == view.id) {
                    tab.bridge.borrow_mut().closed = true;
                }
            }
        }
        for tab in &mut self.remotes {
            if let Some(chunk) = sessions.tail_since(&tab.session_id, tab.state.cursor) {
                let bytes = tab.state.take_chunk(Some(chunk));
                if !bytes.is_empty() {
                    tab.bridge.borrow_mut().inbox.push_back(bytes);
                }
            }
            loop {
                let next = tab.bridge.borrow_mut().outbox.pop_front();
                let Some(bytes) = next else { break };
                if let Err(error) = sessions.send_input(&tab.session_id, &bytes) {
                    self.error = Some(format!("{error}"));
                    break;
                }
            }
        }
    }

    /// 开一个本地终端 tab（ConPTY；数据到达时请求重绘）。
    fn spawn_local(
        locals: &mut Vec<LocalTab>,
        next_id: &mut usize,
        ctx: &eframe::egui::Context,
    ) -> Result<(), String> {
        let id = *next_id;
        let config = PtyConfig {
            shell: Some(egui_xterm_pty::shell::default_shell()),
            ..PtyConfig::default()
        };
        let mut backend = PtyBackend::spawn(config).map_err(|error| format!("本地终端启动失败：{error}"))?;
        let repaint_ctx = ctx.clone();
        backend.set_repaint_callback(Some(Box::new(move || repaint_ctx.request_repaint())));
        let runtime = TerminalRuntime::with_config(backend, TerminalConfig::default());
        *next_id += 1;
        locals.push(LocalTab { id, title: format!("本地 {}", id + 1), runtime });
        Ok(())
    }

    /// 零表单远程终端：直连第一个已配置 Worker 的登录 shell。
    /// 密码为空/无 Worker 时可见地停在本地（错误写 self.error）。
    fn start_remote_shell(
        &mut self,
        sessions: &RemoteSessions,
        snapshot: &AppSnapshot,
        state_dir: &str,
        active_workers: &[&ConfiguredWorker],
    ) -> Result<String, String> {
        let worker = active_workers.first().copied().ok_or_else(|| "先在连接设置里配置 Worker。".to_owned())?;
        let spec = remote_shell_spec(worker, known_hosts_for(snapshot, state_dir))?;
        let session_id = sessions.start(spec).map_err(|error| format!("{error:#}"))?;
        let bridge = Rc::new(RefCell::new(RelayBridge::default()));
        let runtime = TerminalRuntime::with_config(SshRelayInput::new(bridge.clone()), remote_config());
        self.remotes.push(RemoteTab {
            session_id: session_id.clone(),
            runtime,
            bridge,
            state: SshRelayState::default(),
        });
        Ok(session_id)
    }

    /// 中央区：活动 tab 的真终端 + 状态操作条。
    fn central(
        &mut self,
        ui: &mut egui::Ui,
        sessions: &RemoteSessions,
        snapshot: &AppSnapshot,
        active_workers: &[&ConfiguredWorker],
        commands: &mut Vec<(String, UiCommand)>,
    ) {
        let Some(active) = self.active.clone() else {
            ui.label(RichText::new("点左侧“＋ 新建终端”打开本地 shell；或“＋ 远程终端”连到 Worker。").color(theme::MUTED));
            return;
        };
        match active {
            Active::Local(id) => {
                let Some(index) = self.locals.iter().position(|local| local.id == id) else {
                    ui.label(RichText::new("该终端已关闭。").color(theme::MUTED));
                    return;
                };
                self.locals[index].runtime.show(ui);
            }
            Active::Remote(session_id) => {
                let row = snapshot.remote_sessions.iter().find(|row| row.session_id == session_id);
                if let Some(row) = row {
                    let has_runtime = self.remotes.iter().any(|tab| tab.session_id == session_id);
                    let affordance = remote_tab_status(&row.session_status, &row.run_status, has_runtime, true);
                    let info = RemoteBarInfo {
                        session_id: &row.session_id,
                        run_id: &row.run_id,
                        host: &row.host,
                        username: &row.username,
                        mode: &row.mode,
                        diff_sha256: row.diff_sha256.as_deref(),
                        session_status: &row.session_status,
                    };
                    self.remote_status_bar(ui, sessions, &info, affordance, active_workers, commands);
                }
                let Some(index) = self.remotes.iter().position(|tab| tab.session_id == session_id) else {
                    ui.label(RichText::new(remote_placeholder_text(row.map(|r| r.session_status.as_str()))).color(theme::MUTED));
                    return;
                };
                ui.add_space(2.);
                self.remotes[index].runtime.show(ui);
            }
        }
    }

    /// 远程 tab 顶部操作条：按可交互形态给出 查询/重连/中断/停止。
    fn remote_status_bar(
        &mut self,
        ui: &mut egui::Ui,
        sessions: &RemoteSessions,
        info: &RemoteBarInfo<'_>,
        affordance: TabAffordance,
        active_workers: &[&ConfiguredWorker],
        commands: &mut Vec<(String, UiCommand)>,
    ) {
        ui.horizontal(|ui| {
            match affordance {
                TabAffordance::Interactive => {
                    if ui.button("中断 ^C").clicked() {
                        let _ = sessions.interrupt(info.session_id);
                    }
                    if ui.button("停止会话").clicked() {
                        let _ = sessions.stop(info.session_id);
                    }
                }
                TabAffordance::Reconnect => {
                    ui.label("会话已断开：重连会接管现有 tmux 会话，不重新执行命令。");
                    if ui.button("重连").clicked() {
                        if self.refill_password(sessions, active_workers, info.host, info.username, info.session_id) {
                            commands.push((format!("remote-reconnect:{}", info.run_id), UiCommand::RemoteSessionReconnect { run_id: info.run_id.to_owned() }));
                        }
                    }
                }
                TabAffordance::QueryOnly => {
                    ui.label("会话已断开且该 Worker 无 tmux 能力：只能查询远端状态。");
                    if ui.button("查询远端").clicked() {
                        if self.refill_password(sessions, active_workers, info.host, info.username, info.session_id) {
                            commands.push((format!("remote-query:{}", info.run_id), UiCommand::RemoteSessionQuery { run_id: info.run_id.to_owned() }));
                        }
                    }
                }
                TabAffordance::Placeholder if info.session_status == "unknown" => {
                    ui.label(RichText::new("未知/需恢复：先“查询远端”确认真实状态，再决定重连或放弃。").color(theme::WARN));
                    if ui.button("查询远端").clicked() {
                        if self.refill_password(sessions, active_workers, info.host, info.username, info.session_id) {
                            commands.push((format!("remote-query:{}", info.run_id), UiCommand::RemoteSessionQuery { run_id: info.run_id.to_owned() }));
                        }
                    }
                }
                TabAffordance::Placeholder => {
                    ui.label("排队/等待接管中：本机尚未有实时输出。");
                }
                TabAffordance::ReadOnly => {
                    if info.mode == "simple_task" {
                        if let Some(hash) = info.diff_sha256 {
                            ui.label(format!("diff 摘要 sha256:{}…", hash.chars().take(12).collect::<String>()));
                        }
                    }
                    ui.label("会话已结束：以下是留存输出（只读）。");
                }
            }
        });
        ui.separator();
    }

    /// 恢复会话密码（账本只存 digest；明文从连接设置按 host+username 匹配）。
    /// 匹配不到（无该 Worker 或密码为空）时置 `self.error` 告知操作者——
    /// 无密码的查询/重连必须可见地停在本地，不得静默无效（沿旧会话页口径）。
    fn refill_password(
        &mut self,
        sessions: &RemoteSessions,
        active_workers: &[&ConfiguredWorker],
        host: &str,
        username: &str,
        session_id: &str,
    ) -> bool {
        let worker = active_workers.iter().copied()
            .find(|worker| worker.host.trim() == host.trim() && worker.username.trim() == username.trim());
        match worker {
            Some(worker) if !worker.password.is_empty() => {
                matches!(sessions.set_password(session_id, worker.password.trim()), Ok(()))
            }
            _ => {
                self.error = Some("连接设置里没有该 Worker 的密码；请先在连接设置填写并保存，再查询/重连。".into());
                false
            }
        }
    }
}

fn status_chip(session_status: &str, affordance: TabAffordance) -> String {
    let mark = match affordance {
        TabAffordance::Interactive => "●",
        TabAffordance::ReadOnly => "■",
        TabAffordance::Reconnect => "▲",
        TabAffordance::QueryOnly => "△",
        TabAffordance::Placeholder => "○",
    };
    format!("{mark}{session_status}")
}

fn view_label(view: &SessionView) -> String {
    if view.label.trim().is_empty() {
        format!("会话 {}", view.id.chars().take(8).collect::<String>())
    } else {
        view.label.clone()
    }
}

fn remote_placeholder_text(session_status: Option<&str>) -> String {
    match session_status {
        None => "该会话还没有实时输出：正在排队或等待接管。".to_owned(),
        Some("queued") => "已进入该 Worker 的排队队列：容量空出后自动启动。".to_owned(),
        Some(_) => "该会话本机暂无实时输出：等待自动恢复，或用上方操作条查询远端。".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{advance_cursor, remote_tab_status, FeedBuffer, SshRelayState, TabAffordance};

    #[test]
    fn feed_splits_utf8_across_chunks() {
        let mut feed = FeedBuffer::default();
        let all = "你好".as_bytes();
        let first = feed.feed(&all[..2]);
        let second = feed.feed(&all[2..]);
        assert_eq!(first, "");
        assert_eq!(second, "你好");
    }

    #[test]
    fn feed_passes_ascii_through() {
        let mut feed = FeedBuffer::default();
        assert_eq!(feed.feed(b"hello"), "hello");
        assert_eq!(feed.feed(b" world"), " world");
    }

    #[test]
    fn tab_status_running_with_view_is_interactive() {
        assert_eq!(remote_tab_status("running", "running", true, true), TabAffordance::Interactive);
        assert_eq!(remote_tab_status("starting", "starting", true, true), TabAffordance::Interactive);
    }

    #[test]
    fn tab_status_exited_with_view_is_read_only() {
        assert_eq!(remote_tab_status("exited", "done", true, true), TabAffordance::ReadOnly);
        assert_eq!(remote_tab_status("failed", "failed", true, true), TabAffordance::ReadOnly);
    }

    /// 账本说会话已终态，即使本机没有实时视图（如 manager 重启后的账本行），
    /// 也不能显示成“排队/等待接管”——必须按只读结束态呈现（含 diff 摘要）。
    #[test]
    fn tab_status_terminal_without_view_is_still_read_only() {
        assert_eq!(remote_tab_status("exited", "done", false, true), TabAffordance::ReadOnly);
        assert_eq!(remote_tab_status("stopped", "stopped", false, true), TabAffordance::ReadOnly);
        assert_eq!(remote_tab_status("abandoned", "abandoned", false, false), TabAffordance::ReadOnly);
    }

    #[test]
    fn tab_status_disconnected_reattachable_offers_reconnect() {
        assert_eq!(remote_tab_status("disconnected", "disconnected", false, true), TabAffordance::Reconnect);
    }

    #[test]
    fn tab_status_no_tmux_capability_is_query_only() {
        assert_eq!(remote_tab_status("disconnected", "disconnected", false, false), TabAffordance::QueryOnly);
    }

    #[test]
    fn tab_status_queued_or_unknown_without_view_is_placeholder() {
        assert_eq!(remote_tab_status("queued", "queued", false, true), TabAffordance::Placeholder);
        assert_eq!(remote_tab_status("unknown", "unknown", false, true), TabAffordance::Placeholder);
    }

    #[test]
    fn take_chunk_advances_cursor_to_watermark() {
        let mut state = SshRelayState::default();
        assert_eq!(state.take_chunk(Some((7, b"abc".to_vec()))), b"abc");
        assert_eq!(state.cursor, 7);
    }

    #[test]
    fn take_chunk_cursor_never_regresses() {
        let mut state = SshRelayState { cursor: 100 };
        state.take_chunk(Some((50, Vec::new())));
        assert_eq!(state.cursor, 100);
        assert_eq!(state.take_chunk(None), Vec::<u8>::new());
        assert_eq!(state.cursor, 100);
    }

    #[test]
    fn truncated_region_resumes_from_retained_start() {
        let mut state = SshRelayState { cursor: 10 };
        assert_eq!(state.take_chunk(Some((20, b"tail".to_vec()))), b"tail");
        assert_eq!(state.cursor, 20);
    }

    #[test]
    fn advance_cursor_is_monotonic() {
        assert_eq!(advance_cursor(100, 50), 100);
        assert_eq!(advance_cursor(100, 150), 150);
        assert_eq!(advance_cursor(0, 0), 0);
    }
}
