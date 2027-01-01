use std::path::PathBuf;

use crate::config::bin_dir;

/// Update-channel URLs. Overridable via env for offline testing against a
/// local fake server (GIMMAVID_APP_URL / GIMMAVID_YTDLP_URL / GIMMAVID_QJS_URL).
pub fn app_url() -> String {
    std::env::var("GIMMAVID_APP_URL").unwrap_or_else(|_| {
        "https://github.com/Stepan4kProgger/GimmaVid/releases/latest/download/gimma-vid.exe".into()
    })
}

pub fn yt_dlp_url() -> String {
    std::env::var("GIMMAVID_YTDLP_URL").unwrap_or_else(|_| {
        "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe".into()
    })
}

pub fn qjs_url() -> String {
    std::env::var("GIMMAVID_QJS_URL").unwrap_or_else(|_| {
        "https://github.com/quickjs-ng/quickjs/releases/latest/download/qjs-windows-x86_64.exe"
            .into()
    })
}

/// GitHub API base; GIMMAVID_API_BASE overrides it for tests.
pub fn api_base() -> String {
    std::env::var("GIMMAVID_API_BASE").unwrap_or_else(|_| "https://api.github.com".into())
}

/// Local record of installed versions (same file name and keys as the old
/// Launcher wrote – interoperability is preserved; since 2026-12-26 it
/// lives in the `bin\` data folder): `app_dir()/bin/updater/versions.cfg`.
pub fn versions_path() -> PathBuf {
    bin_dir().join("updater").join("versions.cfg")
}

/// Locks of the update phase – siblings of versions.cfg, same names the old
/// Launcher used, so the app and a legacy Java updater never run at once.
pub fn update_lock_path() -> PathBuf {
    lock_sibling(".launcher.lock")
}

pub fn legacy_update_lock_path() -> PathBuf {
    lock_sibling(".updater.lock")
}

fn lock_sibling(name: &str) -> PathBuf {
    versions_path()
        .parent()
        .map(|p| p.join(name))
        .unwrap_or_else(|| bin_dir().join(name))
}

/// Single-instance lock of the whole application (in the `bin\` data
/// folder – the directory the app is known to write in).
pub fn instance_lock_path() -> PathBuf {
    bin_dir().join(".gimma-vid.lock")
}

/// Marker written before self-replacement; its presence at the next startup
/// means the new exe started successfully (health check in mod.rs).
pub fn pending_marker_path() -> PathBuf {
    bin_dir().join("updater").join("self-update.pending")
}

/// The running executable – the self-replacement target.
pub fn app_exe_path() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

/// Where `<name>.old` lives after a successful self-replacement.
pub fn old_exe_path(exe: &std::path::Path) -> PathBuf {
    let mut p = exe.as_os_str().to_os_string();
    p.push(".old");
    PathBuf::from(p)
}

/// Resolve a configured binary path (possibly a bare name like "yt-dlp")
/// the same way the app spawns it: in the `bin\` data folder first, then
/// PATH. Falls back to `bin_dir()/name.exe` for the install destination.
pub fn resolve_binary(configured: &std::path::Path) -> PathBuf {
    if let Some(resolved) = crate::download::which(configured) {
        return resolved;
    }
    let name = configured
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| configured.to_string_lossy().into_owned());
    let mut dest = bin_dir().join(name);
    // A bare name like "qjs" installs as `qjs.exe`: the destination must
    // carry the Windows extension (`which` finds it as `<name>.exe` too,
    // but an extension-less binary in `bin\` looks broken and trips
    // SmartScreen).
    if dest.extension().is_none() {
        dest.set_extension("exe");
    }
    dest
}

/// `<path>` with an extra suffix, e.g. `gimma-vid.exe` -> `gimma-vid.exe.tmp`.
pub fn with_suffix(path: &std::path::Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{}{}", name, suffix))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F9: `old_exe_path` appends ".old" to the FULL path (the helper
    /// renames in place, the directory must not change); `with_suffix`
    /// renames the file part only, keeping the directory. Bare names
    /// (no directory) work the same.
    #[test]
    fn old_exe_path_and_with_suffix() {
        let exe = std::path::Path::new("C:\\app\\gimma-vid.exe");
        assert_eq!(
            old_exe_path(exe),
            PathBuf::from("C:\\app\\gimma-vid.exe.old")
        );
        assert_eq!(
            with_suffix(exe, ".tmp"),
            PathBuf::from("C:\\app\\gimma-vid.exe.tmp")
        );
        let bare = std::path::Path::new("gimma-vid.exe");
        assert_eq!(old_exe_path(bare), PathBuf::from("gimma-vid.exe.old"));
        assert_eq!(
            with_suffix(bare, ".bak"),
            PathBuf::from("gimma-vid.exe.bak")
        );
    }
}
