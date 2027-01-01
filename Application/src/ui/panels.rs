// Plan C5: the layout panels of `App::ui` – header, status bar, the
// download form, the central history panel and the video viewer window.
// Split out of `mod.rs` WITHOUT any behaviour change: the widget order and
// ids are untouched (egui auto-ids derive from the widget hierarchy, not
// from the function nesting), `ui()` only fixes the CALL order of the
// panels below.

use eframe::egui;
use egui_webview::WebView;
use uuid::Uuid;

use super::{
    App, HistoryFilter,
    cards::{CARD_GAP, summary},
    helpers::{
        QUALITIES, audio_format_radios, list_rows, numbered_steps, paste_icon_button, row_matches,
        server_status_label, trunc,
    },
    shell::open_url,
    viewer_error_text,
};
use crate::{config::Config, state::VersionSlot, theme, video_server};

impl App {
    /// Top panel: the title and the single extra button.
    pub(super) fn header_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("header").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading(egui::RichText::new("GimmaVid").size(24.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .button(format!(
                            "{} Расширенные настройки",
                            egui_phosphor::regular::GEAR
                        ))
                        .on_hover_text("Тема, видео, браузерное расширение, журнал, история")
                        .clicked()
                    {
                        self.advanced_open = true;
                        // Fresh window state for this open session.
                        self.advanced_epoch = self.advanced_epoch.wrapping_add(1);
                    }
                });
            });
        });
    }

    /// Bottom panel: notifications (up to 3 slots) and short diagnostics.
    pub(super) fn status_panel(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                // Toast column (see `App::render_toasts` in `toasts`): keeps
                // only the toasts whose fade is still running and returns the
                // index of a toast whose «×» button was clicked.
                let closed = self.render_toasts(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let yt = self.state.versions.get(VersionSlot::YtDlp);
                    let ff = self.state.versions.get(VersionSlot::Ffmpeg);
                    let nd = self.state.versions.get(VersionSlot::Qjs);
                    // None – the check has not finished yet; Some("–") – the
                    // binary is missing/unresponsive. The red label names the
                    // failed binaries, so the user sees WHICH one is broken.
                    let checked = [("yt-dlp", yt), ("ffmpeg", ff), ("qjs", nd)];
                    if checked.iter().any(|(_, v)| v.is_none()) {
                        ui.weak(egui::RichText::new("Версии: загружаются…").size(14.0));
                    } else {
                        let bad: Vec<&str> = checked
                            .iter()
                            .filter(|(_, v)| v.as_deref() == Some("–"))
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
                                theme::palette(self.applied_dark).danger,
                                egui::RichText::new(format!(
                                    "Версии недоступны: {}",
                                    bad.join(", ")
                                ))
                                .size(14.0),
                            );
                        }
                    }
                    ui.separator();
                    server_status_label(
                        &self.state,
                        self.applied_dark,
                        ui,
                        "Расширения: ",
                        "Расширения: сервер выключен",
                        "Расширения: сервер не запущен: ",
                    );
                });
                // Manual toast close (the "×" button): start the fade-out –
                // the toast is removed once the fade finishes.
                if let Some(i) = closed
                    && let Some(t) = self.toasts.get_mut(i)
                {
                    t.closing = Some(std::time::Instant::now());
                }
            });
        });
    }

    /// Left panel – the simple download form. The max width is a hard
    /// cap on the splitter drag (user decision 2026-12-26: history must
    /// have a limit on how narrow it can be squeezed) – the form itself
    /// never needs more than this.
    pub(super) fn form_panel(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        egui::Panel::left("form")
            .resizable(true)
            .default_size(420.0)
            // Minimum splitter limit – the mirror of `max_size` (which is
            // what keeps the right side from being squeezed past this
            // panel's 560pt growth). Why a floor is needed here: egui
            // places the separator and the CentralPanel at the panel's
            // *content* extent (the Frame::show response rect = widest
            // widget + margins), not at the layout width. Below ~200pt the
            // non-shrinkable rows (field/combo floors, unwrapped titles)
            // outgrow the live width while dragging, the content extent
            // lags behind the pointer, and the strip between the clipped
            // panel edge and the separator shows the dark window
            // background – the "gap" the user could inflate to 85-90px
            // (report 2026-12-27). Inside [200, 560] every row fits, so
            // the content extent equals the layout width and the
            // separator tracks the pointer 1:1.
            .min_size(200.0)
            .max_size(560.0)
            .show(ui, |ui| {
                // auto_shrink([false; 2]) like the history panel: the inner
                // width fills the panel (inner.max(content)) instead of
                // following the content width (default x-axis =
                // (false,true) => content_size), which left an ugly strip
                // of panel background between the form and the splitter
                // while dragging (user report 2026-12-26).
                egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        self.url_row(ui);
                        self.destination_row(ui, cfg);
                        self.quality_rows(ui, cfg);

                        ui.add_space(10.0);
                        let can = !self.url.trim().is_empty();
                        // Full-width primary action with the label centered in
                        // the box (user request 2026-12-27): `min_size` spans the
                        // frame across the whole content width, and the centered
                        // row layout makes the button atom position its text
                        // block in the MIDDLE of that frame at any panel width
                        // (the default top_down(LEFT) layout left-aligns it).
                        let resp = ui
                            .with_layout(egui::Layout::top_down(egui::Align::Center), |ui| {
                                ui.add_enabled(
                                    can,
                                    // Primary action: brand orange (icon accent).
                                    egui::Button::new(
                                        // Same glyph as the empty-state icon: the
                                        // primary action mirrors what it does.
                                        egui::RichText::new(format!(
                                            "{} Скачать",
                                            egui_phosphor::regular::DOWNLOAD_SIMPLE
                                        ))
                                        .size(20.0)
                                        .color(theme::ON_ACCENT)
                                        .strong(),
                                    )
                                    .fill(theme::ACCENT)
                                    .min_size(egui::vec2(ui.available_width(), 46.0)),
                                )
                            })
                            .inner;
                        if resp.clicked() {
                            self.download_from_form();
                        }
                        if !can {
                            // Wrapping label: a long hint must not stretch the
                            // panel content wider than the visible area.
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new("Сначала вставьте ссылку на видео")
                                        .weak()
                                        .size(13.0),
                                )
                                .wrap(),
                            );
                        }

                        // Unobtrusive hint: collapsed, small dim text. Each item
                        // is a single paragraph with a hanging indent
                        // (`numbered_steps`, shared with the extension help dialog).
                        ui.add_space(8.0);
                        egui::CollapsingHeader::new(
                            egui::RichText::new("Как использовать").size(14.0).weak(),
                        )
                        .default_open(false)
                        .show(ui, |ui| {
                            ui.group(|ui| {
                                numbered_steps(
                                    ui,
                                    &[
                                        "Скопируйте ссылку на видео в браузере.",
                                        "Нажмите иконку вставки справа от поля.",
                                        "Выберите качество и нажмите «Скачать».",
                                        "Файл сохранится в папке «Куда сохранять».",
                                    ],
                                    13.0,
                                    ui.style().visuals.weak_text_color(),
                                );
                                ui.add_space(6.0);
                                // Second entry point to the extension help
                                // (user request 2026-12-27): a hyperlink-
                                // styled label fits the dim hint block
                                // better than a full button.
                                if ui.link("Как подключить расширение").clicked()
                                {
                                    self.ext_help_open = true;
                                }
                            });
                        });
                    });
            });
    }

    /// URL field row of the form: the label, the field with the paste
    /// button and the Enter-key shortcut.
    fn url_row(&mut self, ui: &mut egui::Ui) {
        ui.group(|ui| {
            // Wrapped like every other text row: at the minimum
            // panel width a title must shrink (wrap), never push
            // the content extent past the panel edge.
            ui.add(egui::Label::new(egui::RichText::new("Ссылка на видео *").size(16.0)).wrap());
            // Focus state of the URL field, checked after the row
            // so Enter can trigger the download (see below).
            let mut url_field_focused = false;
            ui.horizontal(|ui| {
                // The field shrinks with the panel but keeps a
                // small floor, so it never forces a negative size.
                let resp = ui.add_sized(
                    [(ui.available_width() - 42.0).max(60.0), 32.0],
                    egui::TextEdit::singleline(&mut self.url).font(egui::TextStyle::Body),
                );
                url_field_focused = resp.has_focus();
                // Paste only on an explicit user action –
                // the app never reads the clipboard on its own.
                if paste_icon_button(ui).clicked() {
                    match arboard::Clipboard::new().and_then(|mut cb| cb.get_text()) {
                        Ok(s) if !s.trim().is_empty() => self.url = s,
                        Ok(_) => self.notify("Буфер обмена пуст", false),
                        Err(_) => self.notify("Не удалось обратиться к буферу обмена", false),
                    }
                }
            });
            // Enter in the URL field performs the same action as
            // the «Скачать» button (user request 2026-12-27): both
            // go through `download_from_form`, so the behaviour
            // cannot drift apart. Suppressed while a modal dialog
            // is open – the dialog owns the interaction then.
            if url_field_focused
                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                && !self.any_dialog_open()
            {
                self.download_from_form();
            }
            ui.add(
                egui::Label::new(egui::RichText::new("YouTube, Vimeo, Twitter и др.").small())
                    .wrap(),
            );
        });
    }

    /// «Куда сохранять» row: the path label (config-derived cache) and
    /// the folder picker button.
    fn destination_row(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        ui.add_space(6.0);
        ui.add(egui::Label::new(egui::RichText::new("Куда сохранять:").size(16.0)).wrap());
        // The path label comes from the config-derived cache
        // (`dir_label`, refreshed only by `update_config`) –
        // it is never rebuilt per frame. Path and button are on
        // SEPARATE rows (user request 2026-12-26): the path text
        // must never push the button out of view. The path label
        // wraps, so a long directory also cannot stretch the
        // panel content wider than the visible area.
        ui.add(
            egui::Label::new(
                egui::RichText::new(self.dir_label.as_str())
                    .weak()
                    .size(14.0),
            )
            .wrap(),
        )
        .on_hover_text(egui::RichText::new(self.dir_label.as_str()));
        if ui
            .button(format!("{} Изменить…", egui_phosphor::regular::PENCIL))
            .on_hover_text("Выбрать папку для загрузок")
            .clicked()
            && let Some(p) = rfd::FileDialog::new()
                .set_directory(&cfg.directory)
                .pick_folder()
        {
            self.update_config(|c| c.directory = p);
        }
    }

    /// Quality row of the form: the audio-only note + format radios with
    /// the one-click switch back, or the quality combo.
    fn quality_rows(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        ui.add_space(6.0);
        if cfg.audio_only {
            // Audio-only mode: video quality is irrelevant, so the
            // quality row is replaced by the format note plus a
            // duplicate of the audio-format choice (user request
            // 2026-12-27, no hover hints here). The radios write
            // the same cfg.audio_format as «Расширенные настройки»
            // → «Видео», so both selections stay in sync.
            // NOTE: plain hyphen in the label – the user
            // explicitly asked for no long dash (тире).
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "Только звук в формате {} - без картинки",
                        cfg.audio_format
                    ))
                    .size(16.0),
                )
                .wrap(),
            );
            audio_format_radios(self, ui, &cfg.audio_format, None, None);
            // One-click switch back to video mode, placed under
            // the format choice (user request 2026-12-27). The
            // wording mirrors the note above ("... - без
            // картинки") so the pair reads clearly.
            if ui
                .button(format!(
                    "{} Скачать видео с картинкой",
                    egui_phosphor::regular::VIDEO
                ))
                .clicked()
            {
                self.update_config(|c| c.audio_only = false);
            }
        } else {
            ui.label(egui::RichText::new("Качество").size(16.0));
            // The owned draft the combo's `selectable_value`s
            // write into (the widget pattern requires an owned
            // target; the string itself is tiny). The SELECTED
            // TEXT comes from the config-derived cache
            // (`quality_label_cached`) – the `quality_label`
            // scan + allocation never runs per frame.
            let mut q = cfg.quality.clone();
            // The combo follows the available width: when the panel
            // is squeezed it shrinks with the content instead of
            // sticking out (the selected text truncates with an
            // ellipsis). The 90pt floor still fits at the panel
            // min_size, so this row never overflows the content area.
            egui::ComboBox::from_id_salt("quality")
                .selected_text(self.quality_label_cached.as_str())
                .width(ui.available_width().max(90.0))
                .show_ui(ui, |ui| {
                    for (value, label) in QUALITIES {
                        ui.selectable_value(&mut q, value.to_string(), label);
                    }
                });
            if q != cfg.quality {
                self.update_config(|c| c.quality = q.clone());
            }
        }
    }

    /// Central panel – download history with a summary.
    pub(super) fn central_panel(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        // eframe 0.38 does NOT paint a background for the root ui (its
        // docs: wrap the UI in `CentralPanel` «to remedy this»), so
        // without this wrapper the central region has no fill at all and
        // the WebView2 child-window surface shows through the hole – the
        // grey right side in both themes (user report 2026-12-31). The
        // wrapper was dropped by the C5 split (the block moved verbatim
        // except this one line); restored here in the original position.
        egui::CentralPanel::default().show(ui, |ui| {
            self.central_panel_inner(ui, cfg);
        });
    }

    fn central_panel_inner(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        ui.heading(egui::RichText::new("Загрузки").size(22.0));

        // Active downloads first, then the history (see `list_rows` –
        // the two-sources / lock pattern shared with «Свойства»; the
        // history portion is generation-cached, plan C1).
        let mut rows = list_rows(self);

        // Search by name and status filter (no pagination – decision
        // 2026-12-26: filter only).
        // Wrapped and width-adaptive: the filter row must never push
        // the panel content wider than the visible area.
        ui.horizontal_wrapped(|ui| {
            ui.add_sized(
                [ui.available_width().clamp(120.0, 280.0), 30.0],
                egui::TextEdit::singleline(&mut self.history_search).hint_text("Поиск по названию"),
            );
            egui::ComboBox::from_id_salt("history_status")
                .selected_text(self.history_filter.label())
                .show_ui(ui, |ui| {
                    for f in HistoryFilter::ALL {
                        ui.selectable_value(&mut self.history_filter, f, f.label());
                    }
                });
        });

        let query = self.history_search.trim().to_lowercase();
        let filtering = !query.is_empty() || self.history_filter != HistoryFilter::All;
        if filtering {
            // Plan C6: the predicate is the pure `row_matches` (tested in
            // helpers without App/egui).
            rows.retain(|r| row_matches(r, self.history_filter, &query));
        }

        // Summary in plain words – the first thing the user sees.
        let (text, color) = summary(&rows, self.applied_dark);
        if !text.is_empty() {
            // Wrapping label instead of colored_label: a long summary
            // must wrap, not stretch the panel content.
            ui.add(
                egui::Label::new(egui::RichText::new(text).size(16.0).strong().color(color)).wrap(),
            );
        }
        ui.separator();

        if rows.is_empty() {
            empty_state(ui, filtering, self.applied_dark);
        }

        if cfg.history_table {
            // Table view: the compact alternative to cards. The table
            // brings its own vertical scrolling, so the card ScrollArea
            // is NOT used here (nested scroll areas would fight over the
            // wheel). An empty list keeps the placeholder above only.
            if !rows.is_empty() {
                self.history_table(ui, &rows);
            }
        } else {
            egui::ScrollArea::vertical()
                .auto_shrink([false; 2])
                .show(ui, |ui| {
                    for item in &rows {
                        self.item_ui(ui, item);
                        // Gap between cards (after each card, including
                        // the last one – a harmless trailing space in
                        // the area).
                        ui.add_space(CARD_GAP);
                    }
                });
        }
        // Drop the progress-smoothing state of rows that left the list
        // (deleted downloads / filtered out), so the map stays small.
        // The visible-id set is built ONCE per frame, so every map entry
        // is a set lookup instead of a scan of `rows`.
        let visible: std::collections::HashSet<Uuid> = rows.iter().map(|r| r.id).collect();
        self.progress_display.retain(|id, _| visible.contains(id));
        // Same for the remembered card heights (click-region hit test).
        self.card_heights.retain(|id, _| visible.contains(id));
    }

    /// Video viewer: a NON-MODAL window with the WebView2 page.
    /// Invariant 8 – drawn EVERY frame while open, never `take()`n.
    /// The page source is the loopback HTTP URL from `video_server`
    /// (file:// media is blocked by Chromium CORS – module doc there).
    /// Size/position persist automatically via eframe FileStorage.
    ///
    /// Frame-perf pass 2026-12-30: the viewer is BORROWED (`as_ref`),
    /// not cloned every frame. The window closure only touches fields
    /// disjoint from `self.video_viewer` (the borrow the outer `as_ref`
    /// holds) – edition-2024 precise capture keeps them apart, so the
    /// error text can be read/written through `self` inside the closure
    /// without cloning the viewer (or the error string) per frame.
    pub(super) fn viewer_window(&mut self, ui: &mut egui::Ui) {
        if let Some(viewer) = self.video_viewer.as_ref() {
            let name = viewer
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "видео".to_string());
            let mut open = true;
            egui::Window::new(trunc(&name, 50))
                // Fresh id per open (epoch): egui remembers a window's size
                // under its id, so without this the second video would keep
                // the first video's window size.
                .id(egui::Id::unique(("video_viewer_window", viewer.epoch)))
                // The video's real size, capped to the app area (see
                // `viewer_window_size`): the window opens at the video size.
                .default_size(viewer.size)
                .resizable(true)
                .collapsible(false)
                .open(&mut open)
                .show(ui.ctx(), |ui| {
                    if let Some(err) = self.video_viewer_error.as_deref() {
                        // Failure state: our Russian
                        // message + the source link. The page is NOT shown
                        // here, so the failed page is closed and its memory
                        // freed automatically.
                        let p = theme::palette(self.applied_dark);
                        ui.add(
                            egui::Label::new(egui::RichText::new(err).size(15.0).color(p.danger))
                                .wrap(),
                        );
                        ui.add_space(10.0);
                        // GLOBE glyph per the «Открыть оригинал» convention
                        // (user request 2026-12-30 – supersedes the
                        // text-only decision of 2026-12-27).
                        if ui
                            .button(format!(
                                "{} Открыть оригинал",
                                egui_phosphor::regular::GLOBE
                            ))
                            .clicked()
                        {
                            open_url(self.state.clone(), viewer.source_url.clone());
                        }
                    } else {
                        let resp = WebView::new(egui::Id::unique("video_viewer_page"))
                            .url(&viewer.url)
                            // The crate's own error page is English technical
                            // text; failures are reported in Russian instead.
                            .error_page_on_failure(false)
                            .show(ui);
                        self.video_viewer_error = viewer_error_text(&resp);
                    }
                });
            if !open {
                // Window closed: stop serving the file and free the page.
                video_server::set_file(None);
                self.video_viewer = None;
                self.video_viewer_error = None;
            }
        }
    }
}

/// Empty-list placeholder of the central panel: a Phosphor glyph above the
/// text (line-art icon, not emoji – UI rule). Muted colour, never
/// competes. Two variants: a filter/search found nothing vs. the list is
/// genuinely empty.
fn empty_state(ui: &mut egui::Ui, filtering: bool, dark: bool) {
    ui.vertical_centered(|ui| {
        ui.add_space(60.0);
        let (icon, title, hint) = if filtering {
            (
                egui_phosphor::regular::MAGNIFYING_GLASS,
                "Ничего не найдено",
                "Измените запрос или выберите «Все статусы»",
            )
        } else {
            (
                egui_phosphor::regular::DOWNLOAD_SIMPLE,
                "Пока нет загрузок",
                "Скачайте первое видео через форму слева",
            )
        };
        ui.label(
            egui::RichText::new(icon)
                .size(40.0)
                .color(theme::palette(dark).muted),
        );
        ui.add_space(12.0);
        ui.label(egui::RichText::new(title).size(18.0));
        ui.small(hint);
    });
}
