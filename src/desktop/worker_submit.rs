//! Conservative UI projection only; Service/Store remain submission authority.
use agentranch::core::service::{AppSnapshot, GatewayView};
use super::pending::Pending;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerSubmitGate {
    Preparing,
    Unknown,
    Submitting,
    Executing,
    NotConnected,
    SessionExpired,
    WaitingRemote,
    Occupied,
    Ready,
}

/// The machine fleet as the gate sees it: the authoritative per-worker list
/// from B4, falling back to the legacy single-gateway alias while it still
/// exists (B7 removes the alias and this fallback together).
pub(crate) fn fleet_gateways(snapshot: &AppSnapshot) -> Vec<&GatewayView> {
    snapshot.gateways.iter()
        .chain(snapshot.gateway.as_ref().filter(|_| snapshot.gateways.is_empty()))
        .collect()
}

impl WorkerSubmitGate {
    pub(crate) fn from_snapshot(snapshot: &AppSnapshot, pending: &Pending) -> Self {
        Self::for_project(snapshot, pending, None)
    }

    /// Project-scoped submit gate. `Some(project_id)` scopes the executing-run
    /// check to that project's own runs: another project's active run only
    /// occupies its machine, so a new project may still submit to a free one
    /// (or join the FIFO queue when every machine is full). Unknown stays
    /// fleet-global on purpose: an unresolved result must be reconciled before
    /// new work joins any queue, or the user buries a slot-holding UNKNOWN
    /// under fresh submissions.
    pub(crate) fn for_project(snapshot: &AppSnapshot, pending: &Pending, project_id: Option<&str>) -> Self {
        if pending.contains("worker-provision") { return Self::Preparing; }
        let project_runs = || snapshot.runs.iter().filter(|view| view.run.template == "project-work-v1"
            && project_id.is_none_or(|id| view.run.detail["project_work"]["project_id"] == id));
        if snapshot.runs.iter().any(|view| view.run.template == "project-work-v1" && view.run.status == "unknown") {
            return Self::Unknown;
        }
        // Executing outranks Submitting at both scopes: the header (None)
        // keys on any non-terminal project run, the project page (Some(id))
        // only on that project's own runs — another project's active run
        // merely occupies its machine and must not block a fresh submission.
        if project_runs().any(|view| !agentranch::core::store::is_terminal_status(&view.run.status)) {
            return Self::Executing;
        }
        if pending.has_project_work_submit() { return Self::Submitting; }
        let fleet = fleet_gateways(snapshot);
        if fleet.is_empty() { return Self::NotConnected; }
        if fleet.iter().all(|gateway| gateway.preflight_passed && !gateway.credentials_available) {
            return Self::SessionExpired;
        }
        if fleet.iter().all(|gateway| !gateway.preflight_passed) {
            return Self::WaitingRemote;
        }
        if fleet.iter().any(|gateway| gateway.preflight_passed && gateway.credentials_available && gateway.used_slots == 0) {
            Self::Ready
        } else {
            Self::Occupied
        }
    }

    pub(crate) fn blocking_guidance(self) -> &'static str {
        match self {
            Self::Preparing => "Worker 正在准备，等待回执后再提交项目。",
            Self::Unknown => "任务结果未知，名额保留；查看结果核对和操作回执，不要手动释放或自动重跑。",
            Self::Submitting => "项目已提交，等待回执；查看模型实时输出，不要重复提交。",
            Self::Executing => "已有项目任务执行中；查看模型实时输出和操作回执，当前不能再次提交。",
            Self::NotConnected => "完成 Worker 准备并确认上传版本后，才能提交项目。",
            Self::SessionExpired => "会话凭据已超时；打开连接设置重新认证后再提交项目。",
            Self::WaitingRemote => "Worker 等待远端预检通过；当前不能提交项目。",
            Self::Occupied => "Worker 名额已占用；提交后会排队等待空闲电脑自动开始（已排队）。",
            Self::Ready => "",
        }
    }
}
