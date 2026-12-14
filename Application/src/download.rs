use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};
use uuid::Uuid;

use crate::{
    config::Config,
    cookies, filename, format, info, process,
    state::{AppState, DownloadHandle, Resumable, Status},
};

pub fn start(state: Arc<AppState>, url: String, cookies_raw: Option<String>) -> Uuid {
    let dir = state.config.read().directory.clone();
    let handle = Arc::new(DownloadHandle::new(url.clone(), dir));
    let id = handle.id;
    {
        let mut s = handle.state.lock();
        s.id = id;
        s.cookies = cookies_raw.clone();
    }
    tracing::info!("загрузка добавлена: {} ({})", trunc_url(&url), id);
    state.downloads.lock().insert(id, handle.clone());
    spawn_worker(state, handle, cookies_raw);
    id
}

fn trunc_url(url: &str) -> String {
    if url.chars().count() <= 80 {
        url.to_string()
    } else {
        let t: String = url.chars().take(79).collect();
        format!("{t}…")
    }
}

fn spawn_worker(state: Arc<AppState>, handle: Arc<DownloadHandle>, cookies_raw: Option<String>) {
    std::thread::Builder::new()
        .name(format!("dl-{}", handle.id))
        .spawn(move || {
            let outcome = run(&state, &handle, cookies_raw);
            match outcome {
                Ok(()) => {
                    if handle.pause.load(Ordering::SeqCst) {
                        handle.state.lock().status = Status::Paused;
                    }
                    // terminal state is already set inside run()
                }
                Err(e) => {
                    if handle.pause.load(Ordering::SeqCst) {
                        handle.state.lock().status = Status::Paused;
                    } else if handle.cancel.load(Ordering::SeqCst) {
                        state.finish_terminal(&handle, Status::Cancelled, None);
                    } else {
                        state.finish_terminal(&handle, Status::Error, Some(format!("{e:#}")));
                    }
                }
            }
        })
        .expect("spawn download worker");
}

fn run(
    state: &Arc<AppState>,
    handle: &Arc<DownloadHandle>,
    cookies_raw: Option<String>,
) -> Result<()> {
    let cfg = state.config.read().clone();

    // Resolve binaries via `which` (the config holds bare names; the real
    // files may lie next to the app .exe but not be on PATH).
    let yt_dlp_bin = match which(&cfg.yt_dlp_path) {
        Some(p) => p,
        None => anyhow::bail!("yt-dlp not found: {:?}", cfg.yt_dlp_path),
    };
    if which(&cfg.ffmpeg_path).is_none() {
        anyhow::bail!("ffmpeg not found: {:?}", cfg.ffmpeg_path);
    }
    if which(&cfg.js_runtime_path).is_none() {
        anyhow::bail!("qjs not found: {:?}", cfg.js_runtime_path);
    }
    std::fs::create_dir_all(&cfg.directory)?;

    let url = handle.state.lock().url.clone();
    // The cookie file goes next to the app .exe, NOT into the system
    // %TEMP%: on some machines writing to %TEMP% is denied (os error 5),
    // while the app already writes its config/history next to the .exe
    // (portable mode), so that directory is known-writable.
    let cookie_dir = exe_dir().unwrap_or_else(std::env::temp_dir);
    let cookies_path = cookies::write_netscape(
        cookies_raw.as_deref().unwrap_or(""),
        &url,
        &cookie_dir,
    )?;
    // yt-dlp's cache goes next to the .exe too (the default ~/.cache may
    // be denied on restricted machines); create it so yt-dlp never has to.
    let cache_dir = yt_dlp_cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    // The guard deletes the cookie file on EVERY exit path (success,
    // error, pause, cancel, panic) — cookies must never linger on disk.
    let cookie_guard = CookieFileGuard(cookies_path);
    let cookies_path = cookie_guard.0.as_deref();

    // info + formats (reusing resumable if present).
    // IMPORTANT: the guard must be dropped BEFORE the match. A guard created
    // in the match scrutinee (`match handle.state.lock()...`) lives until the
    // end of the whole match expression, so the `None` arm below would re-lock
    // the same non-reentrant parking_lot::Mutex (set_status / line below) and
    // self-deadlock — the worker would hold `handle.state` forever and the UI
    // thread would freeze on its next `h.state.lock()` (the "window hangs on
    // «Анализ…»" bug, fixed 2026-12-08).
    let resumable = handle.state.lock().resumable.clone();
    let (info, formats) = match resumable {
        Some(r) => (r.video_info, r.formats),
        None => {
            handle.set_status(Status::Analyzing, 1, 0);
            let info = info::fetch(
                &yt_dlp_bin,
                &url,
                cookies_path,
                &handle.pid,
                &handle.cancel,
            )?;
            if handle.pause.load(Ordering::SeqCst) {
                return Ok(());
            }
            let formats = format::select(&info.formats, &cfg.quality, cfg.compatibility_mode)?;
            let mut s = handle.state.lock();
            s.total_stages = if formats.combined { 3 } else { 5 };
            s.resumable = Some(Resumable {
                video_info: info.clone(),
                formats: formats.clone(),
                cookies_raw: cookies_raw.clone(),
            });
            (info, formats)
        }
    };

    let (final_name, final_path) = crate::state::final_filename(&info, &formats, &cfg);
    {
        let mut s = handle.state.lock();
        s.filename = Some(final_name);
        s.directory = cfg.directory.clone();
    }

    let prefix = format!(".ytdlp-{}", handle.id);
    let tmp_video = cfg.directory.join(format!(
        "{prefix}-video{}",
        filename::extension_for(
            formats.video_format.as_ref().and_then(|f| f.ext.as_deref()),
            true
        )
    ));
    let tmp_audio = cfg.directory.join(format!(
        "{prefix}-audio{}",
        filename::extension_for(
            formats.audio_format.as_ref().and_then(|f| f.ext.as_deref()),
            false
        )
    ));
    let tmp_combined = cfg.directory.join(format!(
        "{prefix}-combined{}",
        filename::extension_for(
            formats.video_format.as_ref().and_then(|f| f.ext.as_deref()),
            true
        )
    ));

    let sink = progress_sink(handle.clone());

    if formats.combined {
        handle.set_status(Status::DownloadingCombined, 2, 3);
        download_one(
            &cfg,
            &url,
            &formats.video_format_id,
            &tmp_combined,
            cookies_path,
            handle,
            sink,
        )?;
        if handle.pause.load(Ordering::SeqCst) {
            return Ok(());
        }
        if handle.cancel.load(Ordering::SeqCst) {
            state.finish_terminal(handle, Status::Cancelled, None);
            return Ok(());
        }
        std::fs::rename(&tmp_combined, &final_path)
            .with_context(|| format!("rename {tmp_combined:?} -> {final_path:?}"))?;
    } else {
        handle.set_status(Status::DownloadingVideo, 2, 5);
        download_one(
            &cfg,
            &url,
            &formats.video_format_id,
            &tmp_video,
            cookies_path,
            handle,
            sink.clone(),
        )?;
        if handle.pause.load(Ordering::SeqCst) {
            return Ok(());
        }

        let audio_id = formats
            .audio_format_id
            .as_deref()
            .context("no audio format")?;
        handle.set_status(Status::DownloadingAudio, 3, 5);
        download_one(
            &cfg,
            &url,
            audio_id,
            &tmp_audio,
            cookies_path,
            handle,
            sink.clone(),
        )?;
        if handle.pause.load(Ordering::SeqCst) {
            return Ok(());
        }

        handle.set_status(Status::Merging, 4, 5);
        merge(&cfg, &tmp_video, &tmp_audio, &final_path)?;
        if handle.pause.load(Ordering::SeqCst) {
            return Ok(());
        }
    }

    // Cookie-file cleanup happens in CookieFileGuard::drop (covers every
    // exit path, not just this one).
    state.finish_terminal(handle, Status::Completed, None);
    Ok(())
}

/// Deletes the temporary cookie file when dropped, so it never survives
/// an error, pause, cancel or panic. Cookies on disk are a security risk
/// (see HANDOFF §3), and stale `cookies-*.txt` files would pile up next
/// to the app .exe otherwise.
struct CookieFileGuard(Option<PathBuf>);

impl Drop for CookieFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn progress_sink(handle: Arc<DownloadHandle>) -> process::LineSink {
    Arc::new(move |_is_out, line| {
        let mut s = handle.state.lock();
        if let Some(info) = parse_progress(line) {
            if s.status.is_active() {
                s.progress = info.pct.min(100);
                // Update stats only when the line actually carries them.
                if info.speed_bps.is_some() {
                    s.speed_bps = info.speed_bps;
                }
                if info.eta_secs.is_some() {
                    s.eta_secs = info.eta_secs;
                }
                if info.total_bytes.is_some() {
                    s.total_bytes = info.total_bytes;
                }
            }
        }
        // yt-dlp output tail for the "Log" tab (bounded ring buffer).
        const CAP: usize = 300;
        if s.log_tail.len() >= CAP {
            s.log_tail.pop_front();
        }
        s.log_tail.push_back(line.to_string());
    })
}

/// What could be extracted from a yt-dlp download output line.
struct ProgressInfo {
    pct: u8,
    speed_bps: Option<f64>,
    eta_secs: Option<u32>,
    total_bytes: Option<u64>,
}

/// Parsing a `[download] …` line. Examples of real output:
/// `[download]  12.3% of  45.6MiB at  1.2MiB/s ETA 00:42`
/// `[download] 100% of 120.0MiB in 00:01:23` (without ETA)
fn parse_progress(line: &str) -> Option<ProgressInfo> {
    let rest = line.strip_prefix("[download]")?.trim_start();
    let (pct_part, tail) = rest.split_once('%')?;
    let pct: f64 = pct_part.trim().parse().ok()?;
    let tail = tail.trim_start();
    let mut info = ProgressInfo {
        pct: pct.round().clamp(0.0, 100.0) as u8,
        speed_bps: None,
        eta_secs: None,
        total_bytes: None,
    };
    // Total size: "of 45.6MiB …" (sometimes with a "~" prefix).
    if let Some(after_of) = tail.strip_prefix("of ") {
        if let Some(tok) = after_of.split_whitespace().next() {
            info.total_bytes = parse_size(tok.trim_start_matches('~'));
        }
    }
    // Speed: "at 1.2MiB/s".
    if let Some(pos) = tail.find(" at ") {
        if let Some(tok) = tail[pos + 4..].split_whitespace().next() {
            let tok = tok.strip_suffix("/s").unwrap_or(tok);
            info.speed_bps = parse_size(tok).map(|b| b as f64);
        }
    }
    // ETA: "ETA 00:42" / "ETA 01:02:03" / "ETA Unknown".
    if let Some(pos) = tail.find("ETA ") {
        if let Some(tok) = tail[pos + 4..].split_whitespace().next() {
            info.eta_secs = parse_eta(tok);
        }
    }
    Some(info)
}

/// "45.6MiB" / "1.2MiB" / "500" → number of bytes (powers of 1024).
fn parse_size(tok: &str) -> Option<u64> {
    let tok = tok.trim();
    let num_end = tok
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(tok.len());
    let (num_s, unit) = tok.split_at(num_end);
    let num: f64 = num_s.parse().ok()?;
    let mult: f64 = match unit {
        "" | "B" => 1.0,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0f64.powi(4),
        _ => return None,
    };
    Some((num * mult) as u64)
}

/// "00:42" / "01:02:03" → seconds; "Unknown"/"--:--" → None.
fn parse_eta(tok: &str) -> Option<u32> {
    let parts: Vec<&str> = tok.split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut secs: u32 = 0;
    for p in &parts {
        secs = secs.checked_mul(60)?.checked_add(p.parse::<u32>().ok()?)?;
    }
    Some(secs)
}

fn download_one(
    cfg: &Config,
    url: &str,
    format_id: &str,
    output: &Path,
    cookies: Option<&Path>,
    handle: &DownloadHandle,
    sink: process::LineSink,
) -> Result<()> {
    let (rt_key, rt_val) = js_runtime();
    let yt_dlp = which(&cfg.yt_dlp_path).unwrap_or_else(|| cfg.yt_dlp_path.clone());
    let mut cmd = std::process::Command::new(yt_dlp);
    cmd.arg(url)
        .args(["-f", format_id])
        .arg("--no-playlist")
        .arg(rt_key)
        .arg(rt_val)
        .args(["--remote-components", "ejs:github"])
        // Keep yt-dlp's cache next to the .exe, not in the user profile
        // (writing to ~/.cache may be denied on restricted machines).
        .arg("--cache-dir")
        .arg(yt_dlp_cache_dir())
        .arg("-o")
        .arg(output)
        .arg("--newline")
        .arg("--no-overwrites")
        .arg("--continue")
        .args(["--retries", "10"]);
    if let Some(c) = cookies {
        cmd.arg("--cookies").arg(c);
    }
    // PyInstaller onefile: redirect TEMP/TMP to the app folder (see
    // process::local_temp — the bootloader may fail on the system %TEMP%).
    process::local_temp(&mut cmd);
    let status = process::run_streamed(
        cmd,
        &handle.pid,
        &handle.cancel,
        Some(&handle.pause),
        Some(sink),
    )?;
    if !status.success() {
        // The log tail already holds yt-dlp's stdout+stderr lines; the
        // last non-empty ones usually carry the failure reason, so put
        // them into the error text (visible in "Details…" and history).
        let tail: Vec<String> = {
            let s = handle.state.lock();
            s.log_tail
                .iter()
                .rev()
                .filter(|l| !l.trim().is_empty())
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        };
        if tail.is_empty() {
            anyhow::bail!("yt-dlp download failed: {status}");
        }
        anyhow::bail!("yt-dlp download failed: {status}: {}", tail.join("\n"));
    }
    let meta = std::fs::metadata(output).with_context(|| format!("stat {output:?}"))?;
    if meta.len() == 0 {
        anyhow::bail!("downloaded file empty: {output:?}");
    }
    Ok(())
}

fn merge(cfg: &Config, video: &Path, audio: &Path, out: &Path) -> Result<()> {
    // Resolve ffmpeg via `which` (bare config name, file may live next
    // to the app .exe only) and hide the console window.
    let ffmpeg = which(&cfg.ffmpeg_path).unwrap_or_else(|| cfg.ffmpeg_path.clone());
    let try_merge = |explicit: bool| -> Result<bool> {
        let mut cmd = std::process::Command::new(&ffmpeg);
        process::no_window(&mut cmd);
        cmd.args(["-y", "-i"]).arg(video).arg("-i").arg(audio);
        if explicit {
            cmd.args(["-map", "0:v", "-map", "1:a"]);
        }
        cmd.args(["-c:v", "copy", "-c:a", "copy"]).arg(out);
        let st = cmd.status()?;
        Ok(st.success())
    };
    if try_merge(true)? || try_merge(false)? {
        Ok(())
    } else {
        anyhow::bail!("ffmpeg failed")
    }
}

pub fn pause(state: &Arc<AppState>, id: Uuid) -> bool {
    let handle = { state.downloads.lock().get(&id).cloned() };
    let Some(h) = handle else { return false };
    if !h.state.lock().status.is_active() {
        return false;
    }
    h.pause.store(true, Ordering::SeqCst);
    true
}

pub fn cancel(state: &Arc<AppState>, id: Uuid) -> bool {
    let handle = { state.downloads.lock().get(&id).cloned() };
    let Some(h) = handle else { return false };
    let st = h.state.lock().status;
    if st.is_terminal() {
        return false;
    }
    h.cancel.store(true, Ordering::SeqCst);
    h.pause.store(false, Ordering::SeqCst);
    true
}

/// Stop all active downloads and kill the child yt-dlp/ffmpeg processes.
/// Used when the application exits.
pub fn kill_all(state: &Arc<AppState>) {
    let handles: Vec<Arc<DownloadHandle>> = state.downloads.lock().values().cloned().collect();
    for h in handles {
        h.cancel.store(true, Ordering::SeqCst);
        h.pause.store(false, Ordering::SeqCst);
        let pid = h.pid.load(Ordering::SeqCst);
        if pid != 0 {
            process::kill_tree(pid);
        }
    }
}

pub fn resume(state: Arc<AppState>, id: Uuid) -> bool {
    let handle = { state.downloads.lock().get(&id).cloned() };
    let Some(h) = handle else { return false };
    if h.state.lock().status != Status::Paused {
        return false;
    }
    crate::state::reset_flags(&h);
    h.state.lock().status = Status::Analyzing;
    let cookies = h
        .state
        .lock()
        .resumable
        .as_ref()
        .and_then(|r| r.cookies_raw.clone());
    spawn_worker(state, h, cookies);
    true
}

pub fn retry(state: Arc<AppState>, id: Uuid) -> bool {
    let mut hist = state.history.lock();
    let Some(pos) = hist.items.iter().position(|i| i.id == id) else {
        return false;
    };
    let item = hist.items.remove(pos);
    let _ = hist.save();
    drop(hist);

    // Retry in the same directory as the original download, with the same
    // cookies (cookies live in memory only, never written to disk).
    let dir = item.directory.clone();
    let cookies = item
        .cookies
        .clone()
        .or_else(|| item.resumable.as_ref().and_then(|r| r.cookies_raw.clone()));
    let h = Arc::new(DownloadHandle::new(item.url.clone(), dir));
    {
        let mut s = h.state.lock();
        s.id = id;
        s.cookies = cookies.clone();
    }
    state.downloads.lock().insert(id, h.clone());
    spawn_worker(state, h, cookies);
    true
}

pub fn delete(state: &Arc<AppState>, id: Uuid) -> bool {
    // 1) active download
    if let Some(h) = state.downloads.lock().remove(&id) {
        h.cancel.store(true, Ordering::SeqCst);
        return true;
    }
    // 2) history
    let mut hist = state.history.lock();
    let Some(pos) = hist.items.iter().position(|i| i.id == id) else {
        return false;
    };
    let item = hist.items.remove(pos);
    let _ = hist.save();
    if item.status == Status::Completed {
        if let (Some(name), dir) = (&item.filename, &item.directory) {
            let _ = std::fs::remove_file(dir.join(name));
        }
    }
    true
}

pub(crate) fn which(prog: &Path) -> Option<std::path::PathBuf> {
    if prog.components().count() > 1 {
        return prog.exists().then(|| prog.to_path_buf());
    }
    // Look next to the application .exe first: yt-dlp/ffmpeg/qjs are placed exactly there
    if let Some(dir) = exe_dir() {
        if let Some(found) = find_in(&dir, prog) {
            return Some(found);
        }
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| find_in(&dir, prog))
}

fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// yt-dlp's cache directory. The default (`~/.cache/yt-dlp`) lives in the
/// user profile, and on some machines writing there is denied (os error
/// 5 — same machine also denied the system %TEMP%), so the cache is kept
/// next to the app .exe and passed via `--cache-dir`.
pub(crate) fn yt_dlp_cache_dir() -> PathBuf {
    exe_dir().unwrap_or_else(std::env::temp_dir).join("yt-dlp-cache")
}

fn find_in(dir: &Path, prog: &Path) -> Option<std::path::PathBuf> {
    let full = dir.join(prog);
    let exe = full.with_extension("exe");
    if exe.exists() {
        return Some(exe);
    }
    full.exists().then(|| full)
}

/// `--js-runtimes` with an explicit path to qjs (QuickJS-NG): qjs.exe may
/// lie next to the .exe, and yt-dlp does not look for it there on its own.
pub(crate) fn js_runtime() -> (String, String) {
    match which(Path::new("qjs")) {
        Some(p) => ("--js-runtimes".to_string(), format!("quickjs:{}", p.display())),
        None => ("--js-runtimes".to_string(), "quickjs".to_string()),
    }
}

/// Result of checking a required binary (yt-dlp / ffmpeg / qjs).
pub enum VersionCheck {
    /// The file is missing at the given path — the application cannot work.
    Missing,
    /// The file exists but did not answer the version check (corrupted,
    /// blocked by antivirus, wrong binary, etc.).
    Unresponsive,
    /// Version string (the first meaningful line of output).
    Ok(String),
}

/// Binary check: existence + answer to `--version` / `-version`.
/// Unlike `version_string`, distinguishes "file missing" from "unresponsive".
pub fn check_version(path: &Path, kind: &str) -> VersionCheck {
    // Spawn the RESOLVED path, not the raw config value: the config holds
    // a bare name ("qjs"), and the file may lie next to the app .exe but
    // not be on PATH — `which` knows how to find it.
    let resolved = match which(path) {
        Some(p) => p,
        None => return VersionCheck::Missing,
    };
    let mut cmd = std::process::Command::new(resolved);
    match kind {
        // yt-dlp and qjs answer `--version` with the version on the first
        // line (qjs prints the bare version, e.g. "0.18.0", verified on
        // quickjs-ng v0.18.0); ffmpeg answers `-version` with a sentence
        // where the version is the third word.
        "yt-dlp" | "qjs" => {
            cmd.arg("--version");
        }
        _ => {
            cmd.arg("-version");
        }
    }
    // yt-dlp is a PyInstaller onefile bundle: give it a writable temp dir
    // next to the app .exe (its bootloader may fail on the system %TEMP%).
    if kind == "yt-dlp" {
        process::local_temp(&mut cmd);
    }
    match process::run_capture(cmd) {
        Ok((s, err)) if kind == "yt-dlp" || kind == "qjs" => {
            let v = s.lines().next().unwrap_or("").trim().to_string();
            if v.is_empty() {
                if !err.trim().is_empty() {
                    last_error_note(&err);
                }
                VersionCheck::Unresponsive
            } else {
                VersionCheck::Ok(v)
            }
        }
        Ok((s, err)) => {
            let v = s
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(2))
                .map(|s| s.to_string())
                .unwrap_or_default();
            if v.is_empty() {
                if !err.trim().is_empty() {
                    last_error_note(&err);
                }
                VersionCheck::Unresponsive
            } else {
                VersionCheck::Ok(v)
            }
        }
        Err(e) => {
            tracing::warn!("проверка версий: {kind}: ошибка запуска: {e:#}");
            VersionCheck::Unresponsive
        }
    }
}

/// The bootloader/child error text is logged once per check run so the
/// "не отвечает" (unresponsive) diagnosis is visible in the app log.
fn last_error_note(err: &str) {
    let first = err.lines().next().unwrap_or("").trim();
    if !first.is_empty() {
        tracing::warn!("проверка версий: вывод ошибки: {first}");
    }
}

pub fn version_string(path: &Path, kind: &str) -> String {
    match check_version(path, kind) {
        VersionCheck::Ok(v) => v,
        _ => "—".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: f64 = 1024.0 * 1024.0;

    #[test]
    fn parse_full_line_with_speed_and_eta() {
        // Real yt-dlp line: percent, size, speed and ETA.
        let info = parse_progress("[download]  12.3% of  45.6MiB at  1.2MiB/s ETA 00:42")
            .expect("строка должна разбираться");
        assert_eq!(info.pct, 12);
        assert_eq!(info.total_bytes, Some((45.6 * MIB) as u64));
        // Speed is stored as whole bytes/s (the fractional part is dropped —
        // enough for display in the UI).
        assert_eq!(info.speed_bps, Some(((1.2 * MIB) as u64) as f64));
        assert_eq!(info.eta_secs, Some(42));
    }

    #[test]
    fn parse_line_without_speed_and_eta() {
        // Download completion: "in …" instead of "at … ETA …".
        let info =
            parse_progress("[download] 100% of 120.0MiB in 00:01:23").expect("строка разбираться должна");
        assert_eq!(info.pct, 100);
        assert_eq!(info.total_bytes, Some((120.0 * MIB) as u64));
        assert_eq!(info.speed_bps, None);
        assert_eq!(info.eta_secs, None);
    }

    #[test]
    fn parse_eta_unknown_is_none() {
        // yt-dlp writes "ETA Unknown" or "--:--:--" until the estimate is ready.
        let info = parse_progress("[download]  5.0% of ~1.2GiB at 3.4MiB/s ETA Unknown")
            .expect("строка разбираться должна");
        assert_eq!(info.total_bytes, Some((1.2 * 1024.0 * MIB) as u64));
        assert_eq!(info.eta_secs, None);
    }

    #[test]
    fn parse_pct_only_line() {
        // Intermediate line without size/speed/ETA.
        let info = parse_progress("[download]  47.8%").expect("строка разбираться должна");
        assert_eq!(info.pct, 48);
        assert_eq!(info.total_bytes, None);
        assert_eq!(info.speed_bps, None);
        assert_eq!(info.eta_secs, None);
    }

    #[test]
    fn parse_non_download_lines_rejected() {
        assert!(parse_progress("[info] Starting download").is_none());
        assert!(parse_progress("Обычный текст без метки").is_none());
        assert!(parse_progress("[download] not a percent").is_none());
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size("500"), Some(500));
        assert_eq!(parse_size("500B"), Some(500));
        assert_eq!(parse_size("1.5KiB"), Some(1536));
        assert_eq!(parse_size("45.6MiB"), Some((45.6 * MIB) as u64));
        assert_eq!(parse_size("2GiB"), Some(2 * 1024 * 1024 * 1024));
        assert_eq!(parse_size("1TiB"), Some(1024u64.pow(4)));
        // Unknown unit — None (speeds in yt-dlp lines are always
        // B/KiB/MiB/GiB, but better safe than sorry).
        assert_eq!(parse_size("1.2MB"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn parse_eta_formats() {
        assert_eq!(parse_eta("00:42"), Some(42));
        assert_eq!(parse_eta("01:02:03"), Some(3723));
        assert_eq!(parse_eta("0:05"), Some(5));
        // Garbage — None, without panicking.
        assert_eq!(parse_eta("Unknown"), None);
        assert_eq!(parse_eta("--:--"), None);
        assert_eq!(parse_eta("1:2:3:4"), None);
        assert_eq!(parse_eta(""), None);
    }
}
