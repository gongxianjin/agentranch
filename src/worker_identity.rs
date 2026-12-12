use std::{path::{Path, PathBuf}, process::Command};
use anyhow::ensure;
use serde_json::Value;

const WORKER_BINARY: &str = if cfg!(windows) { "aw-cli.exe" } else { "aw-cli" };

pub fn worker_executable(executable: &Path) -> anyhow::Result<PathBuf> {
    let parent = executable.parent().ok_or_else(|| anyhow::anyhow!("application executable has no parent directory"))?;
    Ok(parent.join(WORKER_BINARY))
}

pub fn validate_worker(worker_exe: &Path) -> anyhow::Result<()> {
    ensure!(worker_exe.is_file(), "sibling worker executable is missing");
    let mut command = Command::new(worker_exe);
    command.arg("--identity");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The Manager is a GUI-subsystem process; without this flag the
        // console worker opens its own empty console window for the probe.
        command.creation_flags(0x08000000);
    }
    let output = command.output()
        .map_err(|_| anyhow::anyhow!("sibling worker identity could not be read"))?;
    ensure!(output.status.success(), "sibling worker identity could not be read");
    let actual: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| anyhow::anyhow!("sibling worker identity mismatch"))?;
    let expected = serde_json::json!({
        "binary": WORKER_BINARY.trim_end_matches(".exe"),
        "package": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
    });
    ensure!(actual == expected, "sibling worker identity mismatch");
    Ok(())
}
