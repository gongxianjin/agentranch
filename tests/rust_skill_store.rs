//! Content-addressed skill store (T7 phase 1). A validated bundle is written
//! once under `<root>/<name>/<sha256[..12]>/` and listed in `skills.json`;
//! identical content is idempotent, different content at the same name is a
//! new version. Everything is plain files so the daemon and the desktop can
//! share one state directory.
use agentranch::core::skill_package::{SkillBundle, SkillClass, SkillFile};
use agentranch::core::skills;
use sha2::{Digest, Sha256};

fn bundle(name: &str, files: &[(&str, &str)]) -> SkillBundle {
    SkillBundle {
        name: name.into(),
        description: format!("{name} skill"),
        class: SkillClass::Public,
        files: files
            .iter()
            .map(|(path, content)| SkillFile { path: (*path).into(), bytes: content.as_bytes().to_vec(), executable: false })
            .collect(),
    }
}

fn root() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[test]
fn import_writes_the_bundle_and_an_index_entry() {
    let dir = root();
    let record = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo"), ("scripts/run.sh", "echo hi")]), "upload", 1_700_000_000).unwrap();
    assert_eq!(record.name, "demo");
    assert_eq!(record.class, SkillClass::Public);
    assert_eq!(record.sha256.len(), 64);
    let version = &record.sha256[..12];
    let skill_dir = dir.path().join("demo").join(version);
    assert_eq!(std::fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(), "# demo");
    assert_eq!(std::fs::read_to_string(skill_dir.join("scripts/run.sh")).unwrap(), "echo hi");
    // Index carries the version and re-reads from disk.
    let listed = skills::list(dir.path()).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], record);
    assert_eq!(skills::get(dir.path(), &format!("demo@{version}")).unwrap().unwrap(), record);
    // The record's file table matches the bytes on disk.
    let entry = record.files.iter().find(|file| file.path == "scripts/run.sh").unwrap();
    assert_eq!(entry.size, "echo hi".len() as u64);
    assert_eq!(entry.sha256, hex::encode(Sha256::digest(b"echo hi")));
}

#[test]
fn same_content_is_idempotent_and_changed_content_is_a_new_version() {
    let dir = root();
    let first = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 100).unwrap();
    let again = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 200).unwrap();
    assert_eq!(first, again, "identical content must not create a second version");
    assert_eq!(skills::list(dir.path()).unwrap().len(), 1);
    let changed = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo v2")]), "upload", 300).unwrap();
    assert_ne!(changed.sha256, first.sha256);
    assert_eq!(skills::list(dir.path()).unwrap().len(), 2);
    // Same name, two versions, listed newest first by import time.
    let listed = skills::list(dir.path()).unwrap();
    assert_eq!(listed[0].sha256, changed.sha256);
}

#[test]
fn class_and_source_are_preserved() {
    let dir = root();
    let mut secret = bundle("private-skill", &[("SKILL.md", "# p")]);
    secret.class = SkillClass::Private;
    let record = skills::import(dir.path(), &secret, "zip-upload", 42).unwrap();
    assert_eq!(record.class, SkillClass::Private);
    assert_eq!(record.source, "zip-upload");
    assert_eq!(skills::get(dir.path(), &record.id()).unwrap().unwrap().class, SkillClass::Private);
}

#[test]
fn delete_removes_the_version_and_reports_unknown_ids() {
    let dir = root();
    let record = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 1).unwrap();
    assert!(skills::delete(dir.path(), &record.id()).unwrap());
    assert!(skills::list(dir.path()).unwrap().is_empty());
    assert!(!dir.path().join("demo").join(&record.sha256[..12]).exists());
    assert!(!skills::delete(dir.path(), &record.id()).unwrap(), "a second delete is a no-op");
}

/// `delete` refuses a bound version by itself. The check cannot be separated
/// from the removal by a caller, so a bind that lands concurrently can never
/// leave a project pointing at a version the store removed underneath it.
#[test]
fn delete_refuses_a_version_any_project_binds() {
    let dir = root();
    let record = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 1).unwrap();
    let project = "11111111-1111-4111-8111-111111111111";
    let binding = dir.path().join("projects").join(project).join("skills.json");
    skills::save_binding(
        &binding,
        &[skills::ProjectSkillRef { id: record.id(), confirm_private: false }],
    )
    .unwrap();

    let error = skills::delete(dir.path(), &record.id()).unwrap_err();
    assert_eq!(error.code, "skill_in_use", "{error:?}");
    // Nothing was removed: the index, the directory, and the binding all survive.
    assert_eq!(skills::list(dir.path()).unwrap().len(), 1);
    assert!(dir.path().join("demo").join(&record.sha256[..12]).join("SKILL.md").is_file());
    assert_eq!(skills::load_binding(&binding).unwrap().len(), 1);

    // Once the binding is gone, the same delete succeeds.
    skills::save_binding(&binding, &[]).unwrap();
    assert!(skills::delete(dir.path(), &record.id()).unwrap());
}


#[test]
fn ids_never_escape_the_store_root() {
    let dir = root();
    for id in ["../escape", "demo@../../x", "demo", "demo@", "@/x", "demo@zzzz", "a/b@c"] {
        let error = skills::get(dir.path(), id).unwrap_err();
        assert_eq!(error.code, "bad_id", "{id} must be rejected");
        assert!(skills::delete(dir.path(), id).is_err(), "{id} must be rejected");
    }
    // Unknown but well-formed version is simply absent.
    assert!(skills::get(dir.path(), "demo@0123456789ab").unwrap().is_none());
}

#[test]
fn a_tampered_index_is_rejected_not_trusted() {
    let dir = root();
    std::fs::write(dir.path().join("skills.json"), b"{\"schema\":\"skill-index/1\",\"skills\":[],\"extra\":1}").unwrap();
    let error = skills::list(dir.path()).unwrap_err();
    assert_eq!(error.code, "bad_index", "{error:?}");
    std::fs::write(dir.path().join("skills.json"), b"not json").unwrap();
    assert_eq!(skills::list(dir.path()).unwrap_err().code, "bad_index");
    // A missing index is an empty store, not an error.
    std::fs::remove_file(dir.path().join("skills.json")).unwrap();
    assert!(skills::list(dir.path()).unwrap().is_empty());
}

#[test]
fn stored_records_round_trip_as_json() {
    let dir = root();
    let record = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 7).unwrap();
    let raw = std::fs::read_to_string(dir.path().join("skills.json")).unwrap();
    assert!(raw.contains("\"schema\":\"skill-index/1\""), "{raw}");
    assert!(raw.contains("\"name\":\"demo\""), "{raw}");
    assert!(!raw.contains("demo skill\n"), "index carries metadata only");
    assert_eq!(skills::list(dir.path()).unwrap(), vec![record]);
}

/// The store must refuse a bundle whose relative paths would escape the
/// version directory even if it somehow bypassed parse_zip.
#[test]
fn unsafe_relative_paths_are_refused_at_write_time() {
    let dir = root();
    let hostile = SkillBundle {
        name: "demo".into(),
        description: "d".into(),
        class: SkillClass::Public,
        files: vec![SkillFile { path: "../escape.md".into(), bytes: b"x".to_vec(), executable: false }],
    };
    let error = skills::import(dir.path(), &hostile, "upload", 1).unwrap_err();
    assert_eq!(error.code, "unsafe_path", "{error:?}");
    assert!(!dir.path().join("escape.md").exists());
}

#[test]
fn imported_file_modes_are_not_executable_by_default() {
    let dir = root();
    let record = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 1).unwrap();
    assert!(record.files.iter().all(|file: &skills::SkillFileEntry| !file.executable));
}

/// Re-importing identical bytes is not just a no-op on the index: it rewrites
/// the stored files, so a locally tampered `SKILL.md` is repaired back to the
/// content the index vouches for. Without that, the only way out of
/// `skill_file_changed` would be delete-and-reimport.
#[test]
fn reimport_repairs_a_tampered_file() {
    let dir = root();
    let record = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 1).unwrap();
    let stored = dir.path().join("demo").join(&record.sha256[..12]).join("SKILL.md");
    std::fs::write(&stored, "tampered\n").unwrap();
    // Preview now refuses, because the file no longer matches the index.
    let preview = skills::get(dir.path(), &record.id()).unwrap().unwrap();
    assert_eq!(skills::skill_md(dir.path(), &preview).unwrap_err().code, "skill_file_changed");

    let again = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 2).unwrap();
    assert_eq!(again.id(), record.id(), "same bytes must not create a new version");
    assert_eq!(std::fs::read_to_string(&stored).unwrap(), "# demo");
    // The verified reader accepts it again.
    assert_eq!(skills::skill_md(dir.path(), &again).unwrap(), "# demo");
}

/// An import that fails after the version directory is created must not leave
/// that directory behind: an on-disk version no index entry mentions is
/// exactly the residue that makes the next dispatch or delete behave oddly.
#[test]
fn a_failed_import_leaves_no_version_directory() {
    let dir = root();
    // A directory where the index file belongs makes the final save fail with
    // `io`, after the version files have already been written.
    std::fs::create_dir_all(dir.path().join("skills.json")).unwrap();
    let error = skills::import(dir.path(), &bundle("demo", &[("SKILL.md", "# demo")]), "upload", 1).unwrap_err();
    assert_eq!(error.code, "io", "{error:?}");
    assert!(
        !dir.path().join("demo").exists(),
        "the version directory must be rolled back when the index cannot record it"
    );
    // And the store reads back empty once the index is usable again.
    std::fs::remove_dir_all(dir.path().join("skills.json")).unwrap();
    assert!(skills::list(dir.path()).unwrap().is_empty());
}

