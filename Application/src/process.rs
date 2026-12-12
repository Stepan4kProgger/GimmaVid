use anyhow::{Context, Result};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};

pub type LineSink = Arc<dyn Fn(bool, &str) + Send + Sync>;

/// Windows only: suppress the console window of a child process. The app
/// is a GUI program (no console of its own), so every console child
/// (node/yt-dlp/ffmpeg/taskkill) would otherwise flash a black window on
/// each spawn — the version check alone spawns up to 36 such processes.
#[cfg(windows)]
pub fn no_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub fn no_window(_cmd: &mut Command) {}

/// Redirect a child process's TEMP/TMP to the directory next to the app
/// .exe. Needed for yt-dlp.exe: it is a PyInstaller onefile bundle that
/// extracts itself into %TEMP% on every launch, and on some machines the
/// bootloader fails there ("Could not create temporary directory", see
/// yt-dlp issue #12812) while ordinary writes to %TEMP% work. PyInstaller
/// honours the TMP/TEMP env vars (documented in its "using environment
/// variables" section), so pointing them at the app folder fixes it.
pub fn local_temp(cmd: &mut Command) {
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        let dir = dir.to_string_lossy().into_owned();
        cmd.env("TEMP", &dir).env("TMP", &dir);
    }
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
    let t_out = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Some(s) = &sink_a {
                s(true, &line);
            }
        }
    });
    let t_err = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if let Some(s) = &sink {
                s(false, &line);
            }
        }
    });

    let status = loop {
        if cancel.load(Ordering::SeqCst) || pause.is_some_and(|p| p.load(Ordering::SeqCst)) {
            kill_tree(child.id());
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(150)),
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
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    no_window(&mut cmd);
    let out = cmd.output().context("spawn")?;
    Ok((
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}
