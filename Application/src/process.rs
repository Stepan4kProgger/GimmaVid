use anyhow::{Context, Result};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

pub type LineSink = Arc<dyn Fn(bool, &str) + Send + Sync>;

/// Windows only: suppress the console window of a child process. The app
/// is a GUI program (no console of its own), so every console child
/// (qjs/yt-dlp/ffmpeg/taskkill) would otherwise flash a black window on
/// each spawn – the version check alone spawns up to 36 such processes.
#[cfg(windows)]
pub fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn no_window(_cmd: &mut Command) {}

/// Redirect a child process's TEMP/TMP to the `bin\` data folder. Needed
/// for yt-dlp.exe: it is a PyInstaller onefile bundle that extracts itself
/// into %TEMP% on every launch, and on some machines the bootloader fails
/// there ("Could not create temporary directory", see yt-dlp issue #12812)
/// while ordinary writes to %TEMP% work. PyInstaller honours the TMP/TEMP
/// env vars (documented in its "using environment variables" section), so
/// pointing them at the known-writable data folder fixes it (2026-12-26:
/// the `bin\` folder replaced "next to the .exe" – the app root stays
/// clean).
///
/// Also sets PYTHONIOENCODING=utf-8 for the same (Python) child: without
/// it, pipe output is encoded with the locale codepage (cp1251 on
/// Russian Windows), so Cyrillic paths in e.g. "[download] Destination:
/// ..." arrive as non-UTF-8 bytes. The lossy reader in run_streamed
/// tolerates that now, but UTF-8 keeps the app log readable.
pub fn local_temp(cmd: &mut Command) {
    let dir = crate::config::bin_dir().to_string_lossy().into_owned();
    cmd.env("TEMP", &dir)
        .env("TMP", &dir)
        .env("PYTHONIOENCODING", "utf-8");
}

pub fn prepare(cmd: &mut Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(cmd);
}

pub fn kill_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    let mut cmd = Command::new("taskkill");
    no_window(&mut cmd);
    let _ = cmd
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Reads a child process pipe line by line, treating the bytes as opaque
/// and decoding them LOSSILY. The previous strict-UTF-8 reader
/// (`BufReader::lines()`) stopped at the first invalid byte and dropped
/// the pipe's read end – the child's next write then failed with
/// ERROR_BROKEN_PIPE (Python reports it as "[Errno 22] Invalid
/// argument") and the download died. Real case (2026-12-27): yt-dlp
/// printed "[download] Destination: <path>" with a cp1251-encoded
/// Cyrillic folder name, so EVERY playlist download (subfolder names
/// come from Russian playlist titles) failed with exit code 120 while
/// ASCII-only paths passed. The read end must stay open until the
/// child exits, whatever bytes it writes.
fn read_lines_lossy<R: Read + Send + 'static>(reader: R, is_out: bool, sink: Option<LineSink>) {
    let mut reader = BufReader::new(reader);
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                // Strip the line terminator (\n, or \r\n) before decoding.
                while matches!(buf.last(), Some(b'\n') | Some(b'\r')) {
                    buf.pop();
                }
                if let Some(s) = &sink {
                    s(is_out, &String::from_utf8_lossy(&buf));
                }
            }
            Err(e) => {
                // Abnormal stop (a clean EOF is Ok(0)). Log it – the old
                // code swallowed read errors silently, which is exactly
                // what hid the cp1251 bug for a whole session.
                tracing::warn!(
                    "{} pipe reader stopped: {e}",
                    if is_out { "stdout" } else { "stderr" }
                );
                break;
            }
        }
    }
}

/// The wait-loop poll intervals (plan item A8: named constants – the
/// values are the former inline literals; rationale: the poll-interval
/// trade-off comment inside `run_streamed`).
const STREAM_POLL_MS: u64 = 50;
const IDLE_POLL_MS: u64 = 150;

/// Runs an external process with line-by-line stdout/stderr streaming.
/// `pid_slot` publishes the pid; `cancel`/`pause` lead to kill_tree.
pub fn run_streamed(
    mut cmd: Command,
    pid_slot: &AtomicU32,
    cancel: &AtomicBool,
    pause: Option<&AtomicBool>,
    sink: Option<LineSink>,
) -> Result<ExitStatus> {
    prepare(&mut cmd);
    let mut child = cmd.spawn().context("spawn process")?;
    pid_slot.store(child.id(), Ordering::SeqCst);

    let stdout = child.stdout.take().context("no stdout")?;
    let stderr = child.stderr.take().context("no stderr")?;

    let sink_a = sink.clone();
    let t_out = std::thread::spawn(move || read_lines_lossy(stdout, true, sink_a));
    let t_err = std::thread::spawn(move || read_lines_lossy(stderr, false, sink));

    // Poll-interval trade-off (plan 2.3, option б): while the reader
    // threads are still live the pipes may deliver log lines at any
    // moment, so poll at 50 ms – cancel→kill latency stays invisible to
    // the user (the old 150 ms was visible). Once both pipes hit EOF the
    // child is about to exit anyway, so the old 150 ms pace is fine.
    // A blocking WaitForSingleObject on the child handle was rejected as
    // too costly: std::process::Child does not expose the handle, so it
    // would need child.id() + OpenProcess FFI (or a windows-sys
    // CreateProcess rewrite).
    // Plan item A5: the kill is EDGE-triggered. taskkill /F /T is already
    // recursive, and re-spawning it on every 50 ms poll iteration while
    // the child dies only added process spawns. One kill per call is
    // enough: once the flag is set it stays set (cancel), and a pause is
    // re-checked by the caller (resume starts a fresh run_streamed).
    let mut kill_sent = false;
    let status = loop {
        if !kill_sent
            && (cancel.load(Ordering::SeqCst) || pause.is_some_and(|p| p.load(Ordering::SeqCst)))
        {
            kill_tree(child.id());
            kill_sent = true;
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => {
                let streaming = !t_out.is_finished() || !t_err.is_finished();
                let ms = if streaming {
                    STREAM_POLL_MS
                } else {
                    IDLE_POLL_MS
                };
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
            Err(e) => {
                pid_slot.store(0, Ordering::SeqCst);
                return Err(e.into());
            }
        }
    };
    let _ = t_out.join();
    let _ = t_err.join();
    pid_slot.store(0, Ordering::SeqCst);
    Ok(status)
}

/// Fast, cheap variant for `--version`: return (stdout, stderr) as-is.
/// stderr is kept so the caller can log WHY a binary did not answer.
pub fn run_capture(mut cmd: Command) -> Result<(String, String)> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    no_window(&mut cmd);
    let out = cmd.output().context("spawn")?;
    Ok((
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn collect(data: Vec<u8>) -> Vec<String> {
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let l2 = lines.clone();
        read_lines_lossy(
            std::io::Cursor::new(data),
            true,
            Some(Arc::new(move |_is_out, s| {
                l2.lock().unwrap().push(s.to_string())
            })),
        );
        Arc::try_unwrap(lines).unwrap().into_inner().unwrap()
    }

    /// The 2026-12-27 bug: cp1251 bytes (a Cyrillic folder name in
    /// "[download] Destination: ...") made the strict UTF-8 reader stop
    /// silently, closing the pipe mid-download (child died with
    /// "[Errno 22] Invalid argument", exit code 120).
    #[test]
    fn invalid_utf8_bytes_do_not_stop_the_reader() {
        // cp1251 "Джем" = C4 E6 E5 EC (each byte invalid UTF-8 alone),
        // then an ASCII line, then a trailing partial line without \n.
        let data = vec![0xC4, 0xE6, 0xE5, 0xEC, b'\n', b'o', b'k', b'\n', b'x'];
        assert_eq!(
            collect(data),
            vec![
                "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}".to_string(),
                "ok".to_string(),
                "x".to_string()
            ]
        );
    }

    #[test]
    fn valid_utf8_crlf_and_partial_last_line() {
        let mut data = "Привет\r\nworld\n".as_bytes().to_vec();
        data.extend_from_slice(b"tail");
        assert_eq!(
            collect(data),
            vec![
                "Привет".to_string(),
                "world".to_string(),
                "tail".to_string()
            ]
        );
    }
}
