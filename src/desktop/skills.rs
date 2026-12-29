//! T7e: the manager's "技能" area. Import a ZIP, see what the store holds,
//! preview `SKILL.md`, and enable versions per project. A private version is
//! only bindable after an explicit second confirmation in its own row.
//!
//! This module is display state plus command emission only: the store, the
//! bundle rules and the injection budget all live in the core, and the panel
//! never reads file bytes itself. It also never runs a skill script — phase 1
//! injects instructions only (sandboxed execution is the separate T8 design).
use std::collections::BTreeSet;

use agentranch::core::service::{ProjectSnapshot, ServiceError, UiCommand};
use eframe::egui;
use serde_json::Value;
use super::theme;

/// One stored skill version as the list shows it. `private` is the only field
/// that gates a bind; `class` keeps the wire label for display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub sha256: String,
    pub class: String,
    pub private: bool,
}

#[derive(Default)]
pub struct SkillsPanel {
    pub open: bool,
    rows: Vec<SkillRow>,
    /// Versions ticked for the selected project.
    enabled: BTreeSet<String>,
    /// Versions the user explicitly confirmed although they are private.
    confirmed: BTreeSet<String>,
    /// `(id, SKILL.md preview)` of the last successful detail read.
    preview: Option<(String, String)>,
    pub notice: Option<String>,
    zip_path: String,
    projects: Vec<(String, String)>,
    project: Option<String>,
    binding_loaded: bool,
}

fn version_label(sha256: &str) -> &str {
    sha256.get(..12).unwrap_or(sha256)
}

fn field<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry.get(key).and_then(Value::as_str)
}

impl SkillsPanel {
    /// Project list for the binding selector, in snapshot order.
    pub fn set_projects(&mut self, projects: &[ProjectSnapshot]) {
        self.projects = projects.iter().map(|project| (project.id.clone(), project.name.clone())).collect();
        if self.project.as_ref().is_none_or(|id| !projects.iter().any(|project| &project.id == id)) {
            self.select_project(projects.first().map(|project| project.id.clone()));
        }
    }

    fn select_project(&mut self, project: Option<String>) {
        if self.project != project {
            self.project = project;
            self.enabled.clear();
            self.confirmed.clear();
            self.binding_loaded = false;
        }
    }

    fn read_selected_binding(&self) -> Option<(String, UiCommand)> {
        let project_id = self.project.clone()?;
        Some((format!("project-skills:{project_id}"), UiCommand::ProjectSkills { project_id }))
    }

    pub fn rows(&self) -> &[SkillRow] {
        &self.rows
    }

    pub fn apply_list(&mut self, value: &Value) -> Result<(), String> {
        let entries = value.get("skills").and_then(Value::as_array).ok_or("技能列表缺少 skills 数组")?;
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            rows.push(SkillRow {
                id: field(entry, "id").ok_or("技能缺少 id")?.to_owned(),
                name: field(entry, "name").ok_or("技能缺少 name")?.to_owned(),
                description: field(entry, "description").unwrap_or_default().to_owned(),
                sha256: field(entry, "sha256").unwrap_or_default().to_owned(),
                class: field(entry, "class").unwrap_or("public").to_owned(),
                private: field(entry, "class") == Some("private"),
            });
        }
        // A version no longer in the store must not stay ticked: a stale tick
        // would make the next save request name a version the store refuses.
        let ids: BTreeSet<&str> = rows.iter().map(|row| row.id.as_str()).collect();
        self.enabled.retain(|id| ids.contains(id.as_str()));
        self.confirmed.retain(|id| ids.contains(id.as_str()));
        if self.preview.as_ref().is_some_and(|(id, _)| !ids.contains(id.as_str())) {
            self.preview = None;
        }
        self.rows = rows;
        Ok(())
    }

    /// Replace the tick set from a saved binding. A binding naming a version
    /// the store no longer lists is refused whole — dropping it silently would
    /// save a binding different from the one the user is looking at.
    pub fn apply_binding(&mut self, value: &Value) -> Result<(), String> {
        let entries = value.get("skills").and_then(Value::as_array).ok_or("项目技能绑定缺少 skills 数组")?;
        let mut enabled = BTreeSet::new();
        let mut confirmed = BTreeSet::new();
        for entry in entries {
            let id = field(entry, "id").ok_or("技能绑定缺少 id")?;
            if !self.rows.iter().any(|row| row.id == id) {
                return Err(format!("技能绑定引用了未知版本 {id}"));
            }
            enabled.insert(id.to_owned());
            if entry.get("confirm_private").and_then(Value::as_bool).unwrap_or(false) {
                confirmed.insert(id.to_owned());
            }
        }
        self.enabled = enabled;
        self.confirmed = confirmed;
        self.binding_loaded = true;
        Ok(())
    }

    pub fn toggle(&mut self, id: &str) {
        if self.enabled.remove(id) {
            // Disabling a private skill withdraws its confirmation; enabling it
            // again needs a fresh explicit acknowledgement.
            self.confirmed.remove(id);
        } else {
            self.enabled.insert(id.to_owned());
        }
    }

    pub fn acknowledge_private(&mut self, id: &str, confirmed: bool) {
        if confirmed {
            self.confirmed.insert(id.to_owned());
        } else {
            self.confirmed.remove(id);
        }
    }

    /// The binding to request, in list order, or `None` while a ticked private
    /// version has no acknowledgement yet.
    pub fn binding_request(&self) -> Option<Vec<(String, bool)>> {
        if self.rows.iter().any(|row| row.private && self.enabled.contains(&row.id) && !self.confirmed.contains(&row.id)) {
            return None;
        }
        Some(
            self.rows
                .iter()
                .filter(|row| self.enabled.contains(&row.id))
                .map(|row| (row.id.clone(), row.private && self.confirmed.contains(&row.id)))
                .collect(),
        )
    }

    pub fn blocking_notice(&self) -> Option<String> {
        let blocked: Vec<&str> = self
            .rows
            .iter()
            .filter(|row| row.private && self.enabled.contains(&row.id) && !self.confirmed.contains(&row.id))
            .map(|row| row.name.as_str())
            .collect();
        (!blocked.is_empty()).then(|| format!("私有技能 {} 需要确认后才能启用", blocked.join("、")))
    }

    fn apply_detail(&mut self, value: &Value) {
        let id = value.pointer("/skill/id").and_then(Value::as_str);
        let text = value.pointer("/skill/skill_md").and_then(Value::as_str);
        if let (Some(id), Some(text)) = (id, text) {
            self.preview = Some((id.to_owned(), text.to_owned()));
        }
    }

    /// Route one command receipt back into panel state. Returns the follow-up
    /// commands the receipt implies (a list reload after import/delete, a
    /// binding reload after a save); the Workbench submits them.
    pub fn apply_result(&mut self, action: &str, result: &Result<Value, ServiceError>) -> Vec<(String, UiCommand)> {
        let mut follow = Vec::new();
        match result {
            Err(error) => self.notice = Some(format!("{}：{}", error.code, error.next_step)),
            Ok(value) => {
                if action == "skills:list" {
                    if let Err(error) = self.apply_list(value) {
                        self.notice = Some(error);
                    } else if !self.binding_loaded {
                        follow.extend(self.read_selected_binding());
                    }
                } else if action.starts_with("skills:detail:") {
                    self.apply_detail(value);
                } else if action.starts_with("skills:import") || action.starts_with("skills:delete") {
                    self.notice = Some(if action.starts_with("skills:import") {
                        match value.pointer("/skill/id").and_then(Value::as_str) {
                            Some(id) => format!("已导入 {id}"),
                            None => "已导入技能版本".into(),
                        }
                    } else {
                        "已删除技能版本".into()
                    });
                    follow.push(("skills:list".into(), UiCommand::SkillsList));
                } else if action.starts_with("project-skills:") && action.ends_with(":bind") {
                    self.notice = Some("项目技能绑定已保存；下次提交按此注入。".into());
                    follow.extend(self.read_selected_binding());
                } else if let Some(project) = action.strip_prefix("project-skills:") {
                    if self.project.as_deref() == Some(project) {
                        if let Err(error) = self.apply_binding(value) {
                            self.binding_loaded = false;
                            self.notice = Some(error);
                        }
                    }
                }
            }
        }
        follow
    }

    /// Render the area; returns commands to submit this frame.
    pub fn show(&mut self, ui: &mut egui::Ui) -> Vec<(String, UiCommand)> {
        let mut commands = Vec::new();
        ui.heading("技能");
        ui.small("导入 skill-hub 格式的 ZIP；这里只注入 SKILL.md 说明，脚本不会执行。");
        if let Some(notice) = &self.notice {
            ui.colored_label(theme::WARN, notice);
        }
        ui.horizontal(|ui| {
            ui.label("导入 ZIP");
            ui.add(egui::TextEdit::singleline(&mut self.zip_path).hint_text("选择或粘贴 .zip 路径").desired_width(320.)
                .id(egui::Id::new("skill-zip-input")).margin(egui::Margin::symmetric(12, 12)));
            if ui.button("选择 ZIP…").clicked() {
                if let Some(path) = pick_zip() {
                    self.zip_path = path.display().to_string();
                }
            }
            let ready = !self.zip_path.trim().is_empty();
            if ui.add_enabled(ready, egui::Button::new("导入")).clicked() {
                commands.push(("skills:import".into(), UiCommand::SkillImport { path: self.zip_path.trim().into() }));
            }
            if ui.button("刷新列表").clicked() {
                commands.push(("skills:list".into(), UiCommand::SkillsList));
            }
        });
        egui::ScrollArea::vertical().id_salt("skills-rows").max_height(260.).show(ui, |ui| {
            if self.rows.is_empty() {
                ui.small("技能库为空：导入一个符合 skill-hub 格式的 ZIP。");
            }
            for index in 0..self.rows.len() {
                let row = self.rows[index].clone();
                let mut enabled = self.enabled.contains(&row.id);
                let mut confirmed = self.confirmed.contains(&row.id);
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut enabled, &row.name).changed() {
                        self.toggle(&row.id);
                    }
                    ui.small(format!("{} · 版本 {} · {}", if row.private { "私有" } else { "公开" }, version_label(&row.sha256), row.class));
                    if ui.button("预览").clicked() {
                        commands.push((format!("skills:detail:{}", row.id), UiCommand::SkillDetail { id: row.id.clone() }));
                    }
                    if ui.button("删除").clicked() {
                        commands.push((format!("skills:delete:{}", row.id), UiCommand::SkillDelete { id: row.id.clone() }));
                    }
                });
                if !row.description.is_empty() {
                    ui.small(&row.description);
                }
                if enabled && row.private {
                    if ui.checkbox(&mut confirmed, "需要确认：我确认该私有技能仅在本机使用").changed() {
                        self.acknowledge_private(&row.id, confirmed);
                    }
                }
                if self.preview.as_ref().is_some_and(|(id, _)| id == &row.id) {
                    if let Some((_, text)) = self.preview.clone() {
                        egui::CollapsingHeader::new("SKILL.md 预览").default_open(true).show(ui, |ui| {
                            ui.monospace(text);
                        });
                    }
                }
                ui.separator();
            }
        });
        ui.separator();
        ui.strong("项目内启用");
        let projects = self.projects.clone();
        let current = self
            .project
            .as_ref()
            .and_then(|id| projects.iter().find(|(project, _)| project == id))
            .map(|(_, name)| name.clone())
            .unwrap_or_else(|| "未选择项目".into());
        ui.horizontal(|ui| {
            ui.label("项目");
            egui::ComboBox::from_id_salt("skills-project").selected_text(current).show_ui(ui, |ui| {
                for (id, name) in &projects {
                    let selected = self.project.as_deref() == Some(id.as_str());
                    if ui.selectable_label(selected, name).clicked() {
                        self.select_project(Some(id.clone()));
                        commands.extend(self.read_selected_binding());
                    }
                }
            });
        });
        if let Some(notice) = self.blocking_notice() {
            ui.colored_label(theme::WARN, notice);
        }
        let request = self.binding_request();
        let ready = self.binding_loaded && request.is_some() && self.project.is_some();
        let save = ui.add_enabled(ready, egui::Button::new("保存项目技能绑定")).clicked();
        if save {
            if let (Some(project), Some(skills)) = (self.project.clone(), request) {
                commands.push((format!("project-skills:{project}:bind"), UiCommand::ProjectSkillsBind { project_id: project, skills }));
            }
        }
        commands
    }
}

#[cfg(windows)]
fn pick_zip() -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::UI::Controls::Dialogs::{GetOpenFileNameW, OPENFILENAMEW, OFN_FILEMUSTEXIST, OFN_PATHMUSTEXIST, OFN_NOCHANGEDIR, OFN_DONTADDTORECENT};
    let mut file = vec![0u16; 32768];
    let filter: Vec<u16> = "技能包 (*.zip)\0*.zip\0\0".encode_utf16().collect();
    let title: Vec<u16> = "选择技能 ZIP（选择后仍需点击导入）\0".encode_utf16().collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: filter.as_ptr(),
        lpstrFile: file.as_mut_ptr(),
        nMaxFile: file.len() as u32,
        lpstrTitle: title.as_ptr(),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_DONTADDTORECENT,
        ..Default::default()
    };
    // Buffers outlive the synchronous native call, made only on the UI thread.
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 { return None; }
    let length = file.iter().position(|value| *value == 0)?;
    Some(std::ffi::OsString::from_wide(&file[..length]).into())
}

#[cfg(not(windows))]
fn pick_zip() -> Option<std::path::PathBuf> {
    None
}
