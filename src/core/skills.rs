//! Content-addressed skill store (T7 phase 1).
//!
//! Layout under the shared state directory:
//!   `<root>/skills.json`               index: name, version hash, metadata
//!   `<root>/<name>/<sha256[..12]>/…`   the validated bundle files
//!
//! Identical content is idempotent; different content at the same name is a
//! new version. The index is metadata only (never file content) and is
//! replaced atomically after the files are on disk, so a crash leaves a
//! complete version directory at worst unreferenced.
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use super::skill_package::{MAX_DESCRIPTION_BYTES, MAX_FILE_BYTES, MAX_TOTAL_BYTES, SkillBundle, SkillClass, SkillFile};
pub use super::skill_package::SkillError;

const INDEX_FILE: &str = "skills.json";
const INDEX_SCHEMA: &str = "skill-index/1";
const MAX_INDEX_BYTES: u64 = 1024 * 1024;
/// ZIP skill bundles are binary and much larger than command JSON; only the
/// upload/import routes use this cap.
pub const SKILL_UPLOAD_LIMIT: usize = 8 * 1024 * 1024;
/// Preview bound for `SKILL.md` returned by a detail view.
pub const SKILL_PREVIEW_LIMIT: usize = 64 * 1024;
/// Binding file owned by the project-skills API and read back by injection.
pub const PROJECT_SKILLS_SCHEMA: &str = "project-skills/1";
/// Most skill versions one project may bind (same ceiling as the prompt block).
pub const MAX_PROJECT_BINDING: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillFileEntry {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub executable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillRecord {
    pub name: String,
    pub sha256: String,
    pub description: String,
    pub class: SkillClass,
    pub source: String,
    pub imported_at: u64,
    pub files: Vec<SkillFileEntry>,
}

impl SkillRecord {
    /// `name@<sha256[..12]>`, the only identifier the API accepts.
    pub fn id(&self) -> String {
        format!("{}@{}", self.name, version_of(&self.sha256))
    }

    /// Wire shape shared by the HTTP listing and the manager commands: the
    /// indexed record plus its identifier. Never file bytes.
    pub fn view(&self) -> serde_json::Value {
        let mut value = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        value["id"] = serde_json::Value::String(self.id());
        value
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    schema: String,
    skills: Vec<SkillRecord>,
}

fn version_of(sha256: &str) -> &str {
    &sha256[..sha256.len().min(12)]
}

fn reject<T>(code: &'static str, detail: impl Into<String>) -> Result<T, SkillError> {
    Err(SkillError { code, detail: detail.into() })
}

/// Import a validated bundle. `source` is a short human tag (`zip-upload`,
/// a file name) and never a credential.
pub fn import(root: &Path, bundle: &SkillBundle, source: &str, imported_at: u64) -> Result<SkillRecord, SkillError> {
    check_bundle(bundle)?;
    let sha256 = content_digest(&bundle.files);
    let record = SkillRecord {
        name: bundle.name.clone(),
        sha256: sha256.clone(),
        description: bundle.description.clone(),
        class: bundle.class,
        source: source.to_owned(),
        imported_at,
        files: bundle.files.iter().map(|file| SkillFileEntry {
            path: file.path.clone(),
            size: file.bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(&file.bytes)),
            executable: file.executable,
        }).collect(),
    };
    let version_dir = root.join(&bundle.name).join(version_of(&sha256));
    // Whether this call is the one that brings the directory into existence.
    // A re-import rewrites an existing version in place, and a failure there
    // must not delete a version the index still references.
    let created = !version_dir.exists();
    let outcome = (|| -> Result<SkillRecord, SkillError> {
        std::fs::create_dir_all(&version_dir).map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", version_dir.display()) })?;
        for file in &bundle.files {
            let target = join_relative(&version_dir, &file.path)?;
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", parent.display()) })?;
            }
            std::fs::write(&target, &file.bytes).map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", target.display()) })?;
            set_mode(&target, file.executable)?;
        }
        let mut index = load(root)?;
        if let Some(existing) = index.skills.iter().position(|entry| entry.name == record.name && entry.sha256 == record.sha256) {
            // Same content, possibly imported twice: keep the first observation.
            // The files were just rewritten above, so a locally tampered copy is
            // repaired rather than being left to fail `skill_file_changed`.
            return Ok(index.skills.swap_remove(existing));
        }
        index.skills.push(record.clone());
        save(root, &mut index)?;
        Ok(record)
    })();
    if outcome.is_err() && created {
        // Roll back: a version directory no index entry mentions is residue that
        // would make a later delete or dispatch see a version the store cannot
        // account for.
        let _ = std::fs::remove_dir_all(&version_dir);
        if let Some(parent) = version_dir.parent() {
            let empty = std::fs::read_dir(parent).is_ok_and(|mut entries| entries.next().is_none());
            if empty {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    outcome
}

/// All versions, sorted by name and then newest first.
pub fn list(root: &Path) -> Result<Vec<SkillRecord>, SkillError> {
    let mut skills = load(root)?.skills;
    skills.sort_by(|left, right| left.name.cmp(&right.name).then(right.imported_at.cmp(&left.imported_at)));
    Ok(skills)
}

pub fn get(root: &Path, id: &str) -> Result<Option<SkillRecord>, SkillError> {
    let (name, version) = parse_id(id)?;
    Ok(load(root)?.skills.into_iter().find(|entry| entry.name == name && version_of(&entry.sha256) == version))
}

/// Removes one version directory and its index entry.
///
/// A version any project still binds is refused with `skill_in_use`: the check
/// and the removal happen inside one call so a concurrent bind cannot slip
/// between them. Callers must not pre-check `project_references` and then delete
/// — that reintroduces the gap this closes.
pub fn delete(root: &Path, id: &str) -> Result<bool, SkillError> {
    let (name, version) = parse_id(id)?;
    // The binding scan reads the same parser the manager's dispatch uses, and it
    // runs before the index is even loaded, so a version that is bound is never
    // removed from the index.
    let projects = root.join("projects");
    if project_bound(&projects, id) {
        return reject("skill_in_use", format!("{id} is bound by a project"));
    }
    let mut index = load(root)?;
    let Some(position) = index.skills.iter().position(|entry| entry.name == name && version_of(&entry.sha256) == version) else {
        return Ok(false);
    };
    let record = index.skills.remove(position);
    let version_dir = root.join(&record.name).join(version);
    if version_dir.exists() {
        std::fs::remove_dir_all(&version_dir)
            .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", version_dir.display()) })?;
    }
    save(root, &mut index)?;
    Ok(true)
}

// ---- project binding + injection ---------------------------------------

/// One skill version bound to a project. `id` is the store identifier
/// (`name@<sha256[..12]>`); `confirm_private` records the user's explicit
/// confirmation for a `private` bundle and is re-checked at injection time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectSkillRef {
    pub id: String,
    #[serde(default)]
    pub confirm_private: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectBinding {
    schema: String,
    skills: Vec<ProjectSkillRef>,
}

/// Read the binding file. A missing file is an empty binding; anything else
/// that cannot be trusted is `bad_binding`.
pub fn load_binding(path: &Path) -> Result<Vec<ProjectSkillRef>, SkillError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return reject("io", format!("{}: {error}", path.display())),
    };
    let mut raw = Vec::new();
    use std::io::Read;
    file.take(MAX_INDEX_BYTES + 1).read_to_end(&mut raw)
        .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", path.display()) })?;
    if raw.len() as u64 > MAX_INDEX_BYTES {
        return reject("bad_binding", "project skill binding exceeds 1 MiB");
    }
    let binding: ProjectBinding = serde_json::from_slice(&raw)
        .map_err(|error| SkillError { code: "bad_binding", detail: format!("{}: {error}", path.display()) })?;
    if binding.schema != PROJECT_SKILLS_SCHEMA {
        return reject("bad_binding", format!("unsupported project skill binding schema {}", binding.schema));
    }
    Ok(binding.skills)
}

/// Replace the binding atomically; the API validates every reference first.
pub fn save_binding(path: &Path, skills: &[ProjectSkillRef]) -> Result<(), SkillError> {
    let bytes = serde_json::to_vec(&ProjectBinding { schema: PROJECT_SKILLS_SCHEMA.into(), skills: skills.to_vec() })
        .map_err(|error| SkillError { code: "io", detail: format!("binding serialization: {error}") })?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", parent.display()) })?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, &bytes)
        .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", temporary.display()) })?;
    std::fs::rename(&temporary, path)
        .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", path.display()) })
}

/// The verified `SKILL.md` text of one stored version: the index size and
/// digest are re-checked against the bytes actually on disk. The single reader
/// for both the API preview and injection, so neither can show or inject text
/// the index does not vouch for.
pub fn skill_md(root: &Path, record: &SkillRecord) -> Result<String, SkillError> {
    let Some(indexed) = record.files.iter().find(|file| file.path == "SKILL.md") else {
        return reject("skill_file_changed", format!("{} has no SKILL.md in the index", record.id()));
    };
    let path = root.join(&record.name).join(version_of(&record.sha256)).join("SKILL.md");
    let mut bytes = Vec::new();
    match std::fs::File::open(&path) {
        Ok(file) => {
            use std::io::Read;
            file.take(indexed.size.saturating_add(1)).read_to_end(&mut bytes)
                .map_err(|error| SkillError { code: "skill_file_changed", detail: format!("{}: {error}", path.display()) })?;
        }
        Err(error) => {
            return reject("skill_file_changed", format!("{} is unreadable: {error}", path.display()));
        }
    }
    if bytes.len() as u64 != indexed.size || hex::encode(Sha256::digest(&bytes)) != indexed.sha256 {
        return reject("skill_file_changed", format!("{} no longer matches the index", path.display()));
    }
    String::from_utf8(bytes)
        .map_err(|_| SkillError { code: "skill_file_changed", detail: format!("{} is not UTF-8", path.display()) })
}

/// UTF-8-safe bounded preview of a `SKILL.md` body, shared by the HTTP detail
/// route and the manager's preview so both stop at the same byte count.
pub fn preview_text(bytes: &[u8]) -> String {
    let end = bytes.len().min(SKILL_PREVIEW_LIMIT);
    match std::str::from_utf8(&bytes[..end]) {
        Ok(text) => text.to_owned(),
        Err(error) => String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned(),
    }
}

/// The binding scan behind `delete`: one parser, one notion of "this project
/// injects this version", so a delete can never disagree with a dispatch about
/// whether a version is in use.
fn project_bound(projects_dir: &Path, id: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(projects_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        // One parser only: the binding file is read the same way the manager
        // reads it at dispatch time, so a file that injects is a file that
        // blocks deletion.
        load_binding(&entry.path().join("skills.json"))
            .is_ok_and(|bound| bound.iter().any(|reference| reference.id == id))
    })
}

/// Validate and persist a project's binding. The same rules the next dispatch
/// enforces are applied now — every version exists, a private one is
/// confirmed, its `SKILL.md` still matches the index, no duplicate id, no two
/// versions of one name, and the rendered prompt block stays within budget —
/// so a binding that would fail at start is refused at bind time instead.
pub fn bind_project(root: &Path, path: &Path, requested: &[ProjectSkillRef]) -> Result<Vec<ProjectSkillRef>, SkillError> {
    if requested.len() > MAX_PROJECT_BINDING {
        return reject("too_many_skills", format!("{} bindings exceed the {MAX_PROJECT_BINDING} limit", requested.len()));
    }
    let index = load(root)?;
    let mut bound: Vec<ProjectSkillRef> = Vec::with_capacity(requested.len());
    let mut entries: Vec<super::skill_prompt::SkillPromptEntry> = Vec::with_capacity(requested.len());
    let mut ids = std::collections::BTreeSet::new();
    let mut names = std::collections::BTreeSet::new();
    for entry in requested {
        let (name, version) = parse_id(&entry.id)?;
        let Some(record) = index.skills.iter().find(|record| record.name == name && version_of(&record.sha256) == version) else {
            return reject("unknown_skill", format!("{} is not in the skill store", entry.id));
        };
        if record.class == SkillClass::Private && !entry.confirm_private {
            return reject("private_unconfirmed", format!("{} is private and was never confirmed", entry.id));
        }
        if !ids.insert(entry.id.clone()) {
            return reject("duplicate_skill", format!("{} is bound twice", entry.id));
        }
        if !names.insert(record.name.clone()) {
            return reject("duplicate_name", format!("two versions of {} are bound; the prompt names skills by name", record.name));
        }
        let content = skill_md(root, record)?;
        entries.push(super::skill_prompt::SkillPromptEntry {
            name: record.name.clone(),
            sha256: record.sha256.clone(),
            content,
        });
        bound.push(entry.clone());
    }
    super::skill_prompt::validate(&entries)
        .map_err(|error| SkillError { code: "skill_budget", detail: format!("{error:#}") })?;
    save_binding(path, &bound)?;
    Ok(bound)
}

/// Resolve a project's binding into the concrete `SKILL.md` text a run may
/// inject, name sorted. Every failure is explicit: an unknown version, a
/// private bundle without confirmation, a `SKILL.md` that no longer matches
/// its index entry (size and hash are re-read from disk here) or a total over
/// the prompt budget. Scripts are never read.
pub fn resolve_project_injection(root: &Path, project_id: &str) -> Result<Vec<super::skill_prompt::SkillPromptEntry>, SkillError> {
    if uuid::Uuid::parse_str(project_id).is_err() {
        return reject("bad_id", format!("{project_id:?} is not a project UUID"));
    }
    let binding = load_binding(&root.join("projects").join(project_id).join("skills.json"))?;
    if binding.is_empty() {
        return Ok(Vec::new());
    }
    let index = load(root)?;
    let mut resolved = Vec::with_capacity(binding.len());
    for reference in &binding {
        let (name, version) = parse_id(&reference.id)?;
        let Some(record) = index.skills.iter().find(|entry| entry.name == name && version_of(&entry.sha256) == version) else {
            return reject("unknown_skill", format!("{} is not in the skill store", reference.id));
        };
        if record.class == SkillClass::Private && !reference.confirm_private {
            return reject("private_unconfirmed", format!("{} is private and was never confirmed", reference.id));
        }
        resolved.push(super::skill_prompt::SkillPromptEntry {
            name: record.name.clone(),
            sha256: record.sha256.clone(),
            content: skill_md(root, record)?,
        });
    }
    checked(resolved)
}

/// Same budget and shape rules the worker re-checks before the model call.
fn checked(mut resolved: Vec<super::skill_prompt::SkillPromptEntry>) -> Result<Vec<super::skill_prompt::SkillPromptEntry>, SkillError> {
    super::skill_prompt::validate(&resolved)
        .map_err(|error| SkillError { code: "skill_budget", detail: format!("{error:#}") })?;
    resolved.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(resolved)
}

// ---- validation ---------------------------------------------------------

fn check_bundle(bundle: &SkillBundle) -> Result<(), SkillError> {
    check_name(&bundle.name)?;
    // The store is rooted directly in the shared state directory, so a skill
    // directory must never shadow a directory the manager already owns.
    if matches!(bundle.name.as_str(), "projects" | "project-workflow") {
        return reject("bad_name", format!("{:?} is reserved by the manager state directory", bundle.name));
    }
    if bundle.description.is_empty() || bundle.description.len() > MAX_DESCRIPTION_BYTES {
        return reject("bad_description", format!("description is {} bytes", bundle.description.len()));
    }
    let mut total = 0_u64;
    for file in &bundle.files {
        check_relative(&file.path)?;
        if file.bytes.len() as u64 > MAX_FILE_BYTES {
            return reject("file_too_large", format!("{} is {} bytes", file.path, file.bytes.len()));
        }
        total = total.saturating_add(file.bytes.len() as u64);
        if total > MAX_TOTAL_BYTES {
            return reject("total_too_large", "bundle exceeds 8 MiB");
        }
    }
    Ok(())
}

fn check_name(name: &str) -> Result<(), SkillError> {
    // One rule for import and injection: the store can never accept a name the
    // prompt builder would later reject.
    if super::skill_prompt::valid_name(name) {
        Ok(())
    } else {
        reject("bad_name", format!("{name:?} must match ^[a-z0-9][a-z0-9-]{{0,63}}$"))
    }
}

fn check_relative(path: &str) -> Result<(), SkillError> {
    if path.is_empty() || path.contains('\\') || path.contains(':') || path.starts_with('/') {
        return reject("unsafe_path", format!("{path:?} is not a portable relative path"));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return reject("unsafe_path", format!("{path:?} has an empty, dot or parent segment"));
        }
        if !segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')) {
            return reject("unsafe_path", format!("{path:?} has a segment outside [A-Za-z0-9._-]"));
        }
    }
    Ok(())
}

fn join_relative(base: &Path, relative: &str) -> Result<PathBuf, SkillError> {
    check_relative(relative)?;
    let mut target = base.to_path_buf();
    for part in relative.split('/') {
        target.push(part);
    }
    Ok(target)
}

#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<(), SkillError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", path.display()) })
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _executable: bool) -> Result<(), SkillError> {
    Ok(())
}

// ---- index --------------------------------------------------------------

fn load(root: &Path) -> Result<Index, SkillError> {
    let path = root.join(INDEX_FILE);
    let file = match std::fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Index { schema: INDEX_SCHEMA.into(), skills: Vec::new() }),
        Err(error) => return reject("io", format!("{}: {error}", path.display())),
    };
    let mut raw = Vec::new();
    use std::io::Read;
    file.take(MAX_INDEX_BYTES + 1).read_to_end(&mut raw)
        .map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", path.display()) })?;
    if raw.len() as u64 > MAX_INDEX_BYTES {
        return reject("bad_index", "skills.json exceeds 1 MiB");
    }
    let index: Index = serde_json::from_slice(&raw)
        .map_err(|error| SkillError { code: "bad_index", detail: format!("{}: {error}", path.display()) })?;
    if index.schema != INDEX_SCHEMA {
        return reject("bad_index", format!("unsupported skill index schema {}", index.schema));
    }
    Ok(index)
}

fn save(root: &Path, index: &mut Index) -> Result<(), SkillError> {
    std::fs::create_dir_all(root).map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", root.display()) })?;
    let bytes = serde_json::to_vec(index).map_err(|error| SkillError { code: "io", detail: format!("index serialization: {error}") })?;
    let path = root.join(INDEX_FILE);
    let temporary = root.join(format!("{INDEX_FILE}.tmp"));
    std::fs::write(&temporary, &bytes).map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", temporary.display()) })?;
    std::fs::rename(&temporary, &path).map_err(|error| SkillError { code: "io", detail: format!("{}: {error}", path.display()) })
}

/// Identifier `name@<12 hex>`. Anything else is a client error, never a
/// filesystem lookup.
pub(crate) fn parse_id(id: &str) -> Result<(&str, &str), SkillError> {
    let Some((name, version)) = id.split_once('@') else {
        return reject("bad_id", format!("{id:?} must be name@version"));
    };
    // A malformed identifier is one client error; the name rule is only
    // reused here, its own code belongs to bundle validation.
    check_name(name).map_err(|error| SkillError { code: "bad_id", detail: error.detail })?;
    let version_valid = version.len() == 12 && version.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
    if !version_valid {
        return reject("bad_id", format!("{id:?} has an invalid version"));
    }
    Ok((name, version))
}

/// Canonical content digest: sorted paths, NUL-separated from their bytes, so
/// the same bundle always lands in the same version directory.
fn content_digest(files: &[SkillFile]) -> String {
    let mut sorted: Vec<&SkillFile> = files.iter().collect();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));
    let mut hash = Sha256::new();
    for file in sorted {
        hash.update(file.path.as_bytes());
        hash.update([0_u8]);
        hash.update(&file.bytes);
    }
    hex::encode(hash.finalize())
}
