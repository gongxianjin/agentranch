//! 机群状态：名额、项目钉定与 FIFO 等待队列。纯数据结构，无 IO、无时钟。
//!
//! 设计红线（spec §5 方案三 / Review Focus 1）：名额释放的一切路径都汇入
//! `advance_queue` 这一个推进点——同一台机器不会被同时分配给两个排队项目。
//! BTreeMap 的键序即 worker_id 字典序，平局分配"取最小空闲"由此免费获得。

use std::collections::BTreeMap;

/// 队列推进的产出：应立即开始执行的项目与其绑定的机器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub project_id: String,
    pub worker_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaceDecision {
    /// 项目已钉定在该机（含重复 place 已钉定项目的情形）。
    Pinned(String),
    /// 首次放置成功，占用一台空闲机器并钉定。
    Assigned(String),
    /// 机群存在但全满：进入 FIFO 等待队列（幂等，保持队位）。
    Queued,
    /// 机群为空：没有可放置的机器。
    NoWorker,
}

#[derive(Debug, Default)]
pub struct FleetState {
    /// worker_id → 已占名额（0/1；gateway 节点保持 slots=1）。
    slots: BTreeMap<String, u32>,
    /// project_id → worker_id 的持久钉定。
    pins: BTreeMap<String, String>,
    /// 等待项目，FIFO（提交时间序）。
    queue: Vec<String>,
}

impl FleetState {
    pub fn new() -> Self {
        Self::default()
    }

    /// 幂等注册一台机器（slots=1 语义由 used 计数表达：初始 0）。
    pub fn register(&mut self, worker_id: &str) {
        self.slots.entry(worker_id.to_owned()).or_insert(0);
    }

    /// 移除一台机器：其钉定项目回到未钉定（可放置）态，槽位随机器消失。
    /// 等待队列不绑机器，无需处理；不在此推进队列（服务层决定后续放置）。
    pub fn remove(&mut self, worker_id: &str) {
        self.slots.remove(worker_id);
        let unpinned: Vec<String> = self
            .pins
            .iter()
            .filter(|(_, worker)| worker.as_str() == worker_id)
            .map(|(project, _)| project.clone())
            .collect();
        for project in unpinned {
            self.pins.remove(&project);
        }
    }

    pub fn pin_of(&self, project_id: &str) -> Option<&str> {
        self.pins.get(project_id).map(|worker| worker.as_str())
    }

    pub fn used_of(&self, worker_id: &str) -> u32 {
        self.slots.get(worker_id).copied().unwrap_or(0)
    }

    /// 已钉定 → Pinned；未钉定且有空闲机器 → 钉定并占位 → Assigned；
    /// 全满 → 入队（幂等）→ Queued；机群为空 → NoWorker。
    pub fn place(&mut self, project_id: &str) -> PlaceDecision {
        if let Some(worker) = self.pins.get(project_id) {
            return PlaceDecision::Pinned(worker.clone());
        }
        match self.free_worker() {
            Some(worker) => {
                self.pins.insert(project_id.to_owned(), worker.clone());
                self.slots.insert(worker.clone(), 1);
                // 该项目若已在队列（释放与放置竞争的防御路径），放置即出队。
                self.queue.retain(|queued| queued != project_id);
                PlaceDecision::Assigned(worker)
            }
            None if self.slots.is_empty() => PlaceDecision::NoWorker,
            None => {
                if !self.queue.iter().any(|queued| queued == project_id) {
                    self.queue.push(project_id.to_owned());
                }
                PlaceDecision::Queued
            }
        }
    }

    /// 名额释放原语：该机 used-1 后推进队列，返回本轮应开始的项目（0 或 1 个）。
    pub fn slot_released(&mut self, worker_id: &str) -> Vec<Start> {
        let used = self.used_of(worker_id);
        if used > 0 {
            self.slots.insert(worker_id.to_owned(), used - 1);
        }
        self.advance_queue()
    }

    /// 项目终态清理：取消钉定、出队；若它占着名额则释放并推进队列。
    pub fn retire(&mut self, project_id: &str) -> Vec<Start> {
        let pin = self.pins.remove(project_id);
        if let Some(position) = self.queue.iter().position(|queued| queued == project_id) {
            self.queue.remove(position);
        }
        match pin {
            Some(worker) => {
                let used = self.used_of(&worker);
                if used > 0 {
                    self.slots.insert(worker.clone(), used - 1);
                }
                self.advance_queue()
            }
            None => Vec::new(),
        }
    }

    /// 单一队列推进点：FIFO 取队首，绑定字典序最小的空闲机器，直至无空闲或队列空。
    fn advance_queue(&mut self) -> Vec<Start> {
        let mut starts = Vec::new();
        while let Some(head) = self.queue.first().cloned() {
            let Some(worker) = self.free_worker() else { break };
            self.queue.remove(0);
            self.pins.insert(head.clone(), worker.clone());
            self.slots.insert(worker.clone(), 1);
            starts.push(Start { project_id: head, worker_id: worker });
        }
        starts
    }

    fn free_worker(&self) -> Option<String> {
        self.slots
            .iter()
            .find(|(_, used)| **used == 0)
            .map(|(worker, _)| worker.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_head_rebinds_free_worker_in_lexicographic_order() {
        let mut fleet = FleetState::new();
        fleet.register("w9");
        fleet.register("w1");
        fleet.place("p1"); // w1
        fleet.place("p2"); // w9
        fleet.place("p3"); // queued
        fleet.place("p4"); // queued
        let starts = fleet.retire("p2"); // w9 释放
        assert_eq!(starts, vec![Start { project_id: "p3".into(), worker_id: "w9".into() }]);
        let starts = fleet.retire("p1"); // w1 释放
        assert_eq!(starts, vec![Start { project_id: "p4".into(), worker_id: "w1".into() }]);
    }
}
