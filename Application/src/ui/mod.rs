mod cards;
mod dialogs;
// Plan C5: `ui()` split – the per-frame logic lives in `frame`, the
// layout panels in `panels` (no behaviour change; see the module docs).
mod frame;
mod helpers;
mod panels;
mod shell;
mod toasts;

// Re-export so the `crate::ui::flash_taskbar` path keeps working (the
// download worker in state.rs and the playlist drain call it through it).
pub use shell::flash_taskbar;

use eframe::{Frame, egui};
use egui_webview::{PageStatus, Url, WebViewResponse, WebViews};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::{
    config::{Config, ThemeMode},
    download, server as download_server,
    state::{AppState, DownloadState, Status, VersionSlot},
    theme,
    updater::UpdaterState,
    video_server,
};

use dialogs::{Confirm, PlaylistModal};
// Plan C5: only the helpers `mod.rs` itself still uses stay imported –
// the rest moved to `frame.rs` / `panels.rs` with the blocks they belong
// to (`trunc` stays: `notify` truncates the toast message).
use helpers::{quality_label, trunc};
use toasts::Toast;

/// UI scale limits (the "Размер текста" slider in Advanced settings).
const UI_SCALE_MIN: f32 = 0.8;
const UI_SCALE_MAX: f32 = 2.0;

/// Plan C2: debounce window for the deferred slider save – the disk write
/// runs this long after the last slider change. The idle repaint cycle is
/// 500 ms (`ui()` top), so the deadline frame always arrives without any
/// extra repaint request.
const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// One-slot mailbox for the video size probe thread (see `App::probe_slot`
/// and `PendingViewer`): `(file, Some(w, h))` when the probe succeeded,
/// `(file, None)` otherwise; the slot is taken in `ui()`.
type ProbeSlot = Arc<std::sync::Mutex<Option<(PathBuf, Option<(u32, u32)>)>>>;

/// Install a UI font at startup: Inter if present, otherwise the standard
/// Windows Segoe UI (excellent Cyrillic rendering – the target user is a
/// Russian speaker). Nothing is bundled: the font is read from
/// `C:\Windows\Fonts`; if neither is found the egui default stays.
///
/// The chain after the installed font keeps the egui defaults
/// (Ubuntu-Light → egui icons) as fallbacks. The Phosphor icon font
/// (`egui-phosphor`, line-art glyphs – NOT emoji) is inserted right after
/// the text font: its codepoints live in the Unicode Private Use Area, so
/// only icon glyphs resolve from it and ordinary text never does.
fn install_ui_font(ctx: &egui::Context) {
    let dir = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    let fonts_dir = Path::new(&dir).join("Fonts");
    // Windows file names are case-insensitive, so one spelling per font
    // is enough. First match wins (Inter preferred over Segoe UI).
    for (family, file) in [("Inter", "inter-regular.ttf"), ("Segoe UI", "segoeui.ttf")] {
        let path = fonts_dir.join(file);
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            family.to_owned(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        if let Some(chain) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            chain.insert(0, family.to_owned());
        }
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        ctx.set_fonts(fonts);
        tracing::info!("UI-шрифт: {family} ({})", path.display());
        return;
    }
    let mut fonts = egui::FontDefinitions::default();
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    ctx.set_fonts(fonts);
    tracing::info!("UI-шрифт: egui по умолчанию (Inter/Segoe UI не найдены)");
}

/// Resolve the configured theme mode to a concrete dark/light value.
/// `auto_dark` is the last known Windows system preference (Auto mode).
fn resolve_dark(mode: ThemeMode, auto_dark: bool) -> bool {
    match mode {
        ThemeMode::Light => false,
        ThemeMode::Dark => true,
        ThemeMode::Auto => auto_dark,
    }
}

/// Light snapshot of a list row for the UI: without `resumable` (it holds a
/// big video JSON, cloning it every frame is expensive).
struct ItemView {
    id: Uuid,
    url: String,
    filename: Option<String>,
    directory: PathBuf,
    status: Status,
    progress: u8,
    started_at: chrono::DateTime<chrono::Local>,
    ended_at: Option<chrono::DateTime<chrono::Local>>,
    error: Option<String>,
    /// Speed/ETA/size of the active download (for the compact caption).
    speed_bps: Option<f64>,
    eta_secs: Option<u32>,
    total_bytes: Option<u64>,
}

impl From<&DownloadState> for ItemView {
    fn from(s: &DownloadState) -> Self {
        Self {
            id: s.id,
            url: s.url.clone(),
            filename: s.filename.clone(),
            directory: s.directory.clone(),
            status: s.status,
            progress: s.progress,
            started_at: s.started_at,
            ended_at: s.ended_at,
            error: s.error.clone(),
            speed_bps: s.speed_bps,
            eta_secs: s.eta_secs,
            total_bytes: s.total_bytes,
        }
    }
}

/// Status filter for the history list (combo above the list, decision
/// 2026-12-26: search + status filter only, no pagination).
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryFilter {
    All,
    Active,
    Paused,
    Completed,
    Error,
    Cancelled,
}

impl HistoryFilter {
    const ALL: [HistoryFilter; 6] = [
        HistoryFilter::All,
        HistoryFilter::Active,
        HistoryFilter::Paused,
        HistoryFilter::Completed,
        HistoryFilter::Error,
        HistoryFilter::Cancelled,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::All => "Все статусы",
            Self::Active => "В работе",
            Self::Paused => "Приостановлено",
            Self::Completed => "Готово",
            Self::Error => "Ошибка",
            Self::Cancelled => "Отменено",
        }
    }

    fn matches(self, s: Status) -> bool {
        match self {
            Self::All => true,
            Self::Active => s.is_active(),
            Self::Paused => s == Status::Paused,
            Self::Completed => s == Status::Completed,
            Self::Error => s == Status::Error,
            Self::Cancelled => s == Status::Cancelled,
        }
    }
}

pub struct App {
    state: Arc<AppState>,
    ctx: egui::Context,
    /// Per-frame cache of the config (frame-perf pass 2026-12-30): the
    /// config holds PathBufs/Strings – cloning it every frame was the
    /// largest avoidable per-frame allocation. Refreshed ONLY where the
    /// config changes (`App::new` and `update_config` – the single write
    /// point); every read-only per-frame use takes an `Arc` clone of this
    /// instead of reading `state.config`.
    config_cached: Arc<Config>,
    /// Display strings derived from the config, refreshed together with
    /// `config_cached` (see [`App::refresh_config_cache`]): the «Куда
    /// сохранять» path label and the quality-combo selected text. Both
    /// were rebuilt (allocations) every frame before.
    dir_label: String,
    quality_label_cached: String,
    /// Per-frame memo of the card-header measurements, keyed by status
    /// (see `item_ui`): the status-badge width and the main-action button
    /// width depend on the status alone and on constants that cannot
    /// change within a frame, so each distinct status is measured at most
    /// once per frame instead of once per card. Values:
    /// (status, badge width, button width – 0.0 when the status has no
    /// button). Cleared at the top of every `ui()` frame.
    card_metrics: Vec<(Status, f32, f32)>,
    /// Throttle cache for the «Свойства» window's on-disk file stat (see
    /// `properties_dialog`): `(path, size, checked_at)` – the stat runs at
    /// most ~1 Hz (and immediately when the path changes) instead of every
    /// frame; the window is non-modal and may stay open for a long time.
    props_file_cache: Option<(PathBuf, Option<u64>, std::time::Instant)>,
    /// Plan C2: deadline of the deferred config save («Размер текста»
    /// slider): `Some` while a disk write is pending after the last slider
    /// change. `ui()` checks it every frame and `on_exit` flushes it, so
    /// the final drag position is never lost.
    config_save_due: Option<Instant>,
    /// Plan C1: the history portion of the list rows, cached as
    /// `Arc<ItemView>` (newest first) and rebuilt ONLY when the
    /// `HistoryService` generation counter changes – the deep clone of
    /// the whole history (`items_snapshot` + per-row conversion, measured
    /// 2.6–17.4 ms/frame at 50–500 records) used to run on every repaint.
    /// `hist_cache_gen` starts at `u64::MAX` (never equals a real
    /// generation) so the first frame always builds the cache. See
    /// `list_rows` in `helpers.rs`.
    hist_cache_gen: u64,
    hist_cache: Vec<Arc<ItemView>>,
    /// Exit handshake (see `Confirm::Exit` in `apply_confirm`): `Some`
    /// while the background thread kills the workers and waits for the
    /// history save; the flag inside is checked once per frame in `ui()`,
    /// which then requests the viewport close FROM THE UI THREAD. Keeps
    /// the 2 s wait off the UI thread (the window stays responsive).
    exit_wait: Option<Arc<AtomicBool>>,
    url: String,
    /// Whether the "Advanced settings" window is open.
    advanced_open: bool,
    /// Bumped every time the settings window is opened: the window then
    /// gets a fresh egui id, so its size/position are re-derived from the
    /// CURRENT viewport instead of a size persisted from a previous (maybe
    /// larger) session – user request 2026-12-27: the dialog must adapt to
    /// the window size and its close button must always stay visible.
    advanced_epoch: u32,
    /// Active tab of the "Advanced settings" window (2026-12-27):
    /// 0 – «Внешний вид», 1 – «Загрузки», 2 – «Расширение»,
    /// 3 – «Журнал приложения». Remembered between opens – no
    /// reset code needed.
    advanced_tab: usize,
    /// Whether the «Как подключить расширение» help dialog is open.
    /// Static content – a plain bool is enough; the dialog renders
    /// every frame while open (invariant 8 in §0.1: never `take()`).
    /// Two entry points (user request 2026-12-27): the «Расширение»
    /// tab of the advanced settings and the «Как использовать» block
    /// on the main screen.
    ext_help_open: bool,
    /// Log target: None – the application log, Some(id) – yt-dlp output
    /// for the active download.
    log_target: Option<Uuid>,
    /// Draft of the extension server port (edited as text).
    server_port_edit: String,
    /// Toast queue (up to 3): UI events and drained backend events; each
    /// toast fades in/out on its own timeline – see [`Toast::alpha`].
    toasts: std::collections::VecDeque<Toast>,
    /// Smoothed displayed progress per download (id → fraction 0..1) so
    /// progress bars glide instead of jumping on coarse (u8) updates.
    /// Entries are dropped when a row leaves the list or stops animating.
    progress_display: std::collections::HashMap<Uuid, f32>,
    /// True when an animation ran during the previous frame (a toast was
    /// fading, a progress bar was gliding); drives the adaptive repaint
    /// interval at the top of `ui` (fast while animating, slow when idle).
    animating: bool,
    confirm: Option<Confirm>,
    /// Technical error text for the "Details…" dialog.
    error_details: Option<String>,
    /// The open «Свойства» window (2026-12-30, user request): `Some(id)` –
    /// the history record whose properties are shown (all stored data + the
    /// file's actual state on disk). Opened by a LEFT click on a card/row;
    /// drawn every frame while open (invariant 8 – never `take()`).
    properties: Option<Uuid>,
    /// Remembered card heights (id → px) for the click region allocated
    /// BEFORE the card content (so the visible buttons keep winning clicks):
    /// the region's position comes from the current layout cursor (exact),
    /// only its height lags one frame behind a content change.
    card_heights: std::collections::HashMap<Uuid, f32>,
    /// The open «Плейлист» dialog (playlist detection hands requests over
    /// via `AppState.playlist_queue`; see `drain_playlist_requests`).
    playlist_modal: Option<PlaylistModal>,
    /// Window spawn fit has been performed (on the first frame where the
    /// window data is available; see fit_window_to_screen).
    spawn_checked: bool,
    /// History search: case-insensitive substring matched against the
    /// file name (or the URL while the name is not known yet).
    history_search: String,
    /// History status filter (combo above the list).
    history_filter: HistoryFilter,
    /// Whether the dark zinc theme is currently applied (for change detection).
    applied_dark: bool,
    /// Last known Windows system theme preference, used by `Auto` mode.
    auto_dark: bool,
    /// Throttle for the system-theme re-check in `Auto` mode.
    last_auto_check: std::time::Instant,
    /// WebView2 pages of the video viewer. Updated from `output_hook`; pages
    /// that are not shown are closed automatically, so memory is freed when
    /// the window closes.
    webviews: WebViews,
    /// The open video viewer window: `Some` while the «Видео»
    /// window is open. Drawn EVERY frame (invariant 8 – never `take()`).
    video_viewer: Option<VideoViewer>,
    /// Russian error text for the viewer page (load failed / crashed / no
    /// WebView2 runtime), taken from the PREVIOUS frame's response: while
    /// it is set the window shows the message + «Открыть оригинал» instead
    /// of the page. Cleared when a new video is opened.
    video_viewer_error: Option<String>,
    /// Viewer waiting for the size probe (see `PendingViewer`): the window
    /// is built in `ui()` once the probe thread has reported.
    pending_viewer: Option<PendingViewer>,
    /// One-slot mailbox for the probe thread (see [`ProbeSlot`]); taken
    /// in `ui()`.
    probe_slot: ProbeSlot,
    /// Client-area size of the app window, refreshed every frame – the cap
    /// for the viewer window (`viewer_window_size`).
    app_area: [f32; 2],
    /// Viewer open counter, part of the window id (see `VideoViewer::epoch`).
    viewer_epoch: u64,
}

/// The open video viewer: the file on disk, the loopback HTTP URL of the
/// player page `/` (the page embeds the file in a `<video>`/`<audio>`
/// element – `file://` media is blocked by Chromium CORS, see
/// `video_server`) and the original web link for «Открыть оригинал».
struct VideoViewer {
    path: PathBuf,
    url: Url,
    source_url: String,
    /// Window `default_size`: the video's real frame size plus the title-bar
    /// compensation, capped to the app area (see `viewer_window_size`).
    size: [f32; 2],
    /// Bumped on every open; part of the window id so `default_size` is
    /// applied again each time the window opens (egui remembers a window's
    /// size under its id for as long as the process lives).
    epoch: u64,
}

/// A viewer waiting for the video-size probe (user request 2026-12-27: the
/// window opens at the video's real size): everything the open handler needs
/// besides the size itself. The probe thread reports into `probe_slot`; the
/// window is built in `ui()` once the report arrives.
struct PendingViewer {
    path: PathBuf,
    port: u16,
    source_url: String,
}

/// Viewer window margin: 25 pixels from EVERY edge of the app window (user
/// request 2026-12-27), so the cap is 2x this per dimension.
const VIEWER_MARGIN: f32 = 25.0;
/// Approximate height of the egui window title bar (heading row + margins).
/// Adding it to the video height keeps the video area equal to the real
/// frame size; a few pixels of error here is invisible.
const VIEWER_TITLE_BAR: f32 = 32.0;
/// Old default window size, used for audio files (no video stream) and
/// when the probe fails.
const VIEWER_FALLBACK_SIZE: [f32; 2] = [960.0, 540.0];

/// Viewer window size for a video: real frame size + title-bar compensation,
/// capped to the app client area minus [`VIEWER_MARGIN`] on every edge (a
/// bigger window than the app itself makes no sense). Audio / probe failure
/// keeps [`VIEWER_FALLBACK_SIZE`], also capped. The video inside the page
/// scales to whatever window it gets (CSS max-width/max-height), so the cap
/// degrades gracefully for videos bigger than the app window.
fn viewer_window_size(dims: Option<(u32, u32)>, app_area: [f32; 2]) -> [f32; 2] {
    let cap = [
        (app_area[0] - 2.0 * VIEWER_MARGIN).max(320.0),
        (app_area[1] - 2.0 * VIEWER_MARGIN).max(240.0),
    ];
    match dims {
        Some((w, h)) => [
            (w as f32).min(cap[0]),
            (h as f32 + VIEWER_TITLE_BAR).min(cap[1]),
        ],
        None => [
            VIEWER_FALLBACK_SIZE[0].min(cap[0]),
            VIEWER_FALLBACK_SIZE[1].min(cap[1]),
        ],
    }
}

/// Russian error text for the video viewer page: `None` while the
/// page is starting or fine. Covers a failed load, a crashed page process
/// and a page that could not be created at all (e.g. no WebView2 runtime on
/// the machine). The technical detail rides along after the Russian phrase.
fn viewer_error_text(resp: &WebViewResponse) -> Option<String> {
    match &resp.status {
        PageStatus::LoadFailed { error, .. } => Some(format!("Не удалось открыть видео: {error}")),
        PageStatus::Crashed { error } => Some(format!(
            "Воспроизведение видео аварийно завершилось: {error}"
        )),
        _ => resp.error.as_ref().map(|e| {
            format!(
                "Не удалось запустить просмотр видео (возможно, на компьютере не \
                 установлен WebView2 Runtime): {e}"
            )
        }),
    }
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, state: Arc<AppState>) -> Self {
        let cfg = state.config.read().clone();
        let ctx = cc.egui_ctx.clone();
        install_ui_font(&ctx);
        // Zinc theme (2026-12-26). Auto mode reads the Windows app-theme
        // setting once here; `refresh_theme` re-checks it (throttled) later.
        let auto_dark = theme::windows_prefers_dark();
        let applied_dark = resolve_dark(cfg.active_theme_mode(), auto_dark);
        ctx.set_visuals(theme::zinc_visuals(applied_dark));
        // C4: Small 9 pt → 12 pt for the elderly target user. `Style`
        // persists in the context, so one application at startup covers all
        // frames and theme switches (see `theme::bump_small_text_style`).
        ctx.all_styles_mut(theme::bump_small_text_style);

        let state_for_versions = Arc::clone(&state);

        std::thread::spawn(move || {
            // Versions are reported silently (status bar); a toast only if
            // a required file is missing or did not respond to the version
            // check. "File not found" is an exact diagnosis – report at once;
            // "not responding" – wait for all attempts to be exhausted (PATH
            // / antivirus may be "warming up"), and report only once.
            let mut notified = [false, false, false]; // yt-dlp, ffmpeg, qjs
            // At most 10 attempts (5 s apart): a missing file is reported
            // at once, "unresponsive" only after all attempts are exhausted.
            for attempt in 0..10 {
                let cfg = state_for_versions.config.read().clone();
                let mut all_ok = true;
                for (i, (kind, path)) in [
                    (download::BinKind::YtDlp, cfg.yt_dlp_path.as_path()),
                    (download::BinKind::Ffmpeg, cfg.ffmpeg_path.as_path()),
                    (download::BinKind::Qjs, cfg.js_runtime_path.as_path()),
                ]
                .into_iter()
                .enumerate()
                {
                    let version_slot = match i {
                        0 => VersionSlot::YtDlp,
                        1 => VersionSlot::Ffmpeg,
                        _ => VersionSlot::Qjs,
                    };
                    match download::check_version(path, kind) {
                        download::VersionCheck::Ok(v) => {
                            tracing::info!("проверка версий: {kind} {v}");
                            state_for_versions.versions.set(version_slot, Some(v));
                        }
                        download::VersionCheck::Missing => {
                            all_ok = false;
                            tracing::warn!("проверка версий: {kind} не найден: {}", path.display());
                            state_for_versions
                                .versions
                                .set(version_slot, Some("–".to_string()));
                            if !notified[i] {
                                notified[i] = true;
                                state_for_versions.notify(
                                    format!(
                                        "{kind} не найден: {} – скачивание невозможно",
                                        path.display()
                                    ),
                                    false,
                                );
                            }
                        }
                        download::VersionCheck::Unresponsive => {
                            all_ok = false;
                            tracing::warn!(
                                "проверка версий: {kind} не отвечает на проверку версии \
                                 (попытка {}): {}",
                                attempt + 1,
                                path.display()
                            );
                            state_for_versions
                                .versions
                                .set(version_slot, Some("–".to_string()));
                            if attempt == 9 && !notified[i] {
                                notified[i] = true;
                                state_for_versions.notify(
                                    format!(
                                        "{kind} не отвечает на проверку версии: {}",
                                        path.display()
                                    ),
                                    false,
                                );
                            }
                        }
                    }
                }
                if all_ok {
                    break;
                }
                if attempt < 9 {
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        });

        Self {
            state,
            ctx,
            config_cached: Arc::new(cfg.clone()),
            dir_label: cfg.directory.to_string_lossy().into_owned(),
            quality_label_cached: quality_label(&cfg.quality),
            card_metrics: Vec::new(),
            props_file_cache: None,
            config_save_due: None,
            hist_cache_gen: u64::MAX,
            hist_cache: Vec::new(),
            exit_wait: None,
            url: String::new(),
            advanced_open: false,
            advanced_epoch: 0,
            advanced_tab: 0,
            ext_help_open: false,
            log_target: None,
            server_port_edit: cfg.server_port.to_string(),
            toasts: std::collections::VecDeque::new(),
            progress_display: std::collections::HashMap::new(),
            animating: false,
            confirm: None,
            error_details: None,
            properties: None,
            card_heights: std::collections::HashMap::new(),
            playlist_modal: None,
            spawn_checked: false,
            history_search: String::new(),
            history_filter: HistoryFilter::All,
            applied_dark,
            auto_dark,
            last_auto_check: std::time::Instant::now(),
            webviews: WebViews::new(&cc.egui_ctx, cc.embedded_views()),
            video_viewer: None,
            video_viewer_error: None,
            pending_viewer: None,
            probe_slot: Arc::new(std::sync::Mutex::new(None)),
            app_area: [1200.0, 820.0],
            viewer_epoch: 0,
        }
    }

    /// Open the viewer for `path`: serve it, ask the size probe (background
    /// thread – freezing the UI for the ~0.2 s of a process spawn is worse
    /// than a window that appears a moment after the click) and remember
    /// everything the window needs besides the size.
    fn request_viewer(&mut self, path: PathBuf, source_url: String) {
        let Some(port) = video_server::ensure_running() else {
            self.notify("Не удалось запустить видео-сервер", false);
            return;
        };
        video_server::set_file(Some(&path));
        self.pending_viewer = Some(PendingViewer {
            path: path.clone(),
            port,
            source_url,
        });
        self.video_viewer_error = None;
        let slot = Arc::clone(&self.probe_slot);
        std::thread::spawn(move || {
            let dims = video_server::probe_video_size(&path);
            if let Ok(mut guard) = slot.lock() {
                *guard = Some((path, dims));
            }
        });
    }

    /// Show a toast in the status panel (up to 3 slots, old ones are displaced).
    fn notify(&mut self, msg: impl Into<String>, ok: bool) {
        let msg = trunc(&msg.into(), 100);
        if self.toasts.len() >= 3 {
            self.toasts.pop_front();
        }
        self.toasts.push_back(Toast {
            msg,
            born: std::time::Instant::now(),
            ok,
            closing: None,
        });
    }

    /// Take backend events from the `AppState` notify queue and show them as
    /// toasts (the queue itself is the [`crate::state::NotifyQueue`] service).
    fn drain_backend_events(&mut self) {
        let events: Vec<(String, bool)> = self.state.notify_queue.drain();
        for (msg, ok) in events {
            self.notify(msg, ok);
        }
    }

    /// Pick up the playlists detected by download workers and apply the
    /// reaction setting («Расширенные настройки» → «Загрузки» →
    /// «Плейлисты»): «Предупреждать всегда» (or at/above the threshold) –
    /// open the «Плейлист» dialog; «Продолжать без предупреждения» below
    /// the threshold – start all entries silently. A request that needs
    /// the dialog while it is busy stays in the queue for the next frame.
    fn drain_playlist_requests(&mut self) {
        loop {
            let req = self.state.playlist_queue.pop_front();
            let Some(req) = req else { break };
            if req.entries.is_empty() {
                // Every entry was unavailable – nothing to offer. Error-like
                // notification: flash the taskbar like a download error.
                self.notify("Плейлист пуст – скачивание невозможно", false);
                crate::ui::flash_taskbar();
                continue;
            }
            // Reaction setting from the per-frame config cache (no clone –
            // the values are Copy, so nothing outlives this statement).
            let (warn_always, warn_threshold) = (
                self.config_cached.playlist_warn_always,
                self.config_cached.playlist_warn_threshold,
            );
            let silent = !warn_always && req.entries.len() < warn_threshold;
            if silent {
                let n = download::start_playlist(
                    &self.state,
                    &req.url,
                    req.title.as_deref(),
                    &req.entries,
                    req.cookies,
                );
                tracing::info!(
                    "плейлист молча ({} < {}): запущено {}",
                    req.entries.len(),
                    warn_threshold,
                    n
                );
                continue;
            }
            if self.playlist_modal.is_some() {
                // The dialog is busy – defer this request to the next
                // frame (it is picked up once the dialog closes).
                self.state.playlist_queue.push_front(req);
                break;
            }
            let selected = vec![true; req.entries.len()];
            tracing::info!("плейлист: диалог открыт (элементов: {})", req.entries.len());
            // The dialog needs the user's attention – flash the taskbar
            // (user request 2026-12-27: same orange flash as an error).
            crate::ui::flash_taskbar();
            self.playlist_modal = Some(PlaylistModal {
                request: req,
                selected,
            });
        }
    }

    /// Change the config and save it to disk immediately (form and config
    /// are always in sync – the "Save settings" button is no longer needed).
    ///
    /// This is the ONLY place the config changes, so it is also the only
    /// place `config_cached` (and the derived display strings) are
    /// refreshed – the per-frame reads never clone the config any more.
    fn update_config(&mut self, f: impl FnOnce(&mut Config)) {
        let mut cfg = self.state.config.read().clone();
        f(&mut cfg);
        match cfg.save() {
            Ok(()) => {
                *self.state.config.write() = cfg.clone();
                self.config_cached = Arc::new(cfg);
                self.refresh_config_cache();
            }
            Err(e) => self.notify(format!("Не удалось сохранить настройки: {e}"), false),
        }
    }

    /// Plan C2: slider variant of [`Self::update_config`] – the in-memory
    /// config (and with it the per-frame zoom) updates immediately, the
    /// disk write is deferred until [`CONFIG_SAVE_DEBOUNCE`] after the last
    /// change. A normal drag fires `.changed()` on EVERY value tick, and
    /// each immediate save (~2 ms with flush) used to stutter the UI thread.
    fn update_config_deferred(&mut self, f: impl FnOnce(&mut Config)) {
        let mut cfg = self.state.config.read().clone();
        f(&mut cfg);
        *self.state.config.write() = cfg.clone();
        self.config_cached = Arc::new(cfg);
        self.refresh_config_cache();
        self.config_save_due = Some(Instant::now() + CONFIG_SAVE_DEBOUNCE);
    }

    /// Plan C2: write the CURRENT in-memory config to disk and clear the
    /// pending deadline. A save error surfaces as a toast, exactly like in
    /// [`Self::update_config`].
    fn flush_config_save(&mut self) {
        self.config_save_due = None;
        let cfg = self.state.config.read().clone();
        if let Err(e) = cfg.save() {
            self.notify(format!("Не удалось сохранить настройки: {e}"), false);
        }
    }

    /// Recompute the display strings derived from the config (`dir_label`,
    /// `quality_label_cached`). Called wherever `config_cached` is
    /// refreshed: `App::new` (inline) and `update_config`.
    fn refresh_config_cache(&mut self) {
        self.dir_label = self.config_cached.directory.to_string_lossy().into_owned();
        self.quality_label_cached = quality_label(&self.config_cached.quality);
    }

    /// Apply the theme mode chosen in settings: switch visuals immediately
    /// and persist. For `Auto` the system value is captured right away so the
    /// switch is instant (the throttled re-check takes over afterwards).
    fn set_theme_mode(&mut self, mode: ThemeMode) {
        let auto_dark = if mode == ThemeMode::Auto {
            theme::windows_prefers_dark()
        } else {
            self.auto_dark
        };
        self.auto_dark = auto_dark;
        self.last_auto_check = std::time::Instant::now();
        let dark = resolve_dark(mode, auto_dark);
        self.applied_dark = dark;
        self.ctx.set_visuals(theme::zinc_visuals(dark));
        self.update_config(|c| {
            c.theme_mode = Some(mode);
            c.dark_theme = dark; // keep the legacy field in sync
        });
    }

    /// Re-apply the theme when the config or (in `Auto` mode) the Windows
    /// system theme changed. The registry is read at most every 2 s.
    fn refresh_theme(&mut self) {
        let mode = self.state.config.read().active_theme_mode();
        let mut auto_dark = self.auto_dark;
        if mode == ThemeMode::Auto && self.last_auto_check.elapsed() >= Duration::from_secs(2) {
            self.last_auto_check = std::time::Instant::now();
            auto_dark = theme::windows_prefers_dark();
            self.auto_dark = auto_dark;
        }
        let dark = resolve_dark(mode, auto_dark);
        if dark != self.applied_dark {
            self.applied_dark = dark;
            self.ctx.set_visuals(theme::zinc_visuals(dark));
        }
    }

    /// Start the extension server with the current config (read from the
    /// per-frame cache – `update_config` refreshes it before this runs).
    fn start_server(&mut self) {
        if !self.config_cached.server_enabled {
            return;
        }
        let port = self.config_cached.server_port;
        // B7: a fresh attempt – drop any stale bind error before the new
        // thread publishes its own outcome.
        self.state.extension_server.set_bind_error(None);
        let stop = download_server::start(self.state.clone(), port);
        self.state.extension_server.set_stop_flag(stop);
    }

    /// Stop the extension server (if it is running).
    fn stop_server(&mut self) {
        if let Some(stop) = self.state.extension_server.stop_flag() {
            stop.store(true, Ordering::SeqCst);
        }
        self.state.extension_server.set_stop_flag(None);
        // The UI-side clear is unconditional (user intent): the old thread's
        // deferred clear_addr_if then no-ops on an already-empty address.
        self.state.extension_server.set_addr(None);
        // B7: a manual stop makes any stale bind error irrelevant.
        self.state.extension_server.set_bind_error(None);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        // Plan C5: this method is now only the per-frame ORDER of
        // concerns – the frame logic lives in `frame`, the layout panels
        // in `panels` (the blocks moved verbatim, no behaviour change).
        self.begin_frame(ui);
        self.open_viewer_if_probed();

        // Backend events (downloads, extension, version check) → toasts.
        self.drain_backend_events();
        // Detected playlists → the «Плейлист» dialog (or a silent mass
        // start, per the reaction setting).
        self.drain_playlist_requests();

        self.handle_drops(ui);
        self.handle_exit(ui);

        // Per-frame config: an `Arc` clone of the cache (refreshed only by
        // `update_config`) – the config itself (PathBufs/Strings) is no
        // longer cloned every frame.
        let cfg = Arc::clone(&self.config_cached);

        self.header_panel(ui);
        self.status_panel(ui);
        self.form_panel(ui, &cfg);
        self.central_panel(ui, &cfg);
        self.viewer_window(ui);

        // «Свойства» (2026-12-30, user request): non-modal window opened by
        // a left click on a history card / table row. Drawn BEFORE the
        // modal windows so a modal (if any) stacks above it.
        self.properties_dialog(ui);

        // Modal windows – on top of everything else.
        if self.advanced_open {
            self.advanced_dialog(ui, &cfg);
        }
        // The extension help can be open on top of the settings – drawn
        // after them so its dimming and window stack above.
        self.extension_help_dialog(ui);
        self.error_dialog(ui);
        self.playlist_dialog(ui);
        self.confirm_dialog(ui);
        self.updater_dialog(ui);
    }

    /// Window-state persistence only (2026-12-30, user request): eframe's
    /// `persistence` feature saves position/size/maximized to
    /// `bin\window-state.ron` (path set in main.rs). The egui memory itself
    /// (widget states, window orders, …) is NOT persisted – the RON file
    /// stays small and a stale memory state can never leak between sessions.
    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn on_exit(&mut self) {
        // Plan C2: flush the deferred slider save – the final drag position
        // must reach the disk before the process exits (the config is
        // otherwise persisted only by the immediate `update_config`).
        if self.config_save_due.is_some() {
            self.flush_config_save();
        }
        // Safety net: on an unexpected window close, kill the yt-dlp/ffmpeg processes.
        download::kill_all(&self.state);
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        // WebView2 pages: place the embedded views the pass reserved rects
        // for (egui_webview contract – called every frame before painting).
        self.webviews.update(ctx, output);
    }
}

impl App {
    /// The single «start download from the main form» action, shared by the
    /// «Скачать» button and the Enter key in the URL field (user request
    /// 2026-12-27): one implementation, so both paths behave identically.
    /// The empty-URL guard mirrors the button's `add_enabled` state – Enter
    /// can arrive with an empty field, the disabled button simply cannot.
    fn download_from_form(&mut self) {
        let url = self.url.trim().to_string();
        if url.is_empty() {
            return;
        }
        self.url.clear();
        download::start(self.state.clone(), url, None);
        self.notify("Загрузка добавлена", true);
    }

    /// True while any modal dialog (dim overlay) covers the main form:
    /// settings, extension help, error, confirm, playlist or one of the
    /// updater windows. Used to suppress form shortcuts (Enter in the URL
    /// field) while a dialog is open. The updater variant is read through
    /// `UpdaterControl::with_state` (frame-perf pass: no per-frame
    /// `UpdaterState` clone); the guard never leaves the service method –
    /// parking_lot guards must not be held across UI code (HANDOFF
    /// invariant 2).
    fn any_dialog_open(&self) -> bool {
        self.advanced_open
            || self.ext_help_open
            || self.confirm.is_some()
            || self.error_details.is_some()
            || self.playlist_modal.is_some()
            || self.state.updater.with_state(|up| {
                !matches!(
                    up,
                    UpdaterState::Idle | UpdaterState::Checking | UpdaterState::Restarting
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Viewer window size (user request 2026-12-27): real video size plus
    /// title-bar compensation, capped to the app area minus 25 px per edge.
    #[test]
    fn viewer_window_size_matches_video_and_caps() {
        let app = [1200.0, 820.0];
        // Small video: window = video size + title bar.
        assert_eq!(viewer_window_size(Some((640, 360)), app), [640.0, 392.0]);
        // Bigger video: both dimensions capped to app area minus 50.
        assert_eq!(viewer_window_size(Some((3840, 2160)), app), [1150.0, 770.0]);
        // Mixed: width fits inside the cap, height is capped.
        assert_eq!(viewer_window_size(Some((1920, 1080)), app), [1150.0, 770.0]);
        // Audio / probe failure: the fallback, also capped.
        assert_eq!(viewer_window_size(None, app), [960.0, 540.0]);
        // Tiny app area: floors keep the window usable.
        assert_eq!(
            viewer_window_size(Some((640, 360)), [100.0, 100.0]),
            [320.0, 240.0]
        );
    }

    /// F5: theme-mode resolution – Light/Dark are fixed, Auto follows the
    /// last known Windows preference (both directions pinned).
    #[test]
    fn resolve_dark_maps_modes() {
        assert!(!resolve_dark(ThemeMode::Light, true));
        assert!(!resolve_dark(ThemeMode::Light, false));
        assert!(resolve_dark(ThemeMode::Dark, true));
        assert!(resolve_dark(ThemeMode::Dark, false));
        assert!(resolve_dark(ThemeMode::Auto, true));
        assert!(!resolve_dark(ThemeMode::Auto, false));
    }
}
