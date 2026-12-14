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
    /// Download directory. The default comes from the Windows environment
    /// (the user's "Downloads" known folder) via `default_directory()` —
    /// never a hardcoded path. The serde default also covers configs that
    /// do not contain this field at all.
    #[serde(default = "default_directory")]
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
    /// JS runtime for yt-dlp (QuickJS-NG, `qjs.exe`); it is placed next to
    /// the app .exe, so the default is the bare name resolved by `which`.
    /// `alias = "node_path"` keeps old config files readable (the field
    /// was `node_path` before the node.exe → qjs migration, 2026-12-14).
    #[serde(default = "default_js_runtime", alias = "node_path")]
    pub js_runtime_path: PathBuf,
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
fn default_js_runtime() -> PathBuf {
    "qjs".into()
}
fn default_max_filename() -> usize {
    200
}

/// The download directory defaults to the OS environment's Downloads folder
/// (`dirs::download_dir()`), so every user gets the path configured in their
/// own Windows. Only if the known folder cannot be determined do we fall back
/// to a subfolder of the system temp directory.
fn default_directory() -> PathBuf {
    dirs::download_dir().unwrap_or_else(|| std::env::temp_dir().join("yt-dlp-downloads"))
}

impl Default for Config {
    fn default() -> Self {
        Self {
            directory: default_directory(),
            clear_history_on_startup: false,
            quality: default_quality(),
            compatibility_mode: default_compat(),
            yt_dlp_path: default_yt_dlp(),
            ffmpeg_path: default_ffmpeg(),
            js_runtime_path: default_js_runtime(),
            max_filename_len: default_max_filename(),
            server_port: default_server_port(),
            server_enabled: default_server_enabled(),
            dark_theme: default_dark_theme(),
        }
    }
}

/// Migration rule (node.exe → qjs, 2026-12-14): old configs may hold the
/// value "node" — that was the default before the migration. If the value
/// is exactly "node" AND qjs.exe lies next to the app .exe, switch to
/// "qjs" so the old config does not demand a missing node.exe. Any
/// explicitly configured path (anything else) is left untouched.
/// Returns true when the value was changed.
fn migrate_node_runtime(c: &mut Config) -> bool {
    if c.js_runtime_path.as_path() != Path::new("node") {
        return false;
    }
    if app_dir().join("qjs.exe").exists() {
        c.js_runtime_path = "qjs".into();
        tracing::info!("config migration: js runtime \"node\" -> \"qjs\" (qjs.exe found next to the .exe)");
        return true;
    }
    false
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => {
                let mut c = serde_json::from_str(&s).unwrap_or_else(|e| {
                    tracing::warn!("config parse error: {e}; using defaults");
                    let c = Self::default();
                    if let Err(e) = c.save() {
                        tracing::warn!("config save error: {e}");
                    }
                    c
                });
                // The defaults above are already "qjs"; migration only
                // matters for a file parsed successfully with "node" in it.
                if migrate_node_runtime(&mut c) {
                    if let Err(e) = c.save() {
                        tracing::warn!("config save error: {e}");
                    }
                }
                c
            }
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
