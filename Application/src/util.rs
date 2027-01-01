use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Last `n` non-empty lines of a line collection, in their ORIGINAL
/// order, joined with "\n". Whitespace-only lines are skipped.
///
/// Used to build failure texts from the bounded output tails of failed
/// child processes: the last non-empty stdout/stderr lines usually carry
/// the reason (`download_one`'s `log_tail`, `info::fetch`'s stderr tail).
/// Callers pass a forward iterator over the lines (e.g. `deque.iter()`);
/// the helper walks it backwards and collects at most `n` of them. The
/// caller is responsible for holding whatever lock protects the
/// collection for the duration of the call.
pub fn tail_lines(lines: impl DoubleEndedIterator<Item = impl AsRef<str>>, n: usize) -> String {
    let mut picked: Vec<String> = Vec::with_capacity(n);
    for line in lines.rev() {
        if picked.len() == n {
            break;
        }
        let line = line.as_ref();
        if !line.trim().is_empty() {
            picked.push(line.to_string());
        }
    }
    // `picked` is newest-first; restore the original order before joining.
    picked.reverse();
    picked.join("\n")
}

/// Per-process counter feeding the `atomic_write` tmp name. The tmp
/// suffix must be unique PER CALL, not per process: two threads of one
/// process share the pid, and `File::create` from the second would
/// truncate the first's in-flight tmp – corrupting the target on rename
/// (plan B1: concurrent `clear_saved` and `finish_terminal` writes to
/// `download-history.json`). 64-bit counter – a wrap-around collision
/// would need 2^64 concurrent writes, not reachable in practice.
static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Atomic replace: write `data` to a unique tmp file next to `path`
/// (fsync), then rename over the target (copy+delete fallback for a
/// locked target – see the comment below). Concurrent callers never
/// share a tmp file (plan B1).
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let fname = path.file_name().context("no filename")?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".{}.{}.{}.tmp",
        fname.to_string_lossy(),
        std::process::id(),
        seq
    ));
    {
        // Plan item B15: every failure path removes the tmp – a failed
        // create/write/sync used to leave `.{fname}.{pid}.{seq}.tmp`
        // garbage behind (and the old `?` on copy left it too).
        let mut f = match std::fs::File::create(&tmp) {
            Ok(f) => f,
            Err(e) => return Err(e).with_context(|| format!("create {tmp:?}")),
        };
        if let Err(e) = f.write_all(data).and_then(|_| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("write {tmp:?}"));
        }
    }
    // The rename is ALWAYS same-volume: the tmp is created in the TARGET's
    // parent directory (built above), so a cross-volume rename (HANDOFF
    // §1.3: D:→C: does not work) can never happen here (plan item B22).
    // The copy+delete fallback covers the OTHER rename failures – a locked
    // or sharing-violated target (antivirus, an open handle) – where a
    // copy can still succeed. This is the project's single atomic-write
    // helper: callers that used to hand-roll the copy fallback
    // (updater::version::save_local_versions) now get it here.
    if std::fs::rename(&tmp, path).is_err() {
        if let Err(e) = std::fs::copy(&tmp, path) {
            // Both rename AND copy failed: drop the tmp instead of leaking
            // it (plan item B15), then report.
            let _ = std::fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("copy {tmp:?} -> {path:?}"));
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

/// Remove stale atomic-write tmp files of `path`'s name in its directory
/// (plan item B15): `.{fname}.{pid}.{seq}.tmp` leftovers from crashed or
/// killed runs. Called once at startup, when no write can be in flight
/// (the instance lock is held; same discipline as
/// `download::sweep_stale_info_files`). Errors are logged, never fatal.
pub fn sweep_stale_tmp(path: &Path) {
    let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) else {
        return;
    };
    let Some(fname) = path.file_name().map(|f| f.to_string_lossy().into_owned()) else {
        return;
    };
    let prefix = format!(".{fname}.");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix) && name.ends_with(".tmp") {
            let p = entry.path();
            match std::fs::remove_file(&p) {
                Ok(()) => tracing::info!("removed stale tmp {}", p.display()),
                Err(e) => tracing::warn!("failed to remove stale tmp {}: {e}", p.display()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_lines_empty_buffer() {
        let lines: Vec<String> = Vec::new();
        assert_eq!(tail_lines(lines.iter(), 3), "");
    }

    #[test]
    fn tail_lines_fewer_lines_than_n() {
        let lines = ["a".to_string(), "b".to_string()];
        // Fewer lines than requested – everything is returned, in order.
        assert_eq!(tail_lines(lines.iter(), 5), "a\nb");
    }

    #[test]
    fn tail_lines_skips_blank_lines() {
        let lines = [
            "a".to_string(),
            "   ".to_string(), // whitespace-only – skipped
            "b".to_string(),
            String::new(), // empty – skipped
            "c".to_string(),
        ];
        assert_eq!(tail_lines(lines.iter(), 10), "a\nb\nc");
    }

    #[test]
    fn tail_lines_exact_n() {
        let lines = ["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(tail_lines(lines.iter(), 3), "a\nb\nc");
    }

    #[test]
    fn tail_lines_more_lines_than_n() {
        let lines: Vec<String> = (1..=10).map(|i| i.to_string()).collect();
        // Last 3 non-empty lines, in their original (oldest-first) order.
        assert_eq!(tail_lines(lines.iter(), 3), "8\n9\n10");
    }

    #[test]
    fn tail_lines_blank_tail_lines_do_not_count() {
        // Trailing blank lines are skipped, so the pick goes further back:
        // with n=3 the result is the last THREE non-empty lines (a, b, c),
        // not the last three lines of the buffer.
        let lines = [
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "".to_string(),
            "  ".to_string(),
        ];
        assert_eq!(tail_lines(lines.iter(), 3), "a\nb\nc");
    }

    #[test]
    fn atomic_write_overwrites_existing_file() {
        // The rename path must replace an existing target (versions.cfg,
        // config.json and history.json are all rewritten in place).
        let dir = std::env::temp_dir().join("gimma-vid-util-atomic-test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.txt");
        atomic_write(&path, b"first").unwrap();
        atomic_write(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn atomic_write_concurrent_writers_unique_tmp() {
        // Plan B1 stress: several threads of ONE process hammer the same
        // path. With pid-only tmp names the second thread's `File::create`
        // truncates the first's in-flight tmp – some calls then error (the
        // copy fallback finds no tmp) or the target ends up truncated or
        // interleaved. With per-call tmp names: every call is Ok, the final
        // file is exactly ONE complete payload, no tmp file is left behind.
        let dir = std::env::temp_dir().join("gimma-vid-util-atomic-stress");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.json");
        let handles: Vec<_> = (0u8..4)
            .map(|id| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let payload = vec![id; 4096];
                    for _ in 0..50 {
                        atomic_write(&path, &payload).expect("concurrent atomic_write failed");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let data = std::fs::read(&path).unwrap();
        assert_eq!(data.len(), 4096, "target truncated or mixed");
        assert!(data.iter().all(|&b| b == data[0]), "payloads interleaved");
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "tmp file left behind");
        std::fs::remove_dir_all(&dir).ok();
    }
}
