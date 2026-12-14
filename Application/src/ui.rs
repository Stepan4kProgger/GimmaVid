use eframe::{egui, Frame};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::Ordering,
        Arc,
    },
    time::Duration,
};
use uuid::Uuid;

use crate::{
    config::Config,
    download,
    server as download_server,
    state::{AppState, DownloadState, Status},
};

// Status colors (badges, summary). A custom egui theme will arrive in phase 4 —
// until then these constants read equally well on both the light and dark themes.
const C_SUCCESS: egui::Color32 = egui::Color32::from_rgb(34, 150, 83);
const C_DANGER: egui::Color32 = egui::Color32::from_rgb(214, 57, 49);
const C_WARNING: egui::Color32 = egui::Color32::from_rgb(191, 143, 0);
const C_INFO: egui::Color32 = egui::Color32::from_rgb(59, 118, 195);
const C_MUTED: egui::Color32 = egui::Color32::GRAY;

/// Quality values (as in the config) and human-readable labels for the list.
/// `parse_quality` in format.rs already understands these strings.
const QUALITIES: [(&str, &str); 7] = [
    ("144", "144p (очень низкое)"),
    ("240", "240p (низкое)"),
    ("360", "360p (обычное)"),
    ("480", "480p"),
    ("720", "720p (HD)"),
    ("1080", "1080p (Full HD)"),
    ("best", "Лучшее доступное"),
];

fn quality_label(value: &str) -> String {
    QUALITIES
        .iter()
        .find(|(v, _)| *v == value)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| value.to_string())
}

/// Status word without the ellipsis — for the caption under the progress bar ("45% — Скачивается").
fn status_word(s: Status) -> &'static str {
    s.label().trim_end_matches('…')
}

fn status_color(s: Status) -> egui::Color32 {
    match s {
        Status::Completed => C_SUCCESS,
        Status::Error => C_DANGER,
        Status::Paused => C_WARNING,
        Status::Cancelled => C_MUTED,
        _ => C_INFO,
    }
}

/// Dark theme with bright text. The default `Visuals::dark()` is dim for the
/// target user: regular text is brightened to #F9FAFB.
/// Explicitly colored labels (statuses) are not affected — `override_text_color`
/// applies only to text without its own color, and `RichText::color`
/// takes precedence over it. Bold text (`strong`) is brightened separately.
fn dark_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    let bright = egui::Color32::from_rgb(0xF9, 0xFA, 0xFB);
    v.override_text_color = Some(bright);
    // `strong_text_color()` is taken from `widgets.active.fg_stroke.color`.
    v.widgets.active.fg_stroke.color = bright;
    v
}

#[repr(C)]
struct WinRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

/// Work area (screen minus the taskbar) in physical pixels via Win32
/// `SystemParametersInfoW(SPI_GETWORKAREA)`. user32.dll exists on any
/// Windows, so no extra dependency is needed. This is the work area of the
/// primary monitor — the target scenario is a single 1920×1080 screen.
fn windows_work_area_px() -> Option<egui::Rect> {
    unsafe extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut WinRect,
            win_ini: u32,
        ) -> i32;
    }
    const SPI_GETWORKAREA: u32 = 0x0030;
    let mut rect = WinRect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: standard Win32 call; `pv_param` is a pointer to a local rect.
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect as *mut WinRect, 0) };
    if ok == 0 || rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    Some(egui::Rect::from_min_max(
        egui::pos2(rect.left as f32, rect.top as f32),
        egui::pos2(rect.right as f32, rect.bottom as f32),
    ))
}

/// One-time window spawn fit (first frame).
///
/// If the window does not fit into the work area — its bottom edge goes past
/// the screen (typical case: 1920×1080 with display scaling or an old
/// saved position) — we shrink the height and move the window so that it is
/// fully visible. If it fits — nothing is touched (we respect the position
/// and size the user chose themselves).
///
/// Returns `false` if the window data is not ready yet (on the first frame
/// winit may not have provided it): the caller retries on the next frame.
/// `true` — the check was performed (the window was fitted or fits).
fn fit_window_to_screen(ctx: &egui::Context) -> bool {
    // Not Windows or the work area could not be obtained — consider the
    // check done, do not fit anything again.
    let Some(work_px) = windows_work_area_px() else { return true };
    let viewport = ctx.input(|i| i.viewport().clone());
    let (Some(outer), Some(inner)) = (viewport.outer_rect, viewport.inner_rect) else {
        return false;
    };
    // The same rescaling factor that egui-winit applies to these rects
    // (egui-zoom × monitor scale_factor) — the coordinates match.
    let ppp = ctx.zoom_factor() * viewport.native_pixels_per_point.unwrap_or(1.0);
    if !(ppp > 0.0) {
        return true;
    }
    let work = work_px / ppp;
    const EPS: f32 = 1.0;
    let fits = outer.min.x >= work.min.x - EPS
        && outer.max.x <= work.max.x + EPS
        && outer.min.y >= work.min.y - EPS
        && outer.max.y <= work.max.y + EPS;
    if fits {
        return true;
    }
    tracing::info!("окно не помещается в рабочую область — подгоняем спавн");
    // The window frame (title bar + borders) — measured, not hardcoded.
    let decor = outer.size() - inner.size();
    let margin = 12.0;
    // Minimums match `min_inner_size` in main.rs.
    let new_inner = egui::vec2(
        inner
            .size()
            .x
            .min((work.width() - decor.x - 2.0 * margin).max(960.0)),
        inner
            .size()
            .y
            .min((work.height() - decor.y - margin).max(640.0)),
    );
    // Outer size after the change = inner + frame. Position so that the
    // window fits entirely into the work area: horizontally — centered,
    // vertically — at the top (centered if there is enough room).
    let new_outer = new_inner + decor;
    let x = work.min.x + ((work.width() - new_outer.x) * 0.5).max(0.0);
    let slack = (work.height() - new_outer.y).max(0.0);
    let y = work.min.y + margin.min(slack * 0.5);
    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(new_inner));
    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(x, y)));
    true
}

/// Russian pluralization: plural(1, "файл", "файла", "файлов") -> "файл".
fn plural<'a>(n: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let n10 = n % 10;
    let n100 = n % 100;
    if n10 == 1 && n100 != 11 {
        one
    } else if (2..=4).contains(&n10) && !(12..=14).contains(&n100) {
        few
    } else {
        many
    }
}

/// Light snapshot of a list row for the UI: without `resumable` (it holds a
/// big video JSON, cloning it every frame is expensive).
#[derive(Clone)]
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

/// Active and paused first, the rest below; within a group — by time.
fn status_rank(s: Status) -> u8 {
    if s.is_active() || s == Status::Paused {
        0
    } else {
        1
    }
}

/// Truncation of long strings (file names, error texts) with an ellipsis.
fn trunc(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

/// Human-readable size: 1258291200 → «1,2 ГБ» (decimal units,
/// comma as the separator — familiar to the Russian eye).
fn fmt_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КБ", "МБ", "ГБ", "ТБ"];
    if bytes < 1000 {
        return format!("{bytes} Б");
    }
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    let s = format!("{:.1}", v).replace('.', ",");
    let s = s.trim_end_matches(",0");
    format!("{s} {}", UNITS[u])
}

/// Seconds → "02:05" or "1:02:03" (for ETA).
fn fmt_duration(secs: u32) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// "Paste from clipboard" icon button (a clipboard with a clip and lines).
/// Drawn manually, without fonts or emoji — reliable in any environment.
fn paste_icon_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(34.0, 32.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        // Button backdrop with a hover highlight.
        ui.painter().rect_filled(rect, 4.0, visuals.bg_fill);
        let c = rect.center();
        let col = visuals.fg_stroke.color;
        // Clipboard body (outline).
        let body =
            egui::Rect::from_center_size(c + egui::vec2(0.0, 1.5), egui::vec2(15.0, 17.0));
        ui.painter().rect_stroke(
            body,
            2.0,
            egui::Stroke::new(1.6, col),
            egui::StrokeKind::Middle,
        );
        // Clip on top.
        let clip =
            egui::Rect::from_center_size(c + egui::vec2(0.0, -8.5), egui::vec2(7.0, 4.0));
        ui.painter().rect_filled(clip, 1.5, col);
        // Text lines inside the clipboard.
        for dy in [-2.0, 2.0, 6.0] {
            let line =
                egui::Rect::from_center_size(c + egui::vec2(0.0, dy), egui::vec2(9.0, 1.4));
            ui.painter().rect_filled(line, 0.7, col);
        }
    }
    response.on_hover_text("Вставить ссылку из буфера обмена")
}

/// An action deferred until confirmation in a modal window.
#[derive(Clone)]
enum Confirm {
    CancelDownload(Uuid),
    DeleteItem(Uuid, String),
    ClearHistory,
    Exit,
}

pub struct App {
    state: Arc<AppState>,
    ctx: egui::Context,
    url: String,
    /// Whether the "Advanced settings" window is open.
    advanced_open: bool,
    /// Log target: None — the application log, Some(id) — yt-dlp output
    /// for the active download.
    log_target: Option<Uuid>,
    /// Draft of the extension server port (edited as text).
    server_port_edit: String,
    /// Toast queue (up to 3): UI events and drained backend events.
    /// Each — (text, moment of appearance, success/error); auto-hide after 5 s.
    toasts: std::collections::VecDeque<(String, std::time::Instant, bool)>,
    confirm: Option<Confirm>,
    /// Technical error text for the "Details…" dialog.
    error_details: Option<String>,
    /// Window spawn fit has been performed (on the first frame where the
    /// window data is available; see fit_window_to_screen).
    spawn_checked: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, state: Arc<AppState>) -> Self {
        let cfg = state.config.read().clone();
        let ctx = cc.egui_ctx.clone();
        ctx.set_visuals(if cfg.dark_theme {
            dark_visuals()
        } else {
            egui::Visuals::light()
        });

        let state_for_versions = Arc::clone(&state);
        std::thread::spawn(move || {
            // Versions are reported silently (status bar); a toast only if
            // a required file is missing or did not respond to the version
            // check. "File not found" is an exact diagnosis — report at once;
            // "not responding" — wait for all attempts to be exhausted (PATH
            // / antivirus may be "warming up"), and report only once.
            let mut notified = [false, false, false]; // yt-dlp, ffmpeg, qjs
            // At most 10 attempts (5 s apart): a missing file is reported
            // at once, "unresponsive" only after all attempts are exhausted.
            for attempt in 0..10 {
                let cfg = state_for_versions.config.read().clone();
                let mut all_ok = true;
                for (i, (kind, path)) in [
                    ("yt-dlp", cfg.yt_dlp_path.as_path()),
                    ("ffmpeg", cfg.ffmpeg_path.as_path()),
                    ("qjs", cfg.js_runtime_path.as_path()),
                ]
                .into_iter()
                .enumerate()
                {
                    let version_slot = match i {
                        0 => &state_for_versions.yt_dlp_version,
                        1 => &state_for_versions.ffmpeg_version,
                        _ => &state_for_versions.js_runtime_version,
                    };
                    match download::check_version(path, kind) {
                        download::VersionCheck::Ok(v) => {
                            tracing::info!("проверка версий: {kind} {v}");
                            *version_slot.lock() = Some(v);
                        }
                        download::VersionCheck::Missing => {
                            all_ok = false;
                            tracing::warn!("проверка версий: {kind} не найден: {}", path.display());
                            *version_slot.lock() = Some("—".to_string());
                            if !notified[i] {
                                notified[i] = true;
                                state_for_versions.notify(
                                    format!("{kind} не найден: {} — скачивание невозможно", path.display()),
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
                            *version_slot.lock() = Some("—".to_string());
                            if attempt == 9 && !notified[i] {
                                notified[i] = true;
                                state_for_versions.notify(
                                    format!("{kind} не отвечает на проверку версии: {}", path.display()),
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
            url: String::new(),
            advanced_open: false,
            log_target: None,
            server_port_edit: cfg.server_port.to_string(),
            toasts: std::collections::VecDeque::new(),
            confirm: None,
            error_details: None,
            spawn_checked: false,
        }
    }

    /// Show a toast in the status panel (up to 3 slots, old ones are displaced).
    fn notify(&mut self, msg: impl Into<String>, ok: bool) {
        let msg = trunc(&msg.into(), 100);
        if self.toasts.len() >= 3 {
            self.toasts.pop_front();
        }
        self.toasts.push_back((msg, std::time::Instant::now(), ok));
    }

    /// Take backend events from the `AppState` queue and show them as toasts.
    fn drain_backend_events(&mut self) {
        let events: Vec<(String, bool)> = {
            let mut q = self.state.notify_queue.lock();
            q.drain(..).collect()
        };
        for (msg, ok) in events {
            self.notify(msg, ok);
        }
    }

    /// Change the config and save it to disk immediately (form and config
    /// are always in sync — the "Save settings" button is no longer needed).
    fn update_config(&mut self, f: impl FnOnce(&mut Config)) {
        let mut cfg = self.state.config.read().clone();
        f(&mut cfg);
        match cfg.save() {
            Ok(()) => *self.state.config.write() = cfg,
            Err(e) => self.notify(format!("Не удалось сохранить настройки: {e}"), false),
        }
    }

    fn set_theme(&mut self, dark: bool) {
        self.ctx.set_visuals(if dark {
            dark_visuals()
        } else {
            egui::Visuals::light()
        });
        let mut cfg = self.state.config.read().clone();
        cfg.dark_theme = dark;
        match cfg.save() {
            Ok(()) => *self.state.config.write() = cfg,
            Err(e) => self.notify(format!("Не удалось сохранить тему: {e}"), false),
        }
    }

    /// Start the extension server with the current config.
    fn start_server(&mut self) {
        let cfg = self.state.config.read().clone();
        if !cfg.server_enabled {
            return;
        }
        let stop = download_server::start(self.state.clone(), cfg.server_port);
        *self.state.extension_server_stop.lock() = stop;
    }

    /// Stop the extension server (if it is running).
    fn stop_server(&mut self) {
        if let Some(stop) = self.state.extension_server_stop.lock().clone() {
            stop.store(true, Ordering::SeqCst);
        }
        *self.state.extension_server_stop.lock() = None;
        *self.state.extension_server.lock() = None;
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        ui.ctx().request_repaint_after(Duration::from_millis(500));

        // First frame: fit the window spawn if it does not fit on the screen
        // (the bottom edge goes past the desktop — see fit_window_to_screen).
        // If the window data is not ready yet — retry on the next frame.
        if !self.spawn_checked {
            self.spawn_checked = fit_window_to_screen(ui.ctx());
        }

        // Backend events (downloads, extension, version check) → toasts.
        self.drain_backend_events();

        // Window close interception: if there are active downloads — ask
        // for confirmation; while the dialog is open, the window cannot close.
        if ui.ctx().input(|i| i.viewport().close_requested()) {
            if self.confirm.is_some() {
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            } else {
                let any_active = {
                    let dl = self.state.downloads.lock();
                    dl.values().any(|h| {
                        let s = h.state.lock().status;
                        s.is_active() || s == Status::Paused
                    })
                };
                if any_active {
                    self.confirm = Some(Confirm::Exit);
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::CancelClose);
                } else {
                    self.ctx
                        .send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        let cfg = self.state.config.read().clone();

        // Top panel: the title and the single extra button.
        egui::Panel::top("header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(egui::RichText::new("GimmaVid").size(24.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button("Расширенные настройки")
                        .on_hover_text("Тема, видео, браузерное расширение, журнал, история")
                        .clicked()
                    {
                        self.advanced_open = true;
                    }
                });
            });
        });

        // Bottom panel: notifications (up to 3 slots) and short diagnostics.
        egui::Panel::bottom("status").show(ui, |ui| {
            // Auto-hide: remove toasts older than 5 seconds.
            self.toasts
                .retain(|(_, t, _)| t.elapsed() <= Duration::from_secs(5));
            let mut closed: Option<usize> = None;
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    if self.toasts.is_empty() {
                        ui.label(egui::RichText::new("Готово").size(16.0));
                    }
                    for (i, (msg, _, ok)) in self.toasts.iter().enumerate() {
                        let color = if *ok { C_SUCCESS } else { C_DANGER };
                        ui.horizontal(|ui| {
                            ui.colored_label(color, egui::RichText::new(msg).size(16.0));
                            if ui
                                .small_button("×")
                                .on_hover_text("Скрыть уведомление")
                                .clicked()
                            {
                                closed = Some(i);
                            }
                        });
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let yt = self.state.yt_dlp_version.lock().clone();
                    let ff = self.state.ffmpeg_version.lock().clone();
                    let nd = self.state.js_runtime_version.lock().clone();
                    // None — the check has not finished yet; Some("—") — the
                    // binary is missing/unresponsive. The red label names the
                    // failed binaries, so the user sees WHICH one is broken.
                    let checked = [("yt-dlp", yt), ("ffmpeg", ff), ("qjs", nd)];
                    if checked.iter().any(|(_, v)| v.is_none()) {
                        ui.weak(egui::RichText::new("Версии: загружаются…").size(14.0));
                    } else {
                        let bad: Vec<&str> = checked
                            .iter()
                            .filter(|(_, v)| v.as_deref() == Some("—"))
                            .map(|(name, _)| *name)
                            .collect();
                        if bad.is_empty() {
                            ui.weak(format!(
                                "yt-dlp {} · ffmpeg {} · qjs {}",
                                checked[0].1.as_deref().unwrap(),
                                checked[1].1.as_deref().unwrap(),
                                checked[2].1.as_deref().unwrap()
                            ));
                        } else {
                            ui.colored_label(
                                C_DANGER,
                                egui::RichText::new(format!("Версии недоступны: {}", bad.join(", ")))
                                    .size(14.0),
                            );
                        }
                    }
                    ui.separator();
                    match self.state.extension_server.lock().clone() {
                        Some(addr) => ui.colored_label(
                            C_SUCCESS,
                            egui::RichText::new(format!("Расширения: {addr}")).size(14.0),
                        ),
                        None => ui.weak("Расширения: сервер выключен"),
                    }
                });
            });
            // Manual toast close (the "×" button).
            if let Some(i) = closed {
                if i < self.toasts.len() {
                    self.toasts.remove(i);
                }
            }
        });

        // Left panel — the simple download form.
        egui::Panel::left("form")
            .resizable(true)
            .default_size(420.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.group(|ui| {
                        ui.label(egui::RichText::new("Ссылка на видео *").size(16.0));
                        ui.horizontal(|ui| {
                            ui.add_sized(
                                [ui.available_width() - 42.0, 32.0],
                                egui::TextEdit::singleline(&mut self.url)
                                    .font(egui::TextStyle::Body),
                            );
                            // Paste only on an explicit user action —
                            // the app never reads the clipboard on its own.
                            if paste_icon_button(ui).clicked() {
                                match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                                    Ok(s) if !s.trim().is_empty() => self.url = s,
                                    Ok(_) => self.notify("Буфер обмена пуст", false),
                                    Err(_) => self.notify("Не удалось обратиться к буферу обмена", false),
                                }
                            }
                        });
                        ui.small("YouTube, Vimeo, Twitter и др.");
                    });

                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Куда сохранять:").size(16.0));
                    let path = cfg.directory.to_string_lossy().into_owned();
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new(trunc(&path, 42)).weak().size(14.0))
                            .on_hover_text(egui::RichText::new(path));
                        if ui
                            .button("Изменить…")
                            .on_hover_text("Выбрать папку для загрузок")
                            .clicked()
                        {
                            if let Some(p) =
                                rfd::FileDialog::new().set_directory(&cfg.directory).pick_folder()
                            {
                                self.update_config(|c| c.directory = p);
                            }
                        }
                    });

                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("Качество").size(16.0));
                    let mut q = cfg.quality.clone();
                    egui::ComboBox::from_id_salt("quality")
                        .selected_text(quality_label(&q))
                        .show_ui(ui, |ui| {
                            for (value, label) in QUALITIES {
                                ui.selectable_value(&mut q, value.to_string(), label);
                            }
                        });
                    if q != cfg.quality {
                        self.update_config(|c| c.quality = q.clone());
                    }

                    ui.add_space(10.0);
                    let can = !self.url.trim().is_empty();
                    let resp = ui.add_enabled(
                        can,
                        egui::Button::new(egui::RichText::new("Скачать").size(20.0))
                            .min_size(egui::vec2(180.0, 46.0)),
                    );
                    if resp.clicked() {
                        let url = self.url.trim().to_string();
                        self.url.clear();
                        download::start(self.state.clone(), url, None);
                        self.notify("Загрузка добавлена", true);
                    }
                    if !can {
                        ui.weak(egui::RichText::new("Сначала вставьте ссылку на видео").size(13.0));
                    }

                    // Unobtrusive hint: collapsed, small dim text.
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new(egui::RichText::new("Как использовать").size(14.0).weak())
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.group(|ui| {
                                for line in [
                                    "1. Скопируйте ссылку на видео в браузере.",
                                    "2. Нажмите иконку вставки справа от поля.",
                                    "3. Выберите качество и нажмите «Скачать».",
                                    "4. Файл сохранится в папке «Куда сохранять».",
                                ] {
                                    ui.weak(egui::RichText::new(line).size(13.0));
                                }
                            });
                        });
                });
            });

        // Central panel — download history with a summary.
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading(egui::RichText::new("Загрузки").size(22.0));

            let mut rows: Vec<ItemView> = Vec::new();
            {
                let dl = self.state.downloads.lock();
                for h in dl.values() {
                    let s = h.state.lock();
                    rows.push(ItemView::from(&*s));
                }
            }
            {
                let hist = self.state.history.lock();
                let dl = self.state.downloads.lock();
                for i in hist.items.iter().rev() {
                    if !dl.contains_key(&i.id) {
                        rows.push(ItemView::from(i));
                    }
                }
            }
            rows.sort_by(|a, b| {
                status_rank(a.status)
                    .cmp(&status_rank(b.status))
                    .then_with(|| b.started_at.cmp(&a.started_at))
            });

            // Summary in plain words — the first thing the user sees.
            let (text, color) = summary(&rows);
            if !text.is_empty() {
                ui.colored_label(color, egui::RichText::new(text).size(16.0).strong());
            }
            ui.separator();

            if rows.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.0);
                    ui.label(egui::RichText::new("Пока нет загрузок").size(18.0));
                    ui.small("Скачайте первое видео через форму слева");
                });
            }

            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    for item in &rows {
                        self.item_ui(ui, item);
                    }
                });
        });

        // Modal windows — on top of everything else.
        if self.advanced_open {
            self.advanced_dialog(ui, &cfg);
        }
        self.error_dialog(ui);
        self.confirm_dialog(ui);
    }

    fn on_exit(&mut self) {
        // Safety net: on an unexpected window close, kill the yt-dlp/ffmpeg processes.
        download::kill_all(&self.state);
    }
}

/// Summary above the list: what is happening now, in plain words.
fn summary(rows: &[ItemView]) -> (String, egui::Color32) {
    let active: Vec<&ItemView> = rows
        .iter()
        .filter(|r| r.status.is_active() || r.status == Status::Paused)
        .collect();
    let errors = rows.iter().filter(|r| r.status == Status::Error).count();

    if !active.is_empty() {
        if active.len() == 1 {
            let a = active[0];
            let word = if a.status == Status::Paused {
                "Приостановлено"
            } else {
                "Сейчас скачивается"
            };
            (format!("{word}: 1 файл ({}%)", a.progress), C_INFO)
        } else {
            (
                format!(
                    "Сейчас скачивается: {} {}",
                    active.len(),
                    plural(active.len(), "файл", "файла", "файлов")
                ),
                C_INFO,
            )
        }
    } else if errors > 0 {
        (
            format!(
                "{} {} — требуется внимание",
                errors,
                plural(errors, "ошибка", "ошибки", "ошибок")
            ),
            C_DANGER,
        )
    } else if rows.is_empty() {
        (String::new(), C_MUTED)
    } else {
        ("Все загрузки завершены".to_string(), C_SUCCESS)
    }
}

impl App {
    /// Dim the whole window + capture clicks (the background does not respond).
    /// Returns the response of the dimming layer: a click on it (that is,
    /// outside the modal window, on top of the dimming) can be used to close.
    ///
    /// IMPORTANT about layers: the dimming is drawn on the `Middle` layer, and
    /// the modal window — on `Foreground`, and this is deliberate. egui sorts
    /// layers primarily by `Order`, and only within one `Order` — by the
    /// "move to top" flag and the internal order. If both the dimming and the
    /// window were on `Foreground`, then after closing the window by clicking
    /// the dimming the internal layer order would get corrupted, and on the
    /// next open the dimming could end up ON TOP of the window: the window
    /// would look dimmed and "unclickable" (all its widgets would count as
    /// hidden). The `Middle` < `Foreground` difference guarantees the window
    /// stays above the dimming regardless of the layer order, while the
    /// dimming still covers the main screen (the panels) and catches all
    /// clicks outside the window.
    ///
    /// `salt` — a unique string in the layer id: each dialog has its own
    /// dimming, so that with several dialogs open at once (e.g. an error on
    /// top of the settings) there are no two layers with the same id in one
    /// frame.
    fn draw_dim_overlay(&self, ui: &egui::Ui, salt: &'static str) -> egui::Response {
        let vr = ui.ctx().viewport_rect();
        egui::Area::new(egui::Id::unique(("modal_overlay", salt)))
            .order(egui::Order::Middle)
            .fixed_pos(vr.min)
            .interactable(true)
            .show(ui.ctx(), |ui| {
                ui.set_width(vr.width());
                ui.set_height(vr.height());
                ui.painter()
                    .rect_filled(vr, 0.0, egui::Color32::from_black_alpha(150));
            })
            .response
    }

    /// "Advanced settings" — everything the target user does not need on
    /// the main screen: theme, codec, extension, cookies, log, history.
    fn advanced_dialog(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        // A click on the dimmed area (that is, outside the settings window) closes it.
        let mut close = self.draw_dim_overlay(ui, "advanced").clicked();

        egui::Window::new("Расширенные настройки")
            .id(egui::Id::unique("advanced_window"))
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(true)
            .movable(true)
            .order(egui::Order::Foreground)
            .default_width(620.0)
            .default_height(680.0)
            .show(ui.ctx(), |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    // --- Theme ---
                    ui.strong(egui::RichText::new("Тема").size(16.0));
                    ui.horizontal(|ui| {
                        if ui.radio(!cfg.dark_theme, "Светлая").clicked() {
                            self.set_theme(false);
                        }
                        if ui.radio(cfg.dark_theme, "Тёмная").clicked() {
                            self.set_theme(true);
                        }
                    });

                    ui.separator();

                    // --- Video ---
                    ui.strong(egui::RichText::new("Видео").size(16.0));
                    let mut compat = cfg.compatibility_mode;
                    if ui
                        .checkbox(
                            &mut compat,
                            "Совместимость со старыми устройствами (H.264, AAC, MP4)",
                        )
                        .on_hover_text("Отметьте, если видео не воспроизводится на старых телефонах или ТВ")
                        .changed()
                    {
                        self.update_config(|c| c.compatibility_mode = compat);
                    }
                    ui.weak("Применяется к новым загрузкам");

                    ui.separator();

                    // --- Browser extension ---
                    ui.strong(egui::RichText::new("Браузерное расширение").size(16.0));
                    let mut enabled = cfg.server_enabled;
                    if ui
                        .checkbox(&mut enabled, "Принимать загрузки из браузерного расширения")
                        .changed()
                    {
                        self.update_config(|c| c.server_enabled = enabled);
                        if enabled {
                            self.start_server();
                        } else {
                            self.stop_server();
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("Порт:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.server_port_edit)
                                .desired_width(70.0),
                        );
                        if ui
                            .button("Применить")
                            .on_hover_text("Перезапустить сервер с новым портом")
                            .clicked()
                        {
                            match self.server_port_edit.trim().parse::<u16>() {
                                Ok(p) => {
                                    let cur = self.state.config.read().clone();
                                    if p != cur.server_port {
                                        let was_enabled = cur.server_enabled;
                                        self.stop_server();
                                        self.update_config(|c| c.server_port = p);
                                        if was_enabled {
                                            self.start_server();
                                        }
                                        self.notify("Порт обновлён", true);
                                    }
                                }
                                Err(_) => self.notify("Неверный номер порта", false),
                            }
                        }
                    });
                    match self.state.extension_server.lock().clone() {
                        Some(addr) => ui.colored_label(
                            C_SUCCESS,
                            egui::RichText::new(format!("Сервер работает: {addr}")).size(14.0),
                        ),
                        None => ui.weak("Сервер выключен"),
                    };

                    ui.separator();

                    // --- Cookies (indicator only, no raw values) ---
                    ui.strong(egui::RichText::new("Куки").size(16.0));
                    match self.state.extension_cookies.lock().clone() {
                        Some(t) => ui.label(format!(
                            "Куки получены от расширения: да ({})",
                            t.format("%d.%m.%Y %H:%M")
                        )),
                        None => ui.label("Куки получены от расширения: нет"),
                    };
                    ui.weak("Нужны для некоторых приватных видео");

                    ui.separator();

                    // --- Log ---
                    ui.strong(egui::RichText::new("Журнал").size(16.0));
                    let actives: Vec<(Uuid, String)> = {
                        let dl = self.state.downloads.lock();
                        dl.values()
                            .map(|h| {
                                let s = h.state.lock();
                                let name =
                                    s.filename.clone().unwrap_or_else(|| trunc(&s.url, 40));
                                (h.id, name)
                            })
                            .collect()
                    };
                    // If the selected download has finished — fall back
                    // to the application log.
                    if self.log_target.is_some_and(|id| !actives.iter().any(|(i, _)| *i == id)) {
                        self.log_target = None;
                    }
                    let mut target = self.log_target;
                    let selected_text = match target {
                        None => "Журнал приложения".to_string(),
                        Some(id) => actives
                            .iter()
                            .find(|(i, _)| *i == id)
                            .map(|(_, n)| trunc(n, 40))
                            .unwrap_or_else(|| "Журнал приложения".to_string()),
                    };
                    egui::ComboBox::from_id_salt("log_target")
                        .selected_text(selected_text)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(target.is_none(), "Журнал приложения")
                                .clicked()
                            {
                                target = None;
                            }
                            for (id, name) in &actives {
                                if ui
                                    .selectable_label(target == Some(*id), trunc(name, 50))
                                    .clicked()
                                {
                                    target = Some(*id);
                                }
                            }
                        });
                    self.log_target = target;

                    let lines: Vec<String> = match self.log_target {
                        None => crate::logging::tail(),
                        Some(id) => self
                            .state
                            .downloads
                            .lock()
                            .get(&id)
                            .map(|h| h.state.lock().log_tail.iter().cloned().collect())
                            .unwrap_or_default(),
                    };
                    ui.scope(|ui| {
                        ui.set_max_height(200.0);
                        egui::ScrollArea::vertical()
                            .id_salt("log_area")
                            .show(ui, |ui| {
                                // Newest lines on top — the most interesting right away.
                                for line in lines.iter().rev() {
                                    ui.weak(egui::RichText::new(line).monospace().size(12.0));
                                }
                                if lines.is_empty() {
                                    ui.weak("Пусто");
                                }
                            });
                    });
                    if ui
                        .button("Скопировать")
                        .on_hover_text("Скопировать журнал в буфер обмена (для поддержки)")
                        .clicked()
                    {
                        let text = lines.join("\n");
                        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                            Ok(()) => self.notify("Журнал скопирован", true),
                            Err(_) => self.notify("Не удалось скопировать журнал", false),
                        }
                    }

                    ui.separator();

                    // --- History ---
                    ui.strong(egui::RichText::new("История").size(16.0));
                    if ui
                        .button("Очистить историю…")
                        .on_hover_text("Удалить все записи из истории; файлы на диске останутся")
                        .clicked()
                    {
                        self.confirm = Some(Confirm::ClearHistory);
                    }
                    ui.weak("Удалятся только записи истории, файлы на диске останутся");
                });

                ui.separator();
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Закрыть").clicked() {
                            close = true;
                        }
                    });
                });
            });
        if close {
            self.advanced_open = false;
        }
    }

    /// The "Details…" dialog for a download error: simple text + technical.
    fn error_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(text) = self.error_details.clone() else {
            return;
        };
        let _ = self.draw_dim_overlay(ui, "error");
        let mut close = false;
        let mut copy = false;

        egui::Window::new("Подробности ошибки")
            .id(egui::Id::unique("error_window"))
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(true)
            .movable(false)
            .order(egui::Order::Foreground)
            .default_width(560.0)
            .show(ui.ctx(), |ui| {
                ui.label(egui::RichText::new("Технические детали ошибки:").size(16.0));
                ui.scope(|ui| {
                    ui.set_max_height(320.0);
                    egui::ScrollArea::vertical()
                        .id_salt("error_text")
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(text.clone()).monospace().size(13.0),
                                )
                                .wrap(),
                            );
                        });
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Закрыть").clicked() {
                            close = true;
                        }
                        if ui
                            .button("Скопировать")
                            .on_hover_text("Скопировать текст ошибки в буфер обмена")
                            .clicked()
                        {
                            copy = true;
                        }
                    });
                });
            });
        if copy {
            match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
                Ok(()) => self.notify("Текст скопирован", true),
                Err(_) => self.notify("Не удалось скопировать", false),
            }
        }
        if close {
            self.error_details = None;
        }
    }

    /// Dimming + a small window with a question and two buttons.
    fn confirm_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(c) = self.confirm.clone() else {
            return;
        };
        let _ = self.draw_dim_overlay(ui, "confirm");

        let (title, text, confirm_label, danger) = match &c {
            Confirm::CancelDownload(_) => (
                "Отмена загрузки".to_string(),
                "Прекратить текущую загрузку?".to_string(),
                "Прервать".to_string(),
                true,
            ),
            Confirm::DeleteItem(_, msg) => (
                "Удаление".to_string(),
                msg.clone(),
                "Удалить".to_string(),
                true,
            ),
            Confirm::ClearHistory => (
                "Очистка истории".to_string(),
                "Удалить все записи из истории?".to_string(),
                "Очистить".to_string(),
                true,
            ),
            Confirm::Exit => (
                "Выход".to_string(),
                "Есть активные загрузки. Остановить их и выйти?".to_string(),
                "Выйти".to_string(),
                false,
            ),
        };

        let mut chosen: Option<Confirm> = None;
        egui::Window::new(title.as_str())
            .id(egui::Id::unique("modal_window"))
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .order(egui::Order::Foreground)
            .min_width(360.0)
            .show(ui.ctx(), |ui| {
                ui.label(egui::RichText::new(text).size(16.0));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = if danger {
                            egui::Button::new(egui::RichText::new(confirm_label)
                                .color(egui::Color32::from_rgb(255, 130, 130)))
                        } else {
                            egui::Button::new(egui::RichText::new(confirm_label))
                        };
                        if ui.add(btn).clicked() {
                            chosen = Some(c.clone());
                        }
                        if ui.button("Отмена").clicked() {
                            self.confirm = None;
                        }
                    });
                });
            });
        if let Some(chosen) = chosen {
            self.confirm = None;
            self.apply_confirm(chosen);
        }
    }

    fn apply_confirm(&mut self, c: Confirm) {
        match c {
            Confirm::CancelDownload(id) => {
                download::cancel(&self.state, id);
                self.notify("Загрузка прервана", true);
            }
            Confirm::DeleteItem(id, _) => {
                download::delete(&self.state, id);
                self.notify("Удалено", true);
            }
            Confirm::ClearHistory => {
                let res = {
                    let mut h = self.state.history.lock();
                    h.clear();
                    h.save()
                };
                match res {
                    Ok(()) => self.notify("История очищена", true),
                    Err(e) => self.notify(format!("Не удалось сохранить: {e}"), false),
                }
            }
            Confirm::Exit => {
                download::kill_all(&self.state);
                // Give the workers time to finish and save the history.
                std::thread::sleep(Duration::from_millis(2000));
                self.ctx
                    .send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn item_ui(&mut self, ui: &mut egui::Ui, d: &ItemView) {
        egui::Frame::group(ui.style()).show(ui, |ui| {
            // Header: name + colored status.
            ui.horizontal(|ui| {
                let name = d.filename.clone().unwrap_or_else(|| d.url.clone());
                ui.label(egui::RichText::new(trunc(&name, 70)).strong().size(16.0))
                    .on_hover_text(egui::RichText::new(name));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.colored_label(
                        status_color(d.status),
                        egui::RichText::new(d.status.label()).strong().size(14.0),
                    );
                });
            });
            ui.add_space(4.0);

            match d.status {
                s if s.is_active() || s == Status::Paused => {
                    let pct = if s.is_active()
                        && matches!(s, Status::Analyzing | Status::Merging | Status::Finalizing)
                    {
                        None
                    } else {
                        Some(d.progress as f32 / 100.0)
                    };
                    ui.add(
                        egui::ProgressBar::new(pct.unwrap_or(0.0))
                            .animate(pct.is_none())
                            .desired_height(18.0),
                    );
                    // Caption under the progress bar in human language.
                    let caption = match pct {
                        Some(p) if s == Status::Paused => {
                            format!("Приостановлено: {}%, можно возобновить", (p * 100.0) as u8)
                        }
                        Some(p) => {
                            format!("{}% — {}", (p * 100.0) as u8, status_word(s))
                        }
                        None => s.label().to_string(),
                    };
                    ui.weak(egui::RichText::new(caption).size(14.0));
                    // Speed / ETA / size — one compact dim line,
                    // only while the download is active (on pause the data is stale).
                    if s.is_active() {
                        let mut parts: Vec<String> = Vec::new();
                        if let Some(bps) = d.speed_bps {
                            parts.push(format!("{}/с", fmt_size(bps as u64)));
                        }
                        if let Some(eta) = d.eta_secs {
                            parts.push(format!("осталось {}", fmt_duration(eta)));
                        }
                        if let Some(total) = d.total_bytes {
                            parts.push(format!("всего {}", fmt_size(total)));
                        }
                        if !parts.is_empty() {
                            ui.weak(egui::RichText::new(parts.join(" · ")).size(13.0));
                        }
                    }
                    ui.horizontal(|ui| {
                        let id = d.id;
                        if s != Status::Paused {
                            if ui
                                .button("Пауза")
                                .on_hover_text("Поставить загрузку на паузу (можно продолжить позже)")
                                .clicked()
                            {
                                download::pause(&self.state, id);
                            }
                            if ui
                                .button("Отмена")
                                .on_hover_text("Прекратить загрузку")
                                .clicked()
                            {
                                self.confirm = Some(Confirm::CancelDownload(id));
                            }
                        } else {
                            if ui
                                .button("Продолжить")
                                .on_hover_text("Возобновить загрузку с этого места")
                                .clicked()
                            {
                                download::resume(self.state.clone(), id);
                            }
                            if ui
                                .button("Отмена")
                                .on_hover_text("Прекратить загрузку")
                                .clicked()
                            {
                                self.confirm = Some(Confirm::CancelDownload(id));
                            }
                        }
                    });
                }
                Status::Completed => {
                    ui.horizontal(|ui| {
                        if ui
                            .button("Открыть папку")
                            .on_hover_text("Открыть в проводнике папку с файлом")
                            .clicked()
                        {
                            open_folder(self.state.clone(), &d.directory);
                        }
                        if ui
                            .button("Удалить")
                            .on_hover_text("Удалить файл с диска и из истории")
                            .clicked()
                        {
                            let name = d.filename.clone().unwrap_or_default();
                            self.confirm = Some(Confirm::DeleteItem(
                                d.id,
                                format!(
                                    "Файл «{}» будет удалён с диска и из истории.",
                                    trunc(&name, 50)
                                ),
                            ));
                        }
                    });
                }
                Status::Error => {
                    // A simple phrase; the technical text is in the "Details…" dialog.
                    ui.colored_label(
                        C_DANGER,
                        egui::RichText::new("Не удалось скачать — проверьте ссылку").size(16.0),
                    );
                    ui.horizontal(|ui| {
                        if ui
                            .button("Подробности…")
                            .on_hover_text("Показать технический текст ошибки")
                            .clicked()
                        {
                            self.error_details = Some(
                                d.error.clone().unwrap_or_else(|| "Текст ошибки недоступн".into()),
                            );
                        }
                        if ui
                            .button("Повтор")
                            .on_hover_text("Повторить загрузку с теми же настройками")
                            .clicked()
                        {
                            download::retry(self.state.clone(), d.id);
                        }
                        if ui
                            .button("Удалить")
                            .on_hover_text("Убрать запись из истории")
                            .clicked()
                        {
                            self.confirm = Some(Confirm::DeleteItem(
                                d.id,
                                "Запись будет удалена из истории.".to_string(),
                            ));
                        }
                    });
                }
                Status::Cancelled => {
                    ui.horizontal(|ui| {
                        if ui
                            .button("Удалить")
                            .on_hover_text("Убрать запись из истории")
                            .clicked()
                        {
                            self.confirm = Some(Confirm::DeleteItem(
                                d.id,
                                "Запись будет удалена из истории.".to_string(),
                            ));
                        }
                    });
                }
                _ => {}
            }

            // Path and dates — small dim text, the full path in the tooltip.
            let mut meta = format!(
                "{} · начато {}",
                d.directory.display(),
                d.started_at.format("%d.%m.%Y %H:%M")
            );
            if let Some(e) = d.ended_at {
                meta.push_str(&format!(" · завершено {}", e.format("%d.%m.%Y %H:%M")));
            }
            ui.add_space(2.0);
            ui.label(egui::RichText::new(trunc(&meta, 90)).weak().size(13.0))
                .on_hover_text(egui::RichText::new(meta));
        });
    }
}

/// Open a folder in Explorer.
///
/// Primary path: `ShellExecuteW("explore", folder)`. The request is handled
/// by the ALREADY RUNNING Explorer shell, so no new explorer.exe process is
/// created. This matters because on the test machines a fresh explorer.exe
/// can die during DLL initialization (0xc0000142 — e.g. a broken
/// shell-extension DLL or a shell that is mid-update) while the running
/// shell works fine; this path avoids creating a process altogether.
///
/// Fallback (run on a background thread so the UI never blocks): spawn
/// explorer.exe directly, but VERIFY that the child actually started. A
/// blind `spawn()` returns Ok even when the child dies instantly with
/// 0xc0000142 — on those machines that leaves the user with a system error
/// dialog and no folder. The verified fallback waits briefly, treats an
/// early NTSTATUS-failure exit (high bit set, e.g. 0xC0000142) as a failure,
/// retries once (0xc0000142 is often transient while updates churn the
/// shell), and only then reports a clean error through the toast queue.
fn open_folder(state: Arc<AppState>, p: &Path) {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: isize,
            verb: *const u16,
            file: *const u16,
            params: *const u16,
            directory: *const u16,
            show_cmd: i32,
        ) -> isize;
    }

    let verb: Vec<u16> = "explore\0".encode_utf16().collect();
    let mut file: Vec<u16> = p.as_os_str().encode_wide().collect();
    file.push(0);
    // SAFETY: standard Win32 call; NUL-terminated UTF-16 buffers, no
    // parent window (0), no parameters.
    let h = unsafe {
        ShellExecuteW(
            0,
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    // Diagnostics: the raw return code (with a plain-language gloss for the
    // common failure values) goes to the application log — visible in the
    // "Log" tab of Advanced settings, so a failing machine can be diagnosed
    // from there without a debugger.
    crate::logging::note(format!(
        "open_folder: ShellExecuteW(\"explore\", {}) -> {}{}",
        p.display(),
        h,
        shell_error_gloss(h)
    ));
    if h > 32 {
        // Success: ShellExecuteW returns an instance handle > 32. The running
        // shell is opening the folder; nothing else to do.
        return;
    }

    // The "explore" verb was refused — try "open" too: it is handled by the
    // running shell as well (still no new process). The two verbs can differ
    // on locked-down machines, and both are cheap to try.
    let open_verb: Vec<u16> = "open\0".encode_utf16().collect();
    let h2 = unsafe {
        ShellExecuteW(
            0,
            open_verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // SW_SHOWNORMAL
        )
    };
    crate::logging::note(format!(
        "open_folder: ShellExecuteW(\"open\", {}) -> {}{}",
        p.display(),
        h2,
        shell_error_gloss(h2)
    ));
    if h2 > 32 {
        return;
    }

    // ShellExecuteW failed — fall back to spawning explorer.exe, but on a
    // background thread with verification (see the doc comment above).
    let owned = p.to_path_buf();
    std::thread::spawn(move || {
        spawn_explorer_verified(&state, &owned);
    });
}

/// Plain-language gloss for the common ShellExecuteW failure codes (the
/// result is <= 32 on failure). Empty string for anything else — the raw
/// number in the log is still enough for diagnosis.
fn shell_error_gloss(h: isize) -> &'static str {
    match h {
        2 => " (файл не найден)",
        3 => " (путь не найден)",
        5 => " (доступ запрещён)",
        8 => " (недостаточно памяти / приложение не запустилось)",
        26 => " (нарушение разделения доступа к файлу)",
        31 => " (нет приложения, связанного с этим файлом)",
        _ => "",
    }
}

/// Spawn explorer.exe for `p` and verify the child did not die during DLL
/// initialization (the 0xc0000142 case). Retries once, then reports a clean
/// error through the toast queue. Runs on a background thread — never call
/// this from the UI thread, it blocks for up to ~2 seconds.
fn spawn_explorer_verified(state: &Arc<AppState>, p: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    crate::logging::note(format!(
        "open_folder: ShellExecuteW не сработал, запускаю explorer.exe для {}",
        p.display()
    ));
    const ATTEMPTS: u32 = 2;
    for attempt in 0..ATTEMPTS {
        let mut child = match Command::new("explorer")
            .raw_arg(format!("\"{}\"", p.display()))
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                crate::logging::note(format!("open_folder: ошибка запуска explorer: {e}"));
                if attempt + 1 < ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(400));
                }
                continue;
            }
        };
        crate::logging::note(format!(
            "open_folder: explorer.exe запущен, pid={}",
            child.id()
        ));
        // Give the child a moment to either raise its window or die during
        // DLL init. 900 ms is enough to catch the 0xc0000142 failure while
        // staying responsive.
        std::thread::sleep(Duration::from_millis(900));
        match child.try_wait() {
            // Still running — the Explorer window is up. Success. Hand the
            // child to a waiter thread so its eventual exit code is logged
            // too: a delayed 0xc0000142 death would otherwise be invisible
            // in the log even though the user still sees the system dialog.
            Ok(None) => {
                let pid = child.id();
                std::thread::spawn(move || {
                    let line = match child.wait() {
                        Ok(st) => match st.code() {
                            Some(c) if c < 0 => format!(
                                "explorer (pid={pid}) завершился с кодом {c:#X} ({c}) — сбой инициализации DLL"
                            ),
                            Some(c) => format!("explorer (pid={pid}) завершился с кодом {c}"),
                            None => {
                                format!("explorer (pid={pid}) завершён без кода возврата")
                            }
                        },
                        Err(e) => format!("explorer (pid={pid}): ошибка ожидания — {e}"),
                    };
                    crate::logging::note(format!("open_folder: {line}"));
                });
                return;
            }
            Ok(Some(status)) => {
                // Exited early. A small exit code (0, 1, …) means explorer
                // delegated to the running shell or opened quickly —
                // success. An NTSTATUS failure code (high bit set, e.g.
                // 0xC0000142 — negative as i32) means DLL init failed —
                // fall through and retry.
                let failed = status.code().is_some_and(|c| c < 0);
                match status.code() {
                    Some(c) if c < 0 => crate::logging::note(format!(
                        "open_folder: explorer завершился с кодом {c:#X} ({c}) — сбой инициализации DLL"
                    )),
                    Some(c) => {
                        crate::logging::note(format!("open_folder: explorer вышел с кодом {c}"));
                    }
                    None => {
                        crate::logging::note("open_folder: explorer завершён без кода возврата");
                    }
                }
                if !failed {
                    return;
                }
            }
            // try_wait itself errored — treat this attempt as failed.
            Err(e) => {
                crate::logging::note(format!("open_folder: ошибка try_wait: {e}"));
            }
        }
        // This attempt failed; retry once after a short pause (0xc0000142 is
        // often transient while the shell or an update is churning).
        if attempt + 1 < ATTEMPTS {
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    crate::logging::note("open_folder: все попытки открыть папку провалились");
    // All attempts failed — tell the user cleanly instead of pretending success.
    state.notify(
        "Не удалось открыть папку. Попробуйте открыть её в проводнике вручную.",
        false,
    );
}
