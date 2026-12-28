//! 三支柱之待办页：待我确认收件箱（spec 2026-12-28 §待办页）。
//! 四分组：需要您确认（审批/就地操作）｜被阻塞（原因+去处理跳转）｜
//! 排队中（per-host 容量队列）｜会话事件（断线/失败/需恢复 + 失败回执）。
//! 数据源：现有统一账本 + blockers + 会话状态投影，不加新后端状态。
//! 投影是纯函数（`project_entries`），渲染与导航（`TodoPage::show`/`TodoNav`）
//! 只消费投影结果。

use agentranch::core::remote_sessions::RemoteSessions;
use agentranch::core::service::{AppSnapshot, UiCommand};
use eframe::egui::{self, RichText};

use super::components;
use super::projects::{home_action_row, latest_work_run, remote_inbox_label};
use super::theme;
use super::Receipt;

/// 待办四分组（spec：需要您确认｜被阻塞｜排队中｜会话事件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TodoGroup {
    /// 需要您处理的项目行（审批/reveal，跳项目页就地操作）。
    Confirm,
    /// 被阻塞的项目（原因 + 去处理跳转）。
    Blocked,
    /// per-host 容量队列中的远程会话。
    Queued,
    /// 会话事件：断线/失败/需恢复的账本行 + 失败操作回执。
    SessionEvents,
}

/// 一条待办：投影自统一账本 / blockers / 操作回执，携带跳转目标。
#[derive(Debug, Clone)]
pub struct TodoEntry {
    pub group: TodoGroup,
    pub title: String,
    pub detail: String,
    pub project_id: Option<String>,
    pub run_id: Option<String>,
    pub session_id: Option<String>,
}

/// 待办页向 Workbench 申请的导航（Workbench 处理页面切换与会话聚焦）。
pub enum TodoNav {
    OpenProject(String),
    OpenTerminalSession(String),
    /// 页面底部"高级 · 本地诊断"入口（诊断视图是 Workbench 级状态）。
    OpenDiagnostics,
}

/// 待办页本体：投影 + 四组渲染 + 导航/放弃命令。放弃沿用旧会话页的两步
/// 确认（armed 以 run_id 记）：终态且不可自动重投，误点不能一次生效。
#[derive(Default)]
pub struct TodoPage {
    abandon_armed: Option<String>,
}

impl TodoPage {
    /// 渲染待办页，返回本帧产生的导航请求（Workbench 处理页面切换）。
    /// 放弃命令直接推入 `commands`（`RemoteSessionAbandon`，固定操作理由）。
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        snapshot: &AppSnapshot,
        receipts: &[Receipt],
        _sessions: &RemoteSessions,
        commands: &mut Vec<(String, UiCommand)>,
    ) -> Vec<TodoNav> {
        let entries = project_entries(snapshot, receipts);
        let mut nav = Vec::new();
        let mut open_project: Option<String> = None;
        let mut open_session: Option<String> = None;
        components::page_header(ui, "待办", "什么在等我处理：先确认，再解阻，最后看排队与会话事件。");
        for (group, label, empty_copy) in [
            (TodoGroup::Confirm, "需要您确认", "当前没有需要您确认的事项。"),
            (TodoGroup::Blocked, "被阻塞", "当前没有被阻塞的项目。"),
            (TodoGroup::Queued, "排队中", "没有排队中的远程会话。"),
            (TodoGroup::SessionEvents, "会话事件", "没有断线、失败或需恢复的会话事件。"),
        ] {
            let entries: Vec<&TodoEntry> = entries.iter().filter(|entry| entry.group == group).collect();
            components::quiet_section(ui, label, |ui| {
                if entries.is_empty() {
                    ui.label(RichText::new(empty_copy).color(theme::MUTED));
                }
                for entry in &entries {
                    let entry = *entry;
                    components::exec_line(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(&entry.title).color(theme::TEXT).size(15.).strong());
                            ui.label(RichText::new(&entry.detail).color(theme::MUTED).size(13.));
                        });
                        if entry.project_id.is_some() && ui.button("去项目").clicked() {
                            open_project = entry.project_id.clone();
                        }
                        let jump = entry.run_id.clone().or_else(|| entry.session_id.clone());
                        if let Some(run_id) = jump {
                            if ui.button("去终端").clicked() {
                                open_session = Some(run_id);
                            }
                            // 放弃只提供给未决会话（unknown / 断线未终态）：
                            // 已终态的行没有可放弃的东西。
                            let row = snapshot.remote_sessions.iter().find(|row| &row.run_id == entry.run_id.as_deref().unwrap_or(""));
                            let unresolved = row.is_some_and(|row| {
                                !terminal_run(&row.run_status)
                                    && (row.session_status == "unknown" || row.session_status == "disconnected")
                            });
                            if unresolved {
                                let armed = self.abandon_armed.as_deref() == Some(entry.run_id.as_deref().unwrap_or(""));
                                let label = if armed { "确认放弃" } else { "放弃" };
                                if ui.button(label).clicked() {
                                    let Some(run_id) = entry.run_id.clone() else { unreachable!("unresolved rows always carry a run_id") };
                                    if armed {
                                        self.abandon_armed = None;
                                        commands.push((
                                            format!("remote-abandon:{run_id}"),
                                            UiCommand::RemoteSessionAbandon { run_id, reason: "操作员从待办页放弃".into() },
                                        ));
                                    } else {
                                        self.abandon_armed = Some(run_id);
                                    }
                                }
                            }
                        }
                    });
                }
            });
        }
        // 诊断操作回执（最近 20 条，推入时已截断）并入会话事件组尾部。
        if !receipts.is_empty() {
            components::quiet_section(ui, "操作回执", |ui| {
                for receipt in receipts {
                    ui.small(format!("#{} {} · {}", receipt.id, receipt.action, if receipt.failed { "失败" } else { "核心已返回" }));
                }
            });
        }
        // 页底诊断入口（自项目页归位至此，spec：诊断模式细节折叠进待办页）。
        ui.separator();
        ui.horizontal(|ui| {
            if ui.button("高级 · 本地诊断").clicked() {
                nav.push(TodoNav::OpenDiagnostics);
            }
            ui.small("工程细节与任务/项目诊断。");
        });
        if let Some(project_id) = open_project {
            nav.push(TodoNav::OpenProject(project_id));
        }
        if let Some(session_id) = open_session {
            nav.push(TodoNav::OpenTerminalSession(session_id));
        }
        nav
    }
}

/// 统一账本 Run 的终态；"unknown" 不是终态（需要先查询恢复）。
fn terminal_run(status: &str) -> bool { matches!(status, "done" | "failed" | "exited" | "stopped" | "abandoned") }

/// 统一账本 + blockers + 失败回执 → 待办条目的纯投影（分组规则照项目页
/// 首页现行口径，见 spec §待办页）。
///
/// - Confirm：项目页"需要您处理"行（home_action_row 口径，跳项目页就地操作）。
/// - Blocked：项目 blockers，一条原因一条目。
/// - Queued：账本行 session/run 排队中（per-host 容量队列）。
/// - SessionEvents：需恢复（unknown）/已断开/已失败/已放弃的账本行 +
///   失败操作回执；正常结束（done/exited）的行不进待办（结果在终端页只读
///   留存）。
pub fn project_entries(snapshot: &AppSnapshot, receipts: &[Receipt]) -> Vec<TodoEntry> {
    let mut entries = Vec::new();
    for project in &snapshot.projects {
        let run = latest_work_run(snapshot, &project.id);
        if let Some(row) = home_action_row(project, run) {
            entries.push(TodoEntry {
                group: TodoGroup::Confirm,
                title: row.title,
                detail: row.detail,
                project_id: Some(row.id),
                run_id: None,
                session_id: None,
            });
        }
        for reason in &project.blockers {
            entries.push(TodoEntry {
                group: TodoGroup::Blocked,
                title: format!("{} · 被阻塞", project.name),
                detail: reason.clone(),
                project_id: Some(project.id.clone()),
                run_id: None,
                session_id: None,
            });
        }
    }
    for row in &snapshot.remote_sessions {
        let title_label = remote_inbox_label(row);
        let queued = row.session_status == "queued" || row.run_status == "queued";
        let unknown = !terminal_run(&row.run_status)
            && (row.session_status == "unknown" || row.run_status == "unknown");
        let event = if queued {
            entries.push(TodoEntry {
                group: TodoGroup::Queued,
                title: title_label.clone(),
                detail: format!("在 {} 的容量队列中等待：容量空出后自动启动。", row.host),
                project_id: None,
                run_id: Some(row.run_id.clone()),
                session_id: Some(row.session_id.clone()),
            });
            None
        } else if unknown {
            Some(("需恢复", "会话状态未知，远端可能已中断或重启：先查询远端确认，再重连或放弃。"))
        } else if row.session_status == "disconnected" && !terminal_run(&row.run_status) {
            Some(("已断开", "远端 tmux 会话可能仍在：重连续接管，或放弃本次执行。"))
        } else if row.session_status == "failed" || row.run_status == "failed" {
            Some(("已失败", "会话/运行失败：查看终端留存输出定位原因。"))
        } else if row.session_status == "abandoned" || row.run_status == "abandoned" {
            Some(("已放弃", "本次执行已被放弃，不会再自动重投。"))
        } else {
            None
        };
        if let Some((mark, detail)) = event {
            entries.push(TodoEntry {
                group: TodoGroup::SessionEvents,
                title: format!("{title_label} · {mark}"),
                detail: detail.to_owned(),
                project_id: None,
                run_id: Some(row.run_id.clone()),
                session_id: Some(row.session_id.clone()),
            });
        }
    }
    for receipt in receipts.iter().filter(|receipt| receipt.failed) {
        entries.push(TodoEntry {
            group: TodoGroup::SessionEvents,
            title: format!("#{} {} · 失败", receipt.id, receipt.action),
            detail: receipt.detail.clone(),
            project_id: None,
            run_id: None,
            session_id: None,
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::{project_entries, Receipt, TodoGroup};
    use agentranch::core::service::AppSnapshot;
    use serde_json::json;

    fn snapshot_value(projects: serde_json::Value, remote: serde_json::Value) -> AppSnapshot {
        serde_json::from_value(json!({
            "mode": "real", "role": "controller", "readiness": "ready", "actor": null,
            "observed_at": 1, "running": true, "dependencies": [], "runs": [], "nodes": [],
            "approvals": [], "errors": [], "unfinished": 0,
            "projects": projects, "gateway": null, "provision_ledger": null,
            "remote_sessions": remote
        })).unwrap()
    }

    fn project(id: &str, name: &str, phase: &str, blockers: serde_json::Value) -> serde_json::Value {
        json!({"id": id, "name": name, "phase": phase, "project_path": "", "product_path": "",
            "document": null, "tasks": [], "actions": [], "blockers": blockers,
            "can_confirm": false, "can_split": false, "can_start": false,
            "can_test": false, "can_repair": false, "can_accept": false})
    }

    fn session_row(run_id: &str, session_id: &str, label: &str, session_status: &str, run_status: &str) -> serde_json::Value {
        json!({
            "run_id": run_id, "session_id": session_id, "label": label,
            "host": "worker-1", "port": 22, "username": "root", "mode": "interactive",
            "session_status": session_status, "run_status": run_status,
            "exit_code": null, "remote_session_id": null,
            "reconnect_count": 0, "last_output_seq": 0, "diff_sha256": null,
            "non_reattachable": false, "updated_at": 1
        })
    }

    fn receipt(id: u64, failed: bool) -> Receipt {
        Receipt { id, action: "dispatch".into(), detail: "任务已提交，等待核心处理".into(), diagnostic_detail: "{}".into(), failed }
    }

    #[test]
    fn project_entries_groups() {
        let snapshot = snapshot_value(json!([
            project("p-review", "审核中项目", "task_review", json!([])),
            project("p-failed", "失败项目", "test_failed", json!([])),
            // ready 阶段只产“继续”行（不进待办），blockers 单独成 Blocked 条目；
            // needs_document 项目会产 Confirm 行（待导入设计文档），不选它当样本。
            project("p-blocked", "受阻项目", "ready", json!(["这一步需要连接真实执行主机才能继续。"])),
        ]), json!([
            session_row("run-q1", "sess-q1", "排队会话", "queued", "queued"),
            session_row("run-d1", "sess-d1", "断线会话", "disconnected", "running"),
        ]));
        let receipts = vec![receipt(7, true), receipt(8, false)];
        let entries = project_entries(&snapshot, &receipts);
        let confirm: Vec<_> = entries.iter().filter(|e| e.group == TodoGroup::Confirm).collect();
        assert_eq!(confirm.len(), 2, "legacy 待审核 + 测试未通过 → 需要您确认: {entries:?}");
        assert!(confirm.iter().all(|e| e.project_id.is_some()), "confirm entries jump to the project: {entries:?}");
        let blocked: Vec<_> = entries.iter().filter(|e| e.group == TodoGroup::Blocked).collect();
        assert_eq!(blocked.len(), 1, "blockers → 被阻塞: {entries:?}");
        assert_eq!(blocked[0].project_id.as_deref(), Some("p-blocked"));
        assert!(blocked[0].detail.contains("真实执行主机"), "blocker reason is the detail: {entries:?}");
        let queued: Vec<_> = entries.iter().filter(|e| e.group == TodoGroup::Queued).collect();
        assert_eq!(queued.len(), 1, "queued 会话行 → 排队中: {entries:?}");
        assert_eq!(queued[0].run_id.as_deref(), Some("run-q1"));
        assert_eq!(queued[0].session_id.as_deref(), Some("sess-q1"));
        let events: Vec<_> = entries.iter().filter(|e| e.group == TodoGroup::SessionEvents).collect();
        assert_eq!(events.len(), 2, "disconnected 账本行 + 失败回执 → 会话事件（成功回执不算）: {entries:?}");
        assert!(events.iter().any(|e| e.run_id.as_deref() == Some("run-d1")), "disconnected row keeps its run identity: {entries:?}");
        assert!(events.iter().any(|e| e.run_id.is_none() && e.title.contains("失败")), "failed receipt surfaces without a jump target: {entries:?}");
    }

    #[test]
    fn project_entries_empty_input_is_empty() {
        let snapshot = snapshot_value(json!([]), json!([]));
        assert!(project_entries(&snapshot, &[]).is_empty());
    }
}
