use anyhow::Result;
use serde_json::Value;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::config::api_base;
use super::retry::{RetryError, retry_with_cancel};

pub const UNKNOWN_VERSION: &str = "unknown";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Versions {
    pub app_version: Option<String>,
    pub yt_dlp_version: Option<String>,
    pub qjs_version: Option<String>,
}

/// Tag of the latest GitHub release; `cancel` is checked between attempts
/// AND during the retry sleep (shared `retry_with_cancel`, plan Area 3 –
/// the sleep used to be a full blocking one) – on cancel we return
/// UNKNOWN, and the caller aborts by its own flag.
pub fn fetch_remote_version(client: &ureq::Agent, url: &str, cancel: &AtomicBool) -> String {
    let (owner, repo) = match extract_owner_repo(url) {
        Some(v) => v,
        None => {
            tracing::warn!("Cannot parse owner/repo from {}", url);
            return UNKNOWN_VERSION.into();
        }
    };
    let api = format!("{}/repos/{}/{}/releases/latest", api_base(), owner, repo);

    const ATTEMPTS: u32 = 2;
    const DELAY: Duration = Duration::from_secs(2);

    match retry_with_cancel(
        ATTEMPTS,
        DELAY,
        cancel,
        |_| fetch_release_tag(client, &api),
        |e, attempt| {
            tracing::warn!(
                "Fetch version for {} attempt {}/{} failed: {}, retrying",
                url,
                attempt,
                ATTEMPTS,
                e
            );
        },
    ) {
        Ok(tag) => {
            tracing::info!("Version for {}: {}", url, tag);
            tag
        }
        Err(RetryError::Cancelled) => {
            tracing::info!("Fetch version cancelled for {}", url);
            UNKNOWN_VERSION.into()
        }
        Err(RetryError::Failed(e)) => {
            tracing::warn!("Failed to fetch version for {}: {}", url, e);
            UNKNOWN_VERSION.into()
        }
    }
}

fn fetch_release_tag(client: &ureq::Agent, api_url: &str) -> Result<String> {
    // Per-request total budget: the check agent's default is 60 s, this
    // request fails after 15 s (the cap the reqwest `.timeout(15)` had).
    // User-Agent comes from the agent config ("gimma-vid"), as before.
    let mut resp = client
        .get(api_url)
        .header("Accept", "application/vnd.github+json")
        .config()
        .timeout_global(Some(Duration::from_secs(15)))
        .build()
        .call()?;
    if !resp.status().is_success() {
        anyhow::bail!("GitHub API: {}", resp.status());
    }
    let json: Value = resp.body_mut().read_json()?;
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
                "gimmavid.version" => v.app_version = Some(val.trim().into()),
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
    // Raw tag_name (e.g. "v0.19.0") – needs_update compares numeric
    // components when both tags parse (plan item B17), string equality
    // otherwise.
    let qjs = v.qjs_version.as_deref().unwrap_or(UNKNOWN_VERSION);
    let content = format!(
        "# Application versions configuration\ngimmavid.version={}\nytdlp.version={}\nqjs.version={}\n",
        app, yt, qjs
    );
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // The project's single atomic write (plan Area 3): tmp + sync + rename
    // inside `util::atomic_write`, with the copy+delete fallback for a
    // locked target – the tmp lives next to the target, so a cross-volume
    // rename can never occur here (plan item B22; HANDOFF §1.3 is about
    // the config.rs migration, where it does apply). The old hand-rolled
    // tmp+sync+rename+copy-fallback here did exactly that.
    crate::util::atomic_write(path, content.as_bytes())
}

/// Compare two release tags by their numeric dot-separated components
/// (plan item B17). A leading `v`/`V` is ignored; shorter tags are
/// zero-padded ("2026.12" < "2026.12.1"). `None` = at least one tag is
/// not a plain version (letters, suffixes, empty components) – the
/// caller then falls back to string equality.
fn tag_cmp(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    fn comps(tag: &str) -> Option<Vec<u64>> {
        let t = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
        if t.is_empty() {
            return None;
        }
        t.split('.').map(|c| c.parse().ok()).collect()
    }
    let (mut ca, mut cb) = (comps(a)?, comps(b)?);
    let n = ca.len().max(cb.len());
    ca.resize(n, 0);
    cb.resize(n, 0);
    Some(ca.cmp(&cb))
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
            // The Java updater wrote the version as "tag@date" – we compare by tag,
            // so migration doesn't cause a needless re-download.
            let local_tag = l.split('@').next().unwrap_or(l);
            // Plan item B17: plain string inequality would RE-OFFER an
            // older release whenever the local tag is NEWER than the
            // remote one (a downgrade). Compare numeric components when
            // both tags parse as versions; anything else keeps the old
            // string-equality behavior.
            match tag_cmp(local_tag, remote) {
                Some(ord) => ord == std::cmp::Ordering::Less,
                None => local_tag != remote,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_update_equal_tags() {
        assert!(!needs_update(Some("2026.12.14"), Some("2026.12.14")));
    }

    #[test]
    fn needs_update_different_tags() {
        assert!(needs_update(Some("2026.12.14"), Some("2026.12.20")));
    }

    #[test]
    fn needs_update_remote_unknown_never_triggers() {
        assert!(!needs_update(Some("2026.12.14"), Some(UNKNOWN_VERSION)));
        assert!(!needs_update(Some("2026.12.14"), None));
    }

    #[test]
    fn needs_update_local_missing_or_unknown() {
        assert!(needs_update(None, Some("1.0")));
        assert!(needs_update(Some(UNKNOWN_VERSION), Some("1.0")));
    }

    #[test]
    fn needs_update_tag_at_date_migration() {
        // Old Java-updater format "tag@date" is compared by tag only.
        assert!(!needs_update(Some("v0.18.0@2026-10-01"), Some("v0.18.0")));
        assert!(needs_update(Some("v0.18.0@2026-10-01"), Some("v0.19.0")));
    }

    #[test]
    fn needs_update_no_downgrade_when_local_newer() {
        // Plan item B17: local NEWER than remote must NOT re-offer the
        // older release (plain string inequality did).
        assert!(!needs_update(Some("2026.12.20"), Some("2026.12.14")));
        assert!(!needs_update(Some("v2026.12.20"), Some("2026.12.14")));
        assert!(needs_update(Some("2026.12.14"), Some("2026.12.20")));
        // Numeric components, not lexicographic: 9 < 10.
        assert!(needs_update(Some("2026.12.9"), Some("2026.12.10")));
    }

    #[test]
    fn needs_update_non_numeric_tags_keep_string_equality() {
        // Neither side parses as plain versions -> the old != behavior.
        assert!(needs_update(Some("nightly-a"), Some("nightly-b")));
        assert!(!needs_update(Some("nightly-a"), Some("nightly-a")));
    }

    #[test]
    fn versions_roundtrip() {
        let dir =
            std::env::temp_dir().join(format!("gimma-vid-versions-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("versions.cfg");
        let v = Versions {
            app_version: Some("2026.12.14".into()),
            yt_dlp_version: Some("2026.12.12".into()),
            qjs_version: Some("v0.18.0".into()),
        };
        save_local_versions(&path, &v).unwrap();
        let loaded = load_local_versions(&path).expect("roundtrip");
        assert_eq!(loaded.app_version.as_deref(), Some("2026.12.14"));
        assert_eq!(loaded.yt_dlp_version.as_deref(), Some("2026.12.12"));
        assert_eq!(loaded.qjs_version.as_deref(), Some("v0.18.0"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_local_versions_missing_qjs_key() {
        let dir =
            std::env::temp_dir().join(format!("gimma-vid-versions-test2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("versions.cfg");
        std::fs::write(
            &path,
            "# old file\ngimmavid.version=2026.12.14\nytdlp.version=2026.12.12\n",
        )
        .unwrap();
        let loaded = load_local_versions(&path).expect("parses without qjs");
        assert_eq!(loaded.qjs_version, None);
        // A None qjs key must be treated as "needs update".
        assert!(needs_update(loaded.qjs_version.as_deref(), Some("v0.18.0")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_local_versions_incomplete_is_none() {
        let dir =
            std::env::temp_dir().join(format!("gimma-vid-versions-test3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("versions.cfg");
        // Only one of the two required keys – the file is not trustworthy.
        std::fs::write(&path, "gimmavid.version=2026.12.14\n").unwrap();
        assert!(load_local_versions(&path).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// F9: `extract_owner_repo` – github.com URLs only (http and https);
    /// empty segments are None, trailing path parts after the repo are
    /// ignored, other hosts are None.
    #[test]
    fn extract_owner_repo_shapes() {
        assert_eq!(
            extract_owner_repo("https://github.com/yt-dlp/yt-dlp"),
            Some(("yt-dlp".to_string(), "yt-dlp".to_string()))
        );
        // http prefix accepted; the tree part is ignored.
        assert_eq!(
            extract_owner_repo("http://github.com/owner/repo/tree/main"),
            Some(("owner".to_string(), "repo".to_string()))
        );
        assert_eq!(extract_owner_repo("https://github.com//repo"), None);
        assert_eq!(extract_owner_repo("https://github.com/owner/"), None);
        assert_eq!(extract_owner_repo("https://github.com/owner"), None);
        assert_eq!(extract_owner_repo("https://gitlab.com/owner/repo"), None);
        assert_eq!(extract_owner_repo(""), None);
    }

    /// Live network proof (plan risk (в) of item 7.1): the migrated ureq
    /// path must really reach GitHub and parse a release tag. Ignored in
    /// normal test runs (no network); run explicitly with:
    /// `cargo test --release -- --ignored`.
    #[test]
    #[ignore]
    fn live_fetch_remote_version_from_github() {
        // Mirror the production order: the updater thread installs ring as
        // the process-wide rustls default BEFORE the first HTTPS call
        // (spawn_update_check); without it ureq fails with Error::Tls.
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider()
            .install_default()
            .expect("ring provider install");
        // The same agent settings plan_update uses (30 s connect, 60 s total).
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_connect(Some(std::time::Duration::from_secs(30)))
                .timeout_global(Some(std::time::Duration::from_secs(60)))
                .user_agent("gimma-vid")
                .http_status_as_error(false)
                .build(),
        );
        let cancel = AtomicBool::new(false);
        // config::yt_dlp_url()'s repository – the real update channel.
        let tag = fetch_remote_version(&agent, "https://github.com/yt-dlp/yt-dlp", &cancel);
        assert_ne!(tag, UNKNOWN_VERSION, "live GitHub fetch returned UNKNOWN");
        // yt-dlp release tags are dates like "2026.12.30".
        assert!(tag.len() >= 4, "suspicious tag: {tag}");
    }
}
