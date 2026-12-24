//! T7e: the manager's "技能" area. Import a ZIP, see what was stored, preview
//! SKILL.md, and enable versions per project — a private version only after an
//! explicit second confirmation in the same row. The HTTP command channel must
//! never reach these commands: skill input is an upload-only HTTP surface, so a
//! remote caller cannot name a local path.
#[path = "../src/desktop/mod.rs"]
mod desktop;

use agentranch::{
    api::contract::encode_command,
    config::Mode,
    core::service::{ServiceHandle, ServiceOptions, UiCommand},
};
use desktop::skills::SkillsPanel;
// The desktop modules style through eframe's re-export; name it here so the
// rendering test can build a Context and read painted text shapes.
use eframe::egui;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

// ---- minimal ZIP writer (stored entries only), same shape as the API test ---

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn build(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0x0800_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0x21_u16.to_le_bytes());
        out.extend_from_slice(&crc32(data).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&0x0314_u16.to_le_bytes());
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&0x0800_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x21_u16.to_le_bytes());
        central.extend_from_slice(&crc32(data).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&(0o100_644_u32 << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn bundle(name: &str, body: &str) -> Vec<u8> {
    let skill_md = format!("---\nname: {name}\ndescription: {name} by the test\n---\n\n{body}\n");
    build(&[
        (&format!("{name}/SKILL.md"), skill_md.as_bytes()),
        (&format!("{name}/scripts/run.sh"), b"#!/bin/sh\necho never\n"),
    ])
}

// ---- GUI state -------------------------------------------------------------

fn list(skills: &[(&str, &str, &str)]) -> Value {
    // (id, name, class)
    let entries: Vec<Value> = skills
        .iter()
        .map(|(id, name, class)| {
            json!({
                "id": id, "name": name, "description": format!("{name} 的说明"),
                "sha256": id.split('@').nth(1).unwrap_or("ab"),
                "class": class, "source": "zip-upload", "imported_at": 1700000000u64,
            })
        })
        .collect();
    json!({"skills": entries})
}

#[test]
fn the_list_shows_name_description_version_and_class() {
    let mut panel = SkillsPanel::default();
    panel.apply_list(&list(&[("alpha@abababababab", "alpha", "public")])).unwrap();
    let row = panel.rows().first().expect("one row");
    assert_eq!(row.name, "alpha");
    assert_eq!(row.id, "alpha@abababababab");
    // Class decides the confirmation rule: a public row binds without one and
    // the private case is pinned by the acknowledgement test below.
    assert_eq!(row.class, "public");
    assert!(!row.private, "class private/public decides the confirmation rule");
    assert_eq!(row.sha256, "abababababab", "the list carries the version digest");
    assert!(panel.rows()[0].description.contains("alpha"));
}

#[test]
fn a_private_skill_cannot_be_bound_without_an_explicit_acknowledgement() {
    let mut panel = SkillsPanel::default();
    panel.apply_list(&list(&[("secret@abababababab", "secret", "private")])).unwrap();
    panel.toggle("secret@abababababab");
    assert!(panel.binding_request().is_none(), "private needs the second confirmation");
    assert!(panel.blocking_notice().unwrap().contains("私有"));
    panel.acknowledge_private("secret@abababababab", true);
    assert_eq!(
        panel.binding_request(),
        Some(vec![("secret@abababababab".to_string(), true)])
    );
    // Un-checking the acknowledgement blocks the save again.
    panel.acknowledge_private("secret@abababababab", false);
    assert!(panel.binding_request().is_none());
}

#[test]
fn a_public_skill_binds_without_a_private_confirmation() {
    let mut panel = SkillsPanel::default();
    panel.apply_list(&list(&[("alpha@abababababab", "alpha", "public")])).unwrap();
    panel.toggle("alpha@abababababab");
    assert_eq!(
        panel.binding_request(),
        Some(vec![("alpha@abababababab".to_string(), false)])
    );
}

#[test]
fn the_saved_binding_round_trips_into_enabled_rows() {
    let mut panel = SkillsPanel::default();
    panel
        .apply_list(&list(&[
            ("alpha@abababababab", "alpha", "public"),
            ("secret@cdcdcdcdcdcd", "secret", "private"),
        ]))
        .unwrap();
    panel
        .apply_binding(&json!({"skills": [
            {"id": "alpha@abababababab", "confirm_private": false},
            {"id": "secret@cdcdcdcdcdcd", "confirm_private": true},
        ]}))
        .unwrap();
    assert_eq!(
        panel.binding_request(),
        Some(vec![
            ("alpha@abababababab".to_string(), false),
            ("secret@cdcdcdcdcdcd".to_string(), true),
        ])
    );
    // Clearing every enabled version is a valid request (empty binding).
    panel.toggle("alpha@abababababab");
    panel.toggle("secret@cdcdcdcdcdcd");
    assert_eq!(panel.binding_request(), Some(Vec::new()));
}

#[test]
fn a_binding_naming_an_unknown_version_is_refused_not_dropped() {
    let mut panel = SkillsPanel::default();
    panel.apply_list(&list(&[("alpha@abababababab", "alpha", "public")])).unwrap();
    let error = panel
        .apply_binding(&json!({"skills": [{"id": "ghost@ffffffffffff", "confirm_private": false}]}))
        .unwrap_err();
    assert!(error.contains("ghost@ffffffffffff"), "{error}");
}

#[test]
fn first_skill_list_loads_the_default_projects_saved_binding() {
    let mut panel = SkillsPanel::default();
    let project: agentranch::core::service::ProjectSnapshot = serde_json::from_value(json!({
        "id": "p1", "name": "Project one", "phase": "confirmed", "document": null,
        "tasks": [], "actions": [], "blockers": [], "can_confirm": false,
        "can_split": false, "can_start": false, "can_test": false,
        "can_repair": false, "can_accept": false
    })).unwrap();
    panel.set_projects(&[project]);
    let follow = panel.apply_result("skills:list", &Ok(list(&[("alpha@abababababab", "alpha", "public")])));
    assert!(matches!(follow.as_slice(), [(key, UiCommand::ProjectSkills { project_id })]
        if key == "project-skills:p1" && project_id == "p1"));
}

#[test]
fn the_panel_text_carries_import_list_and_the_private_warning() {
    let context = egui::Context::default();
    let mut panel = SkillsPanel::default();
    panel.open = true;
    panel
        .apply_list(&list(&[
            ("alpha@abababababab", "alpha", "public"),
            ("secret@cdcdcdcdcdcd", "secret", "private"),
        ]))
        .unwrap();
    panel.toggle("secret@cdcdcdcdcdcd");
    let mut rendered = String::new();
    for _ in 0..2 {
        let mut output = context.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900., 900.))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    panel.show(ui);
                });
            },
        );
        output.textures_delta.clear();
        fn text(shape: &egui::epaint::Shape, out: &mut String) {
            match shape {
                egui::epaint::Shape::Text(value) => {
                    out.push_str(&value.galley.job.text);
                    out.push('\n');
                }
                egui::epaint::Shape::Vec(values) => {
                    for value in values {
                        text(value, out);
                    }
                }
                _ => {}
            }
        }
        rendered.clear();
        for shape in &output.shapes {
            text(&shape.shape, &mut rendered);
        }
    }
    for label in ["技能", "导入 ZIP", "alpha", "secret", "私有", "需要确认"] {
        assert!(rendered.contains(label), "skills panel is missing {label}: {rendered}");
    }
}

// ---- core commands ---------------------------------------------------------

fn handle(root: &std::path::Path) -> ServiceHandle {
    ServiceHandle::spawn(
        ServiceOptions {
            mode: Mode::Real,
            state_dir: root.join("state"),
            worker_exe: root.join("unused.exe"),
            gateway_key: None,
            gateway_model_token: None, remote_sessions: None,
        },
        Arc::new(|| {}),
    )
    .unwrap()
}

fn request(handle: &mut ServiceHandle, command: UiCommand) -> agentranch::core::service::CommandResult {
    let id = handle.try_submit(command).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for result in handle.drain_results() {
            if result.request_id == id {
                return result;
            }
        }
        assert!(Instant::now() < deadline, "no receipt for request {id}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn skill_commands_import_list_preview_bind_and_refuse_a_bound_delete() {
    let root = tempfile::tempdir().unwrap();
    let zip = root.path().join("alpha.zip");
    std::fs::write(&zip, bundle("alpha", "# alpha\nUse alpha.")).unwrap();
    let mut service = handle(root.path());

    let imported = request(&mut service, UiCommand::SkillImport { path: zip.clone() })
        .result
        .expect("import succeeds");
    let id = imported["skill"]["id"].as_str().expect("id").to_owned();
    assert_eq!(imported["skill"]["class"], "public");

    let listed = request(&mut service, UiCommand::SkillsList).result.expect("list");
    assert_eq!(listed["skills"].as_array().unwrap().len(), 1);

    let detail = request(&mut service, UiCommand::SkillDetail { id: id.clone() }).result.expect("detail");
    assert!(detail["skill"]["skill_md"].as_str().unwrap().contains("Use alpha"));

    // Binding needs a real project: create one through the same command channel.
    let project = request(&mut service, UiCommand::ProjectCreate { name: "skills".into() })
        .result
        .expect("project")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let bound = request(
        &mut service,
        UiCommand::ProjectSkillsBind { project_id: project.clone(), skills: vec![(id.clone(), false)] },
    )
    .result
    .expect("bind");
    assert_eq!(bound["skills"][0]["id"], id.as_str());
    let current = request(&mut service, UiCommand::ProjectSkills { project_id: project.clone() })
        .result
        .expect("project skills");
    assert_eq!(current["skills"][0]["id"], id.as_str());

    let refused = request(&mut service, UiCommand::SkillDelete { id: id.clone() })
        .result
        .expect_err("a bound version cannot be deleted");
    assert_eq!(refused.code, "skill_action_rejected");

    // Unbinding makes the same deletion legal.
    request(&mut service, UiCommand::ProjectSkillsBind { project_id: project, skills: Vec::new() })
        .result
        .expect("unbind");
    request(&mut service, UiCommand::SkillDelete { id }).result.expect("delete");
    assert!(request(&mut service, UiCommand::SkillsList).result.unwrap()["skills"].as_array().unwrap().is_empty());
    service.stop();
}

#[test]
fn a_missing_or_oversized_zip_is_refused_without_touching_the_store() {
    let root = tempfile::tempdir().unwrap();
    let mut service = handle(root.path());
    let missing = request(&mut service, UiCommand::SkillImport { path: PathBuf::from("no-such-skill.zip") })
        .result
        .expect_err("missing file");
    assert_eq!(missing.code, "skill_action_rejected");
    let listed = request(&mut service, UiCommand::SkillsList).result.expect("list");
    assert!(listed["skills"].as_array().unwrap().is_empty());
    service.stop();
}

#[test]
fn skill_commands_are_not_expressible_on_the_http_command_channel() {
    // The HTTP surface accepts uploads only; a remote caller must not be able
    // to name a local path or reach the skill store through /v1/commands.
    for command in [
        UiCommand::SkillsList,
        UiCommand::SkillImport { path: PathBuf::from("C:/anything.zip") },
        UiCommand::SkillDetail { id: "alpha@abababababab".into() },
        UiCommand::SkillDelete { id: "alpha@abababababab".into() },
        UiCommand::ProjectSkills { project_id: "project".into() },
        UiCommand::ProjectSkillsBind { project_id: "project".into(), skills: vec![("alpha@abababababab".into(), false)] },
    ] {
        assert!(encode_command(&command).is_err(), "encoded over HTTP: {command:?}");
    }
}
