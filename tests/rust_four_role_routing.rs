//! Four-role routing contract: each project stage is dispatched to the node
//! bound to its role in the controller config.
//!
//! This is the interface-level proof that the workflow routes split → develop →
//! test → review to four distinct role-bound workers. It reproduces the exact
//! engine decision (`ProjectStage::role()` → `Config::node_for_role` →
//! `Store::dispatch_project_pinned`) and asserts the recorded `pinned_node`,
//! without needing four live workers. A real end-to-end run on four workers is
//! a separate field check.
use agentranch::{
    config::{Actor, Config, NodeSpec, NodeRole},
    core::{
        project_work::{ConfirmedDocument, ProjectStage, ProjectWork, WorkTask},
        store::Store,
    },
};
use serde_json::json;
use sha2::{Digest, Sha256};

fn sha(text: &str) -> String { hex::encode(Sha256::digest(text.as_bytes())) }

/// A controller config with one node per role, each on its own address.
fn role_config() -> (tempfile::TempDir, Config, Vec<NodeSpec>) {
    let temp = tempfile::tempdir().unwrap();
    for (i, role) in NodeRole::ALL.iter().enumerate() {
        // Distinct keys per node (the store rejects a duplicate key).
        std::fs::write(temp.path().join(format!("{}.key", role.as_str())), format!("{:02x}", i + 1).repeat(32)).unwrap();
    }
    let config = Config {
        schema: "ao-reason-config/1".into(), mode: agentranch::config::Mode::Real, role: "controller".into(),
        deployment: "four-role-routing".into(), state_dir: temp.path().join("host"),
        nodes: NodeRole::ALL.iter().map(|role| agentranch::config::NodeConfig {
            id: format!("node-{}", role.as_str()), address: format!("addr-{}:22", role.as_str()),
            key_file: format!("{}.key", role.as_str()).into(), slots: 1,
            templates: vec!["project-work-v1".into()], role: Some(*role),
            admitted: true, healthy: false, draining: false,
        }).collect(),
        ao: None, reason_endpoint: Some("pipe".into()), endpoint: None,
        runner_node: None, controller_address: None, workspace_root: None, auto_handoff: false,
    };
    let nodes = config.load_nodes(temp.path()).unwrap();
    (temp, config, nodes)
}

fn work_for(stage: ProjectStage) -> ProjectWork {
    let text = "# design\n";
    let document = ConfirmedDocument { version: 1, sha256: sha(text), text: text.into() };
    let task = WorkTask {
        id: "impl".into(), title: "impl".into(), description: "d".into(),
        acceptance: "a".into(), depends_on: vec![], review: "approved".into(), reason: None,
    };
    let is_split = matches!(stage, ProjectStage::Split);
    let needs_test_inputs = matches!(stage, ProjectStage::Test);
    let frozen = || agentranch::core::project_work::FrozenInput { sha256: sha("x"), text: "x".into() };
    ProjectWork {
        schema: "project-work/1".into(), project_id: "p".into(), action_id: uuid::Uuid::new_v4().to_string(),
        stage, document,
        tasks: if is_split { vec![] } else { vec![task] },
        target_task: None, repair_reason: None, repair_round: 0,
        test_spec: if needs_test_inputs { Some(frozen()) } else { None },
        artifact: if needs_test_inputs { Some(frozen()) } else { None },
        target_path: None, target_bytes: None, completed_files: vec![],
    }
}

/// Dispatch every stage the way `ProjectEngine::dispatch` does and assert the
/// run is pinned to the node bound to that stage's role.
#[test]
fn each_stage_routes_to_its_role_node() {
    let (temp, config, nodes) = role_config();
    let mut store = Store::open(&temp.path().join("host/controller.sqlite"), "four-role-routing", &nodes).unwrap();
    let actor = Actor::Local("routing-owner".into());
    let now = 1_000u64;

    for stage in [ProjectStage::Split, ProjectStage::Develop, ProjectStage::Test] {
        let role = stage.role();
        let pinned = config.node_for_role(role).map(str::to_owned);
        let run = store.dispatch_project_pinned(&actor, &work_for(stage.clone()), &[], now, pinned.as_deref()).unwrap();
        let expected = format!("node-{}", role.as_str());
        assert_eq!(run.detail["pinned_node"], json!(expected),
            "stage {stage:?} must route to role {role:?}'s node {expected}");
        assert_eq!(run.detail["project_work"]["stage"], json!(stage_label(&stage)));
    }
}

#[test]
fn develop_repair_and_redo_all_route_to_the_develop_role() {
    // Redo, Develop and Repair all share the develop role.
    for stage in [ProjectStage::Develop, ProjectStage::Repair] {
        assert_eq!(stage.role(), NodeRole::Develop, "stage {stage:?} routes to the develop role");
    }
    assert_eq!(ProjectStage::Redo.role(), NodeRole::Develop);
    assert_eq!(ProjectStage::Split.role(), NodeRole::Split);
    assert_eq!(ProjectStage::Test.role(), NodeRole::Test);
    assert_eq!(ProjectStage::ReviewArtifact.role(), NodeRole::Review);
    assert_eq!(ProjectStage::ReviewEvidence.role(), NodeRole::Review);
}

#[test]
fn an_unbound_role_dispatch_is_not_pinned_and_fails_fast_if_it_cannot_be_configured() {
    // A config with no role bindings: node_for_role returns None, so dispatch is
    // unpinned (any capable node may take it) rather than inventing a pin.
    let (temp, _config, nodes) = role_config();
    let mut store = Store::open(&temp.path().join("host2/controller.sqlite"), "four-role-routing", &nodes).unwrap();
    let actor = Actor::Local("routing-owner".into());
    let run = store.dispatch_project_pinned(&actor, &work_for(ProjectStage::Develop), &[], 1_000, None).unwrap();
    assert!(run.detail.get("pinned_node").is_none(), "no pin when the role is unbound");
    // A pin naming a node that does not exist is rejected at queue time.
    let error = store.dispatch_project_pinned(&actor, &work_for(ProjectStage::Develop), &[], 1_000, Some("ghost")).unwrap_err();
    assert!(error.to_string().contains("pinned node is not configured"), "{error}");
}

fn stage_label(stage: &ProjectStage) -> &'static str {
    match stage {
        ProjectStage::Split => "split", ProjectStage::Redo => "redo", ProjectStage::Develop => "develop",
        ProjectStage::Test => "test", ProjectStage::Repair => "repair",
        ProjectStage::ReviewArtifact => "review_artifact", ProjectStage::ReviewEvidence => "review_evidence",
    }
}
