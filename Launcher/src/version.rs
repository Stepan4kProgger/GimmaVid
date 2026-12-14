use anyhow::Result;
use reqwest::blocking::Client;
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const UNKNOWN_VERSION: &str = "unknown";

#[derive(Debug, Clone, Default)]
pub struct Versions {
    pub app_version: Option<String>,
    pub yt_dlp_version: Option<String>,
    pub qjs_version: Option<String>,
}

/// Tag of the latest GitHub release; `cancel` is checked between attempts —
/// on cancel we return UNKNOWN, and the caller aborts by its own flag.
pub fn fetch_remote_version(
    client: &Client,
    url: &str,
    cancel: &AtomicBool,
) -> String {
    let (owner, repo) = match extract_owner_repo(url) {
        Some(v) => v,
        None => {
            tracing::warn!("Cannot parse owner/repo from {}", url);
            return UNKNOWN_VERSION.into();
        }
    };
    let api = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        owner, repo
    );

    const ATTEMPTS: u32 = 2;
    const DELAY: Duration = Duration::from_secs(2);

    for attempt in 1..=ATTEMPTS {
        if cancel.load(Ordering::Relaxed) {
            tracing::info!("Fetch version cancelled for {}", url);
            return UNKNOWN_VERSION.into();
        }
        match fetch_release_tag(client, &api) {
            Ok(tag) => {
                tracing::info!("Version for {}: {}", url, tag);
                return tag;
            }
            Err(e) if attempt < ATTEMPTS => {
                tracing::warn!(
                    "Fetch version for {} attempt {}/{} failed: {}, retrying",
                    url,
                    attempt,
                    ATTEMPTS,
                    e
                );
                std::thread::sleep(DELAY);
            }
            Err(e) => {
                tracing::warn!("Failed to fetch version for {}: {}", url, e);
                return UNKNOWN_VERSION.into();
            }
        }
    }
    unreachable!()
}

fn fetch_release_tag(client: &Client, api_url: &str) -> Result<String> {
    let resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "launcher")
        .timeout(Duration::from_secs(15))
        .send()?;
    if !resp.status().is_success() {
        anyhow::bail!("GitHub API: {}", resp.status());
    }
    let json: Value = resp.json()?;
    json.get("tag_name")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| anyhow::anyhow!("no tag_name"))
}

fn extract_owner_repo(url: &str) -> Option<(String, String)> {
    let after = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let mut it = after.split('/');
    let owner = it.next().filter(|s| !s.is_empty())?;
    let repo = it.next().filter(|s| !s.is_empty())?;
    Some((owner.into(), repo.into()))
}

pub fn load_local_versions(path: &Path) -> Option<Versions> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut v = Versions::default();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, val)) = line.split_once('=') {
            match k.trim() {
                "gimmavid.version" => {
                    v.app_version = Some(val.trim().into())
                }
                "ytdlp.version" => v.yt_dlp_version = Some(val.trim().into()),
                // Missing key stays None (old versions.cfg without qjs).
                "qjs.version" => v.qjs_version = Some(val.trim().into()),
                _ => {}
            }
        }
    }
    if v.app_version.is_some() && v.yt_dlp_version.is_some() {
        Some(v)
    } else {
        None
    }
}

pub fn save_local_versions(path: &Path, v: &Versions) -> Result<()> {
    let app = v.app_version.as_deref().unwrap_or(UNKNOWN_VERSION);
    let yt = v.yt_dlp_version.as_deref().unwrap_or(UNKNOWN_VERSION);
    // Raw tag_name (e.g. "v0.18.0") — needs_update compares strings as-is.
    let qjs = v.qjs_version.as_deref().unwrap_or(UNKNOWN_VERSION);
    let content = format!(
        "# Application versions configuration\ngimmavid.version={}\nytdlp.version={}\nqjs.version={}\n",
        app, yt, qjs
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));

    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(content.as_bytes())?;
    f.sync_all()?;
    drop(f);

    if std::fs::rename(&tmp, path).is_err() {
        std::fs::copy(&tmp, path)?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

pub fn needs_update(local: Option<&str>, remote: Option<&str>) -> bool {
    let remote = match remote {
        Some(r) if r != UNKNOWN_VERSION => r,
        _ => return false,
    };
    match local {
        None => true,
        Some(l) if l == UNKNOWN_VERSION => true,
        Some(l) => {
            // The Java updater wrote the version as "tag@date" — we compare by tag,
            // so migration doesn't cause a needless re-download.
            let local_tag = l.split('@').next().unwrap_or(l);
            local_tag != remote
        }
    }
}
