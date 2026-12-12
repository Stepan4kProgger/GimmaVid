use anyhow::{anyhow, Context, Result};
use fs2::FileExt;
use std::fs::File;
use std::path::Path;

/// Instance lock based on file locking (fs2).
/// Released automatically on process exit, including crashes.
pub struct InstanceLock {
    _file: File,
}

impl InstanceLock {
    /// `busy_message` — error text if the lock is already held by another process.
    pub fn acquire(path: &Path, busy_message: &str) -> Result<Self> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p)?;
        }
        let file = File::create(path)
            .with_context(|| format!("create lock {}", path.display()))?;
        file.try_lock_exclusive()
            .map_err(|_| anyhow!("{}", busy_message))?;
        Ok(Self { _file: file })
    }
}