// FleetState 是机群放置/钉定/FIFO 队列的纯函数核心（B1）。这里的每个用例都钉住
// 计划 Interfaces 里逐字陈述的语义；队列推进的唯一入口是 slot_released/retire。

use agentranch::core::fleet::{FleetState, PlaceDecision};

fn assigned(decision: &PlaceDecision) -> String {
    match decision {
        PlaceDecision::Assigned(worker) => worker.clone(),
        other => panic!("expected Assigned, got {other:?}"),
    }
}

#[test]
fn places_project_on_free_worker_and_pins_it() {
    let mut fleet = FleetState::new();
    fleet.register("w2");
    fleet.register("w1");
    assert_eq!(assigned(&fleet.place("p1")), "w1");
    // 已钉定项目再次 place 必须回 Pinned（同一台，不换机）。
    assert_eq!(fleet.place("p1"), PlaceDecision::Pinned("w1".into()));
    assert_eq!(fleet.pin_of("p1"), Some("w1"));
    assert_eq!(assigned(&fleet.place("p2")), "w2");
    assert_eq!(fleet.pin_of("p2"), Some("w2"));
}

#[test]
fn full_fleet_queues_and_starts_head_when_slot_released() {
    let mut fleet = FleetState::new();
    fleet.register("w1");
    fleet.register("w2");
    fleet.place("p1");
    fleet.place("p2");
    assert_eq!(fleet.place("p3"), PlaceDecision::Queued);
    // 幂等排队：重复 place 不重复入队、不改变队位。
    assert_eq!(fleet.place("p3"), PlaceDecision::Queued);
    let starts = fleet.slot_released("w1");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].project_id, "p3");
    assert_eq!(starts[0].worker_id, "w1");
    // 队列已空：另一次释放不启动任何项目。
    assert!(fleet.slot_released("w2").is_empty());
}

#[test]
fn tie_breaks_by_worker_id_lexicographic() {
    let mut fleet = FleetState::new();
    fleet.register("w2");
    fleet.register("w1");
    assert_eq!(assigned(&fleet.place("p1")), "w1");
}

#[test]
fn retire_releases_slot_and_advances_queue_exactly_once() {
    let mut fleet = FleetState::new();
    fleet.register("w1");
    fleet.register("w2");
    fleet.place("p1"); // w1
    fleet.place("p2"); // w2
    fleet.place("p3"); // queued
    let starts = fleet.retire("p1");
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].project_id, "p3");
    assert_eq!(starts[0].worker_id, "w1");
    assert_eq!(fleet.pin_of("p1"), None, "terminal project must be unpinned");
    // 双重终态清理不得二次推进队列（防同一台机被分配给两个排队项目）。
    assert!(fleet.retire("p1").is_empty());
    assert_eq!(fleet.used_of("w1"), 1, "w1 now runs p3, not a stale second start");
    assert_eq!(fleet.place("p4"), PlaceDecision::Queued, "fleet is full again");
}

#[test]
fn remove_worker_unpins_without_double_assignment() {
    let mut fleet = FleetState::new();
    fleet.register("w1");
    fleet.register("w2");
    fleet.place("p1"); // w1
    fleet.remove("w1");
    assert_eq!(fleet.pin_of("p1"), None, "pinned project of a removed worker is unpinned");
    // 重新放置不得指向已移除的机器。
    assert_eq!(assigned(&fleet.place("p1")), "w2");
}

#[test]
fn empty_fleet_reports_no_worker() {
    let mut fleet = FleetState::new();
    assert_eq!(fleet.place("p1"), PlaceDecision::NoWorker);
}

#[test]
fn retiring_queued_project_dequeues_without_releasing() {
    let mut fleet = FleetState::new();
    fleet.register("w1");
    fleet.register("w2");
    fleet.place("p1"); // w1
    fleet.place("p2"); // w2
    fleet.place("p3"); // queued，未占名额
    assert!(fleet.retire("p3").is_empty(), "queued project holds no slot to release");
    // retire 只出队：此后释放名额不得把已退役的 p3 再启动出来。
    assert!(fleet.slot_released("w1").is_empty());
    assert_eq!(assigned(&fleet.place("p4")), "w1", "freed slot goes to a fresh place");
    assert_eq!(fleet.used_of("w2"), 1, "other worker's occupancy untouched");
}

#[test]
fn register_is_idempotent() {
    let mut fleet = FleetState::new();
    fleet.register("w1");
    fleet.register("w1");
    fleet.place("p1");
    // 只有一台：占满后第二个项目排队，而不是在第二份注册里再跑。
    assert_eq!(fleet.place("p2"), PlaceDecision::Queued);
    assert_eq!(fleet.used_of("w1"), 1);
}
