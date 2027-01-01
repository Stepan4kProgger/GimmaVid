use eframe::egui;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;

use super::{
    App,
    helpers::{
        DialogWindow, audio_format_radios, close_row, copy_to_clipboard, esc_closes, fmt_duration,
        fmt_size, numbered_steps, plural, server_status_label, speed_eta_parts, status_color,
        status_word, trunc, viewport_fit,
    },
};
use crate::{
    config::{Config, ThemeMode},
    download,
    state::{PlaylistRequest, Status},
    theme,
    updater::{UpdatePlan, UpdaterState},
};

/// Payload collected by the playlist dialog on «Скачать выбранное»: the
/// selected entries (cloned), the URL, the title and the shared cookie
/// blob. Owned so `self` methods (notify, clearing `playlist_modal`) run
/// only after the `modal` borrow ends (see `playlist_dialog`).
type PlaylistStart = (
    Vec<crate::info::PlaylistEntry>,
    String,
    Option<String>,
    Option<Arc<str>>,
);

/// An action deferred until confirmation in a modal window.
#[derive(Clone)]
pub(super) enum Confirm {
    CancelDownload(Uuid),
    /// Delete confirmation (2026-12-30 rework, user request): the file name
    /// (for the message; `None` for records without a file) and whether the
    /// downloaded file should go too – `true` – «Удалить полностью» (record +
    /// file), `false` – «Удалить из истории» (record only, the Enter key
    /// action). Error/Cancelled records never have a file → always `false`.
    DeleteItem(Uuid, Option<String>, bool),
    ClearHistory,
    Exit,
    /// Start of a self-update that would interrupt active downloads.
    UpdateSelf(UpdatePlan),
    /// Cancel of a running update download.
    CancelUpdate,
}

/// State of the «Плейлист» dialog: the playlist handed over by a download
/// worker plus the per-entry checkbox state (index matches
/// `request.entries`; all entries start checked).
pub(super) struct PlaylistModal {
    // `pub(super)`: `drain_playlist_requests` in `mod.rs` constructs it.
    pub(super) request: PlaylistRequest,
    pub(super) selected: Vec<bool>,
}

impl App {
    /// Dim the whole window + capture clicks (the background does not respond).
    /// Returns the response of the dimming layer: a click on it (that is,
    /// outside the modal window, on top of the dimming) can be used to close.
    ///
    /// IMPORTANT about layers: the dimming is drawn on the `Middle` layer, and
    /// the modal window – on `Foreground`, and this is deliberate. egui sorts
    /// layers primarily by `Order`, and only within one `Order` – by the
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
    /// `salt` – a unique string in the layer id: each dialog has its own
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

    /// "Advanced settings" – everything the target user does not need on
    /// the main screen. Since 2026-12-27 split into tabs («Внешний вид» /
    /// «Загрузки» / «Расширение» / «Журнал приложения»); the tab content
    /// lives in `advanced_tab_appearance` / `advanced_tab_downloads` /
    /// `advanced_tab_extension` / `advanced_tab_log`.
    pub(super) fn advanced_dialog(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        // A click on the dimmed area (that is, outside the settings window) closes it.
        let mut close = self.draw_dim_overlay(ui, "advanced").clicked();

        // Adapt the dialog to the current window size (user request
        // 2026-12-27): egui centres the window but does not shrink a size
        // persisted from a previous session, and the outer window frame
        // adds ~34pt on top of the sized content area. Clamp the default
        // size with a safety margin (72pt on height) so the whole window –
        // including the close row at the bottom – always stays inside the
        // viewport, even at the smallest app-window size. The per-open
        // `advanced_epoch` in the id resets the persisted window state.
        let (max_w, max_h) = viewport_fit(ui);
        DialogWindow::new(
            "Расширенные настройки",
            egui::Id::unique(("advanced_window", self.advanced_epoch)),
        )
        .resizable(true)
        .movable(true)
        .default_width(620.0f32.min(max_w))
        .default_height(680.0f32.min(max_h))
        .max_width(max_w)
        .max_height(max_h)
        .show(ui.ctx(), |ui| {
            // --- Tab bar (2026-12-27): visible buttons, not a
            // ComboBox – the tabs are seen at a glance and there is
            // no list to open. The last used tab is remembered
            // between opens (App.advanced_tab, no reset code).
            ui.horizontal(|ui| {
                let tabs = ["Внешний вид", "Загрузки", "Расширение", "Журнал приложения"];
                for (i, name) in tabs.iter().enumerate() {
                    if ui.selectable_label(self.advanced_tab == i, *name).clicked() {
                        self.advanced_tab = i;
                    }
                }
            });
            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| match self.advanced_tab {
                0 => self.advanced_tab_appearance(ui, cfg),
                1 => self.advanced_tab_downloads(ui, cfg),
                2 => self.advanced_tab_extension(ui, cfg),
                _ => self.advanced_tab_log(ui),
            });

            ui.separator();
            if close_row(ui, |_| {}) {
                close = true;
            }
        });
        // Esc closes the settings window (user request 2026-12-27), the
        // same as the «Закрыть» button or a click on the dimmed area.
        // A confirm dialog on top consumes Esc first (it cancels
        // itself), so skip while one is open - otherwise a single Esc
        // would close both windows in the same frame. The extension help
        // dialog (opened on top of the settings) follows the same rule.
        if esc_closes(ui, self.confirm.is_some() || self.ext_help_open) {
            close = true;
        }

        if close {
            self.advanced_open = false;
        }
    }

    /// Content of the "Внешний вид" tab of the advanced-settings window:
    /// Тема, Вид истории, Размер текста.
    fn advanced_tab_appearance(&mut self, ui: &mut egui::Ui, cfg: &Config) {
        // --- Theme ---
        ui.strong(egui::RichText::new("Тема").size(16.0));
        let mode = cfg.active_theme_mode();
        ui.horizontal(|ui| {
            if ui.radio(mode == ThemeMode::Light, "Светлая").clicked() {
                self.set_theme_mode(ThemeMode::Light);
            }
            if ui.radio(mode == ThemeMode::Dark, "Тёмная").clicked() {
                self.set_theme_mode(ThemeMode::Dark);
            }
            if ui.radio(mode == ThemeMode::Auto, "Как в Windows").clicked() {
                self.set_theme_mode(ThemeMode::Auto);
            }
        });
        ui.weak(
            egui::RichText::new("«Как в Windows» – программа сама следует за системной темой")
                .size(13.0),
        );

        ui.separator();

        // --- History view: cards stay the default (user decision); the
        // table is an opt-in compact view. Applied at once – the config is
        // the single source of truth (no "Save settings" button).
        ui.strong(egui::RichText::new("Вид истории").size(16.0));
        ui.horizontal(|ui| {
            if ui
                .radio(!cfg.history_table, "Карточки")
                .on_hover_text("Крупные карточки с подробностями о каждой загрузке")
                .clicked()
            {
                self.update_config(|c| c.history_table = false);
            }
            if ui
                .radio(cfg.history_table, "Таблица")
                .on_hover_text("Компактный список: больше загрузок на экране")
                .clicked()
            {
                self.update_config(|c| c.history_table = true);
            }
        });
        ui.weak(
            egui::RichText::new(
                "Карточки – крупный привычный вид. Таблица – компактный список загрузок",
            )
            .size(13.0),
        );

        ui.separator();

        // --- Text size ---
        ui.strong(egui::RichText::new("Размер текста").size(16.0));
        let mut percent = (cfg.ui_scale * 100.0).round() as i32;
        if ui
            .add(egui::Slider::new(&mut percent, 80..=200).text("Масштаб, %"))
            .on_hover_text("Увеличивает или уменьшает все надписи и кнопки")
            .changed()
        {
            // Plan C2: in-memory update is immediate (the zoom follows the
            // drag), the disk save is deferred ~500 ms after the last
            // change and flushed on exit – a drag used to run a full
            // config save on EVERY value tick of the UI thread.
            self.update_config_deferred(|c| c.ui_scale = percent as f32 / 100.0);
        }
        ui.weak("Применяется сразу. Больше – крупнее и читаемее");
    }

    /// Content of the "Загрузки" tab of the advanced-settings window
    /// (2026-12-27): Видео, Плейлисты, Параллельные загрузки, История.
    fn advanced_tab_downloads(&mut self, ui: &mut egui::Ui, cfg: &Config) {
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

        // Audio-only mode (music, podcasts) – 2026-12-27.
        let mut audio_only = cfg.audio_only;
        if ui
            .checkbox(&mut audio_only, "Только звук (без видео)")
            .on_hover_text("Скачивать только звук: музыка, подкасты. Видео игнорируется")
            .changed()
        {
            self.update_config(|c| c.audio_only = audio_only);
        }
        if audio_only {
            audio_format_radios(
                self,
                ui,
                &cfg.audio_format,
                Some("Совместимый формат; обычно без перекодировки"),
                Some("Проигрывается на любом устройстве; звук конвертируется"),
            );
            ui.weak("m4a – обычно без перекодировки; mp3 – проигрывается везде");
        }
        ui.weak("Применяется к новым загрузкам");

        ui.separator();

        // --- Playlists (2026-12-27): subfolder + reaction to a link. ---
        ui.strong(egui::RichText::new("Плейлисты").size(16.0));
        let mut subfolder = cfg.playlist_subfolder;
        if ui
            .checkbox(
                &mut subfolder,
                "Сохранять плейлисты в подпапку с названием плейлиста",
            )
            .on_hover_text("Файлы плейлиста будут лежать в отдельной папке в папке загрузок")
            .changed()
        {
            self.update_config(|c| c.playlist_subfolder = subfolder);
        }
        // Reaction to a playlist link – radios next to the subfolder
        // checkbox (sample: the audio-format radios above). The threshold
        // field is visible only for the second option.
        if ui
            .radio(cfg.playlist_warn_always, "Предупреждать всегда")
            .on_hover_text("Перед скачиванием плейлиста показывать список видео")
            .clicked()
        {
            self.update_config(|c| c.playlist_warn_always = true);
        }
        ui.horizontal(|ui| {
            if ui
                .radio(
                    !cfg.playlist_warn_always,
                    "Продолжать без предупреждения, если элементов меньше чем:",
                )
                .on_hover_text("Короткие плейлисты скачиваются сразу, все видео")
                .clicked()
            {
                self.update_config(|c| c.playlist_warn_always = false);
            }
            if !cfg.playlist_warn_always {
                let mut t = cfg.playlist_warn_threshold as i32;
                if ui
                    .add(egui::DragValue::new(&mut t).range(1..=1000).speed(1.0))
                    .on_hover_text("Количество видео: меньше этого числа – скачивание без вопросов")
                    .changed()
                {
                    self.update_config(|c| c.playlist_warn_threshold = (t as usize).clamp(1, 1000));
                }
            }
        });
        ui.weak("Применяется к новым загрузкам");

        ui.separator();

        // --- Parallel downloads (2026-12-27): the slot-gate limit.
        // GLOBAL – not only for playlists. ---
        ui.strong(egui::RichText::new("Параллельные загрузки").size(16.0));
        // Plain hyphen in the labels – the user asked for no long dash.
        let parallel_label = |v: Option<usize>| match v {
            None => "Без ограничений".to_string(),
            Some(1) => "1 - без параллелизации".to_string(),
            Some(n) => n.to_string(),
        };
        let mut par = cfg.max_parallel_downloads;
        egui::ComboBox::from_id_salt("max_parallel")
            .selected_text(parallel_label(par))
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut par, None, parallel_label(None));
                for n in [1usize, 2, 3] {
                    ui.selectable_value(&mut par, Some(n), parallel_label(Some(n)));
                }
            });
        if par != cfg.max_parallel_downloads {
            self.update_config(|c| c.max_parallel_downloads = par);
        }
        // Hint BELOW the menu (plan item «Параллельные загрузки»).
        ui.weak(
            egui::RichText::new(
                "Количество одновременных загрузок. Чем больше загрузок, тем хуже \
                 производительность и выше риск ограничения сайтами.",
            )
            .size(13.0),
        );

        ui.separator();

        // --- History ---
        ui.strong(egui::RichText::new("История").size(16.0));
        // Clear history on startup (2026-12-27): the flag is applied in
        // `main.rs` before the app window opens; the checkbox only edits
        // the config.
        let mut clear_on_startup = cfg.clear_history_on_startup;
        if ui
            .checkbox(&mut clear_on_startup, "Очищать историю при запуске")
            .on_hover_text("Удалять все записи истории при каждом запуске программы")
            .changed()
        {
            self.update_config(|c| c.clear_history_on_startup = clear_on_startup);
        }
        ui.weak("Применится при следующем запуске программы");

        if ui
            .button(format!(
                "{} Очистить историю…",
                egui_phosphor::regular::TRASH
            ))
            .on_hover_text("Удалить все записи из истории; файлы на диске останутся")
            .clicked()
        {
            self.confirm = Some(Confirm::ClearHistory);
        }
        ui.weak("Удалятся только записи истории, файлы на диске останутся");
    }

    /// Content of the "Расширение" tab of the advanced-settings window
    /// (2026-12-27): Браузерное расширение, Куки.
    fn advanced_tab_extension(&mut self, ui: &mut egui::Ui, cfg: &Config) {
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
            ui.add(egui::TextEdit::singleline(&mut self.server_port_edit).desired_width(70.0));
            if ui
                .button("Применить")
                .on_hover_text("Перезапустить сервер с новым портом")
                .clicked()
            {
                match self.server_port_edit.trim().parse::<u16>() {
                    Ok(p) => {
                        // Frame-perf pass: read the cached config (Copy
                        // fields only) instead of cloning the whole Config
                        // under a lock. `config_cached` is refreshed inside
                        // `update_config` right before `start_server` runs.
                        if p != self.config_cached.server_port {
                            let was_enabled = self.config_cached.server_enabled;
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
        server_status_label(
            &self.state,
            self.applied_dark,
            ui,
            "Сервер работает: ",
            "Сервер выключен",
            "Сервер не запущен: ",
        );
        // B7: when the bind failed (port busy), point the user at the fix –
        // the port field sits right above this label.
        if self.state.extension_server.bind_error().is_some() {
            ui.weak(
                "Попробуйте другой порт: измените значение в поле «Порт» выше и нажмите «Применить».",
            );
        }
        // Help: how to install the extension in the browser and connect
        // it to the app (opens a modal dialog on top of the settings).
        // An action button inside a modal keeps the icon-first style of
        // the other modal actions («Скопировать», «Подробности…»); the
        // QUESTION glyph reads as "help".
        if ui
            .button(format!(
                "{} Как подключить расширение",
                egui_phosphor::regular::QUESTION
            ))
            .on_hover_text("Пошаговая инструкция установки расширения")
            .clicked()
        {
            self.ext_help_open = true;
        }

        ui.separator();

        // --- Cookies (indicator only, no raw values) ---
        ui.strong(egui::RichText::new("Куки").size(16.0));
        match self.state.extension_server.cookies_time() {
            Some(t) => ui.label(format!(
                "Куки получены от расширения: да ({})",
                t.format("%d.%m.%Y %H:%M")
            )),
            None => ui.label("Куки получены от расширения: нет"),
        };
        ui.weak("Нужны для некоторых приватных видео");
    }

    /// «Как подключить расширение» help dialog: step-by-step instructions
    /// for installing the browser extension
    /// (Chrome/Opera) and connecting it to the app. Content adapted from
    /// `Extension/README.md` for the target user. Two entry points: the
    /// «Расширение» tab of the advanced settings and the «Как использовать»
    /// block on the main screen (user request 2026-12-27). Static content –
    /// the state is a plain bool; the dialog renders every frame while open
    /// (invariant 8 in §0.1: never `take()` the state).
    pub(super) fn extension_help_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.ext_help_open {
            return;
        }
        // A click on the dimmed area (outside the window) closes the
        // dialog; the settings window underneath stays open.
        let mut close = self.draw_dim_overlay(ui, "ext_help").clicked();

        // Adapt to the current window size – same rule as the settings
        // dialog: the window, including the close row, must always fit
        // inside the viewport.
        let (max_w, max_h) = viewport_fit(ui);
        DialogWindow::new("Как подключить расширение", egui::Id::unique("ext_help_window"))
            .resizable(true)
            .movable(true)
            .default_width(600.0f32.min(max_w))
            .max_width(max_w)
            .max_height(max_h)
            .show(ui.ctx(), |ui| {
                // The content is short, but the scroll area keeps every
                // step reachable when the window is squeezed (the same
                // pattern as the error dialog).
                ui.scope(|ui| {
                    ui.set_max_height(430.0);
                    egui::ScrollArea::vertical()
                        .id_salt("ext_help_text")
                        .show(ui, |ui| {
                            ui.strong(
                                egui::RichText::new("Установка в браузере (Chrome или Opera):")
                                    .size(15.0),
                            );
                            ui.add_space(4.0);
                            numbered_steps(
                                ui,
                                &[
                                    "Откройте страницу расширений: chrome://extensions (Opera понимает этот адрес).",
                                    "Включите «Режим разработчика» – переключатель в правом верхнем углу.",
                                    "Нажмите «Загрузить распакованное» и выберите папку Extension из папки с программой.",
                                ],
                                14.0,
                                ui.visuals().text_color(),
                            );
                            ui.add_space(10.0);
                            ui.strong(egui::RichText::new("Подключение к программе:").size(15.0));
                            ui.add_space(4.0);
                            numbered_steps(
                                ui,
                                &[
                                    "Запустите GimmaVid.",
                                    "Убедитесь, что сервер расширений включён: «Расширенные настройки» → «Расширение».",
                                    "Нажмите кнопку расширения на панели браузера – всплывающее окно покажет, подключено ли приложение.",
                                ],
                                14.0,
                                ui.visuals().text_color(),
                            );
                            ui.add_space(10.0);
                            // Firefox: one honest line, no manifest details
                            // (the target user does not need them; the
                            // full recipe lives in Extension/README.md).
                            ui.weak("Установка в Firefox не протестирована.");
                        });
                });
                ui.add_space(8.0);
                if close_row(ui, |_| {}) {
                    close = true;
                }
            });
        // Esc closes the help dialog – the settings underneath stay open
        // (their own Esc guard skips while this dialog is open). A confirm
        // dialog on top consumes Esc first, so skip while one is open.
        if esc_closes(ui, self.confirm.is_some()) {
            close = true;
        }
        if close {
            self.ext_help_open = false;
        }
    }

    /// Content of the "Журнал приложения" tab of the advanced-settings
    /// window (2026-12-27): the target combo, the log area and the
    /// «Скопировать» button.
    fn advanced_tab_log(&mut self, ui: &mut egui::Ui) {
        // --- Log ---
        ui.strong(egui::RichText::new("Журнал").size(16.0));
        let actives: Vec<(Uuid, String)> = self
            .state
            .downloads
            .snapshot()
            .iter()
            .map(|h| {
                // Snapshot first (the service releases the map guard),
                // then the row lock – the same downloads→state order.
                let s = h.state.lock();
                let name = s.filename.clone().unwrap_or_else(|| trunc(&s.url, 40));
                (h.id, name)
            })
            .collect();
        // If the selected download has finished – fall back
        // to the application log.
        if self
            .log_target
            .is_some_and(|id| !actives.iter().any(|(i, _)| *i == id))
        {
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
                .get(id)
                .map(|h| h.state.lock().log_tail.iter().cloned().collect())
                .unwrap_or_default(),
        };
        ui.scope(|ui| {
            // Vertical size doubled on user request 2026-12-27
            // (100 → 200 pt).
            ui.set_max_height(200.0);
            egui::ScrollArea::vertical()
                .id_salt("log_area")
                // Terminal-like behaviour: follow new lines while
                // the user is at the bottom, stay put once they
                // scroll up to read older lines.
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    // Chronological order – oldest first, newest
                    // at the bottom, so the log reads top-to-
                    // bottom (user request 2026-12-27).
                    for line in lines.iter() {
                        ui.weak(egui::RichText::new(line).monospace().size(12.0));
                    }
                    if lines.is_empty() {
                        ui.weak("Пусто");
                    }
                });
        });
        if ui
            .button(format!("{} Скопировать", egui_phosphor::regular::COPY))
            .on_hover_text("Скопировать журнал в буфер обмена (для поддержки)")
            .clicked()
        {
            let text = lines.join("\n");
            copy_to_clipboard(
                self,
                &text,
                "Журнал скопирован",
                "Не удалось скопировать журнал",
            );
        }
    }

    /// The "Details…" dialog for a download error: simple text + technical.
    pub(super) fn error_dialog(&mut self, ui: &mut egui::Ui) {
        // Frame-perf pass: BORROW the (potentially long) error text instead
        // of cloning it every frame. `text` is a `&String` into
        // `self.error_details`; its last use is the clipboard copy below,
        // after which NLL releases the borrow and `close` may clear it.
        let Some(text) = self.error_details.as_ref() else {
            return;
        };
        let _ = self.draw_dim_overlay(ui, "error");
        let mut close = false;
        let mut copy = false;

        DialogWindow::new("Подробности ошибки", egui::Id::unique("error_window"))
            .resizable(true)
            .movable(false)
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
                                    egui::RichText::new(text.as_str()).monospace().size(13.0),
                                )
                                .wrap(),
                            );
                        });
                });
                ui.add_space(8.0);
                if close_row(ui, |ui| {
                    if ui
                        .button(format!("{} Скопировать", egui_phosphor::regular::COPY))
                        .on_hover_text("Скопировать текст ошибки в буфер обмена")
                        .clicked()
                    {
                        copy = true;
                    }
                }) {
                    close = true;
                }
            });
        if copy {
            // `text` borrows `self.error_details`, but the helper needs
            // `&mut App` for the toast – an owned snapshot is taken here,
            // ONLY on the copy click (never per frame).
            let owned = text.clone();
            copy_to_clipboard(self, &owned, "Текст скопирован", "Не удалось скопировать");
        }
        if close {
            self.error_details = None;
        }
    }

    /// The «Свойства» window (2026-12-30, user request): EVERYTHING stored
    /// about the download (name, link, folder, status, dates, size, speed,
    /// error) plus the file's ACTUAL state on disk – existence and real
    /// size, re-checked at ~1 Hz while the window is open (see below). Opened by a
    /// LEFT click on a history card or table row. NON-MODAL: no dim
    /// overlay, the main form stays usable; closes with «Закрыть», the
    /// window X, or Esc (Esc belongs to a modal dialog when one is open).
    pub(super) fn properties_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.properties else {
            return;
        };
        let Some(d) = self.item_view_by_id(id) else {
            // The record is gone (deleted / history cleared) – close.
            self.properties = None;
            return;
        };

        // The file's actual state on disk. Frame-perf pass: the stat call is
        // THROTTLED to ~1 Hz instead of once per frame – a stat syscall every
        // frame is wasteful and the size does not change that fast. The cache
        // is keyed by path (a different download re-stats immediately) and
        // expires after one second, so the displayed size still tracks a live
        // download closely enough while the window is open.
        let file_on_disk = d.filename.as_ref().and_then(|name| {
            let path = d.directory.join(name);
            // Fresh cache hit for the SAME path (< 1 s old): reuse the size.
            if let Some((cached_path, cached_size, cached_at)) = self.props_file_cache.as_ref()
                && cached_path == &path
                && cached_at.elapsed() < std::time::Duration::from_secs(1)
            {
                return *cached_size;
            }
            // Cache miss or expired: stat now and refresh the cache.
            let size = std::fs::metadata(&path).ok().map(|m| m.len());
            self.props_file_cache = Some((path, size, std::time::Instant::now()));
            size
        });

        let mut open = true;
        let mut close = false;
        DialogWindow::new("Свойства", egui::Id::unique("properties_window"))
            .resizable(true)
            .movable(false)
            .default_width(480.0)
            .open(&mut open)
            .show(ui.ctx(), |ui| {
                // One «label: value» row: fixed-width dim label, wrapping value.
                let row = |ui: &mut egui::Ui, label: &str, value: egui::RichText| {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [120.0, 0.0],
                            egui::Label::new(egui::RichText::new(label).weak().size(13.0)),
                        );
                        ui.add(egui::Label::new(value.size(14.0)).wrap());
                    });
                };

                row(
                    ui,
                    "Файл:",
                    egui::RichText::new(d.filename.clone().unwrap_or_else(|| "–".into())),
                );
                row(
                    ui,
                    "На диске:",
                    match file_on_disk {
                        Some(size) => {
                            egui::RichText::new(format!("найден, размер {}", fmt_size(size)))
                        }
                        None => egui::RichText::new("не найден").weak(),
                    },
                );
                row(ui, "Ссылка:", egui::RichText::new(d.url.clone()).weak());
                row(
                    ui,
                    "Папка:",
                    egui::RichText::new(d.directory.display().to_string()).weak(),
                );
                row(
                    ui,
                    "Статус:",
                    egui::RichText::new(status_word(d.status))
                        .strong()
                        .color(status_color(d.status, self.applied_dark)),
                );
                if d.status.is_active() || d.status == Status::Paused {
                    row(
                        ui,
                        "Прогресс:",
                        egui::RichText::new(format!("{} %", d.progress)),
                    );
                    if let Some(line) = speed_eta_parts(&d, "скорость ") {
                        row(ui, "Загрузка:", egui::RichText::new(line).weak());
                    }
                }
                row(
                    ui,
                    "Начато:",
                    egui::RichText::new(d.started_at.format("%d.%m.%Y %H:%M").to_string()),
                );
                if let Some(e) = d.ended_at {
                    row(
                        ui,
                        "Завершено:",
                        egui::RichText::new(e.format("%d.%m.%Y %H:%M").to_string()),
                    );
                }
                if let Some(err) = &d.error {
                    row(
                        ui,
                        "Ошибка:",
                        egui::RichText::new(err.clone())
                            .weak()
                            .color(theme::palette(self.applied_dark).danger),
                    );
                }

                ui.add_space(8.0);
                if close_row(ui, |_| {}) {
                    close = true;
                }
            });
        if !open || close {
            self.properties = None;
        }
        // Esc closes the window – but only when no modal dialog is open
        // (their Esc handling takes precedence; see confirm_dialog).
        if esc_closes(ui, self.any_dialog_open()) {
            self.properties = None;
        }
    }

    /// Dimming + a small window with a question and two buttons.
    pub(super) fn confirm_dialog(&mut self, ui: &mut egui::Ui) {
        let Some(c) = self.confirm.clone() else {
            return;
        };
        let _ = self.draw_dim_overlay(ui, "confirm");

        let (title, text, confirm_label, danger) = match &c {
            Confirm::CancelDownload(_) => (
                "Отмена загрузки".to_string(),
                "Прекратить текущую загрузку?".to_string(),
                Some("Прервать".to_string()),
                true,
            ),
            // Delete (2026-12-30 rework, user request): the dialog offers
            // TWO actions – «Удалить из истории» (record only, the Enter
            // key) and «Удалить полностью» (record + file, danger). The
            // window closure draws its own button row for this variant,
            // so it carries no primary label (`None`).
            Confirm::DeleteItem(_, name, with_file) => (
                "Удаление".to_string(),
                if *with_file {
                    match name.as_deref().filter(|s| !s.is_empty()) {
                        Some(n) => format!(
                            "«Удалить из истории» уберёт только запись о файле «{}» – сам файл останется на диске. «Удалить полностью» удалит и файл, и запись.",
                            trunc(n, 50)
                        ),
                        None => "Выберите действие: «Удалить из истории» удалит только запись, «Удалить полностью» – запись и файл с диска.".to_string(),
                    }
                } else {
                    "Запись будет удалена из истории.".to_string()
                },
                None,
                true,
            ),
            Confirm::ClearHistory => (
                "Очистка истории".to_string(),
                "Удалить все записи из истории?".to_string(),
                Some("Очистить".to_string()),
                true,
            ),
            Confirm::Exit => (
                "Выход".to_string(),
                "Есть активные загрузки. Остановить их и выйти?".to_string(),
                Some("Выйти".to_string()),
                false,
            ),
            Confirm::UpdateSelf(_) => (
                "Обновление программы".to_string(),
                "Программа перезапустится для обновления. Текущие загрузки будут прерваны. Продолжить?".to_string(),
                Some("Обновить".to_string()),
                true,
            ),
            Confirm::CancelUpdate => (
                "Отмена обновления".to_string(),
                "Прервать загрузку обновления?".to_string(),
                Some("Отменить".to_string()),
                true,
            ),
        };

        let mut chosen: Option<Confirm> = None;
        DialogWindow::new(title.as_str(), egui::Id::unique("modal_window"))
            .resizable(false)
            .movable(false)
            .min_width(360.0)
            .show(ui.ctx(), |ui| {
                ui.label(egui::RichText::new(text).size(16.0));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // RTL: the first added button sits rightmost.
                        if let Confirm::DeleteItem(id, name, with_file) = &c {
                            // Delete dialog (2026-12-30): «Удалить из
                            // истории» (record only – also the Enter key
                            // action) is the rightmost primary button;
                            // «Удалить полностью» (record + file, danger)
                            // appears only when a file can go with it.
                            if ui.button("Удалить из истории").clicked() {
                                chosen = Some(Confirm::DeleteItem(*id, name.clone(), false));
                            }
                            if *with_file {
                                let btn = egui::Button::new(
                                    egui::RichText::new("Удалить полностью")
                                        .color(egui::Color32::from_rgb(255, 130, 130)),
                                );
                                if ui.add(btn).clicked() {
                                    chosen = Some(Confirm::DeleteItem(*id, name.clone(), true));
                                }
                            }
                        } else if let Some(label) = confirm_label.as_deref() {
                            let btn = if danger {
                                egui::Button::new(
                                    egui::RichText::new(label)
                                        .color(egui::Color32::from_rgb(255, 130, 130)),
                                )
                            } else {
                                egui::Button::new(egui::RichText::new(label))
                            };
                            if ui.add(btn).clicked() {
                                chosen = Some(c.clone());
                            }
                        }
                        if ui.button("Отмена").clicked() {
                            self.confirm = None;
                        }
                    });
                });
            });

        // Enter agrees with the dialog - the same action as the primary
        // button (user request 2026-12-27). Confirm dialogs have no text
        // fields, so Enter can never belong to a typed query; the URL
        // field's own Enter handler is suppressed while a dialog is open
        // (any_dialog_open), so there is no conflict.
        // The `self.confirm.is_some()` guard: if a widget inside the
        // dialog already handled this Enter (e.g. a focused button
        // clicked «Отмена» during the window closure above), the dialog
        // is gone and Enter must NOT trigger the action.
        // For the delete dialog Enter is «Удалить из истории» (the safe
        // action – user request 2026-12-30), never «Удалить полностью».
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) && self.confirm.is_some() {
            chosen = match &c {
                Confirm::DeleteItem(id, name, _) => {
                    Some(Confirm::DeleteItem(*id, name.clone(), false))
                }
                _ => Some(c.clone()),
            };
        }

        // Esc cancels the dialog - the same as the «Отмена» button
        // (user request 2026-12-27).
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.confirm = None;
        }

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
            Confirm::DeleteItem(id, _, with_file) => {
                if with_file {
                    download::delete(&self.state, id);
                    self.notify("Удалено", true);
                } else {
                    download::delete_record(&self.state, id);
                    self.notify("Удалено из истории", true);
                }
            }
            Confirm::ClearHistory => {
                // Plan B2: the service clears and writes under ONE lock
                // hold – releasing the lock before the disk write let a
                // concurrent worker save interleave (stale `[]` on disk,
                // newer record in memory; a crash in between lost it).
                // The toasts stay here: this path has its OWN wording and
                // deliberately does not engage the shared history-save
                // repeat guard.
                match self.state.history.clear_saved() {
                    Ok(()) => self.notify("История очищена", true),
                    Err(e) => self.notify(format!("Не удалось сохранить: {e}"), false),
                }
            }
            Confirm::Exit => {
                // Exit handshake (frame-perf pass): the 2 s wait used to run
                // on the UI thread, freezing every frame. Instead we kill the
                // workers and wait for the history save on a BACKGROUND
                // thread; the UI thread polls the completion flag once per
                // frame (see the `exit_wait` block in `ui()`) and sends the
                // close command FROM THE UI THREAD, where egui expects it.
                // The save-before-exit guarantee is preserved: `kill_all`
                // cancels the workers and the 2 s sleep gives them time to
                // flush history before the flag is set and the window closes.
                // Threading contract: the spawned thread touches ONLY
                // `download::kill_all` and the `AtomicBool` – never egui.
                let done = Arc::new(AtomicBool::new(false));
                self.exit_wait = Some(Arc::clone(&done));
                let state = self.state.clone();
                std::thread::spawn(move || {
                    download::kill_all(&state);
                    // Give the workers time to finish and save the history.
                    std::thread::sleep(Duration::from_millis(2000));
                    done.store(true, Ordering::SeqCst);
                });
            }
            Confirm::UpdateSelf(plan) => {
                // begin_update only acts on the Available state – the updater
                // dialog is still open behind this confirmation.
                crate::updater::begin_update(&self.state, plan);
            }
            Confirm::CancelUpdate => {
                self.state.updater.request_cancel();
            }
        }
    }

    /// «Плейлист» dialog: numbered entries (title, duration) with
    /// checkboxes, «Выбрать все» / «Снять все», «Скачать выбранное (N)»
    /// and «Отмена». Opened by `drain_playlist_requests` per the reaction
    /// setting. A click on the dimming closes the dialog (= cancel).
    pub(super) fn playlist_dialog(&mut self, ui: &mut egui::Ui) {
        // The modal state MUST stay in `self.playlist_modal` across frames:
        // egui is immediate mode – a window submitted on one frame only is
        // invisible (this dialog originally used `take()` here and flashed
        // for a single frame, 2026-12-27 bug). The field is cleared only on
        // close (confirm / cancel), like the other dialogs.
        if self.playlist_modal.is_none() {
            return;
        }
        // A click on the dimmed area (outside the window) cancels. Drawn
        // BEFORE the mutable borrow of the modal state: `draw_dim_overlay`
        // takes `&self`, which would conflict with it.
        let dim_clicked = self.draw_dim_overlay(ui, "playlist").clicked();
        let Some(modal) = self.playlist_modal.as_mut() else {
            return;
        };

        let header = match modal.request.title.as_deref().map(str::trim) {
            Some(t) if !t.is_empty() => format!("Плейлист: {}", trunc(t, 60)),
            _ => "Плейлист".to_string(),
        };
        let total = modal.request.entries.len();
        let mut chosen: Option<Vec<usize>> = None;
        let mut cancel = false;

        // Adapt the width to the current window (same rule as the
        // settings dialog: the window must always fit the screen).
        let max_w = viewport_fit(ui).0;

        DialogWindow::new("Плейлист", egui::Id::unique("playlist_window"))
            .resizable(true)
            .movable(true)
            .default_width(640.0f32.min(max_w))
            .show(ui.ctx(), |ui| {
                ui.strong(egui::RichText::new(&header).size(18.0));
                ui.weak(
                    egui::RichText::new(format!(
                        "Найдено {} {}. Выберите, что скачать:",
                        total,
                        plural(total, "видео", "видео", "видео")
                    ))
                    .size(14.0),
                );
                ui.add_space(6.0);
                // Numbered entries with checkboxes; the list scrolls when
                // the playlist is long.
                ui.scope(|ui| {
                    ui.set_max_height(360.0);
                    egui::ScrollArea::vertical()
                        .id_salt("playlist_entries")
                        .show(ui, |ui| {
                            for (i, entry) in modal.request.entries.iter().enumerate() {
                                let name = entry
                                    .title
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|t| !t.is_empty())
                                    .unwrap_or("Без названия");
                                let label = match entry.duration {
                                    Some(d) => {
                                        format!("{}. {} ({})", i + 1, name, fmt_duration(d))
                                    }
                                    None => format!("{}. {}", i + 1, name),
                                };
                                ui.checkbox(&mut modal.selected[i], label);
                            }
                        });
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Выбрать все").clicked() {
                        modal.selected.iter_mut().for_each(|s| *s = true);
                    }
                    if ui.button("Снять все").clicked() {
                        modal.selected.iter_mut().for_each(|s| *s = false);
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let selected_count = modal.selected.iter().filter(|s| **s).count();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        // Primary action first (rightmost), like the
                        // confirmation dialog.
                        let btn = egui::Button::new(
                            egui::RichText::new(format!(
                                "{} Скачать выбранное ({})",
                                egui_phosphor::regular::DOWNLOAD_SIMPLE,
                                selected_count
                            ))
                            .strong(),
                        );
                        if ui.add_enabled(selected_count > 0, btn).clicked() {
                            chosen = Some(
                                modal
                                    .selected
                                    .iter()
                                    .enumerate()
                                    .filter(|(_, s)| **s)
                                    .map(|(i, _)| i)
                                    .collect(),
                            );
                        }
                        if ui.button("Отмена").clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        // Collect the outcome into owned data first: `modal` borrows
        // `self.playlist_modal`, so `self` methods (notify, assigning the
        // field to None) may only run after the last use of `modal`.
        let mut close = false;
        let mut start: Option<PlaylistStart> = None;
        if let Some(indices) = chosen {
            start = Some((
                indices
                    .iter()
                    .filter_map(|&i| modal.request.entries.get(i).cloned())
                    .collect(),
                modal.request.url.clone(),
                modal.request.title.clone(),
                modal.request.cookies.clone(),
            ));
            close = true;
        } else if cancel || dim_clicked {
            // «Отмена» (or a click on the dimming): nothing is downloaded.
            close = true;
        }
        if close {
            self.playlist_modal = None;
        }
        if let Some((entries, url, title, cookies)) = start {
            let n =
                download::start_playlist(&self.state, &url, title.as_deref(), &entries, cookies);
            self.notify(
                format!(
                    "Добавлено из плейлиста: {} {}",
                    n,
                    plural(n, "видео", "видео", "видео")
                ),
                true,
            );
        } else if close {
            tracing::info!("плейлист отменён пользователем");
        }
    }

    /// Dialog of the built-in updater: offer an update, show the download
    /// progress, report an error. The state is CLONED first through the
    /// `UpdaterControl` service (parking_lot guards must not be held
    /// across UI code), then matched as a plain value.
    pub(super) fn updater_dialog(&mut self, ui: &mut egui::Ui) {
        let st = self.state.updater.snapshot();
        match st {
            // Nothing to show: idle, the silent startup check, or the process
            // is about to exit for the restart.
            UpdaterState::Idle | UpdaterState::Checking | UpdaterState::Restarting => {}

            UpdaterState::Available(plan) => {
                let _ = self.draw_dim_overlay(ui, "update");
                // A self-update interrupts active downloads – the UI asks for
                // confirmation first (Confirm::UpdateSelf).
                let busy = crate::updater::downloads_active(&self.state);
                let mut start = false;
                let mut dismiss = false;
                DialogWindow::new("Доступно обновление", egui::Id::unique("update_window"))
                    .resizable(false)
                    .movable(false)
                    .default_width(440.0)
                    .show(ui.ctx(), |ui| {
                        ui.label(egui::RichText::new("Вышли новые версии:").size(16.0));
                        ui.add_space(6.0);
                        for (needed, name, tag) in [
                            (plan.app, "Программа GimmaVid", &plan.remote.app_version),
                            (plan.yt_dlp, "yt-dlp", &plan.remote.yt_dlp_version),
                            (plan.qjs, "QuickJS (qjs)", &plan.remote.qjs_version),
                        ] {
                            if needed {
                                let tag = tag.as_deref().unwrap_or("новая версия");
                                ui.label(egui::RichText::new(format!("{name} – {tag}")).size(15.0));
                            }
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Обновить").clicked() {
                                        start = true;
                                    }
                                    if ui.button("Не сейчас").clicked() {
                                        dismiss = true;
                                    }
                                },
                            );
                        });
                    });
                if start {
                    if plan.app && busy {
                        self.confirm = Some(Confirm::UpdateSelf(plan));
                    } else {
                        crate::updater::begin_update(&self.state, plan);
                    }
                }
                if dismiss {
                    self.state.updater.set(UpdaterState::Idle);
                }
            }

            UpdaterState::Downloading {
                message,
                percent,
                downloaded,
                total,
            } => {
                let _ = self.draw_dim_overlay(ui, "update_progress");
                let mut cancel = false;
                DialogWindow::new("Обновление", egui::Id::unique("update_progress_window"))
                    .resizable(false)
                    .movable(false)
                    .default_width(440.0)
                    .show(ui.ctx(), |ui| {
                        ui.label(egui::RichText::new(message).size(16.0));
                        ui.add_space(6.0);
                        ui.add(
                            egui::ProgressBar::new(f32::from(percent) / 100.0)
                                .text(format!("{percent}%"))
                                .fill(theme::ACCENT)
                                .desired_width(f32::INFINITY),
                        );
                        if total > 0 {
                            ui.weak(format!("{} из {}", fmt_size(downloaded), fmt_size(total)));
                        }
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button("Отменить").clicked() {
                                        cancel = true;
                                    }
                                },
                            );
                        });
                    });
                if cancel {
                    self.confirm = Some(Confirm::CancelUpdate);
                }
            }

            UpdaterState::Installing => {
                // A fast phase – only inform, nothing to click.
                let _ = self.draw_dim_overlay(ui, "update_install");
                DialogWindow::new("Обновление", egui::Id::unique("update_install_window"))
                    .resizable(false)
                    .movable(false)
                    .show(ui.ctx(), |ui| {
                        ui.label(egui::RichText::new("Установка обновления…").size(16.0));
                    });
            }

            UpdaterState::Error(text) => {
                let _ = self.draw_dim_overlay(ui, "update_error");
                let mut copy = false;
                let mut dismiss = false;
                DialogWindow::new("Ошибка обновления", egui::Id::unique("update_error_window"))
                    .resizable(true)
                    .movable(false)
                    .default_width(520.0)
                    .show(ui.ctx(), |ui| {
                        ui.label(egui::RichText::new("Не удалось обновить:").size(16.0));
                        ui.scope(|ui| {
                            ui.set_max_height(200.0);
                            egui::ScrollArea::vertical()
                                .id_salt("update_error_text")
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(text.clone())
                                                .monospace()
                                                .size(13.0),
                                        )
                                        .wrap(),
                                    );
                                });
                        });
                        ui.add_space(6.0);
                        ui.weak("Можно продолжить работу без обновления.");
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .button(format!(
                                            "{} Скопировать",
                                            egui_phosphor::regular::COPY
                                        ))
                                        .clicked()
                                    {
                                        copy = true;
                                    }
                                    if ui.button("Продолжить без обновления").clicked()
                                    {
                                        dismiss = true;
                                    }
                                },
                            );
                        });
                    });
                if copy {
                    copy_to_clipboard(self, &text, "Текст скопирован", "Не удалось скопировать");
                }
                if dismiss {
                    self.state.updater.set(UpdaterState::Idle);
                }
            }
        }
    }
}
