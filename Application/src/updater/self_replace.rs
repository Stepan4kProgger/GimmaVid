use anyhow::Result;
use std::path::Path;
use std::process::{Command, Stdio};

/// Outcome of a self-replacement attempt for the running `gimma-vid.exe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfReplace {
    /// The old exe was renamed to `.old` and the new one is in place –
    /// the caller restarts the app (detached helper) and exits.
    Restart,
    /// Renaming the running image was blocked (typically antivirus). A
    /// detached helper performs the replacement after the process exits
    /// and then launches the new exe; the caller just exits.
    ViaHelper,
}

/// Replace the running exe with the downloaded `<exe>.tmp`.
///
/// Windows facts this relies on:
/// - a running image CAN be renamed within the same volume (the image keeps
///   running under its new name);
/// - a running image CANNOT be overwritten (ERROR_SHARING_VIOLATION, os 32).
///
/// On `Ok(Restart)` the caller must exit the process (the in-memory program
/// is the OLD version) – restart via `spawn_restart_helper`.
pub fn replace_running_exe(exe: &Path, tmp: &Path) -> Result<SelfReplace> {
    let old = super::config::old_exe_path(exe);
    // A Windows rename fails when the destination exists – clear a stale .old.
    if old.exists() {
        if std::fs::remove_file(&old).is_err() {
            anyhow::bail!(
                "Не удалось удалить старую версию программы ({}): файл занят",
                old.display()
            );
        }
        tracing::info!("removed stale {}", old.display());
    }
    match std::fs::rename(exe, &old) {
        Ok(()) => {
            // Put the new file in place; on failure restore the old one.
            if let Err(e) = std::fs::rename(tmp, exe) {
                // Rollback: put the old exe back. Plan item B14 – if even
                // THAT fails, the exe path stays EMPTY and the dialog
                // blames the update; log both paths loudly so the trail
                // shows what happened. (Only the silence changes: the
                // mechanics below are invariant-protected.)
                if let Err(rb) = std::fs::rename(&old, exe) {
                    tracing::error!(
                        "self-replace rollback FAILED: {} -> {} ({rb}); \
                         the exe path may be left EMPTY",
                        old.display(),
                        exe.display()
                    );
                }
                anyhow::bail!("Не удалось установить новую версию программы: {e}");
            }
            tracing::info!(
                "self-replaced {} (old kept as {})",
                exe.display(),
                old.display()
            );
            Ok(SelfReplace::Restart)
        }
        // 32 = ERROR_SHARING_VIOLATION – the running image is held by
        // antivirus or another process. Hand the replacement to a helper
        // that acts after we exit.
        Err(e) if e.raw_os_error() == Some(32) => {
            tracing::warn!(
                "rename of the running exe was blocked ({}), falling back to the helper",
                e
            );
            spawn_replace_helper(exe, tmp);
            Ok(SelfReplace::ViaHelper)
        }
        Err(e) => Err(e.into()),
    }
}

/// Launch the app again after exit (detached, no console window). The delay
/// lets this process finish exiting so the single-instance lock is released.
pub fn spawn_restart_helper(exe: &Path) {
    let script = format!(
        "Start-Sleep -Seconds 2; Start-Process -FilePath '{}'",
        ps_quote(exe)
    );
    spawn_ps_helper(&script);
}

/// Detached helper for the blocked-rename case: waits for this process to
/// exit, renames the old exe aside, puts the new one in place, installs the
/// prepared `versions.cfg.pending` and launches the new exe.
pub fn spawn_replace_helper(exe: &Path, tmp: &Path) {
    let old = super::config::old_exe_path(exe);
    // Rename-Item's -NewName takes a BARE file name, never a path.
    let old_name = file_name(&old);
    let cfg = super::config::versions_path();
    let cfg_pending = cfg.with_file_name("versions.cfg.pending");
    let script = format!(
        "Start-Sleep -Seconds 3; \
         Rename-Item -LiteralPath '{}' '{}' -Force -ErrorAction SilentlyContinue; \
         Rename-Item -LiteralPath '{}' '{}' -ErrorAction SilentlyContinue; \
         Copy-Item -LiteralPath '{}' '{}' -Force -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath '{}' -Force -ErrorAction SilentlyContinue; \
         Start-Process -FilePath '{}'",
        ps_quote(exe),
        ps_quote_str(&old_name),
        ps_quote(tmp),
        ps_quote_str(&new_name(tmp)),
        ps_quote(&cfg_pending),
        ps_quote(&cfg),
        ps_quote(&cfg_pending),
        ps_quote(exe),
    );
    spawn_ps_helper(&script);
}

/// New file name for the rename: strip the `.tmp` suffix (`x.exe.tmp` -> `x.exe`).
fn new_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().trim_end_matches(".tmp").to_string())
        .unwrap_or_default()
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Escape a path for a PowerShell single-quoted string ('' is the escape).
fn ps_quote(p: &Path) -> String {
    ps_quote_str(&p.display().to_string())
}

fn ps_quote_str(s: &str) -> String {
    s.replace('\'', "''")
}

fn spawn_ps_helper(script: &str) {
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", script]);
    crate::process::no_window(&mut cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match cmd.spawn() {
        Ok(_) => tracing::info!("spawned detached helper"),
        Err(e) => tracing::warn!("failed to spawn detached helper: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F9: PowerShell quoting (`''` is the escape inside single-quoted
    /// strings – a path with an apostrophe must not break the script) and
    /// the rename-name helpers (`new_name` strips the `.tmp` suffix,
    /// `file_name` never panics on an empty path).
    #[test]
    fn ps_quote_and_rename_names() {
        assert_eq!(ps_quote_str("plain"), "plain");
        assert_eq!(ps_quote_str("it's"), "it''s");
        assert_eq!(ps_quote_str("''"), "''''");
        assert_eq!(ps_quote(std::path::Path::new("a'b.exe")), "a''b.exe");
        // The `.tmp` suffix is stripped for the Rename-Item target name.
        assert_eq!(new_name(std::path::Path::new("C:/app/x.exe.tmp")), "x.exe");
        assert_eq!(new_name(std::path::Path::new("C:/app/x.exe")), "x.exe");
        // trim_end_matches removes ALL trailing ".tmp" occurrences.
        assert_eq!(new_name(std::path::Path::new("a.tmp.tmp")), "a");
        // Rename-Item takes a BARE name – the old exe keeps its ".old".
        assert_eq!(
            file_name(std::path::Path::new("C:/app/gimma-vid.exe.old")),
            "gimma-vid.exe.old"
        );
        assert_eq!(file_name(std::path::Path::new("")), "");
    }
}
