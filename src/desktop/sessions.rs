//! Remote-session helpers shared by the terminal page (P0→Task 4).
//!
//! The legacy "会话" page was replaced by the terminal page (2026-12-28,
//! remote-only ruling: all tasks run on workers; the local machine only
//! receives results). What survives here is the command-building and
//! known-hosts logic the terminal page reuses; the page UI itself moved to
//! `terminal_page.rs`.

use std::path::{Path, PathBuf};

use agentranch::core::service::AppSnapshot;

/// POSIX single-quote escaping for one prompt token.
pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Build a non-interactive simple-task command: run the template with the
/// quoted prompt inside the repo, then print a structured `git diff` region.
/// The template's exit code is captured into `agentranch_rc` and re-emitted
/// at the end so the wrap's `__AO_EXIT__` marker (and the helper's own exit)
/// carry the task's real exit; the completion gate reads the markers from
/// the output tail.
pub(crate) fn simple_task_command(directory: &str, template: &str, prompt: &str) -> Result<String, String> {
    if prompt.is_empty() { return Err("请填写任务描述".into()); }
    if prompt.len() > 8000 { return Err("任务描述过长（最多 8000 字节）".into()); }
    if prompt.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err("任务描述不能包含换行或控制字符".into());
    }
    if !template.contains("{prompt}") { return Err("命令模板必须包含 {prompt} 占位符".into()); }
    if directory.is_empty() { return Err("简单任务模式必须填写远端仓库目录".into()); }
    let command = template.replace("{prompt}", &shell_quote(prompt));
    Ok(format!(
        "cd '{directory}' && {command} ; agentranch_rc=$?; printf \"\\n__AO_DIFF_START__\\n\"; git -C '{directory}' --no-pager diff; c=$?; printf \"\\n__AO_DIFF_END__%s__\" \"$c\"; exit $agentranch_rc"
    ))
}

/// Prefer the provisioned gateway known_hosts; fall back to a local state file.
pub(crate) fn known_hosts_for(snapshot: &AppSnapshot, state_dir: &str) -> String {
    if let Some(gateway_path) = snapshot.provision_ledger.as_ref().and_then(|ledger| ledger.gateway_path.as_ref()) {
        if let Ok(raw) = std::fs::read_to_string(gateway_path) {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(known) = value.get("known_hosts").and_then(|value| value.as_str()) {
                    if Path::new(known).is_file() { return known.to_owned(); }
                }
            }
        }
    }
    let candidate = PathBuf::from(state_dir).join("known_hosts");
    candidate.is_file().then(|| candidate.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{shell_quote, simple_task_command};

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("it's ok"), "'it'\\''s ok'");
    }

    #[test]
    fn simple_task_command_quotes_prompt_and_appends_git_diff() {
        let command = simple_task_command("/home/dev/repo", "claude -p {prompt}", "修复 bug; rm -rf /").unwrap();
        assert!(command.starts_with("cd '/home/dev/repo' && claude -p '修复 bug; rm -rf /'"));
        assert!(command.contains("git -C '/home/dev/repo' --no-pager diff"));
        // Structured diff region markers (Task 7 completion gate reads these).
        assert!(command.contains("__AO_DIFF_START__"));
        assert!(command.contains("__AO_DIFF_END__%s__"));
        // The template's exit code is re-emitted at the end so the wrap's
        // __AO_EXIT__ marker carries the task's real exit.
        assert!(command.ends_with("; exit $agentranch_rc"));
        assert!(simple_task_command("/repo", "claude", "x").is_err());
        assert!(simple_task_command("/repo", "claude -p {prompt}", "a\nb").is_err());
        assert!(simple_task_command("", "claude -p {prompt}", "x").is_err());
    }
}
