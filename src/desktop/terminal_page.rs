//! 三支柱之终端页：本地 shell + 远程 Worker 真终端，多 tab。用户裁定
//! （2026-12-29 第二轮，按用户截图）：左栏是 Termius 式竖排会话条——顶部
//! 「＋」直接开本地 ConPTY shell、「☁」零表单直连 Worker 的登录 shell（纯
//! 图标、说明悬停即显）；下方每行 = 状态色点 + 完整 IP/名称，选中行高亮，
//! 行右端 ✕ 关会话（claude/bobot 等工具本身在远程跑，tmux/断线重连机制
//! 保留）。
//! 用户裁定（2026-12-28 傍晚，Termius 化）：rail 的「远程会话」flat 列表
//! 升级为「主机」分组列表——每台已配置 Worker 一行（状态点 + 一键连接），
//! 会话归属各自主机名下；无凭据的会话主机只读列出（不做任意主机录入）。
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

use agentranch::core::remote_ledger::RemoteSessionView;
use agentranch::core::remote_sessions::{RemoteSessions, SessionSpec, SessionView};
use agentranch::core::service::{AppSnapshot, GatewayView, UiCommand};
use eframe::egui::{self, AtomExt, RichText};
use egui_xterm::{ScaleMode, TerminalConfig, TerminalInput, TerminalIoError, TerminalRuntime};
use egui_xterm_pty::{PtyBackend, PtyConfig};

use super::connection_settings::ConfiguredWorker;
use super::sessions::known_hosts_for;
use super::theme;

/// 主机行的在线状态（Termius 化：状态点 + 主机名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    /// 网关 preflight 通过且凭据在、名额空闲：●绿。
    Ready,
    /// 同上但名额被占用：●琥珀。
    Busy,
    /// 没有网关视图 / preflight 未过 / 凭据缺失：○灰。
    NeedsConfig,
}

/// 一条会话行的渲染素材（账本行与未入账实时视图统一投影）。
#[derive(Debug, Clone)]
pub struct SessionRow {
    pub session_id: String,
    /// 渲染就绪的行文本：`{状态符}{session_status} {标题}`（与旧 flat 列表同款）。
    pub label: String,
    /// 图标化 rail 的会话图标颜色口径（Interactive 绿 / Reconnect 琥珀 / 其余灰）。
    pub affordance: TabAffordance,
}

/// 一台主机的 rail 行：Worker 条目（可一键连接）或派生主机（只读）。
#[derive(Debug)]
pub struct HostRow<'a> {
    pub host: String,
    /// Some = 已配置 Worker（点击即连）；None = 仅从会话派生（无凭据，不可连）。
    pub worker: Option<&'a ConfiguredWorker>,
    pub status: HostStatus,
    /// 该主机名下的会话（账本行在前，未入账实时视图随后，顺序保持）。
    pub sessions: Vec<SessionRow>,
}

/// 状态点口径：网关 preflight 通过且凭据在 → 在线（占用与否分 Ready/Busy），
/// 缺任何一项 → 待配置。
pub fn host_status(host: &str, gateways: &[GatewayView]) -> HostStatus {
    match gateways.iter().find(|gateway| gateway.host.trim() == host.trim()) {
        Some(gateway) if gateway.preflight_passed && gateway.credentials_available => {
            if gateway.used_slots > 0 { HostStatus::Busy } else { HostStatus::Ready }
        }
        _ => HostStatus::NeedsConfig,
    }
}

/// 账本行的 rail 标题：label 为空时回退 `会话 {run_id 前 8 位}`。
fn ledger_title(label: &str, run_id: &str) -> String {
    if label.trim().is_empty() {
        format!("会话 {}", run_id.chars().take(8).collect::<String>())
    } else {
        label.to_owned()
    }
}

/// Termius 化（2026-12-28，用户裁定「Worker 即主机」）：每台已配置 Worker
/// 一行主机（配置顺序），会话按 host 归到各自主机名下；没有 Worker 凭据的
/// 会话主机也派生出来（只读展示，不能连接）。
pub fn host_rows<'a>(
    workers: &[&'a ConfiguredWorker],
    gateways: &[GatewayView],
    ledger: &[RemoteSessionView],
    views: &[SessionView],
) -> Vec<HostRow<'a>> {
    let mut sessions_by_host: Vec<(String, Vec<SessionRow>)> = Vec::new();
    let mut push_session = |host: &str, row: SessionRow| {
        let key = host.trim();
        if let Some(entry) = sessions_by_host.iter_mut().find(|(known, _)| known == key) {
            entry.1.push(row);
        } else {
            sessions_by_host.push((key.to_owned(), vec![row]));
        }
    };
    for row in ledger {
        let has_view = views.iter().any(|view| view.id == row.session_id);
        let affordance = remote_tab_status(&row.session_status, &row.run_status, has_view, !row.non_reattachable);
        let label = format!("{} {}", status_chip(&row.session_status, affordance), ledger_title(&row.label, &row.run_id));
        push_session(&row.host, SessionRow { session_id: row.session_id.clone(), label, affordance });
    }
    for view in views.iter().filter(|view| !ledger.iter().any(|row| row.session_id == view.id)) {
        let label = format!("{} {}", status_chip(&view.status, TabAffordance::Interactive), view_label(view));
        push_session(&view.host, SessionRow { session_id: view.id.clone(), label, affordance: TabAffordance::Interactive });
    }
    let mut rows: Vec<HostRow<'a>> = workers.iter().filter(|worker| !worker.host.trim().is_empty()).map(|worker| {
        let key = worker.host.trim();
        let sessions = sessions_by_host.iter().find(|(host, _)| host == key).map(|(_, sessions)| sessions.clone()).unwrap_or_default();
        HostRow { host: key.to_owned(), worker: Some(worker), status: host_status(key, gateways), sessions }
    }).collect();
    for (host, sessions) in sessions_by_host {
        if rows.iter().any(|row| row.host == host) { continue; }
        rows.push(HostRow { host, worker: None, status: HostStatus::NeedsConfig, sessions });
    }
    rows
}

/// 会话行色点的颜色口径：Interactive 绿 / Reconnect 琥珀 / 其余灰。
fn affordance_color(affordance: TabAffordance) -> egui::Color32 {
    match affordance {
        TabAffordance::Interactive => theme::OK_GREEN,
        TabAffordance::Reconnect => theme::WARN,
        _ => theme::MUTED,
    }
}

/// rail 行（2026-12-29 第二轮按用户截图，Termius 竖排会话条；第三轮行宽
/// 跟随可拖拽栏宽）：一行 = 色点 + 完整 IP/名称（文本左对齐、整行宽度），
/// 栏收窄时文本截断加省略号（不换行——`atom_max_width` 有限宽走 epaint 的
/// Truncate 模式），加宽则多显示；选中行高亮；closable 行右端常驻 ✕（淡化、
/// 悬停变亮）。✕ 必须是行内的独立命中区——盖在整行上会抢走 hover（提示
/// 不显示）和行点击（激活被劫持成关闭）。✕ 本身不能用 Button：0.37 的
/// Button 有「内容+button_padding(8×2)」的硬下限（小矩形意图实测被放大
/// 居中，盖过别的字形）；用 Ui::interact 精确注册矩形（无最小尺寸放大），
/// 字形用 painter 画；后注册的命中区在重叠处赢过整行。
fn rail_row(
    ui: &mut egui::Ui,
    selected: bool,
    text: egui::RichText,
    tooltip: String,
    closable: bool,
) -> (egui::Response, Option<egui::Response>) {
    let width = ui.available_width();
    // 文本上限 = 行宽 − 按钮左右 padding(16) − ✕ 区(20) − 余量(4)，
    // 保证截断态的省略号也不压住行右端的 ✕。
    let row = ui
        .add_sized(
            [width, 24.],
            egui::Button::selectable(
                selected,
                text.atom_max_width(width - 40.).atom_align(egui::Align2::LEFT_CENTER),
            ),
        )
        .on_hover_text(tooltip);
    let close = if closable {
        let rect = egui::Rect::from_min_size(
            egui::pos2(row.rect.right() - 20., row.rect.top() + 3.),
            egui::vec2(17., 18.),
        );
        let close = ui.interact(rect, ui.id().with(("row-close", row.id)), egui::Sense::click());
        let color = if close.hovered() { theme::TEXT } else { theme::MUTED };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "✕",
            egui::FontId::proportional(9.),
            color,
        );
        close.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "关闭该会话"));
        Some(close.on_hover_text("关闭该会话"))
    } else {
        None
    };
    (row, close)
}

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
    /// 下一次渲染时请求键盘焦点（新开/被切换到时置位；用户实测反馈：
    /// 切 tab 不聚焦时键入静默无效，必须像 Windows Terminal 一样跟手）。
    needs_focus: bool,
}

/// 远程会话 tab（SSH/tmux 字节经 SshRelayInput 接入同一渲染器）。
struct RemoteTab {
    session_id: String,
    runtime: TerminalRuntime<SshRelayInput>,
    bridge: Rc<RefCell<RelayBridge>>,
    state: SshRelayState,
    /// 同 LocalTab.needs_focus。
    needs_focus: bool,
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
    /// 本轮运行里被 ✕ 掉的会话 id：rail 不再渲染（账本记录不动，重启后回归）。
    dismissed: std::collections::BTreeSet<String>,
    /// 沉浸模式中央区渲染的「显示界面」点击（Workbench 每帧取走）。
    restore_chrome: bool,
}

impl Default for TerminalPage {
    fn default() -> Self {
        Self {
            locals: Vec::new(),
            next_local_id: 0,
            remotes: Vec::new(),
            active: None,
            error: None,
            dismissed: Default::default(),
            restore_chrome: false,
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
        return Err(format!("Worker {} 密码为空；请在“设置”里重新填写并保存。", worker.host.trim()));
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
        if let Some(tab) = self.remotes.iter_mut().find(|tab| tab.session_id == session_id) {
            tab.needs_focus = true;
        }
    }

    /// 沉浸模式的恢复请求（中央区「显示界面」按钮），每帧最多消费一次。
    pub fn take_restore_request(&mut self) -> bool {
        std::mem::take(&mut self.restore_chrome)
    }

    /// ✕ 关闭一个远程会话条目（rail 不再显示；本轮运行内不回归）。账本记录
    /// 不动——重启后历史会话原样回来，与「未完成提交禁删」的项目侧硬边界
    /// 一致。仍在跑/排队的会话先 stop（helper 收停机旗标；已退出的会话
    /// stop 返回 Err，忽略即可）。若关的是当前激活 tab，切回第一个本地
    /// tab（没有则空屏）。
    pub fn dismiss_session(&mut self, sessions: &RemoteSessions, session_id: &str) {
        self.dismissed.insert(session_id.to_owned());
        let _ = sessions.stop(session_id);
        if matches!(&self.active, Some(Active::Remote(active)) if active == session_id) {
            self.active = self.locals.first().map(|local| Active::Local(local.id));
        }
        self.remotes.retain(|tab| tab.session_id != session_id);
    }

    /// 集成测试 seam：读各远程 tab 终端的屏幕文本。egui_xterm 把字形画进
    /// `Shape::Mesh`（字体图集四边形），截图式 `rendered_text()` 收集不到
    /// 终端内容，必须从 VT 解析器的活动快照取行文本。
    #[cfg(test)]
    pub fn remote_screen_texts_for_test(&mut self) -> Vec<String> {
        self.remotes.iter_mut().map(|tab| {
            let snapshot = tab.runtime.terminal_mut().active_snapshot();
            let mut lines = Vec::new();
            for row in 0..snapshot.rows {
                if let Some(line) = snapshot.line_text(row) {
                    lines.push(line);
                }
            }
            lines.join("\n")
        }).collect()
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        sessions: &RemoteSessions,
        snapshot: &AppSnapshot,
        workers: &[ConfiguredWorker],
        state_dir: &str,
        commands: &mut Vec<(String, UiCommand)>,
        chrome_hidden: bool,
    ) -> bool {
        sessions.pump();
        // ✕ 掉的会话从 rail 消失：账本行与实时视图都过滤（中央渲染仍读原
        // snapshot，但 dismiss 时已把 active 切走）。
        let all_views = sessions.views();
        let views: Vec<_> = all_views.iter().filter(|view| !self.dismissed.contains(&view.id)).cloned().collect();
        let ledger: Vec<_> = snapshot.remote_sessions.iter().filter(|row| !self.dismissed.contains(&row.session_id)).cloned().collect();
        self.pump_remote(sessions, &views);
        let active_workers: Vec<&ConfiguredWorker> =
            workers.iter().filter(|worker| !worker.host.trim().is_empty()).collect();
        let ctx = ui.ctx().clone();

        // 沉浸模式：rail 整个不渲染；pump/轮询照常，只少画一块面板。
        if !chrome_hidden {
        // 竖排左栏（2026-12-29 第二轮按用户截图，Termius 会话条）：每行 =
        // 状态色点 + 完整 IP/名称（文本左对齐、整行宽），选中行高亮，行右端
        // ✕ 关会话；顶部动作（＋/☁）保持纯图标、说明悬停即显。
        // 页级错误改到中央横幅：错误必须可见，不能藏进悬停提示。
        // 第三轮（2026-12-29 用户反馈）：右缘分隔条可拖拽调宽（140–480），
        // 默认 220；行文本随栏宽截断/舒展（见 rail_row）。
        egui::Panel::left("terminal-tabs").resizable(true).default_size(220.).min_size(140.).max_size(480.).show(ui, |ui| {
            ui.add_space(2.);
            let (new_local, new_remote) = ui.horizontal(|ui| {
                let new_local = ui.add_sized([30., 26.], egui::Button::new(RichText::new("＋").size(15.)))
                    .on_hover_text("新建本地终端（打开本地 shell）");
                let new_remote = ui.add_sized([30., 26.], egui::Button::new(RichText::new("☁").size(15.)))
                    .on_hover_text("新建远程终端：连接第一个可用 Worker");
                (new_local, new_remote)
            }).inner;
            ui.add_space(2.);
            ui.separator();
            ui.add_space(2.);
            // 行文本去重：同主机多会话从第二个起追加 ·2 ·3 序号，保证点击
            // 目标唯一；身份细节在悬停提示里。
            let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            let mut row_label = |base: String| -> String {
                let n = seen.entry(base.clone()).or_insert(0);
                *n += 1;
                if *n == 1 { base } else { format!("{base} ·{n}") }
            };
            let mut open_local: Option<usize> = None;
            let mut close_local: Option<usize> = None;
            for local in &self.locals {
                let selected = matches!(&self.active, Some(Active::Local(id)) if *id == local.id);
                let label = row_label(format!(">_ {}", local.title));
                let color = if selected { theme::TEXT } else { theme::MUTED };
                let (hit, close) = rail_row(
                    ui,
                    selected,
                    RichText::new(label).size(13.).color(color),
                    format!("本地 shell · {}", local.title),
                    true,
                );
                if hit.clicked() { open_local = Some(local.id); }
                if close.is_some_and(|close| close.clicked()) { close_local = Some(local.id); }
            }
            let mut open_remote: Option<String> = None;
            let mut dismiss_remote: Option<String> = None;
            let rows = host_rows(&active_workers, &snapshot.gateways, &ledger, &views);
            for row in &rows {
                for session in &row.sessions {
                    let selected = matches!(&self.active, Some(Active::Remote(id)) if *id == session.session_id);
                    let label = row_label(row.host.clone());
                    let (hit, close) = rail_row(
                        ui,
                        selected,
                        RichText::new(format!("● {label}")).size(13.).color(affordance_color(session.affordance)),
                        format!("{} · {}", row.host, session.label),
                        true,
                    );
                    if hit.clicked() { open_remote = Some(session.session_id.clone()); }
                    if close.is_some_and(|close| close.clicked()) { dismiss_remote = Some(session.session_id.clone()); }
                }
                if row.sessions.is_empty() {
                    // 没有会话的主机：占位行，点击零表单直连该台；状态说明在
                    // 悬停提示里（Termius「Worker 即主机」口径不变）。
                    let status_text = match row.status {
                        HostStatus::Ready => "● 就绪，点击连接",
                        HostStatus::Busy => "● 占用中，点击连接",
                        HostStatus::NeedsConfig => "○ 待配置，填好凭据后点击连接",
                    };
                    let color = match row.status {
                        HostStatus::Ready => theme::OK_GREEN,
                        HostStatus::Busy => theme::WARN,
                        HostStatus::NeedsConfig => theme::MUTED,
                    };
                    let glyph = if matches!(row.status, HostStatus::NeedsConfig) { "○" } else { "●" };
                    let label = row_label(row.host.clone());
                    let (hit, _) = rail_row(
                        ui,
                        false,
                        RichText::new(format!("{glyph} {label}")).size(13.).color(color),
                        format!("{} · {}", row.host, status_text),
                        false,
                    );
                    if hit.clicked() {
                        if let Some(worker) = row.worker {
                            match self.start_remote_shell_for(sessions, snapshot, state_dir, worker) {
                                Ok(session_id) => { self.error = None; open_remote = Some(session_id); }
                                Err(error) => self.error = Some(error),
                            }
                        }
                    }
                }
            }
            if let Some(id) = open_local {
                self.active = Some(Active::Local(id));
                if let Some(local) = self.locals.iter_mut().find(|local| local.id == id) {
                    local.needs_focus = true;
                }
            }
            if let Some(id) = close_local {
                self.locals.retain(|local| local.id != id);
                if matches!(&self.active, Some(Active::Local(active)) if *active == id) {
                    self.active = self.locals.first().map(|local| Active::Local(local.id));
                }
            }
            if let Some(id) = open_remote {
                self.focus_session(&id);
            }
            if let Some(id) = dismiss_remote {
                self.dismiss_session(sessions, &id);
            }
            if new_local.clicked() {
                if let Err(error) = Self::spawn_local(&mut self.locals, &mut self.next_local_id, &ctx) {
                    self.error = Some(error);
                } else {
                    self.active = Some(Active::Local(self.next_local_id - 1));
                }
            }
            if new_remote.clicked() {
                let first = active_workers.first().copied().ok_or_else(|| "先在“设置”里配置 Worker。".to_owned());
                match first.and_then(|worker| self.start_remote_shell_for(sessions, snapshot, state_dir, worker)) {
                    Ok(session_id) => {
                        self.error = None;
                        self.focus_session(&session_id);
                    }
                    Err(error) => self.error = Some(error),
                }
            }
        });
        } // end !chrome_hidden (rail)

        egui::CentralPanel::default().show(ui, |ui| {
            self.central(ui, sessions, snapshot, &active_workers, commands, chrome_hidden);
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
                    needs_focus: true,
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
            // 终审 Important 2：输入面由会话状态门住。只有 running 才回写
            // 键入（send_input 的唯一受理态）；starting 先囤字节（等 running
            // 后照常回写，不报错）；queued/终态/无视图的键入是垃圾——丢弃，
            // 绝不逐帧 send_input 刷错误。
            match views.iter().find(|view| view.id == tab.session_id).map(|view| view.status.as_str()) {
                Some("running") => {}
                Some("starting") => continue,
                _ => {
                    tab.bridge.borrow_mut().outbox.clear();
                    continue;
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
        locals.push(LocalTab { id, title: format!("本地 {}", id + 1), runtime, needs_focus: true });
        Ok(())
    }

    /// 零表单远程终端：直连指定 Worker 的登录 shell（主机行点击 / ＋ 远程终端
    /// 快捷键都落到这里）。密码为空时 spec 构建失败（含主机名，操作者可见）。
    fn start_remote_shell_for(
        &mut self,
        sessions: &RemoteSessions,
        snapshot: &AppSnapshot,
        state_dir: &str,
        worker: &ConfiguredWorker,
    ) -> Result<String, String> {
        let spec = remote_shell_spec(worker, known_hosts_for(snapshot, state_dir))?;
        let session_id = sessions.start(spec).map_err(|error| format!("{error:#}"))?;
        let bridge = Rc::new(RefCell::new(RelayBridge::default()));
        let runtime = TerminalRuntime::with_config(SshRelayInput::new(bridge.clone()), remote_config());
        self.remotes.push(RemoteTab {
            session_id: session_id.clone(),
            runtime,
            bridge,
            state: SshRelayState::default(),
            needs_focus: true,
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
        chrome_hidden: bool,
    ) {
        // 页级错误横幅（图标化 rail 2026-12-29）：错误必须可见，不能藏进
        // 悬停提示；下一次成功的新建/连接会清掉它。
        if let Some(error) = &self.error {
            ui.label(RichText::new(error).color(theme::WARN));
        }
        // 沉浸模式恢复口：终端吃键盘焦点，恢复控件必须鼠标可达。细条贴顶，
        // 只占一行。注意不能用 with_layout(right_to_left(Align::Center)) 直接
        // 放在中央区——Align::Center 会把剩余全部高度划给恢复条，把终端挤压
        // 成窗口底部一条细缝（用户实测 bug 2026-12-29，egui 吞高度坑）。
        if chrome_hidden {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    if ui.small_button("显示界面").clicked() { self.restore_chrome = true; }
                });
            });
        }
        let Some(active) = self.active.clone() else {
            if chrome_hidden {
                // 沉浸模式只隐藏顶栏和左栏；左栏不可见时「点左侧」指引不成立，
                // 必须仍给一条出路（用户实测 bug 2026-12-29：否则中央全黑）。
                ui.label(RichText::new("没有打开的终端。点右上“显示界面”返回完整界面，再点左侧“＋”新建终端。").color(theme::MUTED));
            } else {
                ui.label(RichText::new("点左侧“＋”新建本地终端；“☁”新建远程终端。把鼠标放到图标上可查看说明。").color(theme::MUTED));
            }
            return;
        };
        match active {
            Active::Local(id) => {
                let Some(index) = self.locals.iter().position(|local| local.id == id) else {
                    ui.label(RichText::new("该终端已关闭。").color(theme::MUTED));
                    return;
                };
                let response = self.locals[index].runtime.show(ui);
                if self.locals[index].needs_focus {
                    response.response.request_focus();
                    self.locals[index].needs_focus = false;
                }
            }
            Active::Remote(session_id) => {
                let row = snapshot.remote_sessions.iter().find(|row| row.session_id == session_id);
                let has_runtime = self.remotes.iter().any(|tab| tab.session_id == session_id);
                let affordance = row.map(|row| remote_tab_status(&row.session_status, &row.run_status, has_runtime, !row.non_reattachable));
                if let Some(row) = row {
                    let info = RemoteBarInfo {
                        session_id: &row.session_id,
                        run_id: &row.run_id,
                        host: &row.host,
                        username: &row.username,
                        mode: &row.mode,
                        diff_sha256: row.diff_sha256.as_deref(),
                        session_status: &row.session_status,
                    };
                    self.remote_status_bar(ui, sessions, &info, affordance.unwrap(), active_workers, commands);
                }
                // 占位形态（排队/未知）绝不渲染终端本体——没跑起来的会话
                // 不该收键盘（终审 Important 2：affordance 门状态条，也门
                // 终端 widget 本体）。
                if affordance == Some(TabAffordance::Placeholder) {
                    ui.label(RichText::new(remote_placeholder_text(row.map(|r| r.session_status.as_str()))).color(theme::MUTED));
                    return;
                }
                let Some(index) = self.remotes.iter().position(|tab| tab.session_id == session_id) else {
                    ui.label(RichText::new(remote_placeholder_text(row.map(|r| r.session_status.as_str()))).color(theme::MUTED));
                    return;
                };
                ui.add_space(2.);
                let response = self.remotes[index].runtime.show(ui);
                // 只有 Interactive 抢键盘焦点：ReadOnly/Reconnect 的键入无处可去。
                if self.remotes[index].needs_focus
                    && affordance.unwrap_or(TabAffordance::Interactive) == TabAffordance::Interactive {
                    response.response.request_focus();
                    self.remotes[index].needs_focus = false;
                }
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
                self.error = Some("“设置”里没有该 Worker 的密码；请先在“设置”填写并保存，再查询/重连。".into());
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
    use super::{
        advance_cursor, host_rows, host_status, remote_config, remote_tab_status, ConfiguredWorker,
        FeedBuffer, GatewayView, HostStatus, RelayBridge, RemoteSessionView, RemoteSessions,
        RemoteTab, SshRelayInput, SshRelayState, SessionView, TabAffordance, TerminalPage,
        TerminalRuntime,
    };
    use std::cell::RefCell;
    use std::rc::Rc;
    use super::super::connection_settings::WorkerRole;

    fn worker(host: &str) -> ConfiguredWorker {
        ConfiguredWorker {
            id: format!("id-{host}"),
            role: WorkerRole::Develop,
            host: host.into(),
            username: "root".into(),
            password: "pw".into(),
        }
    }

    fn gateway(host: &str, used: u32, preflight: bool, creds: bool) -> GatewayView {
        GatewayView {
            worker_id: format!("id-{host}"),
            host: host.into(),
            remote_verified: true,
            preflight_passed: preflight,
            credentials_available: creds,
            used_slots: used,
            artifact_sha256: String::new(),
        }
    }

    fn ledger(host: &str, session_id: &str, label: &str, status: &str) -> RemoteSessionView {
        RemoteSessionView {
            run_id: format!("run-{session_id}"),
            session_id: session_id.into(),
            label: label.into(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            mode: "interactive".into(),
            session_status: status.into(),
            run_status: status.into(),
            exit_code: None,
            remote_session_id: None,
            reconnect_count: 0,
            last_output_seq: 0,
            diff_sha256: None,
            non_reattachable: false,
            updated_at: 0,
        }
    }

    fn view(id: &str, host: &str, status: &str) -> SessionView {
        SessionView {
            id: id.into(),
            label: String::new(),
            host: host.into(),
            port: 22,
            username: "root".into(),
            command: String::new(),
            mode: "interactive".into(),
            status: status.into(),
            exit_code: None,
            output: String::new(),
            truncated: false,
            detail: String::new(),
        }
    }

    /// Termius 化（2026-12-28）：每台已配置 Worker 一行主机；没有任何
    /// Worker 凭据的会话主机也派生出来（只读展示，不能连接）。
    #[test]
    fn host_rows_list_configured_workers_then_derive_orphan_hosts() {
        let w1 = worker("10.0.0.1");
        let w2 = worker("10.0.0.2");
        let rows = host_rows(&[&w1, &w2], &[], &[], &[]);
        assert_eq!(rows.len(), 2, "configured workers are host rows even without sessions: {rows:?}");
        assert_eq!(rows[0].host, "10.0.0.1");
        assert!(rows[0].worker.is_some());
        assert!(rows[0].sessions.is_empty());
        assert_eq!(rows[0].status, HostStatus::NeedsConfig, "no gateway yet means needs-config");
        assert_eq!(rows[1].host, "10.0.0.2");

        let orphan = ledger("203.0.113.9", "s9", "恢复会话", "unknown");
        let rows = host_rows(&[&w1], &[], &[orphan], &[]);
        assert_eq!(rows.len(), 2, "session host without credentials must still appear: {rows:?}");
        assert!(rows[1].worker.is_none());
        assert_eq!(rows[1].host, "203.0.113.9");
        assert_eq!(rows[1].sessions[0].session_id, "s9");
    }

    /// 会话行归属各自 host 名下（账本行 + 未入账实时视图合并），顺序保持。
    #[test]
    fn host_rows_group_sessions_under_their_host() {
        let w1 = worker("10.0.0.1");
        let w2 = worker("10.0.0.2");
        let rows = vec![
            ledger("10.0.0.2", "s2", "", "running"),
            ledger("10.0.0.9", "s9", "恢复会话", "unknown"),
            ledger("10.0.0.1", "s1", "", "exited"),
        ];
        let views = vec![view("v3", "10.0.0.1", "running")];
        let grouped = host_rows(&[&w1, &w2], &[], &rows, &views);
        let hosts: Vec<&str> = grouped.iter().map(|row| row.host.as_str()).collect();
        assert_eq!(hosts, ["10.0.0.1", "10.0.0.2", "10.0.0.9"]);
        let first: Vec<&str> = grouped[0].sessions.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(first, ["s1", "v3"], "ledger row then not-yet-ledgered live view: {grouped:?}");
        assert_eq!(grouped[1].sessions[0].session_id, "s2");
        assert_eq!(grouped[1].sessions.len(), 1);
    }

    /// 状态点口径：preflight+凭据 齐全为在线（占用与否分 Ready/Busy），
    /// 缺任何一项为待配置。
    #[test]
    fn host_status_tracks_gateway_preflight_and_slots() {
        assert_eq!(host_status("h", &[gateway("h", 0, true, true)]), HostStatus::Ready);
        assert_eq!(host_status("h", &[gateway("h", 1, true, true)]), HostStatus::Busy);
        assert_eq!(host_status("h", &[gateway("h", 0, false, true)]), HostStatus::NeedsConfig);
        assert_eq!(host_status("h", &[gateway("h", 0, true, false)]), HostStatus::NeedsConfig);
        assert_eq!(host_status("h", &[]), HostStatus::NeedsConfig);
        assert_eq!(host_status("h", &[gateway("other", 0, true, true)]), HostStatus::NeedsConfig);
    }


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

    /// 终审 Important 1：账本的 tmux 能力位必须接线——有 tmux 的断线行
    /// 是 ▲（Reconnect，可重连续接管），无 tmux 的是 △（QueryOnly，只能
    /// 查询，重连按钮必失败不该出现）。
    #[test]
    fn host_rows_non_reattachable_disconnected_is_query_only() {
        let reattachable = ledger("203.0.113.9", "s9", "断线会话", "disconnected");
        let rows = host_rows(&[], &[], &[reattachable], &[]);
        assert!(rows[0].sessions[0].label.starts_with("▲disconnected"),
            "reattachable disconnected row still offers reconnect: {rows:?}");

        let mut no_tmux = ledger("203.0.113.9", "s9", "断线会话", "disconnected");
        no_tmux.non_reattachable = true;
        let rows = host_rows(&[], &[], &[no_tmux], &[]);
        assert!(rows[0].sessions[0].label.starts_with("△disconnected"),
            "tmux-less disconnected row must be query-only: {rows:?}");
    }

    /// 键盘字节预载进 outbox 的远程 tab + 会话注册表（空注册表：任何
    /// send_input 都报 unknown session）。视图由各测试自建。
    fn page_with_outbox(session_id: &str) -> (TerminalPage, Rc<RefCell<RelayBridge>>, RemoteSessions) {
        let mut page = TerminalPage::new();
        let bridge = Rc::new(RefCell::new(RelayBridge::default()));
        bridge.borrow_mut().outbox.push_back(b"ls\n".to_vec());
        page.remotes.push(RemoteTab {
            session_id: session_id.into(),
            runtime: TerminalRuntime::with_config(SshRelayInput::new(bridge.clone()), remote_config()),
            bridge: bridge.clone(),
            state: SshRelayState::default(),
            needs_focus: false,
        });
        let sessions = RemoteSessions::with_paths("unused".into(), "unused".into());
        (page, bridge, sessions)
    }

    /// 终审 Important 2：affordance 必须门住输入面。queued（还没跑起来）
    /// 的会话 tab 绝不 send_input——键入是垃圾，逐帧报错只会刷屏；陈旧
    /// 字节直接丢弃。
    #[test]
    fn pump_clears_stale_outbox_for_queued_views_without_send_input() {
        let (mut page, bridge, sessions) = page_with_outbox("s-queued");
        let queued = view("s-queued", "10.0.0.1", "queued");
        page.pump_remote(&sessions, &[queued]);
        assert!(page.error.is_none(), "queued view must never attempt send_input: {:?}", page.error);
        assert!(bridge.borrow().outbox.is_empty(), "stale keystrokes into a queued session are dropped");
    }

    /// starting 会话的键入先囤着（等 running 后照常回写），不报错也不丢。
    #[test]
    fn pump_buffers_outbox_for_starting_views() {
        let (mut page, bridge, sessions) = page_with_outbox("s-start");
        let starting = view("s-start", "10.0.0.1", "starting");
        page.pump_remote(&sessions, &[starting]);
        assert!(page.error.is_none(), "starting view must not attempt send_input: {:?}", page.error);
        assert_eq!(bridge.borrow().outbox.len(), 1, "starting keystrokes stay buffered until the session runs");
    }

    /// 对照组：running 会话的键入照常尝试回写。注册表里没有该会话，
    /// send_input 报错被页面记下——报错本身证明 drain 路径没被门误伤。
    #[test]
    fn pump_still_drains_outbox_for_running_views() {
        let (mut page, bridge, sessions) = page_with_outbox("s-live");
        let running = view("s-live", "10.0.0.1", "running");
        page.pump_remote(&sessions, &[running]);
        assert!(page.error.is_some(),
            "running view still attempts send_input (the unknown-session error proves the drain fired)");
        assert!(bridge.borrow().outbox.is_empty(), "drained bytes are consumed even when send fails");
    }
}
