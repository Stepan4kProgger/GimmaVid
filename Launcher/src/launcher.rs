use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;

/// Launches the app and exits the launcher immediately without waiting for it to close.
pub fn launch(exe_path: &Path) -> Result<()> {
    if !exe_path.exists() {
        bail!("Файл не найден: {}", exe_path.display());
    }
    let child = Command::new(exe_path)
        .spawn()
        .with_context(|| format!("не удалось запустить {}", exe_path.display()))?;
    tracing::info!("Spawned child PID={}", child.id());
    Ok(())
}