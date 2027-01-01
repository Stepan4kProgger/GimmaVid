//! Built-in auto-updater (ported from the deprecated Launcher crate, 2026-12).
//!
//! gimma-vid.exe updates itself and its companions (yt-dlp.exe, qjs.exe)
//! from GitHub releases:
//! - a silent version check runs in a background thread at startup, then
//!   repeats every hour while the app runs (RECHECK_INTERVAL);
//! - if something is outdated, the UI shows a modal dialog ("Обновить" /
//!   "Не сейчас");
//! - installation order: yt-dlp -> qjs -> self LAST (self-replacement ends
//!   the process; see `self_replace.rs`);
//! - local versions live in `bin/updater/versions.cfg` inside the app folder
//!   (same file and keys the old Launcher wrote – interoperability preserved).
//!
//! The running exe is replaced by RENAME (Windows allows renaming a running
//! image but not overwriting it), then the app restarts via a detached
//! helper. A `self-update.pending` marker written before the replacement is
//! the health check: its presence at the next startup means the new exe
//! started successfully.

pub mod config;
pub mod download;
pub mod install;
pub mod retry;
pub mod self_replace;
pub mod version;

use anyhow::{Context, Result};
use fs2::FileExt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::state::{AppState, DownloadHandle};
use version::{
    UNKNOWN_VERSION, Versions, fetch_remote_version, load_local_versions, needs_update,
    save_local_versions,
};

use self::config::with_suffix;

/// The ureq agent has no per-read timeout – a stalled connection is bounded
/// by the overall TOTAL_TIMEOUT (the request fails, retry repeats).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(1800);
/// How long `.old` is kept after a successful self-update (days).
const OLD_EXE_RETENTION_DAYS: i64 = 7;
/// How often the background check repeats while the app runs (2026-12-26,
/// user request): the startup check may have been long ago, and a release
/// published mid-session should still be offered – the same "Доступно
/// обновление" dialog as at startup.
const RECHECK_INTERVAL: Duration = Duration::from_secs(3600);

/// What the update dialog offers to install (decided by the startup check).
#[derive(Clone, Debug, PartialEq)]
pub struct UpdatePlan {
    pub app: bool,
    pub yt_dlp: bool,
    pub qjs: bool,
    /// Remote tags observed by the check – the worker installs/records these.
    pub remote: Versions,
}

/// Updater state shared between the worker thread(s) and the UI (polled
/// every frame; the UI already repaints every 500 ms).
#[derive(Clone, Debug, PartialEq, Default)]
pub enum UpdaterState {
    /// Nothing to do / dialog dismissed.
    #[default]
    Idle,
    /// The startup version check is running.
    Checking,
    /// The check (startup or hourly re-check) found outdated components;
    /// the UI shows the dialog.
    Available(UpdatePlan),
    /// Downloading or waiting for user downloads to finish.
    Downloading {
        message: String,
        percent: u8,
        downloaded: u64,
        total: u64,
    },
    /// Installing a downloaded file (fast; no user action possible).
    Installing,
    /// The update failed; the UI shows the error dialog.
    Error(String),
    /// Self-replacement done; the process is about to exit and restart.
    Restarting,
}

impl UpdaterState {
    /// A `Downloading` state with zero progress – the busy/waiting message
    /// shown before a real download starts (plan item B21: one constructor
    /// instead of several identical literals).
    fn waiting(message: &str) -> Self {
        UpdaterState::Downloading {
            message: message.into(),
            percent: 0,
            downloaded: 0,
            total: 0,
        }
    }
}

/// Instance lock based on file locking (fs2), ported from the Launcher.
/// Released automatically on process exit, including crashes.
pub struct InstanceLock {
    _file: File,
}

/// Why an [`InstanceLock`] could not be acquired (plan item B13): the lock
/// file IS held by another live process (the classic "already running"
/// case) versus any other failure (read-only `bin\`, permissions, ...) –
/// the app's startup dialog words them differently.
pub enum InstanceLockError {
    /// The lock is held by another process.
    Busy,
    /// Any other failure (I/O, permissions).
    Other(anyhow::Error),
}

impl InstanceLock {
    /// `busy_message` – error text if the lock is already held by another process.
    pub fn acquire(path: &Path, busy_message: &str) -> Result<Self> {
        match Self::try_acquire(path) {
            Ok(l) => Ok(l),
            Err(InstanceLockError::Busy) => Err(anyhow::anyhow!("{}", busy_message)),
            Err(InstanceLockError::Other(e)) => Err(e),
        }
    }

    /// Typed flavor of [`InstanceLock::acquire`] (plan item B13): the
    /// caller tells "busy" apart from any other failure itself.
    pub fn acquire_typed(path: &Path) -> Result<Self, InstanceLockError> {
        Self::try_acquire(path)
    }

    fn try_acquire(path: &Path) -> Result<Self, InstanceLockError> {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).map_err(|e| {
                InstanceLockError::Other(
                    anyhow::Error::new(e).context(format!("create dir {}", p.display())),
                )
            })?;
        }
        let file = File::create(path).map_err(|e| {
            InstanceLockError::Other(
                anyhow::Error::new(e).context(format!("create lock {}", path.display())),
            )
        })?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Self { _file: file }),
            Err(_) => Err(InstanceLockError::Busy),
        }
    }
}

/// Single-instance lock of the whole application (main.rs, before the window).
/// Returns the typed error (plan item B13) so the startup dialog can tell
/// "another copy is running" from an I/O failure.
pub fn acquire_instance_lock() -> Result<InstanceLock, InstanceLockError> {
    InstanceLock::acquire_typed(&config::instance_lock_path())
}

/// Starts the startup update check in a background thread. Never blocks the
/// caller; all failures are silent (log + Idle) except TLS init, which toasts.
pub fn spawn_update_check(state: Arc<AppState>) {
    // Plan item B19: named thread (the server threads are named too) so a
    // stack dump or a process explorer tells the updater apart from the rest.
    let _ = std::thread::Builder::new()
        .name("updater-check".into())
        .spawn(move || {
            // ureq is built with rustls-no-provider: it resolves the crypto
            // provider in this order – an explicit TlsConfig provider, then the
            // process-wide rustls default, then an error (ureq's own aws-lc-rs
            // fallback is compiled out). Init ring here (inside the thread) as
            // the process default so a failure disables the updater with a toast
            // instead of crashing the whole app.
            //
            // `ring::default_provider()` is deprecated since rustls 0.23.48 (the
            // ring backend has no post-quantum KX). It stays the provider of
            // choice: the alternative (aws-lc-rs) needs a C/NASM toolchain and is
            // much heavier; plain TLS 1.2/1.3 to GitHub is all the updater needs.
            #[allow(deprecated)]
            if let Err(e) = rustls::crypto::ring::default_provider().install_default() {
                tracing::warn!("updater: TLS provider init failed: {e:?}");
                state.notify("Обновления недоступны: ошибка TLS", false);
                return;
            }
            startup_maintenance(&state);
            run_check(&state);
            // Periodic re-check while the app runs: every hour, same check and
            // the same dialog. Skipped silently when the UI is busy – dialog
            // still open, download/install in progress, error awaiting dismissal
            // (any state other than Idle). A dismissed dialog ("Не сейчас")
            // returns to Idle, so the next hourly check offers the update again.
            loop {
                std::thread::sleep(RECHECK_INTERVAL);
                if state.updater.with_state(|s| *s == UpdaterState::Idle) {
                    run_check(&state);
                }
            }
        });
}

/// Called once per startup, before the version check:
/// - remove leftover `.tmp` files of an interrupted update;
/// - remove `gimma-vid.exe.old` older than 7 days;
/// - if the `self-update.pending` marker exists, the NEW exe started
///   successfully – remove the marker and toast (the `.old` file stays for
///   manual recovery until the 7-day cleanup above removes it).
fn startup_maintenance(state: &Arc<AppState>) {
    let cfg = state.config.read().clone();
    for tmp in leftover_tmps(&cfg) {
        if tmp.exists() {
            tracing::info!("removing leftover {}", tmp.display());
            let _ = std::fs::remove_file(tmp);
        }
    }

    if let Some(exe) = config::app_exe_path() {
        let old = config::old_exe_path(&exe);
        if old.exists() {
            let age_ok = std::fs::metadata(&old)
                .and_then(|m| m.modified())
                .map(|t| {
                    t.elapsed()
                        .map(|d| d.as_secs() >= OLD_EXE_RETENTION_DAYS as u64 * 86_400)
                        .unwrap_or(true)
                })
                .unwrap_or(true);
            if age_ok {
                tracing::info!("removing outdated {}", old.display());
                let _ = std::fs::remove_file(&old);
            }
        }
    }

    let marker = config::pending_marker_path();
    if marker.exists() {
        let _ = std::fs::remove_file(&marker);
        state.notify("Программа обновлена успешно", true);
    }
}

/// The startup check itself: locks, fetch remote tags, compare with
/// versions.cfg, publish Available/Idle. Silent on every failure path.
fn run_check(state: &Arc<AppState>) {
    // Update-phase locks (same names as the old Launcher): never overlap
    // with a legacy launcher or a Java updater.
    let lock = match InstanceLock::acquire(&config::update_lock_path(), "занят") {
        Ok(l) => l,
        Err(e) => {
            tracing::info!("update check skipped: {}", e);
            return;
        }
    };
    let legacy = match InstanceLock::acquire(&config::legacy_update_lock_path(), "занят") {
        Ok(l) => l,
        Err(e) => {
            tracing::info!("update check skipped (legacy lock): {}", e);
            return;
        }
    };

    state.updater.set(UpdaterState::Checking);
    // The shared cancel flag (clone of the service's Arc) is passed to
    // plan_update, which resets it first (see its doc comment).
    let cancel = state.updater.cancel_handle();
    match plan_update(state, &cancel) {
        Ok(Some(plan)) => {
            tracing::info!(
                "update available: app={} yt-dlp={} qjs={}",
                plan.app,
                plan.yt_dlp,
                plan.qjs
            );
            state.updater.set(UpdaterState::Available(plan));
        }
        Ok(None) => {
            tracing::info!("все компоненты актуальны");
            state.updater.set(UpdaterState::Idle);
        }
        Err(e) => {
            tracing::warn!("update check failed: {e:#}");
            state.updater.set(UpdaterState::Idle);
        }
    }
    drop(lock);
    drop(legacy);
}

/// The PLANNING phase of the update flow (the "check"): build the HTTP
/// client, fetch the remote tags, compare with versions.cfg and return
/// the plan (or None when everything is current). Silent on failures –
/// the caller (run_check) publishes the outcome.
///
/// Cancel flag: the SHARED updater cancel flag (the `Arc<AtomicBool>`
/// behind [`AppState::updater`], plan Area 5) is wired in here (plan Area
/// 3, item "dead cancel"). The check thread and the update worker never
/// overlap – run_check only runs while the state is Idle and begin_update
/// requires Available – so the flag is RESET first: a stale `true` left
/// by a cancelled update must not make every later check return UNKNOWN
/// and suppress the update offer forever. The previous local
/// `AtomicBool::new(false)` was dead code (nothing ever set it); wiring
/// the shared flag keeps `fetch_remote_version`'s cancel plumbing
/// meaningful (the retry helper honours it) without changing behaviour.
fn plan_update(state: &Arc<AppState>, cancel: &AtomicBool) -> Result<Option<UpdatePlan>> {
    cancel.store(false, Ordering::SeqCst);
    // ureq agent construction is infallible (no builder Result), so the old
    // "не удалось создать HTTP-клиент" context has no error path left to
    // attach to; request-time failures keep their own contexts upstream.
    let client = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent("gimma-vid")
            // Status is checked manually below (is_success), as with reqwest.
            .http_status_as_error(false)
            .build(),
    );

    let (app_v, yt_v, qjs_v) = fetch_versions_parallel(
        &client,
        &config::app_url(),
        &config::yt_dlp_url(),
        &config::qjs_url(),
        cancel,
    );
    let remote = Versions {
        app_version: Some(app_v),
        yt_dlp_version: Some(yt_v),
        qjs_version: Some(qjs_v),
    };

    let local = load_local_versions(&config::versions_path());
    let cfg = state.config.read().clone();
    let yt_path = config::resolve_binary(&cfg.yt_dlp_path);
    let qjs_path = config::resolve_binary(&cfg.js_runtime_path);

    let (need_app, need_yt, need_qjs) = match &local {
        // No versions.cfg (or it is not trustworthy) – full reinstall.
        None => {
            tracing::info!("versions.cfg not found – полная переустановка");
            (true, true, true)
        }
        Some(l) => (
            // The app exe always exists (we are running it), so only the
            // tag comparison matters.
            needs_update(l.app_version.as_deref(), remote.app_version.as_deref()),
            !yt_path.exists()
                || needs_update(
                    l.yt_dlp_version.as_deref(),
                    remote.yt_dlp_version.as_deref(),
                ),
            // A None qjs key (old versions.cfg) or "unknown" locally means
            // "download" – needs_update handles that.
            !qjs_path.exists()
                || needs_update(l.qjs_version.as_deref(), remote.qjs_version.as_deref()),
        ),
    };

    if !need_app && !need_yt && !need_qjs {
        return Ok(None);
    }
    Ok(Some(UpdatePlan {
        app: need_app,
        yt_dlp: need_yt,
        qjs: need_qjs,
        remote,
    }))
}

/// Queries the GitHub API in parallel in three threads; `cancel`
/// interrupts the wait between attempts, not only after all retries.
fn fetch_versions_parallel(
    client: &ureq::Agent,
    app_url: &str,
    yt_url: &str,
    qjs_url: &str,
    cancel: &AtomicBool,
) -> (String, String, String) {
    std::thread::scope(|scope| {
        let client_a = client.clone();
        let app_handle = scope.spawn(move || fetch_remote_version(&client_a, app_url, cancel));
        let client_q = client.clone();
        let qjs_handle = scope.spawn(move || fetch_remote_version(&client_q, qjs_url, cancel));
        let yt_v = fetch_remote_version(client, yt_url, cancel);
        let app_v = app_handle
            .join()
            .unwrap_or_else(|_| UNKNOWN_VERSION.to_string());
        let qjs_v = qjs_handle
            .join()
            .unwrap_or_else(|_| UNKNOWN_VERSION.to_string());
        (app_v, yt_v, qjs_v)
    })
}

// --- Downloads map vs row-state locks ----------------------------------
//
// Lock-order rule (audited 2026-12-31 over EVERY updater+engine
// interaction point): when both are held at the same time, the order is
// ALWAYS `state.downloads` (the map) FIRST, `handle.state` (a row)
// SECOND – never the reverse. Both mutexes are non-reentrant
// (parking_lot), so the reverse order would self-deadlock against any
// site holding the map lock across a row lock. The engine side upholds
// the rule by discipline: every `handle.state` guard in `download.rs` is
// a short-lived temporary or a scoped block DROPPED BEFORE any
// `state.downloads` acquisition (`start_inner`, `resume`, the playlist
// removal, `pause`/`cancel` – which even snapshot the handle out of the
// map first), and `finish_terminal` (state.rs) releases the row guard
// before touching the map. Read-only sites follow the same rule by
// snapshotting: clone the handles under the map lock, RELEASE it, then
// read the row states (`downloads_active` and `kill_active_downloads`
// below; the engine's `kill_all` uses the identical idiom). The UI read
// sites (ui\helpers.rs `list_rows`/`item_view_by_id`, the log tab in
// ui\dialogs.rs, the close-confirm in ui\mod.rs) go through the
// `Downloads` service (plan area 5): `snapshot()`/`get()` clone the
// handles out and release the map guard INSIDE the service, before any
// row lock is taken – the same map→row direction, one step safer.

/// True while any user download is active (paused downloads do not count –
/// they hold no child processes and no binary files).
pub fn downloads_active(state: &Arc<AppState>) -> bool {
    // Snapshot under the map lock (inside the service), release, then
    // read the row states (lock-order rule above): the map lock is never
    // held across row locks.
    let handles: Vec<Arc<DownloadHandle>> = state.downloads.snapshot();
    handles.iter().any(|h| h.state.lock().status.is_active())
}

/// Cancel and force-kill all active downloads (used only for the confirmed
/// self-update; never for yt-dlp/qjs updates).
pub fn kill_active_downloads(state: &Arc<AppState>) {
    // Snapshot first (same idiom as the engine's `kill_all`): `kill_tree`
    // SPAWNS taskkill – never do that while holding the map lock.
    let handles: Vec<Arc<DownloadHandle>> = state.downloads.snapshot();
    for h in handles {
        h.cancel.store(true, Ordering::SeqCst);
        crate::process::kill_tree(h.pid.load(Ordering::SeqCst));
    }
}

/// Kick off the update the user confirmed in the dialog. Spawns the worker
/// thread; the UI observes progress through `state.updater`.
pub fn begin_update(state: &Arc<AppState>, plan: UpdatePlan) {
    // Guard against a double click: only the Available state may start –
    // the check AND the initial-state write happen under ONE guard hold
    // inside the service (same as the old raw `lock()` block).
    if !state
        .updater
        .start_if_available(UpdaterState::waiting("Подготовка к обновлению"))
    {
        return;
    }
    state.updater.reset_cancel();
    let st = Arc::clone(state);
    std::thread::spawn(move || update_worker(st, plan));
}

fn update_worker(state: Arc<AppState>, plan: UpdatePlan) {
    // Update-phase locks for the whole update (the check thread already
    // released its copies): never overlap with a legacy launcher/Java updater.
    let locks = match (
        InstanceLock::acquire(
            &config::update_lock_path(),
            "Обновление уже выполняется другим процессом",
        ),
        InstanceLock::acquire(
            &config::legacy_update_lock_path(),
            "Обновление уже выполняется другим процессом",
        ),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => {
            state.updater.set(UpdaterState::Error(
                "Обновление уже выполняется другим процессом".into(),
            ));
            return;
        }
    };

    // Clone of the cancel flag for the worker thread (the SAME AtomicBool
    // the UI's «Отменить» sets through the service).
    let cancel = state.updater.cancel_handle();
    let result = update_inner(&state, &plan, &cancel);
    drop(locks);

    match result {
        Ok(()) => {
            // Components-only update finished (a self-update exits the
            // process inside `self_phase` and never gets here).
            state.updater.set(UpdaterState::Idle);
            state.notify("Обновление завершено", true);
        }
        Err(e) => {
            if state.updater.cancel_requested() {
                tracing::info!("update cancelled by the user");
                cleanup_tmps(&state);
                state.updater.set(UpdaterState::Idle);
                state.notify("Обновление отменено", true);
            } else {
                tracing::warn!("update failed: {e:#}");
                cleanup_tmps(&state);
                state.updater.set(UpdaterState::Error(format!("{e:#}")));
            }
        }
    }
}

/// The UPDATE phase orchestration: prepare → components (yt-dlp, qjs) →
/// self (LAST). Each phase is a separate function below; the order and
/// every log/toast string are the ones the pre-split monolith used.
fn update_inner(state: &Arc<AppState>, plan: &UpdatePlan, cancel: &AtomicBool) -> Result<()> {
    // Same agent as plan_update, longer total budget: the component/self
    // downloads may take up to TOTAL_TIMEOUT end to end.
    let client = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .user_agent("gimma-vid")
            // Status is checked manually in download.rs, as with reqwest.
            .http_status_as_error(false)
            .build(),
    );

    // Phase 1 (prepare): the busy policy – resolve the update against the
    // current user downloads before anything is touched.
    prepare_phase(state, plan, cancel)?;

    let exe = config::app_exe_path().context("Не удалось определить путь к программе")?;
    let cfg = state.config.read().clone();
    let yt_path = config::resolve_binary(&cfg.yt_dlp_path);
    let qjs_path = config::resolve_binary(&cfg.js_runtime_path);
    let versions_path = config::versions_path();

    // Phase 2 (components): yt-dlp first, then qjs – each component runs
    // download → install → record → toast as ONE step (`component_phase`);
    // the install order is what matters, not a separate download pass.
    if plan.yt_dlp {
        component_phase(
            state,
            &client,
            plan,
            Slot::YtDlp,
            &yt_path,
            &versions_path,
            cancel,
        )?;
    }
    if plan.qjs {
        component_phase(
            state,
            &client,
            plan,
            Slot::Qjs,
            &qjs_path,
            &versions_path,
            cancel,
        )?;
    }

    // Phase 3 (self): LAST – the replacement ends the process.
    if plan.app {
        self_phase(state, &client, plan, &exe, cancel)?;
    }

    Ok(())
}

/// Phase 1 (prepare) of the update: the busy policy before anything is
/// touched. Never kill a user download for yt-dlp/qjs – wait for idle;
/// for the self-update the `Confirm::UpdateSelf` dialog already confirmed
/// the interruption. Bails if the update was cancelled while waiting.
fn prepare_phase(state: &Arc<AppState>, plan: &UpdatePlan, cancel: &AtomicBool) -> Result<()> {
    if downloads_active(state) {
        if plan.app {
            state
                .updater
                .set(UpdaterState::waiting("Остановка текущих загрузок…"));
            kill_active_downloads(state);
            wait_idle_after_kill(state, cancel);
        } else {
            state.updater.set(UpdaterState::waiting(
                "Ожидание завершения текущих загрузок…",
            ));
            state.notify(
                "Идёт загрузка. Обновление начнётся после её завершения.",
                true,
            );
            wait_idle_for_user_downloads(state, cancel);
        }
    }
    if cancel.load(Ordering::SeqCst) {
        anyhow::bail!("Обновление отменено");
    }
    Ok(())
}

/// Phase 2 (one component): download to `<dest>.tmp`, install over the
/// target, record the new tag in versions.cfg, toast. `slot` picks the
/// URL, the progress message, the toast text and the versions.cfg field.
fn component_phase(
    state: &Arc<AppState>,
    client: &ureq::Agent,
    plan: &UpdatePlan,
    slot: Slot,
    dest: &Path,
    versions_path: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    let (url, filename, msg, toast) = match slot {
        Slot::YtDlp => (
            config::yt_dlp_url(),
            "yt-dlp.exe",
            "Загрузка yt-dlp.exe",
            "yt-dlp обновлён",
        ),
        Slot::Qjs => (
            config::qjs_url(),
            "qjs.exe",
            "Загрузка qjs.exe",
            "qjs обновлён",
        ),
    };
    let tmp = with_suffix(dest, ".tmp");
    download_component(state, client, &url, &tmp, filename, msg, cancel)?;
    install_component(state, &tmp, dest, cancel)?;
    record_version(versions_path, &plan.remote, slot)?;
    state.notify(toast, true);
    Ok(())
}

/// Phase 3 (self): download the new exe, clear the way for the
/// replacement, then replace the running image and restart/exit. BOTH
/// `Ok` outcomes of `replace_running_exe` END the process
/// (`std::process::exit`) – an `Err` here means the replacement was
/// already rolled back and the caller (update_worker) cleans up.
fn self_phase(
    state: &Arc<AppState>,
    client: &ureq::Agent,
    plan: &UpdatePlan,
    exe: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    const MSG: &str = "Загрузка программы";
    let versions_path = config::versions_path();
    let tmp = with_suffix(exe, ".tmp");
    download_component(
        state,
        client,
        &config::app_url(),
        &tmp,
        "gimma-vid.exe",
        MSG,
        cancel,
    )?;

    // A download may have been started while the exe was downloading –
    // kill it BEFORE the exit, otherwise its yt-dlp children would be
    // orphaned (the process is about to be replaced/restarted).
    if downloads_active(state) {
        kill_active_downloads(state);
        wait_idle_after_kill(state, cancel);
        // Plan item B18: wait_idle_after_kill is BOUNDED (30 s) and simply
        // returns after its give-up – the phase used to sail on into
        // Installing → replace → exit with yt-dlp children possibly still
        // alive (the §0.1.7 tension). Timings stay untouched; ONE
        // re-check here: children STILL active after the bounded wait mean
        // the kill did not land – bail instead of replacing under them
        // (nothing was written yet; the user can re-run the update).
        if downloads_active(state) {
            anyhow::bail!(
                "Не удалось завершить загрузки перед обновлением – повторите обновление позже"
            );
        }
    }
    if cancel.load(Ordering::SeqCst) {
        anyhow::bail!("Обновление отменено");
    }
    state.updater.set(UpdaterState::Installing);

    // Persist config/history BEFORE the exe is replaced.
    save_config_and_history(state);

    // Pending marker: presence at the next startup = health check passed.
    // Content: the tag being replaced (for diagnostics).
    let old_tag = load_local_versions(&versions_path)
        .and_then(|v| v.app_version)
        .unwrap_or_else(|| UNKNOWN_VERSION.to_string());
    if let Some(parent) = config::pending_marker_path().parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(config::pending_marker_path(), old_tag)?;

    // versions.cfg with the NEW app tag, prepared in advance:
    // - in-process replacement: written directly after success;
    // - helper replacement: the helper copies `<cfg>.pending` into place
    //   only after the renames succeeded (a failed helper then leaves
    //   the old tag – the update is simply re-offered next launch).
    let mut new_versions = load_local_versions(&versions_path).unwrap_or_default();
    new_versions.app_version = plan.remote.app_version.clone();
    let cfg_pending = versions_path.with_file_name("versions.cfg.pending");

    // B4 (plan): EVERYTHING after the marker write must clean the marker
    // and cfg_pending on ANY error path. A leaked marker makes the next
    // startup toast «Программа обновлена успешно» (startup_maintenance
    // treats the marker as a passed health check) for an update that
    // never completed – exactly the diagnostics signal support relies on.
    // The success paths below all end in `std::process::exit`, so the
    // cleanup runs only on failures.
    let result = (|| -> Result<()> {
        save_local_versions(&cfg_pending, &new_versions)?;
        match self_replace::replace_running_exe(exe, &tmp) {
            Ok(self_replace::SelfReplace::Restart) => {
                // B4: the exe is ALREADY replaced – a versions.cfg save
                // failure here is NOT fatal: log it and restart anyway.
                // With the old tag left in cfg, the update is simply
                // re-offered next launch (and fixes cfg then).
                if let Err(e) = save_local_versions(&versions_path, &new_versions) {
                    tracing::warn!(
                        "versions.cfg не сохранён после замены exe: {e} – обновление будет предложено снова"
                    );
                }
                state.updater.set(UpdaterState::Restarting);
                self_replace::spawn_restart_helper(exe);
                std::process::exit(0);
            }
            Ok(self_replace::SelfReplace::ViaHelper) => {
                // The helper does the replacement after we exit and starts
                // the new exe itself; versions.cfg comes with it.
                state.updater.set(UpdaterState::Restarting);
                std::process::exit(0);
            }
            Err(e) => Err(e.context("Обновление программы")),
        }
    })();
    if let Err(e) = result {
        // Remove the artifacts of the failed attempt: the marker, the
        // pending cfg and the downloaded tmp exe (`replace_running_exe`
        // has already rolled the exe back on its own Err).
        let _ = std::fs::remove_file(config::pending_marker_path());
        let _ = std::fs::remove_file(&cfg_pending);
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Download one component into `<dest>.tmp` with progress in the shared state.
fn download_component(
    state: &Arc<AppState>,
    client: &ureq::Agent,
    url: &str,
    tmp: &Path,
    filename: &str,
    msg: &'static str,
    cancel: &AtomicBool,
) -> Result<()> {
    let st = Arc::clone(state);
    download::download_with_retry(client, url, tmp, filename, cancel, move |p| {
        st.updater.set(UpdaterState::Downloading {
            message: msg.to_string(),
            percent: p.percent,
            downloaded: p.downloaded,
            total: p.total,
        });
    })
    .with_context(|| format!("Скачивание {filename}"))?;
    Ok(())
}

/// Install a downloaded component (yt-dlp/qjs). The target file could have
/// become busy – a download started while the update was downloading – so
/// wait for idle first, like the busy policy at the update start.
fn install_component(
    state: &Arc<AppState>,
    tmp: &Path,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<()> {
    if downloads_active(state) {
        state.updater.set(UpdaterState::waiting(
            "Ожидание завершения текущих загрузок…",
        ));
        state.notify(
            "Идёт загрузка. Установка начнётся после её завершения.",
            true,
        );
        wait_idle_for_user_downloads(state, cancel);
        if cancel.load(Ordering::SeqCst) {
            anyhow::bail!("Обновление отменено");
        }
    }
    state.updater.set(UpdaterState::Installing);
    install::install(tmp, dest)
}

/// Which versions.cfg slot a component records into.
enum Slot {
    YtDlp,
    Qjs,
}

fn record_version(versions_path: &Path, remote: &Versions, slot: Slot) -> Result<()> {
    let mut v = load_local_versions(versions_path).unwrap_or_default();
    match slot {
        Slot::YtDlp => {
            v.yt_dlp_version = Some(
                remote
                    .yt_dlp_version
                    .clone()
                    .unwrap_or_else(|| UNKNOWN_VERSION.to_string()),
            )
        }
        Slot::Qjs => {
            v.qjs_version = Some(
                remote
                    .qjs_version
                    .clone()
                    .unwrap_or_else(|| UNKNOWN_VERSION.to_string()),
            )
        }
    }
    save_local_versions(versions_path, &v)
}

fn save_config_and_history(state: &Arc<AppState>) {
    if let Err(e) = state.config.read().save() {
        tracing::warn!("updater: config save failed: {e}");
    }
    // Plain save through the service (its own log line – the shared
    // history-save note/repeat guard is deliberately NOT used here).
    if let Err(e) = state.history.save() {
        tracing::warn!("updater: history save failed: {e}");
    }
}

// --- Busy policy ---------------------------------------------------------
// Two NAMED policies on top of one low-level poller (HANDOFF §0.1.7: the
// self-update phase must never exit while yt-dlp children are alive).
// The polling parameters belong to the policy, not to the call sites.

/// Policy after the self-update force-killed the active downloads:
/// BOUNDED wait – taskkill is forceful, children exit quickly.
fn wait_idle_after_kill(state: &Arc<AppState>, cancel: &AtomicBool) {
    wait_until_idle(
        state,
        cancel,
        Duration::from_millis(500),
        Some(Duration::from_secs(30)),
    );
}

/// Policy for the yt-dlp/qjs phases: never kill a user download – wait
/// for idle, UNBOUNDED (the cancel flag interrupts the wait).
fn wait_idle_for_user_downloads(state: &Arc<AppState>, cancel: &AtomicBool) {
    wait_until_idle(state, cancel, Duration::from_secs(5), None);
}

/// Poll until no download is active. `max_wait = None` waits forever (the
/// cancel flag is checked every interval).
fn wait_until_idle(
    state: &Arc<AppState>,
    cancel: &AtomicBool,
    interval: Duration,
    max_wait: Option<Duration>,
) {
    let deadline = max_wait.map(|d| std::time::Instant::now() + d);
    while downloads_active(state) {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            tracing::warn!("updater: giving up waiting for downloads to finish");
            return;
        }
        std::thread::sleep(interval);
    }
}

/// The `.tmp` artifacts an interrupted update can leave behind: the exe's
/// OWN tmp (next to the .exe – rename target, HANDOFF §0.1.7) plus the
/// yt-dlp/qjs tmps in `bin\`. Shared by the startup maintenance (logged)
/// and the failed/cancelled-update cleanup (silent).
fn leftover_tmps(cfg: &crate::config::Config) -> Vec<PathBuf> {
    let mut tmps: Vec<PathBuf> = Vec::new();
    if let Some(exe) = config::app_exe_path() {
        tmps.push(with_suffix(&exe, ".tmp"));
    }
    tmps.push(with_suffix(
        &config::resolve_binary(&cfg.yt_dlp_path),
        ".tmp",
    ));
    tmps.push(with_suffix(
        &config::resolve_binary(&cfg.js_runtime_path),
        ".tmp",
    ));
    tmps
}

/// Remove leftover `.tmp` files after a failed/cancelled update.
fn cleanup_tmps(state: &Arc<AppState>) {
    let cfg = state.config.read().clone();
    for tmp in leftover_tmps(&cfg) {
        if tmp.exists() {
            let _ = std::fs::remove_file(tmp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F9: [`InstanceLock`] is exclusive PER HANDLE – a second acquire
    /// while the first is alive reports `Busy` (LockFileEx conflicts even
    /// between two handles of the SAME process), the parent directory is
    /// created on demand, and the lock frees when the first holder is
    /// dropped.
    #[test]
    fn instance_lock_double_acquire_is_busy_then_releases() {
        let dir =
            std::env::temp_dir().join(format!("gimma-instance-lock-test-{}", uuid::Uuid::new_v4()));
        // A nested, non-existent path – try_acquire must create it.
        let path = dir.join("nested").join(".gimma-vid.lock");
        // No `.expect()`: InstanceLockError implements neither Debug nor
        // Display, and the test must not force derives onto production.
        let first = match InstanceLock::acquire_typed(&path) {
            Ok(l) => l,
            Err(_) => panic!("the first acquire must succeed"),
        };
        let second = InstanceLock::acquire_typed(&path);
        assert!(
            matches!(second, Err(InstanceLockError::Busy)),
            "a second acquire must report Busy"
        );
        drop(first);
        // The lock is released with the holder – reacquire succeeds.
        let third = match InstanceLock::acquire_typed(&path) {
            Ok(l) => l,
            Err(_) => panic!("the acquire after drop must succeed"),
        };
        drop(third);
        std::fs::remove_dir_all(&dir).ok();
    }
}
