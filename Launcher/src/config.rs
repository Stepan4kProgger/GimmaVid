use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Config {
    pub home: PathBuf,
    /// URL of the main app (exe).
    pub app_url: String,
    pub yt_dlp_url: String,
    pub yt_dlp_path: PathBuf,
    /// URL of the QuickJS-NG runtime (qjs.exe).
    pub qjs_url: String,
    pub qjs_path: PathBuf,
    pub versions_path: PathBuf,
    pub application_path: PathBuf,
}

impl Config {
    pub fn load() -> Result<Self> {
        let home = resolve_home()?;
        let toml_path = home.join("launcher.toml");
        let file: ConfigFile = if toml_path.exists() {
            let content = std::fs::read_to_string(&toml_path)
                .with_context(|| format!("не удалось прочитать {}", toml_path.display()))?;
            toml::from_str(&content)
                .with_context(|| format!("не удалось разобрать {}", toml_path.display()))?
        } else {
            ConfigFile::default()
        };
        Ok(file.resolve(&home))
    }

    /// Lock preventing simultaneous launch of multiple launcher instances.
    pub fn lock_path(&self) -> PathBuf {
        lock_sibling(&self.versions_path, &self.home, ".launcher.lock")
    }

    /// Legacy Java-updater lock `.updater.lock` — transitional period:
    /// the Java and Rust updaters must not run simultaneously.
    pub fn legacy_lock_path(&self) -> PathBuf {
        lock_sibling(&self.versions_path, &self.home, ".updater.lock")
    }
}

fn lock_sibling(versions_path: &Path, home: &Path, name: &str) -> PathBuf {
    versions_path
        .parent()
        .map(|p| p.join(name))
        .unwrap_or_else(|| home.join(name))
}

#[derive(Debug, Deserialize)]
struct ConfigFile {
    /// Old launcher.toml files with `jar_url` are read via alias.
    #[serde(alias = "jar_url")]
    app_url: String,
    yt_dlp_url: String,
    yt_dlp_path: String,
    /// qjs fields: old launcher.toml files without them must still parse.
    /// Plain `#[serde(default)]` would yield empty strings for String, so
    /// the defaults come from the functions below (same values as
    /// `ConfigFile::default()`).
    #[serde(default = "default_qjs_url")]
    qjs_url: String,
    #[serde(default = "default_qjs_path")]
    qjs_path: String,
    versions_path: String,
    application_path: String,
}

fn default_qjs_url() -> String {
    "https://github.com/quickjs-ng/quickjs/releases/latest/download/qjs-windows-x86_64.exe".into()
}

fn default_qjs_path() -> String {
    "./application/qjs.exe".into()
}

impl Default for ConfigFile {
    fn default() -> Self {
        Self {
            app_url: "https://github.com/Stepan4kProgger/GimmaVid/releases/latest/download/gimma-vid.exe".into(),
            yt_dlp_url: "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe".into(),
            yt_dlp_path: "./application/yt-dlp.exe".into(),
            qjs_url: default_qjs_url(),
            qjs_path: default_qjs_path(),
            versions_path: "./application/updater/versions.cfg".into(),
            application_path: "./application/gimma-vid.exe".into(),
        }
    }
}

impl ConfigFile {
    fn resolve(self, home: &Path) -> Config {
        Config {
            home: home.to_path_buf(),
            app_url: self.app_url,
            yt_dlp_url: self.yt_dlp_url,
            yt_dlp_path: resolve_path(home, &self.yt_dlp_path),
            qjs_url: self.qjs_url,
            qjs_path: resolve_path(home, &self.qjs_path),
            versions_path: resolve_path(home, &self.versions_path),
            application_path: resolve_path(home, &self.application_path),
        }
    }
}

fn resolve_path(home: &Path, p: &str) -> PathBuf {
    let pb = Path::new(p);
    let joined = if pb.is_absolute() {
        pb.to_path_buf()
    } else {
        home.join(pb)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_home() -> Result<PathBuf> {
    if let Ok(v) = std::env::var("LAUNCHER_HOME") {
        if !v.is_empty() {
            return Ok(PathBuf::from(v));
        }
    }
    let exe = std::env::current_exe()?;
    let exe_dir = exe.parent().context("no parent dir")?;

    if is_cargo_target_dir(exe_dir) {
        let mut dir = exe_dir.to_path_buf();
        while dir.pop() {
            if dir.join("Cargo.toml").exists() {
                tracing::info!(
                    "Detected cargo build, using project root: {}",
                    dir.display()
                );
                return Ok(dir);
            }
        }
    }

    Ok(exe_dir.to_path_buf())
}

fn is_cargo_target_dir(p: &Path) -> bool {
    let profile = p.file_name().and_then(|n| n.to_str());
    let parent = p
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str());
    matches!(
        (profile, parent),
        (Some("debug") | Some("release"), Some("target"))
    )
}
