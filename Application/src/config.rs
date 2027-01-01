use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

const APP_DIR: &str = "yt-dlp-downloader";

/// App data directory: next to the application .exe (portable mode,
/// 2026-12-08 – as in the Java build: the whole folder is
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

/// Data directory inside the app folder: binaries (yt-dlp/ffmpeg/qjs),
/// config/history, the yt-dlp cache and all runtime files live in the
/// `bin\` subfolder, so the app root stays clean – only `gimma-vid.exe`
/// (plus the transient `.tmp`/`.old` self-replacement artifacts) is there.
pub fn bin_dir() -> PathBuf {
    app_dir().join("bin")
}

pub fn config_path() -> PathBuf {
    bin_dir().join("yt-dlp-config.json")
}

pub fn history_path() -> PathBuf {
    bin_dir().join("download-history.json")
}

/// One-time migration: if the file lies in the current directory but not
/// yet in the new location – copy it (rename does not work across volumes)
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
/// Copy only – the old file stays in place as a backup.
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

/// UI theme selection. `Auto` follows the Windows app theme setting
/// (`HKCU\...\Themes\Personalize\AppsUseLightTheme`, polled by the UI).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    Light,
    #[default]
    Dark,
    Auto,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    /// Download directory. The default comes from the Windows environment
    /// (the user's "Downloads" known folder) via `default_directory()` –
    /// never a hardcoded path. The serde default also covers configs that
    /// do not contain this field at all.
    #[serde(default = "default_directory")]
    pub directory: PathBuf,
    /// Clear the download history on every app start. Checkbox in
    /// «Расширенные настройки» → «Загрузки» → «История» (2026-12-27);
    /// the flag is applied in `main.rs` before the window opens.
    /// Default false; `#[serde(default)]` keeps hand-edited configs
    /// without this field loadable (they used to fail the whole parse).
    #[serde(default)]
    pub clear_history_on_startup: bool,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default = "default_compat")]
    pub compatibility_mode: bool,
    /// Audio-only download (music, podcasts): the video is not downloaded
    /// at all. Toggle in «Расширенные настройки» → «Видео» (2026-12-27).
    #[serde(default = "default_audio_only")]
    pub audio_only: bool,
    /// Target audio container for audio-only downloads: "m4a" (default –
    /// compatible, and usually no re-encoding when the source is already
    /// m4a/AAC) or "mp3" (plays everywhere, but ffmpeg conversion is
    /// always needed). Normalized to one of the two on load.
    #[serde(default = "default_audio_format")]
    pub audio_format: String,
    #[serde(default = "default_yt_dlp")]
    pub yt_dlp_path: PathBuf,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg_path: PathBuf,
    /// JS runtime for yt-dlp (QuickJS-NG, `qjs.exe`); it is placed in the
    /// `bin\` data folder, so the default is the bare name resolved by
    /// `which`. `alias = "node_path"` keeps old config files readable (the
    /// field was `node_path` before the node.exe → qjs migration,
    /// 2026-12-14).
    #[serde(default = "default_js_runtime", alias = "node_path")]
    pub js_runtime_path: PathBuf,
    #[serde(default = "default_max_filename")]
    pub max_filename_len: usize,
    /// Port of the local HTTP server for the browser extension (as in Java: 8080).
    #[serde(default = "default_server_port")]
    pub server_port: u16,
    #[serde(default = "default_server_enabled")]
    pub server_enabled: bool,
    /// UI theme: true – dark (default), false – light.
    /// LEGACY (before 2026-12-26): kept only so old config files deserialize;
    /// `theme_mode` takes precedence when set. New code reads
    /// `Config::active_theme_mode()`.
    #[serde(default = "default_dark_theme")]
    pub dark_theme: bool,
    /// UI theme mode (2026-12-26): Light / Dark / Auto (follow Windows).
    /// `None` in old configs – `active_theme_mode()` then migrates from the
    /// legacy `dark_theme` value, so existing installations keep their theme.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_mode: Option<ThemeMode>,
    /// Overall UI scale (egui zoom factor): multiplies every text and widget
    /// size. Default 1.25 – the base 13 px UI text becomes ~16 px, readable
    /// for the target elderly user; adjustable from 0.8 to 2.0 in
    /// «Расширенные настройки» → «Размер текста». Clamped on use (ui.rs).
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// Playlist videos go into a subfolder named after the playlist
    /// (sanitized, collision-suffixed – see `filename::unique_dir`).
    /// Checkbox in «Расширенные настройки» → «Загрузки» → «Плейлисты»
    /// (2026-12-27). Default ON.
    #[serde(default = "default_playlist_subfolder")]
    pub playlist_subfolder: bool,
    /// Reaction to a playlist link: true – always show the «Плейлист»
    /// dialog; false – playlists shorter than `playlist_warn_threshold`
    /// download all entries silently, longer ones still get the dialog.
    /// Radio in «Расширенные настройки» → «Загрузки» → «Плейлисты»
    /// (2026-12-27). Default true ("Предупреждать всегда").
    #[serde(default = "default_playlist_warn_always")]
    pub playlist_warn_always: bool,
    /// Entry count below which a playlist downloads without the dialog
    /// (only when `playlist_warn_always` is false). Default 10
    /// (2026-12-27); the field is visible in settings only for the second
    /// radio option.
    #[serde(default = "default_playlist_warn_threshold")]
    pub playlist_warn_threshold: usize,
    /// Maximum number of simultaneous downloads (the slot gate in
    /// `download.rs`). `None` – unlimited (the behaviour before 2026-12-27).
    /// ComboBox in «Расширенные настройки» → «Загрузки» → «Параллельные
    /// загрузки». Default Some(2) – user decision 2026-12-27: more
    /// parallel downloads means worse performance and a higher risk of
    /// site rate-limits.
    #[serde(default = "default_max_parallel_downloads")]
    pub max_parallel_downloads: Option<usize>,
    /// Download-history rendering: false – cards, the familiar default
    /// view (user decision); true – a compact table. Radios in
    /// «Расширенные настройки» → «Внешний вид» → «Вид истории».
    #[serde(default)]
    pub history_table: bool,
}

fn default_playlist_subfolder() -> bool {
    true
}

fn default_playlist_warn_always() -> bool {
    true
}

fn default_playlist_warn_threshold() -> usize {
    10
}

fn default_max_parallel_downloads() -> Option<usize> {
    Some(2)
}

fn default_dark_theme() -> bool {
    true
}

fn default_ui_scale() -> f32 {
    1.25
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

/// Audio-only is OFF by default: downloading video is the main scenario.
fn default_audio_only() -> bool {
    false
}

/// m4a by default (user decision 2026-12-27): a compatible container that
/// usually needs no re-encoding (the source stream is often already
/// m4a/AAC), so the quality is preserved.
fn default_audio_format() -> String {
    "m4a".into()
}

/// Normalization rule for `audio_format`: only "m4a" and "mp3" are
/// meaningful – the value goes straight into the yt-dlp command
/// (`--audio-format`), so anything else from a hand-edited config would
/// break the download. Case-insensitive match, canonical spelling is
/// written back. Returns true when the value was changed.
fn normalize_audio_format(c: &mut Config) -> bool {
    let normalized = if c.audio_format.eq_ignore_ascii_case("mp3") {
        "mp3"
    } else {
        "m4a"
    };
    if c.audio_format == normalized {
        return false;
    }
    tracing::info!(
        "config normalization: audio_format {:?} -> {:?}",
        c.audio_format,
        normalized
    );
    c.audio_format = normalized.into();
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
            audio_only: default_audio_only(),
            audio_format: default_audio_format(),
            yt_dlp_path: default_yt_dlp(),
            ffmpeg_path: default_ffmpeg(),
            js_runtime_path: default_js_runtime(),
            max_filename_len: default_max_filename(),
            server_port: default_server_port(),
            server_enabled: default_server_enabled(),
            dark_theme: default_dark_theme(),
            // Fresh installs start in «Как в Windows» (follow the system
            // theme) – user decision 2026-12-31. Old configs keep `None`
            // and still migrate from the legacy `dark_theme` flag.
            theme_mode: Some(ThemeMode::Auto),
            ui_scale: default_ui_scale(),
            playlist_subfolder: default_playlist_subfolder(),
            playlist_warn_always: default_playlist_warn_always(),
            playlist_warn_threshold: default_playlist_warn_threshold(),
            max_parallel_downloads: default_max_parallel_downloads(),
            history_table: false,
        }
    }
}

/// Migration rule (node.exe → qjs, 2026-12-14): old configs may hold the
/// value "node" – that was the default before the migration. If the value
/// is exactly "node" AND qjs.exe lies in the `bin\` data folder, switch to
/// "qjs" so the old config does not demand a missing node.exe. Any
/// explicitly configured path (anything else) is left untouched.
/// Returns true when the value was changed.
fn migrate_node_runtime(c: &mut Config) -> bool {
    if c.js_runtime_path.as_path() != Path::new("node") {
        return false;
    }
    if bin_dir().join("qjs.exe").exists() {
        c.js_runtime_path = "qjs".into();
        tracing::info!("config migration: js runtime \"node\" -> \"qjs\" (qjs.exe found in bin)");
        return true;
    }
    false
}

/// Tolerate a UTF-8 BOM (e.g. if the file was ever edited by hand with
/// PowerShell): without stripping it, from_str would fail and the app
/// would silently fall back to defaults. Split out of `Config::load` so
/// the rule is unit-testable without touching the real config path.
fn strip_bom(s: &str) -> &str {
    s.strip_prefix('\u{feff}').unwrap_or(s)
}

impl Config {
    /// The effective theme mode. `theme_mode` wins when set; old configs
    /// (`theme_mode == None`) migrate from the legacy `dark_theme` boolean.
    pub fn active_theme_mode(&self) -> ThemeMode {
        self.theme_mode.unwrap_or(if self.dark_theme {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        })
    }

    pub fn load() -> Self {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => {
                let s = strip_bom(&s);
                let mut c = serde_json::from_str(s).unwrap_or_else(|e| {
                    // Plan item B12: a hand-broken file must NOT be
                    // silently destroyed by the defaults written over it –
                    // rename it to <config>.json.bak first. (A second
                    // broken start replaces the previous .bak: only the
                    // most recent broken file is kept.)
                    tracing::warn!("config parse error: {e}; using defaults");
                    let bak = path.with_extension("json.bak");
                    if let Err(e) = std::fs::rename(&path, &bak) {
                        tracing::warn!(
                            "config parse error: could not set the broken file aside ({}): {e}",
                            bak.display()
                        );
                    }
                    let c = Self::default();
                    if let Err(e) = c.save() {
                        tracing::warn!("config save error: {e}");
                    }
                    c
                });
                // The defaults above are already "qjs"; migration only
                // matters for a file parsed successfully with "node" in it.
                // `normalize_audio_format` guards the audio-only setting
                // against hand-edited garbage (2026-12-27).
                let mut changed = migrate_node_runtime(&mut c);
                if normalize_audio_format(&mut c) {
                    changed = true;
                }
                if changed && let Err(e) = c.save() {
                    tracing::warn!("config save error: {e}");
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Backward compatibility: config files written before 2026-12-27 do
    /// not contain the playlist / parallel-download fields – they must
    /// still parse, with the serde defaults applied.
    #[test]
    fn old_config_without_new_fields_parses() {
        let json = r#"{
            "directory": "C:\\Downloads",
            "quality": "360",
            "compatibility_mode": true,
            "audio_only": false,
            "audio_format": "m4a",
            "yt_dlp_path": "yt-dlp",
            "ffmpeg_path": "ffmpeg",
            "js_runtime_path": "qjs",
            "max_filename_len": 200,
            "server_port": 8080,
            "server_enabled": true,
            "dark_theme": true,
            "ui_scale": 1.25
        }"#;
        let c: Config = serde_json::from_str(json).unwrap();
        assert!(c.playlist_subfolder);
        assert!(c.playlist_warn_always);
        assert_eq!(c.playlist_warn_threshold, 10);
        assert_eq!(c.max_parallel_downloads, Some(2));
        // History view (2026-12-30): old configs have no such field –
        // cards stay the default.
        assert!(!c.history_table);
    }

    /// `max_parallel_downloads: null` in a hand-edited config means
    /// unlimited (the `None` variant must survive the round trip).
    #[test]
    fn null_max_parallel_is_unlimited() {
        let json = r#"{"max_parallel_downloads": null}"#;
        let c: Config = serde_json::from_str(json).unwrap();
        assert_eq!(c.max_parallel_downloads, None);
    }

    /// F3: hand-edited audio_format garbage must never reach yt-dlp's
    /// `--audio-format` – anything that is not mp3/m4a becomes m4a, the
    /// canonical spelling is written back (case-insensitive match).
    #[test]
    fn normalize_audio_format_rules() {
        let mut c = Config {
            audio_format: "m4a".into(),
            ..Default::default()
        };

        assert!(!normalize_audio_format(&mut c));
        assert_eq!(c.audio_format, "m4a");

        c.audio_format = "MP3".into();
        assert!(normalize_audio_format(&mut c));
        assert_eq!(c.audio_format, "mp3");

        c.audio_format = "mp3".into();
        assert!(!normalize_audio_format(&mut c));

        c.audio_format = "FLAC".into();
        assert!(normalize_audio_format(&mut c));
        assert_eq!(c.audio_format, "m4a");

        c.audio_format = String::new();
        assert!(normalize_audio_format(&mut c));
        assert_eq!(c.audio_format, "m4a");
    }

    /// F3: "node" migrates to "qjs" only when qjs.exe lies in the bin
    /// folder; any explicitly configured path is left untouched. The fake
    /// qjs.exe is removed by a Drop guard even if an assert fails – the
    /// build tree must not keep it.
    #[test]
    fn migrate_node_runtime_switches_only_when_qjs_present() {
        let bin = bin_dir();
        let qjs = bin.join("qjs.exe");
        if qjs.exists() {
            // Unexpected environment (a real qjs.exe in the test exe's
            // bin folder) – the positive branch is not testable here.
            return;
        }
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(&qjs, b"stub").unwrap();

        struct Guard(std::path::PathBuf);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _guard = Guard(qjs.clone());

        let mut c = Config {
            js_runtime_path: "node".into(),
            ..Default::default()
        };
        assert!(migrate_node_runtime(&mut c));
        assert_eq!(c.js_runtime_path, Path::new("qjs"));

        // An explicit path is not a migration candidate.
        c.js_runtime_path = "C:\\tools\\qjs.exe".into();
        assert!(!migrate_node_runtime(&mut c));
        assert_eq!(c.js_runtime_path, Path::new("C:\\tools\\qjs.exe"));
    }

    /// F3: a config saved with a UTF-8 BOM (hand-edited in PowerShell)
    /// must parse; `strip_bom` is the exact code path of `Config::load`.
    #[test]
    fn bom_prefixed_config_parses_after_strip() {
        let json = "\u{feff}{\"quality\": \"720\", \"audio_format\": \"MP3\"}";
        let stripped = strip_bom(json);
        assert_eq!(
            stripped,
            "{\"quality\": \"720\", \"audio_format\": \"MP3\"}"
        );

        // Without a BOM the string comes back unchanged.
        assert_eq!(strip_bom("{\"a\": 1}"), "{\"a\": 1}");

        let mut c: Config = serde_json::from_str(stripped).unwrap();
        assert_eq!(c.quality, "720");
        // load() runs the normalization right after parsing – same pair.
        assert!(normalize_audio_format(&mut c));
        assert_eq!(c.audio_format, "mp3");
    }

    /// F9: `active_theme_mode` – an explicit `theme_mode` always wins;
    /// old configs (`theme_mode == None`) migrate from the legacy
    /// `dark_theme` boolean in both directions.
    #[test]
    fn active_theme_mode_prefers_explicit_then_legacy() {
        let mut c = Config {
            theme_mode: Some(ThemeMode::Light),
            ..Default::default()
        };
        // The explicit mode beats a contradicting legacy flag.
        c.dark_theme = true;
        assert_eq!(c.active_theme_mode(), ThemeMode::Light);
        c.theme_mode = Some(ThemeMode::Auto);
        assert_eq!(c.active_theme_mode(), ThemeMode::Auto);
        // No explicit mode: the legacy boolean decides.
        c.theme_mode = None;
        c.dark_theme = true;
        assert_eq!(c.active_theme_mode(), ThemeMode::Dark);
        c.dark_theme = false;
        assert_eq!(c.active_theme_mode(), ThemeMode::Light);
    }

    /// Fresh installs start with «Как в Windows» (follow the system theme)
    /// – user decision 2026-12-31; old configs (`theme_mode == None`) keep
    /// migrating from the legacy flag (see the test above).
    #[test]
    fn default_theme_follows_system() {
        assert_eq!(Config::default().active_theme_mode(), ThemeMode::Auto);
    }
}
