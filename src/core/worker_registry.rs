//! Durable per-worker registration: one file per prepared machine under
//! `<state_dir>/workers/<worker_id>.json`. The registry is the restart-time
//! authority for which machines exist; the provisioning ledger stays a single
//! "last attempt" diagnostics record. Entries never carry secrets — only the
//! path of the worker's own gateway.json, which the manager opens at startup.
//!
//! Rulings (Task B4):
//! - Capacity counts every registry file, valid or not: a broken entry still
//!   occupies its machine slot until cleaned up by hand (宁留勿删).
//! - Replacement never deletes entries; `register` overwrites the same
//!   worker_id's file, so a failed re-provision leaves the old config on disk
//!   for the next recovery.
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Fleet size cap for v1: a fifth provision request is rejected explicitly.
pub const MAX_WORKERS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRegistration {
    pub gateway_config_path: PathBuf,
    pub artifact_sha256: String,
    pub host: String,
    pub registered_at: u64,
}

fn dir(state_dir: &Path) -> PathBuf { state_dir.join("workers") }

fn entry_path(state_dir: &Path, worker_id: &str) -> Result<PathBuf> {
    anyhow::ensure!(!worker_id.is_empty()
        && worker_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "worker id must be a plain token");
    Ok(dir(state_dir).join(format!("{worker_id}.json")))
}

/// Atomically writes (or overwrites) one worker's registration file.
pub fn register(state_dir: &Path, worker_id: &str, registration: &WorkerRegistration) -> Result<()> {
    let path = entry_path(state_dir, worker_id)?;
    std::fs::create_dir_all(path.parent().context("workers directory missing parent")?)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(registration)?)
        .with_context(|| format!("writing worker registration {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("publishing worker registration {}", path.display()))?;
    Ok(())
}

/// All registered worker ids, sorted; broken files keep their id so recovery
/// can report them instead of silently forgetting a machine.
pub fn ids(state_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir(state_dir)) else { return out };
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = file_name.strip_suffix(".json") else { continue };
        if name.is_empty() || name.ends_with(".tmp") { continue; }
        out.push(name.to_owned());
    }
    out.sort();
    out
}

/// The fleet size as the capacity guard sees it: every registry file counts.
pub fn count(state_dir: &Path) -> usize { ids(state_dir).len() }

pub fn load(state_dir: &Path, worker_id: &str) -> Result<WorkerRegistration> {
    let path = entry_path(state_dir, worker_id)?;
    let raw = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&raw).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_count_and_load_round_trip_and_skip_broken_entries() {
        let root = tempfile::tempdir().unwrap();
        let registration = WorkerRegistration {
            gateway_config_path: root.path().join("gateway.json"),
            artifact_sha256: "ab".repeat(32),
            host: "192.0.2.10".into(),
            registered_at: 100,
        };
        assert_eq!(count(root.path()), 0);
        register(root.path(), "worker-a", &registration).unwrap();
        register(root.path(), "worker-b", &registration).unwrap();
        assert_eq!(count(root.path()), 2);
        assert_eq!(ids(root.path()), vec!["worker-a".to_string(), "worker-b".to_string()]);
        assert_eq!(load(root.path(), "worker-a").unwrap(), registration);
        std::fs::write(root.path().join("workers").join("worker-c.json"), b"{broken").unwrap();
        assert_eq!(count(root.path()), 3, "a broken file still occupies a machine slot");
        assert!(load(root.path(), "worker-c").is_err());
        assert!(load(root.path(), "worker-missing").is_err());
        // Path-safety: a worker id must never escape the workers directory.
        assert!(register(root.path(), "../escape", &registration).is_err());
        assert!(register(root.path(), "", &registration).is_err());
    }
}
