//! Persistent download history.
//! Writes are atomic (temp + fsync + rename); the file is read lazily at startup.
use anyhow::Result;

use crate::{config, state::DownloadState, util};

#[derive(Default)]
pub struct History {
    pub items: Vec<DownloadState>,
}

impl History {
    pub fn load() -> Self {
        match std::fs::read_to_string(config::history_path()) {
            Ok(json) => {
                let items: Vec<DownloadState> = serde_json::from_str(&json).unwrap_or_else(|e| {
                    tracing::warn!("history parse error: {e}; starting empty");
                    Vec::new()
                });
                Self { items }
            }
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = config::history_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&self.items)?;
        util::atomic_write(&path, json.as_bytes())
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}
