//! Template-driven pipeline (G4): parse_pipeline_template + auto_advance_commands
//! over the fixed seven-stage vocabulary, with human stages never auto-issued and
//! a fail-closed version guard. Pure functions — no transport, no model, no GUI.
use agentranch::core::projects::{auto_advance_commands, parse_pipeline_template, ProjectSnapshot};
use agentranch::core::service::UiCommand;
use rusqlite::Connection;
use serde_json::json;
use tempfile::tempdir;

const ALL_STAGES: [&str; 7] = [
    "split",
    "human_task_review",
    "develop",
    "test",
    "artifact_review",
    "evidence_review",
    "human_accept",
];

fn snapshot(id: &str, phase: &str) -> ProjectSnapshot {
    serde_json::from_value(json!({
        "id": id, "name": "p", "phase": phase,
        "project_path": "", "product_path": "",
        "document": null, "tasks": [], "actions": [],
        "blockers": [],
        "can_confirm": false, "can_split": false, "can_start": false,
        "can_test": false, "can_repair": false, "can_accept": false
    }))
    .unwrap()
}

#[test]
fn parse_pipeline_template_defaults_on_missing_or_invalid() {
    let expected: Vec<&str> = ALL_STAGES.to_vec();
    assert_eq!(parse_pipeline_template(None), expected, "absent row → default");
    // Non-object values are 坏值 → default.
    assert_eq!(parse_pipeline_template(Some(&json!([]))), expected);
    assert_eq!(parse_pipeline_template(Some(&json!("template"))), expected);
    // Unknown stage → whole default template.
    assert_eq!(
        parse_pipeline_template(Some(&json!({"version":1,"stages":["split","nope"]}))),
        expected
    );
    // Non-string stage entry → default.
    assert_eq!(
        parse_pipeline_template(Some(&json!({"version":1,"stages":[1]}))),
        expected
    );
    // Empty stage list → default.
    assert_eq!(
        parse_pipeline_template(Some(&json!({"version":1,"stages":[]}))),
        expected
    );
    // Missing stages field → default.
    assert_eq!(parse_pipeline_template(Some(&json!({"version":1}))), expected);
    // Missing version field on an object → 坏值 → default.
    assert_eq!(
        parse_pipeline_template(Some(&json!({"stages":["split"]}))),
        expected
    );
    // A valid custom subset round-trips in order.
    assert_eq!(
        parse_pipeline_template(Some(&json!({"version":1,"stages":["split","develop"]}))),
        vec!["split", "develop"]
    );
}

#[test]
fn template_drives_split_start_test() {
    let items = vec![
        snapshot("split-1", "confirmed"),
        snapshot("start-1", "ready"),
        snapshot("test-1", "developed"),
    ];
    let cmds = auto_advance_commands(&items, &ALL_STAGES);
    assert_eq!(cmds.len(), 3);
    assert!(
        matches!(cmds[0], UiCommand::ProjectSplit { ref project_id } if project_id == "split-1"),
        "confirmed + split stage → ProjectSplit: {:?}",
        cmds[0]
    );
    assert!(
        matches!(cmds[1], UiCommand::ProjectStart { ref project_id } if project_id == "start-1"),
        "ready + develop stage → ProjectStart: {:?}",
        cmds[1]
    );
    assert!(
        matches!(cmds[2], UiCommand::ProjectTest { ref project_id } if project_id == "test-1"),
        "developed + test stage → ProjectTest: {:?}",
        cmds[2]
    );
}

#[test]
fn human_stages_never_auto_issue() {
    let items = vec![
        snapshot("review-1", "task_review"),
        snapshot("failed-1", "test_failed"),
        snapshot("accept-1", "awaiting_acceptance"),
    ];
    assert!(
        auto_advance_commands(&items, &ALL_STAGES).is_empty(),
        "human-gated phases must not auto-advance even with all stages on"
    );
}

#[test]
fn stage_absent_from_template_is_skipped() {
    // Custom-but-valid template without "test": parsed stages drive the gate.
    let value = json!({"version":1,"stages":["split","human_task_review","develop","artifact_review","evidence_review","human_accept"]});
    let stages = parse_pipeline_template(Some(&value));
    let items = vec![snapshot("dev-1", "developed")];
    assert!(
        auto_advance_commands(&items, &stages).is_empty(),
        "developed project must not auto-ProjectTest when the template omits test"
    );
    // split still advances under the same template.
    let items = vec![snapshot("split-1", "confirmed")];
    assert_eq!(auto_advance_commands(&items, &stages).len(), 1);
}

#[test]
fn version_mismatch_disables_auto_advance() {
    let value = json!({"version":2,"stages":ALL_STAGES});
    let stages = parse_pipeline_template(Some(&value));
    assert!(
        stages.is_empty(),
        "unsupported template version must fail closed to an empty stage list"
    );
    let items = vec![
        snapshot("split-1", "confirmed"),
        snapshot("start-1", "ready"),
        snapshot("test-1", "developed"),
    ];
    assert!(
        auto_advance_commands(&items, &stages).is_empty(),
        "no auto commands may be produced from an unsupported template version"
    );
}

#[test]
fn project_creation_persists_default_template() {
    let temp = tempdir().unwrap();
    let mut projects = agentranch::core::projects::Projects::open(temp.path()).unwrap();
    let value = projects
        .command(UiCommand::ProjectCreate { name: "p".into() })
        .unwrap();
    let id = value["id"].as_str().unwrap().to_string();
    let connection = Connection::open(temp.path().join("project-workflow/controller.sqlite")).unwrap();
    let raw: String = connection
        .query_row(
            "SELECT value FROM project_settings WHERE key=?1",
            [format!("pipeline:{id}")],
            |row| row.get(0),
        )
        .unwrap();
    let template: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(template["version"], json!(1));
    let stages: Vec<&str> = template["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|stage| stage.as_str().unwrap())
        .collect();
    assert_eq!(stages, ALL_STAGES.to_vec());
}
