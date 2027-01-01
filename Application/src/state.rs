use crate::history::History;
use chrono::{DateTime, Local};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};
use uuid::Uuid;

use crate::{
    config::Config, filename, format::FormatSelection, info::PlaylistEntry, info::VideoInfo,
    updater::UpdaterState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Analyzing,
    Downloading,
    DownloadingCombined,
    DownloadingVideo,
    DownloadingAudio,
    Merging,
    Finalizing,
    Completed,
    Paused,
    Cancelled,
    Error,
    /// Waiting for a free download slot (the «Параллельные загрузки»
    /// limit – 2026-12-27). Counts as active (it is a live download that
    /// has not started yet); the card shows no progress bar until the
    /// worker actually runs.
    Queued,
}

impl Status {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Error)
    }
    pub fn is_active(self) -> bool {
        !self.is_terminal() && self != Self::Paused
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Analyzing => "Анализ…",
            Self::Downloading | Self::DownloadingCombined | Self::DownloadingVideo => {
                "Скачивается…"
            }
            Self::DownloadingAudio => "Скачивание аудио…",
            Self::Merging => "Объединение…",
            Self::Finalizing => "Завершение…",
            Self::Completed => "Готово",
            Self::Paused => "Приостановлено",
            Self::Cancelled => "Отменено",
            Self::Error => "Ошибка",
            Self::Queued => "В очереди",
        }
    }
}

/// What a paused download needs to continue: the analysed video info and
/// the chosen formats. Cookies are NOT part of this struct – they live in
/// the [`CookieStore`] only (plan area 5; security invariant HANDOFF §3),
/// so no history-write path can leak them. Old history files that happen
/// to carry a `cookies_raw` field still parse (serde ignores unknown
/// fields).
#[derive(Clone, Serialize, Deserialize)]
pub struct Resumable {
    pub video_info: VideoInfo,
    pub formats: FormatSelection,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct DownloadState {
    pub id: Uuid,
    pub url: String,
    pub filename: Option<String>,
    pub directory: PathBuf,
    pub status: Status,
    pub progress: u8,
    pub current_stage: u8,
    pub total_stages: u8,
    pub started_at: DateTime<Local>,
    pub ended_at: Option<DateTime<Local>>,
    pub error: Option<String>,
    pub resumable: Option<Resumable>,
    // Cookies are NOT a field of this struct – they live in the
    // [`CookieStore`] keyed by the download id (plan area 5), so the JSON
    // history cannot carry them even accidentally (HANDOFF §3).
    /// yt-dlp output tail for this download (for the "Log" tab in advanced
    /// settings). Memory only, never written to disk.
    #[serde(default, skip)]
    pub log_tail: std::collections::VecDeque<String>,
    /// Speed (bytes/s), ETA (seconds) and total file size – updated by the
    /// `[download] …` line parser in `download.rs`. Memory only: in the
    /// history of finished downloads these values are meaningless.
    #[serde(default, skip)]
    pub speed_bps: Option<f64>,
    #[serde(default, skip)]
    pub eta_secs: Option<u32>,
    #[serde(default, skip)]
    pub total_bytes: Option<u64>,
    /// Playlist subfolder (sanitized playlist name, already uniquified
    /// against existing folders): the download goes into
    /// `directory`/`playlist_folder`. `None` for regular videos.
    /// Serialized so "Retry" / "Resume" keep the playlist folder.
    #[serde(default)]
    pub playlist_folder: Option<String>,
}

pub struct DownloadHandle {
    pub id: Uuid,
    pub state: Mutex<DownloadState>,
    pub cancel: AtomicBool,
    pub pause: AtomicBool,
    pub pid: AtomicU32,
}

/// A playlist detected by a download worker and handed over to the UI:
/// the worker analysed the link, found a playlist and pushed the entry
/// list here (its own row is removed WITHOUT a history entry – a playlist
/// itself is never a download). The UI shows the «Плейлист» dialog or,
/// per the reaction setting, starts all entries silently. Memory only –
/// never serialized.
pub struct PlaylistRequest {
    /// The original playlist URL (kept for logging).
    pub url: String,
    /// Playlist title (may be missing).
    pub title: Option<String>,
    /// Viewable entries (unavailable ones were skipped by the parser).
    pub entries: Vec<PlaylistEntry>,
    /// Cookies of the original request (memory only – never serialized).
    /// `Arc<str>`: the playlist entries share ONE copy of the blob.
    pub cookies: Option<Arc<str>>,
}

impl DownloadHandle {
    pub fn new(url: String, directory: PathBuf) -> Self {
        Self {
            id: Uuid::new_v4(),
            state: Mutex::new(DownloadState {
                id: Uuid::nil(),
                url,
                filename: None,
                directory,
                status: Status::Analyzing,
                progress: 0,
                current_stage: 1,
                total_stages: 0,
                started_at: Local::now(),
                ended_at: None,
                error: None,
                resumable: None,
                log_tail: std::collections::VecDeque::new(),
                speed_bps: None,
                eta_secs: None,
                total_bytes: None,
                playlist_folder: None,
            }),
            cancel: AtomicBool::new(false),
            pause: AtomicBool::new(false),
            pid: AtomicU32::new(0),
        }
    }

    pub fn snapshot(&self) -> DownloadState {
        self.state.lock().clone()
    }

    pub fn set_status(&self, status: Status, stage: u8, total: u8) {
        let mut s = self.state.lock();
        s.status = status;
        s.current_stage = stage;
        s.total_stages = total;
        s.progress = 0;
        // Reset speed/ETA/size: they belonged to the previous download phase
        // and should accumulate again.
        s.speed_bps = None;
        s.eta_secs = None;
        s.total_bytes = None;
    }
}

/// Maximum notification queue size (oldest are evicted).
const NOTIFY_QUEUE_CAP: usize = 10;

/// Backend event queue for UI toasts (plan area 5 – `AppState` split into
/// cohesive services): workers (downloads, extension server, version check)
/// push events here, the UI drains the queue when rendering. On overflow the
/// oldest events are dropped. Memory only – never serialized.
pub struct NotifyQueue {
    queue: Mutex<VecDeque<(String, bool)>>,
}

impl NotifyQueue {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// Put an event into the toast queue (called from workers; the UI picks
    /// events up when rendering). `ok` – success (green) or error (red).
    pub fn notify(&self, msg: impl Into<String>, ok: bool) {
        let mut q = self.queue.lock();
        if q.len() >= NOTIFY_QUEUE_CAP {
            q.pop_front();
        }
        q.push_back((msg.into(), ok));
    }

    /// Take all pending events (the UI calls this at the start of a frame).
    pub fn drain(&self) -> Vec<(String, bool)> {
        let mut q = self.queue.lock();
        q.drain(..).collect()
    }
}

/// Queue of playlists detected by download workers, waiting for the UI to
/// show the «Плейлист» dialog (or to start all entries silently, per the
/// reaction setting). The worker side pushes; the UI drains the queue every
/// frame (plan area 5 – `AppState` split into cohesive services).
pub struct PlaylistQueue {
    queue: Mutex<VecDeque<PlaylistRequest>>,
}

impl PlaylistQueue {
    pub fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
        }
    }

    /// A worker hands over a detected playlist (its own row is already
    /// removed WITHOUT a history entry).
    pub fn push_back(&self, req: PlaylistRequest) {
        self.queue.lock().push_back(req);
    }

    /// The UI takes the next request (`None` when the queue is empty).
    pub fn pop_front(&self) -> Option<PlaylistRequest> {
        self.queue.lock().pop_front()
    }

    /// The UI puts a request back at the FRONT when the dialog is busy –
    /// it is picked up again on the next frame, order preserved.
    pub fn push_front(&self, req: PlaylistRequest) {
        self.queue.lock().push_front(req);
    }
}

/// Control state of the local extension HTTP server (plan area 5 –
/// `AppState` split into cohesive services): the listen address while it
/// runs, the time of the last request carrying cookies, and the stop flag
/// holder. Every method takes a SHORT-LIVED guard internally – no guard
/// ever escapes the struct (HANDOFF invariant 2).
pub struct ExtensionServerControl {
    /// Some("127.0.0.1:PORT") if the local server for the extension is running.
    addr: Mutex<Option<String>>,
    /// Time of the last request from the extension with cookies (for the
    /// "Cookies received: yes/no" indicator in advanced settings).
    cookies: Mutex<Option<DateTime<Local>>>,
    /// Stop flag for the extension server (so it can be stopped/restarted
    /// from "Advanced settings" without restarting the application).
    stop: Mutex<Option<Arc<AtomicBool>>>,
    /// B7: human-readable bind-failure reason («порт 8080 занят»), set by
    /// the server thread when the listen bind fails; cleared on the next
    /// successful bind / server (re)start / manual stop.
    bind_error: Mutex<Option<String>>,
}

impl ExtensionServerControl {
    pub fn new() -> Self {
        Self {
            addr: Mutex::new(None),
            cookies: Mutex::new(None),
            stop: Mutex::new(None),
            bind_error: Mutex::new(None),
        }
    }

    /// The server thread publishes its address on bind and clears it on
    /// shutdown; the UI clears it when stopping the server manually.
    pub fn set_addr(&self, addr: Option<String>) {
        *self.addr.lock() = addr;
    }

    /// B6: clear the published address ONLY when it equals `expected` –
    /// an OLD server thread finishing its shutdown must not wipe the
    /// address of the NEW server (port change: stop+start in one frame;
    /// the old thread wakes from `accept()` 25–50 ms later and would
    /// otherwise `set_addr(None)` unconditionally). The comparison runs
    /// under the same lock hold – no TOCTOU window.
    pub fn clear_addr_if(&self, expected: &str) {
        let mut guard = self.addr.lock();
        if guard.as_deref() == Some(expected) {
            *guard = None;
        }
    }

    /// B7: publish (or clear) the bind-failure reason.
    pub fn set_bind_error(&self, msg: Option<String>) {
        *self.bind_error.lock() = msg;
    }

    /// Current bind-failure reason (clone – the guard never leaves the method).
    pub fn bind_error(&self) -> Option<String> {
        self.bind_error.lock().clone()
    }

    /// Current listen address (clone – the guard never leaves this method).
    pub fn addr(&self) -> Option<String> {
        self.addr.lock().clone()
    }

    /// Record that a request arrived WITH cookies (indicator timestamp).
    pub fn note_cookies(&self) {
        *self.cookies.lock() = Some(Local::now());
    }

    /// Time of the last cookies-bearing request (clone).
    pub fn cookies_time(&self) -> Option<DateTime<Local>> {
        *self.cookies.lock()
    }

    /// Publish (or clear) the server's stop flag.
    pub fn set_stop_flag(&self, flag: Option<Arc<AtomicBool>>) {
        *self.stop.lock() = flag;
    }

    /// The current stop flag (clone – the caller stores `true` into it).
    pub fn stop_flag(&self) -> Option<Arc<AtomicBool>> {
        self.stop.lock().clone()
    }
}

/// Which binary's cached version slot to read/write (plan area 5).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VersionSlot {
    YtDlp,
    Ffmpeg,
    Qjs,
}

/// Version caches for the status bar (plan area 5 – `AppState` split into
/// cohesive services): the last known version string of each of the three
/// binaries. `None` – the check has not finished yet; `Some("–")` – the
/// binary is missing/unresponsive. Each cache is its own mutex, touched
/// only through short-lived guards inside the methods.
pub struct VersionCaches {
    yt_dlp: Mutex<Option<String>>,
    ffmpeg: Mutex<Option<String>>,
    js_runtime: Mutex<Option<String>>,
}

impl VersionCaches {
    pub fn new() -> Self {
        Self {
            yt_dlp: Mutex::new(None),
            ffmpeg: Mutex::new(None),
            js_runtime: Mutex::new(None),
        }
    }

    /// Snapshot of the cached version for `slot` (clone – the guard never
    /// leaves this method).
    pub fn get(&self, slot: VersionSlot) -> Option<String> {
        match slot {
            VersionSlot::YtDlp => self.yt_dlp.lock().clone(),
            VersionSlot::Ffmpeg => self.ffmpeg.lock().clone(),
            VersionSlot::Qjs => self.js_runtime.lock().clone(),
        }
    }

    /// Store the version for `slot` (the startup check thread and the
    /// extension server's `/version` endpoint write here).
    pub fn set(&self, slot: VersionSlot, v: Option<String>) {
        match slot {
            VersionSlot::YtDlp => *self.yt_dlp.lock() = v,
            VersionSlot::Ffmpeg => *self.ffmpeg.lock() = v,
            VersionSlot::Qjs => *self.js_runtime.lock() = v,
        }
    }
}

/// Live download handles keyed by their id (plan area 5 – `AppState` split
/// into cohesive services): insert on start/retry, remove on terminal
/// status or deletion, snapshot/get for the UI cards, the log tab and the
/// updater. Every method takes a SHORT-LIVED guard internally and clones
/// out – no guard ever escapes the struct (HANDOFF invariant 2).
///
/// Lock order: the map mutex is independent; the codebase rule is
/// `downloads` (the map) FIRST, `handle.state` (a row) SECOND – never the
/// reverse (parking_lot mutexes are non-reentrant). Because the map guard
/// never leaves this struct, row-state readers MUST snapshot first
/// (`snapshot()`/`get()`) and lock the rows afterwards – the same
/// map→row direction, with the map lock already released.
pub struct Downloads {
    map: Mutex<HashMap<Uuid, Arc<DownloadHandle>>>,
}

impl Downloads {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    /// Register a handle under its id (start / retry).
    pub fn insert(&self, id: Uuid, handle: Arc<DownloadHandle>) {
        self.map.lock().insert(id, handle);
    }

    /// Remove and return the handle for `id` (`None` when absent – the
    /// delete dialogs rely on that early return).
    pub fn remove(&self, id: Uuid) -> Option<Arc<DownloadHandle>> {
        self.map.lock().remove(&id)
    }

    /// The handle for `id` (clone – the guard never leaves this method).
    pub fn get(&self, id: Uuid) -> Option<Arc<DownloadHandle>> {
        self.map.lock().get(&id).cloned()
    }

    /// All handles (clone-out snapshot – the map lock is released before
    /// the caller touches any row state).
    pub fn snapshot(&self) -> Vec<Arc<DownloadHandle>> {
        self.map.lock().values().cloned().collect()
    }
}

/// Persistent download history behind a service API (plan area 5 –
/// `AppState` split into cohesive services). The internal [`History`] and
/// its save discipline live here so callers stop repeating
/// "mutate → save → drop the guard → `note_history_save`": every mutator
/// saves and runs the shared failure handling INSIDE the method, with its
/// guard already dropped (no two mutexes are ever held at once – the same
/// rule as [`CookieStore`]).
pub struct HistoryService {
    lock: Mutex<History>,
    /// Target file for every write. Production uses
    /// `config::history_path()`; tests inject a sandbox path
    /// (`new_with_path`) so the disk side can be exercised.
    path: PathBuf,
    /// Bumped by EVERY in-memory mutation of `items` (`push_saved`,
    /// a FOUND `remove_saved`, `clear_saved`) – a plain `save()` does
    /// not mutate and does not bump. The UI keys its per-frame history
    /// row cache on [`HistoryService::generation`] (plan C1): the deep
    /// clone of the whole history used to run on every repaint.
    /// `SeqCst` to match the other service counters; the UI thread
    /// reads it once per frame.
    generation: AtomicU64,
}

impl HistoryService {
    pub fn new(history: History) -> Self {
        Self {
            lock: Mutex::new(history),
            path: crate::config::history_path(),
            generation: AtomicU64::new(0),
        }
    }

    /// Test-only constructor: the same service writing to an explicit
    /// path (plan B2 verification – the concurrent-writer test needs a
    /// sandbox history file instead of the exe-dir one).
    #[cfg(test)]
    pub fn new_with_path(history: History, path: PathBuf) -> Self {
        Self {
            lock: Mutex::new(history),
            path,
            generation: AtomicU64::new(0),
        }
    }

    /// Current mutation generation (plan C1) – the UI cache key.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// All history items, oldest first (clone – the guard never leaves
    /// this method). The UI iterates the snapshot in reverse (newest
    /// first) and skips rows that are still active downloads.
    pub fn items_snapshot(&self) -> Vec<DownloadState> {
        self.lock.lock().items.clone()
    }

    /// The single item with the given id (clone – `None` when absent).
    pub fn item(&self, id: Uuid) -> Option<DownloadState> {
        self.lock.lock().items.iter().find(|i| i.id == id).cloned()
    }

    /// Plain save WITHOUT any mutation and WITHOUT the shared failure
    /// note – used by the updater's `save_config_and_history`, which has
    /// its own log line. The guard is held across `save()` exactly like
    /// the old raw-mutex call site.
    pub fn save(&self) -> anyhow::Result<()> {
        self.lock.lock().save_to(&self.path)
    }

    /// Append an item, save, drop the guard, then run the shared failure
    /// handling (warn on every failure, toast every N-th consecutive
    /// one). The `finish_terminal` pattern.
    pub fn push_saved(&self, queue: &NotifyQueue, item: DownloadState) {
        let save_err = {
            let mut h = self.lock.lock();
            h.items.push(item);
            self.generation.fetch_add(1, Ordering::SeqCst);
            h.save_to(&self.path).err()
        };
        note_history_save(queue, save_err);
    }

    /// Remove the item with the given id, save, drop the guard, then run
    /// the shared failure handling (the retry/delete/delete_record
    /// pattern). `None` when the id is absent – NOTHING was saved and
    /// nothing was noted (the early-return semantics the delete callers
    /// rely on).
    pub fn remove_saved(&self, queue: &NotifyQueue, id: Uuid) -> Option<DownloadState> {
        let (item, save_err) = {
            let mut h = self.lock.lock();
            let pos = h.items.iter().position(|i| i.id == id)?;
            let item = h.items.remove(pos);
            self.generation.fetch_add(1, Ordering::SeqCst);
            (item, h.save_to(&self.path).err())
        };
        note_history_save(queue, save_err);
        Some(item)
    }

    /// Clear-history dialog pattern: clear the items and write the empty
    /// file under ONE lock hold (plan B2). The old design cleared under
    /// the lock, RELEASED it, then wrote a fresh `History::default()` – a
    /// concurrent `push_saved`/`remove_saved` could land between the
    /// clear and the write, leaving `[]` on disk while memory kept the
    /// newer record (a crash in between lost it), and the pid-shared
    /// tmp name of `atomic_write` collided with the concurrent writer.
    /// Holding the lock across clear+serialize+write makes the memory
    /// and disk snapshots consistent; the stall it causes is the same
    /// one `push_saved`/`remove_saved`/`save` already accept (one small
    /// JSON write). The caller keeps its OWN toast texts («История
    /// очищена» / «Не удалось сохранить: …») – the shared
    /// `note_history_save` is deliberately NOT used here (different
    /// wording, and the repeat guard must not be engaged by this path).
    pub fn clear_saved(&self) -> anyhow::Result<()> {
        let mut h = self.lock.lock();
        h.items.clear();
        self.generation.fetch_add(1, Ordering::SeqCst);
        h.save_to(&self.path)
    }
}

/// In-memory cookie blobs keyed by download id (plan area 5). Cookies are
/// NEVER part of any serialized type – the old serde(skip) annotations on
/// DownloadState/Resumable are gone, so no history-write path can leak
/// them even accidentally.
///
/// Lock order: the store mutex is independent; NEVER hold it while taking
/// another lock – every method takes a short-lived guard internally and
/// clones out, so no guard ever escapes the struct (same discipline as
/// the other area-5 services, HANDOFF §0.1 invariant 2).
pub struct CookieStore {
    map: Mutex<HashMap<Uuid, Arc<str>>>,
}

impl CookieStore {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }

    /// Store the cookie blob for a download id (called when a download is
    /// started or retried; `Arc<str>` – playlist entries share ONE copy
    /// of the blob, plan 2.1).
    pub fn put(&self, id: Uuid, blob: Arc<str>) {
        self.map.lock().insert(id, blob);
    }

    /// The stored blob for `id` (clone – the guard never leaves this
    /// method). `None` when the download had no cookies or the record is
    /// gone.
    pub fn get(&self, id: Uuid) -> Option<Arc<str>> {
        self.map.lock().get(&id).cloned()
    }

    /// Drop the stored blob – the record is gone, its cookies must not
    /// linger.
    pub fn remove(&self, id: Uuid) {
        self.map.lock().remove(&id);
    }

    /// Number of stored blobs (tests only – hence `cfg(test)`: the
    /// release build must stay warning-free).
    #[cfg(test)]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.map.lock().len()
    }
}

/// Control state of the built-in updater (plan area 5 – `AppState` split):
/// the [`UpdaterState`] the updater machinery writes and the UI polls every
/// frame, plus the cancel flag the UI's «Отменить» sets. Guards never
/// escape this struct: value readers use [`UpdaterControl::snapshot`]
/// (clone out), variant-only readers use [`UpdaterControl::with_state`]
/// (the guard lives inside the closure call), writers use
/// [`UpdaterControl::set`] / [`UpdaterControl::start_if_available`]. The
/// cancel flag is an `AtomicBool` behind an `Arc` – no lock involved;
/// [`UpdaterControl::cancel_handle`] hands the clone to background threads
/// exactly like the old raw `updater_cancel` field. The state mutex is
/// independent – no two mutexes are ever held at once.
pub struct UpdaterControl {
    state: Mutex<UpdaterState>,
    cancel: Arc<AtomicBool>,
}

impl UpdaterControl {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(UpdaterState::default()),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The current state (clone – the guard never leaves this method). The
    /// updater dialog takes this snapshot once per frame, same cost as the
    /// old raw `lock().clone()`.
    pub fn snapshot(&self) -> UpdaterState {
        self.state.lock().clone()
    }

    /// Variant-only inspection WITHOUT cloning (the per-frame UI readers
    /// and the hourly re-check loop): the guard is taken and dropped
    /// INSIDE this method – the closure sees the state by reference and
    /// must not take any other lock while it runs (HANDOFF invariant 2).
    pub fn with_state<R>(&self, f: impl FnOnce(&UpdaterState) -> R) -> R {
        f(&self.state.lock())
    }

    /// Publish a new state (the machinery writes Checking / Available /
    /// Downloading / Installing / Error / Restarting / Idle through this).
    pub fn set(&self, next: UpdaterState) {
        *self.state.lock() = next;
    }

    /// Double-click guard of `updater::begin_update`: the `Available`
    /// check AND the write of the initial state happen under ONE guard
    /// hold (the old raw code did both inside a single `lock()` block).
    /// `false` when the current state is not `Available` – NOTHING is
    /// written.
    pub fn start_if_available(&self, initial: UpdaterState) -> bool {
        let mut st = self.state.lock();
        if !matches!(*st, UpdaterState::Available(_)) {
            return false;
        }
        *st = initial;
        true
    }

    /// The UI's «Отменить»: ask the running update to stop.
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Whether cancellation was requested (the worker reads it back after
    /// the update phase returns).
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Clear the cancel flag (plan start of `begin_update` and of the
    /// version check – a stale `true` must not suppress later offers).
    pub fn reset_cancel(&self) {
        self.cancel.store(false, Ordering::SeqCst);
    }

    /// Clone of the cancel flag for handing to background threads (the old
    /// `Arc::clone(&state.updater_cancel)`): the thread keeps polling the
    /// SAME flag the UI sets via [`UpdaterControl::request_cancel`].
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

pub struct AppState {
    pub config: RwLock<Config>,
    /// Live download handles keyed by id (the map itself lives in the
    /// [`Downloads`] service – plan area 5).
    pub downloads: Downloads,
    /// Persistent download history (the [`History`] type and its save
    /// discipline live behind the [`HistoryService`] API – plan area 5).
    pub history: HistoryService,
    /// Version caches for the status bar (the three fields live in the
    /// [`VersionCaches`] service – plan area 5).
    pub versions: VersionCaches,
    /// Extension server control state – address, cookies indicator and
    /// stop flag (the fields live in the [`ExtensionServerControl`]
    /// service, plan area 5).
    pub extension_server: ExtensionServerControl,
    /// Backend event queue for UI toasts (the queue's cap/eviction logic
    /// lives in [`NotifyQueue`] – plan area 5).
    pub notify_queue: NotifyQueue,
    /// Playlists detected by download workers, waiting for the UI (the
    /// queue itself is the [`PlaylistQueue`] service – plan area 5).
    pub playlist_queue: PlaylistQueue,
    /// In-memory cookie blobs keyed by download id (the [`CookieStore`]
    /// service – plan area 5). Cookies never reach any serialized type.
    pub cookie_store: CookieStore,
    /// Built-in updater state (startup check, update dialog, progress) and
    /// the cancel flag for the running update – both live in the
    /// [`UpdaterControl`] service (plan area 5). Written by the updater
    /// thread, polled by the UI every frame.
    pub updater: UpdaterControl,
}

/// Repeat guard for the history-save toast (plan area 5): the log warning
/// fires on EVERY failed save, but the user toast is queued only every
/// `HISTORY_SAVE_TOAST_EVERY`-th CONSECUTIVE failure – a batch of parallel
/// downloads must not flood the toast queue when the history file cannot
/// be written. Reset on the first successful save. A module-level static
/// (not an `AppState` field): there is exactly one `AppState` per process,
/// and the AppState split task should not inherit extra bookkeeping.
const HISTORY_SAVE_TOAST_EVERY: u32 = 5;
static HISTORY_SAVE_FAILS: AtomicU32 = AtomicU32::new(0);

/// True when a toast is due for the given number of consecutive
/// history-save failures (every `HISTORY_SAVE_TOAST_EVERY`-th one).
fn history_save_toast_due(consecutive_fails: u32) -> bool {
    consecutive_fails > 0 && consecutive_fails.is_multiple_of(HISTORY_SAVE_TOAST_EVERY)
}

/// Shared history-save failure handling (plan area 5): warn on EVERY failed
/// save, toast the user every `HISTORY_SAVE_TOAST_EVERY`-th CONSECUTIVE
/// failure (the repeat guard above); a successful save resets the counter.
/// `save_err` is `History::save().err()` – the [`HistoryService`] mutators
/// call this ONLY AFTER dropping their guard (this helper locks the notify
/// queue; no two mutexes are ever held at once).
fn note_history_save(queue: &NotifyQueue, save_err: Option<anyhow::Error>) {
    match save_err {
        None => HISTORY_SAVE_FAILS.store(0, Ordering::SeqCst),
        Some(e) => {
            let fails = HISTORY_SAVE_FAILS.fetch_add(1, Ordering::SeqCst) + 1;
            tracing::warn!("не удалось сохранить историю: {e}");
            if history_save_toast_due(fails) {
                queue.notify(format!("История не сохраняется: {e}"), false);
            }
        }
    }
}

impl AppState {
    pub fn new(config: Config, history: History) -> Self {
        Self {
            config: RwLock::new(config),
            downloads: Downloads::new(),
            history: HistoryService::new(history),
            versions: VersionCaches::new(),
            extension_server: ExtensionServerControl::new(),
            notify_queue: NotifyQueue::new(),
            playlist_queue: PlaylistQueue::new(),
            cookie_store: CookieStore::new(),
            updater: UpdaterControl::new(),
        }
    }

    /// Put an event into the toast queue – a facade over [`NotifyQueue::notify`]
    /// (the cap/eviction logic lives in the service, plan area 5; the facade
    /// keeps the ~30 worker/UI call sites unchanged).
    pub fn notify(&self, msg: impl Into<String>, ok: bool) {
        self.notify_queue.notify(msg, ok);
    }

    pub fn finish_terminal(&self, handle: &DownloadHandle, status: Status, error: Option<String>) {
        let err_desc = error.clone();
        {
            let mut s = handle.state.lock();
            if s.status.is_terminal() {
                return;
            }
            s.status = status;
            s.error = error;
            s.ended_at = Some(Local::now());
            if status == Status::Completed {
                s.progress = 100;
                s.resumable = None;
            }
        }
        // Plan A1: the analysis dump is not needed on ANY terminal status –
        // Completed/Cancelled clean their temp files below, and an Error
        // row re-analyses from scratch on «Повтор» (retry keeps the id and
        // saves a fresh dump; removing the old one here just keeps `bin\`
        // clean when the row is never retried). No lock is held here.
        crate::download::remove_info_file(handle.id);
        let mut snap = handle.snapshot();
        snap.resumable = None; // don't bloat the history
        // Toast name – captured before the snapshot moves into history.
        let toast_name = snap.filename.clone().unwrap_or_else(|| snap.url.clone());
        // History save is non-fatal (a failed save must never break the
        // download flow), but it must not be silent either: the service
        // pushes, saves, DROPS its guard and runs the shared failure
        // handling (warn on every failure, toast every
        // HISTORY_SAVE_TOAST_EVERY-th consecutive one) before returning –
        // no two mutexes are ever held at once.
        self.history.push_saved(&self.notify_queue, snap);
        self.downloads.remove(handle.id);
        // Cookies are NOT removed from the cookie store here (plan area
        // 5): an Error/Cancelled row is still retryable from the history
        // and `download::retry` reads its cookies back from the store –
        // they are dropped only when the record itself is deleted
        // (`download::delete` / `download::delete_record`).
        // The user is notified about ERRORS only (decision 2026-12-26):
        // success stays a log note, errors get a toast plus a taskbar
        // flash (visible even when the window is minimized).
        match status {
            Status::Completed => {
                crate::logging::note(format!("загрузка завершена успешно: {}", handle.id))
            }
            Status::Error => {
                self.notify(
                    format!("Загрузка завершилась с ошибкой: {toast_name}"),
                    false,
                );
                crate::ui::flash_taskbar();
                crate::logging::note(format!(
                    "загрузка завершилась ошибкой: {}: {}",
                    handle.id,
                    err_desc.as_deref().unwrap_or("?")
                ))
            }
            Status::Cancelled => crate::logging::note(format!("загрузка отменена: {}", handle.id)),
            _ => {}
        }

        if status == Status::Cancelled || status == Status::Completed {
            // Delete temp files in the folder the download went to (not the
            // current config – the folder could have been changed mid-download).
            let dir = handle.state.lock().directory.clone();
            let prefix = format!(".ytdlp-{}", handle.id);
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with(&prefix) {
                        let _ = std::fs::remove_file(e.path());
                    }
                }
            }
        }
    }
}

pub fn final_filename(
    info: &VideoInfo,
    formats: &FormatSelection,
    cfg: &Config,
    dir: &Path,
) -> (String, PathBuf) {
    let ext = if formats.audio_only {
        // The yt-dlp command extracts the audio into the TARGET container
        // (`-x --audio-format`), so the final file carries that extension –
        // not the source stream's one (a webm/opus source still ends up
        // as .m4a/.mp3).
        if cfg.audio_format == "mp3" {
            ".mp3".to_string()
        } else {
            ".m4a".to_string()
        }
    } else {
        crate::filename::extension_for(
            formats.video_format.as_ref().and_then(|f| f.ext.as_deref()),
            true,
        )
    };
    let base = filename::sanitize(
        info.title.as_deref().unwrap_or("video"),
        cfg.max_filename_len,
    );
    // `dir` – the effective download directory (the config directory, or
    // the config directory joined with the playlist subfolder); the name
    // collision is resolved inside it.
    let path = filename::unique_path(dir, &base, &ext);
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    (name, path)
}

pub fn reset_flags(h: &DownloadHandle) {
    h.cancel.store(false, Ordering::SeqCst);
    h.pause.store(false, Ordering::SeqCst);
    h.pid.store(0, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Security invariant (HANDOFF §3): cookies must never reach the JSON
    /// history. They are not even fields of `DownloadState`/`Resumable`
    /// anymore – they live in the [`CookieStore`] only – so no
    /// history-write path can leak them even accidentally.
    #[test]
    fn cookies_live_only_in_the_store() {
        // Explicit type: the old test got it from the `cookies_raw` field
        // annotation, which no longer exists.
        let secret: Arc<str> = Arc::from("sessionid=SUPER_SECRET");
        let store = CookieStore::new();
        let handle = DownloadHandle::new(
            "https://example.test/watch?v=x".to_string(),
            PathBuf::from("."),
        );
        let id = handle.id;
        store.put(id, secret.clone());

        // Serialize both types that can end up in the history JSON.
        let state_json = serde_json::to_string(&handle.snapshot()).unwrap();
        let resumable = Resumable {
            video_info: VideoInfo::default(),
            formats: FormatSelection {
                video_format: None,
                audio_format: None,
                video_format_id: String::new(),
                audio_format_id: None,
                combined: false,
                audio_only: false,
            },
        };
        let resumable_json = serde_json::to_string(&resumable).unwrap();

        for json in [&state_json, &resumable_json] {
            assert!(!json.contains("SUPER_SECRET"));
            assert!(!json.contains("cookies"));
        }
        // The store still hands the blob back – that is what `resume`
        // and `retry` read from.
        assert_eq!(store.get(id).as_deref(), Some("sessionid=SUPER_SECRET"));
    }

    /// [`CookieStore`] semantics: put/get/remove/len.
    #[test]
    fn cookie_store_put_get_remove() {
        let store = CookieStore::new();
        let id = Uuid::new_v4();
        assert_eq!(store.len(), 0);
        assert!(store.get(id).is_none());
        store.put(id, Arc::from("a=1"));
        assert_eq!(store.len(), 1);
        assert_eq!(store.get(id).as_deref(), Some("a=1"));
        // Overwrite replaces the blob under the same id.
        store.put(id, Arc::from("b=2"));
        assert_eq!(store.len(), 1);
        assert_eq!(store.get(id).as_deref(), Some("b=2"));
        store.remove(id);
        assert_eq!(store.len(), 0);
        assert!(store.get(id).is_none());
    }

    /// Repeat guard for the history-save toast: the log warning fires on
    /// every failure, the toast only every `HISTORY_SAVE_TOAST_EVERY`-th
    /// consecutive one (5th, 10th, …), never on zero.
    #[test]
    fn history_save_toast_guard_fires_every_n_consecutive_failures() {
        assert!(!history_save_toast_due(0));
        assert!(!history_save_toast_due(1));
        assert!(!history_save_toast_due(HISTORY_SAVE_TOAST_EVERY - 1));
        assert!(history_save_toast_due(HISTORY_SAVE_TOAST_EVERY));
        assert!(!history_save_toast_due(HISTORY_SAVE_TOAST_EVERY + 1));
        assert!(history_save_toast_due(HISTORY_SAVE_TOAST_EVERY * 2));
    }

    /// Backward compatibility: history files written before the
    /// cookie-store refactor may carry `cookies_raw` (the field used to
    /// be serde-skipped) – they must still parse; the struct no longer
    /// has the field at all and serde ignores unknown fields.
    #[test]
    fn old_history_with_cookies_raw_still_parses() {
        let json = r#"{
            "video_info": {},
            "formats": {
                "video_format": null,
                "audio_format": null,
                "video_format_id": "",
                "audio_format_id": null,
                "combined": false
            },
            "cookies_raw": "sessionid=SUPER_SECRET"
        }"#;
        let r: Resumable = serde_json::from_str(json).unwrap();
        // Parsing succeeds; the unknown field is simply ignored.
        assert!(r.video_info.title.is_none());
    }

    /// Minimal history item for the read-side tests: a fresh handle
    /// snapshot with the id overridden (`DownloadState` has no cheaper
    /// constructor).
    fn test_item(id: Uuid) -> DownloadState {
        let mut s =
            DownloadHandle::new("https://x.test".to_string(), PathBuf::from(".")).snapshot();
        s.id = id;
        s
    }

    /// [`Downloads`] service semantics: insert/get/remove/snapshot.
    #[test]
    fn downloads_service_insert_get_remove() {
        let dl = Downloads::new();
        let h1 = Arc::new(DownloadHandle::new(
            "https://a.test/v1".to_string(),
            PathBuf::from("."),
        ));
        let h2 = Arc::new(DownloadHandle::new(
            "https://b.test/v2".to_string(),
            PathBuf::from("."),
        ));
        assert!(dl.snapshot().is_empty());
        assert!(dl.get(h1.id).is_none());
        dl.insert(h1.id, Arc::clone(&h1));
        dl.insert(h2.id, Arc::clone(&h2));
        assert_eq!(dl.snapshot().len(), 2);
        // get clones out – the same handle comes back.
        assert_eq!(dl.get(h1.id).unwrap().id, h1.id);
        // remove returns the handle; a second remove reports absence
        // (the early-return semantics the delete dialogs rely on).
        assert!(dl.remove(h1.id).is_some());
        assert!(dl.remove(h1.id).is_none());
        assert!(dl.get(h1.id).is_none());
        assert_eq!(dl.snapshot().len(), 1);
    }

    /// [`HistoryService`] read side: `items_snapshot`/`item` clone out –
    /// mutating a snapshot must not affect the service.
    #[test]
    fn history_service_snapshot_and_item() {
        let id_a = Uuid::new_v4();
        let id_b = Uuid::new_v4();
        let svc = HistoryService::new(History::with_items(vec![test_item(id_a), test_item(id_b)]));
        let mut snap = svc.items_snapshot();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].id, id_a);
        assert_eq!(svc.item(id_b).unwrap().id, id_b);
        assert!(svc.item(Uuid::new_v4()).is_none());
        snap.clear();
        assert_eq!(svc.items_snapshot().len(), 2);
    }

    /// [`HistoryService::remove_saved`] with an ABSENT id returns `None`
    /// WITHOUT saving and WITHOUT noting anything (the early-return path
    /// `download::delete`/`delete_record` rely on) – no disk I/O, no
    /// toast. The FOUND path writes through `History::save_to` to the
    /// service's path; the disk side of the mutators is exercised by
    /// `history_service_concurrent_push_and_clear` below (sandbox path
    /// injected via `new_with_path`).
    #[test]
    fn history_service_remove_saved_unknown_id_is_noop() {
        let id = Uuid::new_v4();
        let svc = HistoryService::new(History::with_items(vec![test_item(id)]));
        let queue = NotifyQueue::new();
        assert!(svc.remove_saved(&queue, Uuid::new_v4()).is_none());
        // Nothing was noted and nothing was removed.
        assert!(queue.drain().is_empty());
        assert_eq!(svc.items_snapshot().len(), 1);
    }

    /// Plans B1+B2 at the service level: several threads – some pushing
    /// download-like records (`finish_terminal` pattern), some clearing
    /// the history (dialog pattern) – hammer ONE history file. The old
    /// code had two defects this test covers: (1) `atomic_write`'s
    /// pid-shared tmp name – concurrent writers truncated each other's
    /// in-flight tmp (save errors / corrupt target); (2) `clear_saved`
    /// released the lock before writing, so a stale `[]` snapshot could
    /// land over a newer record on disk. Now: per-call tmp names +
    /// clear-under-one-lock-hold – every call succeeds, the file is
    /// always valid JSON, no tmp file is left behind.
    #[test]
    fn history_service_concurrent_push_and_clear() {
        let dir = std::env::temp_dir().join("gimma-vid-state-history-concurrent");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("download-history.json");
        let svc = Arc::new(HistoryService::new_with_path(
            History::default(),
            path.clone(),
        ));
        let queue = Arc::new(NotifyQueue::new());

        let handles: Vec<_> = (0u32..4)
            .map(|t| {
                let svc = Arc::clone(&svc);
                let queue = Arc::clone(&queue);
                std::thread::spawn(move || {
                    if t % 2 == 0 {
                        // Push side: no Result – failures only reach the
                        // queue; assert them via the final file instead.
                        for _ in 0..40 {
                            svc.push_saved(&queue, test_item(Uuid::new_v4()));
                        }
                        Vec::new()
                    } else {
                        // Clear side: every failure would be a regression.
                        let mut errs = Vec::new();
                        for _ in 0..40 {
                            if let Err(e) = svc.clear_saved() {
                                errs.push(e.to_string());
                            }
                        }
                        errs
                    }
                })
            })
            .collect();
        for h in handles {
            let errs: Vec<String> = h.join().expect("thread panicked");
            assert!(errs.is_empty(), "clear_saved failed: {errs:?}");
        }
        // The file is valid JSON (it may be empty – a clear can be last).
        let json = std::fs::read_to_string(&path).unwrap();
        let _parsed: Vec<DownloadState> = serde_json::from_str(&json).unwrap();
        // No tmp leftovers next to the target.
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "tmp file left behind");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Plan C1: the generation counter advances on EVERY in-memory
    /// mutation (push / found-remove / clear) and does NOT advance on a
    /// no-op remove (absent id) or a plain `save()` – the UI row cache
    /// keys on it, so a missed bump would freeze the list and a spurious
    /// one would defeat the cache.
    #[test]
    fn history_service_generation_advances_on_mutators() {
        let dir = std::env::temp_dir().join("gimma-vid-state-history-gen");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("download-history.json");
        let svc = HistoryService::new_with_path(History::default(), path);
        let queue = NotifyQueue::new();
        assert_eq!(svc.generation(), 0);
        svc.push_saved(&queue, test_item(Uuid::new_v4()));
        assert_eq!(svc.generation(), 1);
        // Absent id – nothing changed, no bump (the early-return path).
        let id = Uuid::new_v4();
        assert!(svc.remove_saved(&queue, id).is_none());
        assert_eq!(svc.generation(), 1);
        // Push that id, then remove it (found) – bump.
        svc.push_saved(&queue, test_item(id));
        assert_eq!(svc.generation(), 2);
        assert!(svc.remove_saved(&queue, id).is_some());
        assert_eq!(svc.generation(), 3);
        // A plain save mutates nothing – no bump.
        svc.save().unwrap();
        assert_eq!(svc.generation(), 3);
        // Clear – bump.
        svc.push_saved(&queue, test_item(Uuid::new_v4()));
        svc.clear_saved().unwrap();
        assert_eq!(svc.generation(), 5);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// B6+B7: [`ExtensionServerControl`] – `clear_addr_if` clears only on
    /// an exact address match (the OLD server thread must not wipe the
    /// NEW server's address on a port change); `bind_error` round-trips
    /// and clears with `None`.
    #[test]
    fn extension_server_clear_addr_if_and_bind_error() {
        let ctl = ExtensionServerControl::new();
        // B7: no error by default; set/clear round-trip.
        assert_eq!(ctl.bind_error(), None);
        ctl.set_bind_error(Some("порт 8080 занят".into()));
        assert_eq!(ctl.bind_error().as_deref(), Some("порт 8080 занят"));
        ctl.set_bind_error(None);
        assert_eq!(ctl.bind_error(), None);

        // B6: a mismatched address stays (the old thread wakes up AFTER
        // the new server already published its own address).
        ctl.set_addr(Some("127.0.0.1:8081".into()));
        ctl.clear_addr_if("127.0.0.1:8080");
        assert_eq!(ctl.addr().as_deref(), Some("127.0.0.1:8081"));
        // A matching address clears.
        ctl.clear_addr_if("127.0.0.1:8081");
        assert_eq!(ctl.addr(), None);
        // Clearing an empty address is a no-op.
        ctl.clear_addr_if("127.0.0.1:8080");
        assert_eq!(ctl.addr(), None);
    }

    /// [`UpdaterControl`] state side: the default is Idle; `set`/`snapshot`
    /// round-trip through the payload-bearing variants (`snapshot` CLONES
    /// out – the service keeps its own copy); `with_state` sees the same
    /// value without cloning; `start_if_available` is the double-click
    /// guard of `begin_update` (Available → initial under ONE lock hold,
    /// refused – writing nothing – otherwise). I/O-free.
    #[test]
    fn updater_control_state_roundtrip() {
        use crate::updater::UpdatePlan;

        let ctl = UpdaterControl::new();
        assert_eq!(ctl.snapshot(), UpdaterState::Idle);
        ctl.set(UpdaterState::Checking);
        assert_eq!(ctl.snapshot(), UpdaterState::Checking);
        ctl.set(UpdaterState::Downloading {
            message: "Загрузка yt-dlp.exe".into(),
            percent: 42,
            downloaded: 100,
            total: 200,
        });
        match ctl.snapshot() {
            UpdaterState::Downloading {
                message,
                percent,
                downloaded,
                total,
            } => {
                assert_eq!(message, "Загрузка yt-dlp.exe");
                assert_eq!(percent, 42);
                assert_eq!(downloaded, 100);
                assert_eq!(total, 200);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        // with_state observes the same value (no clone), and a snapshot
        // taken earlier never mutated the service.
        assert!(ctl.with_state(|s| matches!(s, UpdaterState::Downloading { percent: 42, .. })));
        // start_if_available REFUSES while the state is not Available and
        // writes nothing.
        assert!(!ctl.start_if_available(UpdaterState::Installing));
        assert!(ctl.with_state(|s| matches!(s, UpdaterState::Downloading { .. })));
        // From Available the initial state IS written by the same call.
        ctl.set(UpdaterState::Available(UpdatePlan {
            app: true,
            yt_dlp: false,
            qjs: false,
            remote: Default::default(),
        }));
        assert!(ctl.start_if_available(UpdaterState::Restarting));
        assert_eq!(ctl.snapshot(), UpdaterState::Restarting);
    }

    /// [`UpdaterControl`] cancel-flag semantics: request/reset through the
    /// service, and the handle handed to a background thread is the SAME
    /// `AtomicBool` behind the `Arc` (a request is visible through it and
    /// a reset clears it). I/O-free.
    #[test]
    fn updater_control_cancel_flag() {
        let ctl = UpdaterControl::new();
        assert!(!ctl.cancel_requested());
        ctl.request_cancel();
        assert!(ctl.cancel_requested());
        let handle = ctl.cancel_handle();
        // The thread-side clone sees the UI's request…
        assert!(handle.load(Ordering::SeqCst));
        // …and the reset clears the SAME flag (not a copy).
        ctl.reset_cancel();
        assert!(!ctl.cancel_requested());
        assert!(!handle.load(Ordering::SeqCst));
        ctl.request_cancel();
        assert!(handle.load(Ordering::SeqCst));
    }

    /// F9: [`NotifyQueue`] overflow – past [`NOTIFY_QUEUE_CAP`] the OLDEST
    /// events are evicted (the queue can never grow without bound), the
    /// survivors keep their order, and `drain` empties it.
    #[test]
    fn notify_queue_evicts_oldest_over_capacity() {
        let q = NotifyQueue::new();
        for i in 0..12 {
            q.notify(format!("msg{i}"), i % 2 == 0);
        }
        let drained = q.drain();
        assert_eq!(drained.len(), NOTIFY_QUEUE_CAP);
        // msg0 and msg1 were evicted; msg11 is the newest.
        assert_eq!(drained.first().unwrap().0, "msg2");
        assert_eq!(drained.last().unwrap().0, "msg11");
        assert!(!drained.last().unwrap().1, "odd index = error toast");
        assert!(q.drain().is_empty());
    }

    /// F9: [`final_filename`] – the audio-only target carries the
    /// CONFIGURED container (`.mp3`/`.m4a` from `cfg.audio_format`), not
    /// the source stream's one (a webm/opus source still ends up as
    /// .m4a/.mp3); anything that is not "mp3" becomes ".m4a". The video
    /// branch keeps `extension_for`'s answer from the chosen stream.
    #[test]
    fn final_filename_audio_target_uses_configured_container() {
        let dir =
            std::env::temp_dir().join(format!("gimma-final-filename-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let info = VideoInfo {
            title: Some("Трек".into()),
            ..Default::default()
        };
        // Audio-only selection with a webm/opus source stream.
        let audio_only = FormatSelection {
            video_format: None,
            audio_format: Some(crate::format::VideoFormatInfo {
                ext: Some("webm".into()),
                ..Default::default()
            }),
            video_format_id: String::new(),
            audio_format_id: Some("251".into()),
            combined: false,
            audio_only: true,
        };
        let cfg_mp3 = Config {
            audio_format: "mp3".into(),
            ..Default::default()
        };
        let (name, path) = final_filename(&info, &audio_only, &cfg_mp3, &dir);
        assert!(name.ends_with(".mp3"), "{name}");
        assert_eq!(path, dir.join(&name));

        let cfg_m4a = Config {
            audio_format: "m4a".into(),
            ..Default::default()
        };
        let (name, _) = final_filename(&info, &audio_only, &cfg_m4a, &dir);
        assert!(name.ends_with(".m4a"), "{name}");
        // A non-canonical value (normalized on load, but the branch is
        // "mp3 or m4a") still lands on .m4a.
        let cfg_other = Config {
            audio_format: "flac".into(),
            ..Default::default()
        };
        let (name, _) = final_filename(&info, &audio_only, &cfg_other, &dir);
        assert!(name.ends_with(".m4a"), "{name}");

        // Video branch: the chosen stream's container wins.
        let mut video_sel = audio_only.clone();
        video_sel.audio_only = false;
        video_sel.video_format = Some(crate::format::VideoFormatInfo {
            ext: Some("webm".into()),
            ..Default::default()
        });
        let (name, _) = final_filename(&info, &video_sel, &cfg_mp3, &dir);
        assert!(name.ends_with(".webm"), "{name}");

        std::fs::remove_dir_all(&dir).ok();
    }
}
