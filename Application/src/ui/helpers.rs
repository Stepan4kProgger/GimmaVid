use eframe::egui;
use std::sync::Arc;
use uuid::Uuid;

use super::{App, HistoryFilter, ItemView, cards::TableAction};
use crate::state::{AppState, DownloadHandle, Status};
use crate::theme;

// Status colors (badges, summary) come from the zinc palette and depend on
// the active theme – see `theme::palette`. The brand accents (orange button /
// cyan links) live in `theme` too.

/// Quality values (as in the config) and human-readable labels for the list.
/// `parse_quality` in format.rs already understands these strings.
pub(super) const QUALITIES: [(&str, &str); 7] = [
    ("144", "144p (очень низкое)"),
    ("240", "240p (низкое)"),
    ("360", "360p (обычное)"),
    ("480", "480p"),
    ("720", "720p (HD)"),
    ("1080", "1080p (Full HD)"),
    ("best", "Лучшее доступное"),
];

pub(super) fn quality_label(value: &str) -> String {
    QUALITIES
        .iter()
        .find(|(v, _)| *v == value)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| value.to_string())
}

/// Status word without the ellipsis – for the caption under the progress bar ("45% – Скачивается").
pub(super) fn status_word(s: Status) -> &'static str {
    s.label().trim_end_matches('…')
}

pub(super) fn status_color(s: Status, dark: bool) -> egui::Color32 {
    let p = theme::palette(dark);
    match s {
        Status::Completed => p.success,
        Status::Error => p.danger,
        Status::Paused => p.warning,
        Status::Cancelled | Status::Queued => p.muted,
        _ => p.info,
    }
}

/// Russian pluralization: plural(1, "файл", "файла", "файлов") -> "файл".
pub(super) fn plural<'a>(n: usize, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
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

/// Active and paused first, the rest below; within a group – by time.
fn status_rank(s: Status) -> u8 {
    if s.is_active() || s == Status::Paused {
        0
    } else {
        1
    }
}

/// Truncation of long strings (file names, error texts) with an ellipsis.
pub(super) fn trunc(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{t}…")
    }
}

/// Human-readable size: 1258291200 → «1,3 ГБ» (decimal units,
/// comma as the separator – familiar to the Russian eye).
pub(super) fn fmt_size(bytes: u64) -> String {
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
pub(super) fn fmt_duration(secs: u32) -> String {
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
/// Drawn manually, without fonts or emoji – reliable in any environment.
pub(super) fn paste_icon_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(34.0, 32.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&response);
        // Button backdrop with a hover highlight.
        ui.painter().rect_filled(rect, 4.0, visuals.bg_fill);
        let c = rect.center();
        let col = visuals.fg_stroke.color;
        // Clipboard body (outline).
        let body = egui::Rect::from_center_size(c + egui::vec2(0.0, 1.5), egui::vec2(15.0, 17.0));
        ui.painter().rect_stroke(
            body,
            2.0,
            egui::Stroke::new(1.6, col),
            egui::StrokeKind::Middle,
        );
        // Clip on top.
        let clip = egui::Rect::from_center_size(c + egui::vec2(0.0, -8.5), egui::vec2(7.0, 4.0));
        ui.painter().rect_filled(clip, 1.5, col);
        // Text lines inside the clipboard.
        for dy in [-2.0, 2.0, 6.0] {
            let line = egui::Rect::from_center_size(c + egui::vec2(0.0, dy), egui::vec2(9.0, 1.4));
            ui.painter().rect_filled(line, 0.7, col);
        }
    }
    response.on_hover_text("Вставить ссылку из буфера обмена")
}

/// Is this dropped candidate a downloadable link? Browsers that drag
/// selected link text carry the URL in the file list (IE-style), so the
/// check runs on every dropped path/string.
pub(super) fn looks_like_url(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// Numbered steps with a hanging indent: each line is a single paragraph
/// with `wrap_indent` set to the width of "N. " (`LayoutSection::wrap_indent`,
/// epaint #8939), so wrapped continuation rows start under the text of the
/// first row, not under the number. Shared by the «Как использовать» block
/// on the main screen and the «Как подключить расширение» help dialog.
pub(super) fn numbered_steps(ui: &mut egui::Ui, lines: &[&str], size: f32, color: egui::Color32) {
    for (n, line) in lines.iter().enumerate() {
        let prefix = format!("{}.", n + 1);
        let font_id = egui::FontId::proportional(size);
        // Width of "N. " – the indent for wrapped rows.
        let indent = ui
            .fonts_mut(|f| f.layout_no_wrap(format!("{prefix} "), font_id.clone(), color))
            .size()
            .x;
        let mut job = egui::text::LayoutJob::single_section(
            format!("{prefix} {line}"),
            egui::text::TextFormat {
                font_id,
                color,
                valign: ui.text_valign(),
                ..Default::default()
            },
        );
        job.sections[0].wrap_indent = indent;
        job.wrap.max_width = ui.available_width();
        ui.label(egui::WidgetText::from(job));
    }
}

// --- Shared dialog / row helpers (deduplication pass, plan item 1.2) -----
//
// Every helper here existed as a near-identical inline block at several
// call sites; each call site keeps its own strings, glyphs and close
// semantics – the helpers only remove the repetition. The modal-layer
// invariants (HANDOFF §0.1.1 / §0.1.8) are documented on the helpers that
// touch them.

/// Viewport-fit sizes for a dialog window (dedup pass 2026-12-30 – the
/// computation was triplicated in the settings / extension-help / playlist
/// dialogs): the content rect minus safety margins (72 pt on height for
/// the title bar + the close row, 24 pt on width), with a 240 pt floor so
/// the dialog stays usable at the smallest app-window size. Returns
/// `(max_w, max_h)` for the `default_width` / `max_width` / `max_height`
/// chain.
pub(super) fn viewport_fit(ui: &egui::Ui) -> (f32, f32) {
    let vp = ui.ctx().content_rect().size();
    ((vp.x - 24.0).max(240.0), (vp.y - 72.0).max(240.0))
}

/// Builder for the app's dialog windows (dedup pass 2026-12-30). It holds
/// the chain shared by EVERY dialog – the `CENTER_CENTER` anchor,
/// `collapsible(false)` and `Order::Foreground` – so each site states only
/// what differs (id salt, resizable / movable, the width policy, an
/// optional `open` flag).
///
/// INVARIANT 1 (HANDOFF §0.1): the dimming `Area` stays on `Order::Middle`
/// with its own unique salt – `draw_dim_overlay` is called SEPARATELY by
/// each dialog, before this builder runs – and the dialog `Window` is
/// built here on `Order::Foreground`. The two layers are never merged, and
/// each dialog keeps its own unique id salt (passed to [`DialogWindow::new`]).
pub(super) struct DialogWindow<'a> {
    win: egui::Window<'a>,
}

impl<'a> DialogWindow<'a> {
    /// `title` + a unique `id` (each dialog passes its own salt; the
    /// advanced settings adds the per-open `advanced_epoch` to it).
    pub(super) fn new(title: &'a str, id: egui::Id) -> Self {
        Self {
            win: egui::Window::new(title)
                .id(id)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .collapsible(false)
                .order(egui::Order::Foreground),
        }
    }

    pub(super) fn resizable(mut self, resizable: bool) -> Self {
        self.win = self.win.resizable(resizable);
        self
    }

    pub(super) fn movable(mut self, movable: bool) -> Self {
        self.win = self.win.movable(movable);
        self
    }

    pub(super) fn default_width(mut self, w: f32) -> Self {
        self.win = self.win.default_width(w);
        self
    }

    pub(super) fn default_height(mut self, h: f32) -> Self {
        self.win = self.win.default_height(h);
        self
    }

    pub(super) fn max_width(mut self, w: f32) -> Self {
        self.win = self.win.max_width(w);
        self
    }

    pub(super) fn max_height(mut self, h: f32) -> Self {
        self.win = self.win.max_height(h);
        self
    }

    pub(super) fn min_width(mut self, w: f32) -> Self {
        self.win = self.win.min_width(w);
        self
    }

    /// Attach the window's X close button to `open` (the «Свойства»
    /// window only – every other dialog closes through its own flags).
    pub(super) fn open(mut self, open: &'a mut bool) -> Self {
        self.win = self.win.open(open);
        self
    }

    /// Show the window. The inner response is discarded – every dialog
    /// communicates through its own flags, never through the response.
    pub(super) fn show<R>(
        self,
        ctx: &egui::Context,
        add_contents: impl FnOnce(&mut egui::Ui) -> R,
    ) {
        let _ = self.win.show(ctx, add_contents);
    }
}

/// The standard right-aligned dialog footer row with the «Закрыть» button
/// (dedup pass 2026-12-30). The RTL layout puts «Закрыть» at the right
/// edge; `extra` draws the row's other buttons to its LEFT (in RTL the
/// first-added button is the rightmost). Returns `true` when «Закрыть»
/// was clicked – the caller sets its OWN close flag (closing means a
/// different thing per dialog: a field to `None`, a bool to `false`, …),
/// so the close action never happens inside the helper. The Russian label
/// and the exact RTL behaviour are preserved.
pub(super) fn close_row(ui: &mut egui::Ui, extra: impl FnOnce(&mut egui::Ui)) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Закрыть").clicked() {
                clicked = true;
            }
            extra(ui);
        });
    });
    clicked
}

/// `true` when the Escape key was pressed this frame AND no dialog that
/// consumes Esc FIRST is open (dedup pass 2026-12-30).
///
/// Ordering invariant (HANDOFF §3): the Confirm dialog consumes Esc first
/// (its own handler cancels itself), then the extension-help dialog, then
/// the advanced settings – a single keypress must never close two windows
/// in the same frame. `dialogs_above` reports whether any of those
/// higher-priority dialogs is open; each caller knows which dialogs stack
/// above it. The Confirm dialog itself does NOT use this helper – its Esc
/// handler is unconditional (it is the topmost Esc consumer); the
/// «Свойства» window passes `any_dialog_open()`.
pub(super) fn esc_closes(ui: &egui::Ui, dialogs_above: bool) -> bool {
    ui.input(|i| i.key_pressed(egui::Key::Escape)) && !dialogs_above
}

/// Copy `text` to the OS clipboard and report the result as a toast
/// (dedup pass 2026-12-30 – the `Clipboard::new + set_text + notify` pair
/// was repeated in the log tab, the error dialog and the updater error
/// dialog). The toast texts are PARAMETERS: they differ per caller
/// ("Журнал скопирован" vs the generic "Текст скопирован" / "Не удалось
/// скопировать"). No tracing is added – the log tab is user-visible, so a
/// new log line would be a behaviour change (hard constraint).
pub(super) fn copy_to_clipboard(app: &mut App, text: &str, ok_msg: &str, err_msg: &str) {
    match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(text)) {
        Ok(()) => app.notify(ok_msg, true),
        Err(_) => app.notify(err_msg, false),
    }
}

/// One deferred action-menu button (dedup pass 2026-12-30). Draws
/// `"{glyph} {label}"` with `tooltip` and, when clicked, stores `make()`
/// into `*action` and closes the menu (`ui.close()`). The menu closure
/// cannot hold `&mut App`, so the click is DEFERRED into `action` and the
/// caller applies it right after the popup (see [`TableAction`] /
/// [`App::apply_table_action`]). `make` is evaluated ONLY on click, so any
/// per-item computation stays inside it.
pub(super) fn menu_item(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    tooltip: &str,
    action: &mut Option<TableAction>,
    make: impl FnOnce() -> TableAction,
) {
    if ui
        .button(format!("{glyph} {label}"))
        .on_hover_text(tooltip)
        .clicked()
    {
        *action = Some(make());
        ui.close();
    }
}

/// The m4a/mp3 audio-format radio pair (dedup pass 2026-12-30), shared by
/// the main form (audio-only mode) and the «Загрузки» tab of the advanced
/// settings. Both write the SAME `cfg.audio_format`, so the two selections
/// stay in sync. `m4a_tooltip` / `mp3_tooltip` are optional: the main form
/// shows NO hover hints there (user request 2026-12-27 – "no hover hints
/// here"), the settings tab shows both.
pub(super) fn audio_format_radios(
    app: &mut App,
    ui: &mut egui::Ui,
    current: &str,
    m4a_tooltip: Option<&str>,
    mp3_tooltip: Option<&str>,
) {
    ui.horizontal(|ui| {
        ui.label("Формат звука:");
        let mut m4a = ui.radio(current == "m4a", "m4a");
        if let Some(t) = m4a_tooltip {
            m4a = m4a.on_hover_text(t);
        }
        if m4a.clicked() {
            app.update_config(|c| c.audio_format = "m4a".into());
        }
        let mut mp3 = ui.radio(current == "mp3", "mp3");
        if let Some(t) = mp3_tooltip {
            mp3 = mp3.on_hover_text(t);
        }
        if mp3.clicked() {
            app.update_config(|c| c.audio_format = "mp3".into());
        }
    });
}

/// Extension-server status label (dedup pass 2026-12-30): shared by the
/// status bar ("Расширения: …" / "Расширения: сервер выключен") and the
/// «Расширение» tab ("Сервер работает: …" / "Сервер выключен").
/// `on_prefix` is prepended to the address; `off_label` is the whole label
/// when the server is off; `err_prefix` (B7) is prepended to the bind
/// error when the server failed to start ("…сервер не запущен: порт …
/// занят"). The state is read under a short-lived guard (clone-and-release
/// – the guard is NEVER held across UI code, HANDOFF invariant 2).
pub(super) fn server_status_label(
    state: &AppState,
    dark: bool,
    ui: &mut egui::Ui,
    on_prefix: &str,
    off_label: &str,
    err_prefix: &str,
) {
    match state.extension_server.addr() {
        Some(addr) => ui.colored_label(
            theme::palette(dark).success,
            egui::RichText::new(format!("{on_prefix}{addr}")).size(14.0),
        ),
        None => match state.extension_server.bind_error() {
            // B7: the bind failed (port busy etc.) – a distinct danger-
            // coloured message: the checkbox may be ENABLED while the
            // server never came up.
            Some(err) => ui.colored_label(
                theme::palette(dark).danger,
                egui::RichText::new(format!("{err_prefix}{err}")).size(14.0),
            ),
            None => ui.weak(off_label),
        },
    };
}

/// Speed / ETA / total parts of the active-download caption (dedup pass
/// 2026-12-30), shared by the «Свойства» window and the download card.
/// `speed_prefix` is prepended to the speed part ("скорость " in
/// «Свойства», "" on the card – the card already sits under the progress
/// bar, so the word is redundant there). Returns the " · "-joined string,
/// or `None` when no part is available (the callers then hide the row).
pub(super) fn speed_eta_parts(d: &ItemView, speed_prefix: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    if let Some(bps) = d.speed_bps {
        parts.push(format!("{speed_prefix}{}/с", fmt_size(bps as u64)));
    }
    if let Some(eta) = d.eta_secs {
        parts.push(format!("осталось {}", fmt_duration(eta)));
    }
    if let Some(total) = d.total_bytes {
        parts.push(format!("всего {}", fmt_size(total)));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

/// Display name of a list row: the file name when known, otherwise the
/// URL (dedup pass 2026-12-30 – the
/// `filename.clone().unwrap_or_else(|| url.clone())` pair was repeated in
/// the card header and the history-table row). Returns `&str`, so neither
/// field is cloned. (The other `filename` fallbacks – `trunc(&url, 40)` in
/// the log-target combo, `"–"` in «Свойства», `unwrap_or_default()` for a
/// path join – are DIFFERENT patterns and are left as they are.)
pub(super) fn display_name(d: &ItemView) -> &str {
    d.filename.as_deref().unwrap_or(&d.url)
}

/// Snapshot of the list rows (dedup pass 2026-12-30): active downloads
/// first, then the history – the same two sources the history list and
/// «Свойства» use. Plan C1: the HISTORY portion is cached in `App` as
/// `Arc<ItemView>` (newest first) and rebuilt ONLY when the
/// `HistoryService` generation counter changes – the deep clone of the
/// whole history (`items_snapshot` + per-row conversion, measured
/// 2.6–17.4 ms/frame at 50–500 records) used to run on every repaint.
/// Active rows are few and change every frame (progress), so they are
/// rebuilt each time; the merge then clones Arcs – refcount bumps, no
/// per-row heap allocation. GUARD-DROP discipline (HANDOFF invariant 2)
/// is kept: both sources are read through the area-5 SERVICES, which
/// clone out under short-lived guards – no guard is ever held across UI
/// code, and no two service mutexes are held at once. The merge itself
/// (dedup + sort) is the pure [`build_rows`] – plan C6, tested without
/// App/egui; this function only feeds it the two sources.
pub(super) fn list_rows(app: &mut App) -> Vec<Arc<ItemView>> {
    let generation = app.state.history.generation();
    if app.hist_cache_gen != generation {
        app.hist_cache_gen = generation;
        // Items are oldest-first; the list shows newest first.
        app.hist_cache = app
            .state
            .history
            .items_snapshot()
            .iter()
            .rev()
            .map(|i| Arc::new(ItemView::from(i)))
            .collect();
    }
    let active: Vec<Arc<DownloadHandle>> = app.state.downloads.snapshot();
    let active_rows: Vec<Arc<ItemView>> = active
        .iter()
        .map(|h| {
            let s = h.state.lock();
            Arc::new(ItemView::from(&*s))
        })
        .collect();
    build_rows(&active_rows, &app.hist_cache)
}

/// Plan C6: the pure merge + dedup + sort of the list rows, extracted
/// from `list_rows` so the ordering rules are testable without App/egui.
/// `active` rows (rebuilt every frame from the downloads service) win:
/// a history row with the same id is dropped – an active download hides
/// its own history record. Then the rows are sorted by status rank
/// (active/paused first, see `status_rank`), within a rank by start time
/// (newest first) – the same order the list always used.
pub(super) fn build_rows(
    active: &[Arc<ItemView>],
    history: &[Arc<ItemView>],
) -> Vec<Arc<ItemView>> {
    let active_ids: Vec<Uuid> = active.iter().map(|r| r.id).collect();
    let mut rows: Vec<Arc<ItemView>> = Vec::with_capacity(active.len() + history.len());
    rows.extend(active.iter().cloned());
    for h in history {
        if !active_ids.contains(&h.id) {
            rows.push(Arc::clone(h));
        }
    }
    rows.sort_by(|a, b| {
        status_rank(a.status)
            .cmp(&status_rank(b.status))
            .then_with(|| b.started_at.cmp(&a.started_at))
    });
    rows
}

/// Plan C6: the pure filter predicate of the history list – the status
/// filter plus a case-insensitive search over the display name (the
/// file name, or the URL when no name is known – see `display_name`).
/// `query` is expected pre-trimmed and pre-lowercased by the caller
/// (once per frame, in the central panel).
pub(super) fn row_matches(row: &ItemView, filter: HistoryFilter, query: &str) -> bool {
    filter.matches(row.status)
        && (query.is_empty() || display_name(row).to_lowercase().contains(query))
}

impl App {
    /// The [`ItemView`] for the «Свойства» window: the record is looked up
    /// by id – active downloads first, then the history (the same two
    /// sources as the history list in `ui`). The services clone out under
    /// short-lived guards – none is ever held across UI code (HANDOFF
    /// invariant).
    pub(super) fn item_view_by_id(&self, id: Uuid) -> Option<ItemView> {
        if let Some(h) = self.state.downloads.get(id) {
            let s = h.state.lock();
            return Some(ItemView::from(&*s));
        }
        self.state.history.item(id).map(|i| ItemView::from(&i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal row for the pure helpers that only read `ItemView` fields.
    fn row(filename: Option<&str>, url: &str) -> ItemView {
        ItemView {
            id: Uuid::nil(),
            url: url.to_string(),
            filename: filename.map(str::to_string),
            directory: std::path::PathBuf::from("."),
            status: Status::Completed,
            progress: 100,
            started_at: chrono::Local::now(),
            ended_at: None,
            error: None,
            speed_bps: None,
            eta_secs: None,
            total_bytes: None,
        }
    }

    /// Plan C6 row builder: distinct id, status and start time
    /// (`minutes_ago` back from now – bigger means OLDER), optional
    /// file name.
    fn row_at(
        id: Uuid,
        status: Status,
        minutes_ago: i64,
        filename: Option<&str>,
        url: &str,
    ) -> ItemView {
        ItemView {
            id,
            url: url.to_string(),
            filename: filename.map(str::to_string),
            directory: std::path::PathBuf::from("."),
            status,
            progress: 100,
            started_at: chrono::Local::now() - chrono::Duration::minutes(minutes_ago),
            ended_at: None,
            error: None,
            speed_bps: None,
            eta_secs: None,
            total_bytes: None,
        }
    }

    // --- Plan C6: build_rows (merge + dedup + sort) ---

    #[test]
    fn build_rows_active_hides_history_duplicate() {
        let shared = Uuid::new_v4();
        let hist_only = Uuid::new_v4();
        // The active record is NEWER-less but must still win: the dedup
        // is by id, not by time – an active download hides its own
        // history record.
        let active = vec![Arc::new(row_at(
            shared,
            Status::Downloading,
            5,
            Some("a.mp4"),
            "https://a",
        ))];
        let history = vec![
            Arc::new(row_at(
                shared,
                Status::Completed,
                1,
                Some("a.mp4"),
                "https://a",
            )),
            Arc::new(row_at(
                hist_only,
                Status::Completed,
                2,
                Some("h.mp4"),
                "https://h",
            )),
        ];
        let rows = build_rows(&active, &history);
        assert_eq!(rows.len(), 2);
        assert!(
            rows.iter()
                .any(|r| r.id == shared && r.status == Status::Downloading)
        );
        assert!(rows.iter().any(|r| r.id == hist_only));
    }

    #[test]
    fn build_rows_sorts_rank_then_newest_first() {
        // Rank 0 (active/paused) above rank 1 (terminal); within a rank
        // – newest first. `older`/`newer` share rank 0, the terminal
        // pair shares rank 1.
        let older = Arc::new(row_at(
            Uuid::new_v4(),
            Status::Downloading,
            10,
            None,
            "https://o",
        ));
        let newer = Arc::new(row_at(Uuid::new_v4(), Status::Paused, 1, None, "https://n"));
        let done_recent = Arc::new(row_at(
            Uuid::new_v4(),
            Status::Completed,
            2,
            None,
            "https://dr",
        ));
        let done_old = Arc::new(row_at(
            Uuid::new_v4(),
            Status::Error,
            20,
            None,
            "https://do",
        ));
        let rows = build_rows(
            &[
                older.clone(),
                newer.clone(),
                done_old.clone(),
                done_recent.clone(),
            ],
            &[done_old.clone(), done_recent.clone(), older.clone()],
        );
        // Dedup applied (history copies of the same ids dropped), then:
        assert_eq!(rows[0].id, newer.id);
        assert_eq!(rows[1].id, older.id);
        assert_eq!(rows[2].id, done_recent.id);
        assert_eq!(rows[3].id, done_old.id);
        assert_eq!(rows.len(), 4);
    }

    // --- Plan C6: row_matches (status filter + search) ---

    #[test]
    fn row_matches_status_filter() {
        let done = row_at(
            Uuid::nil(),
            Status::Completed,
            0,
            Some("x.mp4"),
            "https://x",
        );
        assert!(row_matches(&done, HistoryFilter::All, ""));
        assert!(row_matches(&done, HistoryFilter::Completed, ""));
        assert!(!row_matches(&done, HistoryFilter::Active, ""));
        assert!(!row_matches(&done, HistoryFilter::Paused, ""));
        assert!(!row_matches(&done, HistoryFilter::Error, ""));
        // Every non-active status is filtered by its own variant only.
        let down = row_at(Uuid::nil(), Status::Downloading, 0, None, "https://d");
        assert!(row_matches(&down, HistoryFilter::Active, ""));
        assert!(!row_matches(&down, HistoryFilter::Completed, ""));
        let paused = row_at(Uuid::nil(), Status::Paused, 0, None, "https://p");
        assert!(row_matches(&paused, HistoryFilter::Paused, ""));
        assert!(!row_matches(&paused, HistoryFilter::Active, ""));
    }

    #[test]
    fn row_matches_search_over_name_or_url() {
        let named = row_at(
            Uuid::nil(),
            Status::Completed,
            0,
            Some("Мойфильм.mp4"),
            "https://x",
        );
        // Search hits the file name, case-insensitive (query is expected
        // pre-lowercased by the caller).
        assert!(row_matches(&named, HistoryFilter::All, "мой"));
        assert!(row_matches(&named, HistoryFilter::All, "фильм"));
        assert!(!row_matches(&named, HistoryFilter::All, "нет такого"));
        // No file name → the URL is searched instead.
        let url_only = row_at(
            Uuid::nil(),
            Status::Completed,
            0,
            None,
            "https://Example.COM/watch",
        );
        assert!(row_matches(&url_only, HistoryFilter::All, "example.com"));
        assert!(row_matches(&url_only, HistoryFilter::All, "watch"));
        // Empty query passes the status filter alone.
        assert!(row_matches(&named, HistoryFilter::Completed, ""));
        assert!(!row_matches(&named, HistoryFilter::Error, ""));
    }

    // --- plural (Russian pluralization) ---
    //
    // Rules of the implementation: n%10 == 1 and n%100 != 11 → one;
    // n%10 in 2..=4 and n%100 not in 12..=14 → few; everything else → many.

    #[test]
    fn plural_one_form() {
        for n in [1, 21, 31, 41, 101, 121, 1001] {
            assert_eq!(plural(n, "файл", "файла", "файлов"), "файл", "n={n}");
        }
    }

    #[test]
    fn plural_few_form() {
        for n in [2, 3, 4, 22, 23, 24, 102, 122, 1002] {
            assert_eq!(plural(n, "файл", "файла", "файлов"), "файла", "n={n}");
        }
    }

    #[test]
    fn plural_many_form() {
        // 0 and 5..=20, every n%10 in 5..=9 and 0, plus the 11..=14 /
        // 111..=114 exceptions where n%10 would say "one"/"few".
        for n in [
            0, 5, 6, 9, 10, 11, 12, 13, 14, 15, 20, 25, 26, 100, 110, 111, 112, 113, 114, 125, 1000,
        ] {
            assert_eq!(plural(n, "файл", "файла", "файлов"), "файлов", "n={n}");
        }
        // 111..=114: n%10 == 1 but n%100 == 11 → many (not "файл").
        assert_eq!(plural(111, "ошибка", "ошибки", "ошибок"), "ошибок");
        // 112: n%10 == 2 but n%100 == 12 → many (not "ошибки").
        assert_eq!(plural(112, "ошибка", "ошибки", "ошибок"), "ошибок");
        // 121: n%10 == 1 and n%100 == 21 → one again.
        assert_eq!(plural(121, "ошибка", "ошибки", "ошибок"), "ошибка");
    }

    // --- fmt_size ---

    #[test]
    fn fmt_size_units_and_rounding() {
        assert_eq!(fmt_size(0), "0 Б");
        assert_eq!(fmt_size(1), "1 Б");
        assert_eq!(fmt_size(999), "999 Б"); // below the first threshold
        // Exactly 1000: "1,0" loses the trailing ",0".
        assert_eq!(fmt_size(1000), "1 КБ");
        assert_eq!(fmt_size(1500), "1,5 КБ");
        assert_eq!(fmt_size(1_000_000), "1 МБ");
        assert_eq!(fmt_size(1_500_000), "1,5 МБ");
        // The doc example: 1.2582912e9 rounds to 1,3 at one decimal.
        assert_eq!(fmt_size(1_258_291_200), "1,3 ГБ");
        // 999 999 rounds UP at one decimal: "1000,0" → "1000 КБ"
        // (the unit never escalates inside the formatting).
        assert_eq!(fmt_size(999_999), "1000 КБ");
        // Terabyte is the last unit: the loop stops there, the value
        // keeps growing in ТБ.
        assert_eq!(fmt_size(5_000_000_000_000), "5 ТБ");
        assert_eq!(fmt_size(5_000_000_000_000_000), "5000 ТБ");
    }

    // --- fmt_duration ---

    #[test]
    fn fmt_duration_forms() {
        assert_eq!(fmt_duration(0), "00:00");
        assert_eq!(fmt_duration(9), "00:09");
        assert_eq!(fmt_duration(59), "00:59");
        assert_eq!(fmt_duration(60), "01:00");
        assert_eq!(fmt_duration(65), "01:05");
        assert_eq!(fmt_duration(3599), "59:59");
        // Hours appear only at >= 3600 s, unpadded.
        assert_eq!(fmt_duration(3600), "1:00:00");
        assert_eq!(fmt_duration(3661), "1:01:01");
        assert_eq!(fmt_duration(86_399), "23:59:59");
    }

    // --- trunc ---

    #[test]
    fn trunc_boundaries() {
        assert_eq!(trunc("", 5), "");
        assert_eq!(trunc("abc", 0), "…"); // saturating: take(0) + ellipsis
        assert_eq!(trunc("abc", 3), "abc"); // exactly max → unchanged
        assert_eq!(trunc("abcd", 3), "ab…"); // max-1 chars + ellipsis
        assert_eq!(trunc("abcd", 4), "abcd");
        // Counted in CHARS, not bytes (Cyrillic is 2 bytes per char).
        assert_eq!(trunc("привет", 3), "пр…");
        assert_eq!(trunc("абвгде", 4), "абв…");
    }

    // --- status_rank (private – tested from inside the module) ---

    #[test]
    fn status_rank_active_and_paused_first() {
        // Active (non-terminal) and Paused share rank 0 …
        assert_eq!(status_rank(Status::Analyzing), 0);
        assert_eq!(status_rank(Status::Downloading), 0);
        assert_eq!(status_rank(Status::DownloadingCombined), 0);
        assert_eq!(status_rank(Status::Merging), 0);
        assert_eq!(status_rank(Status::Finalizing), 0);
        assert_eq!(status_rank(Status::Queued), 0); // non-terminal → active
        assert_eq!(status_rank(Status::Paused), 0);
        // … terminal statuses rank 1.
        assert_eq!(status_rank(Status::Completed), 1);
        assert_eq!(status_rank(Status::Error), 1);
        assert_eq!(status_rank(Status::Cancelled), 1);
    }

    // --- looks_like_url ---

    #[test]
    fn looks_like_url_scheme_check() {
        assert!(looks_like_url("https://example.com/watch?v=1"));
        assert!(looks_like_url("http://example.com"));
        // Trimmed and case-insensitive.
        assert!(looks_like_url("  HTTPS://Example.COM/x "));
        assert!(!looks_like_url("ftp://example.com"));
        assert!(!looks_like_url("httpsx://example.com"));
        assert!(!looks_like_url(""));
        assert!(!looks_like_url("   "));
        // A dropped local file path is not a URL.
        assert!(!looks_like_url(r"C:\Users\video.mp4"));
    }

    // --- quality_label ---

    #[test]
    fn quality_label_known_values_and_fallback() {
        assert_eq!(quality_label("144"), "144p (очень низкое)");
        assert_eq!(quality_label("360"), "360p (обычное)");
        assert_eq!(quality_label("720"), "720p (HD)");
        assert_eq!(quality_label("1080"), "1080p (Full HD)");
        assert_eq!(quality_label("best"), "Лучшее доступное");
        // Unknown value (hand-edited config) passes through unchanged.
        assert_eq!(quality_label("480i"), "480i");
        assert_eq!(quality_label(""), "");
    }

    // --- display_name / speed_eta_parts (pure: ItemView is constructible
    // here – the fields are private to `ui` and its descendants) ---

    #[test]
    fn display_name_prefers_filename_over_url() {
        assert_eq!(
            display_name(&row(Some("vid.mp4"), "https://x/v")),
            "vid.mp4"
        );
        assert_eq!(display_name(&row(None, "https://x/v")), "https://x/v");
    }

    #[test]
    fn speed_eta_parts_joins_available_parts() {
        // Nothing available → the callers hide the row.
        assert_eq!(speed_eta_parts(&row(None, "u"), ""), None);
        // Speed only, empty prefix (the card).
        let mut d = row(None, "u");
        d.speed_bps = Some(1500.0);
        assert_eq!(speed_eta_parts(&d, ""), Some("1,5 КБ/с".to_string()));
        // Speed with the «Свойства» prefix.
        assert_eq!(
            speed_eta_parts(&d, "скорость "),
            Some("скорость 1,5 КБ/с".to_string())
        );
        // ETA only.
        let mut d = row(None, "u");
        d.eta_secs = Some(65);
        assert_eq!(speed_eta_parts(&d, ""), Some("осталось 01:05".to_string()));
        // Total only.
        let mut d = row(None, "u");
        d.total_bytes = Some(2000);
        assert_eq!(speed_eta_parts(&d, ""), Some("всего 2 КБ".to_string()));
        // All three, " · "-joined in the order speed · ETA · total.
        let mut d = row(None, "u");
        d.speed_bps = Some(1_000_000.0);
        d.eta_secs = Some(3661);
        d.total_bytes = Some(1_500_000_000);
        assert_eq!(
            speed_eta_parts(&d, ""),
            Some("1 МБ/с · осталось 1:01:01 · всего 1,5 ГБ".to_string())
        );
    }

    /// Plan C1 verification (run with `cargo test --release bench_history
    /// -- --ignored`): per-frame cost of the OLD path (deep-clone the
    /// whole history + convert every row + sort) vs the NEW per-frame
    /// path (merge from the Arc cache + sort) on a synthetic
    /// 5000-record history. Prints both timings – machine-dependent, so
    /// it is `#[ignore]`d and asserts nothing.
    #[test]
    #[ignore]
    fn bench_history_snapshot_vs_cached_merge_5000() {
        use crate::history::History;
        use crate::state::{DownloadState, HistoryService};
        use std::time::Instant;

        let items: Vec<DownloadState> = (0..5000)
            .map(|i| {
                let mut s = DownloadHandle::new(
                    format!("https://x.test/{i}"),
                    std::path::PathBuf::from("."),
                )
                .snapshot();
                s.id = Uuid::new_v4();
                s
            })
            .collect();
        let svc = HistoryService::new(History::with_items(items));

        // OLD per-frame path: snapshot + convert + sort.
        let t0 = Instant::now();
        for _ in 0..20 {
            let mut rows: Vec<ItemView> = svc
                .items_snapshot()
                .iter()
                .rev()
                .map(ItemView::from)
                .collect();
            rows.sort_by(|a, b| {
                status_rank(a.status)
                    .cmp(&status_rank(b.status))
                    .then_with(|| b.started_at.cmp(&a.started_at))
            });
            std::hint::black_box(&rows);
        }
        let old = t0.elapsed();

        // NEW per-frame path: merge from the Arc cache + sort. The cache
        // itself is built ONCE per generation – outside the loop.
        let cache: Vec<Arc<ItemView>> = svc
            .items_snapshot()
            .iter()
            .rev()
            .map(|i| Arc::new(ItemView::from(i)))
            .collect();
        let t0 = Instant::now();
        for _ in 0..20 {
            let mut rows: Vec<Arc<ItemView>> = Vec::with_capacity(cache.len());
            for i in cache.iter() {
                rows.push(Arc::clone(i));
            }
            rows.sort_by(|a, b| {
                status_rank(a.status)
                    .cmp(&status_rank(b.status))
                    .then_with(|| b.started_at.cmp(&a.started_at))
            });
            std::hint::black_box(&rows);
        }
        let new = t0.elapsed();

        println!(
            "5000 records × 20 frames – old (snapshot+convert+sort): \
             {old:.?}; new (cache merge+sort): {new:.?}"
        );
    }
}
