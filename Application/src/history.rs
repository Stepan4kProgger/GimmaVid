//! Persistent download history.
//! Writes are atomic (temp + fsync + rename); the file is read lazily at startup.
use std::cell::Cell;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::{config, state::DownloadState, util};

#[derive(Default)]
pub struct History {
    pub items: Vec<DownloadState>,
    /// Set by `load` when the file could not be READ for a real reason
    /// (anything but "absent"): the file on disk may still hold data the
    /// memory does not know about (a transient lock / permission /
    /// antivirus hiccup at startup). The first `save` copies the current
    /// file to `<name>.bak` BEFORE overwriting it, so a transient startup
    /// error cannot destroy the real history (plan B3). The flag is
    /// cleared after that backup – later saves must not overwrite the
    /// backup with their own data. `Cell` so `save` stays `&self`; every
    /// save goes through the `HistoryService` mutex, so there is no
    /// concurrent access to the flag.
    load_failed: Cell<bool>,
}

impl History {
    /// History with the given items and a clean load state (test
    /// constructor – production code goes through `load`).
    #[cfg(test)]
    pub fn with_items(items: Vec<DownloadState>) -> Self {
        Self {
            items,
            load_failed: Cell::new(false),
        }
    }

    pub fn load() -> Self {
        Self::load_from(&config::history_path())
    }

    fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(json) => {
                let items: Vec<DownloadState> = serde_json::from_str(&json).unwrap_or_else(|e| {
                    tracing::warn!("history parse error: {e}; starting empty");
                    Vec::new()
                });
                // A parse error does NOT set the backup flag: the file on
                // disk is already garbage JSON – there is no real history
                // to preserve (plan B3 covers read errors only).
                Self {
                    items,
                    load_failed: Cell::new(false),
                }
            }
            // Plan B3: "absent" is the normal first launch – stay silent.
            // Anything else (lock / permission / antivirus) must NOT be
            // swallowed: memory starts empty while the file on disk may
            // still hold the real history, and the first save would
            // overwrite it. Warn and set the backup flag – `save_to` keeps
            // a `.bak` copy before the first write.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!(
                    "history read failed ({}): {e}; starting empty – \
                     file will be kept as .bak before the first save",
                    path.display()
                );
                Self {
                    items: Vec::new(),
                    load_failed: Cell::new(true),
                }
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&config::history_path())
    }

    /// Write to an explicit path. Production [`History::save`] passes
    /// `config::history_path()`; the injected-path form exists so tests
    /// can exercise the disk side against a sandbox file (plans B2/B3).
    pub(crate) fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if self.load_failed.get() {
            // Best-effort preservation of the unreadable file before the
            // first overwrite (plan B3). The flag is cleared
            // unconditionally: repeating the backup on every later save
            // would only spam the log – the warn above already surfaced
            // the failure.
            self.load_failed.set(false);
            let bak = bak_path(path);
            match std::fs::copy(path, &bak) {
                Ok(_) => tracing::warn!("history: original file kept as {}", bak.display()),
                Err(e) => tracing::warn!("history: failed to keep backup {}: {e}", bak.display()),
            }
        }
        let json = serde_json::to_string_pretty(&self.items)?;
        util::atomic_write(path, json.as_bytes())
    }
}

/// `<name>.bak` next to the target (`download-history.json` →
/// `download-history.json.bak`).
fn bak_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(".bak");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Plan B3: "absent" is the normal first launch – default history,
    /// NO backup flag (nothing to preserve).
    #[test]
    fn load_from_missing_file_is_silent_default() {
        let dir = tmp_dir("gimma-vid-history-b3-missing");
        let h = History::load_from(&dir.join("no-such.json"));
        assert!(h.items.is_empty());
        assert!(!h.load_failed.get());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Plan B3: a REAL read error must not be swallowed silently. Here the
    /// path is a DIRECTORY – `read_to_string` fails on every platform –
    /// and the backup flag is set so the first save keeps a `.bak` copy.
    #[test]
    fn load_from_read_error_sets_backup_flag() {
        let dir = tmp_dir("gimma-vid-history-b3-error");
        let as_dir = dir.join("history.json");
        std::fs::create_dir(&as_dir).unwrap();
        let h = History::load_from(&as_dir);
        assert!(h.items.is_empty());
        assert!(h.load_failed.get());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A corrupt file starts empty but WITHOUT the backup flag – the
    /// on-disk content is already garbage JSON, there is no real history
    /// to preserve.
    #[test]
    fn load_from_corrupt_json_has_no_backup_flag() {
        let dir = tmp_dir("gimma-vid-history-b3-corrupt");
        let path = dir.join("history.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let h = History::load_from(&path);
        assert!(h.items.is_empty());
        assert!(!h.load_failed.get());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Plan B3: the first save after a failed load copies the file to
    /// `.bak` and clears the flag; later saves do NOT touch the backup
    /// (it must keep the original data, not be overwritten by our own
    /// writes).
    #[test]
    fn save_after_failed_load_keeps_bak_once() {
        let dir = tmp_dir("gimma-vid-history-b3-bak");
        let path = dir.join("history.json");
        // Simulate: the load failed (flag set) while the file on disk
        // still holds real data.
        std::fs::write(&path, b"real data").unwrap();
        let h = History {
            items: Vec::new(),
            load_failed: Cell::new(true),
        };
        h.save_to(&path).unwrap();
        assert_eq!(
            std::fs::read(dir.join("history.json.bak")).unwrap(),
            b"real data"
        );
        assert!(!h.load_failed.get(), "flag must be cleared after backup");
        // A second save overwrites the target but leaves the backup alone.
        h.save_to(&path).unwrap();
        assert_eq!(
            std::fs::read(dir.join("history.json.bak")).unwrap(),
            b"real data"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
