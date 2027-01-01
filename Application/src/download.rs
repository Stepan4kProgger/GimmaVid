use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock, atomic::Ordering},
    time::Duration,
};
use uuid::Uuid;

use crate::{
    config::Config,
    cookies, filename, format,
    format::FormatSelection,
    info, process,
    state::{AppState, DownloadHandle, PlaylistRequest, Resumable, Status},
};

/// Download-slot gate: limits how many downloads run at the same time
/// («Параллельные загрузки», default 2 – user decision 2026-12-27). Every
/// worker acquires a slot before `run()` and releases it afterwards; a
/// worker that cannot get a slot waits here with the «В очереди» status.
/// `None` in the config means unlimited (the behaviour before 2026-12-27,
/// when every `start()` spawned a thread that ran immediately).
///
/// Lock order (audited 2026-12-31, plan item 2.1): `GATE.active` is a
/// non-reentrant parking_lot mutex and is NEVER held while acquiring
/// `handle.state`, `state.config` or `state.downloads` – and no code path
/// needs both at the same time anyway: every `handle.state` guard is a
/// short-lived temporary (or scoped block) that is dropped before any
/// `GATE.active` acquisition, and `GATE.active` is only held across
/// `Condvar::wait_for` (which releases it while sleeping) or a short
/// scoped block. Keep it that way: never hold `GATE.active` while
/// acquiring another lock, and never hold a `handle.state` guard across
/// a `GATE.active` lock. Same discipline as HANDOFF §0.1 invariant 2 (a
/// guard bound in its own statement before a `match` must not outlive
/// that statement when any arm locks the same mutex).
struct SlotGate {
    /// Currently occupied slots.
    active: parking_lot::Mutex<usize>,
    /// Signalled on every release so waiters wake up immediately; the poll
    /// interval below is only a safety net (and a way to notice a limit
    /// change made while queued).
    changed: parking_lot::Condvar,
}

static GATE: SlotGate = SlotGate {
    active: parking_lot::Mutex::new(0),
    changed: parking_lot::Condvar::new(),
};

/// How long a queued worker sleeps between cancel-flag checks (the condvar
/// also wakes it immediately on every slot release).
const GATE_POLL: Duration = Duration::from_millis(250);

/// yt-dlp's own retry count for flaky network fragments (plan item A8:
/// named constant – the value is the former inline literal).
const YTDLP_RETRIES: &str = "10";

/// Log-line URL cap (plan item A8): 79 characters + the ellipsis make 80
/// visible columns. Named constant – the values are the former inline
/// literals.
const TRUNC_URL_MAX_CHARS: usize = 80;

/// Acquire a download slot; if all slots are busy, mark the row «В очереди»
/// and wait (woken by a slot release or after `GATE_POLL`). Returns false
/// when the download was cancelled while queued – the caller must finish
/// the row as Cancelled without running it.
fn acquire_slot(state: &Arc<AppState>, handle: &Arc<DownloadHandle>) -> bool {
    loop {
        // Cancel first: a download the user already cancelled must not
        // wait for a slot.
        if handle.cancel.load(Ordering::SeqCst) {
            return false;
        }
        // The limit is re-read on every pass: a change made in settings
        // while downloads are queued takes effect from the next wake-up.
        let limit = state.config.read().max_parallel_downloads;
        {
            let mut active = GATE.active.lock();
            if limit.is_none_or(|n| *active < n) {
                *active += 1;
                return true;
            }
        }
        // Busy: queue up. The status is set BEFORE the cancel re-check so
        // a cancel that lands in between is still noticed. The guard is a
        // temporary – dropped before `GATE.active` is locked below (lock
        // order: see the `SlotGate` doc comment).
        handle.state.lock().status = Status::Queued;
        if handle.cancel.load(Ordering::SeqCst) {
            return false;
        }
        // `wait_for` releases `GATE.active` while sleeping; the guard is
        // dropped at the end of this iteration, before the next pass locks
        // `state.config` / `handle.state` (lock order: see `SlotGate`).
        let mut guard = GATE.active.lock();
        GATE.changed.wait_for(&mut guard, GATE_POLL);
    }
}

/// Release a download slot and wake the queued workers.
fn release_slot() {
    // Scoped guard – dropped before `notify_all` and before any
    // `handle.state` lock the caller takes afterwards (lock order: see the
    // `SlotGate` doc comment).
    {
        let mut active = GATE.active.lock();
        *active = active.saturating_sub(1);
    }
    GATE.changed.notify_all();
}

/// RAII slot guard (plan item A7): releases the slot on Drop – both on a
/// normal return and while unwinding a panic. Created only after
/// `acquire_slot` returned true; its Drop must never run before that.
struct SlotGuard;

impl Drop for SlotGuard {
    fn drop(&mut self) {
        release_slot();
    }
}

/// Extract a printable message from a panic payload (plan item A7):
/// `&str`/`String` panics pass through as-is, anything else gets a
/// generic fallback.
fn panic_message(p: &dyn std::any::Any) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "неизвестная причина".to_string()
    }
}

pub fn start(state: Arc<AppState>, url: String, cookies_raw: Option<String>) -> Uuid {
    // One copy of the cookie blob per call; from here on it is shared by
    // Arc<str> (playlist entries clone the Arc, not the blob – plan 2.1).
    start_inner(state, url, cookies_raw.map(Arc::from), None)
}

/// Start a download; `playlist_folder` – the sanitized + uniquified
/// subfolder name for playlist entries (computed once per playlist in
/// `start_playlist`; `None` for regular videos). The row shows the real
/// destination right away: `directory` is the config directory joined
/// with the subfolder.
fn start_inner(
    state: Arc<AppState>,
    url: String,
    cookies_raw: Option<Arc<str>>,
    playlist_folder: Option<String>,
) -> Uuid {
    let base = state.config.read().directory.clone();
    let dir = match &playlist_folder {
        Some(f) => base.join(f),
        None => base,
    };
    let handle = Arc::new(DownloadHandle::new(url.clone(), dir));
    let id = handle.id;
    {
        let mut s = handle.state.lock();
        s.id = id;
        s.playlist_folder = playlist_folder;
    }
    // Cookies go into the in-memory store keyed by the download id – the
    // serialized state never carries them (plan area 5). The store mutex
    // is independent; no other lock is held here.
    if let Some(blob) = cookies_raw.as_ref() {
        state.cookie_store.put(id, blob.clone());
    }
    tracing::info!("загрузка добавлена: {} ({})", trunc_url(&url), id);
    state.downloads.insert(id, handle.clone());
    spawn_worker(state, handle, cookies_raw);
    id
}

/// Maximum length of a playlist subfolder name (the playlist title is
/// sanitized to this – folder names stay readable, shorter than file
/// names which use `max_filename_len`).
const PLAYLIST_FOLDER_MAX_LEN: usize = 100;

/// Start downloads for the selected playlist entries. The subfolder is
/// computed ONCE (sanitized playlist name, uniquified against existing
/// folders – user decision 2026-12-27: no dialogs, the target user must
/// not decide anything), so all entries land in the SAME folder. Returns
/// the number of started downloads.
pub fn start_playlist(
    state: &Arc<AppState>,
    url: &str,
    title: Option<&str>,
    entries: &[info::PlaylistEntry],
    cookies: Option<Arc<str>>,
) -> usize {
    let cfg = state.config.read().clone();
    let folder = if cfg.playlist_subfolder {
        title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .and_then(|t| {
                let name = filename::sanitize(t, PLAYLIST_FOLDER_MAX_LEN);
                let p = filename::unique_dir(&cfg.directory, &name);
                // Create it now: a second playlist with the same name
                // then gets " (2)" instead of colliding with this one.
                match std::fs::create_dir_all(&p) {
                    Ok(()) => p.file_name().map(|n| n.to_string_lossy().into_owned()),
                    Err(e) => {
                        tracing::warn!("плейлист: не удалось создать папку {p:?}: {e}");
                        None
                    }
                }
            })
    } else {
        None
    };
    let mut started = 0;
    for e in entries {
        // The cookie blob is shared by Arc – per entry only the refcount is
        // bumped, no O(n) copy of a large blob (plan item 2.1).
        start_inner(
            state.clone(),
            e.url.clone(),
            cookies.clone(),
            folder.clone(),
        );
        started += 1;
    }
    tracing::info!("плейлист {}: запущено {} загрузок", trunc_url(url), started);
    started
}

fn trunc_url(url: &str) -> String {
    if url.chars().count() <= TRUNC_URL_MAX_CHARS {
        url.to_string()
    } else {
        let t: String = url.chars().take(TRUNC_URL_MAX_CHARS - 1).collect();
        format!("{t}…")
    }
}

fn spawn_worker(state: Arc<AppState>, handle: Arc<DownloadHandle>, cookies_raw: Option<Arc<str>>) {
    // Clones for the spawn-failure path below: the closure takes the
    // originals (Arc clones are cheap refcount bumps).
    let state_fb = state.clone();
    let handle_fb = handle.clone();
    let spawned = std::thread::Builder::new()
        .name(format!("dl-{}", handle.id))
        .spawn(move || {
            // Slot gate («Параллельные загрузки»): the worker waits here
            // until a slot is free. Cancelled while queued – the row
            // finishes as Cancelled without ever running.
            if !acquire_slot(&state, &handle) {
                state.finish_terminal(&handle, Status::Cancelled, None);
                return;
            }
            // Plan item A7: RAII slot guard – the slot is released on
            // EVERY exit path, including a panic inside run() (unwinding
            // runs Drop), so a panicking worker can never leak a slot.
            let _slot = SlotGuard;
            // Pause while queued (defensive: the UI hides «Пауза» for
            // queued rows): give the slot back and mark as Paused.
            if handle.pause.load(Ordering::SeqCst) {
                handle.state.lock().status = Status::Paused;
                return;
            }
            // Plan item A7: panic boundary – a panicking run() used to
            // take the worker thread down WITHOUT a terminal status (the
            // row stayed on «Анализ…» forever). Catch the unwind, log it
            // and finish the row as Error through the same terminal path.
            // finish_terminal is idempotent (early return on an already
            // terminal row), so a panic AFTER run() set the terminal
            // status cannot double-finish.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&state, &handle, cookies_raw)
            }));
            match outcome {
                Ok(Ok(())) => {
                    if handle.pause.load(Ordering::SeqCst) {
                        handle.state.lock().status = Status::Paused;
                    }
                    // terminal state is already set inside run()
                }
                Ok(Err(e)) => {
                    if handle.pause.load(Ordering::SeqCst) {
                        handle.state.lock().status = Status::Paused;
                    } else if handle.cancel.load(Ordering::SeqCst) {
                        state.finish_terminal(&handle, Status::Cancelled, None);
                    } else {
                        state.finish_terminal(&handle, Status::Error, Some(format!("{e:#}")));
                    }
                }
                Err(p) => {
                    let msg = panic_message(&*p);
                    tracing::error!("download worker {} panicked: {msg}", handle.id);
                    state.finish_terminal(
                        &handle,
                        Status::Error,
                        Some(format!("внутренняя ошибка загрузки: {msg}")),
                    );
                }
            }
        });
    if let Err(e) = spawned {
        // Thread-spawn failure (resource exhaustion) must never panic the
        // app (was `.expect("spawn download worker")`, plan item 2.1): log
        // it, surface it to the user through the same toast queue download
        // errors use (`AppState::notify`), and finish the row through the
        // same terminal path a worker error takes – the row must not be
        // left stuck on «Анализ…» forever.
        tracing::error!("не удалось запустить поток загрузки {}: {e}", handle_fb.id);
        state_fb.finish_terminal(
            &handle_fb,
            Status::Error,
            Some(format!("не удалось запустить поток загрузки: {e}")),
        );
        let name = trunc_url(&handle_fb.state.lock().url);
        state_fb.notify(format!("Не удалось запустить загрузку: {name}"), false);
    }
}

fn run(
    state: &Arc<AppState>,
    handle: &Arc<DownloadHandle>,
    // Shared cookie blob (Arc<str>): cloning it inside `run` only bumps a
    // refcount – the blob itself is copied once per start (plan item 2.1).
    cookies_raw: Option<Arc<str>>,
) -> Result<()> {
    // Setup (plan item 2.1 – the old `run()` head): resolved binaries,
    // effective directory, cookie temp file, yt-dlp cache.
    let prep = prepare_run(state, handle, cookies_raw.as_deref())?;

    // Info + formats (the old `run()` middle): a paused run or a playlist
    // URL ends the run early.
    let Some((info, formats)) = analyze_run(state, handle, &prep, cookies_raw.as_ref())? else {
        return Ok(());
    };

    let (final_name, final_path) =
        crate::state::final_filename(&info, &formats, &prep.cfg, &prep.dir);
    {
        let mut s = handle.state.lock();
        s.filename = Some(final_name);
        s.directory = prep.dir.clone();
    }

    // The mode table (plan item 2.1 – the old three download/rename
    // branches differed only in flags and temp names): one table, one
    // shared control flow.
    let prefix = format!(".ytdlp-{}", handle.id);
    let phases = phase_table(&prep.cfg, &formats, &prep.dir, &prefix);
    // Plan A1: the analysis dump for `--load-info-json` (used only when the
    // file exists – see `info_file_to_use` in `download_one`). Same path on
    // every resume/retry of the same id.
    let info_file = info_file_path(handle.id);
    if !run_phases(
        state,
        handle,
        &prep,
        &formats,
        &phases,
        &final_path,
        &info_file,
    )? {
        return Ok(());
    }

    // Cookie-file cleanup happens in CookieFileGuard::drop (covers every
    // exit path, not just this one).
    finalize_run(state, handle);
    Ok(())
}

/// Everything `run()` needs that does not depend on the yt-dlp analysis
/// (plan item 2.1 – extracted from the old `run()` head).
struct PreparedRun {
    cfg: Config,
    /// Resolved yt-dlp path (`which` over the bare config value).
    yt_dlp_bin: PathBuf,
    url: String,
    /// Effective download directory: the config directory joined with the
    /// playlist subfolder (playlist entries).
    dir: PathBuf,
    /// Owns the temporary cookie file; deleted on EVERY exit path.
    cookie_guard: CookieFileGuard,
}

impl PreparedRun {
    /// Path of the cookie file for yt-dlp, or `None` when there were no
    /// cookies (the file is owned by the guard – see `CookieFileGuard`).
    fn cookies_path(&self) -> Option<&Path> {
        self.cookie_guard.0.as_deref()
    }
}

/// Setup phase of `run()` (plan item 2.1): resolve the required binaries
/// via `which`, compute + create the effective download directory, write
/// the cookie temp file and make sure the yt-dlp cache folder exists.
fn prepare_run(
    state: &Arc<AppState>,
    handle: &Arc<DownloadHandle>,
    cookies_raw: Option<&str>,
) -> Result<PreparedRun> {
    let cfg = state.config.read().clone();

    // Resolve binaries via `which` (the config holds bare names; the real
    // files may lie in the `bin\` data folder but not be on PATH).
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
    // Effective download directory: playlist entries go into their
    // playlist subfolder (the name was stored at start – sanitized and
    // uniquified once for the whole playlist), regular videos into the
    // configured directory. The config directory is re-read on every
    // run/resume, so a folder changed mid-download is honoured.
    let playlist_folder = handle.state.lock().playlist_folder.clone();
    let dir = match &playlist_folder {
        Some(f) => cfg.directory.join(f),
        None => cfg.directory.clone(),
    };
    std::fs::create_dir_all(&dir)?;

    let url = handle.state.lock().url.clone();
    // The cookie file goes into the `bin\` data folder, NOT into the
    // system %TEMP%: on some machines writing to %TEMP% is denied (os
    // error 5), while the app already writes its config/history there
    // (portable mode), so that directory is known-writable.
    let cookie_dir = crate::config::bin_dir();
    let cookies_path = cookies::write_netscape(cookies_raw.unwrap_or(""), &url, &cookie_dir)?;
    // yt-dlp's cache goes into `bin\` too (the default ~/.cache may be
    // denied on restricted machines); create it so yt-dlp never has to.
    let cache_dir = yt_dlp_cache_dir();
    if let Err(e) = std::fs::create_dir_all(&cache_dir) {
        // Non-fatal (the download proceeds/fails as before), but the reason
        // must not be swallowed silently (plan item 2.1): on restricted
        // machines yt-dlp then fails writing its sigfuncs cache, and the
        // log is the only place that shows why.
        tracing::warn!("не удалось создать папку кэша yt-dlp {cache_dir:?}: {e}");
    }
    // The guard deletes the cookie file on EVERY exit path (success,
    // error, pause, cancel, panic) – cookies must never linger on disk.
    let cookie_guard = CookieFileGuard(cookies_path);
    Ok(PreparedRun {
        cfg,
        yt_dlp_bin,
        url,
        dir,
        cookie_guard,
    })
}

/// Analysis phase of `run()` (plan item 2.1): info + formats, reusing the
/// resumable entry when the worker was paused/resumed mid-download.
/// Returns `None` when the run ended early: paused right after the
/// analysis, or the URL turned out to be a playlist.
fn analyze_run(
    state: &Arc<AppState>,
    handle: &Arc<DownloadHandle>,
    prep: &PreparedRun,
    cookies_raw: Option<&Arc<str>>,
) -> Result<Option<(info::VideoInfo, FormatSelection)>> {
    // info + formats (reusing resumable if present).
    // IMPORTANT: the guard must be dropped BEFORE the match. A guard created
    // in the match scrutinee (`match handle.state.lock()...`) lives until the
    // end of the whole match expression, so the `None` arm below would re-lock
    // the same non-reentrant parking_lot::Mutex (set_status / line below) and
    // self-deadlock – the worker would hold `handle.state` forever and the UI
    // thread would freeze on its next `h.state.lock()` (the "window hangs on
    // «Анализ…»" bug, fixed 2026-12-08). Same discipline as the `SlotGate`
    // lock-order rule: a guard never outlives its statement when another lock
    // is taken inside it (HANDOFF §0.1 invariant 2 – keep as is).
    let resumable = handle.state.lock().resumable.clone();
    let (info, formats) = match resumable {
        Some(r) => (r.video_info, r.formats),
        None => {
            handle.set_status(Status::Analyzing, 1, 0);
            // Plan A1: the analysis dump is saved under a name derived from
            // the download id – the download phase hands it back to yt-dlp
            // via `--load-info-json` instead of re-extracting the video.
            let info = info::fetch(
                &prep.yt_dlp_bin,
                &prep.url,
                prep.cookies_path(),
                Some(&info_file_path(handle.id)),
                &handle.pid,
                &handle.cancel,
            )?;
            if handle.pause.load(Ordering::SeqCst) {
                return Ok(None);
            }
            match info {
                // A playlist is not a download: the entry list is handed
                // over to the UI (the «Плейлист» dialog or, per the
                // reaction setting, a silent mass start). This row is
                // removed WITHOUT a history entry – the playlist itself
                // was never a download.
                info::FetchOutcome::Playlist(pl) => {
                    tracing::info!(
                        "плейлист обнаружен: {} (элементов: {}), строка удалена",
                        trunc_url(&prep.url),
                        pl.entries.len()
                    );
                    state.downloads.remove(handle.id);
                    state.playlist_queue.push_back(PlaylistRequest {
                        url: prep.url.clone(),
                        title: pl.title,
                        entries: pl.entries,
                        cookies: cookies_raw.cloned(),
                    });
                    return Ok(None);
                }
                // The saved dump path (`_saved`) is deliberately ignored:
                // the path is deterministic from the id (`info_file_path`),
                // and `download_one` re-checks the file on disk anyway.
                info::FetchOutcome::Video(info, _saved) => {
                    let formats = if prep.cfg.audio_only {
                        format::select_audio(&info.formats, &prep.cfg.audio_format)?
                    } else {
                        format::select(
                            &info.formats,
                            &prep.cfg.quality,
                            prep.cfg.compatibility_mode,
                        )?
                    };
                    let mut s = handle.state.lock();
                    s.total_stages = RunMode::of(&formats).total_stages();
                    // Cookies are NOT stored here – they live in the
                    // cookie store keyed by the download id (plan area 5).
                    s.resumable = Some(Resumable {
                        video_info: info.clone(),
                        formats: formats.clone(),
                    });
                    (info, formats)
                }
            }
        }
    };
    Ok(Some((info, formats)))
}

/// The three download shapes `run()` supports (plan item 2.1 – the
/// «mode → flags → temp prefix» table replaces the three nearly identical
/// download/rename branches). The modes differ ONLY in the yt-dlp flags,
/// the temp-file names and the status transitions; the control flow in
/// [`phase_table`] + [`run_phases`] is shared.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunMode {
    /// Music/podcasts (`cfg.audio_only`): ONE `yt-dlp -x --audio-format`
    /// command extracts the audio stream into the target container – no
    /// temp video, no merge.
    AudioOnly,
    /// Video+audio in one stream: ONE yt-dlp command, no extra flags.
    Combined,
    /// Video and audio streams downloaded separately, then merged.
    Separate,
}

impl RunMode {
    /// The mode a format selection describes (the same conditions as the
    /// old `if formats.audio_only … else if formats.combined …` branches).
    fn of(formats: &FormatSelection) -> Self {
        if formats.audio_only {
            RunMode::AudioOnly
        } else if formats.combined {
            RunMode::Combined
        } else {
            RunMode::Separate
        }
    }

    /// Total number of stages the row shows for this mode («stage/total»)
    /// – the old hard-coded 2/3/5 per branch.
    fn total_stages(self) -> u8 {
        match self {
            RunMode::AudioOnly => 2,
            RunMode::Combined => 3,
            RunMode::Separate => 5,
        }
    }
}

/// Which stream a phase downloads – the format id fed to `-f`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseFormat {
    Video,
    Audio,
}

/// What happens after a download phase finishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PhaseEnd {
    /// Single-phase modes (audio-only, combined): the temp file is
    /// renamed to the final name; a cancel landing in between finishes
    /// the row as Cancelled first.
    RenameToFinal,
    /// Separate mode: only the pause flag is re-checked between phases
    /// (a cancel fails the current `download_one`, and the worker maps
    /// the error to Cancelled – same as before the table existed).
    PauseOnly,
}

/// One row of the mode table: a single yt-dlp invocation of a download.
struct RunPhase {
    /// Row status while the phase runs («Скачивание видео…» etc.).
    status: Status,
    /// Stage number of this phase (for the «stage/total» row).
    stage: u8,
    /// Which stream feeds `-f`.
    format: PhaseFormat,
    /// Temp file the stream downloads into – `.ytdlp-<id>` prefixed, so
    /// the cancel/crash cleanup in `finish_terminal` catches it.
    output: PathBuf,
    /// Extra yt-dlp arguments: empty for the video paths,
    /// `-x --audio-format …` for audio-only downloads.
    extra: Vec<String>,
    /// What happens after the phase.
    end: PhaseEnd,
}

/// Build the mode table (plan item 2.1): one row per yt-dlp invocation,
/// in execution order. The temp-file suffixes and the extra flags are
/// the ONLY things the modes differ in; the names keep exactly what the
/// old branches used (`.ytdlp-<id>-video<ext>`, `.ytdlp-<id>-audio<ext>`,
/// `.ytdlp-<id>-combined<ext>`, and `.ytdlp-<id>-audio.<container>` for
/// the audio-only target – yt-dlp rewrites the template extension to the
/// SOURCE stream's one for the download and the post-processor converts
/// back to the target extension).
fn phase_table(cfg: &Config, formats: &FormatSelection, dir: &Path, prefix: &str) -> Vec<RunPhase> {
    // Temp-file extensions (the same `extension_for` calls as the old
    // branches): the video streams take the container of the chosen video
    // format, the audio streams the one of the chosen audio format.
    let video_ext = filename::extension_for(
        formats.video_format.as_ref().and_then(|f| f.ext.as_deref()),
        true,
    );
    let audio_ext = filename::extension_for(
        formats.audio_format.as_ref().and_then(|f| f.ext.as_deref()),
        false,
    );
    match RunMode::of(formats) {
        // ONE yt-dlp command extracts the audio into the target container.
        RunMode::AudioOnly => vec![RunPhase {
            status: Status::DownloadingAudio,
            stage: 2,
            format: PhaseFormat::Audio,
            output: dir.join(format!("{prefix}-audio.{}", cfg.audio_format)),
            extra: vec![
                "-x".to_string(),
                "--audio-format".to_string(),
                cfg.audio_format.clone(),
            ],
            end: PhaseEnd::RenameToFinal,
        }],
        // ONE yt-dlp command – video and audio already in one stream.
        RunMode::Combined => vec![RunPhase {
            status: Status::DownloadingCombined,
            stage: 2,
            format: PhaseFormat::Video,
            output: dir.join(format!("{prefix}-combined{video_ext}")),
            extra: vec![],
            end: PhaseEnd::RenameToFinal,
        }],
        // Video stream + audio stream downloaded separately, then merged.
        RunMode::Separate => vec![
            RunPhase {
                status: Status::DownloadingVideo,
                stage: 2,
                format: PhaseFormat::Video,
                output: dir.join(format!("{prefix}-video{video_ext}")),
                extra: vec![],
                end: PhaseEnd::PauseOnly,
            },
            RunPhase {
                status: Status::DownloadingAudio,
                stage: 3,
                format: PhaseFormat::Audio,
                output: dir.join(format!("{prefix}-audio{audio_ext}")),
                extra: vec![],
                end: PhaseEnd::PauseOnly,
            },
        ],
    }
}

/// Execute the mode table (plan item 2.1 – replaces the three branch
/// bodies): one `download_one` per phase with the phase's status /
/// format / flags / temp file, then the phase's tail (pause re-check;
/// for the single-phase modes cancel → Cancelled + rename to the final
/// name). The separate mode merges its two temp streams afterwards.
/// Returns false when the run ended early – paused (the worker leaves
/// the row Paused) or cancelled (the row was already finished as
/// Cancelled here); the caller must NOT mark it Completed.
fn run_phases(
    state: &Arc<AppState>,
    handle: &Arc<DownloadHandle>,
    prep: &PreparedRun,
    formats: &FormatSelection,
    phases: &[RunPhase],
    final_path: &Path,
    info_file: &Path,
) -> Result<bool> {
    // One sink for the whole run; every phase gets its own clone (an Arc
    // refcount bump – same as the old `sink.clone()` per call).
    let sink = progress_sink(handle.clone());
    let mode = RunMode::of(formats);
    let total = mode.total_stages();
    for phase in phases {
        // The format id is resolved per phase, at the point the old
        // branches checked it (before the status change).
        let format_id = match phase.format {
            PhaseFormat::Video => formats.video_format_id.as_str(),
            PhaseFormat::Audio => formats
                .audio_format_id
                .as_deref()
                .context("no audio format")?,
        };
        handle.set_status(phase.status, phase.stage, total);
        let extra: Vec<&str> = phase.extra.iter().map(String::as_str).collect();
        download_one(&DownloadParams {
            cfg: &prep.cfg,
            url: &prep.url,
            format_id,
            output: &phase.output,
            extra: &extra,
            cookies: prep.cookies_path(),
            info_file: Some(info_file),
            handle,
            sink: sink.clone(),
        })?;
        if handle.pause.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match phase.end {
            PhaseEnd::PauseOnly => {}
            PhaseEnd::RenameToFinal => {
                if handle.cancel.load(Ordering::SeqCst) {
                    state.finish_terminal(handle, Status::Cancelled, None);
                    return Ok(false);
                }
                std::fs::rename(&phase.output, final_path)
                    .with_context(|| format!("rename {:?} -> {final_path:?}", phase.output))?;
            }
        }
    }
    // The separate mode merges the two downloaded streams into the final
    // file (the single-phase modes rename instead – see `PhaseEnd`).
    if mode == RunMode::Separate {
        handle.set_status(Status::Merging, 4, 5);
        merge(&prep.cfg, &phases[0].output, &phases[1].output, final_path)?;
        if handle.pause.load(Ordering::SeqCst) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// End of a successful run (plan item 2.1 – the old `run()` tail): the
/// row is Completed (history + journal entry written there). Cookie-file
/// cleanup happens in `CookieFileGuard::drop` (covers every exit path,
/// not just this one).
fn finalize_run(state: &Arc<AppState>, handle: &Arc<DownloadHandle>) {
    state.finish_terminal(handle, Status::Completed, None);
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
        // Parsing and allocation happen OUTSIDE the lock (plan item 2.1):
        // the UI thread takes `handle.state` for its row snapshots every
        // frame, so the guard below must cover only the cheap mutation –
        // never string parsing or heap allocation.
        let info = parse_progress(line);
        let owned = line.to_string();
        let mut s = handle.state.lock();
        if let Some(info) = info
            && s.status.is_active()
        {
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
        // Every line (stdout AND stderr) goes into the tail – kept unfiltered
        // on purpose: the «Журнал приложения» tab shows it for support, and
        // `download_one` builds its failure text from the last non-empty
        // lines (usually stderr lines, which carry no progress). Bounded
        // ring buffer – one push per line, cheap.
        const CAP: usize = 300;
        if s.log_tail.len() >= CAP {
            s.log_tail.pop_front();
        }
        s.log_tail.push_back(owned);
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
    if let Some(after_of) = tail.strip_prefix("of ")
        && let Some(tok) = after_of.split_whitespace().next()
    {
        info.total_bytes = parse_size(tok.trim_start_matches('~'));
    }
    // Speed: "at 1.2MiB/s".
    if let Some(pos) = tail.find(" at ")
        && let Some(tok) = tail[pos + 4..].split_whitespace().next()
    {
        let tok = tok.strip_suffix("/s").unwrap_or(tok);
        info.speed_bps = parse_size(tok).map(|b| b as f64);
    }
    // ETA: "ETA 00:42" / "ETA 01:02:03" / "ETA Unknown".
    if let Some(pos) = tail.find("ETA ")
        && let Some(tok) = tail[pos + 4..].split_whitespace().next()
    {
        info.eta_secs = parse_eta(tok);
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

/// Everything one `download_one` invocation needs (plan item 2.1: the
/// 8-parameter list becomes one struct). Built per phase in `run_phases`
/// from the run context ([`PreparedRun`]) and the mode table
/// ([`RunPhase`]).
struct DownloadParams<'a> {
    cfg: &'a Config,
    url: &'a str,
    /// Format id for `-f` (the video or the audio stream, per phase).
    format_id: &'a str,
    /// Temp file the stream downloads into (`.ytdlp-<id>` prefixed).
    output: &'a Path,
    /// Extra yt-dlp arguments, mode-specific: empty for the video paths,
    /// `["-x", "--audio-format", …]` for audio-only downloads.
    extra: &'a [&'a str],
    cookies: Option<&'a Path>,
    /// The analysis dump for `--load-info-json` (plan A1); used only when
    /// the file still exists on disk (`info_file_to_use`).
    info_file: Option<&'a Path>,
    handle: &'a DownloadHandle,
    sink: process::LineSink,
}

fn download_one(params: &DownloadParams) -> Result<()> {
    let (rt_key, rt_val) = js_runtime();
    let yt_dlp = which(&params.cfg.yt_dlp_path).unwrap_or_else(|| params.cfg.yt_dlp_path.clone());
    let mut cmd = std::process::Command::new(yt_dlp);
    // Plan A1: hand yt-dlp the analysis dump instead of re-extracting the
    // video from the site – the download phase measured 33.1 s -> 1.8 s on
    // 2026-12-31 (bundled yt-dlp 2026.12.12). The URL positional is NOT
    // passed when the dump is used: yt-dlp ignores it anyway and warns on
    // every run ("URLs are ignored due to --load-info-json"), and the log
    // tail feeds the user-visible error texts. A missing dump (write
    // failed, deleted by hand) falls back to the regular extraction – the
    // old behaviour. A dump that went stale between analysis and download
    // (paused for hours, video became unavailable) fails the row; «Повтор»
    // re-analyses from scratch and saves a fresh dump.
    match info_file_to_use(params.info_file) {
        Some(p) => {
            cmd.arg("--load-info-json").arg(p);
        }
        None => {
            cmd.arg(params.url);
        }
    }
    cmd.args(["-f", params.format_id])
        .args(params.extra)
        .arg("--no-playlist")
        .arg(rt_key)
        .arg(rt_val)
        .args(["--remote-components", "ejs:github"])
        // Keep yt-dlp's cache in the `bin\` data folder, not in the user
        // profile (writing to ~/.cache may be denied on restricted machines).
        .arg("--cache-dir")
        .arg(yt_dlp_cache_dir())
        .arg("-o")
        .arg(params.output)
        .arg("--newline")
        .arg("--no-overwrites")
        .arg("--continue")
        .args(["--retries", YTDLP_RETRIES]);
    if let Some(c) = params.cookies {
        cmd.arg("--cookies").arg(c);
    }
    // PyInstaller onefile: redirect TEMP/TMP to the app folder (see
    // process::local_temp – the bootloader may fail on the system %TEMP%).
    process::local_temp(&mut cmd);
    let status = process::run_streamed(
        cmd,
        &params.handle.pid,
        &params.handle.cancel,
        Some(&params.handle.pause),
        Some(params.sink.clone()),
    )?;
    if !status.success() {
        // The log tail already holds yt-dlp's stdout+stderr lines; the
        // last non-empty ones usually carry the failure reason, so put
        // them into the error text (visible in "Details…" and history).
        let tail = {
            let s = params.handle.state.lock();
            crate::util::tail_lines(s.log_tail.iter(), 3)
        };
        if tail.is_empty() {
            anyhow::bail!("yt-dlp download failed: {status}");
        }
        anyhow::bail!("yt-dlp download failed: {status}: {tail}");
    }
    let meta =
        std::fs::metadata(params.output).with_context(|| format!("stat {:?}", params.output))?;
    if meta.len() == 0 {
        anyhow::bail!("downloaded file empty: {:?}", params.output);
    }
    Ok(())
}

/// The analysis dump to use for the download phase (plan A1): only when
/// the file still exists on disk; otherwise the regular extraction.
fn info_file_to_use(info_file: Option<&Path>) -> Option<&Path> {
    info_file.filter(|p| p.exists())
}

/// Path of the analysis dump of a download (plan A1): the `bin\` data
/// folder – the known-writable location shared with the cookie file and
/// the yt-dlp cache (system %TEMP% may be denied on restricted
/// machines). The name is derived from the download UUID, which is
/// stable across pause/resume and retry (retry keeps the original id),
/// so no struct has to carry the path around. Stale files of crashed
/// runs are swept at startup (`sweep_stale_info_files`).
pub(crate) fn info_file_path(id: Uuid) -> PathBuf {
    crate::config::bin_dir().join(format!("info-{id}.json"))
}

/// Delete the analysis dump of a download (plan A1). Idempotent – a
/// missing file is not an error (the dump was never saved, or an earlier
/// cleanup already removed it).
pub(crate) fn remove_info_file(id: Uuid) {
    let _ = std::fs::remove_file(info_file_path(id));
}

/// Startup sweep (plan A1): remove leftover `info-*.json` dumps of runs
/// that died before `finish_terminal`/`delete` could remove them. No
/// download can be in flight at startup (nothing resumes across
/// restarts), so every dump in `bin\` is stale by definition.
pub(crate) fn sweep_stale_info_files() {
    let Ok(rd) = std::fs::read_dir(crate::config::bin_dir()) else {
        return;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with("info-") && name.ends_with(".json") {
            let _ = std::fs::remove_file(e.path());
        }
    }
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
    // The service clones the handle out (its map guard is released
    // inside), then a temporary `handle.state` guard – the same
    // downloads→state order the UI uses; `GATE` is private to this module
    // and never held here (lock order: see the `SlotGate` doc).
    let handle = state.downloads.get(id);
    let Some(h) = handle else { return false };
    let st = h.state.lock().status;
    // Queued: the download has not started yet – pausing is meaningless
    // (the UI hides the «Пауза» button for queued rows anyway).
    if st == Status::Queued || !st.is_active() {
        return false;
    }
    h.pause.store(true, Ordering::SeqCst);
    true
}

pub fn cancel(state: &Arc<AppState>, id: Uuid) -> bool {
    // Same lock pattern as `pause` (see the `SlotGate` lock-order note).
    let handle = state.downloads.get(id);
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
    let handles: Vec<Arc<DownloadHandle>> = state.downloads.snapshot();
    for h in handles {
        h.cancel.store(true, Ordering::SeqCst);
        h.pause.store(false, Ordering::SeqCst);
        let pid = h.pid.load(Ordering::SeqCst);
        if pid != 0 {
            process::kill_tree(pid);
        }
    }
    // Wake queued workers immediately: they must not wait for the poll
    // interval to notice the cancellation.
    GATE.changed.notify_all();
}

pub fn resume(state: Arc<AppState>, id: Uuid) -> bool {
    let handle = state.downloads.get(id);
    let Some(h) = handle else { return false };
    if h.state.lock().status != Status::Paused {
        return false;
    }
    crate::state::reset_flags(&h);
    h.state.lock().status = Status::Analyzing;
    // Cookies come from the in-memory store keyed by the download id –
    // the entry survives the pause (it is only dropped by
    // `delete`/`delete_record`); the store mutex is independent, no
    // other lock is held here (plan area 5).
    let cookies = state.cookie_store.get(id);
    spawn_worker(state, h, cookies);
    true
}

pub fn retry(state: Arc<AppState>, id: Uuid) -> bool {
    // History save is non-fatal but must not be silent either: the service
    // removes the row, saves, DROPS its guard and runs the SAME shared
    // failure handling as `finish_terminal` (warn on every failure, toast
    // every N-th consecutive one – plan area 5) before returning.
    // `None` – the id is not in the history (nothing saved, nothing noted).
    let Some(item) = state.history.remove_saved(&state.notify_queue, id) else {
        return false;
    };

    // Use the CURRENT config directory: the user may have changed it before
    // pressing "Retry" (the usual case: the original folder turned out to be
    // inaccessible), and run() always downloads into the current config
    // directory anyway – the row must show the real destination right away,
    // not a stale one during the analysis phase. Cookies are the ones from
    // the failed attempt – read from the in-memory store keyed by the
    // ORIGINAL id (retry keeps that id; the store entry survives until the
    // record is deleted – plan area 5; the store mutex is independent, no
    // other lock is held here). A playlist entry keeps its subfolder
    // (serialized in the history item).
    let cookies = state.cookie_store.get(id);
    let base = state.config.read().directory.clone();
    let folder = item.playlist_folder.clone();
    let dir = match &folder {
        Some(f) => base.join(f),
        None => base,
    };
    let mut h = DownloadHandle::new(item.url.clone(), dir);
    // The retry keeps the ORIGINAL id everywhere: the history row, the UI
    // and the downloads map are keyed by it. DownloadHandle::new mints a
    // fresh UUID; overwriting only state.id used to leave handle.id
    // different, so the .part file prefix and journal notes carried an id
    // that appeared nowhere else, and finish_terminal removed the map
    // entry by the wrong key (fixed 2026-12-27).
    h.id = id;
    let h = Arc::new(h);
    {
        let mut s = h.state.lock();
        s.id = id;
        s.playlist_folder = folder;
    }
    state.downloads.insert(id, h.clone());
    spawn_worker(state, h, cookies);
    true
}

pub fn delete(state: &Arc<AppState>, id: Uuid) -> bool {
    // 1) active download – the handle is cancelled AND its cookies are
    // dropped from the store (the record is gone; they must not linger,
    // plan area 5). `Downloads::remove` releases its guard inside the
    // service before returning (no two mutexes held at once, HANDOFF
    // §0.1 invariant 2).
    let active = state.downloads.remove(id);
    if let Some(h) = active {
        h.cancel.store(true, Ordering::SeqCst);
        state.cookie_store.remove(id);
        // Plan A1: a paused worker never reaches `finish_terminal`, so the
        // analysis dump must be removed here too (idempotent double removal
        // with the worker path is harmless).
        remove_info_file(id);
        return true;
    }
    // 2) history – the service removes the row, saves, drops its guard
    // and runs the shared failure handling (plan area 5); `None` – the id
    // is absent, early return WITHOUT saving or noting.
    let Some(item) = state.history.remove_saved(&state.notify_queue, id) else {
        return false;
    };
    // The record is gone – drop its cookies from the store too (plan
    // area 5); the store mutex is independent, no other lock is held.
    state.cookie_store.remove(id);
    // Plan A1: terminal statuses already removed the dump in
    // `finish_terminal`; this covers stale files of crashed runs.
    remove_info_file(id);
    if item.status == Status::Completed
        && let (Some(name), dir) = (&item.filename, &item.directory)
    {
        let _ = std::fs::remove_file(dir.join(name));
    }
    true
}

/// Remove the history record ONLY – the downloaded file (if any) stays on
/// disk (2026-12-30, user request: the delete dialog offers «Удалить из
/// истории» vs «Удалить полностью»). Mirrors [`delete`] minus the file
/// removal; for an active download the handle is cancelled the same way.
pub fn delete_record(state: &Arc<AppState>, id: Uuid) -> bool {
    // 1) active download – same cookie-store cleanup as [`delete`] (the
    // record is gone; the service releases its guard before returning).
    let active = state.downloads.remove(id);
    if let Some(h) = active {
        h.cancel.store(true, Ordering::SeqCst);
        state.cookie_store.remove(id);
        remove_info_file(id); // plan A1 – see [`delete`].
        return true;
    }
    // 2) history – same shared save-failure handling as [`delete`]
    // (plan area 5); `None` – the id is absent, early return.
    if state
        .history
        .remove_saved(&state.notify_queue, id)
        .is_none()
    {
        return false;
    }
    // The record is gone – drop its cookies from the store too (plan
    // area 5).
    state.cookie_store.remove(id);
    // Plan A1: same stale-dump sweep as in [`delete`].
    remove_info_file(id);
    true
}

/// Memoized POSITIVE resolutions of [`which`] (plan item A3): the binary
/// layout does not change during a session, and every spawn used to
/// rescan `bin\` + every PATH directory. NEGATIVE results are NOT
/// cached – a binary that appears later (an updater install, a file the
/// user drops into `bin\`) must still be found without a restart.
static WHICH_CACHE: OnceLock<parking_lot::Mutex<std::collections::HashMap<PathBuf, PathBuf>>> =
    OnceLock::new();

pub(crate) fn which(prog: &Path) -> Option<std::path::PathBuf> {
    let cache = WHICH_CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().get(prog) {
        return Some(hit.clone());
    }
    let found = which_scan(prog)?;
    cache.lock().insert(prog.to_path_buf(), found.clone());
    Some(found)
}

fn which_scan(prog: &Path) -> Option<std::path::PathBuf> {
    if prog.components().count() > 1 {
        return prog.exists().then(|| prog.to_path_buf());
    }
    // Look in the `bin\` data folder first: yt-dlp/ffmpeg/qjs are placed
    // there (2026-12-26 layout: the app root holds only gimma-vid.exe).
    if let Some(found) = find_in(&crate::config::bin_dir(), prog) {
        return Some(found);
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).find_map(|dir| find_in(&dir, prog))
}

/// yt-dlp's cache directory. The default (`~/.cache/yt-dlp`) lives in the
/// user profile, and on some machines writing there is denied (os error
/// 5 – same machine also denied the system %TEMP%), so the cache is kept
/// in the `bin\` data folder and passed via `--cache-dir`.
pub(crate) fn yt_dlp_cache_dir() -> PathBuf {
    crate::config::bin_dir().join("yt-dlp-cache")
}

fn find_in(dir: &Path, prog: &Path) -> Option<std::path::PathBuf> {
    let full = dir.join(prog);
    let exe = full.with_extension("exe");
    if exe.exists() {
        return Some(exe);
    }
    full.exists().then_some(full)
}

/// `--js-runtimes` with an explicit path to qjs (QuickJS-NG): qjs.exe may
/// lie in the `bin\` data folder, and yt-dlp does not look for it there
/// on its own.
pub(crate) fn js_runtime() -> (String, String) {
    match which(Path::new("qjs")) {
        Some(p) => (
            "--js-runtimes".to_string(),
            format!("quickjs:{}", p.display()),
        ),
        None => ("--js-runtimes".to_string(), "quickjs".to_string()),
    }
}

/// Which required binary a version check is about. Replaces the old
/// stringly-typed "yt-dlp"/"qjs"/"ffmpeg" matching (plan item 2.1): the
/// variants are exhaustive, so a typo can no longer silently pick the
/// wrong version flag or parse behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinKind {
    YtDlp,
    Ffmpeg,
    Qjs,
}

impl BinKind {
    /// The version flag for this binary: yt-dlp and qjs answer `--version`
    /// (the version is the first line – qjs prints the bare version, e.g.
    /// "0.18.0", verified on quickjs-ng v0.18.0); ffmpeg answers
    /// `-version` (a sentence where the version is the third word).
    fn version_flag(self) -> &'static str {
        match self {
            BinKind::YtDlp | BinKind::Qjs => "--version",
            BinKind::Ffmpeg => "-version",
        }
    }

    /// True when the whole first output line IS the version (yt-dlp, qjs);
    /// ffmpeg needs word extraction from its first line instead.
    fn first_line_is_version(self) -> bool {
        matches!(self, BinKind::YtDlp | BinKind::Qjs)
    }
}

impl std::fmt::Display for BinKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The name matches the config value and the log/toast texts.
        f.write_str(match self {
            BinKind::YtDlp => "yt-dlp",
            BinKind::Ffmpeg => "ffmpeg",
            BinKind::Qjs => "qjs",
        })
    }
}

/// Result of checking a required binary (yt-dlp / ffmpeg / qjs).
pub enum VersionCheck {
    /// The file is missing at the given path – the application cannot work.
    Missing,
    /// The file exists but did not answer the version check (corrupted,
    /// blocked by antivirus, wrong binary, etc.).
    Unresponsive,
    /// Version string (the first meaningful line of output).
    Ok(String),
}

/// Binary check: existence + answer to `--version` / `-version`.
/// Unlike `version_string`, distinguishes "file missing" from "unresponsive".
pub fn check_version(path: &Path, kind: BinKind) -> VersionCheck {
    // Spawn the RESOLVED path, not the raw config value: the config holds
    // a bare name ("qjs"), and the file may lie in the `bin\` data folder
    // but not be on PATH – `which` knows how to find it.
    let resolved = match which(path) {
        Some(p) => p,
        None => return VersionCheck::Missing,
    };
    let mut cmd = std::process::Command::new(resolved);
    cmd.arg(kind.version_flag());
    // yt-dlp is a PyInstaller onefile bundle: give it a writable temp dir
    // (the `bin\` data folder; its bootloader may fail on system %TEMP%).
    if kind == BinKind::YtDlp {
        process::local_temp(&mut cmd);
    }
    match process::run_capture(cmd) {
        Ok((s, err)) => {
            let v = if kind.first_line_is_version() {
                // yt-dlp / qjs: the version is the first line as-is.
                s.lines().next().unwrap_or("").trim().to_string()
            } else {
                // ffmpeg: the version is the third word of the first line.
                s.lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(2))
                    .map(|s| s.to_string())
                    .unwrap_or_default()
            };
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

pub fn version_string(path: &Path, kind: BinKind) -> String {
    match check_version(path, kind) {
        VersionCheck::Ok(v) => v,
        _ => "–".into(),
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
        // Speed is stored as whole bytes/s (the fractional part is dropped –
        // enough for display in the UI).
        assert_eq!(info.speed_bps, Some(((1.2 * MIB) as u64) as f64));
        assert_eq!(info.eta_secs, Some(42));
    }

    #[test]
    fn parse_line_without_speed_and_eta() {
        // Download completion: "in …" instead of "at … ETA …".
        let info = parse_progress("[download] 100% of 120.0MiB in 00:01:23")
            .expect("строка разбираться должна");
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
        // Unknown unit – None (speeds in yt-dlp lines are always
        // B/KiB/MiB/GiB, but better safe than sorry).
        assert_eq!(parse_size("1.2MB"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn parse_eta_formats() {
        assert_eq!(parse_eta("00:42"), Some(42));
        assert_eq!(parse_eta("01:02:03"), Some(3723));
        assert_eq!(parse_eta("0:05"), Some(5));
        // Garbage – None, without panicking.
        assert_eq!(parse_eta("Unknown"), None);
        assert_eq!(parse_eta("--:--"), None);
        assert_eq!(parse_eta("1:2:3:4"), None);
        assert_eq!(parse_eta(""), None);
    }

    // --- Mode table (plan item 2.1): the old branches differed only in
    // flags and temp names – the table is the single source of those, so
    // these tests pin the exact names/flags/statuses per mode. ---

    fn test_config(audio_format: &str) -> Config {
        Config {
            audio_format: audio_format.into(),
            ..Default::default()
        }
    }

    fn test_formats(audio_only: bool, combined: bool) -> FormatSelection {
        FormatSelection {
            video_format: Some(crate::format::VideoFormatInfo {
                ext: Some("mp4".into()),
                ..Default::default()
            }),
            audio_format: Some(crate::format::VideoFormatInfo {
                ext: Some("webm".into()),
                ..Default::default()
            }),
            video_format_id: "137".into(),
            audio_format_id: Some("251".into()),
            combined,
            audio_only,
        }
    }

    #[test]
    fn phase_table_audio_only_mode() {
        let cfg = test_config("mp3");
        let phases = phase_table(
            &cfg,
            &test_formats(true, false),
            Path::new("D"),
            ".ytdlp-ID",
        );
        assert_eq!(phases.len(), 1);
        let p = &phases[0];
        assert_eq!(p.status, Status::DownloadingAudio);
        assert_eq!(p.stage, 2);
        assert_eq!(p.format, PhaseFormat::Audio);
        // The audio-only target keeps the literal `.ytdlp-<id>-audio.<container>`
        // name (yt-dlp rewrites the extension to the source stream's one).
        assert_eq!(p.output, Path::new("D").join(".ytdlp-ID-audio.mp3"));
        assert_eq!(p.extra, vec!["-x", "--audio-format", "mp3"]);
        assert_eq!(p.end, PhaseEnd::RenameToFinal);
    }

    #[test]
    fn phase_table_combined_single_phase() {
        let cfg = test_config("m4a");
        let phases = phase_table(
            &cfg,
            &test_formats(false, true),
            Path::new("D"),
            ".ytdlp-ID",
        );
        assert_eq!(phases.len(), 1);
        let p = &phases[0];
        assert_eq!(p.status, Status::DownloadingCombined);
        assert_eq!(p.stage, 2);
        assert_eq!(p.format, PhaseFormat::Video);
        // The video container extension feeds the temp name (default mp4).
        assert_eq!(p.output, Path::new("D").join(".ytdlp-ID-combined.mp4"));
        assert!(p.extra.is_empty());
        assert_eq!(p.end, PhaseEnd::RenameToFinal);
    }

    #[test]
    fn phase_table_separate_two_phases_then_merge() {
        let cfg = test_config("m4a");
        let phases = phase_table(
            &cfg,
            &test_formats(false, false),
            Path::new("D"),
            ".ytdlp-ID",
        );
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0].status, Status::DownloadingVideo);
        assert_eq!(phases[0].stage, 2);
        assert_eq!(phases[0].format, PhaseFormat::Video);
        assert_eq!(phases[0].output, Path::new("D").join(".ytdlp-ID-video.mp4"));
        assert_eq!(phases[1].status, Status::DownloadingAudio);
        assert_eq!(phases[1].stage, 3);
        assert_eq!(phases[1].format, PhaseFormat::Audio);
        assert_eq!(
            phases[1].output,
            Path::new("D").join(".ytdlp-ID-audio.webm")
        );
        // Both phases only re-check the pause flag; the merge follows.
        assert_eq!(phases[0].end, PhaseEnd::PauseOnly);
        assert_eq!(phases[1].end, PhaseEnd::PauseOnly);
    }

    #[test]
    fn run_mode_total_stages_match_old_branch_values() {
        assert_eq!(RunMode::of(&test_formats(true, false)).total_stages(), 2);
        assert_eq!(RunMode::of(&test_formats(false, true)).total_stages(), 3);
        assert_eq!(RunMode::of(&test_formats(false, false)).total_stages(), 5);
    }

    // --- Plan A1: analysis-dump reuse (`--load-info-json`). ---

    #[test]
    fn info_file_path_is_named_by_download_id() {
        let id = Uuid::new_v4();
        let p = info_file_path(id);
        // The name is derived from the id – stable across pause/resume and
        // retry (retry keeps the original id), so nothing has to store it.
        assert_eq!(
            p.file_name().and_then(|n| n.to_str()),
            Some(format!("info-{id}.json").as_str())
        );
        // …and it lives in the `bin\` data folder (the known-writable
        // location shared with the cookie file and the yt-dlp cache).
        assert_eq!(p.parent(), Some(crate::config::bin_dir().as_path()));
    }

    #[test]
    fn info_dump_used_only_when_it_exists() {
        // A missing dump falls back to the regular extraction (old flow).
        assert!(info_file_to_use(None).is_none());
        assert!(info_file_to_use(Some(Path::new("Z:\\no\\such\\info.json"))).is_none());
        // An existing file is used as is (this test binary itself – the
        // tests never write to disk).
        let exe = std::env::current_exe().unwrap();
        assert_eq!(info_file_to_use(Some(&exe)), Some(exe.as_path()));
    }

    // --- Plan item A7: a panicking worker must not leak a slot. ---

    #[test]
    fn panicking_worker_releases_its_slot() {
        // Occupy one slot the way a successful acquire_slot does, then run
        // a panicking task through the same guard + catch_unwind shape the
        // worker body uses: unwinding runs the guard's Drop, so the slot
        // must come back exactly once.
        *GATE.active.lock() += 1;
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _slot = SlotGuard;
            panic!("boom");
        }));
        assert!(r.is_err());
        assert_eq!(*GATE.active.lock(), 0);
    }

    #[test]
    fn panic_message_extracts_payloads() {
        // &str and String payloads pass through; anything else gets the
        // generic fallback (the worker's Error row shows this text).
        let a: Box<dyn std::any::Any + Send> = Box::new("текст");
        assert_eq!(panic_message(&*a), "текст");
        let b: Box<dyn std::any::Any + Send> = Box::new("строка".to_string());
        assert_eq!(panic_message(&*b), "строка");
        let c: Box<dyn std::any::Any + Send> = Box::new(7u8);
        assert_eq!(panic_message(&*c), "неизвестная причина");
    }
}
