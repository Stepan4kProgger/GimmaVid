use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const APP_DIR: &str = "yt-dlp-downloader";

/// App data directory: next to the application .exe (portable mode,
/// 2026-12-08 — as in the Java build: the whole folder is
/// self-contained and can be moved or copied to another machine).
/// Fallback: `%APPDATA%\yt-dlp-downloader` if the exe path cannot be
/// determined.
pub fn app_dir() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    match exe_dir {
        Some(dir) => dir,
        None => dirs::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join(APP_DIR),
    }
}

/// The old location used before portable mode (2026-12-08).
fn legacy_appdata_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(APP_DIR)
}

pub fn config_path() -> PathBuf {
    app_dir().join("yt-dlp-config.json")
}

pub fn history_path() -> PathBuf {
    app_dir().join("download-history.json")
}

/// One-time migration: if the file lies in the current directory but not
/// yet in the new location — copy it (rename does not work across volumes)
/// and delete the old one, so there is no second source of truth.
fn migrate_legacy(target: &Path, file: &str) {
    if target.exists() {
        return;
    }
    if let Ok(cwd) = std::env::current_dir() {
        let old = cwd.join(file);
        if old.exists() {
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if std::fs::copy(&old, target).is_ok() {
                let _ = std::fs::remove_file(&old);
            }
        }
    }
}

/// One-time migration from the old `%APPDATA%\yt-dlp-downloader`
/// location: copy the file next to the .exe if it is not there yet.
/// Copy only — the old file stays in place as a backup.
fn migrate_from_appdata(target: &Path, file: &str) {
    if target.exists() {
        return;
    }
    let old = legacy_appdata_dir().join(file);
    if old.exists() {
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::copy(&old, target).is_err() {
            tracing::warn!("failed to migrate {old:?} -> {target:?}");
        }
    }
}

/// Called once at startup, before config/history are loaded.
pub fn migrate_legacy_files() {
    migrate_legacy(&config_path(), "yt-dlp-config.json");
    migrate_legacy(&history_path(), "download-history.json");
    migrate_from_appdata(&config_path(), "yt-dlp-config.json");
    migrate_from_appdata(&history_path(), "download-history.json");
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub directory: PathBuf,
    pub clear_history_on_startup: bool,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default = "default_compat")]
    pub compatibility_mode: bool,
    #[serde(default = "default_yt_dlp")]
    pub yt_dlp_path: PathBuf,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg_path: PathBuf,
    /// JS runtime for yt-dlp; node.exe is placed next to the app .exe,
    /// so the default is the bare name resolved by `which`.
    #[serde(default = "default_node")]
    pub node_path: PathBuf,
    #[serde(default = "default_max_filename")]
    pub max_filename_len: usize,
    /// Port of the local HTTP server for the browser extension (as in Java: 8080).
    #[serde(default = "default_server_port")]
    pub server_port: u16,
    #[serde(default = "default_server_enabled")]
    pub server_enabled: bool,
    /// UI theme: true — dark (default), false — light.
    #[serde(default = "default_dark_theme")]
    pub dark_theme: bool,
}

fn default_dark_theme() -> bool {
    true
}

/// Default quality is 360p: the target user picks it most often.
/// Existing configs are not touched (the value is already written to the file).
fn default_quality() -> String {
    "360".into()
}

/// H.264/AAC by default: maximum compatibility with old devices.
fn default_compat() -> bool {
    true
}

fn default_server_port() -> u16 {
    8080
}
fn default_server_enabled() -> bool {
    true
}

fn default_yt_dlp() -> PathBuf {
    "yt-dlp".into()
}
fn default_ffmpeg() -> PathBuf {
    "ffmpeg".into()
}
fn default_node() -> PathBuf {
    "node".into()
}
fn default_max_filename() -> usize {
    200
}

impl Default for Config {
    fn default() -> Self {
        Self {
            directory: dirs::download_dir()
                .unwrap_or_else(|| std::env::temp_dir().join("yt-dlp-downloads")),
            clear_history_on_startup: false,
            quality: default_quality(),
            compatibility_mode: default_compat(),
            yt_dlp_path: default_yt_dlp(),
            ffmpeg_path: default_ffmpeg(),
            node_path: default_node(),
            max_filename_len: default_max_filename(),
            server_port: default_server_port(),
            server_enabled: default_server_enabled(),
            dark_theme: default_dark_theme(),
        }
    }
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                tracing::warn!("config parse error: {e}; using defaults");
                let c = Self::default();
                if let Err(e) = c.save() {
                    tracing::warn!("config save error: {e}");
                }
                c
            }),
            Err(_) => {
                let c = Self::default();
                if let Err(e) = c.save() {
                    tracing::warn!("config save error: {e}");
                }
                c
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        crate::util::atomic_write(&path, json.as_bytes())
    }
}
